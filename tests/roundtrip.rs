use std::{fs, os::unix::fs::symlink, process::Command};

#[test]
fn roundtrip_and_fail_closed() {
    let root = std::env::temp_dir().join(format!("scriptosyne-test-{}", std::process::id()));
    scriptosyne::private_dir(&root).unwrap();
    let invoke = |bin: &str, args: &[&str]| {
        Command::new(bin)
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap()
    };
    let compile = |dest: &str| {
        invoke(env!("CARGO_BIN_EXE_scsc"), &["src", dest])
            .status
            .success()
    };
    let reader = |args: &[&str]| invoke(env!("CARGO_BIN_EXE_scsr"), args);
    fs::create_dir_all(root.join("src/empty")).unwrap();
    let data = vec![42u8; 131073];
    fs::write(root.join("src/hello 世界"), &data).unwrap();
    fs::write(root.join("src/zero"), []).unwrap();
    assert!(!compile("src/recursive"));
    assert!(compile("one.scs"));
    assert!(!compile("one.scs"));
    assert!(reader(&["check", "one.scs"]).status.success());
    let listing = reader(&["list", "one.scs"]);
    assert!(
        listing.status.success() && String::from_utf8_lossy(&listing.stdout).contains("hello 世界")
    );
    assert!(reader(&["extract", "one.scs", "out"]).status.success());
    assert_eq!(fs::read(root.join("out/hello 世界")).unwrap(), data);
    assert!(root.join("out/empty").is_dir());
    assert!(!reader(&["extract", "one.scs", "out"]).status.success());
    let mut broken = fs::read(root.join("one.scs")).unwrap();
    broken[72] ^= 1;
    fs::write(root.join("broken"), broken).unwrap();
    assert!(!reader(&["check", "broken"]).status.success());
    assert!(!reader(&["extract", "broken", "bad"]).status.success());
    assert!(!root.join("bad").exists());
    symlink("zero", root.join("src/link")).unwrap();
    assert!(!compile("link.scs"));
    assert!(!root.join("link.scs").exists());
    fs::remove_dir_all(root).unwrap();
}
