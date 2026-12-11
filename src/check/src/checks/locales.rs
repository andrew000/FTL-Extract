//! Checks that compare the `.ftl` files of the locales with each other, without the code:
//! `duplicates` within one locale, and `parity` and `variables` against a reference locale.

use crate::parser::{CachedLocaleFile, CheckLocaleCache};
use crate::types::{CheckResult, Diagnostic, DiagnosticKind, SourceLocation};
use common::{
    FastHashMap, FastHashSet, FluentEntries, IgnoreMarker, VariableOptions, variables_of_messages,
};
use fluent_syntax::ast::{Entry, Message, Term};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Messages and terms defined more than once in one locale, in one file or in several, as
/// `ftl extract` refuses them: Fluent keeps only one definition. Messages and terms are named
/// apart, so `brand` and `-brand` do not clash.
pub fn check_duplicates_with_cache(cache: &CheckLocaleCache) -> CheckResult {
    let mut diagnostics = Vec::new();
    for locale in cache.checked_locales() {
        // `name` or `-name`, to every definition by file and line.
        let mut definitions: BTreeMap<String, Vec<(&Path, Option<usize>)>> = BTreeMap::new();
        for file in cache.files(locale) {
            for located in &file.entries {
                let key = match &located.entry {
                    Entry::Message(message) => message.id.name.clone(),
                    Entry::Term(term) => format!("-{}", term.id.name),
                    _ => continue,
                };
                definitions
                    .entry(key)
                    .or_default()
                    .push((file.relative_to_locales.as_path(), located.line));
            }
        }

        for (key, mut places) in definitions {
            if places.len() < 2 {
                continue;
            }
            places.sort();
            let listed = places
                .iter()
                .map(|(path, line)| {
                    let path = slash_path(path);
                    line.map_or(path.clone(), |line| format!("{path}:{line}"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let (path, line) = places[1];
            diagnostics.push(diagnostic(
                DiagnosticKind::Duplicates,
                locale,
                Some(&key),
                location(path, line),
                format!("key `{key}` is defined more than once in locale `{locale}`: {listed}"),
            ));
        }
    }

    CheckResult {
        checked_kinds: vec![DiagnosticKind::Duplicates],
        diagnostics,
    }
}

/// Files and messages that one locale has and the reference locale does not, or the other
/// way round. Messages are compared together with the file they are in, as `ftl extract`
/// places them; a file missing as a whole is reported once instead of once per message.
pub fn check_parity_with_cache(cache: &CheckLocaleCache, reference: &str) -> CheckResult {
    let reference_files = files_by_path(cache, reference);
    let mut diagnostics = Vec::new();

    for locale in compared_locales(cache, reference) {
        let files = files_by_path(cache, locale);

        for (path, reference_file) in &reference_files {
            let Some(file) = files.get(path) else {
                diagnostics.push(diagnostic(
                    DiagnosticKind::Parity,
                    locale,
                    None,
                    location(&Path::new(locale).join(path), None),
                    format!(
                        "file `{}` exists in reference locale `{reference}` but not in locale `{locale}`",
                        slash_path(path)
                    ),
                ));
                continue;
            };
            let keys = message_keys(file);
            for message in reference_file.messages() {
                if keys.contains_key(message.key.as_str()) || message.ignored.ignores("parity") {
                    continue;
                }
                diagnostics.push(diagnostic(
                    DiagnosticKind::Parity,
                    locale,
                    Some(&message.key),
                    location(&file.relative_to_locales, None),
                    format!(
                        "key `{}` exists in reference locale `{reference}` but is missing in locale `{locale}`",
                        message.key
                    ),
                ));
            }
        }

        for (path, file) in &files {
            let Some(reference_file) = reference_files.get(path) else {
                diagnostics.push(diagnostic(
                    DiagnosticKind::Parity,
                    locale,
                    None,
                    location(&file.relative_to_locales, None),
                    format!(
                        "file `{}` exists in locale `{locale}` but not in reference locale `{reference}`",
                        slash_path(path)
                    ),
                ));
                continue;
            };
            let reference_keys = message_keys(reference_file);
            for message in file.messages() {
                if reference_keys.contains_key(message.key.as_str())
                    || message.ignored.ignores("parity")
                {
                    continue;
                }
                diagnostics.push(diagnostic(
                    DiagnosticKind::Parity,
                    locale,
                    Some(&message.key),
                    location(&file.relative_to_locales, message.line),
                    format!(
                        "key `{}` exists in locale `{locale}` but not in reference locale `{reference}`",
                        message.key
                    ),
                ));
            }
        }
    }

    CheckResult {
        checked_kinds: vec![DiagnosticKind::Parity],
        diagnostics,
    }
}

/// Messages whose variables differ from the same message, in the same file, of the reference
/// locale. Variables reached through `{ message }` and `{ -term }` references and those of
/// the message's attributes count, so a translation may move a variable into a referenced
/// term. Messages that only one of the two has are left to `parity`. An `ignore variables`
/// marker on the message in either locale skips it.
pub fn check_variables_with_cache(cache: &CheckLocaleCache, reference: &str) -> CheckResult {
    let options = VariableOptions {
        include_own_attributes: true,
    };
    let reference_entries = LocaleEntries::new(cache, reference);
    let reference_variables = locale_variables(cache, reference, &reference_entries, options);
    let reference_files = files_by_path(cache, reference);
    let mut diagnostics = Vec::new();

    for locale in compared_locales(cache, reference) {
        let entries = LocaleEntries::new(cache, locale);
        let locale_variables = locale_variables(cache, locale, &entries, options);
        for (path, file) in files_by_path(cache, locale) {
            let Some(reference_file) = reference_files.get(&path) else {
                continue;
            };
            let reference_messages = message_asts(reference_file);
            // A key defined twice is left to `duplicates`; its first definition is compared.
            let mut seen = common::FastHashSet::default();
            for located in &file.entries {
                let Entry::Message(message) = &located.entry else {
                    continue;
                };
                if !seen.insert(message.id.name.as_str()) {
                    continue;
                }
                let Some(reference_message) = reference_messages.get(message.id.name.as_str())
                else {
                    continue;
                };
                // A marker on either side opts the message out, so one on the reference covers
                // every translation of it.
                if [message, *reference_message].into_iter().any(|message| {
                    IgnoreMarker::parse(message.comment.as_ref())
                        .is_some_and(|marker| marker.ignores("variables"))
                }) {
                    continue;
                }

                let variables = &locale_variables[&std::ptr::from_ref(message)];
                let expected = &reference_variables[&std::ptr::from_ref(*reference_message)];
                if variables == expected {
                    continue;
                }
                let mut missing = expected
                    .iter()
                    .filter(|name| !variables.contains(*name))
                    .cloned()
                    .collect::<Vec<_>>();
                let mut extra = variables
                    .iter()
                    .filter(|name| !expected.contains(*name))
                    .cloned()
                    .collect::<Vec<_>>();
                missing.sort();
                extra.sort();

                let key = message.id.name.as_str();
                let mut item = diagnostic(
                    DiagnosticKind::Variables,
                    locale,
                    Some(key),
                    location(&file.relative_to_locales, located.line),
                    format!(
                        "key `{key}` in locale `{locale}` has other variables than in reference locale `{reference}`"
                    ),
                );
                item.missing_kwargs = missing;
                item.unused_kwargs = extra;
                diagnostics.push(item);
            }
        }
    }

    CheckResult {
        checked_kinds: vec![DiagnosticKind::Variables],
        diagnostics,
    }
}

/// The variables of every message of `locale`, by the message itself rather than by its key:
/// a key defined twice has two messages.
///
/// They are worked out together. One message at a time reads, for each of them, everything it
/// references, which for messages that reference one another in a chain is the square of the
/// locale.
fn locale_variables(
    cache: &CheckLocaleCache,
    locale: &str,
    entries: &LocaleEntries<'_>,
    options: VariableOptions,
) -> FastHashMap<*const Message<String>, FastHashSet<String>> {
    let messages: Vec<&Message<String>> = cache
        .files(locale)
        .flat_map(|file| &file.entries)
        .filter_map(|located| match &located.entry {
            Entry::Message(message) => Some(message),
            _ => None,
        })
        .collect();
    let variables = variables_of_messages(entries, messages.iter().copied(), options);
    messages
        .into_iter()
        .map(std::ptr::from_ref)
        .zip(variables)
        .collect()
}

/// The checked locales other than `reference`.
fn compared_locales<'a>(
    cache: &'a CheckLocaleCache,
    reference: &'a str,
) -> impl Iterator<Item = &'a String> {
    cache
        .checked_locales()
        .iter()
        .filter(move |locale| locale.as_str() != reference)
}

/// The files of `locale` by their path inside the locale, sorted.
fn files_by_path<'a>(
    cache: &'a CheckLocaleCache,
    locale: &str,
) -> BTreeMap<PathBuf, &'a CachedLocaleFile> {
    cache
        .files(locale)
        .map(|file| (file.relative_to_locale.clone(), file))
        .collect()
}

fn message_keys(file: &CachedLocaleFile) -> FastHashMap<&str, ()> {
    file.messages()
        .iter()
        .map(|message| (message.key.as_str(), ()))
        .collect()
}

/// The messages of `file` by key; of a key defined twice, the first definition.
fn message_asts(file: &CachedLocaleFile) -> FastHashMap<&str, &Message<String>> {
    let mut messages = FastHashMap::default();
    for located in &file.entries {
        if let Entry::Message(message) = &located.entry {
            messages.entry(message.id.name.as_str()).or_insert(message);
        }
    }
    messages
}

/// Every message and term of one locale, to follow references across its files; of a key
/// defined twice, the first definition.
struct LocaleEntries<'a> {
    messages: FastHashMap<&'a str, &'a Message<String>>,
    terms: FastHashMap<&'a str, &'a Term<String>>,
}

impl<'a> LocaleEntries<'a> {
    fn new(cache: &'a CheckLocaleCache, locale: &str) -> Self {
        let mut messages = FastHashMap::default();
        let mut terms = FastHashMap::default();
        for file in cache.files(locale) {
            for located in &file.entries {
                match &located.entry {
                    Entry::Message(message) => {
                        messages.entry(message.id.name.as_str()).or_insert(message);
                    }
                    Entry::Term(term) => {
                        terms.entry(term.id.name.as_str()).or_insert(term);
                    }
                    _ => {}
                }
            }
        }
        Self { messages, terms }
    }
}

impl FluentEntries for LocaleEntries<'_> {
    fn message(&self, id: &str) -> Option<&Message<String>> {
        self.messages.get(id).copied()
    }

    fn term(&self, id: &str) -> Option<&Term<String>> {
        self.terms.get(id).copied()
    }
}

fn location(path: &Path, line: Option<usize>) -> SourceLocation {
    SourceLocation {
        path: path.to_path_buf(),
        line,
        column: None,
    }
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn diagnostic(
    kind: DiagnosticKind,
    locale: &str,
    key: Option<&str>,
    ftl_location: SourceLocation,
    message: String,
) -> Diagnostic {
    Diagnostic {
        severity: kind.default_severity(),
        kind,
        locale: Some(locale.to_string()),
        key: key.map(str::to_string),
        ftl_location: Some(ftl_location),
        code_location: None,
        message,
        suggestions: Vec::new(),
        missing_kwargs: Vec::new(),
        unused_kwargs: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Locales `en` (the reference) and `uk` from `(locale, file, content)` triples.
    fn cache(files: &[(&str, &str, &str)]) -> (TempDir, CheckLocaleCache) {
        let temp = TempDir::new().unwrap();
        let locales = temp.path().join("locales");
        for (locale, file, content) in files {
            let path = locales.join(locale).join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let cache = CheckLocaleCache::load(&locales, &[], &[]).unwrap();
        (temp, cache)
    }

    fn summary(result: &CheckResult) -> Vec<(String, Option<String>, String)> {
        result
            .diagnostics
            .iter()
            .map(|diagnostic| {
                let location = diagnostic.ftl_location.as_ref().unwrap();
                (
                    diagnostic.locale.clone().unwrap(),
                    diagnostic.key.clone(),
                    location.to_string().replace('\\', "/"),
                )
            })
            .collect()
    }

    #[test]
    fn duplicates_across_files_and_within_one() {
        let (_temp, cache) = cache(&[
            (
                "en",
                "_default.ftl",
                "hello = Hello\nbrand = Brand\n-brand = Acme\n",
            ),
            ("uk", "_default.ftl", "hello = Привіт\nbye = Бувай\n"),
            ("uk", "pages/main.ftl", "hello = Ще раз\n"),
            ("uk", "pages/other.ftl", "bye = A\nbye = B\n"),
        ]);

        let result = check_duplicates_with_cache(&cache);

        // `brand` and `-brand` do not clash; each duplicate points at its second definition.
        assert_eq!(
            summary(&result),
            [
                (
                    "uk".into(),
                    Some("bye".into()),
                    "uk/pages/other.ftl:1".into()
                ),
                (
                    "uk".into(),
                    Some("hello".into()),
                    "uk/pages/main.ftl:1".into()
                ),
            ]
        );
        assert_eq!(
            result.diagnostics[0].message,
            "key `bye` is defined more than once in locale `uk`: uk/_default.ftl:2, \
             uk/pages/other.ftl:1, uk/pages/other.ftl:2"
        );
        assert!(
            result
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity == crate::types::Severity::Error)
        );
    }

    #[test]
    fn parity_reports_missing_and_extra_keys_and_files() {
        let (_temp, cache) = cache(&[
            (
                "en",
                "_default.ftl",
                "hello = Hello\nonly-en = Only\n# ftl-extract: ignore parity\nen-brand = Brand\n",
            ),
            ("en", "pages/main.ftl", "title = Title\n"),
            (
                "uk",
                "_default.ftl",
                "hello = Привіт\nonly-uk = Тільки\n# ftl-extract: ignore parity\nuk-note = Примітка\n",
            ),
            ("uk", "extra.ftl", "x = X\n"),
        ]);

        let result = check_parity_with_cache(&cache, "en");

        assert_eq!(
            summary(&result),
            [
                (
                    "uk".into(),
                    Some("only-en".into()),
                    "uk/_default.ftl".into()
                ),
                ("uk".into(), None, "uk/pages/main.ftl".into()),
                (
                    "uk".into(),
                    Some("only-uk".into()),
                    "uk/_default.ftl:2".into()
                ),
                ("uk".into(), None, "uk/extra.ftl".into()),
            ]
        );
        assert!(
            result
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.severity == crate::types::Severity::Warn)
        );
    }

    #[test]
    fn parity_compares_nothing_with_the_reference_alone() {
        let (_temp, cache) = cache(&[("en", "_default.ftl", "hello = Hello\n")]);

        assert!(check_parity_with_cache(&cache, "en").diagnostics.is_empty());
        assert!(
            check_variables_with_cache(&cache, "en")
                .diagnostics
                .is_empty()
        );
    }

    #[test]
    fn variables_differ_from_the_reference() {
        let (_temp, cache) = cache(&[
            (
                "en",
                "_default.ftl",
                "hello = Hello, { $name }!\n\
                 items = { $count ->\n    [one] One item\n   *[other] { $count } items\n}\n\
                 about = About { -brand }\n\
                 -brand = { $company }\n\
                 attr = Text\n    .title = { $who }\n\
                 same = { $a } { $b }\n\
                 ignored = { $z }\n\
                 # ftl-extract: ignore variables\n\
                 ignored-in-reference = { $p }\n\
                 only-en = { $x }\n",
            ),
            (
                "uk",
                "_default.ftl",
                "hello = Привіт!\n\
                 items = { $count } штук { $extra }\n\
                 about = Про { -brand }\n\
                 -brand = { $company }\n\
                 attr = Текст\n    .title = { $who }\n\
                 same = { $b } { $a }\n\
                 # ftl-extract: ignore variables\n\
                 ignored = { $y }\n\
                 ignored-in-reference = { $q }\n",
            ),
        ]);

        let result = check_variables_with_cache(&cache, "en");

        assert_eq!(
            summary(&result),
            [
                (
                    "uk".into(),
                    Some("hello".into()),
                    "uk/_default.ftl:1".into()
                ),
                (
                    "uk".into(),
                    Some("items".into()),
                    "uk/_default.ftl:2".into()
                ),
            ]
        );
        assert_eq!(result.diagnostics[0].missing_kwargs, ["name"]);
        assert!(result.diagnostics[0].unused_kwargs.is_empty());
        assert!(result.diagnostics[1].missing_kwargs.is_empty());
        assert_eq!(result.diagnostics[1].unused_kwargs, ["extra"]);
    }

    #[test]
    fn variables_of_a_key_defined_twice_are_those_of_its_first_definition() {
        let (_temp, cache) = cache(&[
            ("en", "_default.ftl", "hello = { $a }\nuse = { hello }\n"),
            (
                "uk",
                "_default.ftl",
                "hello = { $a }\nhello = { $b }\nuse = { hello }\n",
            ),
        ]);

        assert!(
            check_variables_with_cache(&cache, "en")
                .diagnostics
                .is_empty()
        );
    }

    /// Each message references the next one, so each needs the variable of the last. Working
    /// them out one message at a time reads the rest of the chain for every message.
    #[test]
    fn variables_of_a_long_chain_of_references_take_no_longer_than_the_chain() {
        const LENGTH: usize = 50_000;
        let chain = |variable: &str| {
            let mut content: String = (0..LENGTH)
                .map(|index| format!("k{index} = {{ k{} }}\n", index + 1))
                .collect();
            content.push_str(&format!("k{LENGTH} = {{ ${variable} }}\n"));
            content
        };
        let (_temp, cache) = cache(&[
            ("en", "_default.ftl", &chain("name")),
            ("uk", "_default.ftl", &chain("user")),
        ]);

        let result = check_variables_with_cache(&cache, "en");

        assert_eq!(result.diagnostics.len(), LENGTH + 1);
        assert!(result.diagnostics.iter().all(|diagnostic| {
            diagnostic.missing_kwargs == ["name"] && diagnostic.unused_kwargs == ["user"]
        }));
    }
}
