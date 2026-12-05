mod checks;
mod parser;
mod render;
mod stats;
mod types;

pub use checks::{
    check_duplicates_with_cache, check_kwargs, check_kwargs_with_cache, check_missing,
    check_missing_with_cache, check_parity_with_cache, check_references,
    check_references_with_cache, check_stale, check_stale_with_cache, check_syntax,
    check_syntax_of_locales_with_cache, check_syntax_with_cache, check_untranslated,
    check_untranslated_with_cache, check_variables_with_cache, code_extraction_errors,
    extract_check_code, validate_check_locales,
};
pub use parser::CheckLocaleCache;
pub use render::{
    has_failing_diagnostics, render_check_github, render_check_json, render_check_terminal,
};
pub use stats::{LocaleStats, locale_stats, render_stats_json, render_stats_terminal};
pub use types::{
    CheckCodeAwareCheckConfig, CheckCodeConfig, CheckKwargsConfig, CheckKwargsResult,
    CheckLocaleConfig, CheckMissingConfig, CheckMissingResult, CheckReferencesConfig,
    CheckReferencesResult, CheckResult, CheckStaleConfig, CheckStaleResult, CheckSyntaxConfig,
    CheckSyntaxResult, CheckUntranslatedConfig, CheckUntranslatedResult, CodeExtractionError,
    Diagnostic, DiagnosticKind, KwargsMismatch, MissingKey, MissingReference, Severity,
    SeverityOverrides, SourceLocation, StaleKey, SyntaxError, TranslationSuggestion,
    UnmatchedPattern, UntranslatedKey,
};
