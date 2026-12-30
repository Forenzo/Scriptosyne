//! Standard optical disc image preparation (UDF/ISO 9660 hybrid on macOS & Linux,
//! with a deterministic padded raw-sector fallback when external ISO builders are absent).

use crate::{
    manifest::{Manifest, DVD_ECC_BLOCK_BYTES},
    private_dir, run,
    sha256::hash_file,
    Result,
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

#[derive(Debug, Clone)]
pub struct PreparedDiscImage {
    pub image_path: std::path::PathBuf,
    pub format_used: String,
    pub image_size_bytes: u64,
    pub image_sha256: String,
}

/// Prepare a standard optical disc image containing:
/// - `SCRIPTOSYNE/disc.scs` (the verified Scriptosyne v2 archive)
/// - `SCRIPTOSYNE/manifest.json` (human-readable manifest & disc_id)
/// - `README.txt` (plain-text recovery & reader instructions)
///
/// Uses `hdiutil makehybrid -udf -iso -joliet` on macOS, `xorriso`/`genisoimage`/`mkisofs`
/// on Linux, and falls back to an ECC-block-aligned Scriptosyne optical container image when
/// ISO mastering tools are unavailable (e.g., minimal CI/devbox environments).
pub fn prepare_optical_disc_image(
    archive_path: &Path,
    manifest: &Manifest,
    out_iso: &Path,
) -> Result<PreparedDiscImage> {
    if let Some(parent) = out_iso.parent() {
        fs::create_dir_all(parent)?;
    }
    let stage = out_iso.with_file_name(format!(".iso-stage-{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    private_dir(&stage)?;

    let res = (|| -> Result<PreparedDiscImage> {
        let scs_dir = stage.join("SCRIPTOSYNE");
        fs::create_dir_all(&scs_dir)?;
        fs::copy(archive_path, scs_dir.join("disc.scs"))?;
        fs::write(
            scs_dir.join("manifest.json"),
            manifest.to_json().to_pretty_string(),
        )?;
        fs::write(
            stage.join("README.txt"),
            format!(
                "Scriptosyne Optical Storage Volume\n\
                 Volume Label: {}\n\
                 Disc ID:      {}\n\
                 Generation:   {}\n\
                 Format:       Scriptosyne v{}\n\n\
                 To inspect or extract this disc:\n\
                 scsr check SCRIPTOSYNE/disc.scs\n\
                 scsr list SCRIPTOSYNE/disc.scs\n\
                 scsr extract SCRIPTOSYNE/disc.scs restored\n",
                manifest.volume_label,
                manifest.disc_id,
                manifest.generation,
                manifest.format_version
            ),
        )?;

        let vol_id = sanitize_vol_label(&manifest.volume_label);
        let format_used = if cfg!(target_os = "macos") && tool_exists("hdiutil") {
            let tmp_iso = out_iso.with_extension("tmp.iso");
            let _ = fs::remove_file(&tmp_iso);
            run(Command::new("hdiutil")
                .args([
                    "makehybrid",
                    "-udf",
                    "-iso",
                    "-joliet",
                    "-default-volume-name",
                    &vol_id,
                    "-o",
                ])
                .arg(&tmp_iso)
                .arg(&stage))?;
            fs::rename(&tmp_iso, out_iso)?;
            "udf-iso-hybrid (hdiutil)".to_string()
        } else if tool_exists("xorriso") {
            run(Command::new("xorriso")
                .args([
                    "-as",
                    "mkisofs",
                    "-udf",
                    "-R",
                    "-J",
                    "-V",
                    &vol_id,
                    "-o",
                ])
                .arg(out_iso)
                .arg(&stage))?;
            "udf-iso-hybrid (xorriso)".to_string()
        } else if tool_exists("genisoimage") {
            run(Command::new("genisoimage")
                .args(["-udf", "-R", "-J", "-V", &vol_id, "-o"])
                .arg(out_iso)
                .arg(&stage))?;
            "udf-iso-hybrid (genisoimage)".to_string()
        } else if tool_exists("mkisofs") {
            run(Command::new("mkisofs")
                .args(["-udf", "-R", "-J", "-V", &vol_id, "-o"])
                .arg(out_iso)
                .arg(&stage))?;
            "udf-iso-hybrid (mkisofs)".to_string()
        } else {
            // Deterministic ECC-aligned Scriptosyne raw optical container fallback
            // Format: 4096-byte header (magic + disc_id + archive_len + archive_sha256)
            // followed by raw disc.scs bytes padded to a 32 KiB DVD-RW ECC block boundary.
            write_raw_optical_container(archive_path, manifest, out_iso)?;
            "scriptosyne-ecc-raw (no mkisofs/hdiutil on PATH)".to_string()
        };

        let image_size_bytes = fs::metadata(out_iso)?.len();
        let image_sha256 = hash_file(out_iso)?;
        Ok(PreparedDiscImage {
            image_path: out_iso.to_path_buf(),
            format_used,
            image_size_bytes,
            image_sha256,
        })
    })();

    let _ = fs::remove_dir_all(&stage);
    res
}

fn write_raw_optical_container(
    archive_path: &Path,
    manifest: &Manifest,
    out_img: &Path,
) -> Result<()> {
    let archive_bytes = fs::read(archive_path)?;
    let archive_sha = hash_file(archive_path)?;
    let header_str = format!(
        "SCSOPT01\ndisc_id={}\ngeneration={}\narchive_len={}\narchive_sha256={}\n",
        manifest.disc_id,
        manifest.generation,
        archive_bytes.len(),
        archive_sha
    );
    let mut header = vec![0u8; 4096];
    let hb = header_str.as_bytes();
    header[..hb.len().min(4096)].copy_from_slice(&hb[..hb.len().min(4096)]);

    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(out_img)?;
    f.write_all(&header)?;
    f.write_all(&archive_bytes)?;
    let total = 4096u64 + archive_bytes.len() as u64;
    let rem = total % DVD_ECC_BLOCK_BYTES;
    if rem != 0 {
        let pad = (DVD_ECC_BLOCK_BYTES - rem) as usize;
        f.write_all(&vec![0u8; pad])?;
    }
    f.sync_all()?;
    Ok(())
}

fn sanitize_vol_label(label: &str) -> String {
    let s: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(30)
        .collect();
    if s.is_empty() {
        "SCRIPTOSYNE".to_string()
    } else {
        s
    }
}

fn tool_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
