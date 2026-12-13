use crate::ftl::matcher::{FluentEntry, FluentKey};
use crate::ftl::utils::{FastHashMap, FastHashSet};
use anyhow::{Result, bail};
use common::{FluentEntries, UnknownReference, VariableOptions, message_variables, term_variables};
use fluent_syntax::ast::{
    Attribute, CallArguments, Expression, InlineExpression, Message, Pattern, PatternElement, Term,
};
use smallvec::SmallVec;

/// Collects the variables (`{ $name }`) a Fluent entry needs from the code that formats it,
/// following message and term references with the rules of [`common::message_variables`]:
/// function arguments and selectors count, `{ msg.attr }` pulls in only that attribute, and
/// nothing inside a term is a caller variable. The entry's own attributes are not counted, since
/// formatting a message renders its value only.
///
/// Messages reached through references are recorded in `depend_keys` so that the extractor keeps
/// them even when Python code never calls them directly.
///
/// Fails when an entry references a message or term that does not exist. Reference cycles are
/// tolerated.
///
/// One entry at a time, this reads everything the entry references; `extract` asks
/// [`ReferenceGraph`] about all the keys of a locale at once instead.
#[cfg(test)]
pub(crate) fn extract_kwargs(
    key: &FluentKey,
    terms: &FastHashMap<String, FluentKey>,
    all_fluent_keys: &FastHashMap<String, FluentKey>,
    depend_keys: &mut FastHashSet<String>,
) -> Result<FastHashSet<String>> {
    extract_kwargs_without(
        key,
        terms,
        all_fluent_keys,
        &FastHashSet::default(),
        depend_keys,
    )
}

/// [`extract_kwargs`] as if the messages named in `removed` were not in `all_fluent_keys`: a
/// reference to one of them is an unknown reference.
pub(crate) fn extract_kwargs_without(
    key: &FluentKey,
    terms: &FastHashMap<String, FluentKey>,
    all_fluent_keys: &FastHashMap<String, FluentKey>,
    removed: &FastHashSet<&str>,
    depend_keys: &mut FastHashSet<String>,
) -> Result<FastHashSet<String>> {
    let entries = StoredEntries {
        messages: all_fluent_keys,
        removed,
        terms,
    };

    let collected = match key.entry.as_ref() {
        FluentEntry::Message(message) => message_variables(
            &entries,
            message,
            VariableOptions {
                include_own_attributes: false,
            },
        ),
        FluentEntry::Term(term) => term_variables(&entries, term),
        _ => return Ok(FastHashSet::default()),
    };

    depend_keys.extend(collected.referenced_messages);

    if let Some(unknown) = collected.unknown_references.first() {
        let kind = match key.entry.as_ref() {
            FluentEntry::Term(_) => "Term",
            _ => "Message",
        };
        match unknown {
            UnknownReference::Message(name) => bail!(
                "{kind} `{}` in {} references unknown message `{name}`",
                key.key,
                key.path.display()
            ),
            UnknownReference::Term(name) => bail!(
                "{kind} `{}` in {} references unknown term `-{name}`",
                key.key,
                key.path.display()
            ),
        }
    }

    Ok(collected.variables)
}

/// The variables of a message whose value holds nothing but text and `{ $name }` placeables,
/// each name once, in order of first use; `None` for any other entry.
///
/// Such a message references nothing, so this is exactly what [`extract_kwargs_without`] would
/// collect, without its traversal state and without copying the names. Every key found in code
/// has this shape, and so do most stored messages, which then stay out of [`ReferenceGraph`].
pub(crate) fn simple_message_variables(key: &FluentKey) -> Option<SmallVec<[&str; 8]>> {
    let FluentEntry::Message(message) = key.entry.as_ref() else {
        return None;
    };
    let mut names: SmallVec<[&str; 8]> = SmallVec::new();
    let Some(pattern) = message.value.as_ref() else {
        return Some(names);
    };
    for element in &pattern.elements {
        match element {
            PatternElement::TextElement { .. } => {}
            PatternElement::Placeable {
                expression: Expression::Inline(InlineExpression::VariableReference { id }),
            } => {
                if !names.contains(&id.name.as_str()) {
                    names.push(id.name.as_str());
                }
            }
            PatternElement::Placeable { .. } => return None,
        }
    }
    Some(names)
}

/// Whether a pattern belongs to a message or to a term.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum EntryKind {
    Message,
    Term,
}

/// What a reference resolves to among the stored entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    /// There is no message or term of that name.
    Unknown,
    /// The entry exists but not the pattern: a message without a value, or an attribute the
    /// entry does not have. Formatting gives nothing for it and reports no error.
    Absent,
    /// The index of the pattern in the graph.
    Pattern(usize),
}

/// A reference found in a pattern.
#[derive(Clone, Copy)]
struct Reference<'a> {
    kind: EntryKind,
    name: &'a str,
    target: Target,
}

/// The groups of patterns that reference each other in a cycle, each listed after every group
/// it references.
struct SccOrder {
    /// The group of each pattern; `usize::MAX` for one not reached.
    component: Vec<usize>,
    /// The patterns of each group.
    members: Vec<Vec<usize>>,
}

/// A pattern of the graph: the value or an attribute of a message or of a term.
struct PatternNode<'a> {
    kind: EntryKind,
    pattern: &'a Pattern<String>,
    /// Every `$variable` the pattern itself uses, each once.
    variables: Vec<&'a str>,
    /// The references of the pattern, wherever they are in it.
    references: Vec<Reference<'a>>,
    /// The patterns that reference this one.
    referenced_by: Vec<usize>,
}

/// The stored patterns of a locale that the keys found in code reach, each read once, and which
/// of them reference which.
///
/// Asking [`extract_kwargs_without`] about the keys found in code one at a time reads, for each
/// key, everything it references, directly or not: for a chain of messages that each reference
/// the next, that is the square of the chain. Here a pattern is read the first time something
/// reaches it and never again, and what `extract` needs to know (the variables of each key,
/// whether it reaches an unknown reference, which messages are in use) comes from walks over
/// the graph, each in proportion to the graph or to its answer.
///
/// Reading a pattern adds everything it references, so the graph holds every pattern that one
/// of its patterns can reach. References are resolved as if nothing were removed: which
/// messages count as removed is a question asked of the graph, not built into it.
pub(crate) struct ReferenceGraph<'a> {
    messages: &'a FastHashMap<String, FluentKey>,
    terms: &'a FastHashMap<String, FluentKey>,
    /// The address of each pattern in the graph to its index.
    index: FastHashMap<*const Pattern<String>, usize>,
    patterns: Vec<PatternNode<'a>>,
    /// Patterns added and not read yet. A chain of references is as long as the locale, so this
    /// is a list and not recursion.
    unread: Vec<usize>,
}

impl<'a> ReferenceGraph<'a> {
    pub(crate) fn new(
        messages: &'a FastHashMap<String, FluentKey>,
        terms: &'a FastHashMap<String, FluentKey>,
    ) -> Self {
        #[cfg(test)]
        graphs_built::count();
        Self {
            messages,
            terms,
            index: FastHashMap::default(),
            patterns: Vec::new(),
            unread: Vec::new(),
        }
    }

    /// The index of the value of the stored message `name`, once it and everything it
    /// references are read. `None` when there is no such message or it has no value.
    pub(crate) fn message_value(&mut self, name: &str) -> Option<usize> {
        let Target::Pattern(index) = self.resolve(EntryKind::Message, name, None) else {
            return None;
        };
        self.read_added();
        Some(index)
    }

    /// The name as the map holds it, the value and the attributes of the stored message or
    /// term `name`.
    #[allow(clippy::type_complexity)]
    fn entry(
        &self,
        kind: EntryKind,
        name: &str,
    ) -> Option<(
        &'a str,
        Option<&'a Pattern<String>>,
        &'a [Attribute<String>],
    )> {
        match kind {
            EntryKind::Message => {
                let (name, key) = self.messages.get_key_value(name)?;
                let FluentEntry::Message(message) = key.entry.as_ref() else {
                    return None;
                };
                Some((name, message.value.as_ref(), &message.attributes))
            }
            EntryKind::Term => {
                let (name, key) = self.terms.get_key_value(name)?;
                let FluentEntry::Term(term) = key.entry.as_ref() else {
                    return None;
                };
                Some((name, Some(&term.value), &term.attributes))
            }
        }
    }

    /// What a reference to `name`, or to its `attribute`, points to; a pattern not in the
    /// graph yet is added, to be read.
    fn resolve(&mut self, kind: EntryKind, name: &str, attribute: Option<&str>) -> Target {
        let Some((_, value, attributes)) = self.entry(kind, name) else {
            return Target::Unknown;
        };
        // The first attribute of that name, as formatting picks it.
        let pattern = match attribute {
            None => value,
            Some(attribute) => attributes
                .iter()
                .find(|candidate| candidate.id.name == attribute)
                .map(|attribute| &attribute.value),
        };
        match pattern {
            Some(pattern) => Target::Pattern(self.add(kind, pattern)),
            None => Target::Absent,
        }
    }

    /// The index of `pattern`, which is added to be read if it is not in the graph yet.
    fn add(&mut self, kind: EntryKind, pattern: &'a Pattern<String>) -> usize {
        let next = self.patterns.len();
        let index = *self
            .index
            .entry(std::ptr::from_ref(pattern))
            .or_insert(next);
        if index == next {
            self.patterns.push(PatternNode {
                kind,
                pattern,
                variables: Vec::new(),
                references: Vec::new(),
                referenced_by: Vec::new(),
            });
            self.unread.push(index);
        }
        index
    }

    /// Reads every pattern that was added and not read yet, and what they reference.
    fn read_added(&mut self) {
        let mut found = Vec::new();
        while let Some(index) = self.unread.pop() {
            let pattern = self.patterns[index].pattern;
            #[cfg(test)]
            pattern_reads::count(pattern);
            let mut variables = Vec::new();
            read_pattern(pattern, &mut variables, &mut found);
            // Sorted rather than checked one by one, which for a pattern of many variables
            // would be the square of their number.
            variables.sort_unstable();
            variables.dedup();

            let mut references = Vec::with_capacity(found.len());
            for (kind, name, attribute) in found.drain(..) {
                let target = self.resolve(kind, name, attribute);
                if let Target::Pattern(target) = target {
                    self.patterns[target].referenced_by.push(index);
                }
                references.push(Reference { kind, name, target });
            }
            let node = &mut self.patterns[index];
            node.variables = variables;
            node.references = references;
        }
    }

    /// The message patterns that `index` references in the caller's scope: through message
    /// references, which formatting follows with the caller's arguments. A term reference
    /// leaves that scope, so nothing inside a term, nor what only a term reaches, counts.
    fn caller_references(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        self.patterns[index]
            .references
            .iter()
            .filter_map(|reference| match reference.target {
                Target::Pattern(target) if reference.kind == EntryKind::Message => Some(target),
                _ => None,
            })
    }

    /// For each of `roots`, a message pattern with at most how many variables the answer is
    /// wanted for: the variables the code formatting it has to pass, its own and those of the
    /// message patterns it references, directly or not, other than through a term; or `None`
    /// when there are more than that many.
    ///
    /// `extract` compares them with the variables a call passes, and a message that needs more
    /// variables than the call passes differs from it whatever they are, so a set is gathered
    /// only up to one past its limit. A pattern's limit is the largest of the roots that reach
    /// it, which is at least that of every pattern that reaches it, so a pattern over its limit
    /// puts everything that reaches it over theirs.
    ///
    /// The patterns that reference each other in a cycle need the same variables and are taken
    /// together, and such groups are worked out from the ones that reference nothing upwards,
    /// each from its own variables and the sets of the groups it references. A group keeps at
    /// most its limit plus one variables and merges at most that many from each reference, so
    /// work and memory are within the patterns and references reached from `roots`, each times
    /// one plus the largest limit of the roots that reach it.
    pub(crate) fn variables_within(&self, roots: &[(usize, usize)]) -> Vec<Option<Vec<&'a str>>> {
        let components = self.caller_components(roots.iter().map(|&(root, _)| root));
        let SccOrder { component, members } = components;

        // The limit of each group, from the roots down: Tarjan's order lists a group after
        // every group it references, so the reverse goes from the roots.
        let mut limit = vec![0; members.len()];
        for &(root, root_limit) in roots {
            let group = component[root];
            limit[group] = limit[group].max(root_limit);
        }
        for group in (0..members.len()).rev() {
            for &member in &members[group] {
                for target in self.caller_references(member) {
                    let referenced = component[target];
                    if referenced != group {
                        limit[referenced] = limit[referenced].max(limit[group]);
                    }
                }
            }
        }

        // The sets, from the groups that reference nothing up. Variables are numbered so that
        // `mark` can say whether a group already has one.
        let mut numbers: FastHashMap<&'a str, usize> = FastHashMap::default();
        let mut names: Vec<&'a str> = Vec::new();
        let mut mark: Vec<usize> = Vec::new();
        let mut sets: Vec<Option<Vec<usize>>> = Vec::with_capacity(members.len());
        // Adds `variable` to `set` unless it is there; whether `set` is still within `limit`.
        let add = |variable: usize,
                   set: &mut Vec<usize>,
                   mark: &mut [usize],
                   stamp: usize,
                   limit: usize| {
            #[cfg(test)]
            variable_pairs::count();
            if mark[variable] != stamp {
                mark[variable] = stamp;
                set.push(variable);
            }
            set.len() <= limit
        };
        for group in 0..members.len() {
            let stamp = group + 1;
            let mut set: Vec<usize> = Vec::new();
            let mut within = true;
            'members: for &member in &members[group] {
                for &name in &self.patterns[member].variables {
                    let variable = *numbers.entry(name).or_insert_with(|| {
                        names.push(name);
                        mark.push(0);
                        names.len() - 1
                    });
                    if !add(variable, &mut set, &mut mark, stamp, limit[group]) {
                        within = false;
                        break 'members;
                    }
                }
            }
            if within {
                'references: for &member in &members[group] {
                    for target in self.caller_references(member) {
                        let referenced = component[target];
                        if referenced == group {
                            continue;
                        }
                        let Some(referenced_set) = &sets[referenced] else {
                            within = false;
                            break 'references;
                        };
                        for &variable in referenced_set {
                            if !add(variable, &mut set, &mut mark, stamp, limit[group]) {
                                within = false;
                                break 'references;
                            }
                        }
                    }
                }
            }
            sets.push(within.then_some(set));
        }

        roots
            .iter()
            .map(|&(root, _)| {
                sets[component[root]]
                    .as_ref()
                    .map(|set| set.iter().map(|&variable| names[variable]).collect())
            })
            .collect()
    }

    /// The groups of message patterns, reachable from `roots` in the caller's scope, that
    /// reference each other in a cycle, by Tarjan's algorithm, which lists a group only after
    /// every group it references. Without recursion: a chain of references is as long as the
    /// locale.
    fn caller_components(&self, roots: impl IntoIterator<Item = usize>) -> SccOrder {
        const UNSEEN: usize = usize::MAX;
        let count = self.patterns.len();
        let mut order = vec![UNSEEN; count];
        let mut low = vec![0; count];
        let mut on_stack = vec![false; count];
        let mut component = vec![UNSEEN; count];
        let mut stack: Vec<usize> = Vec::new();
        let mut members: Vec<Vec<usize>> = Vec::new();
        let mut next_order = 0;

        for root in roots {
            if order[root] != UNSEEN {
                continue;
            }
            // Each entry is a pattern being visited and how many of its references are followed.
            let mut calls: Vec<(usize, usize)> = Vec::new();
            let mut pending = Some(root);
            loop {
                if let Some(pattern) = pending.take() {
                    order[pattern] = next_order;
                    low[pattern] = next_order;
                    next_order += 1;
                    stack.push(pattern);
                    on_stack[pattern] = true;
                    calls.push((pattern, 0));
                }
                let Some((pattern, followed)) = calls.last_mut() else {
                    break;
                };
                let pattern = *pattern;
                let reference = self.patterns[pattern].references.get(*followed);
                if let Some(reference) = reference {
                    *followed += 1;
                    let Target::Pattern(target) = reference.target else {
                        continue;
                    };
                    if reference.kind != EntryKind::Message {
                        continue;
                    }
                    if order[target] == UNSEEN {
                        pending = Some(target);
                    } else if on_stack[target] {
                        low[pattern] = low[pattern].min(order[target]);
                    }
                    continue;
                }
                calls.pop();
                if let Some((caller, _)) = calls.last() {
                    low[*caller] = low[*caller].min(low[pattern]);
                }
                if low[pattern] == order[pattern] {
                    let group = members.len();
                    let mut group_members = Vec::new();
                    while let Some(member) = stack.pop() {
                        on_stack[member] = false;
                        component[member] = group;
                        group_members.push(member);
                        if member == pattern {
                            break;
                        }
                    }
                    members.push(group_members);
                }
            }
        }
        SccOrder { component, members }
    }

    /// For each pattern, whether it reaches, directly or not, a reference to a message or term
    /// that does not exist or to a message in `removed`: whether [`extract_kwargs_without`]
    /// fails for a message whose value it is.
    ///
    /// A reference to a removed message is not followed there, which changes nothing here: the
    /// pattern holding it reaches an unknown reference already.
    pub(crate) fn reaches_unknown(&self, removed: &FastHashSet<&str>) -> Vec<bool> {
        let is_unknown = |reference: &Reference| {
            reference.target == Target::Unknown
                || (reference.kind == EntryKind::Message
                    && !removed.is_empty()
                    && removed.contains(reference.name))
        };
        let mut reaches = vec![false; self.patterns.len()];
        let mut pending: Vec<usize> = Vec::new();
        for (index, node) in self.patterns.iter().enumerate() {
            if node.references.iter().any(is_unknown) {
                reaches[index] = true;
                pending.push(index);
            }
        }
        while let Some(index) = pending.pop() {
            for &by in &self.patterns[index].referenced_by {
                if !reaches[by] {
                    reaches[by] = true;
                    pending.push(by);
                }
            }
        }
        reaches
    }

    /// The messages in use, as `extract` keeps them: every message referenced from a pattern
    /// that one of `formatted` reaches, and then every message that can be reached from
    /// `roots` or from those, through references in values and in attributes, of messages
    /// and of terms alike. A message in `removed` is in use when something references it, but
    /// what it references is not followed.
    ///
    /// `formatted` are the patterns walked for their variables. The second walk takes in
    /// whole entries: formatting `btn` with `.title = { tooltip }` leaves the attribute out,
    /// but `ftl check --check stale` counts `tooltip` as used, and so does `extract`, so that
    /// it does not comment out what `check` then reports as a missing reference.
    pub(crate) fn messages_in_use(
        &mut self,
        formatted: &[usize],
        roots: impl IntoIterator<Item = &'a str>,
        removed: &FastHashSet<&str>,
    ) -> FastHashSet<&'a str> {
        let mut in_use: FastHashSet<&'a str> = FastHashSet::default();
        let mut seen = vec![false; self.patterns.len()];
        let mut pending: Vec<usize> = Vec::new();
        for &index in formatted {
            if !std::mem::replace(&mut seen[index], true) {
                pending.push(index);
            }
        }
        while let Some(index) = pending.pop() {
            for reference in &self.patterns[index].references {
                if reference.kind == EntryKind::Message {
                    in_use.insert(reference.name);
                }
                if let Target::Pattern(target) = reference.target
                    && !std::mem::replace(&mut seen[target], true)
                {
                    pending.push(target);
                }
            }
        }

        let messages = self.messages;
        let mut visited: FastHashSet<(EntryKind, &'a str)> = roots
            .into_iter()
            .chain(
                in_use
                    .iter()
                    .copied()
                    .filter(|name| messages.contains_key(*name)),
            )
            .map(|name| (EntryKind::Message, name))
            .collect();
        let mut pending: Vec<(EntryKind, &'a str)> = visited.iter().copied().collect();
        let mut entry_patterns: Vec<usize> = Vec::new();
        while let Some((kind, name)) = pending.pop() {
            if kind == EntryKind::Message && !removed.is_empty() && removed.contains(name) {
                continue;
            }
            let Some((_, value, attributes)) = self.entry(kind, name) else {
                continue;
            };
            entry_patterns.clear();
            entry_patterns.extend(value.map(|value| self.add(kind, value)));
            for attribute in attributes {
                entry_patterns.push(self.add(kind, &attribute.value));
            }
            self.read_added();

            for &index in &entry_patterns {
                for reference in &self.patterns[index].references {
                    if reference.kind == EntryKind::Message {
                        in_use.insert(reference.name);
                    }
                    if visited.insert((reference.kind, reference.name)) {
                        pending.push((reference.kind, reference.name));
                    }
                }
            }
        }
        in_use
    }
}

/// Collects the variables and lists the references of `pattern`, wherever they are in it: in a
/// placeable, a selector, a variant or the arguments of a call. Only as deep as the pattern
/// nests, which the parser limits.
fn read_pattern<'a>(
    pattern: &'a Pattern<String>,
    variables: &mut Vec<&'a str>,
    references: &mut Vec<(EntryKind, &'a str, Option<&'a str>)>,
) {
    for element in &pattern.elements {
        if let PatternElement::Placeable { expression } = element {
            read_expression(expression, variables, references);
        }
    }
}

fn read_expression<'a>(
    expression: &'a Expression<String>,
    variables: &mut Vec<&'a str>,
    references: &mut Vec<(EntryKind, &'a str, Option<&'a str>)>,
) {
    match expression {
        Expression::Inline(inline) => read_inline(inline, variables, references),
        Expression::Select { selector, variants } => {
            read_inline(selector, variables, references);
            for variant in variants {
                read_pattern(&variant.value, variables, references);
            }
        }
    }
}

fn read_inline<'a>(
    inline: &'a InlineExpression<String>,
    variables: &mut Vec<&'a str>,
    references: &mut Vec<(EntryKind, &'a str, Option<&'a str>)>,
) {
    match inline {
        InlineExpression::VariableReference { id } => variables.push(id.name.as_str()),
        InlineExpression::MessageReference { id, attribute } => references.push((
            EntryKind::Message,
            id.name.as_str(),
            attribute.as_ref().map(|attribute| attribute.name.as_str()),
        )),
        InlineExpression::TermReference {
            id,
            attribute,
            arguments,
        } => {
            // The arguments are evaluated where the reference is, so their variables belong
            // to this pattern.
            if let Some(arguments) = arguments {
                read_arguments(arguments, variables, references);
            }
            references.push((
                EntryKind::Term,
                id.name.as_str(),
                attribute.as_ref().map(|attribute| attribute.name.as_str()),
            ));
        }
        InlineExpression::FunctionReference { arguments, .. } => {
            read_arguments(arguments, variables, references);
        }
        InlineExpression::Placeable { expression } => {
            read_expression(expression, variables, references);
        }
        InlineExpression::StringLiteral { .. } | InlineExpression::NumberLiteral { .. } => {}
    }
}

fn read_arguments<'a>(
    arguments: &'a CallArguments<String>,
    variables: &mut Vec<&'a str>,
    references: &mut Vec<(EntryKind, &'a str, Option<&'a str>)>,
) {
    for positional in &arguments.positional {
        read_inline(positional, variables, references);
    }
    for named in &arguments.named {
        read_inline(&named.value, variables, references);
    }
}

/// How many times [`ReferenceGraph`] read each pattern on this thread, by its address.
#[cfg(test)]
pub(crate) mod pattern_reads {
    use crate::ftl::utils::FastHashMap;
    use fluent_syntax::ast::Pattern;
    use std::cell::RefCell;

    thread_local! {
        static READS: RefCell<FastHashMap<usize, usize>> = RefCell::default();
    }

    pub(super) fn count(pattern: &Pattern<String>) {
        READS.with_borrow_mut(|reads| {
            *reads.entry(std::ptr::from_ref(pattern).addr()).or_default() += 1;
        });
    }

    /// The reads counted so far, which start again from nothing.
    pub(crate) fn take() -> FastHashMap<usize, usize> {
        READS.take()
    }
}

/// How many (pattern, variable) pairs [`ReferenceGraph::variables_within`] took up on this
/// thread: every variable it added to a set or found already there.
#[cfg(test)]
pub(crate) mod variable_pairs {
    use std::cell::Cell;

    thread_local! {
        static PAIRS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn count() {
        PAIRS.set(PAIRS.get() + 1);
    }

    /// The pairs counted so far, which start again from nothing.
    pub(crate) fn take() -> usize {
        PAIRS.take()
    }
}

/// How many times [`ReferenceGraph::new`] ran on this thread.
#[cfg(test)]
pub(crate) mod graphs_built {
    use std::cell::Cell;

    thread_local! {
        static GRAPHS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn count() {
        GRAPHS.set(GRAPHS.get() + 1);
    }

    /// The graphs counted so far, which start again from nothing.
    pub(crate) fn take() -> usize {
        GRAPHS.take()
    }
}

/// The walk `extract` made over the messages of a locale before [`ReferenceGraph`], kept to
/// check the graph against.
#[cfg(test)]
pub(crate) mod one_by_one {
    use crate::ftl::matcher::{FluentEntry, FluentKey};
    use crate::ftl::utils::{FastHashMap, FastHashSet};
    use fluent_syntax::ast::{
        CallArguments, Expression, InlineExpression, Pattern, PatternElement,
    };

    /// Adds to `depend_keys` every message that can be reached from the messages named in `roots`
    /// through references in values and in attributes, of messages and of terms alike.
    ///
    /// [`super::extract_kwargs`] follows a message the way formatting it does, which leaves out its
    /// own attributes: right for its variables, but a message only an attribute references, as in
    /// `btn = Button` with `.title = { tooltip }`, is still in use. `ftl check --check stale`
    /// counts it as used, and this walks the same graph, so `extract` does not comment out what
    /// `check` then reports as a missing reference.
    ///
    /// Messages in `removed` are treated as absent, and a reference to something that does not
    /// exist is skipped: reporting it is not this function's part.
    pub(crate) fn extend_with_attribute_dependencies<'a>(
        roots: impl IntoIterator<Item = &'a str>,
        terms: &'a FastHashMap<String, FluentKey>,
        all_fluent_keys: &'a FastHashMap<String, FluentKey>,
        removed: &FastHashSet<&str>,
        depend_keys: &mut FastHashSet<String>,
    ) {
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        enum Node<'a> {
            Message(&'a str),
            Term(&'a str),
        }

        // An explicit stack: a chain of references can be as long as the locale has messages.
        let mut pending: Vec<Node<'a>> = roots.into_iter().map(Node::Message).collect();
        let mut visited: FastHashSet<Node<'a>> = pending.iter().copied().collect();
        let mut references = Vec::new();

        while let Some(node) = pending.pop() {
            match node {
                Node::Message(name) => {
                    if removed.contains(name) {
                        continue;
                    }
                    let Some(FluentEntry::Message(message)) =
                        all_fluent_keys.get(name).map(|key| key.entry.as_ref())
                    else {
                        continue;
                    };
                    if let Some(pattern) = &message.value {
                        collect_references(pattern, &mut references);
                    }
                    for attribute in &message.attributes {
                        collect_references(&attribute.value, &mut references);
                    }
                }
                Node::Term(name) => {
                    let Some(FluentEntry::Term(term)) =
                        terms.get(name).map(|key| key.entry.as_ref())
                    else {
                        continue;
                    };
                    collect_references(&term.value, &mut references);
                    for attribute in &term.attributes {
                        collect_references(&attribute.value, &mut references);
                    }
                }
            }

            for reference in references.drain(..) {
                let node = match reference {
                    Reference::Message(name) => {
                        if !depend_keys.contains(name) {
                            depend_keys.insert(name.to_string());
                        }
                        Node::Message(name)
                    }
                    Reference::Term(name) => Node::Term(name),
                };
                if visited.insert(node) {
                    pending.push(node);
                }
            }
        }
    }

    /// A message or term a pattern references.
    enum Reference<'a> {
        Message(&'a str),
        Term(&'a str),
    }

    /// Lists the references of `pattern`, wherever they are: in a placeable, a selector, a variant
    /// or the arguments of a call. Only as deep as the pattern nests, which the parser limits.
    fn collect_references<'a>(pattern: &'a Pattern<String>, references: &mut Vec<Reference<'a>>) {
        for element in &pattern.elements {
            if let PatternElement::Placeable { expression } = element {
                collect_expression_references(expression, references);
            }
        }
    }

    fn collect_expression_references<'a>(
        expression: &'a Expression<String>,
        references: &mut Vec<Reference<'a>>,
    ) {
        match expression {
            Expression::Inline(inline) => collect_inline_references(inline, references),
            Expression::Select { selector, variants } => {
                collect_inline_references(selector, references);
                for variant in variants {
                    collect_references(&variant.value, references);
                }
            }
        }
    }

    fn collect_inline_references<'a>(
        inline: &'a InlineExpression<String>,
        references: &mut Vec<Reference<'a>>,
    ) {
        match inline {
            InlineExpression::MessageReference { id, .. } => {
                references.push(Reference::Message(id.name.as_str()));
            }
            InlineExpression::TermReference { id, arguments, .. } => {
                references.push(Reference::Term(id.name.as_str()));
                if let Some(arguments) = arguments {
                    collect_argument_references(arguments, references);
                }
            }
            InlineExpression::FunctionReference { arguments, .. } => {
                collect_argument_references(arguments, references);
            }
            InlineExpression::Placeable { expression } => {
                collect_expression_references(expression, references);
            }
            InlineExpression::StringLiteral { .. }
            | InlineExpression::NumberLiteral { .. }
            | InlineExpression::VariableReference { .. } => {}
        }
    }

    fn collect_argument_references<'a>(
        arguments: &'a CallArguments<String>,
        references: &mut Vec<Reference<'a>>,
    ) {
        for positional in &arguments.positional {
            collect_inline_references(positional, references);
        }
        for named in &arguments.named {
            collect_inline_references(&named.value, references);
        }
    }
}

/// The stored keys of one locale, seen as a lookup for the collector.
struct StoredEntries<'a> {
    messages: &'a FastHashMap<String, FluentKey>,
    /// Messages to treat as absent although `messages` still holds them.
    removed: &'a FastHashSet<&'a str>,
    terms: &'a FastHashMap<String, FluentKey>,
}

impl FluentEntries for StoredEntries<'_> {
    fn message(&self, id: &str) -> Option<&Message<String>> {
        if !self.removed.is_empty() && self.removed.contains(id) {
            return None;
        }
        let FluentEntry::Message(message) = self.messages.get(id)?.entry.as_ref() else {
            return None;
        };
        Some(message)
    }

    fn term(&self, id: &str) -> Option<&Term<String>> {
        let FluentEntry::Term(term) = self.terms.get(id)?.entry.as_ref() else {
            return None;
        };
        Some(term)
    }
}

#[cfg(test)]
mod tests {
    use super::{extract_kwargs, simple_message_variables};
    use crate::ftl::matcher::{FluentEntry, FluentKey};
    use crate::ftl::utils::{FastHashMap, FastHashSet};
    use fluent_syntax::ast::{
        Attribute, CallArguments, Expression, Identifier, InlineExpression, Message, Pattern,
        PatternElement, Term, Variant, VariantKey,
    };
    use std::path::PathBuf;
    use std::sync::Arc;

    fn identifier(name: &str) -> Identifier<String> {
        Identifier {
            name: name.to_string(),
        }
    }

    fn variable(name: &str) -> PatternElement<String> {
        PatternElement::Placeable {
            expression: Expression::Inline(InlineExpression::VariableReference {
                id: identifier(name),
            }),
        }
    }

    fn message_reference(name: &str) -> PatternElement<String> {
        PatternElement::Placeable {
            expression: Expression::Inline(InlineExpression::MessageReference {
                id: identifier(name),
                attribute: None,
            }),
        }
    }

    fn attribute_reference(name: &str, attribute: &str) -> PatternElement<String> {
        PatternElement::Placeable {
            expression: Expression::Inline(InlineExpression::MessageReference {
                id: identifier(name),
                attribute: Some(identifier(attribute)),
            }),
        }
    }

    fn term_reference(name: &str) -> PatternElement<String> {
        PatternElement::Placeable {
            expression: Expression::Inline(InlineExpression::TermReference {
                id: identifier(name),
                attribute: None,
                arguments: None::<CallArguments<String>>,
            }),
        }
    }

    /// `{ NAME($variable) }`
    fn function_call(name: &str, variable: &str) -> PatternElement<String> {
        PatternElement::Placeable {
            expression: Expression::Inline(InlineExpression::FunctionReference {
                id: identifier(name),
                arguments: CallArguments {
                    positional: vec![InlineExpression::VariableReference {
                        id: identifier(variable),
                    }],
                    named: vec![],
                },
            }),
        }
    }

    fn select(
        selector: &str,
        variant_elements: Vec<PatternElement<String>>,
    ) -> PatternElement<String> {
        PatternElement::Placeable {
            expression: Expression::Select {
                selector: InlineExpression::VariableReference {
                    id: identifier(selector),
                },
                variants: vec![Variant {
                    key: VariantKey::Identifier {
                        name: "other".to_string(),
                    },
                    value: Pattern {
                        elements: variant_elements,
                    },
                    default: true,
                }],
            },
        }
    }

    fn message(name: &str, elements: Vec<PatternElement<String>>) -> FluentKey {
        message_with_attributes(name, elements, vec![])
    }

    fn message_with_attributes(
        name: &str,
        elements: Vec<PatternElement<String>>,
        attributes: Vec<(&str, Vec<PatternElement<String>>)>,
    ) -> FluentKey {
        FluentKey::new(
            Arc::new(PathBuf::from("tmp.py")),
            name.to_string(),
            FluentEntry::Message(Message {
                id: identifier(name),
                value: Some(Pattern { elements }),
                attributes: attributes
                    .into_iter()
                    .map(|(id, elements)| Attribute {
                        id: identifier(id),
                        value: Pattern { elements },
                    })
                    .collect(),
                comment: None,
            }),
            Arc::new(PathBuf::from("tmp.ftl")),
            Some(0),
        )
    }

    fn term(name: &str, elements: Vec<PatternElement<String>>) -> FluentKey {
        FluentKey::new(
            Arc::new(PathBuf::from("tmp.py")),
            name.to_string(),
            FluentEntry::Term(Term {
                id: identifier(name),
                value: Pattern { elements },
                attributes: vec![],
                comment: None,
            }),
            Arc::new(PathBuf::from("tmp.ftl")),
            Some(0),
        )
    }

    fn keyed(keys: Vec<FluentKey>) -> FastHashMap<String, FluentKey> {
        keys.into_iter().map(|key| (key.key.clone(), key)).collect()
    }

    /// The shortcut gives what the full traversal gives for text and `{ $name }` placeables,
    /// each name once, and declines every other shape.
    #[test]
    fn test_simple_message_variables_matches_extract_kwargs() {
        let text = || PatternElement::TextElement {
            value: "text".to_string(),
        };
        let no_entries = FastHashMap::default();
        for elements in [
            vec![],
            vec![text()],
            vec![text(), variable("a"), text(), variable("b")],
            vec![variable("a"), variable("a"), variable("b")],
        ] {
            let key = message("simple", elements);
            let mut shortcut = simple_message_variables(&key)
                .expect("a simple message")
                .into_iter()
                .collect::<Vec<_>>();
            shortcut.sort_unstable();
            let mut depend_keys = FastHashSet::default();
            let full = extract_kwargs(&key, &no_entries, &no_entries, &mut depend_keys).unwrap();
            assert_eq!(shortcut, names(&full));
            assert!(depend_keys.is_empty());
        }

        for elements in [
            vec![variable("a"), message_reference("other")],
            vec![term_reference("brand")],
            vec![function_call("NUMBER", "count")],
            vec![select("count", vec![variable("count")])],
        ] {
            assert!(simple_message_variables(&message("complex", elements)).is_none());
        }
        assert!(simple_message_variables(&term("brand", vec![text()])).is_none());
    }

    fn names(set: &FastHashSet<String>) -> Vec<&str> {
        let mut names = set.iter().map(String::as_str).collect::<Vec<_>>();
        names.sort_unstable();
        names
    }

    #[test]
    fn test_message_variables() {
        let key = message("msg", vec![variable("username"), variable("count")]);
        let mut depend_keys = FastHashSet::default();

        let kwargs = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &FastHashMap::default(),
            &mut depend_keys,
        )
        .unwrap();

        assert_eq!(names(&kwargs), vec!["count", "username"]);
        assert!(depend_keys.is_empty());
    }

    #[test]
    fn test_function_arguments_are_variables() {
        let key = message(
            "msg",
            vec![function_call("NUMBER", "count"), variable("username")],
        );

        let kwargs = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &FastHashMap::default(),
            &mut FastHashSet::default(),
        )
        .unwrap();

        assert_eq!(names(&kwargs), vec!["count", "username"]);
    }

    #[test]
    fn test_term_variables() {
        let key = term("brand", vec![variable("username")]);

        let kwargs = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &FastHashMap::default(),
            &mut FastHashSet::default(),
        )
        .unwrap();

        assert_eq!(names(&kwargs), vec!["username"]);
    }

    #[test]
    fn test_empty_and_valueless_entries_have_no_kwargs() {
        let empty_message = message("msg", vec![]);
        let mut valueless = message("attrs", vec![]);
        valueless.entry = Arc::new(FluentEntry::Message(Message {
            id: identifier("attrs"),
            value: None,
            attributes: vec![],
            comment: None,
        }));
        let comment = FluentKey::new(
            Arc::new(PathBuf::new()),
            String::new(),
            FluentEntry::Comment(fluent_syntax::ast::Comment { content: vec![] }),
            Arc::new(PathBuf::from("tmp.ftl")),
            None,
        );

        for key in [empty_message, valueless, comment] {
            let kwargs = extract_kwargs(
                &key,
                &FastHashMap::default(),
                &FastHashMap::default(),
                &mut FastHashSet::default(),
            )
            .unwrap();
            assert!(kwargs.is_empty());
        }
    }

    #[test]
    fn test_own_attributes_are_not_kwargs() {
        let key = message_with_attributes(
            "btn",
            vec![variable("label")],
            vec![("title", vec![variable("tooltip")])],
        );

        let kwargs = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &FastHashMap::default(),
            &mut FastHashSet::default(),
        )
        .unwrap();

        assert_eq!(names(&kwargs), vec!["label"]);
    }

    #[test]
    fn test_message_reference_pulls_variables_and_records_dependency() {
        let key = message("msg", vec![message_reference("ref_msg")]);
        let messages = keyed(vec![message("ref_msg", vec![variable("username")])]);
        let mut depend_keys = FastHashSet::default();

        let kwargs =
            extract_kwargs(&key, &FastHashMap::default(), &messages, &mut depend_keys).unwrap();

        assert_eq!(names(&kwargs), vec!["username"]);
        assert_eq!(names(&depend_keys), vec!["ref_msg"]);
    }

    #[test]
    fn test_attribute_reference_pulls_only_that_attribute_and_records_dependency() {
        let key = message("msg", vec![attribute_reference("btn", "title")]);
        let messages = keyed(vec![message_with_attributes(
            "btn",
            vec![variable("label")],
            vec![
                ("title", vec![variable("tooltip")]),
                ("aria", vec![variable("aria")]),
            ],
        )]);
        let mut depend_keys = FastHashSet::default();

        let kwargs =
            extract_kwargs(&key, &FastHashMap::default(), &messages, &mut depend_keys).unwrap();

        assert_eq!(names(&kwargs), vec!["tooltip"]);
        assert_eq!(names(&depend_keys), vec!["btn"]);
    }

    #[test]
    fn test_term_reference_does_not_pull_term_variables() {
        // Variables inside a term resolve against the term's call arguments, never the caller's.
        let key = message("msg", vec![term_reference("brand")]);
        let terms = keyed(vec![term("brand", vec![variable("company")])]);
        let mut depend_keys = FastHashSet::default();

        let kwargs =
            extract_kwargs(&key, &terms, &FastHashMap::default(), &mut depend_keys).unwrap();

        assert!(kwargs.is_empty());
        assert!(
            depend_keys.is_empty(),
            "terms are not tracked as dependencies"
        );
    }

    #[test]
    fn test_select_expression_collects_selector_and_variant_variables() {
        let key = message(
            "msg",
            vec![select(
                "user_role",
                vec![variable("username"), message_reference("ref_msg")],
            )],
        );
        let messages = keyed(vec![message("ref_msg", vec![variable("nested")])]);

        let kwargs = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &messages,
            &mut FastHashSet::default(),
        )
        .unwrap();

        assert_eq!(names(&kwargs), vec!["nested", "user_role", "username"]);
    }

    #[test]
    fn test_missing_message_reference_is_an_error_not_a_panic() {
        let key = message("msg", vec![message_reference("ref_msg")]);

        let error = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &FastHashMap::default(),
            &mut FastHashSet::default(),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Message `msg` in tmp.ftl references unknown message `ref_msg`"
        );
    }

    #[test]
    fn test_missing_term_reference_is_an_error_not_a_panic() {
        let key = term("outer", vec![term_reference("brand")]);

        let error = extract_kwargs(
            &key,
            &FastHashMap::default(),
            &FastHashMap::default(),
            &mut FastHashSet::default(),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Term `outer` in tmp.ftl references unknown term `-brand`"
        );
    }

    #[test]
    fn test_missing_reference_inside_a_term_is_still_an_error() {
        let key = message("msg", vec![term_reference("brand")]);
        let terms = keyed(vec![term("brand", vec![message_reference("gone")])]);

        let error = extract_kwargs(
            &key,
            &terms,
            &FastHashMap::default(),
            &mut FastHashSet::default(),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Message `msg` in tmp.ftl references unknown message `gone`"
        );
    }

    #[test]
    fn test_reference_cycles_terminate() {
        let messages = keyed(vec![
            message("a", vec![variable("x"), message_reference("b")]),
            message("b", vec![variable("y"), message_reference("a")]),
            message(
                "self_ref",
                vec![message_reference("self_ref"), variable("z")],
            ),
        ]);
        let terms = keyed(vec![
            term("t1", vec![term_reference("t2")]),
            term("t2", vec![term_reference("t1"), variable("w")]),
        ]);
        let mut depend_keys = FastHashSet::default();

        let kwargs = extract_kwargs(&messages["a"], &terms, &messages, &mut depend_keys).unwrap();
        assert_eq!(names(&kwargs), vec!["x", "y"]);
        assert_eq!(names(&depend_keys), vec!["a", "b"]);

        let kwargs =
            extract_kwargs(&messages["self_ref"], &terms, &messages, &mut depend_keys).unwrap();
        assert_eq!(names(&kwargs), vec!["z"]);

        // `t1` itself has no variables; `$w` belongs to `-t2`, which binds its own arguments.
        let kwargs = extract_kwargs(&terms["t1"], &terms, &messages, &mut depend_keys).unwrap();
        assert!(kwargs.is_empty());
        let kwargs = extract_kwargs(&terms["t2"], &terms, &messages, &mut depend_keys).unwrap();
        assert_eq!(names(&kwargs), vec!["w"]);
    }

    #[test]
    fn test_stored_entries_only_return_entries_of_the_requested_kind() {
        use super::StoredEntries;
        use common::FluentEntries;

        // A term under the messages and a message under the terms are not returned.
        let messages = keyed(vec![term("brand", vec![])]);
        let terms = keyed(vec![message("hello", vec![])]);
        let entries = StoredEntries {
            messages: &messages,
            removed: &FastHashSet::default(),
            terms: &terms,
        };

        assert!(entries.message("brand").is_none());
        assert!(entries.term("hello").is_none());
        assert!(entries.message("absent").is_none());
        assert!(entries.term("absent").is_none());
    }
}
