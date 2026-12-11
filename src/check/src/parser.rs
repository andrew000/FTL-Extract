use crate::types::MessageEntry;
use anyhow::{Context, Result, bail};
use common::{FastHashMap, IgnoreMarker};
use common::{FtlSyntaxError, FtlWalk, ftl_files, parse_ftl, strip_bom};
use fluent_syntax::ast::{Entry, Expression, InlineExpression, Message, PatternElement, Resource};
use rayon::prelude::{IntoParallelIterator, IntoParallelRefIterator, ParallelIterator};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn discover_locales(locales_path: &Path) -> Result<Vec<String>> {
    let mut locales = fs::read_dir(locales_path)
        .with_context(|| format!("Failed to read locales path: {}", locales_path.display()))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|ft| ft.is_dir())
                .map(|_| entry.file_name().to_string_lossy().to_string())
        })
        .collect::<Vec<_>>();
    locales.sort();
    Ok(locales)
}

#[derive(Debug)]
pub struct CheckLocaleCache {
    locales_path: PathBuf,
    checked_locales: Vec<String>,
    loaded_locales: FastHashMap<String, Vec<CachedLocaleFile>>,
}

impl CachedLocaleFile {
    /// The messages of the file, in file order.
    pub(crate) fn messages(&self) -> &[MessageEntry] {
        &self.messages
    }
}

#[derive(Debug)]
pub(crate) struct CachedLocaleFile {
    pub(crate) path: PathBuf,
    pub(crate) relative_to_locale: PathBuf,
    pub(crate) relative_to_locales: PathBuf,
    pub(crate) entries: Vec<LocatedEntry>,
    pub(crate) syntax_errors: Vec<SyntaxParseError>,
    messages: Vec<MessageEntry>,
}

impl CheckLocaleCache {
    pub fn load(
        locales_path: &Path,
        requested_locales: &[String],
        extra_locales: &[String],
    ) -> Result<Self> {
        let available_locales = discover_locales(locales_path)?;
        let checked_locales = if requested_locales.is_empty() {
            available_locales.clone()
        } else {
            validate_locale_names(locales_path, &available_locales, requested_locales)?;
            requested_locales.to_vec()
        };

        let mut locales_to_load = checked_locales.clone();
        for locale in extra_locales {
            if !locales_to_load.iter().any(|loaded| loaded == locale) {
                locales_to_load.push(locale.clone());
            }
        }
        validate_locale_names(locales_path, &available_locales, &locales_to_load)?;

        let loaded_locales = load_locales(locales_path, &locales_to_load)?
            .into_iter()
            .collect::<FastHashMap<_, _>>();

        Ok(Self {
            locales_path: locales_path.to_path_buf(),
            checked_locales,
            loaded_locales,
        })
    }

    pub fn checked_locales(&self) -> &[String] {
        &self.checked_locales
    }

    pub(crate) fn locales_path(&self) -> &Path {
        &self.locales_path
    }

    pub(crate) fn files(&self, locale: &str) -> impl Iterator<Item = &CachedLocaleFile> {
        self.loaded_locales
            .get(locale)
            .into_iter()
            .flat_map(|files| files.iter())
    }

    /// The files of `locale`, for reading their messages without copying them; fails like
    /// [`Self::messages`] when one of them has syntax errors.
    pub(crate) fn message_files(&self, locale: &str) -> Result<Vec<&CachedLocaleFile>> {
        let files = self.files(locale).collect::<Vec<_>>();
        if let Some(file) = files.iter().find(|file| !file.syntax_errors.is_empty()) {
            bail!(
                "Failed to parse FTL file {}: {:?}",
                file.path.display(),
                file.syntax_errors
            );
        }
        Ok(files)
    }

    pub(crate) fn messages(&self, locale: &str) -> Result<Vec<MessageEntry>> {
        let mut messages = Vec::new();
        for file in self.files(locale) {
            if !file.syntax_errors.is_empty() {
                bail!(
                    "Failed to parse FTL file {}: {:?}",
                    file.path.display(),
                    file.syntax_errors
                );
            }
            messages.extend(file.messages.iter().cloned());
        }
        Ok(messages)
    }

    pub fn load_extra_locales(&mut self, extra_locales: &[String]) -> Result<()> {
        let locales_to_load = extra_locales
            .iter()
            .filter(|locale| !self.loaded_locales.contains_key(*locale))
            .cloned()
            .collect::<Vec<_>>();

        if locales_to_load.is_empty() {
            return Ok(());
        }

        let available_locales = discover_locales(&self.locales_path)?;
        validate_locale_names(&self.locales_path, &available_locales, &locales_to_load)?;

        self.loaded_locales
            .extend(load_locales(&self.locales_path, &locales_to_load)?);

        Ok(())
    }
}

/// Reads and parses the `.ftl` files of `locales`, the locales and the files of each in
/// parallel. An error is the first one in locale and file order, as when they were read one
/// after the other.
fn load_locales(
    locales_path: &Path,
    locales: &[String],
) -> Result<Vec<(String, Vec<CachedLocaleFile>)>> {
    locales
        .par_iter()
        .map(|locale| -> Result<(String, Vec<CachedLocaleFile>)> {
            let files = ftl_files_for_locale(locales_path, locale)?
                .into_par_iter()
                .map(|path| parse_cached_ftl_file(locales_path, locale, path))
                .collect::<Vec<_>>()
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
            Ok((locale.clone(), files))
        })
        .collect::<Vec<_>>()
        .into_iter()
        .collect()
}

fn validate_locale_names(
    locales_path: &Path,
    available_locales: &[String],
    locales: &[String],
) -> Result<()> {
    for locale in locales {
        if !available_locales.iter().any(|existing| existing == locale) {
            bail!(
                "Locale `{}` does not exist in `{}`",
                locale,
                locales_path.display()
            );
        }
    }
    Ok(())
}

fn parse_cached_ftl_file(
    locales_path: &Path,
    locale: &str,
    path: PathBuf,
) -> Result<CachedLocaleFile> {
    let locale_path = locales_path.join(locale);
    // Without the byte order mark some editors write: the grammar has none, and the lines of the
    // entries are counted in the same text the parser saw.
    let content = fs::read_to_string(&path)
        .map(strip_bom)
        .with_context(|| format!("Failed to read FTL file: {}", path.display()))?;
    // `parse_ftl` rather than the parser itself: nesting deep enough to overflow the stack is a
    // syntax error of the file, not the end of the process.
    let (resource, syntax_errors) = match parse_ftl(&content) {
        Ok(resource) => (resource, Vec::new()),
        Err((resource, errors)) => (
            resource,
            errors.into_iter().map(syntax_parse_error).collect(),
        ),
    };
    let entries = located_entries(content.as_str(), resource);
    let messages = message_entries_from_located_entries(&entries, &path, locale);
    let relative_to_locale = path
        .strip_prefix(&locale_path)
        .unwrap_or(&path)
        .to_path_buf();
    let relative_to_locales = path
        .strip_prefix(locales_path)
        .unwrap_or(&path)
        .to_path_buf();

    Ok(CachedLocaleFile {
        path,
        relative_to_locale,
        relative_to_locales,
        entries,
        syntax_errors,
        messages,
    })
}

pub(crate) fn ftl_files_for_locale(locales_path: &Path, locale: &str) -> Result<Vec<PathBuf>> {
    ftl_files(&locales_path.join(locale), FtlWalk::Filtered)
}

#[derive(Debug, Clone)]
pub(crate) struct LocatedEntry {
    pub(crate) entry: Entry<String>,
    pub(crate) line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyntaxParseError {
    pub(crate) line: Option<usize>,
    pub(crate) column: Option<usize>,
    pub(crate) message: String,
}

fn syntax_parse_error(error: FtlSyntaxError) -> SyntaxParseError {
    SyntaxParseError {
        line: Some(error.line),
        column: Some(error.column),
        message: error.message,
    }
}

fn message_entries_from_located_entries(
    entries: &[LocatedEntry],
    path: &Path,
    locale: &str,
) -> Vec<MessageEntry> {
    entries
        .iter()
        .filter_map(|located| {
            let Entry::Message(message) = &located.entry else {
                return None;
            };

            Some(MessageEntry {
                locale: locale.to_string(),
                file_path: path.to_path_buf(),
                key: message.id.name.clone(),
                value: extract_message_value(message),
                placeholder: placeholder_text(message),
                line: located.line,
                ignored: IgnoreMarker::parse(message.comment.as_ref()).unwrap_or_default(),
            })
        })
        .collect()
}

fn extract_message_value(message: &Message<String>) -> Option<String> {
    let pattern = message.value.as_ref()?;
    let mut buffer = String::new();
    for element in &pattern.elements {
        match element {
            PatternElement::TextElement { value } => {
                buffer.push_str(value);
            }
            PatternElement::Placeable { .. } => return None,
        }
    }
    Some(buffer.trim().to_string())
}

/// The message's text if it is still a placeholder: the key alone (`welcome = welcome`), or the
/// key followed by nothing but variables, as `ftl extract` writes it for a call with keyword
/// arguments (`welcome = welcome{ $name }`).
fn placeholder_text(message: &Message<String>) -> Option<String> {
    let (first, rest) = message.value.as_ref()?.elements.split_first()?;
    let PatternElement::TextElement { value } = first else {
        return None;
    };
    let key = message.id.name.as_str();
    if value.trim() != key {
        return None;
    }

    let mut text = key.to_string();
    for element in rest {
        let PatternElement::Placeable {
            expression: Expression::Inline(InlineExpression::VariableReference { id }),
        } = element
        else {
            return None;
        };
        let _ = write!(text, "{{ ${} }}", id.name);
    }
    Some(text)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Message,
    Term,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryStart {
    kind: EntryKind,
    key: String,
    line: usize,
}

fn located_entries(content: &str, resource: Resource<String>) -> Vec<LocatedEntry> {
    let starts = entry_starts(content);
    let mut next_start = 0;

    resource
        .body
        .into_iter()
        .map(|entry| {
            let line = match &entry {
                Entry::Message(message) => find_entry_line(
                    &starts,
                    &mut next_start,
                    EntryKind::Message,
                    &message.id.name,
                ),
                Entry::Term(term) => {
                    find_entry_line(&starts, &mut next_start, EntryKind::Term, &term.id.name)
                }
                _ => None,
            };

            LocatedEntry { entry, line }
        })
        .collect()
}

fn find_entry_line(
    starts: &[EntryStart],
    next_start: &mut usize,
    kind: EntryKind,
    key: &str,
) -> Option<usize> {
    let found = starts
        .iter()
        .enumerate()
        .skip(*next_start)
        .find(|(_, start)| start.kind == kind && start.key == key);

    if let Some((index, start)) = found {
        *next_start = index + 1;
        Some(start.line)
    } else {
        None
    }
}

fn entry_starts(content: &str) -> Vec<EntryStart> {
    content
        .lines()
        .enumerate()
        .filter_map(|(index, line)| entry_start(line).map(|entry| (index + 1, entry)))
        .map(|(line, (kind, key))| EntryStart { kind, key, line })
        .collect()
}

fn entry_start(line: &str) -> Option<(EntryKind, String)> {
    let line = line.trim_start();
    if line.is_empty() || line.starts_with('#') || line.starts_with('.') {
        return None;
    }

    if let Some(rest) = line.strip_prefix('-') {
        let (key, rest) = take_identifier(rest)?;
        if rest.trim_start().starts_with('=') {
            return Some((EntryKind::Term, key.to_string()));
        }
        return None;
    }

    let (key, rest) = take_identifier(line)?;
    if rest.trim_start().starts_with('=') {
        Some((EntryKind::Message, key.to_string()))
    } else {
        None
    }
}

fn take_identifier(value: &str) -> Option<(&str, &str)> {
    let mut chars = value.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }

    let mut end = first.len_utf8();
    for (index, ch) in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }

    Some((&value[..end], &value[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The one file of the locale `en` with this content, read as `check` reads it.
    fn parsed_file(content: &[u8]) -> CachedLocaleFile {
        let temp = TempDir::new().unwrap();
        let locale = temp.path().join("en");
        fs::create_dir_all(&locale).unwrap();
        let path = locale.join("_default.ftl");
        fs::write(&path, content).unwrap();
        parse_cached_ftl_file(temp.path(), "en", path).unwrap()
    }

    #[test]
    fn test_a_byte_order_mark_is_not_a_syntax_error() {
        let file = parsed_file("\u{feff}hello = Hello\nbye = Bye\n".as_bytes());

        assert_eq!(file.syntax_errors, Vec::new());
        let keys: Vec<_> = file
            .messages
            .iter()
            .map(|message| (message.key.as_str(), message.line))
            .collect();
        assert_eq!(keys, [("hello", Some(1)), ("bye", Some(2))]);
    }

    #[test]
    fn test_nesting_that_would_overflow_the_stack_is_a_syntax_error() {
        // 50 000 levels end the process inside the parser when it is given the file as it is.
        let depth = 50_000;
        let content = format!(
            "ok = Fine\ndeep = {}$x{}\n",
            "{ ".repeat(depth),
            " }".repeat(depth)
        );

        let file = parsed_file(content.as_bytes());

        assert_eq!(file.syntax_errors.len(), 1, "{:?}", file.syntax_errors);
        let error = &file.syntax_errors[0];
        assert_eq!(error.line, Some(2));
        assert!(error.message.contains("nested deeper"), "{error:?}");
    }

    #[test]
    fn test_entry_starts_use_real_source_lines() {
        let content = "# comment\n\nwelcome = Welcome\n    .title = Title\n-brand = Brand\n";

        let starts = entry_starts(content);

        assert_eq!(
            starts,
            vec![
                EntryStart {
                    kind: EntryKind::Message,
                    key: "welcome".to_string(),
                    line: 3,
                },
                EntryStart {
                    kind: EntryKind::Term,
                    key: "brand".to_string(),
                    line: 5,
                },
            ]
        );
    }
}
