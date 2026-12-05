use crate::parser::CheckLocaleCache;
use common::{
    FastHashMap, FastHashSet, FluentEntries, IgnoreMarker, VariableOptions, message_variables,
};
use fluent_syntax::ast::{Entry, Message, Term};
use std::path::Path;

#[derive(Debug, Clone)]
pub(super) struct LocaleMessage<'a> {
    pub(super) key: &'a str,
    pub(super) path: &'a Path,
    pub(super) line: Option<usize>,
    /// The message carries a `# ftl-extract: ignore kwargs` (or `ignore all`) marker.
    pub(super) ignores_kwargs: bool,
}

/// The messages and terms of one locale, borrowed from the parsed files.
#[derive(Debug)]
pub(super) struct LocaleMessages<'a> {
    pub(super) by_expected_path: FastHashMap<(&'a str, &'a Path), LocaleMessage<'a>>,
    messages: FastHashMap<&'a str, &'a Message<String>>,
    terms: FastHashMap<&'a str, &'a Term<String>>,
}

impl LocaleMessages<'_> {
    /// The variables the message `key` needs, with the shared rules of
    /// [`common::message_variables`], the same ones `ftl extract` uses. Unknown references are
    /// left to the `references` check. Worked out only for the messages the code calls.
    pub(super) fn message_kwargs(&self, key: &str) -> Option<FastHashSet<String>> {
        let options = VariableOptions {
            // `i18n.key()` renders only the value of `key`, so a variable used only in one of
            // its own attributes is never read by that call.
            include_own_attributes: false,
        };
        let message = self.messages.get(key)?;
        Some(message_variables(self, message, options).variables)
    }
}

impl FluentEntries for LocaleMessages<'_> {
    fn message(&self, id: &str) -> Option<&Message<String>> {
        self.messages.get(id).copied()
    }

    fn term(&self, id: &str) -> Option<&Term<String>> {
        self.terms.get(id).copied()
    }
}

pub(super) fn read_locale_messages_with_ast<'a>(
    cache: &'a CheckLocaleCache,
    locale: &str,
) -> LocaleMessages<'a> {
    let mut by_expected_path = FastHashMap::default();
    let mut messages = FastHashMap::default();
    let mut terms = FastHashMap::default();

    for file in cache.files(locale) {
        for located in &file.entries {
            match &located.entry {
                Entry::Message(message) => {
                    let key = message.id.name.as_str();
                    by_expected_path.insert(
                        (key, file.relative_to_locale.as_path()),
                        LocaleMessage {
                            key,
                            path: file.relative_to_locales.as_path(),
                            line: located.line,
                            ignores_kwargs: IgnoreMarker::parse(message.comment.as_ref())
                                .is_some_and(|marker| marker.ignores("kwargs")),
                        },
                    );
                    messages.insert(key, message);
                }
                Entry::Term(term) => {
                    terms.insert(term.id.name.as_str(), term);
                }
                _ => {}
            }
        }
    }

    LocaleMessages {
        by_expected_path,
        messages,
        terms,
    }
}
