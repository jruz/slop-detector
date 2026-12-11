use std::{fs, process, time};

fn run(source: &str) -> color_eyre::Result<process::Output> {
    let timestamp = time::SystemTime::now().duration_since(time::UNIX_EPOCH)?;
    let root = std::env::temp_dir().join(format!(
        "slop-detector-gleam-nolint-{}-{}",
        process::id(),
        timestamp.as_nanos()
    ));
    fs::create_dir_all(&root)?;
    let path = root.join("app.gleam");
    fs::write(path, source)?;
    let output = process::Command::new(env!("CARGO_BIN_EXE_slop-detector"))
        .current_dir(&root)
        .arg("gleam")
        .output();
    fs::remove_dir_all(root)?;
    Ok(output?)
}

#[test]
fn allows_avoid_panic_only_on_public_main() {
    let source = "// nolint: avoid_panic\npub fn main() -> Nil { Nil }\n";
    let output = run(source).expect("CLI runs");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn rejects_other_directives_and_locations() {
    let source = "// nolint\npub fn one() { Nil }\n// nolint: avoid_panic\nfn main() { Nil }\n// nolint: other\npub fn main() { Nil }\n// nolint: avoid_panic, other\npub fn two() { Nil }\n// nolint: avoid_panic\n\npub fn three() { Nil }\npub fn four() {\n  // nolint: avoid_panic\n  Nil\n}\n";
    let output = run(source).expect("CLI runs");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("no-nolint"), "{stdout}");
    let lines: [usize; 6] = [1, 3, 5, 7, 9, 13];
    for line in lines {
        assert!(
            stdout.contains(&format!("line {line}: nolint directive")),
            "{stdout}"
        );
    }
    assert_eq!(stdout.matches("nolint directive").count(), 6, "{stdout}");
}

#[test]
fn ignores_strings_and_regular_comments() {
    let source = "// nolinting is not a directive\npub fn main() { \"// nolint\" }\n";
    let output = run(source).expect("CLI runs");
    assert!(output.status.success(), "{output:?}");
}
