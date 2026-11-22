use std::{fs, process, time};

const VALID: &str = include_str!("fixtures/markdown/valid.md.txt");
const VIOLATIONS: &str = include_str!("fixtures/markdown/violations.md.txt");

fn run(args: &[&str], source: &str) -> color_eyre::Result<(bool, String)> {
    let timestamp = time::SystemTime::now().duration_since(time::UNIX_EPOCH)?;
    let root = std::env::temp_dir().join(format!(
        "slop-detector-markdown-{}-{}",
        process::id(),
        timestamp.as_nanos()
    ));
    let docs = root.join("docs");
    fs::create_dir_all(&docs)?;
    let markdown = docs.join("guide.md");
    let text = docs.join("guide.txt");
    fs::write(markdown, source)?;
    fs::write(text, VIOLATIONS)?;
    let output = process::Command::new(env!("CARGO_BIN_EXE_slop-detector"))
        .current_dir(&root)
        .args(args)
        .output();
    fs::remove_dir_all(root)?;
    let output = output?;
    let stdout = String::from_utf8(output.stdout)?;
    Ok((output.status.success(), stdout))
}

#[test]
fn default_scan_reports_markdown_findings_with_locations() {
    let (success, stdout) = run(&[], VIOLATIONS).expect("CLI runs");
    assert!(!success, "{stdout}");
    for expected in [
        "docs/guide.md",
        "no-list-semicolon",
        "line 1: semicolon",
        "one-sentence-per-list-item",
        "line 2: 2 sentences",
        "just-recipe-first",
        "line 4: buried Just recipe",
        "max-list-item-words",
        "line 5: 26 prose words",
        "max-paragraph-length",
        "line 9: prose words 8/60, sentences 4/3",
        "line 12: prose words 61/60, sentences 1/3",
        "no-middle-dot",
        "line 18: middle dot",
        "line 21: middle dot",
        "line 23: middle dot",
    ] {
        assert!(stdout.contains(expected), "Missing {expected}: {stdout}");
    }
    assert_eq!(stdout.matches("    - line ").count(), 9, "{stdout}");
    assert!(!stdout.contains("guide.txt"), "{stdout}");
}

#[test]
fn markdown_command_accepts_clean_prose_and_ignores_code() {
    let (success, stdout) = run(&["markdown"], VALID).expect("CLI runs");
    assert!(success, "{stdout}");
    assert_eq!(stdout, "\u{2713} 1 files checked\n");
}
