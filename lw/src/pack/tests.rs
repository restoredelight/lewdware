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
    let pack = dir.pack_with(&["a.ogg", "b.ogg", "c.mp3"], 100_000);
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
