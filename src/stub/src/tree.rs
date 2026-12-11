use crate::fluent::Message;
use anyhow::{Context, Result};
use common::{is_python_identifier, is_python_keyword, write_atomically};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub args: Vec<String>,
    /// First line only; used as the Literal type annotation value.
    pub translation: String,
}

/// A node is either a branch (pure namespace) or a leaf (has a translation).
/// A leaf can also have children when a key is both a message and a prefix, requiring `@overload`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TreeNode {
    Branch(IndexMap<String, TreeNode>),
    Leaf {
        #[serde(rename = "$_meta$")]
        meta: Metadata,
        #[serde(flatten)]
        children: IndexMap<String, TreeNode>,
    },
}

impl TreeNode {
    fn new_branch() -> Self {
        TreeNode::Branch(IndexMap::new())
    }

    pub fn new_leaf(meta: Metadata) -> Self {
        TreeNode::Leaf {
            meta,
            children: IndexMap::new(),
        }
    }

    fn children_mut(&mut self) -> &mut IndexMap<String, TreeNode> {
        match self {
            TreeNode::Branch(children) => children,
            TreeNode::Leaf { children, .. } => children,
        }
    }

    pub fn children(&self) -> &IndexMap<String, TreeNode> {
        match self {
            TreeNode::Branch(children) => children,
            TreeNode::Leaf { children, .. } => children,
        }
    }

    pub fn metadata(&self) -> Option<&Metadata> {
        match self {
            TreeNode::Leaf { meta, .. } => Some(meta),
            TreeNode::Branch(_) => None,
        }
    }

    pub fn has_metadata(&self) -> bool {
        matches!(self, TreeNode::Leaf { .. })
    }
}

/// The attributes `I18nContext` and `LazyFactory` have themselves. A key that starts with one
/// would be declared twice in the stub, and the attribute reads as the member, not as the key.
const CLASS_MEMBERS: [&str; 7] = [
    "get",
    "set_locale",
    "use_locale",
    "use_context",
    "set_context",
    "set_separator",
    "key_separator",
];

/// Why the stub cannot hold `key`, or `None` when every `-`-separated part of it can name a
/// method or a class.
///
/// A Fluent identifier is wider than a Python one: `class`, `error-404`, `a--b` and `trailing-`
/// are all keys, and a method or class named after a part of them is a syntax error that makes
/// type checkers reject the whole stub.
pub(crate) fn key_problem(key: &str) -> Option<String> {
    for (index, part) in key.split('-').enumerate() {
        if part.is_empty() {
            return Some("it has an empty part next to a `-`".to_string());
        }
        if is_python_keyword(part) {
            return Some(format!("`{part}` is a Python keyword"));
        }
        if !is_python_identifier(part) {
            return Some(format!("`{part}` is not a Python name"));
        }
        // Inside a class Python rewrites `__name` and gives `__name__` a meaning of its own.
        if part.starts_with("__") {
            return Some(format!(
                "`{part}` starts with `__`, which is special in a class"
            ));
        }
        if index == 0 && CLASS_MEMBERS.contains(&part) {
            return Some(format!(
                "`{part}` is an attribute of `I18nContext` or `LazyFactory`"
            ));
        }
    }
    None
}

/// The variables of a message that can be named parameters of its method, and the ones that
/// cannot: `$from` and `$user-name` are Fluent variables but not Python parameters. Those are
/// still accepted through `**kwargs`, as `**{"user-name": ...}`.
pub(crate) fn signature_args(args: Vec<String>) -> (Vec<String>, Vec<String>) {
    args.into_iter()
        // `kwargs` would be declared twice, next to `**kwargs`, which accepts it anyway.
        .filter(|arg| arg != "kwargs")
        .partition(|arg| is_python_identifier(arg))
}

/// Build nested tree structure from flat message keys
///
/// Converts flat keys like "greeting-hello" into nested structure:
/// ```text
/// greeting
///   hello
///     metadata
/// ```
///
/// A key the stub cannot hold is left out with a warning, and so is a variable that cannot be a
/// parameter: one such key from a translator must not cost the project its whole stub.
pub fn build_tree(messages: IndexMap<String, Message>) -> Result<IndexMap<String, TreeNode>> {
    let mut tree = IndexMap::new();

    for (key, message) in messages {
        if let Some(problem) = key_problem(&key) {
            log::warn!(
                "Key `{key}` is left out of the stub: {problem}. It is still available as \
                 `i18n.get(\"{key}\")`."
            );
            continue;
        }
        let (args, dropped_args) = signature_args(message.args);
        if !dropped_args.is_empty() {
            log::warn!(
                "Key `{key}`: {} cannot be named in a Python signature and {} left out of the \
                 stub; pass {} as `**{{\"name\": value}}`.",
                dropped_args
                    .iter()
                    .map(|arg| format!("`${arg}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                if dropped_args.len() == 1 { "is" } else { "are" },
                if dropped_args.len() == 1 {
                    "it"
                } else {
                    "them"
                },
            );
        }

        // `split` always yields at least one part.
        let parts: Vec<&str> = key.split('-').collect();
        let mut current = &mut tree;

        for part in &parts[..parts.len() - 1] {
            if !current.contains_key(*part) {
                current.insert(part.to_string(), TreeNode::new_branch());
            }

            let node = current.get_mut(*part).unwrap();
            current = node.children_mut();
        }

        let final_part = parts[parts.len() - 1];
        let metadata = Metadata {
            args,
            translation: message.translation,
        };

        // Keys are unique, so a node already here is a branch made for a longer key such as
        // `menu-title` before `menu`: it becomes a leaf that keeps those children, in place.
        let children = current
            .get_mut(final_part)
            .map(|node| std::mem::take(node.children_mut()))
            .unwrap_or_default();
        current.insert(
            final_part.to_string(),
            TreeNode::Leaf {
                meta: metadata,
                children,
            },
        );
    }

    Ok(tree)
}

pub fn export_tree_json<P: AsRef<Path>>(tree: &IndexMap<String, TreeNode>, path: P) -> Result<()> {
    let json = serde_json::to_string_pretty(tree)?;
    write_atomically(path.as_ref(), json.as_bytes())
        .with_context(|| format!("Failed to write tree file {}", path.as_ref().display()))?;
    Ok(())
}

/// Returns true when a key is both a message and a namespace prefix, requiring `@overload` in the stub.
pub fn needs_overload(node: &TreeNode) -> bool {
    match node {
        TreeNode::Leaf { children, .. } => !children.is_empty(),
        TreeNode::Branch(_) => false,
    }
}

/// Returns keys in sorted order for deterministic output.
pub fn sorted_keys(map: &IndexMap<String, TreeNode>) -> Vec<String> {
    let mut keys: Vec<_> = map.keys().cloned().collect();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fluent::Message;

    #[test]
    fn test_build_simple_tree() {
        let mut messages = IndexMap::new();
        messages.insert(
            "greeting-hello".to_string(),
            Message {
                id: "greeting-hello".to_string(),
                args: vec!["name".to_string()],
                translation: "Hello, {name}!".to_string(),
            },
        );

        let tree = build_tree(messages).unwrap();

        assert_eq!(tree.len(), 1);
        assert!(tree.contains_key("greeting"));

        let greeting = tree.get("greeting").unwrap();
        let greeting_children = greeting.children();
        assert!(greeting_children.contains_key("hello"));

        let hello = greeting_children.get("hello").unwrap();
        assert!(hello.has_metadata());

        let metadata = hello.metadata().unwrap();
        assert_eq!(metadata.args, vec!["name".to_string()]);
        assert_eq!(metadata.translation, "Hello, {name}!");
    }

    #[test]
    fn test_build_nested_tree() {
        let mut messages = IndexMap::new();
        messages.insert(
            "app-menu-file-open".to_string(),
            Message {
                id: "app-menu-file-open".to_string(),
                args: vec![],
                translation: "Open".to_string(),
            },
        );

        let tree = build_tree(messages).unwrap();

        // Navigate: app -> menu -> file -> open
        let app = tree.get("app").unwrap();
        let menu = app.children().get("menu").unwrap();
        let file = menu.children().get("file").unwrap();
        let open = file.children().get("open").unwrap();

        assert!(open.has_metadata());
        let metadata = open.metadata().unwrap();
        assert_eq!(metadata.translation, "Open");
    }

    #[test]
    fn test_overload_detection() {
        let mut messages = IndexMap::new();

        // Create both "greeting" and "greeting-hello"
        messages.insert(
            "greeting".to_string(),
            Message {
                id: "greeting".to_string(),
                args: vec![],
                translation: "Greetings".to_string(),
            },
        );
        messages.insert(
            "greeting-hello".to_string(),
            Message {
                id: "greeting-hello".to_string(),
                args: vec!["name".to_string()],
                translation: "Hello, {name}!".to_string(),
            },
        );

        let tree = build_tree(messages).unwrap();
        let greeting = tree.get("greeting").unwrap();

        assert!(needs_overload(greeting));
    }

    #[test]
    fn test_export_tree_json() -> Result<()> {
        let mut messages = IndexMap::new();
        messages.insert(
            "test".to_string(),
            Message {
                id: "test".to_string(),
                args: vec!["arg".to_string()],
                translation: "Test message".to_string(),
            },
        );

        let tree = build_tree(messages)?;

        let temp_dir = tempfile::TempDir::new()?;
        let json_path = temp_dir.path().join("tree.json");

        export_tree_json(&tree, &json_path)?;

        assert!(json_path.exists());

        let json_content = std::fs::read_to_string(&json_path)?;
        let parsed: serde_json::Value = serde_json::from_str(&json_content)?;

        assert!(parsed.get("test").is_some());

        Ok(())
    }

    #[test]
    fn test_sorted_keys() {
        let mut map = IndexMap::new();
        map.insert("zebra".to_string(), TreeNode::Branch(IndexMap::new()));
        map.insert("apple".to_string(), TreeNode::Branch(IndexMap::new()));
        map.insert("banana".to_string(), TreeNode::Branch(IndexMap::new()));

        let sorted = sorted_keys(&map);
        assert_eq!(sorted, vec!["apple", "banana", "zebra"]);
    }

    #[test]
    fn test_tree_node_edge_cases() {
        // Test empty tree
        let empty_messages = IndexMap::new();
        let empty_tree = build_tree(empty_messages).unwrap();
        assert!(empty_tree.is_empty());

        // Test single message
        let mut single_message = IndexMap::new();
        single_message.insert(
            "single".to_string(),
            Message {
                id: "single".to_string(),
                args: vec![],
                translation: "Single message".to_string(),
            },
        );

        let single_tree = build_tree(single_message).unwrap();
        assert_eq!(single_tree.len(), 1);
        assert!(single_tree.contains_key("single"));
    }

    #[test]
    fn test_tree_node_methods() {
        let mut children = IndexMap::new();
        children.insert("child".to_string(), TreeNode::Branch(IndexMap::new()));

        let metadata = Metadata {
            args: vec!["test".to_string()],
            translation: "Test".to_string(),
        };

        // Test Leaf node
        let leaf = TreeNode::Leaf {
            meta: metadata.clone(),
            children: children.clone(),
        };

        assert!(leaf.has_metadata());
        assert_eq!(leaf.metadata().unwrap().args, vec!["test".to_string()]);
        assert_eq!(leaf.children().len(), 1);
        assert!(leaf.children().contains_key("child"));

        // Test Branch node
        let branch = TreeNode::Branch(children.clone());
        assert!(!branch.has_metadata());
        assert!(branch.metadata().is_none());
        assert_eq!(branch.children().len(), 1);
    }

    #[test]
    fn test_parent_key_after_child_key_becomes_an_overloaded_leaf() {
        let message = |id: &str, args: &[&str], translation: &str| Message {
            id: id.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            translation: translation.to_string(),
        };
        let build = |order: &[&str]| {
            let mut messages = IndexMap::new();
            for id in order {
                let entry = match *id {
                    "menu" => message("menu", &[], "Menu"),
                    "menu-title" => message("menu-title", &["name"], "Title { $name }"),
                    _ => unreachable!(),
                };
                messages.insert(id.to_string(), entry);
            }
            build_tree(messages).unwrap()
        };

        // `menu-title` first makes `menu` a branch, which `menu` then turns into a leaf that
        // keeps `title` as a child.
        let child_first = build(&["menu-title", "menu"]);
        let menu = child_first.get("menu").unwrap();
        assert!(needs_overload(menu));
        assert_eq!(menu.metadata().unwrap().translation, "Menu");
        assert!(menu.children().contains_key("title"));

        // The stub does not depend on which key came first.
        let parent_first = build(&["menu", "menu-title"]);
        let stub = crate::generator::generate_stub_content(&child_first).unwrap();
        assert_eq!(
            stub,
            crate::generator::generate_stub_content(&parent_first).unwrap()
        );
        assert!(
            stub.contains("def menu(**kwargs: Any) -> Literal['Menu']:"),
            "{stub}"
        );
        assert!(stub.contains("class __Menu:"), "{stub}");
        assert!(
            stub.contains("def title(*, name: Any, **kwargs: Any)"),
            "{stub}"
        );
    }

    #[test]
    fn test_key_problem() {
        for key in [
            "hello",
            "menu-title",
            "user_profile-name",
            "a-b-c",
            "match",
            "menu-get",
            "page2-title",
        ] {
            assert_eq!(key_problem(key), None, "{key}");
        }
        for (key, problem) in [
            ("class", "`class` is a Python keyword"),
            ("menu-import", "`import` is a Python keyword"),
            ("error-404", "`404` is not a Python name"),
            ("a--b", "it has an empty part next to a `-`"),
            ("trailing-", "it has an empty part next to a `-`"),
            (
                "menu-__init__",
                "`__init__` starts with `__`, which is special in a class",
            ),
            (
                "get",
                "`get` is an attribute of `I18nContext` or `LazyFactory`",
            ),
            (
                "set_locale-done",
                "`set_locale` is an attribute of `I18nContext` or `LazyFactory`",
            ),
        ] {
            assert_eq!(key_problem(key).as_deref(), Some(problem), "{key}");
        }
    }

    #[test]
    fn test_signature_args_keep_only_python_parameters() {
        let args = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };

        let (kept, dropped) = signature_args(args(&[
            "name",
            "from",
            "user-name",
            "kwargs",
            "count",
            "class",
        ]));

        assert_eq!(kept, ["name", "count"]);
        assert_eq!(dropped, ["from", "user-name", "class"]);
    }

    #[test]
    fn test_keys_and_variables_python_cannot_name_stay_out_of_the_stub() {
        let message = |id: &str, args: &[&str]| {
            (
                id.to_string(),
                Message {
                    id: id.to_string(),
                    args: args.iter().map(|arg| arg.to_string()).collect(),
                    translation: id.to_string(),
                },
            )
        };
        let messages: IndexMap<String, Message> = [
            message("class", &[]),
            message("menu-import", &[]),
            message("menu-title", &[]),
            message("error-404", &[]),
            message("a--b", &[]),
            message("trailing-", &[]),
            message("get", &[]),
            message("transfer", &["from", "amount"]),
            message("user", &["user-name"]),
            message("both", &["kwargs", "x"]),
        ]
        .into_iter()
        .collect();

        let tree = build_tree(messages).unwrap();

        // The keys that fit are all there; of `menu-*` only the one that fits.
        assert_eq!(sorted_keys(&tree), ["both", "menu", "transfer", "user"]);
        assert_eq!(sorted_keys(tree["menu"].children()), ["title"]);
        assert_eq!(tree["transfer"].metadata().unwrap().args, ["amount"]);
        assert!(tree["user"].metadata().unwrap().args.is_empty());
        assert_eq!(tree["both"].metadata().unwrap().args, ["x"]);

        let stub = crate::generator::generate_stub_content(&tree).unwrap();
        for broken in [
            "def class(",
            "def import(",
            "def 404(",
            "from: Any",
            "user-name",
            "kwargs: Any, **kwargs",
            "class __:",
            "def (",
            "\n     = ",
        ] {
            assert!(!stub.contains(broken), "{broken:?} in:\n{stub}");
        }
        assert!(
            stub.contains("def transfer(*, amount: Any, **kwargs: Any)"),
            "{stub}"
        );
        assert!(stub.contains("def user(**kwargs: Any)"), "{stub}");
        // The stub's own `get` is the only one.
        assert_eq!(stub.matches("def get(").count(), 1, "{stub}");
    }

    #[test]
    fn test_a_branch_does_not_need_an_overload() {
        assert!(!needs_overload(&TreeNode::new_branch()));
    }
}
