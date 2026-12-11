# `ftl extract`

```
ftl extract [OPTIONS] [CODE_PATH] [LOCALES_PATH]
```

Scans the Python files under `CODE_PATH` for translation keys and updates the `.ftl` files under `LOCALES_PATH`, one
directory per locale:

```
LOCALES_PATH/
├── en/
│   └── _default.ftl
└── uk/
    └── _default.ftl
```

Both paths can come from [`[tool.ftl-extract.extract]`](../configuration.md#toolftl-extractextract) instead.

## What changes in the `.ftl` files

For every locale, `ftl extract` compares the keys found in code with the messages already stored:

| Situation                                              | Result                                                         |
|--------------------------------------------------------|----------------------------------------------------------------|
| Key in code, not in the locale                         | Added with a placeholder value, e.g. `welcome = welcome{ $name }`. |
| Key in code and in the locale, same variables          | Left as it is.                                                 |
| Key in code and in the locale, different variables     | The old message is commented out and a new placeholder is written. |
| Key in the locale, not in code                         | Commented out.                                                 |
| Key in the locale, but in a different file than code says | Commented out in the old file and added to the expected one. |

New keys are appended to their file in alphabetical order. Keys already in a file keep their position, and terms and
comments stay where they are.

A message referenced by another message (`{ other-message }`) counts as used, even when Python code does not call it.
That includes a reference from an attribute, such as `.title = { other-message }`, as in `ftl check --check stale`.
A message that references a message or term that does not exist aborts the run.

A `.ftl` file that starts with a byte order mark is read without it; when `ftl extract` rewrites the file, the mark
is not written back. A file whose last entry is commented out does not end in an empty line.

With `--comment-keys-mode warn`, nothing is commented out: unused keys and variable mismatches are reported as warnings
instead. To exempt a single message, use an [ignore marker](../concepts/ignore-markers.md).

## Errors that stop the run

`ftl extract` writes nothing when any of these happen:

- A `.ftl` file has a syntax error. `ftl check --check syntax` shows the file, line and column. Placeables and call
  arguments nested deeper than 100 levels are a syntax error too.
- A Python file cannot be read or parsed. Keys used in that file would otherwise look unused and be commented out.
  Pass `--allow-parse-errors` to skip such files with a warning. Brackets nested deeper than 1000 levels, the braces
  of f-string replacement fields included, are a `parse-error` too, at the bracket that goes past the limit; brackets
  in strings and comments do not count.
- A `_path=` does not name a `.ftl` file inside the locale directory (`invalid-path`), or a key is not a Fluent
  identifier (`invalid-key`); see [File layout](../concepts/file-layout.md#choosing-a-file-with-_path).
- A keyword argument is not a Fluent variable name (`invalid-kwarg`); see
  [Variables and kwargs](../concepts/kwargs.md#names-that-are-not-fluent-variables).
- A new file to write is one `ftl` would not read: it is in a hidden directory, or a `.gitignore` or `.ignore` of the
  locale excludes it; see [File layout](../concepts/file-layout.md#files-ftl-would-not-read).
- A file to write exists but was not read, or two files to write, or their directories, differ only in the case of
  their names; see
  [File layout](../concepts/file-layout.md#files-ftl-extract-does-not-overwrite).
- The same key is used with different `_path=` values, or with different keyword arguments. The error names both call
  sites:

  ```
  [ERROR cli] Error during extraction: Extraction aborted: 1 problem found in Python sources, no .ftl files were written.
            - [key-message-conflict] Fluent key welcome is used with different keyword arguments: name and user (app/a.py:1:1, app/b.py:1:1)
  ```

## Options

`-l`, `--language <CODE>`
:   A locale to create or update. Repeat for several locales; a locale named twice is processed once. Default: `en`.

`-k`, `--i18n-keys <NAME>`
:   Names that start a translation call. Replaces the default list: `i18n`, `L`, `LazyProxy`, `LazyFilter`.

`-K`, `--i18n-keys-append <NAME>`
:   Add a name to the list instead of replacing it, e.g. `-K LF`.

`-p`, `--i18n-keys-prefix <NAME>`
:   Objects that hold the i18n name as an attribute. With `-p self`, `self.i18n.get("key")` and `self.i18n.key()` are
    recognized. See [How keys are found](../concepts/keys.md#prefixes).

`-e`, `--exclude-dirs <GLOB>`
:   Paths to skip. Replaces the default list: `**/.venv/**`, `**/venv/**`, `**/.git/**`, `**/__pycache__/**`,
    `**/.pytest_cache/**`. Files ignored by a `.gitignore` inside the code path are always skipped; one above it is
    not read. See [Which files are scanned](../concepts/keys.md#which-files-are-scanned).

`-E`, `--exclude-dirs-append <GLOB>`
:   Add a path to skip, e.g. `-E './tests/*'`.

`-i`, `--ignore-attributes <NAME>`
:   Method names that are not keys, such as `i18n.set_locale()`. Replaces the default list: `set_locale`,
    `use_locale`, `use_context`, `set_context`.

`-I`, `--ignore-attributes-append <NAME>`
:   Add a method name to ignore, e.g. `-I core` for `i18n.core.something()`.

`--ignore-kwargs <NAME>`
:   Keyword arguments that are not Fluent variables, e.g. `--ignore-kwargs when` for
    `aiogram_dialog.I18nFormat("key", when="flag")`.

`--default-ftl-file <PATH>`
:   File for keys without `_path=`. Default: `_default.ftl`.

`--comment-keys-mode <MODE>`
:   `comment` (default) comments out unused and mismatched messages; `warn` only reports them.

`--line-endings <MODE>`
:   Line endings of written files: `lf` or `crlf`. With `default`, files are written with `\n` on every
    platform; the line endings a file had before are not kept. `cr` is no longer accepted: Fluent does not end a
    line at a lone carriage return, so `ftl` could not read such a file back.

A written file keeps the permissions it had; a new file gets the usual ones for a new file (`0666` less the umask on
Linux and macOS).

`--dry-run`
:   Do everything except writing files. Each file that would change is listed, and the command exits with `1` when
    there is at least one, so CI can check that the `.ftl` files are up to date:

    ```
    [INFO  extractor::ftl] [DRY-RUN] Would write app/locales/uk/buttons.ftl. 1 entries.
    [ERROR cli] Dry run: 1 .ftl file(s) would change
    ```

`--diff`
:   Print a unified diff of every `.ftl` file that changes, or with `--dry-run` would change, to stdout. Logs stay on
    stderr, so the diff can be piped to `git apply` or saved as a patch. Paths are relative to the working directory:

    ```diff
    --- a/app/locales/uk/buttons.ftl
    +++ b/app/locales/uk/buttons.ftl
    @@ -1 +1,2 @@
     button-ok = Гаразд
    +button-help = button-help
    ```

`--no-cache`
:   Neither read nor write the [extraction cache](#the-extraction-cache), which is always on otherwise. This flag is
    the only way to turn it off; `pyproject.toml` has no key for it. Cannot be combined with `--cache-path` or
    `--clear-cache`.

`--cache-path <PATH>`
:   A directory or file for the cache. In `pyproject.toml` a relative path is resolved from the file's directory,
    which keeps the cache in one place wherever `ftl` runs.

`--clear-cache`
:   Delete the cache before running.

`--allow-parse-errors`
:   Skip Python files that cannot be read or parsed instead of aborting. Conflicting key usage still aborts.

`--leak-memory`
:   Do not free the parsed entries before exiting. On large projects freeing them takes about an eighth of the run;
    the operating system reclaims the memory when `ftl` ends anyway. The written files are the same either way.

## The extraction cache

The cache is always on, for `ftl extract` and for the code-aware `ftl check` checks; only `--no-cache` on either
command turns it off for a run. It reuses the keys found in a Python file while its metadata and the extractor options are
unchanged. It is stored in `.ftl-extract-cache/extract-<version>-v<schema>.bin` next to `pyproject.toml`, or under
the current directory when there is none. That directory gets a `.gitignore` of its own, so the cache is never
committed. Files that fail to parse are never cached.

The cache is neither read nor written through a link: when the cache directory or the cache file is a symlink (or
a junction on Windows), or the cache file is not a regular file, the run goes on without the cache and logs why.
A cache file that is damaged, cut short or larger than 128 MiB is ignored and the sources are read again.

The entry of a Python file is checked as it is loaded, as the code would be: a key or variable name that is not a
Fluent identifier, or a `.ftl` path that `_path=` could not name, makes the entry invalid. That file is then read
again from the source, as a changed one is, and its entry replaced; the rest of the cache is still used. A warning
in the log names the file.

A locale is skipped as well when the last run left it unchanged and neither its `.ftl` files (their list, sizes and
modification times) nor what the code asks of it (the keys, their files and variables, `comment-keys-mode` and
`line-endings`) changed since. A locale that a run changed, or would change in a dry run, is read again on the next
run.

## Example

```shell
ftl extract app/bot app/bot/locales \
  -l en -l uk \
  -K LF \
  -I core \
  -E './tests/*' \
  --ignore-kwargs when \
  --verbose
```
