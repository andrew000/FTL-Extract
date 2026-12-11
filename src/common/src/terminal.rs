//! Text from the project, made safe to print.
//!
//! File names and translations come from the repository `ftl` runs on, which may be someone
//! else's pull request. Printed as they are, an escape sequence in them could clear the screen,
//! recolor or hide what follows, or forge a line of output in a CI log.

use std::borrow::Cow;
use std::fmt::Write;

/// `text` with every control character written as `\u{…}`: the escape character, line breaks,
/// tabs, and the rest of C0 and C1. Use it for anything that has to stay on one line: a path,
/// the name of a locale, a key.
///
/// The characters that set the direction of text are written the same way. In a name they
/// have no business, and one of them can make a path or a key read as another: `a\u{202e}lft.b`
/// shows as `ab.tfl`. Letters of any script are left as they are.
pub fn terminal_safe(text: &str) -> Cow<'_, str> {
    escape(text, |c| c.is_control() || sets_text_direction(c))
}

/// As [`terminal_safe`], but line breaks and tabs stay, for text that is shown as a block, and
/// so do the characters that set the direction of text: a translation into Arabic or Hebrew
/// holds them for a reason.
pub fn terminal_safe_block(text: &str) -> Cow<'_, str> {
    escape(text, |c| c.is_control() && !matches!(c, '\n' | '\t'))
}

/// As [`terminal_safe`], but line breaks and tabs stay. For text of several lines that holds
/// no translation: a log message is the tool's own English with paths, keys and locale names in
/// it, and in those the characters that set the direction of text only make one name read as
/// another.
pub fn terminal_safe_lines(text: &str) -> Cow<'_, str> {
    escape(text, |c| {
        (c.is_control() && !matches!(c, '\n' | '\t')) || sets_text_direction(c)
    })
}

/// The Unicode characters that only change the direction text is shown in (`Bidi_Control`):
/// the Arabic letter mark, the left-to-right and right-to-left marks, and the embeddings,
/// overrides and isolates with the characters that end them.
fn sets_text_direction(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

fn escape(text: &str, unsafe_char: impl Fn(char) -> bool) -> Cow<'_, str> {
    let Some(first) = text.find(&unsafe_char) else {
        return Cow::Borrowed(text);
    };

    let mut escaped = String::with_capacity(text.len() + 8);
    escaped.push_str(&text[..first]);
    for c in text[first..].chars() {
        if unsafe_char(c) {
            let _ = write!(escaped, "\\u{{{:x}}}", c as u32);
        } else {
            escaped.push(c);
        }
    }
    Cow::Owned(escaped)
}

#[cfg(test)]
mod tests {
    use super::{terminal_safe, terminal_safe_block, terminal_safe_lines};
    use std::borrow::Cow;

    const SETS_TEXT_DIRECTION: [char; 12] = [
        '\u{61c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
        '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
    ];

    #[test]
    fn lines_escape_the_characters_that_set_the_direction_of_text() {
        assert_eq!(
            terminal_safe_lines("Failed to read a\u{202e}lft.b"),
            "Failed to read a\\u{202e}lft.b"
        );
        for c in SETS_TEXT_DIRECTION {
            let text = format!("key `menu{c}` in\n\tlocales/en");
            assert_eq!(
                terminal_safe_lines(&text),
                format!("key `menu\\u{{{:x}}}` in\n\tlocales/en", c as u32),
                "{:x}",
                c as u32
            );
            // A block keeps it.
            assert_eq!(terminal_safe_block(&text), text, "{:x}", c as u32);
        }
        // The characters next to them, and letters written right to left, stay.
        for text in [
            "menu\u{200b}\u{200c}\u{200d}\u{2029}\u{2065}\u{206a}.ftl",
            "locales/ar/قائمة.ftl",
            "עברית\nnext",
        ] {
            assert!(matches!(terminal_safe_lines(text), Cow::Borrowed(same) if same == text));
        }
    }

    #[test]
    fn lines_keep_line_breaks_and_tabs_and_escape_other_control_characters() {
        assert_eq!(
            terminal_safe_lines("one\n\ttwo\r\n\u{1b}[0m\u{9b}\u{200f}"),
            "one\n\ttwo\\u{d}\n\\u{1b}[0m\\u{9b}\\u{200f}"
        );
    }

    #[test]
    fn plain_text_is_borrowed() {
        for text in [
            "",
            "locales/en/menu.ftl",
            "Привіт, { $name }! 👋",
            // Letters that are written right to left, and a joiner inside a word.
            "locales/ar/قائمة.ftl",
            "עברית",
            "می\u{200c}خواهم",
        ] {
            assert!(matches!(terminal_safe(text), Cow::Borrowed(same) if same == text));
            assert!(matches!(terminal_safe_block(text), Cow::Borrowed(same) if same == text));
        }
    }

    #[test]
    fn characters_that_set_the_direction_of_text_are_escaped_in_a_line() {
        // `a` + right-to-left override + `lft.b` is shown as `ab.tfl`.
        assert_eq!(terminal_safe("a\u{202e}lft.b"), "a\\u{202e}lft.b");
        for c in [
            '\u{61c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let text = format!("menu{c}.ftl");
            assert_eq!(
                terminal_safe(&text),
                format!("menu\\u{{{:x}}}.ftl", c as u32),
                "{:x}",
                c as u32
            );
        }
        // The characters next to them are not: they join or split letters, not turn them.
        for c in [
            '\u{200b}', '\u{200c}', '\u{200d}', '\u{2029}', '\u{2065}', '\u{206a}',
        ] {
            let text = format!("menu{c}.ftl");
            assert_eq!(terminal_safe(&text), text, "{:x}", c as u32);
        }
    }

    #[test]
    fn a_block_keeps_the_characters_that_set_the_direction_of_text() {
        // A translation: a right-to-left mark after the punctuation, and an isolated name.
        for text in [
            "مرحبا!\u{200f}",
            "שלום \u{2068}{ $name }\u{2069}",
            "\u{202b}عربي\u{202c} and \u{61c}",
            "a\u{202e}b\u{202d}c\u{200e}",
        ] {
            assert!(matches!(terminal_safe_block(text), Cow::Borrowed(same) if same == text));
        }
        // Control characters next to them are still escaped.
        assert_eq!(
            terminal_safe_block("שלום\u{200f}\u{1b}[2J\nעולם"),
            "שלום\u{200f}\\u{1b}[2J\nעולם"
        );
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(terminal_safe("a\u{1b}[2Jb"), "a\\u{1b}[2Jb");
        assert_eq!(
            terminal_safe("line\r\nnext\t."),
            "line\\u{d}\\u{a}next\\u{9}."
        );
        assert_eq!(
            terminal_safe("\u{7}\u{7f}\u{9b}31m\0"),
            "\\u{7}\\u{7f}\\u{9b}31m\\u{0}"
        );
    }

    #[test]
    fn a_block_keeps_line_breaks_and_tabs() {
        assert_eq!(
            terminal_safe_block("one\n\ttwo\r\n\u{1b}[0m"),
            "one\n\ttwo\\u{d}\n\\u{1b}[0m"
        );
    }
}
