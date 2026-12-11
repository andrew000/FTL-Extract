use anyhow::{Context, Result};
use common::{
    FastHashMap, FluentEntries, FtlWalk, VariableOptions, ftl_files, parse_ftl, strip_bom,
    variables_of_messages,
};
use fluent_syntax::ast::{self, Expression, InlineExpression, PatternElement, Resource};
use indexmap::IndexMap;
use log::debug;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Message {
    pub id: String,
    pub args: Vec<String>,
    /// First line only; used as the Literal type annotation value.
    pub translation: String,
}

#[derive(Debug, Clone)]
pub struct Term {
    pub id: String,
    pub args: Vec<String>,
    pub translation: String,
}

#[derive(Debug)]
struct FluentVisitor {
    messages: IndexMap<String, Message>,
    terms: IndexMap<String, Term>,
    /// Populated during parsing; moved to `terms` after all files are read to handle forward references.
    delayed_terms: IndexMap<String, Term>,
}

impl FluentVisitor {
    fn new() -> Self {
        Self {
            messages: IndexMap::new(),
            terms: IndexMap::new(),
            delayed_terms: IndexMap::new(),
        }
    }

    fn visit_resource(&mut self, resource: &Resource<String>) {
        for entry in &resource.body {
            match entry {
                fluent_syntax::ast::Entry::Message(message) => {
                    if let Some(value) = &message.value {
                        let args = self.extract_arguments(&value.elements);
                        let translation = self.pattern_to_text(&value.elements);

                        let msg = Message {
                            id: message.id.name.clone(),
                            args,
                            translation,
                        };

                        self.messages.insert(message.id.name.clone(), msg);
                    }
                }
                fluent_syntax::ast::Entry::Term(term) => {
                    let args = self.extract_arguments(&term.value.elements);
                    let translation = self.pattern_to_text(&term.value.elements);

                    let term_obj = Term {
                        id: term.id.name.clone(),
                        args,
                        translation,
                    };

                    self.delayed_terms.insert(term.id.name.clone(), term_obj);
                }
                _ => {
                    // Junk, comments, group comments
                }
            }
        }
    }

    fn extract_arguments(&self, elements: &[PatternElement<String>]) -> Vec<String> {
        let mut args = Vec::new();
        let mut seen = HashSet::new();

        for element in elements {
            self.extract_args_from_element(element, &mut args, &mut seen);
        }

        args
    }

    fn extract_args_from_element(
        &self,
        element: &PatternElement<String>,
        args: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) {
        match element {
            PatternElement::Placeable { expression } => {
                self.extract_args_from_expression(expression, args, seen);
            }
            PatternElement::TextElement { .. } => {}
        }
    }

    fn extract_args_from_expression(
        &self,
        expr: &Expression<String>,
        args: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) {
        match expr {
            Expression::Inline(inline_expr) => {
                self.extract_args_from_inline_expression(inline_expr, args, seen);
            }
            Expression::Select { selector, variants } => {
                self.extract_args_from_inline_expression(selector, args, seen);

                for variant in variants {
                    for element in &variant.value.elements {
                        self.extract_args_from_element(element, args, seen);
                    }
                }
            }
        }
    }

    fn extract_args_from_inline_expression(
        &self,
        expr: &InlineExpression<String>,
        args: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) {
        match expr {
            InlineExpression::VariableReference { id } => {
                // Only `$var` references are arguments; message/term references are not.
                if seen.insert(id.name.clone()) {
                    args.push(id.name.clone());
                }
            }
            InlineExpression::MessageReference { id, .. } => {
                debug!("Found message reference (not treating as arg): {}", id.name);
            }
            InlineExpression::TermReference { id, arguments, .. } => {
                if let Some(call_args) = arguments {
                    for arg in &call_args.positional {
                        self.extract_args_from_inline_expression(arg, args, seen);
                    }
                    for arg in &call_args.named {
                        self.extract_args_from_inline_expression(&arg.value, args, seen);
                    }
                }
                debug!("Found term reference: {}", id.name);
            }
            InlineExpression::FunctionReference { id, arguments } => {
                for arg in &arguments.positional {
                    self.extract_args_from_inline_expression(arg, args, seen);
                }
                for arg in &arguments.named {
                    self.extract_args_from_inline_expression(&arg.value, args, seen);
                }
                debug!("Found function reference: {}", id.name);
            }
            InlineExpression::Placeable { expression } => {
                self.extract_args_from_expression(expression, args, seen);
            }
            InlineExpression::StringLiteral { .. } | InlineExpression::NumberLiteral { .. } => {}
        }
    }

    fn pattern_to_text(&self, elements: &[PatternElement<String>]) -> String {
        let mut result = String::new();

        for element in elements {
            match element {
                PatternElement::TextElement { value } => {
                    result.push_str(value);
                }
                PatternElement::Placeable { expression } => match expression {
                    Expression::Inline(InlineExpression::VariableReference { id }) => {
                        let _ = write!(result, "{{ ${} }}", id.name);
                    }
                    Expression::Inline(InlineExpression::MessageReference { id, .. }) => {
                        let _ = write!(result, "{{{}}}", id.name);
                    }
                    Expression::Inline(InlineExpression::TermReference { id, .. }) => {
                        let _ = write!(result, "{{ -{} }}", id.name);
                    }
                    Expression::Inline(InlineExpression::Placeable { expression }) => {
                        result.push_str(&self.expression_to_text(expression));
                    }
                    Expression::Inline(InlineExpression::StringLiteral { value }) => {
                        result.push_str(value);
                    }
                    Expression::Inline(InlineExpression::NumberLiteral { value }) => {
                        result.push_str(value);
                    }

                    _ => {
                        result.push_str("{...}");
                    }
                },
            }

            // Only the first line is used as the Literal type annotation value.
            if result.contains('\n')
                && let Some(first_line) = result.lines().next()
            {
                return first_line.to_string();
            }
        }

        result
    }

    fn expression_to_text(&self, expression: &Expression<String>) -> String {
        match expression {
            Expression::Inline(inline_expr) => self.inline_expression_to_text(inline_expr),
            _ => "{...}".to_string(),
        }
    }

    fn inline_expression_to_text(&self, expression: &InlineExpression<String>) -> String {
        match expression {
            InlineExpression::VariableReference { id } => {
                format!("{{ ${} }}", id.name)
            }
            InlineExpression::MessageReference { id, .. } => {
                format!("{{{}}}", id.name)
            }
            InlineExpression::TermReference { id, .. } => {
                format!("{{ -{} }}", id.name)
            }
            InlineExpression::Placeable { expression } => self.expression_to_text(expression),
            InlineExpression::StringLiteral { value } => value.clone(),
            InlineExpression::NumberLiteral { value } => value.clone(),
            _ => "{...}".to_string(),
        }
    }

    /// Term args are not resolved against referenced terms; args bubble up from call sites only.
    pub fn resolve_delayed_terms(&mut self) {
        for (key, term) in self.delayed_terms.drain(..) {
            self.terms.insert(key, term);
        }
    }

    fn into_messages(mut self) -> IndexMap<String, Message> {
        self.resolve_delayed_terms();
        self.messages
    }
}

pub fn parse_ftl_files<P: AsRef<Path>>(locales_path: P) -> Result<IndexMap<String, Message>> {
    let locales_path = locales_path.as_ref();
    debug!("Parsing FTL files from: {}", locales_path.display());

    let mut visitor = FluentVisitor::new();
    let mut resources = Vec::new();

    let paths = ftl_files(locales_path, FtlWalk::All)?;

    for path in paths {
        debug!("Parsing FTL file: {}", path.display());

        // Without the byte order mark some editors write, which the grammar does not allow.
        let content = fs::read_to_string(&path)
            .map(strip_bom)
            .with_context(|| format!("Failed to read FTL file: {}", path.display()))?;

        // `parse_ftl` rather than the parser itself: nesting deep enough to overflow the stack
        // is an error of the file, not the end of the process.
        let resource = parse_ftl(&content).map_err(|(_resource, errors)| {
            let error_msgs: Vec<String> = errors
                .iter()
                .map(|error| format!("{}:{}: {}", error.line, error.column, error.message))
                .collect();
            anyhow::anyhow!(
                "Parser errors in {}: {}",
                path.display(),
                error_msgs.join(", ")
            )
        })?;

        visitor.visit_resource(&resource);
        resources.push(resource);
    }

    debug!("Parsed {} FTL files", resources.len());
    let mut messages = visitor.into_messages();
    add_referenced_variables(&mut messages, &ParsedEntries::new(&resources));
    debug!("Extracted {} messages total", messages.len());

    Ok(messages)
}

/// Messages and terms of every parsed file; a later definition replaces an earlier one, as in
/// [`FluentVisitor::visit_resource`].
struct ParsedEntries<'a> {
    messages: FastHashMap<&'a str, &'a ast::Message<String>>,
    terms: FastHashMap<&'a str, &'a ast::Term<String>>,
}

impl<'a> ParsedEntries<'a> {
    fn new(resources: &'a [Resource<String>]) -> Self {
        let mut messages = FastHashMap::default();
        let mut terms = FastHashMap::default();
        for entry in resources.iter().flat_map(|resource| &resource.body) {
            match entry {
                ast::Entry::Message(message) => {
                    messages.insert(message.id.name.as_str(), message);
                }
                ast::Entry::Term(term) => {
                    terms.insert(term.id.name.as_str(), term);
                }
                _ => {}
            }
        }
        Self { messages, terms }
    }
}

impl FluentEntries for ParsedEntries<'_> {
    fn message(&self, id: &str) -> Option<&ast::Message<String>> {
        self.messages.get(id).copied()
    }

    fn term(&self, id: &str) -> Option<&ast::Term<String>> {
        self.terms.get(id).copied()
    }
}

/// Appends the variables a message needs through the messages it references, such as `$name` in
/// `greet = { hello }` with `hello = Hi { $name }`. Own variables keep their order; the added
/// ones are sorted so the stub is the same on every run.
///
/// The variables of all messages are worked out together: one message at a time would read, for
/// each of them, everything it references, which for messages that reference one another in a
/// chain is the square of the locale.
fn add_referenced_variables(messages: &mut IndexMap<String, Message>, entries: &ParsedEntries) {
    let (stubbed, parsed): (Vec<&mut Message>, Vec<&ast::Message<String>>) = messages
        .values_mut()
        .filter_map(|message| {
            let parsed = entries.message(&message.id)?;
            Some((message, parsed))
        })
        .unzip();
    let variables = variables_of_messages(entries, parsed, VariableOptions::default());

    for (message, variables) in stubbed.into_iter().zip(variables) {
        let mut extra: Vec<String> = variables
            .into_iter()
            .filter(|variable| !message.args.contains(variable))
            .collect();
        extra.sort_unstable();
        message.args.extend(extra);
    }
}

#[cfg(test)]
mod fluent_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_parse_ftl_files_comprehensive() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let ftl_dir = temp_dir.path();

        // Create multiple FTL files with various message types
        let file1_content = r#"
# Basic messages
hello = Hello, { $name }!
goodbye = Goodbye, { $name }!

# Messages with multiple args
complex = { $arg1 } and { $arg2 } with { $arg3 }

# Messages without args
simple = Simple message
"#;

        let file2_content = r#"
# Terms
-brand-name = SuperApp
-emoji = 🚀

# Messages referencing terms
app-title = Welcome to { -brand-name }!
rocket-message = Blast off { -emoji }
"#;

        fs::write(ftl_dir.join("basic.ftl"), file1_content)?;
        fs::write(ftl_dir.join("advanced.ftl"), file2_content)?;

        let messages = parse_ftl_files(ftl_dir)?;

        // Verify all messages were parsed
        assert!(messages.len() >= 6);

        // Check specific messages
        let hello = messages.get("hello").expect("hello message");
        assert_eq!(hello.args, vec!["name"]);
        assert!(hello.translation.contains("Hello"));

        let complex = messages.get("complex").expect("complex message");
        assert_eq!(complex.args.len(), 3);
        assert!(complex.args.contains(&"arg1".to_string()));
        assert!(complex.args.contains(&"arg2".to_string()));
        assert!(complex.args.contains(&"arg3".to_string()));

        let simple = messages.get("simple").expect("simple message");
        assert!(simple.args.is_empty());

        let app_title = messages.get("app-title").expect("app-title message");
        // Term references are kept as `{ -brand-name }` literals; they are not resolved.
        assert!(app_title.translation.contains("{ -brand-name }"));

        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_empty_directory() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let messages = parse_ftl_files(temp_dir.path())?;
        assert!(messages.is_empty());
        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_no_ftl_files() -> Result<()> {
        let temp_dir = TempDir::new()?;

        // Create non-FTL files
        fs::write(temp_dir.path().join("not_ftl.txt"), "not a fluent file")?;
        fs::write(temp_dir.path().join("readme.md"), "# README")?;

        let messages = parse_ftl_files(temp_dir.path())?;
        assert!(messages.is_empty());
        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_includes_hidden_and_gitignored_files() -> Result<()> {
        let temp_dir = TempDir::new()?;
        fs::write(
            temp_dir.path().join(".gitignore"),
            "ignored.ftl\n.hidden/\n",
        )?;
        fs::write(temp_dir.path().join("ignored.ftl"), "ignored = Ignored\n")?;
        fs::create_dir_all(temp_dir.path().join(".hidden"))?;
        fs::write(
            temp_dir.path().join(".hidden").join("hidden.ftl"),
            "hidden = Hidden\n",
        )?;

        let messages = parse_ftl_files(temp_dir.path())?;

        assert!(messages.contains_key("ignored"));
        assert!(messages.contains_key("hidden"));
        Ok(())
    }

    #[test]
    fn test_fluent_visitor_complex_patterns() {
        let mut visitor = FluentVisitor::new();

        // Test complex inline expressions
        let complex_ftl = r#"
complex-term = { $value } with { $count ->
    [one] one item
    *[other] { $count } items
} and { -brand }
"#
        .to_string();

        let resource = fluent_syntax::parser::parse(complex_ftl).expect("Failed to parse test FTL");

        visitor.visit_resource(&resource);

        // Should capture all variable references
        let message = visitor
            .messages
            .get("complex-term")
            .expect("complex-term message");
        assert!(message.args.contains(&"value".to_string()));
        assert!(message.args.contains(&"count".to_string()));
    }

    #[test]
    fn test_fluent_visitor_term_with_arguments() {
        let mut visitor = FluentVisitor::new();

        // Simplified test with valid FTL syntax
        let ftl_with_term_args = r#"
-greeting = Hello, { $name }!

welcome = { -greeting }
"#
        .to_string();

        let resource =
            fluent_syntax::parser::parse(ftl_with_term_args).expect("Failed to parse test FTL");

        visitor.visit_resource(&resource);

        // Before resolution, terms land in delayed_terms
        assert!(visitor.delayed_terms.contains_key("greeting"));

        // Trigger resolution manually
        visitor.resolve_delayed_terms();

        // Check term arguments
        let greeting_term = visitor.terms.get("greeting").expect("greeting term");
        assert!(greeting_term.args.contains(&"name".to_string()));

        // Check message exists
        assert!(visitor.messages.contains_key("welcome"));
    }

    #[test]
    fn test_pattern_to_text_comprehensive() {
        let visitor = FluentVisitor::new();

        // Test various pattern elements
        let test_patterns = [
            ("Simple text", "Simple text"),
            ("{ $variable }", "{ $variable }"),
            ("{ message }", "{message}"),
            ("{ -term }", "{ -term }"),
        ];

        for (input_ftl, expected_output) in test_patterns {
            let ftl_string = format!("test = {}", input_ftl);
            let resource =
                fluent_syntax::parser::parse(ftl_string).expect("Failed to parse test pattern");

            if let Some(fluent_syntax::ast::Entry::Message(message)) = resource.body.first()
                && let Some(pattern) = &message.value
            {
                let result = visitor.pattern_to_text(&pattern.elements);
                assert!(
                    result.contains(expected_output),
                    "Pattern '{}' should contain '{}'",
                    result,
                    expected_output
                );
            }
        }
    }

    /// The value of `message` in `ftl`, which must parse without errors.
    fn message_pattern(ftl: &str) -> fluent_syntax::ast::Pattern<String> {
        let resource = match fluent_syntax::parser::parse(ftl.to_string()) {
            Ok(resource) => resource,
            Err((_, errors)) => panic!("{ftl:?} does not parse: {errors:?}"),
        };
        match resource.body.into_iter().next() {
            Some(fluent_syntax::ast::Entry::Message(message)) => message.value.unwrap(),
            other => panic!("{ftl:?} is not a message with a value: {other:?}"),
        }
    }

    #[test]
    fn test_pattern_to_text_renders_every_placeable_kind() {
        let visitor = FluentVisitor::new();
        let cases = [
            ("{ \"literal\" }", "literal"),
            ("{ 42 }", "42"),
            ("{ { $nested } }", "{ $nested }"),
            ("{ { msg } }", "{msg}"),
            ("{ { -term } }", "{ -term }"),
            ("{ { \"deep literal\" } }", "deep literal"),
            ("{ { 7 } }", "7"),
            ("{ { { $deeper } } }", "{ $deeper }"),
            ("{ NUMBER($count) }", "{...}"),
            ("{ { NUMBER($count) } }", "{...}"),
            ("{ $n ->\n   *[other] many\n}", "{...}"),
            ("before { $x } after", "before { $x } after"),
            ("{ { $n ->\n       *[other] many\n    } }", "{...}"),
        ];

        for (value, expected) in cases {
            let pattern = message_pattern(&format!("test = {value}\n"));
            assert_eq!(
                visitor.pattern_to_text(&pattern.elements),
                expected,
                "value {value:?}"
            );
        }
    }

    #[test]
    fn test_parse_ftl_files_skips_standalone_comments() -> Result<()> {
        let temp_dir = TempDir::new()?;
        fs::write(
            temp_dir.path().join("messages.ftl"),
            "### Resource comment\n\n## Group comment\n\n# Standalone comment\n\nhello = Hello\n",
        )?;

        let messages = parse_ftl_files(temp_dir.path())?;

        assert_eq!(messages.keys().collect::<Vec<_>>(), ["hello"]);
        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_adds_variables_of_referenced_messages() -> Result<()> {
        let temp_dir = TempDir::new()?;
        // `hello` and `-brand` live in another file to cover references across files.
        fs::write(
            temp_dir.path().join("a.ftl"),
            "greet = { hello } and { $x }\n\
             chain = { greet }\n\
             branded = { -brand } for { $user }\n\
             loop-a = { loop-b } { $a }\n\
             loop-b = { loop-a } { $b }\n",
        )?;
        fs::write(
            temp_dir.path().join("b.ftl"),
            "hello = Hi { $name } { $zed }\n-brand = Bot { $version }\n",
        )?;

        let messages = parse_ftl_files(temp_dir.path())?;

        assert_eq!(messages["greet"].args, ["x", "name", "zed"]);
        assert_eq!(messages["chain"].args, ["name", "x", "zed"]);
        // Variables inside a term come from its call arguments, never from the caller.
        assert_eq!(messages["branded"].args, ["user"]);
        assert_eq!(messages["loop-a"].args, ["a", "b"]);
        assert_eq!(messages["loop-b"].args, ["b", "a"]);
        assert_eq!(messages["hello"].args, ["name", "zed"]);
        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_reads_a_long_chain_of_references_in_reasonable_time() -> Result<()> {
        // Each message references the next. Collected one message at a time, their variables
        // take the square of the chain: minutes for this file, where it now takes a moment.
        const LENGTH: usize = 50_000;
        let temp_dir = TempDir::new()?;
        let mut content = String::new();
        for index in 0..LENGTH {
            content.push_str(&format!("k{index} = {{ k{} }}\n", index + 1));
        }
        content.push_str(&format!("k{LENGTH} = end {{ $last }}\n"));
        fs::write(temp_dir.path().join("chain.ftl"), content)?;

        let messages = parse_ftl_files(temp_dir.path())?;

        assert_eq!(messages.len(), LENGTH + 1);
        assert!(messages.values().all(|message| message.args == ["last"]));
        Ok(())
    }

    #[test]
    fn test_pattern_to_text_keeps_only_the_first_line() {
        let visitor = FluentVisitor::new();
        let pattern = message_pattern("test =\n    First line { $x }\n    second line\n");

        assert_eq!(
            visitor.pattern_to_text(&pattern.elements),
            "First line { $x }"
        );
    }

    #[test]
    fn test_extract_args_from_function_and_term_call_arguments() {
        let visitor = FluentVisitor::new();
        let pattern = message_pattern(
            "test = { NUMBER($count, minimumFractionDigits: 2) } { -brand($case, style: \"short\") } { DATETIME($when) } { $count }\n",
        );

        let mut args = Vec::new();
        let mut seen = HashSet::new();
        for element in &pattern.elements {
            if let PatternElement::Placeable { expression } = element {
                visitor.extract_args_from_expression(expression, &mut args, &mut seen);
            }
        }

        // In order of appearance, each once; literals and the function and term names are not
        // arguments.
        assert_eq!(args, ["count", "case", "when"]);
    }

    #[test]
    fn test_extract_args_from_expression_edge_cases() {
        let visitor = FluentVisitor::new();
        let mut args = Vec::new();
        let mut seen = HashSet::new();

        // Test nested placeable expressions
        let nested_ftl = "test = { { $nested } }".to_string();
        let resource =
            fluent_syntax::parser::parse(nested_ftl).expect("Failed to parse nested expression");

        if let Some(fluent_syntax::ast::Entry::Message(message)) = resource.body.first()
            && let Some(pattern) = &message.value
        {
            for element in &pattern.elements {
                if let PatternElement::Placeable { expression } = element {
                    visitor.extract_args_from_expression(expression, &mut args, &mut seen);
                }
            }
        }

        assert!(args.contains(&"nested".to_string()));
    }

    #[test]
    fn test_parse_ftl_files_reads_a_file_with_a_byte_order_mark() -> Result<()> {
        let temp_dir = TempDir::new()?;
        fs::write(
            temp_dir.path().join("messages.ftl"),
            "\u{feff}hello = Hello { $name }\n",
        )?;

        let messages = parse_ftl_files(temp_dir.path())?;

        assert_eq!(messages["hello"].args, ["name"]);
        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_reports_where_the_syntax_error_is() -> Result<()> {
        let temp_dir = TempDir::new()?;
        fs::write(
            temp_dir.path().join("messages.ftl"),
            "ok = Fine\nbroken = { $x\n",
        )?;

        let error = parse_ftl_files(temp_dir.path()).unwrap_err().to_string();

        assert!(error.contains("messages.ftl: 3:1: "), "{error}");
        Ok(())
    }

    #[test]
    fn test_parse_ftl_files_refuses_nesting_that_would_overflow_the_stack() -> Result<()> {
        // 50 000 levels end the process inside the parser when it is given the file as it is.
        let depth = 50_000;
        let temp_dir = TempDir::new()?;
        fs::write(
            temp_dir.path().join("messages.ftl"),
            format!("deep = {}$x{}\n", "{ ".repeat(depth), " }".repeat(depth)),
        )?;

        let error = parse_ftl_files(temp_dir.path()).unwrap_err().to_string();

        assert!(error.contains("nested deeper"), "{error}");
        Ok(())
    }

    #[test]
    fn test_error_handling_invalid_ftl() -> Result<()> {
        let temp_dir = TempDir::new()?;

        // Create FTL file with syntax error (should not crash, but might fail parsing)
        let invalid_ftl = "invalid-syntax = { unclosed placeholder";
        fs::write(temp_dir.path().join("invalid.ftl"), invalid_ftl)?;

        // Function should either return error or handle gracefully
        // We expect this to fail, but not crash
        let result = parse_ftl_files(temp_dir.path());
        // The function should return an error for invalid FTL
        assert!(result.is_err());

        Ok(())
    }

    #[test]
    fn test_message_and_term_structures() {
        let message = Message {
            id: "test-msg".to_string(),
            args: vec!["arg1".to_string(), "arg2".to_string()],
            translation: "Test translation".to_string(),
        };

        assert_eq!(message.id, "test-msg");
        assert_eq!(message.args.len(), 2);
        assert_eq!(message.translation, "Test translation");

        let term = Term {
            id: "test-term".to_string(),
            args: vec!["param".to_string()],
            translation: "Term value".to_string(),
        };

        assert_eq!(term.id, "test-term");
        assert_eq!(term.args.len(), 1);
        assert_eq!(term.translation, "Term value");
    }

    #[test]
    fn test_fluent_visitor_delayed_term_resolution() {
        let mut visitor = FluentVisitor::new();

        // Simple valid FTL syntax
        let ftl_content = r#"
-simple-term = Simple value
message = { -simple-term }
"#
        .to_string();

        let resource =
            fluent_syntax::parser::parse(ftl_content).expect("Failed to parse FTL content");

        visitor.visit_resource(&resource);

        // Before resolution, terms land in delayed_terms
        assert!(visitor.delayed_terms.contains_key("simple-term"));
        assert!(visitor.messages.contains_key("message"));

        // Trigger resolution
        visitor.resolve_delayed_terms();

        // Should handle term references correctly
        assert!(visitor.messages.contains_key("message"));
        assert!(visitor.terms.contains_key("simple-term"));
    }

    #[test]
    fn debug_ast_structure() {
        let ftl_content = "test-args = Hello, {name} from {place}!".to_string();
        let resource = fluent_syntax::parser::parse(ftl_content).unwrap();

        let mut visitor = FluentVisitor::new();
        visitor.visit_resource(&resource);

        let messages = visitor.into_messages();
        for (key, message) in &messages {
            println!(
                "Message {}: args={:?}, translation={}",
                key, message.args, message.translation
            );
        }
    }
}
