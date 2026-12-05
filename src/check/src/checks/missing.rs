use crate::checks::run_code_aware_check;
use crate::parser::CheckLocaleCache;
use crate::types::{CheckMissingConfig, CheckMissingResult, MissingKey, UnmatchedPattern};
use anyhow::Result;
use common::FastHashSet;
use extractor::ftl::diagnostics::ExtractedCode;
use std::path::{Path, PathBuf};

pub fn check_missing(config: CheckMissingConfig) -> Result<CheckMissingResult> {
    run_code_aware_check(config, check_missing_with_cache)
}

pub fn check_missing_with_cache(
    cache: &CheckLocaleCache,
    extracted: &ExtractedCode,
) -> Result<CheckMissingResult> {
    let mut missing_keys = Vec::new();
    let mut unmatched_patterns = Vec::new();
    for locale in cache.checked_locales() {
        let existing = existing_locale_keys(cache, locale)?;
        for code_key in &extracted.keys {
            if !existing.contains(&(code_key.key.as_str(), code_key.ftl_path.as_path())) {
                missing_keys.push(MissingKey {
                    locale: locale.clone(),
                    key: code_key.key.clone(),
                    expected_file_path: PathBuf::from(locale).join(&code_key.ftl_path),
                    code_location: code_key.code_location.clone().map(Into::into),
                });
            }
        }
        for pattern in &extracted.patterns {
            if !existing
                .iter()
                .any(|(key, ftl_path)| pattern.matches(key, ftl_path))
            {
                unmatched_patterns.push(UnmatchedPattern {
                    locale: locale.clone(),
                    pattern: pattern.pattern.clone(),
                    expected_file_path: PathBuf::from(locale).join(&pattern.ftl_path),
                    code_location: pattern.code_location.clone().into(),
                });
            }
        }
    }

    Ok(CheckMissingResult {
        checked_locales: cache.checked_locales().to_vec(),
        missing_keys,
        unmatched_patterns,
        extraction_errors: Vec::new(),
    })
}

/// The messages of `locale` by name and file relative to the locale, borrowed from the cache.
fn existing_locale_keys<'a>(
    cache: &'a CheckLocaleCache,
    locale: &str,
) -> Result<FastHashSet<(&'a str, &'a Path)>> {
    Ok(cache
        .message_files(locale)?
        .into_iter()
        .flat_map(|file| {
            file.messages()
                .iter()
                .map(|entry| (entry.key.as_str(), file.relative_to_locale.as_path()))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use extractor::ftl::consts::{
        DEFAULT_EXCLUDE_DIRS, DEFAULT_FTL_FILENAME, DEFAULT_I18N_KEYS, DEFAULT_IGNORE_ATTRIBUTES,
        DEFAULT_IGNORE_KWARGS,
    };
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn config(temp: &TempDir, locales: Vec<String>) -> CheckMissingConfig {
        CheckMissingConfig {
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
    fn test_check_missing_reports_missing_code_key() {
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

        let result = check_missing(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.missing_keys.len(), 1);
        assert_eq!(result.missing_keys[0].locale, "uk");
        assert_eq!(result.missing_keys[0].key, "hello");
        assert_eq!(
            result.missing_keys[0].expected_file_path,
            PathBuf::from("uk").join("_default.ftl")
        );
        assert_eq!(
            result.missing_keys[0].code_location.as_ref().unwrap().line,
            Some(2)
        );
    }

    #[test]
    fn test_check_missing_warns_about_an_f_string_key_that_matches_nothing() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            "i18n.get(f\"status-{kind}\")\n\ni18n.get(f\"menu-{name}\", _path=\"pages/main.ftl\")\n",
        );
        // `en` has both; `uk` has `menu-main` only in the wrong file and no `status-*` at all.
        write(
            &temp.path().join("locales/en/_default.ftl"),
            "status-ok = OK\n",
        );
        write(
            &temp.path().join("locales/en/pages/main.ftl"),
            "menu-main = Main\n",
        );
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "# status-ok = OK\nmenu-main = Main\n",
        );

        let result =
            check_missing(config(&temp, vec!["en".to_string(), "uk".to_string()])).unwrap();

        assert!(result.missing_keys.is_empty());
        let mut unmatched = result
            .unmatched_patterns
            .iter()
            .map(|item| {
                (
                    item.locale.as_str(),
                    item.pattern.as_str(),
                    item.expected_file_path.clone(),
                    item.code_location.line,
                )
            })
            .collect::<Vec<_>>();
        unmatched.sort();
        assert_eq!(
            unmatched,
            [
                (
                    "uk",
                    "menu-*",
                    PathBuf::from("uk").join("pages/main.ftl"),
                    Some(3)
                ),
                (
                    "uk",
                    "status-*",
                    PathBuf::from("uk").join("_default.ftl"),
                    Some(1)
                ),
            ]
        );

        let check = crate::types::CheckResult::from(result);
        assert_eq!(check.diagnostics.len(), 2);
        for diagnostic in &check.diagnostics {
            assert_eq!(diagnostic.kind, crate::types::DiagnosticKind::Missing);
            assert_eq!(diagnostic.severity, crate::types::Severity::Warn);
            assert!(
                diagnostic
                    .message
                    .contains("matches no message in locale `uk`"),
                "{}",
                diagnostic.message
            );
        }
    }

    #[test]
    fn test_check_missing_accepts_existing_key_in_expected_file() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\n",
        );

        let result = check_missing(config(&temp, vec!["uk".to_string()])).unwrap();

        assert!(result.missing_keys.is_empty());
        assert!(result.extraction_errors.is_empty());
    }

    #[test]
    fn test_check_missing_checks_expected_path() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("hello", _path="nested.ftl")"#,
        );
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\n",
        );

        let result = check_missing(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.missing_keys.len(), 1);
        assert_eq!(
            result.missing_keys[0].expected_file_path,
            PathBuf::from("uk").join("nested.ftl")
        );
    }

    #[test]
    fn test_check_missing_reports_extraction_conflicts() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("hello", _path="one.ftl")
i18n.get("hello", _path="two.ftl")
"#,
        );
        write(&temp.path().join("locales/uk/one.ftl"), "hello = Hello\n");

        let result = check_missing(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.extraction_errors.len(), 1);
        assert_eq!(result.extraction_errors[0].key.as_deref(), Some("hello"));
        assert_eq!(result.extraction_errors[0].locations.len(), 2);
    }

    #[test]
    fn test_double_star_kwargs_do_not_affect_the_missing_check() {
        // `welcome` is called with `**data` and exists; `absent` is still reported.
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("code/app.py"),
            r#"i18n.get("welcome", **data)
i18n.get("absent", **data)
"#,
        );
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "welcome = Welcome, { $name }!\n",
        );

        let result = check_missing(config(&temp, vec!["uk".to_string()])).unwrap();

        assert_eq!(result.missing_keys.len(), 1);
        assert_eq!(result.missing_keys[0].key, "absent");
    }

    #[test]
    fn test_check_missing_fails_on_a_locale_file_that_does_not_parse() {
        // Run on its own, a code-aware check cannot read the messages of a broken file; the
        // `syntax` check is what reports it when the checks run together.
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("code/app.py"), r#"i18n.get("hello")"#);
        write(
            &temp.path().join("locales/uk/_default.ftl"),
            "hello = Hello\nbroken = {\n",
        );

        let error = check_missing(config(&temp, vec!["uk".to_string()])).unwrap_err();

        assert!(
            error.to_string().contains("Failed to parse FTL file"),
            "{error}"
        );
    }
}
