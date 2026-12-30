//! Native physical optical media discovery and read-only target inspection.
//!
//! Identifies Scriptosyne media strictly by validated archive structure
//! (`SCRIPTOSYNE/disc.scs` + verified manifest), never merely by volume name.
//! Distinguishes physical optical discs, mounted ISO/UDF disc images,
//! standalone `.scs` archives, local workspaces, and simulated media.
//! Never creates a full decompressed copy or modifies the source when opening.

use crate::{
    json::JsonValue,
    manifest::try_read_manifest,
    overlay::Overlay,
    sha256::hash_bytes,
    Result,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub const DISC_ARCHIVE_REL_PATH: &str = "SCRIPTOSYNE/disc.scs";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSourceKind {
    PhysicalOpticalDisc,
    MountedDiscImage,
    StandaloneArchive,
    LocalWorkspace,
    SimulatedMedia,
}

impl MediaSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaSourceKind::PhysicalOpticalDisc => "physical_optical_disc",
            MediaSourceKind::MountedDiscImage => "mounted_disc_image",
            MediaSourceKind::StandaloneArchive => "standalone_archive",
            MediaSourceKind::LocalWorkspace => "local_workspace",
            MediaSourceKind::SimulatedMedia => "simulated_media",
        }
    }

    pub fn is_physical(self) -> bool {
        matches!(self, MediaSourceKind::PhysicalOpticalDisc)
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredMedia {
    pub id: String,
    pub source_kind: MediaSourceKind,
    pub volume_path: Option<PathBuf>,
    pub archive_path: Option<PathBuf>,
    pub workspace_path: Option<PathBuf>,
    pub device_node: Option<String>,
    pub disc_id: String,
    pub volume_label: String,
    pub format_version: u64,
    pub generation: u64,
    pub logical_bytes: u64,
    pub archive_bytes: u64,
    pub media_profile_name: String,
    pub physical_capacity_bytes: u64,
    pub recorded_session_bytes: Option<u64>,
    pub mounted_fs_capacity_bytes: Option<u64>,
}

impl DiscoveredMedia {
    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("id".into(), JsonValue::Str(self.id.clone()));
        m.insert(
            "source_kind".into(),
            JsonValue::Str(self.source_kind.as_str().into()),
        );
        m.insert(
            "is_physical".into(),
            JsonValue::Bool(self.source_kind.is_physical()),
        );
        opt_path(&mut m, "volume_path", &self.volume_path);
        opt_path(&mut m, "archive_path", &self.archive_path);
        opt_path(&mut m, "workspace_path", &self.workspace_path);
        opt_str(&mut m, "device_node", &self.device_node);
        m.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        m.insert(
            "volume_label".into(),
            JsonValue::Str(self.volume_label.clone()),
        );
        m.insert(
            "format_version".into(),
            JsonValue::Uint(self.format_version),
        );
        m.insert("generation".into(), JsonValue::Uint(self.generation));
        m.insert("logical_bytes".into(), JsonValue::Uint(self.logical_bytes));
        m.insert("archive_bytes".into(), JsonValue::Uint(self.archive_bytes));
        m.insert(
            "media_profile".into(),
            JsonValue::Str(self.media_profile_name.clone()),
        );
        m.insert(
            "physical_capacity_bytes".into(),
            JsonValue::Uint(self.physical_capacity_bytes),
        );
        opt_u64(&mut m, "recorded_session_bytes", self.recorded_session_bytes);
        opt_u64(
            &mut m,
            "mounted_fs_capacity_bytes",
            self.mounted_fs_capacity_bytes,
        );
        JsonValue::Object(m)
    }
}

/// Default OS mount roots where optical discs and mounted UDF/ISO images appear.
pub fn default_mount_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    {
        roots.push(PathBuf::from("/Volumes"));
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(user) = std::env::var("USER") {
            roots.push(PathBuf::from(format!("/media/{user}")));
            roots.push(PathBuf::from(format!("/run/media/{user}")));
        }
        roots.push(PathBuf::from("/media"));
        roots.push(PathBuf::from("/mnt"));
    }
    roots
}

/// Scan default OS mount points and local workspace directories without needing a daemon.
pub fn discover_default_media() -> Vec<DiscoveredMedia> {
    let mount_roots = default_mount_roots();
    let ws_root = Overlay::default_state_base();
    discover_in_roots(&mount_roots, &[ws_root])
}

/// Discover all Scriptosyne media under `mount_roots` and `workspace_roots`.
/// Supports multiple simultaneously connected discs without confusing their identities.
pub fn discover_in_roots(
    mount_roots: &[PathBuf],
    workspace_roots: &[PathBuf],
) -> Vec<DiscoveredMedia> {
    let mut found = Vec::new();

    for root in mount_roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for ent in entries.flatten() {
            let vol = ent.path();
            if !vol.is_dir() {
                continue;
            }
            let disc_archive = vol.join(DISC_ARCHIVE_REL_PATH);
            if !disc_archive.is_file() {
                continue;
            }
            if let Ok(mut item) = inspect_mounted_volume(&vol, &disc_archive) {
                // Classify physical optical vs mounted disk image when OS probe can tell
                classify_volume_backing(&vol, &mut item);
                found.push(item);
            }
        }
    }

    for ws_root in workspace_roots {
        let Ok(entries) = fs::read_dir(ws_root) else {
            continue;
        };
        for ent in entries.flatten() {
            let dir = ent.path();
            if dir.join("state.json").is_file() {
                if let Ok(item) = inspect_workspace(&dir) {
                    found.push(item);
                }
            }
        }
    }

    found
}

/// Open any existing Scriptosyne target read-only without extracting or modifying it:
/// - A standalone `.scs` archive file
/// - A mounted physical disc or ISO/UDF volume directory containing `SCRIPTOSYNE/disc.scs`
/// - An existing local Scriptosyne workspace directory containing `state.json`
pub fn inspect_open_target(path: &Path) -> Result<DiscoveredMedia> {
    if path.is_file() {
        return inspect_standalone_archive(path);
    }
    if path.is_dir() {
        let disc_archive = path.join(DISC_ARCHIVE_REL_PATH);
        if disc_archive.is_file() {
            let mut item = inspect_mounted_volume(path, &disc_archive)?;
            classify_volume_backing(path, &mut item);
            return Ok(item);
        }
        if path.join("state.json").is_file() {
            return inspect_workspace(path);
        }
    }
    Err(format!(
        "Target '{}' is not a valid Scriptosyne archive, optical disc volume, or workspace",
        path.display()
    )
    .into())
}

fn inspect_mounted_volume(vol: &Path, archive: &Path) -> Result<DiscoveredMedia> {
    let manifest = try_read_manifest(archive)?
        .ok_or("Not a valid Scriptosyne v2 disc archive (missing verified manifest)")?;
    let archive_bytes = fs::metadata(archive)?.len();
    let id_hash = &hash_bytes(vol.to_string_lossy().as_bytes())[..8];
    Ok(DiscoveredMedia {
        id: format!("vol:{}:g{}:{id_hash}", manifest.disc_id, manifest.generation),
        source_kind: MediaSourceKind::MountedDiscImage,
        volume_path: Some(vol.to_path_buf()),
        archive_path: Some(archive.to_path_buf()),
        workspace_path: None,
        device_node: None,
        disc_id: manifest.disc_id,
        volume_label: manifest.volume_label,
        format_version: manifest.format_version,
        generation: manifest.generation,
        logical_bytes: manifest.stats.logical_bytes,
        archive_bytes,
        media_profile_name: manifest.media.name,
        physical_capacity_bytes: manifest.media.capacity_bytes,
        recorded_session_bytes: None,
        mounted_fs_capacity_bytes: None,
    })
}

fn inspect_standalone_archive(archive: &Path) -> Result<DiscoveredMedia> {
    let abs = fs::canonicalize(archive)?;
    let manifest = try_read_manifest(&abs)?
        .ok_or("Not a valid Scriptosyne v2 archive (missing verified manifest)")?;
    let archive_bytes = fs::metadata(&abs)?.len();
    let id_hash = &hash_bytes(abs.to_string_lossy().as_bytes())[..8];
    Ok(DiscoveredMedia {
        id: format!("scs:{}:g{}:{id_hash}", manifest.disc_id, manifest.generation),
        source_kind: MediaSourceKind::StandaloneArchive,
        volume_path: None,
        archive_path: Some(abs),
        workspace_path: None,
        device_node: None,
        disc_id: manifest.disc_id,
        volume_label: manifest.volume_label,
        format_version: manifest.format_version,
        generation: manifest.generation,
        logical_bytes: manifest.stats.logical_bytes,
        archive_bytes,
        media_profile_name: manifest.media.name,
        physical_capacity_bytes: manifest.media.capacity_bytes,
        recorded_session_bytes: None,
        mounted_fs_capacity_bytes: None,
    })
}

fn inspect_workspace(ws_dir: &Path) -> Result<DiscoveredMedia> {
    let abs = fs::canonicalize(ws_dir)?;
    let ov = Overlay::open_existing(&abs)?;
    let id_hash = &hash_bytes(abs.to_string_lossy().as_bytes())[..8];
    Ok(DiscoveredMedia {
        id: format!(
            "ws:{}:g{}:{id_hash}",
            ov.state.disc_id, ov.state.base_generation
        ),
        source_kind: MediaSourceKind::LocalWorkspace,
        volume_path: None,
        archive_path: ov.state.base_archive_path.clone(),
        workspace_path: Some(abs),
        device_node: None,
        disc_id: ov.state.disc_id,
        volume_label: ov.state.volume_label,
        format_version: ov.base_manifest.format_version,
        generation: ov.state.base_generation,
        logical_bytes: ov.base_manifest.stats.logical_bytes,
        archive_bytes: ov.state.base_archive_size,
        media_profile_name: ov.state.media.name,
        physical_capacity_bytes: ov.state.media.capacity_bytes,
        recorded_session_bytes: None,
        mounted_fs_capacity_bytes: None,
    })
}

/// Non-destructively classify whether a mounted volume is backed by physical optical
/// hardware (e.g. USB DVD-RW on macOS `diskutil info`) vs a virtual/mounted image.
fn classify_volume_backing(vol: &Path, item: &mut DiscoveredMedia) {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("diskutil").arg("info").arg(vol).output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let is_optical = text.contains("Optical")
                    || text.contains("DVD")
                    || text.contains("CD-R")
                    || text.contains("CD-RW");
                let is_virtual = text.contains("Virtual") || text.contains("Disk Image");
                if is_optical && !is_virtual {
                    item.source_kind = MediaSourceKind::PhysicalOpticalDisc;
                } else {
                    item.source_kind = MediaSourceKind::MountedDiscImage;
                }
                for line in text.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix("Device Node:") {
                        item.device_node = Some(rest.trim().to_string());
                    } else if trimmed.starts_with("Disk Size:") {
                        item.recorded_session_bytes = parse_bytes_in_parens(trimmed);
                    } else if trimmed.starts_with("Volume Total Space:") {
                        item.mounted_fs_capacity_bytes = parse_bytes_in_parens(trimmed);
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (vol, item, Command::new("true"));
    }
}

#[allow(dead_code)]
fn parse_bytes_in_parens(line: &str) -> Option<u64> {
    let start = line.find('(')? + 1;
    let rest = &line[start..];
    let end = rest.find(" Bytes")?;
    rest[..end].trim().replace(',', "").parse::<u64>().ok()
}

fn opt_path(m: &mut BTreeMap<String, JsonValue>, k: &str, v: &Option<PathBuf>) {
    m.insert(
        k.into(),
        match v {
            Some(p) => JsonValue::Str(p.to_string_lossy().into_owned()),
            None => JsonValue::Null,
        },
    );
}

fn opt_str(m: &mut BTreeMap<String, JsonValue>, k: &str, v: &Option<String>) {
    m.insert(
        k.into(),
        match v {
            Some(s) => JsonValue::Str(s.clone()),
            None => JsonValue::Null,
        },
    );
}

fn opt_u64(m: &mut BTreeMap<String, JsonValue>, k: &str, v: Option<u64>) {
    m.insert(
        k.into(),
        match v {
            Some(n) => JsonValue::Uint(n),
            None => JsonValue::Null,
        },
    );
}
