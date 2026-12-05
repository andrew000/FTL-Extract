# FTL-Extract

**FTL-Extract** keeps the [Fluent](https://projectfluent.org/) translation files of a Python project in sync with the
code that uses them. It reads your `.py` files, finds every translation key, and writes the `.ftl` files for each
locale: new keys are added, keys the code no longer uses are commented out, and existing translations are left alone.

The `ftl` command is written in Rust and ships as a native binary inside the Python wheel, so it needs no Python
dependencies at runtime and handles tens of thousands of keys in well under a second.

## What it does

`ftl extract`
:   Scans Python code for calls such as `i18n.get("welcome", name=name)` or `i18n.menu.title()` and updates the
    `.ftl` files of every locale. See [ftl extract](commands/extract.md).

`ftl stub`
:   Generates a `.pyi` stub from your `.ftl` files, so editors autocomplete `i18n.menu.title()` and type checkers
    know its arguments. See [ftl stub](commands/stub.md).

`ftl check`
:   Validates translations for CI: syntax errors, duplicate keys, broken references, keys missing from a locale, keys
    no longer used, untranslated placeholders, variables that do not match the code, and messages, files and variables
    that differ from a reference locale. Problems can be printed as GitHub Actions annotations. See
    [ftl check](commands/check.md).

`ftl stats`
:   Shows how far each locale is translated, as a table or JSON, and can fail CI below a percent. See
    [ftl stats](commands/stats.md).

`ftl rename`
:   Renames a message in the Python code and in every locale at once, and can move it to another `.ftl` file. See
    [ftl rename](commands/rename.md).

## Installation

=== "uv"

    ```shell
    uv add --dev FTL-Extract
    ```

=== "pip"

    ```shell
    pip install FTL-Extract
    ```

FTL-Extract supports Python 3.11 to 3.15. Wheels are published for Linux (manylinux and musllinux, x86_64 and
aarch64), Windows (x86_64) and macOS (arm64 and x86_64).

Check that the binary is available:

```shell
ftl --version
```

## Next steps

- [Getting started](getting-started.md) walks through a small project from the first extraction to a CI check.
- [Configuration](configuration.md) lists every `pyproject.toml` key.
- [How keys are found](concepts/keys.md) explains which Python calls are recognized.
