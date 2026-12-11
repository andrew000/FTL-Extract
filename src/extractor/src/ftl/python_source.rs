//! Parsing and walking Python sources that nest arbitrarily deep.
//!
//! The sources come from a project `ftl` may run on without trusting it. A line of a few
//! thousand `[`, `-` or `.a` nests the syntax tree that deep, and everything that recurses over
//! the tree would overflow the stack, which aborts the process: no error, no other file
//! reported. Three things recurse, and each is made safe here:
//!
//! - the parser, by the `stacker` feature of `ruff_python_parser`, which moves it to a fresh
//!   stack segment when the current one runs low;
//! - the visitors, which go through [`descend`] at every statement, expression and pattern and
//!   do the same;
//! - dropping the tree, which is compiler-generated recursion that cannot check anything on its
//!   way: [`PythonModule`] drops a deep tree on a stack sized for its depth.
//!
//! Brackets, the braces of f-string replacement fields among them, may nest no deeper than
//! [`MAX_PYTHON_NESTING`]: past that, the parser takes time that grows with the square of the
//! depth on nested f-strings, so such a source is refused before it is parsed (see [`nesting`]).
//! What nests without brackets, such as `- - x`, `not not x`, `a.b.c`, `a + b + c` or
//! `lambda: lambda: x`, is parsed at any depth, so the tree can still be as deep as the source is
//! long.

mod nesting;

pub(crate) use nesting::MAX_PYTHON_NESTING;
use ruff_python_ast::visitor::source_order::{
    SourceOrderVisitor, walk_expr, walk_interpolated_string_element, walk_pattern, walk_stmt,
};
use ruff_python_ast::{Expr, InterpolatedStringElement, ModModule, Pattern, PythonVersion, Stmt};
use ruff_python_parser::{Mode, ParseOptions, Parsed};
use std::cell::Cell;

/// The stack is looked at once in this many levels, to keep the check out of the way of code
/// that nests like code does.
const LEVELS_PER_CHECK: usize = 16;
/// Stack that must be left at a check. The levels up to the next check take a fraction of it,
/// in an unoptimized build as well; the rest is for what a visitor does at a node.
const VISITOR_RED_ZONE: usize = 256 * 1024;
/// Size of the segment a visitor continues on.
const VISITOR_SEGMENT: usize = 1024 * 1024;

/// A tree no deeper than this is dropped where it is.
const DROP_IN_PLACE_DEPTH: usize = 64;
/// Stack one level of the tree takes to drop, generously.
const DROP_STACK_PER_LEVEL: usize = 4 * 1024;
/// A tree deeper than this is not dropped at all: the stack it would need is no longer worth
/// asking for. Its memory goes back to the system when the process ends. Brackets never nest
/// this deep past [`MAX_PYTHON_NESTING`], but `- - - x` and the other forms without them still
/// do.
const DROP_MAX_DEPTH: usize = 16 * 1024;

/// How deep a visitor is in the syntax tree, and how deep it has been.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Nesting {
    current: usize,
    deepest: usize,
}

impl Nesting {
    pub(crate) fn deepest(&self) -> usize {
        self.deepest
    }
}

/// A visitor that counts its depth, so that [`descend`] can keep its stack from running out.
pub(crate) trait Nested {
    fn nesting(&mut self) -> &mut Nesting;
}

/// Runs `walk`, which visits the children of a node, one level deeper. Every recursive
/// `visit_*` of a visitor has to go through here.
#[inline]
pub(crate) fn descend<V: Nested>(visitor: &mut V, walk: impl FnOnce(&mut V)) {
    let nesting = visitor.nesting();
    nesting.current += 1;
    nesting.deepest = nesting.deepest.max(nesting.current);

    if nesting.current.is_multiple_of(LEVELS_PER_CHECK) {
        stacker::maybe_grow(VISITOR_RED_ZONE, VISITOR_SEGMENT, || walk(visitor));
    } else {
        walk(visitor);
    }

    visitor.nesting().current -= 1;
}

/// Implements the recursive `visit_*` methods of a [`SourceOrderVisitor`] that is [`Nested`] and
/// has nothing of its own to do at statements, patterns and f-string elements. `visit_expr` is
/// left to the visitor.
macro_rules! nested_visits {
    () => {
        #[inline]
        fn visit_stmt(&mut self, stmt: &'a ruff_python_ast::Stmt) {
            $crate::ftl::python_source::descend(self, |visitor| {
                ruff_python_ast::visitor::source_order::walk_stmt(visitor, stmt)
            });
        }

        #[inline]
        fn visit_pattern(&mut self, pattern: &'a ruff_python_ast::Pattern) {
            $crate::ftl::python_source::descend(self, |visitor| {
                ruff_python_ast::visitor::source_order::walk_pattern(visitor, pattern)
            });
        }

        // The format spec of an f-string element holds elements again, with no expression
        // in between.
        #[inline]
        fn visit_interpolated_string_element(
            &mut self,
            element: &'a ruff_python_ast::InterpolatedStringElement,
        ) {
            $crate::ftl::python_source::descend(self, |visitor| {
                ruff_python_ast::visitor::source_order::walk_interpolated_string_element(
                    visitor, element,
                )
            });
        }
    };
}
pub(crate) use nested_visits;

/// Why a Python source does not parse: the first error, as `ruff_python_parser::parse_module`
/// reports it, or the bracket that nests deeper than [`MAX_PYTHON_NESTING`].
#[derive(Debug)]
pub(crate) struct PythonParseError {
    pub(crate) message: String,
    /// Byte offset of the error in the source.
    pub(crate) offset: usize,
}

/// A parsed Python module.
pub(crate) struct PythonModule {
    /// `None` only while it is being dropped.
    parsed: Option<Parsed<ModModule>>,
    /// How deep the tree is, once a visitor that walked all of it has said so.
    depth: Cell<Option<usize>>,
}

/// How Python sources are parsed: as modules, for a Python from 3.12 on.
///
/// The version only decides which syntax the parser reports as too new for it, in a list of its
/// own that nothing here reads; the tree and the errors are the same for every version. Up to
/// 3.11 the parser also scans every f-string replacement field, its text and its tokens, for
/// what PEP 701 allowed in 3.12, and that scan covers every field nested in it again: the time
/// it takes grows with the square of the nesting. Even in a source it reads in another way than
/// [`MAX_PYTHON_NESTING`] counts, which can happen after a syntax error, that scan does not run.
fn parse_options() -> ParseOptions {
    ParseOptions::from(Mode::Module).with_target_version(PythonVersion::latest())
}

#[cfg(test)]
thread_local! {
    /// How many times this thread ran the parser, so that tests can tell a source was refused
    /// without it.
    pub(crate) static PARSER_RUNS: Cell<usize> = const { Cell::new(0) };
}

impl PythonModule {
    /// Parses `source`, unless its brackets nest deeper than [`MAX_PYTHON_NESTING`]: then the
    /// error points at the bracket that goes over, and the parser does not run.
    pub(crate) fn parse(source: &str) -> Result<Self, PythonParseError> {
        if let Some(offset) = nesting::too_deep(source) {
            return Err(PythonParseError {
                message: format!(
                    "Brackets and f-string replacement fields are nested deeper than \
                     {MAX_PYTHON_NESTING} levels"
                ),
                offset,
            });
        }
        match Self::parse_unchecked(source) {
            (module, None) => Ok(module),
            (_, Some(error)) => Err(error),
        }
    }

    /// What the parser built, with the first error when the source does not parse. Nothing
    /// limits the nesting here.
    fn parse_unchecked(source: &str) -> (Self, Option<PythonParseError>) {
        #[cfg(test)]
        PARSER_RUNS.with(|runs| runs.set(runs.get() + 1));

        // Not `parse_module`: on an error it drops the tree itself, however deep it is.
        let parsed = ruff_python_parser::parse_unchecked(source, parse_options())
            .try_into_module()
            .expect("a module is parsed as a module");
        let error = parsed.errors().first().map(|error| PythonParseError {
            message: error.error.to_string(),
            offset: error.location.start().to_usize(),
        });
        let module = Self {
            parsed: Some(parsed),
            depth: Cell::new(None),
        };
        (module, error)
    }

    pub(crate) fn suite(&self) -> &[Stmt] {
        self.parsed
            .as_ref()
            .map_or(&[], |parsed| parsed.suite().as_slice())
    }

    /// Records the depth a visitor reached that walked the whole module, which saves measuring
    /// it again to drop the tree.
    pub(crate) fn walked(&self, nesting: Nesting) {
        self.depth.set(Some(nesting.deepest()));
    }
}

impl Drop for PythonModule {
    fn drop(&mut self) {
        let Some(parsed) = self.parsed.take() else {
            return;
        };
        let depth = self.depth.get().unwrap_or_else(|| {
            let mut measure = Measure::default();
            measure.visit_body(parsed.suite());
            measure.0.deepest()
        });

        if depth <= DROP_IN_PLACE_DEPTH {
            drop(parsed);
        } else if depth <= DROP_MAX_DEPTH {
            stacker::grow(depth * DROP_STACK_PER_LEVEL + VISITOR_SEGMENT, move || {
                drop(parsed)
            });
        } else {
            std::mem::forget(parsed);
        }
    }
}

/// Walks a tree only to learn how deep it is.
#[derive(Default)]
struct Measure(Nesting);

impl Nested for Measure {
    fn nesting(&mut self) -> &mut Nesting {
        &mut self.0
    }
}

impl<'a> SourceOrderVisitor<'a> for Measure {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        descend(self, |visitor| walk_stmt(visitor, stmt));
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        descend(self, |visitor| walk_expr(visitor, expr));
    }

    fn visit_pattern(&mut self, pattern: &'a Pattern) {
        descend(self, |visitor| walk_pattern(visitor, pattern));
    }

    fn visit_interpolated_string_element(&mut self, element: &'a InterpolatedStringElement) {
        descend(self, |visitor| {
            walk_interpolated_string_element(visitor, element)
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Sources that nest `depth` levels, one for each way the grammar recurses. All of them
    /// contain a call of `i18n`, so a matcher has something to find at the bottom.
    pub(crate) fn nested_sources(depth: usize) -> Vec<(&'static str, String)> {
        let wrap = |open: &str, close: &str| {
            format!(
                "x = {}i18n.get(\"deep\"){}\n",
                open.repeat(depth),
                close.repeat(depth)
            )
        };
        // Blocks need their indentation, which makes the source grow with the square of the
        // depth; the parser takes that long on nested f-strings. Both stay at a depth that
        // still overflows a stack nothing guards.
        let block_depth = depth.min(1_500);
        let f_string_depth = depth.min(3_000);
        let mut blocks = String::new();
        for level in 0..block_depth {
            blocks.push_str(&" ".repeat(level));
            blocks.push_str("if x:\n");
        }
        blocks.push_str(&" ".repeat(block_depth));
        blocks.push_str("i18n.get(\"deep\")\n");

        vec![
            ("parentheses", wrap("(", ")")),
            ("lists", wrap("[", "]")),
            ("tuples", wrap("(", ",)")),
            ("sets", wrap("{", "}")),
            ("dicts", wrap("{1: ", "}")),
            ("unary", wrap("-", "")),
            ("not", wrap("not ", "")),
            ("await", wrap("await ", "")),
            ("calls", wrap("f(", ")")),
            ("keyword calls", wrap("f(a=", ")")),
            ("subscripts", wrap("a[", "]")),
            ("lambdas", wrap("lambda: ", "")),
            ("conditionals", wrap("1 if x else (", ")")),
            ("comprehensions", wrap("[x for x in ", "]")),
            ("starred", wrap("[*", "]")),
            (
                "f-strings",
                format!(
                    "x = {}i18n.get(\"deep\"){}\n",
                    "f'{".repeat(f_string_depth),
                    "}'".repeat(f_string_depth)
                ),
            ),
            (
                "attributes",
                format!("x = i18n.get(\"deep\"){}\n", ".a".repeat(depth)),
            ),
            (
                "call chain",
                format!("x = i18n.get(\"deep\"){}\n", ".a()".repeat(depth)),
            ),
            (
                "binary operators",
                format!("x = i18n.get(\"deep\"){}\n", " + 1".repeat(depth)),
            ),
            (
                "boolean operators",
                format!("x = {}i18n.get(\"deep\")\n", "(a or ".repeat(depth)) + &")".repeat(depth),
            ),
            (
                "format specs",
                format!(
                    "x = f\"{}{{i18n.get('deep')}}{}\"\n",
                    "{a:".repeat(f_string_depth),
                    "}".repeat(f_string_depth)
                ),
            ),
            (
                "patterns",
                format!(
                    "match x:\n case {}y{}:\n  i18n.get(\"deep\")\n",
                    "[".repeat(depth),
                    "]".repeat(depth)
                ),
            ),
            ("blocks", blocks),
        ]
    }

    /// Runs `test` on a thread with a stack as small as the main thread of a Windows process
    /// has, the smallest `ftl` runs on.
    pub(crate) fn on_a_small_stack(test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(test)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn deep_sources_are_parsed_measured_and_dropped() {
        on_a_small_stack(|| {
            for depth in [100, 3_000, 40_000] {
                for (name, source) in nested_sources(depth) {
                    // Whether it parses is up to the grammar; either way nothing may overflow.
                    let (module, _) = PythonModule::parse_unchecked(&source);
                    let mut measure = Measure::default();
                    measure.visit_body(module.suite());
                    assert!(measure.0.deepest() > 0, "{name} at {depth}");
                    assert_eq!(measure.0.current, 0, "{name} at {depth}");
                    drop(module);
                }
            }
        });
    }

    /// Brackets that deep are refused now, so the tree is built of unary minuses, which the
    /// nesting ceiling does not count.
    #[test]
    fn a_tree_too_deep_to_drop_is_left_alone() {
        on_a_small_stack(|| {
            let depth = DROP_MAX_DEPTH * 4;
            let source = format!("x = {}1\n", "-".repeat(depth));
            let module = PythonModule::parse(&source).unwrap_or_else(|error| {
                panic!("{} at {}", error.message, error.offset);
            });
            let mut measure = Measure::default();
            measure.visit_body(module.suite());
            assert!(measure.0.deepest() >= depth);
            module.walked(measure.0);
        });
    }

    /// The three forms of the measurements of 0.13.1: nested f-strings and nested format specs,
    /// which take the parser a time growing with the square of their depth, and parentheses.
    /// Each nests `depth` levels of brackets, the parentheses of the call of `i18n` at the
    /// bottom included.
    pub(crate) fn quadratic_forms(depth: usize) -> Vec<(&'static str, String)> {
        vec![
            (
                "nested f-strings",
                format!(
                    "x = {}i18n.get('deep'){}\n",
                    "f\"{".repeat(depth - 1),
                    "}\"".repeat(depth - 1)
                ),
            ),
            (
                "nested format specs",
                format!(
                    "x = f\"{}{{i18n.get('deep'){}\"\n",
                    "{x:".repeat(depth - 2),
                    "}".repeat(depth - 1)
                ),
            ),
            (
                "parentheses",
                format!(
                    "x = {}i18n.get('deep'){}\n",
                    "(".repeat(depth - 1),
                    ")".repeat(depth - 1)
                ),
            ),
        ]
    }

    #[test]
    fn a_source_nested_too_deep_is_refused_without_parsing() {
        on_a_small_stack(|| {
            for depth in [MAX_PYTHON_NESTING + 1, 80_000] {
                for (name, source) in quadratic_forms(depth) {
                    let runs = PARSER_RUNS.with(Cell::get);
                    let error = PythonModule::parse(&source)
                        .err()
                        .unwrap_or_else(|| panic!("{name} at {depth} is accepted"));
                    assert_eq!(PARSER_RUNS.with(Cell::get), runs, "{name} at {depth}");
                    assert!(error.message.contains("nested deeper than"), "{name}");
                    // The error points at the bracket that goes over.
                    assert!(matches!(source.as_bytes()[error.offset], b'(' | b'{'));
                    assert_eq!(
                        source[..=error.offset]
                            .bytes()
                            .filter(|byte| matches!(byte, b'(' | b'{'))
                            .count(),
                        MAX_PYTHON_NESTING + 1,
                        "{name} at {depth}"
                    );
                }
            }
        });
    }

    #[test]
    fn a_source_nested_up_to_the_ceiling_is_parsed() {
        on_a_small_stack(|| {
            for (name, source) in quadratic_forms(MAX_PYTHON_NESTING) {
                let runs = PARSER_RUNS.with(Cell::get);
                let module = PythonModule::parse(&source)
                    .unwrap_or_else(|error| panic!("{name}: {}", error.message));
                assert_eq!(PARSER_RUNS.with(Cell::get), runs + 1, "{name}");
                let mut measure = Measure::default();
                measure.visit_body(module.suite());
                assert!(measure.0.deepest() > 0, "{name}");
                module.walked(measure.0);
            }
        });
    }

    /// The parser skips the scan of f-strings for Python 3.11 only for a version that has
    /// PEP 701; that is the condition it checks.
    #[test]
    fn the_parser_targets_a_python_with_pep_701() {
        assert!(parse_options().target_version().supports_pep_701());
    }

    /// Parsed for 3.12 and later, a source gives the tree, the errors and the tokens it gives
    /// parsed the default way, for Python 3.11: on random sources, valid or not, and on
    /// f-strings with everything the scan for 3.11 looks at.
    #[test]
    fn the_target_version_changes_nothing_that_is_read() {
        use super::nesting::tests::{FUZZ_ROUNDS, Random, random_source};

        let fixed = [
            "x = f'{a}' + f\"{b!r:>{width}}\" + f'{c=}'\n",
            "x = f\"{f\"{f\"{1 + 1}\"}\"}\"\n",
            "x = f'{\"\\n\".join(a)}'\n",
            "x = f'''{\n    a  # comment\n}'''\n",
            "x = f\"{\n    1\n}\"\n",
            "x = f'{1:\\x64}' + f'{1:\"d\"}' + f\"{1:''}\"\n",
            "x = f'{a' + f'{b!r' + f\"{'\n",
            "x = t'{a}' + rf'\\d{b}'\n",
        ];
        let mut random = Random(0x0DDB_1A5E_5BAD_5EED);
        let sources = fixed
            .iter()
            .map(|source| source.to_string())
            .chain((0..FUZZ_ROUNDS).map(|_| random_source(&mut random)));

        for source in sources {
            let ours = ruff_python_parser::parse_unchecked(&source, parse_options())
                .try_into_module()
                .unwrap();
            let default = ruff_python_parser::parse_unchecked_source(
                &source,
                ruff_python_ast::PySourceType::Python,
            );
            assert_eq!(ours.syntax(), default.syntax(), "{source:?}");
            assert_eq!(ours.errors(), default.errors(), "{source:?}");
            assert_eq!(
                ours.tokens().as_ref(),
                default.tokens().as_ref(),
                "{source:?}"
            );
        }
    }

    #[test]
    fn the_first_parse_error_is_reported() {
        let error = PythonModule::parse("x = 1\ny = (\n")
            .err()
            .expect("an open parenthesis does not parse");
        assert!(!error.message.is_empty());
        assert!(error.offset >= "x = 1\ny = ".len());

        // The same error `parse_module` gives.
        let reference = ruff_python_parser::parse_module("x = 1\ny = (\n").unwrap_err();
        assert_eq!(error.message, reference.error.to_string());
        assert_eq!(error.offset, reference.location.start().to_usize());
    }

    #[test]
    fn an_ordinary_module_is_parsed() {
        let module = PythonModule::parse("import a\n\ndef f():\n    return i18n.get('k')\n")
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(module.suite().len(), 2);
        let mut measure = Measure::default();
        measure.visit_body(module.suite());
        module.walked(measure.0);
        assert!(measure.0.deepest() >= 3);
    }
}
