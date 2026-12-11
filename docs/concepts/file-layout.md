# File layout and `_path`

Each locale is a directory under the locales path, and each key lives in exactly one `.ftl` file inside it. By default
that file is `_default.ftl`; change it with `default-ftl-file`.

## Choosing a file with `_path`

Pass `_path=` in the call to put a key in another file. The path is relative to the locale directory and is the same
for every locale. To move an existing message with its translations, use
[`ftl rename KEY KEY --to FILE`](../commands/rename.md#moving-to-another-file):

```python
i18n.get("page-title", _path="pages/main.ftl")    # en/pages/main.ftl, uk/pages/main.ftl
i18n.get("page-footer", _path="pages")            # en/pages/_default.ftl
i18n.menu.title(_path="menu.ftl")                 # en/menu.ftl
LazyProxy("button-help", _path="buttons.ftl")     # en/buttons.ftl
```

A `_path` without an extension is a directory, and the key goes to its default file. `./menu.ftl` is the same file as
`menu.ftl`, and `pages//menu.ftl` the same as `pages/menu.ftl`. Both `/` and `\` separate directories, on every
platform: `pages\menu.ftl` is `menu.ftl` in `pages` on Linux too. `_path` must be a string literal; it is
never treated as a Fluent variable.

`_path` must stay inside the locale directory and name a `.ftl` file or a directory. `ftl extract` refuses, before it
writes anything, a `_path` that:

- goes up with `..`, or is absolute (`/x.ftl`, `C:/x.ftl`);
- contains `:`, a control character, or a name ending in `.` or a space;
- has another extension than `.ftl`, such as `_path="notes.txt"`.

```
- [invalid-path] Fluent key "x" has _path="../x.ftl", which goes up with `..`; it must name a .ftl file inside the locale directory (app/a.py:1:1)
```

A `_path` that `ftl` would not read, such as one in a hidden directory, is judged per locale, on its disk: see
[Files `ftl` would not read](#files-ftl-would-not-read).

`ftl check` reports an `invalid-path` call as an `extraction` error. `ftl extract` also does not write through a symlink or
junction inside the locale directory; the locale directory itself may be a link.

A key must be a Fluent identifier: a Latin letter, then Latin letters, digits, `-` and `_`. Any other key, such as
`i18n.get("two words")`, is an `invalid-key` error.

At runtime `_path` is still passed to the call like any other keyword argument, so make sure your i18n library
tolerates it.

A key used with two different `_path` values aborts `ftl extract`:

```
- [key-path-conflict] Fluent key x has different paths: a.ftl and b.ftl (app/b.py:1:1, app/b.py:2:1)
```

The calls are compared with the first call without `**kwargs`, by file path and then position, or the first call
when every call uses `**`; `ftl check` looks for the key in that call's file. Across files there is one line for each
other `_path`, naming the call of that path that comes first by the same rule.

## Files `ftl` would not read

A new file must be one `ftl` reads, or it would be created once and found unread by every run after it. `ftl` asks
the same walk it [reads a locale with](keys.md#which-ftl-files-are-read), locale by locale, and refuses, from the
first run and before it writes anything for that locale, a new file that:

- is in a hidden directory: one whose name starts with `.`, such as `_path=".drafts/menu.ftl"` or `_path=".drafts"`,
  and on Windows one with the hidden attribute;
- is excluded by a `.gitignore` or `.ignore` inside the locale directory, by its name or by a directory on the way.

The message names the reason, and the ignore file and its rule:

```
.drafts/menu.ftl: refusing to create a file in a hidden directory, where `ftl` reads no files: `.drafts` is a hidden directory (its name starts with `.`)
build/menu.ftl: refusing to create a file `ftl` would not read: `build` is ignored by the rule `build/` in `.gitignore`
```

A hidden directory that an ignore file asks for, with a rule such as `!.shown/` in the locale's `.gitignore`, is read,
so `_path=".shown/menu.ftl"` is written there, also when `.shown` does not exist yet. A directory that does not exist
yet has no hidden attribute and no ignore file of its own: its name and the rules above it decide. The rules are
matched against the names as `_path` spells them.

A `.ftl` file whose own name starts with `.` is read like any other, so `_path=".menu.ftl"` is allowed.

[`ftl rename --to`](../commands/rename.md#when-it-refuses) follows the same rule for the file it would create.

## Files `ftl extract` does not overwrite

`ftl extract` merges into the `.ftl` files it read, and creates the ones that do not exist. It refuses, before it
writes anything, a file that exists but was not read:

- a file a `.gitignore` or `.ignore` inside the locale directory excludes, by its name or by its directory;
- a file in a hidden directory: one whose name starts with `.`, and on Windows one with the hidden attribute;
- on a disk that ignores case (Windows, macOS), a file spelled in another case: `_path="Menu.ftl"` next to an
  existing `menu.ftl`.

Written as a new file, it would lose every translation it holds.

```
wip.ftl: exists but is not one of the .ftl files `ftl` reads (hidden, ignored, or spelled in another case); refusing to overwrite it
```

Two files that differ only in the case of their names are refused on every platform when at least one of them is
new, so the same project does not work on Linux and lose a file on Windows:

```
Menu.ftl and menu.ftl: differ only in case, which is one file on Windows and macOS; refusing to write them
```

Two such files that both exist already are left alone: a disk that holds both tells them apart.

The directories of a new file are compared the same way, at every level. `_path="Pages/new.ftl"` is refused next to
a directory `pages` of the locale, with or without `.ftl` files in it, and next to `_path="pages/b.ftl"` when
neither directory exists yet: on Windows and macOS both would be one directory, and the next run would find the
file under a name no call has.

```
Pages and pages: differ only in case, which is one directory on Windows and macOS; refusing to write into them
```

Only the outermost such directory of a path is named. Two directories that both exist already are left alone, and a
file spelled as either goes into it; a third spelling is refused. A directory a `.gitignore` or `.ignore` excludes
is not compared: `ftl` does not go into it, as it does not read the files in it, so `_path="Build/new.ftl"` next to
an ignored `build` is a new file, created in `build` where the disk ignores case.

[`ftl rename --to`](../commands/rename.md#when-it-refuses) follows the same rule for the file it would create.

Use one spelling in every `_path=`, or move the keys with `ftl rename`.

## Keys are matched per file

The `missing`, `stale` and `kwargs` checks compare a key together with its file. A key that exists in the locale but
lives in a different file than the code declares is reported twice: as `missing` in the file the code expects, and as
`stale` in the file where it is.

```python
i18n.get("page-title", _path="pages/main.ftl")
```

```ftl title="locales/en/_default.ftl"
# missing in pages/main.ftl, stale in _default.ftl
page-title = Page title
```

This is intentional: `ftl extract` owns the layout and always writes a key to the file named by `_path` (or the
default file). It surprises people who organized their files by hand. Either add the matching `_path=` in code, or
move the message with [`ftl rename KEY KEY --to FILE`](../commands/rename.md#moving-to-another-file), which keeps its
translations. `ftl extract` would instead write a placeholder to the expected file and comment out the old copy.
