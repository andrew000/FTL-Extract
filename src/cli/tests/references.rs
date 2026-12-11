//! `ftl extract` keeps what the messages in use reference, the way `ftl check` counts it.

use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn ftl(dir: &Path, args: &[&str]) -> Output {
    // Run inside the temporary directory, so no `pyproject.toml` of this repository is found.
    Command::new(env!("CARGO_BIN_EXE_ftl"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A message only an attribute of a called message references stays in the locale, and
/// `check` passes before and after `extract`.
#[test]
fn extract_keeps_a_message_referenced_from_an_attribute_and_check_agrees() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("app/a.py"), "i18n.get(\"btn\")\n");
    let ftl_path = temp.path().join("loc/en/_default.ftl");
    let content = "btn = Button\n    .title = { tooltip }\ntooltip = Tip\n";
    write(&ftl_path, content);
    let check = [
        "check",
        "loc",
        "-l",
        "en",
        "--code-path",
        "app",
        "--check",
        "stale",
        "--check",
        "references",
        "--no-cache",
    ];

    assert_success(&ftl(temp.path(), &check));
    assert_success(&ftl(
        temp.path(),
        &["extract", "app", "loc", "-l", "en", "--no-cache"],
    ));
    assert_eq!(std::fs::read_to_string(&ftl_path).unwrap(), content);
    assert_success(&ftl(temp.path(), &check));
}
