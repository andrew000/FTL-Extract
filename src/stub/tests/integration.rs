use ruff_python_ast::{Expr, Stmt, StmtClassDef};
use std::collections::HashSet;
use std::fs;
use stub::{StubConfig, generate_stub};
use tempfile::TempDir;

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn test_generate_stub_integration() -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let ftl_dir = temp_dir.path().join("ftl");
        let output_file = temp_dir.path().join("stub.pyi");

        fs::create_dir(&ftl_dir)?;

        let test_ftl = r#"# Test FTL file for integration testing
hello = Hello, { $name }!
goodbye = Goodbye, { $name }!

chat-settings-timezone = { $timezone }
chat-settings-unknown = Unknown setting

-warn-emoji = ⚠️
-confirm-emoji = ✅

test-term-reference = Check this: { -warn-emoji }
"#;
        fs::write(ftl_dir.join("test.ftl"), test_ftl)?;

        let config = StubConfig {
            locales_path: ftl_dir,
            stub_path: output_file.clone(),
            export_tree: false,
        };

        generate_stub(config)?;

        assert!(output_file.exists());

        let content = fs::read_to_string(&output_file)?;

        assert!(content.contains("# mypy: ignore-errors"));
        assert!(content.contains("class I18nContext(I18nStub)"));
        assert!(content.contains("class LazyFactory(I18nStub)"));
        assert!(content.contains("class I18nStub:"));
        assert!(content.contains("def hello(*, name: Any, **kwargs: Any)"));
        assert!(content.contains("def goodbye(*, name: Any, **kwargs: Any)"));

        // chat-settings-timezone splits into chat → settings → timezone
        assert!(content.contains("class __Chat:"));
        assert!(content.contains("class __Settings:"));
        assert!(content.contains("def timezone(*, timezone: Any, **kwargs: Any)"));

        Ok(())
    }

    #[test]
    fn test_generate_stub_with_tree_export() -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let ftl_dir = temp_dir.path().join("ftl");
        let output_file = temp_dir.path().join("stub.pyi");
        let json_file = temp_dir.path().join("stub.json");

        fs::create_dir(&ftl_dir)?;

        let test_ftl = "simple-message = Simple test message\n";
        fs::write(ftl_dir.join("test.ftl"), test_ftl)?;

        let config = StubConfig {
            locales_path: ftl_dir,
            stub_path: output_file.clone(),
            export_tree: true,
        };

        generate_stub(config)?;

        assert!(output_file.exists());
        assert!(json_file.exists());

        let json_content = fs::read_to_string(&json_file)?;
        let _parsed: serde_json::Value = serde_json::from_str(&json_content)?;

        Ok(())
    }

    #[test]
    fn test_generate_stub_empty_directory() -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let ftl_dir = temp_dir.path().join("ftl");
        let output_file = temp_dir.path().join("stub.pyi");

        fs::create_dir(&ftl_dir)?;

        let config = StubConfig {
            locales_path: ftl_dir,
            stub_path: output_file.clone(),
            export_tree: false,
        };

        generate_stub(config)?;

        assert!(output_file.exists());

        let content = fs::read_to_string(&output_file)?;
        assert!(content.contains("class I18nStub:"));
        assert!(content.contains("pass"));

        Ok(())
    }
}

/// Fails when a class name is declared twice in one scope: the module, a class or a function.
fn assert_no_class_is_declared_twice(body: &[Stmt], scope: &str) {
    let mut declared = HashSet::new();
    for stmt in body {
        match stmt {
            Stmt::ClassDef(class) => {
                let name = class.name.id.as_str();
                assert!(
                    declared.insert(name.to_string()),
                    "class `{name}` is declared twice in `{scope}`"
                );
                assert_no_class_is_declared_twice(&class.body, &format!("{scope}.{name}"));
            }
            Stmt::FunctionDef(function) => assert_no_class_is_declared_twice(
                &function.body,
                &format!("{scope}.{}", function.name.id.as_str()),
            ),
            // Their blocks are in the same scope; the stub has none of them, and if it gets
            // one, this walk has to look inside it.
            Stmt::If(_)
            | Stmt::For(_)
            | Stmt::While(_)
            | Stmt::With(_)
            | Stmt::Try(_)
            | Stmt::Match(_) => panic!("a block statement in `{scope}`"),
            _ => {}
        }
    }
}

/// The class in `body` that `attribute = __Class` names, found by its name alone, as a type
/// checker finds it: the name must be declared once.
fn class_of<'a>(body: &'a [Stmt], attribute: &str) -> &'a StmtClassDef {
    let class_name = body
        .iter()
        .find_map(|stmt| match stmt {
            Stmt::Assign(assign) => match (assign.targets.as_slice(), assign.value.as_ref()) {
                ([Expr::Name(target)], Expr::Name(value)) if target.id.as_str() == attribute => {
                    Some(value.id.as_str())
                }
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("no `{attribute} = …`"));
    let mut classes = body.iter().filter_map(|stmt| match stmt {
        Stmt::ClassDef(class) if class.name.id.as_str() == class_name => Some(class),
        _ => None,
    });
    let class = classes
        .next()
        .unwrap_or_else(|| panic!("no class `{class_name}`"));
    assert!(
        classes.next().is_none(),
        "class `{class_name}` of `{attribute}` is declared more than once"
    );
    class
}

/// The keyword-only parameters of the method `name` declared in `class`.
fn keyword_parameters(class: &StmtClassDef, name: &str) -> Vec<String> {
    class
        .body
        .iter()
        .find_map(|stmt| match stmt {
            Stmt::FunctionDef(function) if function.name.id.as_str() == name => Some(
                function
                    .parameters
                    .kwonlyargs
                    .iter()
                    .map(|parameter| parameter.parameter.name.id.as_str().to_string())
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no method `{name}` in `{}`", class.name.id.as_str()))
}

#[test]
fn test_keys_that_give_the_same_class_name_get_classes_of_their_own() -> anyhow::Result<()> {
    // `foo_bar` and `fooBar`, `foo` and `Foo` are all `FooBar` or `Foo` in PascalCase: at the
    // top, under another key, and for `foo`, which is a message and a prefix at once.
    let temp_dir = TempDir::new()?;
    let ftl_dir = temp_dir.path().join("ftl");
    fs::create_dir(&ftl_dir)?;
    fs::write(
        ftl_dir.join("test.ftl"),
        "foo_bar-x = First { $a }\n\
         fooBar-x = Second { $b }\n\
         fooBar-y = Only in the second\n\
         foo = Foo\n\
         foo-x = Lower\n\
         Foo-x = Upper { $c }\n\
         menu-foo_bar-x = Nested first { $d }\n\
         menu-fooBar-x = Nested second { $e }\n",
    )?;
    let stub_path = temp_dir.path().join("stub.pyi");
    generate_stub(StubConfig {
        locales_path: ftl_dir,
        stub_path: stub_path.clone(),
        export_tree: false,
    })?;
    let content = fs::read_to_string(&stub_path)?;

    let module = ruff_python_parser::parse_module(&content)
        .unwrap_or_else(|error| panic!("{error}:\n{content}"))
        .into_syntax();
    assert_no_class_is_declared_twice(&module.body, "<module>");

    // Every attribute leads to the keys under it, with their own arguments.
    let stub = module
        .body
        .iter()
        .find_map(|stmt| match stmt {
            Stmt::ClassDef(class) if class.name.id.as_str() == "I18nStub" => Some(class),
            _ => None,
        })
        .expect("class I18nStub");
    assert_eq!(
        keyword_parameters(class_of(&stub.body, "foo_bar"), "x"),
        ["a"]
    );
    assert_eq!(
        keyword_parameters(class_of(&stub.body, "fooBar"), "x"),
        ["b"]
    );
    assert!(keyword_parameters(class_of(&stub.body, "fooBar"), "y").is_empty());
    assert!(keyword_parameters(class_of(&stub.body, "foo"), "x").is_empty());
    assert_eq!(keyword_parameters(class_of(&stub.body, "Foo"), "x"), ["c"]);
    let menu = class_of(&stub.body, "menu");
    assert_eq!(
        keyword_parameters(class_of(&menu.body, "foo_bar"), "x"),
        ["d"]
    );
    assert_eq!(
        keyword_parameters(class_of(&menu.body, "fooBar"), "x"),
        ["e"]
    );
    Ok(())
}

#[test]
fn test_generate_stub_reports_write_failure_instead_of_panicking() -> anyhow::Result<()> {
    let temp_dir = TempDir::new()?;
    let ftl_dir = temp_dir.path().join("ftl");
    fs::create_dir(&ftl_dir)?;
    fs::write(ftl_dir.join("test.ftl"), "hello = Hello\n")?;

    // The stub path's parent is a regular file, so the write cannot succeed.
    let blocker = temp_dir.path().join("blocker");
    fs::write(&blocker, "file")?;

    let error = generate_stub(StubConfig {
        locales_path: ftl_dir,
        stub_path: blocker.join("stub.pyi"),
        export_tree: false,
    })
    .unwrap_err();

    assert!(error.to_string().contains("Failed to write stub file"));
    assert_eq!(fs::read_to_string(&blocker)?, "file");
    Ok(())
}
