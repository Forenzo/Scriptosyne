pub mod archive_reader;
pub mod capacity;
pub mod classify;
pub mod discovery;
pub mod engine_rpc;
pub mod fuse_worker;
pub mod json;
pub mod jxl;
pub mod manifest;
pub mod metadata;
pub mod optical;
pub mod optimizer;
pub mod overlay;
pub mod sha256;

use std::{fs, io, os::unix::fs::DirBuilderExt, path::Path, process::Command};

pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn run(cmd: &mut Command) -> Result {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd
        .status()
        .map_err(|e| format!("Cannot start {name}: {e}"))?;
    if !status.success() {
        return Err(format!("{name} exited with {status}").into());
    }
    Ok(())
}

pub fn check(image: &Path) -> Result {
    if !image.is_file() {
        return Err("Expected a regular image file".into());
    }
    run(Command::new("dwarfsck")
        .args(["--check-integrity", "-q", "-n2", "-s64m", "-i"])
        .arg(image))
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub fn extract(image: &Path, dir: &Path) -> Result {
    private_dir(dir)?;
    run(Command::new("dwarfsextract")
        .args([
            "--skip-devices",
            "--skip-specials",
            "-n2",
            "-s64m",
            "--log-level",
            "error",
            "-i",
        ])
        .arg(image)
        .arg("-o")
        .arg(dir))
}
