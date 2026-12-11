# `ftl check`

```
ftl check [OPTIONS] [LOCALES_PATH]
```

Validates the locales under `LOCALES_PATH` and, with `--code-path`, compares them with the Python code. It never
changes a `.ftl` or Python file, so it is safe to run in CI and pre-commit hooks. The checks that read the code use
the [extraction cache](extract.md#the-extraction-cache); `--no-cache` turns it off, for example on a read-only
checkout.

```shell
ftl check app/locales --code-path app -l uk --reference-locale en --suggest-from en
```

```
FTL check failed: 4 problems

Locale: uk

warn[parity]: file `buttons.ftl` exists in reference locale `en` but not in locale `uk`
  file: uk/buttons.ftl

warn[variables]: key `welcome` in locale `uk` has other variables than in reference locale `en`
  file: uk/_default.ftl:1
  missing variables: name
  extra variables: user

error[missing]: key `button-help` is used in code but missing in locale `uk`
  file: uk/buttons.ftl
  code: app/handlers.py:6:12

error[kwargs]: key `welcome` in locale `uk` has variable mismatch
  file: uk/_default.ftl:1
  code: app/handlers.py:2:12
  missing in code: user
  unused in ftl: name

Summary:
- Errors: 2
- Warnings: 2
- Checks:
  - duplicates: passed
  - kwargs: failed (1 errors, 0 warnings)
  - missing: failed (1 errors, 0 warnings)
  - parity: failed (0 errors, 1 warnings)
  - references: passed
  - stale: passed
  - syntax: passed
  - untranslated: passed
  - variables: failed (0 errors, 1 warnings)
```

The options can come from [`[tool.ftl-extract.check]`](../configuration.md#toolftl-extractcheck). The way Python
code is scanned (`i18n-keys`, `exclude-dirs` and so on) is read from `[tool.ftl-extract.extract]`, so `ftl check`
finds exactly the keys `ftl extract` finds.

## Checks

| Check          | Needs `--code-path` | Reports                                                                 |
|----------------|:-------------------:|-------------------------------------------------------------------------|
| `syntax`       |                     | `.ftl` files that do not parse, with line and column. Placeables and call arguments nested deeper than 100 levels count as a syntax error; a byte order mark at the start of a file does not. |
| `duplicates`   |                     | Messages or terms defined more than once in one locale, in one file or in several. Fluent keeps only one definition, and `ftl extract` refuses to run. |
| `references`   |                     | `{ message }` or `{ -term }` references to entries that do not exist.   |
| `untranslated` |                     | Messages that are still the placeholder `ftl extract` writes: the key alone (`button-help = button-help`) or the key followed only by variables (`welcome = welcome{ $name }`). |
| `missing`      | yes                 | Keys used in code that the locale does not provide, and, as a warning, [f-string keys](../concepts/keys.md#keys-built-with-f-strings) that match no message of the locale. |
| `stale`        | yes                 | Messages in the locale that code no longer uses.                        |
| `kwargs`       | yes                 | Messages whose variables differ from the keyword arguments in code.     |
| `parity`       |                     | Messages and `.ftl` files that a locale has and the [reference locale](#reference-locale) does not, or the other way round. |
| `variables`    |                     | Messages whose variables differ from the same message in the reference locale. |
| `extraction`   | yes                 | Python files that cannot be read or parsed (brackets and f-string replacement fields nested deeper than 1000 levels count as not parsed), and the calls `ftl extract` refuses: `invalid-key`, `invalid-path`, `invalid-kwarg`, and a key used with different files or keyword arguments. Reported by `missing`, `stale` and `kwargs`, since their results are incomplete while such files or calls exist. |

`--check all`, or no `--check` at all, runs every check, so it needs a code path too; without one the command exits
with `2`. To check only the locale files, list the checks: `--check syntax --check references --check untranslated`.
Under `all`, `parity` and `variables` are skipped when there is no reference locale; named with `--check`, they exit
with `2` instead.
The `syntax` check runs first: if it finds errors, the other checks are skipped, because broken files cannot be
analyzed.

The `stale` check treats a message referenced by another message as used. A key called with `**kwargs` is skipped by
the `kwargs` check, because its variables cannot be known; see [Variables and kwargs](../concepts/kwargs.md).

Keys are compared together with the file they belong to. A key that lives in a different file than the code expects is
reported twice, as `missing` and as `stale`; see [File layout](../concepts/file-layout.md#keys-are-matched-per-file).

## Reference locale

`parity` and `variables` compare every checked locale with one reference locale, usually the language the code is
written in. It is `--reference-locale`, or `reference-locale` in `[tool.ftl-extract.check]`, or else the first of
`languages` in `[tool.ftl-extract.extract]` when that locale has a directory. The reference locale is loaded even when `-l` leaves it out.

Messages are compared together with the file they live in, as in [`missing`](#checks). A file that a locale lacks as a
whole is reported once, not once per message.

```
warn[parity]: key `bye` exists in reference locale `en` but is missing in locale `uk`
  file: uk/_default.ftl

warn[variables]: key `hello` in locale `uk` has other variables than in reference locale `en`
  file: uk/_default.ftl:1
  missing variables: name
```

`variables` counts the variables of the message's attributes and of the messages and terms it references, so a
translation may move a variable into a term. Messages only one of the two locales has are left to `parity`. Both
checks are warnings by default: Fluent can fall back to another locale, so a gap is not a crash. Opt a message out with
[`# ftl-extract: ignore parity`](../concepts/ignore-markers.md) or `ignore variables`, on the message in either
locale: a marker on the reference message covers every translation of it.

Before comparing, both checks look for syntax errors in the reference and the checked locales, since a file that
does not parse would be compared in part. Errors found there are reported as `syntax` and stop the run, as the
`syntax` check does, even when the reference locale is left out by `-l`.

## Severities

Every diagnostic is an `error` or a `warn`. Errors mean the application is broken or will break at runtime; warnings
mean the catalogue is untidy.

| Check          | Default | Why                                                               |
|----------------|---------|-------------------------------------------------------------------|
| `syntax`       | `error` | The `.ftl` file cannot be loaded.                                 |
| `duplicates`   | `error` | Fluent keeps only one of the definitions.                         |
| `references`   | `error` | A message references something that does not exist.               |
| `missing`      | `error` | Code uses a key the locale does not provide. An f-string key that matches nothing is a `warn`. |
| `kwargs`       | `error` | Code passes different variables than the message expects.        |
| `extraction`   | `error` | A Python file could not be analyzed, so other results are incomplete. |
| `stale`        | `warn`  | The locale contains a key code no longer uses.                    |
| `untranslated` | `warn`  | A message still equals its key.                                   |
| `parity`       | `warn`  | A locale lacks a message or file of the reference locale, or has one it does not. |
| `variables`    | `warn`  | A translation uses other variables than the reference locale.     |

Change a severity with `--severity`, which can be repeated:

```shell
ftl check app/locales --code-path app --severity stale=error
```

or in `pyproject.toml`:

```toml
[tool.ftl-extract.check]
severity = { stale = "error", untranslated = "warn" }
```

Command-line overrides take precedence. Syntax errors stop the remaining checks even when their severity is `warn`.

## Exit code

`--fail-on` sets the lowest severity that makes the command exit with `1`:

| `fail-on`                 | Exits `1` on                                   |
|---------------------------|------------------------------------------------|
| `error` (default)         | errors. Warnings print `FTL check passed with warnings`. |
| `warn`                    | errors and warnings.                           |
| `fail-on = []` in pyproject | never: report only.                          |

## Output

`--output-format` decides what is printed: `terminal` (the default), `json` (the report below) or `github`. With
`github`, every problem becomes a [GitHub Actions annotation](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-commands#setting-an-error-message),
so it shows up on the line it points to in the pull request:

```
::error file=app/locales/uk/_default.ftl,line=4,title=ftl check%3A duplicates::key `hello` is defined more than once in locale `uk`: uk/_default.ftl:1, uk/_default.ftl:4
::warning file=app/locales/uk/_default.ftl,line=3,title=ftl check%3A parity::key `only-uk` exists in locale `uk` but not in reference locale `en`
FTL check: 1 errors, 1 warnings
```

Errors become `::error`, warnings `::warning`. The file is the `.ftl` location when it has a line and the code
location otherwise, relative to the working directory, so run `ftl check` from the repository root. See
[CI integration](../ci.md#github-actions).

File names, keys and translations come from the project being checked, so the `terminal` and `github` formats print
the control characters in them as escapes: an escape character is shown as `\u{1b}` instead of reaching the terminal
or the job log. The same holds for the log messages of every command. `json` escapes them as JSON does. In the
file names, locale names, keys and messages of the `terminal` format, and in the log messages of every command, the
characters that set the direction of text, such as U+202E, are shown as escapes too; a suggested translation keeps
them.

## Reports

The result is always printed as `--output-format` says. To also save it, pass `--report-path`:

```shell
ftl check app/locales --code-path app --report-path reports/ftl-check
```

`--report-format` selects `json` (the default) or `terminal`. Without an extension, `.json` or `.txt` is added to the
path. The JSON report has this shape:

```json
{
  "ok": false,
  "diagnostics": [
    {
      "kind": "kwargs",
      "severity": "error",
      "locale": "uk",
      "key": "welcome",
      "message": "key `welcome` in locale `uk` has variable mismatch",
      "ftl_location": { "path": "uk/_default.ftl", "line": 2, "column": null },
      "code_location": { "path": "app/handlers.py", "line": 5, "column": 12 },
      "missing_kwargs": ["user"],
      "unused_kwargs": ["name"],
      "suggestions": []
    }
  ],
  "summary": {
    "errors": 1,
    "warnings": 0,
    "checks": [
      { "kind": "kwargs", "passed": false, "errors": 1, "warnings": 0 }
    ]
  }
}
```

`ftl_location` paths are relative to `LOCALES_PATH`. Fields that do not apply to a diagnostic are `null` or empty
lists. `suggestions` holds translations found in the `--suggest-from` locales. For `variables`, `missing_kwargs` are
the variables the reference locale has and this one lacks, and `unused_kwargs` the ones only this locale has.

## Options

`--code-path <PATH>`
:   Python code to compare with. Required by `missing`, `stale` and `kwargs`. Falls back to `code-path` from
    `[tool.ftl-extract.extract]`.

`--check <CHECK>`
:   A check to run: `all`, `syntax`, `duplicates`, `references`, `untranslated`, `parity`, `variables`, `missing`,
    `stale`, `kwargs`. Repeatable.

`-l`, `--language <CODE>`
:   Check only this locale. Repeatable. Default: every locale directory. An unknown locale exits with `2`.

`--reference-locale <CODE>`
:   The locale `parity` and `variables` compare with. See [Reference locale](#reference-locale).

`--suggest-from <CODE>`
:   Locales to take suggested translations from for missing and untranslated messages. Only real translations are
    suggested, not placeholders. Repeatable:

    ```
    warn[untranslated]: key `button-help` is untranslated in locale `uk`
      file: uk/buttons.ftl:1
      suggestion[en]: button-help = Help
    ```

`--fail-on <SEVERITY>`
:   `error` or `warn`. See [Exit code](#exit-code).

`--severity <CHECK=SEVERITY>`
:   Override the severity of a check. Repeatable.

`--output-format <FORMAT>`
:   `terminal` (default), `json` or `github`. See [Output](#output).

`--report-path <PATH>`
:   Also write the report to this file.

`--report-format <FORMAT>`
:   `json` (default) or `terminal`.

`--no-cache`
:   Neither read nor write the [extraction cache](extract.md#the-extraction-cache) when scanning the code.

## Example configurations

=== "Everything"

    ```toml
    [tool.ftl-extract.check]
    locales-path = "app/bot/locales"
    code-path = "app/bot"
    languages = ["uk", "pl"]
    suggest-from = ["en"]
    report-path = "reports/ftl-check"
    ```

=== "Locale files only"

    No `code-path` needed:

    ```toml
    [tool.ftl-extract.check]
    locales-path = "app/bot/locales"
    checks = ["syntax", "duplicates", "references", "untranslated", "parity", "variables"]
    reference-locale = "en"
    report-format = "terminal"
    ```

=== "Strict CI"

    ```toml
    [tool.ftl-extract.check]
    locales-path = "app/bot/locales"
    code-path = "app/bot"
    fail-on = ["warn"]
    ```
