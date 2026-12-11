use common::terminal_safe;
use std::fmt;
use std::path::PathBuf;

/// Ordered by path, then line, then column, so conflicts can list their call sites in a
/// stable order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CodeLocation {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for CodeLocation {
    /// `path:line:column`. The path is a file name from the project, so a control character
    /// in it is written as `\u{…}` instead of reaching the terminal.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            terminal_safe(&self.path.display().to_string()),
            self.line,
            self.column
        )
    }
}

/// A key the code builds at run time with an f-string, such as `i18n.get(f"status-{kind}")`:
/// the literal text with a `*` for each placeholder (`status-*`). The stored messages it
/// matches in its `.ftl` file count as used, like a key the code names.
///
/// Ordered by pattern, then file, then call site.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyPattern {
    pub pattern: String,
    /// The `.ftl` file, relative to the locale directory, like a key's `_path`.
    pub ftl_path: PathBuf,
    pub code_location: CodeLocation,
}

impl KeyPattern {
    /// Whether the message `key` stored in `ftl_path` is one this pattern may build.
    pub fn matches(&self, key: &str, ftl_path: &std::path::Path) -> bool {
        self.ftl_path == ftl_path && pattern_matches(&self.pattern, key)
    }
}

/// Whether `key` matches `pattern`, where each `*` stands for any text, empty included. A key
/// cannot contain `*`, so every `*` in a pattern is a placeholder.
pub fn pattern_matches(pattern: &str, key: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = key.strip_prefix(first) else {
        return false;
    };
    let Some(mut last) = parts.next() else {
        // No `*`: the whole key must be the pattern.
        return rest.is_empty();
    };
    // Every part but the last is found as early as possible; the last must end the key.
    for part in parts {
        let Some(found) = rest.find(last) else {
            return false;
        };
        rest = &rest[found + last.len()..];
        last = part;
    }
    rest.ends_with(last)
}

/// Sorts `patterns` and keeps one per pattern and file: the first call site.
pub(crate) fn dedup_patterns(patterns: &mut Vec<KeyPattern>) {
    patterns.sort();
    patterns.dedup_by(|later, first| {
        later.pattern == first.pattern && later.ftl_path == first.ftl_path
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtractionDiagnosticKind {
    /// The same key is used with different `_path=` values.
    KeyPathConflict,
    /// The same key is used with different keyword arguments.
    KeyMessageConflict,
    /// A `_path=` that does not name a `.ftl` file inside the locale directory (CWE-22).
    InvalidPath,
    /// A key that is not a Fluent identifier, so it cannot be written to a `.ftl` file as it is.
    InvalidKey,
    /// A keyword argument that is not a Fluent identifier, so it cannot be a `{ $variable }`.
    InvalidKwarg,
    /// A Python file could not be parsed.
    ParseError,
    /// A Python file could not be opened or mapped into memory.
    ReadError,
    /// A Python file is not valid UTF-8.
    InvalidUtf8,
}

impl ExtractionDiagnosticKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KeyPathConflict => "key-path-conflict",
            Self::KeyMessageConflict => "key-message-conflict",
            Self::InvalidPath => "invalid-path",
            Self::InvalidKey => "invalid-key",
            Self::InvalidKwarg => "invalid-kwarg",
            Self::ParseError => "parse-error",
            Self::ReadError => "read-error",
            Self::InvalidUtf8 => "invalid-utf8",
        }
    }

    /// Diagnostics about a whole file that could not be processed, as opposed to
    /// conflicts between otherwise valid keys.
    pub fn is_file_error(self) -> bool {
        matches!(self, Self::ParseError | Self::ReadError | Self::InvalidUtf8)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractionDiagnostic {
    pub kind: ExtractionDiagnosticKind,
    /// The Fluent key the diagnostic is about. `None` for file-level errors.
    pub key: Option<String>,
    pub message: String,
    pub locations: Vec<CodeLocation>,
}

impl ExtractionDiagnostic {
    pub fn is_file_error(&self) -> bool {
        self.kind.is_file_error()
    }
}

impl fmt::Display for ExtractionDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind.as_str(), self.message)?;
        if !self.locations.is_empty() {
            let locations = self
                .locations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            write!(f, " ({locations})")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedFluentKey {
    pub key: String,
    pub ftl_path: PathBuf,
    pub code_location: Option<CodeLocation>,
    pub kwargs: Vec<String>,
    /// The first call site that passed `**kwargs`, if any. The key's variables cannot be
    /// verified then, and the `kwargs` check skips it.
    pub kwargs_unknown: Option<CodeLocation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedCode {
    pub keys: Vec<ExtractedFluentKey>,
    /// Keys built with f-strings, sorted, one per pattern and file.
    pub patterns: Vec<KeyPattern>,
    pub diagnostics: Vec<ExtractionDiagnostic>,
    pub py_files_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_matches() {
        let cases = [
            ("status-*", "status-ok", true),
            ("status-*", "status-", true),
            ("status-*", "status", false),
            ("status-*", "other-ok", false),
            ("menu-*-title", "menu-main-title", true),
            ("menu-*-title", "menu--title", true),
            ("menu-*-title", "menu-main-titles", false),
            ("menu-*-title", "menu-title", false),
            ("a-*-b-*-c", "a-x-b-y-c", true),
            ("a-*-b-*-c", "a-x-b-c", false),
            ("a-*-b-*", "a-1-b-2-b-3", true),
            ("x-*-x", "x-x", false),
            ("plain", "plain", true),
            ("plain", "plains", false),
        ];
        for (pattern, key, expected) in cases {
            assert_eq!(pattern_matches(pattern, key), expected, "{pattern} {key}");
        }
    }

    #[test]
    fn test_key_pattern_matches_only_in_its_file() {
        let pattern = KeyPattern {
            pattern: "status-*".to_string(),
            ftl_path: PathBuf::from("_default.ftl"),
            code_location: CodeLocation {
                path: PathBuf::from("app.py"),
                line: 1,
                column: 1,
            },
        };
        assert!(pattern.matches("status-ok", std::path::Path::new("_default.ftl")));
        assert!(!pattern.matches("status-ok", std::path::Path::new("pages/main.ftl")));
    }

    #[test]
    fn test_diagnostic_display_includes_kind_and_locations() {
        let diagnostic = ExtractionDiagnostic {
            kind: ExtractionDiagnosticKind::ParseError,
            key: None,
            message: "Failed to parse Python file: unexpected EOF".to_string(),
            locations: vec![CodeLocation {
                path: PathBuf::from("app.py"),
                line: 3,
                column: 7,
            }],
        };

        assert_eq!(
            diagnostic.to_string(),
            "[parse-error] Failed to parse Python file: unexpected EOF (app.py:3:7)"
        );
        assert!(diagnostic.is_file_error());
    }

    #[test]
    fn test_location_display_escapes_control_characters_in_the_path() {
        let location = CodeLocation {
            path: PathBuf::from("app/\u{1b}[2J\u{1b}[31mx.py"),
            line: 1,
            column: 2,
        };
        assert_eq!(location.to_string(), "app/\\u{1b}[2J\\u{1b}[31mx.py:1:2");
    }

    #[test]
    fn test_conflicts_are_not_file_errors() {
        for kind in [
            ExtractionDiagnosticKind::KeyPathConflict,
            ExtractionDiagnosticKind::KeyMessageConflict,
            ExtractionDiagnosticKind::InvalidPath,
            ExtractionDiagnosticKind::InvalidKey,
            ExtractionDiagnosticKind::InvalidKwarg,
        ] {
            assert!(!kind.is_file_error(), "{}", kind.as_str());
        }
        for kind in [
            ExtractionDiagnosticKind::ParseError,
            ExtractionDiagnosticKind::ReadError,
            ExtractionDiagnosticKind::InvalidUtf8,
        ] {
            assert!(kind.is_file_error(), "{}", kind.as_str());
        }
    }

    #[test]
    fn test_kind_names_and_a_diagnostic_without_locations() {
        let names = [
            ExtractionDiagnosticKind::KeyPathConflict,
            ExtractionDiagnosticKind::KeyMessageConflict,
            ExtractionDiagnosticKind::InvalidPath,
            ExtractionDiagnosticKind::InvalidKey,
            ExtractionDiagnosticKind::InvalidKwarg,
            ExtractionDiagnosticKind::ParseError,
            ExtractionDiagnosticKind::ReadError,
            ExtractionDiagnosticKind::InvalidUtf8,
        ]
        .map(ExtractionDiagnosticKind::as_str);
        assert_eq!(
            names,
            [
                "key-path-conflict",
                "key-message-conflict",
                "invalid-path",
                "invalid-key",
                "invalid-kwarg",
                "parse-error",
                "read-error",
                "invalid-utf8"
            ]
        );

        let diagnostic = ExtractionDiagnostic {
            kind: ExtractionDiagnosticKind::ReadError,
            key: None,
            message: "Failed to read Python file: denied".to_string(),
            locations: Vec::new(),
        };
        assert_eq!(
            diagnostic.to_string(),
            "[read-error] Failed to read Python file: denied"
        );
    }
}
