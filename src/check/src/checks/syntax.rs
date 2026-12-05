use crate::checks::run_locale_check;
use crate::parser::CheckLocaleCache;
use crate::types::{CheckSyntaxConfig, CheckSyntaxResult, SyntaxError};
use anyhow::Result;

pub fn check_syntax(config: CheckSyntaxConfig) -> Result<CheckSyntaxResult> {
    run_locale_check(config, check_syntax_with_cache)
}

pub fn check_syntax_with_cache(cache: &CheckLocaleCache) -> Result<CheckSyntaxResult> {
    Ok(check_syntax_of_locales_with_cache(
        cache,
        cache.checked_locales(),
    ))
}

/// The syntax errors of `locales`, which must be loaded in `cache`; a locale that compares
/// with others, such as the reference locale of `parity`, may be loaded without being checked.
pub fn check_syntax_of_locales_with_cache(
    cache: &CheckLocaleCache,
    locales: &[String],
) -> CheckSyntaxResult {
    let mut errors = Vec::new();
    for locale in locales {
        for file in cache.files(locale) {
            for error in &file.syntax_errors {
                errors.push(SyntaxError {
                    locale: locale.clone(),
                    file_path: file.relative_to_locales.clone(),
                    line: error.line,
                    column: error.column,
                    message: error.message.clone(),
                });
            }
        }
    }

    errors.sort_by(|a, b| {
        a.locale
            .cmp(&b.locale)
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
    });

    CheckSyntaxResult {
        checked_locales: locales.to_vec(),
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_check_syntax_reports_invalid_ftl() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let locales = temp_dir.path().join("locales");
        fs::create_dir_all(locales.join("en"))?;

        fs::write(
            locales.join("en").join("_default.ftl"),
            "valid = Valid\nbroken = {\n",
        )?;

        let result = check_syntax(CheckSyntaxConfig {
            locales_path: locales,
            locales: vec!["en".to_string()],
        })?;

        assert!(!result.errors.is_empty());
        let item = &result.errors[0];
        assert_eq!(item.locale, "en");
        assert_eq!(item.file_path, std::path::PathBuf::from("en/_default.ftl"));
        assert!(item.line.is_some());
        assert!(!item.message.is_empty());
        Ok(())
    }

    #[test]
    fn test_check_syntax_ignores_valid_ftl() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let locales = temp_dir.path().join("locales");
        fs::create_dir_all(locales.join("en"))?;

        fs::write(locales.join("en").join("_default.ftl"), "valid = Valid\n")?;

        let result = check_syntax(CheckSyntaxConfig {
            locales_path: locales,
            locales: vec!["en".to_string()],
        })?;

        assert!(result.errors.is_empty());
        Ok(())
    }

    #[test]
    fn test_check_syntax_rejects_variable_term_argument_value() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let locales = temp_dir.path().join("locales");
        fs::create_dir_all(locales.join("en"))?;

        fs::write(
            locales.join("en").join("_default.ftl"),
            "title = { -brand(case: $brand_case) }\n-brand = Brand\n",
        )?;

        let result = check_syntax(CheckSyntaxConfig {
            locales_path: locales,
            locales: vec!["en".to_string()],
        })?;

        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].message.contains("Expected"));
        Ok(())
    }

    #[test]
    fn test_check_syntax_sorts_errors_by_locale_file_and_line() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let locales = temp_dir.path().join("locales");
        for (file, content) in [
            ("uk/b.ftl", "broken = {\n"),
            ("en/z.ftl", "fine = Fine\nbroken = {\n"),
            ("en/a.ftl", "broken = {\n"),
        ] {
            let path = locales.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, content)?;
        }

        let result = check_syntax(CheckSyntaxConfig {
            locales_path: locales,
            locales: vec!["uk".to_string(), "en".to_string()],
        })?;

        let order = result
            .errors
            .iter()
            .map(|item| (item.locale.as_str(), item.file_path.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![
                ("en", std::path::PathBuf::from("en/a.ftl")),
                ("en", std::path::PathBuf::from("en/z.ftl")),
                ("uk", std::path::PathBuf::from("uk/b.ftl")),
            ]
        );
        Ok(())
    }
}
