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

#[derive(Debug, Clone, Default)]
pub struct DiscLayoutOptions {
    /// When true, include `START_HERE.html` and optional `READERS/{macOS,Linux,Windows}/`
    /// directory tree. When false (minimal profile), omit `READERS/` to maximize capacity.
    pub include_portable_readers: bool,
    pub readers_source_dir: Option<std::path::PathBuf>,
}

/// Prepare a standard optical disc image with the default minimal layout.
pub fn prepare_optical_disc_image(
    archive_path: &Path,
    manifest: &Manifest,
    out_iso: &Path,
) -> Result<PreparedDiscImage> {
    prepare_optical_disc_image_with_options(
        archive_path,
        manifest,
        out_iso,
        &DiscLayoutOptions::default(),
    )
}

/// Prepare a standard optical disc image containing:
/// - `START_HERE.html` (offline human-readable instructions; zero network/auto-exec)
/// - `README.txt` (plain-text recovery & reader instructions)
/// - `SCRIPTOSYNE/disc.scs` (the verified Scriptosyne v2 archive)
/// - `SCRIPTOSYNE/manifest.json` (human-readable manifest & disc_id)
/// - `SCRIPTOSYNE/FORMAT.txt` (format specification summary)
/// - Optional `READERS/{macOS,Linux,Windows}/` when `opts.include_portable_readers` is true
pub fn prepare_optical_disc_image_with_options(
    archive_path: &Path,
    manifest: &Manifest,
    out_iso: &Path,
    opts: &DiscLayoutOptions,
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
            scs_dir.join("FORMAT.txt"),
            format!(
                "Scriptosyne Archive Format v{}\n\
                 Outer container: DwarFS (zstd:level=11 + incompressible::null)\n\
                 Reversible photo transcoding: JPEG XL lossless (SHA-256 verified)\n\
                 Disc ID: {}\n\
                 Generation: {}\n",
                manifest.format_version, manifest.disc_id, manifest.generation
            ),
        )?;
        fs::write(
            stage.join("README.txt"),
            format!(
                "Scriptosyne Optical Storage Volume\n\
                 Volume Label: {}\n\
                 Disc ID:      {}\n\
                 Generation:   {}\n\
                 Format:       Scriptosyne v{}\n\n\
                 To inspect or extract this disc offline (no compiler required):\n\
                   scsr check SCRIPTOSYNE/disc.scs\n\
                   scsr list SCRIPTOSYNE/disc.scs\n\
                   scsr extract SCRIPTOSYNE/disc.scs restored\n",
                manifest.volume_label,
                manifest.disc_id,
                manifest.generation,
                manifest.format_version
            ),
        )?;
        fs::write(
            stage.join("START_HERE.html"),
            format!(
                "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
                 <title>Scriptosyne Optical Volume — {}</title>\
                 <style>body{{font-family:system-ui,-apple-system,sans-serif;max-width:720px;margin:2rem auto;padding:0 1rem;line-height:1.5}}code{{background:#f2f2f2;padding:2px 6px;border-radius:4px}}</style>\
                 </head><body><h1>Scriptosyne Optical Storage Volume</h1>\
                 <p><strong>Volume:</strong> {} &nbsp;|&nbsp; <strong>Disc ID:</strong> <code>{}</code> &nbsp;|&nbsp; <strong>Generation:</strong> {}</p>\
                 <h2>Offline Access (No Compiler Required)</h2>\
                 <ol><li>Verify integrity: <code>scsr check SCRIPTOSYNE/disc.scs</code></li>\
                 <li>List files: <code>scsr list SCRIPTOSYNE/disc.scs</code></li>\
                 <li>Extract bit-perfect copy: <code>scsr extract SCRIPTOSYNE/disc.scs restored</code></li></ol>\
                 <p>No automatic execution is assumed and no internet connection is required. On macOS, unsigned reader binaries may require right-click &rarr; Open in Finder due to Gatekeeper.</p>\
                 </body></html>\n",
                manifest.volume_label, manifest.volume_label, manifest.disc_id, manifest.generation
            ),
        )?;
        if opts.include_portable_readers {
            let readers_dst = stage.join("READERS");
            for plat in ["macOS", "Linux", "Windows"] {
                fs::create_dir_all(readers_dst.join(plat))?;
            }
            if let Some(ref src) = opts.readers_source_dir {
                if src.is_dir() {
                    copy_dir_recursive(src, &readers_dst)?;
                }
            }
        }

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

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
