use crate::config::ConfigSampleCommand;
use clap::{Parser, Subcommand};
use extractor::ftl::consts::{CommentsKeyModes, LineEndings};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "ftl", version, about)]
pub(crate) struct Cli {
    /// Path to pyproject.toml with [tool.ftl-extract.<command>] config
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,

    /// Verbose output
    #[arg(short = 'v', long, global = true, default_value_t = false)]
    pub(crate) verbose: bool,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Print a sample pyproject.toml configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },
    /// Find translation keys in Python code and update the .ftl files
    Extract {
        /// Path to the code directory
        #[arg()]
        code_path: Option<PathBuf>,

        /// Path to the locales directory
        #[arg()]
        locales_path: Option<PathBuf>,

        /// Language codes to extract
        #[arg(short = 'l', long)]
        language: Vec<String>,

        /// Names of function that is used to get translation
        #[arg(short = 'k', long)]
        i18n_keys: Vec<String>,

        /// Append names of function that is used to get translation
        #[arg(short = 'K', long, default_values_t = Vec::<String>::new())]
        i18n_keys_append: Vec<String>,

        /// Prefix names of function that is used to get translation. `self.i18n.*()`
        #[arg(short = 'p', long, default_values_t = Vec::<String>::new())]
        i18n_keys_prefix: Vec<String>,

        /// Exclude directories
        #[arg(short = 'e', long)]
        exclude_dirs: Vec<String>,

        /// Append directories to exclude
        #[arg(short = 'E', long, default_values_t = Vec::<String>::new())]
        exclude_dirs_append: Vec<String>,

        /// Ignore attributes, e.g. `i18n.set_locale()`
        #[arg(short = 'i', long)]
        ignore_attributes: Vec<String>,

        /// Append attributes to ignore
        #[arg(short = 'I', long, default_values_t = Vec::<String>::new())]
        ignore_attributes_append: Vec<String>,

        /// Ignore kwargs, like `when` from `aiogram_dialog.I18nFormat(..., when=...)`
        #[arg(long)]
        ignore_kwargs: Vec<String>,

        /// Default FTL filename
        #[arg(long)]
        default_ftl_file: Option<PathBuf>,

        /// Comment keys mode
        #[arg(long, value_enum)]
        comment_keys_mode: Option<CommentsKeyModes>,

        /// Line endings in output FTL files
        #[arg(long, value_enum)]
        line_endings: Option<LineEndings>,

        /// Dry run, do not write to files
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Print a unified diff of every .ftl file that changes, or with --dry-run would change
        #[arg(long, default_value_t = false)]
        diff: bool,

        /// Do not read or write the extraction cache (it is on by default)
        #[arg(long, default_value_t = false)]
        no_cache: bool,

        /// Directory or file path for the extraction cache
        #[arg(long, conflicts_with = "no_cache")]
        cache_path: Option<PathBuf>,

        /// Clear the extraction cache before running
        #[arg(long, default_value_t = false, conflicts_with = "no_cache")]
        clear_cache: bool,

        /// Skip Python files that cannot be read or parsed instead of aborting
        #[arg(long, default_value_t = false)]
        allow_parse_errors: bool,

        /// Do not free parsed entries before exiting: faster on large projects, the OS reclaims
        /// the memory when the process ends
        #[arg(long, default_value_t = false)]
        leak_memory: bool,
    },
    /// Generate a .pyi stub from the .ftl files of one locale
    Stub {
        /// Path to the FTL files directory
        #[arg()]
        locales_path: Option<PathBuf>,

        /// Path for the .pyi stub file
        #[arg()]
        stub_path: Option<PathBuf>,

        /// Export intermediate tree structure as JSON
        #[arg(long, default_value_t = false)]
        export_tree: bool,
    },
    /// Validate translations against each other and the Python code
    Check {
        /// Path to locales directory containing locale folders (e.g. en, uk)
        #[arg()]
        locales_path: Option<PathBuf>,

        /// Path to Python code for checks that inspect source usage
        #[arg(long)]
        code_path: Option<PathBuf>,

        /// Checks to run
        #[arg(long = "check", value_enum)]
        checks: Vec<CheckKind>,

        /// Locale codes to check
        #[arg(short = 'l', long = "language", default_values_t = Vec::<String>::new())]
        language: Vec<String>,

        /// Locale the `parity` and `variables` checks compare the others with; defaults to the
        /// first of `languages` in `[tool.ftl-extract.extract]`
        #[arg(long)]
        reference_locale: Option<String>,

        /// Suggest translations from these locales
        #[arg(long, default_values_t = Vec::<String>::new())]
        suggest_from: Vec<String>,

        /// Minimum diagnostic severity that should fail the command
        #[arg(long, value_enum, default_values_t = Vec::<FailSeverity>::new())]
        fail_on: Vec<FailSeverity>,

        /// Override the severity of a check, e.g. `--severity stale=error`
        #[arg(long, value_name = "CHECK=SEVERITY", default_values_t = Vec::<String>::new())]
        severity: Vec<String>,

        /// Format printed to stdout: `github` turns every problem into a GitHub Actions
        /// annotation
        #[arg(long, value_enum)]
        output_format: Option<CheckOutputFormat>,

        /// Report path for batch processing
        #[arg(long)]
        report_path: Option<PathBuf>,

        /// Format for report file
        #[arg(long, value_enum)]
        report_format: Option<CheckReportFormat>,

        /// Do not read or write the extraction cache, e.g. on a read-only checkout
        #[arg(long, default_value_t = false)]
        no_cache: bool,
    },
    /// Rename a message in the Python code and in every locale
    Rename {
        /// The message to rename
        #[arg()]
        old_key: String,

        /// Its new name; the same name with --to only moves it
        #[arg()]
        new_key: String,

        /// Move the message to this .ftl file, as `_path=` writes it, e.g. `menu.ftl`
        #[arg(long, value_name = "FILE")]
        to: Option<String>,

        /// Path to the code directory; defaults to the extract section's `code-path`
        #[arg(long)]
        code_path: Option<PathBuf>,

        /// Path to the locales directory; defaults to the extract section's `locales-path`
        #[arg(long)]
        locales_path: Option<PathBuf>,

        /// Rename only in this locale. Repeatable. Default: every locale directory
        #[arg(short = 'l', long = "language", default_values_t = Vec::<String>::new())]
        language: Vec<String>,

        /// Rewrite `i18n.menu.title()` to `i18n.get("new-key")` when the new name cannot be
        /// written as attributes
        #[arg(long, default_value_t = false)]
        rewrite_attribute_calls: bool,

        /// Do not write any file
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Print a unified diff of every file that changes, or with --dry-run would change
        #[arg(long, default_value_t = false)]
        diff: bool,
    },
    /// Show how far each locale is translated
    Stats {
        /// Path to locales directory containing locale folders (e.g. en, uk)
        #[arg()]
        locales_path: Option<PathBuf>,

        /// Locale codes to show
        #[arg(short = 'l', long = "language", default_values_t = Vec::<String>::new())]
        language: Vec<String>,

        /// Locale whose messages the others are measured against; defaults to the check
        /// section's `reference-locale`, then to the first of the extract section's `languages`
        #[arg(long)]
        reference_locale: Option<String>,

        /// Format printed to stdout
        #[arg(long, value_enum)]
        output_format: Option<StatsOutputFormat>,

        /// Exit with 1 when a shown locale is translated below this percent
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(0..=100))]
        fail_under: Option<u8>,
    },
}

#[derive(PartialEq, Clone, Debug, clap::ValueEnum)]
pub(crate) enum StatsOutputFormat {
    Terminal,
    Json,
}

#[derive(Subcommand)]
pub(crate) enum ConfigCommands {
    /// Print the sample for all commands, or for one with --command
    Sample {
        /// Print only one command-specific pyproject.toml section
        #[arg(long, value_enum)]
        command: Option<ConfigSampleCommand>,
    },
}

#[derive(PartialEq, Eq, Clone, Debug, clap::ValueEnum)]
pub(crate) enum CheckKind {
    All,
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

#[derive(PartialEq, Clone, Debug, clap::ValueEnum)]
pub(crate) enum CheckReportFormat {
    Terminal,
    Json,
}

#[derive(PartialEq, Clone, Debug, clap::ValueEnum)]
pub(crate) enum CheckOutputFormat {
    Terminal,
    Json,
    Github,
}

#[derive(PartialEq, Clone, Debug, clap::ValueEnum)]
pub(crate) enum FailSeverity {
    Error,
    Warn,
}
