//! Crash points in saving and compaction, for tests to stop a save at and inspect what's on disk.
//!
//! A save calls [`hit`] after each step that changes the pack file. Normally that does nothing.
//! A test can [`arm`] a step for one pack path with a hook, which then runs at that point (to copy
//! the pack and working copy as a crash would leave them), and the save fails there. Armed steps
//! are keyed by the pack's path, so tests running in parallel on their own temp folders don't see
//! each other's.

/// A point in a save, named after what has just finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// An import's file is appended to the pack and synced, before the working copy records it.
    MediaAppended,
    /// The media an append adds (or all of a compaction's media) is written, but no index yet.
    /// For an append, its index has been exported (not yet written).
    MediaWritten,
    /// The new index and its trailer are written, not yet synced.
    IndexWritten,
    /// The index and trailer are synced; the header still names the previous commit.
    IndexSynced,
    /// Half of the new header is written. Stands in for a torn header write.
    HeaderTorn,
    /// The new header is written and synced. For a compaction this is still in the temporary file.
    HeaderWritten,
    /// A commit that put its index in the space before the previous one has cut the file off
    /// after its trailer.
    CutOff,
    /// A compaction's file has been renamed over the pack, before the working copy has caught up.
    Renamed,
}

#[cfg(test)]
pub(crate) use armed::{arm, arm_failing_with, hit, is_armed, observe};
#[cfg(not(test))]
pub(crate) use disarmed::{hit, is_armed};

#[cfg(not(test))]
mod disarmed {
    use std::path::Path;

    use super::Step;

    #[inline(always)]
    pub(crate) fn hit(_pack: &Path, _step: Step) -> std::io::Result<()> {
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn is_armed(_pack: &Path, _step: Step) -> bool {
        false
    }
}

#[cfg(test)]
mod armed {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use super::Step;

    /// Runs when the step is hit, and returns the error the save then fails with, if any.
    type Hook = Box<dyn FnOnce() -> Option<std::io::Error> + Send>;

    static ARMED: Mutex<Vec<(PathBuf, Step, Hook)>> = Mutex::new(Vec::new());

    /// Arms `step` on `pack`: when a save reaches it, `hook` runs and the save fails.
    pub(crate) fn arm(pack: &Path, step: Step, hook: impl FnOnce() + Send + 'static) {
        arm_failing_with(pack, step, move || {
            hook();
            std::io::Error::other(format!("failpoint {step:?}"))
        });
    }

    /// Like [`arm`], with the save failing with whatever error `hook` returns (to stand in for
    /// a full disk, say).
    pub(crate) fn arm_failing_with(
        pack: &Path,
        step: Step,
        hook: impl FnOnce() -> std::io::Error + Send + 'static,
    ) {
        ARMED
            .lock()
            .unwrap()
            .push((pack.to_path_buf(), step, Box::new(move || Some(hook()))));
    }

    /// Runs `hook` when a save reaches `step` on `pack`, and lets the save carry on: to do
    /// something at that exact point (an edit, say) and see how the save copes.
    pub(crate) fn observe(pack: &Path, step: Step, hook: impl FnOnce() + Send + 'static) {
        ARMED.lock().unwrap().push((
            pack.to_path_buf(),
            step,
            Box::new(move || {
                hook();
                None
            }),
        ));
    }

    pub(crate) fn is_armed(pack: &Path, step: Step) -> bool {
        ARMED
            .lock()
            .unwrap()
            .iter()
            .any(|(path, armed, _)| path == pack && *armed == step)
    }

    fn take(pack: &Path, step: Step) -> Option<Hook> {
        let mut armed = ARMED.lock().unwrap();
        let index = armed
            .iter()
            .position(|(path, armed, _)| path == pack && *armed == step)?;
        Some(armed.remove(index).2)
    }

    /// Runs the hook armed for `step` on `pack`, if any, and then fails the save. `pack` is the pack
    /// the save is for, not the file being written: a compaction's temporary file reports its pack.
    pub(crate) fn hit(pack: &Path, step: Step) -> std::io::Result<()> {
        match take(pack, step).and_then(|hook| hook()) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
