//! Optical block device abstraction, write coalescing, and simulated 8 cm DVD-RW
//! block device with wear tracking, seek-latency modeling, and fault injection.

use crate::{
    manifest::{DVD_ECC_BLOCK_BYTES, DVD_RW_8CM_CAPACITY_BYTES, DVD_SECTOR_BYTES},
    optical::{
        incremental::SECTORS_PER_ECC_BLOCK,
        mmc::{DriveCapabilities, MediaRecordingMode},
    },
    sha256::hash_bytes,
    Result,
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// Maximum ECC blocks per coalesced physical write (4 * 32 KiB = 128 KiB,
/// conservative for USB 2.0 ATAPI bridges such as the LG GP57EB40).
pub const MAX_COALESCED_ECC_BLOCKS: u64 = 4;

#[derive(Debug, Clone, Default)]
pub struct WriteMetrics {
    pub physical_write_ops: u64,
    pub physical_bytes_written: u64,
    pub coalesced_runs: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ReadMetrics {
    pub read_ops: u64,
    pub bytes_read: u64,
    pub simulated_seek_us: u64,
}

/// Sector-level optical block device interface for incremental DVD-RW writing.
pub trait OpticalBlockDevice {
    fn capabilities(&self) -> Result<DriveCapabilities>;
    fn read_sectors(&mut self, start_lba: u64, sector_count: u64) -> Result<Vec<u8>>;
    fn write_ecc_aligned(&mut self, start_lba: u64, data: &[u8]) -> Result<WriteMetrics>;
    fn sync_cache(&mut self) -> Result<()>;
    fn lock_tray(&mut self) -> Result<()>;
    fn unlock_tray(&mut self) -> Result<()>;
    fn is_media_present(&self) -> bool;

    /// Read back newly written blocks and verify exact byte & SHA-256 identity.
    fn verify_written_range(&mut self, start_lba: u64, expected: &[u8]) -> Result<()> {
        if expected.len() as u64 % DVD_SECTOR_BYTES != 0 {
            return Err("verify_written_range expects sector-aligned buffer".into());
        }
        let sectors = expected.len() as u64 / DVD_SECTOR_BYTES;
        let actual = self.read_sectors(start_lba, sectors)?;
        if actual.len() != expected.len() || hash_bytes(&actual) != hash_bytes(expected) {
            return Err(format!(
                "Verification failed at LBA {start_lba} ({sectors} sectors): readback SHA-256 mismatch"
            )
            .into());
        }
        Ok(())
    }
}

/// Coalesces small/adjacent ECC-aligned writes into contiguous runs to minimize
/// physical recording operations and USB/SCSI command overhead.
#[derive(Debug, Default)]
pub struct WriteCoalescer {
    pending: BTreeMap<u64, Vec<u8>>, // start_lba -> ECC-aligned bytes
}

impl WriteCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage an ECC-aligned write. Splits into 32 KiB ECC blocks so overlapping or
    /// adjacent writes merge cleanly before hitting the optical drive.
    pub fn queue_ecc_write(&mut self, start_lba: u64, data: &[u8]) -> Result<()> {
        if start_lba % SECTORS_PER_ECC_BLOCK != 0
            || data.is_empty()
            || data.len() as u64 % DVD_ECC_BLOCK_BYTES != 0
        {
            return Err(format!(
                "WriteCoalescer requires 32 KiB ECC-aligned writes (got lba={start_lba}, len={})",
                data.len()
            )
            .into());
        }
        for (i, chunk) in data.chunks_exact(DVD_ECC_BLOCK_BYTES as usize).enumerate() {
            let lba = start_lba + (i as u64) * SECTORS_PER_ECC_BLOCK;
            self.pending.insert(lba, chunk.to_vec());
        }
        Ok(())
    }

    pub fn pending_block_count(&self) -> usize {
        self.pending.len()
    }

    /// Flush all queued writes in contiguous coalesced runs (up to `MAX_COALESCED_ECC_BLOCKS`
    /// per physical write), sync cache, and read-verify every written run.
    pub fn flush_and_verify(
        &mut self,
        dev: &mut dyn OpticalBlockDevice,
    ) -> Result<WriteMetrics> {
        let mut total = WriteMetrics::default();
        if self.pending.is_empty() {
            return Ok(total);
        }

        // Group contiguous 16-sector ECC blocks into runs
        let entries: Vec<(u64, Vec<u8>)> = std::mem::take(&mut self.pending).into_iter().collect();
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();

        for (lba, block) in entries {
            let can_merge = if let Some((run_start, run_buf)) = runs.last() {
                let run_blocks = run_buf.len() as u64 / DVD_ECC_BLOCK_BYTES;
                let next_expected_lba = run_start + run_blocks * SECTORS_PER_ECC_BLOCK;
                lba == next_expected_lba && run_blocks < MAX_COALESCED_ECC_BLOCKS
            } else {
                false
            };

            if can_merge {
                runs.last_mut().unwrap().1.extend_from_slice(&block);
            } else {
                runs.push((lba, block));
            }
        }

        for (run_lba, run_data) in &runs {
            let m = dev.write_ecc_aligned(*run_lba, run_data)?;
            total.physical_write_ops += m.physical_write_ops;
            total.physical_bytes_written += m.physical_bytes_written;
            total.coalesced_runs += 1;
        }

        dev.sync_cache()?;

        for (run_lba, run_data) in &runs {
            dev.verify_written_range(*run_lba, run_data)?;
        }

        Ok(total)
    }
}

/// File-backed simulated DVD-RW optical block device for development & testing
/// without physical media. Enforces 32 KiB ECC alignment, tracks per-ECC-block
/// wear and optical seek latency, and supports fault injection.
pub struct SimulatedOpticalBlockDevice {
    pub path: PathBuf,
    pub total_sectors: u64,
    pub recording_mode: MediaRecordingMode,
    pub media_present: bool,
    pub tray_locked: bool,
    pub head_lba: u64,
    pub total_write_ops: u64,
    pub total_physical_bytes_written: u64,
    pub read_metrics: ReadMetrics,
    pub ecc_write_counts: BTreeMap<u64, u64>,
    /// Optional fault injection: fail on the Nth upcoming write op (0 = fail immediately).
    pub fail_after_write_ops: Option<u64>,
    /// Optional fault injection: simulate unexpected media removal on next I/O.
    pub remove_media_on_next_write: bool,
}

impl SimulatedOpticalBlockDevice {
    pub fn create(path: PathBuf, capacity_bytes: u64) -> Result<Self> {
        let aligned_blocks = capacity_bytes / DVD_ECC_BLOCK_BYTES;
        let total_sectors = aligned_blocks * SECTORS_PER_ECC_BLOCK;
        let aligned_bytes = total_sectors * DVD_SECTOR_BYTES;
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        f.set_len(aligned_bytes)?;
        f.sync_all()?;
        Ok(Self {
            path,
            total_sectors,
            recording_mode: MediaRecordingMode::DvdRwRestrictedOverwrite,
            media_present: true,
            tray_locked: false,
            head_lba: 0,
            total_write_ops: 0,
            total_physical_bytes_written: 0,
            read_metrics: ReadMetrics::default(),
            ecc_write_counts: BTreeMap::new(),
            fail_after_write_ops: None,
            remove_media_on_next_write: false,
        })
    }

    pub fn open_existing(path: PathBuf) -> Result<Self> {
        let len = fs::metadata(&path)?.len();
        let total_sectors = len / DVD_SECTOR_BYTES;
        Ok(Self {
            path,
            total_sectors,
            recording_mode: MediaRecordingMode::DvdRwRestrictedOverwrite,
            media_present: true,
            tray_locked: false,
            head_lba: 0,
            total_write_ops: 0,
            total_physical_bytes_written: 0,
            read_metrics: ReadMetrics::default(),
            ecc_write_counts: BTreeMap::new(),
            fail_after_write_ops: None,
            remove_media_on_next_write: false,
        })
    }

    pub fn dvd_rw_8cm(path: PathBuf) -> Result<Self> {
        Self::create(path, DVD_RW_8CM_CAPACITY_BYTES)
    }

    /// Directly corrupt a single byte at `lba` + `byte_offset` for fault-injection testing.
    pub fn corrupt_byte(&self, lba: u64, byte_offset: u64) -> Result<()> {
        let mut f = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let pos = lba * DVD_SECTOR_BYTES + byte_offset;
        f.seek(SeekFrom::Start(pos))?;
        let mut b = [0u8; 1];
        f.read_exact(&mut b)?;
        b[0] ^= 0xFF;
        f.seek(SeekFrom::Start(pos))?;
        f.write_all(&b)?;
        f.sync_all()?;
        Ok(())
    }

    pub fn media_path(&self) -> &Path {
        &self.path
    }

    /// Simulate optical pickup seek latency (microseconds): ~120 ms full-stroke across 8 cm disc.
    fn account_seek(&mut self, target_lba: u64) {
        let delta = self.head_lba.abs_diff(target_lba);
        let full_stroke = self.total_sectors.max(1);
        let seek_us = if delta == 0 {
            100
        } else {
            500 + (delta * 120_000) / full_stroke
        };
        self.read_metrics.simulated_seek_us += seek_us;
        self.head_lba = target_lba;
    }
}

impl OpticalBlockDevice for SimulatedOpticalBlockDevice {
    fn capabilities(&self) -> Result<DriveCapabilities> {
        Ok(DriveCapabilities {
            vendor_model: "SIMULATED HL-DT-ST DVDRAM GP57EB40 (8cm DVD-RW)".into(),
            device_path: self.path.to_string_lossy().into_owned(),
            media_present: self.media_present,
            recording_mode: if self.media_present {
                self.recording_mode
            } else {
                MediaRecordingMode::NoMedia
            },
            supports_restricted_overwrite_feature: self.recording_mode
                == MediaRecordingMode::DvdRwRestrictedOverwrite,
            total_sectors: self.total_sectors,
            sector_bytes: DVD_SECTOR_BYTES,
            ecc_block_sectors: SECTORS_PER_ECC_BLOCK,
            os_passthrough_available: true,
            notes: "Simulated ECC-aligned DVD-RW optical block device".into(),
        })
    }

    fn read_sectors(&mut self, start_lba: u64, sector_count: u64) -> Result<Vec<u8>> {
        if !self.media_present {
            return Err("Optical media unexpectedly removed (read aborted)".into());
        }
        if start_lba + sector_count > self.total_sectors {
            return Err(format!(
                "Read out of bounds: lba={start_lba}, count={sector_count}, total={}",
                self.total_sectors
            )
            .into());
        }
        self.account_seek(start_lba);
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(start_lba * DVD_SECTOR_BYTES))?;
        let mut buf = vec![0u8; (sector_count * DVD_SECTOR_BYTES) as usize];
        f.read_exact(&mut buf)?;
        self.head_lba = start_lba + sector_count;
        self.read_metrics.read_ops += 1;
        self.read_metrics.bytes_read += buf.len() as u64;
        Ok(buf)
    }

    fn write_ecc_aligned(&mut self, start_lba: u64, data: &[u8]) -> Result<WriteMetrics> {
        if self.remove_media_on_next_write {
            self.media_present = false;
            self.remove_media_on_next_write = false;
        }
        if !self.media_present {
            return Err("Optical media unexpectedly removed (write aborted)".into());
        }
        if self.recording_mode != MediaRecordingMode::DvdRwRestrictedOverwrite {
            return Err(format!(
                "Media is in '{}' mode, not Restricted Overwrite; use full-disc fallback",
                self.recording_mode.as_str()
            )
            .into());
        }
        if start_lba % SECTORS_PER_ECC_BLOCK != 0
            || data.is_empty()
            || data.len() as u64 % DVD_ECC_BLOCK_BYTES != 0
        {
            return Err(format!(
                "Misaligned optical write rejected: lba={start_lba}, len={}",
                data.len()
            )
            .into());
        }
        let sector_count = data.len() as u64 / DVD_SECTOR_BYTES;
        if start_lba + sector_count > self.total_sectors {
            return Err(format!(
                "Write out of bounds: lba={start_lba}, sectors={sector_count}, total={}",
                self.total_sectors
            )
            .into());
        }

        if let Some(remaining) = self.fail_after_write_ops {
            if remaining == 0 {
                return Err("Simulated interrupted optical recording (write error)".into());
            }
            self.fail_after_write_ops = Some(remaining - 1);
        }

        let mut f = OpenOptions::new().read(true).write(true).open(&self.path)?;
        f.seek(SeekFrom::Start(start_lba * DVD_SECTOR_BYTES))?;
        f.write_all(data)?;

        let ecc_blocks = data.len() as u64 / DVD_ECC_BLOCK_BYTES;
        for b in 0..ecc_blocks {
            let block_lba = start_lba + b * SECTORS_PER_ECC_BLOCK;
            *self.ecc_write_counts.entry(block_lba).or_insert(0) += 1;
        }
        self.head_lba = start_lba + sector_count;
        self.total_write_ops += 1;
        self.total_physical_bytes_written += data.len() as u64;

        Ok(WriteMetrics {
            physical_write_ops: 1,
            physical_bytes_written: data.len() as u64,
            coalesced_runs: 1,
        })
    }

    fn sync_cache(&mut self) -> Result<()> {
        if !self.media_present {
            return Err("Optical media unexpectedly removed (sync_cache aborted)".into());
        }
        let f = OpenOptions::new().read(true).write(true).open(&self.path)?;
        f.sync_all()?;
        Ok(())
    }

    fn lock_tray(&mut self) -> Result<()> {
        self.tray_locked = true;
        Ok(())
    }

    fn unlock_tray(&mut self) -> Result<()> {
        self.tray_locked = false;
        Ok(())
    }

    fn is_media_present(&self) -> bool {
        self.media_present
    }
}
