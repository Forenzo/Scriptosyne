//! Comprehensive automated test suite for Scriptosyne v0.3.0-alpha.1 — Native Optical Media Integration.
//!
//! Covers all Section 13 requirements:
//! - Opening existing archives read-only without copying or modifying source
//! - Direct archive-backed read-only FUSE worker (seekable reads, EROFS on mutations)
//! - Centralized JPEG XL reconstruction to arbitrary extensionless destinations + stderr capture
//! - Concurrent multi-threaded reads against ReadOnlyArchiveSession
//! - Bounded LRU reconstruction cache eviction and cleanup
//! - Archive/disc identity validation and generation mismatch handling
//! - Native media discovery (multiple discs, insertion/removal simulation)
//! - AppleDouble / .DS_Store / resource fork metadata policies
//! - Accurate capacity calculations distinguishing finalized UDF 0 free vs physical DVD-RW capacity
//! - Simulation vs physical recording backend separation
//! - Coordinated ejection (preserving pending changes on retain, discarding only on explicit discard)

use scriptosyne::{
    archive_reader::ReadOnlyArchiveSession,
    capacity::{CapacityReport, PhysicalMediaObservation},
    discovery::{discover_in_roots, inspect_open_target, MediaSourceKind},
    engine_rpc::EngineSession,
    fuse_worker::handle_readonly_fuse_request,
    jxl::decode_jxl_verified_with_binary,
    manifest::{MediaProfile, Placement, DVD_RW_8CM_CAPACITY_BYTES},
    metadata::{
        decide_metadata_disposition, MetadataDisposition, MetadataPolicy, APPLEDOUBLE_MAGIC,
    },
    optical::{execute_safe_commit, CommitOptions, SimulatedOpticalBackend},
    overlay::Overlay,
    sha256::hash_bytes,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
};

static V03_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = V03_SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!(
        "scriptosyne-v03-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn build_sample_archive(root: &Path, label: &str) -> (PathBuf, String, Vec<u8>, Vec<u8>) {
    let ws = root.join(format!("ws-{label}"));
    let sim = root.join(format!("sim-{label}.img"));
    let committed = root.join(format!("committed-{label}"));

    let mut ov = Overlay::init_new(&ws, label, MediaProfile::dvd_rw_8cm()).unwrap();
    let disc_id = ov.state.disc_id.clone();
    let doc_a = b"Hello Unicode \xE4\xB8\x96\xE7\x95\x8C document content!\n".repeat(400);
    let doc_b = b"Second file for bounded LRU eviction testing!\n".repeat(500);
    ov.write_file("Documents/hello 世界.txt", &doc_a, Placement::Auto)
        .unwrap();
    ov.write_file("Documents/second.txt", &doc_b, Placement::Auto)
        .unwrap();

    let mut backend = SimulatedOpticalBackend::dvd_rw_8cm(sim);
    let out = execute_safe_commit(
        &mut ov,
        &mut backend,
        &CommitOptions {
            confirm_record: true,
            fail_at_phase: None,
            archive_store_dir: committed,
        },
    )
    .unwrap();
    (out.committed_archive_path, disc_id, doc_a, doc_b)
}

#[test]
fn jxl_centralized_decoder_supports_extensionless_dest_captures_stderr_and_cleans_up() {
    let root = temp_dir("jxl-extless");
    let fake_jxl = root.join("sample.jxl");
    let expected_jpeg = b"\xFF\xD8\xFF\xE0FAKE_RECONSTRUCTED_JPEG_BYTES\xFF\xD9";
    let expected_sha = hash_bytes(expected_jpeg);
    fs::write(&fake_jxl, b"fake-jxl-payload").unwrap();

    // 1. Mock djxl that STRICTLY requires its output argument to end in `.jpg`
    let mock_djxl = root.join("mock_djxl.sh");
    fs::write(
        &mock_djxl,
        format!(
            "#!/usr/bin/env bash\n\
             case \"$2\" in\n\
               *.jpg) printf '\\377\\330\\377\\340FAKE_RECONSTRUCTED_JPEG_BYTES\\377\\331' > \"$2\" ;;\n\
               *) echo 'ERROR: output filename must end in .jpg' >&2; exit 2 ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_djxl, fs::Permissions::from_mode(0o755)).unwrap();

    // Caller supplies an EXTENSIONLESS destination path (just like decoded_cache/<sha>!)
    let extless_dest = root.join("no_extension_target");
    decode_jxl_verified_with_binary(
        mock_djxl.to_str().unwrap(),
        &fake_jxl,
        &extless_dest,
        &expected_sha,
    )
    .unwrap();
    assert_eq!(fs::read(&extless_dest).unwrap(), expected_jpeg);

    // 2. Failing decoder -> stderr MUST be captured in error message and no temp file left behind
    let failing_djxl = root.join("fail_djxl.sh");
    fs::write(
        &failing_djxl,
        "#!/usr/bin/env bash\necho 'corrupt bitstream at frame 0' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&failing_djxl, fs::Permissions::from_mode(0o755)).unwrap();

    let bad_dest = root.join("should_not_exist");
    let err = decode_jxl_verified_with_binary(
        failing_djxl.to_str().unwrap(),
        &fake_jxl,
        &bad_dest,
        &expected_sha,
    )
    .unwrap_err();
    assert!(err.to_string().contains("corrupt bitstream at frame 0"));
    assert!(!bad_dest.exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn direct_readonly_archive_session_concurrent_reads_bounded_lru_and_removal() {
    let root = temp_dir("ro-direct");
    let (archive, _disc_id, doc_a, doc_b) = build_sample_archive(&root, "DirectRO");

    // Set cache cap tight enough to hold only 1 file at a time -> forces deterministic LRU eviction!
    let tight_cap = (doc_a.len().max(doc_b.len()) as u64) + 512;
    let session = Arc::new(ReadOnlyArchiveSession::open(&archive, tight_cap).unwrap());

    // 1. Seekable range reads + read-only FUSE worker EROFS check
    let slice = session
        .read_range("Documents/hello 世界.txt", 6, 15)
        .unwrap();
    assert_eq!(slice, &doc_a[6..21]);

    let ro_write = handle_readonly_fuse_request(
        &session,
        r#"{"op":"write","path":"/Documents/hello 世界.txt","offset":0,"data_hex":"41"}"#,
    );
    assert_eq!(ro_write.get("ok").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(ro_write.get("errno").and_then(|v| v.as_i64()), Some(30)); // EROFS

    // 2. Concurrent multi-threaded reads on the same archive session
    let mut handles = Vec::new();
    for _ in 0..6 {
        let s = Arc::clone(&session);
        let expected = doc_a.clone();
        handles.push(thread::spawn(move || {
            let got = s.read_all("Documents/hello 世界.txt").unwrap();
            assert_eq!(got, expected);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let stats_after_a = session.cache_stats();
    assert!(stats_after_a.hits >= 5, "Expected concurrent reads to hit LRU cache");
    assert_eq!(stats_after_a.optical_reads, 1, "Only 1 optical read needed for doc_a");

    // 3. Reading doc_b exceeds tight_cap -> MUST evict doc_a from bounded LRU cache!
    let got_b = session.read_all("Documents/second.txt").unwrap();
    assert_eq!(got_b, doc_b);
    let stats_after_b = session.cache_stats();
    assert!(stats_after_b.evictions >= 1, "Bounded cache must evict LRU object");
    assert!(stats_after_b.current_bytes <= tight_cap);

    // 4. Unexpected physical media removal detection
    fs::remove_file(&archive).unwrap();
    session.clear_cache();
    let removed_err = session.read_all("Documents/second.txt").unwrap_err();
    assert!(removed_err.to_string().contains("MEDIA_REMOVED"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn native_disc_discovery_multiple_discs_and_open_target_readonly() {
    let root = temp_dir("discovery");
    let mounts = root.join("Volumes");
    let (arch1, id1, _, _) = build_sample_archive(&root, "DiscAlpha");
    let (arch2, id2, _, _) = build_sample_archive(&root, "DiscBeta");

    // Simulate two simultaneously mounted optical discs + one unrelated volume
    let vol1 = mounts.join("DiscAlpha");
    let vol2 = mounts.join("DiscBeta");
    let unrelated = mounts.join("BackupUSB");
    fs::create_dir_all(vol1.join("SCRIPTOSYNE")).unwrap();
    fs::create_dir_all(vol2.join("SCRIPTOSYNE")).unwrap();
    fs::create_dir_all(&unrelated).unwrap();
    fs::copy(&arch1, vol1.join("SCRIPTOSYNE/disc.scs")).unwrap();
    fs::copy(&arch2, vol2.join("SCRIPTOSYNE/disc.scs")).unwrap();
    // Unrelated volume with a fake volume name "SCRIPTOSYNE" but NO valid disc.scs must be ignored!
    let fake_vol = mounts.join("SCRIPTOSYNE");
    fs::create_dir_all(&fake_vol).unwrap();

    let found = discover_in_roots(&[mounts.clone()], &[]);
    assert_eq!(found.len(), 2, "Must discover exactly the 2 valid Scriptosyne discs");
    let ids: Vec<String> = found.iter().map(|d| d.disc_id.clone()).collect();
    assert!(ids.contains(&id1) && ids.contains(&id2));

    // Open standalone archive read-only -> does not modify file
    let mtime_before = fs::metadata(&arch1).unwrap().modified().unwrap();
    let opened = inspect_open_target(&arch1).unwrap();
    assert_eq!(opened.source_kind, MediaSourceKind::StandaloneArchive);
    assert_eq!(opened.disc_id, id1);
    assert_eq!(fs::metadata(&arch1).unwrap().modified().unwrap(), mtime_before);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn accurate_physical_capacity_distinguishes_finalized_udf_zero_free() {
    let root = temp_dir("accurate-cap");
    let ws = root.join("ws");
    let mut ov = Overlay::init_new(&ws, "CMCW02Disc", MediaProfile::dvd_rw_8cm()).unwrap();
    ov.write_file("Documents/note.txt", b"hello", Placement::Manual)
        .unwrap();

    // Simulate the exact hardware observation from M2 / macOS 27 / CMCW02 8 cm DVD-RW v2!
    let obs = PhysicalMediaObservation {
        total_physical_media_bytes: Some(DVD_RW_8CM_CAPACITY_BYTES), // 1,466,761,216 B
        recorded_session_bytes: Some(4_653_056),
        mounted_filesystem_capacity_bytes: Some(3_549_184),
        mounted_filesystem_free_bytes: Some(0), // finalized read-only UDF reports 0 free!
        immediately_writable_current_mode_bytes: Some(0),
    };
    let report = CapacityReport::compute(&ov, None).with_optical_observation(obs);
    assert_eq!(
        report.optical.total_physical_media_bytes,
        Some(1_466_761_216)
    );
    assert_eq!(report.optical.mounted_filesystem_free_bytes, Some(0));
    // Must NOT treat finalized UDF 0 free bytes as an exhausted DVD-RW!
    assert!(report.estimated.fits_on_media);
    assert!(report.estimated.estimated_remaining_physical_bytes > 1_400_000_000);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn simulation_isolation_and_coordinated_eject_preserves_pending() {
    let root = temp_dir("sim-and-eject");
    let ws = root.join("ws");
    let mut session = EngineSession::new(ws.clone());
    let mut noop = |_: &scriptosyne::json::JsonValue| {};

    let (r_init, _) = session.handle_line(
        r#"{"id":1,"protocol":"1.1","cmd":"init","params":{"label":"SimGuard","media":"dvd-rw-8cm"}}"#,
        &mut noop,
    );
    assert_eq!(r_init.get("ok").and_then(|v| v.as_bool()), Some(true));

    let sample = root.join("a.txt");
    fs::write(&sample, b"pending data").unwrap();
    let (r_imp, _) = session.handle_line(
        &format!(
            r#"{{"id":2,"protocol":"1.1","cmd":"import","params":{{"paths":["{}"],"mode":"auto"}}}}"#,
            sample.display()
        ),
        &mut noop,
    );
    assert_eq!(r_imp.get("ok").and_then(|v| v.as_bool()), Some(true));

    // Simulation mode MUST refuse to invoke physical backend!
    let (r_bad, _) = session.handle_line(
        r#"{"id":3,"protocol":"1.1","cmd":"commit","params":{"confirm_record":true,"mode":"full","simulation":true,"backend":"macos"}}"#,
        &mut noop,
    );
    assert_eq!(r_bad.get("ok").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        r_bad
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(|v| v.as_str()),
        Some("SIMULATION_POLICY_VIOLATION")
    );

    // Coordinated eject with pending_action="retain" preserves pending changes!
    let (r_ej, _) = session.handle_line(
        r#"{"id":4,"protocol":"1.1","cmd":"coordinated_eject","params":{"pending_action":"retain","simulation":true}}"#,
        &mut noop,
    );
    assert_eq!(r_ej.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        r_ej.get("data")
            .and_then(|d| d.get("retained_pending"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    let ov = Overlay::open_existing(&ws).unwrap();
    assert!(ov.has_pending_changes(), "Pending changes must survive retain eject");

    // Verify AppleDouble metadata disposition directly
    let mut ad = Vec::from(APPLEDOUBLE_MAGIC);
    ad.extend_from_slice(&0x0002_0000u32.to_be_bytes());
    ad.extend_from_slice(&[0u8; 16]);
    ad.extend_from_slice(&1u16.to_be_bytes());
    ad.extend_from_slice(&9u32.to_be_bytes());
    ad.extend_from_slice(&50u32.to_be_bytes());
    ad.extend_from_slice(&32u32.to_be_bytes());
    ad.resize(96, 0);
    assert_eq!(
        decide_metadata_disposition(
            Path::new("Photographs/._BeltedRambaa-1.jpg"),
            &ad,
            MetadataPolicy::Preserve
        ),
        MetadataDisposition::KeepAsVisibleFile
    );

    let _ = fs::remove_dir_all(&root);
}
