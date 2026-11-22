use std::{fs, process, time};

fn run(fixture: &str) -> color_eyre::Result<(bool, String)> {
    let timestamp = time::SystemTime::now().duration_since(time::UNIX_EPOCH)?;
    let root = std::env::temp_dir().join(format!(
        "slop-detector-compose-{}-{}",
        process::id(),
        timestamp.as_nanos()
    ));
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/compose")
        .join(format!("{fixture}.yaml"));
    fs::create_dir_all(&root)?;
    let compose = root.join("compose.test.yaml");
    fs::copy(source, compose)?;
    let output = process::Command::new(env!("CARGO_BIN_EXE_slop-detector"))
        .current_dir(&root)
        .arg("compose")
        .output();
    fs::remove_dir_all(root)?;
    let output = output?;
    let stdout = String::from_utf8(output.stdout)?;
    Ok((output.status.success(), stdout))
}

#[test]
fn rejects_environment_passthrough() {
    let (success, stdout) = run("no-env-passthrough").expect("CLI runs");
    assert!(!success, "{stdout}");
    for expected in [
        "compose.test.yaml",
        "no-env-passthrough",
        "services.web.environment.PORT",
        "services.web.environment.PLAYWRIGHT_ARGS",
        "services.test.environment[0]",
        "services.test.environment[1]",
    ] {
        assert!(stdout.contains(expected), "Missing {expected}: {stdout}");
    }
    assert_eq!(stdout.matches(" is a passthrough").count(), 4, "{stdout}");
}

#[test]
fn rejects_interpolated_build_args() {
    let (success, stdout) = run("no-build-arg-interpolation").expect("CLI runs");
    assert!(!success, "{stdout}");
    for expected in [
        "no-build-arg-interpolation",
        "services.map.docker.build.args",
        "services.list.docker.build.args",
        "services.scalar.docker.build.args",
        "args: [NODE_VERSION]",
    ] {
        assert!(stdout.contains(expected), "Missing {expected}: {stdout}");
    }
    assert_eq!(stdout.matches(" uses interpolation").count(), 3, "{stdout}");
}

#[test]
fn rejects_unpinned_images() {
    let (success, stdout) = run("no-latest-tag").expect("CLI runs");
    assert!(!success, "{stdout}");
    assert!(stdout.contains("no-latest-tag"), "{stdout}");
    assert_eq!(stdout.matches(" is not pinned").count(), 2, "{stdout}");
}

#[test]
fn accepts_clean_compose() {
    for fixture in [
        "valid-no-env-passthrough",
        "valid-no-build-arg-interpolation",
        "valid-no-latest-tag",
    ] {
        let (success, stdout) = run(fixture).expect("CLI runs");
        assert!(success, "{fixture}: {stdout}");
        assert_eq!(stdout, "\u{2713} 1 files checked\n", "{fixture}");
    }
}
