use scriptosyne::{check, extract, private_dir, run, Result};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            eprintln!("Cleanup failed for {:?}: {err}", self.0)
        }
    }
}

// Match names in both directions, including empty directories.
fn scan(src: &Path, copy: Option<&Path>) -> Result<u64> {
    let mut bytes = 0u64;
    let mut count = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        count += 1;
        let kind = entry.file_type()?;
        let path = entry.path();
        let other = copy.map(|p| p.join(entry.file_name()));
        if let Some(ref p) = other {
            if fs::symlink_metadata(p)?.file_type() != kind {
                return Err(format!("Type mismatch: {path:?}").into());
            }
        }
        let size = if kind.is_dir() {
            scan(&path, other.as_deref())?
        } else if kind.is_file() {
            let len = entry.metadata()?.len();
            if let Some(p) = other {
                if len != fs::metadata(&p)?.len() || !equal(&path, &p, len)? {
                    return Err(format!("Content mismatch: {path:?}").into());
                }
            }
            len
        } else {
            return Err(format!("Unsupported link or special file: {path:?}").into());
        };
        bytes = bytes.checked_add(size).ok_or("Input size overflow")?;
    }
    if let Some(dir) = copy {
        if fs::read_dir(dir)?.count() != count {
            return Err("Unexpected extracted entries".into());
        }
    }
    Ok(bytes)
}

fn equal(a: &Path, b: &Path, mut left: u64) -> Result<bool> {
    let mut a = fs::File::open(a)?;
    let mut b = fs::File::open(b)?;
    let mut x = [0; 65536];
    let mut y = [0; 65536];
    while left > 0 {
        let n = left.min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

fn main() -> Result {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [src, out] = args.as_slice() else {
        return Err("Usage: scsc DIRECTORY NEW_IMAGE".into());
    };
    let src = fs::canonicalize(src)?;
    let out = Path::new(out);
    let parent = fs::canonicalize(
        out.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    if parent.starts_with(&src) || out.try_exists()? {
        return Err("Choose a new image outside the input directory".into());
    }
    let bytes = scan(&src, None)?;
    let temp = parent.join(format!(".scsc-{}", std::process::id()));
    private_dir(&temp)?;
    let work = Scratch(temp);
    let image = work.0.join("disc.scs");
    let copy = work.0.join("restore");
    run(Command::new("mkdwarfs")
        .args([
            "-l4",
            "-S24",
            "-B4",
            "-N4",
            "--order",
            "path",
            "-C",
            "zstd:level=11",
            "--log-level",
            "error",
            "-i",
        ])
        .arg(&src)
        .arg("-o")
        .arg(&image))?;
    check(&image)?;
    extract(&image, &copy)?;
    if scan(&src, Some(&copy))? != bytes {
        return Err("Source size changed".into());
    }
    let file = fs::File::open(&image)?;
    let size = file.metadata()?.len();
    file.sync_all()?;
    // Publish without replacing a preexisting destination, even in a race.
    fs::hard_link(&image, out)?;
    println!(
        "Verified {bytes} bytes in {size} image bytes ({:.3}:1)",
        bytes as f64 / size as f64
    );
    Ok(())
}
