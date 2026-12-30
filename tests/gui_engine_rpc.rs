//! Automated frontend integration tests exercising the shared Rust engine's
//! versioned JSON-RPC v1.0 stdio interface (`scs --workspace DIR gui-engine`)
//! used by the macOS SwiftUI/AppKit, Linux FLTK, and Windows Win32 frontends.

use scriptosyne::{
    engine_rpc::{EngineSession, ENGINE_PROTOCOL_VERSION},
    json::parse_json,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

static GUI_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = GUI_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!(
        "scriptosyne-gui-rpc-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn run_engine_batch(workspace: &Path, requests: &[String]) -> Vec<scriptosyne::json::JsonValue> {
    let scs = env!("CARGO_BIN_EXE_scs");
    let mut child = Command::new(scs)
        .args(["--workspace", workspace.to_str().unwrap(), "gui-engine"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        for req in requests {
            writeln!(stdin, "{req}").unwrap();
        }
        writeln!(stdin, r#"{{"id":999,"protocol":"1.0","cmd":"shutdown"}}"#).unwrap();
    }

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "gui-engine stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| parse_json(l).unwrap())
        .collect()
}

#[test]
fn gui_engine_full_frontend_lifecycle_events_and_safety_gates() {
    let root = temp_dir("lifecycle");
    let ws = root.join("workspace");
    let sample_file = root.join("report.pdf");
    let sim_disc = root.join("virtual-dvd.img");
    let extract_dest = root.join("restored-no-fuse");
    fs::write(&sample_file, b"%PDF-1.7\nScriptosyne GUI test document\n".repeat(40)).unwrap();

    // 1. Handshake, init, import (streaming progress), status, capacity, unconfirmed commit gate, eject warning
    let msgs = run_engine_batch(
        &ws,
        &[
            r#"{"id":1,"protocol":"1.0","cmd":"hello"}"#.into(),
            r#"{"id":2,"protocol":"1.0","cmd":"init","params":{"label":"KekaStyle8cm","media":"dvd-rw-8cm"}}"#.into(),
            format!(
                r#"{{"id":3,"protocol":"1.0","cmd":"import","params":{{"paths":["{}"],"mode":"auto"}}}}"#,
                sample_file.display()
            ),
            r#"{"id":4,"protocol":"1.0","cmd":"status"}"#.into(),
            r#"{"id":5,"protocol":"1.0","cmd":"capacity"}"#.into(),
            format!(
                r#"{{"id":6,"protocol":"1.0","cmd":"commit","params":{{"confirm_record":false,"mode":"full","backend":"sim","device":"{}"}}}}"#,
                sim_disc.display()
            ),
            format!(
                r#"{{"id":7,"protocol":"1.0","cmd":"eject","params":{{"backend":"sim","device":"{}","force":false}}}}"#,
                sim_disc.display()
            ),
        ],
    );

    let resp = |id: u64| {
        msgs.iter()
            .find(|m| {
                m.get("type").and_then(|v| v.as_str()) == Some("response")
                    && m.get("id").and_then(|v| v.as_u64()) == Some(id)
            })
            .cloned()
            .expect("missing response")
    };

    // Hello
    let r1 = resp(1);
    assert_eq!(r1.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        r1.get("data")
            .and_then(|d| d.get("protocol"))
            .and_then(|v| v.as_str()),
        Some(ENGINE_PROTOCOL_VERSION)
    );

    // Init
    assert_eq!(resp(2).get("ok").and_then(|v| v.as_bool()), Some(true));

    // Import emitted progress events AND succeeded
    let import_events = msgs
        .iter()
        .filter(|m| {
            m.get("type").and_then(|v| v.as_str()) == Some("event")
                && m.get("id").and_then(|v| v.as_u64()) == Some(3)
        })
        .count();
    assert!(import_events >= 2, "Expected progress events during import");
    assert_eq!(resp(3).get("ok").and_then(|v| v.as_bool()), Some(true));

    // Status reflects 1 pending staged file
    let r4 = resp(4);
    assert_eq!(
        r4.get("data")
            .and_then(|d| d.get("has_pending_changes"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );

    // Capacity distinguishes measured vs estimated
    let r5 = resp(5);
    assert!(r5.get("data").and_then(|d| d.get("measured")).is_some());
    assert!(r5.get("data").and_then(|d| d.get("estimated")).is_some());

    // Unconfirmed commit MUST be rejected with CONFIRMATION_REQUIRED
    let r6 = resp(6);
    assert_eq!(r6.get("ok").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        r6.get("error")
            .and_then(|e| e.get("code"))
            .and_then(|v| v.as_str()),
        Some("CONFIRMATION_REQUIRED")
    );

    // Eject with pending changes MUST warn/block with UNCOMMITTED_CHANGES
    let r7 = resp(7);
    assert_eq!(r7.get("ok").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        r7.get("error")
            .and_then(|e| e.get("code"))
            .and_then(|v| v.as_str()),
        Some("UNCOMMITTED_CHANGES")
    );

    // 2. Confirmed full-disc commit -> verify -> extract (non-FUSE fallback) -> safe eject!
    let msgs2 = run_engine_batch(
        &ws,
        &[
            format!(
                r#"{{"id":10,"protocol":"1.0","cmd":"commit","params":{{"confirm_record":true,"mode":"full","backend":"sim","device":"{}"}}}}"#,
                sim_disc.display()
            ),
            r#"{"id":11,"protocol":"1.0","cmd":"verify"}"#.into(),
            format!(
                r#"{{"id":12,"protocol":"1.0","cmd":"eject","params":{{"backend":"sim","device":"{}","force":false}}}}"#,
                sim_disc.display()
            ),
        ],
    );
    let resp2 = |id: u64| {
        msgs2
            .iter()
            .find(|m| {
                m.get("type").and_then(|v| v.as_str()) == Some("response")
                    && m.get("id").and_then(|v| v.as_u64()) == Some(id)
            })
            .cloned()
            .expect("missing response")
    };

    let r10 = resp2(10);
    assert_eq!(r10.get("ok").and_then(|v| v.as_bool()), Some(true));
    let committed_archive = r10
        .get("data")
        .and_then(|d| d.get("committed_archive_path"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    assert_eq!(resp2(11).get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(resp2(12).get("ok").and_then(|v| v.as_bool()), Some(true));

    // Extract committed archive without FUSE/macFUSE/WinFsp!
    let msgs3 = run_engine_batch(
        &ws,
        &[format!(
            r#"{{"id":13,"protocol":"1.0","cmd":"extract","params":{{"archive_path":"{}","dest_dir":"{}"}}}}"#,
            committed_archive,
            extract_dest.display()
        )],
    );
    let r13 = msgs3
        .iter()
        .find(|m| m.get("type").and_then(|v| v.as_str()) == Some("response") && m.get("id").and_then(|v| v.as_u64()) == Some(13))
        .unwrap();
    assert_eq!(r13.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert!(extract_dest.join("Documents/report.pdf").is_file());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn gui_engine_cancel_safety_blocks_during_recording() {
    let root = temp_dir("cancel-safety");
    let mut session = EngineSession::new(root.join("ws"));
    assert!(session.request_cancel(), "Cancel should succeed when idle");
    session.clear_cancel();
    session.recording_active = true;
    assert!(
        !session.request_cancel(),
        "Cancel MUST be refused while physical recording is active"
    );
    let _ = fs::remove_dir_all(&root);
}
