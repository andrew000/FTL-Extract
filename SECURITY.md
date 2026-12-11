# Security policy

## Supported versions

Only the latest release on [PyPI](https://pypi.org/project/FTL-Extract/) receives security fixes.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Report it privately through GitHub's
[private vulnerability reporting](https://github.com/andrew000/FTL-Extract/security/advisories/new).

Include the affected version, the input files and the `ftl` command that show the problem, and what
you expected to happen. Once a fix is released, the report is credited in the changelog unless you
prefer otherwise.

## What `ftl` trusts

`ftl` runs on developer machines, in pre-commit hooks and in CI, often on a checkout that holds
changes from other people, such as a pull request. What it reads from that checkout is not trusted:

- the Python files under the code path;
- the `.ftl` files under the locales path;
- the extraction cache, which a checkout or a shared CI cache can hand to a run;
- the names of the files and directories there, and whether one of them is a link.

The command-line arguments and `pyproject.toml` (`[tool.ftl-extract.*]`) are trusted: whoever sets
them can already point `ftl` at any path. Review changes to `pyproject.toml` like code.

These commands write to the disk:

- `ftl extract` writes `.ftl` files inside the locale directories;
- `ftl stub` writes the stub, and with `--export-tree` a JSON file next to it;
- `ftl rename` rewrites Python files under the code path and `.ftl` files of the locales;
- `ftl extract`, and `ftl check` when it reads the code, write the extraction cache, into
  `.ftl-extract-cache/` or the configured `cache-path`;
- `ftl check` writes a report when `--report-path` asks for one.

It is a vulnerability when the content of that checkout makes `ftl` write, overwrite or delete a
file anywhere else, write a stub that is more than declarations, crash, hang or use memory out of
proportion to the size of the input, print control sequences to the terminal, or makes `ftl check`
pass on input it should reject. The cases under [Known limitations](#known-limitations) are the
exception: they are not treated as vulnerabilities.

## Known limitations

The time `ftl extract` takes grows with the square of the input in two cases, and neither is fixed
yet. One is Python f-strings nested inside each other: about 2 seconds at 40 000 levels, a file of
200 KB, and 8 seconds at 80 000; `ftl check` and `ftl rename` are slowed the same way when they
parse that code. The other is a chain of messages that each reference the next, when the code uses
every message of the chain: about 2 seconds for 5 000 messages and 10 seconds for 10 000. Both are a
slowdown, not a crash, and until they are fixed a report of either is not treated as a
vulnerability.
