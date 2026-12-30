//! Capacity reporting clearly distinguishing MEASURED values (from committed
//! archives) from ESTIMATED values (for uncommitted pending changes).

use crate::{
    classify::{is_incompressible, is_jpeg_signature, read_sample},
    json::JsonValue,
    manifest::{EntryKind, StorageMethod},
    overlay::Overlay,
};
use std::collections::{BTreeMap, BTreeSet};

/// Estimated optical container + standalone reader overhead (UDF/ISO 9660 descriptors
/// + optional macOS/Linux reader binary/metadata ~ 2 MiB conservative allowance).
pub const DEFAULT_READER_AND_DISC_OVERHEAD_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MeasuredCapacity {
    pub logical_bytes: u64,
    pub actual_compressed_archive_bytes: u64,
    pub dedup_saved_bytes: u64,
    pub jxl_saved_bytes: u64,
    pub metadata_bytes: u64,
    pub reader_and_disc_overhead_bytes: u64,
    pub physical_media_capacity_bytes: u64,
    pub remaining_physical_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct EstimatedPendingCapacity {
    pub has_pending_changes: bool,
    pub merged_logical_bytes: u64,
    pub estimated_dedup_saved_bytes: u64,
    pub estimated_jxl_saved_bytes: u64,
    pub estimated_metadata_bytes: u64,
    pub estimated_reader_and_disc_overhead_bytes: u64,
    pub estimated_commit_archive_bytes: u64,
    pub estimated_commit_disc_image_bytes: u64,
    pub estimated_remaining_physical_bytes: i64,
    pub fits_on_media: bool,
}

/// Observed physical & mounted filesystem metrics from the OS (e.g. macOS `diskutil info`).
/// Distinguishes total physical rewritable media capacity from a finalized UDF filesystem's
/// reported size and 0 free bytes so finalized DVD-RW discs are never misreported as exhausted.
#[derive(Debug, Clone, Default)]
pub struct PhysicalMediaObservation {
    /// Total physical media capacity if reliably known (e.g. 1,466,761,216 B for CMCW02 8 cm DVD-RW v2).
    /// None when capacity cannot be established reliably (reported as "unknown").
    pub total_physical_media_bytes: Option<u64>,
    /// Recorded session size reported by the drive/OS (e.g. 4,653,056 B after Gen 2 burn).
    pub recorded_session_bytes: Option<u64>,
    /// Mounted UDF/ISO filesystem capacity (e.g. 3,549,184 B).
    pub mounted_filesystem_capacity_bytes: Option<u64>,
    /// Mounted UDF/ISO filesystem free bytes (0 B on finalized read-only UDF).
    pub mounted_filesystem_free_bytes: Option<u64>,
    /// Immediately writable bytes under the current recording mode
    /// (0 B on finalized sequential DVD-RW until full rewrite; free extents on Restricted Overwrite).
    pub immediately_writable_current_mode_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct CapacityReport {
    pub disc_id: String,
    pub volume_label: String,
    pub media_name: String,
    pub generation: u64,
    pub measured: MeasuredCapacity,
    pub estimated: EstimatedPendingCapacity,
    pub optical: PhysicalMediaObservation,
}

impl CapacityReport {
    pub fn compute(overlay: &Overlay, reader_overhead_bytes: Option<u64>) -> Self {
        let reader_overhead = reader_overhead_bytes.unwrap_or(DEFAULT_READER_AND_DISC_OVERHEAD_BYTES);
        let media_cap = overlay.state.media.capacity_bytes;

        // 1. MEASURED metrics from committed base archive
        let base_stats = &overlay.base_manifest.stats;
        let actual_archive = overlay.state.base_archive_size;
        let committed_total_on_disc = if actual_archive > 0 {
            actual_archive.saturating_add(reader_overhead)
        } else {
            0
        };
        let measured = MeasuredCapacity {
            logical_bytes: base_stats.logical_bytes,
            actual_compressed_archive_bytes: actual_archive,
            dedup_saved_bytes: base_stats.dedup_saved_bytes,
            jxl_saved_bytes: base_stats.jxl_saved_bytes,
            metadata_bytes: base_stats.metadata_bytes,
            reader_and_disc_overhead_bytes: reader_overhead,
            physical_media_capacity_bytes: media_cap,
            remaining_physical_bytes: media_cap.saturating_sub(committed_total_on_disc),
        };

        // 2. ESTIMATED metrics for pending merged state
        let merged = overlay.merged_entries();
        let mut merged_logical = 0u64;
        let mut unique_logical = 0u64;
        let mut seen_hashes = BTreeSet::new();
        let mut est_payload_bytes = 0u64;
        let mut est_jxl_saved = 0u64;

        // Compute empirical DwarFS ratio from base archive if available, else conservative 0.55
        let base_dwarfs_ratio = if base_stats.dwarfs_input_bytes > 0 && actual_archive > 0 {
            let non_dwarfs = base_stats
                .jxl_encoded_bytes
                .saturating_add(base_stats.direct_bytes)
                .saturating_add(base_stats.metadata_bytes);
            let dwarfs_compressed = actual_archive.saturating_sub(non_dwarfs);
            (dwarfs_compressed as f64 / base_stats.dwarfs_input_bytes as f64).clamp(0.05, 1.0)
        } else {
            0.55
        };

        for entry in merged.values() {
            if entry.kind != EntryKind::File {
                continue;
            }
            merged_logical = merged_logical.saturating_add(entry.size);
            let Some(sha) = entry.object_sha256.as_deref() else {
                continue;
            };
            if !seen_hashes.insert(sha.to_string()) {
                continue;
            }
            unique_logical = unique_logical.saturating_add(entry.size);

            if let Some(base_obj) = overlay.base_manifest.objects.get(sha) {
                match base_obj.method {
                    StorageMethod::Jxl => {
                        est_payload_bytes = est_payload_bytes.saturating_add(base_obj.encoded_size);
                        est_jxl_saved = est_jxl_saved.saturating_add(
                            base_obj.logical_size.saturating_sub(base_obj.encoded_size),
                        );
                    }
                    StorageMethod::Direct => {
                        est_payload_bytes = est_payload_bytes.saturating_add(base_obj.encoded_size);
                    }
                    StorageMethod::Dwarfs => {
                        est_payload_bytes = est_payload_bytes
                            .saturating_add((base_obj.logical_size as f64 * base_dwarfs_ratio) as u64);
                    }
                }
            } else {
                // Newly staged blob — inspect cached JXL or sample header for honest estimate
                let cached_jxl = overlay.encoded_cache_dir().join(format!("{sha}.jxl"));
                if cached_jxl.is_file() {
                    if let Ok(m) = std::fs::metadata(&cached_jxl) {
                        let enc = m.len();
                        est_payload_bytes = est_payload_bytes.saturating_add(enc);
                        est_jxl_saved = est_jxl_saved.saturating_add(entry.size.saturating_sub(enc));
                        continue;
                    }
                }
                let blob = overlay.blob_path(sha);
                let sample = read_sample(&blob).unwrap_or_default();
                if is_jpeg_signature(&sample) {
                    // Typical lossless JPEG XL recompression saves ~20% on standard JPEGs
                    let est_jxl = (entry.size as f64 * 0.80) as u64;
                    est_payload_bytes = est_payload_bytes.saturating_add(est_jxl);
                    est_jxl_saved = est_jxl_saved.saturating_add(entry.size.saturating_sub(est_jxl));
                } else if is_incompressible(std::path::Path::new(&entry.path), &sample) {
                    est_payload_bytes = est_payload_bytes.saturating_add(entry.size);
                } else {
                    est_payload_bytes = est_payload_bytes
                        .saturating_add((entry.size as f64 * base_dwarfs_ratio) as u64);
                }
            }
        }

        let est_dedup_saved = merged_logical.saturating_sub(unique_logical);
        // Metadata estimate: ~240 bytes per entry + ~240 bytes per unique object + 16 KiB DwarFS header
        let est_metadata = ((merged.len() + seen_hashes.len()) as u64) * 240 + 16_384;
        let est_archive = if !overlay.has_pending_changes() && actual_archive > 0 {
            actual_archive
        } else {
            est_payload_bytes.saturating_add(est_metadata)
        };
        let est_disc_image = est_archive.saturating_add(reader_overhead);
        let est_remaining = media_cap as i64 - est_disc_image as i64;

        let estimated = EstimatedPendingCapacity {
            has_pending_changes: overlay.has_pending_changes(),
            merged_logical_bytes: merged_logical,
            estimated_dedup_saved_bytes: est_dedup_saved,
            estimated_jxl_saved_bytes: est_jxl_saved,
            estimated_metadata_bytes: est_metadata,
            estimated_reader_and_disc_overhead_bytes: reader_overhead,
            estimated_commit_archive_bytes: est_archive,
            estimated_commit_disc_image_bytes: est_disc_image,
            estimated_remaining_physical_bytes: est_remaining,
            fits_on_media: est_remaining >= 0,
        };

        let optical = PhysicalMediaObservation {
            total_physical_media_bytes: Some(media_cap),
            recorded_session_bytes: None,
            mounted_filesystem_capacity_bytes: None,
            mounted_filesystem_free_bytes: Some(0),
            immediately_writable_current_mode_bytes: Some(0),
        };

        Self {
            disc_id: overlay.state.disc_id.clone(),
            volume_label: overlay.state.volume_label.clone(),
            media_name: overlay.state.media.name.clone(),
            generation: overlay.state.base_generation,
            measured,
            estimated,
            optical,
        }
    }

    pub fn with_optical_observation(mut self, obs: PhysicalMediaObservation) -> Self {
        if let Some(phys) = obs.total_physical_media_bytes {
            self.measured.physical_media_capacity_bytes = phys;
            let used = if self.measured.actual_compressed_archive_bytes > 0 {
                self.measured
                    .actual_compressed_archive_bytes
                    .saturating_add(self.measured.reader_and_disc_overhead_bytes)
            } else {
                0
            };
            self.measured.remaining_physical_bytes = phys.saturating_sub(used);
            self.estimated.estimated_remaining_physical_bytes =
                phys as i64 - self.estimated.estimated_commit_disc_image_bytes as i64;
            self.estimated.fits_on_media = self.estimated.estimated_remaining_physical_bytes >= 0;
        }
        self.optical = obs;
        self
    }

    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Scriptosyne Capacity Report — {} ({})\n",
            self.volume_label, self.disc_id
        ));
        out.push_str(&format!(
            "Media: {} ({}) | Generation: {}\n\n",
            self.media_name,
            fmt_bytes(self.measured.physical_media_capacity_bytes),
            self.generation
        ));

        out.push_str("[MEASURED — Committed Archive]\n");
        out.push_str(&format!(
            "  Logical file sizes:              {}\n",
            fmt_bytes(self.measured.logical_bytes)
        ));
        out.push_str(&format!(
            "  Actual compressed consumption:   {}\n",
            fmt_bytes(self.measured.actual_compressed_archive_bytes)
        ));
        out.push_str(&format!(
            "  Deduplication savings:           {}\n",
            fmt_bytes(self.measured.dedup_saved_bytes)
        ));
        out.push_str(&format!(
            "  JPEG XL savings:                 {}\n",
            fmt_bytes(self.measured.jxl_saved_bytes)
        ));
        out.push_str(&format!(
            "  Metadata overhead:               {}\n",
            fmt_bytes(self.measured.metadata_bytes)
        ));
        out.push_str(&format!(
            "  Reader & disc format overhead:   {}\n",
            fmt_bytes(self.measured.reader_and_disc_overhead_bytes)
        ));
        out.push_str(&format!(
            "  Remaining physical capacity:     {}\n\n",
            fmt_bytes(self.measured.remaining_physical_bytes)
        ));

        out.push_str("[ESTIMATED — Pending Commit]\n");
        out.push_str(&format!(
            "  Pending changes present:         {}\n",
            if self.estimated.has_pending_changes { "yes" } else { "no" }
        ));
        out.push_str(&format!(
            "  Logical file sizes (merged):     {}\n",
            fmt_bytes(self.estimated.merged_logical_bytes)
        ));
        out.push_str(&format!(
            "  Estimated dedup savings:         {}\n",
            fmt_bytes(self.estimated.estimated_dedup_saved_bytes)
        ));
        out.push_str(&format!(
            "  Estimated JPEG XL savings:       {}\n",
            fmt_bytes(self.estimated.estimated_jxl_saved_bytes)
        ));
        out.push_str(&format!(
            "  Estimated metadata overhead:     {}\n",
            fmt_bytes(self.estimated.estimated_metadata_bytes)
        ));
        out.push_str(&format!(
            "  Estimated pending archive size:  {}\n",
            fmt_bytes(self.estimated.estimated_commit_archive_bytes)
        ));
        out.push_str(&format!(
            "  Estimated pending disc image:    {}\n",
            fmt_bytes(self.estimated.estimated_commit_disc_image_bytes)
        ));
        if self.estimated.estimated_remaining_physical_bytes >= 0 {
            out.push_str(&format!(
                "  Estimated remaining capacity:    {} (fits on media)\n",
                fmt_bytes(self.estimated.estimated_remaining_physical_bytes as u64)
            ));
        } else {
            out.push_str(&format!(
                "  Estimated overflow:              -{} (EXCEEDS MEDIA CAPACITY)\n",
                fmt_bytes((-self.estimated.estimated_remaining_physical_bytes) as u64)
            ));
        }
        out
    }

    pub fn to_json(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        root.insert(
            "volume_label".into(),
            JsonValue::Str(self.volume_label.clone()),
        );
        root.insert("media_name".into(), JsonValue::Str(self.media_name.clone()));
        root.insert("generation".into(), JsonValue::Uint(self.generation));

        let mut m = BTreeMap::new();
        m.insert(
            "logical_bytes".into(),
            JsonValue::Uint(self.measured.logical_bytes),
        );
        m.insert(
            "actual_compressed_archive_bytes".into(),
            JsonValue::Uint(self.measured.actual_compressed_archive_bytes),
        );
        m.insert(
            "dedup_saved_bytes".into(),
            JsonValue::Uint(self.measured.dedup_saved_bytes),
        );
        m.insert(
            "jxl_saved_bytes".into(),
            JsonValue::Uint(self.measured.jxl_saved_bytes),
        );
        m.insert(
            "metadata_bytes".into(),
            JsonValue::Uint(self.measured.metadata_bytes),
        );
        m.insert(
            "reader_and_disc_overhead_bytes".into(),
            JsonValue::Uint(self.measured.reader_and_disc_overhead_bytes),
        );
        m.insert(
            "physical_media_capacity_bytes".into(),
            JsonValue::Uint(self.measured.physical_media_capacity_bytes),
        );
        m.insert(
            "remaining_physical_bytes".into(),
            JsonValue::Uint(self.measured.remaining_physical_bytes),
        );
        root.insert("measured".into(), JsonValue::Object(m));

        let mut e = BTreeMap::new();
        e.insert(
            "has_pending_changes".into(),
            JsonValue::Bool(self.estimated.has_pending_changes),
        );
        e.insert(
            "merged_logical_bytes".into(),
            JsonValue::Uint(self.estimated.merged_logical_bytes),
        );
        e.insert(
            "estimated_dedup_saved_bytes".into(),
            JsonValue::Uint(self.estimated.estimated_dedup_saved_bytes),
        );
        e.insert(
            "estimated_jxl_saved_bytes".into(),
            JsonValue::Uint(self.estimated.estimated_jxl_saved_bytes),
        );
        e.insert(
            "estimated_metadata_bytes".into(),
            JsonValue::Uint(self.estimated.estimated_metadata_bytes),
        );
        e.insert(
            "estimated_reader_and_disc_overhead_bytes".into(),
            JsonValue::Uint(self.estimated.estimated_reader_and_disc_overhead_bytes),
        );
        e.insert(
            "estimated_commit_archive_bytes".into(),
            JsonValue::Uint(self.estimated.estimated_commit_archive_bytes),
        );
        e.insert(
            "estimated_commit_disc_image_bytes".into(),
            JsonValue::Uint(self.estimated.estimated_commit_disc_image_bytes),
        );
        e.insert(
            "estimated_remaining_physical_bytes".into(),
            JsonValue::Int(self.estimated.estimated_remaining_physical_bytes),
        );
        e.insert(
            "fits_on_media".into(),
            JsonValue::Bool(self.estimated.fits_on_media),
        );
        root.insert("estimated".into(), JsonValue::Object(e));

        let mut opt = BTreeMap::new();
        let put_opt = |m: &mut BTreeMap<String, JsonValue>, k: &str, v: Option<u64>| {
            m.insert(
                k.into(),
                match v {
                    Some(n) => JsonValue::Uint(n),
                    None => JsonValue::Null,
                },
            );
        };
        put_opt(
            &mut opt,
            "total_physical_media_bytes",
            self.optical.total_physical_media_bytes,
        );
        put_opt(
            &mut opt,
            "recorded_session_bytes",
            self.optical.recorded_session_bytes,
        );
        put_opt(
            &mut opt,
            "mounted_filesystem_capacity_bytes",
            self.optical.mounted_filesystem_capacity_bytes,
        );
        put_opt(
            &mut opt,
            "mounted_filesystem_free_bytes",
            self.optical.mounted_filesystem_free_bytes,
        );
        put_opt(
            &mut opt,
            "immediately_writable_current_mode_bytes",
            self.optical.immediately_writable_current_mode_bytes,
        );
        opt.insert(
            "remaining_usable_after_full_rewrite_bytes".into(),
            match self.optical.total_physical_media_bytes {
                Some(_) => JsonValue::Int(self.estimated.estimated_remaining_physical_bytes),
                None => JsonValue::Null,
            },
        );
        root.insert("optical".into(), JsonValue::Object(opt));
        JsonValue::Object(root)
    }
}

pub fn fmt_bytes(b: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let bf = b as f64;
    if bf >= GIB {
        format!("{:.2} GiB ({b} B)", bf / GIB)
    } else if bf >= MIB {
        format!("{:.2} MiB ({b} B)", bf / MIB)
    } else if bf >= KIB {
        format!("{:.2} KiB ({b} B)", bf / KIB)
    } else {
        format!("{b} B")
    }
}
