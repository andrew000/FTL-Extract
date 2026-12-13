use crate::ftl::cache::{
    CacheFile, CachedFtlFile, CachedLocale, file_cache_key, ftl_file_states, locale_inputs,
    save_cache,
};
use crate::ftl::code_extractor::{
    CodeExtraction, apply_cache_updates, extract_fluent_keys_with_cache, open_extraction_cache,
    sort_fluent_keys_by_path,
};
use crate::ftl::consts::{CommentsKeyModes, LineEndings};
use crate::ftl::diagnostics::{CodeLocation, ExtractionDiagnostic, KeyPattern};
use crate::ftl::ftl_importer::{
    DuplicateKey, ImportResult, Originals, import_ftl_paths, locale_ftl_files,
};
use crate::ftl::ftl_path;
use crate::ftl::matcher::{FluentEntry, FluentKey};
use crate::ftl::process::commentator::comment_ftl_key;
use crate::ftl::process::kwargs_extractor::{
    ReferenceGraph, extract_kwargs_without, simple_message_variables,
};
use crate::ftl::process::serializer::generate_ftl;
use crate::ftl::utils::{ExtractionStatistics, FastHashMap, FastHashSet, FtlFileDiff};
use anyhow::{Result, bail};
use common::write_atomically;
use log::{debug, error, info, warn};
use rayon::prelude::{
    IntoParallelIterator, IntoParallelRefIterator, IntoParallelRefMutIterator, ParallelIterator,
};
use smallvec::SmallVec;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone)]
pub struct ExtractConfig {
    pub code_path: PathBuf,
    pub locales_path: PathBuf,
    pub languages: Vec<String>,
    pub i18n_keys: FastHashSet<String>,
    pub i18n_keys_prefix: FastHashSet<String>,
    pub exclude_dirs: FastHashSet<String>,
    pub ignore_attributes: FastHashSet<String>,
    pub ignore_kwargs: FastHashSet<String>,
    pub default_ftl_file: PathBuf,
    pub comment_keys_mode: CommentsKeyModes,
    pub line_endings: LineEndings,
    pub dry_run: bool,
    /// Keep the old and new content of every `.ftl` file that changes, or with `dry_run`
    /// would change, in [`ExtractionStatistics::ftl_diffs`].
    pub diff: bool,
    pub cache: bool,
    pub cache_path: Option<PathBuf>,
    pub clear_cache: bool,
    pub allow_parse_errors: bool,
    /// Do not free the parsed entries once they are written. Freeing millions of small AST
    /// nodes takes about a sixth of the CPU time on large projects, and a process that exits
    /// right after `extract` gets that memory back from the OS for free. Leave this off when
    /// `extract` runs more than once in the same process: every run then leaks its entries.
    pub leak_memory: bool,
}

pub fn extract(mut config: ExtractConfig) -> Result<ExtractionStatistics> {
    let mut statistics = ExtractionStatistics::new();

    // A language named twice, `-l en -l en`, is one language: processed twice it would be
    // counted twice and its files written by two threads at once.
    let mut seen = FastHashSet::default();
    config.languages.retain(|lang| seen.insert(lang.clone()));

    // Statistics for each language
    for lang in &config.languages {
        statistics.init_lang(lang);
    }

    // The cache is loaded once and only read while the code and the locales are scanned; the
    // updates of both are applied afterwards and the file is written at most once. It loads
    // while both directory trees are listed, which needs no cache: each scan waits for it only
    // once its files are listed.
    let cache_slot: OnceLock<Option<(PathBuf, CacheFile)>> = OnceLock::new();
    let cache_file = || cache_slot.wait().as_ref().map(|(_, cache)| cache);

    // The Python sources and the `.ftl` files are independent and both only read, so they are
    // scanned at the same time. Errors keep their order: a problem in the Python sources is
    // reported before one in the `.ftl` files, as if the import had not run.
    let start = std::time::Instant::now();
    let ((), (extraction, imports)) = rayon::join(
        // Runs on this thread first, so the slot is filled even if no other thread is free.
        || {
            let _ = cache_slot.set(load_extraction_cache(&config));
        },
        || {
            rayon::join(
                || {
                    let extraction = extract_fluent_keys_with_cache(
                        &config.code_path,
                        &config.i18n_keys,
                        &config.i18n_keys_prefix,
                        &config.exclude_dirs,
                        &config.ignore_attributes,
                        &config.ignore_kwargs,
                        &config.default_ftl_file,
                        &cache_file,
                    );
                    info!(target: "extractor::ftl", "FTL Extraction completed in {:.3?}s.", start.elapsed().as_secs_f64());
                    extraction
                },
                || import_languages(&config, &cache_file),
            )
        },
    );
    let mut cache = cache_slot.into_inner().flatten();
    let (extraction, code_cache_updates) = extraction?;

    // The Python files are cached even when the run stops below, so the next run does not
    // parse them again.
    let mut cache_changed = cache
        .as_mut()
        .is_some_and(|(_, cache)| apply_cache_updates(cache, code_cache_updates));

    let processed = process_languages(
        &config,
        extraction,
        imports,
        cache.as_ref(),
        &mut statistics,
    );

    if let Some((cache_file_path, cache)) = &mut cache {
        if let Ok(records) = &processed {
            cache_changed |= apply_locale_records(cache, records);
        }
        if cache_changed {
            save_cache(cache_file_path, cache);
        }
    }
    processed?;

    info!(target: "extractor::ftl", "FTL Processing completed in {:.3?}s.", start.elapsed().as_secs_f64());
    Ok(statistics)
}

/// Checks the scanned code, finishes the imports and processes every language; returns what
/// the cache should now hold for each locale.
fn process_languages(
    config: &ExtractConfig,
    extraction: CodeExtraction,
    imports: Result<Vec<LanguageImport>>,
    cache: Option<&(PathBuf, CacheFile)>,
    statistics: &mut ExtractionStatistics,
) -> Result<Vec<(String, LocaleRecord)>> {
    statistics.py_files_count += extraction.py_files_with_keys;

    // Abort before touching any .ftl file: keys from an unparseable file would otherwise look
    // unused and get commented out of every locale.
    check_extraction_diagnostics(&extraction.diagnostics, config.allow_parse_errors)?;

    let in_code_fluent_keys = extraction.keys;
    statistics.ftl_in_code_keys_count = in_code_fluent_keys.len();
    log_kwargs_unknown(&in_code_fluent_keys);

    let mut imports = imports?;

    // A locale whose files are as recorded is skipped when the code asks for the same thing as
    // then; otherwise it is imported now, before any locale is processed.
    let inputs = cache.map(|_| {
        locale_inputs(
            &in_code_fluent_keys,
            &extraction.patterns,
            &config.comment_keys_mode,
            &config.line_endings,
        )
    });
    imports
        .par_iter_mut()
        .filter(|imported| {
            imported.stored.is_none()
                && imported
                    .recorded
                    .as_ref()
                    .is_none_or(|recorded| Some(recorded.inputs) != inputs)
        })
        .try_for_each(|imported| -> Result<()> {
            imported.stored = Some(import_ftl_paths(
                &imported.locale_dir,
                &imported.lang,
                &imported.paths,
                &mut imported.statistics,
            )?);
            Ok(())
        })?;
    check_duplicates(&imports)?;

    let results: Result<Vec<(ExtractionStatistics, String, LocaleRecord)>> = imports
        .into_par_iter()
        .map(|imported| {
            let LanguageImport {
                lang,
                locale_dir,
                paths,
                file_states,
                recorded,
                stored,
                mut statistics,
            } = imported;
            let locale_key = file_cache_key(&locale_dir);

            let Some((stored, originals, _)) = stored else {
                let recorded = recorded.expect("a locale is only left unread when recorded");
                debug!(target: "extractor::ftl", "Unchanged {}: skipped.", locale_dir.display());
                *statistics.ftl_files_count.get_mut(&lang).unwrap() += paths.len();
                *statistics.ftl_stored_keys_count.get_mut(&lang).unwrap() +=
                    recorded.stored_keys_count;
                return Ok((statistics, locale_key, LocaleRecord::Keep));
            };

            process_language(
                &lang,
                stored,
                &originals,
                &in_code_fluent_keys,
                &extraction.patterns,
                config,
                &mut statistics,
            )?;

            // Only a run that changed nothing is recorded: then the next run with the same
            // inputs and files would change nothing either.
            let record = match (inputs, file_states) {
                (Some(inputs), Some(files)) if changed_nothing(&statistics, &lang) => {
                    LocaleRecord::Record(CachedLocale {
                        inputs,
                        files,
                        stored_keys_count: statistics.ftl_stored_keys_count[&lang],
                    })
                }
                _ => LocaleRecord::Remove,
            };
            Ok((statistics, locale_key, record))
        })
        .collect();
    let results = results?;

    if config.leak_memory {
        std::mem::forget(in_code_fluent_keys);
    }

    let mut records = Vec::with_capacity(results.len());
    for (stat, locale_key, record) in results {
        statistics.merge(stat);
        records.push((locale_key, record));
    }
    Ok(records)
}

/// Whether processing `lang` added, updated or commented out nothing and left every file as
/// it was (or, with `dry_run`, would have).
fn changed_nothing(statistics: &ExtractionStatistics, lang: &str) -> bool {
    statistics.ftl_keys_added[lang] == 0
        && statistics.ftl_keys_updated[lang] == 0
        && statistics.ftl_keys_commented[lang] == 0
        && statistics.ftl_files_changed.is_empty()
}

/// What the cache should hold for a locale after a run.
enum LocaleRecord {
    /// The locale was skipped; its record stays.
    Keep,
    /// The run changed nothing in the locale.
    Record(CachedLocale),
    /// The run changed the locale, or the cache is off.
    Remove,
}

/// Applies the locale records of a run; returns whether the cache changed.
///
/// In the order of the locale keys, as [`apply_cache_updates`] applies the file updates in path
/// order: the saved cache then does not depend on the order the locales were given in.
fn apply_locale_records(cache: &mut CacheFile, records: &[(String, LocaleRecord)]) -> bool {
    let mut changed = false;
    let mut records = records.iter().collect::<Vec<_>>();
    // One record per locale, so the keys are distinct.
    records.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (locale_key, record) in records {
        match record {
            LocaleRecord::Keep => {}
            LocaleRecord::Record(locale) => {
                if cache.locales.get(locale_key) != Some(locale) {
                    cache.locales.insert(locale_key.clone(), locale.clone());
                    changed = true;
                }
            }
            LocaleRecord::Remove => changed |= cache.locales.remove(locale_key).is_some(),
        }
    }
    changed
}

/// One verbose line per key whose variables cannot be verified because some call passes
/// `**kwargs`. Sorted by key so the output is stable.
fn log_kwargs_unknown(in_code_fluent_keys: &FastHashMap<String, FluentKey>) {
    let mut unknown: Vec<(&String, &CodeLocation)> = in_code_fluent_keys
        .iter()
        .filter_map(|(key, fluent_key)| Some((key, fluent_key.kwargs_unknown.as_ref()?)))
        .collect();
    unknown.sort_by(|a, b| a.0.cmp(b.0));

    for (key, location) in unknown {
        debug!(
            target: "extractor::ftl",
            "key \"{key}\" is called with **kwargs at {location}; its variables cannot be verified"
        );
    }
}

/// The variables of a key found in code, each name once; `None` when a call passes `**kwargs`
/// and the variables cannot be checked.
///
/// A key found in code is a message of `{ $kwarg }` placeables and nothing that references
/// another entry, so this is a walk over its few elements, cheaper than looking it up.
fn code_args(fluent_key: &FluentKey) -> Option<SmallVec<[&str; 8]>> {
    if fluent_key.kwargs_unknown.is_some() {
        return None;
    }
    Some(
        simple_message_variables(fluent_key)
            .expect("a key found in code is a message of text and variables only"),
    )
}

/// Whether a stored message needs exactly the variables `code_args` (each name once in both);
/// `code_args` is `None` for a key called with `**kwargs`, which is never a mismatch.
fn same_variables(stored_args: &[&str], code_args: Option<&SmallVec<[&str; 8]>>) -> bool {
    code_args.is_none_or(|code_args| {
        stored_args.len() == code_args.len()
            && if stored_args.len() <= 16 {
                code_args.iter().all(|name| stored_args.contains(name))
            } else {
                let stored_args: FastHashSet<&str> = stored_args.iter().copied().collect();
                code_args.iter().all(|name| stored_args.contains(name))
            }
    })
}

/// A stored message used by the code that is compared with its call through the
/// [`ReferenceGraph`]: anything but text and `{ $name }` placeables.
struct WalkedMessage<'c> {
    /// Its place in `same_path`.
    position: usize,
    /// The index of its value in the graph.
    index: usize,
    /// The variables the call passes; `None` for a call with `**kwargs`.
    call: Option<SmallVec<[&'c str; 8]>>,
}

/// What [`compare_simple_messages`] leaves to do. For a locale of text and `{ $name }`
/// placeables without attributes, called with the variables its messages need, all of it is
/// empty and no graph is built.
struct GraphWork<'c, 's> {
    /// Built for the first message that needs it.
    graph: Option<ReferenceGraph<'s>>,
    /// The messages compared through the graph, in the order of `same_path`.
    walked: Vec<WalkedMessage<'c>>,
    /// The values in the graph of the messages walked for their variables.
    formatted: Vec<usize>,
    /// The places in `same_path` of the messages compared directly whose variables are not
    /// those of the call.
    differing: Vec<usize>,
    /// The keys in use whose message can reference another one: the walked ones and those
    /// with attributes, in the order of `same_path`.
    referencing: Vec<&'s str>,
}

/// Compares every stored message of text and `{ $name }` placeables with its call, as its
/// variables are read and without keeping them, and reads the other messages into the graph.
fn compare_simple_messages<'c, 's>(
    same_path: &[(&'c String, &'c FluentKey, &'s FluentKey)],
    stored_fluent_keys: &'s FastHashMap<String, FluentKey>,
    stored_terms: &'s FastHashMap<String, FluentKey>,
) -> GraphWork<'c, 's> {
    let mut work = GraphWork {
        graph: None,
        walked: Vec::new(),
        formatted: Vec::new(),
        differing: Vec::new(),
        referencing: Vec::new(),
    };
    for (position, &(_, fluent_key, stored_key)) in same_path.iter().enumerate() {
        if let Some(stored_args) = simple_message_variables(stored_key) {
            if !same_variables(&stored_args, code_args(fluent_key).as_ref()) {
                work.differing.push(position);
            }
            // Its value references nothing, but its attributes may.
            if has_attributes(stored_key) {
                work.referencing.push(stored_key.key.as_str());
            }
            continue;
        }
        let graph = work
            .graph
            .get_or_insert_with(|| ReferenceGraph::new(stored_fluent_keys, stored_terms));
        match graph.message_value(&stored_key.key) {
            Some(index) => {
                work.formatted.push(index);
                work.walked.push(WalkedMessage {
                    position,
                    index,
                    call: code_args(fluent_key),
                });
                work.referencing.push(stored_key.key.as_str());
            }
            // Not a message, which has no variables; the stored keys are all messages.
            None => {
                if !same_variables(&[], code_args(fluent_key).as_ref()) {
                    work.differing.push(position);
                }
            }
        }
    }
    work
}

/// What the stored messages of a locale need and reference.
struct StoredReferences<'c> {
    /// The keys found in code, where they are stored, whose stored message needs other
    /// variables than the code passes, in the order of `same_path`.
    kwargs_mismatches: Vec<(&'c String, &'c FluentKey)>,
    /// The messages in use through references: kept although the code never names them.
    depend_keys: FastHashSet<String>,
}

/// Compares the variables of the keys found in code where they are stored (`same_path`: key,
/// key found in code, stored message) and finds the messages that the keys in use reference,
/// adding the keys whose variables changed to `replaced`. `kept_unnamed` are the stored keys
/// the code does not name but which are kept anyway, sorted by name.
///
/// A reference to a message in `replaced` is an unknown reference: at first only to a key whose
/// `_path` changed, and once every key found in code has been compared, also to a key whose
/// variables changed. An unknown reference reached from a key in use is an error, the one
/// [`extract_kwargs_without`] gives for the first such key in `same_path`, then in
/// `kept_unnamed`.
///
/// Every pattern this needs is read once, into one [`ReferenceGraph`] for all the keys. A
/// message of text and variables only is not read into it at all: it is compared with its call
/// on the spot, and when no message needs the graph, none is built.
fn resolve_stored_references<'c, 's>(
    same_path: &[(&'c String, &'c FluentKey, &'s FluentKey)],
    kept_unnamed: &[(&'s String, Option<&KeyPattern>)],
    stored_fluent_keys: &'s FastHashMap<String, FluentKey>,
    stored_terms: &'s FastHashMap<String, FluentKey>,
    replaced: &mut FastHashSet<&'c str>,
) -> Result<StoredReferences<'c>> {
    let new_graph = || ReferenceGraph::new(stored_fluent_keys, stored_terms);
    let unknown_reference = |stored_key: &FluentKey, removed: &FastHashSet<&str>| {
        let walked = extract_kwargs_without(
            stored_key,
            stored_terms,
            stored_fluent_keys,
            removed,
            &mut FastHashSet::default(),
        );
        debug_assert!(
            walked.is_err(),
            "`{}` reaches no unknown reference",
            stored_key.key
        );
        walked.err().unwrap_or_else(|| {
            anyhow::anyhow!(
                "Message `{}` in {} references an unknown entry",
                stored_key.key,
                stored_key.path.display()
            )
        })
    };

    let GraphWork {
        mut graph,
        walked,
        mut formatted,
        differing,
        referencing,
    } = compare_simple_messages(same_path, stored_fluent_keys, stored_terms);

    // A key whose stored message needs other variables than its call passes, unless the
    // message opted out of the comparison with `# ftl-extract: ignore kwargs`.
    let mut kwargs_mismatches = Vec::new();
    let mut differs = |position: usize| {
        let (key, fluent_key, stored_key) = same_path[position];
        if marker_ignores(stored_key, "kwargs") {
            debug!(target: "extractor::ftl", "key \"{key}\" is kept: marker ignores kwargs");
        } else {
            kwargs_mismatches.push((key, fluent_key));
        }
    };
    match &graph {
        Some(graph) if !walked.is_empty() => {
            // A call with `**kwargs` can pass any variable, so such a key is never a mismatch,
            // but what its message references is kept all the same. For the others, the
            // variables of a walked message are wanted only up to one more than the call
            // passes: past that, it differs.
            let wanted: Vec<(usize, usize)> = walked
                .iter()
                .filter_map(|message| Some((message.index, message.call.as_ref()?.len())))
                .collect();
            let reaches_unknown = graph.reaches_unknown(replaced);
            let mut variables = graph.variables_within(&wanted).into_iter();

            // The keys are taken in the order of `same_path`, whichever way they were compared.
            let mut differing = differing.into_iter().peekable();
            for message in &walked {
                while let Some(position) =
                    differing.next_if(|&position| position < message.position)
                {
                    differs(position);
                }
                if reaches_unknown[message.index] {
                    return Err(unknown_reference(same_path[message.position].2, replaced));
                }
                let matches = match &message.call {
                    None => true,
                    Some(call) => match variables.next().flatten() {
                        Some(stored_args) => same_variables(&stored_args, Some(call)),
                        // More variables than the call passes.
                        None => false,
                    },
                };
                if !matches {
                    differs(message.position);
                }
            }
            differing.for_each(&mut differs);
        }
        _ => differing.into_iter().for_each(&mut differs),
    }
    replaced.extend(kwargs_mismatches.iter().map(|(key, _)| key.as_str()));

    // The keys kept without being named are walked like the keys in use.
    if !kept_unnamed.is_empty() {
        let kept_values: Vec<Option<usize>> = kept_unnamed
            .iter()
            .map(|(key, _)| {
                let stored_key = &stored_fluent_keys[key.as_str()];
                if simple_message_variables(stored_key).is_some() {
                    return None;
                }
                let index = graph.get_or_insert_with(new_graph).message_value(key)?;
                formatted.push(index);
                Some(index)
            })
            .collect();
        let reaches_unknown = match &graph {
            Some(graph) if kept_values.iter().any(Option::is_some) => {
                graph.reaches_unknown(replaced)
            }
            _ => Vec::new(),
        };
        for ((key, pattern), value) in kept_unnamed.iter().zip(kept_values) {
            match pattern {
                Some(pattern) => debug!(
                    target: "extractor::ftl",
                    "key \"{key}\" is kept: matches f-string key `{}` at {}",
                    pattern.pattern,
                    pattern.code_location
                ),
                None => {
                    debug!(target: "extractor::ftl", "key \"{key}\" is kept: marker ignores stale");
                }
            }
            if value.is_some_and(|index| reaches_unknown[index]) {
                return Err(unknown_reference(
                    &stored_fluent_keys[key.as_str()],
                    replaced,
                ));
            }
        }
    }

    // What the keys in use reference from their attributes is in use too, as `ftl check` sees
    // it. A message of text and variables without attributes references nothing, so a locale
    // of such messages has nothing to look for.
    let depend_keys = if referencing.is_empty() && kept_unnamed.is_empty() {
        FastHashSet::default()
    } else {
        let in_use = referencing
            .into_iter()
            .chain(kept_unnamed.iter().map(|(key, _)| key.as_str()));
        graph
            .get_or_insert_with(new_graph)
            .messages_in_use(&formatted, in_use, replaced)
            .into_iter()
            .map(str::to_string)
            .collect()
    };

    Ok(StoredReferences {
        kwargs_mismatches,
        depend_keys,
    })
}

/// Whether the stored entry is a message with attributes.
fn has_attributes(stored_key: &FluentKey) -> bool {
    matches!(stored_key.entry.as_ref(), FluentEntry::Message(message) if !message.attributes.is_empty())
}

/// Whether the stored entry carries a `# ftl-extract: ignore ...` marker covering `check`.
fn marker_ignores(stored_key: &FluentKey, check: &str) -> bool {
    stored_key
        .ignore_marker()
        .is_some_and(|marker| marker.ignores(check))
}

/// Fails when extraction reported problems that make the key set untrustworthy
fn check_extraction_diagnostics(
    diagnostics: &[ExtractionDiagnostic],
    allow_parse_errors: bool,
) -> Result<()> {
    if diagnostics.is_empty() {
        return Ok(());
    }

    let (file_errors, conflicts): (Vec<_>, Vec<_>) = diagnostics
        .iter()
        .partition(|diagnostic| diagnostic.is_file_error());

    let failing = if allow_parse_errors {
        for diagnostic in &file_errors {
            warn!(target: "extractor::ftl", "Skipping Python file: {diagnostic}");
        }
        conflicts
    } else {
        diagnostics.iter().collect()
    };

    if failing.is_empty() {
        return Ok(());
    }

    let noun = if failing.len() == 1 {
        "problem"
    } else {
        "problems"
    };
    let mut message = format!(
        "Extraction aborted: {} {noun} found in Python sources, no .ftl files were written.",
        failing.len()
    );
    for diagnostic in &failing {
        let _ = write!(message, "\n  - {diagnostic}");
    }
    if !allow_parse_errors && !file_errors.is_empty() {
        message.push_str(
            "\nPass --allow-parse-errors to skip unreadable or unparseable files and continue.",
        );
    }

    bail!(message)
}

/// The `.ftl` files of one language, listed and usually imported, not yet processed.
struct LanguageImport {
    lang: String,
    locale_dir: PathBuf,
    paths: Vec<PathBuf>,
    /// With the cache on, the files as stat-ed before they were read.
    file_states: Option<Vec<CachedFtlFile>>,
    /// The cached record of the locale, when its files are the ones it describes.
    recorded: Option<CachedLocale>,
    /// `None` while the locale is left unread because it is recorded.
    stored: Option<(ImportResult, Originals, Vec<DuplicateKey>)>,
    statistics: ExtractionStatistics,
}

/// Lists the `.ftl` files of every language and imports them, except for a locale whose files
/// are exactly those of its cache record: whether it can be skipped depends on the code, which
/// is scanned meanwhile, so it is imported later if it cannot.
fn import_languages<'c>(
    config: &ExtractConfig,
    cache: &(dyn Fn() -> Option<&'c CacheFile> + Sync),
) -> Result<Vec<LanguageImport>> {
    config
        .languages
        .par_iter()
        .map(|lang| {
            let mut statistics = ExtractionStatistics::new();
            statistics.init_lang(lang);
            let (locale_dir, entries) = locale_ftl_files(&config.locales_path, lang)?;
            let cache = cache();
            let file_states = cache.map(|_| ftl_file_states(&locale_dir, &entries));
            let paths: Vec<PathBuf> = entries.into_iter().map(|(path, _)| path).collect();
            let recorded = cache.zip(file_states.as_ref()).and_then(|(cache, files)| {
                cache
                    .locales
                    .get(&file_cache_key(&locale_dir))
                    .filter(|recorded| recorded.files == *files)
                    .cloned()
            });
            let stored = if recorded.is_some() {
                None
            } else {
                Some(import_ftl_paths(
                    &locale_dir,
                    lang,
                    &paths,
                    &mut statistics,
                )?)
            };
            Ok(LanguageImport {
                lang: lang.clone(),
                locale_dir,
                paths,
                file_states,
                recorded,
                stored,
                statistics,
            })
        })
        .collect()
}

/// The cache of `config`, when it is on. A panic while loading it, which would leave both
/// scans waiting for it forever, runs without the cache instead.
fn load_extraction_cache(config: &ExtractConfig) -> Option<(PathBuf, CacheFile)> {
    if !config.cache {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open_extraction_cache(
            &config.i18n_keys,
            &config.i18n_keys_prefix,
            &config.exclude_dirs,
            &config.ignore_attributes,
            &config.ignore_kwargs,
            &config.default_ftl_file,
            config.cache_path.as_deref(),
            config.clear_cache,
        )
    }))
    .inspect_err(
        |_| error!(target: "extractor::ftl", "Loading the cache failed; running without it."),
    )
    .ok()
    .flatten()
}

/// Stops the run when a locale defines a name more than once, so that no locale is written
/// while one of them must not be.
fn check_duplicates(imports: &[LanguageImport]) -> Result<()> {
    // Languages in the configured order, keys sorted by name within each language.
    let duplicates: Vec<&DuplicateKey> = imports
        .iter()
        .filter_map(|imported| imported.stored.as_ref())
        .flat_map(|(_, _, duplicates)| duplicates.iter())
        .collect();
    if duplicates.is_empty() {
        return Ok(());
    }

    let noun = if duplicates.len() == 1 {
        "problem"
    } else {
        "problems"
    };
    let mut message = format!(
        "Extraction aborted: {} {noun} found in .ftl files, no .ftl files were written.",
        duplicates.len()
    );
    for duplicate in duplicates {
        let _ = write!(message, "\n  - {duplicate}");
    }
    bail!(message)
}

fn process_language(
    lang: &String,
    stored: ImportResult,
    originals: &Originals,
    in_code_fluent_keys: &FastHashMap<String, FluentKey>,
    patterns: &[KeyPattern],
    config: &ExtractConfig,
    statistics: &mut ExtractionStatistics,
) -> Result<()> {
    let (mut stored_fluent_keys, stored_terms, leave_as_is) = stored;
    let lang_dir = config.locales_path.join(lang);

    let mut keys_to_comment: FastHashMap<String, FluentKey> = FastHashMap::default();
    let mut keys_to_add: FastHashMap<String, FluentKey> = FastHashMap::default();

    // The stored map is only read until the end, where the keys to comment are moved out of it
    // in one pass. Until then a stored key that is replaced is listed in `replaced`, and
    // reference resolution treats it as already gone, exactly as when it used to be removed
    // from the map on the spot. Each key found in code is looked up once.
    //
    // Keys whose `_path` changed are replaced before any message is walked, so a reference to
    // one of them is unknown; keys whose variables changed are replaced only after every key
    // found in code has been walked.
    let mut replaced: FastHashSet<&str> = FastHashSet::default();
    let mut same_path: Vec<(&String, &FluentKey, &FluentKey)> = Vec::new();

    for (key, fluent_key) in in_code_fluent_keys.iter() {
        // A stored key's `code_path` is never read, so a key found where it is stored needs
        // nothing here.
        match stored_fluent_keys.get(key) {
            Some(stored_key) if fluent_key.path == stored_key.path => {
                same_path.push((key, fluent_key, stored_key));
            }
            Some(_) => {
                // Path changed: comment old, add new
                replaced.insert(key);
                keys_to_add.insert(key.clone(), fluent_key.clone());
                *statistics.ftl_keys_commented.get_mut(lang).unwrap() += 1;
                *statistics.ftl_keys_updated.get_mut(lang).unwrap() += 1;
            }
            None => {
                keys_to_add.insert(key.clone(), fluent_key.clone());
                *statistics.ftl_keys_added.get_mut(lang).unwrap() += 1;
            }
        }
    }

    // Stored keys the code never names but which opted out of the stale check with
    // `# ftl-extract: ignore stale`, or which an f-string key in the code may build, are treated
    // as if the code used them: kept, and walked so that the messages they reference are kept
    // too (the same roots `ftl check` uses). The marker and the patterns are checked first: most
    // messages have no comment and most projects no f-string key, so most keys need no lookup.
    let mut kept_unnamed: Vec<(&String, Option<&KeyPattern>)> = stored_fluent_keys
        .iter()
        .filter_map(|(key, stored_key)| {
            let by_marker = marker_ignores(stored_key, "stale");
            let by_pattern = if by_marker {
                None
            } else {
                patterns
                    .iter()
                    .find(|pattern| pattern.matches(key, &stored_key.path))
            };
            ((by_marker || by_pattern.is_some()) && !in_code_fluent_keys.contains_key(key))
                .then_some((key, by_pattern))
        })
        .collect();
    kept_unnamed.sort_by_key(|(key, _)| *key);

    // Compare Key Kwargs, and find what the keys in use reference.
    let StoredReferences {
        kwargs_mismatches,
        depend_keys,
    } = resolve_stored_references(
        &same_path,
        &kept_unnamed,
        &stored_fluent_keys,
        &stored_terms,
        &mut replaced,
    )?;
    for (key, fluent_key) in kwargs_mismatches {
        keys_to_add.insert(key.clone(), fluent_key.clone());
        *statistics.ftl_keys_commented.get_mut(lang).unwrap() += 1;
        *statistics.ftl_keys_updated.get_mut(lang).unwrap() += 1;
    }
    let kept_unnamed: FastHashSet<String> = kept_unnamed
        .into_iter()
        .map(|(key, _)| key.clone())
        .collect();

    // Replaced keys and obsolete keys (stored but neither in code nor needed) are moved out to
    // be commented.
    for (key, stored_key) in stored_fluent_keys.extract_if(|key, _| {
        if in_code_fluent_keys.contains_key(key) {
            !replaced.is_empty() && replaced.contains(key.as_str())
        } else {
            !depend_keys.contains(key) && !kept_unnamed.contains(key)
        }
    }) {
        if !replaced.contains(key.as_str()) {
            *statistics.ftl_keys_commented.get_mut(lang).unwrap() += 1;
        }
        keys_to_comment.insert(key, stored_key);
    }

    handle_comment_keys(&mut keys_to_comment, &mut keys_to_add, &lang_dir, config);

    // Merge and Write
    write_results(
        stored_fluent_keys,
        keys_to_add,
        keys_to_comment,
        stored_terms,
        leave_as_is,
        originals,
        &lang_dir,
        config,
        statistics,
        lang,
    )?;

    Ok(())
}
fn handle_comment_keys(
    keys_to_comment: &mut FastHashMap<String, FluentKey>,
    keys_to_add: &mut FastHashMap<String, FluentKey>,
    lang_dir: &Path,
    config: &ExtractConfig,
) {
    match config.comment_keys_mode {
        CommentsKeyModes::Comment => {
            for fluent_key in keys_to_comment.values_mut() {
                comment_ftl_key(fluent_key);
            }
        }
        CommentsKeyModes::Warn => {
            for fluent_key in keys_to_comment.values_mut() {
                keys_to_add.remove(&fluent_key.key);
                warn!(
                    target: "extractor::ftl",
                    "Key `{}` in `{}` is not in code (kwargs mismatch or missing).",
                    fluent_key.key,
                    lang_dir.join(fluent_key.path.as_ref()).display()
                );
            }
        }
    }
}
fn write_results(
    stored_keys: FastHashMap<String, FluentKey>,
    added_keys: FastHashMap<String, FluentKey>,
    commented_keys: FastHashMap<String, FluentKey>,
    terms: FastHashMap<String, FluentKey>,
    leave_as_is: Vec<FluentKey>,
    originals: &Originals,
    lang_dir: &Path,
    config: &ExtractConfig,
    statistics: &mut ExtractionStatistics,
    lang: &str,
) -> Result<()> {
    let mut sorted_fluent_keys = sort_fluent_keys_by_path(stored_keys);

    // Merge all buckets into the sorted structure
    for (path, keys) in sort_fluent_keys_by_path(added_keys) {
        sorted_fluent_keys.entry(path).or_default().extend(keys);
    }
    for (path, keys) in sort_fluent_keys_by_path(commented_keys) {
        sorted_fluent_keys.entry(path).or_default().extend(keys);
    }
    for (path, keys) in sort_fluent_keys_by_path(terms) {
        sorted_fluent_keys.entry(path).or_default().extend(keys);
    }

    // Standalone comments keep their place in the files that get rewritten. A file holding
    // nothing but comments has no bucket here and is left untouched on disk.
    let mut leave_as_is_map: FastHashMap<Arc<PathBuf>, Vec<FluentKey>> = FastHashMap::default();
    for item in leave_as_is {
        leave_as_is_map
            .entry(item.path.clone())
            .or_default()
            .push(item);
    }
    for (path, keys) in sorted_fluent_keys.iter_mut() {
        if let Some(misc_entries) = leave_as_is_map.remove(path) {
            keys.extend(misc_entries);
        }
    }

    // Every target is checked before any file is written, `--dry-run` included, so a bad one
    // leaves the locale as it was.
    // The matcher checks the keys it finds in code, the parser the ones read from `.ftl` files,
    // and the extraction cache its entries as it loads them, variable names included. The key
    // names and the paths are checked here once more, as the last line before the disk.
    let case_collisions = ftl_path::locale_case_collisions(
        lang_dir,
        sorted_fluent_keys
            .keys()
            .map(|path| (path.as_path(), originals.contains_key(path.as_ref()))),
    )?;
    let mut unsafe_paths = sorted_fluent_keys
        .iter()
        .flat_map(|(path, keys)| {
            let was_read = originals.contains_key(path.as_ref());
            let path_error = ftl_path::check_write_path(lang_dir, path, was_read)
                .and_then(|()| ftl_path::check_unread_target(lang_dir, path, was_read))
                .err();
            let key_errors = keys
                .iter()
                .filter(|key| matches!(key.entry.as_ref(), FluentEntry::Message(_)))
                .filter(|key| !ftl_path::is_fluent_identifier(&key.key))
                .map(move |key| {
                    format!(
                        "{}: refusing to write the key {:?}",
                        path.display(),
                        key.key
                    )
                });
            path_error.into_iter().chain(key_errors)
        })
        .chain(case_collisions)
        .collect::<Vec<_>>();
    if !unsafe_paths.is_empty() {
        unsafe_paths.sort_unstable();
        bail!(
            "Refusing to write .ftl files for locale `{lang}`, none of its files were written:\n  - {}",
            unsafe_paths.join("\n  - ")
        );
    }

    let stored_keys_count = std::sync::atomic::AtomicUsize::new(0);

    // Every file is attempted even if one fails, so the error lists all of them at once.
    // Each file yields its path when its content changed, or with `dry_run` would change.
    let outcomes = sorted_fluent_keys
        .into_par_iter()
        .map(|(path, keys)| {
            let full_path = lang_dir.join(path.as_ref());
            let entries = keys.len();
            let messages = keys
                .iter()
                .filter(|k| matches!(k.entry.as_ref(), FluentEntry::Message(_)))
                .count();

            let ftl_content = generate_ftl(&keys);
            if config.leak_memory {
                std::mem::forget(keys);
            }

            let ftl_content = normalize_line_endings(ftl_content, &config.line_endings);
            let original = originals.get(path.as_ref());
            let changed = match write(&full_path, &ftl_content, original, config.dry_run) {
                Ok(changed) => changed,
                Err(err) => return Err(format!("{}: {err}", full_path.display())),
            };
            if !changed {
                debug!("Unchanged {}. {entries} entries.", full_path.display());
            } else if config.dry_run {
                info!(
                    target: "extractor::ftl",
                    "[DRY-RUN] Would write {}. {entries} entries.",
                    full_path.display()
                );
            } else {
                debug!("Saved {}. {entries} entries.", full_path.display());
            }

            stored_keys_count.fetch_add(messages, std::sync::atomic::Ordering::Relaxed);
            let diff = (changed && config.diff).then(|| FtlFileDiff {
                path: full_path.clone(),
                old: original.cloned(),
                new: Some(ftl_content),
            });
            Ok(changed.then_some((full_path, diff)))
        })
        .collect::<Vec<_>>();

    let mut write_errors = Vec::new();
    for outcome in outcomes {
        match outcome {
            Ok(Some((changed, diff))) => {
                statistics.ftl_files_changed.push(changed);
                statistics.ftl_diffs.extend(diff);
            }
            Ok(None) => {}
            Err(err) => write_errors.push(err),
        }
    }

    if !write_errors.is_empty() {
        write_errors.sort_unstable();
        let noun = if write_errors.len() == 1 {
            "file"
        } else {
            "files"
        };
        bail!(
            "Failed to write {} .ftl {noun} for locale `{lang}`:\n  - {}",
            write_errors.len(),
            write_errors.join("\n  - ")
        );
    }

    *statistics.ftl_stored_keys_count.get_mut(lang).unwrap() +=
        stored_keys_count.load(std::sync::atomic::Ordering::Relaxed);

    Ok(())
}

/// Converts the line endings of `s` to `line_endings`. `\r\n` counts as one ending; a lone
/// `\n` is one too, and so is a lone `\r` except with CRLF, where it is dropped.
///
/// `s` is returned as is when it already uses only the requested ending, the usual case since
/// the serializer writes `\n`; otherwise it is rewritten in one pass.
pub(crate) fn normalize_line_endings(s: String, line_endings: &LineEndings) -> String {
    let bytes = s.as_bytes();
    match line_endings {
        LineEndings::Default => s,
        LineEndings::LF if memchr::memchr(b'\r', bytes).is_none() => s,
        LineEndings::CRLF if is_crlf_only(bytes) => s,
        LineEndings::LF => convert_line_endings(&s, "\n", true),
        LineEndings::CRLF => convert_line_endings(&s, "\r\n", false),
    }
}

/// Whether every `\r` in `bytes` is followed by `\n` and every `\n` preceded by `\r`.
fn is_crlf_only(bytes: &[u8]) -> bool {
    memchr::memchr2_iter(b'\r', b'\n', bytes).all(|index| match bytes[index] {
        b'\r' => bytes.get(index + 1) == Some(&b'\n'),
        _ => index > 0 && bytes[index - 1] == b'\r',
    })
}

/// Rewrites every `\r\n` and lone `\n` in `s` as `ending`; a lone `\r` becomes `ending` when
/// `lone_cr_is_ending`, and is dropped otherwise.
fn convert_line_endings(s: &str, ending: &str, lone_cr_is_ending: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 32);
    let mut start = 0;
    while let Some(offset) = memchr::memchr2(b'\r', b'\n', &bytes[start..]) {
        // `\r` and `\n` are ASCII, so `found` is on a character boundary.
        let found = start + offset;
        out.push_str(&s[start..found]);
        start = found + 1;
        if bytes[found] == b'\n' {
            out.push_str(ending);
        } else if bytes.get(start) == Some(&b'\n') {
            out.push_str(ending);
            start += 1;
        } else if lone_cr_is_ending {
            out.push_str(ending);
        }
    }
    out.push_str(&s[start..]);
    out
}

/// Writes `ftl` to `path` unless `original`, the file's content as the import read it, already
/// equals it: the common case of a re-run then does not open the file a second time. Returns
/// whether the content differs; with `dry_run` nothing is written either way.
fn write(
    path: &Path,
    ftl: &str,
    original: Option<&String>,
    dry_run: bool,
) -> std::io::Result<bool> {
    if original.is_some_and(|original| original == ftl) {
        return Ok(false);
    }
    if !dry_run {
        write_atomically(path, ftl.as_bytes())?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ftl::consts::{
        DEFAULT_EXCLUDE_DIRS, DEFAULT_FTL_FILENAME, DEFAULT_I18N_KEYS, DEFAULT_IGNORE_ATTRIBUTES,
        DEFAULT_IGNORE_KWARGS,
    };
    use pretty_assertions::assert_eq;
    use std::fs;
    use tempfile::TempDir;

    /// The locale records of the cache come out the same byte for byte whatever order the locales
    /// were processed in: recorded into an empty cache, and into one where some records are
    /// replaced and some removed.
    #[test]
    fn test_cache_file_is_the_same_whatever_order_the_locale_records_come_in() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("cache.bin");
        let options = crate::ftl::cache::cache_options(
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            &FastHashSet::default(),
            Path::new(DEFAULT_FTL_FILENAME),
        );
        let record = |index: usize, inputs: u128| {
            (
                format!("locales/l{index:03}"),
                LocaleRecord::Record(CachedLocale {
                    inputs,
                    files: vec![CachedFtlFile {
                        path: "_default.ftl".to_string(),
                        size: index as u64,
                        modified_ns: 1,
                    }],
                    stored_keys_count: index,
                }),
            )
        };
        // The bytes once `records` are applied, in this order, to the cache `prior` holds.
        let bytes_after = |prior: Option<&[u8]>, records: &[(String, LocaleRecord)]| {
            match prior {
                Some(bytes) => fs::write(&path, bytes).unwrap(),
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
            let mut cache = crate::ftl::cache::load_cache(&path, &options, false);
            apply_locale_records(&mut cache, records);
            save_cache(&path, &cache);
            fs::read(&path).unwrap()
        };
        // Reversed and interleaved: the first half backwards, then the second half.
        let reordered = |records: Vec<(String, LocaleRecord)>| {
            let mut records = records;
            records.reverse();
            let half = records.len() / 2;
            records.rotate_left(half);
            records
        };

        // Enough locales that the order of insertion moves entries in the map.
        let count = 300;
        let fresh = || (0..count).map(|index| record(index, 1)).collect::<Vec<_>>();
        let in_order = bytes_after(None, &fresh());
        assert!(bytes_after(None, &reordered(fresh())) == in_order);

        // Every third record changes, every seventh locale is removed, others are kept.
        let changes = || {
            (0..count + 50)
                .map(|index| match index {
                    _ if index % 7 == 1 => (format!("locales/l{index:03}"), LocaleRecord::Remove),
                    _ if index % 3 == 0 || index >= count => record(index, 2),
                    _ => (format!("locales/l{index:03}"), LocaleRecord::Keep),
                })
                .collect::<Vec<_>>()
        };
        let updated = bytes_after(Some(&in_order), &changes());
        assert!(updated != in_order);
        assert!(bytes_after(Some(&in_order), &reordered(changes())) == updated);
    }

    fn config(code_path: PathBuf, locales_path: PathBuf) -> ExtractConfig {
        ExtractConfig {
            code_path,
            locales_path,
            languages: vec!["en".to_string()],
            i18n_keys: DEFAULT_I18N_KEYS.clone(),
            i18n_keys_prefix: FastHashSet::default(),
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

    #[test]
    fn test_extract_refuses_to_write_when_python_file_does_not_parse() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        fs::write(code_path.join("good.py"), r#"i18n.get("hello")"#).unwrap();
        fs::write(code_path.join("broken.py"), "i18n.get(\"keep-me\"\n").unwrap();
        let ftl_path = locale_path.join("_default.ftl");
        fs::write(&ftl_path, "keep-me = Keep me\n").unwrap();

        let error = extract(config(code_path.clone(), locales_path.clone())).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("Extraction aborted"), "{message}");
        assert!(message.contains("broken.py"), "{message}");
        assert!(message.contains("--allow-parse-errors"), "{message}");
        assert_eq!(
            fs::read_to_string(&ftl_path).unwrap(),
            "keep-me = Keep me\n",
            "existing .ftl must be left untouched"
        );
        assert!(!locale_path.join("hello.ftl").exists());
    }

    #[test]
    fn test_write_skips_a_file_whose_imported_content_is_unchanged() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("messages.ftl");
        let content = "hello = Hello\r\n".to_string();

        // The content the import read matches: nothing is opened or written, so a file that
        // is not even there stays absent.
        let changed = write(&path, &content, Some(&content), false).unwrap();
        assert!(!changed);
        assert!(!path.exists());

        // A different original content is a change, but a dry run still writes nothing.
        let old = "hello = Old\r\n".to_string();
        let changed = write(&path, &content, Some(&old), true).unwrap();
        assert!(changed);
        assert!(!path.exists());

        // Without the dry run the file is written.
        let changed = write(&path, &content, Some(&old), false).unwrap();
        assert!(changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn test_extract_reports_the_files_a_dry_run_would_change() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"hello\")\ni18n.get(\"menu\", _path=\"menu.ftl\")\n",
        )
        .unwrap();
        fs::write(locale_path.join("_default.ftl"), "hello = Hello\n").unwrap();

        let mut cfg = config(code_path, locales_path);
        cfg.dry_run = true;
        let stats = extract(cfg.clone()).unwrap();

        // `_default.ftl` already matches; `menu.ftl` would be created, but is not.
        assert_eq!(stats.ftl_files_changed, [locale_path.join("menu.ftl")]);
        assert!(!locale_path.join("menu.ftl").exists());
        // Diffs are kept only when asked for.
        assert!(stats.ftl_diffs.is_empty());

        cfg.diff = true;
        let stats = extract(cfg.clone()).unwrap();
        assert_eq!(stats.ftl_diffs.len(), 1);
        let diff = &stats.ftl_diffs[0];
        assert_eq!(diff.path, locale_path.join("menu.ftl"));
        assert_eq!(diff.old, None);
        assert_eq!(
            diff.unified_diff("locales/en/menu.ftl"),
            format!(
                "--- /dev/null\n+++ b/locales/en/menu.ftl\n@@ -0,0 +1 @@\n+{}",
                diff.new.as_deref().unwrap()
            )
        );
        cfg.diff = false;

        cfg.dry_run = false;
        let stats = extract(cfg.clone()).unwrap();
        assert_eq!(stats.ftl_files_changed, [locale_path.join("menu.ftl")]);

        // Once written, the same run has nothing left to change.
        cfg.dry_run = true;
        assert!(extract(cfg).unwrap().ftl_files_changed.is_empty());
    }

    /// `en/<name>` with the platform's separator, as the duplicate-key error prints it.
    fn en(name: &str) -> String {
        PathBuf::from("en").join(name).display().to_string()
    }

    #[test]
    fn test_extract_aborts_when_a_key_is_defined_in_two_files_of_one_locale() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"dup\")\n").unwrap();
        fs::write(locale_path.join("_default.ftl"), "dup = One\n").unwrap();
        fs::write(locale_path.join("other.ftl"), "dup = Two\n").unwrap();

        let error = extract(config(code_path, locales_path)).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "Extraction aborted: 1 problem found in .ftl files, no .ftl files were written.\n  - Fluent key dup is defined more than once in locale en: {}:1 and {}:1",
                en("_default.ftl"),
                en("other.ftl")
            )
        );
        assert_eq!(
            fs::read_to_string(locale_path.join("_default.ftl")).unwrap(),
            "dup = One\n"
        );
        assert_eq!(
            fs::read_to_string(locale_path.join("other.ftl")).unwrap(),
            "dup = Two\n"
        );
    }

    #[test]
    fn test_extract_aborts_on_a_duplicate_key_in_dry_run_and_warn_mode() {
        for (dry_run, mode) in [
            (true, CommentsKeyModes::Comment),
            (false, CommentsKeyModes::Warn),
            (true, CommentsKeyModes::Warn),
        ] {
            let temp = TempDir::new().unwrap();
            let code_path = temp.path().join("code");
            let locales_path = temp.path().join("locales");
            let locale_path = locales_path.join("en");
            fs::create_dir_all(&code_path).unwrap();
            fs::create_dir_all(&locale_path).unwrap();
            fs::write(code_path.join("app.py"), "i18n.get(\"dup\")\n").unwrap();
            let ftl_path = locale_path.join("_default.ftl");
            fs::write(&ftl_path, "dup = One\n-brand = B\ndup = Two\n-brand = C\n").unwrap();

            let mut cfg = config(code_path, locales_path);
            cfg.dry_run = dry_run;
            cfg.comment_keys_mode = mode.clone();

            let error = extract(cfg).unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "Extraction aborted: 2 problems found in .ftl files, no .ftl files were written.\n  - Fluent key -brand is defined more than once in locale en: {0}:2 and {0}:4\n  - Fluent key dup is defined more than once in locale en: {0}:1 and {0}:3",
                    en("_default.ftl")
                ),
                "dry_run={dry_run} mode={mode:?}"
            );
            assert_eq!(
                fs::read_to_string(&ftl_path).unwrap(),
                "dup = One\n-brand = B\ndup = Two\n-brand = C\n"
            );
        }
    }

    #[test]
    fn test_extract_treats_the_same_key_in_two_locales_as_distinct() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::create_dir_all(locales_path.join("uk")).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();
        fs::write(locales_path.join("en/_default.ftl"), "hello = Hello\n").unwrap();
        fs::write(locales_path.join("uk/_default.ftl"), "hello = Привіт\n").unwrap();

        let mut cfg = config(code_path, locales_path.clone());
        cfg.languages = vec!["en".to_string(), "uk".to_string()];

        let stats = extract(cfg).unwrap();

        assert_eq!(stats.ftl_keys_commented["en"], 0);
        assert_eq!(stats.ftl_keys_commented["uk"], 0);
        assert_eq!(
            fs::read_to_string(locales_path.join("en/_default.ftl")).unwrap(),
            "hello = Hello\n"
        );
        assert_eq!(
            fs::read_to_string(locales_path.join("uk/_default.ftl")).unwrap(),
            "hello = Привіт\n"
        );
    }

    #[test]
    fn test_extract_duplicate_in_one_locale_leaves_the_other_locale_untouched() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::create_dir_all(locales_path.join("uk")).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();
        fs::write(locales_path.join("en/_default.ftl"), "hello = Hello\n").unwrap();
        fs::write(locales_path.join("en/other.ftl"), "hello = Hi\n").unwrap();
        // `uk` would be rewritten on its own: `hello` is missing and `obsolete` is unused.
        fs::write(locales_path.join("uk/_default.ftl"), "obsolete = Old\n").unwrap();

        let mut cfg = config(code_path, locales_path.clone());
        cfg.languages = vec!["uk".to_string(), "en".to_string()];

        let error = extract(cfg).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Fluent key hello is defined more than once in locale en"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(locales_path.join("uk/_default.ftl")).unwrap(),
            "obsolete = Old\n"
        );
    }

    #[test]
    fn test_extract_allow_parse_errors_skips_broken_files_and_writes() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();

        fs::write(code_path.join("good.py"), r#"i18n.get("hello")"#).unwrap();
        fs::write(code_path.join("broken.py"), "i18n.get(").unwrap();

        let mut cfg = config(code_path, locales_path.clone());
        cfg.allow_parse_errors = true;

        let stats = extract(cfg).unwrap();

        assert_eq!(stats.ftl_in_code_keys_count, 1);
        let content = fs::read_to_string(locales_path.join("en").join("_default.ftl")).unwrap();
        assert!(content.contains("hello = hello"));
    }

    #[test]
    fn test_extract_conflicting_paths_abort_even_with_allow_parse_errors() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();

        fs::write(
            code_path.join("a.py"),
            r#"i18n.get("hello", _path="one.ftl")"#,
        )
        .unwrap();
        fs::write(
            code_path.join("b.py"),
            r#"i18n.get("hello", _path="two.ftl")"#,
        )
        .unwrap();

        let mut cfg = config(code_path.clone(), locales_path.clone());
        cfg.allow_parse_errors = true;

        let error = extract(cfg).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("key-path-conflict"), "{message}");
        assert!(message.contains("a.py:1:1"), "{message}");
        assert!(message.contains("b.py:1:1"), "{message}");
        assert!(!message.contains("--allow-parse-errors"), "{message}");
        assert!(!locales_path.exists(), "nothing may be written on conflict");
    }

    #[test]
    fn test_extract_writes_new_keys_and_reuses_cache() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();

        fs::write(
            code_path.join("app.py"),
            r#"
i18n.get("hello", name=user.name)
i18n.page.title(_path="pages/main.ftl")
"#,
        )
        .unwrap();

        let mut first = config(code_path.clone(), locales_path.clone());
        first.cache = true;
        first.cache_path = Some(cache_path.clone());
        first.clear_cache = true;
        first.line_endings = LineEndings::CRLF;

        let first_stats = extract(first).unwrap();

        assert_eq!(first_stats.py_files_count, 1);
        assert_eq!(first_stats.ftl_in_code_keys_count, 2);
        assert_eq!(first_stats.ftl_keys_added["en"], 2);
        assert!(
            cache_path
                .join(format!("extract-{}-v8.bin", env!("CARGO_PKG_VERSION")))
                .exists()
        );

        let default_content =
            fs::read_to_string(locales_path.join("en").join("_default.ftl")).unwrap();
        assert!(default_content.contains("hello = hello"));
        assert!(default_content.contains("{ $name }"));
        assert!(default_content.contains("\r\n"));

        let nested_content =
            fs::read_to_string(locales_path.join("en").join("pages").join("main.ftl")).unwrap();
        assert!(nested_content.contains("page-title = page-title"));

        let mut second = config(code_path, locales_path);
        second.cache = true;
        second.cache_path = Some(cache_path);

        let second_stats = extract(second).unwrap();

        assert_eq!(second_stats.py_files_count, 1);
        assert_eq!(second_stats.ftl_in_code_keys_count, 2);
        assert_eq!(second_stats.ftl_keys_added["en"], 0);
        assert_eq!(second_stats.ftl_keys_updated["en"], 0);
    }

    fn cached_config(code_path: &Path, locales_path: &Path, cache_path: &Path) -> ExtractConfig {
        let mut cfg = config(code_path.to_path_buf(), locales_path.to_path_buf());
        cfg.languages = vec!["en".to_string(), "uk".to_string()];
        cfg.cache = true;
        cfg.cache_path = Some(cache_path.to_path_buf());
        cfg
    }

    /// Writes `content` over `path` and gives the file the modification time `modified`.
    fn write_with_mtime(path: &Path, content: &str, modified: std::time::SystemTime) {
        fs::write(path, content).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn test_extract_skips_a_locale_that_nothing_changed() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"hello\")\ni18n.get(\"world\")\n",
        )
        .unwrap();

        // The first run writes the locales, the second finds nothing to do and records them.
        let first = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(first.ftl_keys_added["en"], 2);
        let second = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(second.ftl_keys_added["en"], 0);
        assert_eq!(second.ftl_stored_keys_count["en"], 2);

        // A file the size and age of the recorded one is not read again: this one would not
        // even parse.
        let en_file = locales_path.join("en").join(DEFAULT_FTL_FILENAME);
        let original = fs::read_to_string(&en_file).unwrap();
        let modified = fs::metadata(&en_file).unwrap().modified().unwrap();
        let unparseable = "=".repeat(original.len());
        write_with_mtime(&en_file, &unparseable, modified);

        let third = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(third.ftl_files_count, second.ftl_files_count);
        assert_eq!(third.ftl_stored_keys_count, second.ftl_stored_keys_count);
        assert_eq!(third.ftl_keys_added["en"], 0);
        assert_eq!(fs::read_to_string(&en_file).unwrap(), unparseable);

        // A new key in the code makes every locale be read and processed again.
        write_with_mtime(&en_file, &original, modified);
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"hello\")\ni18n.get(\"world\")\ni18n.get(\"new\")\n",
        )
        .unwrap();
        let fourth = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(fourth.ftl_keys_added["en"], 1);
        assert_eq!(fourth.ftl_keys_added["uk"], 1);
        assert!(fs::read_to_string(&en_file).unwrap().contains("new = new"));
    }

    #[test]
    fn test_extract_reads_a_recorded_locale_again_when_its_files_change() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"hello\")\ni18n.get(\"world\")\n",
        )
        .unwrap();
        extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();

        // A key deleted by hand comes back; the untouched locale is left alone.
        let en_file = locales_path.join("en").join(DEFAULT_FTL_FILENAME);
        let later = fs::metadata(&en_file).unwrap().modified().unwrap()
            + std::time::Duration::from_secs(10);
        write_with_mtime(&en_file, "hello = Hello\n", later);
        let stats = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(stats.ftl_keys_added["uk"], 0);
        assert!(
            fs::read_to_string(&en_file)
                .unwrap()
                .contains("world = world")
        );

        // A file added to the locale is noticed too.
        let extra = locales_path.join("uk").join("extra.ftl");
        fs::write(&extra, "extra = Extra\n").unwrap();
        let stats = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(stats.ftl_files_count["uk"], 2);
        assert_eq!(stats.ftl_keys_commented["uk"], 1);
    }

    #[test]
    fn test_extract_with_cache_writes_nothing_when_a_locale_has_duplicates() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();
        extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();

        // `en` is recorded and its files are untouched, but the code now asks for more, so it
        // is read again; the duplicate in `uk` must still stop the run before `en` is written.
        let en_file = locales_path.join("en").join(DEFAULT_FTL_FILENAME);
        let en_before = fs::read_to_string(&en_file).unwrap();
        fs::write(locales_path.join("uk").join("extra.ftl"), "hello = Again\n").unwrap();
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"hello\")\ni18n.get(\"new\")\n",
        )
        .unwrap();

        let error = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap_err();
        assert!(
            error.to_string().contains("no .ftl files were written"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&en_file).unwrap(), en_before);
    }

    #[test]
    fn test_extract_with_cache_keeps_warning_about_unused_keys() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::create_dir_all(locales_path.join("uk")).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();
        for lang in ["en", "uk"] {
            fs::write(
                locales_path.join(lang).join(DEFAULT_FTL_FILENAME),
                "hello = hello\n\nobsolete = Obsolete\n",
            )
            .unwrap();
        }

        // A locale with a key to warn about is never recorded, so every run warns again.
        for _ in 0..3 {
            let mut cfg = cached_config(&code_path, &locales_path, &cache_path);
            cfg.comment_keys_mode = CommentsKeyModes::Warn;
            let stats = extract(cfg).unwrap();
            assert_eq!(stats.ftl_keys_commented["en"], 1);
            assert_eq!(stats.ftl_stored_keys_count["en"], 2);
        }
    }

    #[test]
    fn test_extract_saves_the_python_cache_when_the_run_stops() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();
        fs::write(
            locales_path.join("en").join(DEFAULT_FTL_FILENAME),
            "hello = One\nhello = Two\n",
        )
        .unwrap();

        let mut cfg = cached_config(&code_path, &locales_path, &cache_path);
        cfg.languages = vec!["en".to_string()];
        assert!(extract(cfg).is_err());
        assert!(
            cache_path
                .join(format!("extract-{}-v8.bin", env!("CARGO_PKG_VERSION")))
                .exists()
        );
    }

    #[test]
    fn test_extract_does_not_record_a_dry_run_that_would_change_files() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let cache_path = temp.path().join("cache");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::create_dir_all(locales_path.join("uk")).unwrap();
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();

        for _ in 0..2 {
            let mut cfg = cached_config(&code_path, &locales_path, &cache_path);
            cfg.dry_run = true;
            let stats = extract(cfg).unwrap();
            assert_eq!(stats.ftl_keys_added["en"], 1);
        }
        let stats = extract(cached_config(&code_path, &locales_path, &cache_path)).unwrap();
        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert!(locales_path.join("en").join(DEFAULT_FTL_FILENAME).exists());
    }

    #[test]
    fn test_extract_updates_kwargs_and_comments_obsolete_keys() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        fs::write(
            code_path.join("app.py"),
            r#"i18n.get("hello", name=user.name)"#,
        )
        .unwrap();
        fs::write(
            locale_path.join("_default.ftl"),
            "hello = Hello\nobsolete = Obsolete\n",
        )
        .unwrap();

        let stats = extract(config(code_path, locales_path.clone())).unwrap();

        assert_eq!(stats.ftl_keys_updated["en"], 1);
        assert_eq!(stats.ftl_keys_commented["en"], 2);

        let output = fs::read_to_string(locales_path.join("en").join("_default.ftl")).unwrap();
        assert!(output.contains("# hello = Hello"));
        assert!(output.contains("hello = hello"));
        assert!(output.contains("{ $name }"));
        assert!(output.contains("# obsolete = Obsolete"));
    }

    #[test]
    fn test_extract_updates_key_when_path_changes() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        fs::write(
            code_path.join("app.py"),
            r#"i18n.get("moved", _path="new.ftl")"#,
        )
        .unwrap();
        fs::write(locale_path.join("_default.ftl"), "moved = Old path\n").unwrap();

        let stats = extract(config(code_path, locales_path.clone())).unwrap();

        assert_eq!(stats.ftl_keys_updated["en"], 1);
        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert!(
            fs::read_to_string(locale_path.join("_default.ftl"))
                .unwrap()
                .contains("# moved = Old path")
        );
        assert!(
            fs::read_to_string(locale_path.join("new.ftl"))
                .unwrap()
                .contains("moved = moved")
        );
    }

    #[test]
    fn test_extract_treats_a_dot_slash_path_as_the_same_file() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        // Two spellings of one file used to be two files: the second write replaced the first
        // and the translations became placeholders.
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"b\", _path=\"./menu.ftl\")\ni18n.get(\"b\", _path=\"menu.ftl\")\n\
             i18n.get(\"keep\", _path=\"menu.ftl\")\ni18n.get(\"c\", _path=\"./pages\")\n",
        )
        .unwrap();
        fs::write(locale_path.join("menu.ftl"), "b = B\nkeep = Keep\n").unwrap();
        fs::create_dir_all(locale_path.join("pages")).unwrap();
        fs::write(locale_path.join("pages").join("_default.ftl"), "c = C\n").unwrap();

        let stats = extract(config(code_path, locales_path)).unwrap();

        assert!(
            stats.ftl_files_changed.is_empty(),
            "{:?}",
            stats.ftl_files_changed
        );
        assert_eq!(
            fs::read_to_string(locale_path.join("menu.ftl")).unwrap(),
            "b = B\nkeep = Keep\n"
        );
    }

    #[test]
    fn test_extract_preserves_standalone_comments_and_leaves_comment_only_files_alone() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        fs::write(code_path.join("app.py"), r#"i18n.get("greeting")"#).unwrap();
        fs::write(
            locale_path.join("_default.ftl"),
            "### Resource\n\n# Standalone\n\ngreeting = Hello\n",
        )
        .unwrap();
        // Would be re-formatted by the serializer if it were rewritten.
        let notes = "# only comments\n## group\n";
        fs::write(locale_path.join("notes.ftl"), notes).unwrap();

        let stats = extract(config(code_path, locales_path)).unwrap();

        // Comments do not count as stored keys.
        assert_eq!(stats.ftl_stored_keys_count["en"], 1);
        let default = fs::read_to_string(locale_path.join("_default.ftl")).unwrap();
        assert!(default.contains("### Resource"), "{default}");
        assert!(default.contains("# Standalone"), "{default}");
        assert!(default.contains("greeting = Hello"), "{default}");
        assert_eq!(
            fs::read_to_string(locale_path.join("notes.ftl")).unwrap(),
            notes
        );
    }

    #[test]
    fn test_extract_keeps_keys_in_nested_files_in_place() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let pages = locales_path.join("en").join("pages");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&pages).unwrap();

        fs::write(
            code_path.join("app.py"),
            r#"i18n.get("title", _path="pages")"#,
        )
        .unwrap();
        fs::write(pages.join("_default.ftl"), "title = Main page\n").unwrap();

        let stats = extract(config(code_path, locales_path)).unwrap();

        assert_eq!(stats.ftl_keys_added["en"], 0);
        assert_eq!(stats.ftl_keys_updated["en"], 0);
        assert_eq!(stats.ftl_keys_commented["en"], 0);
        assert_eq!(stats.ftl_stored_keys_count["en"], 1);
        assert_eq!(
            fs::read_to_string(pages.join("_default.ftl"))
                .unwrap()
                .trim(),
            "title = Main page"
        );
    }

    #[test]
    fn test_extract_reports_write_failures_instead_of_panicking() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        fs::write(
            code_path.join("app.py"),
            r#"
i18n.get("hello")
i18n.get("nested", _path="pages/main.ftl")
"#,
        )
        .unwrap();
        // Both target files are blocked: one is a directory, the other has a file as parent.
        fs::create_dir_all(locale_path.join("_default.ftl")).unwrap();
        fs::write(locale_path.join("pages"), "not a directory").unwrap();

        let error = extract(config(code_path, locales_path)).unwrap_err();

        let message = error.to_string();
        assert!(
            message.contains("Failed to write 2 .ftl files"),
            "{message}"
        );
        assert!(message.contains("_default.ftl"), "{message}");
        assert!(message.contains("main.ftl"), "{message}");
        assert!(locale_path.join("_default.ftl").is_dir());
        assert_eq!(
            fs::read_to_string(locale_path.join("pages")).unwrap(),
            "not a directory"
        );
    }

    #[test]
    fn test_extract_warn_mode_dry_run_does_not_rewrite_file() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();

        fs::write(code_path.join("app.py"), "print('no translations')").unwrap();
        let ftl_path = locale_path.join("_default.ftl");
        fs::write(&ftl_path, "obsolete = Obsolete\n").unwrap();

        let mut cfg = config(code_path, locales_path);
        cfg.comment_keys_mode = CommentsKeyModes::Warn;
        cfg.dry_run = true;

        let stats = extract(cfg).unwrap();

        assert_eq!(stats.py_files_count, 0);
        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert_eq!(
            fs::read_to_string(ftl_path).unwrap(),
            "obsolete = Obsolete\n"
        );
    }

    #[test]
    fn test_normalize_line_endings() {
        assert_eq!(
            normalize_line_endings("a\r\nb\rc\n".to_string(), &LineEndings::LF),
            "a\nb\nc\n"
        );
        assert_eq!(
            normalize_line_endings("a\rb\n".to_string(), &LineEndings::CRLF),
            "ab\r\n"
        );
    }

    /// The same results as chained `str::replace`, which `normalize_line_endings` used to be.
    #[test]
    fn test_normalize_line_endings_matches_replace() {
        let inputs = [
            "",
            "a",
            "a\n",
            "a\r\n",
            "a\r",
            "\r\n\r\n",
            "\n\r",
            "\r\r\n",
            "a\r\nb\rc\nd",
            "ї\r\nж\rє\n",
            "a\r\nb\r\n",
        ];
        for input in inputs {
            let s = input.to_string();
            assert_eq!(
                normalize_line_endings(s.clone(), &LineEndings::LF),
                s.replace("\r\n", "\n").replace('\r', "\n"),
                "LF {input:?}"
            );
            assert_eq!(
                normalize_line_endings(s.clone(), &LineEndings::CRLF),
                s.replace('\r', "").replace('\n', "\r\n"),
                "CRLF {input:?}"
            );
            assert_eq!(normalize_line_endings(s.clone(), &LineEndings::Default), s);
        }
    }

    /// Runs `extract` on one Python file and one `_default.ftl`; returns the statistics and the
    /// file content afterwards.
    fn extract_fixture(code: &str, ftl: &str) -> (ExtractionStatistics, String, TempDir) {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();
        fs::write(code_path.join("app.py"), code).unwrap();
        let ftl_path = locale_path.join("_default.ftl");
        fs::write(&ftl_path, ftl).unwrap();

        let stats = extract(config(code_path, locales_path)).unwrap();

        let output = fs::read_to_string(&ftl_path).unwrap();
        (stats, output, temp)
    }

    /// Asserts that `extract` neither comments out nor rewrites anything in `ftl`. The fixture
    /// has to be in the serializer's canonical form (no blank lines between entries), otherwise
    /// re-serialization alone would change the bytes.
    fn assert_extract_leaves_unchanged(code: &str, ftl: &str) {
        let (stats, output, _temp) = extract_fixture(code, ftl);

        assert_eq!(
            stats.ftl_keys_commented["en"], 0,
            "commented keys in {ftl:?}"
        );
        assert_eq!(stats.ftl_keys_updated["en"], 0, "updated keys in {ftl:?}");
        assert_eq!(stats.ftl_keys_added["en"], 0, "added keys in {ftl:?}");
        assert_eq!(output, ftl);
    }

    #[test]
    fn test_extract_unchanged_harness_detects_a_rewrite() {
        // Control for the tests below: a real kwargs mismatch is still commented and replaced.
        let (stats, output, _temp) =
            extract_fixture("i18n.items()\n", "items = You have { $count } items\n");

        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert_eq!(stats.ftl_keys_updated["en"], 1);
        assert_eq!(
            output,
            "# items = You have { $count } items\n\nitems = items\n"
        );
    }

    #[test]
    fn test_extract_keeps_message_whose_variable_is_a_function_argument() {
        assert_extract_leaves_unchanged(
            "i18n.items(count=5)\n",
            "items = You have { NUMBER($count) } items\n",
        );
    }

    #[test]
    fn test_extract_keeps_message_whose_variable_is_only_in_a_function_selector() {
        assert_extract_leaves_unchanged(
            "i18n.items(count=5)\n",
            "items =\n    { NUMBER($count) ->\n        [one] One item\n       *[other] Many items\n    }\n",
        );
    }

    #[test]
    fn test_extract_keeps_message_using_a_parameterized_term() {
        let term = "-brand =\n    { $case ->\n        [gen] Bota\n       *[nom] Bot\n    }\n";
        let with_argument = format!("{term}about = Pro {{ -brand(case: \"gen\") }}\n");
        let without_argument = format!("{term}about = Pro {{ -brand }}\n");

        assert_extract_leaves_unchanged("i18n.about()\n", &with_argument);
        assert_extract_leaves_unchanged("i18n.about()\n", &without_argument);
    }

    #[test]
    fn test_extract_keeps_message_referencing_an_attribute() {
        assert_extract_leaves_unchanged(
            "i18n.a(x=1)\ni18n.b()\n",
            "b = B\n    .title = Title { $x }\na = See { b.title }\n",
        );
    }

    #[test]
    fn test_extract_keeps_message_reached_only_through_an_attribute_reference() {
        // `b` is not called from code, but `a` depends on `b.title`, so it is not stale.
        assert_extract_leaves_unchanged(
            "i18n.a(x=1)\n",
            "b = B\n    .title = Title { $x }\na = See { b.title }\n",
        );
    }

    #[test]
    fn test_extract_keeps_non_ascii_messages_byte_for_byte() {
        // Same three cases with Ukrainian text, compared as bytes so that encoding problems
        // cannot hide behind a lossy string comparison.
        let cases: [(&str, &str); 3] = [
            (
                "i18n.about()\n",
                "-brand =\n    { $case ->\n        [gen] Бота\n       *[nom] Бот\n    }\nabout = Про { -brand(case: \"gen\") }\n",
            ),
            (
                "i18n.items(count=5)\n",
                "items = У вас { NUMBER($count) } елементів\n",
            ),
            (
                "i18n.a(x=1)\ni18n.b(x=1)\n",
                "b = Кнопка { $x }\n    .title = Підказка { $x }\na = Див. { b.title }\n",
            ),
        ];

        for (code, ftl) in cases {
            let temp = TempDir::new().unwrap();
            let code_path = temp.path().join("code");
            let locale_path = temp.path().join("locales").join("en");
            fs::create_dir_all(&code_path).unwrap();
            fs::create_dir_all(&locale_path).unwrap();
            fs::write(code_path.join("app.py"), code).unwrap();
            let ftl_path = locale_path.join("_default.ftl");
            fs::write(&ftl_path, ftl.as_bytes()).unwrap();

            let stats = extract(config(code_path, temp.path().join("locales"))).unwrap();

            assert_eq!(
                stats.ftl_keys_commented["en"], 0,
                "commented keys in {ftl:?}"
            );
            assert_eq!(stats.ftl_keys_updated["en"], 0, "updated keys in {ftl:?}");
            assert_eq!(
                fs::read(&ftl_path).unwrap(),
                ftl.as_bytes(),
                "bytes changed in {ftl:?}"
            );
        }
    }

    #[test]
    fn test_extract_comments_unused_entries_line_by_line() {
        // One unused entry of each shape; the commented copy must keep every line.
        let cases: [(&str, &str); 6] = [
            (
                "hello = Hello\n\nold-rules =\n    Rule one.\n    Rule two.\n    Rule three.\n",
                "hello = Hello\n\n# old-rules =\n#     Rule one.\n#     Rule two.\n#     Rule three.\n",
            ),
            (
                "hello = Hello\n\nitems =\n    { $n ->\n        [one] One item\n       *[other] { $n } items\n    }\n",
                "hello = Hello\n\n# items =\n#     { $n ->\n#         [one] One item\n#        *[other] { $n } items\n#     }\n",
            ),
            (
                "hello = Hello\n\nbtn = Click\n    .title = Tooltip\n",
                "hello = Hello\n\n# btn = Click\n#     .title = Tooltip\n",
            ),
            (
                "hello = Hello\n\n# Shown while the status is unknown\nstatus-ok = OK\n",
                "hello = Hello\n\n# # Shown while the status is unknown\n# status-ok = OK\n",
            ),
            (
                "hello = Hello\n\nold-rules =\n    Правило перше.\n    Правило друге.\n",
                "hello = Hello\n\n# old-rules =\n#     Правило перше.\n#     Правило друге.\n",
            ),
            (
                "hello = Hello\n\n# Shown on the legacy screen\nlegacy = Legacy text\n",
                "hello = Hello\n\n# # Shown on the legacy screen\n# legacy = Legacy text\n",
            ),
        ];

        for (ftl, expected) in cases {
            let (stats, output, _temp) = extract_fixture("i18n.hello()\n", ftl);

            assert_eq!(
                stats.ftl_keys_commented["en"], 1,
                "commented keys for {ftl:?}"
            );
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn test_extract_writes_one_sorted_placeholder_for_reordered_kwargs() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locales_path).unwrap();
        fs::write(
            code_path.join("app.py"),
            "def f(i18n):\n    i18n.get(\"order\", a=1, b=2)\n    i18n.get(\"order\", b=2, a=1)\n",
        )
        .unwrap();

        let stats = extract(config(code_path, locales_path.clone())).unwrap();

        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(
            fs::read_to_string(locales_path.join("en").join("_default.ftl")).unwrap(),
            "order = order{ $a }{ $b }\n"
        );
    }

    #[test]
    fn test_extract_leaves_stored_message_alone_when_code_passes_double_star_kwargs() {
        // X1: `**data` can pass `name`, so the stored translation is not a mismatch.
        assert_extract_leaves_unchanged(
            "def f(i18n, data): i18n.get(\"welcome\", **data)\n",
            "welcome = Welcome, { $name }!\n",
        );
        assert_extract_leaves_unchanged(
            "def f(i18n, data): i18n.get(\"welcome\", **data)\n",
            "welcome = Ласкаво просимо, { $name }!\n",
        );
    }

    #[test]
    fn test_extract_writes_explicit_kwargs_only_for_a_new_key_with_double_star() {
        let (stats, output, _temp) =
            extract_fixture("def f(i18n, data): i18n.get(\"welcome\", **data)\n", "");
        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(output, "welcome = welcome\n");

        let (stats, output, _temp) =
            extract_fixture("def f(i18n, data): i18n.get(\"k\", a=1, **data)\n", "");
        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(output, "k = k{ $a }\n");
    }

    #[test]
    fn test_extract_keeps_the_users_edit_of_a_double_star_placeholder() {
        let code = "def f(i18n, data): i18n.get(\"welcome\", **data)\n";
        let (_, output, temp) = extract_fixture(code, "");
        assert_eq!(output, "welcome = welcome\n");

        // The user fills in the translation; the next run must not undo it.
        let ftl_path = temp.path().join("locales").join("en").join("_default.ftl");
        let edited = "welcome = Welcome, { $name }!\n";
        fs::write(&ftl_path, edited).unwrap();

        let stats = extract(config(
            temp.path().join("code"),
            temp.path().join("locales"),
        ))
        .unwrap();

        assert_eq!(stats.ftl_keys_commented["en"], 0);
        assert_eq!(stats.ftl_keys_updated["en"], 0);
        assert_eq!(fs::read_to_string(&ftl_path).unwrap(), edited);
    }

    #[test]
    fn test_extract_keeps_messages_referenced_from_a_double_star_key() {
        // `greeting` is not called from code; it is alive only through `welcome`, whose
        // variables are not verified, but whose references still count.
        assert_extract_leaves_unchanged(
            "def f(i18n, data): i18n.get(\"welcome\", **data)\n",
            "greeting = Hi\nwelcome = { greeting }, { $name }\n",
        );
    }

    #[test]
    fn test_extract_writes_the_explicit_call_variables_next_to_a_double_star_call() {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locales_path).unwrap();
        fs::write(
            code_path.join("app.py"),
            "def f(i18n, user, data):\n    i18n.get(\"welcome\", name=user.name)\n    i18n.get(\"welcome\", **data)\n",
        )
        .unwrap();

        let stats = extract(config(code_path, locales_path.clone())).unwrap();

        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(
            fs::read_to_string(locales_path.join("en").join("_default.ftl")).unwrap(),
            "welcome = welcome{ $name }\n"
        );
    }

    /// Captures every `log` record of the test binary, so tests can assert on the `--verbose`
    /// lines and on the absence of warnings. Records of tests running in parallel land here
    /// too, which is why callers filter by a key name unique to their fixture.
    mod log_capture {
        use std::sync::{Mutex, Once};

        static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static CAPTURE: Capture = Capture;

        struct Capture;

        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }

            fn log(&self, record: &log::Record) {
                RECORDS
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", record.level(), record.args()));
            }

            fn flush(&self) {}
        }

        pub(super) fn install() {
            static ONCE: Once = Once::new();
            ONCE.call_once(|| {
                log::set_logger(&CAPTURE).expect("no other logger in the test binary");
                log::set_max_level(log::LevelFilter::Debug);
            });
        }

        /// The records mentioning `needle`, each as `LEVEL message`.
        pub(super) fn records_mentioning(needle: &str) -> Vec<String> {
            RECORDS
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.contains(needle))
                .cloned()
                .collect()
        }
    }

    #[test]
    fn test_extract_keeps_uncalled_key_marked_ignore_stale() {
        log_capture::install();
        assert_extract_leaves_unchanged(
            "i18n.get(f\"kept-stale-{kind}\")\ni18n.hello()\n",
            "hello = Hello\n# ftl-extract: ignore stale\nkept-stale-ok = OK\n",
        );
        assert_eq!(
            log_capture::records_mentioning("kept-stale-ok"),
            vec!["DEBUG key \"kept-stale-ok\" is kept: marker ignores stale"]
        );
    }

    #[test]
    fn test_extract_keeps_uncalled_key_marked_ignore_all() {
        log_capture::install();
        assert_extract_leaves_unchanged(
            "i18n.get(f\"kept-all-{kind}\")\ni18n.hello()\n",
            "hello = Hello\n# ftl-extract: ignore all\nkept-all-ok = OK\n",
        );
        assert_eq!(
            log_capture::records_mentioning("kept-all-ok"),
            vec!["DEBUG key \"kept-all-ok\" is kept: marker ignores stale"]
        );
    }

    #[test]
    fn test_extract_keeps_mismatching_key_marked_ignore_kwargs() {
        log_capture::install();
        // Control in `test_extract_unchanged_harness_detects_a_rewrite`: without the marker this
        // exact mismatch is commented out and replaced.
        assert_extract_leaves_unchanged(
            "i18n.kept_kwargs_items()\n",
            "# ftl-extract: ignore kwargs\nkept_kwargs_items = You have { $count } items\n",
        );
        assert_eq!(
            log_capture::records_mentioning("kept_kwargs_items"),
            vec!["DEBUG key \"kept_kwargs_items\" is kept: marker ignores kwargs"]
        );
    }

    #[test]
    fn test_extract_ignore_stale_does_not_cover_a_kwargs_mismatch() {
        let (stats, output, _temp) = extract_fixture(
            "i18n.items()\n",
            "# ftl-extract: ignore stale\nitems = You have { $count } items\n",
        );

        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert_eq!(stats.ftl_keys_updated["en"], 1);
        // The backup keeps the marker line; the placeholder written from code has no comment.
        assert_eq!(
            output,
            "# # ftl-extract: ignore stale\n# items = You have { $count } items\n\nitems = items\n"
        );
    }

    #[test]
    fn test_extract_ignore_kwargs_does_not_cover_an_uncalled_key() {
        let (stats, output, _temp) = extract_fixture(
            "i18n.hello()\n",
            "hello = Hello\n# ftl-extract: ignore kwargs\nold = Old\n",
        );

        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert_eq!(stats.ftl_keys_updated["en"], 0);
        assert_eq!(
            output,
            "hello = Hello\n\n# # ftl-extract: ignore kwargs\n# old = Old\n"
        );
    }

    #[test]
    fn test_extract_marker_on_called_matching_key_changes_nothing() {
        log_capture::install();
        assert_extract_leaves_unchanged(
            "i18n.marked_hello(name=user.name)\n",
            "# ftl-extract: ignore all\nmarked_hello = Hello { $name }\n",
        );
        // Nothing to skip, so nothing is logged about the key either.
        assert_eq!(
            log_capture::records_mentioning("marked_hello"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn test_extract_marker_with_irrelevant_name_changes_nothing() {
        // `untranslated` means nothing to `extract`: the uncalled key is commented out as usual,
        // and the unknown name is not an error.
        let (stats, output, _temp) = extract_fixture(
            "i18n.hello()\n",
            "hello = Hello\n# ftl-extract: ignore untranslated\nold = Old\n",
        );

        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert_eq!(
            output,
            "hello = Hello\n\n# # ftl-extract: ignore untranslated\n# old = Old\n"
        );
    }

    #[test]
    fn test_extract_keeps_uncalled_key_marked_ignore_stale_with_ukrainian_text() {
        assert_extract_leaves_unchanged(
            "i18n.get(f\"status-{kind}\")\ni18n.hello()\n",
            "hello = Привіт\n# ftl-extract: ignore stale\nstatus-ok = Гаразд, усе добре\n",
        );
    }

    #[test]
    fn test_extract_warn_mode_does_not_warn_about_key_marked_ignore_stale() {
        log_capture::install();
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();
        fs::write(code_path.join("app.py"), "i18n.hello()\n").unwrap();
        let ftl = "hello = Hello\n# ftl-extract: ignore stale\nwarn-kept = Kept\nwarn-obsolete = Obsolete\n";
        let ftl_path = locale_path.join("_default.ftl");
        fs::write(&ftl_path, ftl).unwrap();

        let mut cfg = config(code_path, locales_path);
        cfg.comment_keys_mode = CommentsKeyModes::Warn;
        let stats = extract(cfg).unwrap();

        // Only the unmarked key is reported; the marked one is neither counted nor warned about.
        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert_eq!(fs::read_to_string(ftl_path).unwrap(), ftl);
        assert_eq!(
            log_capture::records_mentioning("warn-kept"),
            vec!["DEBUG key \"warn-kept\" is kept: marker ignores stale"]
        );
        let warned = log_capture::records_mentioning("warn-obsolete");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with("WARN Key `warn-obsolete` in "),
            "{warned:?}"
        );
    }

    #[test]
    fn test_extract_standalone_comment_before_blank_line_is_not_a_marker() {
        // A blank line detaches the comment from the message, for `extract` as for `check`: the
        // key is commented out and the comment stays a free-standing comment.
        let (stats, output, _temp) = extract_fixture(
            "i18n.hello()\n",
            "hello = Hello\n# ftl-extract: ignore stale\n\nstatus-ok = OK\n",
        );

        assert_eq!(stats.ftl_keys_commented["en"], 1);
        // The serializer separates a standalone comment from what follows it with a blank line
        // and puts one before every comment entry, hence two between the two comments. The file
        // does not end in one: nothing follows the last comment.
        assert_eq!(
            output,
            "hello = Hello\n\n# ftl-extract: ignore stale\n\n\n# status-ok = OK\n"
        );
    }

    #[test]
    fn test_extract_key_marked_ignore_stale_keeps_what_it_references() {
        // The same fixture `check --check stale` accepts: the marked message is a root, so the
        // message and term it references stay too.
        assert_extract_leaves_unchanged(
            "i18n.hello()\n",
            "hello = Hello\n# ftl-extract: ignore stale\ndynamic = { part } and { -brand }\npart = Part\n-brand = Brand\n",
        );
    }

    #[test]
    fn test_extract_key_marked_ignore_stale_with_unknown_reference_is_an_error() {
        // Kept keys are walked like called ones, so a dangling reference in a marked message is
        // reported instead of being silently commented out with the message.
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let locale_path = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(&locale_path).unwrap();
        fs::write(code_path.join("app.py"), "i18n.hello()\n").unwrap();
        let ftl_path = locale_path.join("_default.ftl");
        fs::write(
            &ftl_path,
            "hello = Hello\n# ftl-extract: ignore stale\nbroken = { missing }\n",
        )
        .unwrap();

        let error = extract(config(code_path, locales_path)).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Message `broken` in _default.ftl references unknown message `missing`"
        );
    }

    /// Runs `extract` on one Python file and one `_default.ftl` and returns its result.
    fn extract_result(code: &str, ftl: &str) -> Result<ExtractionStatistics> {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::write(code_path.join("app.py"), code).unwrap();
        fs::write(locales_path.join("en").join("_default.ftl"), ftl).unwrap();
        extract(config(code_path, locales_path))
    }

    /// A locale `en` with `status-ok` (which references `brand`) and `old` in `_default.ftl`, and
    /// `status-other` in `pages/main.ftl`; returns the directory, the code and locales paths.
    fn f_string_fixture(code: &str) -> (TempDir, PathBuf, PathBuf) {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        let en = locales_path.join("en");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(en.join("pages")).unwrap();
        fs::write(code_path.join("app.py"), code).unwrap();
        fs::write(
            en.join(DEFAULT_FTL_FILENAME),
            "hello = Hello\nstatus-ok = OK, { brand }\nbrand = Brand\nold = Old\n",
        )
        .unwrap();
        fs::write(en.join("pages").join("main.ftl"), "status-other = Other\n").unwrap();
        (temp, code_path, locales_path)
    }

    fn uncommented(content: &str, line: &str) -> bool {
        content.lines().any(|candidate| candidate == line)
    }

    #[test]
    fn test_extract_keeps_keys_an_f_string_may_build_in_its_file() {
        let (_temp, code_path, locales_path) =
            f_string_fixture("i18n.get(\"hello\")\ni18n.get(f\"status-{kind}\")\n");

        let stats = extract(config(code_path, locales_path.clone())).unwrap();

        // `status-ok` matches and keeps `brand`, which it references. `old` and `status-other`,
        // which is in another file than the pattern's, are commented out; nothing is added.
        assert_eq!(stats.ftl_keys_added["en"], 0);
        assert_eq!(stats.ftl_keys_commented["en"], 2);
        let en = locales_path.join("en");
        let default = fs::read_to_string(en.join(DEFAULT_FTL_FILENAME)).unwrap();
        assert!(
            uncommented(&default, "status-ok = OK, { brand }"),
            "{default}"
        );
        assert!(uncommented(&default, "brand = Brand"), "{default}");
        assert!(default.contains("# old = Old"), "{default}");
        let page = fs::read_to_string(en.join("pages").join("main.ftl")).unwrap();
        assert!(page.contains("# status-other = Other"), "{page}");
    }

    #[test]
    fn test_extract_with_cache_comments_out_keys_once_the_f_string_is_gone() {
        let (temp, code_path, locales_path) =
            f_string_fixture("i18n.get(\"hello\")\ni18n.get(f\"status-{kind}\")\n");
        let cache_path = temp.path().join("cache");
        let cached = || {
            let mut cfg = config(code_path.clone(), locales_path.clone());
            cfg.cache = true;
            cfg.cache_path = Some(cache_path.clone());
            cfg
        };

        // The second run changes nothing and records the locale; the third skips it.
        extract(cached()).unwrap();
        assert_eq!(extract(cached()).unwrap().ftl_keys_commented["en"], 0);
        assert_eq!(extract(cached()).unwrap().ftl_keys_commented["en"], 0);

        // Without the f-string the code asks for something else, so the locale is read again.
        fs::write(code_path.join("app.py"), "i18n.get(\"hello\")\n").unwrap();
        let stats = extract(cached()).unwrap();
        assert_eq!(stats.ftl_keys_commented["en"], 2);
        let default =
            fs::read_to_string(locales_path.join("en").join(DEFAULT_FTL_FILENAME)).unwrap();
        assert!(default.contains("# status-ok = OK, { brand }"), "{default}");
    }

    #[test]
    fn test_extract_with_cache_keeps_keys_an_f_string_from_a_cached_file_may_build() {
        let (temp, code_path, locales_path) =
            f_string_fixture("i18n.get(f\"status-{kind}\", _path=\"pages/main.ftl\")\n");
        let cache_path = temp.path().join("cache");
        let cached = || {
            let mut cfg = config(code_path.clone(), locales_path.clone());
            cfg.cache = true;
            cfg.cache_path = Some(cache_path.clone());
            cfg
        };
        extract(cached()).unwrap();
        extract(cached()).unwrap();

        // `app.py` is unchanged, so its pattern comes from the cache.
        let page_path = locales_path.join("en").join("pages").join("main.ftl");
        let mut page = fs::read_to_string(&page_path).unwrap();
        page.push_str("status-new = New\ngone = Gone\n");
        fs::write(&page_path, page).unwrap();

        let stats = extract(cached()).unwrap();
        assert_eq!(stats.ftl_keys_commented["en"], 1);
        let page = fs::read_to_string(&page_path).unwrap();
        assert!(uncommented(&page, "status-other = Other"), "{page}");
        assert!(uncommented(&page, "status-new = New"), "{page}");
        assert!(page.contains("# gone = Gone"), "{page}");
    }

    /// A locale `en` with `hello` in `_default.ftl` and a directory `outside` next to the locales;
    /// returns the directory, the code and locales paths.
    fn traversal_fixture(code: &str) -> (TempDir, PathBuf, PathBuf) {
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(&code_path).unwrap();
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::create_dir_all(temp.path().join("outside")).unwrap();
        fs::write(code_path.join("app.py"), code).unwrap();
        fs::write(
            locales_path.join("en").join(DEFAULT_FTL_FILENAME),
            "hello = Hello\n",
        )
        .unwrap();
        (temp, code_path, locales_path)
    }

    /// Every file under `dir`, relative to it.
    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(&current).unwrap() {
                let entry = entry.unwrap();
                let file_type = entry.file_type().unwrap();
                if file_type.is_dir() {
                    pending.push(entry.path());
                } else if file_type.is_file() {
                    files.push(entry.path().strip_prefix(dir).unwrap().to_path_buf());
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn test_extract_writes_nothing_for_a_path_out_of_the_locale() {
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"new-key\")\n\
             i18n.get(\"escape\", _path=\"../../outside/escape.ftl\")\n",
        );
        let before = files_under(temp.path());

        let error = extract(config(code_path, locales_path))
            .unwrap_err()
            .to_string();

        assert!(error.contains("[invalid-path]"), "{error}");
        assert!(error.contains("no .ftl files were written"), "{error}");
        assert_eq!(files_under(temp.path()), before);
    }

    #[test]
    fn test_extract_writes_nothing_for_a_key_that_is_not_an_identifier() {
        let (temp, code_path, locales_path) =
            traversal_fixture("i18n.get(\"hello\")\ni18n.get(\"a\\nb = injected\")\n");
        let default_path = locales_path.join("en").join(DEFAULT_FTL_FILENAME);

        let error = extract(config(code_path, locales_path))
            .unwrap_err()
            .to_string();

        assert!(error.contains("[invalid-key]"), "{error}");
        assert_eq!(fs::read_to_string(default_path).unwrap(), "hello = Hello\n");
        drop(temp);
    }

    #[test]
    fn test_extract_does_not_overwrite_a_file_it_did_not_read() {
        // Files named in `.gitignore`, one of them by its directory: the walk skips them, so
        // their content is not merged, and writing them would leave only the key the code names.
        for (path, ignore_rule) in [("wip.ftl", "wip.ftl\n"), ("build/menu.ftl", "build/\n")] {
            let (temp, code_path, locales_path) = traversal_fixture(&format!(
                "i18n.get(\"hello\")\ni18n.get(\"new-key\")\ni18n.get(\"draft\", _path=\"{path}\")\n"
            ));
            let en = locales_path.join("en");
            let target = en.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            let translation = "draft = A carefully written translation\nother = Another one\n";
            fs::write(&target, translation).unwrap();
            fs::write(en.join(".gitignore"), ignore_rule).unwrap();

            for dry_run in [true, false] {
                let mut cfg = config(code_path.clone(), locales_path.clone());
                cfg.dry_run = dry_run;
                let error = extract(cfg).unwrap_err().to_string();
                assert!(error.contains("refusing to overwrite it"), "{error}");
                assert!(error.contains("none of its files were written"), "{error}");
            }
            assert_eq!(fs::read_to_string(&target).unwrap(), translation);
            assert_eq!(
                fs::read_to_string(en.join(DEFAULT_FTL_FILENAME)).unwrap(),
                "hello = Hello\n"
            );
            drop(temp);
        }
    }

    /// The walk for `.ftl` files does not go into a hidden directory, so a file created there
    /// would be one the next run finds and has not read. The call is refused on the first run
    /// already, whether or not the directory or the file exists: a new file as one the walk
    /// would not read, one that exists as one it did not.
    #[test]
    fn test_extract_refuses_a_path_in_a_hidden_directory_on_the_first_run() {
        for (path, hidden) in [
            (".drafts", ".drafts"),
            (".drafts/menu.ftl", ".drafts"),
            ("pages/.drafts/menu.ftl", "pages/.drafts"),
            ("pages\\\\.drafts", "pages/.drafts"),
        ] {
            for existing in [None, Some("draft = A carefully written translation\n")] {
                let (temp, code_path, locales_path) = traversal_fixture(&format!(
                    "i18n.get(\"hello\")\ni18n.get(\"new-key\")\n\
                     i18n.get(\"draft\", _path=\"{path}\")\n"
                ));
                let target = locales_path.join("en/.drafts/menu.ftl");
                if let Some(translation) = existing {
                    fs::create_dir_all(target.parent().unwrap()).unwrap();
                    fs::write(&target, translation).unwrap();
                }
                let before = entries_under(temp.path());

                // The first run, and the one after it.
                for dry_run in [true, false, false] {
                    let mut cfg = config(code_path.clone(), locales_path.clone());
                    cfg.dry_run = dry_run;
                    let error = extract(cfg).unwrap_err().to_string().replace('\\', "/");
                    if existing.is_some() && path == ".drafts/menu.ftl" {
                        assert!(
                            error.contains("refusing to overwrite it"),
                            "{path}: {error}"
                        );
                    } else {
                        assert!(
                            error.contains(&format!(
                                "refusing to create a file in a hidden directory, where `ftl` \
                                 reads no files: `{hidden}` is a hidden directory (its name \
                                 starts with `.`)"
                            )),
                            "{path}: {error}"
                        );
                    }
                    assert!(error.contains("none of its files were written"), "{error}");
                    assert_eq!(entries_under(temp.path()), before, "{path}");
                }
            }
        }
    }

    /// A new file that a `.gitignore` or `.ignore` of the locale leaves out of the walk would be
    /// created once and found unread by every run after it. So every run refuses it, the first
    /// one too, and names the rule.
    #[test]
    fn test_extract_refuses_a_new_ignored_file_on_every_run() {
        for (ignore_file, rules, path, reason) in [
            (
                ".gitignore",
                "build/\n",
                "build/menu.ftl",
                "`build` is ignored by the rule `build/` in `.gitignore`",
            ),
            (
                ".ignore",
                "wip.ftl\n",
                "wip.ftl",
                "`wip.ftl` is ignored by the rule `wip.ftl` in `.ignore`",
            ),
            (
                "pages/.gitignore",
                "wip.ftl\n",
                "pages/wip.ftl",
                "`pages/wip.ftl` is ignored by the rule `wip.ftl` in `pages/.gitignore`",
            ),
            // The rule of a directory above applies in one that does not exist yet.
            (
                ".ignore",
                "*.wip.ftl\n",
                "pages/new/menu.wip.ftl",
                "`pages/new/menu.wip.ftl` is ignored by the rule `*.wip.ftl` in `.ignore`",
            ),
        ] {
            let (temp, code_path, locales_path) = traversal_fixture(&format!(
                "i18n.get(\"hello\")\ni18n.get(\"draft\", _path=\"{path}\")\n"
            ));
            let ignore_file = locales_path.join("en").join(ignore_file);
            fs::create_dir_all(ignore_file.parent().unwrap()).unwrap();
            fs::write(ignore_file, rules).unwrap();

            // The first run, and the one after it.
            let first = refused_for_en(&temp, &code_path, &locales_path);
            let second = refused_for_en(&temp, &code_path, &locales_path);

            assert_eq!(first, second);
            assert!(
                first.contains(&format!(
                    "- {path}: refusing to create a file `ftl` would not read: {reason}"
                )),
                "{first}"
            );
        }
    }

    /// A hidden directory that an ignore file of the locale asks for, with a rule such as
    /// `!.shown/`, is one the walk goes into: the file is written there, whether or not the
    /// directory exists yet, and read back on the next run.
    #[test]
    fn test_extract_writes_into_a_hidden_directory_an_ignore_file_asks_for() {
        for (ignore_file, existing_dir) in [
            (".gitignore", false),
            (".gitignore", true),
            (".ignore", false),
        ] {
            let (temp, code_path, locales_path) = traversal_fixture(
                "i18n.get(\"hello\")\ni18n.get(\"draft\", _path=\".shown/menu.ftl\")\n",
            );
            let en = locales_path.join("en");
            fs::write(en.join(ignore_file), "!.shown/\n").unwrap();
            if existing_dir {
                fs::create_dir_all(en.join(".shown")).unwrap();
            }
            let target = en.join(".shown").join("menu.ftl");

            extract(config(code_path.clone(), locales_path.clone())).unwrap();
            assert_eq!(fs::read_to_string(&target).unwrap(), "draft = draft\n");

            fs::write(&target, "draft = Translated\n").unwrap();
            let stats = extract(config(code_path, locales_path)).unwrap();
            assert!(stats.ftl_files_changed.is_empty());
            assert_eq!(fs::read_to_string(&target).unwrap(), "draft = Translated\n");
            drop(temp);
        }
    }

    /// On Windows a directory with the hidden attribute is hidden whatever its name, so a new
    /// file in it is refused on every run, the first one too; a rule such as `!drafts/` asks
    /// for it.
    #[cfg(windows)]
    #[test]
    fn test_extract_refuses_a_new_file_in_a_directory_with_the_hidden_attribute() {
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"draft\", _path=\"drafts/menu.ftl\")\n",
        );
        let en = locales_path.join("en");
        fs::create_dir_all(en.join("drafts")).unwrap();
        ftl_path::hide_dir(&en.join("drafts"));

        let first = refused_for_en(&temp, &code_path, &locales_path);
        let second = refused_for_en(&temp, &code_path, &locales_path);

        assert_eq!(first, second);
        assert!(
            first.contains(
                "- drafts/menu.ftl: refusing to create a file in a hidden directory, where `ftl` \
                 reads no files: `drafts` is a hidden directory (it has the hidden attribute)"
            ),
            "{first}"
        );

        fs::write(en.join(".gitignore"), "!drafts/\n").unwrap();
        extract(config(code_path.clone(), locales_path.clone())).unwrap();
        let target = en.join("drafts").join("menu.ftl");
        assert_eq!(fs::read_to_string(&target).unwrap(), "draft = draft\n");
        fs::write(&target, "draft = Translated\n").unwrap();
        let stats = extract(config(code_path, locales_path)).unwrap();
        assert!(stats.ftl_files_changed.is_empty());
        assert_eq!(fs::read_to_string(&target).unwrap(), "draft = Translated\n");
    }

    /// A `.ftl` file whose own name starts with `.` is read like any other, so the key goes
    /// into it and is found there on the next run.
    #[test]
    fn test_extract_writes_a_file_whose_name_starts_with_a_dot() {
        let (temp, code_path, locales_path) =
            traversal_fixture("i18n.get(\"hello\")\ni18n.get(\"draft\", _path=\".drafts.ftl\")\n");
        let target = locales_path.join("en").join(".drafts.ftl");

        extract(config(code_path.clone(), locales_path.clone())).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "draft = draft\n");

        fs::write(&target, "draft = Translated\n").unwrap();
        let stats = extract(config(code_path, locales_path)).unwrap();
        assert!(stats.ftl_files_changed.is_empty());
        assert_eq!(fs::read_to_string(&target).unwrap(), "draft = Translated\n");
        drop(temp);
    }

    #[test]
    fn test_write_refuses_a_new_file_in_a_hidden_directory() {
        // A path from the extraction cache does not go through the matcher.
        for (path, was_read) in [(".drafts/menu.ftl", false), (".shown/menu.ftl", true)] {
            let temp = TempDir::new().unwrap();
            let lang_dir = temp.path().join("en");
            fs::create_dir_all(&lang_dir).unwrap();
            let cfg = config(temp.path().join("code"), temp.path().to_path_buf());
            let mut statistics = ExtractionStatistics::new();
            statistics.init_lang("en");

            let path = Arc::new(PathBuf::from(path));
            let key = FluentKey::new(
                Arc::new(PathBuf::from("app.py")),
                "draft".to_string(),
                FluentEntry::Message(crate::ftl::matcher::code_message(
                    "draft".to_string(),
                    Vec::new(),
                )),
                path.clone(),
                None,
            );
            // One that was read is in a directory a `.gitignore` asks for with `!.shown/`.
            let mut originals = Originals::default();
            if was_read {
                originals.insert(path.clone(), String::new());
            }

            let result = write_results(
                FastHashMap::default(),
                FastHashMap::from_iter([("draft".to_string(), key)]),
                FastHashMap::default(),
                FastHashMap::default(),
                Vec::new(),
                &originals,
                &lang_dir,
                &cfg,
                &mut statistics,
                "en",
            );

            if was_read {
                result.unwrap();
                assert!(lang_dir.join(path.as_ref()).exists());
            } else {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("refusing to create a file in a hidden directory"),
                    "{error}"
                );
                assert!(files_under(temp.path()).is_empty());
            }
        }
    }

    #[test]
    fn test_extract_refuses_files_that_differ_only_in_case() {
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"menu\", _path=\"menu.ftl\")\n\
             i18n.get(\"title\", _path=\"Menu.ftl\")\n",
        );
        let en = locales_path.join("en");
        fs::write(en.join("menu.ftl"), "menu = Menu\n").unwrap();
        let before = files_under(temp.path());

        let error = extract(config(code_path, locales_path))
            .unwrap_err()
            .to_string();

        // Where names ignore case `Menu.ftl` is `menu.ftl`, which exists; elsewhere it is new.
        assert!(
            error.contains("differ only in case") || error.contains("refusing to overwrite it"),
            "{error}"
        );
        assert!(error.contains("none of its files were written"), "{error}");
        assert_eq!(files_under(temp.path()), before);
        assert_eq!(
            fs::read_to_string(en.join("menu.ftl")).unwrap(),
            "menu = Menu\n"
        );
    }

    /// Every file and directory under `dir` by its path relative to it, with `/`, as the disk
    /// spells it; a file with its content.
    fn entries_under(dir: &Path) -> std::collections::BTreeMap<String, Option<String>> {
        let mut entries = std::collections::BTreeMap::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(&current).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(dir).unwrap();
                let name = relative.to_string_lossy().replace('\\', "/");
                if path.is_dir() {
                    entries.insert(name, None);
                    pending.push(path);
                } else {
                    entries.insert(name, Some(fs::read_to_string(&path).unwrap()));
                }
            }
        }
        entries
    }

    /// The error of an `extract` that has to refuse the files of `en`, with `/` in its paths,
    /// after checking that it left every file and directory as it was, with `dry_run` too.
    fn refused_for_en(temp: &TempDir, code_path: &Path, locales_path: &Path) -> String {
        let before = entries_under(temp.path());
        let mut error = String::new();
        for dry_run in [true, false] {
            let mut cfg = config(code_path.to_path_buf(), locales_path.to_path_buf());
            cfg.dry_run = dry_run;
            error = extract(cfg).unwrap_err().to_string().replace('\\', "/");
            assert!(error.contains("none of its files were written"), "{error}");
            assert_eq!(entries_under(temp.path()), before, "{error}");
        }
        error
    }

    const ONE_DIRECTORY: &str = ": differ only in case, which is one directory on Windows and \
                                 macOS; refusing to write into them";

    /// Where names ignore case `Pages/new.ftl` would be written into `pages`, and the next run
    /// would find it there under a name no call has and refuse. So the first run refuses
    /// already, on every disk.
    #[test]
    fn test_extract_refuses_a_directory_that_differs_only_in_case_on_the_first_run() {
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"menu\", _path=\"pages/menu.ftl\")\n\
             i18n.get(\"new\", _path=\"Pages/new.ftl\")\n",
        );
        let en = locales_path.join("en");
        fs::create_dir_all(en.join("pages")).unwrap();
        fs::write(en.join("pages").join("menu.ftl"), "menu = Menu\n").unwrap();

        // The first run, and the one after it.
        for _ in 0..2 {
            let error = refused_for_en(&temp, &code_path, &locales_path);
            assert!(
                error.contains(&format!("- Pages and pages{ONE_DIRECTORY}")),
                "{error}"
            );
            // The files themselves are two files, and nothing is there to overwrite.
            assert!(!error.contains("one file"), "{error}");
            assert!(!error.contains("refusing to overwrite"), "{error}");
        }

        // Spelled as the directory is, the file goes into it.
        fs::write(
            code_path.join("app.py"),
            "i18n.get(\"hello\")\ni18n.get(\"menu\", _path=\"pages/menu.ftl\")\n\
             i18n.get(\"new\", _path=\"pages/new.ftl\")\n",
        )
        .unwrap();
        extract(config(code_path.clone(), locales_path.clone())).unwrap();
        assert_eq!(
            fs::read_to_string(en.join("pages").join("new.ftl")).unwrap(),
            "new = new\n"
        );
        assert!(
            extract(config(code_path, locales_path))
                .unwrap()
                .ftl_files_changed
                .is_empty()
        );
    }

    #[test]
    fn test_extract_refuses_a_directory_that_differs_only_in_case_from_one_without_ftl_files() {
        // The walk for `.ftl` files goes into `pages`, although it finds none there:
        // `ftl rename --to` leaves such a directory behind.
        let (temp, code_path, locales_path) =
            traversal_fixture("i18n.get(\"hello\")\ni18n.get(\"new\", _path=\"Pages/new.ftl\")\n");
        fs::create_dir_all(locales_path.join("en").join("pages")).unwrap();

        let error = refused_for_en(&temp, &code_path, &locales_path);

        assert!(
            error.contains(&format!("- Pages and pages{ONE_DIRECTORY}")),
            "{error}"
        );
    }

    #[test]
    fn test_extract_refuses_two_new_directories_that_differ_only_in_case() {
        // No directory is there yet: where names ignore case, both files would go into
        // whichever is created first.
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"a\", _path=\"Pages/a.ftl\")\n\
             i18n.get(\"b\", _path=\"pages/b.ftl\")\n",
        );

        let error = refused_for_en(&temp, &code_path, &locales_path);

        assert!(
            error.contains(&format!("- Pages and pages{ONE_DIRECTORY}")),
            "{error}"
        );
        assert!(!locales_path.join("en").join("pages").exists());
    }

    #[test]
    fn test_extract_compares_the_directories_of_a_path_at_every_level() {
        for (existing, new, names) in [
            ("a/pages", "a/Pages/x.ftl", "a/Pages and a/pages"),
            ("a/pages", "A/pages/x.ftl", "A and a"),
            ("a/b/deep", "a/b/Deep/x.ftl", "a/b/Deep and a/b/deep"),
            ("a/b/deep", "a/B/deep/more/x.ftl", "a/B and a/b"),
        ] {
            let (temp, code_path, locales_path) = traversal_fixture(&format!(
                "i18n.get(\"hello\")\ni18n.get(\"menu\", _path=\"{existing}/menu.ftl\")\n\
                 i18n.get(\"x\", _path=\"{new}\")\n"
            ));
            let existing = locales_path.join("en").join(existing);
            fs::create_dir_all(&existing).unwrap();
            fs::write(existing.join("menu.ftl"), "menu = Menu\n").unwrap();

            let error = refused_for_en(&temp, &code_path, &locales_path);

            assert!(
                error.contains(&format!("- {names}{ONE_DIRECTORY}")),
                "{new}: {error}"
            );
        }
    }

    /// Two directories that differ only in case can exist where the disk tells them apart, and
    /// a project that has them goes on working: each is a directory that is there.
    #[test]
    fn test_extract_writes_into_either_of_two_directories_that_already_differ_only_in_case() {
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"menu\", _path=\"pages/menu.ftl\")\n\
             i18n.get(\"main\", _path=\"Pages/main.ftl\")\n\
             i18n.get(\"a\", _path=\"pages/a.ftl\")\ni18n.get(\"b\", _path=\"Pages/deep/b.ftl\")\n",
        );
        let en = locales_path.join("en");
        if ftl_path::names_ignore_case(&en) {
            eprintln!(
                "skipped: test_extract_writes_into_either_of_two_directories_that_already_differ_only_in_case \
                 needs `pages` and `Pages` side by side, and in {} they are one directory",
                en.display()
            );
            return;
        }
        fs::create_dir_all(en.join("pages")).unwrap();
        fs::create_dir_all(en.join("Pages")).unwrap();
        fs::write(en.join("pages").join("menu.ftl"), "menu = Menu\n").unwrap();
        fs::write(en.join("Pages").join("main.ftl"), "main = Main\n").unwrap();

        extract(config(code_path.clone(), locales_path.clone())).unwrap();

        let read = |path: &str| fs::read_to_string(en.join(path)).unwrap();
        assert_eq!(read("pages/a.ftl"), "a = a\n");
        assert_eq!(read("Pages/deep/b.ftl"), "b = b\n");
        assert_eq!(read("pages/menu.ftl"), "menu = Menu\n");
        assert_eq!(read("Pages/main.ftl"), "main = Main\n");
        assert!(!en.join("Pages").join("a.ftl").exists());

        // A third spelling would be a new directory.
        let mut code = fs::read_to_string(code_path.join("app.py")).unwrap();
        code.push_str("i18n.get(\"c\", _path=\"PAGES/c.ftl\")\n");
        fs::write(code_path.join("app.py"), code).unwrap();
        let error = refused_for_en(&temp, &code_path, &locales_path);
        assert!(
            error.contains(&format!("- PAGES and Pages and pages{ONE_DIRECTORY}")),
            "{error}"
        );
    }

    /// An ignored directory is not one of those the walk goes into, so its name is not
    /// compared, as the names of the files in it are not: `Build/new.ftl` is a new file next to
    /// `build`, or in it where names ignore case. Nothing that exists is written over either
    /// way. Where names ignore case, `Build/new.ftl` lands in the ignored `build`, which is not
    /// judged here: the rules are matched against the name as `_path=` spells it.
    #[test]
    fn test_extract_does_not_compare_directories_it_does_not_read() {
        let (temp, code_path, locales_path) =
            traversal_fixture("i18n.get(\"hello\")\ni18n.get(\"new\", _path=\"Build/new.ftl\")\n");
        let en = locales_path.join("en");
        fs::create_dir_all(en.join("build")).unwrap();
        fs::write(en.join("build").join("kept.ftl"), "kept = Kept\n").unwrap();
        fs::write(en.join(".gitignore"), "build/\n").unwrap();

        extract(config(code_path, locales_path)).unwrap();

        assert_eq!(
            fs::read_to_string(en.join("Build/new.ftl")).unwrap(),
            "new = new\n"
        );
        assert_eq!(
            fs::read_to_string(en.join("build").join("kept.ftl")).unwrap(),
            "kept = Kept\n"
        );
        drop(temp);
    }

    #[test]
    fn test_extract_writes_nothing_for_a_keyword_argument_that_is_not_a_variable() {
        let (temp, code_path, locales_path) =
            traversal_fixture("i18n.get(\"hello\")\ni18n.get(\"count\", _count=1)\n");
        let default_path = locales_path.join("en").join(DEFAULT_FTL_FILENAME);

        let error = extract(config(code_path, locales_path))
            .unwrap_err()
            .to_string();

        assert!(error.contains("[invalid-kwarg]"), "{error}");
        assert!(error.contains("no .ftl files were written"), "{error}");
        assert_eq!(fs::read_to_string(default_path).unwrap(), "hello = Hello\n");
        drop(temp);
    }

    /// The writer checks key names, and leaves variable names to those that hand it keys: the
    /// matcher refuses `_count=` in code (`invalid-kwarg`), and the extraction cache an entry
    /// with such a variable (see `cache::tests`), so this key cannot reach it from either.
    #[test]
    fn test_write_checks_key_names_and_leaves_variables_to_its_sources() {
        let key = |name: &str, kwargs: &[&str]| {
            FluentKey::new(
                Arc::new(PathBuf::from("app.py")),
                name.to_string(),
                FluentEntry::Message(crate::ftl::matcher::code_message(
                    name.to_string(),
                    kwargs.iter().map(ToString::to_string).collect(),
                )),
                Arc::new(PathBuf::from(DEFAULT_FTL_FILENAME)),
                None,
            )
        };
        let write = |added: FastHashMap<String, FluentKey>, root: &Path| {
            let lang_dir = root.join("en");
            fs::create_dir_all(&lang_dir).unwrap();
            let cfg = config(root.join("code"), root.to_path_buf());
            let mut statistics = ExtractionStatistics::new();
            statistics.init_lang("en");
            write_results(
                FastHashMap::default(),
                added,
                FastHashMap::default(),
                FastHashMap::default(),
                Vec::new(),
                &Originals::default(),
                &lang_dir,
                &cfg,
                &mut statistics,
                "en",
            )
        };

        // A key name is still refused, and nothing is written.
        let temp = TempDir::new().unwrap();
        let added = FastHashMap::from_iter([
            ("count".to_string(), key("count", &["ok"])),
            ("bad key".to_string(), key("bad key", &[])),
        ]);
        let error = write(added, temp.path()).unwrap_err().to_string();
        assert!(
            error.contains("refusing to write the key \"bad key\""),
            "{error}"
        );
        assert!(files_under(temp.path()).is_empty());

        // The variables are not looked at again.
        let temp = TempDir::new().unwrap();
        let added =
            FastHashMap::from_iter([("count".to_string(), key("count", &["ok", "_count"]))]);
        write(added, temp.path()).unwrap();
        let written =
            fs::read_to_string(temp.path().join("en").join(DEFAULT_FTL_FILENAME)).unwrap();
        assert!(written.contains("$_count"), "{written}");
    }

    #[test]
    fn test_extract_keeps_a_message_referenced_only_from_an_attribute() {
        // `tooltip` is used through `btn.title`, which `ftl check --check stale` counts; were it
        // commented out, `btn` would reference a message that is gone.
        assert_extract_leaves_unchanged(
            "i18n.get(\"btn\")\n",
            "btn = Button\n    .title = { tooltip }\n    .label = { -brand(case: \"x\") }\ntooltip = Tip { deeper.hint }\ndeeper = Deeper\n    .hint = { last }\nlast = Last\n-brand = Brand { from-term }\nfrom-term = From a term\n",
        );

        // An attribute adds nothing to the variables the code has to pass.
        assert_extract_leaves_unchanged(
            "i18n.get(\"btn\")\n",
            "btn = Button\n    .title = { $name }\n",
        );

        // What nothing references is still commented out.
        let (stats, output, _temp) = extract_fixture(
            "i18n.get(\"btn\")\n",
            "btn = Button\n    .title = { tooltip }\ntooltip = Tip\nunused = Unused\n",
        );
        assert_eq!(stats.ftl_keys_commented["en"], 1);
        assert!(uncommented(&output, "tooltip = Tip"), "{output}");
        assert!(output.contains("# unused = Unused"), "{output}");
    }

    #[test]
    fn test_extract_processes_a_language_named_twice_once() {
        let (temp, code_path, locales_path) =
            traversal_fixture("i18n.get(\"hello\")\ni18n.get(\"new-key\")\n");
        let mut cfg = config(code_path, locales_path.clone());
        cfg.languages = vec!["en".to_string(), "en".to_string()];

        let stats = extract(cfg).unwrap();

        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(stats.ftl_files_changed.len(), 1);
        assert_eq!(
            fs::read_to_string(locales_path.join("en").join(DEFAULT_FTL_FILENAME)).unwrap(),
            "hello = Hello\nnew-key = new-key\n"
        );
        drop(temp);
    }

    #[test]
    fn test_extract_reads_a_file_with_a_byte_order_mark() {
        // Unchanged: the file stays as it is, mark included.
        let with_mark = "\u{feff}hello = Hello\n";
        let (stats, output, _temp) = extract_fixture("i18n.get(\"hello\")\n", with_mark);
        assert_eq!(stats.ftl_keys_commented["en"], 0);
        assert_eq!(stats.ftl_keys_added["en"], 0);
        assert_eq!(output, with_mark);

        // Rewritten: without the mark, which Fluent does not allow.
        let (stats, output, _temp) =
            extract_fixture("i18n.get(\"hello\")\ni18n.get(\"bye\")\n", with_mark);
        assert_eq!(stats.ftl_keys_added["en"], 1);
        assert_eq!(output, "hello = Hello\nbye = bye\n");
    }

    #[test]
    fn test_extract_refuses_to_write_through_a_linked_directory() {
        let (temp, code_path, locales_path) = traversal_fixture(
            "i18n.get(\"hello\")\ni18n.get(\"new-key\")\n\
             i18n.get(\"escape\", _path=\"link/escape.ftl\")\n",
        );
        let outside = temp.path().join("outside");
        crate::ftl::ftl_path::link_dir(&outside, &locales_path.join("en").join("link"));
        let default_path = locales_path.join("en").join(DEFAULT_FTL_FILENAME);

        let mut cfg = config(code_path.clone(), locales_path.clone());
        cfg.dry_run = true;
        let error = extract(cfg).unwrap_err().to_string();
        assert!(error.contains("through the link"), "{error}");

        let error = extract(config(code_path, locales_path))
            .unwrap_err()
            .to_string();
        assert!(error.contains("none of its files were written"), "{error}");
        assert!(files_under(&outside).is_empty());
        // `new-key` would go to a safe file, but nothing is written once one target is refused.
        assert_eq!(fs::read_to_string(default_path).unwrap(), "hello = Hello\n");
    }

    /// When a stored key is replaced decides whether a reference to it still resolves: a key
    /// whose `_path` changed is gone before any message is walked, a key whose variables
    /// changed only after every key found in code has been walked, and before the messages
    /// kept by an `ignore stale` marker are.
    #[test]
    fn test_extract_resolves_references_to_replaced_keys_in_order() {
        let moved = extract_result(
            "i18n.hello()\ni18n.moved(_path=\"other.ftl\")\n",
            "hello = Hello { moved }\nmoved = Moved\n",
        );
        assert_eq!(
            moved.unwrap_err().to_string(),
            "Message `hello` in _default.ftl references unknown message `moved`"
        );

        let changed = extract_result(
            "i18n.hello()\ni18n.changed(count=1)\n",
            "hello = Hello { changed }\nchanged = Changed\n",
        )
        .unwrap();
        assert_eq!(changed.ftl_keys_updated["en"], 1);
        assert_eq!(changed.ftl_keys_commented["en"], 1);

        let kept = extract_result(
            "i18n.changed(count=1)\n",
            "# ftl-extract: ignore stale\nkept = Kept { changed }\nchanged = Changed\n",
        );
        assert_eq!(
            kept.unwrap_err().to_string(),
            "Message `kept` in _default.ftl references unknown message `changed`"
        );
    }

    #[test]
    fn test_extract_counts_problems_and_failed_files_in_its_errors() {
        // Two Python files that do not parse: "2 problems".
        let temp = TempDir::new().unwrap();
        let code_path = temp.path().join("code");
        let locales_path = temp.path().join("locales");
        fs::create_dir_all(locales_path.join("en")).unwrap();
        fs::create_dir_all(&code_path).unwrap();
        fs::write(code_path.join("a.py"), "i18n.get(\"a\"\n").unwrap();
        fs::write(code_path.join("b.py"), "i18n.get(\"b\"\n").unwrap();
        let error = extract(config(code_path.clone(), locales_path.clone())).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Extraction aborted: 2 problems"),
            "{error}"
        );

        // One `.ftl` file that cannot be written, because a directory has its name.
        fs::remove_file(code_path.join("b.py")).unwrap();
        fs::write(code_path.join("a.py"), "i18n.get(\"a\")\n").unwrap();
        fs::create_dir_all(locales_path.join("en").join("_default.ftl")).unwrap();
        let error = extract(config(code_path, locales_path)).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Failed to write 1 .ftl file for locale `en`"),
            "{error}"
        );
    }

    use crate::ftl::process::kwargs_extractor::one_by_one::extend_with_attribute_dependencies;
    use crate::ftl::process::kwargs_extractor::{
        extract_kwargs, graphs_built, pattern_reads, variable_pairs,
    };

    /// Whether the stored entry needs exactly the variables `code_args`, walking it with
    /// [`extract_kwargs_without`], which records what it references: how `extract` compared a
    /// key before [`ReferenceGraph`].
    fn stored_kwargs_match(
        stored_key: &FluentKey,
        code_args: Option<&SmallVec<[&str; 8]>>,
        stored_terms: &FastHashMap<String, FluentKey>,
        stored_fluent_keys: &FastHashMap<String, FluentKey>,
        removed: &FastHashSet<&str>,
        depend_keys: &mut FastHashSet<String>,
    ) -> Result<bool> {
        if let Some(stored_args) = simple_message_variables(stored_key) {
            return Ok(code_args.is_none_or(|code_args| {
                stored_args.len() == code_args.len()
                    && code_args.iter().all(|name| stored_args.contains(name))
            }));
        }

        let stored_args = extract_kwargs_without(
            stored_key,
            stored_terms,
            stored_fluent_keys,
            removed,
            depend_keys,
        )?;
        Ok(code_args.is_none_or(|code_args| {
            stored_args.len() == code_args.len()
                && code_args.iter().all(|name| stored_args.contains(*name))
        }))
    }

    /// [`resolve_stored_references`] as `extract` did it before [`ReferenceGraph`]: every key
    /// walked on its own, and then every key in use walked once more for its attributes.
    fn resolve_stored_references_one_by_one<'c, 's>(
        same_path: &[(&'c String, &'c FluentKey, &'s FluentKey)],
        kept_unnamed: &[(&'s String, Option<&KeyPattern>)],
        stored_fluent_keys: &'s FastHashMap<String, FluentKey>,
        stored_terms: &'s FastHashMap<String, FluentKey>,
        replaced: &mut FastHashSet<&'c str>,
    ) -> Result<StoredReferences<'c>> {
        let mut depend_keys: FastHashSet<String> = FastHashSet::default();
        let mut kwargs_mismatches = Vec::new();
        let mut used_stored: Vec<&str> = Vec::with_capacity(same_path.len());

        for &(key, fluent_key, stored_key) in same_path {
            used_stored.push(key);
            let matches = stored_kwargs_match(
                stored_key,
                code_args(fluent_key).as_ref(),
                stored_terms,
                stored_fluent_keys,
                replaced,
                &mut depend_keys,
            )?;
            if !matches {
                if marker_ignores(stored_key, "kwargs") {
                    continue;
                }
                kwargs_mismatches.push((key, fluent_key));
            }
        }
        replaced.extend(kwargs_mismatches.iter().map(|(key, _)| key.as_str()));

        for (key, _) in kept_unnamed {
            extract_kwargs_without(
                &stored_fluent_keys[key.as_str()],
                stored_terms,
                stored_fluent_keys,
                replaced,
                &mut depend_keys,
            )?;
        }

        let reached: Vec<&str> = depend_keys
            .iter()
            .filter_map(|key| stored_fluent_keys.get_key_value(key.as_str()))
            .map(|(key, _)| key.as_str())
            .collect();
        extend_with_attribute_dependencies(
            used_stored
                .into_iter()
                .chain(kept_unnamed.iter().map(|(key, _)| key.as_str()))
                .chain(reached),
            stored_terms,
            stored_fluent_keys,
            replaced,
            &mut depend_keys,
        );

        Ok(StoredReferences {
            kwargs_mismatches,
            depend_keys,
        })
    }

    /// The messages and the terms of `source`, keyed as `import_ftl_paths` keys them.
    fn stored_locale(
        source: &str,
    ) -> (
        FastHashMap<String, FluentKey>,
        FastHashMap<String, FluentKey>,
    ) {
        let resource = match fluent_syntax::parser::parse(source.to_string()) {
            Ok(resource) => resource,
            Err((_, errors)) => panic!("{source}\ndoes not parse: {errors:?}"),
        };
        let path = Arc::new(PathBuf::from("_default.ftl"));
        let mut messages = FastHashMap::default();
        let mut terms = FastHashMap::default();
        for (position, entry) in resource.body.into_iter().enumerate() {
            let (map, name, entry) = match entry {
                fluent_syntax::ast::Entry::Message(message) => (
                    &mut messages,
                    message.id.name.clone(),
                    FluentEntry::Message(message),
                ),
                fluent_syntax::ast::Entry::Term(term) => {
                    (&mut terms, term.id.name.clone(), FluentEntry::Term(term))
                }
                fluent_syntax::ast::Entry::Junk { content } => {
                    panic!("junk in\n{source}\n:{content}")
                }
                _ => continue,
            };
            let key = FluentKey::new(
                Arc::new(PathBuf::new()),
                name.clone(),
                entry,
                path.clone(),
                Some(position),
            );
            assert!(map.insert(name, key).is_none(), "defined twice in {source}");
        }
        (messages, terms)
    }

    /// A key found in code, called with `variables`, or with `**kwargs` when `None`.
    fn code_key(key: &str, variables: Option<&[&str]>) -> FluentKey {
        let elements = variables
            .unwrap_or_default()
            .iter()
            .map(|name| fluent_syntax::ast::PatternElement::Placeable {
                expression: fluent_syntax::ast::Expression::Inline(
                    fluent_syntax::ast::InlineExpression::VariableReference {
                        id: fluent_syntax::ast::Identifier {
                            name: (*name).to_string(),
                        },
                    },
                ),
            })
            .collect();
        let mut fluent_key = FluentKey::new(
            Arc::new(PathBuf::from("app.py")),
            key.to_string(),
            FluentEntry::Message(fluent_syntax::ast::Message {
                id: fluent_syntax::ast::Identifier {
                    name: key.to_string(),
                },
                value: Some(fluent_syntax::ast::Pattern { elements }),
                attributes: vec![],
                comment: None,
            }),
            Arc::new(PathBuf::from("_default.ftl")),
            None,
        );
        if variables.is_none() {
            fluent_key.kwargs_unknown = Some(CodeLocation {
                path: PathBuf::from("app.py"),
                line: 1,
                column: 1,
            });
        }
        fluent_key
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

        /// One placeable or a word, among `messages` messages and `terms` terms. Message and
        /// term numbers go one past the last, so some references are to nothing.
        fn piece(&mut self, messages: usize, terms: usize, out: &mut String) {
            let message = self.below(messages + 1);
            let term = self.below(terms + 1);
            let variable = self.below(8);
            match self.below(13) {
                0..=2 => out.push_str("text"),
                3..=5 => out.push_str(&format!("{{ $v{variable} }}")),
                6 | 7 => out.push_str(&format!("{{ m{message} }}")),
                8 => out.push_str(&format!("{{ m{message}.a }}")),
                9 => out.push_str(&format!("{{ -t{term}($v{variable}) }}")),
                // A term attribute can only be a selector.
                10 => out.push_str(&format!(
                    "{{ -t{term}.a ->\n    [a] {{ $v{variable} }}\n   *[b] {{ m{message} }}\n}}"
                )),
                11 => out.push_str(&format!("{{ NUMBER($v{variable}) }}")),
                _ => out.push_str(&format!(
                    "{{ $v{variable} ->\n    [a] {{ m{message} }}\n   *[b] {{ $w{variable} }}\n}}"
                )),
            }
        }

        fn pattern(&mut self, messages: usize, terms: usize, out: &mut String) {
            for _ in 0..1 + self.below(3) {
                out.push(' ');
                self.piece(messages, terms, out);
            }
        }

        /// A locale of up to ten messages `m0`… and three terms `-t0`…, with attributes `.a`,
        /// messages without a value, `ignore kwargs` markers, cycles and unknown references.
        fn locale(&mut self) -> String {
            let messages = 1 + self.below(10);
            let terms = self.below(4);
            let mut source = String::new();
            for index in 0..messages {
                if self.below(6) == 0 {
                    source.push_str("# ftl-extract: ignore kwargs\n");
                }
                source.push_str(&format!("m{index} ="));
                let valueless = self.below(6) == 0;
                if !valueless {
                    self.pattern(messages, terms, &mut source);
                }
                if valueless || self.below(3) == 0 {
                    source.push_str("\n    .a =");
                    self.pattern(messages, terms, &mut source);
                }
                source.push('\n');
            }
            for index in 0..terms {
                source.push_str(&format!("-t{index} ="));
                self.pattern(messages, terms, &mut source);
                if self.below(2) == 0 {
                    source.push_str("\n    .a =");
                    self.pattern(messages, terms, &mut source);
                }
                source.push('\n');
            }
            source
        }

        /// A larger locale, of ten to thirty messages, in which most values are text and
        /// variables only and the others are as in [`Self::locale`]: the messages compared
        /// directly stand between those compared through the graph.
        fn mixed_locale(&mut self) -> String {
            let messages = 10 + self.below(21);
            let terms = self.below(4);
            let mut source = String::new();
            for index in 0..messages {
                if self.below(6) == 0 {
                    source.push_str("# ftl-extract: ignore kwargs\n");
                }
                source.push_str(&format!("m{index} ="));
                let valueless = self.below(8) == 0;
                if !valueless && self.below(5) < 3 {
                    for _ in 0..1 + self.below(3) {
                        match self.below(3) {
                            0 => source.push_str(" text"),
                            _ => source.push_str(&format!(" {{ $v{} }}", self.below(8))),
                        }
                    }
                } else if !valueless {
                    self.pattern(messages, terms, &mut source);
                }
                if valueless || self.below(4) == 0 {
                    source.push_str("\n    .a =");
                    self.pattern(messages, terms, &mut source);
                }
                source.push('\n');
            }
            for index in 0..terms {
                source.push_str(&format!("-t{index} ="));
                self.pattern(messages, terms, &mut source);
                source.push('\n');
            }
            source
        }

        /// The variables of a call: none, a few of those the locale uses, or `**kwargs`.
        fn call(&mut self) -> Option<Vec<String>> {
            if self.below(5) == 0 {
                return None;
            }
            let mut variables = Vec::new();
            for _ in 0..self.below(5) {
                let prefix = if self.below(2) == 0 { "v" } else { "w" };
                let variable = format!("{prefix}{}", self.below(8));
                if !variables.contains(&variable) {
                    variables.push(variable);
                }
            }
            Some(variables)
        }

        /// The variables of a call to a message that needs `needed`: exactly those, one fewer,
        /// one more, or one swapped for another, so that the message needs more variables than
        /// the call passes, or fewer, as often as the same.
        fn call_near(&mut self, needed: FastHashSet<String>) -> Vec<String> {
            let mut variables: Vec<String> = needed.into_iter().collect();
            variables.sort_unstable();
            let extra = |random: &mut Self, variables: &[String]| loop {
                let candidate = format!("v{}", random.below(10));
                if !variables.contains(&candidate) {
                    return candidate;
                }
            };
            match self.below(4) {
                0 => {}
                1 if !variables.is_empty() => {
                    let index = self.below(variables.len());
                    variables.remove(index);
                }
                2 if !variables.is_empty() => {
                    let index = self.below(variables.len());
                    variables[index] = extra(self, &variables);
                }
                _ => {
                    let added = extra(self, &variables);
                    variables.push(added);
                }
            }
            variables
        }
    }

    /// The graph gives what walking every key on its own gave: the same keys whose variables
    /// changed, the same messages in use, the same keys counted as replaced, and the same
    /// error, for the first key that reaches an unknown reference.
    #[test]
    fn test_resolve_stored_references_matches_the_walk_one_key_at_a_time() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        let (mut errors, mut mismatches, mut kept_by_reference) = (0, 0, 0);
        let (mut walked_needing_more, mut walked_needing_fewer) = (0, 0);
        let (mut walked_needing_others, mut walked_matching) = (0, 0);
        let (mut mismatches_both_ways, mut errors_after_a_direct_mismatch) = (0, 0);
        for round in 0..10_000 {
            let source = if round < 6000 {
                random.locale()
            } else {
                random.mixed_locale()
            };
            let (messages, terms) = stored_locale(&source);
            let mut names: Vec<&String> = messages.keys().collect();
            names.sort_unstable();

            // Each message is used where it is stored, moved to another file, kept by a marker
            // or an f-string, or not used at all.
            let mut code_keys: Vec<FluentKey> = Vec::new();
            let mut moved: Vec<String> = Vec::new();
            let mut kept_unnamed: Vec<(&String, Option<&KeyPattern>)> = Vec::new();
            for &name in &names {
                match random.below(7) {
                    0 => moved.push(name.clone()),
                    1 => kept_unnamed.push((name, None)),
                    2 => {}
                    _ => {
                        // Most calls pass close to what the message needs, when that is known.
                        let variables = match extract_kwargs(
                            &messages[name.as_str()],
                            &terms,
                            &messages,
                            &mut FastHashSet::default(),
                        ) {
                            Ok(needed) if random.below(4) != 0 => Some(random.call_near(needed)),
                            _ => random.call(),
                        };
                        let variables: Option<Vec<&str>> = variables
                            .as_ref()
                            .map(|variables| variables.iter().map(String::as_str).collect());
                        code_keys.push(code_key(name, variables.as_deref()));
                    }
                }
            }
            let same_path: Vec<(&String, &FluentKey, &FluentKey)> = code_keys
                .iter()
                .map(|code_key| (&code_key.key, code_key, &messages[code_key.key.as_str()]))
                .collect();
            let replaced: FastHashSet<&str> = moved.iter().map(String::as_str).collect();

            let mut replaced_one_by_one = replaced.clone();
            let one_by_one = resolve_stored_references_one_by_one(
                &same_path,
                &kept_unnamed,
                &messages,
                &terms,
                &mut replaced_one_by_one,
            );
            pattern_reads::take();
            let mut replaced_together = replaced.clone();
            let together = resolve_stored_references(
                &same_path,
                &kept_unnamed,
                &messages,
                &terms,
                &mut replaced_together,
            );
            let reads = pattern_reads::take();
            assert!(
                reads.values().all(|&count| count == 1),
                "a pattern read twice in:\n{source}"
            );

            match (one_by_one, together) {
                (Ok(one_by_one), Ok(together)) => {
                    let keys = |references: &StoredReferences| {
                        references
                            .kwargs_mismatches
                            .iter()
                            .map(|(key, _)| key.to_string())
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        keys(&together),
                        keys(&one_by_one),
                        "mismatches in:\n{source}"
                    );
                    let sorted = |set: &FastHashSet<String>| {
                        let mut names = set.iter().cloned().collect::<Vec<_>>();
                        names.sort_unstable();
                        names
                    };
                    assert_eq!(
                        sorted(&together.depend_keys),
                        sorted(&one_by_one.depend_keys),
                        "depend_keys in:\n{source}"
                    );
                    assert_eq!(
                        replaced_together, replaced_one_by_one,
                        "replaced in:\n{source}"
                    );
                    mismatches += usize::from(!one_by_one.kwargs_mismatches.is_empty());
                    // Keys compared directly and keys compared through the graph, in one list.
                    let direct = |(key, _): &(&String, &FluentKey)| {
                        simple_message_variables(&messages[key.as_str()]).is_some()
                    };
                    mismatches_both_ways += usize::from(
                        together.kwargs_mismatches.iter().any(direct)
                            && !together.kwargs_mismatches.iter().all(direct),
                    );
                    kept_by_reference += usize::from(one_by_one.depend_keys.iter().any(|key| {
                        messages.contains_key(key) && !replaced_one_by_one.contains(key.as_str())
                    }));
                    // How the walked messages compare with their calls.
                    for &(_, code_key, stored_key) in &same_path {
                        let Some(call) = code_args(code_key) else {
                            continue;
                        };
                        if simple_message_variables(stored_key).is_some() {
                            continue;
                        }
                        let needed = extract_kwargs(
                            stored_key,
                            &terms,
                            &messages,
                            &mut FastHashSet::default(),
                        )
                        .unwrap();
                        let outcome = if needed.len() > call.len() {
                            &mut walked_needing_more
                        } else if needed.len() < call.len() {
                            &mut walked_needing_fewer
                        } else if call.iter().all(|name| needed.contains(*name)) {
                            &mut walked_matching
                        } else {
                            &mut walked_needing_others
                        };
                        *outcome += 1;
                    }
                }
                (Err(one_by_one), Err(together)) => {
                    assert_eq!(
                        together.to_string(),
                        one_by_one.to_string(),
                        "error in:\n{source}"
                    );
                    errors += 1;
                    // The error comes although a key compared directly differs from its call.
                    errors_after_a_direct_mismatch +=
                        usize::from(same_path.iter().any(|&(_, code_key, stored_key)| {
                            simple_message_variables(stored_key).is_some_and(|stored_args| {
                                !same_variables(&stored_args, code_args(code_key).as_ref())
                            })
                        }));
                }
                (one_by_one, together) => panic!(
                    "one by one: {:?}, together: {:?}, in:\n{source}",
                    one_by_one.map(|references| references.depend_keys),
                    together.map(|references| references.depend_keys)
                ),
            }
        }
        // Every outcome is well represented, so none of them is compared only in theory.
        assert!(errors > 300, "{errors} errors");
        assert!(mismatches > 300, "{mismatches} locales with a mismatch");
        assert!(
            kept_by_reference > 300,
            "{kept_by_reference} locales keeping a reference"
        );
        assert!(
            mismatches_both_ways > 300,
            "{mismatches_both_ways} locales with mismatches found both ways"
        );
        assert!(
            errors_after_a_direct_mismatch > 300,
            "{errors_after_a_direct_mismatch} errors in a locale with a direct mismatch"
        );
        // The walked messages are compared with calls passing fewer variables than they need,
        // where the graph stops gathering them early, more, other and the same ones.
        for (outcome, count) in [
            ("more", walked_needing_more),
            ("fewer", walked_needing_fewer),
            ("other", walked_needing_others),
            ("the same", walked_matching),
        ] {
            assert!(
                count > 300,
                "{count} walked messages needing {outcome} variables"
            );
        }
    }

    /// The code uses every message of a chain in which each references the next. One at a time,
    /// the rest of the chain is read again for every key; here every pattern is read once,
    /// however long the chain.
    #[test]
    fn test_resolve_stored_references_reads_each_pattern_of_a_chain_once() {
        for length in [1_000, 10_000] {
            let mut source = String::new();
            for index in 0..length {
                source.push_str(&format!("k{index} = {{ k{} }}\n", index + 1));
            }
            // The end of the chain references its start from an attribute.
            source.push_str(&format!(
                "k{length} = End {{ $name }}\n    .title = {{ k0 }}\n"
            ));
            let (messages, terms) = stored_locale(&source);
            let code_keys: Vec<FluentKey> = (0..=length)
                .map(|index| code_key(&format!("k{index}"), Some(&["name"])))
                .collect();
            let same_path: Vec<(&String, &FluentKey, &FluentKey)> = code_keys
                .iter()
                .map(|code_key| (&code_key.key, code_key, &messages[code_key.key.as_str()]))
                .collect();

            pattern_reads::take();
            let resolved = resolve_stored_references(
                &same_path,
                &[],
                &messages,
                &terms,
                &mut FastHashSet::default(),
            )
            .unwrap();
            let reads = pattern_reads::take();

            // The value of every message and the one attribute, each read once.
            assert_eq!(reads.len(), length + 2);
            assert_eq!(reads.values().max(), Some(&1));
            assert!(resolved.kwargs_mismatches.is_empty());
            assert_eq!(resolved.depend_keys.len(), length + 1);
        }
    }

    /// Runs [`resolve_stored_references`] for `calls` (key, variables) against `messages`;
    /// returns the keys whose variables differ, the messages in use and how many (pattern,
    /// variable) pairs the graph took up.
    fn resolve_counting_pairs(
        messages: &FastHashMap<String, FluentKey>,
        terms: &FastHashMap<String, FluentKey>,
        calls: &[(String, Vec<String>)],
    ) -> (Vec<String>, FastHashSet<String>, usize) {
        let code_keys: Vec<FluentKey> = calls
            .iter()
            .map(|(key, variables)| {
                let variables: Vec<&str> = variables.iter().map(String::as_str).collect();
                code_key(key, Some(&variables))
            })
            .collect();
        let same_path: Vec<(&String, &FluentKey, &FluentKey)> = code_keys
            .iter()
            .map(|code_key| (&code_key.key, code_key, &messages[code_key.key.as_str()]))
            .collect();
        variable_pairs::take();
        let resolved = resolve_stored_references(
            &same_path,
            &[],
            messages,
            terms,
            &mut FastHashSet::default(),
        )
        .unwrap();
        let pairs = variable_pairs::take();
        let mismatches = resolved
            .kwargs_mismatches
            .iter()
            .map(|(key, _)| key.to_string())
            .collect();
        (mismatches, resolved.depend_keys, pairs)
    }

    /// `k_i = { $v_i } { k_(i+1) }`: `k_i` needs N + 1 − i variables, so the variables of every
    /// message of the chain together are the square of it. The graph gathers no more of them
    /// than the calls pass, plus one.
    #[test]
    fn test_resolve_stored_references_gathers_no_more_variables_than_the_calls_pass() {
        let chain = |length: usize| {
            let mut source = String::new();
            for index in 0..length {
                source.push_str(&format!(
                    "k{index} = {{ $v{index} }} {{ k{} }}\n",
                    index + 1
                ));
            }
            source.push_str(&format!("k{length} = {{ $v{length} }}\n"));
            stored_locale(&source)
        };
        let keys = |range: std::ops::RangeInclusive<usize>| {
            range.map(|index| format!("k{index}")).collect::<Vec<_>>()
        };

        for length in [1_000, 10_000] {
            let (messages, terms) = chain(length);

            // Every key without variables: every one of them differs.
            let calls: Vec<(String, Vec<String>)> = keys(0..=length)
                .into_iter()
                .map(|key| (key, Vec::new()))
                .collect();
            let (mismatches, depend_keys, pairs) =
                resolve_counting_pairs(&messages, &terms, &calls);
            assert_eq!(mismatches, keys(0..=length));
            assert_eq!(depend_keys, keys(1..=length).into_iter().collect());
            assert!(
                (length..=2 * (length + 1)).contains(&pairs),
                "{pairs} pairs for {length}"
            );

            // Only the start of the chain, without variables.
            let calls = vec![("k0".to_string(), Vec::new())];
            let (mismatches, depend_keys, pairs) =
                resolve_counting_pairs(&messages, &terms, &calls);
            assert_eq!(mismatches, ["k0"]);
            assert_eq!(depend_keys, keys(1..=length).into_iter().collect());
            assert!(
                (length..=2 * (length + 1)).contains(&pairs),
                "{pairs} pairs for {length}"
            );
        }

        // Every key with exactly the variables it needs. The calls themselves are the square of
        // the chain here, which at 10 000 messages would be fifty million arguments.
        for length in [100, 1_000] {
            let (messages, terms) = chain(length);
            let calls: Vec<(String, Vec<String>)> = (0..=length)
                .map(|index| {
                    let variables = (index..=length).map(|v| format!("v{v}")).collect();
                    (format!("k{index}"), variables)
                })
                .collect();
            let passed: usize = calls.iter().map(|(_, variables)| variables.len()).sum();
            let (mismatches, depend_keys, pairs) =
                resolve_counting_pairs(&messages, &terms, &calls);
            assert!(mismatches.is_empty(), "{mismatches:?}");
            assert_eq!(depend_keys, keys(1..=length).into_iter().collect());
            // Each message's set is gathered once, from its own variable and the set of the next.
            assert!(
                (passed - (length + 1)..=2 * (length + 1 + passed)).contains(&pairs),
                "{pairs} pairs for {length} and {passed} arguments"
            );
        }
    }

    /// A message of text and variables without attributes references nothing, so it is
    /// compared directly and never read into the graph.
    #[test]
    fn test_resolve_stored_references_does_not_read_simple_messages() {
        let (messages, terms) = stored_locale("a = A { $x }\nb = B\nc = { a } { $y }\n");
        let code_keys = [
            code_key("a", Some(&["x"])),
            code_key("b", Some(&["z"])),
            code_key("c", Some(&["x", "y"])),
        ];
        let same_path: Vec<(&String, &FluentKey, &FluentKey)> = code_keys
            .iter()
            .map(|code_key| (&code_key.key, code_key, &messages[code_key.key.as_str()]))
            .collect();

        for (uses, expected_reads) in [(2, 0), (3, 2)] {
            pattern_reads::take();
            let resolved = resolve_stored_references(
                &same_path[..uses],
                &[],
                &messages,
                &terms,
                &mut FastHashSet::default(),
            )
            .unwrap();
            let reads = pattern_reads::take();

            // `b` is called with a variable it does not use.
            let mismatches: Vec<&str> = resolved
                .kwargs_mismatches
                .iter()
                .map(|(key, _)| key.as_str())
                .collect();
            assert_eq!(mismatches, ["b"]);
            // With `c`, its value and that of `a`, which it references, are read; `b` never is.
            assert_eq!(reads.len(), expected_reads);
            let b = match messages["b"].entry.as_ref() {
                FluentEntry::Message(message) => message.value.as_ref().unwrap(),
                _ => unreachable!(),
            };
            assert!(!reads.contains_key(&std::ptr::from_ref(b).addr()));
        }
    }

    /// A locale of text and variables without attributes needs no graph: none is built, and
    /// nothing is kept for one. The first message that needs it brings it in.
    #[test]
    fn test_resolve_stored_references_builds_no_graph_for_simple_messages() {
        let (messages, terms) = stored_locale(
            "a = A { $x }\nb = B\nc = { $x } and { $y }\nd = D { $any }\n\
             e = { a }\nf = F\n    .title = { b }\n",
        );
        let code_keys = [
            code_key("a", Some(&["x"])),
            code_key("b", Some(&[])),
            code_key("c", Some(&["y", "x"])),
            code_key("d", None),
            code_key("b", Some(&["z"])),
            code_key("e", Some(&["x"])),
            code_key("f", Some(&[])),
        ];
        let uses = |indexes: &[usize]| -> Vec<(&String, &FluentKey, &FluentKey)> {
            indexes
                .iter()
                .map(|&index| &code_keys[index])
                .map(|code_key| (&code_key.key, code_key, &messages[code_key.key.as_str()]))
                .collect()
        };
        let resolve = |same_path: &[(&String, &FluentKey, &FluentKey)]| {
            graphs_built::take();
            let resolved = resolve_stored_references(
                same_path,
                &[],
                &messages,
                &terms,
                &mut FastHashSet::default(),
            )
            .unwrap();
            let mismatches: Vec<String> = resolved
                .kwargs_mismatches
                .iter()
                .map(|(key, _)| key.to_string())
                .collect();
            let mut depend_keys: Vec<String> = resolved.depend_keys.into_iter().collect();
            depend_keys.sort_unstable();
            (mismatches, depend_keys, graphs_built::take())
        };

        // Every call passes what its message needs, or `**kwargs`.
        let same_path = uses(&[0, 1, 2, 3]);
        let work = compare_simple_messages(&same_path, &messages, &terms);
        assert!(work.graph.is_none());
        assert_eq!(work.walked.capacity(), 0);
        assert_eq!(work.formatted.capacity(), 0);
        assert_eq!(work.differing.capacity(), 0);
        assert_eq!(work.referencing.capacity(), 0);
        assert_eq!(graphs_built::take(), 0);
        assert_eq!(resolve(&same_path), (vec![], vec![], 0));

        // A call that differs is all that is kept, and still without a graph.
        let same_path = uses(&[0, 4, 2]);
        let work = compare_simple_messages(&same_path, &messages, &terms);
        assert!(work.graph.is_none());
        assert_eq!(work.differing, [1]);
        assert!(work.walked.is_empty() && work.formatted.is_empty());
        assert!(work.referencing.is_empty());
        assert_eq!(resolve(&same_path), (vec!["b".to_string()], vec![], 0));

        // `e` references a message: one graph, for it alone.
        let same_path = uses(&[0, 4, 5, 2]);
        let work = compare_simple_messages(&same_path, &messages, &terms);
        assert!(work.graph.is_some());
        assert_eq!(work.walked.len(), 1);
        assert_eq!(work.walked[0].position, 2);
        assert_eq!(work.formatted.len(), 1);
        assert_eq!(work.differing, [1]);
        assert_eq!(work.referencing, ["e"]);
        assert_eq!(graphs_built::take(), 1);
        assert_eq!(
            resolve(&same_path),
            (vec!["b".to_string()], vec!["a".to_string()], 1)
        );

        // The value of `f` is text, so it is compared directly, but its attribute references
        // `b`: the graph is built only to find that.
        let same_path = uses(&[0, 6]);
        let work = compare_simple_messages(&same_path, &messages, &terms);
        assert!(work.graph.is_none());
        assert!(work.walked.is_empty() && work.differing.is_empty());
        assert_eq!(work.referencing, ["f"]);
        assert_eq!(resolve(&same_path), (vec![], vec!["b".to_string()], 1));
    }

    /// A chain of references as long as a large locale goes through `extract` without
    /// overflowing the stack, and changes nothing when the code calls every message right.
    #[test]
    fn test_extract_takes_a_chain_of_200_000_references() {
        const LENGTH: usize = 200_000;
        let mut code = String::new();
        let mut ftl = String::new();
        for index in 0..LENGTH {
            code.push_str(&format!("i18n.get(\"k{index}\", name=1)\n"));
            ftl.push_str(&format!("k{index} = {{ k{} }}\n", index + 1));
        }
        code.push_str(&format!("i18n.get(\"k{LENGTH}\", name=1)\n"));
        ftl.push_str(&format!("k{LENGTH} = End {{ $name }}\n"));

        assert_extract_leaves_unchanged(&code, &ftl);
    }
}
