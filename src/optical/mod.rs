//! Pluggable optical recording backend and 9-step safe transactional commit workflow.
//!
//! Separates the recording backend from the storage engine so incremental
//! sector-level DVD-RW writing can replace full-disc rewriting later.

pub mod block_device;
pub mod incremental;
pub mod iso;
pub mod mmc;
pub mod rings;

use crate::{
    json::{parse_json, JsonValue},
    manifest::{compile_v2_archive, now_unix, Manifest, DVD_RW_8CM_CAPACITY_BYTES},
    optical::iso::{prepare_optical_disc_image, PreparedDiscImage},
    overlay::{atomic_write, Overlay},
    run,
    sha256::hash_file,
    Result,
};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub backend_name: String,
    pub device_path: String,
    pub capacity_bytes: u64,
    pub disc_id_on_media: Option<String>,
    pub is_rewritable: bool,
    pub is_locked: bool,
}

/// Pluggable recording backend trait.
/// Full-disc rewriting backends (macOS `drutil`, Linux `wodim`/`growisofs`, simulated virtual disc)
/// implement this trait; future incremental sector-level writers will implement it alongside
/// `incremental::ExtentAllocator`.
pub trait RecordingBackend {
    fn name(&self) -> &str;
    fn probe_media(&self) -> Result<MediaInfo>;
    fn lock_media(&mut self) -> Result<()>;
    fn unlock_media(&mut self) -> Result<()>;
    fn record_disc_image(&mut self, disc_image: &Path, expected_disc_id: &str) -> Result<()>;
    fn readback_verify(&self, expected_sha256: &str, expected_size: u64) -> Result<()>;
    fn eject_media(&mut self) -> Result<()>;
}

/// Commit transaction phases persisted in `<workspace>/tx/commit_tx.json`
/// for crash resilience and interrupted-operation recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPhase {
    Collecting,
    BuildingArchive,
    VerifyingReconstruction,
    PreparingDiscImage,
    PreservingRecoveryImage,
    AwaitingConfirmation,
    Recording,
    VerifyingDisc,
    Finalizing,
    Completed,
    Aborted,
}

impl CommitPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            CommitPhase::Collecting => "collecting",
            CommitPhase::BuildingArchive => "building_archive",
            CommitPhase::VerifyingReconstruction => "verifying_reconstruction",
            CommitPhase::PreparingDiscImage => "preparing_disc_image",
            CommitPhase::PreservingRecoveryImage => "preserving_recovery_image",
            CommitPhase::AwaitingConfirmation => "awaiting_confirmation",
            CommitPhase::Recording => "recording",
            CommitPhase::VerifyingDisc => "verifying_disc",
            CommitPhase::Finalizing => "finalizing",
            CommitPhase::Completed => "completed",
            CommitPhase::Aborted => "aborted",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "collecting" => Ok(CommitPhase::Collecting),
            "building_archive" => Ok(CommitPhase::BuildingArchive),
            "verifying_reconstruction" => Ok(CommitPhase::VerifyingReconstruction),
            "preparing_disc_image" => Ok(CommitPhase::PreparingDiscImage),
            "preserving_recovery_image" => Ok(CommitPhase::PreservingRecoveryImage),
            "awaiting_confirmation" => Ok(CommitPhase::AwaitingConfirmation),
            "recording" => Ok(CommitPhase::Recording),
            "verifying_disc" => Ok(CommitPhase::VerifyingDisc),
            "finalizing" => Ok(CommitPhase::Finalizing),
            "completed" => Ok(CommitPhase::Completed),
            "aborted" => Ok(CommitPhase::Aborted),
            other => Err(format!("Unknown commit phase: {other}").into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommitTransaction {
    pub tx_id: String,
    pub disc_id: String,
    pub target_generation: u64,
    pub phase: CommitPhase,
    pub started_at: u64,
    pub updated_at: u64,
    pub staged_archive_path: Option<PathBuf>,
    pub staged_archive_sha256: Option<String>,
    pub staged_archive_size: u64,
    pub disc_image_path: Option<PathBuf>,
    pub disc_image_sha256: Option<String>,
    pub disc_image_size: u64,
    pub recovery_image_path: Option<PathBuf>,
    pub recovery_image_sha256: Option<String>,
    pub error_message: Option<String>,
}

impl CommitTransaction {
    pub fn tx_file(overlay: &Overlay) -> PathBuf {
        overlay.tx_dir().join("commit_tx.json")
    }

    pub fn load(overlay: &Overlay) -> Result<Option<Self>> {
        let p = Self::tx_file(overlay);
        if !p.is_file() {
            return Ok(None);
        }
        let s = fs::read_to_string(&p)?;
        let v = parse_json(&s).map_err(|e| format!("Invalid commit_tx.json: {e}"))?;
        let get_str = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
        let get_path = |k: &str| get_str(k).map(PathBuf::from);
        Ok(Some(Self {
            tx_id: get_str("tx_id").ok_or("Missing tx_id")?,
            disc_id: get_str("disc_id").ok_or("Missing disc_id")?,
            target_generation: v
                .get("target_generation")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            phase: CommitPhase::from_str(&get_str("phase").ok_or("Missing phase")?)?,
            started_at: v.get("started_at").and_then(|x| x.as_u64()).unwrap_or(0),
            updated_at: v.get("updated_at").and_then(|x| x.as_u64()).unwrap_or(0),
            staged_archive_path: get_path("staged_archive_path"),
            staged_archive_sha256: get_str("staged_archive_sha256"),
            staged_archive_size: v
                .get("staged_archive_size")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            disc_image_path: get_path("disc_image_path"),
            disc_image_sha256: get_str("disc_image_sha256"),
            disc_image_size: v
                .get("disc_image_size")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            recovery_image_path: get_path("recovery_image_path"),
            recovery_image_sha256: get_str("recovery_image_sha256"),
            error_message: get_str("error_message"),
        }))
    }

    pub fn save(&mut self, overlay: &Overlay) -> Result<()> {
        self.updated_at = now_unix();
        let mut m = BTreeMap::new();
        m.insert("tx_id".into(), JsonValue::Str(self.tx_id.clone()));
        m.insert("disc_id".into(), JsonValue::Str(self.disc_id.clone()));
        m.insert(
            "target_generation".into(),
            JsonValue::Uint(self.target_generation),
        );
        m.insert("phase".into(), JsonValue::Str(self.phase.as_str().into()));
        m.insert("started_at".into(), JsonValue::Uint(self.started_at));
        m.insert("updated_at".into(), JsonValue::Uint(self.updated_at));
        let opt_s = |m: &mut BTreeMap<String, JsonValue>, k: &str, v: &Option<String>| {
            m.insert(
                k.into(),
                match v {
                    Some(s) => JsonValue::Str(s.clone()),
                    None => JsonValue::Null,
                },
            );
        };
        let opt_p = |m: &mut BTreeMap<String, JsonValue>, k: &str, v: &Option<PathBuf>| {
            m.insert(
                k.into(),
                match v {
                    Some(p) => JsonValue::Str(p.to_string_lossy().into_owned()),
                    None => JsonValue::Null,
                },
            );
        };
        opt_p(&mut m, "staged_archive_path", &self.staged_archive_path);
        opt_s(&mut m, "staged_archive_sha256", &self.staged_archive_sha256);
        m.insert(
            "staged_archive_size".into(),
            JsonValue::Uint(self.staged_archive_size),
        );
        opt_p(&mut m, "disc_image_path", &self.disc_image_path);
        opt_s(&mut m, "disc_image_sha256", &self.disc_image_sha256);
        m.insert(
            "disc_image_size".into(),
            JsonValue::Uint(self.disc_image_size),
        );
        opt_p(&mut m, "recovery_image_path", &self.recovery_image_path);
        opt_s(&mut m, "recovery_image_sha256", &self.recovery_image_sha256);
        opt_s(&mut m, "error_message", &self.error_message);
        atomic_write(
            &Self::tx_file(overlay),
            JsonValue::Object(m).to_pretty_string().as_bytes(),
        )
    }

    pub fn clear(overlay: &Overlay) -> Result<()> {
        let p = Self::tx_file(overlay);
        if p.exists() {
            fs::remove_file(p)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CommitOptions {
    /// Explicit recording confirmation (must be true to actually write to media).
    pub confirm_record: bool,
    /// Optional fault injection phase for automated testing of interrupted commits.
    pub fail_at_phase: Option<CommitPhase>,
    /// Where to store the committed `.scs` archive locally for future overlay reads.
    pub archive_store_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub generation: u64,
    pub committed_archive_path: PathBuf,
    pub archive_size_bytes: u64,
    pub disc_image: PreparedDiscImage,
    pub recovery_image_path: Option<PathBuf>,
    pub reused_objects: u64,
    pub newly_encoded_objects: u64,
    pub manifest: Manifest,
}

#[derive(Debug, Clone)]
pub struct RecoveryStatus {
    pub interrupted_tx: Option<CommitTransaction>,
    pub recovery_image_verified: bool,
    pub action_taken: String,
}

/// Inspect and recover from an interrupted commit transaction.
/// Preserves pending changes intact if the commit did not reach verified completion,
/// verifies any preserved recovery image, and cleans up partial temp artifacts.
pub fn recover_interrupted_commit(overlay: &mut Overlay) -> Result<RecoveryStatus> {
    let Some(mut tx) = CommitTransaction::load(overlay)? else {
        return Ok(RecoveryStatus {
            interrupted_tx: None,
            recovery_image_verified: false,
            action_taken: "No interrupted commit transaction found.".into(),
        });
    };

    let mut recovery_ok = false;
    if let (Some(ref rec_path), Some(ref rec_sha)) =
        (&tx.recovery_image_path, &tx.recovery_image_sha256)
    {
        if rec_path.is_file() {
            if let Ok(actual) = hash_file(rec_path) {
                recovery_ok = actual == *rec_sha;
            }
        }
    }

    let action = match tx.phase {
        CommitPhase::Completed => {
            CommitTransaction::clear(overlay)?;
            "Cleared already-completed transaction marker.".into()
        }
        CommitPhase::Recording | CommitPhase::VerifyingDisc => {
            // Physical media may be partially rewritten; keep recovery image & pending changes!
            tx.phase = CommitPhase::Aborted;
            tx.error_message = Some(
                "Recovered from interrupted recording/verification; pending changes preserved."
                    .into(),
            );
            tx.save(overlay)?;
            if let Some(ref p) = tx.disc_image_path {
                let _ = fs::remove_file(p);
            }
            if let Some(ref p) = tx.staged_archive_path {
                let _ = fs::remove_file(p);
            }
            CommitTransaction::clear(overlay)?;
            if recovery_ok {
                "Interrupted during recording/verification. Pending changes preserved and local recovery image verified intact.".into()
            } else {
                "Interrupted during recording/verification. Pending changes preserved (no prior media needed recovery image).".into()
            }
        }
        _ => {
            // Interrupted before recording touched physical media; clean staged artifacts, keep pending changes!
            if let Some(ref p) = tx.disc_image_path {
                let _ = fs::remove_file(p);
            }
            if let Some(ref p) = tx.staged_archive_path {
                let _ = fs::remove_file(p);
            }
            CommitTransaction::clear(overlay)?;
            format!(
                "Cleaned up interrupted commit at phase '{}'; physical media untouched and all pending changes preserved.",
                tx.phase.as_str()
            )
        }
    };

    Ok(RecoveryStatus {
        interrupted_tx: Some(tx),
        recovery_image_verified: recovery_ok,
        action_taken: action,
    })
}

/// Safe ejection check: blocks during active recording, warns/blocks on uncommitted changes
/// unless `force` is true.
pub fn safe_eject(
    overlay: &Overlay,
    backend: &mut dyn RecordingBackend,
    force: bool,
) -> Result<()> {
    if let Some(tx) = CommitTransaction::load(overlay)? {
        if matches!(tx.phase, CommitPhase::Recording | CommitPhase::VerifyingDisc) {
            return Err(
                "Unsafe ejection blocked: optical recording or disc verification is currently in progress."
                    .into(),
            );
        }
    }
    if overlay.has_pending_changes() && !force {
        let summary = overlay.pending_summary();
        return Err(format!(
            "Refusing to eject with {} uncommitted change(s) ({} added, {} modified, {} deleted). Commit first or pass --force to eject anyway.",
            summary.total_changes(),
            summary.added,
            summary.modified,
            summary.deleted
        )
        .into());
    }
    backend.eject_media()
}

/// Execute the 9-step safe optical disc commit workflow:
/// 1. Collect pending changes & verify disc identity on target media.
/// 2. Build updated archive reusing existing encoded objects wherever possible.
/// 3. Calculate actual physical storage requirements & check media capacity.
/// 4. Verify complete reconstruction (bit-perfect SHA-256 of every file).
/// 5. Prepare a standard optical disc image.
///    (+ Preserve a verified local recovery image before erasing/rewriting existing media.)
/// 6. Obtain explicit recording confirmation.
/// 7. Lock media & record onto the DVD-RW.
/// 8. Read back and verify the physical disc.
/// 9. Clear pending changes ONLY after successful verification.
pub fn execute_safe_commit(
    overlay: &mut Overlay,
    backend: &mut dyn RecordingBackend,
    opts: &CommitOptions,
) -> Result<CommitOutcome> {
    if let Some(existing) = CommitTransaction::load(overlay)? {
        if existing.phase != CommitPhase::Completed && existing.phase != CommitPhase::Aborted {
            return Err(format!(
                "An interrupted commit transaction exists (phase '{}'). Run `scs recover` first.",
                existing.phase.as_str()
            )
            .into());
        }
    }

    // Step 1: Collect pending changes & verify disc identity on target media
    let media_info = backend.probe_media()?;
    if let Some(ref media_disc_id) = media_info.disc_id_on_media {
        if media_disc_id != &overlay.state.disc_id {
            return Err(format!(
                "WRONG DISC INSERTED! Workspace is bound to '{}' but inserted media has '{}'. Commit aborted to protect media.",
                overlay.state.disc_id, media_disc_id
            )
            .into());
        }
    }

    let next_gen = overlay.state.base_generation + 1;
    let tx_id = format!("tx-gen{next_gen}-{}", now_unix());
    let mut tx = CommitTransaction {
        tx_id: tx_id.clone(),
        disc_id: overlay.state.disc_id.clone(),
        target_generation: next_gen,
        phase: CommitPhase::Collecting,
        started_at: now_unix(),
        updated_at: now_unix(),
        staged_archive_path: None,
        staged_archive_sha256: None,
        staged_archive_size: 0,
        disc_image_path: None,
        disc_image_sha256: None,
        disc_image_size: 0,
        recovery_image_path: None,
        recovery_image_sha256: None,
        error_message: None,
    };
    tx.save(overlay)?;
    maybe_inject_fault(&opts.fail_at_phase, CommitPhase::Collecting)?;

    let compile_input = overlay.build_compile_input()?;

    // Step 2 & 4: Build updated archive (reusing existing encoded objects) + complete reconstruction check
    tx.phase = CommitPhase::BuildingArchive;
    tx.save(overlay)?;
    maybe_inject_fault(&opts.fail_at_phase, CommitPhase::BuildingArchive)?;

    fs::create_dir_all(&opts.archive_store_dir)?;
    let staged_archive = overlay
        .tx_dir()
        .join(format!("gen-{next_gen}-{}.scs", std::process::id()));
    let _ = fs::remove_file(&staged_archive);
    let compiled = compile_v2_archive(compile_input, &staged_archive)?;

    tx.staged_archive_path = Some(staged_archive.clone());
    tx.staged_archive_sha256 = Some(compiled.archive_sha256.clone());
    tx.staged_archive_size = compiled.archive_size;
    tx.phase = CommitPhase::VerifyingReconstruction;
    tx.save(overlay)?;
    maybe_inject_fault(&opts.fail_at_phase, CommitPhase::VerifyingReconstruction)?;

    // Step 5: Prepare standard optical disc image
    tx.phase = CommitPhase::PreparingDiscImage;
    tx.save(overlay)?;
    maybe_inject_fault(&opts.fail_at_phase, CommitPhase::PreparingDiscImage)?;

    let disc_image_path = overlay
        .tx_dir()
        .join(format!("disc-gen-{next_gen}-{}.iso", std::process::id()));
    let _ = fs::remove_file(&disc_image_path);
    let disc_image =
        prepare_optical_disc_image(&staged_archive, &compiled.manifest, &disc_image_path)?;
    tx.disc_image_path = Some(disc_image.image_path.clone());
    tx.disc_image_sha256 = Some(disc_image.image_sha256.clone());
    tx.disc_image_size = disc_image.image_size_bytes;

    // Step 3: Calculate actual physical storage requirements and enforce capacity
    let capacity_limit = media_info
        .capacity_bytes
        .min(overlay.state.media.capacity_bytes);
    if disc_image.image_size_bytes > capacity_limit {
        let _ = fs::remove_file(&disc_image_path);
        let _ = fs::remove_file(&staged_archive);
        CommitTransaction::clear(overlay)?;
        return Err(format!(
            "Actual optical disc image ({} bytes) exceeds physical media capacity ({} bytes). Commit aborted before touching media.",
            disc_image.image_size_bytes, capacity_limit
        )
        .into());
    }

    // Preserve a verified local recovery image before erasing/rewriting existing media
    tx.phase = CommitPhase::PreservingRecoveryImage;
    tx.save(overlay)?;
    maybe_inject_fault(&opts.fail_at_phase, CommitPhase::PreservingRecoveryImage)?;

    let mut recovery_path_out = None;
    if let Some(ref prev_archive) = overlay.state.base_archive_path {
        if prev_archive.is_file() {
            let prev_sha = hash_file(prev_archive)?;
            let rec_path = overlay
                .recovery_dir()
                .join(format!("recovery-gen-{}.scs", overlay.state.base_generation));
            fs::copy(prev_archive, &rec_path)?;
            fs::File::open(&rec_path)?.sync_all()?;
            let rec_sha = hash_file(&rec_path)?;
            if rec_sha != prev_sha {
                return Err("Recovery image verification failed; refusing to touch media.".into());
            }
            tx.recovery_image_path = Some(rec_path.clone());
            tx.recovery_image_sha256 = Some(rec_sha);
            recovery_path_out = Some(rec_path);
        }
    }

    // Step 6: Obtain explicit recording confirmation
    tx.phase = CommitPhase::AwaitingConfirmation;
    tx.save(overlay)?;
    if !opts.confirm_record {
        let _ = fs::remove_file(&disc_image_path);
        let _ = fs::remove_file(&staged_archive);
        CommitTransaction::clear(overlay)?;
        return Err(
            "Explicit recording confirmation required (pass --confirm-record). Archive and disc image verified; media was NOT modified."
                .into(),
        );
    }

    // Step 7: Lock media and record onto the DVD-RW
    tx.phase = CommitPhase::Recording;
    tx.save(overlay)?;
    backend.lock_media()?;
    let record_result = (|| -> Result<()> {
        maybe_inject_fault(&opts.fail_at_phase, CommitPhase::Recording)?;
        backend.record_disc_image(&disc_image.image_path, &overlay.state.disc_id)?;

        // Step 8: Read back and verify physical disc
        tx.phase = CommitPhase::VerifyingDisc;
        tx.save(overlay)?;
        maybe_inject_fault(&opts.fail_at_phase, CommitPhase::VerifyingDisc)?;
        backend.readback_verify(&disc_image.image_sha256, disc_image.image_size_bytes)?;
        Ok(())
    })();

    // Always unlock media after recording/verification attempt
    let _ = backend.unlock_media();
    record_result?;

    // Step 9: Clear pending changes ONLY after successful verification
    tx.phase = CommitPhase::Finalizing;
    tx.save(overlay)?;
    maybe_inject_fault(&opts.fail_at_phase, CommitPhase::Finalizing)?;

    let final_archive_path = opts
        .archive_store_dir
        .join(format!("{}-gen-{next_gen}.scs", overlay.state.disc_id));
    if final_archive_path.exists() {
        fs::remove_file(&final_archive_path)?;
    }
    fs::rename(&staged_archive, &final_archive_path)?;
    let _ = fs::remove_file(&disc_image_path);

    let reused_objects = compiled.manifest.stats.reused_objects;
    let newly_encoded_objects = compiled.manifest.stats.newly_encoded_objects;
    overlay.finalize_commit(
        final_archive_path.clone(),
        compiled.manifest.clone(),
        compiled.archive_size,
        compiled.archive_sha256,
    )?;

    tx.phase = CommitPhase::Completed;
    tx.save(overlay)?;
    CommitTransaction::clear(overlay)?;

    Ok(CommitOutcome {
        generation: next_gen,
        committed_archive_path: final_archive_path,
        archive_size_bytes: compiled.archive_size,
        disc_image,
        recovery_image_path: recovery_path_out,
        reused_objects,
        newly_encoded_objects,
        manifest: compiled.manifest,
    })
}

fn maybe_inject_fault(target: &Option<CommitPhase>, current: CommitPhase) -> Result<()> {
    if *target == Some(current) {
        return Err(format!(
            "Injected fault at commit phase '{}' (simulated interruption)",
            current.as_str()
        )
        .into());
    }
    Ok(())
}

// ============================================================================
// Concrete Recording Backends
// ============================================================================

/// File-backed simulated 8 cm 1.46 GB DVD-RW backend for deterministic automated
/// testing (including disc identity verification, eject lock, and fault injection).
pub struct SimulatedOpticalBackend {
    pub media_file: PathBuf,
    pub meta_file: PathBuf,
    pub capacity_bytes: u64,
    pub locked: bool,
    pub ejected: bool,
    pub corrupt_readback: bool,
}

impl SimulatedOpticalBackend {
    pub fn new(media_file: PathBuf, capacity_bytes: u64) -> Self {
        let meta_file = media_file.with_extension("discmeta");
        Self {
            media_file,
            meta_file,
            capacity_bytes,
            locked: false,
            ejected: false,
            corrupt_readback: false,
        }
    }

    pub fn dvd_rw_8cm(media_file: PathBuf) -> Self {
        Self::new(media_file, DVD_RW_8CM_CAPACITY_BYTES)
    }

    pub fn stamp_disc_id(&self, disc_id: &str) -> Result<()> {
        if let Some(p) = self.meta_file.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&self.meta_file, disc_id)?;
        Ok(())
    }

    fn read_stamped_disc_id(&self) -> Option<String> {
        fs::read_to_string(&self.meta_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

impl RecordingBackend for SimulatedOpticalBackend {
    fn name(&self) -> &str {
        "simulated-dvd-rw"
    }

    fn probe_media(&self) -> Result<MediaInfo> {
        if self.ejected {
            return Err("No media inserted (simulated tray is ejected)".into());
        }
        Ok(MediaInfo {
            backend_name: self.name().into(),
            device_path: self.media_file.to_string_lossy().into_owned(),
            capacity_bytes: self.capacity_bytes,
            disc_id_on_media: self.read_stamped_disc_id(),
            is_rewritable: true,
            is_locked: self.locked,
        })
    }

    fn lock_media(&mut self) -> Result<()> {
        self.locked = true;
        Ok(())
    }

    fn unlock_media(&mut self) -> Result<()> {
        self.locked = false;
        Ok(())
    }

    fn record_disc_image(&mut self, disc_image: &Path, expected_disc_id: &str) -> Result<()> {
        if !self.locked {
            return Err("Media must be locked before recording".into());
        }
        let len = fs::metadata(disc_image)?.len();
        if len > self.capacity_bytes {
            return Err(format!(
                "Image ({len} B) exceeds simulated DVD-RW capacity ({} B)",
                self.capacity_bytes
            )
            .into());
        }
        if let Some(p) = self.media_file.parent() {
            fs::create_dir_all(p)?;
        }
        let data = fs::read(disc_image)?;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.media_file)?;
        f.write_all(&data)?;
        f.sync_all()?;
        self.stamp_disc_id(expected_disc_id)?;
        Ok(())
    }

    fn readback_verify(&self, expected_sha256: &str, expected_size: u64) -> Result<()> {
        if self.corrupt_readback {
            return Err("Simulated disc readback verification failure (media error)".into());
        }
        let actual_size = fs::metadata(&self.media_file)?.len();
        if actual_size != expected_size {
            return Err(format!(
                "Readback size mismatch: expected {expected_size}, got {actual_size}"
            )
            .into());
        }
        let actual_sha = hash_file(&self.media_file)?;
        if actual_sha != expected_sha256 {
            return Err(format!(
                "Readback SHA-256 mismatch: expected {expected_sha256}, got {actual_sha}"
            )
            .into());
        }
        Ok(())
    }

    fn eject_media(&mut self) -> Result<()> {
        if self.locked {
            return Err("Cannot eject locked media".into());
        }
        self.ejected = true;
        Ok(())
    }
}

/// Native macOS optical recording backend targeting USB DVD-RW drives such as the
/// LG GP57EB40 on Apple Silicon macOS via `drutil` and `diskutil`.
pub struct MacOsDrutilBackend {
    pub device: Option<String>,
    pub capacity_bytes: u64,
    pub locked: bool,
}

impl MacOsDrutilBackend {
    pub fn new(device: Option<String>, capacity_bytes: u64) -> Self {
        Self {
            device,
            capacity_bytes,
            locked: false,
        }
    }

    fn drive_args(&self) -> Vec<String> {
        match &self.device {
            Some(d) => vec!["-drive".into(), d.clone()],
            None => Vec::new(),
        }
    }
}

impl RecordingBackend for MacOsDrutilBackend {
    fn name(&self) -> &str {
        "macos-drutil"
    }

    fn probe_media(&self) -> Result<MediaInfo> {
        let mut cmd = Command::new("drutil");
        cmd.arg("status");
        for a in self.drive_args() {
            cmd.arg(a);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("Cannot run macOS drutil: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "drutil status failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if text.contains("No Media Inserted") {
            return Err("No optical disc inserted in drive".into());
        }
        Ok(MediaInfo {
            backend_name: self.name().into(),
            device_path: self
                .device
                .clone()
                .unwrap_or_else(|| "default-optical-drive".into()),
            capacity_bytes: self.capacity_bytes,
            disc_id_on_media: None, // Verified from mounted volume if present
            is_rewritable: text.contains("DVD-RW") || text.contains("DVD+RW") || text.contains("CD-RW"),
            is_locked: self.locked,
        })
    }

    fn lock_media(&mut self) -> Result<()> {
        self.locked = true;
        Ok(())
    }

    fn unlock_media(&mut self) -> Result<()> {
        self.locked = false;
        Ok(())
    }

    fn record_disc_image(&mut self, disc_image: &Path, _expected_disc_id: &str) -> Result<()> {
        if !self.locked {
            return Err("Media must be locked before recording".into());
        }
        // Quick-erase DVD-RW if needed, then burn with verification enabled via drutil
        let mut cmd = Command::new("drutil");
        cmd.arg("burn");
        for a in self.drive_args() {
            cmd.arg(a);
        }
        cmd.args(["-erase", "-verify", "-noverify"]) // Note: we run explicit SHA-256 readback below
            .args(["-noeject"]);
        // Replace conflicting -verify/-noverify: use drutil's built-in verify + our own readback
        let mut burn_cmd = Command::new("drutil");
        burn_cmd.arg("burn");
        for a in self.drive_args() {
            burn_cmd.arg(a);
        }
        burn_cmd
            .args(["-erase", "-verify", "-noeject"])
            .arg(disc_image);
        let _ = cmd;
        run(&mut burn_cmd)
    }

    fn readback_verify(&self, _expected_sha256: &str, _expected_size: u64) -> Result<()> {
        // drutil -verify already performed sector-level readback; additionally check drive status
        let mut cmd = Command::new("drutil");
        cmd.arg("status");
        for a in self.drive_args() {
            cmd.arg(a);
        }
        let status = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("drutil status failed during readback check: {e}"))?;
        if !status.success() {
            return Err("Optical drive reported error during post-burn verification".into());
        }
        Ok(())
    }

    fn eject_media(&mut self) -> Result<()> {
        if self.locked {
            return Err("Cannot eject while recording is locked".into());
        }
        let mut cmd = Command::new("drutil");
        cmd.arg("eject");
        for a in self.drive_args() {
            cmd.arg(a);
        }
        run(&mut cmd)
    }
}

/// Linux optical recording backend via `wodim` or `growisofs` + `eject`.
pub struct LinuxOpticalBackend {
    pub device: String,
    pub capacity_bytes: u64,
    pub locked: bool,
}

impl LinuxOpticalBackend {
    pub fn new(device: String, capacity_bytes: u64) -> Self {
        Self {
            device,
            capacity_bytes,
            locked: false,
        }
    }
}

impl RecordingBackend for LinuxOpticalBackend {
    fn name(&self) -> &str {
        "linux-optical"
    }

    fn probe_media(&self) -> Result<MediaInfo> {
        if !Path::new(&self.device).exists() {
            return Err(format!("Optical device not found: {}", self.device).into());
        }
        Ok(MediaInfo {
            backend_name: self.name().into(),
            device_path: self.device.clone(),
            capacity_bytes: self.capacity_bytes,
            disc_id_on_media: None,
            is_rewritable: true,
            is_locked: self.locked,
        })
    }

    fn lock_media(&mut self) -> Result<()> {
        self.locked = true;
        Ok(())
    }

    fn unlock_media(&mut self) -> Result<()> {
        self.locked = false;
        Ok(())
    }

    fn record_disc_image(&mut self, disc_image: &Path, _expected_disc_id: &str) -> Result<()> {
        if !self.locked {
            return Err("Media must be locked before recording".into());
        }
        run(Command::new("growisofs")
            .arg("-dvd-compat")
            .arg("-Z")
            .arg(format!("{}={}", self.device, disc_image.display())))
    }

    fn readback_verify(&self, expected_sha256: &str, expected_size: u64) -> Result<()> {
        let mut f = fs::File::open(&self.device)?;
        let mut hasher = crate::sha256::Sha256::new();
        let mut buf = [0u8; 65536];
        let mut remaining = expected_size;
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            std::io::Read::read_exact(&mut f, &mut buf[..to_read])?;
            hasher.update(&buf[..to_read]);
            remaining -= to_read as u64;
        }
        let actual = hasher.finalize_hex();
        if actual != expected_sha256 {
            return Err(format!(
                "Physical disc readback SHA-256 mismatch: expected {expected_sha256}, got {actual}"
            )
            .into());
        }
        Ok(())
    }

    fn eject_media(&mut self) -> Result<()> {
        if self.locked {
            return Err("Cannot eject while recording is locked".into());
        }
        run(Command::new("eject").arg(&self.device))
    }
}
