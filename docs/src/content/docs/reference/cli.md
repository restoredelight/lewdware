---
title: lw CLI
description: Reference for the commands provided by the `lw` command line tool.
---

`lw` is a command line tool for creating, developing and building Lewdware
[modes](/reference/mode-config/). It is automatically installed alongside
Lewdware; type `lw` in a terminal to verify it's available.

## `lw mode new`

```bash frame="none"
lw mode new [--name <name>] [--author <author>] [--id <id>]
```

Creates a new mode in a new directory named after it. You'll be prompted for
anything the flags leave out:

- **Name**, as players see it.
- **Author**, defaulting to the last author you gave.
- **Id**, defaulting to one made from the author and name (e.g.
  `your-name.my-mode`). Players' settings and saved progress follow the id, so
  changing it later starts them fresh. See [`id`](/reference/mode-config/#the-id).

Run without a terminal (in a script, say), it doesn't prompt: `--name` is
required, and the author and id take their defaults.

## `lw mode build`

```bash frame="none"
lw mode build
```

Builds the mode in the current directory into a single `.lwmode` file, written
to `build/<name>.lwmode`.

## `lw mode dev`

```bash frame="none"
lw mode dev [mode]
```

Builds the mode and launches it with Lewdware, watching `config.jsonc` and
your Lua files for changes. Whenever a file changes, the running instance is
restarted with a fresh build, so you can iterate without leaving your editor.

- `mode` - the key of the mode (as defined under `modes` in `config.jsonc`) to
  run. Defaults to the first mode listed in the config.

Press <kbd>Ctrl</kbd> + <kbd>C</kbd> to stop watching; the temporary build
file is removed on exit.

## `lw mode types`

```bash frame="none"
lw mode types
```

Writes (or updates) `.types/lewdware.d.lua` in the current mode to match the
[Lua API](/reference/lua-api/) of the installed `lw` version. Note that this
is done by `lw mode dev` and `lw mode build` automatically.

## `lw update`

```bash frame="none"
lw update [--install]
```

Checks [lewdware.net](https://lewdware.net) for a newer release than the
currently installed version.

#### Options

- `--install` - downloads the update for your platform and installs it.
