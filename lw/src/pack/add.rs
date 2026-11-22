//! `lw pack add` (`design/lw-pack.md`, "Duplicates"): files and folders into a pack, encoded as
//! the editor encodes them, in one commit.
//!
//! In three passes, so nothing is encoded for a command that's going to be refused, and nothing
//! is appended for one that fails part-way: every input is hashed and its name checked against
//! the pack (and the other inputs), then the ones to add are encoded, and only once every encode
//! has succeeded do they go into the pack.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread::available_parallelism,
};

use anyhow::{Result, anyhow, bail};
use clap::Args;
use pack_editor_core::{
    encode::{explore_folder, is_junk_path},
    pack::{MediaFile, next_candidate_name, ops, read_files},
};
use serde::Serialize;
use shared::encode::{EncodedFile, HardwareEncoder, encode_file, hash_file};

use super::{EditArgs, Env, note_unused, open};

#[derive(Args, Debug)]
pub struct AddArgs {
    /// The pack (.lwpack file)
    pack: PathBuf,
    /// Files and folders to add (a folder's media, all the way down)
    #[arg(required = true, value_name = "FILES")]
    inputs: Vec<PathBuf>,
    /// Tag every file added (repeat for more than one tag)
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Add a file with the name of a different one in the pack (or of another input) under a new
    /// name: `x (1).webp`
    #[arg(long, conflicts_with = "replace")]
    rename: bool,
    /// Replace the content of a file in the pack with the same name, keeping its tags, artists
    /// and everything that refers to it
    #[arg(long)]
    replace: bool,
    /// Print what happened to each input as JSON
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    edit: EditArgs,
}

/// What to do with a file whose name is taken by different content.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Clash {
    Refuse,
    Rename,
    Replace,
}

/// One file to add, as found on the command line or in a folder given there.
#[derive(Debug, Clone)]
pub(super) struct Input {
    pub path: PathBuf,
    /// Its path relative to the folder argument it was found in, `/`-separated (`media.origin`),
    /// or `None` for a file given itself.
    pub origin: Option<String>,
    /// The name it goes into the pack under, unless that clashes.
    pub name: String,
    pub hash: blake3::Hash,
}

/// What [`plan`] decided for one input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Action {
    Add {
        name: String,
    },
    Replace {
        id: u64,
        name: String,
    },
    /// The pack has this content already (or an input before this one does), as `existing`.
    Skip {
        existing: String,
    },
}

/// What happened to one input, as `--json` prints it.
#[derive(Serialize)]
struct Reported<'a> {
    input: String,
    #[serde(flatten)]
    action: ReportedAction<'a>,
}

#[derive(Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum ReportedAction<'a> {
    Added { name: &'a str },
    Replaced { name: &'a str },
    Skipped { existing: &'a str },
}

pub(super) fn add(env: &mut Env<'_>, args: AddArgs) -> Result<()> {
    let mut edit = open(env, &args.pack, args.edit)?;
    let tags: Vec<&str> = args.tags.iter().map(|tag| tag.trim()).collect();
    if tags.iter().any(|tag| tag.is_empty()) {
        bail!("a tag needs a name");
    }
    let paths = expand(&args.inputs)?;
    let inputs = hash_all(paths)?;
    let existing = read_files(edit.connection(), None)?;
    let clash = match (args.rename, args.replace) {
        (true, _) => Clash::Rename,
        (_, true) => Clash::Replace,
        _ => Clash::Refuse,
    };
    let actions = plan(&inputs, &existing, clash)?;

    let staging = tempfile::Builder::new()
        .prefix(".lw-add-")
        .tempdir_in(scratch(&args.pack))?;
    let to_encode: Vec<&Path> = inputs
        .iter()
        .zip(&actions)
        .filter(|(_, action)| !matches!(action, Action::Skip { .. }))
        .map(|(input, _)| input.path.as_path())
        .collect();
    let mut encoded = encode_all(env, &to_encode, staging.path())?.into_iter();

    let mut touched = Vec::new();
    for (input, action) in inputs.iter().zip(&actions) {
        match action {
            Action::Skip { .. } => {}
            Action::Add { name } => {
                let file = encoded.next().expect("one encode per input to add");
                touched.push(edit.add_encoded(
                    &file,
                    name,
                    &input.hash,
                    input.origin.as_deref(),
                )?);
            }
            Action::Replace { id, .. } => {
                let file = encoded.next().expect("one encode per input to add");
                edit.replace_with_encoded(*id, &file, &input.hash, None)?;
                touched.push(*id);
            }
        }
    }
    for tag in &tags {
        ops::add_tag_to_files(&edit.store(), &touched, tag)?;
    }
    let committed = smol::block_on(edit.commit())?;
    report(env, &inputs, &actions, args.json)?;
    note_unused(env, &committed)
}

/// Where `pack`'s encodes are staged: beside it, since a video's encode can be big.
pub(super) fn scratch(pack: &Path) -> &Path {
    pack.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The files the command line names: each file as given, and each folder's media, walked (its
/// junk, like `.DS_Store`, skipped), with its path in that folder. A path that doesn't exist is
/// an error.
pub(super) fn expand(inputs: &[PathBuf]) -> Result<Vec<(PathBuf, Option<String>)>> {
    let mut paths = Vec::new();
    for input in inputs {
        if input.is_dir() {
            paths.extend(
                walk(input)
                    .into_iter()
                    .map(|(path, origin)| (path, Some(origin))),
            );
        } else if input.is_file() {
            if !is_junk_path(input) {
                paths.push((input.clone(), None));
            }
        } else {
            bail!("{} doesn't exist", input.display());
        }
    }
    Ok(paths)
}

/// The media in `folder`, all the way down, each with its path relative to `folder`,
/// `/`-separated (`media.origin`), in that path's order.
pub(super) fn walk(folder: &Path) -> Vec<(PathBuf, String)> {
    let mut found: Vec<(PathBuf, String)> = explore_folder(folder)
        .into_iter()
        .filter_map(|path| {
            let relative = path.strip_prefix(folder).ok()?;
            let origin = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            Some((path, origin))
        })
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found
}

/// Hashes every file (the source's hash, which the pack keeps to know it has a file already),
/// on as many threads as there are cores.
pub(super) fn hash_all(paths: Vec<(PathBuf, Option<String>)>) -> Result<Vec<Input>> {
    let hashes = parallel(&paths, threads(), |(path, _)| {
        hash_file(path).map_err(|error| anyhow!("couldn't read {}: {error}", path.display()))
    });
    paths
        .into_iter()
        .zip(hashes)
        .map(|((path, origin), hash)| {
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            Ok(Input {
                hash: hash?,
                path,
                origin,
                name,
            })
        })
        .collect()
}

/// Decides what to do with each input, refusing the whole command (before anything is encoded)
/// if a name clashes and `clash` doesn't say what to do about it.
///
/// Content the pack has already is skipped, whatever its name: adding the same file twice is
/// harmless. A name the pack has for different content is refused, renamed or replaced, as is a
/// name two inputs share; two inputs can't both replace one file.
pub(super) fn plan(inputs: &[Input], existing: &[MediaFile], clash: Clash) -> Result<Vec<Action>> {
    let by_hash: HashMap<&str, &str> = existing
        .iter()
        .map(|file| (file.hash.as_str(), file.file_name.as_str()))
        .collect();
    let by_name: HashMap<&str, u64> = existing
        .iter()
        .map(|file| (file.file_name.as_str(), file.id))
        .collect();
    let mut taken: HashSet<String> = existing.iter().map(|file| file.file_name.clone()).collect();
    // What earlier inputs claimed: their content, and the names they're going in under.
    let mut adding: HashMap<String, String> = HashMap::new();
    let mut claimed: HashMap<String, &Path> = HashMap::new();
    let mut problems = Vec::new();
    let mut actions = Vec::new();

    for input in inputs {
        let hash = input.hash.to_string();
        if let Some(existing) = by_hash.get(hash.as_str()) {
            actions.push(Action::Skip {
                existing: existing.to_string(),
            });
            continue;
        }
        if let Some(name) = adding.get(&hash) {
            actions.push(Action::Skip {
                existing: name.clone(),
            });
            continue;
        }
        let earlier = claimed.get(&input.name).copied();
        let action = match (by_name.get(input.name.as_str()), earlier, clash) {
            (None, None, _) => Action::Add {
                name: input.name.clone(),
            },
            (_, Some(earlier), Clash::Refuse | Clash::Replace) => {
                problems.push(format!(
                    "{} and {} would both be {}",
                    earlier.display(),
                    input.path.display(),
                    input.name
                ));
                continue;
            }
            (Some(_), None, Clash::Refuse) => {
                problems.push(format!(
                    "{}: the pack has a different file named {}",
                    input.path.display(),
                    input.name
                ));
                continue;
            }
            (Some(&id), None, Clash::Replace) => Action::Replace {
                id,
                name: input.name.clone(),
            },
            (_, _, Clash::Rename) => {
                let mut name = next_candidate_name(&input.name);
                while taken.contains(&name) {
                    name = next_candidate_name(&name);
                }
                Action::Add { name }
            }
        };
        let name = match &action {
            Action::Add { name } | Action::Replace { name, .. } => name.clone(),
            Action::Skip { .. } => unreachable!(),
        };
        taken.insert(name.clone());
        claimed.insert(name.clone(), &input.path);
        adding.insert(hash, name);
        actions.push(action);
    }

    if !problems.is_empty() {
        bail!(
            "{}\nnothing was added: --rename adds them under new names, and --replace replaces the \
             pack's files of those names",
            problems.join("\n")
        );
    }
    Ok(actions)
}

/// Encodes `paths` into `staging`, a few at a time (each encode is multi-threaded itself), and
/// fails listing every file that couldn't be, if any couldn't.
pub(super) fn encode_all(
    env: &mut Env<'_>,
    paths: &[&Path],
    staging: &Path,
) -> Result<Vec<EncodedFile>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    // Finding the hardware encoder runs a test encode, so only when there's video to encode.
    let encoder = if paths.iter().any(|path| looks_like_video(path)) {
        HardwareEncoder::detect_and_test()
    } else {
        HardwareEncoder::SoftwareFallback
    };
    let total = paths.len();
    let done = AtomicUsize::new(0);
    let progress = env.progress;
    let show = |done: usize| {
        if progress {
            eprint!("\rencoding… {done}/{total}");
        }
    };
    show(0);
    let indexed: Vec<(usize, &Path)> = paths.iter().copied().enumerate().collect();
    let results = parallel(&indexed, encode_threads(), |(i, path)| {
        let output = staging.join(i.to_string());
        let result = encode_file(path, &output, encoder.clone());
        show(done.fetch_add(1, Ordering::SeqCst) + 1);
        result
    });
    if progress {
        eprint!("\r\x1b[2K");
    }

    let mut encoded = Vec::new();
    let mut failed = Vec::new();
    for (path, result) in paths.iter().zip(results) {
        match result {
            Ok(Some(file)) => encoded.push(file),
            Ok(None) => failed.push(format!("{}: not media lw can read", path.display())),
            Err(error) => failed.push(format!("{}: {error:#}", path.display())),
        }
    }
    if !failed.is_empty() {
        bail!("{}\nnothing was changed", failed.join("\n"));
    }
    Ok(encoded)
}

fn looks_like_video(path: &Path) -> bool {
    mime_guess::from_path(path)
        .iter()
        .any(|mime| mime.type_() == mime_guess::mime::VIDEO)
        || path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gif"))
}

fn report(env: &mut Env<'_>, inputs: &[Input], actions: &[Action], json: bool) -> Result<()> {
    if json {
        let reported: Vec<Reported> = inputs
            .iter()
            .zip(actions)
            .map(|(input, action)| Reported {
                input: input.path.display().to_string(),
                action: match action {
                    Action::Add { name } => ReportedAction::Added { name },
                    Action::Replace { name, .. } => ReportedAction::Replaced { name },
                    Action::Skip { existing } => ReportedAction::Skipped { existing },
                },
            })
            .collect();
        serde_json::to_writer_pretty(&mut env.out, &reported)?;
        writeln!(env.out)?;
        return Ok(());
    }
    for (input, action) in inputs.iter().zip(actions) {
        match action {
            Action::Add { name } if *name == input.name => writeln!(env.out, "added {name}")?,
            Action::Add { name } => {
                writeln!(env.out, "added {name} (from {})", input.path.display())?
            }
            Action::Replace { name, .. } => writeln!(env.out, "replaced {name}")?,
            Action::Skip { existing } => writeln!(
                env.out,
                "skipped {}: already in the pack as {existing}",
                input.path.display()
            )?,
        }
    }
    Ok(())
}

fn threads() -> usize {
    available_parallelism().map(|n| n.get()).unwrap_or(2)
}

/// As the editor's imports: a quarter of the cores, and at least two.
fn encode_threads() -> usize {
    (threads() / 4).max(2)
}

/// `work` on every item, on up to `threads` threads, with the results in order.
fn parallel<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..threads.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(item) = items.get(i) else { break };
                    let result = work(item);
                    results.lock().unwrap()[i] = Some(result);
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|result| result.expect("every item was worked on"))
        .collect()
}
