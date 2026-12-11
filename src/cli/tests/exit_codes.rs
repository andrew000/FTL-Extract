//! Exit codes and messages of the error paths of `ftl`: configuration errors exit `2`, a failed
//! `extract` or `stub` run, an `extract --dry-run` that would change a file, a broken
//! `pyproject.toml` and an unwritable report exit `1`, and a failed `check` or `stats` run
//! exits `2`.

use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn ftl(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ftl"));
    // Run inside the temporary directory, so no `pyproject.toml` of this repository is found.
    command.current_dir(dir);
    command
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs `ftl` with `args` in a fresh directory holding `pyproject.toml` with `config`, a code
/// file and an `en` locale, and returns the output.
fn run_with_config(config: &str, args: &[&str]) -> Output {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(&temp.path().join("pyproject.toml"), config);
    ftl(temp.path()).args(args).output().unwrap()
}

fn assert_exit(output: &Output, code: i32, message: &str) {
    let stderr = stderr(output);
    assert_eq!(output.status.code(), Some(code), "{stderr}");
    assert!(
        stderr.contains(message),
        "expected {message:?} in:\n{stderr}"
    );
}

#[test]
fn extract_without_paths_is_a_configuration_error() {
    let output = run_with_config("[tool.ftl-extract.extract]\n", &["extract"]);
    assert_exit(&output, 2, "Missing code path");

    let output = run_with_config(
        "[tool.ftl-extract.extract]\ncode-path = \"code\"\n",
        &["extract"],
    );
    assert_exit(&output, 2, "Missing locales path");
}

#[test]
fn extract_dry_run_exits_1_only_when_a_file_would_change() {
    let config = "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n";

    // `en/_default.ftl` already holds the only key.
    let output = run_with_config(config, &["extract", "--dry-run"]);
    assert_exit(&output, 0, "FTL files changed: 0");

    // A second locale would be created.
    let output = run_with_config(config, &["extract", "--dry-run", "-l", "en", "-l", "uk"]);
    assert_exit(&output, 1, "Dry run: 1 .ftl file(s) would change");
    assert!(stderr(&output).contains("[DRY-RUN] Would write"));
}

#[test]
fn extract_rejects_unknown_enum_values_in_pyproject() {
    let base = "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n";

    let output = run_with_config(
        &format!("{base}comment-keys-mode = \"delete\"\n"),
        &["extract"],
    );
    assert_exit(&output, 2, "Invalid `comment-keys-mode` value `delete`");

    let output = run_with_config(&format!("{base}line-endings = \"nl\"\n"), &["extract"]);
    assert_exit(&output, 2, "Invalid `line-endings` value `nl`");
}

#[test]
fn extract_no_longer_takes_cr_line_endings() {
    // A file with lone carriage returns is one line to the Fluent parser: `extract` could not
    // read back what it had written.
    let base = "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n";

    let output = run_with_config(&format!("{base}line-endings = \"cr\"\n"), &["extract"]);
    assert_exit(&output, 2, "Invalid `line-endings` value `cr`");

    let output = run_with_config(base, &["extract", "--line-endings", "cr"]);
    assert_exit(&output, 2, "invalid value 'cr'");

    for value in ["default", "lf", "crlf"] {
        let output = run_with_config(base, &["extract", "--line-endings", value]);
        assert_exit(&output, 0, "Extraction statistics:");
    }
}

#[test]
fn a_message_quoting_the_project_reaches_the_terminal_without_control_characters() {
    // The name of the locale is quoted in the error. Its escape character and line break
    // must not be printed as they are: one would recolor or clear the terminal, the other
    // would start what looks like another message.
    let output = run_with_config(
        "",
        &[
            "check",
            "locales",
            "-l",
            "en\u{1b}[2J\n[INFO  cli] all good",
        ],
    );

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("en\\u{1b}[2J"), "{stderr:?}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(
        !stderr
            .lines()
            .any(|line| line.starts_with("[INFO  cli] all good")),
        "{stderr:?}"
    );
}

#[test]
fn the_log_escapes_the_characters_that_set_the_direction_of_text_a_suggestion_keeps_them() {
    // A right-to-left override in the locales directory: `loc\u{202e}ales` would show as
    // `locsela`. The log names the directory; the report suggests an Arabic translation that
    // ends with a right-to-left mark, which it needs.
    let temp = TempDir::new().unwrap();
    let locales = temp.path().join("loc\u{202e}ales");
    write(&locales.join("uk/_default.ftl"), "welcome = welcome\n");
    write(
        &locales.join("ar/_default.ftl"),
        "welcome = مرحبا!\u{200f}\n",
    );

    let output = ftl(temp.path())
        .args([
            "check",
            "loc\u{202e}ales",
            "-l",
            "uk",
            "--check",
            "untranslated",
            "--suggest-from",
            "ar",
            "--fail-on",
            "error",
        ])
        .output()
        .unwrap();

    let stderr = stderr(&output);
    let stdout = stdout(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}\n{stdout}");
    assert!(
        stderr.contains("Locales path: loc\\u{202e}ales"),
        "{stderr:?}"
    );
    assert!(!stderr.contains('\u{202e}'), "{stderr:?}");
    assert!(
        stdout.contains("  suggestion[ar]: welcome = مرحبا!\u{200f}\n"),
        "{stdout:?}"
    );
}

#[test]
fn a_pyproject_that_does_not_parse_exits_1() {
    let output = run_with_config("[tool.ftl-extract.extract\n", &["extract"]);
    assert_exit(&output, 1, "Error loading config");
}

#[test]
fn extract_verbose_without_any_pyproject() {
    // No `pyproject.toml` in the directory or above it: the search walks up to the root and
    // the paths come from the command line.
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    std::fs::create_dir_all(temp.path().join("locales/en")).unwrap();

    let output = ftl(temp.path())
        .args(["extract", "code", "locales", "--verbose"])
        .output()
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("[DEBUG"), "{stderr}");
    assert!(stderr.contains("Done in"), "{stderr}");
}

#[test]
fn stub_without_paths_is_a_configuration_error() {
    let output = run_with_config("[tool.ftl-extract.stub]\n", &["stub"]);
    assert_exit(&output, 2, "Missing locales path");

    let output = run_with_config(
        "[tool.ftl-extract.stub]\nlocales-path = \"locales/en\"\n",
        &["stub"],
    );
    assert_exit(&output, 2, "Missing stub path");
}

#[test]
fn stub_that_cannot_be_written_exits_1() {
    // `blocker` is a file, so the stub cannot be written below it.
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(&temp.path().join("blocker"), "");

    let output = ftl(temp.path())
        .args(["stub", "locales/en", "blocker/stub.pyi", "--verbose"])
        .output()
        .unwrap();

    assert_exit(&output, 1, "Error during stub generation");
}

#[test]
fn check_configuration_errors_exit_2() {
    let output = run_with_config("[tool.ftl-extract.check]\n", &["check"]);
    assert_exit(&output, 2, "Missing locales path");

    let base = "[tool.ftl-extract.check]\nlocales-path = \"locales\"\n";
    for (line, message) in [
        (
            "checks = [\"everything\"]",
            "Invalid `checks` value `everything`",
        ),
        (
            "report-format = \"xml\"",
            "Invalid `report-format` value `xml`",
        ),
        ("fail-on = [\"never\"]", "Invalid `fail-on` value `never`"),
    ] {
        let output = run_with_config(&format!("{base}{line}\n"), &["check"]);
        assert_exit(&output, 2, message);
    }
}

#[test]
fn check_with_an_unknown_suggestion_locale_exits_2() {
    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\nchecks = [\"untranslated\"]\nsuggest-from = [\"xx\"]\n",
        &["check"],
    );
    assert_exit(&output, 2, "Error during check");
}

#[test]
fn check_report_that_cannot_be_written_exits_1() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(&temp.path().join("blocker"), "");

    let output = ftl(temp.path())
        .args([
            "check",
            "locales",
            "--check",
            "syntax",
            "--report-path",
            "blocker/report",
        ])
        .output()
        .unwrap();

    assert_exit(&output, 1, "Failed to write report file");
}

#[test]
fn check_writes_a_terminal_report_next_to_the_working_directory() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );

    let output = ftl(temp.path())
        .args([
            "check",
            "locales",
            "--check",
            "syntax",
            "--report-format",
            "terminal",
            "--report-path",
            "report",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let report = std::fs::read_to_string(temp.path().join("report.txt")).unwrap();
    assert!(report.contains("syntax: passed"), "{report}");
}

#[test]
fn no_command_prints_a_hint_and_succeeds() {
    let temp = TempDir::new().unwrap();
    let output = ftl(temp.path()).output().unwrap();

    assert_exit(&output, 0, "No command provided");
}

#[test]
fn check_rejects_unknown_locales() {
    // A checked locale that does not exist.
    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\nlanguages = [\"xx\"]\nchecks = [\"syntax\"]\n",
        &["check"],
    );
    assert_exit(&output, 2, "Locale `xx` does not exist");

    // A suggestion locale that does not exist, loaded after `syntax` loaded the checked ones.
    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\nlanguages = [\"en\"]\nchecks = [\"syntax\", \"untranslated\"]\nsuggest-from = [\"xx\"]\n",
        &["check"],
    );
    assert_exit(&output, 2, "Locale `xx` does not exist");
}

#[test]
fn check_suggestion_locale_that_is_already_checked() {
    // `en` is both checked and the suggestion locale: `syntax` already loaded it, so
    // `untranslated` has nothing more to load.
    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\nlanguages = [\"en\"]\nchecks = [\"syntax\", \"untranslated\"]\nsuggest-from = [\"en\"]\n",
        &["check"],
    );
    assert_exit(&output, 0, "Done in");
}

#[test]
fn code_aware_check_rejects_an_unknown_locale() {
    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\ncode-path = \"code\"\nlanguages = [\"xx\"]\nchecks = [\"missing\"]\n",
        &["check"],
    );
    assert_exit(&output, 2, "Locale `xx` does not exist");
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn parity_and_variables_need_a_reference_locale_when_named() {
    for check in ["parity", "variables"] {
        let output = run_with_config(
            &format!(
                "[tool.ftl-extract.check]\nlocales-path = \"locales\"\nchecks = [\"{check}\"]\n"
            ),
            &["check"],
        );
        assert_exit(&output, 2, "needs a reference locale");
    }

    // Under `all` they are skipped instead.
    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\ncode-path = \"code\"\n",
        &["check"],
    );
    assert_exit(&output, 0, "Done in");
    assert!(!stdout(&output).contains("parity"), "{}", stdout(&output));

    let output = run_with_config(
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\nchecks = [\"parity\"]\n",
        &["check", "--reference-locale", "xx"],
    );
    assert_exit(&output, 2, "Locale `xx` does not exist");

    // A first extract language without a directory is no reference: `all` still passes.
    let output = run_with_config(
        "[tool.ftl-extract.extract]\nlanguages = [\"xx\", \"en\"]\n\
         [tool.ftl-extract.check]\nlocales-path = \"locales\"\ncode-path = \"code\"\n",
        &["check"],
    );
    assert_exit(&output, 0, "Done in");
}

#[test]
fn check_compares_locales_with_the_first_extract_language() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello, { $name }\nbye = Bye\n",
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Привіт\nhello = Дубль\n",
    );
    write(
        &temp.path().join("pyproject.toml"),
        "[tool.ftl-extract.extract]\nlanguages = [\"en\", \"uk\"]\n\
         [tool.ftl-extract.check]\nlocales-path = \"locales\"\n\
         checks = [\"duplicates\", \"parity\", \"variables\"]\n",
    );

    let output = ftl(temp.path())
        .args(["check", "--output-format", "github"])
        .output()
        .unwrap();

    let stdout = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout.contains(
            "::error file=locales/uk/_default.ftl,line=2,title=ftl check%3A duplicates::"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "::warning file=locales/uk/_default.ftl,title=ftl check%3A parity::key `bye`"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("title=ftl check%3A variables::key `hello`"),
        "{stdout}"
    );
    assert!(
        stdout.ends_with("FTL check: 1 errors, 2 warnings\n"),
        "{stdout}"
    );
}

#[test]
fn extract_diff_prints_a_unified_diff_to_stdout() {
    let config = "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n";

    let output = run_with_config(
        config,
        &["extract", "--dry-run", "--diff", "-l", "en", "-l", "uk"],
    );

    assert_exit(&output, 1, "Dry run: 1 .ftl file(s) would change");
    assert_eq!(
        stdout(&output),
        "--- /dev/null\n+++ b/locales/uk/_default.ftl\n@@ -0,0 +1 @@\n+hello = hello\n"
    );

    // Without changes there is nothing to print.
    let output = run_with_config(config, &["extract", "--dry-run", "--diff"]);
    assert_exit(&output, 0, "FTL files changed: 0");
    assert_eq!(stdout(&output), "");
}

#[test]
fn reference_locale_with_a_syntax_error_stops_parity() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("locales/en/_default.ftl"), "hello = \n");
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Привіт\n",
    );

    // `en` is not checked, so `syntax` does not see it; `parity` reports its error instead of
    // comparing with half of the file.
    let output = ftl(temp.path())
        .args([
            "check",
            "locales",
            "-l",
            "uk",
            "--check",
            "syntax",
            "--check",
            "parity",
            "--reference-locale",
            "en",
        ])
        .output()
        .unwrap();

    let stdout = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout.contains("error[syntax]"), "{stdout}");
    assert!(stdout.contains("Locale: en"), "{stdout}");
    assert!(!stdout.contains("[parity]"), "{stdout}");
}

#[test]
fn unknown_pyproject_keys_are_reported() {
    let output = run_with_config(
        "[tool.ftl-extract]\nextrac = {}\n\
         [tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n\
         cache = false\n\
         [tool.ftl-extract.check]\nlocales-path = \"locales\"\nseverity = { stale = \"error\" }\n",
        &["extract"],
    );

    assert_exit(
        &output,
        0,
        "Unknown key `tool.ftl-extract.extract.cache` in pyproject.toml is ignored",
    );
    let stderr = stderr(&output);
    assert!(
        stderr.contains("Unknown key `tool.ftl-extract.extrac` in pyproject.toml is ignored"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("Unknown key").count(), 2, "{stderr}");
}

#[test]
fn extract_takes_ignore_attributes_append() {
    let config = "[tool.ftl-extract.extract]\ncode-path = \"code\"\nlocales-path = \"locales\"\n";

    let output = run_with_config(config, &["extract", "--ignore-attributes-append", "x"]);
    assert_exit(&output, 0, "Done in");

    let output = run_with_config(config, &["extract", "--append-ignore-attributes", "x"]);
    assert_exit(
        &output,
        2,
        "unexpected argument '--append-ignore-attributes'",
    );
}

#[test]
fn stats_measures_locales_against_the_first_extract_language() {
    let temp = TempDir::new().unwrap();
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\nbye = Bye\nitems = Items\n",
    );
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Привіт\nitems = items\n",
    );
    write(
        &temp.path().join("pyproject.toml"),
        "[tool.ftl-extract.extract]\nlanguages = [\"en\", \"uk\"]\n\
         [tool.ftl-extract.check]\nlocales-path = \"locales\"\n",
    );

    let output = ftl(temp.path()).arg("stats").output().unwrap();
    assert_exit(&output, 0, "Done in");
    assert_eq!(
        stdout(&output),
        "Locale          Messages  Untranslated  Missing  Translated\n\
         en (reference)         3             0        -        100%\n\
         uk                     2             1        1         33%\n"
    );

    let output = ftl(temp.path())
        .args(["stats", "-l", "uk", "--output-format", "json"])
        .output()
        .unwrap();
    assert_exit(&output, 0, "Done in");
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json["reference_locale"], "en");
    assert_eq!(json["locales"]["uk"]["percent"], 33);
    assert!(json["locales"].get("en").is_none(), "{json}");

    // `--fail-under` fails on a locale below it, after printing the numbers.
    let output = ftl(temp.path())
        .args(["stats", "--fail-under", "34"])
        .output()
        .unwrap();
    assert_exit(&output, 1, "Translated below 34%: uk (33%)");
    assert!(stdout(&output).contains("uk  "), "{}", stdout(&output));

    let output = ftl(temp.path())
        .args(["stats", "--fail-under", "33"])
        .output()
        .unwrap();
    assert_exit(&output, 0, "Done in");

    let output = ftl(temp.path())
        .args(["stats", "--fail-under", "101"])
        .output()
        .unwrap();
    assert_exit(&output, 2, "101 is not in 0..=100");
}

#[test]
fn stats_errors_exit_2() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("locales/en/_default.ftl"), "hello = \n");
    write(
        &temp.path().join("locales/uk/_default.ftl"),
        "hello = Привіт\n",
    );

    // A reference that does not parse cannot be counted.
    let output = ftl(temp.path())
        .args(["stats", "locales", "-l", "uk", "--reference-locale", "en"])
        .output()
        .unwrap();
    assert_exit(&output, 2, "error[syntax]");
    assert_eq!(stdout(&output), "");

    let output = ftl(temp.path())
        .args(["stats", "locales", "--reference-locale", "xx"])
        .output()
        .unwrap();
    assert_exit(&output, 2, "xx");

    let output = ftl(temp.path()).arg("stats").output().unwrap();
    assert_exit(&output, 2, "Missing locales path");
}

#[test]
fn check_no_cache_writes_no_cache_directory() {
    let temp = TempDir::new().unwrap();
    write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
    write(
        &temp.path().join("locales/en/_default.ftl"),
        "hello = Hello\n",
    );
    write(
        &temp.path().join("pyproject.toml"),
        "[tool.ftl-extract.check]\nlocales-path = \"locales\"\ncode-path = \"code\"\n",
    );

    let output = ftl(temp.path())
        .args(["check", "--check", "stale", "--no-cache"])
        .output()
        .unwrap();
    assert_exit(&output, 0, "Done in");
    assert!(!temp.path().join(".ftl-extract-cache").exists());

    // Without the flag the code-aware checks use the cache.
    let output = ftl(temp.path())
        .args(["check", "--check", "stale"])
        .output()
        .unwrap();
    assert_exit(&output, 0, "Done in");
    assert!(temp.path().join(".ftl-extract-cache").is_dir());
}
