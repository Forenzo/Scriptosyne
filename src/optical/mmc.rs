//! MMC-5/6 SCSI CDB builders, response parsers, and non-destructive optical drive
//! capability probing for macOS (IOKit / drutil) and Linux.
//!
//! Safety: This module NEVER bypasses OS protections and NEVER issues destructive
//! MMC commands (such as FORMAT UNIT or raw WRITE) without explicit authorization.

use crate::manifest::{DVD_ECC_BLOCK_BYTES, DVD_RW_8CM_CAPACITY_BYTES, DVD_SECTOR_BYTES};
use std::process::Command;

/// MMC-5/6 Profile numbers relevant to DVD-RW.
pub const PROFILE_DVD_RW_RESTRICTED_OVERWRITE: u16 = 0x0013;
pub const PROFILE_DVD_RW_SEQUENTIAL: u16 = 0x0014;
pub const FEATURE_RIGID_RESTRICTED_OVERWRITE: u16 = 0x002C;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRecordingMode {
    DvdRwRestrictedOverwrite,
    DvdRwSequential,
    ReadOnlyOrOther,
    NoMedia,
}

impl MediaRecordingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaRecordingMode::DvdRwRestrictedOverwrite => "dvd-rw-restricted-overwrite",
            MediaRecordingMode::DvdRwSequential => "dvd-rw-sequential",
            MediaRecordingMode::ReadOnlyOrOther => "read-only-or-other",
            MediaRecordingMode::NoMedia => "no-media",
        }
    }

    pub fn supports_incremental_overwrite(self) -> bool {
        matches!(self, MediaRecordingMode::DvdRwRestrictedOverwrite)
    }
}

#[derive(Debug, Clone)]
pub struct DriveCapabilities {
    pub vendor_model: String,
    pub device_path: String,
    pub media_present: bool,
    pub recording_mode: MediaRecordingMode,
    pub supports_restricted_overwrite_feature: bool,
    pub total_sectors: u64,
    pub sector_bytes: u64,
    pub ecc_block_sectors: u64,
    pub os_passthrough_available: bool,
    pub notes: String,
}

impl DriveCapabilities {
    pub fn capacity_bytes(&self) -> u64 {
        self.total_sectors * self.sector_bytes
    }

    pub fn can_write_incrementally(&self) -> bool {
        self.media_present
            && self.recording_mode.supports_incremental_overwrite()
            && self.supports_restricted_overwrite_feature
            && self.os_passthrough_available
    }
}

// ============================================================================
// Pure-Rust MMC-5/6 SCSI CDB Builders (ready for IOKit SCSITaskInterface / SG_IO)
// ============================================================================

/// Build a 6-byte SCSI INQUIRY (0x12) CDB.
pub fn cdb_inquiry(alloc_len: u8) -> [u8; 6] {
    [0x12, 0x00, 0x00, 0x00, alloc_len, 0x00]
}

/// Build a 6-byte SCSI TEST UNIT READY (0x00) CDB.
pub fn cdb_test_unit_ready() -> [u8; 6] {
    [0x00; 6]
}

/// Build a 10-byte MMC GET CONFIGURATION (0x46) CDB.
pub fn cdb_get_configuration(rt: u8, starting_feature: u16, alloc_len: u16) -> [u8; 10] {
    let f = starting_feature.to_be_bytes();
    let l = alloc_len.to_be_bytes();
    [0x46, rt & 0x03, f[0], f[1], 0x00, 0x00, 0x00, l[0], l[1], 0x00]
}

/// Build a 10-byte MMC READ DISC INFORMATION (0x51) CDB.
pub fn cdb_read_disc_information(alloc_len: u16) -> [u8; 10] {
    let l = alloc_len.to_be_bytes();
    [0x51, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, l[0], l[1], 0x00]
}

/// Build a 6-byte PREVENT ALLOW MEDIUM REMOVAL (0x1E) CDB.
pub fn cdb_prevent_allow_medium_removal(prevent: bool) -> [u8; 6] {
    [0x1E, 0x00, 0x00, 0x00, if prevent { 0x01 } else { 0x00 }, 0x00]
}

/// Build a 10-byte READ (10) (0x28) CDB.
pub fn cdb_read10(lba: u32, sector_count: u16) -> [u8; 10] {
    let a = lba.to_be_bytes();
    let n = sector_count.to_be_bytes();
    [0x28, 0x00, a[0], a[1], a[2], a[3], 0x00, n[0], n[1], 0x00]
}

/// Build a 10-byte WRITE (10) (0x2A) CDB, enforcing 16-sector (32 KiB) DVD-RW ECC alignment.
pub fn cdb_write10_ecc_aligned(lba: u32, sector_count: u16) -> Result<[u8; 10], String> {
    if lba % 16 != 0 || sector_count == 0 || sector_count % 16 != 0 {
        return Err(format!(
            "Misaligned DVD-RW WRITE(10): lba={lba}, sector_count={sector_count} (must be multiples of 16)"
        ));
    }
    let a = lba.to_be_bytes();
    let n = sector_count.to_be_bytes();
    Ok([0x2A, 0x00, a[0], a[1], a[2], a[3], 0x00, n[0], n[1], 0x00])
}

/// Build a 10-byte SYNCHRONIZE CACHE (0x35) CDB.
pub fn cdb_synchronize_cache() -> [u8; 10] {
    [0x35, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// Parse the 8-byte Feature Header + Feature Descriptors from a GET CONFIGURATION response.
pub fn parse_get_configuration(resp: &[u8]) -> (MediaRecordingMode, bool) {
    if resp.len() < 8 {
        return (MediaRecordingMode::NoMedia, false);
    }
    let current_profile = u16::from_be_bytes([resp[6], resp[7]]);
    let mode = match current_profile {
        0x0000 => MediaRecordingMode::NoMedia,
        PROFILE_DVD_RW_RESTRICTED_OVERWRITE => MediaRecordingMode::DvdRwRestrictedOverwrite,
        PROFILE_DVD_RW_SEQUENTIAL => MediaRecordingMode::DvdRwSequential,
        _ => MediaRecordingMode::ReadOnlyOrOther,
    };

    let mut has_rro = false;
    let mut off = 8;
    while off + 4 <= resp.len() {
        let code = u16::from_be_bytes([resp[off], resp[off + 1]]);
        let add_len = resp[off + 3] as usize;
        if code == FEATURE_RIGID_RESTRICTED_OVERWRITE {
            has_rro = true;
        }
        off += 4 + add_len;
    }
    (mode, has_rro)
}

/// Non-destructive OS-level drive capability probe.
/// On macOS: queries `drutil status` (read-only, never alters media or bypasses SIP).
/// On Linux: checks device presence and reports capabilities conservatively.
pub fn probe_host_optical_drive(device: Option<&str>) -> DriveCapabilities {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("drutil");
        cmd.arg("status");
        if let Some(d) = device {
            cmd.args(["-drive", d]);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let media_present = !text.contains("No Media Inserted");
                let recording_mode = if !media_present {
                    MediaRecordingMode::NoMedia
                } else if text.contains("Restricted Overwrite") {
                    MediaRecordingMode::DvdRwRestrictedOverwrite
                } else if text.contains("DVD-RW") {
                    MediaRecordingMode::DvdRwSequential
                } else {
                    MediaRecordingMode::ReadOnlyOrOther
                };
                let vendor_model = text
                    .lines()
                    .find(|l| l.contains("Vendor") || l.contains("Product") || l.contains("GP57"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| "macOS Optical Drive".into());
                return DriveCapabilities {
                    vendor_model,
                    device_path: device.unwrap_or("default-macos-optical").into(),
                    media_present,
                    recording_mode,
                    supports_restricted_overwrite_feature: text.contains("DVD-RW"),
                    total_sectors: DVD_RW_8CM_CAPACITY_BYTES / DVD_SECTOR_BYTES,
                    sector_bytes: DVD_SECTOR_BYTES,
                    ecc_block_sectors: DVD_ECC_BLOCK_BYTES / DVD_SECTOR_BYTES,
                    // Direct SCSITaskDeviceInterface passthrough requires authorized hardware
                    // validation on M2/macOS 27; falls back cleanly to drutil full-disc mode.
                    os_passthrough_available: false,
                    notes: "Probed non-destructively via macOS drutil. Full-disc rewriting is active; direct IOKit SCSITaskDeviceInterface incremental writing awaits authorized hardware validation on M2 / LG GP57EB40.".into(),
                };
            }
        }
    }

    let _ = Command::new("true");
    let dev = device.unwrap_or("/dev/sr0");
    let present = std::path::Path::new(dev).exists();
    DriveCapabilities {
        vendor_model: if present {
            "Host Optical Drive".into()
        } else {
            "No physical optical drive detected".into()
        },
        device_path: dev.into(),
        media_present: present,
        recording_mode: if present {
            MediaRecordingMode::DvdRwSequential
        } else {
            MediaRecordingMode::NoMedia
        },
        supports_restricted_overwrite_feature: false,
        total_sectors: DVD_RW_8CM_CAPACITY_BYTES / DVD_SECTOR_BYTES,
        sector_bytes: DVD_SECTOR_BYTES,
        ecc_block_sectors: DVD_ECC_BLOCK_BYTES / DVD_SECTOR_BYTES,
        os_passthrough_available: false,
        notes: "Use `--backend sim` (SimulatedOpticalBlockDevice) for development and testing without physical media, or full-disc rewriting on physical drives.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmc_cdb_alignment_and_config_parsing() {
        assert!(cdb_write10_ecc_aligned(64, 16).is_ok());
        assert!(cdb_write10_ecc_aligned(65, 16).is_err());
        assert!(cdb_write10_ecc_aligned(64, 8).is_err());

        // Mock GET CONFIGURATION response: Profile 0x0013 + Feature 0x002C
        let resp = [
            0x00, 0x00, 0x00, 0x0C, // data length
            0x00, 0x00, // reserved
            0x00, 0x13, // current profile = DVD-RW Restricted Overwrite
            0x00, 0x2C, // feature = Rigid Restricted Overwrite
            0x03, // current + persistent
            0x04, // additional length
            0x00, 0x00, 0x00, 0x00,
        ];
        let (mode, has_rro) = parse_get_configuration(&resp);
        assert_eq!(mode, MediaRecordingMode::DvdRwRestrictedOverwrite);
        assert!(has_rro);
    }
}
