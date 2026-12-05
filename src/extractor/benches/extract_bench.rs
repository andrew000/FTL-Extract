mod gen_fixtures;

use criterion::{Criterion, criterion_group, criterion_main};
use extractor::ftl::consts::{
    CommentsKeyModes, DEFAULT_I18N_KEYS, DEFAULT_IGNORE_KWARGS, LineEndings,
};
use extractor::ftl::ftl_extractor::{ExtractConfig, extract};
use extractor::ftl::utils::FastHashSet;
use gen_fixtures::{setup_large_fixtures, setup_project_fixtures, setup_sparse_project_fixtures};
use mimalloc::MiMalloc;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

// Match the `ftl` binary, which uses mimalloc as its global allocator.
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const LANGS_1: &[&str] = &["en"];
const LANGS_5: &[&str] = &["en", "uk", "pl", "de", "fr"];
const LANGS_10: &[&str] = &["en", "uk", "pl", "de", "fr", "es", "it", "pt", "ja", "zh"];

/// `extra_i18n_keys` are added to the default keys.
fn make_config(
    code_path: PathBuf,
    locales_path: PathBuf,
    languages: &[&str],
    extra_i18n_keys: &[&str],
) -> ExtractConfig {
    let mut i18n_keys = DEFAULT_I18N_KEYS.clone();
    i18n_keys.extend(extra_i18n_keys.iter().map(|key| key.to_string()));

    ExtractConfig {
        code_path,
        locales_path,
        languages: languages.iter().map(|lang| lang.to_string()).collect(),
        i18n_keys,
        i18n_keys_prefix: FastHashSet::default(),
        exclude_dirs: FastHashSet::default(),
        ignore_attributes: FastHashSet::default(),
        ignore_kwargs: DEFAULT_IGNORE_KWARGS.clone(),
        default_ftl_file: PathBuf::from("_default.ftl"),
        comment_keys_mode: CommentsKeyModes::Comment,
        line_endings: LineEndings::LF,
        // dry_run leaves the fixtures untouched, so every iteration sees the same files.
        dry_run: true,
        diff: false,
        cache: false,
        cache_path: None,
        clear_cache: false,
        allow_parse_errors: false,
        leak_memory: false,
    }
}

/// Times `extract` on fixtures written once by `setup`.
///
/// The fixtures are created outside the measured loop and reused by every
/// iteration: on Windows the first open of a freshly written file costs several
/// milliseconds (antivirus scan, cache miss), which would otherwise dominate the
/// measurement. One untimed `extract` warms the OS file cache before Criterion
/// starts its own warm-up.
fn bench_extract(c: &mut Criterion, name: &str, languages: &[&str], setup: impl FnOnce(&Path)) {
    bench_extract_with_keys(c, name, languages, &["self", "cls"], setup);
}

fn bench_extract_with_keys(
    c: &mut Criterion,
    name: &str,
    languages: &[&str],
    extra_i18n_keys: &[&str],
    setup: impl FnOnce(&Path),
) {
    let tmp = TempDir::new().unwrap();
    setup(tmp.path());
    let config = make_config(
        tmp.path().join("code"),
        tmp.path().join("locales"),
        languages,
        extra_i18n_keys,
    );
    let stats = extract(config.clone()).unwrap();
    // The fixtures already hold every key, so the bench measures the steady-state path.
    assert!(
        stats.ftl_in_code_keys_count > 0,
        "{name}: no keys found in code"
    );
    assert!(
        stats.ftl_keys_added.values().all(|&n| n == 0)
            && stats.ftl_keys_commented.values().all(|&n| n == 0),
        "{name}: fixtures out of sync with code: {stats:?}"
    );

    c.bench_function(name, |b| b.iter(|| extract(config.clone()).unwrap()));
}

fn bench_500keys_1lang(c: &mut Criterion) {
    bench_extract(c, "500keys_1lang", LANGS_1, |dir| {
        setup_large_fixtures(dir, 500, LANGS_1)
    });
}

fn bench_500keys_5langs(c: &mut Criterion) {
    bench_extract(c, "500keys_5langs", LANGS_5, |dir| {
        setup_large_fixtures(dir, 500, LANGS_5)
    });
}

fn bench_500keys_10langs(c: &mut Criterion) {
    bench_extract(c, "500keys_10langs", LANGS_10, |dir| {
        setup_large_fixtures(dir, 500, LANGS_10)
    });
}

fn bench_2000keys_10langs(c: &mut Criterion) {
    bench_extract(c, "2000keys_10langs", LANGS_10, |dir| {
        setup_large_fixtures(dir, 2000, LANGS_10)
    });
}

/// A project-shaped fixture: 100 modules with 20 keys each (2000 keys), split
/// over several `.ftl` files via `_path=`, in 5 languages.
fn bench_project_100files_5langs(c: &mut Criterion) {
    bench_extract(c, "project_100files_5langs", LANGS_5, |dir| {
        setup_project_fixtures(dir, 100, 20, LANGS_5)
    });
}

/// Most modules have no i18n call: 20 keyed modules (20 keys each) and 400 ordinary ones
/// that use `List`, `Literal` and `LOG`, with the default keys only, in 5 languages.
fn bench_sparse_project_420files_5langs(c: &mut Criterion) {
    bench_extract_with_keys(c, "sparse_project_420files_5langs", LANGS_5, &[], |dir| {
        setup_sparse_project_fixtures(dir, 20, 400, 20, LANGS_5)
    });
}

/// `project_100files_5langs` with the cache on, after a run that found nothing to do: the Python
/// files and every locale are skipped.
fn bench_project_100files_5langs_cached(c: &mut Criterion) {
    bench_extract_cached(c, "project_100files_5langs_cached", false);
}

/// As above, but the code asks for one key the locales do not have yet, so every locale is
/// read and processed again (the Python files stay cached).
fn bench_project_100files_5langs_cached_new_key(c: &mut Criterion) {
    bench_extract_cached(c, "project_100files_5langs_cached_new_key", true);
}

fn bench_extract_cached(c: &mut Criterion, name: &str, new_key: bool) {
    let tmp = TempDir::new().unwrap();
    setup_project_fixtures(tmp.path(), 100, 20, LANGS_5);
    let mut config = make_config(
        tmp.path().join("code"),
        tmp.path().join("locales"),
        LANGS_5,
        &["self", "cls"],
    );
    config.cache = true;
    config.cache_path = Some(tmp.path().join("cache"));
    // The first run writes the fixtures in canonical form, the second records the locales.
    extract(ExtractConfig {
        dry_run: false,
        diff: false,
        ..config.clone()
    })
    .unwrap();
    let stats = extract(config.clone()).unwrap();
    assert!(
        stats.ftl_keys_added.values().all(|&n| n == 0) && stats.ftl_files_changed.is_empty(),
        "{name}: fixtures out of sync with code: {stats:?}"
    );
    if new_key {
        std::fs::write(
            tmp.path().join("code").join("zz_new.py"),
            "i18n.get(\"brand-new-key\")\n",
        )
        .unwrap();
        let stats = extract(config.clone()).unwrap();
        assert!(
            stats.ftl_keys_added.values().all(|&n| n == 1),
            "{name}: {stats:?}"
        );
    }

    c.bench_function(name, |b| b.iter(|| extract(config.clone()).unwrap()));
}

criterion_group!(
    benches,
    bench_500keys_1lang,
    bench_500keys_5langs,
    bench_500keys_10langs,
    bench_2000keys_10langs,
    bench_project_100files_5langs,
    bench_sparse_project_420files_5langs,
    bench_project_100files_5langs_cached,
    bench_project_100files_5langs_cached_new_key,
);
criterion_main!(benches);
