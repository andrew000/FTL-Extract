//! Which `$variables` a Fluent entry needs from the code that formats it.
//!
//! The rules follow the Fluent spec as python-fluent implements it, so `ftl extract` and
//! `ftl check` agree on the same answer:
//!
//! - `{ $name }` in the pattern of the entry being formatted, in a selector, in a nested
//!   placeable or as a function argument (`{ NUMBER($count) }`) is a caller variable.
//! - `{ other }` pulls in the *value* of `other`; `{ other.attr }` pulls in only that attribute.
//! - `{ -term }` and `{ -term(case: "gen") }` pull in the term (or `{ -term.attr }` that
//!   attribute), but variables inside a term are resolved against the term's own call arguments
//!   only. They never come from the caller, whether the reference binds them, so nothing
//!   inside a term (including messages the term references) counts as a caller variable. The
//!   argument values of the reference itself are evaluated in the caller's scope and do count.
//! - Attributes of the entry being formatted are not visited unless
//!   [`VariableOptions::include_own_attributes`] is set: formatting `msg` renders `msg`'s value,
//!   not `msg.title`.
//!
//! Every (entry, attribute, scope) triple is visited at most once, so reference cycles terminate.
//! Unknown references are reported in [`CollectedVariables::unknown_references`] instead of
//! failing, so each caller decides whether they are an error.
//!
//! `fluent-bundle` at the pinned rev differs for one shape: after a nested term reference it
//! sets the local arguments to `None` instead of restoring the enclosing term's, so in
//! `-outer = { -inner } { $case }` it reads `$case` from the caller, whereas the spec binds it
//! to `-outer`'s own call arguments and this collector counts nothing.

use crate::FastHashSet;
use fluent_syntax::ast::{
    CallArguments, Expression, Identifier, InlineExpression, Message, Pattern, PatternElement, Term,
};

/// Lookup of the messages and terms an entry may reference.
pub trait FluentEntries {
    fn message(&self, id: &str) -> Option<&Message<String>>;
    fn term(&self, id: &str) -> Option<&Term<String>>;
}

/// How [`message_variables`] treats the message it starts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VariableOptions {
    /// Also count the variables used in the message's own attributes.
    pub include_own_attributes: bool,
}

/// A reference to a message or term that does not exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnknownReference {
    Message(String),
    Term(String),
}

/// The result of a traversal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectedVariables {
    /// Variables the caller has to pass.
    pub variables: FastHashSet<String>,
    /// Every message reached through a message reference, directly or transitively, including
    /// messages referenced from inside terms and messages that do not exist.
    pub referenced_messages: FastHashSet<String>,
    /// References that could not be resolved, in traversal order.
    pub unknown_references: Vec<UnknownReference>,
}

/// Collects the caller variables of `message`.
pub fn message_variables<E: FluentEntries>(
    entries: &E,
    message: &Message<String>,
    options: VariableOptions,
) -> CollectedVariables {
    let mut collector = Collector::new(entries);
    collector.visit_message(message, None, Scope::Caller);
    if options.include_own_attributes {
        for attribute in &message.attributes {
            collector.visit_message(message, Some(&attribute.id), Scope::Caller);
        }
    }
    collector.result
}

/// Collects the parameters of `term`: the variables its own value uses, which a reference has to
/// bind with call arguments. Terms the term references contribute nothing, as for messages.
pub fn term_variables<E: FluentEntries>(entries: &E, term: &Term<String>) -> CollectedVariables {
    let mut collector = Collector::new(entries);
    collector.visit_term(term, None, Scope::Caller);
    collector.result
}

/// The caller variables of several messages at once: for each of `messages`, in order, what
/// [`message_variables`] returns in [`CollectedVariables::variables`].
///
/// Asking for them one by one reads, for every message, everything it references, directly or
/// not. In a locale where each message references the next, that is the square of its size: a
/// few megabytes of such messages keep `ftl stub` busy for minutes. Here every pattern is read
/// once, and then each variable is handed to the messages that reach its pattern, so the work is
/// in proportion to the locale and to the answer.
pub fn variables_of_messages<'a, E: FluentEntries>(
    entries: &'a E,
    messages: impl IntoIterator<Item = &'a Message<String>>,
    options: VariableOptions,
) -> Vec<FastHashSet<String>> {
    let mut graph = VariableGraph::new(entries);

    // The patterns each message starts from: its value, and its attributes when they count.
    let roots: Vec<Result<Vec<usize>, CollectedVariables>> = messages
        .into_iter()
        .map(|message| {
            // References are resolved by name. A message that is not the one its name resolves
            // to, the other definition of a key defined twice, is not a pattern of the graph.
            let by_name = entries.message(&message.id.name);
            if !by_name.is_some_and(|by_name| std::ptr::eq(by_name, message)) {
                return Err(message_variables(entries, message, options));
            }
            let id = message.id.name.as_str();
            let attributes = if options.include_own_attributes {
                message.attributes.as_slice()
            } else {
                &[]
            };
            Ok(std::iter::once(None)
                .chain(attributes.iter().map(|attribute| Some(&attribute.id)))
                .filter_map(|attribute| graph.pattern(id, attribute))
                .collect())
        })
        .collect();

    let needed = graph.variables_by_pattern();
    roots
        .into_iter()
        .map(|root| match root {
            Ok(patterns) => patterns
                .into_iter()
                .flat_map(|pattern| &needed[pattern])
                .map(|variable| (*variable).to_string())
                .collect(),
            Err(collected) => collected.variables,
        })
        .collect()
}

/// The patterns of messages that are formatted with the caller's arguments, and which of them
/// reference which.
///
/// Terms are not part of it. A term is formatted with the arguments of its own reference, and
/// so is everything the term references: nothing below a term is a caller variable. The
/// arguments of a term reference are, and they belong to the pattern the reference is in.
struct VariableGraph<'a, E> {
    reader: Collector<'a, E>,
    /// (message id, attribute id) to the index of that pattern.
    index: crate::FastHashMap<(&'a str, Option<&'a str>), usize>,
    /// The variables each pattern uses itself.
    own: Vec<Vec<String>>,
    /// The patterns that reference each pattern.
    referenced_by: Vec<Vec<usize>>,
}

impl<'a, E: FluentEntries> VariableGraph<'a, E> {
    fn new(entries: &'a E) -> Self {
        Self {
            reader: Collector::new(entries),
            index: crate::FastHashMap::default(),
            own: Vec::new(),
            referenced_by: Vec::new(),
        }
    }

    /// The index of the value of the message `id`, or of its attribute, after reading it and
    /// everything it references. `None` when there is no such message or pattern.
    fn pattern(&mut self, id: &str, attribute: Option<&Identifier<String>>) -> Option<usize> {
        let (first, added) = self.enter(id, attribute)?;
        // Patterns that were just added and whose references are still to be followed. A chain
        // of references is as long as the locale, so this is a list and not recursion.
        let mut unread = Vec::from_iter(added.then_some(first));
        while let Some((pattern, node)) = unread.pop() {
            let frame = self.reader.read_pattern(pattern, Scope::Caller);
            self.own[node] = std::mem::take(&mut self.reader.result.variables)
                .into_iter()
                .collect();
            for reference in frame.references {
                let Reference::Message { id, attribute, .. } = reference else {
                    continue;
                };
                let Some((target, added)) = self.enter(&id.name, attribute) else {
                    continue;
                };
                self.referenced_by[target.1].push(node);
                if added {
                    unread.push(target);
                }
            }
        }
        Some(first.1)
    }

    /// The pattern of the message `id` or of its attribute with its index, and whether it was
    /// added by this call and is still to be read.
    fn enter(
        &mut self,
        id: &str,
        attribute: Option<&Identifier<String>>,
    ) -> Option<((&'a Pattern<String>, usize), bool)> {
        let message = self.reader.entries.message(id)?;
        let pattern = Collector::<E>::message_pattern(message, attribute)?;
        // The names as the message itself holds them, which live as long as the entries.
        let attribute = match attribute {
            None => None,
            Some(attribute) => Some(
                message
                    .attributes
                    .iter()
                    .find(|candidate| candidate.id.name == attribute.name)?
                    .id
                    .name
                    .as_str(),
            ),
        };
        let next = self.own.len();
        let node = *self
            .index
            .entry((message.id.name.as_str(), attribute))
            .or_insert(next);
        let added = node == next;
        if added {
            self.own.push(Vec::new());
            self.referenced_by.push(Vec::new());
        }
        Some(((pattern, node), added))
    }

    /// For each pattern, the variables it uses and the ones the patterns it references use,
    /// directly or not.
    fn variables_by_pattern(&self) -> Vec<Vec<&str>> {
        let mut used_in: crate::FastHashMap<&str, Vec<usize>> = crate::FastHashMap::default();
        for (node, variables) in self.own.iter().enumerate() {
            for variable in variables {
                used_in.entry(variable.as_str()).or_default().push(node);
            }
        }

        // A variable goes from the patterns that use it up to every pattern that reaches one of
        // them, each of which is visited once per variable: `reached` says for which variable a
        // pattern was last visited.
        let mut needed: Vec<Vec<&str>> = vec![Vec::new(); self.own.len()];
        let mut reached = vec![usize::MAX; self.own.len()];
        for (round, (variable, mut pending)) in used_in.into_iter().enumerate() {
            while let Some(node) = pending.pop() {
                if std::mem::replace(&mut reached[node], round) == round {
                    continue;
                }
                needed[node].push(variable);
                pending.extend(&self.referenced_by[node]);
            }
        }
        needed
    }
}

/// Whose arguments a `$variable` resolves against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Scope {
    /// The arguments passed by the code that formats the entry.
    Caller,
    /// The call arguments of an enclosing term reference; the caller's arguments are invisible.
    Term,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum EntryKind {
    Message,
    Term,
}

/// A reference found in a pattern, to follow once the pattern has been read.
#[derive(Clone, Copy)]
enum Reference<'a> {
    Message {
        id: &'a Identifier<String>,
        attribute: Option<&'a Identifier<String>>,
        scope: Scope,
    },
    Term {
        id: &'a Identifier<String>,
        attribute: Option<&'a Identifier<String>>,
    },
}

/// A pattern whose references are being followed: the references in source order, and how many
/// of them are done.
struct Frame<'a> {
    references: Vec<Reference<'a>>,
    next: usize,
}

struct Collector<'a, E> {
    entries: &'a E,
    result: CollectedVariables,
    /// (kind, entry id, attribute id, scope) already visited.
    visited: FastHashSet<(EntryKind, &'a str, Option<&'a str>, Scope)>,
}

impl<'a, E: FluentEntries> Collector<'a, E> {
    fn new(entries: &'a E) -> Self {
        Self {
            entries,
            result: CollectedVariables::default(),
            visited: FastHashSet::default(),
        }
    }

    fn visit_message(
        &mut self,
        message: &'a Message<String>,
        attribute: Option<&'a Identifier<String>>,
        scope: Scope,
    ) {
        if let Some(pattern) = self.enter_message(message, attribute, scope) {
            self.follow(pattern, scope);
        }
    }

    fn visit_term(
        &mut self,
        term: &'a Term<String>,
        attribute: Option<&'a Identifier<String>>,
        scope: Scope,
    ) {
        if let Some(pattern) = self.enter_term(term, attribute, scope) {
            self.follow(pattern, scope);
        }
    }

    /// The pattern to read for `message` or its attribute, unless there is none or it was read
    /// in this scope before.
    fn enter_message(
        &mut self,
        message: &'a Message<String>,
        attribute: Option<&'a Identifier<String>>,
        scope: Scope,
    ) -> Option<&'a Pattern<String>> {
        let pattern = Self::message_pattern(message, attribute)?;
        let attribute = attribute.map(|attribute| attribute.name.as_str());
        self.visited
            .insert((
                EntryKind::Message,
                message.id.name.as_str(),
                attribute,
                scope,
            ))
            .then_some(pattern)
    }

    /// As [`Self::enter_message`], for a term.
    fn enter_term(
        &mut self,
        term: &'a Term<String>,
        attribute: Option<&'a Identifier<String>>,
        scope: Scope,
    ) -> Option<&'a Pattern<String>> {
        let pattern = Self::term_pattern(term, attribute)?;
        let attribute = attribute.map(|attribute| attribute.name.as_str());
        self.visited
            .insert((EntryKind::Term, term.id.name.as_str(), attribute, scope))
            .then_some(pattern)
    }

    /// Reads `pattern` and everything it references, directly or not.
    ///
    /// References are followed with an explicit stack instead of recursion: a chain of messages
    /// that reference one another can be as long as the locale has messages, and recursion that
    /// deep overflows the stack. The order is the one recursion would give, depth first and in
    /// source order, which [`CollectedVariables::unknown_references`] promises.
    fn follow(&mut self, pattern: &'a Pattern<String>, scope: Scope) {
        let mut stack = vec![self.read_pattern(pattern, scope)];
        while let Some(frame) = stack.last_mut() {
            let Some(&reference) = frame.references.get(frame.next) else {
                stack.pop();
                continue;
            };
            frame.next += 1;

            let entered = match reference {
                Reference::Message {
                    id,
                    attribute,
                    scope,
                } => {
                    self.result.referenced_messages.insert(id.name.clone());
                    match self.entries.message(&id.name) {
                        Some(message) => self
                            .enter_message(message, attribute, scope)
                            .map(|pattern| (pattern, scope)),
                        None => {
                            self.result
                                .unknown_references
                                .push(UnknownReference::Message(id.name.clone()));
                            None
                        }
                    }
                }
                Reference::Term { id, attribute } => match self.entries.term(&id.name) {
                    Some(term) => self
                        .enter_term(term, attribute, Scope::Term)
                        .map(|pattern| (pattern, Scope::Term)),
                    None => {
                        self.result
                            .unknown_references
                            .push(UnknownReference::Term(id.name.clone()));
                        None
                    }
                },
            };
            if let Some((pattern, scope)) = entered {
                stack.push(self.read_pattern(pattern, scope));
            }
        }
    }

    /// Collects the variables of one pattern and lists its references, without following them.
    /// This recursion is only as deep as the placeables of the pattern nest, which the parser
    /// limits.
    fn read_pattern(&mut self, pattern: &'a Pattern<String>, scope: Scope) -> Frame<'a> {
        let mut references = Vec::new();
        self.visit_pattern(pattern, scope, &mut references);
        Frame {
            references,
            next: 0,
        }
    }

    /// The value of `message`, or the requested attribute. `None` for a message without a value
    /// or an attribute it does not have (the `references` check reports the latter).
    fn message_pattern<'m>(
        message: &'m Message<String>,
        attribute: Option<&Identifier<String>>,
    ) -> Option<&'m Pattern<String>> {
        match attribute {
            None => message.value.as_ref(),
            Some(attribute) => message
                .attributes
                .iter()
                .find(|candidate| candidate.id.name == attribute.name)
                .map(|attribute| &attribute.value),
        }
    }

    fn term_pattern<'t>(
        term: &'t Term<String>,
        attribute: Option<&Identifier<String>>,
    ) -> Option<&'t Pattern<String>> {
        match attribute {
            None => Some(&term.value),
            Some(attribute) => term
                .attributes
                .iter()
                .find(|candidate| candidate.id.name == attribute.name)
                .map(|attribute| &attribute.value),
        }
    }

    fn visit_pattern(
        &mut self,
        pattern: &'a Pattern<String>,
        scope: Scope,
        references: &mut Vec<Reference<'a>>,
    ) {
        for element in &pattern.elements {
            if let PatternElement::Placeable { expression } = element {
                self.visit_expression(expression, scope, references);
            }
        }
    }

    fn visit_expression(
        &mut self,
        expression: &'a Expression<String>,
        scope: Scope,
        references: &mut Vec<Reference<'a>>,
    ) {
        match expression {
            Expression::Inline(inline) => self.visit_inline(inline, scope, references),
            Expression::Select { selector, variants } => {
                self.visit_inline(selector, scope, references);
                for variant in variants {
                    self.visit_pattern(&variant.value, scope, references);
                }
            }
        }
    }

    fn visit_inline(
        &mut self,
        inline: &'a InlineExpression<String>,
        scope: Scope,
        references: &mut Vec<Reference<'a>>,
    ) {
        match inline {
            InlineExpression::VariableReference { id } => {
                if scope == Scope::Caller {
                    self.result.variables.insert(id.name.clone());
                }
            }
            InlineExpression::MessageReference { id, attribute } => {
                references.push(Reference::Message {
                    id,
                    attribute: attribute.as_ref(),
                    scope,
                });
            }
            InlineExpression::TermReference {
                id,
                attribute,
                arguments,
            } => {
                // The arguments come first, as they are evaluated before the term.
                if let Some(arguments) = arguments {
                    self.visit_call_arguments(arguments, scope, references);
                }
                references.push(Reference::Term {
                    id,
                    attribute: attribute.as_ref(),
                });
            }
            InlineExpression::FunctionReference { arguments, .. } => {
                self.visit_call_arguments(arguments, scope, references);
            }
            InlineExpression::Placeable { expression } => {
                self.visit_expression(expression, scope, references);
            }
            InlineExpression::StringLiteral { .. } | InlineExpression::NumberLiteral { .. } => {}
        }
    }

    /// Call arguments are evaluated where the call appears, so a `$variable` among them belongs
    /// to the current scope. Named values are literals by grammar; visiting them is harmless.
    fn visit_call_arguments(
        &mut self,
        arguments: &'a CallArguments<String>,
        scope: Scope,
        references: &mut Vec<Reference<'a>>,
    ) {
        for positional in &arguments.positional {
            self.visit_inline(positional, scope, references);
        }
        for named in &arguments.named {
            self.visit_inline(&named.value, scope, references);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CollectedVariables, FluentEntries, UnknownReference, VariableOptions, message_variables,
        term_variables, variables_of_messages,
    };
    use crate::FastHashMap;
    use fluent_syntax::ast::{Entry, Message, Resource, Term};
    use fluent_syntax::parser::parse;

    #[derive(Default)]
    struct Fixture {
        messages: FastHashMap<String, Message<String>>,
        terms: FastHashMap<String, Term<String>>,
    }

    impl Fixture {
        fn parse(source: &str) -> Self {
            let resource: Resource<String> = match parse(source.to_string()) {
                Ok(resource) => resource,
                Err((_, errors)) => panic!("fixture does not parse: {errors:?}"),
            };
            let mut fixture = Self::default();
            for entry in resource.body {
                match entry {
                    Entry::Message(message) => {
                        fixture.messages.insert(message.id.name.clone(), message);
                    }
                    Entry::Term(term) => {
                        fixture.terms.insert(term.id.name.clone(), term);
                    }
                    Entry::Junk { content } => panic!("junk in fixture: {content}"),
                    _ => {}
                }
            }
            fixture
        }

        fn message(&self, id: &str, include_own_attributes: bool) -> CollectedVariables {
            message_variables(
                self,
                &self.messages[id],
                VariableOptions {
                    include_own_attributes,
                },
            )
        }

        fn term(&self, id: &str) -> CollectedVariables {
            term_variables(self, &self.terms[id])
        }
    }

    impl FluentEntries for Fixture {
        fn message(&self, id: &str) -> Option<&Message<String>> {
            self.messages.get(id)
        }

        fn term(&self, id: &str) -> Option<&Term<String>> {
            self.terms.get(id)
        }
    }

    fn sorted(set: &crate::FastHashSet<String>) -> Vec<&str> {
        let mut names = set.iter().map(String::as_str).collect::<Vec<_>>();
        names.sort_unstable();
        names
    }

    #[test]
    fn plain_variables() {
        let fixture = Fixture::parse("msg = Hello { $username }, you have { $count } items\n");
        let collected = fixture.message("msg", false);
        assert_eq!(sorted(&collected.variables), ["count", "username"]);
        assert!(collected.referenced_messages.is_empty());
        assert!(collected.unknown_references.is_empty());
    }

    #[test]
    fn positional_function_argument() {
        let fixture = Fixture::parse("msg = You have { NUMBER($count) } items\n");
        assert_eq!(sorted(&fixture.message("msg", false).variables), ["count"]);
    }

    #[test]
    fn named_function_argument() {
        // Named values are literals by grammar, so the only variable is the positional one.
        let fixture =
            Fixture::parse("msg = { NUMBER($amount, minimumFractionDigits: 2) } { $unit }\n");
        assert_eq!(
            sorted(&fixture.message("msg", false).variables),
            ["amount", "unit"]
        );
    }

    #[test]
    fn function_in_selector() {
        let fixture = Fixture::parse(
            "msg =\n    { NUMBER($n) ->\n        [one] One item\n       *[other] Many items\n    }\n",
        );
        assert_eq!(sorted(&fixture.message("msg", false).variables), ["n"]);
    }

    #[test]
    fn nested_functions_and_placeables() {
        let fixture = Fixture::parse(
            "msg = { NUMBER(NUMBER($inner)) } {{ $nested }} { $sel ->\n    [a] { DATETIME($when) }\n   *[b] { { $deep } }\n}\n",
        );
        assert_eq!(
            sorted(&fixture.message("msg", false).variables),
            ["deep", "inner", "nested", "sel", "when"]
        );
    }

    #[test]
    fn term_with_parameters_binds_its_own_variables() {
        let fixture = Fixture::parse(
            "-brand =\n    { $case ->\n        [gen] Brand's\n       *[nom] Brand\n    }\nabout = About { -brand(case: \"gen\") }\n",
        );
        let collected = fixture.message("about", false);
        assert!(collected.variables.is_empty());
        assert!(collected.referenced_messages.is_empty());
        assert!(collected.unknown_references.is_empty());
    }

    #[test]
    fn term_without_arguments_needs_nothing_from_the_caller() {
        let fixture = Fixture::parse(
            "-brand =\n    { $case ->\n        [gen] Brand's\n       *[nom] Brand\n    }\nabout = About { -brand }\n",
        );
        assert!(fixture.message("about", false).variables.is_empty());
    }

    #[test]
    fn unbound_term_variable_is_not_a_caller_variable() {
        let fixture =
            Fixture::parse("-brand = Bot { $suffix }\nabout = About { -brand(case: \"gen\") }\n");
        assert!(fixture.message("about", false).variables.is_empty());
    }

    #[test]
    fn term_call_arguments_are_evaluated_in_the_caller_scope() {
        // Positional term arguments are not defined by the spec but parse; the resolver still
        // evaluates them where the reference appears.
        let fixture =
            Fixture::parse("-brand = Brand\nabout = About { -brand($who, case: \"gen\") }\n");
        assert_eq!(sorted(&fixture.message("about", false).variables), ["who"]);
    }

    #[test]
    fn message_referenced_from_a_term_is_in_term_scope_but_still_a_dependency() {
        let fixture = Fixture::parse(
            "-brand = { subtitle }\nsubtitle = Brand { $case }\nwrapper = { subtitle }\ntitle = { -brand(case: \"gen\") } { wrapper }\nonly-term = { -brand(case: \"gen\") }\n",
        );
        // Reached in term scope first, then again through `wrapper` in caller scope.
        let collected = fixture.message("title", false);
        assert_eq!(sorted(&collected.variables), ["case"]);
        assert_eq!(
            sorted(&collected.referenced_messages),
            ["subtitle", "wrapper"]
        );

        let collected = fixture.message("only-term", false);
        assert!(collected.variables.is_empty());
        assert_eq!(sorted(&collected.referenced_messages), ["subtitle"]);
    }

    #[test]
    fn term_attribute_reference() {
        let fixture = Fixture::parse(
            "-brand = Brand\n    .gender = { $g }\nmsg = { -brand.gender ->\n    [f] She\n   *[m] He\n}\n",
        );
        assert!(fixture.message("msg", false).variables.is_empty());
    }

    #[test]
    fn term_parameters() {
        let fixture =
            Fixture::parse("-inner = { $unit }\n-outer = { $case } { -inner(unit: \"x\") }\n");
        assert_eq!(sorted(&fixture.term("outer").variables), ["case"]);
        assert_eq!(sorted(&fixture.term("inner").variables), ["unit"]);
    }

    #[test]
    fn message_attribute_reference_follows_only_that_attribute() {
        let fixture = Fixture::parse(
            "b = B { $value }\n    .title = Title { $x }\n    .other = { $y }\na = See { b.title }\n",
        );
        let collected = fixture.message("a", false);
        assert_eq!(sorted(&collected.variables), ["x"]);
        assert_eq!(sorted(&collected.referenced_messages), ["b"]);
    }

    #[test]
    fn message_reference_follows_only_the_value() {
        let fixture =
            Fixture::parse("b = B { $value }\n    .title = Title { $x }\na = See { b }\n");
        assert_eq!(sorted(&fixture.message("a", false).variables), ["value"]);
    }

    #[test]
    fn unknown_attribute_of_a_known_message_contributes_nothing() {
        let fixture = Fixture::parse("b = B { $value }\na = See { b.missing }\n");
        let collected = fixture.message("a", false);
        assert!(collected.variables.is_empty());
        assert_eq!(sorted(&collected.referenced_messages), ["b"]);
        assert!(collected.unknown_references.is_empty());
    }

    #[test]
    fn own_attributes_are_an_option() {
        let fixture = Fixture::parse("b = B { $value }\n    .title = Title { $x }\n");
        assert_eq!(sorted(&fixture.message("b", false).variables), ["value"]);
        assert_eq!(
            sorted(&fixture.message("b", true).variables),
            ["value", "x"]
        );
    }

    #[test]
    fn own_attributes_of_a_valueless_message() {
        let fixture = Fixture::parse("b =\n    .title = Title { $x }\n");
        assert!(fixture.message("b", false).variables.is_empty());
        assert_eq!(sorted(&fixture.message("b", true).variables), ["x"]);
    }

    #[test]
    fn message_to_message_references() {
        let fixture = Fixture::parse("c = C { $z }\nb = B { $y } { c }\na = A { $x } { b }\n");
        let collected = fixture.message("a", false);
        assert_eq!(sorted(&collected.variables), ["x", "y", "z"]);
        assert_eq!(sorted(&collected.referenced_messages), ["b", "c"]);
    }

    #[test]
    fn reference_cycles_terminate_and_keep_term_scope() {
        let fixture = Fixture::parse(
            "a = { $x } { b }\nb = { $y } { a }\nself-ref = { self-ref } { $z }\n-t1 = { -t2 }\n-t2 = { -t1 } { $w }\nuses-terms = { -t1 }\n",
        );
        let collected = fixture.message("a", false);
        assert_eq!(sorted(&collected.variables), ["x", "y"]);
        assert_eq!(sorted(&collected.referenced_messages), ["a", "b"]);

        assert_eq!(sorted(&fixture.message("self-ref", false).variables), ["z"]);
        // `$w` follows the nested `{ -t1 }` inside `-t2` and stays a parameter of `-t2`, never a
        // caller variable of `uses-terms`. This is the spec's scoping (see
        // `variable_after_nested_term_reference_stays_in_term_scope`), chosen deliberately over
        // fluent-bundle, which would read `$w` from the caller there.
        assert!(fixture.message("uses-terms", false).variables.is_empty());
        assert!(fixture.term("t1").variables.is_empty());
        assert_eq!(sorted(&fixture.term("t2").variables), ["w"]);
    }

    #[test]
    fn variable_after_nested_term_reference_stays_in_term_scope() {
        // Fluent spec and python-fluent: `$case` in `-outer` is bound by `-outer`'s own call
        // arguments, also after the nested `{ -inner }`, so `m` renders `I x` and needs nothing
        // from the caller. fluent-bundle at the pinned rev drops the enclosing term's arguments
        // after a nested term reference and reports `Unknown variable: $case` instead; the
        // collector does not follow it there.
        let fixture = Fixture::parse(
            "-inner = I\n-outer = { -inner } { $case }\nm = { -outer(case: \"x\") }\n",
        );
        let collected = fixture.message("m", false);
        assert!(collected.variables.is_empty());
        assert!(collected.referenced_messages.is_empty());
        assert!(collected.unknown_references.is_empty());
        assert_eq!(sorted(&fixture.term("outer").variables), ["case"]);
    }

    #[test]
    fn missing_term_attribute_still_walks_the_variants() {
        // `-t.missing` resolves to no pattern (the `references` check reports it), but the
        // selector's variants are still the message's own text.
        let fixture = Fixture::parse(
            "-t = T\n    .known = K\nmsg = { -t.missing ->\n    [a] { $x }\n   *[b] { $y }\n}\n",
        );
        let collected = fixture.message("msg", false);
        assert_eq!(sorted(&collected.variables), ["x", "y"]);
        assert!(collected.unknown_references.is_empty());
    }

    #[test]
    fn unknown_references_are_reported_in_order() {
        let fixture = Fixture::parse("a = { missing } { -gone } { $x }\n");
        let collected = fixture.message("a", false);
        assert_eq!(sorted(&collected.variables), ["x"]);
        assert_eq!(sorted(&collected.referenced_messages), ["missing"]);
        assert_eq!(
            collected.unknown_references,
            vec![
                UnknownReference::Message("missing".to_string()),
                UnknownReference::Term("gone".to_string()),
            ]
        );
    }

    #[test]
    fn unknown_references_keep_depth_first_order_across_messages() {
        // `a` reaches `gone-2` through `b` before it gets to its own `gone-3`.
        let fixture = Fixture::parse(
            "a = { gone-1 } { b } { -t(c) } { gone-3 }\nb = { -gone-2 } { a }\nc = { gone-c }\n-t = { -gone-t }\n",
        );
        let collected = fixture.message("a", false);
        assert_eq!(
            collected.unknown_references,
            vec![
                UnknownReference::Message("gone-1".to_string()),
                UnknownReference::Term("gone-2".to_string()),
                UnknownReference::Message("gone-c".to_string()),
                UnknownReference::Term("gone-t".to_string()),
                UnknownReference::Message("gone-3".to_string()),
            ]
        );
        assert_eq!(
            sorted(&collected.referenced_messages),
            ["a", "b", "c", "gone-1", "gone-3", "gone-c"]
        );
    }

    #[test]
    fn a_reference_chain_as_long_as_the_locale_does_not_overflow_the_stack() {
        const LENGTH: usize = 200_000;
        let mut source = String::new();
        for index in 0..LENGTH {
            source.push_str(&format!(
                "k{index} = {{ $v{} }} {{ k{} }}\n",
                index % 3,
                index + 1
            ));
        }
        source.push_str(&format!(
            "-t = {{ k0 }}\nvia-term = {{ -t }}\nk{LENGTH} = end {{ $last }}\n"
        ));
        let fixture = Fixture::parse(&source);

        let collected = fixture.message("k0", true);
        assert_eq!(sorted(&collected.variables), ["last", "v0", "v1", "v2"]);
        assert_eq!(collected.referenced_messages.len(), LENGTH);
        assert!(collected.unknown_references.is_empty());

        let collected = fixture.message("via-term", false);
        assert!(collected.variables.is_empty());
        assert_eq!(collected.referenced_messages.len(), LENGTH + 1);
        assert_eq!(fixture.term("t").referenced_messages.len(), LENGTH + 1);
    }

    #[test]
    fn valueless_message_without_attributes_has_no_variables() {
        let fixture = Fixture::parse("b =\n    .title = T\na = { b }\n");
        let collected = fixture.message("a", false);
        assert!(collected.variables.is_empty());
        assert_eq!(sorted(&collected.referenced_messages), ["b"]);
    }

    /// Checks that every message of `fixture` gets the same variables from
    /// [`variables_of_messages`] as from [`message_variables`], with and without its attributes.
    fn assert_together_as_one_by_one(fixture: &Fixture, source: &str) {
        let mut ids: Vec<&String> = fixture.messages.keys().collect();
        ids.sort_unstable();
        for include_own_attributes in [false, true] {
            let options = VariableOptions {
                include_own_attributes,
            };
            let together = variables_of_messages(
                fixture,
                ids.iter().map(|id| &fixture.messages[id.as_str()]),
                options,
            );
            assert_eq!(together.len(), ids.len());
            for (id, together) in ids.iter().zip(&together) {
                let one_by_one = fixture.message(id, include_own_attributes).variables;
                assert_eq!(
                    sorted(together),
                    sorted(&one_by_one),
                    "variables of `{id}`, attributes: {include_own_attributes}, in:\n{source}"
                );
            }
        }
    }

    #[test]
    fn variables_of_messages_together_are_the_variables_one_by_one() {
        for source in [
            "msg = Hello { $username }, you have { $count } items\n",
            "a = { b } { $x }\nb = { c } { $y }\nc = { a } { $z }\n",
            "a = { a } { $x }\n",
            "b = B { $value }\n    .title = Title { $x }\n    .other = { $y }\na = See { b.title }\n",
            "b =\n    .title = Title { $x }\na = { b } { b.title } { b.missing } { nowhere }\n",
            "-brand = Brand { $inside } { leaks }\nleaks = { $never }\nabout = { -brand } { $own }\n",
            "-brand = Brand\nabout = { -brand(case: \"gen\") } { NUMBER($n) } { other }\nother = { $o }\n",
            "msg = { $sel ->\n    [a] { one }\n   *[b] { two.attr }\n}\none = { $a }\ntwo = Two\n    .attr = { $b } { msg }\n",
            "top = Top\n    .first = { $f } { mid }\n    .second = { $s }\nmid = { top.second } { $m }\n",
        ] {
            assert_together_as_one_by_one(&Fixture::parse(source), source);
        }
    }

    /// Random numbers for the test below, the same on every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }

        /// One placeable or a word, among `messages` messages and `terms` terms. Message and
        /// term numbers go one past the last, so some references are to nothing.
        fn piece(&mut self, messages: usize, terms: usize, out: &mut String) {
            let message = self.below(messages + 1);
            let term = self.below(terms + 1);
            let variable = self.below(6);
            match self.below(11) {
                0 | 1 => out.push_str("text"),
                2 | 3 => out.push_str(&format!("{{ $v{variable} }}")),
                4 | 5 => out.push_str(&format!("{{ m{message} }}")),
                6 => out.push_str(&format!("{{ m{message}.a }}")),
                7 => out.push_str(&format!("{{ -t{term} }}")),
                // A term attribute can only be a selector.
                8 => out.push_str(&format!(
                    "{{ -t{term}.a ->\n    [a] {{ $v{variable} }}\n   *[b] {{ m{message} }}\n}}"
                )),
                9 => out.push_str(&format!("{{ NUMBER($v{variable}) }}")),
                _ => out.push_str(&format!(
                    "{{ $v{variable} ->\n    [a] {{ m{message} }}\n   *[b] {{ $w{variable} }}\n}}"
                )),
            }
        }

        fn pattern(&mut self, messages: usize, terms: usize, out: &mut String) {
            for _ in 0..1 + self.below(3) {
                out.push(' ');
                self.piece(messages, terms, out);
            }
        }
    }

    #[test]
    fn variables_of_messages_together_are_the_variables_one_by_one_in_random_locales() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for _ in 0..400 {
            let messages = 1 + random.below(9);
            let terms = random.below(4);
            let mut source = String::new();
            for index in 0..messages {
                source.push_str(&format!("m{index} ="));
                // Some messages have no value, only an attribute.
                let valueless = random.below(6) == 0;
                if !valueless {
                    random.pattern(messages, terms, &mut source);
                }
                if valueless || random.below(3) == 0 {
                    source.push_str("\n    .a =");
                    random.pattern(messages, terms, &mut source);
                }
                source.push('\n');
            }
            for index in 0..terms {
                source.push_str(&format!("-t{index} ="));
                random.pattern(messages, terms, &mut source);
                if random.below(2) == 0 {
                    source.push_str("\n    .a =");
                    random.pattern(messages, terms, &mut source);
                }
                source.push('\n');
            }
            assert_together_as_one_by_one(&Fixture::parse(&source), &source);
        }
    }

    #[test]
    fn a_second_definition_of_a_message_keeps_its_own_variables() {
        // `entries` resolves `msg` to the first definition; the second is asked about as it is.
        let fixture = Fixture::parse("msg = { $first } { other }\nother = { $o } { msg }\n");
        let second = Fixture::parse("msg = { $second } { other }\n");
        let second = &second.messages["msg"];

        let together = variables_of_messages(
            &fixture,
            [second, &fixture.messages["msg"]],
            VariableOptions::default(),
        );

        let one_by_one = message_variables(&fixture, second, VariableOptions::default());
        assert_eq!(sorted(&together[0]), sorted(&one_by_one.variables));
        assert_eq!(sorted(&together[0]), ["o", "second"]);
        assert_eq!(sorted(&together[1]), ["first", "o"]);
    }

    #[test]
    fn the_variables_of_a_long_chain_of_messages_take_no_longer_than_the_chain() {
        // One by one, each of these messages reads the rest of the chain: twenty thousand
        // million patterns, which does not end in the time a test has.
        const LENGTH: usize = 200_000;
        let mut source = String::new();
        for index in 0..LENGTH {
            source.push_str(&format!("k{index} = {{ k{} }}\n", index + 1));
        }
        source.push_str(&format!("k{LENGTH} = end {{ $last }}\nalone = {{ $x }}\n"));
        let fixture = Fixture::parse(&source);

        let variables = variables_of_messages(
            &fixture,
            fixture.messages.values(),
            VariableOptions::default(),
        );

        assert_eq!(variables.len(), LENGTH + 2);
        for (message, variables) in fixture.messages.values().zip(&variables) {
            let expected = if message.id.name == "alone" {
                "x"
            } else {
                "last"
            };
            assert_eq!(sorted(variables), [expected], "{}", message.id.name);
        }
    }
}
