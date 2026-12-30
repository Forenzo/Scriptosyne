//! Scriptosyne writable optical storage CLI (`scs`).
//!
//! Provides complete CLI equivalents for all Finder/FUSE operations,
//! automatic & manual import organization, capacity reporting, safe 9-step
//! optical disc commits, interrupted-operation recovery, and safe ejection.

use scriptosyne::{
    archive_reader::DEFAULT_CACHE_LIMIT_BYTES,
    capacity::{fmt_bytes, CapacityReport},
    classify::ImportMode,
    discovery::{discover_default_media, inspect_open_target},
    engine_rpc::run_gui_engine_stdio,
    fuse_worker::{run_readonly_stdio_worker, run_stdio_worker},
    manifest::{try_read_manifest, EntryKind, MediaProfile},
    optical::{
        block_device::SimulatedOpticalBlockDevice,
        execute_safe_commit,
        mmc::probe_host_optical_drive,
        recover_interrupted_commit,
        rings::IncrementalRingEngine,
        safe_eject, CommitOptions, LinuxOpticalBackend, MacOsDrutilBackend, RecordingBackend,
        SimulatedOpticalBackend,
    },
    overlay::Overlay,
    Result,
};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

fn usage() -> &'static str {
    "\
Scriptosyne Writable Optical Storage CLI (scs)

Usage:
  scs [--workspace DIR] <command> [args...]

Workspace & Disc Identity:
  init [--label NAME] [--media dvd-rw-8cm|dvd-rw-12cm]
      Initialize a new persistent writable optical volume with a unique disc_id.
  attach ARCHIVE.scs
      Attach a persistent writable overlay to an existing Scriptosyne v2 archive.
  status
      Show disc identity, generation, pending changes, and any interrupted transaction.

File & Folder Operations (CLI equivalents to Finder/macFUSE):
  ls [VPATH]
  stat VPATH
  cat VPATH
  write VPATH [HOST_FILE | -]
  mkdir VPATH
  mv FROM_VPATH TO_VPATH
  rm [-r] VPATH

Import & Organization:
  import [--mode auto|preserve|manual] [--dest FOLDER] HOST_PATH
      Import a file or entire directory tree without overwriting conflicts.

Capacity, Commit, Recovery & Ejection:
  capacity [--json]
      Report measured archive consumption and estimated pending commit size.
  commit [--backend macos|linux|sim] [--device DEV|SIM_FILE] [--archive-dir DIR] [--confirm-record]
      Execute the safe 9-step full-disc optical commit workflow (compatibility fallback).
  commit-incremental --sim-block-device FILE [--confirm-record]
      Execute an incremental DVD-RW Restricted Overwrite commit using adaptive logical rings.
  rings --sim-block-device FILE
      Inspect adaptive logical ring extents, fragmentation, compaction advice, and optimizer telemetry.
  drive-probe [--device DEV]
      Non-destructively probe optical drive capabilities and DVD-RW recording mode.
  recover
      Inspect and recover from an interrupted commit transaction.
  eject [--backend macos|linux|sim] [--device DEV|SIM_FILE] [--force]
      Safely eject optical media (warns on uncommitted changes; blocks during burn).

Finder / FUSE Integration:
  mount MOUNTPOINT
      Mount the writable overlay via scs-mount-fuse (macFUSE on macOS, libfuse on Linux).
  fuse-worker
      Internal stdio JSON-RPC worker invoked by scs-mount-fuse.
"
}

fn main() -> Result {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print!("{}", usage());
        return Ok(());
    }

    let mut workspace: Option<PathBuf> = None;
    if args.len() >= 2 && (args[0] == "--workspace" || args[0] == "-w") {
        workspace = Some(PathBuf::from(&args[1]));
        args.drain(0..2);
    }

    let ws_dir = workspace.unwrap_or_else(|| Overlay::default_state_base().join("default"));
    if args.is_empty() {
        return Err(usage().into());
    }

    let cmd = args[0].as_str();
    let rest = &args[1..];

    match cmd {
        "init" => cmd_init(&ws_dir, rest),
        "attach" => cmd_attach(&ws_dir, rest),
        "discover" => cmd_discover(),
        "open" => cmd_open(rest),
        "discard" => cmd_discard(&ws_dir),
        "status" => cmd_status(&ws_dir),
        "ls" => cmd_ls(&ws_dir, rest),
        "stat" => cmd_stat(&ws_dir, rest),
        "cat" => cmd_cat(&ws_dir, rest),
        "write" => cmd_write(&ws_dir, rest),
        "mkdir" => cmd_mkdir(&ws_dir, rest),
        "mv" => cmd_mv(&ws_dir, rest),
        "rm" => cmd_rm(&ws_dir, rest),
        "import" => cmd_import(&ws_dir, rest),
        "capacity" => cmd_capacity(&ws_dir, rest),
        "commit" => cmd_commit(&ws_dir, rest),
        "commit-incremental" => cmd_commit_incremental(&ws_dir, rest),
        "rings" => cmd_rings(rest),
        "drive-probe" => cmd_drive_probe(rest),
        "recover" => cmd_recover(&ws_dir),
        "eject" => cmd_eject(&ws_dir, rest),
        "mount" => cmd_mount(&ws_dir, rest),
        "mount-ro" => cmd_mount_ro(rest),
        "fuse-worker" => {
            let mut overlay = Overlay::open_existing(&ws_dir)?;
            run_stdio_worker(&mut overlay)
        }
        "fuse-worker-ro" => cmd_fuse_worker_ro(rest),
        "gui-engine" => run_gui_engine_stdio(ws_dir),
        other => Err(format!("Unknown command '{other}'. Run `scs --help`.").into()),
    }
}

fn cmd_init(ws: &Path, args: &[String]) -> Result {
    let mut label = "Scriptosyne".to_string();
    let mut media = MediaProfile::dvd_rw_8cm();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--label" => {
                i += 1;
                label = args.get(i).ok_or("--label requires a value")?.clone();
            }
            "--media" => {
                i += 1;
                let m = args.get(i).ok_or("--media requires a value")?.as_str();
                media = match m {
                    "dvd-rw-8cm" => MediaProfile::dvd_rw_8cm(),
                    "dvd-rw-12cm" => MediaProfile::dvd_rw_12cm(),
                    other => return Err(format!("Unknown media profile: {other}").into()),
                };
            }
            other => return Err(format!("Unknown option for init: {other}").into()),
        }
        i += 1;
    }
    let overlay = Overlay::init_new(ws, &label, media)?;
    println!("Initialized Scriptosyne writable volume:");
    println!("  Workspace: {}", overlay.root.display());
    println!("  Disc ID:   {}", overlay.state.disc_id);
    println!("  Label:     {}", overlay.state.volume_label);
    println!(
        "  Media:     {} ({} bytes)",
        overlay.state.media.name, overlay.state.media.capacity_bytes
    );
    Ok(())
}

fn cmd_attach(ws: &Path, args: &[String]) -> Result {
    let archive = args
        .first()
        .ok_or("Usage: scs attach ARCHIVE.scs")?;
    let overlay = Overlay::open_with_archive(ws, Path::new(archive))?;
    println!(
        "Attached workspace {} to disc '{}' (generation {})",
        overlay.root.display(),
        overlay.state.disc_id,
        overlay.state.base_generation
    );
    Ok(())
}

fn cmd_status(ws: &Path) -> Result {
    let overlay = Overlay::open_existing(ws)?;
    let summary = overlay.pending_summary();
    println!("Workspace:   {}", overlay.root.display());
    println!("Disc ID:     {}", overlay.state.disc_id);
    println!("Label:       {}", overlay.state.volume_label);
    println!("Generation:  {}", overlay.state.base_generation);
    println!(
        "Base archive:{}",
        overlay
            .state
            .base_archive_path
            .as_ref()
            .map(|p| format!(" {}", p.display()))
            .unwrap_or_else(|| " (none yet — generation 0)".into())
    );
    println!(
        "Pending:     {} total ({} added, {} modified, {} deleted, {} metadata-only moves)",
        summary.total_changes(),
        summary.added,
        summary.modified,
        summary.deleted,
        summary.metadata_moves
    );
    if let Some(tx) = scriptosyne::optical::CommitTransaction::load(&overlay)? {
        println!(
            "WARNING: Active/interrupted commit transaction '{}' at phase '{}'. Run `scs recover`.",
            tx.tx_id,
            tx.phase.as_str()
        );
    }
    Ok(())
}

fn cmd_ls(ws: &Path, args: &[String]) -> Result {
    let overlay = Overlay::open_existing(ws)?;
    let target = args.first().map(|s| s.as_str()).unwrap_or("");
    let items = overlay.list_dir(target)?;
    for e in items {
        let k = match e.kind {
            EntryKind::Dir => "d",
            EntryKind::File => "f",
        };
        println!("{k}\t{:>10}\t{}\t{}", e.size, e.placement.as_str(), e.path);
    }
    Ok(())
}

fn cmd_stat(ws: &Path, args: &[String]) -> Result {
    let target = args.first().ok_or("Usage: scs stat VPATH")?;
    let overlay = Overlay::open_existing(ws)?;
    let entry = overlay
        .stat(target)?
        .ok_or_else(|| format!("Not found: {target}"))?;
    println!("Path:      {}", if entry.path.is_empty() { "/" } else { &entry.path });
    println!("Kind:      {}", entry.kind.as_str());
    println!("Size:      {} bytes", entry.size);
    println!("Placement: {}", entry.placement.as_str());
    if let Some(h) = entry.object_sha256 {
        println!("SHA-256:   {h}");
    }
    Ok(())
}

fn cmd_cat(ws: &Path, args: &[String]) -> Result {
    let target = args.first().ok_or("Usage: scs cat VPATH")?;
    let overlay = Overlay::open_existing(ws)?;
    let data = overlay.read_file(target)?;
    io::stdout().write_all(&data)?;
    Ok(())
}

fn cmd_write(ws: &Path, args: &[String]) -> Result {
    let vpath = args
        .first()
        .ok_or("Usage: scs write VPATH [HOST_FILE | -]")?;
    let data = match args.get(1).map(|s| s.as_str()) {
        None | Some("-") => {
            let mut buf = Vec::new();
            io::stdin().read_to_end(&mut buf)?;
            buf
        }
        Some(host_file) => fs::read(host_file)?,
    };
    let mut overlay = Overlay::open_existing(ws)?;
    overlay.write_file(vpath, &data, scriptosyne::manifest::Placement::Manual)?;
    println!("Staged {} ({} bytes)", vpath, data.len());
    Ok(())
}

fn cmd_mkdir(ws: &Path, args: &[String]) -> Result {
    let vpath = args.first().ok_or("Usage: scs mkdir VPATH")?;
    let mut overlay = Overlay::open_existing(ws)?;
    overlay.mkdir(vpath, scriptosyne::manifest::Placement::Manual)?;
    println!("Created folder {vpath}");
    Ok(())
}

fn cmd_mv(ws: &Path, args: &[String]) -> Result {
    if args.len() != 2 {
        return Err("Usage: scs mv FROM_VPATH TO_VPATH".into());
    }
    let mut overlay = Overlay::open_existing(ws)?;
    overlay.rename(&args[0], &args[1])?;
    println!("Moved {} -> {}", args[0], args[1]);
    Ok(())
}

fn cmd_rm(ws: &Path, args: &[String]) -> Result {
    let mut recursive = false;
    let mut target = None;
    for a in args {
        if a == "-r" || a == "-rf" || a == "--recursive" {
            recursive = true;
        } else {
            target = Some(a.as_str());
        }
    }
    let vpath = target.ok_or("Usage: scs rm [-r] VPATH")?;
    let mut overlay = Overlay::open_existing(ws)?;
    overlay.delete(vpath, recursive)?;
    println!("Removed {vpath}");
    Ok(())
}

fn cmd_import(ws: &Path, args: &[String]) -> Result {
    let mut mode = ImportMode::Auto;
    let mut dest: Option<String> = None;
    let mut host_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                let m = args.get(i).ok_or("--mode requires a value")?.as_str();
                mode = match m {
                    "auto" => ImportMode::Auto,
                    "preserve" => ImportMode::Preserve,
                    "manual" => ImportMode::Manual,
                    other => return Err(format!("Unknown import mode: {other}").into()),
                };
            }
            "--dest" => {
                i += 1;
                dest = Some(args.get(i).ok_or("--dest requires a folder")?.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown option for import: {other}").into());
            }
            other => {
                host_path = Some(other.to_string());
            }
        }
        i += 1;
    }
    let src = host_path.ok_or("Usage: scs import [--mode auto|preserve|manual] [--dest FOLDER] HOST_PATH")?;
    let mut overlay = Overlay::open_existing(ws)?;
    let report = overlay.import_path(Path::new(&src), mode, dest.as_deref())?;
    println!(
        "Imported {} file(s) (mode={}, conflicts renamed={}):",
        report.imported_files.len(),
        mode.as_str(),
        report.conflicts_renamed
    );
    for (_, vpath) in &report.imported_files {
        println!("  + {vpath}");
    }
    Ok(())
}

fn cmd_capacity(ws: &Path, args: &[String]) -> Result {
    let as_json = args.iter().any(|a| a == "--json");
    let overlay = Overlay::open_existing(ws)?;
    let report = CapacityReport::compute(&overlay, None);
    if as_json {
        print!("{}", report.to_json().to_pretty_string());
    } else {
        print!("{}", report.format_human());
    }
    Ok(())
}

fn make_backend(
    backend_kind: &str,
    device: Option<&str>,
    capacity: u64,
) -> Result<Box<dyn RecordingBackend>> {
    match backend_kind {
        "macos" => Ok(Box::new(MacOsDrutilBackend::new(
            device.map(|s| s.to_string()),
            capacity,
        ))),
        "linux" => Ok(Box::new(LinuxOpticalBackend::new(
            device.unwrap_or("/dev/sr0").to_string(),
            capacity,
        ))),
        "sim" => {
            let p = device.ok_or("--backend sim requires --device PATH_TO_SIM_MEDIA_FILE")?;
            Ok(Box::new(SimulatedOpticalBackend::new(
                PathBuf::from(p),
                capacity,
            )))
        }
        other => Err(format!("Unknown backend '{other}' (expected macos|linux|sim)").into()),
    }
}

fn default_backend_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

fn cmd_commit(ws: &Path, args: &[String]) -> Result {
    let mut backend_kind = default_backend_name().to_string();
    let mut device: Option<String> = None;
    let mut archive_dir: Option<PathBuf> = None;
    let mut confirm_record = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                i += 1;
                backend_kind = args.get(i).ok_or("--backend requires a value")?.clone();
            }
            "--device" => {
                i += 1;
                device = Some(args.get(i).ok_or("--device requires a value")?.clone());
            }
            "--archive-dir" => {
                i += 1;
                archive_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--archive-dir requires a path")?,
                ));
            }
            "--confirm-record" => {
                confirm_record = true;
            }
            other => return Err(format!("Unknown option for commit: {other}").into()),
        }
        i += 1;
    }

    let mut overlay = Overlay::open_existing(ws)?;
    let store_dir = archive_dir.unwrap_or_else(|| overlay.root.join("committed"));
    let mut backend = make_backend(
        &backend_kind,
        device.as_deref(),
        overlay.state.media.capacity_bytes,
    )?;

    if !confirm_record {
        // Show capacity summary and ask interactively if stdin is a terminal, otherwise require flag
        let cap = CapacityReport::compute(&overlay, None);
        print!("{}", cap.format_human());
        print!(
            "\nType 'RECORD {}' to confirm erasing/rewriting optical media: ",
            overlay.state.disc_id
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        if line.trim() == format!("RECORD {}", overlay.state.disc_id) {
            confirm_record = true;
        }
    }

    let opts = CommitOptions {
        confirm_record,
        fail_at_phase: None,
        archive_store_dir: store_dir,
    };
    let outcome = execute_safe_commit(&mut overlay, backend.as_mut(), &opts)?;
    println!("Commit verified and completed!");
    println!("  Generation:       {}", outcome.generation);
    println!("  Archive:          {}", outcome.committed_archive_path.display());
    println!("  Archive size:     {} bytes", outcome.archive_size_bytes);
    println!(
        "  Disc image:       {} ({} bytes)",
        outcome.disc_image.format_used, outcome.disc_image.image_size_bytes
    );
    println!(
        "  Objects:          {} reused, {} newly encoded",
        outcome.reused_objects, outcome.newly_encoded_objects
    );
    if let Some(rec) = outcome.recovery_image_path {
        println!("  Recovery image:   {}", rec.display());
    }
    Ok(())
}

fn cmd_recover(ws: &Path) -> Result {
    let mut overlay = Overlay::open_existing(ws)?;
    let status = recover_interrupted_commit(&mut overlay)?;
    println!("{}", status.action_taken);
    if status.recovery_image_verified {
        println!("Local recovery image SHA-256 verified intact.");
    }
    Ok(())
}

fn cmd_eject(ws: &Path, args: &[String]) -> Result {
    let mut backend_kind = default_backend_name().to_string();
    let mut device: Option<String> = None;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                i += 1;
                backend_kind = args.get(i).ok_or("--backend requires a value")?.clone();
            }
            "--device" => {
                i += 1;
                device = Some(args.get(i).ok_or("--device requires a value")?.clone());
            }
            "--force" => force = true,
            other => return Err(format!("Unknown option for eject: {other}").into()),
        }
        i += 1;
    }
    let overlay = Overlay::open_existing(ws)?;
    let mut backend = make_backend(
        &backend_kind,
        device.as_deref(),
        overlay.state.media.capacity_bytes,
    )?;
    safe_eject(&overlay, backend.as_mut(), force)?;
    println!("Media ejected safely.");
    Ok(())
}

fn cmd_mount(ws: &Path, args: &[String]) -> Result {
    let mountpoint = args.first().ok_or("Usage: scs mount MOUNTPOINT")?;
    let overlay = Overlay::open_existing(ws)?;
    let scs_bin = env::current_exe()?;
    let helper = scs_bin
        .parent()
        .map(|p| p.join("scs-mount-fuse"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("scs-mount-fuse"));

    let mut cmd = Command::new(&helper);
    cmd.env("SCS_BIN", &scs_bin)
        .env("SCS_WORKSPACE", &overlay.root)
        .arg(mountpoint)
        .arg("-f");
    if cfg!(target_os = "macos") {
        cmd.arg("-o")
            .arg(format!("volname={},local", overlay.state.volume_label));
    }
    println!(
        "Mounting Scriptosyne volume '{}' ({}) at {} via {}...",
        overlay.state.volume_label,
        overlay.state.disc_id,
        mountpoint,
        helper.display()
    );
    let status = cmd.status().map_err(|e| {
        format!(
            "Failed to launch {} ({e}). Install macFUSE/libfuse and run scripts/install-macos.sh (or use `scs` CLI commands directly).",
            helper.display()
        )
    })?;
    if !status.success() {
        return Err(format!("scs-mount-fuse exited with {status}").into());
    }
    Ok(())
}

fn cmd_drive_probe(args: &[String]) -> Result {
    let mut device: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--device" => {
                i += 1;
                device = Some(args.get(i).ok_or("--device requires a value")?.clone());
            }
            other => return Err(format!("Unknown option for drive-probe: {other}").into()),
        }
        i += 1;
    }
    let caps = probe_host_optical_drive(device.as_deref());
    println!("Optical Drive Capability Probe (Non-Destructive)");
    println!("  Drive:               {}", caps.vendor_model);
    println!("  Device:              {}", caps.device_path);
    println!("  Media present:       {}", caps.media_present);
    println!("  Recording mode:      {}", caps.recording_mode.as_str());
    println!(
        "  Restricted Overwrite:{}",
        if caps.supports_restricted_overwrite_feature {
            " supported"
        } else {
            " not detected"
        }
    );
    println!(
        "  Writable capacity:   {} ({} sectors, {}-sector ECC blocks)",
        fmt_bytes(caps.capacity_bytes()),
        caps.total_sectors,
        caps.ecc_block_sectors
    );
    println!(
        "  Incremental ready:   {}",
        if caps.can_write_incrementally() {
            "yes"
        } else {
            "no (safe full-disc fallback active)"
        }
    );
    println!("  Notes:               {}", caps.notes);
    Ok(())
}

fn cmd_commit_incremental(ws: &Path, args: &[String]) -> Result {
    let mut sim_device: Option<PathBuf> = None;
    let mut confirm_record = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sim-block-device" => {
                i += 1;
                sim_device = Some(PathBuf::from(
                    args.get(i).ok_or("--sim-block-device requires a path")?,
                ));
            }
            "--confirm-record" => confirm_record = true,
            other => return Err(format!("Unknown option for commit-incremental: {other}").into()),
        }
        i += 1;
    }
    if !confirm_record {
        return Err("Explicit confirmation required: pass --confirm-record".into());
    }
    let dev_path = sim_device.ok_or(
        "Usage: scs commit-incremental --sim-block-device PATH --confirm-record (physical DVD-RW incremental writes await authorized hardware validation; use `scs commit` for safe full-disc recording)",
    )?;

    let mut overlay = Overlay::open_existing(ws)?;
    let mut dev = if dev_path.is_file() {
        SimulatedOpticalBlockDevice::open_existing(dev_path)?
    } else {
        SimulatedOpticalBlockDevice::create(dev_path, overlay.state.media.capacity_bytes)?
    };

    let mut engine = match IncrementalRingEngine::open_and_recover(&mut dev) {
        Ok(e) => e,
        Err(_) => IncrementalRingEngine::format_new(
            &mut dev,
            &overlay.state.disc_id,
            &overlay.state.volume_label,
        )?,
    };

    let rep = engine.commit_incremental(&mut dev, &mut overlay)?;
    println!("Incremental ring commit verified and completed!");
    println!(
        "  Generation:              {} (Superblock Slot {})",
        rep.generation,
        if rep.active_superblock_slot == 0 { "A" } else { "B" }
    );
    println!(
        "  Logical bytes modified:  {}",
        fmt_bytes(rep.logical_bytes_modified)
    );
    println!(
        "  Physical bytes written:  {}",
        fmt_bytes(rep.physical_bytes_rewritten)
    );
    println!(
        "  Physical write ops:      {} (coalesced runs: {})",
        rep.physical_write_ops, rep.coalesced_runs
    );
    println!(
        "  Write amplification:     {:.2}x",
        rep.write_amplification_ratio
    );
    println!(
        "  Objects:                 {} reused (dedup), {} newly written",
        rep.dedup_reused_objects, rep.newly_written_objects
    );
    println!("  Reclaimed sectors:       {}", rep.reclaimed_sectors);
    println!(
        "  Fragmentation:           {:.1}% ({} free fragments)",
        rep.fragmentation.fragmentation_ratio * 100.0,
        rep.fragmentation.free_fragments
    );
    println!(
        "  Compaction advice:       {}",
        rep.fragmentation.compaction_advice.reason
    );
    Ok(())
}

fn cmd_rings(args: &[String]) -> Result {
    let mut sim_device: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sim-block-device" => {
                i += 1;
                sim_device = Some(PathBuf::from(
                    args.get(i).ok_or("--sim-block-device requires a path")?,
                ));
            }
            other => return Err(format!("Unknown option for rings: {other}").into()),
        }
        i += 1;
    }
    let dev_path = sim_device.ok_or("Usage: scs rings --sim-block-device PATH")?;
    let mut dev = SimulatedOpticalBlockDevice::open_existing(dev_path)?;
    let engine = IncrementalRingEngine::open_and_recover(&mut dev)?;
    let frag = engine.index.fragmentation_report();

    println!(
        "Scriptosyne Adaptive Logical Rings — {} ({})",
        engine.superblock.volume_label, engine.superblock.disc_id
    );
    println!(
        "Generation: {} | Active Superblock: Slot {} | Entries: {}",
        engine.superblock.generation,
        if engine.superblock.active_slot == 0 { "A" } else { "B" },
        engine.index.entries.len()
    );
    println!("\nDynamic Ring Allocation:");
    for r in &frag.per_ring {
        println!(
            "  {:20} {:>6} extents | {:>6} objects | {}",
            r.ring.as_str(),
            r.extent_count,
            r.object_count,
            fmt_bytes(r.allocated_bytes)
        );
    }
    println!(
        "  {:20} {:>6} frags   | largest contiguous: {} sectors | free: {}",
        "unallocated_shared",
        frag.free_fragments,
        frag.largest_contiguous_free_sectors,
        fmt_bytes(frag.free_sectors * 2048)
    );
    println!("\nAdaptive Optimizer Telemetry:");
    println!(
        "  Total physical writes:   {} ops ({})",
        engine.index.optimizer.total_physical_write_ops,
        fmt_bytes(engine.index.optimizer.total_physical_bytes_written)
    );
    println!(
        "  Write amplification:     {:.2}x",
        engine.index.optimizer.write_amplification()
    );
    println!(
        "  Dedup hit rate:          {:.1}%",
        engine.index.optimizer.dedup_hit_rate() * 100.0
    );
    println!("  Compaction advice:       {}", frag.compaction_advice.reason);
    Ok(())
}

fn cmd_discover() -> Result {
    let items = discover_default_media();
    if items.is_empty() {
        println!("No Scriptosyne optical discs, mounted images, or workspaces detected.");
        return Ok(());
    }
    println!("Detected Scriptosyne Media ({}):", items.len());
    for item in items {
        println!(
            "  [{}] {} (disc_id={}, gen={}, logical={}, archive={})",
            item.source_kind.as_str(),
            item.volume_label,
            item.disc_id,
            item.generation,
            fmt_bytes(item.logical_bytes),
            fmt_bytes(item.archive_bytes)
        );
        if let Some(p) = item.archive_path {
            println!("      archive: {}", p.display());
        }
    }
    Ok(())
}

fn cmd_open(args: &[String]) -> Result {
    let target = args.first().ok_or("Usage: scs open ARCHIVE_OR_DISC_OR_WORKSPACE")?;
    let item = inspect_open_target(Path::new(target))?;
    println!("Opened Scriptosyne target (read-only inspection, source unmodified):");
    println!("  Kind:        {}", item.source_kind.as_str());
    println!("  Label:       {}", item.volume_label);
    println!("  Disc ID:     {}", item.disc_id);
    println!("  Format:      v{}", item.format_version);
    println!("  Generation:  {}", item.generation);
    println!("  Logical:     {}", fmt_bytes(item.logical_bytes));
    println!("  Archive:     {}", fmt_bytes(item.archive_bytes));
    Ok(())
}

fn cmd_discard(ws: &Path) -> Result {
    let mut overlay = Overlay::open_existing(ws)?;
    let n = overlay.discard_pending()?;
    println!("Discarded {n} pending staged change(s); committed archive untouched.");
    Ok(())
}

fn cmd_mount_ro(args: &[String]) -> Result {
    if args.len() < 2 {
        return Err("Usage: scs mount-ro ARCHIVE.scs MOUNTPOINT [--cache-mb N]".into());
    }
    let archive = fs::canonicalize(&args[0])?;
    let mountpoint = &args[1];
    let mut cache_mb: u64 = DEFAULT_CACHE_LIMIT_BYTES / (1024 * 1024);
    let mut i = 2;
    while i < args.len() {
        if args[i] == "--cache-mb" {
            i += 1;
            cache_mb = args
                .get(i)
                .ok_or("--cache-mb requires a number")?
                .parse()?;
        }
        i += 1;
    }

    let manifest = try_read_manifest(&archive)?
        .ok_or("Archive is not a valid Scriptosyne v2 archive")?;
    let scs_bin = env::current_exe()?;
    let helper = scs_bin
        .parent()
        .map(|p| p.join("scs-mount-fuse"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("scs-mount-fuse"));

    let mut cmd = Command::new(&helper);
    cmd.env("SCS_BIN", &scs_bin)
        .env("SCS_READONLY_ARCHIVE", &archive)
        .env("SCS_CACHE_MB", cache_mb.to_string())
        .arg(mountpoint)
        .arg("-f");
    if cfg!(target_os = "macos") {
        cmd.arg("-o")
            .arg(format!("volname={},rdonly,local", manifest.volume_label));
    } else {
        cmd.arg("-o").arg("ro");
    }
    println!(
        "Mounting read-only Scriptosyne archive '{}' ({}) directly at {} (cache={} MiB)...",
        manifest.volume_label, manifest.disc_id, mountpoint, cache_mb
    );
    let status = cmd.status().map_err(|e| {
        format!(
            "Failed to launch {} ({e}). Install macFUSE/libfuse and run scripts/install-macos.sh.",
            helper.display()
        )
    })?;
    if !status.success() {
        return Err(format!("scs-mount-fuse exited with {status}").into());
    }
    Ok(())
}

fn cmd_fuse_worker_ro(args: &[String]) -> Result {
    let archive = args
        .first()
        .ok_or("Usage: scs fuse-worker-ro ARCHIVE.scs [--cache-mb N]")?;
    let mut cache_bytes = DEFAULT_CACHE_LIMIT_BYTES;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--cache-mb" {
            i += 1;
            let mb: u64 = args
                .get(i)
                .ok_or("--cache-mb requires a number")?
                .parse()?;
            cache_bytes = mb.max(1) * 1024 * 1024;
        }
        i += 1;
    }
    run_readonly_stdio_worker(Path::new(archive), cache_bytes)
}

