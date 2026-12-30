//! Line-delimited JSON-RPC FUSE worker for the native macFUSE / libfuse2 C bridge.
//!
//! All filesystem logic (merged view, COW single-file reads, metadata-only renames,
//! tombstones, persistent WAL, and real optical capacity reporting via `statfs`)
//! stays in Rust inside `Overlay`, keeping the C FUSE shim thin and auditable.

use crate::{
    capacity::CapacityReport,
    json::{parse_json, JsonValue},
    manifest::{EntryKind, Placement, DVD_SECTOR_BYTES},
    overlay::Overlay,
    sha256::to_hex,
    Result,
};
use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
};

// Standard POSIX errno values (identical on macOS and Linux for these codes)
const ENOENT: i64 = 2;
const EIO: i64 = 5;
const EEXIST: i64 = 17;
const EISDIR: i64 = 21;
const EINVAL: i64 = 22;
const EROFS: i64 = 30;
const ENOTEMPTY: i64 = 39;

pub fn handle_fuse_request(overlay: &mut Overlay, line: &str) -> JsonValue {
    let req = match parse_json(line) {
        Ok(v) => v,
        Err(_) => return err_resp(EINVAL, "invalid json"),
    };
    let Some(op) = req.get("op").and_then(|v| v.as_str()) else {
        return err_resp(EINVAL, "missing op");
    };

    match op {
        "getattr" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match overlay.stat(path) {
                Ok(Some(e)) => {
                    let mut m = ok_map();
                    m.insert("kind".into(), JsonValue::Str(e.kind.as_str().into()));
                    m.insert("size".into(), JsonValue::Uint(e.size));
                    m.insert("mtime".into(), JsonValue::Uint(e.mtime));
                    JsonValue::Object(m)
                }
                Ok(None) => err_resp(ENOENT, "not found"),
                Err(e) => err_resp(EIO, &e.to_string()),
            }
        }
        "readdir" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match overlay.list_dir(path) {
                Ok(children) => {
                    let names = children
                        .into_iter()
                        .filter_map(|e| {
                            e.path
                                .rsplit('/')
                                .next()
                                .map(|n| JsonValue::Str(n.to_string()))
                        })
                        .collect();
                    let mut m = ok_map();
                    m.insert("entries".into(), JsonValue::Array(names));
                    JsonValue::Object(m)
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "read" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let offset = req.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let size = req.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            match overlay.read_file(path) {
                Ok(bytes) => {
                    let slice = if offset >= bytes.len() {
                        &[][..]
                    } else {
                        let end = offset.saturating_add(size).min(bytes.len());
                        &bytes[offset..end]
                    };
                    let mut m = ok_map();
                    m.insert("data_hex".into(), JsonValue::Str(to_hex(slice)));
                    m.insert("len".into(), JsonValue::Uint(slice.len() as u64));
                    JsonValue::Object(m)
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else if msg.contains("directory") {
                        err_resp(EISDIR, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "create" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match overlay.write_file(path, &[], Placement::Manual) {
                Ok(()) => JsonValue::Object(ok_map()),
                Err(e) => err_resp(EIO, &e.to_string()),
            }
        }
        "write" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let offset = req.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
            let hex = req.get("data_hex").and_then(|v| v.as_str()).unwrap_or("");
            let data = match decode_hex(hex) {
                Ok(b) => b,
                Err(msg) => return err_resp(EINVAL, &msg),
            };
            match overlay.write_file_at(path, offset, &data) {
                Ok(n) => {
                    let mut m = ok_map();
                    m.insert("written".into(), JsonValue::Uint(n as u64));
                    JsonValue::Object(m)
                }
                Err(e) => err_resp(EIO, &e.to_string()),
            }
        }
        "truncate" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let size = req.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            match overlay.truncate_file(path, size) {
                Ok(()) => JsonValue::Object(ok_map()),
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "mkdir" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match overlay.stat(path) {
                Ok(Some(_)) => return err_resp(EEXIST, "already exists"),
                Ok(None) => {}
                Err(e) => return err_resp(EIO, &e.to_string()),
            }
            match overlay.mkdir(path, Placement::Manual) {
                Ok(()) => JsonValue::Object(ok_map()),
                Err(e) => err_resp(EIO, &e.to_string()),
            }
        }
        "unlink" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match overlay.stat(path) {
                Ok(Some(e)) if e.kind == EntryKind::Dir => return err_resp(EISDIR, "is directory"),
                Ok(None) => return err_resp(ENOENT, "not found"),
                Ok(Some(_)) => {}
                Err(e) => return err_resp(EIO, &e.to_string()),
            }
            match overlay.delete(path, false) {
                Ok(()) => JsonValue::Object(ok_map()),
                Err(e) => err_resp(EIO, &e.to_string()),
            }
        }
        "rmdir" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match overlay.delete(path, false) {
                Ok(()) => JsonValue::Object(ok_map()),
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not empty") {
                        err_resp(ENOTEMPTY, &msg)
                    } else if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "rename" => {
            let from = req.get("from").and_then(|v| v.as_str()).unwrap_or("");
            let to = req.get("to").and_then(|v| v.as_str()).unwrap_or("");
            // POSIX rename overwrites an existing target file if present
            if let Ok(Some(target)) = overlay.stat(to) {
                if target.kind == EntryKind::File {
                    let _ = overlay.delete(to, false);
                }
            }
            match overlay.rename(from, to) {
                Ok(()) => JsonValue::Object(ok_map()),
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else if msg.contains("exists") {
                        err_resp(EEXIST, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "statfs" => {
            let cap = CapacityReport::compute(overlay, None);
            let total_blocks = cap.measured.physical_media_capacity_bytes / DVD_SECTOR_BYTES;
            let free_bytes = cap.estimated.estimated_remaining_physical_bytes.max(0) as u64;
            let free_blocks = free_bytes / DVD_SECTOR_BYTES;
            let mut m = ok_map();
            m.insert("bsize".into(), JsonValue::Uint(DVD_SECTOR_BYTES));
            m.insert("blocks".into(), JsonValue::Uint(total_blocks));
            m.insert("bfree".into(), JsonValue::Uint(free_blocks));
            m.insert("bavail".into(), JsonValue::Uint(free_blocks));
            JsonValue::Object(m)
        }
        _ => err_resp(EINVAL, "unsupported op"),
    }
}

pub fn run_stdio_worker(overlay: &mut Overlay) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = handle_fuse_request(overlay, &line);
        writeln!(out, "{}", resp.to_compact_string())?;
        out.flush()?;
    }
    Ok(())
}

/// Handle a FUSE JSON-RPC request directly against a read-only physical or standalone
/// `.scs` archive (no full extraction, bounded LRU cache, returns EROFS on mutations).
pub fn handle_readonly_fuse_request(
    session: &crate::archive_reader::ReadOnlyArchiveSession,
    line: &str,
) -> JsonValue {
    let req = match parse_json(line) {
        Ok(v) => v,
        Err(_) => return err_resp(EINVAL, "invalid json"),
    };
    let Some(op) = req.get("op").and_then(|v| v.as_str()) else {
        return err_resp(EINVAL, "missing op");
    };

    match op {
        "getattr" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match session.stat(path) {
                Ok(Some(e)) => {
                    let mut m = ok_map();
                    m.insert("kind".into(), JsonValue::Str(e.kind.as_str().into()));
                    m.insert("size".into(), JsonValue::Uint(e.size));
                    m.insert("mtime".into(), JsonValue::Uint(e.mtime));
                    JsonValue::Object(m)
                }
                Ok(None) => err_resp(ENOENT, "not found"),
                Err(e) => err_resp(EIO, &e.to_string()),
            }
        }
        "readdir" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            match session.list_dir(path) {
                Ok(children) => {
                    let names = children
                        .into_iter()
                        .filter_map(|e| {
                            e.path
                                .rsplit('/')
                                .next()
                                .map(|n| JsonValue::Str(n.to_string()))
                        })
                        .collect();
                    let mut m = ok_map();
                    m.insert("entries".into(), JsonValue::Array(names));
                    JsonValue::Object(m)
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "read" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let offset = req.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
            let size = req.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            match session.read_range(path, offset, size) {
                Ok(bytes) => {
                    let mut m = ok_map();
                    m.insert("data_hex".into(), JsonValue::Str(to_hex(&bytes)));
                    m.insert("len".into(), JsonValue::Uint(bytes.len() as u64));
                    JsonValue::Object(m)
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        err_resp(ENOENT, &msg)
                    } else if msg.contains("directory") {
                        err_resp(EISDIR, &msg)
                    } else {
                        err_resp(EIO, &msg)
                    }
                }
            }
        }
        "statfs" => {
            let total_blocks = session.manifest.media.capacity_bytes / DVD_SECTOR_BYTES;
            let mut m = ok_map();
            m.insert("bsize".into(), JsonValue::Uint(DVD_SECTOR_BYTES));
            m.insert("blocks".into(), JsonValue::Uint(total_blocks));
            m.insert("bfree".into(), JsonValue::Uint(0));
            m.insert("bavail".into(), JsonValue::Uint(0));
            JsonValue::Object(m)
        }
        "create" | "write" | "truncate" | "mkdir" | "unlink" | "rmdir" | "rename" => {
            err_resp(EROFS, "read-only Scriptosyne archive mount")
        }
        _ => err_resp(EINVAL, "unsupported op"),
    }
}

pub fn run_readonly_stdio_worker(
    archive_path: &std::path::Path,
    cache_limit_bytes: u64,
) -> Result<()> {
    let session =
        crate::archive_reader::ReadOnlyArchiveSession::open(archive_path, cache_limit_bytes)?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = handle_readonly_fuse_request(&session, &line);
        writeln!(out, "{}", resp.to_compact_string())?;
        out.flush()?;
    }
    Ok(())
}

fn ok_map() -> BTreeMap<String, JsonValue> {
    let mut m = BTreeMap::new();
    m.insert("ok".into(), JsonValue::Bool(true));
    m
}

fn err_resp(errno: i64, msg: &str) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("ok".into(), JsonValue::Bool(false));
    m.insert("errno".into(), JsonValue::Int(errno));
    m.insert("error".into(), JsonValue::Str(msg.to_string()));
    JsonValue::Object(m)
}

fn decode_hex(hex: &str) -> std::result::Result<Vec<u8>, String> {
    if hex.len() % 2 != 0 {
        return Err("Odd hex length".into());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = from_hex_digit(pair[0])?;
        let lo = from_hex_digit(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn from_hex_digit(b: u8) -> std::result::Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("Invalid hex byte 0x{b:02x}")),
    }
}
