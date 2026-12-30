//! Intelligent AppleDouble (`._*`), `.DS_Store`, resource fork, and Finder metadata handling.
//!
//! Policies:
//! - `Preserve` (default): preserve all files including AppleDouble sidecars bit-for-bit.
//! - `Normalize`: preserve sidecar metadata in the manifest metadata layer rather than
//!   presenting internal `._*` sidecars as ordinary user documents.
//! - `ExcludeDisposable`: exclude `.DS_Store` and FinderInfo-only AppleDouble sidecars
//!   ONLY with explicit user authorization, while NEVER silently discarding non-empty
//!   resource forks!

use crate::Result;
use std::path::Path;

pub const APPLEDOUBLE_MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
const ENTRY_ID_RESOURCE_FORK: u32 = 2;
const ENTRY_ID_FINDER_INFO: u32 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataPolicy {
    Preserve,
    Normalize,
    ExcludeDisposable,
}

impl Default for MetadataPolicy {
    fn default() -> Self {
        MetadataPolicy::Preserve
    }
}

impl MetadataPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            MetadataPolicy::Preserve => "preserve",
            MetadataPolicy::Normalize => "normalize",
            MetadataPolicy::ExcludeDisposable => "exclude_disposable",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "preserve" => Ok(MetadataPolicy::Preserve),
            "normalize" => Ok(MetadataPolicy::Normalize),
            "exclude_disposable" | "exclude" => Ok(MetadataPolicy::ExcludeDisposable),
            other => Err(format!("Unknown metadata policy: {other}").into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleDoubleInfo {
    pub valid_header: bool,
    pub version: u32,
    pub entry_count: u16,
    pub has_finder_info: bool,
    pub resource_fork_len: u32,
}

impl AppleDoubleInfo {
    /// True if the AppleDouble file contains a meaningful non-empty resource fork.
    pub fn has_meaningful_resource_fork(&self) -> bool {
        self.resource_fork_len > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataDisposition {
    KeepAsVisibleFile,
    NormalizeToManifestSidecar,
    ExcludeDisposable,
}

pub fn is_apple_double_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.starts_with("._") && s.len() > 2)
        .unwrap_or(false)
}

pub fn is_ds_store_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s == ".DS_Store")
        .unwrap_or(false)
}

pub fn is_disposable_os_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| {
            matches!(
                s,
                ".Spotlight-V100" | ".fseventsd" | ".Trashes" | ".TemporaryItems" | "__MACOSX"
            )
        })
        .unwrap_or(false)
}

/// Inspect an AppleDouble file header (RFC 1740 / AppleDouble v2) to detect
/// FinderInfo and non-empty Resource Fork entries without discarding data blindly.
pub fn inspect_apple_double(bytes: &[u8]) -> AppleDoubleInfo {
    if bytes.len() < 26 || bytes[0..4] != APPLEDOUBLE_MAGIC {
        return AppleDoubleInfo {
            valid_header: false,
            version: 0,
            entry_count: 0,
            has_finder_info: false,
            resource_fork_len: 0,
        };
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let entry_count = u16::from_be_bytes([bytes[24], bytes[25]]);
    let mut has_finder_info = false;
    let mut resource_fork_len = 0u32;

    for i in 0..(entry_count as usize) {
        let off = 26 + i * 12;
        if off + 12 > bytes.len() {
            break;
        }
        let entry_id =
            u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        let entry_len = u32::from_be_bytes([
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]);
        if entry_id == ENTRY_ID_FINDER_INFO {
            has_finder_info = true;
        } else if entry_id == ENTRY_ID_RESOURCE_FORK {
            resource_fork_len = entry_len;
        }
    }

    AppleDoubleInfo {
        valid_header: true,
        version,
        entry_count,
        has_finder_info,
        resource_fork_len,
    }
}

/// Decide how to handle a file under the configured `MetadataPolicy`.
/// Never silently discards a non-empty resource fork!
pub fn decide_metadata_disposition(
    path: &Path,
    sample: &[u8],
    policy: MetadataPolicy,
) -> MetadataDisposition {
    let is_ds = is_ds_store_name(path);
    let is_ad = is_apple_double_name(path);

    if !is_ds && !is_ad {
        return MetadataDisposition::KeepAsVisibleFile;
    }

    match policy {
        MetadataPolicy::Preserve => MetadataDisposition::KeepAsVisibleFile,
        MetadataPolicy::Normalize => MetadataDisposition::NormalizeToManifestSidecar,
        MetadataPolicy::ExcludeDisposable => {
            if is_ds {
                return MetadataDisposition::ExcludeDisposable;
            }
            // For AppleDouble `._*`: ONLY exclude if it has a valid header AND NO resource fork!
            let info = inspect_apple_double(sample);
            if info.valid_header && !info.has_meaningful_resource_fork() {
                MetadataDisposition::ExcludeDisposable
            } else {
                // Non-empty resource fork or unrecognized payload: preserve faithfully!
                MetadataDisposition::KeepAsVisibleFile
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_apple_double(rsrc_len: u32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&APPLEDOUBLE_MAGIC);
        v.extend_from_slice(&0x0002_0000u32.to_be_bytes()); // version 2
        v.extend_from_slice(&[0u8; 16]); // filler
        v.extend_from_slice(&2u16.to_be_bytes()); // 2 entries
        // Entry 1: FinderInfo (id=9, offset=50, len=32)
        v.extend_from_slice(&ENTRY_ID_FINDER_INFO.to_be_bytes());
        v.extend_from_slice(&50u32.to_be_bytes());
        v.extend_from_slice(&32u32.to_be_bytes());
        // Entry 2: ResourceFork (id=2, offset=82, len=rsrc_len)
        v.extend_from_slice(&ENTRY_ID_RESOURCE_FORK.to_be_bytes());
        v.extend_from_slice(&82u32.to_be_bytes());
        v.extend_from_slice(&rsrc_len.to_be_bytes());
        v.resize(128, 0);
        v
    }

    #[test]
    fn apple_double_policies_protect_resource_forks() {
        let finder_only = make_apple_double(0);
        let with_rsrc = make_apple_double(512);
        let p = Path::new("Photographs/._BeltedRambaa-1.jpg");

        assert_eq!(
            decide_metadata_disposition(p, &finder_only, MetadataPolicy::Preserve),
            MetadataDisposition::KeepAsVisibleFile
        );
        assert_eq!(
            decide_metadata_disposition(p, &finder_only, MetadataPolicy::Normalize),
            MetadataDisposition::NormalizeToManifestSidecar
        );
        assert_eq!(
            decide_metadata_disposition(p, &finder_only, MetadataPolicy::ExcludeDisposable),
            MetadataDisposition::ExcludeDisposable
        );
        // Non-empty resource fork MUST NOT be discarded even under ExcludeDisposable!
        assert_eq!(
            decide_metadata_disposition(p, &with_rsrc, MetadataPolicy::ExcludeDisposable),
            MetadataDisposition::KeepAsVisibleFile
        );
    }
}
