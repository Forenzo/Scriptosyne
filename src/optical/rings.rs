//! Adaptive Logical Rings & Incremental Optical Storage Engine.
//!
//! Dynamically sized logical storage regions backed by noncontiguous 32 KiB
//! ECC-aligned extents from shared unallocated optical capacity:
//! - Metadata (system metadata, ring index, double-buffered A/B superblocks)
//! - GeneralCompressed (DwarFS-compressed objects)
//! - JpegXl (reversibly transcoded, SHA-256 verified JPEG XL objects)
//! - Direct (incompressible or optimizer-selected direct objects)
//! - Shared Unallocated Capacity (free pool dynamically acquirable by any ring)
//!
//! Features:
//! - Dynamic ring growth & contraction without relocating neighboring rings
//! - Global exact SHA-256 deduplication across rings with reference counting
//! - Deferred epoch-based free-space reclamation (crash-safe COW)
//! - Double-buffered A/B superblocks with SHA-256 verification and automatic
//!   fallback if the active superblock or index is corrupted or interrupted
//! - Write coalescing and exact physical-vs-logical write amplification metrics

use crate::{
    classify::{is_incompressible, is_jpeg_signature, normalize_virtual_path, read_sample},
    json::{parse_json, JsonValue},
    jxl::{decode_jxl_verified, transcode_jpeg_verified, JxlTranscodeOutcome},
    manifest::{
        now_unix, EntryKind, Placement, VisibleEntry, DVD_ECC_BLOCK_BYTES, DVD_SECTOR_BYTES,
    },
    optical::{
        block_device::{OpticalBlockDevice, WriteCoalescer, WriteMetrics},
        incremental::{
            bytes_to_aligned_sectors, FIRST_DATA_EXTENT_LBA, SECTORS_PER_ECC_BLOCK,
            SUPERBLOCK_A_LBA, SUPERBLOCK_B_LBA,
        },
    },
    optimizer::{AdaptiveOptimizer, AllocationZone, CompactionAdvice},
    overlay::{Overlay, StagedPayload},
    private_dir, run,
    sha256::hash_bytes,
    Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

const SUPERBLOCK_MAGIC: &str = "SCSRING2";
static RING_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RingKind {
    Metadata,
    GeneralCompressed,
    JpegXl,
    Direct,
}

impl RingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RingKind::Metadata => "metadata",
            RingKind::GeneralCompressed => "general_compressed",
            RingKind::JpegXl => "jpeg_xl",
            RingKind::Direct => "direct",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "metadata" => Ok(RingKind::Metadata),
            "general_compressed" => Ok(RingKind::GeneralCompressed),
            "jpeg_xl" => Ok(RingKind::JpegXl),
            "direct" => Ok(RingKind::Direct),
            other => Err(format!("Unknown ring kind: {other}").into()),
        }
    }

    pub fn all() -> [RingKind; 4] {
        [
            RingKind::Metadata,
            RingKind::GeneralCompressed,
            RingKind::JpegXl,
            RingKind::Direct,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingExtent {
    pub start_lba: u64,
    pub sector_count: u64,
    pub ring: RingKind,
    pub epoch: u64,
}

impl RingExtent {
    pub fn end_lba(&self) -> u64 {
        self.start_lba + self.sector_count
    }

    pub fn byte_len(&self) -> u64 {
        self.sector_count * DVD_SECTOR_BYTES
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("start_lba".into(), JsonValue::Uint(self.start_lba));
        m.insert("sector_count".into(), JsonValue::Uint(self.sector_count));
        m.insert("ring".into(), JsonValue::Str(self.ring.as_str().into()));
        m.insert("epoch".into(), JsonValue::Uint(self.epoch));
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self> {
        Ok(Self {
            start_lba: req_u64(v, "start_lba")?,
            sector_count: req_u64(v, "sector_count")?,
            ring: RingKind::from_str(&req_str(v, "ring")?)?,
            epoch: v.get("epoch").and_then(|x| x.as_u64()).unwrap_or(0),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingObject {
    pub logical_sha256: String,
    pub logical_size: u64,
    pub ring: RingKind,
    pub extent: RingExtent,
    pub payload_bytes: u64,
    pub payload_sha256: String,
    pub refcount: u64,
}

impl RingObject {
    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert(
            "logical_sha256".into(),
            JsonValue::Str(self.logical_sha256.clone()),
        );
        m.insert("logical_size".into(), JsonValue::Uint(self.logical_size));
        m.insert("ring".into(), JsonValue::Str(self.ring.as_str().into()));
        m.insert("extent".into(), self.extent.to_json());
        m.insert("payload_bytes".into(), JsonValue::Uint(self.payload_bytes));
        m.insert(
            "payload_sha256".into(),
            JsonValue::Str(self.payload_sha256.clone()),
        );
        m.insert("refcount".into(), JsonValue::Uint(self.refcount));
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self> {
        Ok(Self {
            logical_sha256: req_str(v, "logical_sha256")?,
            logical_size: req_u64(v, "logical_size")?,
            ring: RingKind::from_str(&req_str(v, "ring")?)?,
            extent: RingExtent::from_json(v.get("extent").ok_or("Missing extent")?)?,
            payload_bytes: req_u64(v, "payload_bytes")?,
            payload_sha256: req_str(v, "payload_sha256")?,
            refcount: v.get("refcount").and_then(|x| x.as_u64()).unwrap_or(1),
        })
    }
}

#[derive(Debug, Clone)]
pub struct RingSuperblock {
    pub magic: String,
    pub disc_id: String,
    pub volume_label: String,
    pub generation: u64,
    pub active_slot: u8, // 0 = A (LBA 16), 1 = B (LBA 32)
    pub total_sectors: u64,
    pub index_lba: u64,
    pub index_sectors: u64,
    pub index_byte_len: u64,
    pub index_sha256: String,
    pub updated_at: u64,
}

impl RingSuperblock {
    pub fn next_slot(&self) -> (u8, u64) {
        if self.active_slot == 0 {
            (1, SUPERBLOCK_B_LBA)
        } else {
            (0, SUPERBLOCK_A_LBA)
        }
    }

    /// Serialize superblock into a self-verifying 32 KiB ECC block.
    pub fn encode_ecc_block(&self) -> Vec<u8> {
        let mut body = BTreeMap::new();
        body.insert("magic".into(), JsonValue::Str(self.magic.clone()));
        body.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        body.insert(
            "volume_label".into(),
            JsonValue::Str(self.volume_label.clone()),
        );
        body.insert("generation".into(), JsonValue::Uint(self.generation));
        body.insert("active_slot".into(), JsonValue::Uint(self.active_slot as u64));
        body.insert("total_sectors".into(), JsonValue::Uint(self.total_sectors));
        body.insert("index_lba".into(), JsonValue::Uint(self.index_lba));
        body.insert("index_sectors".into(), JsonValue::Uint(self.index_sectors));
        body.insert("index_byte_len".into(), JsonValue::Uint(self.index_byte_len));
        body.insert(
            "index_sha256".into(),
            JsonValue::Str(self.index_sha256.clone()),
        );
        body.insert("updated_at".into(), JsonValue::Uint(self.updated_at));
        let body_json = JsonValue::Object(body).to_compact_string();
        let body_sha = hash_bytes(body_json.as_bytes());

        let mut wrapper = BTreeMap::new();
        wrapper.insert("body".into(), JsonValue::Str(body_json));
        wrapper.insert("sha256".into(), JsonValue::Str(body_sha));
        let wrapped = JsonValue::Object(wrapper).to_compact_string();

        let mut block = vec![0u8; DVD_ECC_BLOCK_BYTES as usize];
        let bytes = wrapped.as_bytes();
        let len = bytes.len().min(block.len() - 4);
        block[0..4].copy_from_slice(&(len as u32).to_be_bytes());
        block[4..4 + len].copy_from_slice(&bytes[..len]);
        block
    }

    pub fn decode_ecc_block(block: &[u8]) -> Result<Self> {
        if block.len() < 4 {
            return Err("Superblock too short".into());
        }
        let len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]) as usize;
        if len == 0 || 4 + len > block.len() {
            return Err("Empty or invalid superblock length".into());
        }
        let text = std::str::from_utf8(&block[4..4 + len])
            .map_err(|_| "Non-UTF8 superblock payload")?;
        let wrapper = parse_json(text).map_err(|e| format!("Invalid superblock JSON: {e}"))?;
        let body_str = req_str(&wrapper, "body")?;
        let expected_sha = req_str(&wrapper, "sha256")?;
        if hash_bytes(body_str.as_bytes()) != expected_sha {
            return Err("Superblock SHA-256 verification failed (corrupted slot)".into());
        }
        let v = parse_json(&body_str).map_err(|e| format!("Invalid superblock body: {e}"))?;
        let magic = req_str(&v, "magic")?;
        if magic != SUPERBLOCK_MAGIC {
            return Err(format!("Invalid superblock magic: {magic}").into());
        }
        Ok(Self {
            magic,
            disc_id: req_str(&v, "disc_id")?,
            volume_label: req_str(&v, "volume_label")?,
            generation: req_u64(&v, "generation")?,
            active_slot: req_u64(&v, "active_slot")? as u8,
            total_sectors: req_u64(&v, "total_sectors")?,
            index_lba: req_u64(&v, "index_lba")?,
            index_sectors: req_u64(&v, "index_sectors")?,
            index_byte_len: req_u64(&v, "index_byte_len")?,
            index_sha256: req_str(&v, "index_sha256")?,
            updated_at: v.get("updated_at").and_then(|x| x.as_u64()).unwrap_or(0),
        })
    }
}

/// Complete on-disc adaptive ring index stored inside a `RingKind::Metadata` extent.
#[derive(Debug, Clone)]
pub struct RingIndex {
    pub disc_id: String,
    pub volume_label: String,
    pub generation: u64,
    pub total_sectors: u64,
    pub index_extent: Option<RingExtent>,
    pub objects: BTreeMap<String, RingObject>,
    pub entries: BTreeMap<String, VisibleEntry>,
    pub pending_reclaim: Vec<RingExtent>,
    pub optimizer: AdaptiveOptimizer,
}

#[derive(Debug, Clone)]
pub struct RingStats {
    pub ring: RingKind,
    pub extent_count: usize,
    pub allocated_sectors: u64,
    pub allocated_bytes: u64,
    pub object_count: usize,
}

#[derive(Debug, Clone)]
pub struct FragmentationReport {
    pub total_data_sectors: u64,
    pub allocated_sectors: u64,
    pub free_sectors: u64,
    pub free_fragments: usize,
    pub largest_contiguous_free_sectors: u64,
    pub fragmentation_ratio: f64,
    pub per_ring: Vec<RingStats>,
    pub compaction_advice: CompactionAdvice,
}

#[derive(Debug, Clone)]
pub struct IncrementalCommitReport {
    pub generation: u64,
    pub active_superblock_slot: u8,
    pub logical_bytes_modified: u64,
    pub physical_bytes_rewritten: u64,
    pub physical_write_ops: u64,
    pub coalesced_runs: u64,
    pub write_amplification_ratio: f64,
    pub dedup_reused_objects: u64,
    pub newly_written_objects: u64,
    pub reclaimed_sectors: u64,
    pub fragmentation: FragmentationReport,
}

impl RingIndex {
    pub fn new_empty(disc_id: String, volume_label: String, total_sectors: u64) -> Self {
        Self {
            disc_id,
            volume_label,
            generation: 0,
            total_sectors,
            index_extent: None,
            objects: BTreeMap::new(),
            entries: BTreeMap::new(),
            pending_reclaim: Vec::new(),
            optimizer: AdaptiveOptimizer::new(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        m.insert(
            "volume_label".into(),
            JsonValue::Str(self.volume_label.clone()),
        );
        m.insert("generation".into(), JsonValue::Uint(self.generation));
        m.insert("total_sectors".into(), JsonValue::Uint(self.total_sectors));
        match &self.index_extent {
            Some(e) => m.insert("index_extent".into(), e.to_json()),
            None => m.insert("index_extent".into(), JsonValue::Null),
        };
        let mut objs = BTreeMap::new();
        for (k, v) in &self.objects {
            objs.insert(k.clone(), v.to_json());
        }
        m.insert("objects".into(), JsonValue::Object(objs));
        let ents = self.entries.values().map(|e| e.to_json()).collect();
        m.insert("entries".into(), JsonValue::Array(ents));
        let rec = self.pending_reclaim.iter().map(|e| e.to_json()).collect();
        m.insert("pending_reclaim".into(), JsonValue::Array(rec));
        m.insert("optimizer".into(), self.optimizer.to_json());
        JsonValue::Object(m)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let v = parse_json(s).map_err(|e| format!("Invalid ring index JSON: {e}"))?;
        let index_extent = match v.get("index_extent") {
            Some(JsonValue::Object(_)) => Some(RingExtent::from_json(v.get("index_extent").unwrap())?),
            _ => None,
        };
        let mut objects = BTreeMap::new();
        if let Some(map) = v.get("objects").and_then(|x| x.as_object()) {
            for (k, val) in map {
                objects.insert(k.clone(), RingObject::from_json(val)?);
            }
        }
        let mut entries = BTreeMap::new();
        if let Some(arr) = v.get("entries").and_then(|x| x.as_array()) {
            for item in arr {
                let e = VisibleEntry::from_json(item)?;
                entries.insert(e.path.clone(), e);
            }
        }
        let mut pending_reclaim = Vec::new();
        if let Some(arr) = v.get("pending_reclaim").and_then(|x| x.as_array()) {
            for item in arr {
                pending_reclaim.push(RingExtent::from_json(item)?);
            }
        }
        let optimizer = v
            .get("optimizer")
            .map(AdaptiveOptimizer::from_json)
            .unwrap_or_default();
        Ok(Self {
            disc_id: req_str(&v, "disc_id")?,
            volume_label: req_str(&v, "volume_label")?,
            generation: req_u64(&v, "generation")?,
            total_sectors: req_u64(&v, "total_sectors")?,
            index_extent,
            objects,
            entries,
            pending_reclaim,
            optimizer,
        })
    }

    /// Return all currently protected (occupied) extents: live objects + live index + pending_reclaim.
    fn all_occupied_extents(&self) -> Vec<RingExtent> {
        let mut exts: Vec<RingExtent> = self.objects.values().map(|o| o.extent.clone()).collect();
        if let Some(ref ie) = self.index_extent {
            exts.push(ie.clone());
        }
        exts.extend(self.pending_reclaim.iter().cloned());
        exts.sort_by_key(|e| e.start_lba);
        exts
    }

    /// Compute contiguous free intervals `(start_lba, sector_count)` in `[FIRST_DATA_EXTENT_LBA, total_sectors)`.
    pub fn free_intervals(&self, extra_reserved: &[RingExtent]) -> Vec<(u64, u64)> {
        let mut occ = self.all_occupied_extents();
        occ.extend(extra_reserved.iter().cloned());
        occ.sort_by_key(|e| e.start_lba);

        let mut free = Vec::new();
        let mut cursor = FIRST_DATA_EXTENT_LBA;
        for ext in occ {
            if ext.start_lba > cursor {
                free.push((cursor, ext.start_lba - cursor));
            }
            cursor = cursor.max(ext.end_lba());
        }
        if self.total_sectors > cursor {
            free.push((cursor, self.total_sectors - cursor));
        }
        free
    }

    /// Dynamically allocate an ECC-aligned extent from shared unallocated capacity
    /// for `ring` according to the optimizer's `AllocationZone` preference,
    /// without relocating any neighboring rings!
    pub fn allocate_extent(
        &self,
        ring: RingKind,
        byte_len: u64,
        epoch: u64,
        zone: AllocationZone,
        extra_reserved: &[RingExtent],
    ) -> Option<RingExtent> {
        let need = bytes_to_aligned_sectors(byte_len);
        let free = self.free_intervals(extra_reserved);
        match zone {
            AllocationZone::InnerLowSeek => {
                // First-fit from inner LBA (lowest seek distance from superblock)
                for (start, len) in free {
                    if len >= need {
                        return Some(RingExtent {
                            start_lba: start,
                            sector_count: need,
                            ring,
                            epoch,
                        });
                    }
                }
                None
            }
            AllocationZone::OuterMutableIsolated => {
                // Allocate from highest available LBA (outer zone) so frequent rewrites
                // do not fragment inner read-optimized rings.
                for (start, len) in free.into_iter().rev() {
                    if len >= need {
                        let chosen_start = start + len - need;
                        return Some(RingExtent {
                            start_lba: chosen_start,
                            sector_count: need,
                            ring,
                            epoch,
                        });
                    }
                }
                None
            }
            AllocationZone::StandardShared => {
                // Best-fit / first-fit from shared pool
                let mut best: Option<(u64, u64)> = None;
                for (start, len) in free {
                    if len >= need {
                        if best.map(|(_, bl)| len < bl).unwrap_or(true) {
                            best = Some((start, len));
                        }
                    }
                }
                best.map(|(start, _)| RingExtent {
                    start_lba: start,
                    sector_count: need,
                    ring,
                    epoch,
                })
            }
        }
    }

    /// Reclaim extents that were deferred-freed in generations strictly older than `committed_gen`.
    pub fn reclaim_old_extents(&mut self, committed_gen: u64) -> u64 {
        let mut reclaimed = 0u64;
        let mut keep = Vec::new();
        for ext in self.pending_reclaim.drain(..) {
            if ext.epoch < committed_gen {
                reclaimed += ext.sector_count;
            } else {
                keep.push(ext);
            }
        }
        self.pending_reclaim = keep;
        reclaimed
    }

    /// Compute fragmentation and per-ring dynamic allocation statistics.
    pub fn fragmentation_report(&self) -> FragmentationReport {
        let total_data_sectors = self.total_sectors.saturating_sub(FIRST_DATA_EXTENT_LBA);
        let free = self.free_intervals(&[]);
        let free_sectors: u64 = free.iter().map(|(_, l)| *l).sum();
        let largest_free = free.iter().map(|(_, l)| *l).max().unwrap_or(0);
        let free_fragments = free.len();
        let allocated_sectors = total_data_sectors.saturating_sub(free_sectors);
        let fragmentation_ratio = if free_sectors == 0 || free_fragments <= 1 {
            0.0
        } else {
            1.0 - (largest_free as f64 / free_sectors as f64)
        };

        let mut per_ring = Vec::new();
        for r in RingKind::all() {
            let mut ext_count = 0usize;
            let mut sectors = 0u64;
            let mut obj_count = 0usize;
            if r == RingKind::Metadata {
                // Include A/B superblocks (32 sectors) + current index extent
                ext_count += 2;
                sectors += SECTORS_PER_ECC_BLOCK * 2;
                if let Some(ref ie) = self.index_extent {
                    ext_count += 1;
                    sectors += ie.sector_count;
                }
            } else {
                for obj in self.objects.values() {
                    if obj.ring == r {
                        ext_count += 1;
                        sectors += obj.extent.sector_count;
                        obj_count += 1;
                    }
                }
            }
            per_ring.push(RingStats {
                ring: r,
                extent_count: ext_count,
                allocated_sectors: sectors,
                allocated_bytes: sectors * DVD_SECTOR_BYTES,
                object_count: obj_count,
            });
        }

        let compaction_advice = self.optimizer.advise_compaction(
            fragmentation_ratio,
            allocated_sectors * DVD_SECTOR_BYTES,
            free_sectors * DVD_SECTOR_BYTES,
            free_fragments,
        );

        FragmentationReport {
            total_data_sectors,
            allocated_sectors,
            free_sectors,
            free_fragments,
            largest_contiguous_free_sectors: largest_free,
            fragmentation_ratio,
            per_ring,
            compaction_advice,
        }
    }
}

/// High-level Incremental Ring Storage Engine operating over any `OpticalBlockDevice`.
pub struct IncrementalRingEngine {
    pub superblock: RingSuperblock,
    pub index: RingIndex,
}

impl IncrementalRingEngine {
    /// Format a blank/virtual Restricted Overwrite device with Generation 0 A/B superblocks
    /// and an empty ring index.
    pub fn format_new(
        dev: &mut dyn OpticalBlockDevice,
        disc_id: &str,
        volume_label: &str,
    ) -> Result<Self> {
        let caps = dev.capabilities()?;
        if !caps.can_write_incrementally() {
            return Err(format!(
                "Device '{}' does not support incremental Restricted Overwrite mode ({})",
                caps.vendor_model,
                caps.recording_mode.as_str()
            )
            .into());
        }

        let mut index = RingIndex::new_empty(
            disc_id.to_string(),
            volume_label.to_string(),
            caps.total_sectors,
        );
        let index_bytes = index.to_json().to_compact_string().into_bytes();
        let index_ext = index
            .allocate_extent(
                RingKind::Metadata,
                index_bytes.len() as u64,
                0,
                AllocationZone::InnerLowSeek,
                &[],
            )
            .ok_or("Device too small for initial metadata ring")?;
        index.index_extent = Some(index_ext.clone());
        let final_index_bytes = index.to_json().to_compact_string().into_bytes();
        let index_sha = hash_bytes(&final_index_bytes);
        let padded_index = pad_to_ecc(&final_index_bytes);

        let sb = RingSuperblock {
            magic: SUPERBLOCK_MAGIC.into(),
            disc_id: disc_id.to_string(),
            volume_label: volume_label.to_string(),
            generation: 0,
            active_slot: 0,
            total_sectors: caps.total_sectors,
            index_lba: index_ext.start_lba,
            index_sectors: index_ext.sector_count,
            index_byte_len: final_index_bytes.len() as u64,
            index_sha256: index_sha,
            updated_at: now_unix(),
        };

        dev.lock_tray()?;
        let res = (|| -> Result<()> {
            let mut coal = WriteCoalescer::new();
            coal.queue_ecc_write(index_ext.start_lba, &padded_index)?;
            coal.flush_and_verify(dev)?;

            let mut sb_coal = WriteCoalescer::new();
            sb_coal.queue_ecc_write(SUPERBLOCK_A_LBA, &sb.encode_ecc_block())?;
            sb_coal.flush_and_verify(dev)?;
            Ok(())
        })();
        let _ = dev.unlock_tray();
        res?;

        Ok(Self {
            superblock: sb,
            index,
        })
    }

    /// Open and recover an incremental ring volume from an `OpticalBlockDevice`.
    /// Inspects BOTH Superblock Slot A and Slot B, validates superblock SHA-256 AND
    /// index extent SHA-256, and automatically recovers the highest intact generation
    /// (falling back seamlessly if the newest slot was corrupted or interrupted!).
    pub fn open_and_recover(dev: &mut dyn OpticalBlockDevice) -> Result<Self> {
        let mut candidates: Vec<(RingSuperblock, RingIndex)> = Vec::new();
        for slot_lba in [SUPERBLOCK_A_LBA, SUPERBLOCK_B_LBA] {
            if let Ok(sb_raw) = dev.read_sectors(slot_lba, SECTORS_PER_ECC_BLOCK) {
                if let Ok(sb) = RingSuperblock::decode_ecc_block(&sb_raw) {
                    if let Ok(idx_raw) = dev.read_sectors(sb.index_lba, sb.index_sectors) {
                        let len = sb.index_byte_len as usize;
                        if len <= idx_raw.len() {
                            let slice = &idx_raw[..len];
                            if hash_bytes(slice) == sb.index_sha256 {
                                if let Ok(text) = std::str::from_utf8(slice) {
                                    if let Ok(idx) = RingIndex::from_json_str(text) {
                                        candidates.push((sb, idx));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        candidates.sort_by_key(|(sb, _)| sb.generation);
        let (sb, index) = candidates
            .pop()
            .ok_or("No valid Scriptosyne ring superblock + index found on media")?;
        Ok(Self {
            superblock: sb,
            index,
        })
    }

    /// Incrementally commit pending changes from `overlay` onto `dev`:
    /// - Reuses all unchanged sectors and globally deduplicated objects (refcount++).
    /// - Allocates new noncontiguous extents for added/modified objects using the
    ///   adaptive optimizer's zone placement and compression effectiveness stats.
    /// - Coalesces writes, verifies every newly written block, and atomically flips
    ///   the alternate A/B superblock slot ONLY after all data and index blocks verify!
    pub fn commit_incremental(
        &mut self,
        dev: &mut dyn OpticalBlockDevice,
        overlay: &mut Overlay,
    ) -> Result<IncrementalCommitReport> {
        let caps = dev.capabilities()?;
        if !caps.can_write_incrementally() {
            return Err(format!(
                "Drive/media cannot write incrementally (mode={}); use full-disc fallback",
                caps.recording_mode.as_str()
            )
            .into());
        }
        if self.superblock.disc_id != overlay.state.disc_id {
            return Err(format!(
                "Disc identity mismatch: media has '{}', workspace has '{}'",
                self.superblock.disc_id, overlay.state.disc_id
            )
            .into());
        }

        // Work on a transactional clone of RingIndex so any mid-commit failure leaves
        // in-memory AND on-disc state completely consistent!
        let next_gen = self.superblock.generation + 1;
        let mut next_index = self.index.clone();
        next_index.generation = next_gen;

        // Reclaim extents deferred-freed in generations strictly older than current committed gen
        let reclaimed_sectors = next_index.reclaim_old_extents(self.superblock.generation);

        let merged = overlay.merged_entries();
        let mut coalescer = WriteCoalescer::new();
        let mut newly_reserved: Vec<RingExtent> = Vec::new();
        let mut dedup_reused = 0u64;
        let mut newly_written = 0u64;
        let mut logical_bytes_modified = 0u64;
        let mut total_refs = 0u64;

        // Track new refcounts for all objects referenced by merged entries
        let mut new_refcounts: BTreeMap<String, u64> = BTreeMap::new();
        for entry in merged.values() {
            if entry.kind == EntryKind::File {
                let sha = entry
                    .object_sha256
                    .as_ref()
                    .ok_or_else(|| format!("Entry {} missing object_sha256", entry.path))?;
                *new_refcounts.entry(sha.clone()).or_insert(0) += 1;
                total_refs += 1;
            }
        }

        // Track modified paths in optimizer telemetry
        for (path, staged) in &overlay.delta.staged {
            if staged.kind == EntryKind::File {
                if let StagedPayload::LocalBlob(_) = staged.payload {
                    next_index.optimizer.record_modify(path, staged.size);
                    logical_bytes_modified += staged.size;
                }
            }
        }

        // Allocate and encode ONLY objects not already present on media!
        let scratch = std::env::temp_dir().join(format!(
            "scs-ring-commit-{}-{}",
            std::process::id(),
            RING_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&scratch);
        private_dir(&scratch)?;

        let mut commit_metrics = WriteMetrics::default();

        let build_res = (|| -> Result<()> {
            for (sha, &rc) in &new_refcounts {
                if let Some(existing) = next_index.objects.get_mut(sha) {
                    // Global exact deduplication across rings — 0 physical bytes rewritten!
                    existing.refcount = rc;
                    dedup_reused += 1;
                    continue;
                }

                // New unique object: locate local blob
                let blob_path = overlay.blob_path(sha);
                if !blob_path.is_file() {
                    return Err(format!("Missing local staged blob for object {sha}").into());
                }
                let logical_size = fs::metadata(&blob_path)?.len();
                let sample_vpath = merged
                    .values()
                    .find(|e| e.object_sha256.as_deref() == Some(sha.as_str()))
                    .map(|e| e.path.clone())
                    .unwrap_or_else(|| sha.clone());

                let (ring_kind, payload_bytes_vec) = encode_object_for_ring(
                    &blob_path,
                    sha,
                    &sample_vpath,
                    &mut next_index.optimizer,
                    &scratch,
                )?;

                let zone = next_index.optimizer.choose_allocation_zone(&sample_vpath);
                let payload_len = payload_bytes_vec.len() as u64;
                let payload_sha = hash_bytes(&payload_bytes_vec);
                let padded = pad_to_ecc(&payload_bytes_vec);

                let ext = next_index
                    .allocate_extent(ring_kind, padded.len() as u64, next_gen, zone, &newly_reserved)
                    .ok_or("Optical disc full: insufficient unallocated capacity for new extent")?;

                coalescer.queue_ecc_write(ext.start_lba, &padded)?;
                newly_reserved.push(ext.clone());

                next_index.objects.insert(
                    sha.clone(),
                    RingObject {
                        logical_sha256: sha.clone(),
                        logical_size,
                        ring: ring_kind,
                        extent: ext,
                        payload_bytes: payload_len,
                        payload_sha256: payload_sha,
                        refcount: rc,
                    },
                );
                newly_written += 1;
            }

            // Decrement/free unreferenced objects via deferred epoch reclamation (ring contraction!)
            let old_hashes: Vec<String> = next_index.objects.keys().cloned().collect();
            for sha in old_hashes {
                if !new_refcounts.contains_key(&sha) {
                    if let Some(removed) = next_index.objects.remove(&sha) {
                        let mut freed = removed.extent;
                        freed.epoch = next_gen;
                        next_index.pending_reclaim.push(freed);
                    }
                }
            }

            // Schedule old index extent for deferred reclamation so previous superblock remains valid
            // until the new superblock is durably written!
            if let Some(mut old_idx_ext) = next_index.index_extent.take() {
                old_idx_ext.epoch = next_gen;
                next_index.pending_reclaim.push(old_idx_ext);
            }

            next_index.entries = merged;

            // Allocate new Metadata ring extent for the updated index (two-pass so index_extent is self-describing)
            let draft_bytes = next_index.to_json().to_compact_string().into_bytes();
            let idx_ext = next_index
                .allocate_extent(
                    RingKind::Metadata,
                    (draft_bytes.len() as u64).saturating_add(512),
                    next_gen,
                    AllocationZone::InnerLowSeek,
                    &newly_reserved,
                )
                .ok_or("Optical disc full: insufficient unallocated capacity for metadata ring")?;
            next_index.index_extent = Some(idx_ext.clone());
            let final_index_bytes = next_index.to_json().to_compact_string().into_bytes();
            if final_index_bytes.len() as u64 > idx_ext.byte_len() {
                return Err("Metadata index exceeded allocated extent".into());
            }
            let index_sha = hash_bytes(&final_index_bytes);
            let padded_index = pad_to_ecc(&final_index_bytes);
            coalescer.queue_ecc_write(idx_ext.start_lba, &padded_index)?;
            newly_reserved.push(idx_ext.clone());

            // Phase 1: Lock tray, flush coalesced object + index extents, sync, and readback-verify!
            dev.lock_tray()?;
            let write_res: Result<(WriteMetrics, RingSuperblock)> = (|| {
                let mut metrics = coalescer.flush_and_verify(dev)?;

                // Phase 2: Atomically write the inactive A/B superblock slot, sync, and verify!
                let (next_slot, next_slot_lba) = self.superblock.next_slot();
                let next_sb = RingSuperblock {
                    magic: SUPERBLOCK_MAGIC.into(),
                    disc_id: self.superblock.disc_id.clone(),
                    volume_label: self.superblock.volume_label.clone(),
                    generation: next_gen,
                    active_slot: next_slot,
                    total_sectors: self.superblock.total_sectors,
                    index_lba: idx_ext.start_lba,
                    index_sectors: idx_ext.sector_count,
                    index_byte_len: final_index_bytes.len() as u64,
                    index_sha256: index_sha,
                    updated_at: now_unix(),
                };
                let mut sb_coal = WriteCoalescer::new();
                sb_coal.queue_ecc_write(next_slot_lba, &next_sb.encode_ecc_block())?;
                let sb_m = sb_coal.flush_and_verify(dev)?;
                metrics.physical_write_ops += sb_m.physical_write_ops;
                metrics.physical_bytes_written += sb_m.physical_bytes_written;
                metrics.coalesced_runs += sb_m.coalesced_runs;
                Ok((metrics, next_sb))
            })();
            let _ = dev.unlock_tray();

            let (metrics, next_sb) = write_res?;
            commit_metrics = metrics.clone();

            let frag = next_index.fragmentation_report();
            next_index.optimizer.record_physical_commit(
                metrics.physical_write_ops,
                metrics.physical_bytes_written,
                dedup_reused,
                total_refs,
                frag.fragmentation_ratio,
            );

            self.superblock = next_sb;
            self.index = next_index;

            // Clear overlay delta and persist generation ONLY after verified superblock flip!
            overlay.finalize_incremental_commit(next_gen, self.index.entries.clone())?;
            Ok(())
        })();

        let _ = fs::remove_dir_all(&scratch);
        build_res?;

        let frag = self.index.fragmentation_report();
        let phys = commit_metrics.physical_bytes_written;
        let ops = commit_metrics.physical_write_ops;
        let wa = if logical_bytes_modified > 0 {
            phys as f64 / logical_bytes_modified as f64
        } else {
            0.0
        };

        Ok(IncrementalCommitReport {
            generation: next_gen,
            active_superblock_slot: self.superblock.active_slot,
            logical_bytes_modified,
            physical_bytes_rewritten: phys,
            physical_write_ops: ops,
            coalesced_runs: commit_metrics.coalesced_runs,
            write_amplification_ratio: wa,
            dedup_reused_objects: dedup_reused,
            newly_written_objects: newly_written,
            reclaimed_sectors,
            fragmentation: frag,
        })
    }

    /// Read and exactly reconstruct a single file from the optical block device,
    /// recording access frequency and simulated read latency in the adaptive optimizer.
    pub fn read_file(&mut self, dev: &mut dyn OpticalBlockDevice, vpath: &str) -> Result<Vec<u8>> {
        let norm = normalize_virtual_path(vpath)?;
        let entry = self
            .index
            .entries
            .get(&norm)
            .ok_or_else(|| format!("File not found in ring index: {norm}"))?
            .clone();
        if entry.kind != EntryKind::File {
            return Err(format!("Cannot read directory as file: {norm}").into());
        }
        let sha = entry
            .object_sha256
            .as_deref()
            .ok_or("Missing object_sha256")?;
        let obj = self
            .index
            .objects
            .get(sha)
            .ok_or_else(|| format!("Missing ring object {sha}"))?
            .clone();

        let t0 = std::time::Instant::now();
        let raw_sectors = dev.read_sectors(obj.extent.start_lba, obj.extent.sector_count)?;
        let elapsed_us = t0.elapsed().as_micros() as u64;

        let payload_len = obj.payload_bytes as usize;
        if payload_len > raw_sectors.len() {
            return Err("Corrupted object payload length".into());
        }
        let payload = &raw_sectors[..payload_len];
        if hash_bytes(payload) != obj.payload_sha256 {
            return Err(format!("Corrupted ring extent for {norm}: payload SHA-256 mismatch").into());
        }

        let reconstructed = decode_object_from_ring(obj.ring, payload, &obj.logical_sha256)?;
        if hash_bytes(&reconstructed) != obj.logical_sha256 {
            return Err(format!("Reconstruction SHA-256 mismatch for {norm}").into());
        }

        self.index.optimizer.record_access(&norm, elapsed_us.max(1));
        Ok(reconstructed)
    }

    /// Verify exact bit-perfect reconstruction of every file on the optical disc.
    pub fn verify_all(&mut self, dev: &mut dyn OpticalBlockDevice) -> Result<usize> {
        let paths: Vec<String> = self
            .index
            .entries
            .values()
            .filter(|e| e.kind == EntryKind::File)
            .map(|e| e.path.clone())
            .collect();
        for p in &paths {
            let _ = self.read_file(dev, p)?;
        }
        Ok(paths.len())
    }
}

fn encode_object_for_ring(
    blob_path: &Path,
    logical_sha256: &str,
    sample_vpath: &str,
    optimizer: &mut AdaptiveOptimizer,
    scratch: &Path,
) -> Result<(RingKind, Vec<u8>)> {
    let raw = fs::read(blob_path)?;
    let logical_size = raw.len() as u64;
    let sample = read_sample(blob_path)?;

    // 1. Reversible JPEG XL ring
    if is_jpeg_signature(&sample) {
        let dest_jxl = scratch.join(format!("{logical_sha256}.jxl"));
        if let JxlTranscodeOutcome::Transcoded { .. } =
            transcode_jpeg_verified(blob_path, logical_sha256, &dest_jxl, scratch)
        {
            let jxl_bytes = fs::read(&dest_jxl)?;
            optimizer.record_compression_sample(sample_vpath, logical_size, jxl_bytes.len() as u64);
            return Ok((RingKind::JpegXl, jxl_bytes));
        }
        // Fallback to Direct ring if cjxl absent or not smaller
        optimizer.record_compression_sample(sample_vpath, logical_size, logical_size);
        return Ok((RingKind::Direct, raw));
    }

    // 2. Direct ring for incompressible files or optimizer-detected incompressible extensions
    if is_incompressible(Path::new(sample_vpath), &sample)
        || optimizer.prefer_direct_storage(sample_vpath)
        || logical_size < 256
    {
        optimizer.record_compression_sample(sample_vpath, logical_size, logical_size);
        return Ok((RingKind::Direct, raw));
    }

    // 3. GeneralCompressed ring via DwarFS micro-pack (fallback to Direct if compressed >= raw)
    let pack_in = scratch.join(format!("pack-in-{logical_sha256}"));
    let pack_out = scratch.join(format!("pack-out-{logical_sha256}.dwarfs"));
    private_dir(&pack_in)?;
    fs::copy(blob_path, pack_in.join("payload"))?;
    let mk_res = run(Command::new("mkdwarfs")
        .args([
            "-l4",
            "-S20",
            "-B2",
            "-N2",
            "-C",
            "zstd:level=11",
            "--log-level",
            "error",
            "-i",
        ])
        .arg(&pack_in)
        .arg("-o")
        .arg(&pack_out));
    let _ = fs::remove_dir_all(&pack_in);

    if mk_res.is_ok() && pack_out.is_file() {
        let compressed = fs::read(&pack_out)?;
        let _ = fs::remove_file(&pack_out);
        optimizer.record_compression_sample(sample_vpath, logical_size, compressed.len() as u64);
        if (compressed.len() as u64) < logical_size {
            return Ok((RingKind::GeneralCompressed, compressed));
        }
    }

    optimizer.record_compression_sample(sample_vpath, logical_size, logical_size);
    Ok((RingKind::Direct, raw))
}

fn decode_object_from_ring(
    ring: RingKind,
    payload: &[u8],
    expected_logical_sha: &str,
) -> Result<Vec<u8>> {
    match ring {
        RingKind::Direct | RingKind::Metadata => Ok(payload.to_vec()),
        RingKind::JpegXl => {
            let tmp = std::env::temp_dir().join(format!(
                "scs-ring-jxl-{}-{}",
                std::process::id(),
                RING_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            private_dir(&tmp)?;
            let jxl_file = tmp.join("in.jxl");
            let jpg_file = tmp.join("out.jpg");
            fs::write(&jxl_file, payload)?;
            let res = decode_jxl_verified(&jxl_file, &jpg_file, expected_logical_sha)
                .and_then(|()| Ok(fs::read(&jpg_file)?));
            let _ = fs::remove_dir_all(&tmp);
            res
        }
        RingKind::GeneralCompressed => {
            let tmp = std::env::temp_dir().join(format!(
                "scs-ring-dwarfs-{}-{}",
                std::process::id(),
                RING_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            private_dir(&tmp)?;
            let img = tmp.join("pack.dwarfs");
            let out_dir = tmp.join("out");
            fs::write(&img, payload)?;
            let res = crate::extract(&img, &out_dir)
                .and_then(|()| Ok(fs::read(out_dir.join("payload"))?));
            let _ = fs::remove_dir_all(&tmp);
            res
        }
    }
}

fn pad_to_ecc(data: &[u8]) -> Vec<u8> {
    let aligned = bytes_to_aligned_sectors(data.len() as u64) * DVD_SECTOR_BYTES;
    let mut out = Vec::with_capacity(aligned as usize);
    out.extend_from_slice(data);
    out.resize(aligned as usize, 0);
    out
}

fn req_str(v: &JsonValue, key: &str) -> Result<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Missing string field '{key}'").into())
}

fn req_u64(v: &JsonValue, key: &str) -> Result<u64> {
    v.get(key)
        .and_then(|x| x.as_u64())
        .ok_or_else(|| format!("Missing uint field '{key}'").into())
}

#[allow(dead_code)]
fn _unused_helpers(_: &PathBuf, _: &BTreeSet<String>, _: Placement) {}
