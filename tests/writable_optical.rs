//! Comprehensive integration test suite for the Scriptosyne writable optical storage milestone:
//! - Persistent writable overlay across restarts (create, edit without full extract, mkdir, mv, rm, import)
//! - Persistent disc identity guard (rejects wrong disc on attach and commit)
//! - Automatic file organization (3 modes, magic-byte + extension detection, conflict resolution,
//!   never relocating manually placed files)
//! - Global exact deduplication, direct storage for incompressible files, and object reuse across commits
//! - Capacity reporting (measured vs. estimated distinction)
//! - 9-step safe disc commit workflow (confirmation gate, recovery image, readback verify, eject safety)
//! - Interrupted commits at multiple phases and clean recovery
//! - FUSE worker JSON-RPC protocol end-to-end
//! - CLI (`scs` + `scsr`) end-to-end roundtrip

use scriptosyne::{
    capacity::CapacityReport,
    classify::ImportMode,
    fuse_worker::handle_fuse_request,
    manifest::{extract_v2_archive, MediaProfile, Placement, StorageMethod},
    optical::{
        execute_safe_commit, recover_interrupted_commit, safe_eject, CommitOptions, CommitPhase,
        CommitTransaction, SimulatedOpticalBackend,
    },
    overlay::Overlay,
    sha256::hash_bytes,
};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scriptosyne-writable-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn overlay_persistence_organization_dedup_and_commit_reuse() {
    let root = temp_dir("full-lifecycle");
    let ws = root.join("workspace");
    let incoming = root.join("incoming");
    let committed_dir = root.join("committed");
    let sim_media = root.join("dvd-rw-8cm.img");
    fs::create_dir_all(incoming.join("nested")).unwrap();

    // Create sample files with magic bytes (even without extensions!)
    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".repeat(40);
    let png_bytes = {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.extend(vec![0xAB; 4096]);
        v
    };
    let flac_bytes = {
        let mut v = b"fLaC".to_vec();
        v.extend(vec![0x55; 2048]);
        v
    };
    let macho_bytes = {
        let mut v = vec![0xCF, 0xFA, 0xED, 0xFE];
        v.extend(vec![0x90; 2048]);
        v
    };
    let mp4_bytes = {
        let mut v = b"\x00\x00\x00\x18ftypmp42".to_vec();
        v.extend(vec![0x11; 2048]);
        v
    };
    let misc_bytes = b"plain unknown binary payload".repeat(20);

    fs::write(incoming.join("report_no_ext"), &pdf_bytes).unwrap();
    fs::write(incoming.join("photo.png"), &png_bytes).unwrap();
    fs::write(incoming.join("track_no_ext"), &flac_bytes).unwrap();
    fs::write(incoming.join("tool_arm64"), &macho_bytes).unwrap();
    fs::write(incoming.join("clip.mp4"), &mp4_bytes).unwrap();
    fs::write(incoming.join("mystery.dat"), &misc_bytes).unwrap();
    // Exact duplicate of report_no_ext inside nested/ to verify global exact deduplication!
    fs::write(incoming.join("nested/report_no_ext"), &pdf_bytes).unwrap();

    // 1. Initialize volume & import with Auto mode
    let mut overlay = Overlay::init_new(&ws, "TestDisc8cm", MediaProfile::dvd_rw_8cm()).unwrap();
    let disc_id = overlay.state.disc_id.clone();

    let rep = overlay.import_path(&incoming, ImportMode::Auto, None).unwrap();
    assert_eq!(rep.imported_files.len(), 7);
    // Conflict on duplicate filename "report_no_ext" MUST be non-destructively renamed!
    assert_eq!(rep.conflicts_renamed, 1);
    assert!(overlay.stat("Documents/report_no_ext").unwrap().is_some());
    assert!(overlay.stat("Documents/report_no_ext (2)").unwrap().is_some());
    assert!(overlay.stat("Photographs/photo.png").unwrap().is_some());
    assert!(overlay.stat("Music/track_no_ext").unwrap().is_some());
    assert!(overlay.stat("Software/tool_arm64").unwrap().is_some());
    assert!(overlay.stat("Videos/clip.mp4").unwrap().is_some());
    assert!(overlay.stat("Other/mystery.dat").unwrap().is_some());

    // 2. Test Preserve mode and Manual mode
    let manual_src = root.join("manual_dir");
    fs::create_dir_all(manual_src.join("sub")).unwrap();
    fs::write(manual_src.join("sub/notes.txt"), b"manual note").unwrap();
    overlay
        .import_path(&manual_src, ImportMode::Manual, Some("CustomBox"))
        .unwrap();
    assert_eq!(
        overlay
            .stat("CustomBox/manual_dir/sub/notes.txt")
            .unwrap()
            .unwrap()
            .placement,
        Placement::Manual
    );

    overlay
        .import_path(&manual_src, ImportMode::Preserve, None)
        .unwrap();
    assert_eq!(
        overlay
            .stat("manual_dir/sub/notes.txt")
            .unwrap()
            .unwrap()
            .placement,
        Placement::Preserved
    );

    // 3. Simulate application restart / system reboot by dropping and reopening Overlay!
    drop(overlay);
    let mut overlay = Overlay::open_existing(&ws).unwrap();
    assert_eq!(overlay.state.disc_id, disc_id);
    assert!(overlay.has_pending_changes());
    assert_eq!(
        overlay.read_file("Documents/report_no_ext").unwrap(),
        pdf_bytes
    );

    // 4. Capacity report before commit must show measured=0 and non-zero estimated pending size
    let cap_before = CapacityReport::compute(&overlay, None);
    assert_eq!(cap_before.measured.actual_compressed_archive_bytes, 0);
    assert!(cap_before.estimated.has_pending_changes);
    assert!(cap_before.estimated.estimated_dedup_saved_bytes >= pdf_bytes.len() as u64);
    assert!(cap_before.estimated.fits_on_media);

    // 5. Commit without explicit confirmation MUST fail cleanly without touching media
    let mut backend = SimulatedOpticalBackend::dvd_rw_8cm(sim_media.clone());
    let unconfirmed = execute_safe_commit(
        &mut overlay,
        &mut backend,
        &CommitOptions {
            confirm_record: false,
            fail_at_phase: None,
            archive_store_dir: committed_dir.clone(),
        },
    );
    assert!(unconfirmed.is_err());
    assert!(!sim_media.exists());
    assert!(overlay.has_pending_changes());

    // 6. Eject with uncommitted changes MUST warn/block unless forced
    assert!(safe_eject(&overlay, &mut backend, false).is_err());

    // 7. Execute confirmed Generation 1 commit
    let gen1 = execute_safe_commit(
        &mut overlay,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed_dir.clone(),
        },
    )
    .unwrap();
    assert_eq!(gen1.generation, 1);
    assert!(!overlay.has_pending_changes());
    // Global exact deduplication: two copies of pdf_bytes + two copies of manual note
    assert!(gen1.manifest.stats.dedup_saved_bytes >= pdf_bytes.len() as u64);
    // PNG/FLAC/MP4 should be stored via Direct storage method
    let png_hash = hash_bytes(&png_bytes);
    assert_eq!(
        gen1.manifest.objects.get(&png_hash).unwrap().method,
        StorageMethod::Direct
    );
    // Text/PDF should be stored via DwarFS compression
    let pdf_hash = hash_bytes(&pdf_bytes);
    assert_eq!(
        gen1.manifest.objects.get(&pdf_hash).unwrap().method,
        StorageMethod::Dwarfs
    );

    // 8. Edit one file (COW), metadata-only rename another, delete another — WITHOUT extracting whole archive!
    overlay
        .write_file_at("CustomBox/manual_dir/sub/notes.txt", 7, b"edited!")
        .unwrap();
    overlay
        .rename("Photographs/photo.png", "CustomBox/hero.png")
        .unwrap();
    overlay.delete("Other/mystery.dat", false).unwrap();
    assert_eq!(overlay.pending_summary().metadata_moves, 1);

    // Verify manual file is NOT relocated when importing more auto files
    let extra = root.join("extra.txt");
    fs::write(&extra, b"extra doc").unwrap();
    overlay.import_path(&extra, ImportMode::Auto, None).unwrap();
    assert!(overlay.stat("CustomBox/hero.png").unwrap().is_some());

    // 9. Commit Generation 2 — MUST reuse unchanged objects from Gen 1 and preserve Gen 1 recovery image!
    let gen2 = execute_safe_commit(
        &mut overlay,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed_dir.clone(),
        },
    )
    .unwrap();
    assert_eq!(gen2.generation, 2);
    assert!(gen2.reused_objects >= 4, "Expected unchanged objects to be reused");
    assert!(gen2.recovery_image_path.as_ref().unwrap().is_file());

    // 10. Extract Generation 2 archive via v2 reader and verify bit-perfect reconstruction
    let restored = root.join("restored_gen2");
    extract_v2_archive(&gen2.committed_archive_path, &restored).unwrap();
    assert_eq!(fs::read(restored.join("CustomBox/hero.png")).unwrap(), png_bytes);
    assert_eq!(
        fs::read(restored.join("CustomBox/manual_dir/sub/notes.txt")).unwrap(),
        b"manual edited!"
    );
    assert!(!restored.join("Other/mystery.dat").exists());

    // 11. Safe eject now succeeds because there are no pending changes!
    safe_eject(&overlay, &mut backend, false).unwrap();
    assert!(backend.ejected);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn disc_identity_mismatch_is_rejected() {
    let root = temp_dir("disc-id-guard");
    let ws1 = root.join("ws1");
    let ws2 = root.join("ws2");
    let sim_media = root.join("media.img");
    let committed = root.join("committed");

    let mut ov1 = Overlay::init_new(&ws1, "DiscOne", MediaProfile::dvd_rw_8cm()).unwrap();
    ov1.write_file("a.txt", b"disc one", Placement::Manual)
        .unwrap();
    let mut backend = SimulatedOpticalBackend::dvd_rw_8cm(sim_media.clone());
    let out1 = execute_safe_commit(
        &mut ov1,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed.clone(),
        },
    )
    .unwrap();

    // Create a second unrelated volume with a different disc_id
    let mut ov2 = Overlay::init_new(&ws2, "DiscTwo", MediaProfile::dvd_rw_8cm()).unwrap();
    ov2.write_file("b.txt", b"disc two", Placement::Manual)
        .unwrap();

    // Trying to commit ov2 onto media stamped with ov1's disc_id MUST fail!
    let err = execute_safe_commit(
        &mut ov2,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed.clone(),
        },
    );
    assert!(err.is_err());
    assert!(err.unwrap_err().to_string().contains("WRONG DISC INSERTED"));

    // Trying to attach ov1's archive to ws2 MUST also fail!
    let attach_err = Overlay::open_with_archive(&ws2, &out1.committed_archive_path);
    assert!(attach_err.is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn interrupted_commits_and_recovery_preserve_pending_changes_and_recovery_image() {
    let root = temp_dir("interrupted-recovery");
    let ws = root.join("ws");
    let sim_media = root.join("media.img");
    let committed = root.join("committed");

    let mut ov = Overlay::init_new(&ws, "RecoveryTest", MediaProfile::dvd_rw_8cm()).unwrap();
    ov.write_file("v1.txt", b"generation one data", Placement::Manual)
        .unwrap();
    let mut backend = SimulatedOpticalBackend::dvd_rw_8cm(sim_media.clone());
    execute_safe_commit(
        &mut ov,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed.clone(),
        },
    )
    .unwrap();

    // Stage generation 2 changes
    ov.write_file("v2.txt", b"generation two precious data", Placement::Manual)
        .unwrap();

    // 1. Inject interruption during Recording phase
    let fail_rec = execute_safe_commit(
        &mut ov,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: Some(CommitPhase::Recording),
            archive_store_dir: committed.clone(),
        },
    );
    assert!(fail_rec.is_err());
    // Pending changes MUST NOT be cleared!
    assert!(ov.has_pending_changes());
    assert_eq!(ov.state.base_generation, 1);
    // Unsafe eject MUST be blocked while interrupted Recording tx exists!
    assert!(safe_eject(&ov, &mut backend, true).is_err());
    // Starting another commit without recovery MUST be refused!
    assert!(execute_safe_commit(
        &mut ov,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed.clone(),
        },
    )
    .is_err());

    // 2. Simulate reboot -> reopen workspace -> run `recover_interrupted_commit`
    drop(ov);
    let mut ov = Overlay::open_existing(&ws).unwrap();
    assert!(CommitTransaction::load(&ov).unwrap().is_some());
    let rec_status = recover_interrupted_commit(&mut ov).unwrap();
    assert!(rec_status.recovery_image_verified);
    assert!(ov.has_pending_changes());
    assert_eq!(
        ov.read_file("v2.txt").unwrap(),
        b"generation two precious data"
    );

    // 3. Test readback verification failure (bad burn) -> pending changes MUST remain intact!
    backend.corrupt_readback = true;
    let bad_burn = execute_safe_commit(
        &mut ov,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed.clone(),
        },
    );
    assert!(bad_burn.is_err());
    assert!(ov.has_pending_changes());
    recover_interrupted_commit(&mut ov).unwrap();

    // 4. Now fix media and retry commit -> succeeds cleanly!
    backend.corrupt_readback = false;
    let ok = execute_safe_commit(
        &mut ov,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed.clone(),
        },
    )
    .unwrap();
    assert_eq!(ok.generation, 2);
    assert!(!ov.has_pending_changes());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fuse_worker_protocol_end_to_end() {
    let root = temp_dir("fuse-worker");
    let ws = root.join("ws");
    let mut ov = Overlay::init_new(&ws, "FuseVol", MediaProfile::dvd_rw_8cm()).unwrap();

    assert_eq!(
        handle_fuse_request(&mut ov, r#"{"op":"mkdir","path":"/Docs"}"#)
            .get("ok")
            .unwrap()
            .as_bool(),
        Some(true)
    );
    assert_eq!(
        handle_fuse_request(&mut ov, r#"{"op":"create","path":"/Docs/hello.txt"}"#)
            .get("ok")
            .unwrap()
            .as_bool(),
        Some(true)
    );
    // Write "Hello" (48656c6c6f)
    let w = handle_fuse_request(
        &mut ov,
        r#"{"op":"write","path":"/Docs/hello.txt","offset":0,"data_hex":"48656c6c6f"}"#,
    );
    assert_eq!(w.get("written").unwrap().as_u64(), Some(5));

    let r = handle_fuse_request(
        &mut ov,
        r#"{"op":"read","path":"/Docs/hello.txt","offset":0,"size":10}"#,
    );
    assert_eq!(r.get("data_hex").unwrap().as_str(), Some("48656c6c6f"));

    let st = handle_fuse_request(&mut ov, r#"{"op":"statfs"}"#);
    assert_eq!(st.get("bsize").unwrap().as_u64(), Some(2048));
    assert!(st.get("blocks").unwrap().as_u64().unwrap() > 700_000);

    assert_eq!(
        handle_fuse_request(
            &mut ov,
            r#"{"op":"rename","from":"/Docs/hello.txt","to":"/Docs/hi.txt"}"#
        )
        .get("ok")
        .unwrap()
        .as_bool(),
        Some(true)
    );
    let ls = handle_fuse_request(&mut ov, r#"{"op":"readdir","path":"/Docs"}"#);
    assert_eq!(ls.get("entries").unwrap().as_array().unwrap().len(), 1);

    assert_eq!(
        handle_fuse_request(&mut ov, r#"{"op":"unlink","path":"/Docs/hi.txt"}"#)
            .get("ok")
            .unwrap()
            .as_bool(),
        Some(true)
    );
    assert_eq!(
        handle_fuse_request(&mut ov, r#"{"op":"rmdir","path":"/Docs"}"#)
            .get("ok")
            .unwrap()
            .as_bool(),
        Some(true)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_scs_and_scsr_end_to_end() {
    let root = temp_dir("cli-e2e");
    let ws = root.join("ws");
    let sim = root.join("sim.img");
    let committed = root.join("committed");
    let scs = env!("CARGO_BIN_EXE_scs");
    let scsr = env!("CARGO_BIN_EXE_scsr");

    let run_scs = |args: &[&str]| {
        Command::new(scs)
            .arg("--workspace")
            .arg(&ws)
            .args(args)
            .output()
            .unwrap()
    };

    assert!(run_scs(&["init", "--label", "CliDisc", "--media", "dvd-rw-8cm"])
        .status
        .success());
    let sample = root.join("note.txt");
    fs::write(&sample, b"hello from cli\n").unwrap();
    assert!(run_scs(&["import", "--mode", "auto", sample.to_str().unwrap()])
        .status
        .success());
    let cap = run_scs(&["capacity", "--json"]);
    assert!(cap.status.success());
    assert!(String::from_utf8_lossy(&cap.stdout).contains("estimated_commit_disc_image_bytes"));

    let commit = run_scs(&[
        "commit",
        "--backend",
        "sim",
        "--device",
        sim.to_str().unwrap(),
        "--archive-dir",
        committed.to_str().unwrap(),
        "--confirm-record",
    ]);
    assert!(
        commit.status.success(),
        "commit stderr: {}",
        String::from_utf8_lossy(&commit.stderr)
    );

    // Find committed .scs archive and inspect/extract via scsr
    let archive = fs::read_dir(&committed)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("scs"))
        .unwrap();

    let check_out = Command::new(scsr).args(["check"]).arg(&archive).output().unwrap();
    assert!(check_out.status.success());
    assert!(String::from_utf8_lossy(&check_out.stdout).contains("Scriptosyne v2"));

    let list_out = Command::new(scsr).args(["list"]).arg(&archive).output().unwrap();
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("Documents/note.txt"));

    let restored = root.join("restored");
    let ext_out = Command::new(scsr)
        .args(["extract"])
        .arg(&archive)
        .arg(&restored)
        .output()
        .unwrap();
    assert!(ext_out.status.success());
    assert_eq!(
        fs::read(restored.join("Documents/note.txt")).unwrap(),
        b"hello from cli\n"
    );

    let _ = fs::remove_dir_all(&root);
}
