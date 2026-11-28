# pack-editor-core

The pack editor's model, with no UI toolkit: the open pack and its working database (`pack`,
`editor_db`), undo history (`history`), and the pipelines that bring media in (`encode`, `import`,
`thumbnail`). The media encoding itself is `shared::encode`.

Two front ends use it:

- **The pack editor** (`pack-editor-gpui/`) through `session::Session`: one open pack, edited
  synchronously on the UI thread. Each write reports what it changed (`changes::Changes`), worked
  out from the SQLite changeset rather than declared by the caller. See
  [`design/editor-model.md`](../design/editor-model.md).
- **`lw pack`** through `pack::PackEdit` (`pack/edit.rs`): one commit straight to the pack, with
  no working copy or history. It takes the same lock as the editor, so the two never edit a pack
  at once. See [`design/lw-pack.md`](../design/lw-pack.md).

Recorded edits live once, in `pack/ops/<track>.rs`, as functions over a connection; both front
ends call them.

```sh
cargo test -p pack-editor-core
# Edit timings on a 10,000-file pack; TIMING_DIR puts it on a real disk rather than tmpfs.
TIMING_DIR=~/.cache cargo test -p pack-editor-core --release timing -- --ignored --nocapture
```

`examples/` builds fixtures without clicking through the editor: `pack_from_files` (a real pack
through the import pipeline), `seed_draft` (a draft full of synthetic media), `seed_previews`
(preview fixtures from a manifest) and `seed_stale_draft` (a draft against a replaced pack).
Each says how to run it at the top.

Long imports and saves should hold off idle suspend; that's left to the caller (see `lib.rs`).
