# `ftl stats`

```
ftl stats [OPTIONS] [LOCALES_PATH]
```

Shows how far each locale under `LOCALES_PATH` is translated. It never changes any file and needs no code.

```shell
ftl stats app/locales
```

```
Locale          Messages  Untranslated  Missing  Translated
de                    64            10       56         45%
en (reference)       120             0        -        100%
uk                   118             6        2         93%
```

`LOCALES_PATH`, `-l` and the reference locale come from
[`[tool.ftl-extract.check]`](../configuration.md#toolftl-extractcheck), as for `ftl check`, so both commands look at
the same locales.

## Columns

`Messages`
:   The messages the locale defines. A key defined twice in one file counts once.

`Untranslated`
:   Messages that are still the placeholder `ftl extract` writes, as
    [`ftl check --check untranslated`](check.md#checks) reports them. `# ftl-extract: ignore untranslated` leaves a
    message out.

`Missing`
:   Messages of the reference locale this locale lacks in the same file, as `--check parity` matches them. `-` for the
    reference locale and when there is none.

`Translated`
:   The messages of the reference locale this locale has translated, in whole percent rounded down, so a locale shows
    `100%` only when nothing is left. Messages the reference lacks do not count, and neither do reference messages
    marked `# ftl-extract: ignore parity`. The reference locale itself, and every locale when there is no reference,
    shows the share of its own messages that are not placeholders.

## Reference locale

The same as for [`ftl check`](check.md#reference-locale): `--reference-locale`, or `reference-locale` in
`[tool.ftl-extract.check]`, or else the first of `languages` in `[tool.ftl-extract.extract]` when that locale has a
directory. Its row is marked `(reference)`. It is loaded even when `-l` leaves it out, and then gets no row.

## Output

`--output-format json` prints the numbers for scripts and dashboards:

```json
{
  "locales": {
    "en": { "messages": 120, "missing": null, "percent": 100, "untranslated": 0 },
    "uk": { "messages": 118, "missing": 2, "percent": 93, "untranslated": 6 }
  },
  "reference_locale": "en"
}
```

Logs go to stderr, so stdout holds only the table or the JSON.

## Exit code

`0` when the numbers are printed. `1` with `--fail-under` when a shown locale is below it; the numbers are printed
first, and the locales below are listed on stderr:

```
[ERROR cli] Translated below 90%: de (45%)
```

`2` when the locales path is missing, a locale does not exist, or a file of the
reference or a shown locale has syntax errors: those are printed to stderr as `syntax` errors instead of counts that
would be wrong.

## Options

`-l`, `--language <CODE>`
:   Show only this locale. Repeatable. Default: `languages` from `[tool.ftl-extract.check]`, else every locale
    directory.

`--reference-locale <CODE>`
:   The locale the others are measured against. See [Reference locale](#reference-locale).

`--output-format <FORMAT>`
:   `terminal` (default) or `json`. Only on the command line: `output-format` in `[tool.ftl-extract.check]` is for
    `ftl check`.

`--fail-under <PERCENT>`
:   Exit with `1` when a shown locale is translated below this percent, `0` to `100`. The reference locale counts too, so
    placeholders left in it fail the run; `-l` limits which locales must reach it. Only on the command line:

    ```shell
    ftl stats --fail-under 90 -l uk
    ```
