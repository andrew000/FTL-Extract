use crate::ftl::cache::{
    CacheFile, CacheUpdate, cache_file_path, cache_options, file_cache_key, file_modified_ns,
    keys_to_cached_file, load_cache, load_cached_file, save_cache, unusable_cache_path,
};
use crate::ftl::diagnostics::{
    CodeLocation, ExtractedCode, ExtractedFluentKey, ExtractionDiagnostic,
    ExtractionDiagnosticKind, KeyPattern, dedup_patterns,
};
use crate::ftl::matcher::{
    FluentEntry, FluentKey, I18nMatcher, KeySite, absorbed_by, merge_key_across_files,
    other_form_conflicts, remember_form,
};
use crate::ftl::python_source::{PythonModule, PythonParseError};
use crate::ftl::utils::{FastHashMap, FastHashSet};
use anyhow::Result;
use common::LineIndex;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::{Override, OverrideBuilder};
use log::{error, warn};
use memchr::memmem;
use rayon::prelude::*;
use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
use std::collections::hash_map::Entry;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Debug)]
pub(crate) struct PyFile {
    pub(crate) path: PathBuf,
    size: u64,
    modified_ns: u128,
}

pub type ExcludeMatcher = Override;

pub fn build_exclude_matcher(
    root: &Path,
    exclude_dirs: &FastHashSet<String>,
) -> Result<ExcludeMatcher> {
    let mut builder = OverrideBuilder::new(root);
    for exclude in exclude_dirs {
        builder.add(&format!("!{exclude}"))?;
        if let Some(directory_exclude) = exclude.strip_suffix("/**") {
            builder.add(&format!("!{directory_exclude}"))?;
        }
    }
    Ok(builder.build()?)
}

/// The `.gitignore` files of a directory and of every directory above it within the search
/// path, the nearest first.
struct GitignoreChain<'a> {
    gitignore: Option<Gitignore>,
    parent: Option<&'a GitignoreChain<'a>>,
}

impl GitignoreChain<'_> {
    /// The rule of the nearest `.gitignore` that has one for `path`, as git applies them.
    fn matched(&self, path: &Path, is_dir: bool) -> Match<()> {
        let mut chain = Some(self);
        while let Some(link) = chain {
            if let Some(gitignore) = &link.gitignore {
                let matched = gitignore.matched(path, is_dir);
                if !matched.is_none() {
                    return matched.map(|_| ());
                }
            }
            chain = link.parent;
        }
        Match::None
    }
}

fn is_gitignore_name(name: &std::ffi::OsStr) -> bool {
    // Windows file names are case-insensitive, so `.GITIGNORE` is opened as `.gitignore` too.
    if cfg!(windows) {
        name.as_encoded_bytes().eq_ignore_ascii_case(b".gitignore")
    } else {
        name == ".gitignore"
    }
}

fn load_gitignore(dir: &Path, path: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(dir);
    // Lines that do not parse are reported and skipped; the rest of the file still applies.
    if let Some(err) = builder.add(path) {
        error!(target: "extractor:code", "{err}");
    }
    builder.build().unwrap_or_else(|err| {
        error!(target: "extractor:code", "{err}");
        Gitignore::empty()
    })
}

/// Whether the walk leaves out `entry`, with the rules and the precedence of the `ignore`
/// crate's walker as `find_py_files` used to configure it: an exclude decides first; then the
/// nearest `.gitignore` rule; then the file type (`*.py` files are wanted, other files are not);
/// and an entry nothing has asked for is left out when it is hidden.
fn skip_entry(
    entry: &fs::DirEntry,
    path: &Path,
    is_dir: bool,
    exclude_matcher: &ExcludeMatcher,
    gitignores: &GitignoreChain<'_>,
) -> bool {
    // The `ignore` crate matches `x` for `./x`.
    let matched_path = path.strip_prefix("./").unwrap_or(path);

    let exclude = exclude_matcher.matched(matched_path, is_dir);
    if !exclude.is_none() {
        return exclude.is_ignore();
    }

    let gitignore = gitignores.matched(matched_path, is_dir);
    if gitignore.is_ignore() {
        return true;
    }
    let mut wanted = gitignore.is_whitelist();

    if !is_dir {
        let name = entry.file_name();
        if !name.as_encoded_bytes().ends_with(b".py") {
            return true;
        }
        wanted = true;
    }

    !wanted && is_hidden(entry)
}

/// A name starting with `.`, or on Windows also the hidden attribute, which the directory
/// listing already carries.
fn is_hidden(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if entry
            .metadata()
            .is_ok_and(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
        {
            return true;
        }
    }
    entry.file_name().as_encoded_bytes().starts_with(b".")
}

/// The Python files under `dir`. Subdirectories are walked in parallel on the rayon pool,
/// which is already running, so a small tree costs no thread start-up.
fn walk_py_files(
    dir: &Path,
    exclude_matcher: &ExcludeMatcher,
    parent: Option<&GitignoreChain<'_>>,
) -> Vec<PyFile> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            error!(target: "extractor:code", "{}: {err}", dir.display());
            return Vec::new();
        }
    };

    let mut listed = Vec::new();
    let mut gitignore_path = None;
    for entry in entries {
        match entry {
            Ok(entry) => {
                if is_gitignore_name(&entry.file_name()) {
                    gitignore_path = Some(entry.path());
                }
                listed.push(entry);
            }
            Err(err) => error!(target: "extractor:code", "{}: {err}", dir.display()),
        }
    }

    // A `.gitignore` is looked for in the listing instead of being opened in every directory,
    // which on Windows costs a failed open per directory.
    let gitignores = GitignoreChain {
        gitignore: gitignore_path.map(|path| load_gitignore(dir, &path)),
        parent,
    };

    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    for entry in listed {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                error!(target: "extractor:code", "{}: {err}", entry.path().display());
                continue;
            }
        };
        // Symbolic links are neither followed nor listed, as before.
        let is_dir = file_type.is_dir();
        let path = entry.path();
        if skip_entry(&entry, &path, is_dir, exclude_matcher, &gitignores) {
            continue;
        }
        if is_dir {
            subdirs.push(path);
        } else if file_type.is_file()
            && let Ok(metadata) = entry.metadata()
        {
            files.push(PyFile {
                path,
                size: metadata.len(),
                modified_ns: file_modified_ns(&metadata),
            });
        }
    }

    if !subdirs.is_empty() {
        let nested: Vec<Vec<PyFile>> = subdirs
            .par_iter()
            .map(|subdir| walk_py_files(subdir, exclude_matcher, Some(&gitignores)))
            .collect();
        files.extend(nested.into_iter().flatten());
    }
    files
}

pub(crate) fn find_py_files(search_path: &Path, exclude_matcher: &ExcludeMatcher) -> Vec<PyFile> {
    let mut result_paths: Vec<PyFile> = Vec::new();

    if search_path.is_dir() {
        // `.gitignore` files inside `search_path` are honored with or without a git
        // repository; those above it are not.
        result_paths = walk_py_files(search_path, exclude_matcher, None);
    } else if search_path.is_file()
        && search_path.extension().unwrap_or_default() == "py"
        && !exclude_matcher.matched(search_path, false).is_ignore()
        && let Ok(metadata) = fs::metadata(search_path)
    {
        result_paths.push(PyFile {
            path: search_path.to_path_buf(),
            size: metadata.len(),
            modified_ns: file_modified_ns(&metadata),
        });
    }

    result_paths.sort_by(|a, b| a.path.cmp(&b.path));
    result_paths
}

/// Matcher settings shared by every parsed Python file.
#[derive(Clone, Copy)]
struct ParseOptions<'a> {
    i18n_keys: &'a FastHashSet<String>,
    i18n_keys_prefix: &'a FastHashSet<String>,
    ignore_attributes: &'a FastHashSet<String>,
    ignore_kwargs: &'a FastHashSet<String>,
    default_ftl_file: &'a Path,
}

type ParsedFile = (
    FastHashMap<String, FluentKey>,
    Vec<KeyPattern>,
    Vec<ExtractionDiagnostic>,
);

fn file_diagnostic(
    kind: ExtractionDiagnosticKind,
    file: &Path,
    message: String,
    (line, column): (usize, usize),
) -> ExtractionDiagnostic {
    ExtractionDiagnostic {
        kind,
        key: None,
        message,
        locations: vec![CodeLocation {
            path: file.to_path_buf(),
            line,
            column,
        }],
    }
}

fn read_error(file: &Path, err: &std::io::Error) -> ExtractionDiagnostic {
    file_diagnostic(
        ExtractionDiagnosticKind::ReadError,
        file,
        format!("Failed to read Python file: {err}"),
        (1, 1),
    )
}

/// Whether `content` may hold a call the matcher extracts, checked before the file is parsed.
///
/// Every such call names one of `i18n_keys` as a whole identifier: `L(...)`, `i18n.key(...)`,
/// or, after a prefix, `self.i18n.key(...)`. A prefix alone is never enough, so prefixes are
/// not searched. A key counts only where it is not part of a longer ASCII identifier, so the
/// default key `L` no longer sends every file with `List` or `LOG` to the parser. A non-ASCII
/// neighbour counts as a boundary: the file is parsed rather than risk skipping a call.
pub(crate) fn may_call_i18n_key(content: &[u8], i18n_keys: &FastHashSet<String>) -> bool {
    let is_identifier_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    i18n_keys.iter().any(|key| {
        memmem::find_iter(content, key.as_bytes()).any(|start| {
            let end = start + key.len();
            let starts_word = start == 0 || !is_identifier_byte(content[start - 1]);
            let ends_word = end == content.len() || !is_identifier_byte(content[end]);
            starts_word && ends_word
        })
    })
}

/// Parses a Python source. Every parse of `extract`, `check` and `rename` goes through here, so
/// the tests can count how often each file is parsed.
pub(crate) fn parse_python(path: &Path, source: &str) -> Result<PythonModule, PythonParseError> {
    #[cfg(test)]
    python_parses::record(path);
    #[cfg(not(test))]
    let _ = path;
    PythonModule::parse(source)
}

/// How many times each Python file was parsed, for the tests.
#[cfg(test)]
pub(crate) mod python_parses {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static PARSES: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);

    pub(crate) fn record(path: &Path) {
        let mut parses = PARSES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *parses
            .get_or_insert_with(HashMap::new)
            .entry(path.to_path_buf())
            .or_default() += 1;
    }

    /// How many times `path` was parsed since the tests started.
    pub(crate) fn of(path: &Path) -> usize {
        let parses = PARSES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        parses
            .as_ref()
            .and_then(|parses| parses.get(path))
            .copied()
            .unwrap_or(0)
    }
}

/// The calls of the key `ftl rename` renames in one Python file, with the source they are in.
pub(crate) struct KeySites {
    pub(crate) path: PathBuf,
    pub(crate) source: String,
    /// In source order.
    pub(crate) sites: Vec<KeySite>,
    /// The key as the file adds it, when it does.
    pub(crate) entry: Option<FluentKey>,
}

fn parse_file(file: &Path, file_size: u64, options: ParseOptions<'_>) -> ParsedFile {
    parse_file_recording_sites(file, file_size, options, None).0
}

/// [`parse_file`], which with `site_key` also returns the calls of that key, when the file adds
/// the key or has such a call, so `ftl rename` does not have to parse the file again to find them.
fn parse_file_recording_sites(
    file: &Path,
    file_size: u64,
    options: ParseOptions<'_>,
    site_key: Option<&str>,
) -> (ParsedFile, Option<KeySites>) {
    let nothing = || (FastHashMap::default(), Vec::new(), Vec::new());
    if file_size == 0 {
        return (nothing(), None);
    }

    // A plain read: Python sources are small, and mapping a file costs more than reading it
    // (measured on Windows, where most of the time is spent opening the file anyway).
    let content = match fs::read(file) {
        Ok(content) => content,
        Err(err) => {
            return (
                (
                    FastHashMap::default(),
                    Vec::new(),
                    vec![read_error(file, &err)],
                ),
                None,
            );
        }
    };

    if !may_call_i18n_key(&content, options.i18n_keys) {
        return (nothing(), None);
    }

    // Taken over without a copy, so `rename` can keep the source of the files it rewrites.
    let code = match String::from_utf8(content) {
        Ok(code) => code,
        Err(err) => {
            let content = err.as_bytes();
            let err = err.utf8_error();
            // Everything before `valid_up_to` is guaranteed to be valid UTF-8.
            let valid = std::str::from_utf8(&content[..err.valid_up_to()]).unwrap_or_default();
            let location = LineIndex::new(valid).line_column(valid, valid.len());
            return (
                (
                    FastHashMap::default(),
                    Vec::new(),
                    vec![file_diagnostic(
                        ExtractionDiagnosticKind::InvalidUtf8,
                        file,
                        format!("Python file is not valid UTF-8: {err}"),
                        location,
                    )],
                ),
                None,
            );
        }
    };
    let module = match parse_python(file, &code) {
        Ok(m) => m,
        Err(err) => {
            let location = LineIndex::new(&code).line_column(&code, err.offset);
            return (
                (
                    FastHashMap::default(),
                    Vec::new(),
                    vec![file_diagnostic(
                        ExtractionDiagnosticKind::ParseError,
                        file,
                        format!("Failed to parse Python file: {}", err.message),
                        location,
                    )],
                ),
                None,
            );
        }
    };

    let mut matcher = I18nMatcher::new(
        file.to_path_buf(),
        &code,
        options.default_ftl_file.to_path_buf(),
        options.i18n_keys,
        options.i18n_keys_prefix,
        options.ignore_attributes,
        options.ignore_kwargs,
    );
    if let Some(key) = site_key {
        matcher = matcher.record_sites_of(key);
    }

    matcher.visit_body(module.suite());
    module.walked(matcher.nesting);

    let sites = std::mem::take(&mut matcher.sites);
    let parsed = (matcher.fluent_keys, matcher.patterns, matcher.diagnostics);
    let key_sites = site_key.and_then(|key| {
        let entry = parsed.0.get(key).cloned();
        (!sites.is_empty() || entry.is_some()).then(|| KeySites {
            path: file.to_path_buf(),
            source: code,
            sites,
            entry,
        })
    });
    (parsed, key_sites)
}

fn extract_from_file(
    file: &PyFile,
    options: ParseOptions<'_>,
    cache: Option<&CacheFile>,
) -> (
    FastHashMap<String, FluentKey>,
    Vec<KeyPattern>,
    Vec<ExtractionDiagnostic>,
    Option<CacheUpdate>,
) {
    let cache_key = file_cache_key(&file.path);
    let cached_file = cache.and_then(|cache| cache.files.get(&cache_key));

    if let Some(cached) = cached_file
        .filter(|cached| cached.size == file.size && cached.modified_ns == file.modified_ns)
    {
        if let Some((keys, patterns)) = load_cached_file(cached, options.default_ftl_file) {
            return (keys, patterns, Vec::new(), None);
        }
        // An entry with anything the matcher refuses in code was not written by `ftl`. The file
        // is read again, as a changed one is, and its entry replaced; the rest of the cache
        // is still used.
        warn!(
            target: "extractor:code",
            "{}: the cache entry of this file is not valid, reading the file again",
            file.path.display()
        );
    }

    let (keys, patterns, diagnostics) = parse_file(&file.path, file.size, options);

    // Without a cache there is nothing to update, and converting the keys would only copy them.
    if cache.is_none() {
        return (keys, patterns, diagnostics, None);
    }

    // A file with problems is never cached, so they are reported again on the next run.
    if !diagnostics.is_empty() {
        let update = cached_file
            .is_some()
            .then_some(CacheUpdate::Remove(cache_key));
        return (keys, patterns, diagnostics, update);
    }

    // Files without keys are cached too, with an empty key list: most files of a project have
    // none, and without an entry each of them would be read and parsed again on every run.
    let cached_file = keys_to_cached_file(file.size, file.modified_ns, &keys, &patterns);

    (
        keys,
        patterns,
        diagnostics,
        Some(CacheUpdate::Upsert(cache_key, cached_file)),
    )
}

/// The keys of several files merged into one map, in any order and any grouping: the result of
/// [`KeyMerge::finish`] depends only on which files were added, not on the order they were added
/// in or on how they were split between [`KeyMerge::merge`]d parts. Each file adds its keys as
/// its own walk merged them, conflicts within it included.
#[derive(Default)]
pub(crate) struct KeyMerge {
    keys: FastHashMap<String, FluentKey>,
    /// Per key, its calls in forms other than the kept call's, one per form; see
    /// [`merge_key_across_files`]. Empty while every key is called in one form.
    other_forms: FastHashMap<String, Vec<FluentKey>>,
}

impl KeyMerge {
    /// Adds the keys of one file.
    pub(crate) fn add_file(&mut self, keys: FastHashMap<String, FluentKey>) {
        // The first file hands its map over as it is, so its keys are not hashed and inserted
        // a second time.
        if self.keys.is_empty() {
            self.keys = keys;
            return;
        }
        self.keys.reserve(keys.len());
        for (key, fluent_key) in keys {
            self.add_key(key, fluent_key);
        }
    }

    fn add_key(&mut self, key: String, fluent_key: FluentKey) {
        match self.keys.entry(key) {
            Entry::Occupied(mut kept) => {
                if let Some(form) = merge_key_across_files(kept.get_mut(), fluent_key) {
                    let forms = self.other_forms.entry(kept.key().clone()).or_default();
                    remember_form(forms, form);
                    // A call kept just now may absorb forms remembered before it.
                    forms.retain(|known| !absorbed_by(kept.get(), known));
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(fluent_key);
            }
        }
    }

    /// Merges two parts of a scan.
    pub(crate) fn merge(self, other: KeyMerge) -> KeyMerge {
        // The smaller map is merged into the larger one.
        let (mut target, source) = if self.keys.len() >= other.keys.len() {
            (self, other)
        } else {
            (other, self)
        };
        for (key, fluent_key) in source.keys {
            target.add_key(key, fluent_key);
        }
        for (key, forms) in source.other_forms {
            for form in forms {
                target.add_key(key.clone(), form);
            }
        }
        target
    }

    /// The merged keys; the conflicts between files are added to `diagnostics`, one per form of
    /// a key that conflicts with its kept call (see [`other_form_conflicts`]).
    pub(crate) fn finish(
        self,
        diagnostics: &mut Vec<ExtractionDiagnostic>,
    ) -> FastHashMap<String, FluentKey> {
        for (key, forms) in self.other_forms {
            other_form_conflicts(&self.keys[&key], forms, diagnostics);
        }
        self.keys
    }

    /// How many calls are remembered as other forms of their keys, for the tests.
    #[cfg(test)]
    pub(crate) fn other_forms_len(&self) -> usize {
        self.other_forms.values().map(Vec::len).sum()
    }
}

/// Result of scanning a code tree for Fluent keys.
pub(crate) struct CodeExtraction {
    pub(crate) keys: FastHashMap<String, FluentKey>,
    /// Keys built with f-strings, sorted, one per pattern and file.
    pub(crate) patterns: Vec<KeyPattern>,
    pub(crate) diagnostics: Vec<ExtractionDiagnostic>,
    /// Number of Python files that were scanned.
    pub(crate) py_files_count: usize,
    /// Number of Python files that contained at least one Fluent key.
    pub(crate) py_files_with_keys: usize,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn extract_fluent_keys(
    path: &Path,
    i18n_keys: FastHashSet<String>,
    i18n_keys_prefix: FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    ignore_attributes: FastHashSet<String>,
    ignore_kwargs: FastHashSet<String>,
    default_ftl_file: &Path,
    use_cache: bool,
    cache_path: Option<&Path>,
    clear_cache: bool,
) -> Result<CodeExtraction> {
    let mut cache = use_cache
        .then(|| {
            open_extraction_cache(
                &i18n_keys,
                &i18n_keys_prefix,
                exclude_dirs,
                &ignore_attributes,
                &ignore_kwargs,
                default_ftl_file,
                cache_path,
                clear_cache,
            )
        })
        .flatten();
    let (extraction, cache_updates) = extract_fluent_keys_with_cache(
        path,
        &i18n_keys,
        &i18n_keys_prefix,
        exclude_dirs,
        &ignore_attributes,
        &ignore_kwargs,
        default_ftl_file,
        &|| cache.as_ref().map(|(_, cache)| cache),
    )?;
    if let Some((cache_file_path, cache)) = &mut cache
        && apply_cache_updates(cache, cache_updates)
    {
        save_cache(cache_file_path, cache);
    }
    Ok(extraction)
}

/// Loads the extraction cache for these settings, or starts an empty one; returns it with the
/// path it is saved to. `None`, and the run goes on without a cache, when the cache path is a
/// symlink or is reached through one: see [`unusable_cache_path`].
#[allow(clippy::too_many_arguments)]
pub(super) fn open_extraction_cache(
    i18n_keys: &FastHashSet<String>,
    i18n_keys_prefix: &FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    ignore_attributes: &FastHashSet<String>,
    ignore_kwargs: &FastHashSet<String>,
    default_ftl_file: &Path,
    cache_path: Option<&Path>,
    clear_cache: bool,
) -> Option<(PathBuf, CacheFile)> {
    let cache_file_path = cache_file_path(cache_path);
    if let Some(problem) = unusable_cache_path(&cache_file_path) {
        error!(
            target: "extractor:code",
            "Running without the cache: {problem}. Remove it, or point `--cache-path` at a real directory."
        );
        return None;
    }

    let options = cache_options(
        i18n_keys,
        i18n_keys_prefix,
        ignore_attributes,
        ignore_kwargs,
        exclude_dirs,
        default_ftl_file,
    );
    let cache = load_cache(&cache_file_path, &options, clear_cache);
    Some((cache_file_path, cache))
}

/// Applies the per-file updates of a scan; returns whether the cache changed.
///
/// The updates are applied in path order. Where an entry lands in a hash map, and so the bytes of
/// the saved cache, depends on the order the entries were inserted and removed in; in path order
/// the same updates leave the same cache file whatever order the scan returned them in.
pub(super) fn apply_cache_updates(cache: &mut CacheFile, mut updates: Vec<CacheUpdate>) -> bool {
    let changed = !updates.is_empty();
    // One update per file, so the paths are distinct.
    updates.sort_unstable_by(|a, b| a.path().cmp(b.path()));
    for update in updates {
        match update {
            CacheUpdate::Upsert(path, cached_file) => {
                cache.files.insert(path, cached_file);
            }
            CacheUpdate::Remove(path) => {
                cache.files.remove(&path);
            }
        }
    }
    changed
}

/// Scans the code tree with the cache, which is only read: the updates for it are returned, so
/// the caller decides when the cache is written. `cache` is asked for once the files are
/// listed, so the cache can still be loading while the tree is walked.
#[allow(clippy::too_many_arguments)]
pub(super) fn extract_fluent_keys_with_cache<'c>(
    path: &Path,
    i18n_keys: &FastHashSet<String>,
    i18n_keys_prefix: &FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    ignore_attributes: &FastHashSet<String>,
    ignore_kwargs: &FastHashSet<String>,
    default_ftl_file: &Path,
    cache: &(dyn Fn() -> Option<&'c CacheFile> + Sync),
) -> Result<(CodeExtraction, Vec<CacheUpdate>)> {
    let exclude_matcher = build_exclude_matcher(path, exclude_dirs)?;
    let py_files = find_py_files(path, &exclude_matcher);
    let cache = cache();
    let parse_options = ParseOptions {
        i18n_keys,
        i18n_keys_prefix,
        ignore_attributes,
        ignore_kwargs,
        default_ftl_file,
    };

    Ok(scan_py_files(&py_files, |file| {
        let (keys, patterns, diagnostics, cache_update) =
            extract_from_file(file, parse_options, cache);
        ((keys, patterns, diagnostics), cache_update)
    }))
}

/// Scans the code tree for `ftl rename`, without a cache: the extraction, and the calls of
/// `site_key` in each file that has any, sorted by path. Each file is parsed once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn extract_fluent_keys_recording_sites(
    path: &Path,
    i18n_keys: &FastHashSet<String>,
    i18n_keys_prefix: &FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    ignore_attributes: &FastHashSet<String>,
    ignore_kwargs: &FastHashSet<String>,
    default_ftl_file: &Path,
    site_key: &str,
) -> Result<(CodeExtraction, Vec<KeySites>)> {
    let exclude_matcher = build_exclude_matcher(path, exclude_dirs)?;
    let py_files = find_py_files(path, &exclude_matcher);
    let parse_options = ParseOptions {
        i18n_keys,
        i18n_keys_prefix,
        ignore_attributes,
        ignore_kwargs,
        default_ftl_file,
    };

    let (extraction, mut key_sites) = scan_py_files(&py_files, |file| {
        parse_file_recording_sites(&file.path, file.size, parse_options, Some(site_key))
    });
    key_sites.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((extraction, key_sites))
}

/// Parses every file with `parse` and merges what it found, as `extract` does; returns the
/// merged extraction and the extra results `parse` returned. These come in the order of
/// `py_files`: rayon folds neighbouring files and reduces neighbouring parts, and the reduce
/// below appends the right part to the left one. The cache does not rely on it:
/// [`apply_cache_updates`] sorts the updates first.
fn scan_py_files<T: Send>(
    py_files: &[PyFile],
    parse: impl Fn(&PyFile) -> (ParsedFile, Option<T>) + Sync,
) -> (CodeExtraction, Vec<T>) {
    let py_files_with_keys = AtomicUsize::new(0);

    // Parallel Map-Reduce. How rayon splits the files differs from run to run; every part of
    // the result is independent of it: `KeyMerge` merges keys in any order, and the patterns and
    // diagnostics are sorted below.
    let (key_merge, mut patterns, mut diagnostics, extras): (
        KeyMerge,
        Vec<KeyPattern>,
        Vec<ExtractionDiagnostic>,
        Vec<T>,
    ) = py_files
        .par_iter()
        .fold(
            || (KeyMerge::default(), Vec::new(), Vec::new(), Vec::new()),
            |(mut key_merge, mut patterns, mut diagnostics, mut extras), file| {
                let ((keys, mut file_patterns, mut file_diagnostics), extra) = parse(file);

                if !keys.is_empty() || !file_patterns.is_empty() {
                    py_files_with_keys.fetch_add(1, Ordering::Relaxed);
                }

                patterns.append(&mut file_patterns);
                diagnostics.append(&mut file_diagnostics);
                if let Some(extra) = extra {
                    extras.push(extra);
                }
                key_merge.add_file(keys);

                (key_merge, patterns, diagnostics, extras)
            },
        )
        .reduce(
            || (KeyMerge::default(), Vec::new(), Vec::new(), Vec::new()),
            |(a_keys, mut a_patterns, mut a_diagnostics, mut a_extras),
             (b_keys, b_patterns, b_diagnostics, b_extras)| {
                a_patterns.extend(b_patterns);
                a_diagnostics.extend(b_diagnostics);
                a_extras.extend(b_extras);
                (a_keys.merge(b_keys), a_patterns, a_diagnostics, a_extras)
            },
        );

    // The conflicts between files are built once every file is merged, from all the calls.
    let fluent_keys = key_merge.finish(&mut diagnostics);
    dedup_patterns(&mut patterns);
    sort_diagnostics(&mut diagnostics);

    (
        CodeExtraction {
            keys: fluent_keys,
            patterns,
            diagnostics,
            py_files_count: py_files.len(),
            py_files_with_keys: py_files_with_keys.load(Ordering::Relaxed),
        },
        extras,
    )
}

/// Every field takes part, so the order (and the full `Extraction aborted` text) is the same on
/// every run once the messages themselves are deterministic.
fn sort_diagnostics(diagnostics: &mut [ExtractionDiagnostic]) {
    diagnostics.sort_by(|a, b| {
        a.key
            .cmp(&b.key)
            .then_with(|| a.message.cmp(&b.message))
            .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
            .then_with(|| a.locations.cmp(&b.locations))
    });
}

pub fn kwargs_from_key(fluent_key: &FluentKey) -> Vec<String> {
    match fluent_key.entry.as_ref() {
        FluentEntry::Message(message) => message
            .value
            .as_ref()
            .map(|pattern| {
                pattern
                    .elements
                    .iter()
                    .filter_map(|element| match element {
                        fluent_syntax::ast::PatternElement::Placeable {
                            expression:
                                fluent_syntax::ast::Expression::Inline(
                                    fluent_syntax::ast::InlineExpression::VariableReference { id },
                                ),
                        } => Some(id.name.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn extracted_key_from_fluent_key(fluent_key: FluentKey) -> ExtractedFluentKey {
    ExtractedFluentKey {
        kwargs: kwargs_from_key(&fluent_key),
        key: fluent_key.key,
        ftl_path: fluent_key.path.as_ref().clone(),
        code_location: fluent_key.source_location,
        kwargs_unknown: fluent_key.kwargs_unknown,
    }
}

pub fn extract_code_with_diagnostics(
    path: &Path,
    i18n_keys: FastHashSet<String>,
    i18n_keys_prefix: FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    ignore_attributes: FastHashSet<String>,
    ignore_kwargs: FastHashSet<String>,
    default_ftl_file: &Path,
) -> Result<ExtractedCode> {
    extract_code_with_diagnostics_cached(
        path,
        i18n_keys,
        i18n_keys_prefix,
        exclude_dirs,
        ignore_attributes,
        ignore_kwargs,
        default_ftl_file,
        false,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn extract_code_with_diagnostics_cached(
    path: &Path,
    i18n_keys: FastHashSet<String>,
    i18n_keys_prefix: FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    ignore_attributes: FastHashSet<String>,
    ignore_kwargs: FastHashSet<String>,
    default_ftl_file: &Path,
    use_cache: bool,
    cache_path: Option<&Path>,
    clear_cache: bool,
) -> Result<ExtractedCode> {
    let extraction = extract_fluent_keys(
        path,
        i18n_keys,
        i18n_keys_prefix,
        exclude_dirs,
        ignore_attributes,
        ignore_kwargs,
        default_ftl_file,
        use_cache,
        cache_path,
        clear_cache,
    )?;

    let mut keys = extraction
        .keys
        .into_values()
        .map(extracted_key_from_fluent_key)
        .collect::<Vec<_>>();
    keys.sort_by(|a, b| a.key.cmp(&b.key));

    Ok(ExtractedCode {
        keys,
        patterns: extraction.patterns,
        diagnostics: extraction.diagnostics,
        py_files_count: extraction.py_files_count,
    })
}

pub(crate) fn sort_fluent_keys_by_path(
    fluent_keys: FastHashMap<String, FluentKey>,
) -> FastHashMap<Arc<PathBuf>, Vec<FluentKey>> {
    if fluent_keys.is_empty() {
        return FastHashMap::default();
    }

    let mut sorted_fluent_keys: FastHashMap<Arc<PathBuf>, Vec<FluentKey>> = FastHashMap::default();

    for fluent_key in fluent_keys.into_values() {
        sorted_fluent_keys
            .entry(fluent_key.path.clone())
            .or_default()
            .push(fluent_key);
    }

    sorted_fluent_keys
}

#[cfg(test)]
mod tests {
    use super::{ParseOptions, extract_fluent_keys};
    use crate::ftl::consts;
    use crate::ftl::diagnostics::{ExtractionDiagnostic, ExtractionDiagnosticKind};
    use crate::ftl::matcher::{FluentEntry, FluentKey};
    use crate::ftl::utils::{FastHashMap, FastHashSet};
    use pretty_assertions::assert_eq;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock};
    use tempfile::TempDir;

    const DEFAULT_PY: &str = r#"
from .stub import I18nContext

i18n = I18nContext()

i18n.text()
i18n.text.kwargs(kwarg1="value1", kwarg2="value2")
i18n.text.args.term()
i18n.text.args.term.args(kwarg1="value1", kwarg2="value2")
i18n.text.message_reference()
i18n.text.message_reference.args(kwarg1="value1", kwarg2="value2")
i18n.text.selector(selector=1)
i18n.text.selector.selectors(selector=1)
i18n.text.selector.kwargs(selector=1, kwarg1="value1", kwarg2="value2")
i18n.text.selector.reference.selector.kwargs.terms(
    selector=1,
    kwarg1="value1",
    kwarg2="value2",
)
"#;

    const CLASSLIKE_PY: &str = r#"
from typing import Any


class I18nContext:
    def get(self, *_, **__) -> None: ...

    def __getattr__(self, item: str) -> Any: ...

    def __call__(self, *_, **__) -> None: ...


class Mock:
    cls_i18n: I18nContext

    def __init__(self, i18n: I18nContext) -> None:
        self.i18n = i18n

    def self_i18n(self) -> None:
        self.i18n.self.key(some_kwarg="...", _path="classlike.ftl")
        self.i18n.get("self-get-key", some_kwarg="...", _path="classlike.ftl")

    @classmethod
    def cls_i18n(cls) -> None:
        cls.cls_i18n.cls.key(some_kwarg="...", _path="classlike.ftl")
        cls.cls_i18n.get("cls-get-key", some_kwarg="...", _path="classlike.ftl")
"#;

    static EMPTY: LazyLock<FastHashSet<String>> = LazyLock::new(FastHashSet::default);
    static I18N_ONLY: LazyLock<FastHashSet<String>> =
        LazyLock::new(|| FastHashSet::from_iter(["i18n".to_string()]));
    static DEFAULT_FTL: LazyLock<PathBuf> = LazyLock::new(|| PathBuf::from("_default.ftl"));

    fn i18n_options() -> ParseOptions<'static> {
        ParseOptions {
            i18n_keys: &I18N_ONLY,
            i18n_keys_prefix: &EMPTY,
            ignore_attributes: &EMPTY,
            ignore_kwargs: &EMPTY,
            default_ftl_file: &DEFAULT_FTL,
        }
    }

    /// Keys the matcher finds in `code` when the file is parsed without the pre-check.
    fn matched_keys(
        code: &str,
        i18n_keys: &FastHashSet<String>,
        prefixes: &FastHashSet<String>,
    ) -> Vec<String> {
        use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
        let module = ruff_python_parser::parse_module(code).expect("snippet parses");
        let mut matcher = crate::ftl::matcher::I18nMatcher::new(
            PathBuf::from("app.py"),
            code,
            PathBuf::from("_default.ftl"),
            i18n_keys,
            prefixes,
            &EMPTY,
            &EMPTY,
        );
        matcher.visit_body(module.suite());
        let mut keys = matcher.fluent_keys.into_keys().collect::<Vec<_>>();
        keys.sort_unstable();
        keys
    }

    /// Code nested thousands of levels deep used to overflow the stack and abort the run. Now
    /// the key at the bottom is found, or the file is reported as one that does not parse.
    #[test]
    fn test_deeply_nested_code_is_extracted_without_overflowing_the_stack() {
        use crate::ftl::python_source::tests::{nested_sources, on_a_small_stack};

        on_a_small_stack(|| {
            let temp = TempDir::new().unwrap();
            for depth in [1_500, 20_000] {
                for (name, source) in nested_sources(depth) {
                    let path = temp.path().join("deep.py");
                    std::fs::write(&path, &source).unwrap();

                    let (keys, _, diagnostics) =
                        super::parse_file(&path, source.len() as u64, i18n_options());

                    if diagnostics.is_empty() {
                        assert!(keys.contains_key("deep"), "{name} at {depth}");
                    } else {
                        assert!(
                            diagnostics.iter().all(|diagnostic| diagnostic.kind
                                == ExtractionDiagnosticKind::ParseError),
                            "{name} at {depth}: {diagnostics:?}"
                        );
                    }
                }
            }
        });
    }

    /// Nested f-strings, format specs and brackets past the ceiling are a parse error with a
    /// line and a column, and the parser never sees the file; up to the ceiling the key at the
    /// bottom is found.
    #[test]
    fn test_code_nested_past_the_ceiling_is_a_parse_error_without_parsing() {
        use crate::ftl::python_source::tests::{on_a_small_stack, quadratic_forms};
        use crate::ftl::python_source::{MAX_PYTHON_NESTING, PARSER_RUNS};

        on_a_small_stack(|| {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("deep.py");
            for depth in [MAX_PYTHON_NESTING + 1, 80_000] {
                for (name, source) in quadratic_forms(depth) {
                    let source = format!("import i18n\n{source}");
                    std::fs::write(&path, &source).unwrap();

                    let runs = PARSER_RUNS.with(std::cell::Cell::get);
                    let (keys, _, diagnostics) =
                        super::parse_file(&path, source.len() as u64, i18n_options());

                    assert_eq!(PARSER_RUNS.with(std::cell::Cell::get), runs, "{name}");
                    assert!(keys.is_empty(), "{name} at {depth}");
                    assert_eq!(diagnostics.len(), 1, "{name} at {depth}");
                    assert_eq!(diagnostics[0].kind, ExtractionDiagnosticKind::ParseError);
                    assert!(
                        diagnostics[0]
                            .message
                            .contains("nested deeper than 1000 levels"),
                        "{}",
                        diagnostics[0].message
                    );
                    // The bracket that goes over, on the second line.
                    let line_start = "import i18n\n".len();
                    let offset = source[line_start..]
                        .match_indices(['(', '{'])
                        .nth(MAX_PYTHON_NESTING)
                        .unwrap()
                        .0;
                    let location = &diagnostics[0].locations[0];
                    assert_eq!((location.line, location.column), (2, offset + 1), "{name}");
                }
            }

            for (name, source) in quadratic_forms(MAX_PYTHON_NESTING) {
                std::fs::write(&path, &source).unwrap();
                let runs = PARSER_RUNS.with(std::cell::Cell::get);
                let (keys, _, diagnostics) =
                    super::parse_file(&path, source.len() as u64, i18n_options());
                assert_eq!(PARSER_RUNS.with(std::cell::Cell::get), runs + 1, "{name}");
                assert!(diagnostics.is_empty(), "{name}: {diagnostics:?}");
                assert!(keys.contains_key("deep"), "{name}");
            }
        });
    }

    /// The pre-check never skips a file the matcher would find a key in, wherever Python
    /// allows whitespace, line breaks or comments around the key; and it does skip files
    /// where the key is only part of a longer identifier.
    #[test]
    fn test_may_call_i18n_key_agrees_with_the_matcher() {
        let i18n_keys: FastHashSet<String> = ["i18n", "L", "LazyProxy"]
            .into_iter()
            .map(String::from)
            .collect();
        let prefixes: FastHashSet<String> = ["self"].into_iter().map(String::from).collect();

        let calling = [
            "L(\"hello\")",
            "x = L (\"hello\")",
            "x = L\\\n(\"hello\")",
            "x = (L\n    (\"hello\"))",
            "x = (L  # a comment\n    (\"hello\"))",
            "i18n.hello()",
            "x = (i18n\n    .hello\n    .world())",
            "x = (i18n  # a comment\n    .hello())",
            "class A:\n    def f(self):\n        return self.i18n.hello()",
            "print([L(\"a\")], {1: LazyProxy(\"b\")})",
            "x=L(\"a\")",
            "ї=L(\"a\")",
            "i18n.get(\"hello\")",
            "L.get(\"hello\")",
        ];
        for code in calling {
            assert!(
                !matched_keys(code, &i18n_keys, &prefixes).is_empty(),
                "the matcher finds a key in {code:?}"
            );
            assert!(
                super::may_call_i18n_key(code.as_bytes(), &i18n_keys),
                "the pre-check keeps {code:?}"
            );
        }

        let not_calling = [
            "from typing import List, Literal\nLOG = 1\nx: List[int] = []",
            "xL(\"a\")",
            "L_(\"a\")",
            "my_i18n.get(\"a\")",
            "i18n_ctx.get(\"a\")",
            "Lazy(\"a\")",
        ];
        for code in not_calling {
            assert!(
                matched_keys(code, &i18n_keys, &prefixes).is_empty(),
                "the matcher finds nothing in {code:?}"
            );
            assert!(
                !super::may_call_i18n_key(code.as_bytes(), &i18n_keys),
                "the pre-check skips {code:?}"
            );
        }
    }

    fn write_python_fixture(dir: &Path) {
        std::fs::write(dir.join("__init__.py"), "").unwrap();
        std::fs::write(dir.join("default.py"), DEFAULT_PY).unwrap();
        std::fs::write(dir.join("classlike.py"), CLASSLIKE_PY).unwrap();
    }

    fn empty_exclude_matcher(root: &Path) -> super::ExcludeMatcher {
        super::build_exclude_matcher(root, &FastHashSet::default()).unwrap()
    }

    /// The files the `ignore` crate's walker finds, configured as `find_py_files` used to
    /// configure it. The walk was replaced for speed; this is the reference it must match.
    fn reference_py_files(root: &Path, exclude_matcher: &super::ExcludeMatcher) -> Vec<PathBuf> {
        let mut types = ignore::types::TypesBuilder::new();
        types.add("py", "*.py").unwrap();
        types.select("py");
        let mut paths = ignore::WalkBuilder::new(root)
            .parents(false)
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .add_custom_ignore_filename(".gitignore")
            .overrides(exclude_matcher.clone())
            .types(types.build().unwrap())
            .build()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
            .map(ignore::DirEntry::into_path)
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    #[test]
    fn test_find_py_files_matches_the_ignore_walker() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("code");
        let files = [
            "a.py",
            ".hidden.py",
            ".py",
            "notes.txt",
            "script.PY",
            ".venv/lib.py",
            "venv/lib.py",
            ".git/hook.py",
            "__pycache__/cached.py",
            ".cache/hidden_dir.py",
            ".special/whitelisted_hidden_dir.py",
            "ignored_dir/i.py",
            "migrations/m.py",
            "app/migrations/m.py",
            "pkg/b.py",
            "pkg/gen/generated.py",
            "pkg/x.tmp.py",
            "pkg/keep.tmp.py",
            "pkg/sub/s.py",
            "pkg/sub/s2.py",
            "pkg/sub/gen/whitelisted_again.py",
            "pkg/sub/deep/er/d.py",
            "attr_hidden_dir/h.py",
            "attr_hidden.py",
        ];
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x = 1\n").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "ignored_dir/\n!.special/\n").unwrap();
        std::fs::write(
            root.join("pkg/.gitignore"),
            "gen/\n*.tmp.py\n!keep.tmp.py\n",
        )
        .unwrap();
        std::fs::write(root.join("pkg/sub/.gitignore"), "s2.py\n!gen/\n").unwrap();
        #[cfg(windows)]
        for hidden in ["attr_hidden_dir", "attr_hidden.py"] {
            let status = std::process::Command::new("attrib")
                .arg("+h")
                .arg(root.join(hidden))
                .status()
                .unwrap();
            assert!(status.success());
        }

        let excludes: FastHashSet<String> = consts::DEFAULT_EXCLUDE_DIRS
            .iter()
            .cloned()
            .chain(["**/migrations/**".to_string()])
            .collect();
        for exclude_dirs in [FastHashSet::default(), excludes] {
            let matcher = super::build_exclude_matcher(&root, &exclude_dirs).unwrap();
            let found = super::find_py_files(&root, &matcher)
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>();
            let expected = reference_py_files(&root, &matcher);
            // The tree exercises every rule: these are kept and left out by the reference too.
            for kept in [
                ".hidden.py",
                ".special/whitelisted_hidden_dir.py",
                "attr_hidden.py",
                "pkg/keep.tmp.py",
                "pkg/sub/gen/whitelisted_again.py",
            ] {
                assert!(expected.contains(&root.join(kept)), "{kept} is kept");
            }
            for left_out in [
                ".cache/hidden_dir.py",
                "ignored_dir/i.py",
                "pkg/gen/generated.py",
                "pkg/x.tmp.py",
                "pkg/sub/s2.py",
                "script.PY",
            ] {
                assert!(
                    !expected.contains(&root.join(left_out)),
                    "{left_out} is left out"
                );
            }
            #[cfg(windows)]
            assert!(!expected.contains(&root.join("attr_hidden_dir/h.py")));
            assert_eq!(found, expected, "exclude_dirs: {exclude_dirs:?}");
        }
    }

    #[test]
    fn test_find_py_files_dir() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("py");
        std::fs::create_dir_all(&code_path).unwrap();
        write_python_fixture(&code_path);

        let py_files = super::find_py_files(&code_path, &empty_exclude_matcher(&code_path));
        assert_eq!(py_files.len(), 3);
    }

    #[test]
    fn test_find_py_files_honors_gitignore_without_a_git_repository() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("py");
        std::fs::create_dir_all(code_path.join("generated")).unwrap();
        write_python_fixture(&code_path);
        std::fs::write(code_path.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(
            code_path.join("generated").join("gen.py"),
            r#"i18n.get("generated")"#,
        )
        .unwrap();
        // Rules above `code_path` are not consulted.
        std::fs::write(temp.path().join(".gitignore"), "*.py\n").unwrap();

        let py_files = super::find_py_files(&code_path, &empty_exclude_matcher(&code_path));

        assert_eq!(py_files.len(), 3);
        assert!(py_files.iter().all(|file| !file.path.ends_with("gen.py")));
    }

    #[test]
    fn test_find_py_files_applies_exclude_dirs() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("py");
        let ignored_dir = code_path.join(".venv");
        std::fs::create_dir_all(&ignored_dir).unwrap();
        write_python_fixture(&code_path);
        std::fs::write(ignored_dir.join("ignored.py"), r#"i18n.get("ignored")"#).unwrap();

        let excludes = FastHashSet::from_iter(["**/.venv/**".to_string()]);
        let matcher = super::build_exclude_matcher(&code_path, &excludes).unwrap();
        let py_files = super::find_py_files(&code_path, &matcher);

        assert_eq!(py_files.len(), 3);
        assert!(py_files.iter().all(|file| {
            !file
                .path
                .components()
                .any(|part| part.as_os_str() == ".venv")
        }));
    }

    #[test]
    fn test_find_py_files_file() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        write_python_fixture(&code_dir);

        let code_path = code_dir.join("default.py");
        let py_files = super::find_py_files(&code_path, &empty_exclude_matcher(&code_path));
        assert_eq!(py_files.len(), 1);
        assert_eq!(py_files[0].path, code_path);
    }

    #[test]
    fn test_extract_fluent_keys() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("py");
        std::fs::create_dir_all(&code_path).unwrap();
        write_python_fixture(&code_path);

        let mut key_prefixes = consts::DEFAULT_I18N_KEYS.clone();
        key_prefixes.insert("self".to_string());
        key_prefixes.insert("cls".to_string());

        let extraction = extract_fluent_keys(
            &code_path,
            key_prefixes.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("locales/en.ftl"),
            false,
            None,
            false,
        )
        .unwrap();
        let fluent_keys = extraction.keys;

        eprintln!("Extracted Fluent Keys: {:?}", fluent_keys.keys());

        assert!(extraction.diagnostics.is_empty());
        assert_eq!(fluent_keys.len(), 14);
        assert!(fluent_keys.contains_key("text"));
        assert!(fluent_keys.contains_key("text-kwargs"));
        assert!(fluent_keys.contains_key("text-args-term"));
        assert!(fluent_keys.contains_key("text-args-term-args"));
        assert!(fluent_keys.contains_key("text-message_reference"));
        assert!(fluent_keys.contains_key("text-message_reference-args"));
        assert!(fluent_keys.contains_key("text-selector"));
        assert!(fluent_keys.contains_key("text-selector-selectors"));
        assert!(fluent_keys.contains_key("text-selector-kwargs"));
        assert!(fluent_keys.contains_key("text-selector-reference-selector-kwargs-terms"));
        assert_eq!(extraction.py_files_count, 3);
        assert_eq!(extraction.py_files_with_keys, 2);
    }

    #[test]
    fn test_extract_fluent_keys_matcher_edges() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("app.py");
        std::fs::write(
            &code_path,
            r#"
L("named-key", kwarg="value", when=True)
i18n.get()
i18n.get(dynamic_key)
i18n.get("folder-key", _path="nested")
i18n.get("file-key", _path="custom.ftl")
i18n.set_locale("uk")
self.i18n.get("prefixed-get")
self.i18n.menu.open()
unknown("ignored")
"#,
        )
        .unwrap();

        let mut i18n_keys = FastHashSet::default();
        i18n_keys.insert("i18n".to_string());
        i18n_keys.insert("L".to_string());

        let mut prefixes = FastHashSet::default();
        prefixes.insert("self".to_string());

        let mut ignore_attributes = FastHashSet::default();
        ignore_attributes.insert("set_locale".to_string());

        let mut ignore_kwargs = FastHashSet::default();
        ignore_kwargs.insert("when".to_string());

        let extraction = extract_fluent_keys(
            &code_path,
            i18n_keys,
            prefixes,
            &FastHashSet::default(),
            ignore_attributes,
            ignore_kwargs,
            &PathBuf::from("_default.ftl"),
            false,
            None,
            false,
        )
        .unwrap();
        let fluent_keys = extraction.keys;

        assert_eq!(extraction.py_files_with_keys, 1);
        assert!(fluent_keys.contains_key("named-key"));
        assert!(fluent_keys.contains_key("folder-key"));
        assert!(fluent_keys.contains_key("file-key"));
        assert!(fluent_keys.contains_key("prefixed-get"));
        assert!(fluent_keys.contains_key("menu-open"));
        assert!(!fluent_keys.contains_key("set-locale"));

        assert_eq!(
            fluent_keys["folder-key"].path.as_ref(),
            &PathBuf::from("nested").join("_default.ftl")
        );
        assert_eq!(
            fluent_keys["file-key"].path.as_ref(),
            &PathBuf::from("custom.ftl")
        );

        let FluentEntry::Message(message) = fluent_keys["named-key"].entry.as_ref() else {
            panic!("expected message")
        };
        let elements = &message.value.as_ref().unwrap().elements;
        assert_eq!(elements.len(), 2);
    }

    #[test]
    fn test_extract_code_with_diagnostics_includes_source_location() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("app.py");
        std::fs::write(
            &code_path,
            r#"def handler():
    i18n.get("hello", name="Andrew")
"#,
        )
        .unwrap();

        let extracted = super::extract_code_with_diagnostics(
            &code_path,
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("_default.ftl"),
        )
        .unwrap();

        assert!(extracted.diagnostics.is_empty());
        assert_eq!(extracted.py_files_count, 1);
        assert_eq!(extracted.keys.len(), 1);
        assert_eq!(extracted.keys[0].key, "hello");
        assert_eq!(extracted.keys[0].ftl_path, PathBuf::from("_default.ftl"));
        assert_eq!(extracted.keys[0].kwargs, vec!["name"]);

        let location = extracted.keys[0].code_location.as_ref().unwrap();
        assert_eq!(location.path, code_path);
        assert_eq!(location.line, 2);
        assert_eq!(location.column, 5);
    }

    #[test]
    fn test_extract_code_with_diagnostics_reports_same_file_conflict() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("app.py");
        std::fs::write(
            &code_path,
            r#"i18n.get("hello", _path="one.ftl")
i18n.get("hello", _path="two.ftl")
"#,
        )
        .unwrap();

        let extracted = super::extract_code_with_diagnostics(
            &code_path,
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("_default.ftl"),
        )
        .unwrap();

        assert_eq!(extracted.keys.len(), 1);
        assert_eq!(extracted.diagnostics.len(), 1);
        assert_eq!(
            extracted.diagnostics[0].kind,
            ExtractionDiagnosticKind::KeyPathConflict
        );
        assert_eq!(extracted.diagnostics[0].key.as_deref(), Some("hello"));
        assert_eq!(extracted.diagnostics[0].locations.len(), 2);
        assert_eq!(extracted.diagnostics[0].locations[0].line, 1);
        assert_eq!(extracted.diagnostics[0].locations[1].line, 2);
    }

    #[test]
    fn test_extract_code_with_diagnostics_reports_cross_file_conflict() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        std::fs::write(code_dir.join("a.py"), r#"i18n.get("hello", name="Andrew")"#).unwrap();
        std::fs::write(code_dir.join("b.py"), r#"i18n.get("hello", title="Dr")"#).unwrap();

        let extracted = super::extract_code_with_diagnostics(
            &code_dir,
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("_default.ftl"),
        )
        .unwrap();

        assert_eq!(extracted.keys.len(), 1);
        assert_eq!(extracted.py_files_count, 2);
        assert_eq!(extracted.diagnostics.len(), 1);
        assert_eq!(
            extracted.diagnostics[0].kind,
            ExtractionDiagnosticKind::KeyMessageConflict
        );
        assert_eq!(extracted.diagnostics[0].key.as_deref(), Some("hello"));
        assert_eq!(extracted.diagnostics[0].locations.len(), 2);
    }

    #[test]
    fn test_parse_file_skips_empty_and_keyless_files() {
        let temp = TempDir::new().unwrap();
        let empty = temp.path().join("empty.py");
        let no_key = temp.path().join("no_key.py");
        std::fs::write(&empty, "").unwrap();
        std::fs::write(&no_key, "print('hello')").unwrap();

        for path in [&empty, &no_key] {
            let (keys, _, diagnostics) =
                super::parse_file(path, std::fs::metadata(path).unwrap().len(), i18n_options());
            assert!(keys.is_empty());
            assert!(diagnostics.is_empty(), "{}", path.display());
        }
    }

    #[test]
    fn test_parse_file_skips_calls_without_a_positional_string_key() {
        // Every line before `i18n.get("ok")` used to panic on `find_positional(0).unwrap()`
        // (`*args`, `**kwargs` and keyword-only calls are not "empty" arguments) or on
        // `attrs.last().unwrap()` (`self.i18n("...")` with `self` as a prefix leaves no
        // attributes). None of them is a key, except the direct prefixed call, which is
        // extracted like `i18n("...")`.
        let temp = TempDir::new().unwrap();
        let file = temp.path().join("wrappers.py");
        std::fs::write(
            &file,
            r#"
i18n.get(*args)
i18n.get(**kwargs)
i18n.get(key="x")
L(name="x")
L(*args)
L(**kwargs)
self.i18n(*args)
self.i18n(key="x")
self.i18n("self-call")
i18n("direct")
i18n.get("ok")
"#,
        )
        .unwrap();

        let i18n_keys = FastHashSet::from_iter(["i18n".to_string(), "L".to_string()]);
        let prefixes = FastHashSet::from_iter(["self".to_string()]);
        let options = ParseOptions {
            i18n_keys: &i18n_keys,
            i18n_keys_prefix: &prefixes,
            ignore_attributes: &EMPTY,
            ignore_kwargs: &EMPTY,
            default_ftl_file: &DEFAULT_FTL,
        };

        let (keys, _, diagnostics) =
            super::parse_file(&file, std::fs::metadata(&file).unwrap().len(), options);

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let mut found: Vec<&str> = keys.keys().map(String::as_str).collect();
        found.sort_unstable();
        assert_eq!(found, ["direct", "ok", "self-call"]);
    }

    #[test]
    fn test_parse_file_reports_invalid_utf8() {
        let temp = TempDir::new().unwrap();
        let invalid_utf8 = temp.path().join("invalid_utf8.py");
        std::fs::write(&invalid_utf8, b"x = 1\ni18n.get('\xFF')").unwrap();

        let (keys, _, diagnostics) = super::parse_file(
            &invalid_utf8,
            std::fs::metadata(&invalid_utf8).unwrap().len(),
            i18n_options(),
        );

        assert!(keys.is_empty());
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, ExtractionDiagnosticKind::InvalidUtf8);
        assert_eq!(diagnostics[0].key, None);
        assert!(
            diagnostics[0]
                .message
                .starts_with("Python file is not valid UTF-8: "),
            "{}",
            diagnostics[0].message
        );
        assert_eq!(diagnostics[0].locations.len(), 1);
        assert_eq!(diagnostics[0].locations[0].path, invalid_utf8);
        assert_eq!(diagnostics[0].locations[0].line, 2);
        assert_eq!(diagnostics[0].locations[0].column, 11);
    }

    #[test]
    fn test_parse_file_reports_python_syntax_errors_with_location() {
        let temp = TempDir::new().unwrap();
        let invalid_python = temp.path().join("invalid_python.py");
        std::fs::write(&invalid_python, "x = 1\ni18n.get(\"ok\")\ni18n.get(\n").unwrap();

        let (keys, _, diagnostics) = super::parse_file(
            &invalid_python,
            std::fs::metadata(&invalid_python).unwrap().len(),
            i18n_options(),
        );

        assert!(keys.is_empty(), "no keys are trusted from a broken file");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, ExtractionDiagnosticKind::ParseError);
        assert_eq!(diagnostics[0].key, None);
        assert!(
            diagnostics[0]
                .message
                .starts_with("Failed to parse Python file: "),
            "{}",
            diagnostics[0].message
        );
        assert_eq!(diagnostics[0].locations.len(), 1);
        assert_eq!(diagnostics[0].locations[0].path, invalid_python);
        assert!(diagnostics[0].locations[0].line >= 3);
    }

    #[test]
    fn test_parse_file_reports_unreadable_files() {
        let temp = TempDir::new().unwrap();
        let missing = temp.path().join("missing.py");

        let (keys, _, diagnostics) = super::parse_file(&missing, 1, i18n_options());

        assert!(keys.is_empty());
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, ExtractionDiagnosticKind::ReadError);
        assert!(
            diagnostics[0]
                .message
                .starts_with("Failed to read Python file: "),
            "{}",
            diagnostics[0].message
        );
        assert_eq!(diagnostics[0].locations[0].path, missing);
    }

    #[test]
    fn test_extract_fluent_keys_collects_file_errors_from_directory() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        std::fs::write(code_dir.join("good.py"), r#"i18n.get("hello")"#).unwrap();
        std::fs::write(code_dir.join("broken.py"), "i18n.get(").unwrap();

        let extraction = extract_fluent_keys(
            &code_dir,
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("_default.ftl"),
            false,
            None,
            false,
        )
        .unwrap();

        assert!(extraction.keys.contains_key("hello"));
        assert_eq!(extraction.diagnostics.len(), 1);
        assert!(extraction.diagnostics[0].is_file_error());
        assert_eq!(
            extraction.diagnostics[0].locations[0].path,
            code_dir.join("broken.py")
        );
    }

    #[test]
    fn test_extract_from_file_cache_hit_keyless_entry_and_stale_remove() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("app.py");
        std::fs::write(&path, r#"i18n.get("hello")"#).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let py_file = super::PyFile {
            path: path.clone(),
            size: metadata.len(),
            modified_ns: super::file_modified_ns(&metadata),
        };

        // Without a cache the keys are not converted for one.
        let (keys, _, diagnostics, update) =
            super::extract_from_file(&py_file, i18n_options(), None);
        assert!(keys.contains_key("hello"));
        assert!(diagnostics.is_empty());
        assert!(update.is_none());

        let mut cache = super::CacheFile {
            schema_version: 1,
            options: super::cache_options(
                &I18N_ONLY,
                &FastHashSet::default(),
                &FastHashSet::default(),
                &FastHashSet::default(),
                &FastHashSet::default(),
                &PathBuf::from("_default.ftl"),
            ),
            files: FastHashMap::default(),
            locales: FastHashMap::default(),
        };
        let (_, _, _, update) = super::extract_from_file(&py_file, i18n_options(), Some(&cache));
        let Some(super::CacheUpdate::Upsert(cache_key, cached_file)) = update else {
            panic!("expected cache upsert")
        };
        cache.files.insert(cache_key, cached_file);

        let (cached_keys, _, _, cached_update) =
            super::extract_from_file(&py_file, i18n_options(), Some(&cache));
        assert!(cached_keys.contains_key("hello"));
        assert!(cached_update.is_none());

        std::fs::write(&path, "print('hello')").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let changed = super::PyFile {
            path: path.clone(),
            size: metadata.len(),
            modified_ns: super::file_modified_ns(&metadata),
        };
        // A file without keys is cached as well, so the next run neither reads nor parses it.
        let (empty_keys, _, _, keyless_update) =
            super::extract_from_file(&changed, i18n_options(), Some(&cache));
        assert!(empty_keys.is_empty());
        let Some(super::CacheUpdate::Upsert(cache_key, keyless_file)) = keyless_update else {
            panic!("expected a cache upsert for a file without keys")
        };
        cache.files.insert(cache_key, keyless_file);

        let (cached_empty, _, _, keyless_hit) =
            super::extract_from_file(&changed, i18n_options(), Some(&cache));
        assert!(cached_empty.is_empty());
        assert!(keyless_hit.is_none());

        // Once the file gains a key, the stale empty entry is not used.
        std::fs::write(&path, r#"i18n.get("hello-again")"#).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let regained = super::PyFile {
            path: path.clone(),
            size: metadata.len(),
            modified_ns: super::file_modified_ns(&metadata),
        };
        let (regained_keys, _, _, regained_update) =
            super::extract_from_file(&regained, i18n_options(), Some(&cache));
        assert!(regained_keys.contains_key("hello-again"));
        assert!(matches!(
            regained_update,
            Some(super::CacheUpdate::Upsert(_, _))
        ));

        // A file that fails to parse is never cached, and drops a stale cache entry.
        std::fs::write(&path, "i18n.get(").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let broken = super::PyFile {
            path,
            size: metadata.len(),
            modified_ns: super::file_modified_ns(&metadata),
        };
        let (broken_keys, _, broken_diagnostics, broken_update) =
            super::extract_from_file(&broken, i18n_options(), Some(&cache));
        assert!(broken_keys.is_empty());
        assert_eq!(broken_diagnostics.len(), 1);
        assert!(matches!(broken_update, Some(super::CacheUpdate::Remove(_))));
    }

    #[test]
    fn test_sort_fluent_keys_by_path() {
        let mut fluent_keys: FastHashMap<String, FluentKey> = FastHashMap::default();

        let code_path1 = Arc::new(PathBuf::from("file1.py"));
        let ftl_path1 = Arc::new(PathBuf::from("file1.ftl"));
        let code_path2 = Arc::new(PathBuf::from("file2.py"));
        let ftl_path2 = Arc::new(PathBuf::from("file2.ftl"));

        fluent_keys.insert(
            "key1".to_string(),
            FluentKey::new(
                code_path1.clone(),
                "key1".to_string(),
                FluentEntry::Message(fluent_syntax::ast::Message {
                    id: fluent_syntax::ast::Identifier {
                        name: "key1".to_string(),
                    },
                    value: None,
                    attributes: vec![],
                    comment: None,
                }),
                ftl_path1.clone(),
                Some(0),
            ),
        );
        fluent_keys.insert(
            "key2".to_string(),
            FluentKey::new(
                code_path2.clone(),
                "key2".to_string(),
                FluentEntry::Message(fluent_syntax::ast::Message {
                    id: fluent_syntax::ast::Identifier {
                        name: "key2".to_string(),
                    },
                    value: None,
                    attributes: vec![],
                    comment: None,
                }),
                ftl_path2.clone(),
                Some(0),
            ),
        );

        let sorted = super::sort_fluent_keys_by_path(fluent_keys.clone());
        assert_eq!(sorted.len(), 2);
        assert!(sorted.contains_key(&ftl_path1.clone()));
        assert!(sorted.contains_key(&ftl_path2.clone()));
    }

    #[test]
    fn test_cache_is_not_shared_between_different_exclude_dirs() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        let cache_dir = temp.path().join("cache");
        std::fs::create_dir_all(code_dir.join("tests")).unwrap();
        std::fs::write(code_dir.join("app.py"), r#"i18n.get("hello")"#).unwrap();
        std::fs::write(
            code_dir.join("tests").join("test_app.py"),
            r#"i18n.get("only-in-tests")"#,
        )
        .unwrap();

        let run = |exclude_dirs: &FastHashSet<String>| {
            extract_fluent_keys(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                exclude_dirs,
                FastHashSet::default(),
                FastHashSet::default(),
                &DEFAULT_FTL,
                true,
                Some(&cache_dir),
                false,
            )
            .unwrap()
        };

        let everything = FastHashSet::default();
        let without_tests = FastHashSet::from_iter(["tests/**".to_string()]);

        assert_eq!(run(&everything).keys.len(), 2);
        assert_eq!(run(&without_tests).keys.len(), 1);

        // The second run rebuilt the cache with its own options: the entry for the excluded
        // test file is gone rather than carried over from the first run.
        let options = super::cache_options(
            &I18N_ONLY,
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &without_tests,
            &DEFAULT_FTL,
        );
        let cache = super::load_cache(&super::cache_file_path(Some(&cache_dir)), &options, false);
        assert_eq!(cache.files.len(), 1);
        assert!(cache.files.keys().all(|file| file.ends_with("app.py")));

        assert_eq!(run(&everything).keys.len(), 2);
    }

    #[test]
    fn test_extracts_keys_from_python_3_15_syntax() {
        // `lazy import` (PEP 810) and unpacking in comprehensions (PEP 798) are new in
        // Python 3.15; a file using them must parse instead of aborting the run.
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("app.py"),
            r#"lazy import json
lazy from os import path

def handler(i18n, rows, maps):
    flat = [*row for row in rows]
    merged = {**m for m in maps}
    return i18n.get("py315-key", count=len(flat))
"#,
        )
        .unwrap();

        let extraction = extract_fluent_keys(
            temp.path(),
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &DEFAULT_FTL,
            false,
            None,
            false,
        )
        .unwrap();

        assert!(
            extraction.diagnostics.is_empty(),
            "{:?}",
            extraction.diagnostics
        );
        assert!(extraction.keys.contains_key("py315-key"));
    }

    #[test]
    fn test_cache_drops_the_entry_of_a_file_that_stops_parsing() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        let cache_dir = temp.path().join("cache");
        std::fs::create_dir_all(&code_dir).unwrap();
        std::fs::write(code_dir.join("app.py"), r#"i18n.get("hello")"#).unwrap();

        let run = || {
            extract_fluent_keys(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                &FastHashSet::default(),
                FastHashSet::default(),
                FastHashSet::default(),
                &DEFAULT_FTL,
                true,
                Some(&cache_dir),
                false,
            )
            .unwrap()
        };
        let options = super::cache_options(
            &I18N_ONLY,
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &DEFAULT_FTL,
        );
        let cached_files = || {
            super::load_cache(&super::cache_file_path(Some(&cache_dir)), &options, false)
                .files
                .len()
        };

        assert_eq!(run().keys.len(), 1);
        assert_eq!(cached_files(), 1);

        // The file now fails to parse: its error is reported and its stale entry is removed, so
        // the cached keys cannot stand in for it on a later run.
        std::fs::write(code_dir.join("app.py"), "i18n.get(\"hello\"").unwrap();
        let extraction = run();
        assert!(extraction.keys.is_empty());
        assert_eq!(extraction.diagnostics.len(), 1);
        assert_eq!(cached_files(), 0);
    }

    #[test]
    fn test_cache_keeps_keyless_files_and_reports_broken_files_every_run() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        let cache_dir = temp.path().join("cache");
        std::fs::create_dir_all(&code_dir).unwrap();
        std::fs::write(code_dir.join("app.py"), r#"i18n.get("hello")"#).unwrap();
        std::fs::write(code_dir.join("plain.py"), "print('no keys here')").unwrap();
        std::fs::write(code_dir.join("broken.py"), "i18n.get(").unwrap();

        let run = || {
            extract_fluent_keys(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                &FastHashSet::default(),
                FastHashSet::default(),
                FastHashSet::default(),
                &DEFAULT_FTL,
                true,
                Some(&cache_dir),
                false,
            )
            .unwrap()
        };

        for _ in 0..2 {
            let extraction = run();
            assert_eq!(extraction.keys.len(), 1);
            assert_eq!(extraction.py_files_with_keys, 1);
            assert_eq!(
                extraction.diagnostics.len(),
                1,
                "the broken file is reported every run"
            );
        }

        let options = super::cache_options(
            &I18N_ONLY,
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &DEFAULT_FTL,
        );
        let cache = super::load_cache(&super::cache_file_path(Some(&cache_dir)), &options, false);
        let mut cached: Vec<&str> = cache.files.keys().map(String::as_str).collect();
        cached.sort_unstable();
        assert_eq!(cached.len(), 2, "{cached:?}");
        assert!(cached[0].ends_with("app.py") && cached[1].ends_with("plain.py"));
    }

    #[test]
    fn test_same_kwargs_in_a_different_order_across_files_is_one_key() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        std::fs::write(code_dir.join("a.py"), r#"i18n.get("order", a=1, b=2)"#).unwrap();
        std::fs::write(code_dir.join("b.py"), r#"i18n.get("order", b=2, a=1)"#).unwrap();
        std::fs::write(code_dir.join("c.py"), r#"i18n.get("order", b=2, a=1)"#).unwrap();

        // Files are reduced in parallel; the result must not depend on which one wins.
        for _ in 0..5 {
            let extracted = super::extract_code_with_diagnostics(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                &FastHashSet::default(),
                FastHashSet::default(),
                FastHashSet::default(),
                &PathBuf::from("_default.ftl"),
            )
            .unwrap();

            assert!(
                extracted.diagnostics.is_empty(),
                "{:?}",
                extracted.diagnostics
            );
            assert_eq!(extracted.keys.len(), 1);
            assert_eq!(extracted.keys[0].key, "order");
            assert_eq!(extracted.keys[0].kwargs, vec!["a", "b"]);
        }
    }

    #[test]
    fn test_cross_file_conflict_message_is_readable() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        let a_py = code_dir.join("a.py");
        let b_py = code_dir.join("b.py");
        std::fs::write(&a_py, r#"i18n.get("order", a=1, b=2)"#).unwrap();
        std::fs::write(&b_py, r#"i18n.get("order", a=1, c=3)"#).unwrap();

        let extracted = super::extract_code_with_diagnostics(
            &code_dir,
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("_default.ftl"),
        )
        .unwrap();

        assert_eq!(extracted.diagnostics.len(), 1);
        let diagnostic = &extracted.diagnostics[0];
        assert_eq!(
            diagnostic.kind,
            ExtractionDiagnosticKind::KeyMessageConflict
        );
        assert_eq!(diagnostic.key.as_deref(), Some("order"));
        assert_eq!(diagnostic.locations.len(), 2);

        // The sides are ordered by call site, so the text does not depend on which file the
        // parallel fold reduced first.
        assert_eq!(
            diagnostic.message,
            "Fluent key order is used with different keyword arguments: a, b and a, c"
        );
        assert_eq!(
            diagnostic.to_string(),
            format!(
                "[key-message-conflict] Fluent key order is used with different keyword arguments: a, b and a, c ({}:1:1, {}:1:1)",
                a_py.display(),
                b_py.display()
            )
        );
    }

    #[test]
    fn test_double_star_kwargs_in_another_file_mark_the_extracted_key() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        let b_py = code_dir.join("b.py");
        std::fs::write(code_dir.join("a.py"), r#"i18n.get("welcome")"#).unwrap();
        std::fs::write(&b_py, r#"i18n.get("welcome", **data)"#).unwrap();

        let extracted = super::extract_code_with_diagnostics(
            &code_dir,
            I18N_ONLY.clone(),
            FastHashSet::default(),
            &FastHashSet::default(),
            FastHashSet::default(),
            FastHashSet::default(),
            &PathBuf::from("_default.ftl"),
        )
        .unwrap();

        assert!(
            extracted.diagnostics.is_empty(),
            "{:?}",
            extracted.diagnostics
        );
        assert_eq!(extracted.keys.len(), 1);
        assert!(extracted.keys[0].kwargs.is_empty());
        let unknown = extracted.keys[0].kwargs_unknown.as_ref().unwrap();
        assert_eq!(unknown.path, b_py);
        assert_eq!((unknown.line, unknown.column), (1, 1));
    }

    #[test]
    fn test_cross_file_conflict_diagnostics_are_identical_across_runs() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        // Two conflicts on two keys, so both the per-diagnostic text and the overall order
        // have to be stable.
        std::fs::write(
            code_dir.join("a.py"),
            "i18n.get(\"order\", a=1, b=2)\ni18n.get(\"title\", x=1)\n",
        )
        .unwrap();
        std::fs::write(
            code_dir.join("b.py"),
            "i18n.get(\"title\", y=2)\ni18n.get(\"order\", a=1, c=3)\n",
        )
        .unwrap();

        let run = || {
            super::extract_code_with_diagnostics(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                &FastHashSet::default(),
                FastHashSet::default(),
                FastHashSet::default(),
                &PathBuf::from("_default.ftl"),
            )
            .unwrap()
            .diagnostics
        };

        let first = run();
        assert_eq!(first.len(), 2, "{first:?}");
        let rendered = first.iter().map(ToString::to_string).collect::<Vec<_>>();
        let a = code_dir.join("a.py").display().to_string();
        let b = code_dir.join("b.py").display().to_string();
        assert_eq!(
            rendered,
            vec![
                format!(
                    "[key-message-conflict] Fluent key order is used with different keyword arguments: a, b and a, c ({a}:1:1, {b}:2:1)"
                ),
                format!(
                    "[key-message-conflict] Fluent key title is used with different keyword arguments: x and y ({a}:2:1, {b}:1:1)"
                ),
            ]
        );

        for _ in 0..7 {
            assert_eq!(run(), first);
        }
    }

    #[test]
    fn test_double_star_calls_across_files_never_conflict_and_keep_the_explicit_call() {
        // (a.py, b.py, expected kwargs, file whose call is kept, file with the first `**`)
        let cases: [(&str, &str, &[&str], &str, &str); 4] = [
            (
                r#"i18n.get("welcome", name=x)"#,
                r#"i18n.get("welcome", **data)"#,
                &["name"],
                "a.py",
                "b.py",
            ),
            (
                r#"i18n.get("welcome", **data)"#,
                r#"i18n.get("welcome", name=x)"#,
                &["name"],
                "b.py",
                "a.py",
            ),
            (
                r#"i18n.get("welcome", b=2, **data)"#,
                r#"i18n.get("welcome", a=1, **data)"#,
                &["b"],
                "a.py",
                "a.py",
            ),
            (
                r#"i18n.get("welcome", **data)"#,
                r#"i18n.get("welcome", **other)"#,
                &[],
                "a.py",
                "a.py",
            ),
        ];

        for (a, b, kwargs, kept_in, double_star_in) in cases {
            let temp = TempDir::new().unwrap();
            let code_dir = temp.path().join("py");
            std::fs::create_dir_all(&code_dir).unwrap();
            std::fs::write(code_dir.join("a.py"), a).unwrap();
            std::fs::write(code_dir.join("b.py"), b).unwrap();

            // The parallel fold can reduce either file first; the result must not depend on it.
            for _ in 0..5 {
                let extracted = super::extract_code_with_diagnostics(
                    &code_dir,
                    I18N_ONLY.clone(),
                    FastHashSet::default(),
                    &FastHashSet::default(),
                    FastHashSet::default(),
                    FastHashSet::default(),
                    &PathBuf::from("_default.ftl"),
                )
                .unwrap();

                assert!(
                    extracted.diagnostics.is_empty(),
                    "[{a} / {b}] {:?}",
                    extracted.diagnostics
                );
                assert_eq!(extracted.keys.len(), 1, "[{a} / {b}]");
                let key = &extracted.keys[0];
                assert_eq!(key.kwargs, kwargs, "[{a} / {b}]");
                assert_eq!(
                    key.code_location.as_ref().unwrap().path,
                    code_dir.join(kept_in),
                    "[{a} / {b}] kept call"
                );
                assert_eq!(
                    key.kwargs_unknown.as_ref().unwrap().path,
                    code_dir.join(double_star_in),
                    "[{a} / {b}] first ** call"
                );
            }
        }
    }

    #[test]
    fn test_explicit_calls_still_conflict_across_files_next_to_a_double_star_call() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        std::fs::write(code_dir.join("a.py"), r#"i18n.get("order", a=1, b=2)"#).unwrap();
        std::fs::write(code_dir.join("b.py"), r#"i18n.get("order", **data)"#).unwrap();
        std::fs::write(code_dir.join("c.py"), r#"i18n.get("order", a=1, c=3)"#).unwrap();

        for _ in 0..5 {
            let extracted = super::extract_code_with_diagnostics(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                &FastHashSet::default(),
                FastHashSet::default(),
                FastHashSet::default(),
                &PathBuf::from("_default.ftl"),
            )
            .unwrap();

            // Only the two explicit calls take part; `b.py` is neither named nor a side.
            assert_eq!(
                extracted.diagnostics.len(),
                1,
                "{:?}",
                extracted.diagnostics
            );
            let diagnostic = &extracted.diagnostics[0];
            assert_eq!(
                diagnostic.kind,
                ExtractionDiagnosticKind::KeyMessageConflict
            );
            assert_eq!(
                diagnostic.message,
                "Fluent key order is used with different keyword arguments: a, b and a, c"
            );
            assert_eq!(
                diagnostic
                    .locations
                    .iter()
                    .map(|location| location.path.clone())
                    .collect::<Vec<_>>(),
                vec![code_dir.join("a.py"), code_dir.join("c.py")]
            );
            assert_eq!(
                extracted.keys[0].kwargs_unknown.as_ref().unwrap().path,
                code_dir.join("b.py")
            );
        }
    }

    /// The keys of `source`, a file at `path`, as its walk merges them, with the conflicts within
    /// it.
    fn file_keys(
        path: &str,
        source: &str,
    ) -> (FastHashMap<String, FluentKey>, Vec<ExtractionDiagnostic>) {
        use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
        let module = crate::ftl::python_source::PythonModule::parse(source).unwrap();
        let mut matcher = crate::ftl::matcher::I18nMatcher::new(
            PathBuf::from(path),
            source,
            DEFAULT_FTL.clone(),
            &I18N_ONLY,
            &EMPTY,
            &EMPTY,
            &EMPTY,
        );
        matcher.visit_body(module.suite());
        module.walked(matcher.nesting);
        (matcher.fluent_keys, matcher.diagnostics)
    }

    /// What a merge leaves of the keys: everything `extract`, `check`, `stub` and `rename` read
    /// of each, sorted.
    fn keys_summary(keys: &FastHashMap<String, FluentKey>) -> Vec<String> {
        let mut summary = keys.values().map(entry_summary).collect::<Vec<_>>();
        summary.sort();
        summary
    }

    /// Merges the keys of `files` the way `scan_py_files` does, with the split rayon would
    /// choose made explicit: the files are added in `order`, cut into parts before each index
    /// of `cuts`, and the parts merged two at a time, picked by `random`, until one is left.
    /// Returns the keys, the conflicts between files and how many calls the merge remembered as
    /// other forms of their keys.
    fn merge_split(
        files: &[FastHashMap<String, FluentKey>],
        order: &[usize],
        cuts: &[usize],
        random: &mut Random,
    ) -> (Vec<String>, Vec<ExtractionDiagnostic>, usize) {
        let mut parts = Vec::new();
        let mut part = super::KeyMerge::default();
        for (position, &file) in order.iter().enumerate() {
            if cuts.contains(&position) {
                parts.push(std::mem::take(&mut part));
            }
            part.add_file(files[file].clone());
        }
        parts.push(part);
        while parts.len() > 1 {
            let a = parts.swap_remove(random.below(parts.len()));
            let b = parts.swap_remove(random.below(parts.len()));
            parts.push(a.merge(b));
        }
        let merged = parts.pop().unwrap();
        let other_forms = merged.other_forms_len();
        let mut diagnostics = Vec::new();
        let keys = merged.finish(&mut diagnostics);
        super::sort_diagnostics(&mut diagnostics);
        (keys_summary(&keys), diagnostics, other_forms)
    }

    /// The merge of `files` by its definition, from all the calls at once: the kept call of a
    /// key is the first call without `**kwargs` by path and position, or the first call when
    /// every call has `**`; one conflict per other `_path`, with the call of that path that
    /// would be kept, and, between calls without `**` with the kept `_path`, one per other set
    /// of keyword arguments, with its first call.
    fn merge_by_definition(
        files: &[FastHashMap<String, FluentKey>],
    ) -> (Vec<String>, Vec<ExtractionDiagnostic>) {
        use crate::ftl::matcher::path_conflict_message;
        use crate::ftl::matcher::{conflict_diagnostic, kwargs_conflict_message};
        use std::collections::BTreeMap;

        let star = |key: &FluentKey| {
            key.kwargs_unknown.is_some() && key.kwargs_unknown == key.source_location
        };
        let rank = |key: &FluentKey| (star(key), key.source_location.clone());
        let mut calls: BTreeMap<&str, Vec<&FluentKey>> = BTreeMap::new();
        for file in files {
            for (key, call) in file {
                calls.entry(key.as_str()).or_default().push(call);
            }
        }

        let mut keys = FastHashMap::default();
        let mut diagnostics = Vec::new();
        for (key, calls) in calls {
            let first = calls
                .iter()
                .copied()
                .min_by_key(|&call| rank(call))
                .unwrap();
            let first_star = star(first);
            let mut kept = first.clone();
            kept.kwargs_unknown = calls
                .iter()
                .filter_map(|call| call.kwargs_unknown.clone())
                .min();

            let mut per_path: BTreeMap<PathBuf, &FluentKey> = BTreeMap::new();
            let mut per_kwargs: BTreeMap<Vec<String>, &FluentKey> = BTreeMap::new();
            for &call in &calls {
                if call.path != first.path {
                    let known = per_path.entry(call.path.as_ref().clone()).or_insert(call);
                    if rank(call) < rank(known) {
                        *known = call;
                    }
                } else if !first_star && !star(call) && call.entry != first.entry {
                    let known = per_kwargs
                        .entry(super::kwargs_from_key(call))
                        .or_insert(call);
                    if call.source_location < known.source_location {
                        *known = call;
                    }
                }
            }
            for other in per_path.into_values() {
                diagnostics.push(conflict_diagnostic(
                    ExtractionDiagnosticKind::KeyPathConflict,
                    &kept,
                    other,
                    path_conflict_message,
                ));
            }
            for other in per_kwargs.into_values() {
                diagnostics.push(conflict_diagnostic(
                    ExtractionDiagnosticKind::KeyMessageConflict,
                    &kept,
                    other,
                    kwargs_conflict_message,
                ));
            }
            keys.insert(key.to_string(), kept);
        }
        super::sort_diagnostics(&mut diagnostics);
        (keys_summary(&keys), diagnostics)
    }

    /// A random permutation of `0..len`.
    fn shuffled(len: usize, random: &mut Random) -> Vec<usize> {
        let mut order = (0..len).collect::<Vec<_>>();
        for index in (1..len).rev() {
            order.swap(index, random.below(index + 1));
        }
        order
    }

    /// Merging the same files in any order and any split gives the same keys, kept calls and
    /// conflicts, the ones the definition gives; the merge remembers other forms only when there
    /// is a conflict between files.
    #[test]
    fn test_merging_files_in_any_order_and_split_gives_the_same_result() {
        let forms = [
            "",
            ", a=1",
            ", b=1",
            ", b=1, a=1",
            ", **data",
            ", a=1, **data",
            ", _path=\"p.ftl\"",
            ", _path=\"p.ftl\", a=1",
            ", _path=\"p.ftl\", **data",
            ", _path=\"q.ftl\"",
        ];
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let (mut with_conflicts, mut without_conflicts, mut with_conflicts_in_a_file) = (0, 0, 0);
        for _ in 0..400 {
            // A few forms per project, so calls in the same form are common too.
            let palette = (0..2 + random.below(3))
                .map(|_| forms[random.below(forms.len())])
                .collect::<Vec<_>>();
            let mut files = Vec::new();
            for index in 0..1 + random.below(8) {
                let mut source = String::new();
                for _ in 0..1 + random.below(3) {
                    let key = ["k0", "k1"][random.below(2)];
                    let form = palette[random.below(palette.len())];
                    source.push_str(&format!("i18n.get(\"{key}\"{form})\n"));
                }
                let (keys, diagnostics) = file_keys(&format!("m{index:02}.py"), &source);
                with_conflicts_in_a_file += usize::from(!diagnostics.is_empty());
                files.push(keys);
            }

            let expected = merge_by_definition(&files);
            if expected.1.is_empty() {
                without_conflicts += 1;
            } else {
                with_conflicts += 1;
            }
            for _ in 0..6 {
                let order = shuffled(files.len(), &mut random);
                let cuts = (0..files.len())
                    .filter(|_| random.below(2) == 0)
                    .collect::<Vec<_>>();
                let (keys, diagnostics, other_forms) =
                    merge_split(&files, &order, &cuts, &mut random);
                assert_eq!(
                    (&keys, &diagnostics),
                    (&expected.0, &expected.1),
                    "{order:?} {cuts:?}"
                );
                assert_eq!(other_forms == 0, diagnostics.is_empty(), "{other_forms}");
            }
        }
        // The projects are neither all with nor all without conflicts.
        assert!(with_conflicts > 100, "{with_conflicts}");
        assert!(without_conflicts > 50, "{without_conflicts}");
        assert!(with_conflicts_in_a_file > 50, "{with_conflicts_in_a_file}");
    }

    /// The projects of the report: each conflicting form is named once, with its first call,
    /// next to the kept call, whatever the split. Before, each merge of two parts compared only
    /// the calls the parts kept, so the lines and the calls they named followed the split.
    #[test]
    fn test_conflicts_between_files_are_one_per_form_whatever_the_split() {
        let files = (0..12)
            .map(|index| {
                file_keys(
                    &format!("f{index:02}.py"),
                    &format!("i18n.get(\"k\", a{}=1)\n", index % 3),
                )
                .0
            })
            .collect::<Vec<_>>();
        let expected = [
            "[key-message-conflict] Fluent key k is used with different keyword arguments: a0 and a1 (f00.py:1:1, f01.py:1:1)",
            "[key-message-conflict] Fluent key k is used with different keyword arguments: a0 and a2 (f00.py:1:1, f02.py:1:1)",
        ];

        let mut random = Random(7);
        let splits: [(Vec<usize>, Vec<usize>); 5] = [
            ((0..12).collect(), vec![]),
            ((0..12).rev().collect(), vec![]),
            ((0..12).collect(), vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
            ((0..12).collect(), vec![3, 6, 9]),
            ((0..12).rev().collect(), vec![2, 5, 8, 11]),
        ];
        for (order, cuts) in splits {
            let (keys, diagnostics, other_forms) = merge_split(&files, &order, &cuts, &mut random);
            let rendered = diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            assert_eq!(rendered, expected, "{order:?} {cuts:?}");
            assert_eq!(keys.len(), 1);
            assert!(keys[0].starts_with("k _default.ftl [\"a0\"]"), "{keys:?}");
            // One call each of `a1` and `a2`.
            assert_eq!(other_forms, 2);
        }
    }

    /// The order the calls come in changes nothing when a call is absorbed by the kept call
    /// before a call of another form arrives, or when the kept call is later replaced by an
    /// earlier call of another form.
    #[test]
    fn test_calls_absorbed_by_the_kept_call_still_count_once_it_is_replaced() {
        let cases: [(&[&str], &[&str]); 3] = [
            // A `**` call with `_path="p.ftl"` arrives while a call without `**` of that path is
            // kept; the call of `q.ftl` before them is then kept. The conflict names the call
            // of `p.ftl` that would be kept: the one without `**`.
            (
                &[
                    "i18n.get(\"k\", _path=\"q.ftl\")\n",
                    "i18n.get(\"k\", _path=\"p.ftl\", **data)\n",
                    "i18n.get(\"k\", _path=\"p.ftl\")\n",
                ],
                &[
                    "[key-path-conflict] Fluent key k has different paths: q.ftl and p.ftl (m0.py:1:1, m2.py:1:1)",
                ],
            ),
            // `a=1` is kept and absorbs a later `a=1`; then an earlier `b=1` is kept, and the
            // first `a=1` is named.
            (
                &[
                    "i18n.get(\"k\", b=1)\n",
                    "i18n.get(\"k\", a=1)\n",
                    "i18n.get(\"k\", a=1)\n",
                ],
                &[
                    "[key-message-conflict] Fluent key k is used with different keyword arguments: b and a (m0.py:1:1, m1.py:1:1)",
                ],
            ),
            // A file with a conflict of its own gives the merge its kept call only: the other
            // form of that file is reported within the file, and once more next to the call of
            // that form in another file.
            (
                &[
                    "i18n.get(\"k\", a=1)\ni18n.get(\"k\", b=1)\n",
                    "i18n.get(\"k\", b=1)\n",
                ],
                &[
                    "[key-message-conflict] Fluent key k is used with different keyword arguments: a and b (m0.py:1:1, m1.py:1:1)",
                ],
            ),
        ];

        let mut random = Random(11);
        for (sources, expected) in cases {
            let files = sources
                .iter()
                .enumerate()
                .map(|(index, source)| file_keys(&format!("m{index}.py"), source).0)
                .collect::<Vec<_>>();
            for _ in 0..20 {
                let order = shuffled(files.len(), &mut random);
                let cuts = (0..files.len())
                    .filter(|_| random.below(2) == 0)
                    .collect::<Vec<_>>();
                let (_, diagnostics, _) = merge_split(&files, &order, &cuts, &mut random);
                let rendered = diagnostics
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                assert_eq!(rendered, expected, "{sources:?} {order:?} {cuts:?}");
            }
        }

        // The conflict within the file is reported by the file itself, as before.
        let (_, diagnostics) = file_keys("m0.py", "i18n.get(\"k\", a=1)\ni18n.get(\"k\", b=1)\n");
        assert_eq!(
            diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "[key-message-conflict] Fluent key k is used with different keyword arguments: a and b (m0.py:1:1, m0.py:2:1)"
            ]
        );
    }

    /// A project that calls a key with and without `**kwargs`, with the same `_path`, in many
    /// files has no conflict, and the merge remembers no other form for it.
    #[test]
    fn test_a_project_without_conflicts_remembers_no_other_form() {
        let sources = [
            "i18n.get(\"k\", a=1, b=2)\ni18n.get(\"x\", _path=\"p.ftl\")\n",
            "i18n.get(\"k\", **data)\ni18n.get(\"x\", _path=\"p.ftl\", **data)\n",
            "i18n.get(\"k\", b=2, a=1)\ni18n.get(\"x\", _path=\"./p.ftl\")\n",
            "i18n.get(\"k\", a=1, **data)\n",
            "i18n.get(\"k\", b=2, a=1)\ni18n.get(\"x\", _path=\"p.ftl\")\n",
        ];
        let files = sources
            .iter()
            .enumerate()
            .map(|(index, source)| file_keys(&format!("m{index}.py"), source).0)
            .collect::<Vec<_>>();

        let expected = merge_by_definition(&files);
        assert!(expected.1.is_empty(), "{:?}", expected.1);
        let mut random = Random(3);
        for _ in 0..30 {
            let order = shuffled(files.len(), &mut random);
            let cuts = (0..files.len())
                .filter(|_| random.below(2) == 0)
                .collect::<Vec<_>>();
            let (keys, diagnostics, other_forms) = merge_split(&files, &order, &cuts, &mut random);
            assert_eq!(other_forms, 0, "{order:?} {cuts:?}");
            assert_eq!((keys, diagnostics), expected, "{order:?} {cuts:?}");
        }
    }

    /// A run with the cache, cold and then warm, gives the keys and conflicts of a run without
    /// it: the files with a conflict of their own are read again, the others come from the
    /// cache, and the conflicts between files are built from both.
    #[test]
    fn test_conflicts_between_files_are_the_same_with_a_warm_cache() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        for index in 0..12 {
            std::fs::write(
                code_dir.join(format!("f{index:02}.py")),
                format!("i18n.get(\"k\", a{}=1)\n", index % 3),
            )
            .unwrap();
        }
        std::fs::write(
            code_dir.join("g.py"),
            "i18n.get(\"k\", b=1)\ni18n.get(\"k\", a0=1)\ni18n.get(\"x\", _path=\"p.ftl\")\n",
        )
        .unwrap();
        std::fs::write(code_dir.join("h.py"), "i18n.get(\"x\", _path=\"q.ftl\")\n").unwrap();
        let cache_dir = temp.path().join("cache");

        let run = |use_cache: bool| {
            let extraction = extract_fluent_keys(
                &code_dir,
                I18N_ONLY.clone(),
                EMPTY.clone(),
                &EMPTY,
                EMPTY.clone(),
                EMPTY.clone(),
                &DEFAULT_FTL,
                use_cache,
                Some(&cache_dir),
                false,
            )
            .unwrap();
            (keys_summary(&extraction.keys), extraction.diagnostics)
        };

        let without_cache = run(false);
        let rendered = without_cache
            .1
            .iter()
            .map(|diagnostic| diagnostic.message.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                "Fluent key k is used with different keyword arguments: a0 and a1",
                "Fluent key k is used with different keyword arguments: a0 and a2",
                "Fluent key k is used with different keyword arguments: a0 and b",
                "Fluent key k is used with different keyword arguments: b and a0",
                "Fluent key x has different paths: p.ftl and q.ftl",
            ]
        );
        assert_eq!(run(true), without_cache, "cold cache");
        assert_eq!(run(true), without_cache, "warm cache");
    }

    /// The cache updates of the files under `root`, read against `cache`, in the order of the
    /// files.
    fn cache_updates(root: &Path, cache: &super::CacheFile) -> Vec<super::CacheUpdate> {
        super::find_py_files(root, &empty_exclude_matcher(root))
            .iter()
            .filter_map(|file| super::extract_from_file(file, i18n_options(), Some(cache)).3)
            .collect()
    }

    /// The updates in the order a scan split as `merge_split` describes returns them: the files
    /// added in `order`, cut into parts before each index of `cuts`, and the parts joined two at a
    /// time, picked by `random`.
    fn split_order(
        mut updates: Vec<super::CacheUpdate>,
        order: &[usize],
        cuts: &[usize],
        random: &mut Random,
    ) -> Vec<super::CacheUpdate> {
        let mut slots = updates.drain(..).map(Some).collect::<Vec<_>>();
        let mut parts = vec![Vec::new()];
        for (position, &file) in order.iter().enumerate() {
            if cuts.contains(&position) {
                parts.push(Vec::new());
            }
            parts.last_mut().unwrap().push(slots[file].take().unwrap());
        }
        while parts.len() > 1 {
            let mut a = parts.swap_remove(random.below(parts.len()));
            let b = parts.swap_remove(random.below(parts.len()));
            a.extend(b);
            parts.push(a);
        }
        parts.pop().unwrap()
    }

    /// The bytes of the cache file at `path` once `updates` are applied to what it holds.
    fn cache_bytes_after(
        path: &Path,
        prior: Option<&[u8]>,
        updates: Vec<super::CacheUpdate>,
    ) -> Vec<u8> {
        match prior {
            Some(bytes) => std::fs::write(path, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
        let options =
            super::cache_options(&I18N_ONLY, &EMPTY, &EMPTY, &EMPTY, &EMPTY, &DEFAULT_FTL);
        let mut cache = super::load_cache(path, &options, false);
        super::apply_cache_updates(&mut cache, updates);
        super::save_cache(path, &cache);
        std::fs::read(path).unwrap()
    }

    /// The cache file comes out the same byte for byte whatever order and split the scan returns
    /// the updates in: written from scratch, and updated with changed, new and broken files,
    /// whose entries are replaced, added and removed.
    #[test]
    fn test_cache_file_is_the_same_whatever_order_and_split_the_updates_come_in() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(&code_dir).unwrap();
        // Enough files that the order of insertion moves entries in the map.
        let count = 300;
        for index in 0..count {
            std::fs::write(
                code_dir.join(format!("f{index:03}.py")),
                format!("i18n.get(\"k{index}\", a=1)\n"),
            )
            .unwrap();
        }
        let cache_path = temp.path().join("cache.bin");
        let options =
            super::cache_options(&I18N_ONLY, &EMPTY, &EMPTY, &EMPTY, &EMPTY, &DEFAULT_FTL);
        let empty = super::load_cache(&temp.path().join("none.bin"), &options, false);
        let mut random = Random(0x5851_f42d_4c95_7f2d);

        // Written from scratch.
        let in_file_order = cache_bytes_after(&cache_path, None, cache_updates(&code_dir, &empty));
        for _ in 0..8 {
            let order = shuffled(count, &mut random);
            let cuts = (0..count)
                .filter(|_| random.below(16) == 0)
                .collect::<Vec<_>>();
            let updates = split_order(cache_updates(&code_dir, &empty), &order, &cuts, &mut random);
            let bytes = cache_bytes_after(&cache_path, None, updates);
            assert!(bytes == in_file_order, "{order:?} {cuts:?}");
        }

        // Updated: every third file changes, every seventh stops parsing and loses its entry,
        // and new files are added.
        let prior = in_file_order;
        std::fs::write(&cache_path, &prior).unwrap();
        let loaded = super::load_cache(&cache_path, &options, false);
        for index in (0..count).step_by(3) {
            std::fs::write(
                code_dir.join(format!("f{index:03}.py")),
                format!("i18n.get(\"k{index}\", b=1, c=2)\n"),
            )
            .unwrap();
        }
        for index in (1..count).step_by(7) {
            std::fs::write(code_dir.join(format!("f{index:03}.py")), "i18n.get(\n").unwrap();
        }
        for index in count..count + 100 {
            std::fs::write(
                code_dir.join(format!("f{index:03}.py")),
                format!("i18n.get(\"k{index}\")\n"),
            )
            .unwrap();
        }
        let updates = cache_updates(&code_dir, &loaded);
        let removals = updates
            .iter()
            .filter(|update| matches!(update, super::CacheUpdate::Remove(_)))
            .count();
        assert!(removals > 30, "{removals}");
        let total = updates.len();
        let updated = cache_bytes_after(&cache_path, Some(&prior), updates);
        assert!(updated != prior);
        for _ in 0..8 {
            let order = shuffled(total, &mut random);
            let cuts = (0..total)
                .filter(|_| random.below(16) == 0)
                .collect::<Vec<_>>();
            let updates = split_order(
                cache_updates(&code_dir, &loaded),
                &order,
                &cuts,
                &mut random,
            );
            let bytes = cache_bytes_after(&cache_path, Some(&prior), updates);
            assert!(bytes == updated, "{order:?} {cuts:?}");
        }
    }

    #[test]
    fn test_exclude_patterns_with_and_without_a_directory_suffix() {
        let temp = TempDir::new().unwrap();
        let code_dir = temp.path().join("py");
        std::fs::create_dir_all(code_dir.join("generated")).unwrap();
        std::fs::write(code_dir.join("app.py"), r#"i18n.get("kept")"#).unwrap();
        std::fs::write(code_dir.join("skip_me.py"), r#"i18n.get("file-excluded")"#).unwrap();
        std::fs::write(
            code_dir.join("generated").join("gen.py"),
            r#"i18n.get("dir-excluded")"#,
        )
        .unwrap();

        let run = |exclude_dirs: &[&str]| {
            super::extract_code_with_diagnostics_cached(
                &code_dir,
                I18N_ONLY.clone(),
                FastHashSet::default(),
                &exclude_dirs.iter().map(|dir| dir.to_string()).collect(),
                FastHashSet::default(),
                FastHashSet::default(),
                &DEFAULT_FTL,
                false,
                None,
                false,
            )
        };

        let extracted = run(&["skip_me.py", "generated/**"]).unwrap();
        let keys: Vec<&str> = extracted.keys.iter().map(|key| key.key.as_str()).collect();
        assert_eq!(keys, ["kept"]);

        // A pattern that is not a valid glob is an error, not a silently ignored exclude.
        assert!(run(&["[unclosed"]).is_err());
    }

    /// Random numbers for the test below, the same on every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }

        /// One line of Python: a call in one of the forms the matcher reads, of one of a few
        /// keys, or something else.
        fn line(&mut self, out: &mut String) {
            let key = format!("k{}", self.below(3));
            let kwargs = [
                "",
                ", name=1",
                ", count=2",
                ", **data",
                ", _path=\"pages/menu.ftl\"",
                ", _path=folder",
            ][self.below(6)];
            let line = match self.below(16) {
                0 | 1 => format!("i18n.get(\"{key}\"{kwargs})"),
                2 => format!("i18n.get('{key}'{kwargs})"),
                3 => format!("i18n.{key}(x=0{kwargs})"),
                4 => format!("i18n.menu.{key}(x=0{kwargs})"),
                5 => format!("self.i18n.get(\"{key}\"{kwargs})"),
                6 => format!("L(\"{key}\"{kwargs})"),
                7 => format!("i18n.get(f\"{key}\"{kwargs})"),
                8 => format!("i18n.get(f\"k{{kind}}\"{kwargs})"),
                9 => format!("i18n.get(\"k\" \"{}\"{kwargs})", &key[1..]),
                10 => {
                    format!("def f(i18n):\n    return i18n.get(\n        \"{key}\"{kwargs},\n    )")
                }
                11 => format!("i18n.get({key}{kwargs})"),
                12 => "i18n.get(".to_string(),
                13 => "List = LOG = 1".to_string(),
                _ => "print(1)".to_string(),
            };
            out.push_str(&line);
            out.push('\n');
        }
    }

    /// What `ftl rename` read before it found the calls in the walk of the extraction: the calls
    /// of `site_key` from a second parse of each file, with the key as the file adds it.
    fn key_sites_from_a_second_parse(
        root: &Path,
        options: ParseOptions<'_>,
        site_key: &str,
    ) -> Vec<(
        PathBuf,
        String,
        Vec<crate::ftl::matcher::KeySite>,
        Option<String>,
    )> {
        use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
        let mut found = Vec::new();
        for file in super::find_py_files(root, &empty_exclude_matcher(root)) {
            let content = std::fs::read(&file.path).unwrap();
            if !super::may_call_i18n_key(&content, options.i18n_keys) {
                continue;
            }
            let Ok(source) = String::from_utf8(content) else {
                continue;
            };
            let Ok(module) = crate::ftl::python_source::PythonModule::parse(&source) else {
                continue;
            };
            let mut matcher = crate::ftl::matcher::I18nMatcher::new(
                file.path.clone(),
                &source,
                options.default_ftl_file.to_path_buf(),
                options.i18n_keys,
                options.i18n_keys_prefix,
                options.ignore_attributes,
                options.ignore_kwargs,
            )
            .record_sites_of(site_key);
            matcher.visit_body(module.suite());
            module.walked(matcher.nesting);
            let entry = matcher.fluent_keys.get(site_key).map(entry_summary);
            if !matcher.sites.is_empty() || entry.is_some() {
                let sites = std::mem::take(&mut matcher.sites);
                found.push((file.path, source, sites, entry));
            }
        }
        found
    }

    /// What `rename` reads of a key: its file, variables and first call.
    fn entry_summary(key: &FluentKey) -> String {
        format!(
            "{} {} {:?} {:?} {:?}",
            key.key,
            key.path.display(),
            super::kwargs_from_key(key),
            key.source_location,
            key.kwargs_unknown
        )
    }

    /// The walk that records the calls for `ftl rename` extracts what `extract` does, and finds
    /// the calls a second parse of each file found before.
    #[test]
    fn test_recording_sites_extracts_the_same_and_finds_the_same_calls_in_random_projects() {
        static KEYS: LazyLock<FastHashSet<String>> =
            LazyLock::new(|| FastHashSet::from_iter(["i18n".to_string(), "L".to_string()]));
        static PREFIXES: LazyLock<FastHashSet<String>> =
            LazyLock::new(|| FastHashSet::from_iter(["self".to_string()]));
        let options = ParseOptions {
            i18n_keys: &KEYS,
            i18n_keys_prefix: &PREFIXES,
            ignore_attributes: &EMPTY,
            ignore_kwargs: &EMPTY,
            default_ftl_file: &DEFAULT_FTL,
        };
        let site_keys = ["k0", "k1", "k2", "menu-k0", "k3"];

        let mut random = Random(0x2545_f491_4f6c_dd1d);
        let mut files_with_sites = 0;
        for _ in 0..150 {
            let temp = TempDir::new().unwrap();
            for index in 0..1 + random.below(4) {
                let mut source = String::new();
                for _ in 0..random.below(6) {
                    random.line(&mut source);
                }
                let dir = if index % 2 == 0 { "" } else { "pages/" };
                let path = temp.path().join(format!("{dir}m{index}.py"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, source).unwrap();
            }
            let site_key = site_keys[random.below(site_keys.len())];

            let extracted = extract_fluent_keys(
                temp.path(),
                KEYS.clone(),
                PREFIXES.clone(),
                &EMPTY,
                EMPTY.clone(),
                EMPTY.clone(),
                &DEFAULT_FTL,
                false,
                None,
                false,
            )
            .unwrap();
            let (recorded, key_sites) = super::extract_fluent_keys_recording_sites(
                temp.path(),
                &KEYS,
                &PREFIXES,
                &EMPTY,
                &EMPTY,
                &EMPTY,
                &DEFAULT_FTL,
                site_key,
            )
            .unwrap();

            let summary = |extraction: &super::CodeExtraction| {
                let mut keys = extraction
                    .keys
                    .iter()
                    .map(|(key, value)| (key.clone(), value.path.as_ref().clone()))
                    .collect::<Vec<_>>();
                keys.sort();
                (
                    keys,
                    extraction.patterns.clone(),
                    extraction.diagnostics.clone(),
                    extraction.py_files_count,
                    extraction.py_files_with_keys,
                )
            };
            assert_eq!(summary(&recorded), summary(&extracted), "{site_key}");

            let expected = key_sites_from_a_second_parse(temp.path(), options, site_key);
            let actual = key_sites
                .into_iter()
                .map(|file| {
                    (
                        file.path,
                        file.source,
                        file.sites,
                        file.entry.as_ref().map(entry_summary),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{site_key}");
            files_with_sites += actual.len();
        }
        // The projects are not all without calls of the key.
        assert!(files_with_sites > 50, "{files_with_sites}");
    }
}
