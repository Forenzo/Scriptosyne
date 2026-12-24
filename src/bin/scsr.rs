use scriptosyne::{check, extract, run, Result};
use std::{env, path::Path, process::Command};

fn main() -> Result {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "Usage: scsr check IMAGE | list IMAGE | extract IMAGE NEW_DIRECTORY";
    match args.as_slice() {
        [cmd, file] if cmd == "check" => {
            check(Path::new(file))?;
            println!("Integrity check passed");
            Ok(())
        }
        [cmd, file] if cmd == "list" => run(Command::new("dwarfsck").args(["-l", "-i"]).arg(file)),
        [cmd, file, out] if cmd == "extract" => {
            check(Path::new(file))?;
            extract(Path::new(file), Path::new(out))
        }
        _ => Err(usage.into()),
    }
}
