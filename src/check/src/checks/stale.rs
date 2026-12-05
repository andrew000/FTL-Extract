use crate::checks::run_code_aware_check;
use crate::parser::CheckLocaleCache;
use crate::types::{CheckStaleConfig, CheckStaleResult, StaleKey};
use anyhow::Result;
use common::{FastHashMap, FastHashSet, IgnoreMarker};
use extractor::ftl::diagnostics::{ExtractedCode, KeyPattern};
use fluent_syntax::ast::{Entry, Expression, InlineExpression, Pattern, PatternElement};
use std::path::Path;

pub fn check_stale(config: CheckStaleConfig) -> Result<CheckStaleResult> {
    run_code_aware_check(config, check_stale_with_cache)
}

pub fn check_stale_with_cache(
    cache: &CheckLocaleCache,
    extracted: &ExtractedCode,
) -> Result<CheckStaleResult> {
    // Borrowed, so a lookup needs no copy of the name or the path.
    let used_keys = UsedKeys {
        named: extracted
            .keys
            .iter()
            .map(|key| (key.key.as_str(), key.ftl_path.as_path()))
            .collect(),
        patterns: &extracted.patterns,
    };

    let mut stale_keys = Vec::new();
    for locale in cache.checked_locales() {
        let files = cache.message_files(locale)?;
        let referenced_messages = live_referenced_messages(cache, locale, &used_keys);

        for file in files {
            for entry in file.messages() {
                if entry.ignored.ignores("stale")
                    || used_keys.contains(&entry.key, &file.relative_to_locale)
                    || referenced_messages.contains(entry.key.as_str())
                {
                    continue;
                }

                stale_keys.push(StaleKey {
                    locale: locale.clone(),
                    file_path: entry
                        .file_path
                        .strip_prefix(cache.locales_path())
                        .unwrap_or(&entry.file_path)
                        .to_path_buf(),
                    line: entry.line,
                    key: entry.key.clone(),
                });
            }
        }
    }

    stale_keys.sort_by(|a, b| {
        a.locale
            .cmp(&b.locale)
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.key.cmp(&b.key))
    });

    Ok(CheckStaleResult {
        checked_locales: cache.checked_locales().to_vec(),
        stale_keys,
        extraction_errors: Vec::new(),
    })
}

/// The keys the code uses: those it names, by key and `.ftl` file, and those its f-string keys
/// may build.
struct UsedKeys<'a> {
    named: FastHashSet<(&'a str, &'a Path)>,
    patterns: &'a [KeyPattern],
}

impl UsedKeys<'_> {
    fn contains(&self, key: &str, ftl_path: &Path) -> bool {
        self.named.contains(&(key, ftl_path))
            || self
                .patterns
                .iter()
                .any(|pattern| pattern.matches(key, ftl_path))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReferenceNode<'a> {
    Message(&'a str),
    Term(&'a str),
}

/// The messages reachable through references from a message the code uses or one that opted
/// out of the stale check. Names are borrowed from the parsed files, and only entries that
/// reference something get an edge list, which most messages do not.
fn live_referenced_messages<'a>(
    cache: &'a CheckLocaleCache,
    locale: &str,
    used_keys: &UsedKeys<'_>,
) -> FastHashSet<&'a str> {
    let mut graph: FastHashMap<ReferenceNode<'a>, Vec<ReferenceNode<'a>>> = FastHashMap::default();
    let mut roots = Vec::new();
    let mut references = Vec::new();

    for file in cache.files(locale) {
        for located in &file.entries {
            let node = match &located.entry {
                Entry::Message(message) => {
                    let node = ReferenceNode::Message(message.id.name.as_str());
                    // Messages ignored for `stale` count as used, so what they reference stays live.
                    if used_keys.contains(&message.id.name, &file.relative_to_locale)
                        || IgnoreMarker::parse(message.comment.as_ref())
                            .is_some_and(|marker| marker.ignores("stale"))
                    {
                        roots.push(node);
                    }
                    if let Some(pattern) = &message.value {
                        collect_pattern_references(pattern, &mut references);
                    }
                    for attribute in &message.attributes {
                        collect_pattern_references(&attribute.value, &mut references);
                    }
                    node
                }
                Entry::Term(term) => {
                    collect_pattern_references(&term.value, &mut references);
                    for attribute in &term.attributes {
                        collect_pattern_references(&attribute.value, &mut references);
                    }
                    ReferenceNode::Term(term.id.name.as_str())
                }
                _ => continue,
            };
            if !references.is_empty() {
                graph.entry(node).or_default().append(&mut references);
            }
        }
    }

    let mut seen = roots.iter().copied().collect::<FastHashSet<_>>();
    let mut stack = roots;
    let mut referenced_messages = FastHashSet::default();

    while let Some(node) = stack.pop() {
        let Some(references) = graph.get(&node) else {
            continue;
        };

        for &reference in references {
            if let ReferenceNode::Message(message) = reference {
                referenced_messages.insert(message);
            }
            if seen.insert(reference) {
                stack.push(reference);
            }
        }
    }

    referenced_messages
}

fn collect_pattern_references<'a>(
    pattern: &'a Pattern<String>,
    references: &mut Vec<ReferenceNode<'a>>,
) {
    for element in &pattern.elements {
        if let PatternElement::Placeable { expression } = element {
            collect_expression_references(expression, references);
        }
    }
}

fn collect_expression_references<'a>(
    expression: &'a Expression<String>,
    references: &mut Vec<ReferenceNode<'a>>,
) {
    match expression {
        Expression::Inline(inline) => collect_inline_references(inline, references),
        Expression::Select { selector, variants } => {
            collect_inline_references(selector, references);
            for variant in variants {
                collect_pattern_references(&variant.value, references);
            }
        }
    }
}

fn collect_inline_references<'a>(
    inline: &'a InlineExpression<String>,
    references: &mut Vec<ReferenceNode<'a>>,
) {
    match inline {
        InlineExpression::MessageReference { id, .. } => {
            references.push(ReferenceNode::Message(id.name.as_str()));
        }
        InlineExpression::TermReference { id, arguments, .. } => {
            references.push(ReferenceNode::Term(id.name.as_str()));
            if let Some(arguments) = arguments {
                for positional in &arguments.positional {
                    collect_inline_references(positional, references);
                }
                for named in &arguments.named {
                    collect_inline_references(&named.value, references);
                }
            }
        }
        InlineExpression::Placeable { expression } => {
            collect_expression_references(expression, references);
        }
        InlineExpression::FunctionReference { arguments, .. } => {
            for positional in &arguments.positional {
                collect_inline_references(positional, references);
            }
            for named in &arguments.named {
                collect_inline_references(&named.value, references);
            }
        }
        InlineExpression::StringLiteral { .. }
        | InlineExpression::NumberLiteral { .. }
        | InlineExpression::VariableReference { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use extractor::ftl::consts::{
        DEFAULT_EXCLUDE_DIRS, DEFAULT_FTL_FILENAME, DEFAULT_I18N_KEYS, DEFAULT_IGNORE_ATTRIBUTES,
        DEFAULT_IGNORE_KWARGS,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn config(temp: &TempDir, locales: Vec<String>) -> CheckStaleConfig {
        CheckStaleConfig {
            locales_path: temp.path().join("locales"),
            code_path: temp.path().join("code"),
            locales,
            i18n_keys: DEFAULT_I18N_KEYS.clone(),
            i18n_keys_prefix: FastHashSet::default(),
            exclude_dirs: DEFAULT_EXCLUDE_DIRS.clone(),
            ignore_attributes: DEFAULT_IGNORE_ATTRIBUTES.clone(),
            ignore_kwargs: DEFAULT_IGNORE_KWARGS.clone(),
            default_ftl_file: PathBuf::from(DEFAULT_FTL_FILENAME),
            cache: false,
            cache_path: None,
            clear_cache: false,
        }
    }

    #[test]
    fn test_check_stale_accepts_keys_an_f_string_may_build_in_its_file() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            "i18n.get(f\"status-{kind}\")\n",
        );
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "status-ok = OK, { brand }\nbrand = Brand\nold = Old\n",
        );
        write(
            &temp.path().join("locales/uk/pages/main.ftl"),
            "status-other = Other\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        // `brand` is referenced by a matching message; `status-other` is in another file.
        let stale = result
            .stale_keys
            .iter()
            .map(|key| key.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(stale, ["old", "status-other"]);
    }

    #[test]
    fn test_check_stale_reports_unused_locale_key() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\nold = Old\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.stale_keys.len(), 1);
        assert_eq!(result.stale_keys[0].key, "old");
        assert_eq!(
            result.stale_keys[0].file_path,
            PathBuf::from("uk").join("_default.ftl")
        );
        assert_eq!(result.stale_keys[0].line, Some(2));
    }

    #[test]
    fn test_check_stale_accepts_used_key_in_expected_file() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("hello", _path="nested.ftl")"#,
        );
        write(
            &temp.path().join("locales/uk/nested.ftl"),
            "hello = Hello\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert!(result.stale_keys.is_empty());
        assert!(result.extraction_errors.is_empty());
    }

    #[test]
    fn test_check_stale_checks_expected_path() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("hello", _path="nested.ftl")"#,
        );
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.stale_keys.len(), 1);
        assert_eq!(result.stale_keys[0].key, "hello");
        assert_eq!(
            result.stale_keys[0].file_path,
            PathBuf::from("uk").join("_default.ftl")
        );
    }

    #[test]
    fn test_check_stale_keeps_referenced_message() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("welcome")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "welcome = { title }\ntitle = Welcome\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert!(result.stale_keys.is_empty());
    }

    #[test]
    fn test_check_stale_keeps_message_referenced_from_term_argument() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("welcome")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "-brand = { $label }\nwelcome = { -brand(label: child) }\nchild = Child\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert!(result.stale_keys.is_empty());
    }

    #[test]
    fn test_check_stale_keeps_messages_referenced_from_nested_places() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("welcome")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            concat!(
                "welcome = { $n ->\n",
                "       *[other] { from-variant }\n",
                "    } { NUMBER(from-function, style: from-named) } { { from-placeable } }\n",
                "    { -brand } { -brand(from-term-positional) }\n",
                "    .title = { from-attribute }\n",
                "-brand = Brand\n",
                "    .short = { from-term-attribute }\n",
                "from-variant = V\n",
                "from-function = F\n",
                "from-named = N\n",
                "from-term-positional = TP\n",
                "from-placeable = P\n",
                "from-attribute = A\n",
                "from-term-attribute = T\n",
                "unused = U\n",
            ),
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();
        let stale_keys = result
            .stale_keys
            .iter()
            .map(|item| item.key.as_str())
            .collect::<Vec<_>>();

        assert_eq!(stale_keys, vec!["unused"]);
    }

    #[test]
    fn test_check_stale_reports_messages_referenced_only_by_stale_messages() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("used")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "used = Used\norphan = { child }\nchild = Child\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();
        let stale_keys = result
            .stale_keys
            .iter()
            .map(|item| item.key.as_str())
            .collect::<Vec<_>>();

        assert_eq!(stale_keys, vec!["orphan", "child"]);
    }

    #[test]
    fn test_check_stale_reports_extraction_conflicts() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("hello", _path="one.ftl")
i18n.get("hello", _path="two.ftl")
"#,
        );
        write(&temp.path().join("locales/uk/one.ftl"), "hello = Hello\n");

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.extraction_errors.len(), 1);
        assert_eq!(result.extraction_errors[0].key.as_deref(), Some("hello"));
    }

    #[test]
    fn test_check_stale_skips_messages_with_ignore_marker() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\n# ftl-extract: ignore stale\ndynamic = Built at runtime\n# ftl-extract: ignore untranslated\nold = Old\n# ftl-extract: ignore all\nother = Other\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        let keys = result
            .stale_keys
            .iter()
            .map(|key| key.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(keys, vec!["old"]);
    }

    #[test]
    fn test_check_stale_keeps_messages_referenced_by_ignored_message() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\n# ftl-extract: ignore stale\ndynamic = { part } and { -brand }\npart = Part\n-brand = Brand\nunused = Unused\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        let keys = result
            .stale_keys
            .iter()
            .map(|key| key.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(keys, vec!["unused"]);
    }

    #[test]
    fn test_double_star_kwargs_do_not_affect_the_stale_check() {
        // `welcome` is called with `**data`: it still counts as used, and `unused` is still
        // reported.
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("welcome", **data)"#,
        );
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "welcome = Welcome, { $name }!\nunused = Unused\n",
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.stale_keys.len(), 1);
        assert_eq!(result.stale_keys[0].key, "unused");
    }

    #[test]
    fn test_check_stale_skips_comments_and_references_to_missing_messages() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("welcome")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            concat!(
                "### Resource comment\n",
                "\n",
                "## Group comment\n",
                "\n",
                "# Standalone comment\n",
                "\n",
                "welcome = { not-defined-anywhere }\n",
                "unused = U\n",
            ),
        );

        let result = check_stale(config(&temp, vec!["uk".to_string()])).unwrap();
        let stale_keys = result
            .stale_keys
            .iter()
            .map(|item| item.key.as_str())
            .collect::<Vec<_>>();

        assert_eq!(stale_keys, vec!["unused"]);
    }
}
