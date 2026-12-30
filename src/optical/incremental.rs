//! Incremental optical writing primitives (DVD-RW Restricted Overwrite mode).
//!
//! This module defines ECC-block-aligned extent allocation, double-buffered A/B
//! superblock layout, and the `IncrementalOpticalBackend` trait so incremental
//! sector-level writing can replace full-disc rewriting in a future milestone
//! without changing the storage engine or overlay.
//!
//! NOTE: No experimental destructive MMC/SCSI commands are issued against
//! physical media in this milestone.

use crate::manifest::{DVD_ECC_BLOCK_BYTES, DVD_RW_8CM_CAPACITY_BYTES, DVD_SECTOR_BYTES};

/// Sectors per DVD-RW ECC block (16 * 2048 B = 32 KiB).
pub const SECTORS_PER_ECC_BLOCK: u64 = DVD_ECC_BLOCK_BYTES / DVD_SECTOR_BYTES;

/// Fixed LBA locations for ping-pong superblocks (aligned to 16-sector ECC boundaries).
pub const SUPERBLOCK_A_LBA: u64 = 16; // 32 KiB offset
pub const SUPERBLOCK_B_LBA: u64 = 32; // 64 KiB offset
pub const FIRST_DATA_EXTENT_LBA: u64 = 64; // 128 KiB offset

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorExtent {
    /// Starting 2048-byte LBA (always aligned to 16-sector / 32 KiB ECC boundary).
    pub start_lba: u64,
    /// Number of 2048-byte sectors (always a multiple of 16).
    pub sector_count: u64,
    /// Generation in which this extent was allocated (for epoch-based reclamation).
    pub epoch: u64,
}

impl SectorExtent {
    pub fn byte_offset(&self) -> u64 {
        self.start_lba * DVD_SECTOR_BYTES
    }

    pub fn byte_len(&self) -> u64 {
        self.sector_count * DVD_SECTOR_BYTES
    }

    pub fn end_lba(&self) -> u64 {
        self.start_lba + self.sector_count
    }

    pub fn is_ecc_aligned(&self) -> bool {
        self.start_lba % SECTORS_PER_ECC_BLOCK == 0
            && self.sector_count % SECTORS_PER_ECC_BLOCK == 0
    }
}

/// Round a byte length up to a whole number of 32 KiB DVD-RW ECC blocks (in 2048-byte sectors).
pub fn bytes_to_aligned_sectors(bytes: u64) -> u64 {
    if bytes == 0 {
        return SECTORS_PER_ECC_BLOCK;
    }
    let blocks = bytes.div_ceil(DVD_ECC_BLOCK_BYTES);
    blocks * SECTORS_PER_ECC_BLOCK
}

/// Double-buffered superblock slot for transactional metadata updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuperblockHeader {
    pub magic: [u8; 8], // b"SCSRO001"
    pub disc_id: String,
    pub generation: u64,
    pub manifest_extent: SectorExtent,
    pub manifest_sha256: String,
    pub active_slot: u8, // 0 = A, 1 = B
}

impl SuperblockHeader {
    pub fn next_slot_lba(&self) -> u64 {
        if self.active_slot == 0 {
            SUPERBLOCK_B_LBA
        } else {
            SUPERBLOCK_A_LBA
        }
    }
}

/// First-fit ECC-aligned extent allocator with deferred reclamation.
/// Freed extents from generation `g` are only eligible for reuse after generation `g + 1`
/// has been durably committed to the alternate superblock slot (crash-safe COW).
#[derive(Debug, Clone)]
pub struct ExtentAllocator {
    total_sectors: u64,
    allocated: Vec<SectorExtent>,
    reclaimable: Vec<SectorExtent>,
}

impl ExtentAllocator {
    pub fn new(media_capacity_bytes: u64) -> Self {
        let total_sectors = (media_capacity_bytes / DVD_ECC_BLOCK_BYTES) * SECTORS_PER_ECC_BLOCK;
        Self {
            total_sectors,
            allocated: Vec::new(),
            reclaimable: Vec::new(),
        }
    }

    pub fn for_dvd_rw_8cm() -> Self {
        Self::new(DVD_RW_8CM_CAPACITY_BYTES)
    }

    pub fn allocate(&mut self, bytes: u64, epoch: u64) -> Option<SectorExtent> {
        let need = bytes_to_aligned_sectors(bytes);
        self.allocated.sort_by_key(|e| e.start_lba);
        let mut cursor = FIRST_DATA_EXTENT_LBA;
        for ext in &self.allocated {
            if ext.start_lba >= cursor + need {
                let chosen = SectorExtent {
                    start_lba: cursor,
                    sector_count: need,
                    epoch,
                };
                self.allocated.push(chosen);
                return Some(chosen);
            }
            cursor = cursor.max(ext.end_lba());
        }
        if cursor + need <= self.total_sectors {
            let chosen = SectorExtent {
                start_lba: cursor,
                sector_count: need,
                epoch,
            };
            self.allocated.push(chosen);
            Some(chosen)
        } else {
            None
        }
    }

    /// Mark an extent as no longer referenced; it remains protected until the next
    /// superblock generation is committed.
    pub fn defer_free(&mut self, ext: SectorExtent) {
        self.reclaimable.push(ext);
    }

    /// Reclaim extents freed prior to `committed_epoch` once the new superblock is durable.
    pub fn reclaim_committed(&mut self, committed_epoch: u64) -> u64 {
        let mut freed_sectors = 0u64;
        let mut keep_reclaim = Vec::new();
        for ext in self.reclaimable.drain(..) {
            if ext.epoch < committed_epoch {
                if let Some(pos) = self
                    .allocated
                    .iter()
                    .position(|a| a.start_lba == ext.start_lba && a.sector_count == ext.sector_count)
                {
                    self.allocated.remove(pos);
                    freed_sectors += ext.sector_count;
                }
            } else {
                keep_reclaim.push(ext);
            }
        }
        self.reclaimable = keep_reclaim;
        freed_sectors
    }

    pub fn used_sectors(&self) -> u64 {
        self.allocated.iter().map(|e| e.sector_count).sum()
    }

    pub fn free_sectors(&self) -> u64 {
        self.total_sectors
            .saturating_sub(FIRST_DATA_EXTENT_LBA)
            .saturating_sub(self.used_sectors())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecc_aligned_allocation_and_epoch_reclamation() {
        let mut alloc = ExtentAllocator::for_dvd_rw_8cm();
        let e1 = alloc.allocate(10_000, 1).unwrap();
        assert!(e1.is_ecc_aligned());
        assert_eq!(e1.start_lba, FIRST_DATA_EXTENT_LBA);
        assert_eq!(e1.sector_count, SECTORS_PER_ECC_BLOCK);

        let e2 = alloc.allocate(70_000, 1).unwrap();
        assert!(e2.is_ecc_aligned());
        assert_eq!(e2.start_lba, FIRST_DATA_EXTENT_LBA + 16);
        assert_eq!(e2.sector_count, 48); // 3 * 32 KiB = 96 KiB

        alloc.defer_free(e1);
        // Not reclaimed until epoch 2 is committed
        assert_eq!(alloc.reclaim_committed(1), 0);
        assert_eq!(alloc.reclaim_committed(2), 16);
        // Next small allocation reuses e1's slot
        let e3 = alloc.allocate(4096, 2).unwrap();
        assert_eq!(e3.start_lba, FIRST_DATA_EXTENT_LBA);
    }
}
