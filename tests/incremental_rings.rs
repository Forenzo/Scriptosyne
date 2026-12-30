//! Comprehensive validation suite for:
//! - Incremental DVD-RW Restricted Overwrite recording (Section 9)
//! - Adaptive Logical Rings with noncontiguous extent allocation, growth/contraction,
//!   refcounting, global deduplication, and deferred reclamation (Section 10)
//! - Lightweight statistical adaptive optimization engine (Section 11)
//! - Fault injection: full-disc, interrupted recording, corrupted metadata,
//!   unexpected media removal, sequential-mode fallback, and physical-vs-logical
//!   write amplification measurement (Section 12)

use scriptosyne::{
    manifest::{MediaProfile, Placement, DVD_ECC_BLOCK_BYTES},
    optical::{
        block_device::SimulatedOpticalBlockDevice,
        incremental::{SUPERBLOCK_A_LBA, SUPERBLOCK_B_LBA},
        mmc::MediaRecordingMode,
        rings::{IncrementalRingEngine, RingKind},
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

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(name: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!(
        "scriptosyne-inc-{name}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn incremental_create_modify_preserve_unchanged_sectors_and_measure_write_amp() {
    let root = temp_dir("inc-write-amp");
    let ws = root.join("ws");
    let media_path = root.join("sim-8cm.dvdrw");

    // 4 MiB simulated Restricted Overwrite DVD-RW for fast testing
    let mut dev = SimulatedOpticalBlockDevice::create(media_path, 4 * 1024 * 1024).unwrap();
    let mut ov = Overlay::init_new(&ws, "IncDisc", MediaProfile::dvd_rw_8cm()).unwrap();
    let mut engine =
        IncrementalRingEngine::format_new(&mut dev, &ov.state.disc_id, "IncDisc").unwrap();

    // Generation 1: write a 256 KiB incompressible file (Direct ring) + a compressible text file (GeneralCompressed ring)
    let big_direct: Vec<u8> = {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        for i in 0..(256 * 1024) {
            v.push(((i * 31 + 17) & 0xFF) as u8);
        }
        v
    };
    let text_doc = "Scriptosyne incremental optical storage test line.\n"
        .repeat(1200)
        .into_bytes();

    ov.write_file("Photographs/big.png", &big_direct, Placement::Auto)
        .unwrap();
    ov.write_file("Documents/spec.txt", &text_doc, Placement::Auto)
        .unwrap();

    let rep1 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert_eq!(rep1.generation, 1);
    assert_eq!(rep1.newly_written_objects, 2);
    assert_eq!(rep1.dedup_reused_objects, 0);

    // Record the exact LBA & wear count of big_direct before Generation 2
    let big_sha = hash_bytes(&big_direct);
    let big_lba = engine.index.objects.get(&big_sha).unwrap().extent.start_lba;
    let big_wear_before = *dev.ecc_write_counts.get(&big_lba).unwrap();

    // Generation 2: add a small 4 KiB file WITHOUT touching big.png or spec.txt!
    let small_update = b"Small incremental note added in generation 2.\n".repeat(100);
    ov.write_file("Documents/small.txt", &small_update, Placement::Manual)
        .unwrap();
    let rep2 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert_eq!(rep2.generation, 2);
    assert_eq!(rep2.dedup_reused_objects, 2);
    assert_eq!(rep2.newly_written_objects, 1);

    // Unchanged big_direct sector MUST NOT have been rewritten!
    let big_wear_after = *dev.ecc_write_counts.get(&big_lba).unwrap();
    assert_eq!(
        big_wear_before, big_wear_after,
        "Unchanged object sectors must never be rewritten during incremental commit"
    );

    // Physical bytes rewritten in Gen 2 MUST be vastly smaller than rewriting the whole 256+ KiB disc!
    assert!(
        rep2.physical_bytes_rewritten < big_direct.len() as u64,
        "Expected incremental physical write ({}) < unchanged file size ({})",
        rep2.physical_bytes_rewritten,
        big_direct.len()
    );

    // Exact bit-perfect reconstruction of all files
    assert_eq!(
        engine.read_file(&mut dev, "Photographs/big.png").unwrap(),
        big_direct
    );
    assert_eq!(
        engine.read_file(&mut dev, "Documents/spec.txt").unwrap(),
        text_doc
    );
    assert_eq!(
        engine.read_file(&mut dev, "Documents/small.txt").unwrap(),
        small_update
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ring_expansion_contraction_dedup_and_space_reclamation() {
    let root = temp_dir("rings-expand-reclaim");
    let ws = root.join("ws");
    let media_path = root.join("sim-ring.dvdrw");

    let mut dev = SimulatedOpticalBlockDevice::create(media_path, 2 * 1024 * 1024).unwrap();
    let mut ov = Overlay::init_new(&ws, "RingDyn", MediaProfile::dvd_rw_8cm()).unwrap();
    let mut engine =
        IncrementalRingEngine::format_new(&mut dev, &ov.state.disc_id, "RingDyn").unwrap();

    // Gen 1: Interleave Direct and GeneralCompressed ring objects so they acquire noncontiguous extents
    let png_a: Vec<u8> = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x11; 40_000]].concat();
    let doc_a = "Compressible text block A\n".repeat(3000).into_bytes();
    let png_b: Vec<u8> = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x22; 40_000]].concat();

    ov.write_file("Photographs/a.png", &png_a, Placement::Auto).unwrap();
    ov.write_file("Documents/a.txt", &doc_a, Placement::Auto).unwrap();
    ov.write_file("Photographs/b.png", &png_b, Placement::Auto).unwrap();
    // Global exact duplicate of png_a in another folder -> must share extent with refcount=2!
    ov.write_file("Copies/a_copy.png", &png_a, Placement::Manual).unwrap();

    let r1 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert_eq!(r1.newly_written_objects, 3);
    let png_a_sha = hash_bytes(&png_a);
    assert_eq!(engine.index.objects.get(&png_a_sha).unwrap().refcount, 2);

    // Check both GeneralCompressed and Direct rings acquired dynamic extents
    let direct_sectors_g1 = r1
        .fragmentation
        .per_ring
        .iter()
        .find(|r| r.ring == RingKind::Direct)
        .unwrap()
        .allocated_sectors;
    assert!(direct_sectors_g1 >= 64);

    // Gen 2: Delete one copy of png_a (refcount drops 2 -> 1, extent MUST stay alive!) and delete png_b (refcount -> 0)
    ov.delete("Copies/a_copy.png", false).unwrap();
    ov.delete("Photographs/b.png", false).unwrap();
    let r2 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert_eq!(engine.index.objects.get(&png_a_sha).unwrap().refcount, 1);
    assert!(!engine.index.objects.contains_key(&hash_bytes(&png_b)));
    let direct_sectors_g2 = r2
        .fragmentation
        .per_ring
        .iter()
        .find(|r| r.ring == RingKind::Direct)
        .unwrap()
        .allocated_sectors;
    assert!(
        direct_sectors_g2 < direct_sectors_g1,
        "Direct ring should contract after deleting unreferenced object"
    );

    // Gen 3 & Gen 4: Deferred epoch reclamation frees png_b's sectors back into shared pool!
    ov.write_file("Other/marker1.bin", b"m1", Placement::Manual).unwrap();
    let _r3 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    ov.write_file("Other/marker2.bin", b"m2", Placement::Manual).unwrap();
    let r4 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert!(
        r4.reclaimed_sectors > 0,
        "Deferred epoch reclamation must return deleted extents to shared free pool"
    );

    assert_eq!(engine.read_file(&mut dev, "Photographs/a.png").unwrap(), png_a);
    assert_eq!(engine.read_file(&mut dev, "Documents/a.txt").unwrap(), doc_a);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn full_disc_interrupted_recording_corrupted_metadata_and_unexpected_removal() {
    let root = temp_dir("fault-injection");
    let ws = root.join("ws");
    let media_path = root.join("sim-small.dvdrw");

    // Small 512 KiB simulated disc (16 ECC blocks = 256 sectors; data starts at LBA 64 -> 192 sectors = 384 KiB)
    let mut dev = SimulatedOpticalBlockDevice::create(media_path, 512 * 1024).unwrap();
    let mut ov = Overlay::init_new(&ws, "FaultDisc", MediaProfile::dvd_rw_8cm()).unwrap();
    let mut engine =
        IncrementalRingEngine::format_new(&mut dev, &ov.state.disc_id, "FaultDisc").unwrap();

    // Gen 1: commit a clean baseline file
    let base_data = b"Baseline intact generation 1 data\n".repeat(100);
    ov.write_file("Documents/base.txt", &base_data, Placement::Manual)
        .unwrap();
    let g1 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert_eq!(g1.generation, 1);

    // 1. FULL-DISC CONDITION: attempt to write 450 KiB incompressible blob -> MUST fail cleanly!
    let huge: Vec<u8> = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x77; 450 * 1024]].concat();
    ov.write_file("Photographs/too_big.png", &huge, Placement::Manual)
        .unwrap();
    let full_err = engine.commit_incremental(&mut dev, &mut ov);
    assert!(full_err.is_err());
    assert!(full_err.unwrap_err().to_string().contains("Optical disc full"));
    // Remove oversized staged file; verify Gen 1 is still 100% intact!
    ov.delete("Photographs/too_big.png", false).unwrap();
    assert_eq!(
        engine.read_file(&mut dev, "Documents/base.txt").unwrap(),
        base_data
    );

    // 2. INTERRUPTED RECORDING: inject write failure mid-commit!
    let gen2_data = b"Generation 2 data\n".repeat(100);
    ov.write_file("Documents/gen2.txt", &gen2_data, Placement::Manual)
        .unwrap();
    dev.fail_after_write_ops = Some(0);
    let intr = engine.commit_incremental(&mut dev, &mut ov);
    assert!(intr.is_err());
    // Pending changes preserved and recovery reopens intact Generation 1!
    assert!(ov.has_pending_changes());
    dev.fail_after_write_ops = None;
    let recovered = IncrementalRingEngine::open_and_recover(&mut dev).unwrap();
    assert_eq!(recovered.superblock.generation, 1);

    // 3. UNEXPECTED MEDIA REMOVAL mid-write!
    dev.remove_media_on_next_write = true;
    let rem = engine.commit_incremental(&mut dev, &mut ov);
    assert!(rem.is_err());
    assert!(rem.unwrap_err().to_string().contains("unexpectedly removed"));
    assert!(ov.has_pending_changes());

    // Re-insert media and complete Generation 2 commit cleanly!
    dev.media_present = true;
    let g2 = engine.commit_incremental(&mut dev, &mut ov).unwrap();
    assert_eq!(g2.generation, 2);
    assert!(!ov.has_pending_changes());

    // 4. CORRUPTED METADATA (bit-flip active superblock slot -> automatic fallback to intact alternate slot!)
    let active_slot_lba = if engine.superblock.active_slot == 0 {
        SUPERBLOCK_A_LBA
    } else {
        SUPERBLOCK_B_LBA
    };
    dev.corrupt_byte(active_slot_lba, 20).unwrap();
    let mut fallback = IncrementalRingEngine::open_and_recover(&mut dev).unwrap();
    assert_eq!(
        fallback.superblock.generation, 1,
        "Corrupted active superblock must automatically fall back to intact previous slot"
    );
    assert_eq!(
        fallback.read_file(&mut dev, "Documents/base.txt").unwrap(),
        base_data
    );

    // 5. SEQUENTIAL MODE FALLBACK CHECK: switching media to Sequential mode cleanly refuses incremental writes
    dev.recording_mode = MediaRecordingMode::DvdRwSequential;
    ov.write_file("Documents/seq.txt", b"seq", Placement::Manual).unwrap();
    let seq_err = fallback.commit_incremental(&mut dev, &mut ov);
    assert!(seq_err.is_err());
    assert!(seq_err.unwrap_err().to_string().contains("full-disc fallback"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn adaptive_optimizer_zone_placement_and_repeated_modifications() {
    let root = temp_dir("optimizer-zones");
    let ws = root.join("ws");
    let media_path = root.join("sim-opt.dvdrw");

    let mut dev = SimulatedOpticalBlockDevice::create(media_path, 4 * 1024 * 1024).unwrap();
    let mut ov = Overlay::init_new(&ws, "OptDisc", MediaProfile::dvd_rw_8cm()).unwrap();
    let mut engine =
        IncrementalRingEngine::format_new(&mut dev, &ov.state.disc_id, "OptDisc").unwrap();

    // Seed hot-read and hot-write telemetry
    for _ in 0..5 {
        engine.index.optimizer.record_access("Documents/hot_read.bin", 1200);
    }
    for _ in 0..5 {
        engine.index.optimizer.record_modify("Projects/hot_write.bin", 8192);
    }

    let hr_bytes: Vec<u8> = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x33; 10_000]].concat();
    let hw_bytes: Vec<u8> = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x44; 10_000]].concat();
    ov.write_file("Documents/hot_read.bin", &hr_bytes, Placement::Manual)
        .unwrap();
    ov.write_file("Projects/hot_write.bin", &hw_bytes, Placement::Manual)
        .unwrap();
    engine.commit_incremental(&mut dev, &mut ov).unwrap();

    let hr_lba = engine
        .index
        .objects
        .get(&hash_bytes(&hr_bytes))
        .unwrap()
        .extent
        .start_lba;
    let hw_lba = engine
        .index
        .objects
        .get(&hash_bytes(&hw_bytes))
        .unwrap()
        .extent
        .start_lba;
    assert!(
        hr_lba < hw_lba,
        "Hot-read file (LBA {hr_lba}) should be placed in inner low-seek zone vs hot-write file (LBA {hw_lba}) in outer mutable zone"
    );

    // Repeated modifications (6 generations) with exact bit-perfect reconstruction at every step
    for rev in 1..=6u32 {
        let payload = format!("Revision {rev} content payload — exact verification.\n").repeat(80);
        ov.write_file("Projects/hot_write.bin", payload.as_bytes(), Placement::Manual)
            .unwrap();
        engine.commit_incremental(&mut dev, &mut ov).unwrap();
        assert_eq!(
            engine.read_file(&mut dev, "Projects/hot_write.bin").unwrap(),
            payload.as_bytes()
        );
    }
    assert_eq!(engine.verify_all(&mut dev).unwrap(), 2);

    // Verify CLI commands `commit-incremental`, `rings`, and `drive-probe`
    let scs = env!("CARGO_BIN_EXE_scs");
    let rings_out = Command::new(scs)
        .args(["rings", "--sim-block-device", dev.media_path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(rings_out.status.success());
    let stdout = String::from_utf8_lossy(&rings_out.stdout);
    assert!(stdout.contains("Dynamic Ring Allocation:"));
    assert!(stdout.contains("Adaptive Optimizer Telemetry:"));

    let probe_out = Command::new(scs).args(["drive-probe"]).output().unwrap();
    assert!(probe_out.status.success());
    assert!(String::from_utf8_lossy(&probe_out.stdout).contains("Optical Drive Capability Probe"));

    let _ = DVD_ECC_BLOCK_BYTES;
    let _ = fs::remove_dir_all(&root);
}
