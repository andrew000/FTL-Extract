//! The conflicts of a key used in several forms, and the call kept for it, do not depend on how
//! the files are split between the threads that scan them.

use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

/// Runs `ftl` in `dir` on `threads` threads.
fn ftl(dir: &Path, threads: usize, args: &[&str]) -> Output {
    // Run inside the temporary directory, so no `pyproject.toml` of this repository is found.
    Command::new(env!("CARGO_BIN_EXE_ftl"))
        .current_dir(dir)
        .env("RAYON_NUM_THREADS", threads.to_string())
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

/// Twelve files, each calling `k` with `_path="p0.ftl"` or `"p1.ftl"` and `m` with one of three
/// keyword arguments; the first file's calls are the ones kept.
fn project() -> TempDir {
    let temp = TempDir::new().unwrap();
    for index in 0..12 {
        write(
            &temp.path().join(format!("app/f{index:02}.py")),
            &format!(
                "i18n.get(\"k\", _path=\"p{}.ftl\")\ni18n.get(\"m\", a{}=1)\n",
                index % 2,
                index % 3
            ),
        );
    }
    write(&temp.path().join("loc/en/p0.ftl"), "k = K\nm = M { $a0 }\n");
    write(&temp.path().join("loc/en/_default.ftl"), "m = M { $a0 }\n");
    temp
}

/// The lines of `text` that name a conflict.
fn conflict_lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.contains("different"))
        .map(|line| line.trim().replace('\\', "/"))
        .collect()
}

#[test]
fn extract_reports_each_conflicting_form_once_on_any_number_of_threads() {
    let temp = project();
    let args = [
        "extract",
        "app",
        "loc",
        "-l",
        "en",
        "--no-cache",
        "--dry-run",
    ];

    let expected = [
        "- [key-path-conflict] Fluent key k has different paths: p0.ftl and p1.ftl (app/f00.py:1:1, app/f01.py:1:1)",
        "- [key-message-conflict] Fluent key m is used with different keyword arguments: a0 and a1 (app/f00.py:2:1, app/f01.py:2:1)",
        "- [key-message-conflict] Fluent key m is used with different keyword arguments: a0 and a2 (app/f00.py:2:1, app/f02.py:2:1)",
    ];
    for threads in 1..=6 {
        let output = ftl(temp.path(), threads, &args);
        assert!(!output.status.success(), "{threads} thread(s)");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(conflict_lines(&stderr), expected, "{threads} thread(s)");
    }
}

/// `check` reads the kept call after the extraction failed: the first call of `k` puts it in
/// `p0.ftl`, which has it, and the first call of `m` passes `a0`, which the message uses. Before,
/// the kept call followed the split, and `missing` or `kwargs` failed in some runs.
#[test]
fn check_reads_the_same_kept_call_on_any_number_of_threads() {
    let temp = project();
    let args = [
        "check",
        "loc",
        "-l",
        "en",
        "--code-path",
        "app",
        "--check",
        "kwargs",
        "--check",
        "missing",
        "--no-cache",
    ];

    let first = ftl(temp.path(), 1, &args);
    let stdout = String::from_utf8_lossy(&first.stdout).into_owned();
    assert_eq!(conflict_lines(&stdout).len(), 3, "{stdout}");
    assert!(stdout.contains("kwargs: passed"), "{stdout}");
    assert!(stdout.contains("missing: passed"), "{stdout}");
    for threads in 2..=6 {
        let output = ftl(temp.path(), threads, &args);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            stdout,
            "{threads} thread(s)"
        );
        assert_eq!(output.status.code(), first.status.code());
    }
}
