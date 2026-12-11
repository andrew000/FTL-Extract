use crate::tree::{Metadata, TreeNode, sorted_keys};
use anyhow::Result;
use indexmap::IndexMap;
use std::collections::HashSet;
use std::fmt::Write as _;

pub fn generate_stub_content(tree: &IndexMap<String, TreeNode>) -> Result<String> {
    let mut content = String::new();

    content.push_str("# mypy: ignore-errors\n");
    content.push_str("# This is auto-generated file, do not edit!\n");
    content.push_str("from collections.abc import Generator\n");
    content.push_str("from contextlib import contextmanager\n");
    content.push_str("from typing import Any, Literal, overload\n");
    content.push_str("from aiogram_i18n import LazyProxy\n\n");

    generate_i18n_context_class(&mut content)?;
    content.push('\n');

    generate_lazy_factory_class(&mut content)?;
    content.push('\n');

    content.push_str("L: LazyFactory\n\n");

    content.push_str("class I18nStub:\n\n");
    generate_class_body(tree, &mut content, 1)?;

    Ok(content)
}

/// Generate the body of a class with proper indentation
fn generate_class_body(
    tree: &IndexMap<String, TreeNode>,
    content: &mut String,
    indent_level: usize,
) -> Result<()> {
    let indent = "    ".repeat(indent_level);
    let keys = sorted_keys(tree);

    if keys.is_empty() {
        let _ = writeln!(content, "{}pass", indent);
        return Ok(());
    }

    content.push('\n');

    // The classes declared in this body so far, so that no two of them share a name.
    let mut class_names = HashSet::new();
    for key in keys {
        let node = tree.get(&key).unwrap();
        generate_node(key, node, &mut class_names, content, indent_level)?;
    }

    Ok(())
}

fn generate_node(
    key: String,
    node: &TreeNode,
    class_names: &mut HashSet<String>,
    content: &mut String,
    indent_level: usize,
) -> Result<()> {
    match node {
        TreeNode::Branch(children) => {
            let class_name = unique_class_name(&key, class_names);
            generate_inner_class(&key, &class_name, children, content, indent_level)?;
        }
        TreeNode::Leaf { meta, children } => {
            if children.is_empty() {
                generate_method(&key, meta, content, indent_level);
            } else {
                let class_name = unique_class_name(&key, class_names);
                generate_overloaded_node(&key, &class_name, meta, children, content, indent_level)?;
            }
        }
    }

    Ok(())
}

/// The name of the class that holds the keys under `key`: `__` and `key` in PascalCase.
///
/// PascalCase is not one to one: `foo_bar` and `fooBar` both give `__FooBar`, `foo` and `Foo`
/// both give `__Foo`. Declared twice in one class, the name is taken by type checkers for one
/// of the two, and the keys under the other read as missing or with the wrong arguments. So
/// the second and further classes of a name, in the sorted order of their keys, get `_2`, `_3`
/// and so on. PascalCase has no `_` in it, so such a name cannot be another key's.
fn unique_class_name(key: &str, class_names: &mut HashSet<String>) -> String {
    let base = inner_class_name(key);
    let mut name = base.clone();
    let mut number = 1;
    while class_names.contains(&name) {
        number += 1;
        name = format!("{base}_{number}");
    }
    class_names.insert(name.clone());
    name
}

/// `__` and `key` in PascalCase, the class name of `key` when no other key in the same class
/// has it.
fn inner_class_name(key: &str) -> String {
    format!("__{}", to_pascal_case(key))
}

/// Generates both a `@staticmethod @overload` and an inner class with the same name.
fn generate_overloaded_node(
    key: &str,
    class_name: &str,
    meta: &Metadata,
    children: &IndexMap<String, TreeNode>,
    content: &mut String,
    indent_level: usize,
) -> Result<()> {
    let indent = "    ".repeat(indent_level);

    let return_type = format!("Literal[{}]", format_literal_value(&meta.translation));

    let _ = writeln!(content, "{}@staticmethod", indent);
    let _ = writeln!(content, "{}@overload", indent);

    if meta.args.is_empty() {
        let _ = writeln!(
            content,
            "{}def {}(**kwargs: Any) -> {}:",
            indent, key, return_type
        );
    } else {
        let keyword_args: Vec<String> = meta
            .args
            .iter()
            .map(|arg| format!("{}: Any", arg))
            .collect();
        let args_str = keyword_args.join(", ");
        let _ = writeln!(
            content,
            "{}def {}(*, {}, **kwargs: Any) -> {}:",
            indent, key, args_str, return_type
        );
    }
    let _ = writeln!(content, "{}    ...", indent);
    content.push('\n');

    generate_inner_class(key, class_name, children, content, indent_level)?;

    Ok(())
}

fn generate_i18n_context_class(content: &mut String) -> Result<()> {
    content.push_str("class I18nContext(I18nStub):\n\n");
    content.push_str("    def get(self, key: str, /, **kwargs: Any) -> str:\n");
    content.push_str("        ...\n\n");
    content.push_str("    async def set_locale(self, locale: str, **kwargs: Any) -> None:\n");
    content.push_str("        ...\n\n");
    content.push_str("    @contextmanager\n");
    content.push_str("    def use_locale(self, locale: str) -> Generator[I18nContext]:\n");
    content.push_str("        ...\n\n");
    content.push_str("    @contextmanager\n");
    content.push_str("    def use_context(self, **kwargs: Any) -> Generator[I18nContext]:\n");
    content.push_str("        ...\n\n");
    content.push_str("    def set_context(self, **kwargs: Any) -> None:\n");
    content.push_str("        ...\n");
    Ok(())
}

fn generate_lazy_factory_class(content: &mut String) -> Result<()> {
    content.push_str("class LazyFactory(I18nStub):\n");
    content.push_str("    key_separator: str\n\n");
    content.push_str("    def set_separator(self, key_separator: str) -> None:\n");
    content.push_str("        ...\n\n");
    content.push_str("    def __call__(self, key: str, /, **kwargs: Any) -> LazyProxy:\n");
    content.push_str("        ...\n");
    Ok(())
}

fn generate_method(key: &str, meta: &Metadata, content: &mut String, indent_level: usize) {
    let indent = "    ".repeat(indent_level);
    let return_type = format!("Literal[{}]", format_literal_value(&meta.translation));

    let _ = writeln!(content, "{}@staticmethod", indent);

    if meta.args.is_empty() {
        let _ = writeln!(
            content,
            "{}def {}(**kwargs: Any) -> {}:",
            indent, key, return_type
        );
    } else {
        let keyword_args: Vec<String> = meta
            .args
            .iter()
            .map(|arg| format!("{}: Any", arg))
            .collect();
        let args_str = keyword_args.join(", ");
        let _ = writeln!(
            content,
            "{}def {}(*, {}, **kwargs: Any) -> {}:",
            indent, key, args_str, return_type
        );
    }
    let _ = writeln!(content, "{}    ...", indent);

    content.push('\n');
}

/// Emits `class __Foo:` followed by `foo = __Foo` so the key is accessible as both a callable and a namespace.
fn generate_inner_class(
    key: &str,
    class_name: &str,
    children: &IndexMap<String, TreeNode>,
    content: &mut String,
    indent_level: usize,
) -> Result<()> {
    let indent = "    ".repeat(indent_level);

    let _ = writeln!(content, "{}class {}:", indent, class_name);
    generate_class_body(children, content, indent_level + 1)?;

    let _ = writeln!(content, "{}{} = {}", indent, key, class_name);

    Ok(())
}

fn to_pascal_case(s: &str) -> String {
    s.split('_')
        .filter(|part| !part.is_empty())
        // Empty parts are filtered out above, so every part has a first character.
        .flat_map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .into_iter()
                .flat_map(char::to_uppercase)
                .chain(chars)
        })
        .collect()
}

fn format_literal_value(s: &str) -> String {
    format!("'{}'", escape_string_single_quotes(s))
}

/// `s` as the inside of a single-quoted Python string. Every control character is written as an
/// escape: a NUL byte makes Python refuse the whole file, a form feed or a lone `\r` ends the
/// line for it, and the rest would be invisible in the stub.
fn escape_string_single_quotes(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("\\'"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            // All of them are below U+0100, so two hex digits are enough.
            c if c.is_control() => {
                let _ = write!(escaped, "\\x{:02x}", c as u32);
            }
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Metadata, TreeNode};

    #[test]
    fn test_generate_simple_method() {
        let mut tree = IndexMap::new();

        let metadata = Metadata {
            args: vec![],
            translation: "Hello, {name}!".to_string(),
        };

        tree.insert("hello".to_string(), TreeNode::new_leaf(metadata));

        let content = generate_stub_content(&tree).unwrap();

        assert!(content.contains("@staticmethod"));
        assert!(content.contains("def hello(**kwargs: Any) -> Literal['Hello, {name}!']:"));
        assert!(content.contains("class I18nContext(I18nStub):"));
        assert!(content.contains("class LazyFactory(I18nStub):"));
    }

    #[test]
    fn test_generate_nested_class() {
        let mut tree = IndexMap::new();
        let mut greeting_children = IndexMap::new();

        let hello_meta = Metadata {
            args: vec![],
            translation: "Hello!".to_string(),
        };

        greeting_children.insert("hello".to_string(), TreeNode::new_leaf(hello_meta));
        tree.insert("greeting".to_string(), TreeNode::Branch(greeting_children));

        let content = generate_stub_content(&tree).unwrap();

        assert!(content.contains("class __Greeting:"));
        assert!(content.contains("def hello(**kwargs: Any) -> Literal['Hello!']:"));
        assert!(content.contains("greeting = __Greeting"));
    }

    #[test]
    fn test_escape_string() {
        assert_eq!(
            escape_string_single_quotes("Hello \"World\""),
            "Hello \"World\""
        );
        assert_eq!(
            escape_string_single_quotes("Line 1\nLine 2"),
            "Line 1\\nLine 2"
        );
        assert_eq!(
            escape_string_single_quotes("Tab\tSeparated"),
            "Tab\\tSeparated"
        );
        assert_eq!(escape_string_single_quotes("Back\\slash"), "Back\\\\slash");
        assert_eq!(
            escape_string_single_quotes("Single'quote"),
            "Single\\'quote"
        );
    }

    #[test]
    fn test_escape_string_writes_control_characters_as_hex() {
        assert_eq!(
            escape_string_single_quotes("nul\0 esc\u{1b}[31m ff\u{c} del\u{7f} c1\u{9b}"),
            "nul\\x00 esc\\x1b[31m ff\\x0c del\\x7f c1\\x9b"
        );
        // Text that is not a control character stays as it is.
        assert_eq!(
            escape_string_single_quotes("Привіт, 世界 🌍 \u{a0}"),
            "Привіт, 世界 🌍 \u{a0}"
        );

        let meta = Metadata {
            args: vec![],
            translation: "a\0b".to_string(),
        };
        let mut content = String::new();
        generate_method("nul", &meta, &mut content, 1);
        assert!(!content.contains('\0'), "{content:?}");
        assert!(content.contains("Literal['a\\x00b']"), "{content}");
    }

    #[test]
    fn test_to_pascal_case() {
        assert_eq!(to_pascal_case("hello"), "Hello");
        assert_eq!(to_pascal_case("hello_world"), "HelloWorld");
        assert_eq!(to_pascal_case("chat_settings"), "ChatSettings");
        assert_eq!(to_pascal_case("test_case_name"), "TestCaseName");
        assert_eq!(to_pascal_case(""), "");
        assert_eq!(to_pascal_case("a"), "A");
        assert_eq!(to_pascal_case("a_b_c"), "ABC");
    }

    #[test]
    fn test_unique_class_name_numbers_the_names_pascal_case_merges() {
        let mut class_names = HashSet::new();
        let names: Vec<String> = ["Foo", "fooBar", "foo", "foo_bar", "foo__bar", "menu"]
            .into_iter()
            .map(|key| unique_class_name(key, &mut class_names))
            .collect();
        assert_eq!(
            names,
            [
                "__Foo",
                "__FooBar",
                "__Foo_2",
                "__FooBar_2",
                "__FooBar_3",
                "__Menu"
            ]
        );
        // Another class body starts over.
        assert_eq!(unique_class_name("foo", &mut HashSet::new()), "__Foo");
    }

    #[test]
    fn test_keys_with_the_same_pascal_case_get_classes_of_their_own() -> Result<()> {
        let leaf = |translation: &str| {
            TreeNode::new_leaf(Metadata {
                args: vec![],
                translation: translation.to_string(),
            })
        };
        let branch = |translation: &str| {
            let mut children = IndexMap::new();
            children.insert("x".to_string(), leaf(translation));
            children
        };
        let mut tree = IndexMap::new();
        tree.insert("foo_bar".to_string(), TreeNode::Branch(branch("First")));
        tree.insert("fooBar".to_string(), TreeNode::Branch(branch("Second")));
        // A key that is a message and a prefix is declared through the same kind of class.
        tree.insert(
            "foo".to_string(),
            TreeNode::Leaf {
                meta: Metadata {
                    args: vec![],
                    translation: "Lower".to_string(),
                },
                children: branch("Lower x"),
            },
        );
        tree.insert("Foo".to_string(), TreeNode::Branch(branch("Upper x")));

        let content = generate_stub_content(&tree)?;

        for declaration in [
            "    class __Foo:\n",
            "    class __Foo_2:\n",
            "    class __FooBar:\n",
            "    class __FooBar_2:\n",
        ] {
            assert_eq!(content.matches(declaration).count(), 1, "{content}");
        }
        for alias in [
            "    Foo = __Foo\n",
            "    foo = __Foo_2\n",
            "    fooBar = __FooBar\n",
            "    foo_bar = __FooBar_2\n",
        ] {
            assert!(content.contains(alias), "{alias:?} in:\n{content}");
        }
        Ok(())
    }

    #[test]
    fn test_generate_i18n_context_class() -> Result<()> {
        let mut content = String::new();
        generate_i18n_context_class(&mut content)?;

        assert!(content.contains("class I18nContext(I18nStub):"));
        assert!(content.contains("def get(self, key: str, /, **kwargs: Any) -> str:"));
        assert!(
            content.contains("async def set_locale(self, locale: str, **kwargs: Any) -> None:")
        );
        assert!(content.contains("@contextmanager"));
        assert!(content.contains("def use_locale(self, locale: str) -> Generator[I18nContext]:"));
        assert!(
            content.contains("def use_context(self, **kwargs: Any) -> Generator[I18nContext]:")
        );
        assert!(content.contains("def set_context(self, **kwargs: Any) -> None:"));

        Ok(())
    }

    #[test]
    fn test_generate_lazy_factory_class() -> Result<()> {
        let mut content = String::new();
        generate_lazy_factory_class(&mut content)?;

        assert!(content.contains("class LazyFactory(I18nStub):"));
        assert!(content.contains("key_separator: str"));
        assert!(content.contains("def set_separator(self, key_separator: str) -> None:"));
        assert!(content.contains("def __call__(self, key: str, /, **kwargs: Any) -> LazyProxy:"));

        Ok(())
    }

    #[test]
    fn test_generate_class_body_empty() -> Result<()> {
        let tree = IndexMap::new();
        let mut content = String::new();

        generate_class_body(&tree, &mut content, 1)?;

        assert!(content.contains("pass"));

        Ok(())
    }

    #[test]
    fn test_generate_inner_class() -> Result<()> {
        let mut children = IndexMap::new();
        children.insert(
            "test".to_string(),
            TreeNode::Leaf {
                meta: Metadata {
                    args: vec![],
                    translation: "Test".to_string(),
                },
                children: IndexMap::new(),
            },
        );

        let mut content = String::new();
        generate_inner_class(
            "TestClass",
            &inner_class_name("TestClass"),
            &children,
            &mut content,
            1,
        )?;

        assert!(content.contains("class __TestClass:"));
        assert!(content.contains("def test(**kwargs: Any)"));

        Ok(())
    }

    #[test]
    fn test_format_literal_value_escaping() {
        assert_eq!(format_literal_value("simple"), "'simple'");
        assert_eq!(format_literal_value("with'quote"), "'with\\'quote'");
        assert_eq!(format_literal_value("multi\nline"), "'multi\\nline'");
        assert_eq!(format_literal_value("with { $var }"), "'with { $var }'");
    }

    #[test]
    fn test_generate_overloaded_node_comprehensive() -> Result<()> {
        let mut children = IndexMap::new();
        children.insert(
            "nested".to_string(),
            TreeNode::Leaf {
                meta: Metadata {
                    args: vec!["nested_arg".to_string()],
                    translation: "Nested message".to_string(),
                },
                children: IndexMap::new(),
            },
        );

        let meta = Metadata {
            args: vec!["arg1".to_string(), "arg2".to_string()],
            translation: "Test with args".to_string(),
        };

        let mut content = String::new();
        generate_overloaded_node(
            "overloaded",
            &inner_class_name("overloaded"),
            &meta,
            &children,
            &mut content,
            1,
        )?;

        assert!(content.contains("@staticmethod"));
        assert!(content.contains("@overload"));
        assert!(content.contains("def overloaded(*, arg1: Any, arg2: Any, **kwargs: Any)"));
        assert!(content.contains("class __Overloaded:"));

        Ok(())
    }

    #[test]
    fn test_generate_method_no_args() {
        let meta = Metadata {
            args: vec![],
            translation: "No args message".to_string(),
        };

        let mut content = String::new();
        generate_method("simple", &meta, &mut content, 1);

        assert!(content.contains("@staticmethod"));
        assert!(content.contains("def simple(**kwargs: Any)"));
        assert!(content.contains("Literal['No args message']"));
    }

    #[test]
    fn test_generate_method_with_args() {
        let meta = Metadata {
            args: vec!["name".to_string(), "count".to_string()],
            translation: "Hello {name}, you have {count} items".to_string(),
        };

        let mut content = String::new();
        generate_method("complex", &meta, &mut content, 1);

        assert!(content.contains("@staticmethod"));
        assert!(content.contains("def complex(*, name: Any, count: Any, **kwargs: Any)"));
        assert!(content.contains("Literal['Hello {name}, you have {count} items']"));
    }

    #[test]
    fn test_generate_stub_content_comprehensive() -> Result<()> {
        let mut tree = IndexMap::new();

        // Add various node types
        tree.insert(
            "simple".to_string(),
            TreeNode::Leaf {
                meta: Metadata {
                    args: vec![],
                    translation: "Simple".to_string(),
                },
                children: IndexMap::new(),
            },
        );

        tree.insert(
            "complex".to_string(),
            TreeNode::Leaf {
                meta: Metadata {
                    args: vec!["arg".to_string()],
                    translation: "Complex with {arg}".to_string(),
                },
                children: IndexMap::new(),
            },
        );

        let mut nested_children = IndexMap::new();
        nested_children.insert(
            "child".to_string(),
            TreeNode::Leaf {
                meta: Metadata {
                    args: vec![],
                    translation: "Child".to_string(),
                },
                children: IndexMap::new(),
            },
        );

        tree.insert("nested".to_string(), TreeNode::Branch(nested_children));

        let content = generate_stub_content(&tree)?;

        assert!(content.contains("# mypy: ignore-errors"));
        assert!(content.contains("from collections.abc import Generator"));
        assert!(content.contains("from typing import Any, Literal, overload"));
        assert!(content.contains("class I18nContext(I18nStub):"));
        assert!(content.contains("class LazyFactory(I18nStub):"));
        assert!(content.contains("class I18nStub:"));
        assert!(content.contains("def simple(**kwargs: Any)"));
        assert!(content.contains("def complex(*, arg: Any, **kwargs: Any)"));
        assert!(content.contains("class __Nested:"));
        assert!(content.contains("def child(**kwargs: Any)"));

        Ok(())
    }
}
