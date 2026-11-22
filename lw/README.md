# lw

`lw` is a CLI tool for creating, editing and building modes (`lw mode`), and for editing packs
from the command line and from scripts (`lw pack`).

## `lw pack`

```
lw pack new     <pack> [--title …] [--author …] [--name …]
lw pack info    <pack>
lw pack ls      <pack> [names…] [--tagged t] [--json]
lw pack rm      <pack> <names…>
lw pack tag     add|remove <pack> <tag> <names…>
lw pack tag     rename|merge <pack> <from> <to>
lw pack tag     delete <pack> <tag>
lw pack artist  …                              (the same, for artists)
lw pack set     <pack> [--title …] [--name …] [--author …] [--description …] [--version …]
lw pack copy    <pack> <new pack>
lw pack compact <pack>
```

Media is named by its file name in the pack, exactly or as a quoted glob (`'*.webp'`), and
selected with `--tagged` and `--all`; a name that matches nothing is an error. Every command that
changes a pack is one commit, or nothing if it fails, and is refused while the pack editor has the
pack open (or has unsaved changes to it: `--discard-draft` throws those away). `info` and `ls`
read the pack as last saved, whatever has it open. The design is `design/lw-pack.md`.

## Mode file structure

A mode file consists of (in order) a fixed-size header, the ZSTD-compressed
Lua files, and binary-encoded metadata.
