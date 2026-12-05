//! `ftl rename`: renames a message in every locale and at every call site in the code, and
//! optionally moves it to another `.ftl` file.
//!
//! Everything is computed and checked in memory first: the edited code is matched again and the
//! edited locales are parsed again. Only then are files written, so a refused rename changes
//! nothing.

use crate::ftl::code_extractor::{
    build_exclude_matcher, extract_fluent_keys, find_py_files, kwargs_from_key, may_call_i18n_key,
};
use crate::ftl::consts::LineEndings;
use crate::ftl::diagnostics::KeyPattern;
use crate::ftl::ftl_extractor::normalize_line_endings;
use crate::ftl::ftl_path;
use crate::ftl::matcher::{
    FluentEntry, FluentKey, I18nMatcher, KeySite, KeySiteForm, PathArgument,
};
use crate::ftl::process::serializer::generate_ftl;
use crate::ftl::utils::{FastHashSet, FtlFileDiff};
use anyhow::{Context, Result, bail};
use common::{FtlWalk, ftl_files, write_atomically};
use fluent_syntax::ast::{
    CallArguments, Entry, Expression, InlineExpression, Pattern, PatternElement, Resource,
};
use rayon::prelude::*;
use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
use ruff_text_size::{TextRange, TextSize};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct RenameConfig {
    pub old_key: String,
    pub new_key: String,
    /// `--to`: the `.ftl` file, or directory, to move the message to, as written in `_path=`.
    pub to: Option<String>,
    pub code_path: PathBuf,
    pub locales_path: PathBuf,
    /// The locales to rename in; empty for every locale directory.
    pub languages: Vec<String>,
    pub i18n_keys: FastHashSet<String>,
    pub i18n_keys_prefix: FastHashSet<String>,
    pub exclude_dirs: FastHashSet<String>,
    pub ignore_attributes: FastHashSet<String>,
    pub ignore_kwargs: FastHashSet<String>,
    pub default_ftl_file: PathBuf,
    pub line_endings: LineEndings,
    /// Rewrite `i18n.menu.title()` to `i18n.get("new-key")` when the new key cannot be written
    /// as attributes.
    pub rewrite_attribute_calls: bool,
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RenameReport {
    /// Every file that changes, or with `dry_run` would change, sorted by path.
    pub changes: Vec<FtlFileDiff>,
    /// Calls rewritten in the code.
    pub code_sites: usize,
    /// Locales that define the message, and those that do not.
    pub renamed_in: Vec<String>,
    pub missing_in: Vec<String>,
    /// References to the message rewritten in the locales.
    pub references: usize,
    pub warnings: Vec<String>,
}

pub fn rename(config: &RenameConfig) -> Result<RenameReport> {
    let old = config.old_key.as_str();
    let new = config.new_key.as_str();
    validate_names(config)?;
    let to = config
        .to
        .as_deref()
        .map(|to| resolve_to(to, &config.default_ftl_file))
        .transpose()?;

    let code = rename_in_code(config, to.as_ref())?;
    let locales = rename_in_locales(config, to.as_ref())?;

    if code.sites == 0 && locales.renamed_in.is_empty() && locales.references == 0 {
        bail!("Fluent key `{old}` is neither used in code nor defined in a locale");
    }

    let mut warnings = Vec::new();
    // A message only an f-string keeps would be commented out by the next `extract`.
    let old_file = code
        .old_path
        .clone()
        .or_else(|| locales.old_file.clone())
        .unwrap_or_else(|| config.default_ftl_file.clone());
    let new_file = to.clone().unwrap_or_else(|| old_file.clone());
    for pattern in &code.patterns {
        if pattern.matches(old, &old_file) && !pattern.matches(new, &new_file) {
            warnings.push(format!(
                "`{old}` matches the f-string key `{}` at {}, but `{new}` in {} does not: \
                 unless code uses `{new}`, `ftl extract` will comment it out",
                pattern.pattern,
                pattern.code_location,
                new_file.display()
            ));
        }
    }

    let mut changes = code.changes;
    changes.extend(locales.changes);
    changes.sort_by(|a, b| a.path.cmp(&b.path));

    if !config.dry_run {
        write_changes(&changes)?;
    }

    Ok(RenameReport {
        changes,
        code_sites: code.sites,
        renamed_in: locales.renamed_in,
        missing_in: locales.missing_in,
        references: locales.references,
        warnings,
    })
}

fn validate_names(config: &RenameConfig) -> Result<()> {
    let old = config.old_key.as_str();
    let new = config.new_key.as_str();
    if old.starts_with('-') || new.starts_with('-') {
        bail!("`ftl rename` renames messages; terms such as `{old}` are not supported");
    }
    for key in [old, new] {
        if !ftl_path::is_fluent_identifier(key) {
            bail!(
                "`{key}` is not a Fluent identifier: it must start with a Latin letter and hold \
                 only Latin letters, digits, `-` and `_`"
            );
        }
    }
    if old == new && config.to.is_none() {
        bail!("The new key is the old one; pass --to to move `{old}` to another file");
    }
    Ok(())
}

/// The `.ftl` file `--to` names, relative to the locale directory, as `_path=` resolves it.
fn resolve_to(to: &str, default_ftl_file: &Path) -> Result<PathBuf> {
    if let Some(error) = ftl_path::raw_ftl_path_error(to) {
        bail!("--to {to:?} {error}; it must name a .ftl file inside the locale directory");
    }
    if to.is_empty() || to.contains(['"', '\'', '\\']) {
        bail!("--to {to:?} must be a non-empty path with `/` and no quotes or backslashes");
    }
    // `./menu.ftl` or `pages//menu.ftl` would not compare equal to the file they name.
    if to
        .split('/')
        .any(|segment| segment.is_empty() || segment == ".")
    {
        bail!(
            "--to {to:?} has an empty or `.` segment; write it as `menu.ftl` or `pages/menu.ftl`"
        );
    }
    let mut path = PathBuf::from(to);
    if path.extension().is_none() {
        path.push(default_ftl_file);
    }
    if !ftl_path::is_ftl_file(&path) {
        bail!("--to {to:?} is not a .ftl file or a directory");
    }
    Ok(path)
}

// ----------------------------------------------------------------------------------------------
// Code

struct CodeRename {
    changes: Vec<FtlFileDiff>,
    sites: usize,
    /// The file the code puts the old key in, when the code uses it.
    old_path: Option<PathBuf>,
    patterns: Vec<KeyPattern>,
}

fn rename_in_code(config: &RenameConfig, to: Option<&PathBuf>) -> Result<CodeRename> {
    let old = config.old_key.as_str();
    let new = config.new_key.as_str();

    let extraction = extract_fluent_keys(
        &config.code_path,
        config.i18n_keys.clone(),
        config.i18n_keys_prefix.clone(),
        &config.exclude_dirs,
        config.ignore_attributes.clone(),
        config.ignore_kwargs.clone(),
        &config.default_ftl_file,
        false,
        None,
        false,
    )?;
    if !extraction.diagnostics.is_empty() {
        let mut message = format!(
            "Rename aborted: {} problem(s) found in Python sources, nothing was written.",
            extraction.diagnostics.len()
        );
        for diagnostic in &extraction.diagnostics {
            let _ = write!(message, "\n  - {diagnostic}");
        }
        bail!(message);
    }
    if old != new
        && let Some(used) = extraction.keys.get(new)
    {
        bail!(
            "Fluent key `{new}` is already used in code{}",
            used.source_location
                .as_ref()
                .map(|location| format!(" at {location}"))
                .unwrap_or_default()
        );
    }
    let old_path = extraction
        .keys
        .get(old)
        .map(|key| key.path.as_ref().clone());

    let exclude_matcher = build_exclude_matcher(&config.code_path, &config.exclude_dirs)?;
    let files = find_py_files(&config.code_path, &exclude_matcher);
    let edited = files
        .par_iter()
        .map(|file| edit_file(config, to, &file.path))
        .collect::<Result<Vec<_>>>()?;

    let mut changes = Vec::new();
    let mut sites = 0;
    let mut refused = Vec::new();
    for file in edited.into_iter().flatten() {
        match file {
            FileEdit::Changed { diff, sites: count } => {
                sites += count;
                changes.push(diff);
            }
            FileEdit::Refused(reasons) => refused.extend(reasons),
        }
    }
    if !refused.is_empty() {
        refused.sort();
        let mut message = format!(
            "Rename aborted: {} call(s) cannot be rewritten, nothing was written.",
            refused.len()
        );
        for reason in &refused {
            let _ = write!(message, "\n  - {reason}");
        }
        bail!(message);
    }

    Ok(CodeRename {
        changes,
        sites,
        old_path,
        patterns: extraction.patterns,
    })
}

enum FileEdit {
    Changed {
        diff: FtlFileDiff,
        sites: usize,
    },
    /// Calls that cannot be rewritten, as `location: why`.
    Refused(Vec<String>),
}

/// Rewrites the calls of the old key in one file. `None` when the file has none.
fn edit_file(config: &RenameConfig, to: Option<&PathBuf>, path: &Path) -> Result<Option<FileEdit>> {
    let content = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    if !may_call_i18n_key(&content, &config.i18n_keys) {
        return Ok(None);
    }
    // Files that do not parse were reported by the extraction already.
    let source = String::from_utf8(content)
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    let module = ruff_python_parser::parse_module(&source)
        .map_err(|err| anyhow::anyhow!("Failed to parse {}: {}", path.display(), err.error))?;

    let mut matcher = matcher(config, path, &source).record_sites_of(&config.old_key);
    matcher.visit_body(module.suite());
    if matcher.sites.is_empty() {
        // Every call that adds a key records its site; a key without one would stay behind.
        if matcher.fluent_keys.contains_key(&config.old_key) {
            bail!(
                "Rename aborted, nothing was written: a call of `{}` in {} was not found to \
                 rewrite. Please report this.",
                config.old_key,
                path.display()
            );
        }
        return Ok(None);
    }
    let old_entry = matcher.fluent_keys.get(&config.old_key).cloned();
    let sites = std::mem::take(&mut matcher.sites);

    let mut edits = Vec::new();
    let mut refused = Vec::new();
    for site in &sites {
        match site_edits(config, to, &source, site) {
            Ok(site_edits) => edits.extend(site_edits),
            Err(reason) => refused.push(format!("{}: {reason}", site.location)),
        }
    }
    if !refused.is_empty() {
        return Ok(Some(FileEdit::Refused(refused)));
    }

    let edited = apply_edits(&source, edits);
    verify_edited_code(config, to, path, &edited, old_entry.as_ref(), sites.len())?;
    Ok(Some(FileEdit::Changed {
        diff: FtlFileDiff {
            path: path.to_path_buf(),
            old: Some(source),
            new: Some(edited),
        },
        sites: sites.len(),
    }))
}

fn matcher<'a>(config: &'a RenameConfig, path: &Path, source: &'a str) -> I18nMatcher<'a> {
    I18nMatcher::new(
        path.to_path_buf(),
        source,
        config.default_ftl_file.clone(),
        &config.i18n_keys,
        &config.i18n_keys_prefix,
        &config.ignore_attributes,
        &config.ignore_kwargs,
    )
}

/// One replacement in a source file: `range` becomes `text`. An empty range inserts.
struct Edit {
    range: TextRange,
    text: String,
}

/// The edits that make `site` name the new key, and with `--to` the new file. `Err` says why the
/// call cannot be rewritten.
fn site_edits(
    config: &RenameConfig,
    to: Option<&PathBuf>,
    source: &str,
    site: &KeySite,
) -> std::result::Result<Vec<Edit>, String> {
    let new = config.new_key.as_str();
    let mut edits = Vec::new();
    // Whether a key argument is inserted, so a `_path=` inserted after it needs a comma.
    let mut key_inserted = false;

    match &site.form {
        KeySiteForm::Literal(Some(range)) | KeySiteForm::FString(range) => {
            if config.old_key != config.new_key {
                edits.push(Edit {
                    range: *range,
                    text: string_literal_like(&source[*range], new),
                });
            }
        }
        KeySiteForm::Literal(None) => {
            return Err("the key is split into several string literals; join them first".into());
        }
        KeySiteForm::Attributes(ranges) => {
            if config.old_key != config.new_key {
                let (Some(first), Some(last)) = (ranges.first(), ranges.last()) else {
                    return Err("the call has no attribute to rename".into());
                };
                let segments = new.split('-').collect::<Vec<_>>();
                if attribute_segments_fit(config, &segments) {
                    if segments.len() == ranges.len() {
                        for (range, segment) in ranges.iter().zip(&segments) {
                            edits.push(Edit {
                                range: *range,
                                text: (*segment).to_string(),
                            });
                        }
                    } else {
                        edits.push(Edit {
                            range: TextRange::new(first.start(), last.end()),
                            text: segments.join("."),
                        });
                    }
                } else if config.rewrite_attribute_calls {
                    edits.push(Edit {
                        range: TextRange::new(first.start(), last.end()),
                        text: "get".to_string(),
                    });
                    let open = site.arguments.start() + TextSize::from(1);
                    let separator = if site.last_argument_end.is_some() {
                        ", "
                    } else {
                        ""
                    };
                    edits.push(Edit {
                        range: TextRange::empty(open),
                        text: format!("\"{new}\"{separator}"),
                    });
                    key_inserted = true;
                } else {
                    return Err(format!(
                        "`{new}` cannot be written as attributes; pass --rewrite-attribute-calls \
                         or set `rewrite-attribute-calls = true` to call `.get(\"{new}\")` here"
                    ));
                }
            }
        }
    }

    if let Some(to) = to {
        let written = config.to.as_deref().unwrap_or_default();
        match &site.path {
            Some(PathArgument::Literal(range)) => edits.push(Edit {
                range: *range,
                text: string_literal_like(&source[*range], written),
            }),
            Some(PathArgument::Other) => {
                return Err("`_path=` is not a string literal, so it cannot be set to --to".into());
            }
            None if to.as_path() == config.default_ftl_file.as_path() => {}
            None => match site.last_argument_end {
                Some(end) => edits.push(Edit {
                    range: TextRange::empty(end),
                    text: format!(", _path=\"{written}\""),
                }),
                None => {
                    let close = site.arguments.end() - TextSize::from(1);
                    let separator = if key_inserted { ", " } else { "" };
                    edits.push(Edit {
                        range: TextRange::empty(close),
                        text: format!("{separator}_path=\"{written}\""),
                    });
                }
            },
        }
    }
    Ok(edits)
}

/// `value` as a string literal written like `literal`: same prefix (without `f`) and quotes.
fn string_literal_like(literal: &str, value: &str) -> String {
    let quote_start = literal.find(['"', '\'']).unwrap_or(0);
    let prefix: String = literal[..quote_start]
        .chars()
        .filter(|c| !matches!(c, 'f' | 'F'))
        .collect();
    let rest = &literal[quote_start..];
    let quote = if rest.starts_with("\"\"\"") || rest.starts_with("'''") {
        &rest[..3]
    } else {
        rest.get(..1).unwrap_or("\"")
    };
    format!("{prefix}{quote}{value}{quote}")
}

const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Whether `i18n.<segments joined by .>()` is a valid call that names the key again.
fn attribute_segments_fit(config: &RenameConfig, segments: &[&str]) -> bool {
    let is_identifier = |segment: &str| {
        let mut chars = segment.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !PYTHON_KEYWORDS.contains(&segment)
    };
    segments.iter().all(|segment| is_identifier(segment))
        // `i18n.get()` reads its key from the arguments, and the first attribute must not be one
        // the matcher ignores.
        && segments != ["get"]
        && segments
            .first()
            .is_none_or(|first| !config.ignore_attributes.contains(*first))
}

/// `source` with every edit applied. Edits at the same position keep their order.
fn apply_edits(source: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|edit| edit.range.start());
    let mut result = String::with_capacity(source.len() + 64);
    let mut position = 0;
    for edit in edits {
        let start = edit.range.start().to_usize();
        result.push_str(&source[position..start]);
        result.push_str(&edit.text);
        position = edit.range.end().to_usize();
    }
    result.push_str(&source[position..]);
    result
}

/// Matches the edited file again: the old key is gone, the new one is there with the same
/// variables, in the expected file, at as many calls, and nothing else broke.
fn verify_edited_code(
    config: &RenameConfig,
    to: Option<&PathBuf>,
    path: &Path,
    edited: &str,
    old_entry: Option<&FluentKey>,
    sites: usize,
) -> Result<()> {
    let failure = |what: &str| {
        anyhow::anyhow!(
            "Rename aborted, nothing was written: the rewritten {} {what}. Please report this.",
            path.display()
        )
    };
    let module = ruff_python_parser::parse_module(edited).map_err(|_| failure("does not parse"))?;
    let mut matcher = matcher(config, path, edited).record_sites_of(&config.new_key);
    matcher.visit_body(module.suite());
    if !matcher.diagnostics.is_empty() {
        return Err(failure("has extraction problems"));
    }
    if config.old_key != config.new_key && matcher.fluent_keys.contains_key(&config.old_key) {
        return Err(failure("still uses the old key"));
    }
    if matcher.sites.len() != sites {
        return Err(failure("names the new key at another number of calls"));
    }
    let (Some(new_entry), Some(old_entry)) = (matcher.fluent_keys.get(&config.new_key), old_entry)
    else {
        return Err(failure("does not use the new key"));
    };
    let expected_path = to.unwrap_or(old_entry.path.as_ref());
    if new_entry.path.as_ref() != expected_path {
        return Err(failure("puts the new key in another file"));
    }
    if kwargs_from_key(new_entry) != kwargs_from_key(old_entry) {
        return Err(failure("passes other variables"));
    }
    Ok(())
}

// ----------------------------------------------------------------------------------------------
// Locales

struct LocaleRename {
    changes: Vec<FtlFileDiff>,
    renamed_in: Vec<String>,
    missing_in: Vec<String>,
    references: usize,
    /// The file the first locale that defines the message keeps it in.
    old_file: Option<PathBuf>,
}

/// One `.ftl` file of a locale, parsed.
struct LocaleFile {
    /// Relative to the locale directory.
    relative: PathBuf,
    /// `None` for a file `--to` creates.
    original: Option<String>,
    resource: Resource<String>,
    changed: bool,
}

fn rename_in_locales(config: &RenameConfig, to: Option<&PathBuf>) -> Result<LocaleRename> {
    let mut result = LocaleRename {
        changes: Vec::new(),
        renamed_in: Vec::new(),
        missing_in: Vec::new(),
        references: 0,
        old_file: None,
    };
    for locale in locales(config)? {
        let locale_dir = config.locales_path.join(&locale);
        let (changes, defined_in, references) = rename_in_locale(config, to, &locale_dir)?;
        match defined_in {
            Some(file) => {
                result.old_file.get_or_insert(file);
                result.renamed_in.push(locale);
            }
            None => result.missing_in.push(locale),
        }
        result.references += references;
        result.changes.extend(changes);
    }
    Ok(result)
}

/// The locales to rename in: those asked for, each of which must exist, or every directory under
/// the locales path that is not hidden.
fn locales(config: &RenameConfig) -> Result<Vec<String>> {
    if !config.languages.is_empty() {
        for locale in &config.languages {
            if !config.locales_path.join(locale).is_dir() {
                bail!(
                    "Locale `{locale}` does not exist in {}",
                    config.locales_path.display()
                );
            }
        }
        return Ok(config.languages.clone());
    }
    let mut locales = fs::read_dir(&config.locales_path)
        .with_context(|| format!("Failed to read {}", config.locales_path.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect::<Vec<_>>();
    locales.sort();
    Ok(locales)
}

/// Renames the message in one locale. Returns the changed files, the file that defined the
/// message, if any, and how many references were rewritten.
fn rename_in_locale(
    config: &RenameConfig,
    to: Option<&PathBuf>,
    locale_dir: &Path,
) -> Result<(Vec<FtlFileDiff>, Option<PathBuf>, usize)> {
    let old = config.old_key.as_str();
    let new = config.new_key.as_str();

    let mut files = ftl_files(locale_dir, FtlWalk::Filtered)?
        .into_iter()
        .map(|path| {
            let content = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let resource = fluent_syntax::parser::parse(content.clone()).map_err(|_| {
                anyhow::anyhow!(
                    "{} does not parse; run `ftl check --check syntax`",
                    path.display()
                )
            })?;
            Ok(LocaleFile {
                relative: path.strip_prefix(locale_dir).unwrap_or(&path).to_path_buf(),
                original: Some(content),
                resource,
                changed: false,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let definitions = files
        .iter()
        .enumerate()
        .flat_map(|(index, file)| {
            file.resource
                .body
                .iter()
                .enumerate()
                .filter(|(_, entry)| matches!(entry, Entry::Message(m) if m.id.name == old))
                .map(move |(position, _)| (index, position))
        })
        .collect::<Vec<_>>();
    if definitions.len() > 1 {
        bail!(
            "Fluent key `{old}` is defined more than once in {}; run `ftl check --check duplicates`",
            locale_dir.display()
        );
    }
    if old != new
        && let Some(file) = files.iter().find(|file| {
            file.resource
                .body
                .iter()
                .any(|entry| matches!(entry, Entry::Message(m) if m.id.name == new))
        })
    {
        bail!(
            "Fluent key `{new}` is already defined in {}",
            locale_dir.join(&file.relative).display()
        );
    }
    let defined_in = definitions
        .first()
        .map(|&(index, _)| files[index].relative.clone());

    // Rename the definition and every reference to it.
    let mut references = 0;
    if old != new {
        for file in &mut files {
            let mut renamed = 0;
            for entry in &mut file.resource.body {
                match entry {
                    Entry::Message(message) => {
                        if message.id.name == old {
                            message.id.name = new.to_string();
                            file.changed = true;
                        }
                        if let Some(value) = &mut message.value {
                            renamed += rename_references(value, old, new);
                        }
                        for attribute in &mut message.attributes {
                            renamed += rename_references(&mut attribute.value, old, new);
                        }
                    }
                    Entry::Term(term) => {
                        renamed += rename_references(&mut term.value, old, new);
                        for attribute in &mut term.attributes {
                            renamed += rename_references(&mut attribute.value, old, new);
                        }
                    }
                    _ => {}
                }
            }
            file.changed |= renamed > 0;
            references += renamed;
        }
    }

    // Move the definition to the `--to` file.
    if let (Some(to), Some(&(index, position))) = (to, definitions.first())
        && files[index].relative != *to
    {
        let entry = files[index].resource.body.remove(position);
        files[index].changed = true;
        let target = match files.iter().position(|file| file.relative == *to) {
            Some(target) => target,
            None => {
                // A file that exists but was not read (hidden, ignored, or named in another
                // case on a case-insensitive disk) would be overwritten with this one message.
                let target = locale_dir.join(to);
                if fs::symlink_metadata(&target).is_ok() {
                    bail!(
                        "--to {} exists but is not one of the .ftl files `ftl` reads (hidden, \
                         ignored, or spelled in another case); nothing was written",
                        target.display()
                    );
                }
                files.push(LocaleFile {
                    relative: to.clone(),
                    original: None,
                    resource: Resource { body: Vec::new() },
                    changed: true,
                });
                files.len() - 1
            }
        };
        files[target].resource.body.push(entry);
        files[target].changed = true;
    }

    let mut changes = Vec::new();
    for file in files.into_iter().filter(|file| file.changed) {
        if let Err(error) = ftl_path::check_write_path(locale_dir, &file.relative) {
            bail!("Refusing to write: {error}");
        }
        // Only a `--to` move takes entries away: a file it leaves with none is deleted.
        if file.resource.body.is_empty() && file.original.is_some() {
            changes.push(FtlFileDiff {
                path: locale_dir.join(&file.relative),
                old: file.original,
                new: None,
            });
            continue;
        }
        let content = serialize(&file.resource, &file.relative, &config.line_endings);
        if fluent_syntax::parser::parse(content.clone()).is_err() {
            bail!(
                "Rename aborted, nothing was written: the rewritten {} does not parse. Please \
                 report this.",
                locale_dir.join(&file.relative).display()
            );
        }
        if file.original.as_deref() == Some(content.as_str()) {
            continue;
        }
        changes.push(FtlFileDiff {
            path: locale_dir.join(&file.relative),
            old: file.original,
            new: Some(content),
        });
    }
    Ok((changes, defined_in, references))
}

/// Writes `resource` as `ftl extract` writes a file.
fn serialize(resource: &Resource<String>, relative: &Path, line_endings: &LineEndings) -> String {
    let path = Arc::new(relative.to_path_buf());
    let code_path = Arc::new(PathBuf::new());
    let keys = resource
        .body
        .iter()
        .enumerate()
        .filter_map(|(position, entry)| {
            let (name, entry) = match entry {
                Entry::Message(message) => (
                    message.id.name.clone(),
                    FluentEntry::Message(message.clone()),
                ),
                Entry::Term(term) => (term.id.name.clone(), FluentEntry::Term(term.clone())),
                Entry::Comment(comment) => (String::new(), FluentEntry::Comment(comment.clone())),
                Entry::GroupComment(comment) => {
                    (String::new(), FluentEntry::GroupComment(comment.clone()))
                }
                Entry::ResourceComment(comment) => {
                    (String::new(), FluentEntry::ResourceComment(comment.clone()))
                }
                Entry::Junk { .. } => return None,
            };
            Some(FluentKey::new(
                code_path.clone(),
                name,
                entry,
                path.clone(),
                Some(position),
            ))
        })
        .collect::<Vec<_>>();
    normalize_line_endings(generate_ftl(&keys), line_endings)
}

/// Rewrites `{ old }` and `{ old.attr }` to `new` in `pattern`; returns how many it rewrote.
fn rename_references(pattern: &mut Pattern<String>, old: &str, new: &str) -> usize {
    let mut count = 0;
    for element in &mut pattern.elements {
        if let PatternElement::Placeable { expression } = element {
            count += rename_in_expression(expression, old, new);
        }
    }
    count
}

fn rename_in_expression(expression: &mut Expression<String>, old: &str, new: &str) -> usize {
    match expression {
        Expression::Select { selector, variants } => {
            rename_in_inline(selector, old, new)
                + variants
                    .iter_mut()
                    .map(|variant| rename_references(&mut variant.value, old, new))
                    .sum::<usize>()
        }
        Expression::Inline(inline) => rename_in_inline(inline, old, new),
    }
}

fn rename_in_inline(inline: &mut InlineExpression<String>, old: &str, new: &str) -> usize {
    match inline {
        InlineExpression::MessageReference { id, .. } if id.name == old => {
            id.name = new.to_string();
            1
        }
        InlineExpression::FunctionReference { arguments, .. } => {
            rename_in_arguments(arguments, old, new)
        }
        InlineExpression::TermReference {
            arguments: Some(arguments),
            ..
        } => rename_in_arguments(arguments, old, new),
        InlineExpression::Placeable { expression } => rename_in_expression(expression, old, new),
        _ => 0,
    }
}

fn rename_in_arguments(arguments: &mut CallArguments<String>, old: &str, new: &str) -> usize {
    arguments
        .positional
        .iter_mut()
        .map(|argument| rename_in_inline(argument, old, new))
        .sum::<usize>()
        + arguments
            .named
            .iter_mut()
            .map(|argument| rename_in_inline(&mut argument.value, old, new))
            .sum::<usize>()
}

// ----------------------------------------------------------------------------------------------
// Writing

/// Writes every change: new files first and deletions last, so that a failure while moving a
/// message leaves it in at least one file. When one fails, the error names the files already
/// written.
fn write_changes(changes: &[FtlFileDiff]) -> Result<()> {
    let mut ordered = changes.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|change| match (&change.old, &change.new) {
        (None, _) => 0,
        (Some(_), Some(_)) => 1,
        (Some(_), None) => 2,
    });
    let mut written: Vec<&Path> = Vec::new();
    for change in ordered {
        let result = match &change.new {
            Some(content) => write_atomically(&change.path, content.as_bytes()),
            None => fs::remove_file(&change.path),
        };
        if let Err(err) = result {
            let mut message = format!(
                "Failed to {} {}: {err}",
                if change.new.is_some() {
                    "write"
                } else {
                    "delete"
                },
                change.path.display()
            );
            if !written.is_empty() {
                message.push_str("\nAlready written or deleted:");
                for path in &written {
                    let _ = write!(message, "\n  - {}", Path::display(path));
                }
            }
            bail!(message);
        }
        written.push(change.path.as_path());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ftl::consts::{
        CommentsKeyModes, DEFAULT_EXCLUDE_DIRS, DEFAULT_FTL_FILENAME, DEFAULT_I18N_KEYS,
        DEFAULT_IGNORE_ATTRIBUTES, DEFAULT_IGNORE_KWARGS,
    };
    use crate::ftl::ftl_extractor::{ExtractConfig, extract};
    use pretty_assertions::assert_eq;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    /// A project in a temporary directory: `code/` and `locales/`, from `(path, content)` pairs
    /// relative to its root.
    fn project(files: &[(&str, &str)]) -> TempDir {
        let temp = TempDir::new().unwrap();
        for (path, content) in files {
            let path = temp.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        fs::create_dir_all(temp.path().join("code")).unwrap();
        temp
    }

    fn config(temp: &TempDir, old: &str, new: &str) -> RenameConfig {
        RenameConfig {
            old_key: old.to_string(),
            new_key: new.to_string(),
            to: None,
            code_path: temp.path().join("code"),
            locales_path: temp.path().join("locales"),
            languages: Vec::new(),
            i18n_keys: DEFAULT_I18N_KEYS.clone(),
            i18n_keys_prefix: FastHashSet::from_iter(["self".to_string()]),
            exclude_dirs: DEFAULT_EXCLUDE_DIRS.clone(),
            ignore_attributes: DEFAULT_IGNORE_ATTRIBUTES.clone(),
            ignore_kwargs: DEFAULT_IGNORE_KWARGS.clone(),
            default_ftl_file: PathBuf::from(DEFAULT_FTL_FILENAME),
            line_endings: LineEndings::Default,
            rewrite_attribute_calls: false,
            dry_run: false,
        }
    }

    fn extract_config(temp: &TempDir, languages: &[&str]) -> ExtractConfig {
        ExtractConfig {
            code_path: temp.path().join("code"),
            locales_path: temp.path().join("locales"),
            languages: languages.iter().map(ToString::to_string).collect(),
            i18n_keys: DEFAULT_I18N_KEYS.clone(),
            i18n_keys_prefix: FastHashSet::from_iter(["self".to_string()]),
            exclude_dirs: DEFAULT_EXCLUDE_DIRS.clone(),
            ignore_attributes: DEFAULT_IGNORE_ATTRIBUTES.clone(),
            ignore_kwargs: DEFAULT_IGNORE_KWARGS.clone(),
            default_ftl_file: PathBuf::from(DEFAULT_FTL_FILENAME),
            comment_keys_mode: CommentsKeyModes::Comment,
            line_endings: LineEndings::Default,
            dry_run: false,
            diff: false,
            cache: false,
            cache_path: None,
            clear_cache: false,
            allow_parse_errors: false,
            leak_memory: false,
        }
    }

    /// Every file of the project, by path relative to its root with `/`.
    fn tree(temp: &TempDir) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        let mut pending = vec![temp.path().to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(temp.path()).unwrap();
                    files.insert(
                        relative.to_string_lossy().replace('\\', "/"),
                        fs::read_to_string(&path).unwrap(),
                    );
                }
            }
        }
        files
    }

    fn read(temp: &TempDir, path: &str) -> String {
        fs::read_to_string(temp.path().join(path)).unwrap()
    }

    #[test]
    fn test_rename_rewrites_calls_and_messages_in_every_locale() {
        let temp = project(&[
            (
                "code/app.py",
                "# Привіт\nprint(i18n.get('old-key', name=user))\nL(\"old-key\", name=x)\n\
                 self.i18n.get(\"old-key\", name=y)\ni18n.get(\"other\")\n",
            ),
            (
                "locales/en/_default.ftl",
                "# A comment\nold-key = Hi { $name }\n    .title = Title\nother = See { old-key } and { old-key.title }\n",
            ),
            ("locales/uk/_default.ftl", "other = Інше\n"),
        ]);

        let report = rename(&config(&temp, "old-key", "new-key")).unwrap();

        assert_eq!(report.code_sites, 3);
        assert_eq!(report.renamed_in, ["en"]);
        assert_eq!(report.missing_in, ["uk"]);
        assert_eq!(report.references, 2);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(
            read(&temp, "code/app.py"),
            "# Привіт\nprint(i18n.get('new-key', name=user))\nL(\"new-key\", name=x)\n\
             self.i18n.get(\"new-key\", name=y)\ni18n.get(\"other\")\n"
        );
        assert_eq!(
            read(&temp, "locales/en/_default.ftl"),
            "# A comment\nnew-key = Hi { $name }\n    .title = Title\nother = See { new-key } and { new-key.title }\n"
        );
        assert_eq!(read(&temp, "locales/uk/_default.ftl"), "other = Інше\n");
    }

    #[test]
    fn test_rename_rewrites_attribute_calls() {
        let source = "i18n.menu.title(count=1)\nself.i18n.menu.title(\n    count=2,\n)\n";
        let cases = [
            (
                "menu-subtitle",
                "i18n.menu.subtitle(count=1)\nself.i18n.menu.subtitle(\n    count=2,\n)\n",
            ),
            (
                "nav-menu-title",
                "i18n.nav.menu.title(count=1)\nself.i18n.nav.menu.title(\n    count=2,\n)\n",
            ),
            (
                "title",
                "i18n.title(count=1)\nself.i18n.title(\n    count=2,\n)\n",
            ),
        ];
        for (new, expected) in cases {
            let temp = project(&[
                ("code/app.py", source),
                ("locales/en/_default.ftl", "menu-title = { $count }\n"),
            ]);
            rename(&config(&temp, "menu-title", new)).unwrap();
            assert_eq!(read(&temp, "code/app.py"), expected, "{new}");
        }
    }

    #[test]
    fn test_rename_needs_permission_to_turn_an_attribute_call_into_get() {
        let temp = project(&[
            (
                "code/app.py",
                "i18n.menu.title(count=1)\ni18n.menu.title(**data)\n",
            ),
            ("locales/en/_default.ftl", "menu-title = { $count }\n"),
        ]);
        let before = tree(&temp);

        for new in ["menu-2fa", "menu-class", "get"] {
            let error = rename(&config(&temp, "menu-title", new))
                .unwrap_err()
                .to_string();
            assert!(error.contains("--rewrite-attribute-calls"), "{error}");
            assert!(error.contains("app.py:1:1"), "{error}");
            assert_eq!(tree(&temp), before);
        }

        let mut cfg = config(&temp, "menu-title", "menu-2fa");
        cfg.rewrite_attribute_calls = true;
        rename(&cfg).unwrap();
        assert_eq!(
            read(&temp, "code/app.py"),
            "i18n.get(\"menu-2fa\", count=1)\ni18n.get(\"menu-2fa\", **data)\n"
        );
    }

    #[test]
    fn test_rename_moves_the_message_with_to() {
        let temp = project(&[
            (
                "code/app.py",
                "i18n.get(\"hello\")\ni18n.get(\"hello\", _path=\"_default.ftl\")\n\
                 i18n.hello(\n    name=x,\n)\ni18n.get('hello', _path='old.ftl')\n",
            ),
            (
                "locales/en/_default.ftl",
                "hello = Hello { $name }\nkeep = Keep\n",
            ),
            ("locales/uk/_default.ftl", "hello = Привіт { $name }\n"),
            ("locales/uk/pages/main.ftl", "page = Page\n"),
        ]);
        // The last call puts `hello` in another file, so the code conflicts until it is fixed.
        fs::write(
            temp.path().join("code/app.py"),
            "i18n.get(\"hello\", name=1)\ni18n.get(\"hello\", _path=\"_default.ftl\", name=2)\n\
             i18n.hello(\n    name=x,\n)\n",
        )
        .unwrap();

        let mut cfg = config(&temp, "hello", "greeting");
        cfg.to = Some("pages/main.ftl".to_string());
        let report = rename(&cfg).unwrap();

        assert_eq!(report.code_sites, 3);
        assert_eq!(
            read(&temp, "code/app.py"),
            "i18n.get(\"greeting\", name=1, _path=\"pages/main.ftl\")\n\
             i18n.get(\"greeting\", _path=\"pages/main.ftl\", name=2)\n\
             i18n.greeting(\n    name=x, _path=\"pages/main.ftl\",\n)\n"
        );
        assert_eq!(read(&temp, "locales/en/_default.ftl"), "keep = Keep\n");
        assert_eq!(
            read(&temp, "locales/en/pages/main.ftl"),
            "greeting = Hello { $name }\n"
        );
        assert!(!temp.path().join("locales/uk/_default.ftl").exists());
        assert_eq!(
            read(&temp, "locales/uk/pages/main.ftl"),
            "page = Page\ngreeting = Привіт { $name }\n"
        );
    }

    #[test]
    fn test_rename_with_to_only_moves() {
        let temp = project(&[
            ("code/app.py", "i18n.hello()\n"),
            ("locales/en/_default.ftl", "hello = Hello\n"),
        ]);
        let mut cfg = config(&temp, "hello", "hello");
        cfg.to = Some("pages".to_string());
        rename(&cfg).unwrap();

        assert_eq!(read(&temp, "code/app.py"), "i18n.hello(_path=\"pages\")\n");
        assert_eq!(
            read(&temp, "locales/en/pages/_default.ftl"),
            "hello = Hello\n"
        );
        assert!(!temp.path().join("locales/en/_default.ftl").exists());
    }

    #[test]
    fn test_rename_deletes_only_a_file_the_move_leaves_without_entries() {
        let temp = project(&[
            ("code/app.py", "i18n.hello()\n"),
            ("locales/en/_default.ftl", "hello = Hello\n"),
            (
                "locales/uk/_default.ftl",
                "## Greetings\n\nhello = Привіт\n",
            ),
        ]);
        let mut cfg = config(&temp, "hello", "hello");
        cfg.to = Some("menu.ftl".to_string());

        cfg.dry_run = true;
        let report = rename(&cfg).unwrap();
        let deleted = report
            .changes
            .iter()
            .find(|change| change.new.is_none())
            .unwrap();
        assert_eq!(deleted.path, temp.path().join("locales/en/_default.ftl"));
        assert_eq!(
            deleted.unified_diff("en/_default.ftl"),
            "--- a/en/_default.ftl\n+++ /dev/null\n@@ -1 +0,0 @@\n-hello = Hello\n"
        );
        assert!(temp.path().join("locales/en/_default.ftl").exists());

        cfg.dry_run = false;
        rename(&cfg).unwrap();
        assert!(!temp.path().join("locales/en/_default.ftl").exists());
        assert_eq!(read(&temp, "locales/en/menu.ftl"), "hello = Hello\n");
        // A group comment is an entry, so the file stays.
        assert!(temp.path().join("locales/uk/_default.ftl").exists());
    }

    #[test]
    fn test_rename_get_rewrite_and_to_in_an_empty_call() {
        let temp = project(&[
            ("code/app.py", "i18n.menu.title()\n"),
            ("locales/en/_default.ftl", "menu-title = Menu\n"),
        ]);
        let mut cfg = config(&temp, "menu-title", "menu-2fa");
        cfg.rewrite_attribute_calls = true;
        cfg.to = Some("menu.ftl".to_string());
        rename(&cfg).unwrap();

        assert_eq!(
            read(&temp, "code/app.py"),
            "i18n.get(\"menu-2fa\", _path=\"menu.ftl\")\n"
        );
    }

    #[test]
    fn test_rename_refuses_and_writes_nothing() {
        let files = [
            (
                "code/app.py",
                "i18n.get(\"old\")\ni18n.get(\"used\")\ni18n.get(\"split\" \"key\")\n\
                 i18n.get(\"dyn\", _path=folder)\n",
            ),
            (
                "locales/en/_default.ftl",
                "old = Old\nused = Used\ntaken = Taken\n-brand = Brand\n",
            ),
        ];
        let cases: [(&str, &str, Option<&str>, &str); 11] = [
            ("old", "taken", None, "already defined"),
            ("old", "used", None, "already used in code"),
            ("old", "old", None, "pass --to"),
            ("-brand", "-company", None, "terms"),
            ("old", "two words", None, "not a Fluent identifier"),
            ("nowhere", "else", None, "neither used in code nor defined"),
            ("old", "new", Some("../x.ftl"), "goes up"),
            ("old", "new", Some("notes.txt"), "not a .ftl file"),
            ("dyn", "new", Some("x.ftl"), "not a string literal"),
            ("old", "new", Some("./x.ftl"), "empty or `.` segment"),
            ("old", "new", Some("pages//x.ftl"), "empty or `.` segment"),
        ];
        for (old, new, to, expected) in cases {
            let temp = project(&files);
            let before = tree(&temp);
            let mut cfg = config(&temp, old, new);
            cfg.to = to.map(ToString::to_string);
            let error = rename(&cfg).unwrap_err().to_string();
            assert!(error.contains(expected), "{old} -> {new}: {error}");
            assert_eq!(tree(&temp), before, "{old} -> {new}");
        }
    }

    #[test]
    fn test_rename_refuses_to_overwrite_a_target_it_does_not_read() {
        let temp = project(&[
            ("code/app.py", "i18n.get(\"a\")\n"),
            ("locales/en/_default.ftl", "a = A\n"),
            ("locales/en/menu.ftl", "b = B\nc = C\n"),
            ("locales/en/.gitignore", "menu.ftl\n"),
        ]);
        let before = tree(&temp);
        let mut cfg = config(&temp, "a", "a");
        cfg.to = Some("menu.ftl".to_string());

        let error = rename(&cfg).unwrap_err().to_string();

        assert!(error.contains("not one of the .ftl files"), "{error}");
        assert_eq!(tree(&temp), before);
    }

    #[cfg(windows)]
    #[test]
    fn test_rename_refuses_a_target_spelled_in_another_case() {
        let temp = project(&[
            ("code/app.py", "i18n.get(\"a\")\n"),
            ("locales/en/_default.ftl", "a = A\n"),
            ("locales/en/menu.ftl", "b = B\n"),
        ]);
        let before = tree(&temp);
        let mut cfg = config(&temp, "a", "a");
        cfg.to = Some("Menu.ftl".to_string());

        let error = rename(&cfg).unwrap_err().to_string();

        assert!(error.contains("another case"), "{error}");
        assert_eq!(tree(&temp), before);
    }

    #[test]
    fn test_rename_keeps_an_attribute_call_off_an_ignored_first_attribute() {
        let temp = project(&[
            ("code/app.py", "i18n.menu.title()\n"),
            ("locales/en/_default.ftl", "menu-title = Menu\n"),
        ]);
        let before = tree(&temp);

        let error = rename(&config(&temp, "menu-title", "set_locale-title"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be written as attributes"), "{error}");
        assert_eq!(tree(&temp), before);

        let mut cfg = config(&temp, "menu-title", "set_locale-title");
        cfg.rewrite_attribute_calls = true;
        rename(&cfg).unwrap();
        assert_eq!(
            read(&temp, "code/app.py"),
            "i18n.get(\"set_locale-title\")\n"
        );
    }

    #[test]
    fn test_rename_reaches_a_linked_locale_directory() {
        let temp = project(&[
            ("code/app.py", "i18n.get(\"hello\")\n"),
            ("locales/en/_default.ftl", "hello = Hello\n"),
            ("shared/uk/_default.ftl", "hello = Привіт\n"),
        ]);
        // One component per `join`: `mklink` reads a `/` as the start of a switch.
        ftl_path::link_dir(
            &temp.path().join("shared").join("uk"),
            &temp.path().join("locales").join("uk"),
        );

        let report = rename(&config(&temp, "hello", "greeting")).unwrap();

        assert_eq!(report.renamed_in, ["en", "uk"]);
        assert_eq!(read(&temp, "shared/uk/_default.ftl"), "greeting = Привіт\n");
    }

    #[test]
    fn test_rename_refuses_a_split_literal_of_the_key() {
        let temp = project(&[
            ("code/app.py", "i18n.get(\"he\" \"llo\")\n"),
            ("locales/en/_default.ftl", "hello = Hello\n"),
        ]);
        let before = tree(&temp);
        let error = rename(&config(&temp, "hello", "greeting"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("several string literals"), "{error}");
        assert_eq!(tree(&temp), before);
    }

    #[test]
    fn test_rename_dry_run_writes_nothing() {
        let temp = project(&[
            ("code/app.py", "i18n.hello()\n"),
            ("locales/en/_default.ftl", "hello = Hello\n"),
        ]);
        let before = tree(&temp);
        let mut cfg = config(&temp, "hello", "greeting");
        cfg.dry_run = true;
        let report = rename(&cfg).unwrap();
        assert_eq!(report.changes.len(), 2);
        assert_eq!(tree(&temp), before);
    }

    #[test]
    fn test_rename_keeps_crlf_and_round_trips() {
        let temp = project(&[
            (
                "code/app.py",
                "def f(i18n):\r\n    return i18n.get(\r\n        \"hello\",\r\n        name=1,\r\n    )\r\n",
            ),
            (
                "locales/en/_default.ftl",
                "hello = Hello { $name }\r\nbye = Bye { hello }\r\n",
            ),
        ]);
        let mut cfg = config(&temp, "hello", "greeting");
        cfg.line_endings = LineEndings::CRLF;
        let before = tree(&temp);
        rename(&cfg).unwrap();
        assert!(read(&temp, "code/app.py").contains("\"greeting\",\r\n"));
        assert_eq!(
            read(&temp, "locales/en/_default.ftl"),
            "greeting = Hello { $name }\r\nbye = Bye { greeting }\r\n"
        );

        let mut back = config(&temp, "greeting", "hello");
        back.line_endings = LineEndings::CRLF;
        rename(&back).unwrap();
        assert_eq!(tree(&temp), before);
    }

    #[test]
    fn test_extract_changes_nothing_after_a_rename() {
        let temp = project(&[
            (
                "code/app.py",
                "i18n.get(\"hello\", name=1)\ni18n.menu.title()\ni18n.get(\"bye\", _path=\"pages\")\n",
            ),
            (
                "locales/en/_default.ftl",
                "hello = Hi { $name }\nmenu-title = Menu\n",
            ),
            (
                "locales/uk/_default.ftl",
                "hello = Привіт { $name }\nmenu-title = Меню\n",
            ),
            (
                "locales/en/pages/_default.ftl",
                "bye = Bye { menu-title }\n",
            ),
            ("locales/uk/pages/_default.ftl", "bye = Бувай\n"),
        ]);
        let languages = ["en", "uk"];
        let stats = extract(extract_config(&temp, &languages)).unwrap();
        assert!(
            stats.ftl_files_changed.is_empty(),
            "{:?}",
            stats.ftl_files_changed
        );
        let before = tree(&temp);

        let mut cfg = config(&temp, "hello", "greeting");
        cfg.to = Some("pages".to_string());
        rename(&cfg).unwrap();
        rename(&config(&temp, "menu-title", "nav-title")).unwrap();
        assert_eq!(
            read(&temp, "locales/en/pages/_default.ftl"),
            "bye = Bye { nav-title }\ngreeting = Hi { $name }\n"
        );
        let stats = extract(extract_config(&temp, &languages)).unwrap();
        assert!(
            stats.ftl_files_changed.is_empty(),
            "{:?}",
            stats.ftl_files_changed
        );

        rename(&config(&temp, "nav-title", "menu-title")).unwrap();
        let mut back = config(&temp, "greeting", "hello");
        back.to = Some("_default.ftl".to_string());
        rename(&back).unwrap();
        // The moved message comes back to the end of its file, and `_path` stays written out.
        let after = tree(&temp);
        assert_eq!(
            after["code/app.py"],
            "i18n.get(\"hello\", name=1, _path=\"_default.ftl\")\ni18n.menu.title()\n\
             i18n.get(\"bye\", _path=\"pages\")\n"
        );
        assert_eq!(
            after["locales/en/pages/_default.ftl"],
            before["locales/en/pages/_default.ftl"]
        );
        let stats = extract(extract_config(&temp, &languages)).unwrap();
        assert!(
            stats.ftl_files_changed.is_empty(),
            "{:?}",
            stats.ftl_files_changed
        );
    }

    #[test]
    fn test_cached_extract_sees_a_rename_to_a_key_of_the_same_length() {
        let temp = project(&[
            (
                "code/app.py",
                "i18n.get(\"hello\")
",
            ),
            (
                "locales/en/_default.ftl",
                "hello = Hello
",
            ),
        ]);
        let cached = || {
            let mut cfg = extract_config(&temp, &["en"]);
            cfg.cache = true;
            cfg.cache_path = Some(temp.path().join("cache"));
            cfg
        };
        assert!(extract(cached()).unwrap().ftl_files_changed.is_empty());

        rename(&config(&temp, "hello", "howdy")).unwrap();

        let stats = extract(cached()).unwrap();
        assert!(
            stats.ftl_files_changed.is_empty(),
            "{:?}",
            stats.ftl_files_changed
        );
        assert_eq!(
            read(&temp, "locales/en/_default.ftl"),
            "howdy = Hello
"
        );
    }

    #[test]
    fn test_rename_warns_when_an_f_string_kept_the_old_key() {
        let temp = project(&[
            ("code/app.py", "i18n.get(f\"status-{kind}\")\n"),
            ("locales/en/_default.ftl", "status-ok = OK\n"),
        ]);
        let report = rename(&config(&temp, "status-ok", "state-ok")).unwrap();
        assert_eq!(report.code_sites, 0);
        assert_eq!(report.warnings.len(), 1);
        assert!(
            report.warnings[0].contains("status-*"),
            "{:?}",
            report.warnings
        );

        let report = rename(&config(&temp, "state-ok", "status-fine")).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn test_rename_rewrites_a_plain_f_string_key() {
        let temp = project(&[
            ("code/app.py", "i18n.get(f\"hello\")\ni18n.get(rf'hello')\n"),
            ("locales/en/_default.ftl", "hello = Hello\n"),
        ]);
        rename(&config(&temp, "hello", "greeting")).unwrap();
        assert_eq!(
            read(&temp, "code/app.py"),
            "i18n.get(\"greeting\")\ni18n.get(r'greeting')\n"
        );
    }

    #[test]
    fn test_rename_only_in_the_languages_asked_for() {
        let temp = project(&[
            ("locales/en/_default.ftl", "hello = Hello\n"),
            ("locales/uk/_default.ftl", "hello = Привіт\n"),
        ]);
        let mut cfg = config(&temp, "hello", "greeting");
        cfg.languages = vec!["uk".to_string()];
        let report = rename(&cfg).unwrap();
        assert_eq!(report.renamed_in, ["uk"]);
        assert_eq!(read(&temp, "locales/en/_default.ftl"), "hello = Hello\n");
        assert_eq!(
            read(&temp, "locales/uk/_default.ftl"),
            "greeting = Привіт\n"
        );

        cfg.languages = vec!["pl".to_string()];
        let error = rename(&cfg).unwrap_err().to_string();
        assert!(error.contains("does not exist"), "{error}");
    }
}
