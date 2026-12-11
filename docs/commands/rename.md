# `ftl rename`

```
ftl rename [OPTIONS] <OLD_KEY> <NEW_KEY>
```

Renames a message everywhere at once: the calls in the Python code, the message in every locale, and the
`{ old-key }` references to it in other messages. Comments, attributes and the translation stay as they are.

```shell
ftl rename menu-title menu-header
```

```
[INFO  cli] Rename statistics:
[INFO  cli]   - Calls in code: 3
[INFO  cli]   - Renamed in locales: en, uk
[INFO  cli]   - References: 1
[INFO  cli]   - Files changed: 4
[INFO  cli] Run `ftl stub` if the project keeps a stub
```

The `ftl stub` hint shows when the name changed; a move alone leaves the stub as it is.

Paths and the way code is scanned (`code-path`, `locales-path`, `i18n-keys`, `exclude-dirs`, `default-ftl-file`,
`line-endings` and so on) are read from [`[tool.ftl-extract.extract]`](../configuration.md#toolftl-extractextract), so
`ftl rename` finds the same calls `ftl extract` finds. Files are written right away; preview with `--dry-run --diff`.

## What is rewritten

Each call is rewritten in the form it was written in:

| Before                          | `ftl rename menu-title menu-header` |
|---------------------------------|-------------------------------------|
| `i18n.get("menu-title")`        | `i18n.get("menu-header")`           |
| `L('menu-title', n=1)`          | `L('menu-header', n=1)`             |
| `i18n.menu.title()`             | `i18n.menu.header()`                |
| `self.i18n.menu.title()`        | `self.i18n.menu.header()`           |

A call through attributes keeps that form when the new key can be written as attributes: every segment between `-` is
a Python name that is not a keyword, and the first one is not in `ignore-attributes`. `ftl rename menu-title main-menu`
turns `i18n.menu.title()` into `i18n.main.menu()`. When the new key cannot be attributes, as `menu-2` or
`menu-class`, the command stops, because rewriting it to `i18n.get("menu-2")` changes the style of the code. Allow
that with `--rewrite-attribute-calls`, or for good in `pyproject.toml`:

```toml
[tool.ftl-extract.rename]
rewrite-attribute-calls = true
```

In every locale the message keeps its place in its file. References are renamed in messages, terms and attributes of
every file of the locale. A changed `.ftl` file is written the way `ftl extract` writes it, with the
configured `line-endings`.

## Moving to another file

`--to` moves the message to another `.ftl` file of every locale, with or without a new name. The file is created when
it does not exist, and the message is appended to its end:

```shell
ftl rename menu-title menu-title --to menu.ftl
```

The calls get `_path="menu.ftl"`, or have their `_path=` string changed. `--to` takes a path as `_path=` does,
relative to the locale directory, but without `./` or empty segments: `menu.ftl`, `pages/menu.ftl`, or a directory such as `pages`, which means
`pages/_default.ftl` (the `default-ftl-file`). Calls without `_path=` already point to `default-ftl-file`, so moving
there leaves them as they are. A file the move leaves with no messages, terms or comments is deleted
and listed as `Deleted <path> (left without entries)`; `--diff` shows it as a diff to `/dev/null`. The directory it was in is kept, even when empty.
A locale whose file still holds a comment keeps it, so `ftl check --check parity` warns that the file exists only
there.

## When it refuses

`ftl rename` checks everything before it writes anything. It stops, and changes no file, when:

- a name is not a Fluent identifier, or is a term (`-brand`): only messages are renamed;
- the new name is already used in code, or already defined in a locale;
- the old name is neither used in code nor defined in any locale;
- a Python file or a `.ftl` file of a renamed locale does not parse (a Python file whose brackets nest deeper than
  1000 levels counts as one that does not parse), or a call is an `invalid-key`, `invalid-path`
  or `invalid-kwarg` error, or a key is used with different files or keyword arguments;
- a locale defines the old name more than once;
- a call cannot be rewritten: its key is split across several string literals (`"menu-" "title"`), its `_path=` is
  not a string literal while `--to` is given, or it goes through attributes and the new name cannot be attributes
  (see above);
- `--to` goes up out of the locale directory, has an empty or `.` segment (`./menu.ftl`), holds a backslash or a
  quote (write `pages/menu.ftl`, also on Windows), or is not a `.ftl` file;
- the `--to` file would be a new file that `ftl` does not read: in a hidden directory, one whose name starts with `.`
  such as `.drafts/menu.ftl` or on Windows one with the hidden attribute, or excluded by a `.gitignore` or `.ignore`
  of the locale. The next `ftl extract` could not merge into the file. It holds in every locale `ftl rename` reads,
  whether or not that locale defines the message, and a hidden directory that an ignore file asks for, with a rule
  such as `!.shown/`, is allowed. It is the
  [rule `_path=` has](../concepts/file-layout.md#files-ftl-would-not-read);
- the `--to` file would be a new file that differs only in case from a file of a locale, in the whole path:
  `Menu.ftl` next to `menu.ftl`, `Pages/menu.ftl` next to `pages/menu.ftl`. The names are compared, on every
  platform and in every locale `ftl rename` reads, whether or not that locale defines the message. It is
  the rule [`ftl extract`](../concepts/file-layout.md#files-ftl-extract-does-not-overwrite) has, with its message:
  `Menu.ftl and menu.ftl: differ only in case, which is one file on Windows and macOS; refusing to write them`.
  A `--to` spelled exactly as a file that exists moves the message into that file, also when another file next to
  it differs only in case;
- a directory of the `--to` file would be a new one that differs only in case from a directory of a locale, at any
  level: `Pages/new.ftl` next to a directory `pages`, with or without `.ftl` files in it. The message is
  `Pages and pages: differ only in case, which is one directory on Windows and macOS; refusing to write into them`.
  A directory spelled as one that exists is that directory, also when another next to it differs only in case.
  Ignored directories are not compared;
- the `--to` file exists but is not read: ignored by a `.gitignore` or `.ignore` file, in a hidden directory (a
  name starting with `.`, or the hidden attribute on Windows), also when it is spelled in another case on a disk
  that ignores case. Writing it would drop what it holds.

Each Python file is parsed once: the same pass extracts the keys and finds the calls to rewrite. After rewriting,
each rewritten file is parsed again to make sure the new key is found at the same calls, with the same keyword
arguments and in the same file, and the locale files are parsed again.

## F-string keys

An [f-string key](../concepts/keys.md#keys-built-with-f-strings) is not rewritten: its text is a pattern, not the
key. When the old name matches a pattern and the new one does not, the message would look unused afterwards, so
`ftl rename` warns:

```
`status-ok` matches the f-string key `status-*` at /home/me/project/app/handlers.py:3:1, but `state-ok` in _default.ftl does not: unless code uses `state-ok`, `ftl extract` will comment it out
```

## After a rename

The stub is not regenerated: run [`ftl stub`](stub.md) when the project keeps one. `ftl extract` has nothing left to
change after a rename of every locale. With `-l`, the other locales keep the old name, so the next `ftl extract` adds
the new key to them and comments the old one out.

## Options

`OLD_KEY`, `NEW_KEY`
:   The message to rename and its new name. The same name twice needs `--to`.

`--to <FILE>`
:   Move the message to this `.ftl` file or directory of every locale. See [Moving to another file](#moving-to-another-file).

`--code-path <PATH>`
:   Python code to rewrite. Falls back to `code-path` from `[tool.ftl-extract.extract]`.

`--locales-path <PATH>`
:   Directory of the locale directories. Falls back to `locales-path` from `[tool.ftl-extract.extract]`.

`-l`, `--language <CODE>`
:   Rename only in this locale. Repeatable. Default: every locale directory, hidden ones excepted. An unknown locale exits
    with `2`.

`--rewrite-attribute-calls`
:   Rewrite an attribute call to `i18n.get("new-key")` when the new key cannot be attributes.

`--dry-run`
:   Write nothing. Exits with `0`, whether or not files would change.

`--diff`
:   Print a unified diff of every Python and `.ftl` file that changes, or with `--dry-run` would change.
