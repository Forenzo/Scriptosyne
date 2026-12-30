//! Scriptosyne v2 archive manifest, persistent disc identity, global content-addressed
//! object store, and DwarFS single-file / full-archive operations.

use crate::{
    check,
    classify::{is_incompressible, is_jpeg_signature, normalize_virtual_path, read_sample},
    json::{parse_json, JsonValue},
    jxl::{decode_jxl_verified, transcode_jpeg_verified, JxlTranscodeOutcome},
    private_dir, run,
    sha256::{hash_file, Sha256},
    Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_tmp_tag() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

pub const MANIFEST_REL_PATH: &str = ".scriptosyne/manifest.json";
pub const FORMAT_VERSION: u64 = 2;

/// 8 cm DVD-RW v2 (media ID CMCW02) measured physical capacity:
/// 716,192 sectors * 2,048 bytes = 1,466,761,216 bytes.
pub const DVD_RW_8CM_CAPACITY_BYTES: u64 = 1_466_761_216;
pub const DVD_RW_8CM_SECTORS: u64 = 716_192;
pub const DVD_SECTOR_BYTES: u64 = 2048;
pub const DVD_ECC_BLOCK_BYTES: u64 = 32_768; // 16 sectors

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProfile {
    pub name: String,
    pub capacity_bytes: u64,
    pub sector_bytes: u64,
    pub ecc_block_bytes: u64,
}

impl MediaProfile {
    pub fn dvd_rw_8cm() -> Self {
        Self {
            name: "dvd-rw-8cm".into(),
            capacity_bytes: DVD_RW_8CM_CAPACITY_BYTES,
            sector_bytes: DVD_SECTOR_BYTES,
            ecc_block_bytes: DVD_ECC_BLOCK_BYTES,
        }
    }

    pub fn dvd_rw_12cm() -> Self {
        Self {
            name: "dvd-rw-12cm".into(),
            capacity_bytes: 4_700_372_992,
            sector_bytes: DVD_SECTOR_BYTES,
            ecc_block_bytes: DVD_ECC_BLOCK_BYTES,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("name".into(), JsonValue::Str(self.name.clone()));
        m.insert("capacity_bytes".into(), JsonValue::Uint(self.capacity_bytes));
        m.insert("sector_bytes".into(), JsonValue::Uint(self.sector_bytes));
        m.insert("ecc_block_bytes".into(), JsonValue::Uint(self.ecc_block_bytes));
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self> {
        Ok(Self {
            name: v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("dvd-rw-8cm")
                .to_string(),
            capacity_bytes: v
                .get("capacity_bytes")
                .and_then(|x| x.as_u64())
                .unwrap_or(DVD_RW_8CM_CAPACITY_BYTES),
            sector_bytes: v
                .get("sector_bytes")
                .and_then(|x| x.as_u64())
                .unwrap_or(DVD_SECTOR_BYTES),
            ecc_block_bytes: v
                .get("ecc_block_bytes")
                .and_then(|x| x.as_u64())
                .unwrap_or(DVD_ECC_BLOCK_BYTES),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMethod {
    Dwarfs,
    Jxl,
    Direct,
}

impl StorageMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageMethod::Dwarfs => "dwarfs",
            StorageMethod::Jxl => "jxl",
            StorageMethod::Direct => "direct",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "dwarfs" => Ok(StorageMethod::Dwarfs),
            "jxl" => Ok(StorageMethod::Jxl),
            "direct" => Ok(StorageMethod::Direct),
            other => Err(format!("Unknown storage method: {other}").into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Auto,
    Manual,
    Preserved,
}

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Auto => "auto",
            Placement::Manual => "manual",
            Placement::Preserved => "preserved",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Placement::Auto),
            "manual" => Ok(Placement::Manual),
            "preserved" => Ok(Placement::Preserved),
            other => Err(format!("Unknown placement: {other}").into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRecord {
    pub logical_sha256: String,
    pub logical_size: u64,
    pub method: StorageMethod,
    pub encoded_rel_path: String,
    pub encoded_size: u64,
    pub encoded_sha256: String,
}

impl ObjectRecord {
    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert(
            "logical_sha256".into(),
            JsonValue::Str(self.logical_sha256.clone()),
        );
        m.insert("logical_size".into(), JsonValue::Uint(self.logical_size));
        m.insert("method".into(), JsonValue::Str(self.method.as_str().into()));
        m.insert(
            "encoded_rel_path".into(),
            JsonValue::Str(self.encoded_rel_path.clone()),
        );
        m.insert("encoded_size".into(), JsonValue::Uint(self.encoded_size));
        m.insert(
            "encoded_sha256".into(),
            JsonValue::Str(self.encoded_sha256.clone()),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self> {
        Ok(Self {
            logical_sha256: req_str(v, "logical_sha256")?,
            logical_size: req_u64(v, "logical_size")?,
            method: StorageMethod::from_str(&req_str(v, "method")?)?,
            encoded_rel_path: req_str(v, "encoded_rel_path")?,
            encoded_size: req_u64(v, "encoded_size")?,
            encoded_sha256: req_str(v, "encoded_sha256")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
}

impl EntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::File => "file",
            EntryKind::Dir => "dir",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "file" => Ok(EntryKind::File),
            "dir" => Ok(EntryKind::Dir),
            other => Err(format!("Unknown entry kind: {other}").into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleEntry {
    pub path: String,
    pub kind: EntryKind,
    pub object_sha256: Option<String>,
    pub size: u64,
    pub mtime: u64,
    pub placement: Placement,
}

impl VisibleEntry {
    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("path".into(), JsonValue::Str(self.path.clone()));
        m.insert("kind".into(), JsonValue::Str(self.kind.as_str().into()));
        if let Some(ref h) = self.object_sha256 {
            m.insert("object_sha256".into(), JsonValue::Str(h.clone()));
        } else {
            m.insert("object_sha256".into(), JsonValue::Null);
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
        Ok(Self {
            path: req_str(v, "path")?,
            kind: EntryKind::from_str(&req_str(v, "kind")?)?,
            object_sha256: v
                .get("object_sha256")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            size: req_u64(v, "size")?,
            mtime: v.get("mtime").and_then(|x| x.as_u64()).unwrap_or(0),
            placement: Placement::from_str(
                v.get("placement")
                    .and_then(|x| x.as_str())
                    .unwrap_or("preserved"),
            )?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveStats {
    pub logical_bytes: u64,
    pub unique_logical_bytes: u64,
    pub dedup_saved_bytes: u64,
    pub jxl_original_bytes: u64,
    pub jxl_encoded_bytes: u64,
    pub jxl_saved_bytes: u64,
    pub direct_bytes: u64,
    pub dwarfs_input_bytes: u64,
    pub metadata_bytes: u64,
    pub reused_objects: u64,
    pub newly_encoded_objects: u64,
}

impl ArchiveStats {
    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("logical_bytes".into(), JsonValue::Uint(self.logical_bytes));
        m.insert(
            "unique_logical_bytes".into(),
            JsonValue::Uint(self.unique_logical_bytes),
        );
        m.insert(
            "dedup_saved_bytes".into(),
            JsonValue::Uint(self.dedup_saved_bytes),
        );
        m.insert(
            "jxl_original_bytes".into(),
            JsonValue::Uint(self.jxl_original_bytes),
        );
        m.insert(
            "jxl_encoded_bytes".into(),
            JsonValue::Uint(self.jxl_encoded_bytes),
        );
        m.insert(
            "jxl_saved_bytes".into(),
            JsonValue::Uint(self.jxl_saved_bytes),
        );
        m.insert("direct_bytes".into(), JsonValue::Uint(self.direct_bytes));
        m.insert(
            "dwarfs_input_bytes".into(),
            JsonValue::Uint(self.dwarfs_input_bytes),
        );
        m.insert("metadata_bytes".into(), JsonValue::Uint(self.metadata_bytes));
        m.insert("reused_objects".into(), JsonValue::Uint(self.reused_objects));
        m.insert(
            "newly_encoded_objects".into(),
            JsonValue::Uint(self.newly_encoded_objects),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Self {
        let u = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        Self {
            logical_bytes: u("logical_bytes"),
            unique_logical_bytes: u("unique_logical_bytes"),
            dedup_saved_bytes: u("dedup_saved_bytes"),
            jxl_original_bytes: u("jxl_original_bytes"),
            jxl_encoded_bytes: u("jxl_encoded_bytes"),
            jxl_saved_bytes: u("jxl_saved_bytes"),
            direct_bytes: u("direct_bytes"),
            dwarfs_input_bytes: u("dwarfs_input_bytes"),
            metadata_bytes: u("metadata_bytes"),
            reused_objects: u("reused_objects"),
            newly_encoded_objects: u("newly_encoded_objects"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub format_version: u64,
    pub disc_id: String,
    pub volume_label: String,
    pub generation: u64,
    pub created_at: u64,
    pub updated_at: u64,
    pub parent_archive_sha256: Option<String>,
    pub media: MediaProfile,
    pub objects: BTreeMap<String, ObjectRecord>,
    pub entries: BTreeMap<String, VisibleEntry>,
    pub stats: ArchiveStats,
}

impl Manifest {
    pub fn new_empty(volume_label: &str, media: MediaProfile) -> Self {
        let now = now_unix();
        Self {
            format_version: FORMAT_VERSION,
            disc_id: generate_disc_id(),
            volume_label: volume_label.to_string(),
            generation: 0,
            created_at: now,
            updated_at: now,
            parent_archive_sha256: None,
            media,
            objects: BTreeMap::new(),
            entries: BTreeMap::new(),
            stats: ArchiveStats::default(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert(
            "format_version".into(),
            JsonValue::Uint(self.format_version),
        );
        m.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        m.insert(
            "volume_label".into(),
            JsonValue::Str(self.volume_label.clone()),
        );
        m.insert("generation".into(), JsonValue::Uint(self.generation));
        m.insert("created_at".into(), JsonValue::Uint(self.created_at));
        m.insert("updated_at".into(), JsonValue::Uint(self.updated_at));
        match &self.parent_archive_sha256 {
            Some(p) => m.insert("parent_archive_sha256".into(), JsonValue::Str(p.clone())),
            None => m.insert("parent_archive_sha256".into(), JsonValue::Null),
        };
        m.insert("media".into(), self.media.to_json());
        let mut objs = BTreeMap::new();
        for (k, v) in &self.objects {
            objs.insert(k.clone(), v.to_json());
        }
        m.insert("objects".into(), JsonValue::Object(objs));
        let entries_arr = self.entries.values().map(|e| e.to_json()).collect();
        m.insert("entries".into(), JsonValue::Array(entries_arr));
        m.insert("stats".into(), self.stats.to_json());
        JsonValue::Object(m)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let v = parse_json(s).map_err(|e| format!("Invalid manifest JSON: {e}"))?;
        let format_version = req_u64(&v, "format_version")?;
        if format_version != FORMAT_VERSION {
            return Err(format!("Unsupported manifest format_version {format_version}").into());
        }
        let media = match v.get("media") {
            Some(m) => MediaProfile::from_json(m)?,
            None => MediaProfile::dvd_rw_8cm(),
        };
        let mut objects = BTreeMap::new();
        if let Some(obj_map) = v.get("objects").and_then(|x| x.as_object()) {
            for (k, val) in obj_map {
                objects.insert(k.clone(), ObjectRecord::from_json(val)?);
            }
        }
        let mut entries = BTreeMap::new();
        if let Some(arr) = v.get("entries").and_then(|x| x.as_array()) {
            for item in arr {
                let entry = VisibleEntry::from_json(item)?;
                entries.insert(entry.path.clone(), entry);
            }
        }
        let stats = v
            .get("stats")
            .map(ArchiveStats::from_json)
            .unwrap_or_default();
        Ok(Self {
            format_version,
            disc_id: req_str(&v, "disc_id")?,
            volume_label: v
                .get("volume_label")
                .and_then(|x| x.as_str())
                .unwrap_or("Scriptosyne")
                .to_string(),
            generation: req_u64(&v, "generation")?,
            created_at: v.get("created_at").and_then(|x| x.as_u64()).unwrap_or(0),
            updated_at: v.get("updated_at").and_then(|x| x.as_u64()).unwrap_or(0),
            parent_archive_sha256: v
                .get("parent_archive_sha256")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            media,
            objects,
            entries,
            stats,
        })
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn generate_disc_id() -> String {
    let mut hasher = Sha256::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let mut rnd = [0u8; 32];
        if f.read_exact(&mut rnd).is_ok() {
            hasher.update(&rnd);
        }
    }
    let hex = hasher.finalize_hex();
    format!("scs-{}-{}", &hex[0..12], &hex[12..24])
}

/// Extract a single path from a DwarFS archive without extracting the entire archive.
pub fn extract_single_path(image: &Path, rel_path: &str, dest_dir: &Path) -> Result<PathBuf> {
    if !dest_dir.exists() {
        if let Some(parent) = dest_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        private_dir(dest_dir)?;
    }
    let rel = normalize_virtual_path(rel_path)?;
    run(Command::new("dwarfsextract")
        .args([
            "--skip-devices",
            "--skip-specials",
            "-n2",
            "-s64m",
            "--log-level",
            "error",
            "-i",
        ])
        .arg(image)
        .arg("-o")
        .arg(dest_dir)
        .arg("--pattern")
        .arg(&rel))?;
    let out_path = dest_dir.join(&rel);
    if !out_path.is_file() {
        return Err(format!("Path '{rel}' not found in archive {}", image.display()).into());
    }
    Ok(out_path)
}

/// Probe whether an `.scs` archive is a Scriptosyne v2 archive (contains `.scriptosyne/manifest.json`)
/// and read its manifest without extracting any data objects.
pub fn try_read_manifest(image: &Path) -> Result<Option<Manifest>> {
    if !image.is_file() {
        return Err(format!("Archive file not found: {}", image.display()).into());
    }
    let tmp = std::env::temp_dir().join(format!("scs-manifest-{}", unique_tmp_tag()));
    let _ = fs::remove_dir_all(&tmp);
    private_dir(&tmp)?;
    let status = Command::new("dwarfsextract")
        .args([
            "--skip-devices",
            "--skip-specials",
            "-n2",
            "-s64m",
            "--log-level",
            "error",
            "-i",
        ])
        .arg(image)
        .arg("-o")
        .arg(&tmp)
        .arg("--pattern")
        .arg(MANIFEST_REL_PATH)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let manifest_path = tmp.join(MANIFEST_REL_PATH);
    let result = match status {
        Ok(s) if s.success() && manifest_path.is_file() => {
            let text = fs::read_to_string(&manifest_path)?;
            Ok(Some(Manifest::from_json_str(&text)?))
        }
        _ => Ok(None),
    };
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// Reconstruct a single logical file from a v2 archive without extracting the whole archive.
pub fn extract_logical_file_from_archive(
    image: &Path,
    manifest: &Manifest,
    virtual_path: &str,
    dest_file: &Path,
) -> Result<()> {
    let norm = normalize_virtual_path(virtual_path)?;
    let entry = manifest
        .entries
        .get(&norm)
        .ok_or_else(|| format!("Entry not found in archive: {norm}"))?;
    if entry.kind != EntryKind::File {
        return Err(format!("Entry is a directory, not a file: {norm}").into());
    }
    let sha = entry
        .object_sha256
        .as_deref()
        .ok_or_else(|| format!("Missing object hash for {norm}"))?;
    let obj = manifest
        .objects
        .get(sha)
        .ok_or_else(|| format!("Missing object record {sha} for {norm}"))?;

    let tmp = std::env::temp_dir().join(format!(
        "scs-obj-{}-{}",
        unique_tmp_tag(),
        &sha[..12.min(sha.len())]
    ));
    let _ = fs::remove_dir_all(&tmp);
    let extracted = extract_single_path(image, &obj.encoded_rel_path, &tmp)?;
    let res = reconstruct_object_file(&extracted, obj, dest_file);
    let _ = fs::remove_dir_all(&tmp);
    res
}

/// Reconstruct a single object (decoding JXL if needed) and verify exact logical SHA-256.
pub fn reconstruct_object_file(
    encoded_path: &Path,
    obj: &ObjectRecord,
    dest_file: &Path,
) -> Result<()> {
    if let Some(parent) = dest_file.parent() {
        fs::create_dir_all(parent)?;
    }
    match obj.method {
        StorageMethod::Jxl => {
            decode_jxl_verified(encoded_path, dest_file, &obj.logical_sha256)?;
        }
        StorageMethod::Dwarfs | StorageMethod::Direct => {
            fs::copy(encoded_path, dest_file)?;
            let actual = hash_file(dest_file)?;
            if actual != obj.logical_sha256 {
                let _ = fs::remove_file(dest_file);
                return Err(format!(
                    "Object SHA-256 mismatch for {}: expected {}, got {}",
                    obj.encoded_rel_path, obj.logical_sha256, actual
                )
                .into());
            }
        }
    }
    Ok(())
}

/// Extract the full visible directory tree of a v2 `.scs` archive into `out_dir`,
/// reconstructing all files (including JXL -> JPEG) and verifying every SHA-256.
pub fn extract_v2_archive(image: &Path, out_dir: &Path) -> Result<Manifest> {
    check(image)?;
    let manifest = try_read_manifest(image)?
        .ok_or("Not a Scriptosyne v2 archive (missing .scriptosyne/manifest.json)")?;
    private_dir(out_dir)?;

    let raw_tmp = out_dir.with_file_name(format!(".scs-extract-{}", unique_tmp_tag()));
    let _ = fs::remove_dir_all(&raw_tmp);
    let res = (|| -> Result<()> {
        crate::extract(image, &raw_tmp)?;

        // First verify every encoded object and decode unique JXL objects once
        let decoded_cache = raw_tmp.join(".decoded_cache");
        private_dir(&decoded_cache)?;

        for entry in manifest.entries.values() {
            let norm = normalize_virtual_path(&entry.path)?;
            if norm.is_empty() {
                continue;
            }
            let target = out_dir.join(&norm);
            match entry.kind {
                EntryKind::Dir => {
                    fs::create_dir_all(&target)?;
                }
                EntryKind::File => {
                    let sha = entry
                        .object_sha256
                        .as_deref()
                        .ok_or_else(|| format!("Missing object hash for {norm}"))?;
                    let obj = manifest
                        .objects
                        .get(sha)
                        .ok_or_else(|| format!("Missing object {sha}"))?;
                    let encoded = raw_tmp.join(&obj.encoded_rel_path);
                    if !encoded.is_file() {
                        return Err(format!("Missing object payload {}", obj.encoded_rel_path).into());
                    }
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if obj.method == StorageMethod::Jxl {
                        let cached = decoded_cache.join(sha);
                        if !cached.is_file() {
                            decode_jxl_verified(&encoded, &cached, sha)?;
                        }
                        fs::copy(&cached, &target)?;
                    } else {
                        reconstruct_object_file(&encoded, obj, &target)?;
                    }
                }
            }
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&raw_tmp);
    if res.is_err() {
        let _ = fs::remove_dir_all(out_dir);
    }
    res?;
    Ok(manifest)
}

/// Source for a logical file during v2 archive compilation.
#[derive(Debug, Clone)]
pub enum CompileFileSource {
    /// Local file on disk (e.g. from overlay blob store).
    LocalFile(PathBuf),
    /// Reuse directly from an existing base v2 archive (without re-encoding!).
    ExistingArchive {
        archive_path: PathBuf,
        existing_record: ObjectRecord,
    },
}

pub struct CompileInput {
    pub disc_id: String,
    pub volume_label: String,
    pub generation: u64,
    pub created_at: u64,
    pub parent_archive_sha256: Option<String>,
    pub media: MediaProfile,
    pub entries: BTreeMap<String, VisibleEntry>,
    pub sources: BTreeMap<String, CompileFileSource>,
    pub encoded_cache_dir: Option<PathBuf>,
}

pub struct CompileOutput {
    pub manifest: Manifest,
    pub archive_size: u64,
    pub archive_sha256: String,
}

/// Build a verified Scriptosyne v2 `.scs` archive using:
/// - Global exact deduplication by logical SHA-256 across all storage methods
/// - Reuse of existing encoded objects from base archive or local encoded cache
/// - Reversible JPEG XL transcoding with exact SHA-256 verification
/// - Direct storage for incompressible files (via DwarFS incompressible::null)
/// - DwarFS zstd compression for general-purpose compressible files
/// - Full integrity check + complete reconstruction verification before publishing
pub fn compile_v2_archive(input: CompileInput, out_image: &Path) -> Result<CompileOutput> {
    if out_image.exists() {
        return Err(format!("Output archive already exists: {}", out_image.display()).into());
    }
    let parent = out_image
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;

    let work = parent.join(format!(".scsc-v2-{}", unique_tmp_tag()));
    let _ = fs::remove_dir_all(&work);
    private_dir(&work)?;

    let res = (|| -> Result<CompileOutput> {
        let stage = work.join("stage");
        let scratch = work.join("scratch");
        let base_extract_cache = work.join("base_reuse");
        private_dir(&stage)?;
        private_dir(&scratch)?;
        private_dir(&base_extract_cache)?;

        // Collect unique logical hashes referenced by visible files
        let mut referenced_hashes: BTreeMap<String, (u64, String)> = BTreeMap::new();
        let mut total_logical_bytes = 0u64;
        for entry in input.entries.values() {
            if entry.kind == EntryKind::File {
                total_logical_bytes = total_logical_bytes
                    .checked_add(entry.size)
                    .ok_or("Logical size overflow")?;
                let sha = entry
                    .object_sha256
                    .clone()
                    .ok_or_else(|| format!("File entry {} missing object_sha256", entry.path))?;
                referenced_hashes
                    .entry(sha)
                    .or_insert_with(|| (entry.size, entry.path.clone()));
            }
        }

        // If any files are reused from an existing archive, extract only those needed objects
        let mut objects = BTreeMap::new();
        let mut stats = ArchiveStats {
            logical_bytes: total_logical_bytes,
            ..ArchiveStats::default()
        };

        let mut extracted_base_archives: BTreeSet<PathBuf> = BTreeSet::new();
        for (sha, (logical_size, sample_vpath)) in &referenced_hashes {
            stats.unique_logical_bytes += *logical_size;
            let prefix = &sha[..2.min(sha.len())];
            let source = input
                .sources
                .get(sha)
                .ok_or_else(|| format!("No data source provided for object {sha}"))?;

            let record = match source {
                CompileFileSource::ExistingArchive {
                    archive_path,
                    existing_record,
                } => {
                    // Reuse existing encoded object without re-encoding!
                    let dest_rel = existing_record.encoded_rel_path.clone();
                    let dest_abs = stage.join(&dest_rel);
                    if let Some(p) = dest_abs.parent() {
                        fs::create_dir_all(p)?;
                    }
                    // Extract single object from base archive (or reuse from per-archive temp extract)
                    let base_dir = base_extract_cache.join(format!(
                        "base-{}",
                        extracted_base_archives.len()
                    ));
                    let _ = &mut extracted_base_archives;
                    let obj_tmp = base_dir.join(sha);
                    let extracted = extract_single_path(archive_path, &dest_rel, &obj_tmp)?;
                    fs::copy(&extracted, &dest_abs)?;
                    let _ = fs::remove_dir_all(&obj_tmp);
                    stats.reused_objects += 1;
                    existing_record.clone()
                }
                CompileFileSource::LocalFile(local_path) => {
                    // Check if we already have a verified cached JXL in encoded_cache_dir
                    let cached_jxl = input
                        .encoded_cache_dir
                        .as_ref()
                        .map(|d| d.join(format!("{sha}.jxl")));
                    let sample = read_sample(local_path)?;
                    let is_jpeg = is_jpeg_signature(&sample);

                    let mut chosen: Option<ObjectRecord> = None;

                    if is_jpeg {
                        let rel = format!(".scriptosyne/objects/jxl/{prefix}/{sha}.jxl");
                        let dest_abs = stage.join(&rel);
                        if let Some(p) = dest_abs.parent() {
                            fs::create_dir_all(p)?;
                        }
                        if let Some(ref cj) = cached_jxl {
                            if cj.is_file() {
                                let encoded_size = fs::metadata(cj)?.len();
                                if encoded_size < *logical_size {
                                    fs::copy(cj, &dest_abs)?;
                                    let encoded_sha256 = hash_file(&dest_abs)?;
                                    stats.reused_objects += 1;
                                    chosen = Some(ObjectRecord {
                                        logical_sha256: sha.clone(),
                                        logical_size: *logical_size,
                                        method: StorageMethod::Jxl,
                                        encoded_rel_path: rel.clone(),
                                        encoded_size,
                                        encoded_sha256,
                                    });
                                }
                            }
                        }
                        if chosen.is_none() {
                            match transcode_jpeg_verified(local_path, sha, &dest_abs, &scratch) {
                                JxlTranscodeOutcome::Transcoded {
                                    encoded_size,
                                    encoded_sha256,
                                    ..
                                } => {
                                    if let Some(ref cj) = cached_jxl {
                                        if let Some(p) = cj.parent() {
                                            let _ = fs::create_dir_all(p);
                                        }
                                        let _ = fs::copy(&dest_abs, cj);
                                    }
                                    stats.newly_encoded_objects += 1;
                                    chosen = Some(ObjectRecord {
                                        logical_sha256: sha.clone(),
                                        logical_size: *logical_size,
                                        method: StorageMethod::Jxl,
                                        encoded_rel_path: rel,
                                        encoded_size,
                                        encoded_sha256,
                                    });
                                }
                                JxlTranscodeOutcome::Skipped(_) => {
                                    // Fall back to direct storage for JPEGs
                                }
                            }
                        }
                    }

                    if let Some(rec) = chosen {
                        rec
                    } else if is_jpeg || is_incompressible(Path::new(sample_vpath), &sample) {
                        let rel = format!(".scriptosyne/objects/direct/{prefix}/{sha}.raw");
                        let dest_abs = stage.join(&rel);
                        if let Some(p) = dest_abs.parent() {
                            fs::create_dir_all(p)?;
                        }
                        fs::copy(local_path, &dest_abs)?;
                        stats.newly_encoded_objects += 1;
                        ObjectRecord {
                            logical_sha256: sha.clone(),
                            logical_size: *logical_size,
                            method: StorageMethod::Direct,
                            encoded_rel_path: rel,
                            encoded_size: *logical_size,
                            encoded_sha256: sha.clone(),
                        }
                    } else {
                        let rel = format!(".scriptosyne/objects/dwarfs/{prefix}/{sha}");
                        let dest_abs = stage.join(&rel);
                        if let Some(p) = dest_abs.parent() {
                            fs::create_dir_all(p)?;
                        }
                        fs::copy(local_path, &dest_abs)?;
                        stats.newly_encoded_objects += 1;
                        ObjectRecord {
                            logical_sha256: sha.clone(),
                            logical_size: *logical_size,
                            method: StorageMethod::Dwarfs,
                            encoded_rel_path: rel,
                            encoded_size: *logical_size,
                            encoded_sha256: sha.clone(),
                        }
                    }
                }
            };

            match record.method {
                StorageMethod::Jxl => {
                    stats.jxl_original_bytes += record.logical_size;
                    stats.jxl_encoded_bytes += record.encoded_size;
                    stats.jxl_saved_bytes += record.logical_size.saturating_sub(record.encoded_size);
                }
                StorageMethod::Direct => {
                    stats.direct_bytes += record.encoded_size;
                }
                StorageMethod::Dwarfs => {
                    stats.dwarfs_input_bytes += record.logical_size;
                }
            }
            objects.insert(sha.clone(), record);
        }

        stats.dedup_saved_bytes = stats
            .logical_bytes
            .saturating_sub(stats.unique_logical_bytes);

        let mut manifest = Manifest {
            format_version: FORMAT_VERSION,
            disc_id: input.disc_id,
            volume_label: input.volume_label,
            generation: input.generation,
            created_at: input.created_at,
            updated_at: now_unix(),
            parent_archive_sha256: input.parent_archive_sha256,
            media: input.media,
            objects,
            entries: input.entries,
            stats,
        };

        let manifest_path = stage.join(MANIFEST_REL_PATH);
        if let Some(p) = manifest_path.parent() {
            fs::create_dir_all(p)?;
        }
        let manifest_json = manifest.to_json().to_pretty_string();
        manifest.stats.metadata_bytes = manifest_json.len() as u64;
        let manifest_json = manifest.to_json().to_pretty_string();
        fs::write(&manifest_path, &manifest_json)?;

        let built_image = work.join("disc.scs");
        run(Command::new("mkdwarfs")
            .args([
                "-l4",
                "-S24",
                "-B4",
                "-N4",
                "--order",
                "path",
                "--categorize=incompressible",
                "-C",
                "incompressible::null",
                "-C",
                "zstd:level=11",
                "--log-level",
                "error",
                "-i",
            ])
            .arg(&stage)
            .arg("-o")
            .arg(&built_image))?;

        // Integrity check + complete reconstruction verification
        check(&built_image)?;
        let verify_dir = work.join("verify_restore");
        extract_v2_archive(&built_image, &verify_dir)?;
        let _ = fs::remove_dir_all(&verify_dir);

        let file = fs::File::open(&built_image)?;
        let archive_size = file.metadata()?.len();
        file.sync_all()?;
        let archive_sha256 = hash_file(&built_image)?;

        // Publish atomically without clobbering preexisting destination
        fs::hard_link(&built_image, out_image)?;

        Ok(CompileOutput {
            manifest,
            archive_size,
            archive_sha256,
        })
    })();

    let _ = fs::remove_dir_all(&work);
    res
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
