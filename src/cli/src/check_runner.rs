use crate::args::{CheckKind, FailSeverity};
use anyhow::{Context, Result};
use check::{
    CheckCodeConfig, CheckLocaleCache, CheckResult, CodeExtractionError, Diagnostic,
    DiagnosticKind, Severity, SeverityOverrides, check_duplicates_with_cache,
    check_kwargs_with_cache, check_missing_with_cache, check_parity_with_cache,
    check_references_with_cache, check_stale_with_cache, check_syntax_of_locales_with_cache,
    check_syntax_with_cache, check_untranslated_with_cache, check_variables_with_cache,
    code_extraction_errors, extract_check_code, validate_check_locales,
};
use extractor::ftl::diagnostics::ExtractedCode;
use extractor::ftl::utils::FastHashSet;
use std::path::PathBuf;

#[derive(Clone)]
pub(crate) struct CheckRunConfig {
    pub(crate) locales_path: PathBuf,
    pub(crate) code_path: Option<PathBuf>,
    pub(crate) locales: Vec<String>,
    pub(crate) suggest_from: Vec<String>,
    /// The locale `parity` and `variables` compare the others with; without one they fail
    /// when asked for by name and are skipped under `all`.
    pub(crate) reference_locale: Option<String>,
    pub(crate) i18n_keys: FastHashSet<String>,
    pub(crate) i18n_keys_prefix: FastHashSet<String>,
    pub(crate) exclude_dirs: FastHashSet<String>,
    pub(crate) ignore_attributes: FastHashSet<String>,
    pub(crate) ignore_kwargs: FastHashSet<String>,
    pub(crate) default_ftl_file: PathBuf,
    pub(crate) cache: bool,
    pub(crate) cache_path: Option<PathBuf>,
    pub(crate) clear_cache: bool,
    /// Per-kind severity overrides on top of [`DiagnosticKind::default_severity`].
    pub(crate) severity_overrides: SeverityOverrides,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedCheckKind {
    Duplicates,
    Kwargs,
    Missing,
    Parity,
    References,
    Stale,
    Syntax,
    Untranslated,
    Variables,
}

impl ResolvedCheckKind {
    /// Every concrete check in default execution order (syntax first).
    const ALL: [Self; 9] = [
        Self::Syntax,
        Self::Duplicates,
        Self::References,
        Self::Untranslated,
        Self::Parity,
        Self::Variables,
        Self::Missing,
        Self::Stale,
        Self::Kwargs,
    ];

    fn from_cli(kind: &CheckKind) -> Option<Self> {
        match kind {
            CheckKind::All => None,
            CheckKind::Duplicates => Some(Self::Duplicates),
            CheckKind::Kwargs => Some(Self::Kwargs),
            CheckKind::Missing => Some(Self::Missing),
            CheckKind::Parity => Some(Self::Parity),
            CheckKind::References => Some(Self::References),
            CheckKind::Stale => Some(Self::Stale),
            CheckKind::Syntax => Some(Self::Syntax),
            CheckKind::Untranslated => Some(Self::Untranslated),
            CheckKind::Variables => Some(Self::Variables),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExpandedChecks {
    pub(crate) checks: Vec<ResolvedCheckKind>,
    /// The checks come from `all` (or no list), not from names.
    pub(crate) from_all: bool,
}

pub(crate) fn run_check(
    expanded_checks: ExpandedChecks,
    config: CheckRunConfig,
) -> Result<CheckResult> {
    run_check_with_extractor(expanded_checks, config, extract_check_code)
}

fn run_check_with_extractor<F>(
    expanded_checks: ExpandedChecks,
    config: CheckRunConfig,
    mut extract_code: F,
) -> Result<CheckResult>
where
    F: FnMut(CheckCodeConfig) -> Result<ExtractedCode> + Send,
{
    let mut result = CheckResult {
        checked_kinds: Vec::new(),
        diagnostics: Vec::new(),
    };
    let mut extracted_code = None;
    let mut locale_cache = None;
    let mut extraction_diagnostics_added = false;

    // The code and the locales are independent, so when a check needs both they are loaded at
    // the same time up front. An error is kept until a check first needs what failed, so the
    // errors and the stop after syntax errors are the same as when each was loaded on demand.
    let mut code_error = None;
    let mut locale_error = None;
    let needs_code = expanded_checks.checks.iter().any(|check| {
        matches!(
            check,
            ResolvedCheckKind::Kwargs | ResolvedCheckKind::Missing | ResolvedCheckKind::Stale
        )
    });
    if needs_code {
        let (code, locales) = rayon::join(
            || {
                ensure_extracted_code(&mut extracted_code, &mut None, &config, &mut extract_code)
                    .map(|_| ())
            },
            || ensure_locale_cache(&mut locale_cache, &mut None, &config, &[]).map(|_| ()),
        );
        code_error = code.err();
        locale_error = locales.err();
    }

    for check in expanded_checks.checks.iter().copied() {
        match check {
            ResolvedCheckKind::Kwargs => {
                let extracted = ensure_extracted_code(
                    &mut extracted_code,
                    &mut code_error,
                    &config,
                    &mut extract_code,
                )?;
                let cache =
                    ensure_locale_cache(&mut locale_cache, &mut locale_error, &config, &[])?;
                extend_check_result(
                    &mut result,
                    CheckResult::from(check_kwargs_with_cache(cache, extracted)?),
                );
                add_extraction_diagnostics_once(
                    &mut result,
                    extracted,
                    &mut extraction_diagnostics_added,
                );
            }
            ResolvedCheckKind::Missing => {
                let extracted = ensure_extracted_code(
                    &mut extracted_code,
                    &mut code_error,
                    &config,
                    &mut extract_code,
                )?;
                let cache =
                    ensure_locale_cache(&mut locale_cache, &mut locale_error, &config, &[])?;
                extend_check_result(
                    &mut result,
                    CheckResult::from(check_missing_with_cache(cache, extracted)?),
                );
                add_extraction_diagnostics_once(
                    &mut result,
                    extracted,
                    &mut extraction_diagnostics_added,
                );
            }
            ResolvedCheckKind::References => {
                let cache =
                    ensure_locale_cache(&mut locale_cache, &mut locale_error, &config, &[])?;
                extend_check_result(
                    &mut result,
                    CheckResult::from(check_references_with_cache(cache)?),
                );
            }
            ResolvedCheckKind::Stale => {
                let extracted = ensure_extracted_code(
                    &mut extracted_code,
                    &mut code_error,
                    &config,
                    &mut extract_code,
                )?;
                let cache =
                    ensure_locale_cache(&mut locale_cache, &mut locale_error, &config, &[])?;
                extend_check_result(
                    &mut result,
                    CheckResult::from(check_stale_with_cache(cache, extracted)?),
                );
                add_extraction_diagnostics_once(
                    &mut result,
                    extracted,
                    &mut extraction_diagnostics_added,
                );
            }
            ResolvedCheckKind::Syntax => {
                let cache =
                    ensure_locale_cache(&mut locale_cache, &mut locale_error, &config, &[])?;
                extend_check_result(
                    &mut result,
                    CheckResult::from(check_syntax_with_cache(cache)?),
                );
                if has_fatal_syntax_diagnostics(&result) {
                    break;
                }
            }
            ResolvedCheckKind::Duplicates => {
                let cache =
                    ensure_locale_cache(&mut locale_cache, &mut locale_error, &config, &[])?;
                extend_check_result(&mut result, check_duplicates_with_cache(cache));
            }
            ResolvedCheckKind::Parity | ResolvedCheckKind::Variables => {
                let Some(reference) = &config.reference_locale else {
                    if expanded_checks.from_all {
                        continue;
                    }
                    anyhow::bail!(
                        "The `{}` check needs a reference locale. Pass --reference-locale or \
                         set tool.ftl-extract.check.reference-locale",
                        if check == ResolvedCheckKind::Parity {
                            "parity"
                        } else {
                            "variables"
                        }
                    );
                };
                let cache = ensure_locale_cache(
                    &mut locale_cache,
                    &mut locale_error,
                    &config,
                    std::slice::from_ref(reference),
                )?;
                // Both checks read every message of the reference and the checked locales, so a
                // file that does not parse would be compared in part. Its syntax errors are
                // reported instead, as the `syntax` check would, and stop the run as they do.
                let mut locales = vec![reference.clone()];
                locales.extend(
                    cache
                        .checked_locales()
                        .iter()
                        .filter(|locale| *locale != reference)
                        .cloned(),
                );
                let syntax = CheckResult::from(check_syntax_of_locales_with_cache(cache, &locales));
                if !syntax.diagnostics.is_empty() {
                    let new_errors = syntax
                        .diagnostics
                        .into_iter()
                        .filter(|diagnostic| !result.diagnostics.contains(diagnostic))
                        .collect();
                    extend_check_result(
                        &mut result,
                        CheckResult {
                            checked_kinds: vec![DiagnosticKind::Syntax],
                            diagnostics: new_errors,
                        },
                    );
                    break;
                }
                let checked = if check == ResolvedCheckKind::Parity {
                    check_parity_with_cache(cache, reference)
                } else {
                    check_variables_with_cache(cache, reference)
                };
                extend_check_result(&mut result, checked);
            }
            ResolvedCheckKind::Untranslated => {
                let cache = ensure_locale_cache(
                    &mut locale_cache,
                    &mut locale_error,
                    &config,
                    &config.suggest_from,
                )?;
                extend_check_result(
                    &mut result,
                    CheckResult::from(check_untranslated_with_cache(cache, &config.suggest_from)?),
                );
            }
        }
    }

    // Overrides go before dedup, whose key includes the severity.
    result.apply_severity_overrides(&config.severity_overrides);
    dedup_diagnostics(&mut result);

    Ok(result)
}

/// The locales, loaded on first use; `pending` is the error of a load started ahead.
fn ensure_locale_cache<'a>(
    locale_cache: &'a mut Option<CheckLocaleCache>,
    pending: &mut Option<anyhow::Error>,
    config: &CheckRunConfig,
    extra_locales: &[String],
) -> Result<&'a CheckLocaleCache> {
    if let Some(err) = pending.take() {
        return Err(err);
    }
    match locale_cache {
        Some(cache) => {
            if !extra_locales.is_empty() {
                cache.load_extra_locales(extra_locales)?;
            }
            Ok(cache)
        }
        None => Ok(locale_cache.insert(CheckLocaleCache::load(
            &config.locales_path,
            &config.locales,
            extra_locales,
        )?)),
    }
}

/// The code, extracted on first use; `pending` is the error of an extraction started ahead.
fn ensure_extracted_code<'a, F>(
    extracted_code: &'a mut Option<ExtractedCode>,
    pending: &mut Option<anyhow::Error>,
    config: &CheckRunConfig,
    extract_code: &mut F,
) -> Result<&'a ExtractedCode>
where
    F: FnMut(CheckCodeConfig) -> Result<ExtractedCode>,
{
    if let Some(err) = pending.take() {
        return Err(err);
    }
    if let Some(extracted) = extracted_code {
        return Ok(extracted);
    }

    validate_check_locales(&config.locales_path, &config.locales)?;
    let code_path = config
        .code_path
        .clone()
        .context("Missing code path. Pass --code-path or set tool.ftl-extract.check.code-path")?;
    let extracted = extract_code(CheckCodeConfig {
        code_path,
        i18n_keys: config.i18n_keys.clone(),
        i18n_keys_prefix: config.i18n_keys_prefix.clone(),
        exclude_dirs: config.exclude_dirs.clone(),
        ignore_attributes: config.ignore_attributes.clone(),
        ignore_kwargs: config.ignore_kwargs.clone(),
        default_ftl_file: config.default_ftl_file.clone(),
        cache: config.cache,
        cache_path: config.cache_path.clone(),
        clear_cache: config.clear_cache,
    })?;

    Ok(extracted_code.insert(extracted))
}

fn add_extraction_diagnostics_once(
    result: &mut CheckResult,
    extracted: &ExtractedCode,
    added: &mut bool,
) {
    if *added {
        return;
    }

    result.diagnostics.extend(
        code_extraction_errors(extracted)
            .into_iter()
            .map(CodeExtractionError::into_diagnostic),
    );
    *added = true;
}

fn extend_check_result(target: &mut CheckResult, source: CheckResult) {
    target.checked_kinds.extend(source.checked_kinds);
    target.diagnostics.extend(source.diagnostics);
}

/// Resolves the CLI check list into concrete checks: an empty list or `all` expands to every
/// check, duplicates are dropped, and `syntax` always runs first.
pub(crate) fn expand_check_kinds(checks: Vec<CheckKind>) -> ExpandedChecks {
    if checks.is_empty() || checks.contains(&CheckKind::All) {
        return ExpandedChecks {
            checks: ResolvedCheckKind::ALL.to_vec(),
            from_all: true,
        };
    }

    let mut expanded = Vec::with_capacity(checks.len());
    for check in checks.iter().filter_map(ResolvedCheckKind::from_cli) {
        if !expanded.contains(&check) {
            expanded.push(check);
        }
    }

    if let Some(position) = expanded
        .iter()
        .position(|check| *check == ResolvedCheckKind::Syntax)
        && position != 0
    {
        let syntax = expanded.remove(position);
        expanded.insert(0, syntax);
    }

    ExpandedChecks {
        checks: expanded,
        from_all: false,
    }
}

/// Syntax problems stop the run regardless of their configured severity: the remaining checks
/// cannot parse the broken files anyway.
fn has_fatal_syntax_diagnostics(result: &CheckResult) -> bool {
    result
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.kind == DiagnosticKind::Syntax)
}

fn dedup_diagnostics(result: &mut CheckResult) {
    let mut seen = FastHashSet::default();
    result.diagnostics.retain(|diagnostic| {
        diagnostic.kind != DiagnosticKind::Extraction || seen.insert(diagnostic_key(diagnostic))
    });
}

fn diagnostic_key(diagnostic: &Diagnostic) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        diagnostic.kind.as_str(),
        diagnostic.severity.as_str(),
        diagnostic.locale.as_deref().unwrap_or(""),
        diagnostic.key.as_deref().unwrap_or(""),
        diagnostic.message,
        location_key(diagnostic.ftl_location.as_ref()),
        location_key(diagnostic.code_location.as_ref()),
        diagnostic.missing_kwargs.join(","),
        diagnostic.unused_kwargs.join(","),
    )
}

fn location_key(location: Option<&check::SourceLocation>) -> String {
    let Some(location) = location else {
        return String::new();
    };

    let line = location.line.map_or(String::new(), |line| line.to_string());
    let column = location
        .column
        .map_or(String::new(), |column| column.to_string());

    format!("{}:{line}:{column}", location.path.display())
}

impl From<FailSeverity> for Severity {
    fn from(value: FailSeverity) -> Self {
        match value {
            FailSeverity::Error => Self::Error,
            FailSeverity::Warn => Self::Warn,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use extractor::ftl::consts::DEFAULT_FTL_FILENAME;
    use extractor::ftl::diagnostics::{
        CodeLocation, ExtractionDiagnostic, ExtractionDiagnosticKind,
    };
    use tempfile::TempDir;

    #[test]
    fn all_is_not_a_single_check() {
        // `all` is expanded before single checks are resolved, so it never maps to one.
        assert_eq!(ResolvedCheckKind::from_cli(&CheckKind::All), None);
        assert_eq!(
            ResolvedCheckKind::from_cli(&CheckKind::Stale),
            Some(ResolvedCheckKind::Stale)
        );
    }

    #[test]
    fn check_all_runs_syntax_first() {
        let expanded = expand_check_kinds(vec![CheckKind::All]);

        assert_eq!(expanded.checks.first(), Some(&ResolvedCheckKind::Syntax));
        assert_eq!(
            expanded.checks,
            vec![
                ResolvedCheckKind::Syntax,
                ResolvedCheckKind::Duplicates,
                ResolvedCheckKind::References,
                ResolvedCheckKind::Untranslated,
                ResolvedCheckKind::Parity,
                ResolvedCheckKind::Variables,
                ResolvedCheckKind::Missing,
                ResolvedCheckKind::Stale,
                ResolvedCheckKind::Kwargs,
            ]
        );
    }

    #[test]
    fn empty_check_list_and_all_mixed_with_others_expand_to_every_check() {
        assert_eq!(
            expand_check_kinds(Vec::new()).checks,
            ResolvedCheckKind::ALL.to_vec()
        );
        assert_eq!(
            expand_check_kinds(vec![CheckKind::Missing, CheckKind::All]).checks,
            ResolvedCheckKind::ALL.to_vec()
        );
    }

    #[test]
    fn check_custom_list_is_not_default_or_all() {
        let expanded = expand_check_kinds(vec![CheckKind::Missing, CheckKind::Syntax]);

        assert_eq!(
            expanded.checks,
            vec![ResolvedCheckKind::Syntax, ResolvedCheckKind::Missing]
        );
    }

    #[test]
    fn custom_checks_move_syntax_first() {
        let expanded = expand_check_kinds(vec![
            CheckKind::Kwargs,
            CheckKind::Missing,
            CheckKind::References,
            CheckKind::Stale,
            CheckKind::Syntax,
        ]);

        assert_eq!(
            expanded.checks,
            vec![
                ResolvedCheckKind::Syntax,
                ResolvedCheckKind::Kwargs,
                ResolvedCheckKind::Missing,
                ResolvedCheckKind::References,
                ResolvedCheckKind::Stale,
            ]
        );
    }

    #[test]
    fn custom_checks_without_syntax_keep_order_and_drop_duplicates() {
        let expanded = expand_check_kinds(vec![
            CheckKind::Missing,
            CheckKind::Kwargs,
            CheckKind::Missing,
        ]);

        assert_eq!(
            expanded.checks,
            vec![ResolvedCheckKind::Missing, ResolvedCheckKind::Kwargs]
        );
    }

    #[test]
    fn combined_code_aware_checks_extract_once() {
        let temp = TempDir::new().unwrap();
        let locales_path = temp.path().join("locales");
        let code_path = temp.path().join("code");
        std::fs::create_dir_all(locales_path.join("uk")).unwrap();
        std::fs::create_dir_all(&code_path).unwrap();
        std::fs::write(locales_path.join("uk").join("_default.ftl"), "").unwrap();

        let expanded_checks = expand_check_kinds(vec![
            CheckKind::Missing,
            CheckKind::Stale,
            CheckKind::Kwargs,
        ]);
        let config = CheckRunConfig {
            locales_path,
            code_path: Some(code_path.clone()),
            locales: vec!["uk".to_string()],
            suggest_from: Vec::new(),
            reference_locale: None,
            i18n_keys: FastHashSet::default(),
            i18n_keys_prefix: FastHashSet::default(),
            exclude_dirs: FastHashSet::default(),
            ignore_attributes: FastHashSet::default(),
            ignore_kwargs: FastHashSet::default(),
            default_ftl_file: PathBuf::from(DEFAULT_FTL_FILENAME),
            cache: false,
            cache_path: None,
            clear_cache: false,
            severity_overrides: SeverityOverrides::default(),
        };

        let mut extraction_calls = 0;
        let result = run_check_with_extractor(expanded_checks, config, |_| {
            extraction_calls += 1;
            Ok(ExtractedCode {
                keys: Vec::new(),
                patterns: Vec::new(),
                diagnostics: vec![ExtractionDiagnostic {
                    kind: ExtractionDiagnosticKind::KeyPathConflict,
                    key: Some("hello".to_string()),
                    message: "Fluent key hello has different paths".to_string(),
                    locations: vec![CodeLocation {
                        path: code_path.join("app.py"),
                        line: 1,
                        column: 1,
                    }],
                }],
                py_files_count: 1,
            })
        })
        .unwrap();

        assert_eq!(extraction_calls, 1);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.kind == DiagnosticKind::Extraction)
                .count(),
            1
        );
    }

    fn test_config(locales_path: PathBuf, code_path: PathBuf) -> CheckRunConfig {
        CheckRunConfig {
            locales_path,
            code_path: Some(code_path),
            locales: vec!["uk".to_string()],
            suggest_from: Vec::new(),
            reference_locale: None,
            i18n_keys: FastHashSet::default(),
            i18n_keys_prefix: FastHashSet::default(),
            exclude_dirs: FastHashSet::default(),
            ignore_attributes: FastHashSet::default(),
            ignore_kwargs: FastHashSet::default(),
            default_ftl_file: PathBuf::from(DEFAULT_FTL_FILENAME),
            cache: false,
            cache_path: None,
            clear_cache: false,
            severity_overrides: SeverityOverrides::default(),
        }
    }

    #[test]
    fn a_code_error_after_syntax_errors_is_not_reported() {
        // The code is extracted while the locales load, but the run stops at the syntax errors,
        // so the extraction's error never reaches the result, as when it ran on demand.
        let temp = TempDir::new().unwrap();
        let locales_path = temp.path().join("locales");
        std::fs::create_dir_all(locales_path.join("uk")).unwrap();
        std::fs::write(locales_path.join("uk").join("_default.ftl"), "broken = {\n").unwrap();
        let config = test_config(locales_path, temp.path().join("code"));

        let result =
            run_check_with_extractor(expand_check_kinds(vec![CheckKind::All]), config, |_| {
                anyhow::bail!("extraction failed")
            })
            .unwrap();

        assert!(has_fatal_syntax_diagnostics(&result));
    }

    #[test]
    fn a_code_error_is_reported_where_a_check_first_needs_the_code() {
        let temp = TempDir::new().unwrap();
        let locales_path = temp.path().join("locales");
        std::fs::create_dir_all(locales_path.join("uk")).unwrap();
        std::fs::write(
            locales_path.join("uk").join("_default.ftl"),
            "hello = Hello\n",
        )
        .unwrap();
        let config = test_config(locales_path, temp.path().join("code"));

        let error =
            run_check_with_extractor(expand_check_kinds(vec![CheckKind::All]), config, |_| {
                anyhow::bail!("extraction failed")
            })
            .unwrap_err();

        assert_eq!(error.to_string(), "extraction failed");
    }
}
