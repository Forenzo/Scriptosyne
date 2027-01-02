use scriptosyne::{
    check, extract,
    manifest::{extract_v2_archive, try_read_manifest, EntryKind},
    run, Result,
};
use std::{env, path::Path, process::Command};

fn main() -> Result {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "Usage: scsr check IMAGE | list IMAGE | extract IMAGE NEW_DIRECTORY";
    match args.as_slice() {
        [cmd, file] if cmd == "check" => {
            let p = Path::new(file);
            check(p)?;
            if let Some(m) = try_read_manifest(p)? {
                println!(
                    "Integrity check passed (Scriptosyne v{}, disc_id={}, generation={}, entries={})",
                    m.format_version,
                    m.disc_id,
                    m.generation,
                    m.entries.len()
                );
            } else {
                println!("Integrity check passed");
            }
            Ok(())
        }
        [cmd, file] if cmd == "list" => {
            let p = Path::new(file);
            if let Some(m) = try_read_manifest(p)? {
                for entry in m.entries.values() {
                    let kind = match entry.kind {
                        EntryKind::Dir => "d",
                        EntryKind::File => "f",
                    };
                    println!("{kind}\t{}\t{}", entry.size, entry.path);
                }
                Ok(())
            } else {
                run(Command::new("dwarfsck").args(["-l", "-i"]).arg(file))
            }
        }
        [cmd, file, out] if cmd == "extract" => {
            let p = Path::new(file);
            let out_dir = Path::new(out);
            check(p)?;
            if try_read_manifest(p)?.is_some() {
                extract_v2_archive(p, out_dir)?;
                Ok(())
            } else {
                extract(p, out_dir)
            }
        }
        _ => Err(usage.into()),
    }
}
