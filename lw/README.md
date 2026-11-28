# lw

`lw` is a CLI tool for creating, editing and building modes (`lw mode`), and for editing packs
from the command line and from scripts (`lw pack`). `lw update` checks for (and with `--install`
installs) a newer Lewdware. The user-facing reference is the website's
[`lw` CLI page](../docs/src/content/docs/reference/cli.md).

## `lw mode`

```
lw mode new   [--name …] [--author …] [--id …]
lw mode build
lw mode dev
lw mode types
```

All but `new` run from inside a mode (a directory with `config.jsonc`). `build` writes
`build/<name>.lwmode`. `dev` builds, asks the supervisor to run the build (starting the supervisor
if needed), streams the session's logs, and rebuilds and restarts it whenever `config.jsonc` or an
included directory changes. `types` writes `.types/lewdware.d.lua` from `shared/src/lua/api.lua`;
`build` and `dev` do it too. `build --builtin` (hidden) allows the reserved `lewdware.` id prefix,
for `default-modes/`.

## `lw pack`

```
lw pack new     <pack> [--title …] [--author …] [--name …]
lw pack info    <pack>
lw pack ls      <pack> [names…] [--tagged t] [--json]
lw pack add     <pack> <files|folders…> [--tag t…] [--rename | --replace] [--json]
lw pack sync    <pack> <folder> [--keep-others | --exact] [--rename] [--json]
lw pack rm      <pack> <names…>
lw pack tag     add|remove <pack> <tag> <names…>
lw pack tag     rename|merge <pack> <from> <to>
lw pack tag     delete <pack> <tag>
lw pack artist  …                              (the same, for artists)
lw pack set     <pack> [--title …] [--name …] [--author …] [--description …] [--version …]
lw pack icon    <pack> <image> [--crop X,Y,SIZE] | --clear
lw pack copy    <pack> <new pack>
lw pack compact <pack>
```

Media is named by its file name in the pack, exactly or as a quoted glob (`'*.webp'`), and
selected with `--tagged` and `--all`; a name that matches nothing is an error. Every command that
changes a pack is one commit, or nothing if it fails, and is refused while the pack editor has the
pack open (or has unsaved changes to it: `--discard-draft` throws those away). `info` and `ls`
read the pack as last saved, whatever has it open. The design is `design/lw-pack.md`.

`add` encodes media as the pack editor does (FFmpeg, and avifenc for images), so `lw` links
FFmpeg; build it with `--no-default-features` for `lw mode` alone. Content the pack already has
is skipped. A file named like a different one in the pack (or like another input) is refused
unless `--rename` (`x (1).webp`) or `--replace` (new content for the existing file, keeping its
tags and everything that refers to it) says what to do. Nothing is added unless everything is.

`sync` makes a pack's media match a folder: it adds what's new, gives changed files their new
content (they keep their tags), follows files that moved, and removes what's gone. It goes by
where each file came from (recorded by `sync` and by `add` from a folder) and by content, so
media the editor added that's in the folder is taken over. Media from elsewhere that isn't in the
folder stops it, unless `--keep-others` or `--exact` says to keep or remove it.

## Mode file structure

A `.lwmode` file (`shared::mode`) consists of (in order) a 48-byte header (`LWMODE` magic,
format version, and the metadata's offset and length), each Lua file compressed separately with
Zstandard, and the metadata, CBOR-encoded: the mode's id, name, options and the like, plus each
source file's offset and length.
