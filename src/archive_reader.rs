//! Direct read-only archive mounting session with bounded LRU reconstruction cache.
//!
//! Backs Finder / FUSE / CLI read-only browsing directly against a physical optical
//! archive (`SCRIPTOSYNE/disc.scs`) or standalone `.scs` file without extracting the
//! entire archive or silently redirecting to a local workspace.
//!
//! Features:
//! - On-demand single-object reconstruction (including centralized JXL -> JPEG decode).
//! - Seekable byte-range reads (Finder Quick Look & thumbnail compatible).
//! - Thread-safe concurrent reads with optical-seek deduplication via content-addressed cache.
//! - Bounded disk cache with deterministic LRU eviction and automatic cleanup on close/drop.
//! - Explicit unexpected physical media removal detection.

use crate::{
    classify::normalize_virtual_path,
    manifest::{
        extract_single_path, reconstruct_object_file, try_read_manifest, EntryKind, Manifest,
        Placement, VisibleEntry,
    },
    private_dir, Result,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

pub const DEFAULT_CACHE_LIMIT_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB bounded cache
static RO_CACHE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub optical_reads: u64,
    pub current_bytes: u64,
    pub max_bytes: u64,
    pub cached_objects: usize,
}

struct CachedObject {
    path: PathBuf,
    size: u64,
}

struct CacheInner {
    cache_dir: PathBuf,
    max_bytes: u64,
    current_bytes: u64,
    entries: BTreeMap<String, CachedObject>,
    lru_order: VecDeque<String>, // front = least recently used, back = most recently used
    hits: u64,
    misses: u64,
    evictions: u64,
    optical_reads: u64,
}

impl CacheInner {
    fn touch(&mut self, sha: &str) {
        if let Some(pos) = self.lru_order.iter().position(|s| s == sha) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(sha.to_string());
    }

    fn evict_to_fit(&mut self, incoming_size: u64) {
        while self.current_bytes.saturating_add(incoming_size) > self.max_bytes {
            let Some(victim) = self.lru_order.pop_front() else {
                break;
            };
            if let Some(obj) = self.entries.remove(&victim) {
                let _ = fs::remove_file(&obj.path);
                self.current_bytes = self.current_bytes.saturating_sub(obj.size);
                self.evictions += 1;
            }
        }
    }
}

/// Direct read-only session backed by an `.scs` archive with a bounded LRU cache.
pub struct ReadOnlyArchiveSession {
    pub archive_path: PathBuf,
    pub manifest: Manifest,
    cache: Mutex<CacheInner>,
}

impl ReadOnlyArchiveSession {
    /// Open an existing Scriptosyne v2 `.scs` archive directly (no full extraction).
    pub fn open(archive_path: &Path, cache_limit_bytes: u64) -> Result<Self> {
        let abs = fs::canonicalize(archive_path)?;
        let manifest = try_read_manifest(&abs)?
            .ok_or("Not a valid Scriptosyne v2 archive (missing verified manifest)")?;

        let seq = RO_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
        let cache_dir = std::env::temp_dir().join(format!(
            "scs-ro-cache-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&cache_dir);
        private_dir(&cache_dir)?;

        Ok(Self {
            archive_path: abs,
            manifest,
            cache: Mutex::new(CacheInner {
                cache_dir,
                max_bytes: cache_limit_bytes.max(1),
                current_bytes: 0,
                entries: BTreeMap::new(),
                lru_order: VecDeque::new(),
                hits: 0,
                misses: 0,
                evictions: 0,
                optical_reads: 0,
            }),
        })
    }

    /// Explicitly verify that the backing physical archive is still present and readable.
    pub fn verify_media_present(&self) -> Result<()> {
        if !self.archive_path.is_file() {
            return Err(format!(
                "MEDIA_REMOVED: Backing archive '{}' is no longer accessible (media unexpectedly removed)",
                self.archive_path.display()
            )
            .into());
        }
        Ok(())
    }

    pub fn stat(&self, vpath: &str) -> Result<Option<VisibleEntry>> {
        let norm = normalize_virtual_path(vpath)?;
        if norm.is_empty() {
            return Ok(Some(VisibleEntry {
                path: String::new(),
                kind: EntryKind::Dir,
                object_sha256: None,
                size: 0,
                mtime: self.manifest.updated_at,
                placement: Placement::Preserved,
            }));
        }
        Ok(self.manifest.entries.get(&norm).cloned())
    }

    pub fn list_dir(&self, dir_vpath: &str) -> Result<Vec<VisibleEntry>> {
        let norm = normalize_virtual_path(dir_vpath)?;
        if !norm.is_empty() {
            match self.stat(&norm)? {
                Some(e) if e.kind == EntryKind::Dir => {}
                Some(_) => return Err(format!("Not a directory: {norm}").into()),
                None => return Err(format!("Directory not found: {norm}").into()),
            }
        }
        let prefix = if norm.is_empty() {
            String::new()
        } else {
            format!("{norm}/")
        };
        let mut children = Vec::new();
        for (path, entry) in &self.manifest.entries {
            if let Some(rest) = path.strip_prefix(&prefix) {
                if !rest.is_empty() && !rest.contains('/') {
                    children.push(entry.clone());
                }
            }
        }
        Ok(children)
    }

    /// Seekable, concurrent-safe byte-range read backed by on-demand reconstruction
    /// and the bounded LRU object cache.
    pub fn read_range(&self, vpath: &str, offset: u64, size: usize) -> Result<Vec<u8>> {
        let norm = normalize_virtual_path(vpath)?;
        let entry = self
            .manifest
            .entries
            .get(&norm)
            .ok_or_else(|| format!("File not found: {norm}"))?;
        if entry.kind != EntryKind::File {
            return Err(format!("Cannot read directory as file: {norm}").into());
        }
        if offset >= entry.size || size == 0 {
            return Ok(Vec::new());
        }
        let sha = entry
            .object_sha256
            .as_deref()
            .ok_or("Missing object_sha256")?;
        let obj = self
            .manifest
            .objects
            .get(sha)
            .ok_or_else(|| format!("Missing object record {sha}"))?;

        let cached_path = self.ensure_cached_object(sha, obj)?;

        let mut file = File::open(&cached_path)?;
        file.seek(SeekFrom::Start(offset))?;
        let avail = (entry.size - offset) as usize;
        let to_read = size.min(avail);
        let mut buf = vec![0u8; to_read];
        file.read_exact(&mut buf)?;
        Ok(buf)
    }

    pub fn read_all(&self, vpath: &str) -> Result<Vec<u8>> {
        let norm = normalize_virtual_path(vpath)?;
        let entry = self
            .manifest
            .entries
            .get(&norm)
            .ok_or_else(|| format!("File not found: {norm}"))?;
        self.read_range(&norm, 0, entry.size as usize)
    }

    fn ensure_cached_object(
        &self,
        sha: &str,
        obj: &crate::manifest::ObjectRecord,
    ) -> Result<PathBuf> {
        let mut guard = self
            .cache
            .lock()
            .map_err(|_| "Read-only cache mutex poisoned")?;

        if let Some(existing) = guard.entries.get(sha) {
            if existing.path.is_file() {
                let p = existing.path.clone();
                guard.hits += 1;
                guard.touch(sha);
                return Ok(p);
            }
        }

        // Cache miss -> verify backing optical media is still present before reading!
        self.verify_media_present()?;
        guard.misses += 1;
        guard.optical_reads += 1;

        let seq = RO_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
        let extract_tmp = guard.cache_dir.join(format!("ext-{seq}"));
        let dest_obj = guard.cache_dir.join(format!("obj-{sha}"));

        let extracted = extract_single_path(&self.archive_path, &obj.encoded_rel_path, &extract_tmp)?;
        let rec_res = reconstruct_object_file(&extracted, obj, &dest_obj);
        let _ = fs::remove_dir_all(&extract_tmp);
        rec_res?;

        let obj_size = fs::metadata(&dest_obj)?.len();
        guard.evict_to_fit(obj_size);
        guard.current_bytes = guard.current_bytes.saturating_add(obj_size);
        guard.entries.insert(
            sha.to_string(),
            CachedObject {
                path: dest_obj.clone(),
                size: obj_size,
            },
        );
        guard.touch(sha);
        Ok(dest_obj)
    }

    pub fn cache_stats(&self) -> CacheStats {
        let Ok(g) = self.cache.lock() else {
            return CacheStats::default();
        };
        CacheStats {
            hits: g.hits,
            misses: g.misses,
            evictions: g.evictions,
            optical_reads: g.optical_reads,
            current_bytes: g.current_bytes,
            max_bytes: g.max_bytes,
            cached_objects: g.entries.len(),
        }
    }

    /// Explicitly clean temporary reconstruction cache files.
    pub fn clear_cache(&self) {
        if let Ok(mut g) = self.cache.lock() {
            for (_, obj) in std::mem::take(&mut g.entries) {
                let _ = fs::remove_file(obj.path);
            }
            g.lru_order.clear();
            g.current_bytes = 0;
        }
    }
}

impl Drop for ReadOnlyArchiveSession {
    fn drop(&mut self) {
        if let Ok(g) = self.cache.lock() {
            let _ = fs::remove_dir_all(&g.cache_dir);
        }
    }
}
