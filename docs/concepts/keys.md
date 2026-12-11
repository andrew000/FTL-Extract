# How keys are found

`ftl extract` and `ftl check` parse every Python file and look for calls that start with one of the
[i18n names](../configuration.md#toolftl-extractextract). By default those are `i18n`, `L`, `LazyProxy` and
`LazyFilter`.

## Recognized calls

| Python                                   | Key                   |
|------------------------------------------|-----------------------|
| `i18n.get("welcome")`                    | `welcome`             |
| `i18n("welcome")`, `L("welcome")`        | `welcome`             |
| `LazyProxy("welcome")`                   | `welcome`             |
| `i18n.menu.title()`                      | `menu-title`          |
| `L.menu.title()`                         | `menu-title`          |
| `i18n.user.profile_title()`              | `user-profile_title`  |

An attribute chain is joined with `-`. Underscores are kept as they are, so `i18n.profile_title()` is the key
`profile_title`, not `profile-title`. Write the key with `i18n.get("profile-title")` if it contains a dash inside one
segment.

A key must be a Fluent identifier: a Latin letter, then Latin letters, digits, `-` and `_`. `i18n.get("two words")`
or `i18n.привіт()` is an `invalid-key` error, and `ftl extract` writes nothing.

## Keys built with f-strings

An f-string passed to `i18n.get()` or to a call of an i18n name (`i18n(...)`, `L(...)`) is a pattern: its text, with
a `*` for each placeholder.

| Python                                  | Pattern        |
|-----------------------------------------|----------------|
| `i18n.get(f"status-{kind}")`            | `status-*`     |
| `L(f"menu-{name}-title")`               | `menu-*-title` |
| `i18n.get("menu-" f"{name}")`           | `menu-*`       |

A message that matches the pattern counts as used, in the pattern's file only: `_default.ftl`, or the file given with
`_path=`, as for a plain key. `ftl extract` keeps it and the messages it references, and `ftl check --check stale`
does not report it. A pattern adds no message, and the variables of the messages it matches are not compared with
the call. When a locale has no message the pattern matches in its file, `ftl check --check missing` warns:

```
warn[missing]: f-string key `status-*` matches no message in locale `uk`
```

The f-string must start with text: `f"{prefix}-title"` would match nearly every key and is skipped. An f-string
without placeholders is a plain key. `ftl extract --verbose --no-cache` lists the messages a pattern keeps:
``key "status-ok" is kept: matches f-string key `status-*` at app.py:3:1``.

Other keys built at run time are skipped without a warning:

```python
i18n.get(name)               # a variable
i18n.get("status-" + kind)   # `+`, `%` and `.format()`
getattr(i18n, attr)()        # dynamic attribute
```

Messages used only this way look unused, so `ftl extract` would comment them out. Mark them with
`# ftl-extract: ignore stale`; see [Ignore markers](ignore-markers.md).

## Other names

Add your own names with `-K` / `i18n-keys-append`, for example for
[aiogram-dialog](https://github.com/Tishka17/aiogram_dialog)'s `I18nFormat`:

```toml
[tool.ftl-extract.extract]
i18n-keys-append = ["I18nFormat"]
ignore-kwargs = ["when"]
```

```python
I18nFormat("items-count", when="has_items", n=1)  # key `items-count` with variable `n`
```

`ignore-kwargs` drops keyword arguments that are options of the call rather than Fluent variables.

## Prefixes

When the i18n object is an attribute, such as `self.i18n`, add the object's name as a prefix:

```shell
ftl extract app app/locales -p self
```

```python
self.i18n.get("welcome")   # key `welcome`
self.i18n.menu.title()     # key `menu-title`
```

## Ignored methods

Some methods of the i18n object are not keys. The first attribute after the i18n name is compared with the
[ignore-attributes](../configuration.md#toolftl-extractextract) list, which by default holds `set_locale`,
`use_locale`, `use_context` and `set_context`:

```python
i18n.set_locale("uk")      # not a key
i18n.core.something()      # not a key with `-I core`
```

## Which files are scanned

Every `.py` file under the code path, except:

- paths matching [exclude-dirs](../configuration.md#toolftl-extractextract) (`.venv`, `venv`, `.git`,
  `__pycache__` and `.pytest_cache` by default);
- files ignored by a `.gitignore` inside the code path, even outside a Git repository;
- hidden directories: names starting with `.`, and on Windows those with the hidden attribute.

Only `.gitignore` files inside the code path count. One above it, such as the repository's root `.gitignore` when
the code path is `app`, is not read: add its patterns to `exclude-dirs-append` or to a `.gitignore` inside the code
path.

The code path can also be a single file.

## Which `.ftl` files are read

`ftl extract` and `ftl check` read every `.ftl` file under a locale directory, except those in hidden directories
(names starting with `.`, and on Windows those with the hidden attribute) and those ignored by a `.gitignore` or
`.ignore` file inside that locale directory. A `.ftl` file whose own name starts with `.` is read like any other.
Ignore files above the locale directory are not read; when a directory has both, `.gitignore` wins, and a rule such
as `!.shown/` makes `ftl` go into that hidden directory. Symbolic links are not followed. `ftl stub` reads every
`.ftl` file under its path, in hidden and ignored directories too.

`ftl extract` and `ftl rename --to` create no file this walk would not read: see
[Files `ftl` would not read](file-layout.md#files-ftl-would-not-read).
