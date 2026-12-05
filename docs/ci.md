# CI integration

Keep the configuration in `pyproject.toml` (see [Configuration](configuration.md)) so the CI commands need no
arguments.

## GitHub Actions

```yaml title=".github/workflows/translations.yml"
name: Translations

on:
  push:
  pull_request:

jobs:
  ftl:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: astral-sh/setup-uv@v10.4.2

      - name: Validate translations
        run: uvx --from FTL-Extract ftl check --output-format github

      - name: Check that the .ftl files are up to date
        run: uvx --from FTL-Extract ftl extract --dry-run --diff

      - name: Translation progress
        run: uvx --from FTL-Extract ftl stats --fail-under 90
```

The first step fails when [`ftl check`](commands/check.md) finds errors. With `--output-format github` every problem
is a [workflow annotation](commands/check.md#output), shown on its line in the pull request. The second fails when
someone changed the code without running `ftl extract`: with `--dry-run`, `ftl extract` writes nothing, lists every
file it would change, and exits with `1` if there is any. `--diff` prints what would change in each of them. The third prints a table of [translation progress](commands/stats.md)
and fails when a locale is below 90% translated.

If FTL-Extract is a dev dependency of the project, use `uv run ftl check` instead of `uvx`, so CI uses the version
from your lock file.

To keep the report as a build artifact:

```yaml
      - name: Validate translations
        run: uvx --from FTL-Extract ftl check --report-path reports/ftl-check

      - uses: actions/upload-artifact@v7
        if: always()
        with:
          name: ftl-check
          path: reports/ftl-check.json
```

## pre-commit

```yaml title=".pre-commit-config.yaml"
repos:
  - repo: local
    hooks:
      - id: ftl-extract
        name: ftl extract
        entry: ftl extract
        language: python
        additional_dependencies: ["FTL-Extract==0.13.0"]
        pass_filenames: false
        files: \.(py|ftl)$

      - id: ftl-check
        name: ftl check
        entry: ftl check
        language: python
        additional_dependencies: ["FTL-Extract==0.13.0"]
        pass_filenames: false
        files: \.(py|ftl)$
```

`pass_filenames: false` is required: both commands read their paths from `pyproject.toml` and always look at the
whole project. When `ftl extract` changes a file, pre-commit fails the commit so you can review and stage the result.

Add `--fail-on warn` to the `ftl check` entry if stale and untranslated keys should block commits too.
