//! A property test over add/delete/undo/save sequences: whatever the order, and whichever way
//! each save writes the pack, every file still alive reads back exactly the bytes it was given,
//! from the editor and from the committed pack.

use std::collections::{BTreeMap, HashMap};

use proptest::prelude::*;
use tempfile::tempdir;

use super::*;

/// One step of a random sequence exercised by `save_preserves_every_surviving_files_bytes`.
#[derive(Debug, Clone)]
enum Op {
    /// Stage a new file with this content.
    Add(Vec<u8>),
    /// Delete the file at this index (mod the current number of alive files) among
    /// currently-alive files, in the order they were added. A no-op if nothing is alive.
    Delete(usize),
    /// Undo the most recent deletion still in the history. A no-op if there isn't one.
    Undo,
    /// Save, appending (`false`) or rewriting (`true`).
    Save(bool),
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        prop::collection::vec(any::<u8>(), 0..64).prop_map(Op::Add),
        any::<usize>().prop_map(Op::Delete),
        Just(Op::Undo),
        any::<bool>().prop_map(Op::Save),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, .. ProptestConfig::default() })]

    /// Saves are where bytes move: an append puts new files after the committed end and leaves
    /// deleted ones in place for undo, and a rewrite copies the live ones into a fresh file and
    /// copies out the deleted ones undo still needs. Drives a random sequence of edits and saves
    /// of both kinds against a real `MediaPack`, mirrors the expected state in a plain model, and
    /// after every save (and once more at the end) checks every surviving file through the
    /// editor, and the committed pack through the reader's path.
    #[test]
    fn save_preserves_every_surviving_files_bytes(ops in prop::collection::vec(op_strategy(), 1..40)) {
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: Result<(), TestCaseError> = rt.block_on(async {
            let tmp = tempdir().unwrap();
            let data_dir = tempdir().unwrap();
            let pack_path = tmp.path().join("test.lwpack");
            let pack = new_test_pack(&pack_path, data_dir.path(), "Fuzz").await;

            let mut model: HashMap<u64, Vec<u8>> = HashMap::new();
            let mut alive: Vec<u64> = Vec::new();
            // Deletions undo can still reverse, most recent last.
            let mut deleted: Vec<(u64, Vec<u8>)> = Vec::new();
            let mut unique = 0u64;

            async fn check(
                pack: &MediaPack,
                path: &Path,
                model: &HashMap<u64, Vec<u8>>,
            ) -> Result<(), TestCaseError> {
                for (&id, expected) in model {
                    let actual = read_back(pack, id).await;
                    prop_assert_eq!(&actual, expected, "editor read of media {} after save", id);
                }
                let committed = engine_view(path).unwrap().1;
                let expected: BTreeMap<u64, Vec<u8>> =
                    model.iter().map(|(id, bytes)| (*id, bytes.clone())).collect();
                prop_assert_eq!(committed, expected, "the committed pack after save");
                Ok(())
            }

            for op in ops {
                match op {
                    Op::Add(content) => {
                        let (id, content) = add_staged_file(&pack, &content, unique).await;
                        unique += 1;
                        model.insert(id, content);
                        alive.push(id);
                    }
                    Op::Delete(idx) => {
                        if !alive.is_empty() {
                            let id = alive.remove(idx % alive.len());
                            pack.remove_files(vec![id]).await.unwrap();
                            deleted.push((id, model.remove(&id).unwrap()));
                        }
                    }
                    Op::Undo => {
                        if let Some((id, content)) = deleted.pop() {
                            pack.undo().await.unwrap();
                            model.insert(id, content);
                            alive.push(id);
                        }
                    }
                    Op::Save(then_compact) => {
                        // `add_staged_file` stages outside the undo history, so the history alone
                        // can say a pack with new files is saved (undoing a deletion back to the
                        // saved state, say). Real imports are history entries.
                        pack.mark_unsaved().await.unwrap();
                        pack.save(|_, _| {}).await.unwrap();
                        check(&pack, &pack_path, &model).await?;
                        if then_compact {
                            // A compaction moves media but changes nothing a reader sees.
                            pack.compact(CompactWhen::Always, |_, _| {}).await.unwrap();
                            check(&pack, &pack_path, &model).await?;
                        }
                    }
                }
            }

            // The sequence doesn't necessarily end with a save, so finish with a save and a
            // compaction.
            pack.mark_unsaved().await.unwrap();
            pack.save(|_, _| {}).await.unwrap();
            check(&pack, &pack_path, &model).await?;
            pack.compact(CompactWhen::Always, |_, _| {}).await.unwrap();
            check(&pack, &pack_path, &model).await?;
            pack.close().await;

            Ok(())
        });

        result?;
    }
}
