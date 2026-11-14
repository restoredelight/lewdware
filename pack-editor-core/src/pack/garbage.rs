//! Clearing garbage out of the pack file (`design/pack-storage.md`, "Garbage").
//!
//! Garbage is every byte the committed index doesn't reference, other than media the working copy
//! has that isn't committed yet: replaced indexes and trailers, deleted media, discarded imports. It keeps its content until something removes it, so
//! a pack would otherwise carry every file its author ever deleted. After each commit, and at
//! close, the editor works out which garbage nothing needs any more and clears it: punches a hole
//! where the filesystem can, and writes zeros where it can't.
//!
//! What's still needed, besides the header and the committed index and trailer:
//! - the media the committed index references, which readers may be using;
//! - every range the working copy's `pack_media` still points at: live media (imported straight
//!   into the pack, so committed or not), and deleted media that undo can bring back. Close drops history (and the deleted media only it kept) first,
//!   so what that media held is cleared then.
//!
//! Between compactions, garbage mostly grows: appends go at the end of the last append, past all
//! of it, and nothing that becomes garbage is referenced again (deleted media that leaves the
//! working copy can't come back). So clearing tracks what it has already cleared, and each pass
//! only touches what's new. A compaction starts a new file, and the tracking with it. The one
//! exception is a commit whose index goes in the space before the previous one: it writes over
//! garbage and cuts the file off, so it forgets what was cleared from there on
//! ([`MediaPack::forget_cleared_from`]).

use std::{fs::File, io};

use shared::pack::HEADER_SIZE;

use super::*;

/// Half-open byte ranges, sorted and merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RangeSet(Vec<(u64, u64)>);

impl RangeSet {
    pub fn from_ranges(ranges: impl IntoIterator<Item = (u64, u64)>) -> Self {
        let mut ranges: Vec<_> = ranges.into_iter().filter(|(s, e)| s < e).collect();
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        Self(merged)
    }

    pub fn ranges(&self) -> &[(u64, u64)] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What of `[start, end)` this set doesn't cover.
    pub fn complement_within(&self, start: u64, end: u64) -> Self {
        let mut out = Vec::new();
        let mut at = start;
        for &(s, e) in &self.0 {
            if e <= at {
                continue;
            }
            if s >= end {
                break;
            }
            if s > at {
                out.push((at, s));
            }
            at = at.max(e);
        }
        if at < end {
            out.push((at, end));
        }
        Self(out)
    }

    /// This set without anything `other` covers.
    pub fn subtract(&self, other: &Self) -> Self {
        let mut out = Vec::new();
        for &(start, end) in &self.0 {
            out.extend(other.complement_within(start, end).0);
        }
        Self(out)
    }

    pub fn union(&self, other: &Self) -> Self {
        Self::from_ranges(self.0.iter().chain(&other.0).copied())
    }
}

/// What the editor knows about the pack's garbage, for the session.
#[derive(Debug, Default)]
pub(super) struct GarbageState {
    /// The media ranges the committed index references. `None` when that isn't known (the index
    /// was damaged and the draft recovered from the working copy), which turns clearing off until
    /// the next commit says what's committed.
    pub committed: Option<RangeSet>,
    /// What this session has already cleared, in the current file.
    pub cleared: RangeSet,
    /// The part of `cleared` that got zeros written over it rather than a hole punched: it still
    /// takes up disk space, so idle compaction counts it (`design/pack-storage.md`, "Autosave").
    pub zeroed: RangeSet,
    /// Something was committed or imported this session, so there may be garbage to clear at
    /// close. A pack that was only looked at is left exactly as it was.
    pub wrote_this_session: bool,
    /// Tests: clear by writing zeros even where a hole could be punched, as on FAT or a share.
    #[cfg(test)]
    pub zeros_only: bool,
}

/// The media ranges in a runtime index (the database embedded in a pack): each file's bytes and
/// the thumbnail stored after them.
pub(super) fn index_media_ranges(runtime: &rusqlite::Connection) -> Result<RangeSet> {
    let mut statement =
        runtime.prepare("SELECT \"offset\", length + COALESCE(thumbnail_length, 0) FROM media")?;
    let ranges = statement
        .query_map([], |row| {
            let offset: u64 = row.get(0)?;
            let length: u64 = row.get(1)?;
            Ok((offset, offset + length))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(RangeSet::from_ranges(ranges))
}

/// The media ranges in the runtime index at `path`.
pub(super) fn index_file_media_ranges(path: &Path) -> Result<RangeSet> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    index_media_ranges(&connection)
}

/// The ranges the working copy's `pack_media` points at, thumbnails included.
pub(super) fn working_media_ranges(connection: &rusqlite::Connection) -> Result<RangeSet> {
    let mut statement = connection
        .prepare("SELECT \"offset\", length + COALESCE(thumbnail_length, 0) FROM pack_media")?;
    let ranges = statement
        .query_map([], |row| {
            let offset: u64 = row.get(0)?;
            let length: u64 = row.get(1)?;
            Ok((offset, offset + length))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(RangeSet::from_ranges(ranges))
}

/// The garbage in a pack committed by `header`: everything between the header and the committed
/// end that isn't the index, its trailer, or in `needed`.
pub(super) fn garbage(header: &Header, needed: &RangeSet) -> RangeSet {
    if header.is_default() {
        return RangeSet::default();
    }
    let index = RangeSet::from_ranges([(header.index_offset, header.index_end())]);
    needed
        .union(&index)
        .complement_within(HEADER_SIZE as u64, header.index_end())
}

/// What [`clear_ranges`] got done.
#[derive(Debug, Default)]
pub(super) struct Cleared {
    /// Every range cleared.
    pub ranges: RangeSet,
    /// Those of them cleared by writing zeros, not punching a hole.
    pub zeroed: RangeSet,
}

/// Clears each of `ranges` in `file` and syncs. `punch`: punch holes where the filesystem can
/// (always, outside tests). Stops at the first error, returning what it had cleared by then along
/// with it.
pub(super) fn clear_ranges(file: &File, ranges: &RangeSet, punch: bool) -> (Cleared, io::Result<()>) {
    let (mut cleared, mut zeroed) = (Vec::new(), Vec::new());
    let mut sparse = false;
    let mut result = Ok(());
    for &(start, end) in ranges.ranges() {
        if !sparse {
            // Only Windows needs this, and only once per file.
            prepare_sparse(file);
            sparse = true;
        }
        match clear_range(file, start, end, punch) {
            Ok(punched) => {
                cleared.push((start, end));
                if !punched {
                    zeroed.push((start, end));
                }
            }
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    if result.is_ok() && !cleared.is_empty() {
        result = file.sync_data();
    }
    let cleared = Cleared {
        ranges: RangeSet::from_ranges(cleared),
        zeroed: RangeSet::from_ranges(zeroed),
    };
    (cleared, result)
}

/// Removes the content of `[start, end)`: a hole where the filesystem can punch one (and `punch`
/// allows), zeros otherwise. Either way the bytes read back as zeros. `Ok(true)` when it punched
/// a hole, so the space is freed too.
pub(super) fn clear_range(file: &File, start: u64, end: u64, punch: bool) -> io::Result<bool> {
    if start >= end {
        return Ok(true);
    }
    let punched = match punch {
        true => punch_hole(file, start, end),
        false => Ok(false),
    };
    match punched {
        Ok(true) => Ok(true),
        Ok(false) => write_zeros(file, start, end).map(|()| false),
        Err(error) if is_unsupported(&error) => write_zeros(file, start, end).map(|()| false),
        Err(error) => Err(error),
    }
}

fn is_unsupported(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL | libc::ENOTTY)
        )
    }
    #[cfg(windows)]
    {
        // ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED: a filesystem (FAT, exFAT, most network
        // shares) without sparse files.
        matches!(error.raw_os_error(), Some(1 | 50))
    }
}

/// Punches a hole over `[start, end)`. `Ok(false)` where this platform has no way to.
#[cfg(target_os = "linux")]
fn punch_hole(file: &File, start: u64, end: u64) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // Partial blocks at either end are zeroed by the filesystem itself.
    let result = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            start as libc::off_t,
            (end - start) as libc::off_t,
        )
    };
    if result == 0 {
        Ok(true)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Punches a hole over `[start, end)`. `F_PUNCHHOLE` only takes whole blocks, so the ragged ends
/// get zeros written over them.
#[cfg(target_os = "macos")]
fn punch_hole(file: &File, start: u64, end: u64) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let block = unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(file.as_raw_fd(), &mut stat) != 0 {
            return Err(io::Error::last_os_error());
        }
        (stat.f_bsize as u64).max(1)
    };
    let inner_start = start.div_ceil(block) * block;
    let inner_end = end / block * block;
    if inner_start >= inner_end {
        // Smaller than a block: nothing to punch.
        return Ok(false);
    }
    let args = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: inner_start as libc::off_t,
        fp_length: (inner_end - inner_start) as libc::off_t,
    };
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &args) } != 0 {
        return Err(io::Error::last_os_error());
    }
    write_zeros(file, start, inner_start)?;
    write_zeros(file, inner_end, end)?;
    Ok(true)
}

/// Zeroes `[start, end)` with `FSCTL_SET_ZERO_DATA`, which deallocates what it can of a sparse
/// file and zeroes the rest itself.
#[cfg(windows)]
fn punch_hole(file: &File, start: u64, end: u64) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_ZERO_DATA},
            IO::DeviceIoControl,
        },
    };
    let info = FILE_ZERO_DATA_INFORMATION {
        FileOffset: start as i64,
        BeyondFinalZero: end as i64,
    };
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_SET_ZERO_DATA,
            Some(&info as *const _ as *const _),
            std::mem::size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|error| io::Error::from_raw_os_error(error.code().0 & 0xffff))?;
    Ok(true)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn punch_hole(_file: &File, _start: u64, _end: u64) -> io::Result<bool> {
    Ok(false)
}

/// Marks the file sparse, so that zeroing a range frees its space. Without this NTFS writes the
/// zeros out. A failure (FAT, exFAT) is fine: zeroing still works, it just frees nothing.
#[cfg(windows)]
fn prepare_sparse(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        System::{Ioctl::FSCTL_SET_SPARSE, IO::DeviceIoControl},
    };
    let mut returned = 0u32;
    let result = unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut returned),
            None,
        )
    };
    if let Err(error) = result {
        tracing::debug!("could not mark the pack sparse: {error}");
    }
}

#[cfg(not(windows))]
fn prepare_sparse(_file: &File) {}

/// Writes zeros over `[start, end)`, skipping chunks that already read as zeros, so clearing the
/// same garbage again (in a later session, on a filesystem without holes) costs a read, not a
/// write.
fn write_zeros(file: &File, start: u64, end: u64) -> io::Result<()> {
    const CHUNK: u64 = 1024 * 1024;
    let zeros = vec![0u8; CHUNK.min(end.saturating_sub(start)) as usize];
    let mut buffer = vec![0u8; zeros.len()];
    let mut at = start;
    while at < end {
        let length = (end - at).min(CHUNK) as usize;
        let chunk = &mut buffer[..length];
        read_exact_at(file, chunk, at)?;
        if chunk.iter().any(|&byte| byte != 0) {
            write_all_at(file, &zeros[..length], at)?;
        }
        at += length as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset)? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => {
                buf = &buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

impl MediaPack {
    /// Clears the garbage nothing needs any more (see the module docs).
    ///
    /// The caller holds `save_serial`: clearing must never overlap a save or a compaction, which
    /// move the committed end, add `pack_media` rows, and for a compaction swap the file. A
    /// failure is logged, not returned: the pack is correct either way, and the next pass tries
    /// again.
    pub(super) async fn clear_garbage(&self) {
        if let Err(error) = self.try_clear_garbage(false).await {
            tracing::warn!("could not clear garbage from the pack: {error:#}");
        }
    }

    /// Throws away whatever the pack holds past its last commit: cuts the file off at the
    /// committed end, and clears everything before it the committed index doesn't reference.
    /// `ignore_working`: the working copy is being discarded, so what it points at doesn't count
    /// as needed. The caller holds `save_serial`.
    pub(super) async fn discard_uncommitted_locked(&self, ignore_working: bool) {
        let end = save::committed_end(&self.header.read().unwrap());
        {
            let mut tail = self.tail.lock().await;
            let file = self.file.clone();
            let cut = spawn_blocking(move || -> io::Result<()> {
                let file = fs::OpenOptions::new().write(true).open(&file)?;
                if file.metadata()?.len() > end {
                    file.set_len(end)?;
                    file.sync_all()?;
                }
                Ok(())
            })
            .await
            .map_err(io::Error::other)
            .and_then(|result| result);
            match cut {
                Ok(()) => *tail = end,
                Err(error) => tracing::warn!("could not cut off discarded media: {error}"),
            }
        }
        if let Err(error) = self.try_clear_garbage(ignore_working).await {
            tracing::warn!("could not clear discarded media from the pack: {error:#}");
        }
    }

    /// [`discard_uncommitted_locked`](Self::discard_uncommitted_locked), taking `save_serial`.
    pub(super) async fn discard_uncommitted_media(&self, ignore_working: bool) {
        let _save = self.save_serial.lock().await;
        self.discard_uncommitted_locked(ignore_working).await;
    }

    async fn try_clear_garbage(&self, ignore_working: bool) -> Result<()> {
        let path = self.file.clone();
        let (committed, cleared, punch) = {
            let state = self.garbage.lock().unwrap();
            #[cfg(test)]
            let punch = !state.zeros_only;
            #[cfg(not(test))]
            let punch = true;
            match &state.committed {
                Some(committed) => (committed.clone(), state.cleared.clone(), punch),
                None => return Ok(()),
            }
        };
        let header = self.header.read().unwrap().clone();
        let pool = self.db_pool.clone();
        let started = Instant::now();
        let (newly_cleared, bytes, result) =
            spawn_blocking(move || -> Result<(Cleared, u64, io::Result<()>)> {
                let working = match ignore_working {
                    true => RangeSet::default(),
                    false => working_media_ranges(&*pool.get()?)?,
                };
                let to_clear = garbage(&header, &committed.union(&working)).subtract(&cleared);
                if to_clear.is_empty() {
                    return Ok((Cleared::default(), 0, Ok(())));
                }
                let bytes = to_clear.ranges().iter().map(|(s, e)| e - s).sum();
                let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
                let (cleared, result) = clear_ranges(&file, &to_clear, punch);
                Ok((cleared, bytes, result))
            })
            .await??;
        if !newly_cleared.ranges.is_empty() {
            let mut state = self.garbage.lock().unwrap();
            state.cleared = state.cleared.union(&newly_cleared.ranges);
            state.zeroed = state.zeroed.union(&newly_cleared.zeroed);
            tracing::info!(
                phase = "clear_garbage",
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                ranges = newly_cleared.ranges.ranges().len(),
                zeroed = newly_cleared.zeroed.ranges().len(),
                bytes,
                "save phase completed"
            );
        }
        Ok(result?)
    }

    /// Where a commit's index of `length` bytes can go before the previous index (see
    /// [`save::reuse_offset`]), or `None` to append it at the tail. Only when nothing has been
    /// appended since the previous commit, so that a torn header still finds that commit's
    /// trailer at the end of the file, and only when what's committed is known. The caller holds
    /// the append lock, so no import can add a range meanwhile.
    pub(super) async fn reusable_offset(
        &self,
        previous: &Header,
        tail: u64,
        length: u64,
        index_ranges: &RangeSet,
    ) -> Result<Option<u64>> {
        if previous.is_default() || tail != save::committed_end(previous) {
            return Ok(None);
        }
        let Some(committed) = self.garbage.lock().unwrap().committed.clone() else {
            return Ok(None);
        };
        let pool = self.db_pool.clone();
        let working = spawn_blocking(move || working_media_ranges(&*pool.get()?)).await??;
        let needed = committed.union(&working).union(index_ranges);
        Ok(save::reuse_offset(previous, &needed, length))
    }

    /// Before a commit writes over garbage from `offset` on: none of it can be taken for cleared
    /// any more. Clearing it again later is cheap: a hole is punched again, and zeros that are
    /// already there are only read.
    pub(super) fn forget_cleared_from(&self, offset: u64) {
        let mut state = self.garbage.lock().unwrap();
        let from = RangeSet::from_ranges([(offset, u64::MAX)]);
        state.cleared = state.cleared.subtract(&from);
        state.zeroed = state.zeroed.subtract(&from);
    }

    /// The bytes before `end` this session has cleared by punching a hole: garbage that takes no
    /// disk space, which idle compaction doesn't count.
    pub(super) fn punched_before(&self, end: u64) -> u64 {
        let state = self.garbage.lock().unwrap();
        state
            .cleared
            .subtract(&state.zeroed)
            .subtract(&RangeSet::from_ranges([(end, u64::MAX)]))
            .ranges()
            .iter()
            .map(|(start, end)| end - start)
            .sum()
    }

    /// After media is appended to the pack: there's something for close to clear if it's let go.
    pub(super) fn note_appended(&self) {
        self.garbage.lock().unwrap().wrote_this_session = true;
    }

    /// After a commit: records what the new index references, and for a compaction, that the
    /// file is new (nothing in it cleared yet, and nothing in it garbage but what changed since).
    pub(super) fn note_committed(&self, committed: Option<RangeSet>, rewritten: bool) {
        let mut state = self.garbage.lock().unwrap();
        state.committed = committed;
        state.wrote_this_session = true;
        if rewritten {
            state.cleared = RangeSet::default();
            state.zeroed = RangeSet::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_set_merges_and_complements() {
        let set = RangeSet::from_ranges([(10, 20), (15, 30), (40, 50), (50, 55), (60, 60)]);
        assert_eq!(set.ranges(), &[(10, 30), (40, 55)]);
        assert_eq!(
            set.complement_within(0, 100).ranges(),
            &[(0, 10), (30, 40), (55, 100)]
        );
        assert_eq!(set.complement_within(12, 45).ranges(), &[(30, 40)]);
        assert!(set.complement_within(10, 30).is_empty());
        let other = RangeSet::from_ranges([(0, 12), (25, 45)]);
        assert_eq!(set.subtract(&other).ranges(), &[(12, 25), (45, 55)]);
    }

    #[test]
    fn clear_range_zeroes_only_the_range() {
        let mut file = tempfile::tempfile().unwrap();
        let content: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8 + 1).collect();
        io::Write::write_all(&mut file, &content).unwrap();
        clear_range(&file, 1000, 150_123, true).unwrap();
        let mut back = vec![0u8; content.len()];
        read_exact_at(&file, &mut back, 0).unwrap();
        assert_eq!(&back[..1000], &content[..1000]);
        assert!(back[1000..150_123].iter().all(|&b| b == 0));
        assert_eq!(&back[150_123..], &content[150_123..]);
        assert_eq!(file.metadata().unwrap().len(), content.len() as u64);
    }

    /// The bytes the filesystem has allocated to `path`.
    fn allocated(path: &Path) -> u64 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(path).unwrap().blocks() * 512
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::{core::PCWSTR, Win32::Storage::FileSystem::GetCompressedFileSizeW};
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let mut high = 0u32;
            let low = unsafe { GetCompressedFileSizeW(PCWSTR(wide.as_ptr()), Some(&mut high)) };
            ((high as u64) << 32) | low as u64
        }
    }

    /// Whether clearing frees space here, not just zeroes it: depends on the filesystem the
    /// temporary folder is on, so it's run by hand on each platform (`--ignored`).
    #[test]
    #[ignore]
    fn clearing_frees_space_where_holes_can_be_punched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack");
        let content = vec![0x5au8; 64 * 1024 * 1024];
        fs::write(&path, &content).unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.sync_all().unwrap();
        let before = allocated(&path);
        let (cleared, result) = clear_ranges(
            &file,
            &RangeSet::from_ranges([(4096 + 17, 60 * 1024 * 1024 + 5)]),
            true,
        );
        result.unwrap();
        assert_eq!(cleared.ranges.ranges().len(), 1);
        assert!(cleared.zeroed.is_empty(), "reported as zeroed, not punched");
        drop(file);
        let after = allocated(&path);
        let back = fs::read(&path).unwrap();
        assert_eq!(back.len(), content.len());
        assert!(back[4096 + 17..60 * 1024 * 1024 + 5]
            .iter()
            .all(|&b| b == 0));
        assert!(back[..4096 + 17].iter().all(|&b| b == 0x5a));
        assert!(back[60 * 1024 * 1024 + 5..].iter().all(|&b| b == 0x5a));
        eprintln!("allocated before {before}, after {after}");
        assert!(
            after < before / 2,
            "nothing freed: {before} bytes allocated before, {after} after"
        );
    }

    #[test]
    fn write_zeros_handles_ranges_longer_than_a_chunk() {
        let mut file = tempfile::tempfile().unwrap();
        let content = vec![7u8; 3 * 1024 * 1024 + 17];
        io::Write::write_all(&mut file, &content).unwrap();
        write_zeros(&file, 5, content.len() as u64 - 5).unwrap();
        let mut back = vec![0u8; content.len()];
        read_exact_at(&file, &mut back, 0).unwrap();
        assert_eq!(&back[..5], &[7; 5]);
        assert!(back[5..content.len() - 5].iter().all(|&b| b == 0));
        assert_eq!(&back[content.len() - 5..], &[7; 5]);
    }
}
