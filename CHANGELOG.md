# Changelog

## 0.13.2 — 2026-12-13

### Behavior changes

What worked in 0.13.1 and is refused, written or reported differently in this release. If the CI of a project fails
after the update, the cause is most likely one of these. Each is described in full in the sections below.

- A Python file with brackets, the braces of f-string replacement fields among them, nested deeper than 1000 levels
  is not parsed; exactly 1000 levels still parse. It is a `parse-error`: `ftl extract` and `ftl rename` stop and
  write nothing, `ftl check` reports it as an `extraction` error, and `ftl extract --allow-parse-errors` skips the
  file with a warning.
- A `_path=` that leads into a directory `ftl` does not read is refused at another moment and with another message:
    - An ignored directory: `ftl extract` refuses the new file on the first run, with `refusing to create a file
      `ftl` would not read` and the rule that excludes it. 0.13.1 created the file on the first run and refused it
      on every run after. The same goes for a directory with the hidden attribute on Windows, with the message of
      a hidden directory.
    - A directory whose name starts with `.`: no longer the `invalid-path` error found in the code, which stopped
      the run for every locale. Each locale is judged on its own disk before anything is written for it, with
      `refusing to create a file in a hidden directory, where `ftl` reads no files`, and `ftl check` reports the key
      as `missing` instead of as an `extraction` error. A hidden directory that the locale's ignore files ask for,
      with a rule such as `!.shown/`, is now written into.
    - `ftl rename --to` follows the same rules, for every locale it reads.
- The `key-message-conflict` and `key-path-conflict` lines are the same on every run: one line for each form that
  conflicts with the kept call. Their number and order differ from 0.13.1, where both changed from run to run. The
  call kept for such a key is always the first one without `**kwargs` by file path and position, so the variables
  and the `.ftl` file `ftl check` takes from it no longer change between runs either.
- Log messages print the characters that set the direction of text as `\u{…}`.
- `ftl stub` gives a number to the second and further classes whose names are the same in PascalCase (`__Foo_2`),
  so the stub generated for such keys differs.
- An entry of the extraction cache that the matcher would not accept in code is dropped with a warning, and its
  file is read again from the source.

### Security

- Python code nested deeply in f-strings took time that grew with the square of the depth: seconds for a few hundred
  kilobytes of `f"{f"{…}"}"` or `f"{x:{…}}"`, in every command that reads the code. Brackets, the braces of f-string
  replacement fields among them, may now nest at most 1000 levels deep; Python itself stops at 200. A deeper file is
  a `parse-error` at the bracket that goes past the limit, with a line and a column, in `ftl extract`, `ftl check` and
  `ftl rename`, and `--allow-parse-errors` skips it as any other file that does not parse. The file is refused before
  it is parsed. Brackets in strings, bytes literals, comments and docstrings do not count. The time went into a scan
  of every replacement field for syntax that Python 3.11 does not allow, which the parser runs when it parses for
  3.11, its default, and whose findings `ftl` never used; Python code is now parsed for a later version, which skips
  it, and gives the same tree and the same errors.
- `ftl extract` took time that grows with the square of a chain of messages that each reference the next, when the
  code uses every message of it: about 2 seconds for 5 000 messages and 8 seconds for 10 000. One key at a time, the
  rest of the chain was read again for every key. Now the variables and the references of all the keys of a locale
  are worked out together, reading each message once, and the variables of a message are gathered only up to one
  more than the call passes, since past that the message differs from the call anyway: 10 000 messages take 0.05
  seconds and 200 000 about a second. This was listed under "Known limitations" in `SECURITY.md`; it is removed
  from there.
- Log messages kept the characters that set the direction of text (U+061C, U+200E, U+200F, U+202A–U+202E,
  U+2066–U+2069), so a path, key or locale name quoted in the log could read as another: `a\u{202e}lft.b` shows
  as `ab.tfl`. Every log message now prints them as `\u{…}`, as the paths and keys of `ftl check` already did.
  Line breaks and tabs stay, and the further lines of a message are still indented. Suggested translations in
  `ftl check` reports and diffs from `--diff` keep them, as Arabic and Hebrew text needs them.

### Breaking changes

- A Python file with brackets or f-string replacement fields nested deeper than 1000 levels no longer parses: see
  "Security" above.
- `ftl extract` and `ftl rename --to` create no `.ftl` file that the walk of the locale would not read, and ask that
  walk itself, locale by locale: a new file in a hidden directory, by name or on Windows by the hidden attribute, or
  one a `.gitignore` or `.ignore` of the locale excludes, by its name or by a directory on the way. Before, such a
  file in an ignored directory, or in a directory with the hidden attribute, was created by the first run and
  refused by every run after it, as a file that exists and was not read. Now the first run refuses it too, before
  it writes anything for that locale, and names the reason: `build/menu.ftl: refusing to create a file `ftl` would
  not read: `build` is ignored by the rule `build/` in `.gitignore``. `ftl rename --to` checks every locale it
  reads, whether or not that locale defines the message. A file that exists and was not read is still refused as
  before.
- A `_path=` in a hidden directory, such as `_path=".drafts/menu.ftl"`, is no longer an `invalid-path` error found in
  the code: whether `ftl` reads that directory depends on the ignore files of each locale. Without a rule that asks
  for it, `ftl extract` still refuses it from the first run, now with `refusing to create a file in a hidden
  directory, where `ftl` reads no files: `.drafts` is a hidden directory (its name starts with `.`)`, and
  `ftl check` reports the key as `missing` in that file instead of as an `extraction` error.

### Fixed

- `_path=".shown/menu.ftl"`, and `ftl rename --to .shown/menu.ftl`, were refused as a hidden directory even when the
  locale's `.gitignore` or `.ignore` has `!.shown/` and `ftl` reads that directory. Such a file is now written, also
  when `.shown` does not exist yet, and merged into on the next run.
- `ftl stub` declared one class twice for keys whose parts are the same in PascalCase, such as `foo_bar-x` and
  `fooBar-x` (`__FooBar`) or `foo-x` and `Foo-x` (`__Foo`). Type checkers took one of the two classes for both
  attributes, so the keys under the other were reported as missing or with the wrong arguments; pyright also
  reported `reportRedeclaration`. Now the second and further such classes in one class get a number, `__Foo_2`,
  and each key keeps its own class.
- The `key-message-conflict` and `key-path-conflict` lines for a key used in different forms in different files, and
  the calls they named, changed from run to run and with the number of threads: they followed how the files were
  split between threads. Now there is one line for each form that conflicts with the kept call, naming the first call
  of that form, so the list is the same on every run and shorter: twelve files calling one key with three different
  keyword arguments gave 7 to 9 lines, now 2.
- The call kept for such a key, the first call without `**kwargs` by file path and position, also depended on that
  split. `ftl check` takes the key's variables and `.ftl` file from it even after an `extraction` error, so `kwargs`
  and `missing` could pass on one run and fail on another for the same code and locales. The extraction cache file
  is now also written the same on every run.

### Performance

- `ftl extract` no longer walks every message in use a second time to find what its attributes reference. That
  comes from the same single reading of the locale as the variables, and a message of text and `{ $variables }`
  without attributes is not read beyond the comparison of its variables: it is compared with its call on the spot,
  as in 0.13.0, and for a locale of such messages nothing else is built or kept.
- `ftl extract` no longer checks the variable names of every message of every locale before writing. The names
  of a key found in code are checked by the matcher (`invalid-kwarg`), those read from `.ftl` files by the parser,
  and an entry of the extraction cache is now checked as it is loaded: its key name, variable names and `.ftl`
  path must be what the matcher accepts in code. An entry that is not is dropped for that file alone, which is
  read again from the source as a changed one is, with a warning; the rest of the cache is still used. The check
  of key names and paths right before writing stays.
- A `.ftl` file with no more than 100 `{` and `(` in all is parsed without first following how deep its
  placeables nest, since nesting cannot go past that count; in 0.13.1 every file was followed. The same shortcut
  for Python files, at 1000 opening brackets, counts them with a vectorized search instead of byte by byte.
- `ftl rename` parses each Python file once instead of twice: the pass that extracts the keys also finds the calls
  to rewrite, so a file that the rename does not touch is parsed once. A file that is rewritten is parsed once more,
  to check that the rewritten code still gives the expected keys; before, it was parsed three times. As before, a
  rename that fails any check writes nothing. On a project of 2 000 Python files and five locales a rename took
  0.30 seconds and now takes 0.27.
- Measured with the `extract_bench` benchmarks on Windows, as the median of three alternating rounds, `ftl extract`
  is still slower than 0.13.0, by 5% to 8%:

  | Benchmark                        | 0.13.0  | This release | Difference |
  |----------------------------------|---------|--------------|------------|
  | `2000keys_10langs`               | 7.05 ms | 7.40 ms      | +4.6%      |
  | `project_100files_5langs`        | 9.40 ms | 10.11 ms     | +7.5%      |
  | `project_100files_5langs_cached` | 2.44 ms | 2.60 ms      | +6.1%      |

### Internal

- The release wheels, CI and the macOS test run are built with the Rust named in `.github/rust-toolchain.txt`
  (now `1.100.1`), not with whatever `rustup` or the runner image had: the Linux wheels used to get the latest Rust
  at build time, Windows and macOS `rustup update stable`. Moving to another Rust is a change of that one line.
  Local builds keep the Rust you have; it only has to meet `rust-version` in `Cargo.toml`.
- CI runs `cargo test --workspace` on Linux aarch64 and on musl (x86_64 and aarch64) too, inside the container that
  builds the wheel for that platform. Before, those jobs only built the wheel and ran `ftl --version`.
- CI runs `cargo test --workspace` on Windows as well, on the runner before the wheel is built. The suite had only
  been run on Windows by hand.

## 0.13.1 — 2026-12-11

This is a security release. It holds breaking changes although it is a patch version, and that is on purpose:
the fixes have to reach those who pinned `~=0.13.0`. If CI fails after the update, the cause is most likely one of
the entries under "Breaking changes" below.

### Security

- The extraction cache was written through symlinks (CWE-59). A repository with `.ftl-extract-cache` or the cache
  file committed as a symlink made `ftl extract`, and `ftl check` with `--code-path`, overwrite the file the link
  points to with the cache, or create `.gitignore` and the cache file in the linked directory. Now the cache is
  written to a temporary file and renamed into place, which replaces a link instead of following it; a cache
  directory or cache file that is a symlink or junction, or a cache file that is not a regular file, turns the
  cache off for the run with an error in the log; and `.gitignore` is only ever created, never opened.
- A cache file of ten bytes ended the process: a length read from the file was allocated as it was, up to
  `memory allocation of 9223372036854775807 bytes failed`, which no error handling catches. A cache may now ask for
  no more memory than its own size allows, a file with bytes left over is not a cache, and a cache file larger
  than 128 MiB or one that is not a regular file (a link to `/dev/zero`) is not read. Such a file is ignored and the
  sources are read again.
- Deeply nested input overflowed the stack and ended the process, in every command that reads the file:
  - Python: 1 500 nested parentheses, brackets, calls, attributes or operators in one file, which is 3 KB.
    `--allow-parse-errors` did not help. Such a file is now read like any other: the parser and the code that walks
    its result get more stack as they go down. Nested f-strings are read too, but slowly: the time grows with the
    square of the depth, to seconds for a few hundred kilobytes of them. That is not a crash, and Python code has no
    limit on its depth yet.
  - `.ftl`: 10 000 nested `{ { … } }`, which is 40 KB. Placeables and call arguments nested deeper than 100 levels
    are now a syntax error with a line and a column, in `ftl extract`, `ftl check`, `ftl stub`, `ftl stats` and
    `ftl rename`.
  - `.ftl`: a chain of 200 000 messages that each reference the next. The variables of a message are now collected
    without recursion. `ftl stub` and `ftl check` (`variables`, `kwargs`) also work them out for all messages
    together: one message at a time, the rest of the chain was read again for every message, which on such a file
    took minutes.
- File names, locale names, keys and translations were printed as they are, so an escape sequence in one of them
  reached the terminal or the CI log: it could clear the screen, recolor or hide what follows, and a line break could
  forge a line of output. Now every log message, the `terminal` and `github` formats of `ftl check`, the table of
  `ftl stats` and the locations in extraction errors print control characters as `\u{…}`, and the further lines of
  a log message are indented. A diff from `--diff` is escaped the same way on a terminal and stays byte for byte
  when it is redirected. In the paths, locale names, keys and messages of `ftl check`, the locale names of
  `ftl stats` and the locations in extraction errors, the characters that set the direction of text (U+061C,
  U+200E, U+200F, U+202A–U+202E, U+2066–U+2069) are printed as `\u{…}` too: one of them can make a file name read
  as another. Translations keep them, as Arabic and Hebrew text needs them.
- CI: every action is pinned to a commit, `uv` to a version, `ci.yml` has `permissions: contents: read`, and the
  release build no longer restores a cargo cache, so nothing but the sources goes into what is uploaded to PyPI.
- `serde_json` is updated to `1.0.157` (RUSTSEC-2026-0649, -0650, -0659; `ftl` only writes JSON, so they were not
  reachable), `serde` to a version that is not yanked, and `smallvec` goes from `2.0.0-rc.1` back to the stable
  `1.x`.

### Breaking changes

- `--line-endings cr` and `line-endings = "cr"` are gone. Fluent does not end a line at a lone carriage return, so
  a file written that way was one message to the next run, which then added every key again. The flag now fails
  with clap's `invalid value` error and the key with `Invalid `line-endings` value `cr``; `default`, `lf` and
  `crlf` stay.
- A keyword argument that is not a Fluent variable name, such as `i18n.get("hello", _count=1)`, is an
  `invalid-kwarg` error: it aborts `ftl extract` before it writes anything, and `ftl check` reports it as an
  `extraction` error. Before, `ftl extract` wrote `hello = hello{ $_count }`, which does not parse, and failed on
  its own output from the next run on. Rename the argument, or list it in `ignore-kwargs` if it is not a variable.
- `ftl extract` no longer overwrites a `.ftl` file it did not read. A `_path=` that names a file in a hidden
  directory, or a file a `.gitignore` or `.ignore` excludes, was written as a new file and lost
  every translation in it; so was, on Windows and macOS, an existing `menu.ftl` named as `_path="Menu.ftl"`. Now the
  run stops with `… exists but is not one of the .ftl files `ftl` reads …; refusing to overwrite it`. Two files to
  write that differ only in the case of their names are refused on every platform when at least one is new. So is
  a new file in a directory that differs only in case from another directory of the locale, at any level:
  `_path="Pages/new.ftl"` next to `pages/menu.ftl` or an empty `pages`, or next to `_path="pages/b.ftl"` when
  neither directory exists yet. On Windows and macOS such a file was written into `pages` and the next run refused
  the project; now the first run stops with `Pages and pages: differ only in case, which is one directory on
  Windows and macOS; refusing to write into them`. Two such directories that both exist are left alone, and a file
  spelled as either goes into it. An ignored directory is not compared, as the files in it are not read.
- A `_path=` in a hidden directory, one whose name starts with `.`, is an `invalid-path` error:
  `_path=".drafts/menu.ftl"`, `_path=".drafts"`, `_path="pages/.drafts/menu.ftl"`. `ftl` does not go into hidden
  directories when it reads a locale, so it could never merge into such a file: `0.13.0` wrote it anew on every
  run, over the translations in it. Stopping only when the file exists would let the first run create it and every
  later run fail, so the call is refused whether or not the file is there, and `ftl check` reports it as an
  `extraction` error. `ftl rename --to` refuses such a path the same way. A `.ftl` file whose own name starts with
  `.` is read like any other and stays allowed: `_path=".menu.ftl"`. Move the files out of the hidden directory
  and name the new place.
- `ftl rename --to` refuses a new file that differs only in case from a file of a locale, by the same comparison of
  names as `ftl extract`: `--to Menu.ftl` next to `menu.ftl`, `--to Pages/menu.ftl` next to `pages/menu.ftl`.
  Before, on a disk that tells such names apart (Linux), it created the second file and wrote `_path="Menu.ftl"`
  into the code, the very pair `ftl extract` refuses to create and Windows and macOS hold as one file. Every
  locale `ftl rename` reads is checked before anything is written. A `--to` spelled exactly as an existing file
  still moves the message into it, also where two files that differ only in case already exist. The directories of
  `--to` are compared as `ftl extract` compares them: `--to Pages/new.ftl` next to a directory `pages` is refused,
  where before it created the file in `pages` on Windows and macOS and left `_path="Pages/new.ftl"` in the code for
  the next `ftl extract` to refuse.
- `ftl stub` leaves out what Python cannot name, with a warning each, instead of writing a stub that is a syntax
  error for the type checker: a key with a part that is a keyword (`class`, `menu-import`), starts with a digit
  (`error-404`), is empty (`a--b`, `trailing-`) or starts with `__`; a key whose first part is an attribute of
  `I18nContext` or `LazyFactory` (`get`, `set_locale`, …); and, in a signature, a variable that is a keyword or
  holds a `-` (`$from`, `$user-name`) or is called `kwargs`. Such a variable is still accepted through `**kwargs`.
- `ftl extract` and `ftl rename` no longer end a file whose last entry is a comment with an empty line. Files that
  end in a commented-out key lose that line the next time they are written.

### Fixed

- Files `ftl` wrote became readable by their owner only (`0600`) on Linux and macOS, since `0.12.0`: `.ftl` files,
  the stub and its JSON tree, and with `ftl rename` the Python files, which also lost their executable bit. A
  rewritten file now keeps its permissions, and a new file gets `0666` less the umask. The temporary file a rewrite
  goes through is created with the permissions of the file it replaces, so it is never readable by more users.
- `ftl extract` commented out a message that is referenced only from an attribute of another message, such as
  `.title = { tooltip }`, although `ftl check --check stale` counts it as used; the next `ftl check` then reported
  a missing reference. References from attributes now keep a message, for both commands.
- A `.ftl` file that starts with a byte order mark was a syntax error at `1:1`. The mark is now skipped.
- `-l en -l en` processed the locale twice, at the same time: the files were written twice and the statistics
  doubled. A locale named twice is processed once.
- On Linux and macOS `_path="pages\\menu.ftl"` made a file named `pages\menu.ftl`, and a directory on Windows.
  `\` now separates directories on every platform, as it already did for the `_path` checks.
- `ftl stub` wrote control characters of a translation into the stub as they are; a NUL byte made Python refuse
  the file. They are written as `\x00` escapes now. Its syntax errors name the line and the column.

### Performance

- `ftl extract` is slower than in `0.13.0` when it has to go through the locales: by 6% to 16% in the benchmarks
  of the repository, and not measurably where most Python files hold no keys. The time goes into what this release
  adds: the checks before a file is written, and following references from attributes. A run that finds everything
  in the cache and nothing to do is as fast as before. In absolute numbers that is fractions of a millisecond, and
  a millisecond for thousands of keys: 0.07 ms more for 500 keys in one locale, 1.1 ms more for 2 000 keys in ten
  locales.

### Internal

- CI: a new workflow, `macos-test.yml`, runs `cargo test --workspace` on macOS. It starts only by hand
  (`gh workflow run macos-test.yml --ref <branch>`): the tests otherwise run on Linux alone, and the release only
  runs `ftl --version` on the macOS wheels.
- `.oss-scanner` is removed, with its build image and threat model. What `ftl` treats as untrusted input, what it
  trusts and which commands write to the disk is now described in `SECURITY.md`, with the known limitations.

## 0.13.0 — 2026-12-06

### Security

- `ftl extract` could write outside the locale directory: a `_path=` with `..` or an absolute path, or a symlinked
  directory inside the locale directory, made it create or overwrite files elsewhere, whatever their extension
  (CWE-22 path traversal: CWE-23 and CWE-36; CWE-59 link following). A key that is not a Fluent identifier, such
  as one with a line break, was written into the file as it is (CWE-116). Anyone who could change the Python code,
  for example in a pull request that CI runs `ftl extract` on, could use this. Now:
  - `_path=` must name a `.ftl` file or a directory inside the locale directory: no `..`, no absolute path, no drive
    or `:`, no control characters, no name ending in `.` or a space. Otherwise the call is an `invalid-path` error.
  - A key must be a Fluent identifier (`[a-zA-Z][a-zA-Z0-9_-]*`). Otherwise the call is an `invalid-key` error.
  - Both errors abort `ftl extract` before it writes anything, like a key conflict, and `ftl check` reports them as
    `extraction` errors. `--allow-parse-errors` does not skip them.
  - Before writing, `ftl extract` checks every target again and refuses a path out of the locale directory or through
    a symlink or junction inside it, `--dry-run` included. The locale directory itself may still be a link.
  - The extraction cache format changes, so caches written by earlier versions are read again from the sources.

  Paths from the configuration (`locales-path`, `default-ftl-file`, report and stub paths) are still trusted: review
  changes to `pyproject.toml` like code.

### Breaking changes

- `ftl extract --cache` is gone: the cache is always on. The flag now fails with clap's `unexpected argument`
  error. `--no-cache`, `--cache-path` and `--clear-cache` stay.
- The `cache` key under `[tool.ftl-extract.extract]` is gone. `ftl extract --no-cache` is the only way to turn the
  cache off; `ftl check` always uses it. A leftover `cache = false` is ignored with an unknown-key warning, so the
  cache is used and `.ftl-extract-cache/` appears next to `pyproject.toml`. `cache-path` and `clear-cache` stay.
- The legacy ignore marker spellings are gone: `# ftl-extract: ignore-untranslated` and a comment line that is just
  `ignore` no longer opt a message out of `ftl check --check untranslated`, so such messages are reported as
  untranslated (a warning by default, which fails a run with `fail-on = ["warn"]`). Write
  `# ftl-extract: ignore untranslated` instead. `ftl extract` is not affected: these spellings never covered `stale`
  or `kwargs`.
- The `comment-junks` key under `[tool.ftl-extract.extract]` is no longer read, as announced in `0.12.1`. It had no
  effect since then; the `comment-junks has no effect and will be removed in 0.13` warning is gone with it, and a
  leftover key gets the unknown-key warning.
- `ftl extract --append-ignore-attributes` is now `--ignore-attributes-append`, like `--i18n-keys-append`,
  `--exclude-dirs-append` and the `ignore-attributes-append` key. The short form `-I` stays.

### Added

- Keys built with f-strings are patterns: `i18n.get(f"status-{kind}")` makes the messages `status-ok`,
  `status-failed` and so on count as used, in the call's `.ftl` file, so `ftl extract` keeps them and
  `ftl check --check stale` does not report them, without `# ftl-extract: ignore stale`. Each placeholder is a `*`;
  an f-string must start with text. An f-string without placeholders, such as `i18n.get(f"hello")`, is now the plain
  key `hello` instead of being skipped. The extraction cache format changes, so the first run reads every file again.
- `ftl check --check missing` warns about an f-string key that matches no message of a locale in its file, such as
  `i18n.get(f"status-{kind}")` with no `status-*` message in `uk`: every key it builds is missing there. It is a
  warning, so it fails a run only with `fail-on = ["warn"]`; `--severity missing=...` changes it along with the rest
  of `missing`.
- `ftl check --no-cache` scans the code without reading or writing the extraction cache, for a read-only checkout
  or a clean run. Without it, the code-aware checks keep using the cache as `ftl extract` does.
- `ftl stats` shows how far each locale is translated: its messages, placeholders, messages missing against the
  reference locale and the share translated. `--output-format json` prints the numbers for scripts, and
  `--fail-under <PERCENT>` exits `1` when a locale is translated below it. It reads
  `locales-path`, `languages` and `reference-locale` from `[tool.ftl-extract.check]`.
- `ftl` warns about every key under `[tool.ftl-extract]` it does not know, such as a typo or a key a release
  removed: `Unknown key `tool.ftl-extract.extract.cache` in pyproject.toml is ignored`.
- `ftl check --output-format github` prints every problem as a GitHub Actions annotation, so it shows up on its line
  in the pull request. `json` prints the JSON report instead. `output-format` in `[tool.ftl-extract.check]` sets it.
- `ftl extract --diff` prints a unified diff of every `.ftl` file that changes, or with `--dry-run` would change, to
  stdout, ready for `git apply`.
- `ftl check --check duplicates` reports messages and terms defined more than once in one locale, the files
  `ftl extract` refuses to process. An error by default.
- `ftl check --check parity` compares the messages and `.ftl` files of every locale with a reference locale, and
  `--check variables` compares the variables of each message with it. Neither needs the code. The reference locale
  is `--reference-locale`, `reference-locale` in `[tool.ftl-extract.check]`, or the first of `languages` in
  `[tool.ftl-extract.extract]` when that locale has a directory. Both are warnings by default;
  `# ftl-extract: ignore parity` and `ignore variables` opt a message out, on either side. Syntax errors in the
  reference locale, or in a checked one, are reported and stop the run instead of being compared in part.
- `ftl rename OLD NEW` renames a message in the Python code and in every locale, references in other messages
  included, keeping the form of each call: `i18n.get("old")`, `L("old")` or `i18n.menu.title()`. `--to FILE` moves
  the message to another `.ftl` file and sets `_path=` on the calls; a file left with no entries is deleted.
  Everything is checked before anything is written: it refuses a new name that is already used or defined, a call
  it cannot rewrite, and a file that does not parse.
  An attribute call whose new key cannot be attributes becomes `i18n.get("new")` only with
  `--rewrite-attribute-calls` or `rewrite-attribute-calls = true` in `[tool.ftl-extract.rename]`. `--dry-run` and
  `--diff` preview the change. Paths and scanning options come from `[tool.ftl-extract.extract]`.

### Behavior changes

- `ftl check --check all` also runs `duplicates`, and `parity` and `variables` when there is a reference locale.
  `duplicates` is an error by default, so a locale with a key defined twice now fails `ftl check`.
- The cache is always on for `ftl extract` and the code-aware `ftl check` checks. Turn it off for an `ftl extract`
  run with `--no-cache`.
- Without `cache-path`, the cache goes to `.ftl-extract-cache/` next to `pyproject.toml` instead of the current
  directory, so running `ftl` from a subdirectory reuses it. Without `pyproject.toml` it stays in the current
  directory. The directory gets a `.gitignore` that ignores everything in it.
- On Windows, `ftl.exe` links the C runtime statically, so it no longer needs the Visual C++ Redistributable
  (`vcruntime140.dll`) and starts about 0.5 ms sooner.

### Fixed

- `_path="./menu.ftl"` and `_path="menu.ftl"` are now the same file. Before, `ftl extract` treated them as two: one
  key with both spellings was a `key-path-conflict`, and keys of one file written both ways made it write the file
  twice, replacing the translations with placeholders. `ftl check` reported such keys as `missing` and `stale`. The
  extraction cache format changes, so the first run reads every file again.

### Performance

`ftl extract` is faster again, most of all on projects where few modules call i18n. A project with 20 modules that
call i18n and 400 that do not goes from 21 to 9 ms; a single file with 500 keys goes from 1.2 to 0.7 ms; 2000 keys
in 10 locales go from 9.7 to 7.4 ms. Where the time went:

- A Python file is parsed only when one of `i18n-keys` appears in it as a whole word. The check used to look for the
  key anywhere, so the default key `L` sent nearly every file (`List`, `Literal`, `LOG`) to the parser. Prefixes are
  no longer searched: a call after a prefix names the key itself (`self.i18n.hello()`).
- The code directory is walked with the standard library, its subdirectories in parallel, instead of with the
  `ignore` crate's walker. The rules are unchanged: `exclude-dirs`, `.gitignore` files inside the code path, `*.py`
  files only, hidden files and directories skipped unless a rule asks for them. A `.gitignore` is now found in the
  directory listing instead of being opened in every directory, which on Windows cost a failed open each.
- With the cache off, the keys of each Python file are no longer converted for a cache that is not written.
- The keys of the first Python file on each thread are taken over as they are, instead of being inserted one by one.
- A stored message of text and `{ $variable }` placeables only, the usual case, is compared with the code without
  walking its references.
- Each locale is compared with the code in one pass: a key found in code is looked up once instead of several times,
  and the keys to comment out are moved out of the stored entries instead of being copied.
- Generated `.ftl` text that already has the configured line endings is no longer copied twice to normalize them.
- The `.ftl` files of a locale are listed with the standard library instead of the `ignore` crate's walker, which
  opened `.ignore` and `.gitignore` in every directory. The rules are unchanged. `ftl check` and `ftl stub` list
  `.ftl` files the same way.
- With the cache on, a locale is not read at all when the last run left it unchanged and neither its `.ftl` files nor
  the keys found in code changed since. A project with 100 modules and 2000 keys in 5 locales goes from 7.9 to
  2.2 ms with the cache when nothing changed, and from 7.8 to 7.3 ms when the code asks for a new key. A locale is
  skipped from the run after one that found nothing to do in it.
- With the cache on, the cache file is read while the code and the locales are listed, instead of before, and the keys
  of an unchanged Python file are rebuilt from it with their paths shared instead of copied for every key.
  The cache schema is now `v5`, so the first run after the upgrade starts from an empty cache.
- `ftl check` is faster: a project with 100 modules and 2000 keys in 5 locales goes from 64 to 40 ms for all
  checks, of which about 15 ms is starting the process. The `.ftl` files are read and parsed in parallel; the
  Python code is scanned while they load; and the `missing`, `stale` and `kwargs` checks look up borrowed names
  instead of copying every message, its name and its path, and work out variables only for the messages the code
  calls.

### Internal

- A security policy, `SECURITY.md`: vulnerabilities are reported through GitHub's private vulnerability reporting.
- `.oss-scanner/Dockerfile` and `.oss-scanner/threat_model.md` for Anthropic's
  [OSS Scanner](https://github.com/anthropics/oss-scanner): the image fetches every crate, builds the workspace and
  runs the tests while it has network access, so the scan can run offline; the threat model lists where untrusted
  input enters (`.py` files, `.ftl` files, the extraction cache), the properties the tool should keep and how to
  rate a finding.
- The test suite passes when run as root on Linux, as the OSS Scanner image does: the atomic-write test that relies on
  a read-only directory refusing writes is skipped when the current user is not bound by permissions.
- The minimum supported Rust version is 1.100, which the updated `ruff_python_ast` / `ruff_python_parser` 0.0.23 and
  `smallvec` 2.0.0-rc.1 require. All other crates are updated within their ranges, `bincode-next` to 3.2 and `toml`
  to 1.2.
- `setuptools` 84.2.1, `setuptools-rust` 1.14 and `mkdocs-material` 9.8; CI uses `setup-uv` v10.4.2.

## 0.12.3 — 2026-10-18

### Documentation

- A documentation site built with Material for MkDocs, published on Read the Docs: getting started, a reference for
  every `pyproject.toml` key and command option, how keys are found, `_path`, variables, ignore markers, CI and
  pre-commit recipes, and an FAQ. The README is now a short overview that links to it. `just docs` serves the site
  locally and `just docs-build` builds it with `--strict`.
- `ftl --help` describes each subcommand.

### Behavior changes

- `ftl extract --dry-run` lists every `.ftl` file it would change (`[DRY-RUN] Would write ...`, at the default log
  level instead of only with `--verbose`) and exits with `1` when there is at least one, so CI can check that the
  locale files are up to date without modifying the checkout. A dry run that changes nothing still exits `0`.
  The extraction statistics gain an `FTL files changed` line.
- The extraction cache file is named after the version (`.ftl-extract-cache/extract-0.12.3-v4.bin`), so the first
  `0.12.3` run builds a new one. The format is unchanged.

### Fixed

- `ftl check --check untranslated` reports placeholders with variables. `ftl extract` writes a new key called with
  keyword arguments as `welcome = welcome{ $name }`, and the check only recognized `key = key`, so such messages
  were never reported.
- `ftl stub` adds the variables of referenced messages to a method's parameters. Fluent formats `{ hello }` with the
  caller's arguments, so `greet = { hello } and { $x }` with `hello = Hi { $name }` needs `name` as well as `x`;
  the stub only declared `x`. Variables inside terms are still not added, since a term only sees its own call
  arguments.
- The stub declared `LazyFactory.__call__(self, key, /, **kwargs: dict[str, Any])`, which told type checkers that
  every keyword argument of `L("key", name="Bob")` must be a dict. It is now `**kwargs: Any`.

## 0.12.2 — 2026-10-18

### Added

- Python 3.15 is supported: `requires-python` is now `>=3.11, <3.16`. The extractor parses Python 3.15 syntax such
  as `lazy import` and unpacking in comprehensions (`[*row for row in rows]`).
- `ftl extract --leak-memory` / `leak-memory = true` under `[tool.ftl-extract.extract]`: do not free the parsed `.ftl`
  entries before the process exits. Freeing millions of small entries takes about an eighth of the run on large
  projects (30k keys in 10 locales: 556 → 489 ms), and the operating system reclaims the memory when `ftl` ends
  anyway. Off by default; the written files are the same either way. `ftl config sample` lists the key.

### Performance

`ftl extract` is faster on every project size. A project with 30k keys in 10 locales goes from 694 to ~552 ms
(~490 ms with `--leak-memory`); a project with 294 Python files and 114 `.ftl` files in 3 locales goes from 19 to
15 ms; a single file with 500 keys goes from 8 to 3 ms. Where the time went:

- The Python sources and the `.ftl` files are scanned at the same time instead of one after the other.
- The code directory is walked by one thread. The parallel walker started a thread per core on every run, which cost
  more than the whole walk on small projects.
- The `.ftl` files of a locale are merged into one map once, instead of re-inserting the same entries at every level
  of a parallel reduction.
- The variables of the keys found in code are collected once, not once per locale.
- `.ftl` files are written by a serializer that produces exactly what `fluent-syntax`'s does without copying the
  entries first.
- A file is compared with the content the import already read before it is written, instead of being read again.
- With `cache = true`, Python files that contain no keys are cached too. Only files with keys used to be, so every
  other file was read and parsed again on each run; the quick content check rarely skipped them, since the default
  key `L` matches almost any file. Files that fail to parse are still never cached and reported on every run.

### Behavior changes

- Keys that `ftl extract` adds from code are appended to their `.ftl` file in alphabetical order. Their order used to
  come from hash map iteration: it was arbitrary, and with the parallel scanning above it would also have changed
  between runs. Keys already in a file keep their place.
- The extraction cache file is named after the version (`.ftl-extract-cache/extract-0.12.2-v4.bin`), so the first
  `0.12.2` run builds a new one. The format is unchanged.

### Internal

- `ruff_python_ast` / `ruff_python_parser` 0.0.18, a newer `fluent-rs` commit for `fluent-syntax`, `smallvec`
  2.0.0-beta.3, `cibuildwheel` 4.3, `pre-commit` 4.7; CI uses `setup-uv` v10.3.0 and `codecov-action` v7.
- Python sources are read with `fs::read` instead of a memory map, which removes the extractor's only `unsafe` block
  and the `memmap2` dependency.
- `ExtractConfig` has a new `leak_memory` field; `false` keeps the previous behavior.
- The extractor benchmarks write their fixtures once and reuse them, so they measure extraction rather than the first
  open of freshly written files, and run with mimalloc like the CLI. A `project_100files_5langs` benchmark is added.
- CI and the release workflow run every built wheel on each supported Python, 3.11 to 3.15
  (`WHEEL_TEST_PYTHONS`).

## 0.12.1 — 2026-09-11

### Breaking changes

- `ftl extract --comment-junks` and the `comment-junks` config key are gone. The flag was dead: a locale file that
  does not parse has aborted `ftl extract` since `0.12.0` (`Failed to parse FTL file ...`) before any commenting
  could happen, and that is the right behavior, because commenting a broken message out and writing a placeholder
  would silently turn a translation into a comment. The CLI flag now fails with clap's `unexpected argument` error.
  A `comment-junks = true` in `pyproject.toml` still loads for the whole `0.12.x` series but does nothing and logs
  `comment-junks has no effect and will be removed in 0.13: syntax errors in .ftl files abort the run`; `0.13`
  drops the key. `ftl config sample` no longer prints it.

### Fixed

- `ftl extract` no longer comments out and replaces a valid translation because of the way its variables are
  written. Three shapes were hit: a variable used only inside a Fluent function call (`{ NUMBER($count) }`, also as
  a selector), which the extractor's own walk skipped; a term reference (`{ -brand(case: "gen") }` or `{ -brand }`),
  who's every variable it counted as one the code had to pass; and a message attribute reference (`{ btn.title }`),
  which it followed to the message value. `items = You have { NUMBER($count) } items` with `i18n.items(count=5)`
  used to become `# items = You have { NUMBER($count) } items` followed by the placeholder `items = items{ $count }`;
  the message is now neither commented out nor replaced (a file that is not in the serializer's canonical form is
  still reformatted, as before). For the function-argument and `{ -brand(case: "gen") }` shapes
  `ftl check --check kwargs` passed, so the rewrite went unnoticed; for `{ -brand }` it failed for reasons of its
  own, and for `{ btn.title }` it failed only when the referenced message had variables outside that attribute: with
  `btn = B` and `.title = T { $x }` it passed while `extract` rewrote (see Behavior changes).
- `ftl extract` and `ftl check --check kwargs` no longer disagree about which variables a stored message needs. Both
  now use one collector that follows the Fluent spec as python-fluent implements it: a variable in the value of the
  message being formatted counts, also inside a selector, a nested placeable or a function argument; `{ msg }` pulls
  in the value of `msg` and `{ msg.attr }` only that attribute; nothing inside a term is a caller variable, because
  a term resolves variables against its own call arguments only; and a variable used only in the called message's
  own attributes does not count, because `i18n.key()` renders only the value. A positional term argument
  (`{ -t($who) }`, outside the Fluent spec but accepted by the parser) is evaluated where the reference appears and
  counts as a caller variable. `fluent-bundle` at the pinned rev differs for one shape,
  `-outer = { -inner } { $case }`: it discards the enclosing term's arguments after the nested term reference and
  reads `$case` from the caller, which the collector deliberately does not follow. What this changes for `check` is
  listed under Behavior changes.
- `ftl extract` no longer merges the last two lines of an entry it comments out, so the commented copy can be
  restored by removing the `# ` prefixes. `old-rules =` with the lines `Rule one.`, `Rule two.` and `Rule three.`
  used to be written as `# old-rules =`, `#     Rule one.`, `#     Rule two.    Rule three.`; it is now
  `# old-rules =`, `#     Rule one.`, `#     Rule two.`, `#     Rule three.`, one `# ` line per serialized line.
- `ftl extract` no longer aborts with `key-message-conflict` when the same key is called with the same keyword
  arguments in a different order (`i18n.get("order", a=1, b=2)` and `i18n.get("order", b=2, a=1)`), in one file or
  across files. A real conflict (`a, b` versus `a, c`) still aborts, and its message now names the key, both
  keyword-argument sets and both call sites in a stable order (by file, line and column), instead of dumping the
  internal AST:
  `[key-message-conflict] Fluent key order is used with different keyword arguments: a, b and a, c (app/a.py:2:5, app/b.py:3:5)`.
- `ftl extract` no longer comments out and replaces a translation because the code calls the key with `**kwargs`:
  `i18n.get("welcome", **data)` with `welcome = Welcome, { $name }!` used to become `welcome = welcome`, silently.
  Such a call can pass any variable, so the key cannot be verified: `extract` leaves the stored message alone and
  `ftl check --check kwargs` skips the key, both logging
  `key "welcome" is called with **kwargs at app/a.py:3:5; its variables cannot be verified` with `--verbose`. A call
  with `**` also never takes part in the `key-message-conflict` comparison: next to `i18n.get("welcome", name=x)` it
  is the same key, only the calls without `**` are compared with each other, and a new key is written with the
  variables of the first call without `**` (or of the first `**` call when there is no other). The other checks
  treat the key as usual.
- When a locale file does not parse, `ftl extract` now reports the file, line and column and the parser's own
  description, like `ftl check --check syntax` does: `Failed to parse FTL file locales/en/_default.ftl:5:1: Expected
  a token starting with "}"` (plus `(and N more)` for further errors), instead of a debug dump of the error list.
  Every locale is now imported before any is processed, so this error, like a duplicate key, stops the run before a
  file of any locale is written; it used to stop only the locale it was found in.
- `ftl extract` no longer rewrites a locale that defines the same key more than once, in two files or twice in one
  file, keeping one definition and dropping the other without a trace. `dup = One` in `en/_default.ftl` and
  `dup = Two` in `en/other.ftl` with `i18n.get("dup")` used to exit `0` and leave `dup = dup` in `_default.ftl` and
  `# dup = Two` in `other.ftl`; `dup = One` was gone, with no commented-out copy. `--dry-run` said nothing, and
  `--comment-keys-mode warn` only warned that `dup` in `other.ftl` was not in code, while it still dropped `dup = One`
  silently when both definitions sat in one file. The run now exits `1` before any file of any locale is written,
  whatever the mode, and lists every such key sorted by name with each of its definitions:
  `Extraction aborted: 1 problem found in .ftl files, no .ftl files were written.` followed by
  `- Fluent key dup is defined more than once in locale en: en/_default.ftl:1 and en/other.ftl:1`. Terms are keys
  too (`Fluent key -brand ...`); the same key in two different locales is not a duplicate. `ftl check` does not
  report duplicates yet.

### Behavior changes

- The placeholder `ftl extract` writes for a new key lists its variables sorted by name (`order = order{ $a }{ $b }`)
  instead of in call order, which was not even stable across runs because files are extracted in parallel. Stored
  messages are compared by their set of variables, so nothing already stored is rewritten.
- The extraction cache schema is now `v4` (`.ftl-extract-cache/extract-<version>-v4.bin`): cached keys record
  whether a call passes `**kwargs`. Older cache files are ignored and rebuilt on the next run.
- `ftl extract`: a keyword argument in code that only matches a variable inside a referenced term is now a kwargs
  mismatch, so the stored message is commented out and replaced, exactly as `0.12.0` already did for any other unused
  keyword argument. `-brand = Bot { $suffix }`, `about = About { -brand }` and `i18n.about(suffix=...)` used to be
  left alone, because the term's variable counted as satisfied by the caller.
- `ftl check --check kwargs` no longer requires variables that exist only inside terms. `about = About { -brand }`
  with `-brand = { $case -> ... }` used to report `case` as `missing in code`; an unbound term variable falls back to
  the default variant and never reads the caller's arguments, so the message now passes, and `i18n.about(case=...)`
  in code is reported as `unused in ftl: case` like any other unused keyword argument.
- `ftl check --check kwargs` follows `{ msg }` to the value of `msg` only and `{ msg.attr }` to that attribute only.
  It used to count the value plus every attribute of every referenced message, so `a = { b }` reported the variables
  of `b`'s attributes as missing for `a`.
- `ftl check --check kwargs` no longer requires variables that appear only in the called message's own attributes:
  `i18n.save()` renders only the value of `save`, so `$name` in its `.tooltip` attribute is never read by that call
  and is no longer reported as missing. A keyword argument that matches only such a variable is `unused in ftl`, as
  for any other unused keyword argument. `ftl extract` already worked this way.
- The `# ftl-extract: ignore ...` marker is now read by both commands, and `kwargs` joins `stale` and `untranslated`
  as a name. `ftl extract` keeps a key the code never calls when its marker ignores `stale`, together with the
  messages and terms it references, and keeps a called message whose variables differ from the code when its marker
  ignores `kwargs`; `ftl check --check kwargs` leaves such a message out; `all` covers both. A dynamic key such as
  `i18n.get(f"status-{kind}")` with `# ftl-extract: ignore stale` above `status-ok = OK` used to be commented out by
  `extract` on every run although `check` passed; it is now left alone. Kept keys are not counted as commented or
  updated, produce no warning in `--comment-keys-mode warn`, and are listed with `--verbose` as
  `key "status-ok" is kept: marker ignores stale` (`extract`) or `key "items" is skipped in uk: marker ignores kwargs`
  (`check`). `ignore stale` does not cover a kwargs mismatch, `ignore kwargs` does not cover an uncalled key, a marker
  on a called and matching key changes nothing, and only a comment directly above the message (no blank line in
  between) is a marker. Because a kept key is walked like a called one, a reference to a missing message or term in
  it now aborts `extract` instead of vanishing with the commented-out key.
- The three Python-file extraction diagnostics no longer embed the file path in their `message`:
  `Failed to parse Python file: ...`, `Failed to read Python file: ...` and `Python file is not valid UTF-8: ...`
  replace `0.12.0`'s `Failed to parse <path>: ...`, `Failed to read <path>: ...` and `Invalid UTF-8 in <path>: ...`.
  The path is in `locations` (`extract`) and `code_location` (`check`), where it already was, so the `message`
  field of the JSON check report changes for these three diagnostics; `kind`, `key` and `code_location` do not.

### Internal

- The variable collector (`common::message_variables`, `common::term_variables`) and the ignore-marker parser
  (`common::IgnoreMarker`) live in the `common` crate and are the only implementations; the extractor and check
  crates no longer carry their own walks and parsers. `src/check/tests/extract_check_agreement.rs` runs
  `ftl check --check kwargs` and `ftl extract` on the same fixtures and fails when they disagree.

## 0.12.0 — 2026-09-10

### Breaking changes

Command and configuration renames (already shipped in `0.12.0a1`):

- `ftl untranslated` is gone. Use `ftl check --check untranslated`. The `[tool.ftl-extract.untranslated]` section
  becomes `[tool.ftl-extract.check]`.
- `--fail-on-untranslated` becomes `--fail-on error|warn` (`fail-on = ["error"]` in `pyproject.toml`).
- `--output` / `--output-format` become `--report-path` / `--report-format`. The default report format is now `json`
  (it was `txt`).
- `ftl extract`: the `output-path` config key is now `locales-path`.
- `ftl stub`: `ftl-path` / `output-path` are now `locales-path` / `stub-path`.

Behavior changes new in `0.12.0`:

- `ftl extract` refuses to write any `.ftl` file and exits `1` when a Python file cannot be read, is not valid UTF-8,
  or does not parse, and when the same key is used with different `_path=` values or different keyword arguments.
  Previously such files were silently skipped, which made their keys look unused and commented them out of every
  locale. Pass `--allow-parse-errors` (or `allow-parse-errors = true`) to skip broken files and continue; key
  conflicts always abort.
- `ftl check` diagnostics now have real severities. `stale` and `untranslated` are warnings; `syntax`, `references`,
  `missing`, `kwargs` and `extraction` are errors. With the default `--fail-on error`, a project whose only problems
  are stale or untranslated keys now exits `0` and prints `FTL check passed with warnings`. Use `--fail-on warn` or a
  severity override to keep failing on them.
- The extraction cache schema is now `v3` (`.ftl-extract-cache/extract-<version>-v3.bin`). Older cache files are
  ignored and rebuilt on the next run.
- A stored `.ftl` message or term that references a message or term that does not exist makes `ftl extract` exit `1`
  with a message naming the entry, the file and the reference. Previously this crashed with a stack trace.
- In the JSON check report, `key` is `null` for file-level extraction errors and `severity` can now be `"warn"`.
- `.gitignore` files inside the locales directory are honored by `ftl extract` and `ftl check` whether the
  project is a git repository (previously only inside one), and `.git/info/exclude` is no longer consulted. Nothing
  above the locales directory or the code directory is read anymore, which removes a directory scan per locale.

### Added

- `ftl extract --allow-parse-errors` / `allow-parse-errors = true`: continue past unreadable or unparseable Python
  files instead of aborting. Skipped files are reported as warnings.
- `ftl check --severity <check>=<level>` (repeatable) and `severity = { stale = "error", untranslated = "warn" }`
  under `[tool.ftl-extract.check]` to override the default severity per check. Command-line values win.
- Generalised ignore marker: `# ftl-extract: ignore stale`, `# ftl-extract: ignore untranslated`,
  `# ftl-extract: ignore stale, untranslated`, `# ftl-extract: ignore all`, or a bare `# ftl-extract: ignore` (= all)
  above a message. A message ignored for `stale` keeps everything it references alive, as if Python used it. The older
  `# ftl-extract: ignore-untranslated` spelling still works.
- Extraction diagnostics `parse-error`, `read-error` and `invalid-utf8`, each with the file, line and column. They are
  listed by `ftl extract` before it aborts and reported as `extraction` errors by the `missing`, `stale` and `kwargs`
  checks.
- macOS x86_64 (Intel) wheels are published alongside arm64.

### Fixed

- `.ftl` files, the stub file and the `--export-tree` JSON are written atomically: the content goes to a temporary
  file in the same directory, then is renamed over the target. An interrupted run leaves the previous file or
  the complete new one, never a truncated one. Write errors are reported for every affected file and exit `1` instead
  of panicking.
- `ftl extract` no longer panics on the same key with two different `_path=` values, on a dangling message or term
  reference, or on reference cycles (`a = { b }`, `b = { a }`).
- `ftl extract` no longer panics on i18n calls without a positional string key, such as `i18n.get(*args)`,
  `i18n.get(**kwargs)`, `i18n.get(key="x")` or `L(name="x")`, nor on a prefixed direct call like
  `self.i18n("key")`, which is now extracted like `i18n("key")`.
- Changing `--exclude-dirs` now invalidates the extraction cache.
- `ftl check` with only warnings no longer reports `FTL check failed`.
- The source distribution builds again. It shipped the extractor's `Cargo.toml`, which declares the benchmark
  target, without the `benches/` directory, so cargo refused to parse it and `pip install` from the sdist failed.

### Internal

- Python parser updated to `ruff_python_parser` 0.0.12.
- `fluent-syntax` pinned to a newer `fluent-rs` commit; the `fluent` umbrella crate is no longer a dependency.
- New `common` crate for helpers shared by the extractor, check and stub crates (atomic writes, the `.ftl` directory
  walker, hash aliases, line index). No change to the CLI.

### Migrating a `0.11` `pyproject.toml`

Before (`0.11`):

```toml
[tool.ftl-extract.extract]
code-path = "app/bot"
output-path = "app/bot/locales"
languages = ["en", "uk"]

[tool.ftl-extract.stub]
ftl-path = "app/bot/locales/en"
output-path = "app/bot/stub.pyi"

[tool.ftl-extract.untranslated]
locales-path = "app/bot/locales"
languages = ["uk"]
suggest-from = ["en"]
fail-on-untranslated = true
output = "reports/untranslated"
output-format = "json"
```

After (`0.12`):

```toml
[tool.ftl-extract.extract]
code-path = "app/bot"
locales-path = "app/bot/locales"
languages = ["en", "uk"]

[tool.ftl-extract.stub]
locales-path = "app/bot/locales/en"
stub-path = "app/bot/stub.pyi"

[tool.ftl-extract.check]
locales-path = "app/bot/locales"
code-path = "app/bot"                  # needed by the missing, stale and kwargs checks
languages = ["uk"]
checks = ["untranslated"]              # or ["all"] to run every check
suggest-from = ["en"]
fail-on = ["warn"]                     # untranslated keys are warnings now; "warn" keeps the old failing behavior
severity = { untranslated = "error" }  # alternatively, make just this check an error and keep fail-on = ["error"]
report-path = "reports/ftl-check"
report-format = "json"
```

Command-line equivalents:

| `0.11`                                                | `0.12`                                                           |
|-------------------------------------------------------|------------------------------------------------------------------|
| `ftl untranslated locales -l uk --suggest-from en`    | `ftl check locales --check untranslated -l uk --suggest-from en` |
| `ftl untranslated ... --fail-on-untranslated`         | `ftl check ... --fail-on warn`                                   |
| `ftl untranslated ... --output r --output-format txt` | `ftl check ... --report-path r --report-format terminal`         |
| `ftl stub locales/en app/stub.pyi`                    | unchanged (positional arguments), only the config keys renamed   |
