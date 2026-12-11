//! Python code nested past the ceiling is a parse error, with a line and a column, in every
//! command that reads Python, and it behaves like any other file that does not parse.

use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

/// `MAX_PYTHON_NESTING` of the extractor.
const MAX_NESTING: usize = 1_000;

fn ftl_in(temp: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ftl"));
    command.current_dir(temp.path());
    command
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// The forms of the measurements of 0.13.1, `depth` levels of brackets deep with the call of
/// `i18n` at the bottom: nested f-strings, nested format specs and parentheses.
fn deep_lines(depth: usize) -> [(&'static str, String); 3] {
    [
        (
            "nested f-strings",
            format!(
                "x = {}i18n.get('deep'){}\n",
                "f\"{".repeat(depth - 1),
                "}\"".repeat(depth - 1)
            ),
        ),
        (
            "nested format specs",
            format!(
                "x = f\"{}{{i18n.get('deep'){}\"\n",
                "{x:".repeat(depth - 2),
                "}".repeat(depth - 1)
            ),
        ),
        (
            "parentheses",
            format!(
                "x = {}i18n.get('deep'){}\n",
                "(".repeat(depth - 1),
                ")".repeat(depth - 1)
            ),
        ),
    ]
}

/// `deep.py:2:column`, where the bracket that goes past the ceiling is.
fn location(line: &str) -> String {
    let offset = line
        .match_indices(['(', '{'])
        .nth(MAX_NESTING)
        .expect("deeper than the ceiling")
        .0;
    format!("deep.py:2:{}", offset + 1)
}

/// A project with one good file and `deep.py`, whose second line is `line`.
fn project(line: &str) -> TempDir {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/good.py"), "i18n.get(\"hello\")\n");
    write(
        &temp.path().join("code/deep.py"),
        &format!("i18n.get(\"top\")\n{line}"),
    );
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\ntop = Top\ndeep = Deep\n",
    );
    temp
}

fn extract(temp: &TempDir, allow_parse_errors: bool) -> Output {
    let mut command = ftl_in(temp);
    command
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .arg("--no-cache");
    if allow_parse_errors {
        command.arg("--allow-parse-errors");
    }
    command.output().unwrap()
}

fn check(temp: &TempDir) -> Output {
    ftl_in(temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("stale")
        .output()
        .unwrap()
}

fn rename(temp: &TempDir) -> Output {
    ftl_in(temp)
        .args(["rename", "hello", "greeting"])
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A file with an ordinary syntax error, to compare with.
const BROKEN: &str = "i18n.get(\"deep\"\n";

#[test]
fn extract_reports_deep_code_like_any_parse_error() {
    for depth in [MAX_NESTING + 1, 80_000] {
        for (name, line) in deep_lines(depth) {
            let temp = project(&line);
            let output = extract(&temp, false);
            let text = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{name}: {text}");
            assert!(text.contains("Extraction aborted"), "{name}: {text}");
            assert!(text.contains("[parse-error]"), "{name}: {text}");
            assert!(text.contains("nested deeper than 1000 levels"), "{name}");
            assert!(text.contains(&location(&line)), "{name}: {text}");
            assert!(text.contains("--allow-parse-errors"), "{name}: {text}");

            // With the flag the file is skipped and the rest is extracted.
            let output = extract(&temp, true);
            let text = stderr(&output);
            assert!(output.status.success(), "{name}: {text}");
            assert!(text.contains("Skipping Python file"), "{name}: {text}");
            assert!(text.contains(&location(&line)), "{name}: {text}");
            let ftl = std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap();
            assert!(ftl.contains("hello = Hello"), "{name}: {ftl}");
        }
    }

    // The same as a file with an ordinary syntax error.
    let temp = project(BROKEN);
    let output = extract(&temp, false);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("[parse-error]"));
    assert!(extract(&temp, true).status.success());
}

#[test]
fn extract_reads_code_up_to_the_ceiling() {
    for (name, line) in deep_lines(MAX_NESTING) {
        let temp = project(&line);
        let output = extract(&temp, false);
        let text = stderr(&output);
        assert!(output.status.success(), "{name}: {text}");
        let ftl = std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap();
        // The key at the bottom is found, so its message is kept, not commented out.
        assert!(ftl.contains("\ndeep = Deep"), "{name}: {ftl}");
    }
}

#[test]
fn check_reports_deep_code_like_any_parse_error() {
    for (name, line) in deep_lines(MAX_NESTING + 1) {
        let temp = project(&line);
        let output = check(&temp);
        let text = stdout(&output);
        assert_eq!(output.status.code(), Some(1), "{name}: {text}");
        assert!(text.contains("error[extraction]"), "{name}: {text}");
        assert!(text.contains("Failed to parse"), "{name}: {text}");
        assert!(text.contains("nested deeper than 1000 levels"), "{name}");
        assert!(text.contains(&location(&line)), "{name}: {text}");
    }

    let temp = project(BROKEN);
    let output = check(&temp);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("error[extraction]"));
}

#[test]
fn rename_reports_deep_code_like_any_parse_error() {
    for (name, line) in deep_lines(MAX_NESTING + 1) {
        let temp = project(&line);
        write(
            &temp.path().join("pyproject.toml"),
            "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n",
        );
        let output = rename(&temp);
        let text = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{name}: {text}");
        assert!(text.contains("Rename aborted"), "{name}: {text}");
        assert!(text.contains("[parse-error]"), "{name}: {text}");
        assert!(text.contains("nested deeper than 1000 levels"), "{name}");
        assert!(text.contains(&location(&line)), "{name}: {text}");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("code/good.py")).unwrap(),
            "i18n.get(\"hello\")\n",
            "{name}: nothing is written"
        );
    }

    let temp = project(BROKEN);
    write(
        &temp.path().join("pyproject.toml"),
        "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n",
    );
    let output = rename(&temp);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("[parse-error]"));
}
