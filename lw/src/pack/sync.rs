//! `lw pack sync` (`design/lw-pack.md`, "`sync`"): makes a pack's media match a folder, in one
//! commit, going by each file's `media.origin` (its path in the folder it came from) and its
//! content. Media only: tags stay where they're set, and a file that's only changed keeps its
//! tags, artists and every reference to it.
//!
//! Like `add`, it decides everything before encoding anything, and changes the pack only once
//! every encode has succeeded.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use anyhow::{Result, bail};
use clap::Args;
use pack_editor_core::pack::{MediaFile, next_candidate_name, ops, read_files};
use serde::Serialize;

use super::add::{Input, encode_all, hash_all, scratch, walk};
use super::{EditArgs, Env, note_unused, open};

#[derive(Args, Debug)]
pub struct SyncArgs {
    /// The pack (.lwpack file)
    pack: PathBuf,
    /// The folder whose media the pack should have
    folder: PathBuf,
    /// Leave media that didn't come from a folder (added in the editor, say) and isn't in this
    /// one
    #[arg(long, conflicts_with = "exact")]
    keep_others: bool,
    /// Remove media that didn't come from a folder and isn't in this one, so the pack has exactly
    /// the folder's media
    #[arg(long)]
    exact: bool,
    /// Add a new file whose name the pack has for other content under a new name: `x (1).webp`
    #[arg(long)]
    rename: bool,
    /// Print what happened to each file as JSON
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    edit: EditArgs,
}

/// What to do with media that has no origin and whose content isn't in the folder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Others {
    Refuse,
    Keep,
    Remove,
}

/// What [`plan`] decided for one file in the folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Step {
    /// The pack has it, from here, as it is.
    Unchanged {
        id: u64,
        name: String,
    },
    /// The pack has it from here, with other content: the file gets this content.
    Replace {
        id: u64,
        name: String,
    },
    /// The pack has this content, from nowhere or from somewhere no longer in the folder: the
    /// file is now from here.
    Adopt {
        id: u64,
        name: String,
    },
    Add {
        name: String,
    },
    /// Another file in the folder has the same content, as `existing`.
    Skip {
        existing: String,
    },
}

/// What [`plan`] decided.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Plan {
    /// One per input.
    pub steps: Vec<Step>,
    /// Media the folder no longer has, with its name.
    pub removed: Vec<(u64, String)>,
}

impl Plan {
    fn changes_anything(&self) -> bool {
        !self.removed.is_empty()
            || self
                .steps
                .iter()
                .any(|step| !matches!(step, Step::Unchanged { .. } | Step::Skip { .. }))
    }
}

pub(super) fn sync(env: &mut Env<'_>, args: SyncArgs) -> Result<()> {
    if !args.folder.is_dir() {
        bail!("{} isn't a folder", args.folder.display());
    }
    let mut edit = open(env, &args.pack, args.edit)?;
    let paths = walk(&args.folder)
        .into_iter()
        .map(|(path, origin)| (path, Some(origin)))
        .collect();
    let inputs = hash_all(paths)?;
    let files = read_files(edit.connection(), None)?;
    let origins = ops::library::origins(edit.connection())?;
    let others = match (args.keep_others, args.exact) {
        (true, _) => Others::Keep,
        (_, true) => Others::Remove,
        _ => Others::Refuse,
    };
    let plan = plan(&inputs, &files, &origins, others, args.rename)?;

    if plan.changes_anything() {
        let staging = tempfile::Builder::new()
            .prefix(".lw-add-")
            .tempdir_in(scratch(&args.pack))?;
        let to_encode: Vec<&std::path::Path> = inputs
            .iter()
            .zip(&plan.steps)
            .filter(|(_, step)| matches!(step, Step::Replace { .. } | Step::Add { .. }))
            .map(|(input, _)| input.path.as_path())
            .collect();
        let mut encoded = encode_all(env, &to_encode, staging.path())?.into_iter();

        // Removals first, so the names and content they free can be taken; then replacements,
        // whose old content an addition may have.
        let removed: Vec<u64> = plan.removed.iter().map(|(id, _)| *id).collect();
        ops::library::remove_files(&edit.store(), &removed)?;
        let mut adopted = Vec::new();
        let mut added = Vec::new();
        for (input, step) in inputs.iter().zip(&plan.steps) {
            match step {
                Step::Replace { id, .. } => {
                    let file = encoded.next().expect("one encode per file to encode");
                    edit.replace_with_encoded(*id, &file, &input.hash, None)?;
                }
                Step::Add { name } => {
                    let file = encoded.next().expect("one encode per file to encode");
                    added.push((input, name, file));
                }
                Step::Adopt { id, .. } => adopted.push((*id, input.origin.as_deref())),
                Step::Unchanged { .. } | Step::Skip { .. } => {}
            }
        }
        ops::library::set_origins(&edit.store(), &adopted)?;
        for (input, name, file) in added {
            edit.add_encoded(&file, name, &input.hash, input.origin.as_deref())?;
        }
        let committed = smol::block_on(edit.commit())?;
        report(env, &inputs, &plan, args.json)?;
        note_unused(env, &committed)
    } else {
        // Nothing to commit: the edit is dropped, which leaves the pack as it was.
        report(env, &inputs, &plan, args.json)
    }
}

/// Decides what happens to each file in the folder and each file in the pack, refusing the whole
/// sync if media with no origin isn't in the folder (unless `others` says what to do with it), or
/// if a new file's name is taken and `rename` doesn't allow another.
///
/// In three passes. Files whose origin the pack has are matched to that file first: unchanged,
/// or replaced with the new content (unless another file in the pack has that content, which
/// the second pass sorts out instead). Then the rest go by content: a file in the pack with it
/// that nothing in the first pass claimed is adopted (it had no origin, or one the folder no
/// longer has: the file was moved), and content the pack doesn't have is added. Last, what
/// nothing claimed is removed, if it came from a folder, or is one of the others.
pub(super) fn plan(
    inputs: &[Input],
    files: &[MediaFile],
    origins: &HashMap<u64, String>,
    others: Others,
    rename: bool,
) -> Result<Plan> {
    let by_origin: HashMap<&str, &MediaFile> = files
        .iter()
        .filter_map(|file| Some((origins.get(&file.id)?.as_str(), file)))
        .collect();
    let by_hash: HashMap<&str, &MediaFile> = files
        .iter()
        .map(|file| (file.hash.as_str(), file))
        .collect();
    let mut steps: Vec<Option<Step>> = vec![None; inputs.len()];
    let mut claimed: HashSet<u64> = HashSet::new();
    // Files getting new content: their old content is free for an addition.
    let mut replaced: HashSet<u64> = HashSet::new();

    for (input, step) in inputs.iter().zip(&mut steps) {
        let Some(origin) = input.origin.as_deref() else {
            continue;
        };
        let Some(file) = by_origin.get(origin) else {
            continue;
        };
        let hash = input.hash.to_string();
        if file.hash == hash {
            *step = Some(Step::Unchanged {
                id: file.id,
                name: file.file_name.clone(),
            });
        } else if by_hash.contains_key(hash.as_str()) {
            // Another file in the pack has this content: the second pass adopts it or skips.
            continue;
        } else {
            replaced.insert(file.id);
            *step = Some(Step::Replace {
                id: file.id,
                name: file.file_name.clone(),
            });
        }
        claimed.insert(file.id);
    }

    let mut adding: HashMap<String, usize> = HashMap::new();
    for (i, input) in inputs.iter().enumerate() {
        if steps[i].is_some() {
            continue;
        }
        let hash = input.hash.to_string();
        if let Some(&earlier) = adding.get(&hash) {
            steps[i] = Some(Step::Skip {
                existing: name_of(&steps[earlier]),
            });
            continue;
        }
        steps[i] = Some(match by_hash.get(hash.as_str()) {
            Some(file) if !claimed.contains(&file.id) => {
                claimed.insert(file.id);
                Step::Adopt {
                    id: file.id,
                    name: file.file_name.clone(),
                }
            }
            Some(file) if !replaced.contains(&file.id) => Step::Skip {
                existing: file.file_name.clone(),
            },
            // The content of a file that's getting other content: free once it has.
            _ => {
                adding.insert(hash, i);
                Step::Add {
                    name: input.name.clone(),
                }
            }
        });
    }

    let mut removed = Vec::new();
    let mut strays = Vec::new();
    for file in files {
        if claimed.contains(&file.id) {
            continue;
        }
        match (origins.contains_key(&file.id), others) {
            (true, _) | (false, Others::Remove) => removed.push((file.id, file.file_name.clone())),
            (false, Others::Keep) => {}
            (false, Others::Refuse) => strays.push(file.file_name.as_str()),
        }
    }
    if !strays.is_empty() {
        bail!(
            "the pack has media that isn't in the folder and didn't come from one:\n  {}\n\
             nothing was changed: --keep-others leaves it, and --exact removes it",
            strays.join("\n  ")
        );
    }

    // New files' names: none may be one the pack keeps, or another new file's.
    let removed_ids: HashSet<u64> = removed.iter().map(|(id, _)| *id).collect();
    let mut taken: HashSet<String> = files
        .iter()
        .filter(|file| !removed_ids.contains(&file.id))
        .map(|file| file.file_name.clone())
        .collect();
    let mut problems = Vec::new();
    for (input, step) in inputs.iter().zip(&mut steps) {
        let Some(Step::Add { name }) = step else {
            continue;
        };
        if taken.contains(name.as_str()) {
            if !rename {
                problems.push(format!(
                    "{}: the pack has a different file named {name}",
                    input.path.display()
                ));
                continue;
            }
            while taken.contains(name.as_str()) {
                *name = next_candidate_name(name);
            }
        }
        taken.insert(name.clone());
    }
    if !problems.is_empty() {
        bail!(
            "{}\nnothing was changed: --rename adds them under new names",
            problems.join("\n")
        );
    }

    Ok(Plan {
        steps: steps
            .into_iter()
            .map(|step| step.expect("every input has a step"))
            .collect(),
        removed,
    })
}

fn name_of(step: &Option<Step>) -> String {
    match step {
        Some(Step::Add { name }) => name.clone(),
        _ => unreachable!("only an addition's content is matched against"),
    }
}

/// One file as `--json` prints it.
#[derive(Serialize)]
struct Reported<'a> {
    /// The file in the folder; `None` for one removed from the pack.
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<String>,
    result: &'static str,
    /// The file's name in the pack (for `skipped`, the file with the same content).
    name: &'a str,
}

fn report(env: &mut Env<'_>, inputs: &[Input], plan: &Plan, json: bool) -> Result<()> {
    if json {
        let mut reported: Vec<Reported> = inputs
            .iter()
            .zip(&plan.steps)
            .map(|(input, step)| {
                let (result, name) = match step {
                    Step::Unchanged { name, .. } => ("unchanged", name),
                    Step::Replace { name, .. } => ("replaced", name),
                    Step::Adopt { name, .. } => ("adopted", name),
                    Step::Add { name } => ("added", name),
                    Step::Skip { existing } => ("skipped", existing),
                };
                Reported {
                    input: Some(input.path.display().to_string()),
                    result,
                    name,
                }
            })
            .collect();
        reported.extend(plan.removed.iter().map(|(_, name)| Reported {
            input: None,
            result: "removed",
            name,
        }));
        serde_json::to_writer_pretty(&mut env.out, &reported)?;
        writeln!(env.out)?;
        return Ok(());
    }
    for (_, name) in &plan.removed {
        writeln!(env.out, "removed {name}")?;
    }
    for (input, step) in inputs.iter().zip(&plan.steps) {
        let origin = input.origin.as_deref().unwrap_or_default();
        match step {
            Step::Unchanged { .. } => {}
            Step::Replace { name, .. } => writeln!(env.out, "replaced {name}")?,
            Step::Adopt { name, .. } => writeln!(env.out, "{name} is now from {origin}")?,
            Step::Add { name } if *name == input.name => writeln!(env.out, "added {name}")?,
            Step::Add { name } => writeln!(env.out, "added {name} (from {origin})")?,
            Step::Skip { existing } => {
                writeln!(env.out, "skipped {origin}: the same as {existing}")?
            }
        }
    }
    if !plan.changes_anything() {
        writeln!(env.out, "already in sync")?;
    }
    Ok(())
}
