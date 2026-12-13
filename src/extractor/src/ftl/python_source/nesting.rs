//! The ceiling on how deep a Python source may nest before it is parsed.
//!
//! `ruff_python_parser` spends time on nested f-strings that grows with the square of their
//! depth. When it parses for Python 3.11, its default, every replacement field `{…}` is checked
//! for syntax that 3.11 does not allow, and the check scans the whole text and every token of the
//! field, which includes every field nested in it (`parse_interpolated_element` and
//! `TokenSource::in_range` in `ruff_python_parser` 0.0.23). Its lexer does constant work per
//! token, so the cost is the parser's alone. A file is therefore refused before the parser runs
//! when its brackets, the braces of replacement fields among them, nest deeper than
//! [`MAX_PYTHON_NESTING`]. The parser is also told to parse for a later Python, which skips that
//! check (see `parse_options`); the ceiling does not rely on it.
//!
//! The depth is the one the lexer of `ruff_python_parser` keeps: `(`, `[` and `{` open a level,
//! `)`, `]` and `}` close one, and a bracket inside a string, a bytes literal or a comment is not
//! a bracket at all. To tell code from text the same way, [`Scan`] follows that lexer step by
//! step, but only as far as it decides where strings, comments and replacement fields begin
//! and end: identifiers and numbers are read only so far as a string prefix after them depends on
//! it. The test below lexes random sources with both and compares every bracket they find.
//!
//! The parser reads the tokens of that lexer as they are, with one exception: when it recovers
//! from a syntax error, it can make the lexer read a stretch again in another way (`re_lex_*` in
//! `ruff_python_parser`). In a replacement field that does not parse, that can turn what the
//! lexer took for a string into code. So the count is exact for every source the parser reads
//! without an error, and a source it is not exact for is reported as one that does not parse;
//! for such a source it is the version the parser targets that keeps the check above from
//! running.

use unicode_ident::{is_xid_continue, is_xid_start};

/// Deepest nesting of brackets a Python source may have to be parsed.
///
/// CPython refuses more than 200 nested brackets (`MAXLEVEL` of its tokenizer) and more than 150
/// nested f-strings (`MAXFSTRINGLEVEL`), so code that runs never comes near this; five times the
/// bracket limit leaves room for generated code that only ever gets parsed by tools. Each nested
/// f-string needs a replacement field to sit in, so it adds at least one level. At this depth
/// the square in the parser is still a millionth of what it is at the depth of a few hundred
/// kilobytes of nested f-strings.
pub(crate) const MAX_PYTHON_NESTING: usize = 1_000;

/// The offset of the bracket that takes `source` past [`MAX_PYTHON_NESTING`], if one does.
pub(crate) fn too_deep(source: &str) -> Option<usize> {
    // Every level is opened by one of these bytes, so with no more of them than the ceiling
    // there is nothing to follow.
    memchr::memchr3_iter(b'(', b'[', b'{', source.as_bytes()).nth(MAX_PYTHON_NESTING)?;

    #[cfg(test)]
    scans::count();
    let mut scan = Scan::new(source);
    while let Some(offset) = scan.next_bracket() {
        if scan.nesting > MAX_PYTHON_NESTING {
            return Some(offset);
        }
    }
    None
}

/// How many times [`too_deep`] went on to scan a source on this thread.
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

/// An f-string or t-string that is open, as `InterpolatedStringContext` of the lexer keeps it.
struct InterpolatedString {
    quote: u8,
    triple: bool,
    raw: bool,
    /// The nesting when the string started.
    nesting: usize,
    /// How many format specs are open in it: `{a:{b:…}}`.
    format_spec_depth: usize,
}

impl InterpolatedString {
    fn open_brackets(&self, nesting: usize) -> usize {
        nesting.saturating_sub(self.nesting)
    }

    /// Between the braces of a replacement field, where code is.
    fn in_interpolation(&self, nesting: usize) -> bool {
        self.open_brackets(nesting) > self.format_spec_depth
    }

    fn in_format_spec(&self, nesting: usize) -> bool {
        self.format_spec_depth > 0 && !self.in_interpolation(nesting)
    }

    /// At a `:`: a format spec starts when it is at the level of the field's own brace.
    fn try_start_format_spec(&mut self, nesting: usize) -> bool {
        if self
            .open_brackets(nesting)
            .saturating_sub(self.format_spec_depth)
            == 1
        {
            self.format_spec_depth += 1;
            true
        } else {
            false
        }
    }

    fn try_end_format_spec(&mut self, nesting: usize) {
        if self.in_format_spec(nesting) {
            self.format_spec_depth = self.format_spec_depth.saturating_sub(1);
        }
    }
}

/// What a string prefix such as `rb` or `F` makes of the string after it.
struct Prefix {
    interpolated: bool,
    raw: bool,
}

/// `single_char_prefix` of the lexer.
fn single_char_prefix(byte: u8) -> Option<Prefix> {
    let (interpolated, raw) = match byte {
        b'f' | b'F' | b't' | b'T' => (true, false),
        b'u' | b'U' | b'b' | b'B' => (false, false),
        b'r' | b'R' => (false, true),
        _ => return None,
    };
    Some(Prefix { interpolated, raw })
}

/// `try_double_char_prefix` of the lexer: `r` or `R` with one of `f`, `t` or `b`, in any case
/// and either order.
fn double_char_prefix(first: u8, second: u8) -> Option<Prefix> {
    let other = match (first, second) {
        (b'r' | b'R', other) | (other, b'r' | b'R') => other,
        _ => return None,
    };
    match other {
        b'f' | b'F' | b't' | b'T' => Some(Prefix {
            interpolated: true,
            raw: true,
        }),
        b'b' | b'B' => Some(Prefix {
            interpolated: false,
            raw: true,
        }),
        _ => None,
    }
}

fn is_ascii_identifier_continuation(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// A walk over a Python source that finds the brackets the lexer of `ruff_python_parser` finds.
/// It only ever moves forward.
struct Scan<'a> {
    source: &'a str,
    bytes: &'a [u8],
    position: usize,
    /// Open brackets, as the lexer counts them.
    nesting: usize,
    strings: Vec<InterpolatedString>,
}

impl<'a> Scan<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            position: 0,
            nesting: 0,
            strings: Vec::new(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn rest(&self) -> &'a [u8] {
        &self.bytes[self.position..]
    }

    fn eat(&mut self, byte: u8) -> bool {
        let eaten = self.peek() == Some(byte);
        self.position += usize::from(eaten);
        eaten
    }

    /// The character at `offset`, unless the source ends there or it is not the start of one.
    fn char_at(&self, offset: usize) -> Option<char> {
        self.source.get(offset..)?.chars().next()
    }

    /// Moves past the next bracket token, `(`, `)`, `[`, `]`, `{` or `}`, and returns its offset;
    /// [`Self::nesting`] already counts it. `None` at the end of the source.
    fn next_bracket(&mut self) -> Option<usize> {
        loop {
            // `lex_token`: text of an f-string comes first, outside of its replacement fields.
            if self
                .strings
                .last()
                .is_some_and(|string| !string.in_interpolation(self.nesting))
                && self.interpolated_string_text()
            {
                continue;
            }

            let start = self.position;
            let byte = self.peek()?;
            self.position += 1;
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.identifier(byte),
                b'0'..=b'9' => self.number(byte),
                b'#' => {
                    self.position = memchr::memchr2(b'\n', b'\r', self.rest())
                        .map_or(self.bytes.len(), |end| self.position + end);
                }
                b'\'' | b'"' => self.string(byte),
                b'.' => {
                    if self.peek().is_some_and(|next| next.is_ascii_digit()) {
                        self.decimal(b'.');
                    } else if self.rest().starts_with(b"..") {
                        self.position += 2;
                    }
                }
                b'(' | b'[' | b'{' => {
                    self.nesting += 1;
                    return Some(start);
                }
                b')' | b']' => {
                    self.nesting = self.nesting.saturating_sub(1);
                    return Some(start);
                }
                b'}' => {
                    if let Some(string) = self.strings.last_mut() {
                        if string.nesting == self.nesting {
                            // A single `}` in the text of an f-string: an error, not a bracket.
                            continue;
                        }
                        string.try_end_format_spec(self.nesting);
                    }
                    self.nesting = self.nesting.saturating_sub(1);
                    return Some(start);
                }
                b':' => {
                    let nesting = self.nesting;
                    if !self
                        .strings
                        .last_mut()
                        .is_some_and(|string| string.try_start_format_spec(nesting))
                    {
                        self.eat(b'=');
                    }
                }
                b'\n' | b'\r' => {
                    if byte == b'\r' {
                        self.eat(b'\n');
                    }
                    // Code that follows a line break inside an f-string is in a replacement
                    // field, so the nesting is not 0 and the lexer makes it this call.
                    let nesting = self.nesting;
                    if let Some(string) = self.strings.last_mut() {
                        string.try_end_format_spec(nesting);
                    }
                }
                // A line continuation takes its line break, `\r\n`, `\r` or `\n`, with it.
                b'\\' => {
                    self.eat(b'\r');
                    self.eat(b'\n');
                }
                0x80.. => {
                    if let Some(char) = self.char_at(start) {
                        self.position = start + char.len_utf8();
                        if is_xid_start(char) {
                            self.unicode_identifier();
                        }
                    }
                }
                // Operators, whitespace and characters that are errors: none of them is part of
                // a string, a comment or a bracket, and none takes one with it.
                _ => {}
            }
        }
    }

    /// `lex_identifier`: an identifier, or the prefix of a string, starting with the ASCII
    /// `first` just passed.
    fn identifier(&mut self, first: u8) {
        let run = self
            .rest()
            .iter()
            .take_while(|byte| is_ascii_identifier_continuation(**byte))
            .count();
        let after = self.position + run;
        match self.bytes.get(after) {
            Some(&quote @ (b'\'' | b'"')) if run <= 1 => {
                let prefix = if run == 0 {
                    single_char_prefix(first)
                } else {
                    double_char_prefix(first, self.bytes[self.position])
                };
                if let Some(prefix) = prefix {
                    self.position = after + 1;
                    if prefix.interpolated {
                        self.interpolated_string_start(quote, prefix.raw);
                    } else {
                        self.string(quote);
                    }
                    return;
                }
            }
            Some(&byte) if !byte.is_ascii() => {
                self.position = after;
                if let Some(char) = self.char_at(after)
                    && is_xid_continue(char)
                {
                    self.position += char.len_utf8();
                    self.unicode_identifier();
                }
                return;
            }
            _ => {}
        }
        self.position = after;
    }

    /// `lex_unicode_identifier`: the rest of an identifier that has a non-ASCII character.
    fn unicode_identifier(&mut self) {
        while let Some(byte) = self.peek() {
            if is_ascii_identifier_continuation(byte) {
                self.position += 1;
            } else if !byte.is_ascii()
                && let Some(char) = self.char_at(self.position)
                && is_xid_continue(char)
            {
                self.position += char.len_utf8();
            } else {
                break;
            }
        }
    }

    /// `lex_number`, for the ASCII digit `first` just passed.
    fn number(&mut self, first: u8) {
        if first == b'0' {
            let radix: Option<fn(u8) -> bool> = match self.peek() {
                Some(b'x' | b'X') => Some(|byte| byte.is_ascii_hexdigit()),
                Some(b'o' | b'O') => Some(|byte| matches!(byte, b'0'..=b'7')),
                Some(b'b' | b'B') => Some(|byte| matches!(byte, b'0' | b'1')),
                _ => None,
            };
            if let Some(is_digit) = radix {
                self.position += 1;
                self.digits(is_digit);
                return;
            }
        }
        self.decimal(first);
    }

    /// `lex_decimal_number`, for the digit or `.` just passed.
    fn decimal(&mut self, first: u8) {
        let is_digit = |byte: u8| byte.is_ascii_digit();
        if first != b'.' {
            self.digits(is_digit);
        }
        if first == b'.' || self.eat(b'.') {
            if self.eat(b'_') {
                return;
            }
            self.digits(is_digit);
        }
        if let [b'e' | b'E', b'0'..=b'9', ..] | [b'e' | b'E', b'-' | b'+', b'0'..=b'9', ..] =
            self.rest()
        {
            self.position += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            self.digits(is_digit);
        }
        if !self.eat(b'j') {
            self.eat(b'J');
        }
    }

    /// `radix_run`: digits, with single underscores between them.
    fn digits(&mut self, is_digit: fn(u8) -> bool) {
        while let Some(byte) = self.peek() {
            let underscore_before_digit = byte == b'_'
                && self
                    .bytes
                    .get(self.position + 1)
                    .is_some_and(|next| is_digit(*next));
            if is_digit(byte) || underscore_before_digit {
                self.position += 1;
            } else {
                break;
            }
        }
    }

    /// `lex_string`: a string or bytes literal whose opening `quote` was just passed. It ends after
    /// its closing quote, before the line break that leaves a single-quoted one open, or at the end
    /// of the source.
    fn string(&mut self, quote: u8) {
        if self.rest().starts_with(&[quote, quote]) {
            self.position += 2;
            loop {
                let Some(found) = memchr::memchr(quote, self.rest()) else {
                    self.position = self.bytes.len();
                    return;
                };
                let escaped = self.escaped(found);
                self.position += found + 1;
                if !escaped && self.rest().starts_with(&[quote, quote]) {
                    self.position += 2;
                    return;
                }
            }
        }
        loop {
            let Some(found) = memchr::memchr3(quote, b'\r', b'\n', self.rest()) else {
                self.position = self.bytes.len();
                return;
            };
            let escaped = self.escaped(found);
            self.position += found;
            let byte = self.bytes[self.position];
            if escaped {
                self.position += 1;
                if byte == b'\r' {
                    self.eat(b'\n');
                }
                continue;
            }
            if byte == quote {
                self.position += 1;
            }
            return;
        }
    }

    /// Whether an odd number of backslashes precede the byte `found` bytes ahead. Like the lexer,
    /// it counts only back to where the string has been read to.
    fn escaped(&self, found: usize) -> bool {
        let backslashes = self.rest()[..found]
            .iter()
            .rev()
            .take_while(|byte| **byte == b'\\')
            .count();
        backslashes % 2 == 1
    }

    /// `lex_interpolated_string_start`, after the prefix and the opening `quote`.
    fn interpolated_string_start(&mut self, quote: u8, raw: bool) {
        let triple = self.rest().starts_with(&[quote, quote]);
        if triple {
            self.position += 2;
        }
        self.strings.push(InterpolatedString {
            quote,
            triple,
            raw,
            nesting: self.nesting,
            format_spec_depth: 0,
        });
    }

    /// `lex_interpolated_string_middle_or_end`: the closing quote of the innermost f-string, or
    /// its text up to a replacement field, a `}` or the end of the string. Returns whether it
    /// read anything; if not, what comes next is lexed as code.
    fn interpolated_string_text(&mut self) -> bool {
        let Some(string) = self.strings.last() else {
            return false;
        };
        let (quote, triple, raw, nesting) =
            (string.quote, string.triple, string.raw, string.nesting);
        let in_format_spec = string.in_format_spec(self.nesting);

        let closing = if triple {
            &[quote, quote, quote][..]
        } else {
            &[quote][..]
        };
        if self.rest().starts_with(closing) {
            self.position += closing.len();
            self.strings.pop();
            return true;
        }

        let start = self.position;
        let mut in_named_unicode = false;
        loop {
            let Some(byte) = self.peek() else {
                // Left open at the end of the source.
                self.nesting = nesting;
                self.strings.pop();
                break;
            };
            match byte {
                b'\n' | b'\r' if !triple => {
                    // Left open at the end of the line.
                    self.nesting = nesting;
                    self.strings.pop();
                    break;
                }
                b'\\' => {
                    self.position += 1;
                    if matches!(self.peek(), Some(b'{' | b'}')) {
                        continue;
                    }
                    if !raw && self.rest().starts_with(b"N{") {
                        self.position += 2;
                        in_named_unicode = true;
                        continue;
                    }
                    // The escaped character. Only its first byte when it has more: the others
                    // are never special.
                    if self.eat(b'\r') {
                        self.eat(b'\n');
                    } else if self.peek().is_some() {
                        self.position += 1;
                    }
                }
                byte if byte == quote => {
                    if !triple || self.rest().starts_with(closing) {
                        break;
                    }
                    self.position += 1;
                }
                b'{' => {
                    if !in_format_spec && self.bytes.get(self.position + 1) == Some(&b'{') {
                        self.position += 2;
                    } else {
                        break;
                    }
                }
                b'}' => {
                    if in_named_unicode {
                        in_named_unicode = false;
                        self.position += 1;
                    } else if !in_format_spec && self.bytes.get(self.position + 1) == Some(&b'}') {
                        self.position += 2;
                    } else {
                        break;
                    }
                }
                _ => self.position += 1,
            }
        }
        self.position != start
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ruff_python_ast::token::TokenKind;
    use ruff_text_size::Ranged;

    /// Enough to reach every branch of the generator many times over and still run in a blink.
    pub(crate) const FUZZ_ROUNDS: usize = 20_000;

    fn is_bracket(kind: TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Lpar
                | TokenKind::Rpar
                | TokenKind::Lsqb
                | TokenKind::Rsqb
                | TokenKind::Lbrace
                | TokenKind::Rbrace
        )
    }

    fn scanned_brackets(source: &str) -> Vec<usize> {
        let mut scan = Scan::new(source);
        std::iter::from_fn(|| scan.next_bracket()).collect()
    }

    /// The offsets of the brackets the lexer of `ruff_python_parser` emits.
    fn lexed_brackets(source: &str) -> Vec<usize> {
        let mut lexer = ruff_python_parser::lexer::lex(source, ruff_python_parser::Mode::Module);
        let mut brackets = Vec::new();
        loop {
            let kind = lexer.next_token();
            if kind == TokenKind::EndOfFile {
                return brackets;
            }
            if is_bracket(kind) {
                brackets.push(lexer.current_range().start().to_usize());
            }
        }
    }

    /// The offsets of the brackets among the tokens the parser read.
    fn parsed_brackets(source: &str) -> Option<Vec<usize>> {
        let parsed = ruff_python_parser::parse_module(source).ok()?;
        Some(
            parsed
                .tokens()
                .iter()
                .filter(|token| is_bracket(token.kind()))
                .map(|token| token.start().to_usize())
                .collect(),
        )
    }

    /// The deepest nesting the scan reaches.
    fn deepest(source: &str) -> usize {
        let mut scan = Scan::new(source);
        let mut deepest = 0;
        while scan.next_bracket().is_some() {
            deepest = deepest.max(scan.nesting);
        }
        deepest
    }

    /// A small deterministic generator, so the test needs no dependency and never flakes.
    pub(crate) struct Random(pub(crate) u64);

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

    /// Pieces of Python, valid and not, around everything that decides whether a bracket is
    /// code or text: quotes and prefixes, escapes, comments, line breaks, format specs, the
    /// tokens a prefix can stick to, and identifiers that are not ASCII.
    const PIECES: &[&str] = &[
        "(",
        ")",
        "[",
        "]",
        "{",
        "}",
        "{{",
        "}}",
        ":",
        ":=",
        "!r",
        "=",
        " ",
        "\n",
        "\r\n",
        "\r",
        "\\",
        "\\\n",
        "#",
        "# c(\n",
        "'",
        "\"",
        "'''",
        "\"\"\"",
        "f'",
        "f\"",
        "f'''",
        "F\"\"\"",
        "rf'",
        "Rf\"",
        "fR'",
        "t'",
        "rT\"",
        "b'",
        "rb\"",
        "Br'",
        "u'",
        "U\"",
        "r'",
        "R\"",
        "ub'",
        "bu'",
        "rr'",
        "xf'",
        "f",
        "r",
        "b",
        "x",
        "_",
        "i18n",
        "abc",
        "0",
        "1",
        "0x",
        "0xf",
        "0b1",
        "0o7",
        "1_0",
        "1e",
        "1e5",
        "1e+",
        "1j",
        "1.",
        ".5",
        ".",
        "...",
        "1_",
        "0f'",
        "1jf'",
        "\\N{",
        "\\N{DASH}",
        "\\{",
        "\\}",
        "\\'",
        "\\\"",
        "\\\\",
        "é",
        "∂",
        "·",
        "\u{301}",
        "中",
        "x·f'",
        "éf'",
        "∂f'",
        "lambda: ",
        ",",
        "\t",
        "\u{c}",
    ];

    pub(crate) fn random_source(random: &mut Random) -> String {
        let mut source = String::new();
        for _ in 0..random.below(40) {
            source.push_str(random.pick(PIECES));
        }
        source
    }

    /// The scan finds the brackets the lexer finds, at the same offsets, in any source: random
    /// sequences of the pieces above, almost none of them valid Python.
    #[test]
    fn the_scan_finds_the_brackets_the_lexer_finds() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        for _ in 0..FUZZ_ROUNDS {
            let source = random_source(&mut random);
            assert_eq!(
                scanned_brackets(&source),
                lexed_brackets(&source),
                "{source:?}"
            );
        }
    }

    /// In code that parses, those are the brackets the parser reads too.
    #[test]
    fn the_scan_finds_the_brackets_the_parser_reads() {
        let sources = [
            "x = (1, [2, {3: 4}])\n",
            "def f(a, b=(1,)):\n    return {a: [b]}\n",
            "s = '(' + \"[\" + '''{\n(''' + \"\"\"]\n\"\"\" + b'(' + rb\"\\\"(\" + r'\\\\'\n",
            "# ( [ {\nx = 1  # )\n",
            "def f():\n    \"\"\"Docstring with ( and [ and {.\"\"\"\n    return 1\n",
            "x = f'{a}({b!r:>{width}}) {{literal}} {c=}'\n",
            "x = f\"{f'{f\"{1 + 1}\"}'}\" + t'{x}'\n",
            "x = f'''{\n    a  # ( comment\n}''' + rf'\\d{(1)}' + f'\\N{EN DASH}{2}'\n",
            "x = f'{a:{b}.{c}}' + f'{d:{{}}}'\n",
            "x = 0xff + 1_000 + 1e-5 + 1j + .5 + 0b1 + 0o7\n",
            "é = (1)\nx·y = [2]\n",
            "x = [*a, *(b)]; y = {**c}\n",
            "x = a[1:2, ::3] if b else (lambda: {})\n",
        ];
        for source in sources {
            let parsed = parsed_brackets(source).unwrap_or_else(|| panic!("{source:?}"));
            assert_eq!(scanned_brackets(source), parsed, "{source:?}");
        }

        // And in the random sources that happen to parse.
        let mut random = Random(0x2545_F491_4F6C_DD1D);
        let mut parsed_any = 0;
        for _ in 0..FUZZ_ROUNDS {
            let source = random_source(&mut random);
            if let Some(parsed) = parsed_brackets(&source) {
                parsed_any += 1;
                assert_eq!(scanned_brackets(&source), parsed, "{source:?}");
            }
        }
        assert!(parsed_any > 100, "{parsed_any}");
    }

    #[test]
    fn brackets_in_strings_comments_and_docstrings_are_not_levels() {
        let deep = MAX_PYTHON_NESTING * 3;
        let open = "(".repeat(deep);
        let mixed = "([{".repeat(deep);
        let sources = [
            format!("x = '{open}'\n"),
            format!("x = \"{mixed}\"\n"),
            format!("x = b'{open}'\n"),
            format!("x = rb\"\\\"{open}\"\n"),
            format!("x = r'{mixed}\\'{open}'\n"),
            format!("x = '''\n{mixed}\n{open}\n'''\n"),
            format!("def f():\n    \"\"\"{mixed}\n    {open}\n    \"\"\"\n"),
            format!("x = 1  # {mixed}\n# {open}\n"),
            format!("x = f'{{{{{open}}}}}'\n"),
            // In a format spec `(` and `[` are text; a `{` would open a field.
            format!("x = f'{{a!r:{open}}}'\n"),
            format!("x = f'{{\"{mixed}\"}}'\n"),
            format!("x = f'''{{\n  1  # {mixed}\n}}'''\n"),
            format!("x = '\\\n{open}'\n"),
        ];
        for source in sources {
            assert_eq!(too_deep(&source), None, "{source:?}");
            assert!(deepest(&source) <= 2, "{source:?}");
            assert!(parsed_brackets(&source).is_some(), "{source:?}");
        }
    }

    /// The three forms from the measurements, one level past the ceiling and far past it.
    #[test]
    fn nested_f_strings_format_specs_and_brackets_are_counted() {
        for depth in [MAX_PYTHON_NESTING + 1, 80_000] {
            let forms = [
                // `f"{f"{…}"}"`: every f-string adds the level of its replacement field.
                format!("x = {}1{}\n", "f\"{".repeat(depth), "}\"".repeat(depth)),
                // `f"{x:{…}}"`: every format spec opens a field again.
                format!("x = f\"{}1{}\"\n", "{x:".repeat(depth), "}".repeat(depth)),
                format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth)),
            ];
            for source in forms {
                let offset = too_deep(&source).unwrap_or_else(|| panic!("{depth}"));
                // The bracket that goes over is the last of the first `MAX_PYTHON_NESTING + 1`.
                let opened = source[..=offset]
                    .bytes()
                    .filter(|byte| matches!(byte, b'(' | b'{'))
                    .count();
                assert_eq!(opened, MAX_PYTHON_NESTING + 1, "{depth}");
            }
        }
    }

    #[test]
    fn the_scan_stops_at_the_bracket_that_goes_over() {
        let depth = 80_000;
        let source = format!("x = {}1{}\n", "f'{".repeat(depth), "}'".repeat(depth));
        let mut scan = Scan::new(&source);
        let offset = loop {
            let offset = scan.next_bracket().unwrap();
            if scan.nesting > MAX_PYTHON_NESTING {
                break offset;
            }
        };
        // Nothing after that bracket was read.
        assert_eq!(scan.position, offset + 1);
        assert_eq!(offset, "x = ".len() + 3 * MAX_PYTHON_NESTING + 2);
    }

    #[test]
    fn nesting_up_to_the_ceiling_is_accepted() {
        let depth = MAX_PYTHON_NESTING;
        for source in [
            format!("x = {}1{}\n", "f\"{".repeat(depth), "}\"".repeat(depth)),
            format!("x = f\"{}1{}\"\n", "{x:".repeat(depth), "}".repeat(depth)),
            format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth)),
            format!("x = {}1{}\n", "[".repeat(depth), "]".repeat(depth)),
        ] {
            assert_eq!(too_deep(&source), None);
            assert_eq!(deepest(&source), MAX_PYTHON_NESTING);
        }
    }

    /// Nesting cannot go past the number of opening brackets in the file, so a file with no
    /// more of them than the ceiling is not scanned, and one more of them, at whatever depth,
    /// has it scanned. Brackets in comments and strings count here: bytes are all it looks at.
    #[test]
    fn the_scan_runs_only_past_the_ceiling_of_opening_brackets() {
        // Three opening brackets a line, one of each kind, and one a line for the rest; none
        // nested deeper than three. The text is not ASCII.
        let flat = |openers: usize| {
            let mut source = String::from("# «дужки» тут не рахуються\nназва = 'привіт'\n");
            for _ in 0..openers / 3 {
                source.push_str("a(b[0], {})\n");
            }
            for _ in 0..openers % 3 {
                source.push_str("f()\n");
            }
            source
        };
        let opening = |source: &str| {
            source
                .bytes()
                .filter(|byte| matches!(byte, b'(' | b'[' | b'{'))
                .count()
        };
        let depth = MAX_PYTHON_NESTING;

        for (source, scanned) in [
            (flat(0), false),
            (flat(MAX_PYTHON_NESTING - 1), false),
            (flat(MAX_PYTHON_NESTING), false),
            (flat(MAX_PYTHON_NESTING + 1), true),
            (flat(10 * MAX_PYTHON_NESTING), true),
            // As deep as allowed: exactly the ceiling of them.
            (
                format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth)),
                false,
            ),
            (
                format!("x = f\"{}1{}\"\n", "{x:".repeat(depth), "}".repeat(depth)),
                false,
            ),
            // The ceiling of them in a comment and one more in code: scanned, and not deep.
            (format!("# {}\nf()\n", "[".repeat(depth)), true),
        ] {
            scans::take();
            assert_eq!(too_deep(&source), None);
            assert_eq!(
                scans::take(),
                usize::from(scanned),
                "{} opening brackets",
                opening(&source)
            );
            assert_eq!(scanned, opening(&source) > MAX_PYTHON_NESTING);
        }

        // One level too deep takes one opening bracket more than the ceiling.
        let source = format!("x = {}1{}\n", "[".repeat(depth + 1), "]".repeat(depth + 1));
        scans::take();
        assert!(too_deep(&source).is_some());
        assert_eq!(scans::take(), 1);
        assert_eq!(opening(&source), MAX_PYTHON_NESTING + 1);
    }

    /// Levels closed again do not add up: a long file of shallow code is not deep.
    #[test]
    fn closed_levels_do_not_add_up() {
        let source = "x = f'{a[(1)]:{b}}' + {'k': [(2, 3)]}\n".repeat(10 * MAX_PYTHON_NESTING);
        assert_eq!(too_deep(&source), None);
        assert_eq!(deepest(&source), 3);
    }
}
