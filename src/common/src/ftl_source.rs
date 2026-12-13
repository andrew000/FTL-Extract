//! Parsing of `.ftl` files that cannot overflow the stack.
//!
//! `fluent-syntax` parses placeables and call arguments by recursion, with no limit, so a file
//! with thousands of nested `{ { … } }` overflows the stack and aborts the process. Every `.ftl`
//! file therefore goes through [`parse_ftl`], which refuses such a file with a syntax error
//! before the parser sees it, and gives the parser enough stack for what it accepts.

use crate::line_column;
use fluent_syntax::ast::Resource;

/// Deepest nesting of placeables and call arguments [`parse_ftl`] accepts. Translations nest a
/// handful of levels; the stack of the parser, and of everything that walks its result, is
/// sized for this many.
pub const MAX_FTL_NESTING: usize = 100;

/// Stack the parser may need for [`MAX_FTL_NESTING`] levels in an unoptimized build, where one
/// level takes up to 11 KiB, with room to spare.
const PARSER_STACK_NEEDED: usize = 1792 * 1024;
/// Size of the stack the parser moves to when less than [`PARSER_STACK_NEEDED`] is left.
const PARSER_STACK: usize = 4 * 1024 * 1024;

/// A syntax error in an `.ftl` file. `line` and `column` are 1-based; the column counts
/// characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FtlSyntaxError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

/// Removes a leading byte order mark, which some editors on Windows write and the Fluent
/// grammar does not allow.
pub fn strip_bom(mut content: String) -> String {
    if content.starts_with('\u{feff}') {
        content.drain(..'\u{feff}'.len_utf8());
    }
    content
}

/// Parses the text of an `.ftl` file. On error also returns what could be parsed, as
/// `fluent_syntax::parser::parse` does; a file nested deeper than [`MAX_FTL_NESTING`] is not
/// parsed at all and comes back as an empty resource.
///
/// A leading byte order mark is skipped. Pass text that went through [`strip_bom`] when
/// offsets into it are needed afterwards.
pub fn parse_ftl(
    source: &str,
) -> Result<Resource<String>, (Resource<String>, Vec<FtlSyntaxError>)> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);

    if let Some(offset) = too_deep(source) {
        let (line, column) = line_column(source, offset);
        return Err((
            Resource { body: Vec::new() },
            vec![FtlSyntaxError {
                line,
                column,
                message: format!(
                    "Placeables and call arguments are nested deeper than {MAX_FTL_NESTING} levels"
                ),
            }],
        ));
    }

    stacker::maybe_grow(PARSER_STACK_NEEDED, PARSER_STACK, || {
        fluent_syntax::parser::parse(source.to_string()).map_err(|(resource, errors)| {
            let errors = errors
                .into_iter()
                .map(|error| {
                    let (line, column) = line_column(source, error.pos.start);
                    FtlSyntaxError {
                        line,
                        column,
                        message: error.kind.to_string(),
                    }
                })
                .collect();
            (resource, errors)
        })
    })
}

/// The offset of the `{` or `(` that takes the nesting of `source` past [`MAX_FTL_NESTING`], if
/// one does.
fn too_deep(source: &str) -> Option<usize> {
    // Every level is opened by one of these two bytes, so with no more of them than the limit
    // there is nothing to follow.
    memchr::memchr2_iter(b'{', b'(', source.as_bytes()).nth(MAX_FTL_NESTING)?;

    #[cfg(test)]
    scans::count();
    deepest_nesting(source, MAX_FTL_NESTING).err()
}

/// How many times [`too_deep`] went on to follow the nesting of a source on this thread.
#[cfg(test)]
mod scans {
    use std::cell::Cell;

    thread_local! {
        static SCANS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn count() {
        SCANS.set(SCANS.get() + 1);
    }

    /// The scans counted so far, which start again from nothing.
    pub(super) fn take() -> usize {
        SCANS.take()
    }
}

/// An open placeable.
struct Placeable {
    /// Call arguments open inside it.
    parens: usize,
    /// `->` was seen: what follows is variant text, not an expression.
    variants: bool,
}

/// How deep placeables and call arguments nest in `source`, or the offset of the `{` or `(`
/// that takes the nesting past `limit`.
///
/// The parser recurses once per open placeable and once per open call-argument list, so this
/// counts those without parsing. It must never count less than the parser would recurse; counting
/// more only happens in text that does not parse anyway:
///
/// - `{` opens a level, and so does `(` inside a placeable that has no `->` yet. The exception is
///   a string literal, which only starts where an expression may: again inside a placeable that
///   has no `->` yet. After `->` comes the text of the variants, where `"`, `(` and `)` are
///   plain characters and hide nothing.
/// - Up to its first error an entry is read exactly as the parser reads it. After an error the
///   parser unwinds and starts again at a line that begins an entry, and so does the count: at
///   `name =`, `-name =` or `#` in the first column. Inside a placeable such a line is itself an
///   error, so starting again there never drops levels the parser still holds.
fn deepest_nesting(source: &str, limit: usize) -> Result<usize, usize> {
    let bytes = source.as_bytes();
    let mut placeables: Vec<Placeable> = Vec::new();
    let mut parens = 0usize;
    let mut deepest = 0usize;
    let mut line_start = true;
    let mut index = 0;

    while index < bytes.len() {
        if line_start {
            line_start = false;
            if bytes[index] == b'#' {
                placeables.clear();
                parens = 0;
                index = memchr::memchr(b'\n', &bytes[index..])
                    .map_or(bytes.len(), |newline| index + newline);
                continue;
            }
            if starts_entry(&bytes[index..]) {
                placeables.clear();
                parens = 0;
            }
        }

        match bytes[index] {
            b'\n' => line_start = true,
            b'{' => {
                placeables.push(Placeable {
                    parens: 0,
                    variants: false,
                });
                deepest = deepest.max(placeables.len() + parens);
                if deepest > limit {
                    return Err(index);
                }
            }
            b'}' => {
                if let Some(placeable) = placeables.pop() {
                    parens -= placeable.parens;
                }
            }
            b'(' => {
                if let Some(placeable) = placeables.last_mut()
                    && !placeable.variants
                {
                    placeable.parens += 1;
                    parens += 1;
                    deepest = deepest.max(placeables.len() + parens);
                    if deepest > limit {
                        return Err(index);
                    }
                }
            }
            b')' => {
                if let Some(placeable) = placeables.last_mut()
                    && !placeable.variants
                    && placeable.parens > 0
                {
                    placeable.parens -= 1;
                    parens -= 1;
                }
            }
            b'-' if bytes.get(index + 1) == Some(&b'>') => {
                if let Some(placeable) = placeables.last_mut() {
                    placeable.variants = true;
                }
                index += 1;
            }
            b'"' if placeables
                .last()
                .is_some_and(|placeable| !placeable.variants) =>
            {
                index = string_literal_end(bytes, index + 1);
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    Ok(deepest)
}

/// Whether a line starts a message or a term: `name =` or `-name =`.
fn starts_entry(line: &[u8]) -> bool {
    let line = line.strip_prefix(b"-").unwrap_or(line);
    if !line.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    let mut rest = line
        .iter()
        .skip_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        .skip_while(|byte| **byte == b' ');
    rest.next() == Some(&b'=')
}

/// The offset after the string literal whose text starts at `index`: after its closing quote,
/// or at the line break or end of input that leaves it open.
fn string_literal_end(bytes: &[u8], mut index: usize) -> usize {
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'"' => return index + 1,
            b'\n' => return index,
            // An escape takes the next byte with it, `\"` above all.
            b'\\' if bytes.get(index + 1).is_some_and(|next| *next != b'\n') => index += 2,
            _ => index += 1,
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::{MAX_FTL_NESTING, deepest_nesting, parse_ftl, strip_bom};

    /// Enough to reach every branch of the generator many times and still run in a blink.
    const FUZZ_ROUNDS: usize = 20_000;
    use fluent_syntax::ast::{
        CallArguments, Entry, Expression, InlineExpression, Pattern, PatternElement,
    };

    fn nested_placeables(depth: usize) -> String {
        format!("msg = {}$x{}\n", "{ ".repeat(depth), " }".repeat(depth))
    }

    fn nested_calls(depth: usize) -> String {
        format!(
            "msg = {{ {}$x{} }}\n",
            "F(".repeat(depth),
            ")".repeat(depth)
        )
    }

    #[test]
    fn accepts_nesting_up_to_the_limit() {
        for source in [
            nested_placeables(MAX_FTL_NESTING),
            nested_calls(MAX_FTL_NESTING - 1),
        ] {
            let resource = parse_ftl(&source).unwrap_or_else(|(_, errors)| panic!("{errors:?}"));
            assert_eq!(resource.body.len(), 1);
        }
    }

    /// Nesting cannot go past the number of `{` and `(` in the file, so a file with no more of
    /// them than the limit is parsed without being followed first, and one more of them, at
    /// whatever depth, has it followed.
    #[test]
    fn follows_the_nesting_only_past_the_limit_of_opening_characters() {
        // One `{` each, or one `{` and one `(`; none inside another. The text is not ASCII.
        let flat = |openers: usize| {
            let mut source = String::from("# «дужки» тут не рахуються\nmsg = Привіт");
            for _ in 0..openers / 2 {
                source.push_str(" { NUMBER($x) }");
            }
            if openers % 2 == 1 {
                source.push_str(" { $x }");
            }
            source.push('\n');
            source
        };
        let opening = |source: &str| source.bytes().filter(|byte| b"{(".contains(byte)).count();

        for (source, scans) in [
            (flat(0), 0),
            (flat(MAX_FTL_NESTING - 1), 0),
            (flat(MAX_FTL_NESTING), 0),
            (flat(MAX_FTL_NESTING + 1), 1),
            (flat(10 * MAX_FTL_NESTING), 1),
            // As deep as allowed: exactly the limit of them.
            (nested_placeables(MAX_FTL_NESTING), 0),
            (nested_calls(MAX_FTL_NESTING - 1), 0),
        ] {
            super::scans::take();
            let resource = parse_ftl(&source).unwrap_or_else(|(_, errors)| panic!("{errors:?}"));
            assert_eq!(resource.body.len(), 1);
            assert_eq!(
                super::scans::take(),
                scans,
                "{} opening characters",
                opening(&source)
            );
            assert_eq!(scans == 1, opening(&source) > MAX_FTL_NESTING);
        }

        // One level too deep takes one opening character more than the limit.
        for source in [
            nested_placeables(MAX_FTL_NESTING + 1),
            nested_calls(MAX_FTL_NESTING),
        ] {
            super::scans::take();
            assert!(parse_ftl(&source).is_err());
            assert_eq!(super::scans::take(), 1);
            assert_eq!(opening(&source), MAX_FTL_NESTING + 1);
        }
    }

    #[test]
    fn refuses_deeper_nesting_without_parsing() {
        for source in [
            nested_placeables(MAX_FTL_NESTING + 1),
            nested_calls(MAX_FTL_NESTING),
            nested_placeables(200_000),
            nested_calls(200_000),
            format!("msg = {}", "{".repeat(200_000)),
            format!("msg = {{ {}", "F(".repeat(200_000)),
            format!("msg = { }", "{ $x ->\n *[a] ".repeat(50_000)),
        ] {
            let (resource, errors) = parse_ftl(&source).unwrap_err();
            assert!(resource.body.is_empty());
            assert_eq!(errors.len(), 1);
            assert!(errors[0].message.contains("nested deeper"), "{errors:?}");
        }
    }

    #[test]
    fn reports_where_the_nesting_goes_too_deep() {
        let source = format!("ok = fine\n{}", nested_placeables(MAX_FTL_NESTING + 1));
        let (_, errors) = parse_ftl(&source).unwrap_err();
        assert_eq!(errors[0].line, 2);
        // `msg = ` and 100 times `{ ` come first.
        assert_eq!(errors[0].column, 7 + 2 * MAX_FTL_NESTING);
    }

    #[test]
    fn nesting_is_counted_per_entry() {
        // Many entries, each shallow, and junk that never closes its braces.
        let mut source = String::new();
        for index in 0..1_000 {
            source.push_str(&format!("m{index} = {{ $a }} {{ F($b) }} {{\"{{\"}}\n"));
        }
        for index in 0..1_000 {
            source.push_str(&format!("j{index} = {{ {{ (\n"));
        }
        for index in 0..1_000 {
            source.push_str(&format!("# {{ {{\n-t{index} = {{ {{ \"x\n"));
        }
        assert_eq!(deepest_nesting(&source, MAX_FTL_NESTING), Ok(3));
    }

    #[test]
    fn braces_in_string_literals_and_text_are_not_levels() {
        let literal_braces = "{\"{\"} {\"}\"} ".repeat(500);
        let text_parens = "(( ".repeat(500);
        let escaped = "{ \"\\\"{\\\\\" } ".repeat(500);
        let source = format!(
            "a = {literal_braces}\nb = {text_parens}\nc = {escaped}\nd = {{ F(\"(((\", \"{{{{\") }}\n"
        );
        assert_eq!(deepest_nesting(&source, MAX_FTL_NESTING), Ok(2));
        let resource = parse_ftl(&source).unwrap_or_else(|(_, errors)| panic!("{errors:?}"));
        assert_eq!(resource.body.len(), 4);
    }

    #[test]
    fn a_quote_in_variant_text_does_not_hide_braces() {
        // The `"` is text here, so every `{` after it is a real placeable.
        let depth = MAX_FTL_NESTING + 1;
        let source = format!(
            "msg = {{ $x ->\n   *[a] 5\" {}$y{}\n}}\n",
            "{ ".repeat(depth),
            " }".repeat(depth)
        );
        assert!(deepest_nesting(&source, MAX_FTL_NESTING).is_err());
    }

    #[test]
    fn syntax_errors_carry_line_and_column() {
        let (resource, errors) = parse_ftl("ok = fine\nbroken = { $x\nnext = one\n").unwrap_err();
        assert_eq!(resource.body.len(), 3);
        assert_eq!((errors[0].line, errors[0].column), (3, 1));
        assert!(!errors[0].message.is_empty());
    }

    #[test]
    fn byte_order_mark_is_skipped() {
        let resource =
            parse_ftl("\u{feff}hello = Hello\n").unwrap_or_else(|(_, e)| panic!("{e:?}"));
        assert!(matches!(&resource.body[0], Entry::Message(message) if message.id.name == "hello"));

        assert_eq!(
            strip_bom("\u{feff}hello = Hello\n".to_string()),
            "hello = Hello\n"
        );
        assert_eq!(strip_bom("hello = Hello\n".to_string()), "hello = Hello\n");
        assert_eq!(strip_bom(String::new()), "");
    }

    /// Deepest chain of placeables and call arguments in what the parser built.
    fn pattern_depth(pattern: &Pattern<String>) -> usize {
        pattern
            .elements
            .iter()
            .map(|element| match element {
                PatternElement::Placeable { expression } => 1 + expression_depth(expression),
                PatternElement::TextElement { .. } => 0,
            })
            .max()
            .unwrap_or(0)
    }

    fn expression_depth(expression: &Expression<String>) -> usize {
        match expression {
            Expression::Inline(inline) => inline_depth(inline),
            Expression::Select { selector, variants } => variants
                .iter()
                .map(|variant| pattern_depth(&variant.value))
                .max()
                .unwrap_or(0)
                .max(inline_depth(selector)),
        }
    }

    fn arguments_depth(arguments: &CallArguments<String>) -> usize {
        1 + arguments
            .positional
            .iter()
            .chain(arguments.named.iter().map(|named| &named.value))
            .map(inline_depth)
            .max()
            .unwrap_or(0)
    }

    fn inline_depth(inline: &InlineExpression<String>) -> usize {
        match inline {
            InlineExpression::FunctionReference { arguments, .. } => arguments_depth(arguments),
            InlineExpression::TermReference { arguments, .. } => {
                arguments.as_ref().map_or(0, arguments_depth)
            }
            InlineExpression::Placeable { expression } => 1 + expression_depth(expression),
            _ => 0,
        }
    }

    fn resource_depth(source: &str) -> usize {
        let resource = match fluent_syntax::parser::parse(source.to_string()) {
            Ok(resource) | Err((resource, _)) => resource,
        };
        resource
            .body
            .iter()
            .flat_map(|entry| match entry {
                Entry::Message(message) => message
                    .value
                    .iter()
                    .chain(message.attributes.iter().map(|attribute| &attribute.value))
                    .map(pattern_depth)
                    .collect::<Vec<_>>(),
                Entry::Term(term) => std::iter::once(&term.value)
                    .chain(term.attributes.iter().map(|attribute| &attribute.value))
                    .map(pattern_depth)
                    .collect(),
                _ => Vec::new(),
            })
            .max()
            .unwrap_or(0)
    }

    /// A small deterministic generator, so the test needs no dependency and never flakes.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }

        fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
            options[self.below(options.len())]
        }
    }

    /// Text of a pattern: mostly valid, with the characters that could confuse the count.
    fn random_pattern(random: &mut Random, budget: usize, out: &mut String) {
        for _ in 0..random.below(4) {
            match random.below(3) {
                0 if budget > 0 => random_placeable(random, budget - 1, out),
                _ => out.push_str(random.pick(&[
                    "text ", "5\" ", "( ", ") ", "-> ", "\"", "a = b ", ": ", ", ", "\\",
                ])),
            }
        }
    }

    fn random_placeable(random: &mut Random, budget: usize, out: &mut String) {
        out.push_str(random.pick(&["{ ", "{", "{\n", "{\r\n    "]));
        random_inline(random, budget, out);
        if budget > 0 && random.below(4) == 0 {
            out.push_str(" ->\n");
            for key in ["    [a] ", "   *[b] "] {
                out.push_str(key);
                random_pattern(random, budget - 1, out);
                out.push('\n');
            }
        }
        out.push_str(random.pick(&[" }", "}", "\n}"]));
    }

    fn random_inline(random: &mut Random, budget: usize, out: &mut String) {
        match random.below(8) {
            0 if budget > 0 => random_placeable(random, budget - 1, out),
            1 | 2 if budget > 0 => {
                out.push_str(random.pick(&["F(", "-t(", "F(\n", "-t.a("]));
                for index in 0..random.below(3) {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    random_inline(random, budget - 1, out);
                }
                if random.below(3) == 0 {
                    out.push_str(", a: \")}\"");
                }
                out.push(')');
            }
            3 | 4 => out.push_str(random.pick(&[
                "\"{\"",
                "\"}\"",
                "\"(\"",
                "\")\"",
                "\"\\\"{\"",
                "\"->\"",
                "\"\\\\\"",
                "\"\"",
                "\"\\u0041{\"",
            ])),
            _ => out.push_str(random.pick(&["$x", "m", "m.a", "-t", "-1", "1"])),
        }
    }

    /// The count may never be lower than the nesting of what the parser accepts. Random entries
    /// are generated, half of them damaged by a stray token, parsed for real and compared with
    /// the count.
    #[test]
    fn the_count_never_falls_below_what_the_parser_accepts() {
        const STRAY: &[&str] = &[
            "{",
            "}",
            "(",
            ")",
            "\"",
            "\\",
            "->",
            "\n",
            "\nm = ",
            "\n-t = ",
            "\n# c\n",
            " = ",
            "[a]",
            "\n    .a = ",
            "\r\n",
            "\n}",
            "\n{",
        ];
        let mut random = Random(0x9E37_79B9_7F4A_7C15);

        for round in 0..FUZZ_ROUNDS {
            let mut source = String::new();
            for entry in 0..1 + random.below(3) {
                source.push_str(random.pick(&["m", "-t"]));
                source.push_str(&format!("{entry} = "));
                random_pattern(&mut random, 6, &mut source);
                if random.below(4) == 0 {
                    source.push_str("\n    .a = ");
                    random_pattern(&mut random, 6, &mut source);
                }
                source.push('\n');
            }
            if round % 2 == 1 {
                for _ in 0..1 + random.below(2) {
                    let mut at = random.below(source.len() + 1);
                    while !source.is_char_boundary(at) {
                        at -= 1;
                    }
                    source.insert_str(at, random.pick(STRAY));
                }
            }

            let counted = deepest_nesting(&source, usize::MAX).unwrap();
            let parsed = resource_depth(&source);
            assert!(
                counted >= parsed,
                "counted {counted} < parsed {parsed} in {source:?}"
            );
            // Undamaged text that parses is counted exactly.
            if round % 2 == 0 && fluent_syntax::parser::parse(source.clone()).is_ok() {
                assert_eq!(counted, parsed, "{source:?}");
            }
        }
    }

    /// For text that parses, the count is the nesting, not just a bound.
    #[test]
    fn the_count_is_exact_for_valid_text() {
        for source in [
            "m = text\n",
            "m = { $x }\n",
            "m = { F($x, a: 1) }\n",
            "m = { F(G(\"(\")) } {\"{\"} ((\n",
            "m = { $x ->\n    [a] { F({ $y }) } \"quoted {\"}\"}\" { $z }\n   *[b] ( { -t(a: \"}\") }\n }\n",
            "m =\n    { { { $x } } }\n    .a = { $y }\n-t = { F(-t(a: 1)) }\n",
        ] {
            fluent_syntax::parser::parse(source.to_string())
                .unwrap_or_else(|(_, errors)| panic!("{source:?} does not parse: {errors:?}"));
            assert_eq!(
                deepest_nesting(source, usize::MAX),
                Ok(resource_depth(source)),
                "{source:?}"
            );
        }
    }
}
