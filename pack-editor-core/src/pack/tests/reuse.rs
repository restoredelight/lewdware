//! Commits that put their index in the space the index before the previous one left, and cut the
//! file off after it (`design/pack-storage.md`, plan step 9).

use std::{
    collections::BTreeMap,
    io::{self, Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use shared::pack::{open_for_writing, read_index, Header, ReadError, HEADER_SIZE, TRAILER_SIZE};
use tempfile::{tempdir, TempDir};

use super::*;
use crate::pack::{
    failpoints::{self, Step},
    garbage::RangeSet,
    save::{committed_end, reuse_offset},
    working_copy,
};

fn header(index_offset: u64, index_length: u64) -> Header {
    Header {
        seq: 3,
        index_offset,
        index_length,
        icon_length: 0,
    }
}

/// The previous commit's icon sits before its index, so a reused index has to fit before that.
#[test]
fn a_reused_index_goes_before_the_previous_icon() {
    let trailer = TRAILER_SIZE as u64;
    let previous = Header {
        icon_length: 100,
        ..header(1000, 200)
    };
    let needed = RangeSet::from_ranges([(64, 500)]);
    // 500..900 is free, then the previous icon.
    assert_eq!(reuse_offset(&previous, &needed, 400 - trailer), Some(500));
    assert_eq!(reuse_offset(&previous, &needed, 401 - trailer), None);
}

#[test]
fn an_index_goes_after_the_last_needed_byte_before_the_previous_one_if_it_fits() {
    let trailer = TRAILER_SIZE as u64;
    let previous = header(1000, 200);
    let needed = RangeSet::from_ranges([(64, 300), (400, 500)]);
    // 500..1000 is free: 500 bytes for index and trailer.
    assert_eq!(reuse_offset(&previous, &needed, 500 - trailer), Some(500));
    assert_eq!(reuse_offset(&previous, &needed, 500 - trailer + 1), None);
    // Garbage between needed ranges doesn't count: the index goes after the last of them.
    assert_eq!(reuse_offset(&previous, &needed, 10), Some(500));
    // Nothing needed: straight after the header.
    assert_eq!(
        reuse_offset(&previous, &RangeSet::default(), 100),
        Some(HEADER_SIZE as u64)
    );
    // Needed media after the previous index doesn't matter to the space before it.
    let after = RangeSet::from_ranges([(64, 300), (1248, 2000)]);
    assert_eq!(reuse_offset(&previous, &after, 100), Some(300));
    // Something needed overlapping the previous index means the pack isn't what it seems.
    let overlapping = RangeSet::from_ranges([(64, 300), (900, 1100)]);
    assert_eq!(reuse_offset(&previous, &overlapping, 10), None);
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

const A: &[u8] = &[0xa1; 3000];
const B: &[u8] = &[0xb2; 5000];
const MEDIA_END: u64 = HEADER_SIZE as u64 + (A.len() + B.len()) as u64;

/// A pack with A and B, committed twice, so the first index's space is free and the second is in
/// force: `[header][A][B][free][index 2][trailer]`. The next commit that adds no media goes in
/// the free space.
struct Scenario {
    _tmp: TempDir,
    data: TempDir,
    path: PathBuf,
    pack: Arc<MediaPack>,
    a: u64,
    b: u64,
}

impl Scenario {
    async fn new() -> Self {
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let path = tmp.path().join("reuse.lwpack");
        let pack = new_test_pack(&path, data.path(), "One").await;
        let a = insert_staged_audio(&pack, A).await;
        let b = insert_staged_audio(&pack, B).await;
        pack.save().await.unwrap();
        assert_eq!(pack.file.header().index_offset, MEDIA_END);
        pack.session()
            .set_metadata(MetadataField::Title("Two".into()))
            .unwrap();
        pack.save().await.unwrap();
        let header = pack.file.header().clone();
        assert!(header.index_offset > MEDIA_END, "the second commit appends");
        pack.session()
            .set_metadata(MetadataField::Title("Three".into()))
            .unwrap();
        Self {
            _tmp: tmp,
            data,
            path,
            pack,
            a,
            b,
        }
    }

    fn media(&self) -> BTreeMap<u64, Vec<u8>> {
        BTreeMap::from([(self.a, A.to_vec()), (self.b, B.to_vec())])
    }
}

fn name_in(path: &Path) -> String {
    let (_, index) = read_index(fs::File::open(path).unwrap()).unwrap();
    runtime_index(&index)
        .query_row("SELECT title FROM pack_metadata", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn commits_without_media_alternate_between_two_places_and_the_file_stops_growing() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let pack = &scenario.pack;
        let mut places = Vec::new();
        let mut lengths = Vec::new();
        for round in 0..6 {
            pack.set_pack_data("edit", vec![round]).unwrap();
            pack.save().await.unwrap();
            let header = pack.file.header().clone();
            assert_eq!(
                file_len(&scenario.path),
                header.index_end(),
                "round {round}: the file ends with the committed trailer"
            );
            places.push(header.index_offset);
            lengths.push(file_len(&scenario.path));
            assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.media());
        }
        assert_eq!(
            places[0], MEDIA_END,
            "the first goes where the first index was"
        );
        for pair in places.windows(2) {
            assert_ne!(pair[0], pair[1], "{places:?}");
        }
        assert!(places
            .iter()
            .all(|&place| place == MEDIA_END || place == places[1]));
        // Reusing the first place cuts the file off at the second, so it never gets longer than one
        // index past that.
        let longest = *lengths.iter().max().unwrap();
        assert!(
            lengths
                .iter()
                .all(|&length| length == places[1] || length == longest),
            "{lengths:?}"
        );
        scenario.pack.close().await;
    })
}

/// After an import, the file ends with the imported media, not the committed trailer. Putting the
/// index before the previous one would leave a torn header nothing to be repaired from, so the
/// commit appends.
#[test]
fn a_commit_after_an_import_appends() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let end = committed_end(&scenario.pack.file.header());
        let c = insert_staged_audio(&scenario.pack, &[0xc3; 700]).await;
        scenario.pack.save().await.unwrap();
        let header = scenario.pack.file.header().clone();
        assert_eq!(header.index_offset, end + 700);
        assert_eq!(engine_view(&scenario.path).unwrap().1[&c], vec![0xc3; 700]);
        // The import sits straight before that index, so the next commit has no room there either
        // and appends; the one after goes back before it.
        let mut places = Vec::new();
        for round in 0..2 {
            scenario.pack.set_pack_data("edit", vec![round]).unwrap();
            scenario.pack.save().await.unwrap();
            places.push(scenario.pack.file.header().index_offset);
        }
        assert_eq!(places, vec![header.index_end(), end + 700]);
        assert_eq!(engine_view(&scenario.path).unwrap().1[&c], vec![0xc3; 700]);
        scenario.pack.close().await;
    })
}

/// Deleted media undo can bring back is needed: the index goes after it, not over it.
#[test]
fn an_index_doesnt_go_over_media_undo_can_bring_back() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.session().remove_files(&[scenario.b]).unwrap();
        scenario.pack.save().await.unwrap();
        assert_eq!(scenario.pack.file.header().index_offset, MEDIA_END);
        scenario.pack.session().undo().unwrap();
        scenario.pack.save().await.unwrap();
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.media());
        scenario.pack.close().await;
    })
}

/// The bytes a reused space held were cleared after the commit before. They hold an index now,
/// and once that's replaced in turn, they're cleared again.
#[test]
fn a_reused_space_is_cleared_again_once_its_index_is_replaced() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let reused = scenario.pack.file.header().clone();
        assert_eq!(reused.index_offset, MEDIA_END);
        scenario.pack.set_pack_data("edit", vec![1]).unwrap();
        scenario.pack.save().await.unwrap();
        assert_ne!(
            scenario.pack.file.header().index_offset,
            reused.index_offset
        );
        let bytes = fs::read(&scenario.path).unwrap();
        assert!(
            bytes[reused.index_offset as usize..reused.index_end() as usize]
                .iter()
                .all(|&byte| byte == 0),
            "the replaced index was cleared"
        );
        scenario.pack.close().await;
    })
}

// ── Crashes ─────────────────────────────────────────────────────────────────────────────────

/// Copies the pack and the editor's data folder as a crash at this instant would leave them.
fn crash_image(pack: &Path, data: &Path, into: &Path) {
    let copy = into.join("pack.lwpack");
    fs::copy(pack, &copy).unwrap();
    let image = into.join("data");
    copy_dir(data, &image);
    fs::rename(
        working_copy::saved_dir(&image, pack),
        working_copy::saved_dir(&image, &copy),
    )
    .unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else if entry.path().extension().is_none_or(|ext| ext != "lock") {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Expect {
    Old,
    New,
    /// A torn header: readers refuse it, and a writer repairs it to the previous commit, whose
    /// trailer is still at the end of the file.
    TornToOld,
}

const REUSE_CRASHES: &[(Step, Expect)] = &[
    (Step::IndexWritten, Expect::Old),
    (Step::IndexSynced, Expect::Old),
    (Step::HeaderTorn, Expect::TornToOld),
    (Step::HeaderWritten, Expect::New),
    (Step::CutOff, Expect::New),
];

async fn crash_at(step: Step, expect: Expect) {
    let scenario = Scenario::new().await;
    let image = tempdir().unwrap();
    failpoints::arm(&scenario.path, step, {
        let (pack, data, into) = (
            scenario.path.clone(),
            scenario.data.path().to_path_buf(),
            image.path().to_path_buf(),
        );
        move || crash_image(&pack, &data, &into)
    });
    let error = scenario
        .pack
        .save()
        .await
        .expect_err("the failpoint stops the save");
    assert!(format!("{error:#}").contains("failpoint"), "{error:#}");

    let crashed = image.path().join("pack.lwpack");
    assert!(crashed.exists(), "{step:?} was never reached");
    let label = format!("reusing commit crashed at {step:?}");
    match expect {
        Expect::Old => {
            let (header, media) = engine_view(&crashed).unwrap();
            assert_eq!((header.seq, media), (2, scenario.media()), "{label}");
            assert_eq!(name_in(&crashed), "Two", "{label}");
        }
        Expect::New => {
            let (header, media) = engine_view(&crashed).unwrap();
            assert_eq!((header.seq, media), (3, scenario.media()), "{label}");
            assert_eq!(header.index_offset, MEDIA_END, "{label}");
            assert_eq!(name_in(&crashed), "Three", "{label}");
        }
        Expect::TornToOld => {
            assert!(
                matches!(engine_view(&crashed), Err(ReadError::DamagedHeader)),
                "{label}"
            );
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&crashed)
                .unwrap();
            assert!(open_for_writing(&mut file).unwrap().repaired, "{label}");
            let (header, media) = engine_view(&crashed).unwrap();
            assert_eq!((header.seq, media), (2, scenario.media()), "{label}");
            assert_eq!(name_in(&crashed), "Two", "{label}");
        }
    }

    // The editor picks the crashed state up. Before the header landed, the rename is still a
    // draft; after, it's saved.
    let reopened = Arc::new(
        MediaPack::open(crashed.clone(), &image.path().join("data"))
            .await
            .unwrap(),
    );
    assert_eq!(reopened.title(), "Three", "{label}");
    let view = reopened.get_view().unwrap();
    assert_eq!(
        view.get_file_data(scenario.a).await.unwrap().0,
        A,
        "{label}"
    );
    assert_eq!(
        view.get_file_data(scenario.b).await.unwrap().0,
        B,
        "{label}"
    );
    // Two more commits, so both places get used from the crashed state.
    for name in ["Four", "Five"] {
        reopened
            .session()
            .set_metadata(MetadataField::Title(name.into()))
            .unwrap();
        reopened.save().await.unwrap();
        assert_eq!(name_in(&crashed), name, "{label}: saving after reopening");
        assert_eq!(
            engine_view(&crashed).unwrap().1,
            scenario.media(),
            "{label}: saving after reopening"
        );
        assert_eq!(
            file_len(&crashed),
            reopened.file.header().index_end(),
            "{label}: nothing left past the committed trailer"
        );
    }
    reopened.close().await;

    // The failing process itself carries on.
    for name in ["Four", "Five"] {
        scenario
            .pack
            .session()
            .set_metadata(MetadataField::Title(name.into()))
            .unwrap();
        scenario.pack.save().await.unwrap();
        assert_eq!(name_in(&scenario.path), name, "{label}: saving again");
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.media());
    }
    scenario.pack.close().await;
}

#[test]
fn a_crash_at_any_step_of_a_reusing_commit_leaves_the_old_pack_or_the_new_one() {
    smol::block_on(async {
        for &(step, expect) in REUSE_CRASHES {
            crash_at(step, expect).await;
        }
    })
}

// ── Readers ─────────────────────────────────────────────────────────────────────────────────

/// A file that changes under a reader: the header and length are the `before` file's, and from
/// the reader's first seek to an index on, the `after` file's. That's a reader that read the
/// header, then lost the race with a commit that cut the file off.
struct Racing {
    before: Cursor<Vec<u8>>,
    after: Cursor<Vec<u8>>,
    switched: bool,
}

impl Read for Racing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.switched {
            Read::read(&mut self.after, buf)
        } else {
            Read::read(&mut self.before, buf)
        }
    }
}

impl Seek for Racing {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if matches!(pos, SeekFrom::Start(offset) if offset >= HEADER_SIZE as u64) {
            self.switched = true;
        }
        if self.switched {
            Seek::seek(&mut self.after, pos)
        } else {
            Seek::seek(&mut self.before, pos)
        }
    }
}

#[test]
fn a_reader_of_the_previous_header_retries_when_its_index_is_cut_off() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let before = fs::read(&scenario.path).unwrap();
        scenario.pack.save().await.unwrap();
        let after = fs::read(&scenario.path).unwrap();
        assert!(after.len() < before.len(), "the file was cut off");
        scenario.pack.close().await;

        let racing = Racing {
            before: Cursor::new(before),
            after: Cursor::new(after),
            switched: false,
        };
        let (header, index) = read_index(racing).unwrap();
        assert_eq!(header.seq, 3);
        let name: String = runtime_index(&index)
            .query_row("SELECT title FROM pack_metadata", [], |row| row.get(0))
            .unwrap();
        assert_eq!(name, "Three");
    })
}
