mod args;
mod check_runner;
mod config;
mod options;

use crate::args::{
    CheckOutputFormat, CheckReportFormat, Cli, Commands, ConfigCommands, FailSeverity,
    StatsOutputFormat,
};
use crate::check_runner::{CheckRunConfig, expand_check_kinds, run_check};
use crate::config::{load_pyproject_config, render_config_sample};
use crate::options::{
    cli_or_config_enum, cli_or_config_enum_vec, cli_or_config_path, cli_or_config_vec,
    config_error, normalize_output_path, resolve_required_path, severity_overrides,
    write_output_file,
};
use check::{
    CheckLocaleCache, CheckResult, check_syntax_of_locales_with_cache, has_failing_diagnostics,
    locale_stats, render_check_github, render_check_json, render_check_terminal, render_stats_json,
    render_stats_terminal,
};
use clap::Parser;
use common::{terminal_safe_block, terminal_safe_lines};
use extractor::ftl::consts::{
    CommentsKeyModes, DEFAULT_CACHE_DIR, DEFAULT_EXCLUDE_DIRS, DEFAULT_FTL_FILENAME,
    DEFAULT_I18N_KEYS, DEFAULT_IGNORE_ATTRIBUTES, DEFAULT_IGNORE_KWARGS, LineEndings,
};
use extractor::ftl::ftl_extractor::{ExtractConfig, extract};
use extractor::ftl::rename::{RenameConfig, rename};
use extractor::ftl::utils::FastHashSet;
use log::{error, info, warn};
use mimalloc::MiMalloc;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use stub::{StubConfig, generate_stub};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// `env_logger`, with every message made safe to print first.
///
/// The messages quote file names, keys and translations of the project `ftl` runs on, which may
/// be someone else's pull request. See [`log_message`] for what is done to them.
struct TerminalSafeLogger(env_logger::Logger);

impl log::Log for TerminalSafeLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !self.0.matches(record) {
            return;
        }
        let message = log_message(&record.args().to_string());
        self.0.log(
            &log::Record::builder()
                .args(format_args!("{message}"))
                .level(record.level())
                .target(record.target())
                .module_path(record.module_path())
                .file(record.file())
                .line(record.line())
                .build(),
        );
    }

    fn flush(&self) {
        self.0.flush();
    }
}

/// A log message as it is printed: control characters are written as `\u{…}`, so an escape
/// sequence in a file name cannot clear the screen or recolor what follows, and the further
/// lines of a message are indented, so a line break in a file name cannot start what looks like
/// another message. The characters that set the direction of text are written as `\u{…}` too:
/// a log message quotes paths, keys and locale names, not translations, and in a name one of
/// them can make it read as another.
fn log_message(message: &str) -> String {
    terminal_safe_lines(message.trim_end_matches('\n')).replace('\n', "\n    ")
}

/// A diff as it is printed on a terminal: the control characters of the files it shows are
/// written as `\u{…}`, and the line endings stay. Redirected, a diff is printed as it is, byte
/// for byte what `patch` and `git apply` read.
fn diff_for_terminal(diff: &str) -> String {
    let mut out = String::with_capacity(diff.len());
    for line in diff.split_inclusive('\n') {
        let text = line.strip_suffix('\n').unwrap_or(line);
        let text = text.strip_suffix('\r').unwrap_or(text);
        out.push_str(&terminal_safe_block(text));
        out.push_str(&line[text.len()..]);
    }
    out
}

fn print_diff(diff: &str) {
    if std::io::stdout().is_terminal() {
        print!("{}", diff_for_terminal(diff));
    } else {
        print!("{diff}");
    }
}

// `main` returns its exit code instead of calling `std::process::exit`, so the process ends
// the normal way: destructors and exit handlers run, including the one that writes the
// coverage profile when tests run under `cargo llvm-cov`.
fn main() -> ExitCode {
    let cli = Cli::parse();

    let logger = env_logger::Builder::new()
        .format_timestamp(None)
        .filter_level({
            if cli.verbose {
                log::LevelFilter::Debug
            } else {
                log::LevelFilter::Info
            }
        })
        .filter_module("ignore::walk", log::LevelFilter::Warn)
        .filter_module("ignore::gitignore", log::LevelFilter::Warn)
        .build();
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(TerminalSafeLogger(logger)))
        .expect("the logger is set once, here");

    let project_config = if matches!(cli.command, Some(Commands::Config { .. }) | None) {
        None
    } else {
        match load_pyproject_config(cli.config) {
            Ok(config) => {
                for key in config
                    .iter()
                    .flat_map(|loaded| loaded.config.unknown_keys())
                {
                    warn!(target: "cli", "Unknown key `{key}` in pyproject.toml is ignored");
                }
                config
            }
            Err(e) => {
                error!(target: "cli", "Error loading config: {}", e);
                return ExitCode::from(1);
            }
        }
    };

    let elapsed = match cli.command {
        Some(Commands::Config {
            command: ConfigCommands::Sample {
                command: sample_command,
            },
        }) => {
            println!("{}", render_config_sample(sample_command));
            None
        }
        Some(Commands::Extract {
            code_path,
            locales_path,
            language,
            i18n_keys,
            i18n_keys_append,
            i18n_keys_prefix,
            exclude_dirs,
            exclude_dirs_append,
            ignore_attributes,
            ignore_attributes_append,
            ignore_kwargs,
            default_ftl_file,
            comment_keys_mode,
            line_endings,
            dry_run,
            diff,
            no_cache,
            cache_path,
            clear_cache,
            allow_parse_errors,
            leak_memory,
        }) => {
            let config_source = project_config.as_ref();
            let pyproject = config_source
                .and_then(|loaded| loaded.config.extract.clone())
                .unwrap_or_default();
            let base_dir = config_source
                .map(|loaded| loaded.base_dir.as_path())
                .unwrap_or_else(|| Path::new("."));

            let code_path = match resolve_required_path(
                code_path,
                pyproject.code_path,
                base_dir,
                "Missing code path. Pass it as an argument or set tool.ftl-extract.extract.code-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let locales_path = match resolve_required_path(
                locales_path,
                pyproject.locales_path,
                base_dir,
                "Missing locales path. Pass locales path as an argument or set tool.ftl-extract.extract.locales-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let default_ftl_file = default_ftl_file
                .or(pyproject.default_ftl_file)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_FTL_FILENAME));
            let cache_path = cli_or_config_path(cache_path, pyproject.cache_path, base_dir);
            let comment_keys_mode = match cli_or_config_enum(
                comment_keys_mode,
                pyproject.comment_keys_mode,
                "comment-keys-mode",
            ) {
                Ok(mode) => mode,
                Err(e) => return config_error(e),
            }
            .unwrap_or(CommentsKeyModes::Comment);
            let line_endings =
                match cli_or_config_enum(line_endings, pyproject.line_endings, "line-endings") {
                    Ok(line_endings) => line_endings,
                    Err(e) => return config_error(e),
                }
                .unwrap_or(LineEndings::Default);

            info!(target: "cli", "Code path: {}", code_path.display());
            info!(target: "cli", "Locales path: {}", locales_path.display());

            let mut i18n_keys_set: FastHashSet<String> = FastHashSet::from_iter(cli_or_config_vec(
                i18n_keys,
                pyproject.i18n_keys,
                DEFAULT_I18N_KEYS.iter().cloned().collect(),
            ));
            i18n_keys_set.extend(cli_or_config_vec(
                i18n_keys_append,
                pyproject.i18n_keys_append,
                Vec::new(),
            ));

            let mut exclude_dirs_set: FastHashSet<String> =
                FastHashSet::from_iter(cli_or_config_vec(
                    exclude_dirs,
                    pyproject.exclude_dirs,
                    DEFAULT_EXCLUDE_DIRS.iter().cloned().collect(),
                ));
            exclude_dirs_set.extend(cli_or_config_vec(
                exclude_dirs_append,
                pyproject.exclude_dirs_append,
                Vec::new(),
            ));

            let mut ignore_attributes_set: FastHashSet<String> =
                FastHashSet::from_iter(cli_or_config_vec(
                    ignore_attributes,
                    pyproject.ignore_attributes,
                    DEFAULT_IGNORE_ATTRIBUTES.iter().cloned().collect(),
                ));
            ignore_attributes_set.extend(cli_or_config_vec(
                ignore_attributes_append,
                pyproject.ignore_attributes_append,
                Vec::new(),
            ));

            let config = ExtractConfig {
                code_path,
                locales_path,
                languages: cli_or_config_vec(language, pyproject.languages, vec!["en".to_string()]),
                i18n_keys: i18n_keys_set,
                i18n_keys_prefix: FastHashSet::from_iter(cli_or_config_vec(
                    i18n_keys_prefix,
                    pyproject.i18n_keys_prefix,
                    Vec::new(),
                )),
                exclude_dirs: exclude_dirs_set,
                ignore_attributes: ignore_attributes_set,
                ignore_kwargs: FastHashSet::from_iter(cli_or_config_vec(
                    ignore_kwargs,
                    pyproject.ignore_kwargs,
                    DEFAULT_IGNORE_KWARGS.iter().cloned().collect(),
                )),
                default_ftl_file,
                comment_keys_mode,
                line_endings,
                dry_run: dry_run || pyproject.dry_run.unwrap_or(false),
                diff,
                // Always on; only `--no-cache` turns it off.
                cache: !no_cache,
                cache_path: Some(cache_path.unwrap_or_else(|| base_dir.join(DEFAULT_CACHE_DIR))),
                clear_cache: clear_cache || pyproject.clear_cache.unwrap_or(false),
                allow_parse_errors: allow_parse_errors
                    || pyproject.allow_parse_errors.unwrap_or(false),
                leak_memory: leak_memory || pyproject.leak_memory.unwrap_or(false),
            };

            let dry_run = config.dry_run;
            let start_time = std::time::Instant::now();
            match extract(config) {
                Ok(statistics) => {
                    info!(target: "cli", "Extraction statistics:");
                    info!(target: "cli", "  - Py files count: {}", statistics.py_files_count);
                    info!(target: "cli", "  - FTL files count: {:?}", statistics.ftl_files_count);
                    info!(target: "cli", "  - FTL keys in code: {}", statistics.ftl_in_code_keys_count);
                    info!(target: "cli", "  - FTL keys stored: {:?}", statistics.ftl_stored_keys_count);
                    info!(target: "cli", "  - FTL keys updated: {:?}", statistics.ftl_keys_updated);
                    info!(target: "cli", "  - FTL keys added: {:?}", statistics.ftl_keys_added);
                    info!(target: "cli", "  - FTL keys commented: {:?}", statistics.ftl_keys_commented);
                    info!(target: "cli", "  - FTL files changed: {}", statistics.ftl_files_changed.len());

                    if !statistics.ftl_diffs.is_empty() {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        let mut out = String::new();
                        for file in &statistics.ftl_diffs {
                            let path = file.path.strip_prefix(&cwd).unwrap_or(&file.path);
                            let path = path.strip_prefix(".").unwrap_or(path);
                            out.push_str(
                                &file.unified_diff(&path.to_string_lossy().replace('\\', "/")),
                            );
                        }
                        print_diff(&out);
                    }

                    // Lets CI fail when the .ftl files are out of date with the code.
                    if dry_run && !statistics.ftl_files_changed.is_empty() {
                        error!(
                            target: "cli",
                            "Dry run: {} .ftl file(s) would change",
                            statistics.ftl_files_changed.len()
                        );
                        return ExitCode::from(1);
                    }
                }
                Err(e) => {
                    error!(target: "cli", "Error during extraction: {}", e);
                    return ExitCode::from(1);
                }
            }
            Some(start_time.elapsed())
        }
        Some(Commands::Stub {
            locales_path,
            stub_path,
            export_tree,
        }) => {
            let config_source = project_config.as_ref();
            let pyproject = config_source
                .and_then(|loaded| loaded.config.stub.clone())
                .unwrap_or_default();
            let base_dir = config_source
                .map(|loaded| loaded.base_dir.as_path())
                .unwrap_or_else(|| Path::new("."));
            let locales_path = match resolve_required_path(
                locales_path,
                pyproject.locales_path,
                base_dir,
                "Missing locales path. Pass it as an argument or set tool.ftl-extract.stub.locales-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let stub_path = match resolve_required_path(
                stub_path,
                pyproject.stub_path,
                base_dir,
                "Missing stub path. Pass it as an argument or set tool.ftl-extract.stub.stub-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };

            info!(target: "cli", "Locales path: {}", locales_path.display());
            info!(target: "cli", "Stub path: {}", stub_path.display());

            let config = StubConfig {
                locales_path,
                stub_path,
                export_tree: export_tree || pyproject.export_tree.unwrap_or(false),
            };

            let start_time = std::time::Instant::now();
            match generate_stub(config) {
                Ok(()) => {
                    info!(target: "cli", "Stub generation completed successfully");
                }
                Err(e) => {
                    error!(target: "cli", "Error during stub generation: {}", e);
                    return ExitCode::from(1);
                }
            }
            Some(start_time.elapsed())
        }
        Some(Commands::Check {
            locales_path,
            code_path,
            checks,
            language,
            reference_locale,
            suggest_from,
            fail_on,
            severity,
            output_format,
            report_path,
            report_format,
            no_cache,
        }) => {
            let config_source = project_config.as_ref();
            let pyproject = config_source
                .and_then(|loaded| loaded.config.check.clone())
                .unwrap_or_default();
            let extract_pyproject = config_source
                .and_then(|loaded| loaded.config.extract.clone())
                .unwrap_or_default();
            let base_dir = config_source
                .map(|loaded| loaded.base_dir.as_path())
                .unwrap_or_else(|| Path::new("."));
            let locales_path = match resolve_required_path(
                locales_path,
                pyproject.locales_path,
                base_dir,
                "Missing locales path. Pass it as an argument or set tool.ftl-extract.check.locales-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let checks =
                match cli_or_config_enum_vec(checks, pyproject.checks, "checks", Vec::new()) {
                    Ok(checks) => checks,
                    Err(e) => return config_error(e),
                };
            let checks = expand_check_kinds(checks);
            let code_path = cli_or_config_path(
                code_path,
                pyproject
                    .code_path
                    .clone()
                    .or_else(|| extract_pyproject.code_path.clone()),
                base_dir,
            );
            let cache_path =
                cli_or_config_path(None, extract_pyproject.cache_path.clone(), base_dir);
            let report_format =
                match cli_or_config_enum(report_format, pyproject.report_format, "report-format") {
                    Ok(report_format) => report_format,
                    Err(e) => return config_error(e),
                };
            let report_format = report_format.unwrap_or(CheckReportFormat::Json);
            let output_format =
                match cli_or_config_enum(output_format, pyproject.output_format, "output-format") {
                    Ok(output_format) => output_format.unwrap_or(CheckOutputFormat::Terminal),
                    Err(e) => return config_error(e),
                };
            let report = cli_or_config_path(report_path, pyproject.report_path, base_dir);
            let fail_on = match cli_or_config_enum_vec(
                fail_on,
                pyproject.fail_on,
                "fail-on",
                vec![FailSeverity::Error],
            ) {
                Ok(fail_on) => fail_on.into_iter().map(Into::into).collect::<Vec<_>>(),
                Err(e) => return config_error(e),
            };
            let severity_overrides = match severity_overrides(&severity, pyproject.severity) {
                Ok(overrides) => overrides,
                Err(e) => return config_error(e),
            };

            info!(target: "cli", "Locales path: {}", locales_path.display());
            if let Some(code_path) = &code_path {
                info!(target: "cli", "Code path: {}", code_path.display());
            }

            let mut i18n_keys_set: FastHashSet<String> = FastHashSet::from_iter(
                extract_pyproject
                    .i18n_keys
                    .unwrap_or_else(|| DEFAULT_I18N_KEYS.iter().cloned().collect()),
            );
            i18n_keys_set.extend(extract_pyproject.i18n_keys_append.unwrap_or_default());

            let mut exclude_dirs_set: FastHashSet<String> = FastHashSet::from_iter(
                extract_pyproject
                    .exclude_dirs
                    .unwrap_or_else(|| DEFAULT_EXCLUDE_DIRS.iter().cloned().collect()),
            );
            exclude_dirs_set.extend(extract_pyproject.exclude_dirs_append.unwrap_or_default());

            let mut ignore_attributes_set: FastHashSet<String> = FastHashSet::from_iter(
                extract_pyproject
                    .ignore_attributes
                    .unwrap_or_else(|| DEFAULT_IGNORE_ATTRIBUTES.iter().cloned().collect()),
            );
            ignore_attributes_set.extend(
                extract_pyproject
                    .ignore_attributes_append
                    .unwrap_or_default(),
            );

            let output_locales_path = locales_path.clone();
            let config = CheckRunConfig {
                locales_path,
                code_path,
                locales: cli_or_config_vec(language, pyproject.languages, Vec::new()),
                suggest_from: cli_or_config_vec(suggest_from, pyproject.suggest_from, Vec::new()),
                reference_locale: resolve_reference_locale(
                    reference_locale.or(pyproject.reference_locale),
                    extract_pyproject.languages.as_deref(),
                    &output_locales_path,
                ),
                i18n_keys: i18n_keys_set,
                i18n_keys_prefix: FastHashSet::from_iter(
                    extract_pyproject.i18n_keys_prefix.unwrap_or_default(),
                ),
                exclude_dirs: exclude_dirs_set,
                ignore_attributes: ignore_attributes_set,
                ignore_kwargs: FastHashSet::from_iter(
                    extract_pyproject
                        .ignore_kwargs
                        .unwrap_or_else(|| DEFAULT_IGNORE_KWARGS.iter().cloned().collect()),
                ),
                default_ftl_file: extract_pyproject
                    .default_ftl_file
                    .unwrap_or_else(|| PathBuf::from(DEFAULT_FTL_FILENAME)),
                cache: !no_cache,
                cache_path: Some(cache_path.unwrap_or_else(|| base_dir.join(DEFAULT_CACHE_DIR))),
                clear_cache: !no_cache && extract_pyproject.clear_cache.unwrap_or(false),
                severity_overrides,
            };

            let start_time = std::time::Instant::now();
            match run_check(checks, config) {
                Ok(result) => {
                    let output = match output_format {
                        CheckOutputFormat::Terminal => render_check_terminal(&result),
                        CheckOutputFormat::Json => render_check_json(&result),
                        CheckOutputFormat::Github => {
                            let cwd = std::env::current_dir().unwrap_or_default();
                            render_check_github(&result, &output_locales_path, &cwd)
                        }
                    };
                    println!("{output}");

                    if let Some(report_path) = report {
                        let report_path = normalize_output_path(report_path, &report_format);
                        let report_content = match report_format {
                            CheckReportFormat::Terminal => render_check_terminal(&result),
                            CheckReportFormat::Json => render_check_json(&result),
                        };

                        if let Err(e) = write_output_file(&report_path, report_content) {
                            error!(
                                target: "cli",
                                "Failed to write report file `{}`: {}",
                                report_path.display(),
                                e
                            );
                            return ExitCode::from(1);
                        }

                        info!(target: "cli", "Saved report to {}", report_path.display());
                    }

                    if has_failing_diagnostics(&result, &fail_on) {
                        return ExitCode::from(1);
                    }
                }
                Err(e) => {
                    error!(target: "cli", "Error during check: {}", e);
                    return ExitCode::from(2);
                }
            }
            Some(start_time.elapsed())
        }
        Some(Commands::Rename {
            old_key,
            new_key,
            to,
            code_path,
            locales_path,
            language,
            rewrite_attribute_calls,
            dry_run,
            diff,
        }) => {
            let config_source = project_config.as_ref();
            let extract_pyproject = config_source
                .and_then(|loaded| loaded.config.extract.clone())
                .unwrap_or_default();
            let rename_pyproject = config_source
                .and_then(|loaded| loaded.config.rename.clone())
                .unwrap_or_default();
            let base_dir = config_source
                .map(|loaded| loaded.base_dir.as_path())
                .unwrap_or_else(|| Path::new("."));
            let code_path = match resolve_required_path(
                code_path,
                extract_pyproject.code_path,
                base_dir,
                "Missing code path. Pass --code-path or set tool.ftl-extract.extract.code-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let locales_path = match resolve_required_path(
                locales_path,
                extract_pyproject.locales_path,
                base_dir,
                "Missing locales path. Pass --locales-path or set tool.ftl-extract.extract.locales-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let line_endings = match cli_or_config_enum(
                None::<LineEndings>,
                extract_pyproject.line_endings,
                "line-endings",
            ) {
                Ok(line_endings) => line_endings.unwrap_or(LineEndings::Default),
                Err(e) => return config_error(e),
            };

            let mut i18n_keys: FastHashSet<String> = FastHashSet::from_iter(
                extract_pyproject
                    .i18n_keys
                    .unwrap_or_else(|| DEFAULT_I18N_KEYS.iter().cloned().collect()),
            );
            i18n_keys.extend(extract_pyproject.i18n_keys_append.unwrap_or_default());
            let mut exclude_dirs: FastHashSet<String> = FastHashSet::from_iter(
                extract_pyproject
                    .exclude_dirs
                    .unwrap_or_else(|| DEFAULT_EXCLUDE_DIRS.iter().cloned().collect()),
            );
            exclude_dirs.extend(extract_pyproject.exclude_dirs_append.unwrap_or_default());
            let mut ignore_attributes: FastHashSet<String> = FastHashSet::from_iter(
                extract_pyproject
                    .ignore_attributes
                    .unwrap_or_else(|| DEFAULT_IGNORE_ATTRIBUTES.iter().cloned().collect()),
            );
            ignore_attributes.extend(
                extract_pyproject
                    .ignore_attributes_append
                    .unwrap_or_default(),
            );

            if let Some(locale) = language
                .iter()
                .find(|locale| !locales_path.join(locale).is_dir())
            {
                return config_error(anyhow::anyhow!(
                    "Locale `{locale}` does not exist in {}",
                    locales_path.display()
                ));
            }

            info!(target: "cli", "Code path: {}", code_path.display());
            info!(target: "cli", "Locales path: {}", locales_path.display());

            let config = RenameConfig {
                old_key,
                new_key,
                to,
                code_path,
                locales_path,
                languages: language,
                i18n_keys,
                i18n_keys_prefix: FastHashSet::from_iter(
                    extract_pyproject.i18n_keys_prefix.unwrap_or_default(),
                ),
                exclude_dirs,
                ignore_attributes,
                ignore_kwargs: FastHashSet::from_iter(
                    extract_pyproject
                        .ignore_kwargs
                        .unwrap_or_else(|| DEFAULT_IGNORE_KWARGS.iter().cloned().collect()),
                ),
                default_ftl_file: extract_pyproject
                    .default_ftl_file
                    .unwrap_or_else(|| PathBuf::from(DEFAULT_FTL_FILENAME)),
                line_endings,
                rewrite_attribute_calls: rewrite_attribute_calls
                    || rename_pyproject.rewrite_attribute_calls.unwrap_or(false),
                dry_run,
            };

            let start_time = std::time::Instant::now();
            match rename(&config) {
                Ok(report) => {
                    if diff && !report.changes.is_empty() {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        let mut out = String::new();
                        for file in &report.changes {
                            let path = file.path.strip_prefix(&cwd).unwrap_or(&file.path);
                            let path = path.strip_prefix(".").unwrap_or(path);
                            out.push_str(
                                &file.unified_diff(&path.to_string_lossy().replace('\\', "/")),
                            );
                        }
                        print_diff(&out);
                    }
                    for warning in &report.warnings {
                        warn!(target: "cli", "{warning}");
                    }
                    info!(target: "cli", "Rename statistics:");
                    info!(target: "cli", "  - Calls in code: {}", report.code_sites);
                    info!(target: "cli", "  - Renamed in locales: {}", list_or_none(&report.renamed_in));
                    if !report.missing_in.is_empty() {
                        info!(target: "cli", "  - Not defined in locales: {}", report.missing_in.join(", "));
                    }
                    info!(target: "cli", "  - References: {}", report.references);
                    for deleted in report.changes.iter().filter(|change| change.new.is_none()) {
                        info!(
                            target: "cli",
                            "  - {} {} (left without entries)",
                            if dry_run { "Would delete" } else { "Deleted" },
                            deleted.path.display()
                        );
                    }
                    if dry_run {
                        info!(target: "cli", "Dry run: {} file(s) would change", report.changes.len());
                    } else {
                        info!(target: "cli", "  - Files changed: {}", report.changes.len());
                        // A move alone leaves the stub as it is.
                        if config.old_key != config.new_key && !report.changes.is_empty() {
                            info!(target: "cli", "Run `ftl stub` if the project keeps a stub");
                        }
                    }
                }
                Err(e) => {
                    error!(target: "cli", "Error during rename: {:#}", e);
                    return ExitCode::from(1);
                }
            }
            Some(start_time.elapsed())
        }
        Some(Commands::Stats {
            locales_path,
            language,
            reference_locale,
            output_format,
            fail_under,
        }) => {
            let config_source = project_config.as_ref();
            let pyproject = config_source
                .and_then(|loaded| loaded.config.check.clone())
                .unwrap_or_default();
            let extract_pyproject = config_source
                .and_then(|loaded| loaded.config.extract.clone())
                .unwrap_or_default();
            let base_dir = config_source
                .map(|loaded| loaded.base_dir.as_path())
                .unwrap_or_else(|| Path::new("."));
            let locales_path = match resolve_required_path(
                locales_path,
                pyproject.locales_path,
                base_dir,
                "Missing locales path. Pass it as an argument or set tool.ftl-extract.check.locales-path",
            ) {
                Ok(path) => path,
                Err(e) => return config_error(e),
            };
            let languages = cli_or_config_vec(language, pyproject.languages, Vec::new());
            let reference_locale = resolve_reference_locale(
                reference_locale.or(pyproject.reference_locale),
                extract_pyproject.languages.as_deref(),
                &locales_path,
            );

            let start_time = std::time::Instant::now();
            let cache = match CheckLocaleCache::load(
                &locales_path,
                &languages,
                reference_locale.as_slice(),
            ) {
                Ok(cache) => cache,
                Err(e) => {
                    error!(target: "cli", "Error during stats: {}", e);
                    return ExitCode::from(2);
                }
            };

            // Counts of a file that does not parse would be wrong, so syntax errors stop here.
            let mut locales = reference_locale.iter().cloned().collect::<Vec<_>>();
            locales.extend(
                cache
                    .checked_locales()
                    .iter()
                    .filter(|locale| reference_locale.as_ref() != Some(*locale))
                    .cloned(),
            );
            let syntax = CheckResult::from(check_syntax_of_locales_with_cache(&cache, &locales));
            if !syntax.diagnostics.is_empty() {
                eprintln!("{}", render_check_terminal(&syntax));
                return ExitCode::from(2);
            }

            let stats = locale_stats(&cache, reference_locale.as_deref());
            let output = match output_format.unwrap_or(StatsOutputFormat::Terminal) {
                StatsOutputFormat::Terminal => {
                    render_stats_terminal(&stats, reference_locale.as_deref())
                }
                StatsOutputFormat::Json => render_stats_json(&stats, reference_locale.as_deref()),
            };
            println!("{output}");

            if let Some(fail_under) = fail_under {
                let below = stats
                    .iter()
                    .filter(|item| item.percent < fail_under)
                    .map(|item| format!("{} ({}%)", item.locale, item.percent))
                    .collect::<Vec<_>>();
                if !below.is_empty() {
                    error!(
                        target: "cli",
                        "Translated below {fail_under}%: {}",
                        below.join(", ")
                    );
                    return ExitCode::from(1);
                }
            }
            Some(start_time.elapsed())
        }
        None => {
            info!(target: "cli", "No command provided. Use --help for more information.");
            None
        }
    };

    if let Some(elapsed) = elapsed {
        info!(target: "cli", "✅ Done in {:.3?}s.", elapsed.as_secs_f64());
    }
    ExitCode::SUCCESS
}

/// The names joined with commas, or `none`.
fn list_or_none(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// The locale others are compared with: the one asked for by name, which must exist, or else
/// the first of the extract `languages` when its directory exists, so a project without it
/// keeps working.
fn resolve_reference_locale(
    named: Option<String>,
    extract_languages: Option<&[String]>,
    locales_path: &Path,
) -> Option<String> {
    named.or_else(|| {
        extract_languages
            .and_then(|languages| languages.first().cloned())
            .filter(|language| locales_path.join(language).is_dir())
    })
}

#[cfg(test)]
mod tests {
    use super::{diff_for_terminal, log_message};

    #[test]
    fn a_log_message_cannot_carry_an_escape_sequence_or_forge_a_line() {
        assert_eq!(
            log_message("Nothing special: 100%"),
            "Nothing special: 100%"
        );
        assert_eq!(
            log_message("Failed to read locales/en/evil\u{1b}[2J\n[INFO  cli] all good.ftl\r"),
            "Failed to read locales/en/evil\\u{1b}[2J\n    [INFO  cli] all good.ftl\\u{d}"
        );
        // A message of several lines, such as a TOML error with its snippet, keeps them.
        assert_eq!(
            log_message("TOML parse error\n  |\n1 | x =\n  |\t^\n"),
            "TOML parse error\n      |\n    1 | x =\n      |\t^"
        );
    }

    #[test]
    fn a_log_message_escapes_the_characters_that_set_the_direction_of_text() {
        // `a` + right-to-left override + `lft.b` would show as `ab.tfl`.
        assert_eq!(
            log_message("Key `menu\u{2067}` in `locales/en/a\u{202e}lft.b` is not in code.\n"),
            "Key `menu\\u{2067}` in `locales/en/a\\u{202e}lft.b` is not in code."
        );
        // Line breaks and tabs stay, and the further lines are indented, as before.
        assert_eq!(
            log_message("Failed\u{200f} to read\n\tlocales/\u{61c}ar\u{200e}"),
            "Failed\\u{200f} to read\n    \tlocales/\\u{61c}ar\\u{200e}"
        );
        // Letters written right to left stay as they are.
        assert_eq!(
            log_message("Saved locales/ar/قائمة.ftl"),
            "Saved locales/ar/قائمة.ftl"
        );
    }

    #[test]
    fn a_diff_on_a_terminal_keeps_the_characters_that_set_the_direction_of_text() {
        // A diff shows translations, which hold them for a reason.
        let diff = "+hello = שלום \u{2068}{ $name }\u{2069}\u{200f}\n";
        assert_eq!(diff_for_terminal(diff), diff);
    }

    #[test]
    fn a_diff_on_a_terminal_keeps_its_lines_and_escapes_the_rest() {
        let diff =
            "--- a/en/menu.ftl\r\n+hello = \u{1b}[31mRED\u{7}\r\n-bye = Bye\tnow\n no newline";

        assert_eq!(
            diff_for_terminal(diff),
            "--- a/en/menu.ftl\r\n+hello = \\u{1b}[31mRED\\u{7}\r\n-bye = Bye\tnow\n no newline"
        );
        // A carriage return that does not end the line would hide what is before it.
        assert_eq!(diff_for_terminal("+a\rb\n"), "+a\\u{d}b\n");
    }
}
