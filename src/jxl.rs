//! Reversible JPEG XL transcoding with strict bit-perfect SHA-256 verification.
//!
//! Uses `cjxl --lossless_jpeg=1` and `djxl` when available on PATH.
//! Every transcoded blob is immediately decoded back to JPEG and its SHA-256
//! is compared against the original JPEG's SHA-256.
//!
//! Centralized JPEG reconstruction (`decode_jxl_verified`):
//! - Callers may pass ANY arbitrary destination path (including extensionless paths).
//! - Internally decodes to a private `.jpg`-suffixed temporary file so `djxl`
//!   always selects lossless JPEG bitstream reconstruction.
//! - Captures `djxl` stderr for clear diagnostics on failure.
//! - Verifies exact SHA-256, syncs to disk, and atomically publishes to `dest_jpeg`.
//! - Cleans up temporary files on any failure or interruption.

use crate::sha256::hash_file;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

static JXL_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub enum JxlTranscodeOutcome {
    Transcoded {
        jxl_path: PathBuf,
        original_size: u64,
        encoded_size: u64,
        encoded_sha256: String,
    },
    Skipped(String),
}

pub fn jxl_tools_available() -> bool {
    tool_present("cjxl") && tool_present("djxl")
}

fn tool_present(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Attempt reversible lossless JPEG -> JPEG XL transcoding with full round-trip
/// SHA-256 verification. Writes the verified `.jxl` file to `dest_jxl`.
pub fn transcode_jpeg_verified(
    src_jpeg: &Path,
    expected_jpeg_sha256: &str,
    dest_jxl: &Path,
    scratch_dir: &Path,
) -> JxlTranscodeOutcome {
    if !jxl_tools_available() {
        return JxlTranscodeOutcome::Skipped("cjxl/djxl not found on PATH".into());
    }

    let original_size = match fs::metadata(src_jpeg) {
        Ok(m) => m.len(),
        Err(e) => return JxlTranscodeOutcome::Skipped(format!("stat failed: {e}")),
    };

    let seq = JXL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_jxl = scratch_dir.join(format!("{expected_jpeg_sha256}.{seq}.tmp.jxl"));
    let tmp_reconstructed = scratch_dir.join(format!("{expected_jpeg_sha256}.{seq}.verify.jpg"));

    let encode_out = Command::new("cjxl")
        .args(["--lossless_jpeg=1", "-e", "7", "--quiet"])
        .arg(src_jpeg)
        .arg(&tmp_jxl)
        .output();

    match encode_out {
        Ok(o) if o.status.success() && tmp_jxl.is_file() => {}
        Ok(o) => {
            let _ = fs::remove_file(&tmp_jxl);
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            return JxlTranscodeOutcome::Skipped(format!(
                "cjxl lossless JPEG transcoding failed: {stderr}"
            ));
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_jxl);
            return JxlTranscodeOutcome::Skipped(format!("Cannot invoke cjxl: {e}"));
        }
    }

    let encoded_size = match fs::metadata(&tmp_jxl) {
        Ok(m) => m.len(),
        Err(e) => {
            let _ = fs::remove_file(&tmp_jxl);
            return JxlTranscodeOutcome::Skipped(format!("jxl stat failed: {e}"));
        }
    };

    if encoded_size >= original_size {
        let _ = fs::remove_file(&tmp_jxl);
        return JxlTranscodeOutcome::Skipped("jxl output not smaller than original JPEG".into());
    }

    // Mandatory bit-perfect round-trip verification via centralized decoder
    if let Err(e) = decode_jxl_verified(&tmp_jxl, &tmp_reconstructed, expected_jpeg_sha256) {
        let _ = fs::remove_file(&tmp_jxl);
        let _ = fs::remove_file(&tmp_reconstructed);
        return JxlTranscodeOutcome::Skipped(format!("Round-trip verification rejected: {e}"));
    }
    let _ = fs::remove_file(&tmp_reconstructed);

    let encoded_sha256 = match hash_file(&tmp_jxl) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&tmp_jxl);
            return JxlTranscodeOutcome::Skipped(format!("jxl hash failed: {e}"));
        }
    };

    if let Some(parent) = dest_jxl.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::rename(&tmp_jxl, dest_jxl) {
        if fs::copy(&tmp_jxl, dest_jxl).is_err() {
            let _ = fs::remove_file(&tmp_jxl);
            return JxlTranscodeOutcome::Skipped(format!("persist jxl failed: {e}"));
        }
        let _ = fs::remove_file(&tmp_jxl);
    }

    JxlTranscodeOutcome::Transcoded {
        jxl_path: dest_jxl.to_path_buf(),
        original_size,
        encoded_size,
        encoded_sha256,
    }
}

/// Reconstruct original JPEG from a `.jxl` object to ANY destination path (including
/// extensionless paths), verifying exact SHA-256 before atomic publication.
///
/// Uses `djxl` on PATH by default, or `decode_jxl_verified_with_binary` for testing.
pub fn decode_jxl_verified(
    jxl_path: &Path,
    dest_jpeg: &Path,
    expected_jpeg_sha256: &str,
) -> crate::Result {
    decode_jxl_verified_with_binary("djxl", jxl_path, dest_jpeg, expected_jpeg_sha256)
}

/// Internal testable entrypoint allowing a custom decoder binary path for regression tests.
pub fn decode_jxl_verified_with_binary(
    djxl_bin: &str,
    jxl_path: &Path,
    dest_jpeg: &Path,
    expected_jpeg_sha256: &str,
) -> crate::Result {
    let parent = dest_jpeg
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let seq = JXL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    // Always supply a `.jpg`-suffixed private temporary file to `djxl` so lossless JPEG
    // reconstruction is selected regardless of whether `dest_jpeg` has an extension.
    let tmp_jpg = parent.join(format!(
        ".scs-djxl-{}-{seq}.jpg",
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp_jpg);

    let output = Command::new(djxl_bin)
        .arg(jxl_path)
        .arg(&tmp_jpg)
        .output()
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_jpg);
            format!("Cannot start {djxl_bin} to reconstruct JPEG: {e}")
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_file(&tmp_jpg);
        return Err(format!(
            "{djxl_bin} failed ({}): {}",
            output.status,
            if stderr.is_empty() {
                "no stderr output"
            } else {
                &stderr
            }
        )
        .into());
    }

    if !tmp_jpg.is_file() {
        return Err(format!("{djxl_bin} exited successfully but produced no output file").into());
    }

    let actual = match hash_file(&tmp_jpg) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&tmp_jpg);
            return Err(format!("Failed hashing reconstructed JPEG: {e}").into());
        }
    };

    if actual != expected_jpeg_sha256 {
        let _ = fs::remove_file(&tmp_jpg);
        return Err(format!(
            "Reconstructed JPEG SHA-256 mismatch: expected {expected_jpeg_sha256}, got {actual}"
        )
        .into());
    }

    if let Ok(f) = fs::File::open(&tmp_jpg) {
        let _ = f.sync_all();
    }

    // Publish atomically to caller's arbitrary destination path (extensionless or otherwise)
    if let Err(rename_err) = fs::rename(&tmp_jpg, dest_jpeg) {
        if let Err(copy_err) = fs::copy(&tmp_jpg, dest_jpeg) {
            let _ = fs::remove_file(&tmp_jpg);
            return Err(format!(
                "Failed publishing reconstructed JPEG ({rename_err}; copy: {copy_err})"
            )
            .into());
        }
        let _ = fs::remove_file(&tmp_jpg);
    }

    Ok(())
}
