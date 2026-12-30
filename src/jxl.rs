//! Reversible JPEG XL transcoding with strict bit-perfect SHA-256 verification.
//!
//! Uses `cjxl --lossless_jpeg=1` and `djxl` when available on PATH.
//! Every transcoded blob is immediately decoded back to JPEG and its SHA-256
//! is compared against the original JPEG's SHA-256. If tools are missing,
//! decoding fails, the SHA-256 differs, or the JXL output is not smaller,
//! Scriptosyne falls back safely to direct bit-identical storage.

use crate::sha256::hash_file;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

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

    let tmp_jxl = scratch_dir.join(format!("{expected_jpeg_sha256}.tmp.jxl"));
    let tmp_reconstructed = scratch_dir.join(format!("{expected_jpeg_sha256}.verify.jpg"));

    let encode_ok = Command::new("cjxl")
        .args(["--lossless_jpeg=1", "-e", "7", "--quiet"])
        .arg(src_jpeg)
        .arg(&tmp_jxl)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !encode_ok || !tmp_jxl.is_file() {
        let _ = fs::remove_file(&tmp_jxl);
        return JxlTranscodeOutcome::Skipped("cjxl lossless JPEG transcoding failed".into());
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

    // Mandatory bit-perfect round-trip verification via djxl + SHA-256
    let decode_ok = Command::new("djxl")
        .arg(&tmp_jxl)
        .arg(&tmp_reconstructed)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !decode_ok || !tmp_reconstructed.is_file() {
        let _ = fs::remove_file(&tmp_jxl);
        let _ = fs::remove_file(&tmp_reconstructed);
        return JxlTranscodeOutcome::Skipped("djxl verification decode failed".into());
    }

    let verified_hash = hash_file(&tmp_reconstructed).ok();
    let _ = fs::remove_file(&tmp_reconstructed);

    if verified_hash.as_deref() != Some(expected_jpeg_sha256) {
        let _ = fs::remove_file(&tmp_jxl);
        return JxlTranscodeOutcome::Skipped(
            "SHA-256 mismatch on djxl reconstruction; rejected to preserve bit-perfection".into(),
        );
    }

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
        // Cross-device fallback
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

/// Reconstruct original JPEG from a `.jxl` object and verify exact SHA-256.
pub fn decode_jxl_verified(
    jxl_path: &Path,
    dest_jpeg: &Path,
    expected_jpeg_sha256: &str,
) -> crate::Result {
    if let Some(parent) = dest_jpeg.parent() {
        fs::create_dir_all(parent)?;
    }
    let status = Command::new("djxl")
        .arg(jxl_path)
        .arg(dest_jpeg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Cannot start djxl to reconstruct JPEG: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(dest_jpeg);
        return Err(format!("djxl failed with {status}").into());
    }
    let actual = hash_file(dest_jpeg)?;
    if actual != expected_jpeg_sha256 {
        let _ = fs::remove_file(dest_jpeg);
        return Err(format!(
            "Reconstructed JPEG SHA-256 mismatch: expected {expected_jpeg_sha256}, got {actual}"
        )
        .into());
    }
    Ok(())
}
