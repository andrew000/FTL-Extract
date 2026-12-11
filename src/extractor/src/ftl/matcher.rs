#![allow(unused_variables)]

use crate::ftl::code_extractor::kwargs_from_key;
use crate::ftl::consts;
use crate::ftl::diagnostics::{
    CodeLocation, ExtractionDiagnostic, ExtractionDiagnosticKind, KeyPattern,
};
use crate::ftl::ftl_path;
use crate::ftl::python_source::{Nested, Nesting, descend, nested_visits};
use crate::ftl::utils::{FastHashMap, FastHashSet};
use common::{IgnoreMarker, LineIndex};
use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
use ruff_text_size::{Ranged, TextRange, TextSize};
use smallvec::SmallVec;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum FluentEntry {
    Message(fluent_syntax::ast::Message<String>),
    Term(fluent_syntax::ast::Term<String>),
    Comment(fluent_syntax::ast::Comment<String>),
    GroupComment(fluent_syntax::ast::Comment<String>),
    ResourceComment(fluent_syntax::ast::Comment<String>),
}

#[derive(Clone, Debug)]
pub struct FluentKey {
    pub code_path: Arc<PathBuf>,
    pub key: String,
    pub entry: Arc<FluentEntry>,
    pub path: Arc<PathBuf>,
    pub position: usize,
    pub source_location: Option<CodeLocation>,
    /// For a key found in code: the first call site that passed `**kwargs`, if any. Such a
    /// call can pass any variable, so the key's variables cannot be verified against the
    /// stored message; `extract` and `check` skip the comparison for it.
    pub kwargs_unknown: Option<CodeLocation>,
}

impl FluentKey {
    pub(crate) fn new(
        code_path: Arc<PathBuf>,
        key: String,
        entry: FluentEntry,
        path: Arc<PathBuf>,
        position: Option<usize>,
    ) -> Self {
        Self {
            code_path,
            key,
            entry: Arc::new(entry),
            path,
            position: position.unwrap_or(usize::MAX),
            source_location: None,
            kwargs_unknown: None,
        }
    }

    /// Whether the call this key's variables come from passed `**kwargs`. `kwargs_unknown` is
    /// the first `**` call site among all occurrences; it is this occurrence exactly when the
    /// kept call is that site (a call without `**` always wins over one with it, see
    /// [`merge_key_occurrence`] and [`merge_key_across_files`]).
    pub(crate) fn kept_call_has_double_star(&self) -> bool {
        self.kwargs_unknown.is_some() && self.kwargs_unknown == self.source_location
    }

    /// The `# ftl-extract: ignore ...` marker in the comment attached to a stored message, if any.
    /// Terms and comments carry none.
    pub(crate) fn ignore_marker(&self) -> Option<IgnoreMarker> {
        let FluentEntry::Message(message) = self.entry.as_ref() else {
            return None;
        };
        IgnoreMarker::parse(message.comment.as_ref())
    }
}

/// Merges `other`, another occurrence of the key that `kept` already holds, into `kept`, and
/// returns the conflict if the two cannot be reconciled. This is the merge within one file,
/// where the calls come in source order; the merge between files is [`merge_key_across_files`],
/// with the same rules for what conflicts:
///
/// - different `_path=` values are a `KeyPathConflict`, whatever else the calls pass;
/// - only calls without `**kwargs` are compared with each other: two of them with different
///   keyword arguments are a `KeyMessageConflict`, a call with `**` never conflicts;
/// - the kept variables (placeholder, cache, check report) come from the first call without
///   `**` by location, or from the first `**` call if there is no other; after a conflict the
///   call kept before it stays, so each later call of the file is compared with it;
/// - `kwargs_unknown` remembers the first `**` call site among all occurrences.
pub(crate) fn merge_key_occurrence(
    kept: &mut FluentKey,
    other: FluentKey,
) -> Option<ExtractionDiagnostic> {
    if kept.path != other.path {
        return Some(conflict_diagnostic(
            ExtractionDiagnosticKind::KeyPathConflict,
            kept,
            &other,
            path_conflict_message,
        ));
    }

    let kept_star = kept.kept_call_has_double_star();
    let other_star = other.kept_call_has_double_star();

    // A key found in code is always a message of `{ $kwarg }` placeables, so two occurrences
    // that differ were called with different keyword arguments.
    let conflict = if kept_star || other_star || kept.entry == other.entry {
        None
    } else {
        Some(conflict_diagnostic(
            ExtractionDiagnosticKind::KeyMessageConflict,
            kept,
            &other,
            kwargs_conflict_message,
        ))
    };

    let first_double_star = match (kept.kwargs_unknown.take(), other.kwargs_unknown.clone()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };

    // A call without `**` beats one with it; between equals the earlier call site is kept, so
    // the result does not depend on the order the occurrences were seen in.
    let other_wins = match (kept_star, other_star) {
        (true, false) => true,
        (false, true) => false,
        _ => other.source_location < kept.source_location,
    };
    if other_wins && conflict.is_none() {
        *kept = other;
    }
    kept.kwargs_unknown = first_double_star;

    conflict
}

/// Whether the call of `a` is kept over the call of `b` as the key: a call without `**kwargs`
/// beats one with it, and between equals the earlier call site (path, line, column) wins.
pub(crate) fn call_precedes(a: &FluentKey, b: &FluentKey) -> bool {
    match (a.kept_call_has_double_star(), b.kept_call_has_double_star()) {
        (false, true) => true,
        (true, false) => false,
        _ => a.source_location < b.source_location,
    }
}

/// Whether `form`, a call of the key `kept` holds, can never be named by a conflict: it has the
/// kept call's `_path` and either passes `**kwargs` or the kept call's keyword arguments. Any
/// conflict it could take part in is reported with a call that precedes it, `kept` or one
/// with the same form, so it need not be remembered.
pub(crate) fn absorbed_by(kept: &FluentKey, form: &FluentKey) -> bool {
    form.path == kept.path
        && (form.kept_call_has_double_star()
            || (!kept.kept_call_has_double_star() && form.entry == kept.entry))
}

/// Whether `a` and `b` are calls of the same form: the same `_path`, and both with `**kwargs`,
/// or both without it and with the same keyword arguments.
fn same_form(a: &FluentKey, b: &FluentKey) -> bool {
    let a_star = a.kept_call_has_double_star();
    a.path == b.path && a_star == b.kept_call_has_double_star() && (a_star || a.entry == b.entry)
}

/// Merges `other`, the key as another file (or another part of the scan) holds it, into `kept`,
/// and returns the call to remember as another form of the key, if any; nothing is reported.
/// The result does not depend on the order the calls come in:
///
/// - the kept call is the one that precedes every other by [`call_precedes`];
/// - `kwargs_unknown` is the first `**` call site of all;
/// - the call that loses is returned unless [`absorbed_by`] the kept one, so a project that
///   calls each key in one form, `**kwargs` or not, remembers nothing.
///
/// The conflicts are built from the remembered forms once everything is merged, by
/// [`other_form_conflicts`].
pub(crate) fn merge_key_across_files(
    kept: &mut FluentKey,
    mut other: FluentKey,
) -> Option<FluentKey> {
    let first_double_star = match (&kept.kwargs_unknown, &other.kwargs_unknown) {
        (Some(a), Some(b)) => Some(a.min(b).clone()),
        (a, b) => a.as_ref().or(b.as_ref()).cloned(),
    };
    if call_precedes(&other, kept) {
        std::mem::swap(kept, &mut other);
    }
    // [`FluentKey::kept_call_has_double_star`] still holds exactly when the kept call passed
    // `**`: such a call is kept only while no call without `**` has been seen, and as the
    // earliest of those seen it is the first `**` call of all. The loser keeps its own marker.
    kept.kwargs_unknown = first_double_star;
    (!absorbed_by(kept, &other)).then_some(other)
}

/// Adds `form`, a call of a key in a form other than the kept call's, to the remembered forms
/// of the key: one call per form, the one that precedes the others by [`call_precedes`].
pub(crate) fn remember_form(forms: &mut Vec<FluentKey>, form: FluentKey) {
    match forms.iter_mut().find(|known| same_form(known, &form)) {
        Some(known) => {
            if call_precedes(&form, known) {
                *known = form;
            }
        }
        None => forms.push(form),
    }
}

/// The conflicts of the kept call of a key with its other forms, remembered by
/// [`merge_key_across_files`] and [`remember_form`]: one per other `_path` (a
/// `KeyPathConflict`, with the call of that path that would be kept), and, between calls
/// without `**kwargs` with the kept call's `_path`, one per other set of keyword arguments (a
/// `KeyMessageConflict`, with its first call). Forms the kept call absorbs are skipped.
pub(crate) fn other_form_conflicts(
    kept: &FluentKey,
    forms: Vec<FluentKey>,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) {
    let kept_star = kept.kept_call_has_double_star();
    let mut first_per_path: Vec<FluentKey> = Vec::new();
    for form in forms {
        if form.path != kept.path {
            match first_per_path
                .iter_mut()
                .find(|first| first.path == form.path)
            {
                Some(first) => {
                    if call_precedes(&form, first) {
                        *first = form;
                    }
                }
                None => first_per_path.push(form),
            }
        } else if !kept_star && !form.kept_call_has_double_star() && form.entry != kept.entry {
            diagnostics.push(conflict_diagnostic(
                ExtractionDiagnosticKind::KeyMessageConflict,
                kept,
                &form,
                kwargs_conflict_message,
            ));
        }
    }
    for first in first_per_path {
        diagnostics.push(conflict_diagnostic(
            ExtractionDiagnosticKind::KeyPathConflict,
            kept,
            &first,
            path_conflict_message,
        ));
    }
}

/// The placeholder message written for a key found in code: the key as text followed by one
/// `{ $kwarg }` per keyword argument, sorted by name.
///
/// Sorting makes two calls with the same keyword arguments in a different order, or in
/// different files, produce equal messages, and keeps the generated placeholder and the cache
/// content reproducible: files are extracted in parallel, so call order would not be stable.
pub(crate) fn code_message(
    key: String,
    mut kwargs: Vec<String>,
) -> fluent_syntax::ast::Message<String> {
    kwargs.sort_unstable();

    let mut elements = Vec::with_capacity(kwargs.len() + 1);
    elements.push(fluent_syntax::ast::PatternElement::TextElement { value: key.clone() });
    elements.extend(
        kwargs
            .into_iter()
            .map(|name| fluent_syntax::ast::PatternElement::Placeable {
                expression: fluent_syntax::ast::Expression::Inline(
                    fluent_syntax::ast::InlineExpression::VariableReference {
                        id: fluent_syntax::ast::Identifier { name },
                    },
                ),
            }),
    );

    fluent_syntax::ast::Message {
        id: fluent_syntax::ast::Identifier { name: key },
        value: Some(fluent_syntax::ast::Pattern { elements }),
        attributes: vec![],
        comment: None,
    }
}

/// The two occurrences of a conflicting key, ordered by call site (path, line, column), so
/// the message and the `locations` of the diagnostic do not depend on which file the parallel
/// extraction reduced first. Within one file this is source order.
pub(crate) fn order_conflict_sides<'k>(
    a: &'k FluentKey,
    b: &'k FluentKey,
) -> (&'k FluentKey, &'k FluentKey) {
    if b.source_location < a.source_location {
        (b, a)
    } else {
        (a, b)
    }
}

/// The call sites of the two ordered occurrences, for the diagnostic's `locations`.
pub(crate) fn conflict_locations(first: &FluentKey, second: &FluentKey) -> Vec<CodeLocation> {
    [first, second]
        .into_iter()
        .filter_map(|key| key.source_location.clone())
        .collect()
}

/// Builds a conflict diagnostic for `existing` and `new_fluent_key`. `message` receives the
/// two occurrences ordered by call site, matching the order of `locations`.
pub(crate) fn conflict_diagnostic(
    kind: ExtractionDiagnosticKind,
    existing: &FluentKey,
    new_fluent_key: &FluentKey,
    message: impl FnOnce(&FluentKey, &FluentKey) -> String,
) -> ExtractionDiagnostic {
    let (first, second) = order_conflict_sides(existing, new_fluent_key);
    ExtractionDiagnostic {
        kind,
        key: Some(new_fluent_key.key.clone()),
        message: message(first, second),
        locations: conflict_locations(first, second),
    }
}

/// Message text of a `KeyMessageConflict`: the two keyword-argument sets, in the same order as
/// the diagnostic's `locations`. The call sites themselves are only in `locations`.
pub(crate) fn kwargs_conflict_message(first: &FluentKey, second: &FluentKey) -> String {
    fn describe(key: &FluentKey) -> String {
        let kwargs = kwargs_from_key(key);
        if kwargs.is_empty() {
            "no keyword arguments".to_string()
        } else {
            kwargs.join(", ")
        }
    }

    format!(
        "Fluent key {} is used with different keyword arguments: {} and {}",
        first.key,
        describe(first),
        describe(second)
    )
}

/// Message text of a `KeyPathConflict`, sides ordered like `locations`.
pub(crate) fn path_conflict_message(first: &FluentKey, second: &FluentKey) -> String {
    format!(
        "Fluent key {} has different paths: {} and {}",
        first.key,
        first.path.display(),
        second.path.display()
    )
}

pub(crate) struct I18nMatcher<'a> {
    code_path: Arc<PathBuf>,
    default_ftl_file: Arc<PathBuf>,
    i18n_keys: &'a FastHashSet<String>,
    i18n_keys_prefix: &'a FastHashSet<String>,
    ignore_attributes: &'a FastHashSet<String>,
    ignore_kwargs: &'a FastHashSet<String>,
    source: &'a str,
    line_index: LineIndex,
    pub(crate) diagnostics: Vec<ExtractionDiagnostic>,
    pub(crate) fluent_keys: FastHashMap<String, FluentKey>,
    /// Keys built with f-strings, in source order.
    pub(crate) patterns: Vec<KeyPattern>,
    /// The key whose call sites are recorded in `sites`, for `ftl rename`. `None` for `extract`
    /// and `check`, which need no source ranges.
    site_key: Option<&'a str>,
    /// The calls that name `site_key`, in source order.
    pub(crate) sites: Vec<KeySite>,
    /// How deep the walk is in the syntax tree.
    pub(crate) nesting: Nesting,
}

/// How a call names its key, with the source ranges `ftl rename` replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeySiteForm {
    /// `i18n.get("key")`: the string literal, prefix and quotes included. `None` for implicitly
    /// concatenated literals (`"a" "b"`), which cannot be replaced as one.
    Literal(Option<TextRange>),
    /// `i18n.get(f"key")`, an f-string without placeholders.
    FString(TextRange),
    /// `i18n.menu.title()`: the identifier of each segment of the key, in order.
    Attributes(Vec<TextRange>),
}

/// The `_path=` keyword of a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PathArgument {
    /// A string literal: its range, prefix and quotes included.
    Literal(TextRange),
    /// Any other expression, which `ftl` cannot read or rewrite.
    Other,
}

/// A call that names the key `ftl rename` renames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeySite {
    pub(crate) form: KeySiteForm,
    pub(crate) location: CodeLocation,
    /// The parentheses of the call and everything between them.
    pub(crate) arguments: TextRange,
    /// Where the last argument ends, when the call has any.
    pub(crate) last_argument_end: Option<TextSize>,
    pub(crate) path: Option<PathArgument>,
}

/// The key a call passes as its first positional argument.
enum KeyArgument {
    /// A string literal, or an f-string without placeholders.
    Literal(String),
    /// An f-string: its text with a `*` for each placeholder.
    Pattern(String),
}

/// The key of `i18n("key")` or `i18n.get("key")`. `None` when there is none to read: no
/// positional argument (`i18n(*args)`, `i18n(key="x")`), another expression, or an f-string that
/// starts with a placeholder, which would match nearly every key.
fn key_argument(expr: &ruff_python_ast::ExprCall) -> Option<KeyArgument> {
    use ruff_python_ast::{FStringPartRef, InterpolatedStringElement};

    let arg = expr.arguments.find_positional(0)?;
    if let Some(literal) = arg.as_string_literal_expr() {
        return Some(KeyArgument::Literal(literal.value.to_string()));
    }

    let f_string = arg.as_f_string_expr()?;
    let mut pattern = String::new();
    let mut has_placeholder = false;
    for part in f_string.value.iter() {
        match part {
            FStringPartRef::Literal(literal) => pattern.push_str(&literal.value),
            FStringPartRef::FString(f_string) => {
                for element in f_string.elements.iter() {
                    match element {
                        InterpolatedStringElement::Literal(literal) => {
                            pattern.push_str(&literal.value);
                        }
                        // `{a}{b}` is one `*`: both may be empty.
                        InterpolatedStringElement::Interpolation(_) => {
                            has_placeholder = true;
                            if !pattern.ends_with('*') {
                                pattern.push('*');
                            }
                        }
                    }
                }
            }
        }
    }

    if !has_placeholder {
        return Some(KeyArgument::Literal(pattern));
    }
    if pattern.starts_with('*') {
        return None;
    }
    Some(KeyArgument::Pattern(pattern))
}

impl Nested for I18nMatcher<'_> {
    fn nesting(&mut self) -> &mut Nesting {
        &mut self.nesting
    }
}

impl<'a> SourceOrderVisitor<'a> for I18nMatcher<'a> {
    #[inline]
    fn visit_expr(&mut self, expr: &'a ruff_python_ast::Expr) {
        if expr.is_call_expr() {
            let expr = expr.as_call_expr().unwrap();
            if expr.func.is_attribute_expr() {
                self.process_attribute_call(expr);
            } else if expr.func.is_name_expr()
                && self
                    .i18n_keys
                    .contains(expr.func.as_name_expr().unwrap().id.as_str())
            {
                self.process_name_call(expr);
            } else {
                // println!(
                //     "Ignoring {:#?}, {}, {}",
                //     expr.func,
                //     expr.func.is_name_expr(),
                //     &expr.func.as_name_expr().unwrap().id.as_str()
                // );
            }
        }

        // Every level goes through `descend`, here and in `nested_visits!`: the code may nest
        // deeper than the stack is.
        descend(self, |matcher| {
            ruff_python_ast::visitor::source_order::walk_expr(matcher, expr);
        });
    }

    nested_visits!();
}

impl<'a> I18nMatcher<'a> {
    pub(crate) fn new(
        code_path: PathBuf,
        source: &'a str,
        default_ftl_file: PathBuf,
        i18n_keys: &'a FastHashSet<String>,
        i18n_keys_prefix: &'a FastHashSet<String>,
        ignore_attributes: &'a FastHashSet<String>,
        ignore_kwargs: &'a FastHashSet<String>,
    ) -> Self {
        Self {
            code_path: Arc::new(code_path),
            default_ftl_file: Arc::new(default_ftl_file),
            i18n_keys,
            i18n_keys_prefix,
            ignore_attributes,
            ignore_kwargs,
            source,
            line_index: LineIndex::new(source),
            diagnostics: Vec::new(),
            fluent_keys: FastHashMap::default(),
            patterns: Vec::new(),
            site_key: None,
            sites: Vec::new(),
            nesting: Nesting::default(),
        }
    }

    /// Records in `sites` every call that names `key`.
    pub(crate) fn record_sites_of(mut self, key: &'a str) -> Self {
        self.site_key = Some(key);
        self
    }

    /// Records the call `expr` when it names the key `ftl rename` looks for.
    fn record_site(&mut self, expr: &ruff_python_ast::ExprCall, key: &str, form: KeySiteForm) {
        if self.site_key != Some(key) {
            return;
        }
        let arguments = &expr.arguments;
        let last_argument_end = arguments
            .args
            .iter()
            .map(Ranged::end)
            .chain(arguments.keywords.iter().map(Ranged::end))
            .max();
        let path = arguments
            .keywords
            .iter()
            .rfind(|kw| {
                kw.arg
                    .as_ref()
                    .is_some_and(|arg| arg.as_str() == consts::PATH_LITERAL)
            })
            .map(|kw| match kw.value.as_string_literal_expr() {
                Some(literal) if !literal.value.is_implicit_concatenated() => {
                    PathArgument::Literal(literal.range())
                }
                _ => PathArgument::Other,
            });
        let site = KeySite {
            form,
            location: self.code_location(expr),
            arguments: arguments.range(),
            last_argument_end,
            path,
        };
        self.sites.push(site);
    }

    /// The form of the key `i18n("key")` or `i18n.get("key")` passes as a plain key.
    fn literal_site_form(expr: &ruff_python_ast::ExprCall) -> Option<KeySiteForm> {
        let arg = expr.arguments.find_positional(0)?;
        if let Some(literal) = arg.as_string_literal_expr() {
            return Some(KeySiteForm::Literal(
                (!literal.value.is_implicit_concatenated()).then(|| literal.range()),
            ));
        }
        arg.as_f_string_expr()
            .map(|f_string| KeySiteForm::FString(f_string.range()))
    }

    /// The identifiers of the last `segments` attributes of the call's function, outermost last:
    /// the segments of the key `i18n.menu.title()` names.
    fn attribute_site_form(expr: &ruff_python_ast::ExprCall, segments: usize) -> KeySiteForm {
        let mut ranges = Vec::with_capacity(segments);
        let mut current = expr.func.as_ref();
        while let Some(attribute) = current.as_attribute_expr()
            && ranges.len() < segments
        {
            ranges.push(attribute.attr.range());
            current = &attribute.value;
        }
        ranges.reverse();
        KeySiteForm::Attributes(ranges)
    }
    #[inline]
    fn process_attribute_call(&mut self, expr: &'a ruff_python_ast::ExprCall) {
        let mut attrs: SmallVec<[&str; 8]> = SmallVec::new();
        let mut current_expr = expr.func.as_ref();

        while let Some(attribute_expr) = current_expr.as_attribute_expr() {
            attrs.push(attribute_expr.attr.as_str());
            current_expr = &attribute_expr.value;
        }

        if let Some(name_expr) = current_expr.as_name_expr() {
            self.process_attribute_name_call(expr, name_expr, attrs);
        }
    }
    #[inline]
    fn process_name_call(&mut self, expr: &ruff_python_ast::ExprCall) {
        self.add_key_argument(expr);
    }
    #[inline]
    fn process_attribute_name_call(
        &mut self,
        expr: &ruff_python_ast::ExprCall,
        attr: &ruff_python_ast::ExprName,
        mut attrs: SmallVec<[&str; 8]>,
    ) {
        if self.i18n_keys.contains(attr.id.as_str()) {
            self.process_i18n_key_call(expr, attrs);
        } else if self.i18n_keys_prefix.contains(attr.id.as_str())
            && attrs
                .last()
                .is_some_and(|last| self.i18n_keys.contains(*last))
        {
            // Remove the last attribute to handle cases where the prefix key is followed by a
            // valid i18n key.
            attrs.pop();
            self.process_i18n_key_call(expr, attrs);
        }
    }
    #[inline]
    fn process_i18n_key_call(
        &mut self,
        expr: &ruff_python_ast::ExprCall,
        attrs: SmallVec<[&str; 8]>,
    ) {
        match &attrs[..] {
            // `self.i18n("key")` with `self` as a prefix: the prefix step removed the only
            // attribute, so treat it like `i18n("key")`.
            [] => self.process_name_call(expr),
            [attr] if *attr == consts::GET_LITERAL => self.process_i18n_key_call_get_literal(expr),
            [.., last] => {
                let last = *last;
                self.process_i18n_key_call_attrs(expr, last, attrs);
            }
        }
    }
    #[inline]
    fn process_i18n_key_call_get_literal(&mut self, expr: &ruff_python_ast::ExprCall) {
        self.add_key_argument(expr);
    }

    /// Adds the key `i18n("key")` or `i18n.get("key")` passes, or its pattern for an f-string.
    fn add_key_argument(&mut self, expr: &ruff_python_ast::ExprCall) {
        match key_argument(expr) {
            Some(KeyArgument::Literal(key)) => {
                if self.site_key == Some(key.as_str())
                    && let Some(form) = Self::literal_site_form(expr)
                {
                    self.record_site(expr, &key, form);
                }
                self.add_fluent_key(expr, key);
            }
            Some(KeyArgument::Pattern(pattern)) => {
                let Some(ftl_path) = self.call_ftl_path(expr, &pattern) else {
                    return;
                };
                let key_pattern = KeyPattern {
                    pattern,
                    ftl_path: ftl_path.as_ref().clone(),
                    code_location: self.code_location(expr),
                };
                self.patterns.push(key_pattern);
            }
            None => {}
        }
    }

    /// The `.ftl` file a call puts its key in: `_path=` when it is a non-empty string, with the
    /// default file name added to a path without an extension; otherwise the default file.
    /// `None`, with an `invalid-path` diagnostic, when `_path=` does not name a `.ftl` file inside
    /// the locale directory.
    fn call_ftl_path(
        &mut self,
        expr: &ruff_python_ast::ExprCall,
        key: &str,
    ) -> Option<Arc<PathBuf>> {
        let path_literal = expr.arguments.keywords.iter().rev().find_map(|kw| {
            kw.arg
                .as_ref()
                .filter(|arg| arg.as_str() == consts::PATH_LITERAL)
                .and_then(|_| kw.value.as_string_literal_expr())
                .map(|literal| literal.value.to_str())
                .filter(|raw_path| !raw_path.is_empty())
        });
        let Some(raw_path) = path_literal else {
            return Some(self.default_ftl_file.clone());
        };

        // Only the names: `./menu.ftl` and `menu.ftl` must be the same file, or `extract` would
        // write it twice, once as each. `..` and absolute paths are refused below.
        //
        // `/` and `\` both separate directories, on every platform, as they do for the checks
        // below: `pages\menu.ftl` is the file `menu.ftl` in `pages` on Linux too, not a file
        // with a backslash in its name.
        let mut path = raw_path
            .split(['/', '\\'])
            .filter(|segment| !segment.is_empty() && *segment != ".")
            .collect::<PathBuf>();
        if path.extension().is_none() {
            path.push(self.default_ftl_file.as_ref());
        }
        let error = ftl_path::raw_ftl_path_error(raw_path).or_else(|| {
            (!ftl_path::is_ftl_file(&path)).then_some("is not a `.ftl` file or a directory")
        });
        if let Some(error) = error {
            self.diagnostics.push(ExtractionDiagnostic {
                kind: ExtractionDiagnosticKind::InvalidPath,
                key: Some(key.to_string()),
                message: format!(
                    "Fluent key {key:?} has _path={raw_path:?}, which {error}; it must name a .ftl \
                     file inside the locale directory"
                ),
                locations: vec![self.code_location(expr)],
            });
            return None;
        }
        Some(Arc::new(path))
    }
    #[inline]
    fn process_i18n_key_call_attrs(
        &mut self,
        expr: &ruff_python_ast::ExprCall,
        last: &str,
        attrs: SmallVec<[&str; 8]>,
    ) {
        if self.ignore_attributes.contains(last) {
            return;
        }

        // Calculate capacity for the new key string to avoid reallocations
        // Sum of lengths + number of separators
        let capacity = attrs.iter().map(|s| s.len()).sum::<usize>() + attrs.len().saturating_sub(1);
        let mut key = String::with_capacity(capacity);

        // Join in reverse order
        for (i, s) in attrs.iter().rev().enumerate() {
            if i > 0 {
                key.push('-');
            }
            key.push_str(s);
        }

        if self.site_key == Some(key.as_str()) {
            let form = Self::attribute_site_form(expr, attrs.len());
            self.record_site(expr, &key, form);
        }
        self.add_fluent_key(expr, key);
    }
    #[inline]
    fn create_fluent_key(
        &self,
        expr: &ruff_python_ast::ExprCall,
        key: String,
        path: Arc<PathBuf>,
    ) -> FluentKey {
        let mut kwargs: Vec<String> = Vec::new();
        let mut kwargs_unknown = None;

        for kw in &expr.arguments.keywords {
            let Some(arg) = kw.arg.as_ref() else {
                // `**something`: any variable may be passed, so the set is unknowable.
                kwargs_unknown.get_or_insert_with(|| self.code_location(expr));
                continue;
            };

            if arg.as_str() != consts::PATH_LITERAL && !self.ignore_kwargs.contains(arg.as_str()) {
                kwargs.push(arg.to_string());
            }
        }

        let mut fluent_key = FluentKey::new(
            self.code_path.clone(),
            key.clone(),
            FluentEntry::Message(code_message(key, kwargs)),
            path,
            None,
        );
        fluent_key.source_location = Some(self.code_location(expr));
        fluent_key.kwargs_unknown = kwargs_unknown;

        fluent_key
    }

    fn code_location(&self, expr: &ruff_python_ast::ExprCall) -> CodeLocation {
        let (line, column) = self
            .line_index
            .line_column(self.source, expr.range_start.to_usize());

        CodeLocation {
            path: self.code_path.as_ref().clone(),
            line,
            column,
        }
    }

    #[inline]
    fn add_fluent_key(&mut self, expr: &ruff_python_ast::ExprCall, key: String) {
        if !ftl_path::is_fluent_identifier(&key) {
            self.diagnostics.push(ExtractionDiagnostic {
                kind: ExtractionDiagnosticKind::InvalidKey,
                key: Some(key.clone()),
                message: format!(
                    "Fluent key {key:?} is not a valid identifier: it must start with a Latin \
                     letter and hold only Latin letters, digits, `-` and `_`"
                ),
                locations: vec![self.code_location(expr)],
            });
            return;
        }
        let Some(path) = self.call_ftl_path(expr, &key) else {
            return;
        };
        // A keyword argument becomes the variable `{ $name }` of the message. Python allows
        // names Fluent does not, `_count` or `имя`, and the message written for one would not
        // parse.
        let invalid_kwarg = expr.arguments.keywords.iter().find_map(|kw| {
            let name = kw.arg.as_ref()?.as_str();
            (name != consts::PATH_LITERAL
                && !self.ignore_kwargs.contains(name)
                && !ftl_path::is_fluent_identifier(name))
            .then_some(name)
        });
        if let Some(name) = invalid_kwarg {
            self.diagnostics.push(ExtractionDiagnostic {
                kind: ExtractionDiagnosticKind::InvalidKwarg,
                key: Some(key.clone()),
                message: format!(
                    "Fluent key {key:?} is called with the keyword argument {name:?}, which is \
                     not a valid Fluent variable name: it must start with a Latin letter and \
                     hold only Latin letters, digits, `-` and `_`; rename it, or list it in \
                     `ignore-kwargs` if it is not a variable of the message"
                ),
                locations: vec![self.code_location(expr)],
            });
            return;
        }
        let new_fluent_key = self.create_fluent_key(expr, key, path);

        // One lookup: most keys are new, and for those the name is copied either way.
        match self.fluent_keys.entry(new_fluent_key.key.clone()) {
            Entry::Occupied(mut kept) => {
                if let Some(conflict) = merge_key_occurrence(kept.get_mut(), new_fluent_key) {
                    self.diagnostics.push(conflict);
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(new_fluent_key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FluentEntry, FluentKey, I18nMatcher, code_message};
    use crate::ftl::code_extractor::kwargs_from_key;
    use crate::ftl::diagnostics::{ExtractionDiagnostic, ExtractionDiagnosticKind};
    use crate::ftl::utils::{FastHashMap, FastHashSet};
    use pretty_assertions::assert_eq;
    use ruff_python_ast::visitor::source_order::SourceOrderVisitor;
    use std::path::PathBuf;
    use std::sync::{Arc, LazyLock};

    static I18N: LazyLock<FastHashSet<String>> =
        LazyLock::new(|| FastHashSet::from_iter(["i18n".to_string()]));
    static EMPTY: LazyLock<FastHashSet<String>> = LazyLock::new(FastHashSet::default);

    fn run(source: &str) -> (FastHashMap<String, FluentKey>, Vec<ExtractionDiagnostic>) {
        let module = ruff_python_parser::parse_module(source).unwrap();
        let mut matcher = I18nMatcher::new(
            PathBuf::from("app.py"),
            source,
            PathBuf::from("_default.ftl"),
            &I18N,
            &EMPTY,
            &EMPTY,
            &EMPTY,
        );
        matcher.visit_body(module.suite());
        (matcher.fluent_keys, matcher.diagnostics)
    }

    #[test]
    fn test_code_message_sorts_kwargs_by_name() {
        let message = code_message(
            "k".to_string(),
            vec!["zeta".to_string(), "alpha".to_string(), "mid".to_string()],
        );
        let key = FluentKey::new(
            Arc::new(PathBuf::from("app.py")),
            "k".to_string(),
            FluentEntry::Message(message),
            Arc::new(PathBuf::from("_default.ftl")),
            None,
        );
        assert_eq!(kwargs_from_key(&key), vec!["alpha", "mid", "zeta"]);
    }

    #[test]
    fn test_same_kwargs_in_a_different_order_are_one_key() {
        let (keys, diagnostics) = run(
            "def f(i18n):\n    i18n.get(\"order\", a=1, b=2)\n    i18n.get(\"order\", b=2, a=1)\n",
        );

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(keys.len(), 1);
        assert_eq!(kwargs_from_key(&keys["order"]), vec!["a", "b"]);
    }

    #[test]
    fn test_different_kwargs_conflict_with_a_readable_message() {
        let (keys, diagnostics) = run(
            "def f(i18n):\n    i18n.get(\"order\", a=1, b=2)\n    i18n.get(\"order\", a=1, c=3)\n",
        );

        assert_eq!(keys.len(), 1);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].kind,
            ExtractionDiagnosticKind::KeyMessageConflict
        );
        assert_eq!(diagnostics[0].key.as_deref(), Some("order"));
        assert_eq!(diagnostics[0].locations.len(), 2);
        assert_eq!(
            diagnostics[0].message,
            "Fluent key order is used with different keyword arguments: a, b and a, c"
        );
        assert_eq!(
            diagnostics[0].to_string(),
            "[key-message-conflict] Fluent key order is used with different keyword arguments: a, b and a, c (app.py:2:5, app.py:3:5)"
        );
    }

    #[test]
    fn test_conflict_message_names_a_call_without_kwargs() {
        let (_, diagnostics) = run("i18n.get(\"k\")\ni18n.get(\"k\", a=1)\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].message,
            "Fluent key k is used with different keyword arguments: no keyword arguments and a"
        );
    }

    #[test]
    fn test_different_paths_still_conflict() {
        let (_, diagnostics) =
            run("i18n.get(\"k\", _path=\"one.ftl\")\ni18n.get(\"k\", _path=\"two.ftl\")\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].kind,
            ExtractionDiagnosticKind::KeyPathConflict
        );
    }

    fn location(line: usize, column: usize) -> crate::ftl::diagnostics::CodeLocation {
        crate::ftl::diagnostics::CodeLocation {
            path: PathBuf::from("app.py"),
            line,
            column,
        }
    }

    #[test]
    fn test_double_star_kwargs_mark_the_key_as_unverifiable() {
        let (keys, diagnostics) = run("i18n.get(\"welcome\", **data)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(keys.len(), 1);
        assert!(kwargs_from_key(&keys["welcome"]).is_empty());
        assert_eq!(keys["welcome"].kwargs_unknown, Some(location(1, 1)));
    }

    #[test]
    fn test_explicit_kwargs_next_to_double_star_are_kept() {
        let (keys, _) = run("i18n.get(\"k\", a=1, **data)\n");

        assert_eq!(kwargs_from_key(&keys["k"]), vec!["a"]);
        assert_eq!(keys["k"].kwargs_unknown, Some(location(1, 1)));
    }

    #[test]
    fn test_unverifiable_marker_is_carried_by_the_kept_occurrence() {
        // The first call is kept as the key; the marker comes from the second call.
        let (keys, diagnostics) = run("i18n.get(\"k\", a=1)\ni18n.get(\"k\", a=1, **data)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(keys["k"].source_location, Some(location(1, 1)));
        assert_eq!(keys["k"].kwargs_unknown, Some(location(2, 1)));
    }

    #[test]
    fn test_explicit_conflicts_are_still_reported_next_to_double_star() {
        let (keys, diagnostics) = run(
            "i18n.get(\"k\", a=1, b=2)\ni18n.get(\"k\", a=1, b=2, **data)\ni18n.get(\"k\", a=1, c=3)\n",
        );

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].kind,
            ExtractionDiagnosticKind::KeyMessageConflict
        );
        assert_eq!(
            diagnostics[0].message,
            "Fluent key k is used with different keyword arguments: a, b and a, c"
        );
        // The `**` call is neither compared nor named.
        assert_eq!(
            diagnostics[0].locations,
            vec![location(1, 1), location(3, 1)]
        );
        assert_eq!(keys["k"].kwargs_unknown, Some(location(2, 1)));
    }

    #[test]
    fn test_calls_without_a_key_are_still_skipped() {
        let (keys, diagnostics) = run("i18n.get(*args)\ni18n.get(**kw)\ni18n.get(\"k\", *rest)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys["k"].kwargs_unknown, None);
    }

    #[test]
    fn test_explicit_call_and_double_star_call_are_one_key() {
        let (keys, diagnostics) =
            run("i18n.get(\"welcome\", name=x)\ni18n.get(\"welcome\", **data)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(keys.len(), 1);
        assert_eq!(kwargs_from_key(&keys["welcome"]), vec!["name"]);
        assert_eq!(keys["welcome"].source_location, Some(location(1, 1)));
        assert_eq!(keys["welcome"].kwargs_unknown, Some(location(2, 1)));
        assert!(!keys["welcome"].kept_call_has_double_star());
    }

    #[test]
    fn test_explicit_call_wins_even_when_the_double_star_call_comes_first() {
        let (keys, diagnostics) =
            run("i18n.get(\"welcome\", **data)\ni18n.get(\"welcome\", name=x)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(kwargs_from_key(&keys["welcome"]), vec!["name"]);
        assert_eq!(keys["welcome"].source_location, Some(location(2, 1)));
        assert_eq!(keys["welcome"].kwargs_unknown, Some(location(1, 1)));
        assert!(!keys["welcome"].kept_call_has_double_star());
    }

    #[test]
    fn test_two_partial_double_star_calls_keep_the_first_by_location() {
        let (keys, diagnostics) =
            run("i18n.get(\"k\", b=2, **data)\ni18n.get(\"k\", a=1, **data)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(kwargs_from_key(&keys["k"]), vec!["b"]);
        assert_eq!(keys["k"].source_location, Some(location(1, 1)));
        assert_eq!(keys["k"].kwargs_unknown, Some(location(1, 1)));
        assert!(keys["k"].kept_call_has_double_star());
    }

    #[test]
    fn test_two_double_star_only_calls_have_no_variables() {
        let (keys, diagnostics) = run("i18n.get(\"k\", **data)\ni18n.get(\"k\", **other)\n");

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(kwargs_from_key(&keys["k"]).is_empty());
        assert_eq!(keys["k"].kwargs_unknown, Some(location(1, 1)));
        assert!(keys["k"].kept_call_has_double_star());
    }

    #[test]
    fn test_path_conflicts_ignore_double_star() {
        let (_, diagnostics) =
            run("i18n.get(\"k\", _path=\"one.ftl\", **data)\ni18n.get(\"k\", _path=\"two.ftl\")\n");

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].kind,
            ExtractionDiagnosticKind::KeyPathConflict
        );
    }

    #[test]
    fn test_a_term_carries_no_ignore_marker() {
        let term = FluentKey::new(
            Arc::new(PathBuf::new()),
            "brand".to_string(),
            FluentEntry::Term(fluent_syntax::ast::Term {
                id: fluent_syntax::ast::Identifier {
                    name: "brand".to_string(),
                },
                value: fluent_syntax::ast::Pattern { elements: vec![] },
                attributes: vec![],
                comment: Some(fluent_syntax::ast::Comment {
                    content: vec!["ftl-extract: ignore stale".to_string()],
                }),
            }),
            Arc::new(PathBuf::from("_default.ftl")),
            Some(0),
        );

        assert!(term.ignore_marker().is_none());
    }

    #[test]
    fn test_calls_without_a_literal_key_or_path_are_handled() {
        // A key that is not a string literal cannot be extracted.
        let (keys, diagnostics) = run("i18n(key_variable)\n");
        assert!(keys.is_empty());
        assert!(diagnostics.is_empty());

        // A `_path` that is not a string literal leaves the default file.
        let (keys, _) = run("i18n.get(\"hello\", _path=folder)\n");
        assert_eq!(*keys["hello"].path, PathBuf::from("_default.ftl"));

        // So does an empty `_path`.
        let (keys, _) = run("i18n.get(\"hello\", _path=\"\")\n");
        assert_eq!(*keys["hello"].path, PathBuf::from("_default.ftl"));
    }

    #[test]
    fn test_a_path_out_of_the_locale_is_refused_in_every_call_form() {
        for source in [
            "i18n.get(\"hello\", _path=\"../outside.ftl\")\n",
            "i18n(\"hello\", _path=\"/etc/hello.ftl\")\n",
            "i18n(\"hello\", _path=\"C:/hello.ftl\")\n",
            "i18n.hello(_path=\"pages/../../hello.ftl\")\n",
            "i18n.get(f\"hello-{x}\", _path=\"..\\\\hello.ftl\")\n",
            "i18n.get(\"hello\", _path=\"conftest.py\")\n",
        ] {
            let (keys, diagnostics) = run(source);
            assert!(keys.is_empty(), "{source}: {keys:?}");
            assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
            let diagnostic = &diagnostics[0];
            assert_eq!(diagnostic.kind, ExtractionDiagnosticKind::InvalidPath);
            assert_eq!(diagnostic.locations.len(), 1);
            assert!(
                diagnostic.message.contains("_path="),
                "{}",
                diagnostic.message
            );
        }
    }

    #[test]
    fn test_a_key_that_is_not_a_fluent_identifier_is_refused() {
        for (source, key) in [
            ("i18n.get(\"two words\")\n", "two words"),
            ("i18n(\"a\\nb = injected\")\n", "a\nb = injected"),
            ("i18n(\"\")\n", ""),
            ("i18n.привіт()\n", "привіт"),
        ] {
            let (keys, diagnostics) = run(source);
            assert!(keys.is_empty(), "{source}: {keys:?}");
            assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
            assert_eq!(diagnostics[0].kind, ExtractionDiagnosticKind::InvalidKey);
            assert_eq!(diagnostics[0].key.as_deref(), Some(key));
        }
    }

    #[test]
    fn test_keyword_arguments_that_are_not_fluent_variables_are_refused() {
        for (source, name) in [
            ("i18n.get(\"hello\", _count=1)\n", "_count"),
            ("i18n.get(\"hello\", имя=\"x\")\n", "имя"),
            ("i18n.hello(name=1, _x=2)\n", "_x"),
            ("i18n(\"hello\", __=2)\n", "__"),
        ] {
            let (keys, diagnostics) = run(source);
            assert!(keys.is_empty(), "{source}: {keys:?}");
            assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
            assert_eq!(diagnostics[0].kind, ExtractionDiagnosticKind::InvalidKwarg);
            assert_eq!(diagnostics[0].key.as_deref(), Some("hello"));
            assert!(
                diagnostics[0].message.contains(&format!("{name:?}")),
                "{}",
                diagnostics[0].message
            );
        }

        // Names Fluent accepts, `_path`, and `**kwargs` are fine.
        let (keys, diagnostics) = run(
            "i18n.get(\"a\", count=1, user_name=2, Name3=3, _path=\"menu.ftl\")\ni18n.get(\"b\", **values)\n",
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn test_an_ignored_keyword_argument_may_have_any_name() {
        let ignore_kwargs = FastHashSet::from_iter(["_count".to_string()]);
        let source = "i18n.get(\"hello\", _count=1, name=2)\n";
        let module = ruff_python_parser::parse_module(source).unwrap();
        let mut matcher = I18nMatcher::new(
            PathBuf::from("app.py"),
            source,
            PathBuf::from("_default.ftl"),
            &I18N,
            &EMPTY,
            &EMPTY,
            &ignore_kwargs,
        );
        matcher.visit_body(module.suite());

        assert!(matcher.diagnostics.is_empty(), "{:?}", matcher.diagnostics);
        assert_eq!(kwargs_from_key(&matcher.fluent_keys["hello"]), ["name"]);
    }

    #[test]
    fn test_paths_inside_the_locale_are_kept() {
        let (keys, diagnostics) =
            run("i18n.get(\"a\", _path=\"pages/main.ftl\")\ni18n.get(\"b\", _path=\"pages\")\n");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(*keys["a"].path, PathBuf::from("pages/main.ftl"));
        assert_eq!(*keys["b"].path, PathBuf::from("pages").join("_default.ftl"));
    }

    #[test]
    fn test_a_backslash_separates_directories_on_every_platform() {
        // On Linux `Path` takes `pages\main.ftl` for one name, which would be written as a file
        // with a backslash in its name, next to the `pages/main.ftl` the same code gets on
        // Windows.
        let (keys, diagnostics) = run(concat!(
            "i18n.get(\"a\", _path=\"pages\\\\main.ftl\")\n",
            "i18n.get(\"b\", _path=\"pages\\\\admin\")\n",
            "i18n.get(\"c\", _path=\".\\\\pages//main.ftl\")\n",
        ));
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        let names = |key: &str| {
            keys[key]
                .path
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("a"), ["pages", "main.ftl"]);
        assert_eq!(names("b"), ["pages", "admin", "_default.ftl"]);
        assert_eq!(names("c"), ["pages", "main.ftl"]);
    }

    /// The patterns of the f-string keys in `source`, with their files.
    fn patterns(source: &str) -> Vec<(String, PathBuf)> {
        let module = ruff_python_parser::parse_module(source).unwrap();
        let mut matcher = I18nMatcher::new(
            PathBuf::from("app.py"),
            source,
            PathBuf::from("_default.ftl"),
            &I18N,
            &EMPTY,
            &EMPTY,
            &EMPTY,
        );
        matcher.visit_body(module.suite());
        assert!(matcher.fluent_keys.is_empty(), "{:?}", matcher.fluent_keys);
        matcher
            .patterns
            .into_iter()
            .map(|pattern| (pattern.pattern, pattern.ftl_path))
            .collect()
    }

    #[test]
    fn test_f_string_keys_become_patterns() {
        let default = PathBuf::from("_default.ftl");
        assert_eq!(
            patterns("i18n.get(f\"status-{kind}\")\ni18n(f\"menu-{a}-title\", count=1)\n"),
            [
                ("status-*".to_string(), default.clone()),
                ("menu-*-title".to_string(), default.clone()),
            ]
        );
        // Adjacent placeholders are one `*`; conversions and format specs change nothing.
        assert_eq!(
            patterns("i18n.get(f\"a-{x!r}{y:>3}-b\")\n"),
            [("a-*-b".to_string(), default.clone())]
        );
        // Implicit concatenation with plain strings is one key.
        assert_eq!(
            patterns("i18n.get(\"menu-\" f\"{x}\" \"-title\")\n"),
            [("menu-*-title".to_string(), default.clone())]
        );
        // `_path` puts the pattern in its file, as for a plain key.
        assert_eq!(
            patterns("i18n.get(f\"page-{x}\", _path=\"pages\")\n"),
            [(
                "page-*".to_string(),
                PathBuf::from("pages").join("_default.ftl")
            )]
        );
        // A pattern that starts with a placeholder would match nearly any key.
        assert_eq!(
            patterns("i18n.get(f\"{x}-title\")\ni18n.get(f\"{x}\")\n"),
            []
        );
    }

    #[test]
    fn test_an_attribute_call_names_its_key_whatever_its_arguments() {
        let source = "i18n.menu(f\"x-{y}\")\n";
        let module = ruff_python_parser::parse_module(source).unwrap();
        let mut matcher = I18nMatcher::new(
            PathBuf::from("app.py"),
            source,
            PathBuf::from("_default.ftl"),
            &I18N,
            &EMPTY,
            &EMPTY,
            &EMPTY,
        );
        matcher.visit_body(module.suite());
        assert!(matcher.fluent_keys.contains_key("menu"));
        assert!(matcher.patterns.is_empty());
    }

    #[test]
    fn test_an_f_string_without_placeholders_is_a_plain_key() {
        let (keys, _) = run("i18n.get(f\"hello\")\ni18n.get(\"wor\" f\"ld\")\n");
        let mut names = keys.keys().cloned().collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["hello", "world"]);
    }
}
