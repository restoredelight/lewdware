//! `lw pack`'s commands, run as the command line would run them, on packs in a temporary folder.

use std::{fs, path::PathBuf};

use clap::Parser;
use pack_editor_core::pack::{EditOptions, MediaPack, PackEdit, RawMedia, inspect, read_files};
use serde_json::Value;
use shared::pack::Metadata;
use tempfile::{TempDir, tempdir};

use super::*;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: PackCommand,
}

/// A folder to make packs in, and a data directory for the editor's drafts.
struct Dir {
    tmp: TempDir,
    data: TempDir,
}

/// What a command printed, on each stream.
#[derive(Debug)]
struct Output {
    out: String,
    err: String,
}

impl Dir {
    fn new() -> Self {
        Self {
            tmp: tempdir().unwrap(),
            data: tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// Runs `lw pack <args>`, with `{}` in an argument standing for this folder.
    fn lw(&self, args: &[&str]) -> Result<Output> {
        let folder = self.tmp.path().to_str().unwrap();
        let args = args.iter().map(|arg| arg.replace("{}", folder));
        let cli = Cli::try_parse_from(std::iter::once("pack".to_string()).chain(args))?;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            cli.command,
            &mut Env {
                data_dir: self.data.path().to_path_buf(),
                out: &mut out,
                err: &mut err,
                progress: false,
                authoring: false,
            },
        )?;
        Ok(Output {
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        })
    }

    fn ok(&self, args: &[&str]) -> Output {
        self.lw(args)
            .unwrap_or_else(|error| panic!("lw pack {}: {error:#}", args.join(" ")))
    }

    fn fails(&self, args: &[&str]) -> String {
        match self.lw(args) {
            Ok(output) => panic!("lw pack {} succeeded: {output:?}", args.join(" ")),
            Err(error) => format!("{error:#}"),
        }
    }

    /// `pack.lwpack`, with audio files of these names, each `size` bytes, made directly (`add`
    /// is the media step's).
    fn pack_with(&self, names: &[&str], size: usize) -> PathBuf {
        let path = self.path("pack.lwpack");
        self.ok(&[
            "new",
            "{}/pack.lwpack",
            "--title",
            "Feet",
            "--author",
            "someone",
        ]);
        let mut edit = PackEdit::open(&path, self.data.path(), EditOptions::default()).unwrap();
        for (i, name) in names.iter().enumerate() {
            let content = vec![i as u8 + 1; size];
            edit.append_raw_media(
                RawMedia {
                    file_name: name.to_string(),
                    file_type: "audio".to_string(),
                    duration: Some(1.0),
                    hash: blake3::hash(&content).as_bytes().to_vec(),
                    ..RawMedia::default()
                },
                &content,
                None,
            )
            .unwrap();
        }
        smol::block_on(edit.commit()).unwrap();
        path
    }
}

fn metadata(path: &std::path::Path) -> Metadata {
    Metadata::read(&inspect(path).unwrap().index).unwrap()
}

fn names(dir: &Dir, args: &[&str]) -> Vec<String> {
    dir.ok(args).out.lines().map(str::to_string).collect()
}

fn tags(path: &std::path::Path, name: &str) -> Vec<String> {
    let index = inspect(path).unwrap().index;
    let mut files = read_files(&index, None).unwrap();
    files.retain(|file| file.file_name == name);
    files.pop().unwrap().tags
}

#[test]
fn new_makes_an_empty_pack_named_from_its_author_and_title() {
    let dir = Dir::new();
    let output = dir.ok(&["new", "{}/My Pack.lwpack", "--author", "Someone"]);
    let path = dir.path("My Pack.lwpack");
    assert!(output.out.contains("someone.my-pack"), "{output:?}");
    let metadata = metadata(&path);
    assert_eq!(metadata.title, "My Pack");
    assert_eq!(metadata.creator.as_deref(), Some("Someone"));
    assert_eq!(metadata.name.unwrap().as_str(), "someone.my-pack");

    let info = dir.ok(&["info", "{}/My Pack.lwpack"]).out;
    assert!(info.contains("title:       My Pack"), "{info}");
    assert!(info.contains("name:        someone.my-pack"), "{info}");
    assert!(info.contains("media:       0 files"), "{info}");
}

#[test]
fn new_takes_a_name_and_refuses_a_bad_one_or_an_existing_file() {
    let dir = Dir::new();
    dir.ok(&["new", "{}/a.lwpack", "--title", "A", "--name", "me.a"]);
    assert_eq!(
        metadata(&dir.path("a.lwpack")).name.unwrap().as_str(),
        "me.a"
    );
    let error = dir.fails(&["new", "{}/b.lwpack", "--name", "Not A Slug!"]);
    assert!(error.contains("name"), "{error}");
    assert!(!dir.path("b.lwpack").exists());
    let before = fs::read(dir.path("a.lwpack")).unwrap();
    let error = dir.fails(&["new", "{}/a.lwpack"]);
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(fs::read(dir.path("a.lwpack")).unwrap(), before);
}

#[test]
fn ls_lists_by_name_glob_and_tag() {
    let dir = Dir::new();
    dir.pack_with(&["b.ogg", "a.ogg", "c.mp3"], 100);
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack"]),
        ["a.ogg", "b.ogg", "c.mp3"]
    );
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack", "*.ogg"]),
        ["a.ogg", "b.ogg"]
    );
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack", "c.mp3", "a.ogg"]),
        ["a.ogg", "c.mp3"]
    );

    dir.ok(&["tag", "add", "{}/pack.lwpack", "feet", "a.ogg", "c.mp3"]);
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack", "--tagged", "feet"]),
        ["a.ogg", "c.mp3"]
    );
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack", "*.ogg", "--tagged", "feet"]),
        ["a.ogg"]
    );

    let error = dir.fails(&["ls", "{}/pack.lwpack", "a.ogg", "x.webp", "*.png"]);
    assert_eq!(error, "no media named x.webp, *.png");
}

#[test]
fn ls_json_describes_each_file() {
    let dir = Dir::new();
    dir.pack_with(&["a.ogg"], 100);
    dir.ok(&["tag", "add", "{}/pack.lwpack", "feet", "a.ogg"]);
    dir.ok(&["artist", "add", "{}/pack.lwpack", "someone", "--all"]);
    let json: Value =
        serde_json::from_str(&dir.ok(&["ls", "{}/pack.lwpack", "--json"]).out).unwrap();
    assert_eq!(
        json,
        serde_json::json!([{
            "name": "a.ogg",
            "type": "audio",
            "duration": 1.0,
            "size": 100,
            "tags": ["feet"],
            "artists": ["someone"],
        }])
    );
}

#[test]
fn tags_are_added_removed_renamed_merged_and_deleted() {
    let dir = Dir::new();
    let pack = dir.pack_with(&["a.ogg", "b.ogg", "c.ogg"], 100);
    let output = dir.ok(&["tag", "add", "{}/pack.lwpack", "feet", "*.ogg"]);
    assert_eq!(output.out, "added tag feet to 3 files\n");
    dir.ok(&["tag", "add", "{}/pack.lwpack", "toes", "a.ogg"]);
    let output = dir.ok(&["tag", "remove", "{}/pack.lwpack", "feet", "b.ogg", "c.ogg"]);
    assert_eq!(output.out, "removed tag feet from 2 files\n");
    assert_eq!(tags(&pack, "a.ogg"), ["feet", "toes"]);
    assert!(tags(&pack, "b.ogg").is_empty());

    dir.ok(&["tag", "rename", "{}/pack.lwpack", "feet", "soles"]);
    assert_eq!(tags(&pack, "a.ogg"), ["soles", "toes"]);
    let error = dir.fails(&["tag", "rename", "{}/pack.lwpack", "soles", "toes"]);
    assert!(error.contains("Merge"), "{error}");

    dir.ok(&["tag", "merge", "{}/pack.lwpack", "soles", "toes"]);
    assert_eq!(tags(&pack, "a.ogg"), ["toes"]);
    dir.ok(&["tag", "delete", "{}/pack.lwpack", "toes"]);
    assert!(tags(&pack, "a.ogg").is_empty());

    for args in [
        ["tag", "rename", "{}/pack.lwpack", "nope", "x"].as_slice(),
        &["tag", "merge", "{}/pack.lwpack", "nope", "x"],
        &["tag", "delete", "{}/pack.lwpack", "nope"],
        &["tag", "remove", "{}/pack.lwpack", "nope", "--all"],
    ] {
        assert_eq!(dir.fails(args), "no tag named nope");
    }
    // Something to act on is required.
    let error = dir.fails(&["tag", "add", "{}/pack.lwpack", "feet"]);
    assert!(error.contains("--all"), "{error}");
}

#[test]
fn artists_are_edited_the_same_way() {
    let dir = Dir::new();
    let pack = dir.pack_with(&["a.ogg", "b.ogg"], 100);
    dir.ok(&["artist", "add", "{}/pack.lwpack", "one", "--all"]);
    dir.ok(&["artist", "rename", "{}/pack.lwpack", "one", "two"]);
    dir.ok(&["artist", "remove", "{}/pack.lwpack", "two", "b.ogg"]);
    let index = inspect(&pack).unwrap().index;
    let files = read_files(&index, None).unwrap();
    let artists = |name: &str| {
        files
            .iter()
            .find(|file| file.file_name == name)
            .unwrap()
            .artists
            .clone()
    };
    assert_eq!(artists("a.ogg"), ["two"]);
    assert!(artists("b.ogg").is_empty());
    assert_eq!(
        dir.fails(&["artist", "delete", "{}/pack.lwpack", "one"]),
        "no artist named one"
    );
}

/// Every invocation is one commit, and one that fails commits nothing.
#[test]
fn a_command_is_one_commit_or_none() {
    let dir = Dir::new();
    let pack = dir.pack_with(&["a.ogg", "b.ogg"], 100);
    let seq = inspect(&pack).unwrap().header.seq;
    dir.ok(&["tag", "add", "{}/pack.lwpack", "feet", "a.ogg", "b.ogg"]);
    assert_eq!(inspect(&pack).unwrap().header.seq, seq + 1);

    let before = fs::read(&pack).unwrap();
    dir.fails(&["rm", "{}/pack.lwpack", "a.ogg", "missing.ogg"]);
    dir.fails(&[
        "set",
        "{}/pack.lwpack",
        "--title",
        "New",
        "--name",
        "Bad Name",
    ]);
    assert_eq!(fs::read(&pack).unwrap(), before);
}

#[test]
fn rm_removes_media_and_notes_the_space_it_leaves() {
    let dir = Dir::new();
    let pack = dir.pack_with(&["a.ogg", "b.ogg", "c.mp3"], 1_000_000);
    let output = dir.ok(&["rm", "{}/pack.lwpack", "*.ogg"]);
    assert_eq!(output.out, "removed 2 files\n");
    assert!(
        output.err.contains("unused; `lw pack compact` removes it"),
        "{output:?}"
    );
    assert_eq!(names(&dir, &["ls", "{}/pack.lwpack"]), ["c.mp3"]);
    let info = dir.ok(&["info", "{}/pack.lwpack"]).out;
    assert!(info.contains("unused)"), "{info}");

    let before = fs::metadata(&pack).unwrap().len();
    let output = dir.ok(&["compact", "{}/pack.lwpack"]);
    assert!(output.out.starts_with("compacted: "), "{output:?}");
    assert!(fs::metadata(&pack).unwrap().len() < before);
    assert_eq!(inspect(&pack).unwrap().unused.bytes, 0);
    assert_eq!(
        dir.ok(&["compact", "{}/pack.lwpack"]).out,
        "nothing to compact\n"
    );
    assert_eq!(names(&dir, &["ls", "{}/pack.lwpack"]), ["c.mp3"]);
}

#[test]
fn set_changes_metadata_and_warns_when_the_name_changes() {
    let dir = Dir::new();
    let pack = dir.pack_with(&[], 0);
    let output = dir.ok(&[
        "set",
        "{}/pack.lwpack",
        "--title",
        "Toes",
        "--description",
        "About toes",
        "--version",
        "2",
    ]);
    assert_eq!(output.out, "updated\n");
    assert!(output.err.is_empty(), "{output:?}");
    let metadata_now = metadata(&pack);
    assert_eq!(metadata_now.title, "Toes");
    assert_eq!(metadata_now.description.as_deref(), Some("About toes"));
    assert_eq!(metadata_now.version.as_deref(), Some("2"));
    // Changing the title doesn't change the name.
    assert_eq!(metadata_now.name.unwrap().as_str(), "someone.feet");

    let output = dir.ok(&["set", "{}/pack.lwpack", "--name", "someone.toes"]);
    assert!(
        output.err.contains("start fresh under someone.toes"),
        "{output:?}"
    );
    dir.ok(&["set", "{}/pack.lwpack", "--description", ""]);
    assert_eq!(metadata(&pack).description, None);
    assert!(dir.fails(&["set", "{}/pack.lwpack"]).contains("--title"));
}

#[test]
fn copy_keeps_the_name_and_leaves_the_garbage() {
    let dir = Dir::new();
    let pack = dir.pack_with(&["a.ogg", "b.ogg"], 100_000);
    dir.ok(&["rm", "{}/pack.lwpack", "a.ogg"]);
    dir.ok(&["copy", "{}/pack.lwpack", "{}/copy.lwpack"]);
    let copy = dir.path("copy.lwpack");
    assert_eq!(metadata(&copy), metadata(&pack));
    assert_eq!(names(&dir, &["ls", "{}/copy.lwpack"]), ["b.ogg"]);
    assert_eq!(inspect(&copy).unwrap().unused.bytes, 0);
    assert!(fs::metadata(&copy).unwrap().len() < fs::metadata(&pack).unwrap().len());
    let error = dir.fails(&["copy", "{}/pack.lwpack", "{}/copy.lwpack"]);
    assert!(error.contains("already exists"), "{error}");
}

#[test]
fn edits_are_refused_while_the_editor_has_the_pack_open_but_reads_are_not() {
    let dir = Dir::new();
    let pack = dir.pack_with(&["a.ogg"], 100);
    let editor = smol::block_on(MediaPack::open(pack.clone(), dir.data.path())).unwrap();
    let error = dir.fails(&["tag", "add", "{}/pack.lwpack", "feet", "a.ogg"]);
    assert!(
        error.contains("the pack is open in the pack editor"),
        "{error}"
    );
    assert_eq!(names(&dir, &["ls", "{}/pack.lwpack"]), ["a.ogg"]);
    dir.ok(&["info", "{}/pack.lwpack"]);
    smol::block_on(editor.close());
}

/// A short WAV file at `path`: a tone at `hz`, so different tones are different content.
fn wav(path: &std::path::Path, hz: u32) {
    const RATE: u32 = 8000;
    let samples: Vec<i16> = (0..RATE / 4)
        .map(|i| {
            let t = i as f64 / RATE as f64;
            ((t * hz as f64 * std::f64::consts::TAU).sin() * 8000.0) as i16
        })
        .collect();
    let data_len = samples.len() as u32 * 2;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// `pack.lwpack`, empty.
fn empty_pack(dir: &Dir) -> PathBuf {
    dir.pack_with(&[], 0)
}

fn ids(path: &std::path::Path) -> Vec<(String, u64, String)> {
    let index = inspect(path).unwrap().index;
    let mut files: Vec<_> = read_files(&index, None)
        .unwrap()
        .into_iter()
        .map(|file| (file.file_name, file.id, file.hash))
        .collect();
    files.sort();
    files
}

#[test]
fn add_encodes_files_and_folders_in_one_commit() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("one.wav"), 220);
    wav(&dir.path("folder/two.wav"), 330);
    wav(&dir.path("folder/deeper/three.wav"), 440);
    fs::write(dir.path("folder/.DS_Store"), b"junk").unwrap();
    fs::write(dir.path("folder/notes.txt"), b"not media").unwrap();
    let seq = inspect(&pack).unwrap().header.seq;

    let output = dir.ok(&[
        "add",
        "{}/pack.lwpack",
        "{}/one.wav",
        "{}/folder",
        "--tag",
        "feet",
        "--tag",
        "toes",
    ]);
    assert_eq!(
        output.out,
        "added one.wav\nadded three.wav\nadded two.wav\n"
    );
    // The new pack's first index is garbage now, but too little to mention.
    assert_eq!(output.err, "");
    assert_eq!(inspect(&pack).unwrap().header.seq, seq + 1);
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack", "--tagged", "toes"]),
        ["one.wav", "three.wav", "two.wav"]
    );
    let json: Value =
        serde_json::from_str(&dir.ok(&["ls", "{}/pack.lwpack", "one.wav", "--json"]).out).unwrap();
    assert_eq!(json[0]["type"], "audio");
    assert_eq!(json[0]["tags"], serde_json::json!(["feet", "toes"]));
    // The engine reads what went in.
    let index = inspect(&pack).unwrap().index;
    let hash = shared::encode::hash_file(&dir.path("one.wav")).unwrap();
    let file = read_files(&index, None)
        .unwrap()
        .into_iter()
        .find(|file| file.file_name == "one.wav")
        .unwrap();
    assert_eq!(file.hash, hash.to_string());
    assert!(file.size > 0);
}

#[test]
fn add_skips_content_the_pack_has_already() {
    let dir = Dir::new();
    empty_pack(&dir);
    wav(&dir.path("a.wav"), 220);
    fs::copy(dir.path("a.wav"), dir.path("b.wav")).unwrap();
    dir.ok(&["add", "{}/pack.lwpack", "{}/a.wav"]);
    let output = dir.ok(&["add", "{}/pack.lwpack", "{}/b.wav", "{}/a.wav"]);
    let folder = dir.tmp.path().display().to_string();
    assert_eq!(
        output.out,
        format!(
            "skipped {folder}/b.wav: already in the pack as a.wav\n\
             skipped {folder}/a.wav: already in the pack as a.wav\n"
        )
    );
    assert_eq!(names(&dir, &["ls", "{}/pack.lwpack"]), ["a.wav"]);

    // And within one invocation.
    wav(&dir.path("c.wav"), 330);
    fs::copy(dir.path("c.wav"), dir.path("d.wav")).unwrap();
    let json: Value = serde_json::from_str(
        &dir.ok(&["add", "{}/pack.lwpack", "{}/c.wav", "{}/d.wav", "--json"])
            .out,
    )
    .unwrap();
    assert_eq!(
        json,
        serde_json::json!([
            {"input": format!("{folder}/c.wav"), "result": "added", "name": "c.wav"},
            {"input": format!("{folder}/d.wav"), "result": "skipped", "existing": "c.wav"},
        ])
    );
}

#[test]
fn a_name_clash_is_refused_before_anything_is_added() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("x.wav"), 220);
    dir.ok(&["add", "{}/pack.lwpack", "{}/x.wav"]);
    wav(&dir.path("other/x.wav"), 330);
    wav(&dir.path("a/y.wav"), 440);
    wav(&dir.path("b/y.wav"), 550);
    wav(&dir.path("fine.wav"), 660);
    let before = fs::read(&pack).unwrap();

    let error = dir.fails(&[
        "add",
        "{}/pack.lwpack",
        "{}/fine.wav",
        "{}/other/x.wav",
        "{}/a/y.wav",
        "{}/b/y.wav",
    ]);
    assert!(
        error.contains("other/x.wav: the pack has a different file named x.wav"),
        "{error}"
    );
    assert!(error.contains("a/y.wav and "), "{error}");
    assert!(error.contains("nothing was added"), "{error}");
    assert_eq!(fs::read(&pack).unwrap(), before);
}

#[test]
fn rename_adds_a_clashing_file_under_a_new_name() {
    let dir = Dir::new();
    empty_pack(&dir);
    wav(&dir.path("x.wav"), 220);
    dir.ok(&["add", "{}/pack.lwpack", "{}/x.wav"]);
    wav(&dir.path("a/x.wav"), 330);
    wav(&dir.path("b/x.wav"), 440);
    let output = dir.ok(&[
        "add",
        "{}/pack.lwpack",
        "{}/a/x.wav",
        "{}/b/x.wav",
        "--rename",
    ]);
    let folder = dir.tmp.path().display().to_string();
    assert_eq!(
        output.out,
        format!(
            "added x (1).wav (from {folder}/a/x.wav)\nadded x (2).wav (from {folder}/b/x.wav)\n"
        )
    );
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack"]),
        ["x (1).wav", "x (2).wav", "x.wav"]
    );
}

#[test]
fn replace_keeps_the_file_and_what_refers_to_it() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("x.wav"), 220);
    dir.ok(&["add", "{}/pack.lwpack", "{}/x.wav", "--tag", "feet"]);
    let before = ids(&pack);
    wav(&dir.path("new/x.wav"), 330);

    let output = dir.ok(&["add", "{}/pack.lwpack", "{}/new/x.wav", "--replace"]);
    assert_eq!(output.out, "replaced x.wav\n");
    let after = ids(&pack);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1, before[0].1, "the same file");
    assert_ne!(after[0].2, before[0].2, "with new content");
    assert_eq!(
        after[0].2,
        shared::encode::hash_file(&dir.path("new/x.wav"))
            .unwrap()
            .to_string()
    );
    assert_eq!(tags(&pack, "x.wav"), ["feet"]);
}

#[test]
fn a_file_that_isnt_media_fails_the_whole_add() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("good.wav"), 220);
    fs::write(dir.path("bad.wav"), b"not really a wav").unwrap();
    let before = fs::read(&pack).unwrap();
    let error = dir.fails(&["add", "{}/pack.lwpack", "{}/good.wav", "{}/bad.wav"]);
    assert!(error.contains("bad.wav"), "{error}");
    assert!(error.contains("nothing was changed"), "{error}");
    assert_eq!(fs::read(&pack).unwrap(), before);

    let error = dir.fails(&["add", "{}/pack.lwpack", "{}/missing.wav"]);
    assert!(error.contains("missing.wav doesn't exist"), "{error}");
    // Nothing staged is left beside the pack.
    let left: Vec<_> = fs::read_dir(dir.tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".lw-add-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

mod planning_support {
    use super::super::add::Input;
    use pack_editor_core::pack::MediaFile;
    use shared::encode::FileInfo;
    use std::path::PathBuf;

    pub fn input(path: &str, content: &str) -> Input {
        let path = PathBuf::from(path);
        Input {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            hash: blake3::hash(content.as_bytes()),
            origin: None,
            path,
        }
    }

    pub fn existing(id: u64, name: &str, content: &str) -> MediaFile {
        MediaFile {
            id,
            file_info: FileInfo::Audio { duration: 1.0 },
            file_name: name.to_string(),
            hash: blake3::hash(content.as_bytes()).to_string(),
            tags: vec![],
            artists: vec![],
            source_url: None,
            size: 1,
            popup_eligible: false,
            explicit_only: false,
            audio_role: None,
        }
    }
}

mod planning {
    use super::super::add::{Action, Clash, plan};
    use super::planning_support::{existing, input};

    fn add(name: &str) -> Action {
        Action::Add {
            name: name.to_string(),
        }
    }

    #[test]
    fn renaming_skips_names_earlier_inputs_took() {
        let actions = plan(
            &[
                input("a/x.ogg", "1"),
                input("b/x (1).ogg", "2"),
                input("c/x.ogg", "3"),
            ],
            &[existing(1, "x.ogg", "0")],
            Clash::Rename,
        )
        .unwrap();
        assert_eq!(
            actions,
            [add("x (1).ogg"), add("x (2).ogg"), add("x (3).ogg")]
        );
    }

    #[test]
    fn two_inputs_cant_replace_one_file() {
        let error = plan(
            &[input("a/x.ogg", "1"), input("b/x.ogg", "2")],
            &[existing(1, "x.ogg", "0")],
            Clash::Replace,
        )
        .unwrap_err();
        assert!(error.to_string().contains("would both be x.ogg"), "{error}");
        let actions = plan(
            &[input("a/x.ogg", "1")],
            &[existing(7, "x.ogg", "0")],
            Clash::Replace,
        )
        .unwrap();
        assert_eq!(
            actions,
            [Action::Replace {
                id: 7,
                name: "x.ogg".into()
            }]
        );
    }
}

fn origin_of(dir: &Dir, pack: &str, name: &str) -> Option<String> {
    let json: Value = serde_json::from_str(&dir.ok(&["ls", pack, name, "--json"]).out).unwrap();
    json[0]["origin"].as_str().map(str::to_string)
}

fn id_of(path: &std::path::Path, name: &str) -> u64 {
    ids(path)
        .into_iter()
        .find(|(file, _, _)| file == name)
        .unwrap_or_else(|| panic!("no {name}"))
        .1
}

#[test]
fn add_records_where_a_folders_files_came_from() {
    let dir = Dir::new();
    empty_pack(&dir);
    wav(&dir.path("loose.wav"), 220);
    wav(&dir.path("folder/sub/inner.wav"), 330);
    dir.ok(&["add", "{}/pack.lwpack", "{}/loose.wav", "{}/folder"]);
    assert_eq!(
        origin_of(&dir, "{}/pack.lwpack", "inner.wav").as_deref(),
        Some("sub/inner.wav")
    );
    assert_eq!(origin_of(&dir, "{}/pack.lwpack", "loose.wav"), None);
}

#[test]
fn sync_adds_replaces_and_removes_in_one_commit() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("media/a.wav"), 220);
    wav(&dir.path("media/b.wav"), 330);
    wav(&dir.path("media/sub/c.wav"), 440);
    let output = dir.ok(&["sync", "{}/pack.lwpack", "{}/media"]);
    assert_eq!(output.out, "added a.wav\nadded b.wav\nadded c.wav\n");
    assert_eq!(
        origin_of(&dir, "{}/pack.lwpack", "c.wav").as_deref(),
        Some("sub/c.wav")
    );

    // Nothing changed: nothing is committed.
    let seq = inspect(&pack).unwrap().header.seq;
    assert_eq!(
        dir.ok(&["sync", "{}/pack.lwpack", "{}/media"]).out,
        "already in sync\n"
    );
    assert_eq!(inspect(&pack).unwrap().header.seq, seq);

    dir.ok(&["tag", "add", "{}/pack.lwpack", "feet", "a.wav"]);
    let a = id_of(&pack, "a.wav");
    wav(&dir.path("media/a.wav"), 550);
    fs::remove_file(dir.path("media/b.wav")).unwrap();
    wav(&dir.path("media/d.wav"), 660);
    let seq = inspect(&pack).unwrap().header.seq;
    let output = dir.ok(&["sync", "{}/pack.lwpack", "{}/media"]);
    assert_eq!(output.out, "removed b.wav\nreplaced a.wav\nadded d.wav\n");
    assert_eq!(inspect(&pack).unwrap().header.seq, seq + 1);
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack"]),
        ["a.wav", "c.wav", "d.wav"]
    );
    // The replaced file is the same file, with its tag, and the new content.
    assert_eq!(id_of(&pack, "a.wav"), a);
    assert_eq!(tags(&pack, "a.wav"), ["feet"]);
    let hash = shared::encode::hash_file(&dir.path("media/a.wav")).unwrap();
    assert!(ids(&pack).iter().any(|(_, _, h)| *h == hash.to_string()));
}

#[test]
fn a_moved_file_keeps_its_tags() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("media/a.wav"), 220);
    dir.ok(&["sync", "{}/pack.lwpack", "{}/media"]);
    dir.ok(&["tag", "add", "{}/pack.lwpack", "feet", "a.wav"]);
    let a = id_of(&pack, "a.wav");
    fs::create_dir_all(dir.path("media/moved")).unwrap();
    fs::rename(dir.path("media/a.wav"), dir.path("media/moved/renamed.wav")).unwrap();

    let output = dir.ok(&["sync", "{}/pack.lwpack", "{}/media"]);
    assert_eq!(output.out, "a.wav is now from moved/renamed.wav\n");
    assert_eq!(id_of(&pack, "a.wav"), a);
    assert_eq!(tags(&pack, "a.wav"), ["feet"]);
    assert_eq!(
        origin_of(&dir, "{}/pack.lwpack", "a.wav").as_deref(),
        Some("moved/renamed.wav")
    );
}

#[test]
fn media_from_elsewhere_is_adopted_kept_removed_or_refused() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("media/in.wav"), 220);
    wav(&dir.path("loose/in-folder.wav"), 220);
    fs::copy(dir.path("media/in.wav"), dir.path("loose/in-folder.wav")).unwrap();
    wav(&dir.path("loose/elsewhere.wav"), 330);
    // Added by name, so from no folder.
    dir.ok(&[
        "add",
        "{}/pack.lwpack",
        "{}/loose/in-folder.wav",
        "{}/loose/elsewhere.wav",
    ]);
    let before = fs::read(&pack).unwrap();

    let error = dir.fails(&["sync", "{}/pack.lwpack", "{}/media"]);
    assert!(error.contains("\n  elsewhere.wav\n"), "{error}");
    assert!(!error.contains("in-folder.wav"), "{error}");
    assert_eq!(fs::read(&pack).unwrap(), before);

    let output = dir.ok(&["sync", "{}/pack.lwpack", "{}/media", "--keep-others"]);
    assert_eq!(output.out, "in-folder.wav is now from in.wav\n");
    assert_eq!(
        names(&dir, &["ls", "{}/pack.lwpack"]),
        ["elsewhere.wav", "in-folder.wav"]
    );

    let output = dir.ok(&["sync", "{}/pack.lwpack", "{}/media", "--exact"]);
    assert_eq!(output.out, "removed elsewhere.wav\n");
    assert_eq!(names(&dir, &["ls", "{}/pack.lwpack"]), ["in-folder.wav"]);
}

#[test]
fn a_new_files_name_clash_is_refused_unless_renamed() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    wav(&dir.path("loose/x.wav"), 220);
    dir.ok(&["add", "{}/pack.lwpack", "{}/loose/x.wav"]);
    wav(&dir.path("media/x.wav"), 330);
    let before = fs::read(&pack).unwrap();

    let error = dir.fails(&["sync", "{}/pack.lwpack", "{}/media", "--keep-others"]);
    assert!(
        error.contains("the pack has a different file named x.wav"),
        "{error}"
    );
    assert_eq!(fs::read(&pack).unwrap(), before);

    let output = dir.ok(&[
        "sync",
        "{}/pack.lwpack",
        "{}/media",
        "--keep-others",
        "--rename",
    ]);
    assert_eq!(output.out, "added x (1).wav (from x.wav)\n");

    let json: Value = serde_json::from_str(
        &dir.ok(&[
            "sync",
            "{}/pack.lwpack",
            "{}/media",
            "--keep-others",
            "--json",
        ])
        .out,
    )
    .unwrap();
    assert_eq!(json[0]["result"], "unchanged");
    assert_eq!(json[0]["name"], "x (1).wav");
}

mod sync_planning {
    use std::collections::HashMap;

    use super::super::{
        add::Input,
        sync::{Others, Plan, Step, plan},
    };
    use super::planning_support::{existing, input};

    fn origins(pairs: &[(u64, &str)]) -> HashMap<u64, String> {
        pairs.iter().map(|(id, o)| (*id, o.to_string())).collect()
    }

    fn with_origin(path: &str, content: &str) -> Input {
        Input {
            origin: Some(path.to_string()),
            ..input(path, content)
        }
    }

    /// Two files that swapped content: each follows its content (and so its tags).
    #[test]
    fn swapped_files_follow_their_content() {
        let plan = plan(
            &[with_origin("a.ogg", "2"), with_origin("b.ogg", "1")],
            &[existing(1, "a.ogg", "1"), existing(2, "b.ogg", "2")],
            &origins(&[(1, "a.ogg"), (2, "b.ogg")]),
            Others::Refuse,
            false,
        )
        .unwrap();
        assert_eq!(
            plan,
            Plan {
                steps: vec![
                    Step::Adopt {
                        id: 2,
                        name: "b.ogg".into()
                    },
                    Step::Adopt {
                        id: 1,
                        name: "a.ogg".into()
                    },
                ],
                removed: vec![],
            }
        );
    }

    /// A file got the content another one had, and that one got new content: the first is
    /// added afresh once the second has been replaced.
    #[test]
    fn content_a_replacement_frees_can_be_added() {
        let plan = plan(
            &[with_origin("a.ogg", "new"), with_origin("b.ogg", "a-old")],
            &[existing(1, "a.ogg", "a-old"), existing(2, "b.ogg", "b-old")],
            &origins(&[(1, "a.ogg"), (2, "b.ogg")]),
            Others::Refuse,
            true,
        )
        .unwrap();
        assert_eq!(
            plan.steps,
            [
                Step::Replace {
                    id: 1,
                    name: "a.ogg".into()
                },
                Step::Add {
                    name: "b.ogg".into()
                },
            ]
        );
        assert_eq!(plan.removed, [(2, "b.ogg".to_string())]);
    }

    #[test]
    fn the_same_content_twice_in_the_folder_is_added_once() {
        let plan = plan(
            &[with_origin("a.ogg", "1"), with_origin("copy/a.ogg", "1")],
            &[],
            &HashMap::new(),
            Others::Refuse,
            false,
        )
        .unwrap();
        assert_eq!(
            plan.steps,
            [
                Step::Add {
                    name: "a.ogg".into()
                },
                Step::Skip {
                    existing: "a.ogg".into()
                },
            ]
        );
    }
}

/// A `width`×`height` PPM at `path`, a picture ffmpeg reads without anything to encode it.
fn ppm(path: &std::path::Path, width: u32, height: u32) {
    let mut bytes = format!("P6\n{width} {height}\n255\n").into_bytes();
    for i in 0..width * height {
        bytes.extend_from_slice(&[(i * 7) as u8, (i * 13) as u8, 200]);
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn icon_sets_crops_and_clears_the_icon() {
    let dir = Dir::new();
    let pack = empty_pack(&dir);
    ppm(&dir.path("wide.ppm"), 90, 60);
    assert!(
        dir.ok(&["info", "{}/pack.lwpack"])
            .out
            .contains("icon:        none")
    );

    let output = dir.ok(&["icon", "{}/pack.lwpack", "{}/wide.ppm"]);
    assert_eq!(output.out, "set the icon\n");
    let icon = shared::pack::read_icon_at(&pack).unwrap().expect("an icon");
    assert!(shared::pack::is_webp(&icon));
    assert!(
        !dir.ok(&["info", "{}/pack.lwpack"])
            .out
            .contains("icon:        none")
    );

    dir.ok(&[
        "icon",
        "{}/pack.lwpack",
        "{}/wide.ppm",
        "--crop",
        "50,10,40",
    ]);
    assert_ne!(shared::pack::read_icon_at(&pack).unwrap().unwrap(), icon);
    let error = dir.fails(&["icon", "{}/pack.lwpack", "{}/wide.ppm", "--crop", "60,0,40"]);
    assert!(error.contains("doesn't fit"), "{error}");
    let error = dir.fails(&["icon", "{}/pack.lwpack", "{}/wide.ppm", "--crop", "1,2"]);
    assert!(error.contains("X,Y,SIZE"), "{error}");

    // Kept through edits that don't touch it.
    dir.ok(&["set", "{}/pack.lwpack", "--title", "Renamed"]);
    assert!(shared::pack::read_icon_at(&pack).unwrap().is_some());

    assert_eq!(
        dir.ok(&["icon", "{}/pack.lwpack", "--clear"]).out,
        "removed the icon\n"
    );
    assert_eq!(shared::pack::read_icon_at(&pack).unwrap(), None);
    assert!(dir.fails(&["icon", "{}/pack.lwpack"]).contains("required"));
}
