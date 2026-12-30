//! Versioned, platform-independent JSON command & event interface for native GUI frontends
//! (macOS SwiftUI/AppKit, Linux FLTK, Windows Win32).
//!
//! Guiding principle: "One storage engine, several native faces."
//! All compression, deduplication, allocation, capacity reporting, optical recording,
//! and recovery logic stays in Rust; frontends communicate exclusively via newline-delimited
//! JSON over stdio (`scs [--workspace DIR] gui-engine`).

use crate::{
    capacity::CapacityReport,
    check,
    classify::ImportMode,
    discovery::{discover_default_media, discover_in_roots, inspect_open_target},
    json::{parse_json, JsonValue},
    manifest::{extract_v2_archive, try_read_manifest, MediaProfile},
    optical::{
        block_device::SimulatedOpticalBlockDevice,
        execute_safe_commit,
        mmc::probe_host_optical_drive,
        recover_interrupted_commit,
        rings::IncrementalRingEngine,
        safe_eject, CommitOptions, CommitTransaction, LinuxOpticalBackend, MacOsDrutilBackend,
        RecordingBackend, SimulatedOpticalBackend,
    },
    overlay::Overlay,
    Result,
};
use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub const ENGINE_PROTOCOL_VERSION: &str = "1.1";
pub const ENGINE_VERSION: &str = "0.3.0-alpha.1";

/// Structured event emitter used to stream progress updates to frontends.
pub type EventSink<'a> = &'a mut dyn FnMut(&JsonValue);

pub struct EngineSession {
    pub workspace: PathBuf,
    pub cancel_flag: Arc<AtomicBool>,
    pub recording_active: bool,
}

impl EngineSession {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            recording_active: false,
        }
    }

    pub fn request_cancel(&self) -> bool {
        if self.recording_active {
            // Never allow unsafe interruption during physical recording!
            return false;
        }
        self.cancel_flag.store(true, Ordering::SeqCst);
        true
    }

    pub fn clear_cancel(&self) {
        self.cancel_flag.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }

    /// Handle a single JSON request line, emitting zero or more progress events
    /// via `emit` and returning the final structured response JSON.
    pub fn handle_line(&mut self, line: &str, emit: EventSink<'_>) -> (JsonValue, bool) {
        let req = match parse_json(line) {
            Ok(v) => v,
            Err(e) => return (err_response(0, "INVALID_JSON", &e), false),
        };
        let id = req.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        let Some(cmd) = req.get("cmd").and_then(|v| v.as_str()) else {
            return (err_response(id, "MISSING_CMD", "Missing 'cmd' field"), false);
        };
        let params = req.get("params");

        if cmd == "shutdown" {
            let mut d = BTreeMap::new();
            d.insert("bye".into(), JsonValue::Bool(true));
            return (ok_response(id, JsonValue::Object(d)), true);
        }

        if cmd == "cancel" {
            let accepted = self.request_cancel();
            let mut d = BTreeMap::new();
            d.insert("accepted".into(), JsonValue::Bool(accepted));
            d.insert(
                "reason".into(),
                JsonValue::Str(if accepted {
                    "Cancellation requested at next safe boundary".into()
                } else {
                    "Cannot interrupt while physical optical recording is active".into()
                }),
            );
            return (ok_response(id, JsonValue::Object(d)), false);
        }

        self.clear_cancel();

        let resp = match cmd {
            "hello" => self.cmd_hello(id),
            "discover_media" => self.cmd_discover_media(id, params),
            "open_target" => self.cmd_open_target(id, params),
            "init" => self.cmd_init(id, params),
            "attach" => self.cmd_attach(id, params),
            "status" => self.cmd_status(id),
            "capacity" => self.cmd_capacity(id),
            "drive_probe" => self.cmd_drive_probe(id, params),
            "import" => self.cmd_import(id, params, emit),
            "extract" => self.cmd_extract(id, params, emit),
            "verify" => self.cmd_verify(id, params, emit),
            "commit" => self.cmd_commit(id, params, emit),
            "discard_pending" => self.cmd_discard_pending(id),
            "recover" => self.cmd_recover(id),
            "eject" => self.cmd_eject(id, params),
            "coordinated_eject" => self.cmd_coordinated_eject(id, params),
            "mount_info" => self.cmd_mount_info(id, params),
            other => err_response(id, "UNKNOWN_CMD", &format!("Unknown command '{other}'")),
        };
        (resp, false)
    }

    fn cmd_hello(&self, id: u64) -> JsonValue {
        let caps = probe_host_optical_drive(None);
        let mut d = BTreeMap::new();
        d.insert(
            "protocol".into(),
            JsonValue::Str(ENGINE_PROTOCOL_VERSION.into()),
        );
        d.insert(
            "engine_version".into(),
            JsonValue::Str(ENGINE_VERSION.into()),
        );
        d.insert("platform".into(), JsonValue::Str(std::env::consts::OS.into()));
        d.insert("arch".into(), JsonValue::Str(std::env::consts::ARCH.into()));
        d.insert(
            "workspace".into(),
            JsonValue::Str(self.workspace.to_string_lossy().into_owned()),
        );
        d.insert(
            "workspace_initialized".into(),
            JsonValue::Bool(self.workspace.join("state.json").is_file()),
        );
        d.insert(
            "file_manager_backend".into(),
            JsonValue::Str(platform_mount_backend().into()),
        );
        d.insert("hardware".into(), drive_caps_json(&caps));
        ok_response(id, JsonValue::Object(d))
    }

    fn cmd_init(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        let label = params
            .and_then(|p| p.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("Scriptosyne");
        let media_name = params
            .and_then(|p| p.get("media"))
            .and_then(|v| v.as_str())
            .unwrap_or("dvd-rw-8cm");
        let media = match media_name {
            "dvd-rw-12cm" => MediaProfile::dvd_rw_12cm(),
            _ => MediaProfile::dvd_rw_8cm(),
        };
        match Overlay::init_new(&self.workspace, label, media) {
            Ok(ov) => {
                let mut d = BTreeMap::new();
                d.insert("disc_id".into(), JsonValue::Str(ov.state.disc_id));
                d.insert("volume_label".into(), JsonValue::Str(ov.state.volume_label));
                d.insert("media".into(), JsonValue::Str(ov.state.media.name));
                d.insert(
                    "capacity_bytes".into(),
                    JsonValue::Uint(ov.state.media.capacity_bytes),
                );
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => err_response(id, "INIT_FAILED", &e.to_string()),
        }
    }

    fn cmd_attach(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        let Some(archive_path) = params
            .and_then(|p| p.get("archive_path"))
            .and_then(|v| v.as_str())
        else {
            return err_response(id, "INVALID_PARAMS", "Missing 'archive_path'");
        };
        match Overlay::open_with_archive(&self.workspace, Path::new(archive_path)) {
            Ok(ov) => {
                let mut d = BTreeMap::new();
                d.insert("disc_id".into(), JsonValue::Str(ov.state.disc_id));
                d.insert("volume_label".into(), JsonValue::Str(ov.state.volume_label));
                d.insert("generation".into(), JsonValue::Uint(ov.state.base_generation));
                d.insert("media".into(), JsonValue::Str(ov.state.media.name));
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => {
                let msg = e.to_string();
                let code = if msg.contains("identity mismatch") {
                    "DISC_ID_MISMATCH"
                } else {
                    "ATTACH_FAILED"
                };
                err_response(id, code, &msg)
            }
        }
    }

    fn cmd_status(&self, id: u64) -> JsonValue {
        let ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };
        let summary = ov.pending_summary();
        let tx = CommitTransaction::load(&ov).ok().flatten();

        let mut d = BTreeMap::new();
        d.insert("disc_id".into(), JsonValue::Str(ov.state.disc_id.clone()));
        d.insert(
            "volume_label".into(),
            JsonValue::Str(ov.state.volume_label.clone()),
        );
        d.insert("media".into(), JsonValue::Str(ov.state.media.name.clone()));
        d.insert(
            "capacity_bytes".into(),
            JsonValue::Uint(ov.state.media.capacity_bytes),
        );
        d.insert("generation".into(), JsonValue::Uint(ov.state.base_generation));
        d.insert(
            "has_pending_changes".into(),
            JsonValue::Bool(ov.has_pending_changes()),
        );
        d.insert(
            "pending_total".into(),
            JsonValue::Uint(summary.total_changes() as u64),
        );
        d.insert("pending_added".into(), JsonValue::Uint(summary.added as u64));
        d.insert(
            "pending_modified".into(),
            JsonValue::Uint(summary.modified as u64),
        );
        d.insert(
            "pending_deleted".into(),
            JsonValue::Uint(summary.deleted as u64),
        );
        d.insert(
            "pending_metadata_moves".into(),
            JsonValue::Uint(summary.metadata_moves as u64),
        );
        d.insert(
            "pending_staged_bytes".into(),
            JsonValue::Uint(summary.staged_bytes),
        );
        if let Some(t) = tx {
            let mut tm = BTreeMap::new();
            tm.insert("tx_id".into(), JsonValue::Str(t.tx_id));
            tm.insert("phase".into(), JsonValue::Str(t.phase.as_str().into()));
            tm.insert(
                "has_recovery_image".into(),
                JsonValue::Bool(t.recovery_image_path.is_some()),
            );
            d.insert("active_transaction".into(), JsonValue::Object(tm));
        } else {
            d.insert("active_transaction".into(), JsonValue::Null);
        }
        ok_response(id, JsonValue::Object(d))
    }

    fn cmd_capacity(&self, id: u64) -> JsonValue {
        let ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };
        let report = CapacityReport::compute(&ov, None);
        ok_response(id, report.to_json())
    }

    fn cmd_drive_probe(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        let dev = params.and_then(|p| p.get("device")).and_then(|v| v.as_str());
        let caps = probe_host_optical_drive(dev);
        ok_response(id, drive_caps_json(&caps))
    }

    fn cmd_import(&self, id: u64, params: Option<&JsonValue>, emit: EventSink<'_>) -> JsonValue {
        let Some(p) = params else {
            return err_response(id, "INVALID_PARAMS", "Missing params for import");
        };
        let Some(paths_arr) = p.get("paths").and_then(|v| v.as_array()) else {
            return err_response(id, "INVALID_PARAMS", "Missing 'paths' array");
        };
        let mode_str = p
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("auto");
        let mode = match mode_str {
            "auto" => ImportMode::Auto,
            "preserve" => ImportMode::Preserve,
            "manual" => ImportMode::Manual,
            other => {
                return err_response(
                    id,
                    "INVALID_PARAMS",
                    &format!("Unknown import mode '{other}'"),
                )
            }
        };
        let dest = p.get("dest_folder").and_then(|v| v.as_str());

        let mut ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };

        let total = paths_arr.len().max(1);
        let mut imported_vpaths = Vec::new();
        let mut conflicts_renamed = 0u64;

        for (idx, item) in paths_arr.iter().enumerate() {
            if self.is_cancelled() {
                return err_response(
                    id,
                    "CANCELLED",
                    "Import cancelled at safe file boundary",
                );
            }
            let Some(host_path) = item.as_str() else {
                continue;
            };
            let pct = ((idx * 100) / total) as u64;
            emit(&progress_event(
                id,
                "importing",
                pct,
                &format!("Importing {host_path}"),
                true,
            ));
            match ov.import_path(Path::new(host_path), mode, dest) {
                Ok(rep) => {
                    conflicts_renamed += rep.conflicts_renamed as u64;
                    for (_, vp) in rep.imported_files {
                        imported_vpaths.push(JsonValue::Str(vp));
                    }
                }
                Err(e) => return err_response(id, "IMPORT_FAILED", &e.to_string()),
            }
        }

        emit(&progress_event(
            id,
            "importing",
            100,
            &format!("Staged {} file(s) in overlay", imported_vpaths.len()),
            false,
        ));

        let mut d = BTreeMap::new();
        d.insert("mode".into(), JsonValue::Str(mode.as_str().into()));
        d.insert(
            "imported_count".into(),
            JsonValue::Uint(imported_vpaths.len() as u64),
        );
        d.insert(
            "conflicts_renamed".into(),
            JsonValue::Uint(conflicts_renamed),
        );
        d.insert("virtual_paths".into(), JsonValue::Array(imported_vpaths));
        ok_response(id, JsonValue::Object(d))
    }

    fn cmd_extract(&self, id: u64, params: Option<&JsonValue>, emit: EventSink<'_>) -> JsonValue {
        let Some(p) = params else {
            return err_response(id, "INVALID_PARAMS", "Missing params for extract");
        };
        let Some(archive) = p.get("archive_path").and_then(|v| v.as_str()) else {
            return err_response(id, "INVALID_PARAMS", "Missing 'archive_path'");
        };
        let Some(dest) = p.get("dest_dir").and_then(|v| v.as_str()) else {
            return err_response(id, "INVALID_PARAMS", "Missing 'dest_dir'");
        };
        emit(&progress_event(
            id,
            "extracting",
            15,
            "Verifying archive integrity before extraction",
            true,
        ));
        let archive_p = Path::new(archive);
        let dest_p = Path::new(dest);
        let res = match try_read_manifest(archive_p) {
            Ok(Some(_)) => extract_v2_archive(archive_p, dest_p).map(|m| m.entries.len() as u64),
            Ok(None) => check(archive_p)
                .and_then(|()| crate::extract(archive_p, dest_p))
                .map(|()| 0),
            Err(e) => Err(e),
        };
        match res {
            Ok(entries) => {
                emit(&progress_event(
                    id,
                    "extracting",
                    100,
                    "Extraction complete and SHA-256 verified",
                    false,
                ));
                let mut d = BTreeMap::new();
                d.insert("dest_dir".into(), JsonValue::Str(dest.into()));
                d.insert("entries_restored".into(), JsonValue::Uint(entries));
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => err_response(id, "EXTRACT_FAILED", &e.to_string()),
        }
    }

    fn cmd_verify(&self, id: u64, params: Option<&JsonValue>, emit: EventSink<'_>) -> JsonValue {
        let explicit_archive = params
            .and_then(|p| p.get("archive_path"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let target = match explicit_archive {
            Some(p) => p,
            None => match Overlay::open_existing(&self.workspace) {
                Ok(ov) => match ov.state.base_archive_path {
                    Some(p) => p,
                    None => {
                        return err_response(
                            id,
                            "NO_COMMITTED_ARCHIVE",
                            "No committed archive exists yet; commit changes first or specify archive_path",
                        )
                    }
                },
                Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
            },
        };

        emit(&progress_event(
            id,
            "verifying",
            25,
            &format!("Checking block integrity of {}", target.display()),
            true,
        ));
        if let Err(e) = check(&target) {
            return err_response(id, "INTEGRITY_FAILED", &e.to_string());
        }
        emit(&progress_event(
            id,
            "verifying",
            100,
            "Integrity verification passed",
            false,
        ));
        let mut d = BTreeMap::new();
        d.insert("verified".into(), JsonValue::Bool(true));
        d.insert(
            "archive_path".into(),
            JsonValue::Str(target.to_string_lossy().into_owned()),
        );
        if let Ok(Some(m)) = try_read_manifest(&target) {
            d.insert("disc_id".into(), JsonValue::Str(m.disc_id));
            d.insert("generation".into(), JsonValue::Uint(m.generation));
            d.insert("entries".into(), JsonValue::Uint(m.entries.len() as u64));
        }
        ok_response(id, JsonValue::Object(d))
    }

    fn cmd_commit(
        &mut self,
        id: u64,
        params: Option<&JsonValue>,
        emit: EventSink<'_>,
    ) -> JsonValue {
        let confirm = params
            .and_then(|p| p.get("confirm_record"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !confirm {
            return err_response(
                id,
                "CONFIRMATION_REQUIRED",
                "Explicit confirmation (confirm_record=true) is required before recording or erasing optical media",
            );
        }

        let mut ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };

        let mode = params
            .and_then(|p| p.get("mode"))
            .and_then(|v| v.as_str())
            .unwrap_or("auto");
        let sim_block_dev = params
            .and_then(|p| p.get("sim_block_device"))
            .and_then(|v| v.as_str());

        // Automatically select incremental recording ONLY when hardware support is established
        // (or when explicitly targeting a simulated Restricted Overwrite block device).
        let use_incremental = match mode {
            "incremental" => true,
            "full" => false,
            _ => {
                if sim_block_dev.is_some() {
                    true
                } else {
                    probe_host_optical_drive(
                        params.and_then(|p| p.get("device")).and_then(|v| v.as_str()),
                    )
                    .can_write_incrementally()
                }
            }
        };

        if use_incremental {
            let Some(dev_path) = sim_block_dev else {
                return err_response(
                    id,
                    "INCREMENTAL_UNSUPPORTED",
                    "Incremental hardware recording is not yet active on this drive; falling back to safe full-disc mode is recommended",
                );
            };
            emit(&progress_event(
                id,
                "recording_incremental",
                30,
                "Recording incremental ECC-aligned ring extents (do not eject)",
                false,
            ));
            self.recording_active = true;
            let res = (|| -> Result<JsonValue> {
                let p = PathBuf::from(dev_path);
                let mut dev = if p.is_file() {
                    SimulatedOpticalBlockDevice::open_existing(p)?
                } else {
                    SimulatedOpticalBlockDevice::create(p, ov.state.media.capacity_bytes)?
                };
                let mut engine = match IncrementalRingEngine::open_and_recover(&mut dev) {
                    Ok(e) => e,
                    Err(_) => IncrementalRingEngine::format_new(
                        &mut dev,
                        &ov.state.disc_id,
                        &ov.state.volume_label,
                    )?,
                };
                let rep = engine.commit_incremental(&mut dev, &mut ov)?;
                let mut d = BTreeMap::new();
                d.insert("strategy".into(), JsonValue::Str("incremental".into()));
                d.insert("generation".into(), JsonValue::Uint(rep.generation));
                d.insert(
                    "logical_bytes_modified".into(),
                    JsonValue::Uint(rep.logical_bytes_modified),
                );
                d.insert(
                    "physical_bytes_rewritten".into(),
                    JsonValue::Uint(rep.physical_bytes_rewritten),
                );
                d.insert(
                    "physical_write_ops".into(),
                    JsonValue::Uint(rep.physical_write_ops),
                );
                d.insert(
                    "dedup_reused_objects".into(),
                    JsonValue::Uint(rep.dedup_reused_objects),
                );
                Ok(ok_response(id, JsonValue::Object(d)))
            })();
            self.recording_active = false;
            emit(&progress_event(
                id,
                "verifying_disc",
                100,
                "Incremental recording and block verification complete",
                false,
            ));
            return match res {
                Ok(v) => v,
                Err(e) => err_response(id, "COMMIT_FAILED", &e.to_string()),
            };
        }

        // Safe full-disc rewriting fallback (always operational!)
        let simulation = params
            .and_then(|p| p.get("simulation"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let backend_kind = params
            .and_then(|p| p.get("backend"))
            .and_then(|v| v.as_str())
            .unwrap_or(if simulation {
                "sim"
            } else if cfg!(target_os = "macos") {
                "macos"
            } else {
                "linux"
            });
        if simulation && backend_kind != "sim" {
            return err_response(
                id,
                "SIMULATION_POLICY_VIOLATION",
                "Simulation mode is enabled and cannot invoke a physical recording backend",
            );
        }
        let device = params
            .and_then(|p| p.get("device"))
            .and_then(|v| v.as_str());

        let mut backend: Box<dyn RecordingBackend> = match backend_kind {
            "macos" => Box::new(MacOsDrutilBackend::new(
                device.map(|s| s.to_string()),
                ov.state.media.capacity_bytes,
            )),
            "linux" => Box::new(LinuxOpticalBackend::new(
                device.unwrap_or("/dev/sr0").to_string(),
                ov.state.media.capacity_bytes,
            )),
            "sim" => {
                let Some(sim_p) = device else {
                    return err_response(
                        id,
                        "INVALID_PARAMS",
                        "Simulated backend requires 'device' path",
                    );
                };
                Box::new(SimulatedOpticalBackend::new(
                    PathBuf::from(sim_p),
                    ov.state.media.capacity_bytes,
                ))
            }
            other => {
                return err_response(
                    id,
                    "INVALID_PARAMS",
                    &format!("Unknown backend '{other}'"),
                )
            }
        };

        emit(&progress_event(
            id,
            "building_archive",
            20,
            "Building verified archive and preserving recovery image",
            true,
        ));
        if self.is_cancelled() {
            return err_response(
                id,
                "CANCELLED",
                "Commit cancelled safely before touching optical media",
            );
        }

        emit(&progress_event(
            id,
            "recording",
            60,
            "Recording optical disc and verifying readback (do not eject)",
            false,
        ));
        self.recording_active = true;
        let opts = CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: ov.root.join("committed"),
        };
        let res = execute_safe_commit(&mut ov, backend.as_mut(), &opts);
        self.recording_active = false;

        match res {
            Ok(outcome) => {
                emit(&progress_event(
                    id,
                    "completed",
                    100,
                    "Disc recorded and verified bit-perfect",
                    false,
                ));
                let mut d = BTreeMap::new();
                d.insert(
                    "strategy".into(),
                    JsonValue::Str("full-disc-fallback".into()),
                );
                d.insert("generation".into(), JsonValue::Uint(outcome.generation));
                d.insert(
                    "archive_size_bytes".into(),
                    JsonValue::Uint(outcome.archive_size_bytes),
                );
                d.insert(
                    "committed_archive_path".into(),
                    JsonValue::Str(outcome.committed_archive_path.to_string_lossy().into_owned()),
                );
                d.insert(
                    "reused_objects".into(),
                    JsonValue::Uint(outcome.reused_objects),
                );
                d.insert(
                    "newly_encoded_objects".into(),
                    JsonValue::Uint(outcome.newly_encoded_objects),
                );
                if let Some(rec) = outcome.recovery_image_path {
                    d.insert(
                        "recovery_image_path".into(),
                        JsonValue::Str(rec.to_string_lossy().into_owned()),
                    );
                }
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => {
                let msg = e.to_string();
                let code = if msg.contains("WRONG DISC") {
                    "DISC_ID_MISMATCH"
                } else {
                    "COMMIT_FAILED"
                };
                err_response(id, code, &msg)
            }
        }
    }

    fn cmd_recover(&self, id: u64) -> JsonValue {
        let mut ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };
        match recover_interrupted_commit(&mut ov) {
            Ok(st) => {
                let mut d = BTreeMap::new();
                d.insert("action_taken".into(), JsonValue::Str(st.action_taken));
                d.insert(
                    "recovery_image_verified".into(),
                    JsonValue::Bool(st.recovery_image_verified),
                );
                d.insert(
                    "had_interrupted_tx".into(),
                    JsonValue::Bool(st.interrupted_tx.is_some()),
                );
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => err_response(id, "RECOVER_FAILED", &e.to_string()),
        }
    }

    fn cmd_eject(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        if self.recording_active {
            return err_response(
                id,
                "UNSAFE_EJECT",
                "Cannot eject while optical recording is in progress",
            );
        }
        let force = params
            .and_then(|p| p.get("force"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let backend_kind = params
            .and_then(|p| p.get("backend"))
            .and_then(|v| v.as_str())
            .unwrap_or(if cfg!(target_os = "macos") {
                "macos"
            } else {
                "linux"
            });
        let device = params
            .and_then(|p| p.get("device"))
            .and_then(|v| v.as_str());

        let ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };
        let mut backend: Box<dyn RecordingBackend> = match backend_kind {
            "macos" => Box::new(MacOsDrutilBackend::new(
                device.map(|s| s.to_string()),
                ov.state.media.capacity_bytes,
            )),
            "linux" => Box::new(LinuxOpticalBackend::new(
                device.unwrap_or("/dev/sr0").to_string(),
                ov.state.media.capacity_bytes,
            )),
            "sim" => {
                let Some(sim_p) = device else {
                    return err_response(id, "INVALID_PARAMS", "Missing 'device' for sim eject");
                };
                Box::new(SimulatedOpticalBackend::new(
                    PathBuf::from(sim_p),
                    ov.state.media.capacity_bytes,
                ))
            }
            other => {
                return err_response(
                    id,
                    "INVALID_PARAMS",
                    &format!("Unknown backend '{other}'"),
                )
            }
        };

        match safe_eject(&ov, backend.as_mut(), force) {
            Ok(()) => {
                let mut d = BTreeMap::new();
                d.insert("ejected".into(), JsonValue::Bool(true));
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => {
                let msg = e.to_string();
                let code = if msg.contains("uncommitted") {
                    "UNCOMMITTED_CHANGES"
                } else if msg.contains("Unsafe ejection") {
                    "UNSAFE_EJECT"
                } else {
                    "EJECT_FAILED"
                };
                err_response(id, code, &msg)
            }
        }
    }

    fn cmd_mount_info(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        let mountpoint = params
            .and_then(|p| p.get("mountpoint"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut d = BTreeMap::new();
        d.insert("platform".into(), JsonValue::Str(std::env::consts::OS.into()));
        d.insert(
            "backend".into(),
            JsonValue::Str(platform_mount_backend().into()),
        );
        d.insert("mountpoint".into(), JsonValue::Str(mountpoint.into()));
        d.insert(
            "workspace".into(),
            JsonValue::Str(self.workspace.to_string_lossy().into_owned()),
        );
        ok_response(id, JsonValue::Object(d))
    }

    fn cmd_discover_media(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        let mount_roots = params
            .and_then(|p| p.get("mount_roots"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(PathBuf::from))
                    .collect::<Vec<_>>()
            });
        let ws_roots = params
            .and_then(|p| p.get("workspace_roots"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(PathBuf::from))
                    .collect::<Vec<_>>()
            });

        let items = match (mount_roots, ws_roots) {
            (Some(mr), Some(wr)) => discover_in_roots(&mr, &wr),
            (Some(mr), None) => discover_in_roots(&mr, &[]),
            (None, Some(wr)) => discover_in_roots(&[], &wr),
            (None, None) => discover_default_media(),
        };
        let arr = items.iter().map(|i| i.to_json()).collect();
        let mut d = BTreeMap::new();
        d.insert("media".into(), JsonValue::Array(arr));
        d.insert("count".into(), JsonValue::Uint(items.len() as u64));
        ok_response(id, JsonValue::Object(d))
    }

    fn cmd_open_target(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        let Some(target) = params.and_then(|p| p.get("path")).and_then(|v| v.as_str()) else {
            return err_response(id, "INVALID_PARAMS", "Missing 'path'");
        };
        match inspect_open_target(Path::new(target)) {
            Ok(item) => ok_response(id, item.to_json()),
            Err(e) => err_response(id, "OPEN_FAILED", &e.to_string()),
        }
    }

    fn cmd_discard_pending(&self, id: u64) -> JsonValue {
        if self.recording_active {
            return err_response(
                id,
                "RECORDING_ACTIVE",
                "Cannot discard pending changes while recording is in progress",
            );
        }
        let mut ov = match Overlay::open_existing(&self.workspace) {
            Ok(o) => o,
            Err(e) => return err_response(id, "WORKSPACE_UNINITIALIZED", &e.to_string()),
        };
        match ov.discard_pending() {
            Ok(count) => {
                let mut d = BTreeMap::new();
                d.insert("discarded_count".into(), JsonValue::Uint(count as u64));
                ok_response(id, JsonValue::Object(d))
            }
            Err(e) => err_response(id, "DISCARD_FAILED", &e.to_string()),
        }
    }

    fn cmd_coordinated_eject(&self, id: u64, params: Option<&JsonValue>) -> JsonValue {
        if self.recording_active {
            return err_response(
                id,
                "UNSAFE_EJECT",
                "Unsafe ejection blocked while recording is in progress",
            );
        }
        let pending_action = params
            .and_then(|p| p.get("pending_action"))
            .and_then(|v| v.as_str())
            .unwrap_or("abort");
        let virtual_mountpoint = params
            .and_then(|p| p.get("mountpoint"))
            .and_then(|v| v.as_str());
        let volume_path = params
            .and_then(|p| p.get("volume_path"))
            .and_then(|v| v.as_str());
        let simulation = params
            .and_then(|p| p.get("simulation"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut retained_pending = false;
        let mut discarded_pending = 0usize;

        if let Ok(mut ov) = Overlay::open_existing(&self.workspace) {
            if ov.has_pending_changes() {
                match pending_action {
                    "abort" => {
                        return err_response(
                            id,
                            "UNCOMMITTED_CHANGES",
                            "Pending changes exist; choose commit, retain, discard, or cancel",
                        );
                    }
                    "retain" => {
                        // Never discard pending changes merely because a disc is removed!
                        retained_pending = true;
                    }
                    "discard" => {
                        if let Ok(n) = ov.discard_pending() {
                            discarded_pending = n;
                        }
                    }
                    other => {
                        return err_response(
                            id,
                            "INVALID_PARAMS",
                            &format!("Unknown pending_action '{other}'"),
                        );
                    }
                }
            }
        }

        // Step 1: Unmount virtual FUSE filesystem if supplied
        let mut virtual_unmounted = false;
        if let Some(mp) = virtual_mountpoint {
            if !mp.is_empty() && Path::new(mp).exists() {
                let status = if cfg!(target_os = "macos") {
                    Command::new("diskutil").args(["unmount", mp]).status()
                } else {
                    Command::new("fusermount").args(["-u", mp]).status()
                };
                if let Ok(s) = status {
                    virtual_unmounted = s.success();
                }
            }
        }

        // Step 2: Eject underlying physical optical volume unless in simulation mode
        let mut physical_ejected = false;
        if !simulation {
            if let Some(vol) = volume_path {
                if !vol.is_empty() {
                    let status = if cfg!(target_os = "macos") {
                        Command::new("diskutil").args(["eject", vol]).status()
                    } else {
                        Command::new("eject").arg(vol).status()
                    };
                    if let Ok(s) = status {
                        physical_ejected = s.success();
                    }
                }
            }
        }

        let mut d = BTreeMap::new();
        d.insert("virtual_unmounted".into(), JsonValue::Bool(virtual_unmounted));
        d.insert("physical_ejected".into(), JsonValue::Bool(physical_ejected));
        d.insert("retained_pending".into(), JsonValue::Bool(retained_pending));
        d.insert(
            "discarded_pending".into(),
            JsonValue::Uint(discarded_pending as u64),
        );
        d.insert("simulation".into(), JsonValue::Bool(simulation));
        ok_response(id, JsonValue::Object(d))
    }
}

/// Run the stdio JSON-RPC engine loop until EOF or `shutdown`.
pub fn run_gui_engine_stdio(workspace: PathBuf) -> Result<()> {
    let mut session = EngineSession::new(workspace);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut emit = |ev: &JsonValue| {
            let _ = writeln!(out, "{}", ev.to_compact_string());
            let _ = out.flush();
        };
        let (resp, should_exit) = session.handle_line(&line, &mut emit);
        writeln!(out, "{}", resp.to_compact_string())?;
        out.flush()?;
        if should_exit {
            break;
        }
    }
    Ok(())
}

fn platform_mount_backend() -> &'static str {
    if cfg!(target_os = "macos") {
        "macFUSE (Finder)"
    } else if cfg!(target_os = "windows") {
        "WinFsp (Explorer)"
    } else {
        "FUSE (Dolphin/xdg-open)"
    }
}

fn drive_caps_json(caps: &crate::optical::mmc::DriveCapabilities) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("vendor_model".into(), JsonValue::Str(caps.vendor_model.clone()));
    m.insert("device_path".into(), JsonValue::Str(caps.device_path.clone()));
    m.insert("media_present".into(), JsonValue::Bool(caps.media_present));
    m.insert(
        "recording_mode".into(),
        JsonValue::Str(caps.recording_mode.as_str().into()),
    );
    m.insert(
        "supports_restricted_overwrite".into(),
        JsonValue::Bool(caps.supports_restricted_overwrite_feature),
    );
    m.insert(
        "can_write_incrementally".into(),
        JsonValue::Bool(caps.can_write_incrementally()),
    );
    m.insert("capacity_bytes".into(), JsonValue::Uint(caps.capacity_bytes()));
    m.insert("notes".into(), JsonValue::Str(caps.notes.clone()));
    JsonValue::Object(m)
}

fn progress_event(id: u64, phase: &str, percent: u64, message: &str, cancellable: bool) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("type".into(), JsonValue::Str("event".into()));
    m.insert("event".into(), JsonValue::Str("progress".into()));
    m.insert("id".into(), JsonValue::Uint(id));
    m.insert("phase".into(), JsonValue::Str(phase.into()));
    m.insert("percent".into(), JsonValue::Uint(percent.min(100)));
    m.insert("message".into(), JsonValue::Str(message.into()));
    m.insert("cancellable".into(), JsonValue::Bool(cancellable));
    JsonValue::Object(m)
}

fn ok_response(id: u64, data: JsonValue) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("type".into(), JsonValue::Str("response".into()));
    m.insert("protocol".into(), JsonValue::Str(ENGINE_PROTOCOL_VERSION.into()));
    m.insert("id".into(), JsonValue::Uint(id));
    m.insert("ok".into(), JsonValue::Bool(true));
    m.insert("data".into(), data);
    m.insert("error".into(), JsonValue::Null);
    JsonValue::Object(m)
}

fn err_response(id: u64, code: &str, message: &str) -> JsonValue {
    let mut e = BTreeMap::new();
    e.insert("code".into(), JsonValue::Str(code.into()));
    e.insert("message".into(), JsonValue::Str(message.into()));
    let mut m = BTreeMap::new();
    m.insert("type".into(), JsonValue::Str("response".into()));
    m.insert("protocol".into(), JsonValue::Str(ENGINE_PROTOCOL_VERSION.into()));
    m.insert("id".into(), JsonValue::Uint(id));
    m.insert("ok".into(), JsonValue::Bool(false));
    m.insert("data".into(), JsonValue::Null);
    m.insert("error".into(), JsonValue::Object(e));
    JsonValue::Object(m)
}
