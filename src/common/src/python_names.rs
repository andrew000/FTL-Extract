//! Which names Python accepts, for the code `ftl` writes: the attribute calls of `ftl rename`
//! and the methods and parameters of `ftl stub`.

/// The reserved words of Python, none of which can name a method, a parameter or an attribute.
/// Soft keywords such as `match` and `type` can, and are not listed.
pub const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Whether `name` is one of the [`PYTHON_KEYWORDS`].
pub fn is_python_keyword(name: &str) -> bool {
    PYTHON_KEYWORDS.contains(&name)
}

/// Whether `name` can be written in Python as a name: `[A-Za-z_][A-Za-z0-9_]*` that is not a
/// keyword. Fluent identifiers are ASCII, so the other letters Python allows never come up.
pub fn is_python_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !is_python_keyword(name)
}

#[cfg(test)]
mod tests {
    use super::{is_python_identifier, is_python_keyword};

    #[test]
    fn names_python_accepts() {
        for name in ["a", "hello", "user_name", "_private", "x1", "match", "type"] {
            assert!(is_python_identifier(name), "{name}");
        }
    }

    #[test]
    fn names_python_refuses() {
        for name in [
            "",
            "404",
            "1st",
            "user-name",
            "a b",
            "a.b",
            "привіт",
            "class",
            "from",
            "import",
            "None",
        ] {
            assert!(!is_python_identifier(name), "{name:?}");
        }
        assert!(is_python_keyword("lambda"));
        assert!(!is_python_keyword("Lambda"));
    }
}
