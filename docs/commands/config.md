# `ftl config`

## `ftl config sample`

```
ftl config sample [--command <extract|stub|check|rename>]
```

Prints a ready-to-edit `pyproject.toml` configuration. Without `--command`, every table is printed:

```shell
ftl config sample >> pyproject.toml
```

With `--command`, only that command's table:

```shell
ftl config sample --command stub
```

```toml
[tool.ftl-extract.stub]
locales-path = "app/bot/locales/en"
stub-path = "app/bot/stub.pyi"
export-tree = false
```

`ftl stats` has no table of its own: it reads `[tool.ftl-extract.check]`. Every key is described on the
[Configuration](../configuration.md) page.
