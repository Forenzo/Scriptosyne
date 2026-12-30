//! Persistent writable staging layer (overlay) above an immutable Scriptosyne v2 archive.
//!
//! - Persists pending changes across application restarts and system reboots.
//! - Bound to a persistent `disc_id` so pending changes cannot be committed to the wrong disc.
//! - Never extracts the entire archive to read, rename, delete, or edit a single file.
//! - Uses a write-ahead log (`journal.jsonl`) and atomic file replacement for crash safety.

use crate::{
    classify::{
        categorize, normalize_virtual_path, read_sample, resolve_conflict, ImportMode,
    },
    json::{parse_json, JsonValue},
    manifest::{
        extract_logical_file_from_archive, now_unix, try_read_manifest, CompileFileSource,
        CompileInput, EntryKind, Manifest, MediaProfile, Placement, VisibleEntry,
    },
    private_dir,
    sha256::{hash_bytes, hash_file},
    Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
pub struct OverlayState {
    pub disc_id: String,
    pub volume_label: String,
    pub base_generation: u64,
    pub base_archive_path: Option<PathBuf>,
    pub base_archive_sha256: Option<String>,
    pub base_archive_size: u64,
    pub media: MediaProfile,
    pub created_at: u64,
    pub updated_at: u64,
    pub journal_seq: u64,
}

impl OverlayState {
    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        m.insert(
            "volume_label".into(),
            JsonValue::Str(self.volume_label.clone()),
        );
        m.insert(
            "base_generation".into(),
            JsonValue::Uint(self.base_generation),
        );
        match &self.base_archive_path {
            Some(p) => m.insert(
                "base_archive_path".into(),
                JsonValue::Str(p.to_string_lossy().into_owned()),
            ),
            None => m.insert("base_archive_path".into(), JsonValue::Null),
        };
        match &self.base_archive_sha256 {
            Some(h) => m.insert("base_archive_sha256".into(), JsonValue::Str(h.clone())),
            None => m.insert("base_archive_sha256".into(), JsonValue::Null),
        };
        m.insert(
            "base_archive_size".into(),
            JsonValue::Uint(self.base_archive_size),
        );
        m.insert("media".into(), self.media.to_json());
        m.insert("created_at".into(), JsonValue::Uint(self.created_at));
        m.insert("updated_at".into(), JsonValue::Uint(self.updated_at));
        m.insert("journal_seq".into(), JsonValue::Uint(self.journal_seq));
        JsonValue::Object(m)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let v = parse_json(s).map_err(|e| format!("Invalid overlay state JSON: {e}"))?;
        let disc_id = v
            .get("disc_id")
            .and_then(|x| x.as_str())
            .ok_or("Missing disc_id in overlay state")?
            .to_string();
        let volume_label = v
            .get("volume_label")
            .and_then(|x| x.as_str())
            .unwrap_or("Scriptosyne")
            .to_string();
        let media = match v.get("media") {
            Some(m) => MediaProfile::from_json(m)?,
            None => MediaProfile::dvd_rw_8cm(),
        };
        Ok(Self {
            disc_id,
            volume_label,
            base_generation: v
                .get("base_generation")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            base_archive_path: v
                .get("base_archive_path")
                .and_then(|x| x.as_str())
                .map(PathBuf::from),
            base_archive_sha256: v
                .get("base_archive_sha256")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            base_archive_size: v
                .get("base_archive_size")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            media,
            created_at: v.get("created_at").and_then(|x| x.as_u64()).unwrap_or(0),
            updated_at: v.get("updated_at").and_then(|x| x.as_u64()).unwrap_or(0),
            journal_seq: v.get("journal_seq").and_then(|x| x.as_u64()).unwrap_or(0),
        })
    }
}

/// Whether a staged file's bytes live in the overlay `blobs/` directory or are
/// still referenced directly from the base archive (e.g., metadata-only rename/move).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedPayload {
    None, // Directory
    LocalBlob(String), // SHA-256 of file inside `<state_dir>/blobs/<sha256>`
    BaseObject(String), // SHA-256 of object inside base archive (no extraction needed!)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedEntry {
    pub path: String,
    pub kind: EntryKind,
    pub payload: StagedPayload,
    pub size: u64,
    pub mtime: u64,
    pub placement: Placement,
}

impl StagedEntry {
    pub fn object_sha256(&self) -> Option<&str> {
        match &self.payload {
            StagedPayload::None => None,
            StagedPayload::LocalBlob(h) | StagedPayload::BaseObject(h) => Some(h.as_str()),
        }
    }

    pub fn to_visible(&self) -> VisibleEntry {
        VisibleEntry {
            path: self.path.clone(),
            kind: self.kind,
            object_sha256: self.object_sha256().map(|s| s.to_string()),
            size: self.size,
            mtime: self.mtime,
            placement: self.placement,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("path".into(), JsonValue::Str(self.path.clone()));
        m.insert("kind".into(), JsonValue::Str(self.kind.as_str().into()));
        match &self.payload {
            StagedPayload::None => {
                m.insert("payload_kind".into(), JsonValue::Str("none".into()));
                m.insert("sha256".into(), JsonValue::Null);
            }
            StagedPayload::LocalBlob(h) => {
                m.insert("payload_kind".into(), JsonValue::Str("local_blob".into()));
                m.insert("sha256".into(), JsonValue::Str(h.clone()));
            }
            StagedPayload::BaseObject(h) => {
                m.insert("payload_kind".into(), JsonValue::Str("base_object".into()));
                m.insert("sha256".into(), JsonValue::Str(h.clone()));
            }
        }
        m.insert("size".into(), JsonValue::Uint(self.size));
        m.insert("mtime".into(), JsonValue::Uint(self.mtime));
        m.insert(
            "placement".into(),
            JsonValue::Str(self.placement.as_str().into()),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self> {
        let path = v
            .get("path")
            .and_then(|x| x.as_str())
            .ok_or("Missing path in staged entry")?
            .to_string();
        let kind = EntryKind::from_str(
            v.get("kind")
                .and_then(|x| x.as_str())
                .ok_or("Missing kind in staged entry")?,
        )?;
        let payload_kind = v
            .get("payload_kind")
            .and_then(|x| x.as_str())
            .unwrap_or("none");
        let sha = v
            .get("sha256")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let payload = match payload_kind {
            "none" => StagedPayload::None,
            "local_blob" => StagedPayload::LocalBlob(sha.ok_or("Missing sha256 for local_blob")?),
            "base_object" => {
                StagedPayload::BaseObject(sha.ok_or("Missing sha256 for base_object")?)
            }
            other => return Err(format!("Unknown payload_kind: {other}").into()),
        };
        Ok(Self {
            path,
            kind,
            payload,
            size: v.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
            mtime: v.get("mtime").and_then(|x| x.as_u64()).unwrap_or(0),
            placement: Placement::from_str(
                v.get("placement")
                    .and_then(|x| x.as_str())
                    .unwrap_or("manual"),
            )?,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct OverlayDelta {
    pub staged: BTreeMap<String, StagedEntry>,
    pub deleted: BTreeSet<String>,
}

impl OverlayDelta {
    pub fn is_empty(&self) -> bool {
        self.staged.is_empty() && self.deleted.is_empty()
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        let staged_arr = self.staged.values().map(|e| e.to_json()).collect();
        let deleted_arr = self
            .deleted
            .iter()
            .map(|s| JsonValue::Str(s.clone()))
            .collect();
        m.insert("staged".into(), JsonValue::Array(staged_arr));
        m.insert("deleted".into(), JsonValue::Array(deleted_arr));
        JsonValue::Object(m)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let v = parse_json(s).map_err(|e| format!("Invalid overlay delta JSON: {e}"))?;
        let mut staged = BTreeMap::new();
        if let Some(arr) = v.get("staged").and_then(|x| x.as_array()) {
            for item in arr {
                let entry = StagedEntry::from_json(item)?;
                staged.insert(entry.path.clone(), entry);
            }
        }
        let mut deleted = BTreeSet::new();
        if let Some(arr) = v.get("deleted").and_then(|x| x.as_array()) {
            for item in arr {
                if let Some(p) = item.as_str() {
                    deleted.insert(p.to_string());
                }
            }
        }
        Ok(Self { staged, deleted })
    }
}

#[derive(Debug, Clone, Default)]
pub struct PendingSummary {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    pub metadata_moves: usize,
    pub staged_bytes: u64,
}

impl PendingSummary {
    pub fn total_changes(&self) -> usize {
        self.added + self.modified + self.deleted
    }
}

#[derive(Debug, Clone)]
pub struct ImportReport {
    pub imported_files: Vec<(PathBuf, String)>,
    pub created_dirs: usize,
    pub conflicts_renamed: usize,
}

pub struct Overlay {
    pub root: PathBuf,
    pub state: OverlayState,
    pub base_manifest: Manifest,
    pub delta: OverlayDelta,
}

impl Overlay {
    /// Default persistent state directory on macOS or Linux.
    pub fn default_state_base() -> PathBuf {
        if let Ok(custom) = std::env::var("SCRIPTOSYNE_STATE_DIR") {
            return PathBuf::from(custom);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        #[cfg(target_os = "macos")]
        {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Scriptosyne")
                .join("volumes")
        }
        #[cfg(not(target_os = "macos"))]
        {
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("scriptosyne")
                .join("volumes")
        }
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    pub fn encoded_cache_dir(&self) -> PathBuf {
        self.root.join("encoded_cache")
    }

    pub fn recovery_dir(&self) -> PathBuf {
        self.root.join("recovery")
    }

    pub fn tx_dir(&self) -> PathBuf {
        self.root.join("tx")
    }

    pub fn blob_path(&self, sha256: &str) -> PathBuf {
        self.blobs_dir().join(sha256)
    }

    /// Initialize a brand new persistent writable volume (generation 0, no base archive yet).
    pub fn init_new(state_dir: &Path, volume_label: &str, media: MediaProfile) -> Result<Self> {
        if state_dir.join("state.json").exists() {
            return Err(format!(
                "Workspace already initialized at {}",
                state_dir.display()
            )
            .into());
        }
        ensure_workspace_dirs(state_dir)?;
        let manifest = Manifest::new_empty(volume_label, media.clone());
        let state = OverlayState {
            disc_id: manifest.disc_id.clone(),
            volume_label: volume_label.to_string(),
            base_generation: 0,
            base_archive_path: None,
            base_archive_sha256: None,
            base_archive_size: 0,
            media,
            created_at: manifest.created_at,
            updated_at: manifest.updated_at,
            journal_seq: 0,
        };
        let mut overlay = Self {
            root: state_dir.to_path_buf(),
            state,
            base_manifest: manifest,
            delta: OverlayDelta::default(),
        };
        overlay.persist_all()?;
        overlay.append_journal("init_new", &overlay.state.disc_id.clone())?;
        Ok(overlay)
    }

    /// Attach or initialize a persistent writable overlay backed by an existing v2 `.scs` archive.
    /// If `state_dir` already exists, verifies `disc_id` matches so pending changes are never
    /// applied to the wrong disc!
    pub fn open_with_archive(state_dir: &Path, archive_path: &Path) -> Result<Self> {
        let abs_archive = fs::canonicalize(archive_path)?;
        let archive_manifest = try_read_manifest(&abs_archive)?
            .ok_or("Archive is not a Scriptosyne v2 archive (missing .scriptosyne/manifest.json)")?;
        let archive_sha = hash_file(&abs_archive)?;
        let archive_size = fs::metadata(&abs_archive)?.len();

        if state_dir.join("state.json").exists() {
            let mut existing = Self::open_existing(state_dir)?;
            if existing.state.disc_id != archive_manifest.disc_id {
                return Err(format!(
                    "Disc identity mismatch! Workspace is bound to '{}' but archive has '{}'. Refusing to mix discs.",
                    existing.state.disc_id, archive_manifest.disc_id
                )
                .into());
            }
            if existing.state.base_generation != archive_manifest.generation {
                return Err(format!(
                    "Archive generation mismatch! Workspace expects generation {} but archive is generation {}.",
                    existing.state.base_generation, archive_manifest.generation
                )
                .into());
            }
            existing.state.base_archive_path = Some(abs_archive);
            existing.state.base_archive_sha256 = Some(archive_sha);
            existing.state.base_archive_size = archive_size;
            existing.persist_state()?;
            return Ok(existing);
        }

        ensure_workspace_dirs(state_dir)?;
        let state = OverlayState {
            disc_id: archive_manifest.disc_id.clone(),
            volume_label: archive_manifest.volume_label.clone(),
            base_generation: archive_manifest.generation,
            base_archive_path: Some(abs_archive),
            base_archive_sha256: Some(archive_sha),
            base_archive_size: archive_size,
            media: archive_manifest.media.clone(),
            created_at: archive_manifest.created_at,
            updated_at: now_unix(),
            journal_seq: 0,
        };
        let mut overlay = Self {
            root: state_dir.to_path_buf(),
            state,
            base_manifest: archive_manifest,
            delta: OverlayDelta::default(),
        };
        overlay.persist_all()?;
        overlay.append_journal("attach_archive", &overlay.state.disc_id.clone())?;
        Ok(overlay)
    }

    /// Reopen an existing persistent overlay workspace across restarts/reboots.
    pub fn open_existing(state_dir: &Path) -> Result<Self> {
        let state_str = fs::read_to_string(state_dir.join("state.json")).map_err(|e| {
            format!(
                "Cannot open workspace state at {}: {e}",
                state_dir.display()
            )
        })?;
        let state = OverlayState::from_json_str(&state_str)?;
        let manifest_str = fs::read_to_string(state_dir.join("base_manifest.json"))?;
        let base_manifest = Manifest::from_json_str(&manifest_str)?;
        if state.disc_id != base_manifest.disc_id {
            return Err("Corrupted workspace: state.json disc_id != base_manifest.json disc_id".into());
        }
        let delta_path = state_dir.join("overlay.json");
        let delta = if delta_path.is_file() {
            OverlayDelta::from_json_str(&fs::read_to_string(&delta_path)?)?
        } else {
            OverlayDelta::default()
        };
        Ok(Self {
            root: state_dir.to_path_buf(),
            state,
            base_manifest,
            delta,
        })
    }

    /// Verify that a given archive matches this overlay's persistent disc identity.
    pub fn verify_disc_identity(&self, archive_path: &Path) -> Result<Manifest> {
        let m = try_read_manifest(archive_path)?
            .ok_or("Target archive is not a Scriptosyne v2 archive")?;
        if m.disc_id != self.state.disc_id {
            return Err(format!(
                "Disc identity mismatch: expected '{}', found '{}'",
                self.state.disc_id, m.disc_id
            )
            .into());
        }
        Ok(m)
    }

    pub fn has_pending_changes(&self) -> bool {
        !self.delta.is_empty()
    }

    pub fn pending_summary(&self) -> PendingSummary {
        let mut s = PendingSummary::default();
        for (path, entry) in &self.delta.staged {
            if self.base_manifest.entries.contains_key(path) {
                s.modified += 1;
            } else {
                s.added += 1;
            }
            match &entry.payload {
                StagedPayload::LocalBlob(_) => s.staged_bytes += entry.size,
                StagedPayload::BaseObject(_) => s.metadata_moves += 1,
                StagedPayload::None => {}
            }
        }
        for path in &self.delta.deleted {
            if !self.delta.staged.contains_key(path) {
                s.deleted += 1;
            }
        }
        s
    }

    /// Compute the full merged virtual directory tree (base minus tombstones plus staged).
    pub fn merged_entries(&self) -> BTreeMap<String, VisibleEntry> {
        let mut out = BTreeMap::new();
        for (path, entry) in &self.base_manifest.entries {
            if !self.delta.deleted.contains(path) {
                out.insert(path.clone(), entry.clone());
            }
        }
        for (path, staged) in &self.delta.staged {
            out.insert(path.clone(), staged.to_visible());
        }
        out
    }

    pub fn stat(&self, vpath: &str) -> Result<Option<VisibleEntry>> {
        let norm = normalize_virtual_path(vpath)?;
        if norm.is_empty() {
            return Ok(Some(VisibleEntry {
                path: String::new(),
                kind: EntryKind::Dir,
                object_sha256: None,
                size: 0,
                mtime: self.state.updated_at,
                placement: Placement::Preserved,
            }));
        }
        if let Some(staged) = self.delta.staged.get(&norm) {
            return Ok(Some(staged.to_visible()));
        }
        if self.delta.deleted.contains(&norm) {
            return Ok(None);
        }
        Ok(self.base_manifest.entries.get(&norm).cloned())
    }

    /// List direct children of `dir_vpath` (empty string for root).
    pub fn list_dir(&self, dir_vpath: &str) -> Result<Vec<VisibleEntry>> {
        let norm = normalize_virtual_path(dir_vpath)?;
        if !norm.is_empty() {
            match self.stat(&norm)? {
                Some(e) if e.kind == EntryKind::Dir => {}
                Some(_) => return Err(format!("Not a directory: {norm}").into()),
                None => return Err(format!("Directory not found: {norm}").into()),
            }
        }
        let merged = self.merged_entries();
        let prefix = if norm.is_empty() {
            String::new()
        } else {
            format!("{norm}/")
        };
        let mut children = Vec::new();
        for (path, entry) in merged {
            if let Some(rest) = path.strip_prefix(&prefix) {
                if !rest.is_empty() && !rest.contains('/') {
                    children.push(entry);
                }
            }
        }
        Ok(children)
    }

    /// Read a file's logical bytes without extracting the entire archive.
    pub fn read_file(&self, vpath: &str) -> Result<Vec<u8>> {
        let norm = normalize_virtual_path(vpath)?;
        if let Some(staged) = self.delta.staged.get(&norm) {
            if staged.kind != EntryKind::File {
                return Err(format!("Cannot read directory as file: {norm}").into());
            }
            return match &staged.payload {
                StagedPayload::LocalBlob(sha) => Ok(fs::read(self.blob_path(sha))?),
                StagedPayload::BaseObject(sha) => self.read_base_object_bytes(sha),
                StagedPayload::None => Err("Invalid file payload".into()),
            };
        }
        if self.delta.deleted.contains(&norm) {
            return Err(format!("File not found: {norm}").into());
        }
        let base_entry = self
            .base_manifest
            .entries
            .get(&norm)
            .ok_or_else(|| format!("File not found: {norm}"))?;
        if base_entry.kind != EntryKind::File {
            return Err(format!("Cannot read directory as file: {norm}").into());
        }
        let sha = base_entry
            .object_sha256
            .as_deref()
            .ok_or("Missing base object SHA-256")?;
        self.read_base_object_bytes(sha)
    }

    fn read_base_object_bytes(&self, object_sha: &str) -> Result<Vec<u8>> {
        // Check if we already cached this logical blob locally
        let local = self.blob_path(object_sha);
        if local.is_file() {
            return Ok(fs::read(&local)?);
        }
        let archive = self
            .state
            .base_archive_path
            .as_deref()
            .ok_or("Base archive path not configured for base object read")?;
        // Find any entry referencing this object_sha in base_manifest
        let vpath = self
            .base_manifest
            .entries
            .values()
            .find(|e| e.object_sha256.as_deref() == Some(object_sha))
            .map(|e| e.path.clone())
            .ok_or_else(|| format!("Base object {object_sha} not found in base manifest"))?;
        let tmp = self.root.join(format!(
            ".read-tmp-{}-{}",
            std::process::id(),
            &object_sha[..12.min(object_sha.len())]
        ));
        let res = extract_logical_file_from_archive(archive, &self.base_manifest, &vpath, &tmp);
        let bytes = match res {
            Ok(()) => fs::read(&tmp)?,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let _ = fs::remove_file(&tmp);
        Ok(bytes)
    }

    /// Ensure all ancestor directories exist in the merged view.
    fn ensure_parent_dirs(&mut self, norm_path: &str, placement: Placement) -> Result<()> {
        let mut cur = String::new();
        let parts: Vec<&str> = norm_path.split('/').collect();
        if parts.len() <= 1 {
            return Ok(());
        }
        for part in &parts[..parts.len() - 1] {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(part);
            match self.stat(&cur)? {
                Some(e) if e.kind == EntryKind::Dir => {}
                Some(_) => {
                    return Err(format!("Parent path is a file, not a directory: {cur}").into());
                }
                None => {
                    self.delta.deleted.remove(&cur);
                    self.delta.staged.insert(
                        cur.clone(),
                        StagedEntry {
                            path: cur.clone(),
                            kind: EntryKind::Dir,
                            payload: StagedPayload::None,
                            size: 0,
                            mtime: now_unix(),
                            placement,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    fn store_blob_bytes(&self, data: &[u8]) -> Result<String> {
        let sha = hash_bytes(data);
        let dest = self.blob_path(&sha);
        if dest.is_file() {
            return Ok(sha);
        }
        let tmp = self
            .blobs_dir()
            .join(format!(".tmp-{}-{}", std::process::id(), sha));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &dest)?;
        Ok(sha)
    }

    fn store_blob_file(&self, src: &Path) -> Result<(String, u64)> {
        let sha = hash_file(src)?;
        let size = fs::metadata(src)?.len();
        let dest = self.blob_path(&sha);
        if !dest.is_file() {
            let tmp = self
                .blobs_dir()
                .join(format!(".tmp-{}-{}", std::process::id(), sha));
            fs::copy(src, &tmp)?;
            fs::File::open(&tmp)?.sync_all()?;
            fs::rename(&tmp, &dest)?;
        }
        Ok((sha, size))
    }

    /// Create or replace a file in the persistent overlay.
    pub fn write_file(&mut self, vpath: &str, data: &[u8], placement: Placement) -> Result<()> {
        let norm = normalize_virtual_path(vpath)?;
        if norm.is_empty() {
            return Err("Cannot write to root directory".into());
        }
        if let Some(existing) = self.stat(&norm)? {
            if existing.kind == EntryKind::Dir {
                return Err(format!("Path is a directory: {norm}").into());
            }
        }
        self.ensure_parent_dirs(&norm, placement)?;
        let sha = self.store_blob_bytes(data)?;
        self.delta.deleted.remove(&norm);
        self.delta.staged.insert(
            norm.clone(),
            StagedEntry {
                path: norm.clone(),
                kind: EntryKind::File,
                payload: StagedPayload::LocalBlob(sha),
                size: data.len() as u64,
                mtime: now_unix(),
                placement,
            },
        );
        self.state.updated_at = now_unix();
        self.persist_delta_and_state()?;
        self.append_journal("write_file", &norm)?;
        Ok(())
    }

    /// Copy-on-write byte-range edit (used by FUSE `write` and CLI `edit`).
    /// Only extracts the single target file if it lives in the base archive.
    pub fn write_file_at(&mut self, vpath: &str, offset: u64, chunk: &[u8]) -> Result<usize> {
        let norm = normalize_virtual_path(vpath)?;
        let mut buf = match self.stat(&norm)? {
            Some(e) if e.kind == EntryKind::File => self.read_file(&norm)?,
            Some(_) => return Err(format!("Cannot write to directory: {norm}").into()),
            None => Vec::new(),
        };
        let end = (offset as usize)
            .checked_add(chunk.len())
            .ok_or("Write offset overflow")?;
        if end > buf.len() {
            buf.resize(end, 0);
        }
        buf[offset as usize..end].copy_from_slice(chunk);
        let placement = self
            .stat(&norm)?
            .map(|e| e.placement)
            .unwrap_or(Placement::Manual);
        self.write_file(&norm, &buf, placement)?;
        Ok(chunk.len())
    }

    /// Copy-on-write truncate (used by FUSE `truncate`).
    pub fn truncate_file(&mut self, vpath: &str, new_len: u64) -> Result<()> {
        let norm = normalize_virtual_path(vpath)?;
        let existing = self
            .stat(&norm)?
            .ok_or_else(|| format!("File not found: {norm}"))?;
        if existing.kind != EntryKind::File {
            return Err(format!("Cannot truncate directory: {norm}").into());
        }
        let mut buf = self.read_file(&norm)?;
        buf.resize(new_len as usize, 0);
        self.write_file(&norm, &buf, existing.placement)
    }

    /// Create a directory (and missing parents).
    pub fn mkdir(&mut self, vpath: &str, placement: Placement) -> Result<()> {
        let norm = normalize_virtual_path(vpath)?;
        if norm.is_empty() {
            return Ok(());
        }
        if let Some(existing) = self.stat(&norm)? {
            if existing.kind == EntryKind::Dir {
                return Ok(());
            }
            return Err(format!("File already exists at path: {norm}").into());
        }
        self.ensure_parent_dirs(&norm, placement)?;
        self.delta.deleted.remove(&norm);
        self.delta.staged.insert(
            norm.clone(),
            StagedEntry {
                path: norm.clone(),
                kind: EntryKind::Dir,
                payload: StagedPayload::None,
                size: 0,
                mtime: now_unix(),
                placement,
            },
        );
        self.state.updated_at = now_unix();
        self.persist_delta_and_state()?;
        self.append_journal("mkdir", &norm)?;
        Ok(())
    }

    /// Rename or move a file or directory tree.
    /// For unmodified base archive files, performs a metadata-only move without extraction!
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let src = normalize_virtual_path(from)?;
        let dst = normalize_virtual_path(to)?;
        if src.is_empty() || dst.is_empty() {
            return Err("Cannot rename root directory".into());
        }
        if src == dst {
            return Ok(());
        }
        let src_entry = self
            .stat(&src)?
            .ok_or_else(|| format!("Source path not found: {src}"))?;
        if src_entry.kind == EntryKind::Dir && dst.starts_with(&format!("{src}/")) {
            return Err("Cannot move a directory inside itself".into());
        }
        if self.stat(&dst)?.is_some() {
            return Err(format!("Destination already exists: {dst}").into());
        }

        self.ensure_parent_dirs(&dst, Placement::Manual)?;

        let merged = self.merged_entries();
        let src_prefix = format!("{src}/");
        let mut to_move: Vec<(String, VisibleEntry)> = Vec::new();
        for (path, entry) in merged {
            if path == src || path.starts_with(&src_prefix) {
                to_move.push((path, entry));
            }
        }

        for (old_path, entry) in to_move {
            let new_path = if old_path == src {
                dst.clone()
            } else {
                format!("{dst}/{}", &old_path[src_prefix.len()..])
            };

            let payload = if let Some(staged) = self.delta.staged.remove(&old_path) {
                staged.payload
            } else {
                match entry.kind {
                    EntryKind::Dir => StagedPayload::None,
                    EntryKind::File => StagedPayload::BaseObject(
                        entry
                            .object_sha256
                            .clone()
                            .ok_or("Missing base object hash on rename")?,
                    ),
                }
            };

            if self.base_manifest.entries.contains_key(&old_path) {
                self.delta.deleted.insert(old_path);
            }
            self.delta.deleted.remove(&new_path);
            self.delta.staged.insert(
                new_path.clone(),
                StagedEntry {
                    path: new_path,
                    kind: entry.kind,
                    payload,
                    size: entry.size,
                    mtime: now_unix(),
                    // Moving/renaming explicitly marks placement as Manual so automatic
                    // organization never relocates it unexpectedly.
                    placement: Placement::Manual,
                },
            );
        }

        self.state.updated_at = now_unix();
        self.persist_delta_and_state()?;
        self.append_journal("rename", &format!("{src} -> {dst}"))?;
        Ok(())
    }

    /// Delete a file or directory (requires `recursive = true` for non-empty directories).
    pub fn delete(&mut self, vpath: &str, recursive: bool) -> Result<()> {
        let norm = normalize_virtual_path(vpath)?;
        if norm.is_empty() {
            return Err("Cannot delete root directory".into());
        }
        let entry = self
            .stat(&norm)?
            .ok_or_else(|| format!("Path not found: {norm}"))?;

        let merged = self.merged_entries();
        let prefix = format!("{norm}/");
        let descendants: Vec<String> = merged
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();

        if entry.kind == EntryKind::Dir && !descendants.is_empty() && !recursive {
            return Err(format!("Directory is not empty: {norm}").into());
        }

        for p in std::iter::once(norm.clone()).chain(descendants) {
            self.delta.staged.remove(&p);
            if self.base_manifest.entries.contains_key(&p) {
                self.delta.deleted.insert(p);
            }
        }

        self.state.updated_at = now_unix();
        self.persist_delta_and_state()?;
        self.append_journal("delete", &norm)?;
        Ok(())
    }

    /// Import a single file or entire directory tree using one of the 3 import modes:
    /// - `ImportMode::Auto`: automatic category folders (`Photographs`, `Documents`, `Software`, `Music`, `Videos`, `Other`)
    /// - `ImportMode::Preserve`: preserve original directory structure
    /// - `ImportMode::Manual`: import into `manual_folder`
    ///
    /// Never silently overwrites conflicting filenames and never relocates existing manually placed files.
    pub fn import_path(
        &mut self,
        host_src: &Path,
        mode: ImportMode,
        manual_folder: Option<&str>,
    ) -> Result<ImportReport> {
        let meta = fs::symlink_metadata(host_src)?;
        if meta.file_type().is_symlink() {
            return Err(format!("Symlinks are not supported: {}", host_src.display()).into());
        }
        let manual_prefix = match mode {
            ImportMode::Manual => {
                let f = manual_folder.ok_or("Manual import mode requires a destination folder")?;
                let norm = normalize_virtual_path(f)?;
                if !norm.is_empty() {
                    self.mkdir(&norm, Placement::Manual)?;
                }
                norm
            }
            _ => String::new(),
        };

        let mut existing_paths: BTreeSet<String> = self.merged_entries().keys().cloned().collect();
        let mut report = ImportReport {
            imported_files: Vec::new(),
            created_dirs: 0,
            conflicts_renamed: 0,
        };

        if meta.is_file() {
            self.import_single_file(
                host_src,
                host_src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or("Invalid UTF-8 filename")?,
                mode,
                &manual_prefix,
                &mut existing_paths,
                &mut report,
            )?;
        } else if meta.is_dir() {
            let root_name = host_src
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("imported")
                .to_string();
            self.walk_and_import(
                host_src,
                host_src,
                &root_name,
                mode,
                &manual_prefix,
                &mut existing_paths,
                &mut report,
            )?;
        } else {
            return Err(format!("Unsupported special file: {}", host_src.display()).into());
        }

        self.state.updated_at = now_unix();
        self.persist_delta_and_state()?;
        self.append_journal(
            "import",
            &format!(
                "mode={} files={}",
                mode.as_str(),
                report.imported_files.len()
            ),
        )?;
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_and_import(
        &mut self,
        base_root: &Path,
        current_dir: &Path,
        root_name: &str,
        mode: ImportMode,
        manual_prefix: &str,
        existing_paths: &mut BTreeSet<String>,
        report: &mut ImportReport,
    ) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(current_dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                return Err(format!("Symlinks are not supported: {}", path.display()).into());
            }
            let rel = path
                .strip_prefix(base_root)
                .map_err(|_| "Relative path strip failed")?;
            let rel_str = rel
                .to_str()
                .ok_or("Invalid UTF-8 path during import")?
                .replace('\\', "/");

            if ft.is_dir() {
                if mode == ImportMode::Preserve || mode == ImportMode::Manual {
                    let dir_vpath = match mode {
                        ImportMode::Preserve => normalize_virtual_path(&format!("{root_name}/{rel_str}"))?,
                        ImportMode::Manual => {
                            if manual_prefix.is_empty() {
                                normalize_virtual_path(&format!("{root_name}/{rel_str}"))?
                            } else {
                                normalize_virtual_path(&format!("{manual_prefix}/{root_name}/{rel_str}"))?
                            }
                        }
                        ImportMode::Auto => unreachable!(),
                    };
                    if !existing_paths.contains(&dir_vpath) {
                        self.ensure_parent_dirs(&dir_vpath, Placement::Preserved)?;
                        self.delta.deleted.remove(&dir_vpath);
                        self.delta.staged.insert(
                            dir_vpath.clone(),
                            StagedEntry {
                                path: dir_vpath.clone(),
                                kind: EntryKind::Dir,
                                payload: StagedPayload::None,
                                size: 0,
                                mtime: now_unix(),
                                placement: if mode == ImportMode::Manual {
                                    Placement::Manual
                                } else {
                                    Placement::Preserved
                                },
                            },
                        );
                        existing_paths.insert(dir_vpath);
                        report.created_dirs += 1;
                    }
                }
                self.walk_and_import(
                    base_root,
                    &path,
                    root_name,
                    mode,
                    manual_prefix,
                    existing_paths,
                    report,
                )?;
            } else if ft.is_file() {
                let rel_for_mode = match mode {
                    ImportMode::Auto => path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or("Invalid UTF-8 filename")?
                        .to_string(),
                    ImportMode::Preserve | ImportMode::Manual => format!("{root_name}/{rel_str}"),
                };
                self.import_single_file(
                    &path,
                    &rel_for_mode,
                    mode,
                    manual_prefix,
                    existing_paths,
                    report,
                )?;
            } else {
                return Err(format!("Unsupported special file: {}", path.display()).into());
            }
        }
        Ok(())
    }

    fn import_single_file(
        &mut self,
        src_file: &Path,
        rel_name: &str,
        mode: ImportMode,
        manual_prefix: &str,
        existing_paths: &mut BTreeSet<String>,
        report: &mut ImportReport,
    ) -> Result<()> {
        let (desired, placement) = match mode {
            ImportMode::Auto => {
                let sample = read_sample(src_file)?;
                let cat = categorize(src_file, &sample);
                let fname = Path::new(rel_name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(rel_name);
                (
                    normalize_virtual_path(&format!("{}/{fname}", cat.folder_name()))?,
                    Placement::Auto,
                )
            }
            ImportMode::Preserve => (normalize_virtual_path(rel_name)?, Placement::Preserved),
            ImportMode::Manual => {
                let raw = if manual_prefix.is_empty() {
                    rel_name.to_string()
                } else {
                    format!("{manual_prefix}/{rel_name}")
                };
                (normalize_virtual_path(&raw)?, Placement::Manual)
            }
        };

        let resolved = resolve_conflict(&desired, existing_paths);
        if resolved != desired {
            report.conflicts_renamed += 1;
        }
        self.ensure_parent_dirs(&resolved, placement)?;
        let (sha, size) = self.store_blob_file(src_file)?;
        self.delta.deleted.remove(&resolved);
        self.delta.staged.insert(
            resolved.clone(),
            StagedEntry {
                path: resolved.clone(),
                kind: EntryKind::File,
                payload: StagedPayload::LocalBlob(sha),
                size,
                mtime: now_unix(),
                placement,
            },
        );
        existing_paths.insert(resolved.clone());
        report
            .imported_files
            .push((src_file.to_path_buf(), resolved));
        Ok(())
    }

    /// Build `CompileInput` for the next generation archive, reusing existing encoded objects
    /// from the base archive wherever possible.
    pub fn build_compile_input(&self) -> Result<CompileInput> {
        let merged = self.merged_entries();
        let mut sources: BTreeMap<String, CompileFileSource> = BTreeMap::new();

        for (path, entry) in &merged {
            if entry.kind != EntryKind::File {
                continue;
            }
            let sha = entry
                .object_sha256
                .as_ref()
                .ok_or_else(|| format!("Entry {path} missing object_sha256"))?;
            if sources.contains_key(sha) {
                continue;
            }
            // Prefer reusing already-encoded object from base archive if present!
            if let (Some(base_archive), Some(existing_rec)) = (
                self.state.base_archive_path.as_ref(),
                self.base_manifest.objects.get(sha),
            ) {
                if base_archive.is_file() {
                    sources.insert(
                        sha.clone(),
                        CompileFileSource::ExistingArchive {
                            archive_path: base_archive.clone(),
                            existing_record: existing_rec.clone(),
                        },
                    );
                    continue;
                }
            }
            // Otherwise use local blob in overlay
            let local_blob = self.blob_path(sha);
            if local_blob.is_file() {
                sources.insert(sha.clone(), CompileFileSource::LocalFile(local_blob));
            } else {
                return Err(format!(
                    "Missing data source for object {sha} (referenced by {path})"
                )
                .into());
            }
        }

        Ok(CompileInput {
            disc_id: self.state.disc_id.clone(),
            volume_label: self.state.volume_label.clone(),
            generation: self.state.base_generation + 1,
            created_at: self.state.created_at,
            parent_archive_sha256: self.state.base_archive_sha256.clone(),
            media: self.state.media.clone(),
            entries: merged,
            sources,
            encoded_cache_dir: Some(self.encoded_cache_dir()),
        })
    }

    /// Clear pending changes and advance generation ONLY after a verified commit.
    pub fn finalize_commit(
        &mut self,
        committed_archive_path: PathBuf,
        new_manifest: Manifest,
        archive_size: u64,
        archive_sha256: String,
    ) -> Result<()> {
        if new_manifest.disc_id != self.state.disc_id {
            return Err("Refusing to finalize commit with mismatched disc_id".into());
        }
        self.base_manifest = new_manifest;
        self.state.base_generation = self.base_manifest.generation;
        self.state.base_archive_path = Some(committed_archive_path);
        self.state.base_archive_sha256 = Some(archive_sha256);
        self.state.base_archive_size = archive_size;
        self.state.updated_at = now_unix();
        self.delta = OverlayDelta::default();
        self.persist_all()?;
        self.append_journal(
            "commit_finalized",
            &format!("generation={}", self.state.base_generation),
        )?;
        // Garbage-collect staged blobs no longer referenced by delta
        self.gc_blobs();
        Ok(())
    }

    /// Clear pending changes and persist generation after a verified incremental ring commit.
    pub fn finalize_incremental_commit(
        &mut self,
        new_generation: u64,
        new_entries: BTreeMap<String, VisibleEntry>,
    ) -> Result<()> {
        self.base_manifest.generation = new_generation;
        self.base_manifest.entries = new_entries;
        self.state.base_generation = new_generation;
        self.state.updated_at = now_unix();
        self.delta = OverlayDelta::default();
        self.persist_all()?;
        self.append_journal(
            "incremental_commit_finalized",
            &format!("generation={new_generation}"),
        )?;
        self.gc_blobs();
        Ok(())
    }

    /// Discard all uncommitted staged changes without altering the committed base archive.
    pub fn discard_pending(&mut self) -> Result<usize> {
        let discarded = self.pending_summary().total_changes();
        self.delta = OverlayDelta::default();
        self.state.updated_at = now_unix();
        self.persist_delta_and_state()?;
        self.append_journal("discard_pending", &format!("discarded={discarded}"))?;
        self.gc_blobs();
        Ok(discarded)
    }

    fn gc_blobs(&self) {
        let mut live: BTreeSet<String> = BTreeSet::new();
        for entry in self.delta.staged.values() {
            if let StagedPayload::LocalBlob(ref h) = entry.payload {
                live.insert(h.clone());
            }
        }
        if let Ok(rd) = fs::read_dir(self.blobs_dir()) {
            for ent in rd.flatten() {
                if let Some(name) = ent.file_name().to_str() {
                    if !live.contains(name) {
                        let _ = fs::remove_file(ent.path());
                    }
                }
            }
        }
    }

    fn persist_all(&self) -> Result<()> {
        atomic_write(
            &self.root.join("base_manifest.json"),
            self.base_manifest.to_json().to_pretty_string().as_bytes(),
        )?;
        self.persist_delta_and_state()
    }

    fn persist_delta_and_state(&self) -> Result<()> {
        atomic_write(
            &self.root.join("overlay.json"),
            self.delta.to_json().to_pretty_string().as_bytes(),
        )?;
        self.persist_state()
    }

    fn persist_state(&self) -> Result<()> {
        atomic_write(
            &self.root.join("state.json"),
            self.state.to_json().to_pretty_string().as_bytes(),
        )
    }

    fn append_journal(&mut self, op: &str, detail: &str) -> Result<()> {
        self.state.journal_seq += 1;
        let mut rec = BTreeMap::new();
        rec.insert("seq".into(), JsonValue::Uint(self.state.journal_seq));
        rec.insert("ts".into(), JsonValue::Uint(now_unix()));
        rec.insert("op".into(), JsonValue::Str(op.into()));
        rec.insert("detail".into(), JsonValue::Str(detail.into()));
        let line = format!("{}\n", JsonValue::Object(rec).to_compact_string());
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("journal.jsonl"))?;
        f.write_all(line.as_bytes())?;
        f.sync_all()?;
        self.persist_state()
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn ensure_workspace_dirs(root: &Path) -> Result<()> {
    if !root.exists() {
        fs::create_dir_all(root)?;
    }
    for sub in ["blobs", "encoded_cache", "recovery", "tx"] {
        let p = root.join(sub);
        if !p.exists() {
            private_dir(&p)?;
        }
    }
    Ok(())
}
