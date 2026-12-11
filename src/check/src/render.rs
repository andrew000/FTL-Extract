use crate::types::{CheckResult, Diagnostic, DiagnosticKind, Severity};
use common::{terminal_safe, terminal_safe_block};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

pub fn render_check_json(result: &CheckResult) -> String {
    let diagnostics = result
        .diagnostics
        .iter()
        .map(|diagnostic| {
            serde_json::json!({
                "severity": diagnostic.severity.as_str(),
                "kind": diagnostic.kind.as_str(),
                "locale": diagnostic.locale,
                "key": diagnostic.key,
                "ftl_location": diagnostic.ftl_location.as_ref().map(|location| serde_json::json!({
                    "path": location.path.display().to_string(),
                    "line": location.line,
                    "column": location.column
                })),
                "code_location": diagnostic.code_location.as_ref().map(|location| serde_json::json!({
                    "path": location.path.display().to_string(),
                    "line": location.line,
                    "column": location.column
                })),
                "message": diagnostic.message,
                "suggestions": diagnostic.suggestions.iter().map(|suggestion| serde_json::json!({
                    "locale": suggestion.locale,
                    "value": suggestion.value
                })).collect::<Vec<_>>(),
                "missing_kwargs": diagnostic.missing_kwargs,
                "unused_kwargs": diagnostic.unused_kwargs
            })
        })
        .collect::<Vec<_>>();

    serde_json::to_string_pretty(&serde_json::json!({
        "ok": result.error_count() == 0,
        "summary": {
            "errors": result.error_count(),
            "warnings": result.warning_count(),
            "checks": check_summaries(result).into_iter().map(|summary| serde_json::json!({
                "kind": summary.kind.as_str(),
                "errors": summary.errors,
                "warnings": summary.warnings,
                "passed": summary.errors == 0 && summary.warnings == 0
            })).collect::<Vec<_>>()
        },
        "diagnostics": diagnostics
    }))
    .expect("Failed to serialize check report")
}

pub fn render_check_terminal(result: &CheckResult) -> String {
    if result.diagnostics.is_empty() {
        let mut out = "FTL check passed: no problems found.".to_string();
        let summaries = check_summaries(result);
        if !summaries.is_empty() {
            out.push_str("\n\nChecks:\n");
            for summary in summaries {
                let _ = writeln!(out, "- {}: passed", summary.kind.as_str());
            }
        }
        return out;
    }

    let mut by_locale: BTreeMap<&str, Vec<&Diagnostic>> = BTreeMap::new();
    for diagnostic in &result.diagnostics {
        by_locale
            .entry(diagnostic.locale.as_deref().unwrap_or("-"))
            .or_default()
            .push(diagnostic);
    }

    let problem_count = result.diagnostics.len();
    let noun = if problem_count == 1 {
        "problem"
    } else {
        "problems"
    };
    // "failed" means at least one error. Warnings alone still list every problem, but whether
    // they affect the exit code is up to `--fail-on`.
    let verdict = if result.error_count() > 0 {
        "failed"
    } else {
        "passed with warnings"
    };
    let mut out = format!("FTL check {verdict}: {problem_count} {noun}\n");

    // Everything below that comes from the project (locale and file names, keys, translations,
    // and the messages that quote them) is printed through `terminal_safe`: an escape sequence
    // or a line break in it must not reach the terminal or forge a line of the report.
    for (locale, diagnostics) in by_locale {
        let _ = writeln!(out, "\nLocale: {}", terminal_safe(locale));
        for diagnostic in diagnostics {
            out.push('\n');
            let _ = writeln!(
                out,
                "{}[{}]: {}",
                diagnostic.severity.as_str(),
                diagnostic.kind.as_str(),
                terminal_safe(&diagnostic.message)
            );
            if let Some(location) = &diagnostic.ftl_location {
                let column = location
                    .column
                    .map(|column| format!(":{column}"))
                    .unwrap_or_default();
                if let Some(line) = location.line {
                    let _ = writeln!(
                        out,
                        "  file: {}:{}{}",
                        safe_path(&location.path),
                        line,
                        column
                    );
                } else {
                    let _ = writeln!(out, "  file: {}", safe_path(&location.path));
                }
            }
            // An extraction conflict between several call sites names all of them in its
            // message (`... (a.py:1:1, b.py:3:1)`) and carries the first one as
            // `code_location`; a `code:` line would then list that site twice.
            if let Some(location) = &diagnostic.code_location
                && !diagnostic.message.contains(&location.to_string())
            {
                let column = location
                    .column
                    .map(|column| format!(":{column}"))
                    .unwrap_or_default();
                if let Some(line) = location.line {
                    let _ = writeln!(
                        out,
                        "  code: {}:{}{}",
                        safe_path(&location.path),
                        line,
                        column
                    );
                } else {
                    let _ = writeln!(out, "  code: {}", safe_path(&location.path));
                }
            }
            for suggestion in &diagnostic.suggestions {
                let key = diagnostic.key.as_deref().unwrap_or("");
                // A translation of several lines stays several lines.
                let _ = writeln!(
                    out,
                    "  suggestion[{}]: {} = {}",
                    terminal_safe(&suggestion.locale),
                    terminal_safe(key),
                    terminal_safe_block(&suggestion.value)
                );
            }
            let (missing_label, unused_label) = kwargs_labels(diagnostic.kind);
            if !diagnostic.missing_kwargs.is_empty() {
                let _ = writeln!(
                    out,
                    "  {missing_label}: {}",
                    terminal_safe(&diagnostic.missing_kwargs.join(", "))
                );
            }
            if !diagnostic.unused_kwargs.is_empty() {
                let _ = writeln!(
                    out,
                    "  {unused_label}: {}",
                    terminal_safe(&diagnostic.unused_kwargs.join(", "))
                );
            }
        }
    }

    out.push_str("\nSummary:\n");
    let _ = writeln!(out, "- Errors: {}", result.error_count());
    let _ = writeln!(out, "- Warnings: {}", result.warning_count());
    out.push_str("- Checks:\n");
    for summary in check_summaries(result) {
        let status = if summary.errors == 0 && summary.warnings == 0 {
            "passed".to_string()
        } else {
            format!(
                "failed ({} errors, {} warnings)",
                summary.errors, summary.warnings
            )
        };
        let _ = writeln!(out, "  - {}: {}", summary.kind.as_str(), status);
    }

    out
}

/// Renders every diagnostic as a GitHub Actions workflow command (`::error file=...::...`), so
/// a job shows it on the line it points to, followed by a one-line summary.
///
/// `.ftl` paths in a [`CheckResult`] are relative to the locales directory, so they are joined
/// to `locales_path`. GitHub wants paths relative to the repository root: a path under `cwd`
/// is made relative to it, which is the root when the job runs there.
pub fn render_check_github(result: &CheckResult, locales_path: &Path, cwd: &Path) -> String {
    let mut out = String::new();
    for diagnostic in &result.diagnostics {
        let command = match diagnostic.severity {
            Severity::Error => "error",
            Severity::Warn => "warning",
        };
        let mut properties = Vec::new();
        // The first location with a line wins: `missing` has none in the `.ftl` file but has one
        // in the code.
        let ftl_location = diagnostic.ftl_location.as_ref().map(|location| {
            (
                github_path(&locales_path.join(&location.path), cwd),
                location,
            )
        });
        let code_location = diagnostic
            .code_location
            .as_ref()
            .map(|location| (github_path(&location.path, cwd), location));
        let location = [&ftl_location, &code_location]
            .into_iter()
            .flatten()
            .find(|(_, location)| location.line.is_some())
            .or(ftl_location.as_ref())
            .or(code_location.as_ref());
        if let Some((path, location)) = location {
            properties.push(format!("file={}", escape_github_property(path)));
            if let Some(line) = location.line {
                properties.push(format!("line={line}"));
                if let Some(column) = location.column {
                    properties.push(format!("col={column}"));
                }
            }
        }
        properties.push(format!(
            "title={}",
            escape_github_property(&format!("ftl check: {}", diagnostic.kind.as_str()))
        ));

        let mut message = diagnostic.message.clone();
        for suggestion in &diagnostic.suggestions {
            let key = diagnostic.key.as_deref().unwrap_or("");
            let _ = write!(
                message,
                "\nsuggestion[{}]: {} = {}",
                suggestion.locale, key, suggestion.value
            );
        }
        let (missing_label, unused_label) = kwargs_labels(diagnostic.kind);
        if !diagnostic.missing_kwargs.is_empty() {
            let _ = write!(
                message,
                "\n{missing_label}: {}",
                diagnostic.missing_kwargs.join(", ")
            );
        }
        if !diagnostic.unused_kwargs.is_empty() {
            let _ = write!(
                message,
                "\n{unused_label}: {}",
                diagnostic.unused_kwargs.join(", ")
            );
        }

        let _ = writeln!(
            out,
            "::{command} {}::{}",
            properties.join(","),
            escape_github_data(&message)
        );
    }
    let _ = write!(
        out,
        "FTL check: {} errors, {} warnings",
        result.error_count(),
        result.warning_count()
    );
    out
}

/// `path` relative to `cwd` when it is under it, with `/` separators.
fn github_path(path: &Path, cwd: &Path) -> String {
    let path = path.strip_prefix(cwd).unwrap_or(path);
    let path = path.strip_prefix(".").unwrap_or(path);
    path.to_string_lossy().replace('\\', "/")
}

/// A path as the terminal report prints it, on one line whatever the file is called.
fn safe_path(path: &Path) -> String {
    terminal_safe(&path.display().to_string()).into_owned()
}

fn escape_github_data(value: &str) -> String {
    let escaped = value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A");
    // The line breaks are encoded above; the other control characters, such as the escape
    // character in a file name, would reach the job log as they are.
    terminal_safe_block(&escaped).into_owned()
}

fn escape_github_property(value: &str) -> String {
    escape_github_data(value)
        .replace(':', "%3A")
        .replace(',', "%2C")
}

/// How the two variable lists of a diagnostic are labelled.
fn kwargs_labels(kind: DiagnosticKind) -> (&'static str, &'static str) {
    match kind {
        DiagnosticKind::Variables => ("missing variables", "extra variables"),
        _ => ("missing in code", "unused in ftl"),
    }
}

pub fn has_failing_diagnostics(result: &CheckResult, fail_on: &[Severity]) -> bool {
    result.diagnostics.iter().any(|diagnostic| {
        fail_on
            .iter()
            .any(|severity| severity_fails(diagnostic.severity, *severity))
    })
}

fn severity_fails(severity: Severity, fail_on: Severity) -> bool {
    match fail_on {
        Severity::Error => severity == Severity::Error,
        Severity::Warn => true,
    }
}

#[derive(Debug)]
struct CheckSummary {
    kind: DiagnosticKind,
    errors: usize,
    warnings: usize,
}

fn check_summaries(result: &CheckResult) -> Vec<CheckSummary> {
    let mut kinds = result.checked_kinds.clone();
    for diagnostic in &result.diagnostics {
        if !kinds.contains(&diagnostic.kind) {
            kinds.push(diagnostic.kind);
        }
    }
    kinds.sort_by_key(|kind| kind.as_str());
    kinds.dedup();

    kinds
        .into_iter()
        .map(|kind| {
            let errors = result
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.kind == kind && diagnostic.severity == Severity::Error
                })
                .count();
            let warnings = result
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.kind == kind && diagnostic.severity == Severity::Warn
                })
                .count();
            CheckSummary {
                kind,
                errors,
                warnings,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Diagnostic, DiagnosticKind, SourceLocation, TranslationSuggestion};
    use std::path::PathBuf;

    fn result() -> CheckResult {
        CheckResult {
            checked_kinds: vec![DiagnosticKind::Untranslated, DiagnosticKind::Syntax],
            diagnostics: vec![Diagnostic {
                severity: Severity::Error,
                kind: DiagnosticKind::Untranslated,
                locale: Some("uk".to_string()),
                key: Some("welcome".to_string()),
                ftl_location: Some(SourceLocation {
                    path: PathBuf::from("locales/uk/_default.ftl"),
                    line: Some(1),
                    column: None,
                }),
                code_location: None,
                message: "key `welcome` is untranslated in locale `uk`".to_string(),
                suggestions: vec![TranslationSuggestion {
                    locale: "en".to_string(),
                    value: "Welcome".to_string(),
                }],
                missing_kwargs: Vec::new(),
                unused_kwargs: Vec::new(),
            }],
        }
    }

    #[test]
    fn test_render_check_terminal() {
        let rendered = render_check_terminal(&result());

        assert!(rendered.contains("FTL check failed: 1 problem"));
        assert!(rendered.contains("error[untranslated]"));
        assert!(rendered.contains("locales/uk/_default.ftl:1"));
        assert!(rendered.contains("suggestion[en]: welcome = Welcome"));
        assert!(rendered.contains("syntax: passed"));
        assert!(rendered.contains("untranslated: failed"));
    }

    /// A report whose every project-supplied part carries an escape sequence and a line break.
    fn hostile() -> CheckResult {
        let mut result = result();
        let diagnostic = &mut result.diagnostics[0];
        diagnostic.locale = Some("uk\u{1b}[2J".to_string());
        diagnostic.message = "key `welcome` is untranslated\nerror[forged]: \u{1b}[31m".to_string();
        diagnostic.ftl_location = Some(SourceLocation {
            path: PathBuf::from("uk/evil\u{1b}[2J\nname.ftl"),
            line: Some(1),
            column: None,
        });
        diagnostic.code_location = Some(SourceLocation {
            path: PathBuf::from("code/\u{1b}[1mapp.py"),
            line: Some(2),
            column: Some(3),
        });
        diagnostic.suggestions = vec![TranslationSuggestion {
            locale: "en".to_string(),
            value: "Hello \u{1b}[31mRED\nsecond line\u{7}".to_string(),
        }];
        diagnostic.missing_kwargs = vec!["na\u{1b}me".to_string()];
        result
    }

    #[test]
    fn test_render_terminal_escapes_control_characters_from_the_project() {
        let rendered = render_check_terminal(&hostile());

        assert!(
            !rendered.contains(|c: char| c.is_control() && c != '\n'),
            "{rendered:?}"
        );
        assert!(rendered.contains("Locale: uk\\u{1b}[2J\n"), "{rendered}");
        // The message and the file name stay on their lines.
        assert!(
            rendered.contains(
                "error[untranslated]: key `welcome` is untranslated\\u{a}error[forged]: \\u{1b}[31m\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("  file: uk/evil\\u{1b}[2J\\u{a}name.ftl:1\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  code: code/\\u{1b}[1mapp.py:2:3\n"),
            "{rendered}"
        );
        // A translation of several lines keeps its line breaks, and nothing else.
        assert!(
            rendered
                .contains("  suggestion[en]: welcome = Hello \\u{1b}[31mRED\nsecond line\\u{7}\n"),
            "{rendered}"
        );
        assert!(rendered.contains("na\\u{1b}me"), "{rendered}");
    }

    #[test]
    fn test_render_github_escapes_control_characters_from_the_project() {
        let rendered =
            render_check_github(&hostile(), &PathBuf::from("locales"), &PathBuf::from("."));

        assert!(
            !rendered.contains(|c: char| c.is_control() && c != '\n'),
            "{rendered:?}"
        );
        // One workflow command and the summary line: nothing in the report starts another.
        assert_eq!(rendered.lines().count(), 2, "{rendered}");
        assert!(
            rendered.contains("file=locales/uk/evil\\u{1b}[2J%0Aname.ftl,line=1"),
            "{rendered}"
        );
    }

    #[test]
    fn test_render_check_json() {
        let rendered = render_check_json(&result());

        assert!(rendered.contains(r#""ok": false"#));
        assert!(rendered.contains(r#""kind": "untranslated""#));
        assert!(rendered.contains(r#""path": "locales/uk/_default.ftl""#));
        assert!(rendered.contains(r#""value": "Welcome""#));
        assert!(rendered.contains(r#""checks""#));
    }

    /// The diagnostic `CodeExtractionError::into_diagnostic` builds for a conflict between two
    /// call sites: both sites in the message, the first one as `code_location`.
    fn two_site_conflict() -> CheckResult {
        let sites = ["code/app.py:1:1", "code/other.py:3:5"];
        CheckResult {
            checked_kinds: vec![DiagnosticKind::Missing],
            diagnostics: vec![Diagnostic {
                severity: Severity::Error,
                kind: DiagnosticKind::Extraction,
                locale: None,
                key: Some("conflict".to_string()),
                ftl_location: None,
                code_location: Some(SourceLocation {
                    path: PathBuf::from("code/app.py"),
                    line: Some(1),
                    column: Some(1),
                }),
                message: format!(
                    "Fluent key conflict has different paths: a.ftl and b.ftl ({}, {})",
                    sites[0], sites[1]
                ),
                suggestions: Vec::new(),
                missing_kwargs: Vec::new(),
                unused_kwargs: Vec::new(),
            }],
        }
    }

    #[test]
    fn test_render_terminal_prints_each_call_site_of_a_conflict_once() {
        let rendered = render_check_terminal(&two_site_conflict());

        assert_eq!(rendered.matches("code/app.py:1:1").count(), 1, "{rendered}");
        assert_eq!(
            rendered.matches("code/other.py:3:5").count(),
            1,
            "{rendered}"
        );
        assert!(!rendered.contains("  code: "), "{rendered}");
        assert!(rendered.contains("error[extraction]: Fluent key conflict"));
    }

    #[test]
    fn test_render_terminal_keeps_the_code_line_for_a_single_site() {
        let mut result = two_site_conflict();
        result.diagnostics[0].message = "Failed to parse Python file: unexpected EOF".to_string();

        let rendered = render_check_terminal(&result);

        assert!(rendered.contains("  code: code/app.py:1:1\n"), "{rendered}");
    }

    #[test]
    fn test_render_json_keeps_the_sites_in_the_message_and_the_first_as_code_location() {
        let rendered = render_check_json(&two_site_conflict());

        assert!(
            rendered.contains(
                r#""message": "Fluent key conflict has different paths: a.ftl and b.ftl (code/app.py:1:1, code/other.py:3:5)""#
            ),
            "{rendered}"
        );
        assert!(rendered.contains(r#""path": "code/app.py""#), "{rendered}");
        assert_eq!(rendered.matches(r#""code_location": {"#).count(), 1);
    }

    #[test]
    fn test_render_github_annotations() {
        let mut result = mixed();
        result.diagnostics[0].ftl_location = Some(SourceLocation {
            path: PathBuf::from("uk").join("a,b.ftl"),
            line: Some(3),
            column: None,
        });
        // A diagnostic without a location has no `file=`. `missing` has no line in the `.ftl`
        // file, so the code line is used.
        result.diagnostics[2].ftl_location = Some(SourceLocation {
            path: PathBuf::from("uk/_default.ftl"),
            line: None,
            column: None,
        });
        result.diagnostics[2].code_location = Some(SourceLocation {
            path: PathBuf::from("/repo/app/main.py"),
            line: Some(7),
            column: Some(5),
        });
        result.diagnostics[2].message = "100% broken\nsecond line".to_string();
        result.diagnostics[2].missing_kwargs = vec!["name".to_string()];

        let rendered = render_check_github(
            &result,
            &PathBuf::from("/repo/locales"),
            &PathBuf::from("/repo"),
        );
        let lines = rendered.lines().collect::<Vec<_>>();

        assert_eq!(
            lines[0],
            "::warning file=locales/uk/a%2Cb.ftl,line=3,title=ftl check%3A stale::stale problem with `old`"
        );
        assert_eq!(
            lines[1],
            "::warning title=ftl check%3A stale::stale problem with `older`"
        );
        assert_eq!(
            lines[2],
            "::error file=app/main.py,line=7,col=5,title=ftl check%3A missing::100%25 broken%0Asecond line%0Amissing in code: name"
        );
        assert_eq!(lines[3], "FTL check: 1 errors, 2 warnings");
    }

    #[test]
    fn test_render_variables_labels() {
        let mut result = warnings_only();
        result.diagnostics[0].kind = DiagnosticKind::Variables;
        result.diagnostics[0].missing_kwargs = vec!["name".to_string()];
        result.diagnostics[0].unused_kwargs = vec!["extra".to_string()];

        let rendered = render_check_terminal(&result);

        assert!(
            rendered.contains("  missing variables: name\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  extra variables: extra\n"),
            "{rendered}"
        );
    }

    #[test]
    fn test_has_failing_diagnostics() {
        assert!(has_failing_diagnostics(&result(), &[Severity::Error]));
        assert!(has_failing_diagnostics(&result(), &[Severity::Warn]));
        assert!(!has_failing_diagnostics(&result(), &[]));
    }

    fn diagnostic(kind: DiagnosticKind, key: &str) -> Diagnostic {
        Diagnostic {
            severity: kind.default_severity(),
            kind,
            locale: Some("uk".to_string()),
            key: Some(key.to_string()),
            ftl_location: None,
            code_location: None,
            message: format!("{} problem with `{key}`", kind.as_str()),
            suggestions: Vec::new(),
            missing_kwargs: Vec::new(),
            unused_kwargs: Vec::new(),
        }
    }

    fn warnings_only() -> CheckResult {
        CheckResult {
            checked_kinds: vec![DiagnosticKind::Stale, DiagnosticKind::Missing],
            diagnostics: vec![
                diagnostic(DiagnosticKind::Stale, "old"),
                diagnostic(DiagnosticKind::Stale, "older"),
            ],
        }
    }

    fn mixed() -> CheckResult {
        let mut result = warnings_only();
        result
            .diagnostics
            .push(diagnostic(DiagnosticKind::Missing, "hello"));
        result
    }

    #[test]
    fn test_fail_on_distinguishes_warnings_from_errors() {
        assert!(!has_failing_diagnostics(
            &warnings_only(),
            &[Severity::Error]
        ));
        assert!(has_failing_diagnostics(&warnings_only(), &[Severity::Warn]));

        assert!(has_failing_diagnostics(&mixed(), &[Severity::Error]));
        assert!(has_failing_diagnostics(&mixed(), &[Severity::Warn]));
    }

    #[test]
    fn test_render_terminal_warnings_only_passes_with_warnings() {
        let rendered = render_check_terminal(&warnings_only());

        assert!(rendered.starts_with("FTL check passed with warnings: 2 problems"));
        assert!(rendered.contains("warn[stale]"));
        assert!(!rendered.contains("error["));
        assert!(rendered.contains("- Errors: 0"));
        assert!(rendered.contains("- Warnings: 2"));
        assert!(rendered.contains("stale: failed (0 errors, 2 warnings)"));
        assert!(rendered.contains("missing: passed"));
    }

    #[test]
    fn test_render_terminal_mixed_severities_fails() {
        let rendered = render_check_terminal(&mixed());

        assert!(rendered.starts_with("FTL check failed: 3 problems"));
        assert!(rendered.contains("warn[stale]"));
        assert!(rendered.contains("error[missing]"));
        assert!(rendered.contains("- Errors: 1"));
        assert!(rendered.contains("- Warnings: 2"));
    }

    #[test]
    fn test_render_json_reports_severity_and_ok_from_errors_only() {
        let rendered = render_check_json(&warnings_only());
        assert!(rendered.contains(r#""ok": true"#));
        assert!(rendered.contains(r#""severity": "warn""#));
        assert!(rendered.contains(r#""warnings": 2"#));

        let rendered = render_check_json(&mixed());
        assert!(rendered.contains(r#""ok": false"#));
        assert!(rendered.contains(r#""severity": "error""#));
    }

    #[test]
    fn test_render_terminal_with_nothing_checked() {
        let empty = CheckResult {
            checked_kinds: Vec::new(),
            diagnostics: Vec::new(),
        };

        assert_eq!(
            render_check_terminal(&empty),
            "FTL check passed: no problems found."
        );
    }

    #[test]
    fn test_render_terminal_prints_a_code_location_without_a_line() {
        let mut result = result();
        result.diagnostics[0].code_location = Some(SourceLocation {
            path: PathBuf::from("code/app.py"),
            line: None,
            column: None,
        });

        let rendered = render_check_terminal(&result);

        assert!(rendered.contains("  code: code/app.py\n"), "{rendered}");
    }

    #[test]
    fn test_source_location_display() {
        let location = |line, column| SourceLocation {
            path: PathBuf::from("a.ftl"),
            line,
            column,
        };

        assert_eq!(location(None, None).to_string(), "a.ftl");
        assert_eq!(location(Some(3), None).to_string(), "a.ftl:3");
        assert_eq!(location(Some(3), Some(7)).to_string(), "a.ftl:3:7");
    }
}
