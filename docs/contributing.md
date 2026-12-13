# Contributing

Pull requests are welcome. For larger changes, please open an [issue](https://github.com/andrew000/FTL-Extract/issues)
first to discuss what you would like to change.

## Repository layout

The `ftl` binary is a Rust workspace packaged as a Python wheel:

| Crate           | Contents                                       |
|-----------------|------------------------------------------------|
| `src/cli`       | The `ftl` binary: arguments and configuration. |
| `src/extractor` | Key extraction from Python, `.ftl` updates and `ftl rename`. |
| `src/stub`      | `.pyi` stub generation.                        |
| `src/check`     | The `ftl check` validations and reports, and `ftl stats`. |
| `src/common`    | Code shared by the crates above.               |

## Development commands

The [just](https://github.com/casey/just) recipes cover the usual tasks:

| Command                  | What it does                                         |
|--------------------------|------------------------------------------------------|
| `just sync`              | Install the Python development tools with uv.        |
| `just format`            | `cargo fix` and `cargo fmt`.                         |
| `just lint`              | `cargo clippy` on all targets.                       |
| `just test`              | Tests with an HTML coverage report.                  |
| `just bench`             | Extractor benchmarks.                                |
| `just bench-cmp baseline`| Compare the benchmarks with a saved baseline.        |
| `just build`             | Build the wheel and the sdist.                       |
| `just docs`              | Serve this documentation with live reload.           |
| `just docs-build`        | Build the documentation, failing on any warning.     |

For a quick correctness check, run:

```shell
cargo test --workspace
```

## Rust version

Any Rust that meets `rust-version` in `Cargo.toml` builds the workspace; cargo refuses an older one. CI and the
release wheels use one fixed version, named in `.github/rust-toolchain.txt`: the workflows and the `before-all` step
of the Linux wheel build in `pyproject.toml` install exactly that one. To move CI and the release to another Rust,
change that line; it must not be lower than `rust-version`. The file is not a `rust-toolchain.toml` on purpose, so
`cargo` in your checkout keeps using the toolchain you chose.

## Where CI runs the tests

`ci.yml` runs `cargo test --workspace` on every push and pull request on Linux x86_64 (with coverage), Linux
aarch64, musl on x86_64 and aarch64, and Windows x86_64. The aarch64 and musl ones run inside the manylinux or
musllinux container that builds the wheel; the Windows one runs on the runner, before the wheel is built. macOS
tests run when someone starts `macos-test.yml` by hand (`gh workflow run macos-test.yml --ref <branch>`).

## Pull requests

- Add tests next to the code you change.
- Include benchmark results for performance work.
- Update the documentation in `docs/` and add an entry to `CHANGELOG.md` for user-visible changes.
- Run the pre-commit hooks before pushing.
