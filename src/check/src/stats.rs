//! How far each locale is translated, for `ftl stats`.

use crate::parser::{CachedLocaleFile, CheckLocaleCache};
use common::FastHashSet;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// The translation progress of one locale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleStats {
    pub locale: String,
    /// Messages the locale defines; a key defined twice in one file counts once.
    pub messages: usize,
    /// Messages that are still the placeholder `ftl extract` writes, as the `untranslated`
    /// check reports them.
    pub untranslated: usize,
    /// Messages of the reference locale that this one lacks in the same file, as `parity`
    /// matches them; `None` without a reference locale and for the reference itself.
    pub missing: Option<usize>,
    /// The share translated, in whole percent rounded down, so a locale only reaches 100 when
    /// nothing is left. With a reference locale, of the reference's messages (a translation
    /// with keys the reference lacks does not gain from them); otherwise of its own messages.
    /// A locale with nothing to translate is at 100.
    pub percent: u8,
}

/// The progress of every checked locale, in the cache's order. `reference` must be loaded.
pub fn locale_stats(cache: &CheckLocaleCache, reference: Option<&str>) -> Vec<LocaleStats> {
    let reference_files = reference.map(|reference| keys_by_file(cache.files(reference)));

    cache
        .checked_locales()
        .iter()
        .map(|locale| {
            let files = keys_by_file(cache.files(locale));
            let messages = files.values().map(|keys| keys.len()).sum();
            let untranslated = files
                .values()
                .flat_map(|keys| keys.values())
                .filter(|key| key.untranslated)
                .count();

            let compared = reference_files
                .as_ref()
                .filter(|_| reference != Some(locale.as_str()));
            let (missing, percent) = match compared {
                Some(reference_files) => {
                    let mut expected = 0;
                    let mut missing = 0;
                    let mut translated = 0;
                    for (path, reference_keys) in reference_files {
                        for (key, reference_key) in reference_keys {
                            if reference_key.ignores_parity {
                                continue;
                            }
                            expected += 1;
                            match files.get(path).and_then(|keys| keys.get(key)) {
                                None => missing += 1,
                                Some(own) if !own.untranslated => translated += 1,
                                Some(_) => {}
                            }
                        }
                    }
                    (Some(missing), percent(translated, expected))
                }
                None => (None, percent(messages - untranslated, messages)),
            };

            LocaleStats {
                locale: locale.clone(),
                messages,
                untranslated,
                missing,
                percent,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct KeyStats {
    untranslated: bool,
    ignores_parity: bool,
}

/// The messages of `files` by file and key; of a key defined twice in a file, the first.
fn keys_by_file<'a>(
    files: impl Iterator<Item = &'a CachedLocaleFile>,
) -> BTreeMap<&'a Path, BTreeMap<&'a str, KeyStats>> {
    let mut by_file: BTreeMap<&Path, BTreeMap<&str, KeyStats>> = BTreeMap::new();
    for file in files {
        let keys = by_file
            .entry(file.relative_to_locale.as_path())
            .or_default();
        let mut seen = FastHashSet::default();
        for message in file.messages() {
            if !seen.insert(message.key.as_str()) {
                continue;
            }
            keys.insert(
                message.key.as_str(),
                KeyStats {
                    untranslated: message.placeholder.is_some()
                        && !message.ignored.ignores("untranslated"),
                    ignores_parity: message.ignored.ignores("parity"),
                },
            );
        }
    }
    by_file
}

fn percent(done: usize, total: usize) -> u8 {
    if total == 0 {
        return 100;
    }
    // At most 100, since `done <= total`.
    (done * 100 / total) as u8
}

/// A table with a row per locale.
pub fn render_stats_terminal(stats: &[LocaleStats], reference: Option<&str>) -> String {
    let header = [
        "Locale",
        "Messages",
        "Untranslated",
        "Missing",
        "Translated",
    ];
    let rows = stats
        .iter()
        .map(|item| {
            // A locale is the name of a directory, which may hold anything a file name can.
            let name = common::terminal_safe(&item.locale);
            let locale = if reference == Some(item.locale.as_str()) {
                format!("{name} (reference)")
            } else {
                name.into_owned()
            };
            [
                locale,
                item.messages.to_string(),
                item.untranslated.to_string(),
                item.missing
                    .map_or("-".to_string(), |missing| missing.to_string()),
                format!("{}%", item.percent),
            ]
        })
        .collect::<Vec<_>>();

    let widths = (0..header.len())
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .chain([header[column].len()])
                .max()
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();

    let mut out = String::new();
    let lines = std::iter::once(header.map(str::to_string)).chain(rows);
    for row in lines {
        let mut line = String::new();
        for (column, cell) in row.iter().enumerate() {
            let width = widths[column];
            if column == 0 {
                let _ = write!(line, "{cell:<width$}");
            } else {
                let _ = write!(line, "  {cell:>width$}");
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.pop();
    out
}

/// `{"reference_locale": ..., "locales": {"uk": {...}}}`, the locales keyed by code.
pub fn render_stats_json(stats: &[LocaleStats], reference: Option<&str>) -> String {
    let locales = stats
        .iter()
        .map(|item| {
            (
                item.locale.clone(),
                serde_json::json!({
                    "messages": item.messages,
                    "untranslated": item.untranslated,
                    "missing": item.missing,
                    "percent": item.percent,
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::to_string_pretty(&serde_json::json!({
        "reference_locale": reference,
        "locales": locales,
    }))
    .expect("Failed to serialize stats")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{check_parity_with_cache, check_untranslated_with_cache};
    use std::fs;
    use tempfile::TempDir;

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

    /// `en` has 4 messages to translate (`brand` opts out of parity) in two files; `uk` has
    /// 2 translated, 1 placeholder and, by lacking `pages/main.ftl`, 1 missing message, plus
    /// 2 extra keys and a duplicate.
    fn fixture() -> (TempDir, CheckLocaleCache) {
        cache(&[
            (
                "en",
                "_default.ftl",
                "hello = Hello\nbye = Bye\nitems = Items\n# ftl-extract: ignore parity\nbrand = Brand\n",
            ),
            ("en", "pages/main.ftl", "title = Title\n"),
            (
                "uk",
                "_default.ftl",
                "hello = Привіт\nbye = Бувай\nitems = items\nextra = Зайве\n\
                 # ftl-extract: ignore untranslated\nok = ok\nhello = Дубль\n",
            ),
        ])
    }

    #[test]
    fn counts_and_percent_against_the_reference() {
        let (_temp, cache) = fixture();

        let stats = locale_stats(&cache, Some("en"));

        assert_eq!(
            stats,
            [
                LocaleStats {
                    locale: "en".into(),
                    messages: 5,
                    untranslated: 0,
                    missing: None,
                    percent: 100,
                },
                LocaleStats {
                    locale: "uk".into(),
                    messages: 5,
                    untranslated: 1,
                    missing: Some(1),
                    // `hello` and `bye` of the 4 reference messages; the extra keys do not count.
                    percent: 50,
                },
            ]
        );
    }

    #[test]
    fn counts_agree_with_the_checks() {
        let (_temp, cache) = fixture();
        let stats = locale_stats(&cache, Some("en"));
        let uk = &stats[1];

        let untranslated = check_untranslated_with_cache(&cache, &[])
            .unwrap()
            .untranslated
            .iter()
            .filter(|item| item.locale == "uk")
            .count();
        assert_eq!(uk.untranslated, untranslated);

        // Every message `uk` lacks is in `pages/main.ftl`, which it lacks as a whole: `parity`
        // reports the file once, stats count each of its messages.
        let parity = check_parity_with_cache(&cache, "en");
        let count = |text: &str| {
            parity
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.message.contains(text))
                .count()
        };
        assert_eq!(count("is missing in locale `uk`"), 0);
        assert_eq!(
            count("`pages/main.ftl` exists in reference locale `en` but not in locale `uk`"),
            1
        );
        assert_eq!(uk.missing, Some(1));
    }

    #[test]
    fn a_key_missing_from_a_shared_file_matches_parity() {
        let (_temp, cache) = cache(&[
            (
                "en",
                "_default.ftl",
                "hello = Hello\nbye = Bye\nitems = Items\n",
            ),
            ("uk", "_default.ftl", "hello = Привіт\n"),
        ]);

        let stats = locale_stats(&cache, Some("en"));

        let parity = check_parity_with_cache(&cache, "en")
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.message.contains("is missing in locale `uk`"))
            .count();
        assert_eq!(parity, 2);
        assert_eq!(stats[1].missing, Some(parity));
        assert_eq!(stats[1].percent, 33);
    }

    #[test]
    fn the_reference_counts_its_own_placeholders() {
        let (_temp, cache) = cache(&[
            ("en", "_default.ftl", "hello = hello\nbye = Bye\n"),
            ("uk", "_default.ftl", "hello = Привіт\nbye = Бувай\n"),
        ]);

        let stats = locale_stats(&cache, Some("en"));

        assert_eq!((stats[0].untranslated, stats[0].percent), (1, 50));
        // A translation is measured by its own messages, whatever the reference holds.
        assert_eq!(stats[1].percent, 100);
    }

    #[test]
    fn without_a_reference_each_locale_counts_its_own_messages() {
        let (_temp, cache) = fixture();

        let stats = locale_stats(&cache, None);

        assert_eq!(stats[1].missing, None);
        // 4 of the 5 messages of `uk` are not placeholders.
        assert_eq!(stats[1].percent, 80);
    }

    #[test]
    fn percent_rounds_down_and_an_empty_locale_is_complete() {
        assert_eq!(percent(1999, 2000), 99);
        assert_eq!(percent(0, 0), 100);
        assert_eq!(percent(0, 3), 0);
    }

    #[test]
    fn renders_a_table_and_json() {
        let (_temp, cache) = fixture();
        let stats = locale_stats(&cache, Some("en"));

        assert_eq!(
            render_stats_terminal(&stats, Some("en")),
            "Locale          Messages  Untranslated  Missing  Translated\n\
             en (reference)         5             0        -        100%\n\
             uk                     5             1        1         50%"
        );

        let json: serde_json::Value =
            serde_json::from_str(&render_stats_json(&stats, Some("en"))).unwrap();
        assert_eq!(json["reference_locale"], "en");
        assert_eq!(json["locales"]["uk"]["percent"], 50);
        assert_eq!(json["locales"]["uk"]["missing"], 1);
        assert_eq!(json["locales"]["en"]["missing"], serde_json::Value::Null);
    }
}
