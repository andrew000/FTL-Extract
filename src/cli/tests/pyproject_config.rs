use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn ftl() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ftl"))
}

/// `ftl` run inside `temp`, so neither the `pyproject.toml` of this repository nor the cache
/// next to it is picked up.
fn ftl_in(temp: &TempDir) -> Command {
    let mut command = ftl();
    command.current_dir(temp.path());
    command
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
        "command failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

fn pyproject(temp: &TempDir) -> PathBuf {
    temp.path().join("pyproject.toml")
}

#[test]
fn config_sample_prints_all_command_sections() {
    let output = ftl().arg("config").arg("sample").output().unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[tool.ftl-extract.extract]"));
    assert!(stdout.contains("leak-memory = false"));
    assert!(stdout.contains("[tool.ftl-extract.stub]"));
    assert!(stdout.contains("[tool.ftl-extract.check]"));
    assert!(stdout.contains("[tool.ftl-extract.rename]"));
}

#[test]
fn config_sample_can_print_one_command_section() {
    let output = ftl()
        .arg("config")
        .arg("sample")
        .arg("--command")
        .arg("stub")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("[tool.ftl-extract.extract]"));
    assert!(stdout.contains("[tool.ftl-extract.stub]"));
    assert!(!stdout.contains("[tool.ftl-extract.check]"));
}

#[test]
fn config_sample_help_does_not_show_config_option() {
    let output = ftl()
        .arg("config")
        .arg("sample")
        .arg("--help")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--command <COMMAND>"));
    assert!(!stdout.contains("--config <CONFIG>"));
}

#[test]
fn extract_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", name=user.name)"#,
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.extract]
code-path = "code"
locales-path = "locales"
languages = ["en", "uk"]
line-endings = "lf"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("extract")
        .output()
        .unwrap();

    assert_success(&output);
    for locale in ["en", "uk"] {
        let content = std::fs::read_to_string(
            temp.path()
                .join("locales")
                .join(locale)
                .join("_default.ftl"),
        )
        .unwrap();
        assert!(content.contains("hello = hello"));
        assert!(content.contains("{ $name }"));
    }
}

/// A project whose `pyproject.toml` holds `extra` in its extract section; returns `ftl extract`
/// run from a subdirectory with `args`, and whether the default cache appeared next to
/// `pyproject.toml`.
fn extract_cache_run(extra: &str, args: &[&str]) -> (Output, bool) {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &pyproject(&temp),
        &format!(
            "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\nlanguages = [\"en\"]\n{extra}\n"
        ),
    );
    let subdir = temp.path().join("code");
    let output = ftl()
        .current_dir(&subdir)
        .arg("extract")
        .args(args)
        .output()
        .unwrap();
    let cache_dir = temp.path().join(".ftl-extract-cache");
    if cache_dir.exists() {
        assert_eq!(
            std::fs::read_to_string(cache_dir.join(".gitignore")).unwrap(),
            "# Created by ftl-extract.\n*\n"
        );
    }
    assert!(!subdir.join(".ftl-extract-cache").exists());
    (output, cache_dir.exists())
}

#[test]
fn extract_caches_next_to_pyproject_by_default() {
    let (output, cached) = extract_cache_run("", &[]);
    assert_success(&output);
    assert!(cached);
}

#[test]
fn extract_cache_is_turned_off_only_by_the_no_cache_flag() {
    let (output, cached) = extract_cache_run("", &["--no-cache"]);
    assert_success(&output);
    assert!(!cached);

    // The removed `cache` key is ignored like any unknown key.
    let (output, cached) = extract_cache_run("cache = false", &[]);
    assert_success(&output);
    assert!(cached);
}

#[test]
fn extract_rejects_the_removed_cache_flag() {
    let (output, cached) = extract_cache_run("", &["--cache"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("unexpected argument '--cache'"), "{stderr}");
    assert!(!cached);
}

#[test]
fn extract_no_cache_conflicts_with_cache_flags() {
    for flag in ["--clear-cache", "--cache-path=cache"] {
        let (output, cached) = extract_cache_run("", &["--no-cache", flag]);
        assert_eq!(output.status.code(), Some(2), "{flag}");
        assert!(!cached);
    }
}

#[test]
fn extract_cli_arguments_override_pyproject_config() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.extract]
code-path = "code"
locales-path = "locales"
languages = ["en"]
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("extract")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_success(&output);
    assert!(temp.path().join("locales/uk/_default.ftl").exists());
    assert!(!temp.path().join("locales/en/_default.ftl").exists());
}

#[test]
fn stub_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello-user = Hello { $name }\n",
    );
    std::fs::create_dir_all(temp.path().join("code")).unwrap();
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.stub]
locales-path = "locales/en"
stub-path = "code/stub.pyi"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("stub")
        .output()
        .unwrap();

    assert_success(&output);
    let stub = std::fs::read_to_string(temp.path().join("code/stub.pyi")).unwrap();
    assert!(stub.contains("class __Hello"));
    assert!(stub.contains("def user"));
    assert!(stub.contains("name: Any"));
}

#[test]
fn check_untranslated_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = hello\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
languages = ["uk"]
checks = ["untranslated"]
suggest-from = ["en"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""locale": "uk""#));
    assert!(report.contains(r#""key": "hello""#));
    assert!(report.contains(r#""locale": "en""#));
}

#[test]
fn check_loads_a_suggestion_locale_after_another_check_loaded_the_checked_ones() {
    // `syntax` runs first and loads only `uk`; `untranslated` then needs `en` for its
    // suggestions, which has to be loaded into the same cache on the way.
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = hello\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
languages = ["uk"]
checks = ["syntax", "untranslated"]
suggest-from = ["en"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""key": "hello""#), "{report}");
    assert!(report.contains(r#""locale": "en""#), "{report}");
    assert!(report.contains("Hello"), "{report}");
}

#[test]
fn check_untranslated_defaults_to_all_locales_from_cli() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = hello\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("untranslated")
        .arg("--suggest-from")
        .arg("en")
        .arg("--fail-on")
        .arg("warn")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("key `hello` is untranslated in locale `uk`"));
    assert!(stdout.contains("suggestion[en]: hello = Hello"));
}

#[test]
fn check_syntax_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "valid = Valid\nbroken = {\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
languages = ["en"]
checks = ["syntax"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "syntax""#));
    assert!(report.contains(r#""locale": "en""#));
    assert!(report.contains("_default.ftl"));
}

#[test]
fn check_references_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "welcome = { missing-message }\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
languages = ["en"]
checks = ["references"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "references""#));
    assert!(report.contains(r#""locale": "en""#));
    assert!(report.contains("missing-message"));
}

#[test]
fn check_missing_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"def handler():
    i18n.get("hello")
"#,
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "other = Other\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
checks = ["missing"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "missing""#));
    assert!(report.contains(r#""locale": "uk""#));
    assert!(report.contains(r#""key": "hello""#));
    assert!(report.contains(r#""code_location""#));
    assert!(report.contains("app.py"));
}

#[test]
fn check_missing_requires_code_path() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("missing")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Missing code path"));
}

#[test]
fn check_stale_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello\nold = Old\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
checks = ["stale"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "stale""#));
    assert!(report.contains(r#""locale": "uk""#));
    assert!(report.contains(r#""key": "old""#));
    assert!(report.contains("_default.ftl"));
}

#[test]
fn check_stale_requires_code_path() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("stale")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Missing code path"));
}

#[test]
fn check_kwargs_reads_command_config_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", name=user.name)"#,
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello { $username }\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
checks = ["kwargs"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "kwargs""#));
    assert!(report.contains(r#""key": "hello""#));
    assert!(report.contains(r#""username""#));
    assert!(report.contains(r#""name""#));
    assert!(report.contains(r#""code_location""#));
}

#[test]
fn check_kwargs_requires_code_path() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello { $name }\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("kwargs")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Missing code path"));
}

#[test]
fn check_defaults_to_all_checks_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", name=user.name)"#,
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello { $name }\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("FTL check passed"));
    assert!(stdout.contains("kwargs: passed"));
    assert!(stdout.contains("missing: passed"));
    assert!(stdout.contains("references: passed"));
    assert!(stdout.contains("stale: passed"));
    assert!(stdout.contains("syntax: passed"));
    assert!(stdout.contains("untranslated: passed"));

    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "kwargs""#));
    assert!(report.contains(r#""kind": "missing""#));
    assert!(report.contains(r#""kind": "references""#));
    assert!(report.contains(r#""kind": "stale""#));
    assert!(report.contains(r#""kind": "syntax""#));
    assert!(report.contains(r#""kind": "untranslated""#));
}

#[test]
fn check_all_shortcut_runs_every_check() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", name=user.name)"#,
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello { $name }\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("all")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("kwargs: passed"));
    assert!(stdout.contains("untranslated: passed"));
}

#[test]
fn check_all_stops_after_syntax_errors() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "valid = Valid\nbroken = {\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("all")
        .arg("--language")
        .arg("en")
        .arg("--suggest-from")
        .arg("missing-suggest")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("error[syntax]"));
    assert!(stdout.contains("syntax: failed"));
    assert!(!stdout.contains("references:"));
    assert!(!stdout.contains("untranslated:"));
    assert!(!stdout.contains("missing:"));
    assert!(!stdout.contains("stale:"));
    assert!(!stdout.contains("kwargs:"));
    assert!(!stderr.contains("Error during check"));
    assert!(!stderr.contains("Missing code path"));
    assert!(!stderr.contains("Suggestion locale `missing-suggest`"));
}

#[test]
fn custom_checks_move_syntax_first_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "valid = Valid\nbroken = {\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
languages = ["uk"]
checks = ["kwargs", "missing", "references", "stale", "syntax"]
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("error[syntax]"));
    assert!(stdout.contains("syntax: failed"));
    assert!(!stdout.contains("kwargs:"));
    assert!(!stdout.contains("missing:"));
    assert!(!stderr.contains("Error during check"));
    assert!(!stderr.contains("Missing code path"));
}

#[test]
fn custom_checks_move_syntax_first_from_cli() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "valid = Valid\nbroken = {\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("kwargs")
        .arg("--check")
        .arg("missing")
        .arg("--check")
        .arg("syntax")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("error[syntax]"));
    assert!(stdout.contains("syntax: failed"));
    assert!(!stdout.contains("kwargs:"));
    assert!(!stdout.contains("missing:"));
    assert!(!stderr.contains("Error during check"));
    assert!(!stderr.contains("Missing code path"));
}

#[test]
fn custom_checks_stop_after_syntax_errors() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "valid = Valid\nbroken = {\n",
    );
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
checks = ["kwargs", "missing", "syntax"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(stdout.contains("error[syntax]"));
    assert!(!stdout.contains("kwargs:"));
    assert!(!stdout.contains("missing:"));
    assert!(report.contains(r#""kind": "syntax""#));
    assert!(!report.contains(r#""kind": "kwargs""#));
    assert!(!report.contains(r#""kind": "missing""#));
    assert!(!stderr.contains("Error during check"));
}

#[test]
fn check_all_with_valid_syntax_runs_remaining_checks() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", name=user.name)"#,
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello { $name }\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("all")
        .arg("--language")
        .arg("uk")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("syntax: passed"));
    assert!(stdout.contains("references: passed"));
    assert!(stdout.contains("untranslated: passed"));
    assert!(stdout.contains("missing: passed"));
    assert!(stdout.contains("stale: passed"));
    assert!(stdout.contains("kwargs: passed"));
}

#[test]
fn check_all_deduplicates_extraction_diagnostics() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", _path="one.ftl")
i18n.get("hello", _path="two.ftl")
"#,
    );
    write(&temp.path().join("locales/uk/one.ftl"), "hello = Hello\n");
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
checks = ["all"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert_eq!(
        count_occurrences(&report, "Fluent key hello has different paths"),
        1
    );
}

#[test]
fn check_multiple_code_aware_checks_extract_once_or_report_once() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        r#"i18n.get("hello", _path="one.ftl")
i18n.get("hello", _path="two.ftl")
"#,
    );
    write(&temp.path().join("locales/uk/one.ftl"), "hello = Hello\n");
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
languages = ["uk"]
checks = ["missing", "stale", "kwargs"]
fail-on = []
report-path = "reports/ftl-check"
report-format = "json"
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();

    assert_success(&output);
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert_eq!(
        count_occurrences(&report, "Fluent key hello has different paths"),
        1
    );
}

#[test]
fn extract_refuses_to_write_when_python_file_is_broken() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/good.py"), r#"i18n.get("hello")"#);
    write(&temp.path().join("code/broken.py"), "i18n.get(\"old\"\n");
    write(&temp.path().join("locales/en/_default.ftl"), "old = Old\n");

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Extraction aborted"), "{stderr}");
    assert!(stderr.contains("[parse-error]"), "{stderr}");
    assert!(stderr.contains("broken.py"), "{stderr}");
    assert!(stderr.contains("--allow-parse-errors"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap(),
        "old = Old\n"
    );
}

#[test]
fn extract_allow_parse_errors_flag_continues_past_broken_files() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/good.py"), r#"i18n.get("hello")"#);
    write(&temp.path().join("code/broken.py"), "i18n.get(");

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .arg("--allow-parse-errors")
        .output()
        .unwrap();

    assert_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Skipping Python file"), "{stderr}");
    assert!(stderr.contains("broken.py"), "{stderr}");
    let content = std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap();
    assert!(content.contains("hello = hello"));
}

#[test]
fn extract_allow_parse_errors_reads_from_pyproject() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/good.py"), r#"i18n.get("hello")"#);
    write(&temp.path().join("code/broken.py"), "i18n.get(");
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.extract]
code-path = "code"
locales-path = "locales"
allow-parse-errors = true
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("extract")
        .output()
        .unwrap();

    assert_success(&output);
    assert!(temp.path().join("locales/en/_default.ftl").exists());
}

#[test]
fn extract_leak_memory_from_flag_or_pyproject_writes_the_same_files() {
    let run = |flag: bool, config: bool| {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("hello", name=user)
i18n.get("bye")"#,
        );
        write(
            &pyproject(&temp),
            &format!(
                "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n{}",
                if config { "leak-memory = true\n" } else { "" }
            ),
        );
        let mut command = ftl();
        command.arg("--config").arg(pyproject(&temp)).arg("extract");
        if flag {
            command.arg("--leak-memory");
        }
        let output = command.output().unwrap();
        assert_success(&output);
        std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap()
    };

    let freed = run(false, false);
    assert!(freed.contains("hello = hello{ $name }"), "{freed}");
    assert_eq!(run(true, false), freed);
    assert_eq!(run(false, true), freed);
}

#[test]
fn check_reports_python_parse_errors_as_extraction_diagnostics() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/good.py"), r#"i18n.get("hello")"#);
    write(&temp.path().join("code/broken.py"), "i18n.get(\"old\"\n");
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello\nold = Old\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("stale")
        .arg("--report-path")
        .arg(temp.path().join("reports/ftl-check"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("error[extraction]"), "{stdout}");
    assert!(stdout.contains("Failed to parse"), "{stdout}");
    assert!(stdout.contains("broken.py"), "{stdout}");

    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""kind": "extraction""#));
    assert!(report.contains(r#""key": null"#));
    assert!(report.contains("broken.py"));
}

#[test]
fn extract_and_check_refuse_a_path_out_of_the_locale() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/app.py"),
        "i18n.get(\"hello\")\ni18n.get(\"escape\", _path=\"../../escape.ftl\")\n",
    );
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[invalid-path]"), "{stderr}");
    assert!(stderr.contains("app.py:2:1"), "{stderr}");
    assert!(!temp.path().join("escape.ftl").exists());

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("stale")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("error[extraction]"), "{stdout}");
    assert!(stdout.contains("_path=\"../../escape.ftl\""), "{stdout}");
}

#[test]
fn extract_conflicting_paths_exit_with_both_call_sites() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/a.py"),
        r#"i18n.get("hello", _path="one.ftl")"#,
    );
    write(
        &temp.path().join("code/b.py"),
        "\n\ni18n.get(\"hello\", _path=\"two.ftl\")\n",
    );

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[key-path-conflict]"), "{stderr}");
    assert!(stderr.contains("a.py:1:1"), "{stderr}");
    assert!(stderr.contains("b.py:3:1"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!temp.path().join("locales").exists());
}

#[test]
fn extract_reports_dangling_ftl_reference_instead_of_panicking() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello { missing-message }\n",
    );

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("references unknown message `missing-message`"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap(),
        "hello = Hello { missing-message }\n"
    );
}

#[test]
fn extract_aborts_when_a_key_is_defined_twice_in_one_locale() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("dup")"#);
    write(&temp.path().join("locales/en/_default.ftl"), "dup = One\n");
    write(&temp.path().join("locales/en/other.ftl"), "dup = Two\n");

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .arg("-l")
        .arg("en")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "Extraction aborted: 1 problem found in .ftl files, no .ftl files were written."
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "  - Fluent key dup is defined more than once in locale en: {}:1 and {}:1",
            Path::new("en").join("_default.ftl").display(),
            Path::new("en").join("other.ftl").display()
        )),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap(),
        "dup = One\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("locales/en/other.ftl")).unwrap(),
        "dup = Two\n"
    );
}

fn stale_only_project() -> TempDir {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Hello\nold = Old\n",
    );
    temp
}

fn check_stale(temp: &TempDir) -> Command {
    let mut command = ftl_in(temp);
    command
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("stale");
    command
}

#[test]
fn stale_keys_are_warnings_by_default_and_fail_on_decides_exit_code() {
    let temp = stale_only_project();

    let output = check_stale(&temp)
        .arg("--fail-on")
        .arg("error")
        .output()
        .unwrap();
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("FTL check passed with warnings: 1 problem"),
        "{stdout}"
    );
    assert!(stdout.contains("warn[stale]"), "{stdout}");

    let output = check_stale(&temp).output().unwrap();
    assert_success(&output);

    let output = check_stale(&temp)
        .arg("--fail-on")
        .arg("warn")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn severity_override_from_cli_turns_stale_into_error() {
    let temp = stale_only_project();

    let output = check_stale(&temp)
        .arg("--severity")
        .arg("stale=error")
        .arg("--report-path")
        .arg(temp.path().join("reports/ftl-check"))
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("FTL check failed: 1 problem"), "{stdout}");
    assert!(stdout.contains("error[stale]"), "{stdout}");
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    assert!(report.contains(r#""severity": "error""#));
    assert!(report.contains(r#""ok": false"#));
}

#[test]
fn severity_override_reads_from_pyproject_and_cli_wins() {
    let temp = stale_only_project();
    write(
        &pyproject(&temp),
        r#"
[tool.ftl-extract.check]
locales-path = "locales"
code-path = "code"
checks = ["stale"]
severity = { stale = "error" }
"#,
    );

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("error[stale]"));

    let output = ftl()
        .arg("--config")
        .arg(pyproject(&temp))
        .arg("check")
        .arg("--severity")
        .arg("stale=warn")
        .output()
        .unwrap();
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("warn[stale]"));
}

#[test]
fn invalid_severity_override_is_a_config_error() {
    let temp = stale_only_project();

    for value in ["stale=fatal", "bogus=error", "stale"] {
        let output = check_stale(&temp)
            .arg("--severity")
            .arg(value)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{value}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Configuration error"), "{value}: {stderr}");
        assert!(stderr.contains("Invalid"), "{value}: {stderr}");
    }
}

#[test]
fn syntax_errors_still_stop_the_run_when_downgraded_to_warnings() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "valid = Valid\nbroken = {\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--check")
        .arg("all")
        .arg("--severity")
        .arg("syntax=warn")
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("warn[syntax]"), "{stdout}");
    assert!(!stdout.contains("references:"), "{stdout}");
    assert!(!stdout.contains("untranslated:"), "{stdout}");
}

#[test]
fn check_json_reports_kwargs_conflict_with_both_call_sites() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("code/a.py"),
        r#"i18n.get("order", a=1, b=2)"#,
    );
    write(
        &temp.path().join("code/b.py"),
        r#"i18n.get("order", a=1, c=3)"#,
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "order = Order { $a } { $b }\n",
    );

    let output = ftl_in(&temp)
        .arg("check")
        .arg(temp.path().join("locales"))
        .arg("--code-path")
        .arg(temp.path().join("code"))
        .arg("--check")
        .arg("kwargs")
        .arg("--report-path")
        .arg(temp.path().join("reports/ftl-check"))
        .arg("--report-format")
        .arg("json")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let report = std::fs::read_to_string(temp.path().join("reports/ftl-check.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&report).unwrap();
    let diagnostics = json["diagnostics"].as_array().unwrap();
    let extraction = diagnostics
        .iter()
        .find(|diagnostic| diagnostic["kind"] == "extraction")
        .unwrap_or_else(|| panic!("no extraction diagnostic in {report}"));

    let a_py = temp.path().join("code").join("a.py");
    let b_py = temp.path().join("code").join("b.py");
    assert_eq!(extraction["key"], "order");
    // The report has one structured `code_location` (the first call site, in path order);
    // the message names both sites so the second one stays visible.
    assert_eq!(
        extraction["message"],
        format!(
            "Fluent key order is used with different keyword arguments: a, b and a, c ({}:1:1, {}:1:1)",
            a_py.display(),
            b_py.display()
        )
    );
    assert_eq!(
        extraction["code_location"]["path"],
        a_py.display().to_string()
    );
    assert_eq!(extraction["code_location"]["line"], 1);
    assert_eq!(extraction["code_location"]["column"], 1);
}

#[test]
fn extract_rejects_the_removed_comment_junks_flag() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .arg("--comment-junks")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unexpected argument '--comment-junks'"),
        "{stderr}"
    );
    assert!(!temp.path().join("locales").exists());
}

#[test]
fn extract_reports_ftl_syntax_errors_with_file_and_position() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n\nbroken = {\n    Text\n",
    );

    let output = ftl_in(&temp)
        .arg("extract")
        .arg(temp.path().join("code"))
        .arg(temp.path().join("locales"))
        .arg("-l")
        .arg("en")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!(
        "Failed to parse FTL file {}:5:1: Expected a token starting with \"}}\"",
        temp.path()
            .join("locales")
            .join("en")
            .join("_default.ftl")
            .display()
    );
    assert!(stderr.contains(&expected), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap(),
        "hello = Hello\n\nbroken = {\n    Text\n",
        "the broken file must be left untouched"
    );
}

fn rename_project(temp: &TempDir, rename_section: &str) {
    write(
        &pyproject(temp),
        &format!(
            r#"
[tool.ftl-extract.extract]
code-path = "app"
locales-path = "locales"
{rename_section}
"#
        ),
    );
    write(&temp.path().join("app/bot.py"), "i18n.menu.title()\n");
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "menu-title = Menu\n",
    );
}

#[test]
fn rename_reads_paths_from_the_extract_section() {
    let temp = TempDir::new().unwrap();
    rename_project(&temp, "");

    let output = ftl_in(&temp)
        .args(["rename", "menu-title", "menu-header"])
        .output()
        .unwrap();

    assert_success(&output);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("app/bot.py")).unwrap(),
        "i18n.menu.header()\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("locales/en/_default.ftl")).unwrap(),
        "menu-header = Menu\n"
    );
}

#[test]
fn rename_rewrites_attribute_calls_only_when_allowed() {
    let temp = TempDir::new().unwrap();
    rename_project(&temp, "");

    let output = ftl_in(&temp)
        .args(["rename", "menu-title", "menu-2"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--rewrite-attribute-calls"));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("app/bot.py")).unwrap(),
        "i18n.menu.title()\n"
    );

    let temp = TempDir::new().unwrap();
    rename_project(
        &temp,
        "[tool.ftl-extract.rename]\nrewrite-attribute-calls = true",
    );
    let output = ftl_in(&temp)
        .args(["rename", "menu-title", "menu-2"])
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("app/bot.py")).unwrap(),
        "i18n.get(\"menu-2\")\n"
    );
}

#[test]
fn rename_dry_run_prints_the_diff_and_writes_nothing() {
    let temp = TempDir::new().unwrap();
    rename_project(&temp, "");

    let output = ftl_in(&temp)
        .args([
            "rename",
            "menu-title",
            "menu-header",
            "--to",
            "menu.ftl",
            "--dry-run",
            "--diff",
        ])
        .output()
        .unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("+i18n.menu.header(_path=\"menu.ftl\")"),
        "{stdout}"
    );
    assert!(stdout.contains("+++ b/locales/en/menu.ftl"), "{stdout}");
    assert!(!temp.path().join("locales/en/menu.ftl").exists());
    assert_eq!(
        std::fs::read_to_string(temp.path().join("app/bot.py")).unwrap(),
        "i18n.menu.title()\n"
    );
}

#[test]
fn rename_warns_about_unknown_keys_of_its_section() {
    let temp = TempDir::new().unwrap();
    rename_project(&temp, "[tool.ftl-extract.rename]\nrewrite = true");

    let output = ftl_in(&temp)
        .args(["rename", "menu-title", "menu-header", "--dry-run"])
        .output()
        .unwrap();

    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Unknown key `tool.ftl-extract.rename.rewrite`")
    );
}

#[test]
fn rename_with_an_unknown_locale_exits_2() {
    let temp = TempDir::new().unwrap();
    rename_project(&temp, "");

    let output = ftl_in(&temp)
        .args(["rename", "menu-title", "menu-header", "-l", "uk"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("app/bot.py")).unwrap(),
        "i18n.menu.title()\n"
    );
}
