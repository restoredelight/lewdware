---
title: lw CLI
description: Reference for the commands provided by the `lw` command line tool.
---

`lw` is a command line tool for creating, developing and building Lewdware
[modes](/reference/mode-config/), and for editing packs from a terminal or a
script. It is automatically installed alongside Lewdware; type `lw` in a
terminal to verify it's available.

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
lw mode dev
```

Builds the mode in the current directory and runs it with Lewdware, watching
`config.jsonc` and your Lua files for changes. Whenever a file changes, the
running session is restarted with a fresh build, so you can iterate without
leaving your editor. The session's log messages (including your mode's
`print` output and errors) are shown in the terminal.

Press <kbd>Ctrl</kbd> + <kbd>C</kbd> to stop watching, and Lewdware's stop
shortcut (<kbd>Shift</kbd> + <kbd>Esc</kbd> by default) to end the session.

## `lw mode types`

```bash frame="none"
lw mode types
```

Writes (or updates) `.types/lewdware.d.lua` in the current mode to match the
[Lua API](/reference/lua-api/) of the installed `lw` version. Note that this
is done by `lw mode dev` and `lw mode build` automatically.

## `lw pack`

Edits a `.lwpack` file without opening the pack editor. Every command that
changes a pack either completes or leaves the pack as it was, and is refused
while the pack editor has the pack open.

```bash frame="none"
lw pack new     <pack> [--title …] [--author …] [--name …]
lw pack info    <pack>
lw pack ls      <pack> [names…] [--tagged <tag>] [--json]
lw pack add     <pack> <files or folders…> [--tag <tag>…] [--rename | --replace]
lw pack sync    <pack> <folder> [--keep-others | --exact] [--rename]
lw pack rm      <pack> <names…>
lw pack tag     add|remove <pack> <tag> <names…>
lw pack tag     rename|merge <pack> <from> <to>
lw pack tag     delete <pack> <tag>
lw pack artist  …   (the same, for artists)
lw pack set     <pack> [--title …] [--name …] [--author …] [--description …] [--version …]
lw pack icon    <pack> <image> [--crop X,Y,SIZE] | --clear
lw pack copy    <pack> <new pack>
lw pack compact <pack>
```

- Media is named by its file name in the pack, exactly or as a quoted glob
  (`'*.webp'`), or selected with `--tagged` or `--all`.
- `add` encodes media the same way the pack editor does. Files the pack
  already has are skipped. A file with the same name as a different one in the
  pack is refused unless `--rename` (adds it as `name (1).webp`) or `--replace`
  (gives the existing file the new content, keeping its tags).
- `sync` makes a pack's media match a folder: it adds new files, updates
  changed ones (keeping their tags), follows moved ones and removes deleted
  ones. If the pack has media that didn't come from the folder, it stops,
  unless `--keep-others` (keep it) or `--exact` (remove it).
- Changing a pack's `--name` resets players' settings and saved progress for
  it, like changing a mode's id.
- `lw pack <command> --help` lists every option.

## `lw update`

```bash frame="none"
lw update [--install]
```

Checks [lewdware.net](https://lewdware.net) for a newer release than the
currently installed version.

#### Options

- `--install` - downloads the update for your platform and installs it.
