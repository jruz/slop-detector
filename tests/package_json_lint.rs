use std::{fs, process, time};

fn run(manifest: &str) -> color_eyre::Result<(bool, String)> {
    let timestamp = time::SystemTime::now().duration_since(time::UNIX_EPOCH)?;
    let root = std::env::temp_dir().join(format!(
        "slop-detector-package-json-{}-{}",
        process::id(),
        timestamp.as_nanos()
    ));
    fs::create_dir_all(&root)?;
    let path = root.join("package.json");
    fs::write(path, manifest)?;
    let output = process::Command::new(env!("CARGO_BIN_EXE_slop-detector"))
        .current_dir(&root)
        .arg("js")
        .output();
    fs::remove_dir_all(root)?;
    let output = output?;
    Ok((output.status.success(), String::from_utf8(output.stdout)?))
}

#[test]
fn check_only_scripts_detects_violation() {
    let manifest = include_str!("fixtures/js/check-only-scripts.json");
    let (success, stdout) = run(manifest).expect("CLI runs");
    assert!(!success, "{stdout}");
    for expected in [
        "package.json",
        "check-only-scripts",
        "scripts.build: script name must end in -check",
        "scripts.lint-check-extra: script name must end in -check",
    ] {
        assert!(stdout.contains(expected), "Missing {expected}: {stdout}");
    }
    assert_eq!(stdout.matches(" must end in -check").count(), 2, "{stdout}");
}

#[test]
fn check_only_scripts_allows_valid() {
    for manifest in [
        include_str!("fixtures/js/valid-check-only-scripts.json"),
        "{}",
        r#"{"scripts": {}}"#,
    ] {
        let (success, stdout) = run(manifest).expect("CLI runs");
        assert!(success, "{stdout}");
        assert_eq!(stdout, "\u{2713} 1 files checked\n");
    }
}
