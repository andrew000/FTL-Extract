use crate::ftl::code_extractor::kwargs_from_key;
use crate::ftl::consts::DEFAULT_CACHE_DIR;
use crate::ftl::diagnostics::{CodeLocation, KeyPattern};
use crate::ftl::matcher::{FluentEntry, FluentKey, code_message};
use crate::ftl::utils::{FastHashMap, FastHashSet};
use bincode_next::{Decode, Encode};
use log::error;
use std::fs;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

// Bump whenever `CacheOptions` or the cached key layout changes; older files are then ignored.
pub(super) const CACHE_SCHEMA_VERSION: u32 = 8;

#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(super) struct CacheOptions {
    i18n_keys: Vec<String>,
    i18n_keys_prefix: Vec<String>,
    ignore_attributes: Vec<String>,
    ignore_kwargs: Vec<String>,
    exclude_dirs: Vec<String>,
    default_ftl_file: PathBuf,
}

#[derive(Clone, Debug, Encode, Decode)]
pub(super) struct CacheFile {
    pub(super) schema_version: u32,
    pub(super) options: CacheOptions,
    pub(super) files: FastHashMap<String, CachedPyFile>,
    /// Locales `extract` found nothing to do in, keyed by [`file_cache_key`] of the locale
    /// directory.
    pub(super) locales: FastHashMap<String, CachedLocale>,
}

/// A locale directory as `extract` left it after a run that changed nothing in it: no key
/// added, updated or commented out, no file rewritten. While the inputs and the files are the
/// same, the next run would change nothing either, so it skips the locale.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(super) struct CachedLocale {
    /// [`locale_inputs`] of the run: the keys found in code and the settings that shape the
    /// output.
    pub(super) inputs: u128,
    /// Every `.ftl` file of the locale, as listed and stat-ed before it was read.
    pub(super) files: Vec<CachedFtlFile>,
    /// Messages stored in the locale, for the statistics of a skipped run.
    pub(super) stored_keys_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(super) struct CachedFtlFile {
    /// Relative to the locale directory, with `/` separators.
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) modified_ns: u128,
}

/// The `.ftl` files of a locale with their size and modification time, in listing order.
/// Taken from the directory listing, so they cost no call per file on Windows.
pub(super) fn ftl_file_states(
    locale_dir: &Path,
    entries: &[(PathBuf, fs::Metadata)],
) -> Vec<CachedFtlFile> {
    entries
        .iter()
        .map(|(path, metadata)| CachedFtlFile {
            path: file_cache_key(path.strip_prefix(locale_dir).unwrap_or(path)),
            size: metadata.len(),
            modified_ns: file_modified_ns(metadata),
        })
        .collect()
}

/// A fingerprint of everything besides the `.ftl` files that decides what `extract` writes for
/// a locale: each key found in code (name, `_path`, variables, whether a call passes
/// `**kwargs`), each f-string pattern and its file, the comment mode and the line endings. The other settings are part of the
/// cache options, and a cache with other options is discarded.
///
/// Each key is hashed on its own, by two independently seeded SipHash runs that make a 128-bit
/// value, and the values are added up, so the keys need no sorting and are hashed in parallel.
/// A collision, which would skip a locale that has work to do, is out of reach. The value only
/// has to be the same within one build of `ftl`: the cache file is named after the version.
pub(super) fn locale_inputs(
    in_code_fluent_keys: &FastHashMap<String, FluentKey>,
    patterns: &[KeyPattern],
    comment_mode: &impl std::fmt::Debug,
    line_endings: &impl std::fmt::Debug,
) -> u128 {
    use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};

    let keys = in_code_fluent_keys
        .par_iter()
        .map(|(_, key)| {
            hash128(|hasher| {
                key.key.hash(hasher);
                key.path.hash(hasher);
                if let FluentEntry::Message(message) = key.entry.as_ref()
                    && let Some(pattern) = &message.value
                {
                    for element in &pattern.elements {
                        if let fluent_syntax::ast::PatternElement::Placeable {
                            expression:
                                fluent_syntax::ast::Expression::Inline(
                                    fluent_syntax::ast::InlineExpression::VariableReference { id },
                                ),
                        } = element
                        {
                            id.name.hash(hasher);
                        }
                    }
                }
                key.kwargs_unknown.is_some().hash(hasher);
            })
        })
        .reduce(|| 0, u128::wrapping_add);
    hash128(|hasher| {
        format!("{comment_mode:?}").hash(hasher);
        format!("{line_endings:?}").hash(hasher);
        in_code_fluent_keys.len().hash(hasher);
        keys.hash(hasher);
        // Sorted and one per pattern and file, so the order is stable; call sites do not count.
        for pattern in patterns {
            pattern.pattern.hash(hasher);
            pattern.ftl_path.hash(hasher);
        }
    })
}

/// Hashes what `write` feeds in with two independently seeded SipHash runs.
fn hash128(write: impl Fn(&mut std::hash::DefaultHasher)) -> u128 {
    use std::hash::Hasher;

    let mut halves = [0u64; 2];
    for (seed, half) in halves.iter_mut().enumerate() {
        let mut hasher = std::hash::DefaultHasher::new();
        hasher.write_usize(seed);
        write(&mut hasher);
        *half = hasher.finish();
    }
    (u128::from(halves[0]) << 64) | u128::from(halves[1])
}

#[derive(Clone, Debug, Encode, Decode)]
pub(super) struct CachedPyFile {
    pub(super) size: u64,
    pub(super) modified_ns: u128,
    keys: Vec<CachedFluentKey>,
    patterns: Vec<CachedKeyPattern>,
}

/// A [`KeyPattern`] found in a file; its call site is in the file the entry is for.
#[derive(Clone, Debug, Encode, Decode)]
struct CachedKeyPattern {
    pattern: String,
    code_path: PathBuf,
    ftl_path: PathBuf,
    line: usize,
    column: usize,
}

#[derive(Clone, Debug, Encode, Decode)]
struct CachedFluentKey {
    key: String,
    code_path: PathBuf,
    ftl_path: PathBuf,
    kwargs: Vec<String>,
    source_line: Option<usize>,
    source_column: Option<usize>,
    /// Line and column (in `code_path`) of the first call that passed `**kwargs`.
    kwargs_unknown_line: Option<usize>,
    kwargs_unknown_column: Option<usize>,
}

pub(super) enum CacheUpdate {
    Upsert(String, CachedPyFile),
    Remove(String),
}

fn sorted_values(values: &FastHashSet<String>) -> Vec<String> {
    let mut values = values.iter().cloned().collect::<Vec<_>>();
    values.sort_unstable();
    values
}

pub(super) fn cache_options(
    i18n_keys: &FastHashSet<String>,
    i18n_keys_prefix: &FastHashSet<String>,
    ignore_attributes: &FastHashSet<String>,
    ignore_kwargs: &FastHashSet<String>,
    exclude_dirs: &FastHashSet<String>,
    default_ftl_file: &Path,
) -> CacheOptions {
    CacheOptions {
        i18n_keys: sorted_values(i18n_keys),
        i18n_keys_prefix: sorted_values(i18n_keys_prefix),
        ignore_attributes: sorted_values(ignore_attributes),
        ignore_kwargs: sorted_values(ignore_kwargs),
        exclude_dirs: sorted_values(exclude_dirs),
        default_ftl_file: default_ftl_file.to_path_buf(),
    }
}

pub(super) fn cache_file_path(cache_path: Option<&Path>) -> PathBuf {
    let file_name = format!(
        "extract-{}-v{CACHE_SCHEMA_VERSION}.bin",
        env!("CARGO_PKG_VERSION")
    );

    if let Some(path) = cache_path {
        if path.extension().is_some() {
            path.to_path_buf()
        } else {
            path.join(file_name)
        }
    } else {
        PathBuf::from(DEFAULT_CACHE_DIR).join(file_name)
    }
}

/// A cache file larger than this is not read. The cache of a project with a hundred thousand
/// keys takes a few megabytes.
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// Why the cache must not be read from or written to `path`, if so.
///
/// The cache path is inside the project, which `ftl` may run on without trusting it, e.g. in CI
/// on a pull request. A symlink committed there, as the cache file or as its directory, would
/// make the run read, overwrite or create a file somewhere else (CWE-59), so neither is
/// followed. A junction on Windows counts as a symlink.
pub(super) fn unusable_cache_path(path: &Path) -> Option<String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Some(format!(
            "the cache directory {} is a symbolic link",
            parent.display()
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Some(format!(
            "the cache file {} is a symbolic link",
            path.display()
        )),
        Ok(metadata) if !metadata.is_file() => Some(format!(
            "the cache path {} is not a regular file",
            path.display()
        )),
        _ => None,
    }
}

/// Gives a cache directory named like the default one a `.gitignore` that ignores everything
/// in it, as pytest does for `.pytest_cache`, so the cache is never committed by accident. A
/// directory or file with another name is left alone.
///
/// The file is only ever created, never opened: whatever is at that name already, a dangling
/// symlink included, stays as it is.
fn ignore_default_cache_dir(dir: &Path) {
    use std::io::Write;

    if dir.file_name() != Some(std::ffi::OsStr::new(DEFAULT_CACHE_DIR)) {
        return;
    }
    let gitignore = dir.join(".gitignore");
    let created = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&gitignore)
        .and_then(|mut file| file.write_all(b"# Created by ftl-extract.\n*\n"));
    if let Err(err) = created
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        error!(target: "extractor:code", "Failed to write {}: {}", gitignore.display(), err);
    }
}

pub(super) fn file_cache_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub(super) fn file_modified_ns(metadata: &fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

/// The cache stored at `path`, or an empty one when there is none that fits `options`.
///
/// The file may come from anywhere, a shared CI cache for one, so it is read as untrusted data:
/// only a regular file of a sane size, and decoded with a limit on what it may allocate.
/// [`unusable_cache_path`] is the caller's check that the path may be used at all.
pub(super) fn load_cache(path: &Path, options: &CacheOptions, clear_cache: bool) -> CacheFile {
    let empty = || CacheFile {
        schema_version: CACHE_SCHEMA_VERSION,
        options: options.clone(),
        files: FastHashMap::default(),
        locales: FastHashMap::default(),
    };

    if clear_cache {
        // Removes a symlink itself, never what it points to.
        let _ = fs::remove_file(path);
    }

    let readable = fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_CACHE_BYTES);
    if !readable {
        return empty();
    }
    let Ok(content) = fs::read(path) else {
        return empty();
    };

    match decode_cache(&content) {
        Some(cache)
            if cache.schema_version == CACHE_SCHEMA_VERSION && cache.options == *options =>
        {
            cache
        }
        _ => empty(),
    }
}

/// Decodes a cache file, or `None` when it is not one.
///
/// Every length in the file is a claim on memory, and without a limit ten crafted bytes ask
/// for an allocation that aborts the process. What a real cache needs is in proportion to its
/// size, so that is what decoding may allocate.
fn decode_cache(content: &[u8]) -> Option<CacheFile> {
    use bincode_next::de::read::{Reader, SliceReader};
    use bincode_next::de::{Decoder, DecoderImpl};

    // In memory an entry takes up to 8 times its encoded size; twice that, and room for the
    // fixed parts, is allowed.
    let allowed = content.len().saturating_mul(16).saturating_add(1024 * 1024);

    // The limit is a constant of the configuration type. To tie it to the size of this file,
    // the decoder gets the highest one and starts with all but `allowed` of it used up.
    let config = bincode_next::config::standard().with_limit::<{ usize::MAX }>();
    let mut decoder = DecoderImpl::new(SliceReader::new(content), config, ());
    decoder.claim_bytes_read(usize::MAX - allowed).ok()?;

    let cache = <CacheFile as Decode<()>>::decode(&mut decoder).ok()?;
    // Bytes left over mean the file is something else.
    decoder.reader().peek_u8().is_none().then_some(cache)
}

pub(super) fn save_cache(path: &Path, cache: &CacheFile) {
    if let Some(problem) = unusable_cache_path(path) {
        error!(target: "extractor:code", "Not writing the cache: {problem}.");
        return;
    }
    if let Some(parent) = path.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        error!(target: "extractor:code", "Failed to create cache directory {}: {}", parent.display(), err);
        return;
    }
    if let Some(parent) = path.parent() {
        ignore_default_cache_dir(parent);
    }

    let config = bincode_next::config::standard();
    match bincode_next::encode_to_vec(cache, config) {
        Ok(content) => {
            // Renamed into place: a symlink that appears at `path` is replaced, not followed.
            if let Err(err) = common::write_atomically(path, &content) {
                error!(target: "extractor:code", "Failed to write cache {}: {}", path.display(), err);
            }
        }
        Err(err) => {
            error!(target: "extractor:code", "Failed to serialize extraction cache: {}", err)
        }
    }
}

/// The `Arc` of `path` among those already made for a file, or a new one: the keys of a file
/// share a handful of paths, so each is allocated once, as a fresh parse does.
fn shared_path(paths: &mut Vec<Arc<PathBuf>>, path: &Path) -> Arc<PathBuf> {
    if let Some(shared) = paths.iter().find(|shared| shared.as_path() == path) {
        return shared.clone();
    }
    let shared = Arc::new(path.to_path_buf());
    paths.push(shared.clone());
    shared
}

fn cached_key_to_fluent_key(cached: &CachedFluentKey, paths: &mut Vec<Arc<PathBuf>>) -> FluentKey {
    // `code_message` builds the same message a fresh parse does; a cache written by another
    // build is never read, since the file name carries the version and the schema.
    let mut fluent_key = FluentKey::new(
        shared_path(paths, &cached.code_path),
        cached.key.clone(),
        FluentEntry::Message(code_message(cached.key.clone(), cached.kwargs.clone())),
        shared_path(paths, &cached.ftl_path),
        None,
    );

    if let (Some(line), Some(column)) = (cached.source_line, cached.source_column) {
        fluent_key.source_location = Some(CodeLocation {
            path: fluent_key.code_path.as_ref().clone(),
            line,
            column,
        });
    }
    if let (Some(line), Some(column)) = (cached.kwargs_unknown_line, cached.kwargs_unknown_column) {
        fluent_key.kwargs_unknown = Some(CodeLocation {
            path: fluent_key.code_path.as_ref().clone(),
            line,
            column,
        });
    }

    fluent_key
}

fn fluent_key_to_cached_key(fluent_key: FluentKey) -> CachedFluentKey {
    let kwargs = kwargs_from_key(&fluent_key);
    let line_column = |location: &Option<CodeLocation>| {
        (
            location.as_ref().map(|location| location.line),
            location.as_ref().map(|location| location.column),
        )
    };
    let (source_line, source_column) = line_column(&fluent_key.source_location);
    let (kwargs_unknown_line, kwargs_unknown_column) = line_column(&fluent_key.kwargs_unknown);

    CachedFluentKey {
        key: fluent_key.key,
        code_path: fluent_key.code_path.as_ref().clone(),
        ftl_path: fluent_key.path.as_ref().clone(),
        kwargs,
        source_line,
        source_column,
        kwargs_unknown_line,
        kwargs_unknown_column,
    }
}

pub(super) fn cached_file_to_keys(cached: &CachedPyFile) -> FastHashMap<String, FluentKey> {
    let mut paths = Vec::new();
    let mut keys = FastHashMap::with_capacity_and_hasher(cached.keys.len(), Default::default());
    for cached_key in &cached.keys {
        let key = cached_key_to_fluent_key(cached_key, &mut paths);
        keys.insert(key.key.clone(), key);
    }
    keys
}

pub(super) fn cached_file_patterns(cached: &CachedPyFile) -> Vec<KeyPattern> {
    cached
        .patterns
        .iter()
        .map(|cached| KeyPattern {
            pattern: cached.pattern.clone(),
            ftl_path: cached.ftl_path.clone(),
            code_location: CodeLocation {
                path: cached.code_path.clone(),
                line: cached.line,
                column: cached.column,
            },
        })
        .collect()
}

pub(super) fn keys_to_cached_file(
    size: u64,
    modified_ns: u128,
    keys: &FastHashMap<String, FluentKey>,
    patterns: &[KeyPattern],
) -> CachedPyFile {
    CachedPyFile {
        size,
        modified_ns,
        keys: keys
            .values()
            .cloned()
            .map(fluent_key_to_cached_key)
            .collect(),
        patterns: patterns
            .iter()
            .map(|pattern| CachedKeyPattern {
                pattern: pattern.pattern.clone(),
                code_path: pattern.code_location.path.clone(),
                ftl_path: pattern.ftl_path.clone(),
                line: pattern.code_location.line,
                column: pattern.code_location.column,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    fn options(default_ftl_file: &str) -> CacheOptions {
        let keys = FastHashSet::from_iter(["i18n".to_string()]);
        cache_options(
            &keys,
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &PathBuf::from(default_ftl_file),
        )
    }

    fn fluent_key() -> FluentKey {
        FluentKey::new(
            Arc::new(PathBuf::from("app.py")),
            "hello".to_string(),
            FluentEntry::Message(fluent_syntax::ast::Message {
                id: fluent_syntax::ast::Identifier {
                    name: "hello".to_string(),
                },
                value: Some(fluent_syntax::ast::Pattern {
                    elements: vec![
                        fluent_syntax::ast::PatternElement::TextElement {
                            value: "hello".to_string(),
                        },
                        fluent_syntax::ast::PatternElement::Placeable {
                            expression: fluent_syntax::ast::Expression::Inline(
                                fluent_syntax::ast::InlineExpression::VariableReference {
                                    id: fluent_syntax::ast::Identifier {
                                        name: "name".to_string(),
                                    },
                                },
                            ),
                        },
                    ],
                }),
                attributes: vec![],
                comment: None,
            }),
            Arc::new(PathBuf::from("_default.ftl")),
            None,
        )
    }

    fn term_key() -> FluentKey {
        FluentKey::new(
            Arc::new(PathBuf::from("app.py")),
            "brand".to_string(),
            FluentEntry::Term(fluent_syntax::ast::Term {
                id: fluent_syntax::ast::Identifier {
                    name: "brand".to_string(),
                },
                value: fluent_syntax::ast::Pattern { elements: vec![] },
                attributes: vec![],
                comment: None,
            }),
            Arc::new(PathBuf::from("_default.ftl")),
            None,
        )
    }

    #[test]
    fn test_cache_file_path_uses_versioned_name_for_directories() {
        assert_eq!(
            cache_file_path(None),
            PathBuf::from(".ftl-extract-cache")
                .join(format!("extract-{}-v8.bin", env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(
            cache_file_path(Some(Path::new("cache-dir"))),
            PathBuf::from("cache-dir")
                .join(format!("extract-{}-v8.bin", env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(
            cache_file_path(Some(Path::new("custom.bin"))),
            PathBuf::from("custom.bin")
        );
    }

    #[test]
    fn test_file_cache_key_normalizes_windows_separators() {
        assert_eq!(file_cache_key(Path::new("src\\app.py")), "src/app.py");
    }

    #[test]
    fn test_cache_roundtrip_and_option_mismatch() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("cache.bin");
        let opts = options("_default.ftl");

        let mut keys = FastHashMap::default();
        let key = fluent_key();
        keys.insert(key.key.clone(), key);

        let cached_file = keys_to_cached_file(123, 456, &keys, &[]);
        let mut cache = CacheFile {
            schema_version: CACHE_SCHEMA_VERSION,
            options: opts.clone(),
            files: FastHashMap::default(),
            locales: FastHashMap::default(),
        };
        cache.files.insert("app.py".to_string(), cached_file);

        save_cache(&path, &cache);

        let loaded = load_cache(&path, &opts, false);
        let loaded_file = loaded.files.get("app.py").unwrap();
        assert_eq!(loaded_file.size, 123);
        assert_eq!(loaded_file.modified_ns, 456);

        let loaded_keys = cached_file_to_keys(loaded_file);
        let loaded_key = loaded_keys.get("hello").unwrap();
        assert_eq!(loaded_key.path.as_ref(), &PathBuf::from("_default.ftl"));

        let mismatched = load_cache(&path, &options("other.ftl"), false);
        assert!(mismatched.files.is_empty());
    }

    #[test]
    fn test_non_message_cache_key_has_no_kwargs() {
        let mut keys = FastHashMap::default();
        let key = term_key();
        keys.insert(key.key.clone(), key);

        let cached_file = keys_to_cached_file(1, 2, &keys, &[]);
        let loaded_keys = cached_file_to_keys(&cached_file);

        let loaded = loaded_keys.get("brand").unwrap();
        let FluentEntry::Message(message) = loaded.entry.as_ref() else {
            panic!("cached keys are reconstructed as messages")
        };
        assert_eq!(message.value.as_ref().unwrap().elements.len(), 1);
    }

    #[test]
    fn test_load_cache_clear_cache_removes_existing_file() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("cache.bin");
        fs::write(&path, b"bad cache").unwrap();

        let loaded = load_cache(&path, &options("_default.ftl"), true);

        assert!(loaded.files.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn test_cache_rejects_different_exclude_dirs() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("cache.bin");
        let keys = FastHashSet::from_iter(["i18n".to_string()]);
        let empty = FastHashSet::default();
        let with_excludes = |excludes: &FastHashSet<String>| {
            cache_options(
                &keys,
                &empty,
                &empty,
                &empty,
                excludes,
                &PathBuf::from("_default.ftl"),
            )
        };
        let none = with_excludes(&FastHashSet::default());
        let tests = with_excludes(&FastHashSet::from_iter(["**/tests/**".to_string()]));

        let mut cache = CacheFile {
            schema_version: CACHE_SCHEMA_VERSION,
            options: none.clone(),
            files: FastHashMap::default(),
            locales: FastHashMap::default(),
        };
        let mut keys_map = FastHashMap::default();
        let key = fluent_key();
        keys_map.insert(key.key.clone(), key);
        cache.files.insert(
            "app.py".to_string(),
            keys_to_cached_file(1, 2, &keys_map, &[]),
        );
        save_cache(&path, &cache);

        assert_eq!(load_cache(&path, &none, false).files.len(), 1);
        assert!(load_cache(&path, &tests, false).files.is_empty());
    }

    #[test]
    fn test_cached_call_order_kwargs_are_normalized_on_load() {
        // An entry written by a build that stored kwargs in call order must produce the same
        // message as a fresh parse, which sorts them.
        let cached = CachedFluentKey {
            key: "order".to_string(),
            code_path: PathBuf::from("app.py"),
            ftl_path: PathBuf::from("_default.ftl"),
            kwargs: vec!["b".to_string(), "a".to_string()],
            source_line: Some(1),
            source_column: Some(1),
            kwargs_unknown_line: None,
            kwargs_unknown_column: None,
        };

        let loaded = cached_key_to_fluent_key(&cached, &mut Vec::new());

        assert_eq!(kwargs_from_key(&loaded), vec!["a", "b"]);
        assert_eq!(
            loaded.entry.as_ref(),
            &FluentEntry::Message(code_message(
                "order".to_string(),
                vec!["a".to_string(), "b".to_string()]
            ))
        );
    }

    #[test]
    fn test_kwargs_unknown_survives_a_cache_round_trip() {
        let mut key = fluent_key();
        key.kwargs_unknown = Some(CodeLocation {
            path: key.code_path.as_ref().clone(),
            line: 7,
            column: 5,
        });
        let expected = key.kwargs_unknown.clone();
        let mut keys = FastHashMap::default();
        keys.insert(key.key.clone(), key);

        let cached_file = keys_to_cached_file(1, 2, &keys, &[]);
        let loaded = cached_file_to_keys(&cached_file);

        assert_eq!(loaded["hello"].kwargs_unknown, expected);

        let plain = keys_to_cached_file(
            1,
            2,
            &FastHashMap::from_iter([("k".to_string(), fluent_key())]),
            &[],
        );
        assert_eq!(cached_file_to_keys(&plain)["hello"].kwargs_unknown, None);
    }

    #[test]
    fn test_kept_call_double_star_flag_survives_a_cache_round_trip() {
        // The flag is derived from `kwargs_unknown == source_location`; both locations are
        // cached, so a `**`-only key still yields to an explicit call from another file after
        // being loaded from the cache.
        let mut double_star_only = fluent_key();
        double_star_only.source_location = Some(CodeLocation {
            path: double_star_only.code_path.as_ref().clone(),
            line: 3,
            column: 1,
        });
        double_star_only.kwargs_unknown = double_star_only.source_location.clone();
        assert!(double_star_only.kept_call_has_double_star());

        let mut explicit = fluent_key();
        explicit.source_location = Some(CodeLocation {
            path: explicit.code_path.as_ref().clone(),
            line: 1,
            column: 1,
        });
        explicit.kwargs_unknown = Some(CodeLocation {
            path: explicit.code_path.as_ref().clone(),
            line: 9,
            column: 1,
        });
        assert!(!explicit.kept_call_has_double_star());

        for (key, expected) in [(double_star_only, true), (explicit, false)] {
            let keys = FastHashMap::from_iter([(key.key.clone(), key)]);
            let loaded = cached_file_to_keys(&keys_to_cached_file(1, 2, &keys, &[]));
            assert_eq!(loaded["hello"].kept_call_has_double_star(), expected);
        }
    }

    fn cache_with_keys(files: usize, keys_per_file: usize) -> CacheFile {
        let mut cache = CacheFile {
            schema_version: CACHE_SCHEMA_VERSION,
            options: options("_default.ftl"),
            files: FastHashMap::default(),
            locales: FastHashMap::default(),
        };
        for file in 0..files {
            let mut keys = FastHashMap::default();
            for index in 0..keys_per_file {
                let mut key = fluent_key();
                key.key = format!("k{index}");
                keys.insert(key.key.clone(), key);
            }
            cache
                .files
                .insert(format!("f{file}.py"), keys_to_cached_file(1, 2, &keys, &[]));
        }
        cache
    }

    #[test]
    fn test_crafted_lengths_do_not_allocate() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("cache.bin");
        let opts = options("_default.ftl");

        // Each of these claims a container of gigabytes or more; decoding them without a limit
        // aborts the process on the allocation.
        for crafted in [
            &[
                0x08, 0x01, 0xfd, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
            ][..],
            &[0x08, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00][..],
            &[0x08, 0xfc, 0xff, 0xff, 0xff, 0x7f][..],
        ] {
            assert!(decode_cache(crafted).is_none(), "{crafted:x?}");
            fs::write(&path, crafted).unwrap();
            assert!(load_cache(&path, &opts, false).files.is_empty());
        }
    }

    #[test]
    fn test_cache_with_trailing_bytes_is_not_a_cache() {
        let config = bincode_next::config::standard();
        let mut content = bincode_next::encode_to_vec(cache_with_keys(1, 1), config).unwrap();
        assert!(decode_cache(&content).is_some());

        content.push(0);
        assert!(decode_cache(&content).is_none());
        content.truncate(content.len() - 2);
        assert!(decode_cache(&content).is_none());
    }

    #[test]
    fn test_the_decode_limit_leaves_room_for_real_caches() {
        let temp = TempDir::new().unwrap();
        let opts = options("_default.ftl");

        // Many files with few short keys, and few files with many: the shapes where memory
        // is largest next to the encoded size.
        for (files, keys_per_file) in [(0, 0), (1, 1), (20_000, 1), (3, 20_000), (300, 300)] {
            let path = temp
                .path()
                .join(format!("cache-{files}-{keys_per_file}.bin"));
            save_cache(&path, &cache_with_keys(files, keys_per_file));

            let loaded = load_cache(&path, &opts, false);
            assert_eq!(loaded.files.len(), files);
            assert!(
                loaded
                    .files
                    .values()
                    .all(|file| file.keys.len() == keys_per_file)
            );
        }
    }

    #[test]
    fn test_cache_is_not_used_through_a_linked_directory() {
        let temp = TempDir::new().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let cache_dir = temp.path().join(DEFAULT_CACHE_DIR);
        crate::ftl::ftl_path::link_dir(&outside, &cache_dir);
        let path = cache_dir.join("cache.bin");

        let problem = unusable_cache_path(&path).unwrap();
        assert!(problem.contains("symbolic link"), "{problem}");

        save_cache(&path, &cache_with_keys(1, 1));
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        // A plain directory and a file that does not exist yet are fine.
        let plain = temp.path().join("plain").join("cache.bin");
        assert_eq!(unusable_cache_path(&plain), None);
        save_cache(&plain, &cache_with_keys(1, 1));
        assert_eq!(unusable_cache_path(&plain), None);
        assert_eq!(unusable_cache_path(Path::new("cache.bin")), None);

        // A directory where the file should be.
        assert!(unusable_cache_path(temp.path()).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn test_cache_is_not_read_or_written_through_a_symlinked_file() {
        let temp = TempDir::new().unwrap();
        let opts = options("_default.ftl");
        let victim = temp.path().join("important.txt");
        fs::write(&victim, "IMPORTANT DATA").unwrap();
        let path = temp.path().join("cache.bin");
        std::os::unix::fs::symlink(&victim, &path).unwrap();

        assert!(unusable_cache_path(&path).is_some());
        save_cache(&path, &cache_with_keys(1, 1));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "IMPORTANT DATA");

        // Clearing the cache removes the link and leaves its target.
        assert!(load_cache(&path, &opts, true).files.is_empty());
        assert!(fs::symlink_metadata(&path).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "IMPORTANT DATA");

        // A device behind the link is never read; reading `/dev/zero` would not end.
        std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
        assert!(load_cache(&path, &opts, false).files.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_gitignore_is_not_created_through_a_dangling_symlink() {
        let temp = TempDir::new().unwrap();
        let cache_dir = temp.path().join(DEFAULT_CACHE_DIR);
        fs::create_dir_all(&cache_dir).unwrap();
        let target = temp.path().join("created-elsewhere");
        std::os::unix::fs::symlink(&target, cache_dir.join(".gitignore")).unwrap();

        save_cache(&cache_dir.join("cache.bin"), &cache_with_keys(1, 1));

        assert!(!target.exists());
        assert!(cache_dir.join("cache.bin").is_file());
    }

    #[test]
    fn test_default_cache_dir_gets_a_gitignore_once() {
        let temp = TempDir::new().unwrap();
        let cache_dir = temp.path().join(DEFAULT_CACHE_DIR);
        let path = cache_dir.join("cache.bin");

        save_cache(&path, &cache_with_keys(1, 1));
        let gitignore = cache_dir.join(".gitignore");
        assert_eq!(
            fs::read_to_string(&gitignore).unwrap(),
            "# Created by ftl-extract.\n*\n"
        );

        // An existing file is the user's and stays.
        fs::write(&gitignore, "mine\n").unwrap();
        save_cache(&path, &cache_with_keys(2, 1));
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "mine\n");
    }

    #[test]
    fn test_save_cache_logs_instead_of_failing_when_it_cannot_write() {
        let temp = TempDir::new().unwrap();
        let cache = CacheFile {
            schema_version: CACHE_SCHEMA_VERSION,
            options: options("_default.ftl"),
            files: FastHashMap::default(),
            locales: FastHashMap::default(),
        };

        // The parent of the cache file is a file, so the directory cannot be created.
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        save_cache(&blocker.join("cache.bin"), &cache);
        assert!(!blocker.join("cache.bin").exists());

        // The cache path is a directory, so the file cannot be written.
        let directory = temp.path().join("cache.bin");
        std::fs::create_dir(&directory).unwrap();
        save_cache(&directory, &cache);
        assert!(directory.is_dir());
    }
}
