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
//! Nothing is refused for being deep. CPython itself gives up at 200 nested parentheses, so real
//! code never comes near any of this.

use ruff_python_ast::visitor::source_order::{
    SourceOrderVisitor, walk_expr, walk_interpolated_string_element, walk_pattern, walk_stmt,
};
use ruff_python_ast::{Expr, InterpolatedStringElement, ModModule, Pattern, PySourceType, Stmt};
use ruff_python_parser::Parsed;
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
/// asking for. Its memory goes back to the system when the process ends.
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
/// reports it.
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

impl PythonModule {
    pub(crate) fn parse(source: &str) -> Result<Self, PythonParseError> {
        match Self::parse_unchecked(source) {
            (module, None) => Ok(module),
            (_, Some(error)) => Err(error),
        }
    }

    /// What the parser built, with the first error when the source does not parse.
    fn parse_unchecked(source: &str) -> (Self, Option<PythonParseError>) {
        // Not `parse_module`: on an error it drops the tree itself, however deep it is.
        let parsed = ruff_python_parser::parse_unchecked_source(source, PySourceType::Python);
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

    #[test]
    fn a_tree_too_deep_to_drop_is_left_alone() {
        on_a_small_stack(|| {
            let depth = DROP_MAX_DEPTH * 4;
            let source = format!("x = {}1{}\n", "[".repeat(depth), "]".repeat(depth));
            let module = PythonModule::parse(&source).unwrap_or_else(|error| {
                panic!("{} at {}", error.message, error.offset);
            });
            let mut measure = Measure::default();
            measure.visit_body(module.suite());
            assert!(measure.0.deepest() >= depth);
            module.walked(measure.0);
        });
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
