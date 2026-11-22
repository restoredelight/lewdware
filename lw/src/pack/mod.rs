//! `lw pack`: editing a pack from the command line (`design/lw-pack.md`). Each invocation that
//! changes the pack is one commit, through `pack_editor_core::pack::PackEdit`; those that only
//! look read the committed pack, whatever has it open.

mod add;
mod sync;
mod targets;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, Subcommand};
use pack_editor_core::pack::{
    Committed, Compacted, EditOptions, MediaFile, PackEdit, Unused, inspect,
    ops::{self, lifecycle::MetadataField},
    read_files,
};
use serde::Serialize;
use shared::{
    encode::{FileInfo, IconCrop},
    pack::Metadata,
    user_config,
};

pub use targets::Selectors;

#[derive(Subcommand, Debug)]
pub enum PackCommand {
    /// Create an empty pack
    New {
        /// The pack (.lwpack file)
        pack: PathBuf,
        /// What players see it as. Defaults to the file's name.
        #[arg(long)]
        title: Option<String>,
        /// Who made it. Defaults to the author you last gave.
        #[arg(long)]
        author: Option<String>,
        /// The pack's name, which players' settings and saved progress follow. Defaults to one
        /// made from the author and title.
        #[arg(long)]
        name: Option<String>,
    },
    /// Show a pack's title, name, author, version and size
    Info {
        /// The pack (.lwpack file)
        pack: PathBuf,
    },
    /// List a pack's media, by name (all of it, unless names or --tagged say otherwise)
    Ls {
        /// The pack (.lwpack file)
        pack: PathBuf,
        #[command(flatten)]
        select: Selectors,
        /// Print each file's details as JSON
        #[arg(long)]
        json: bool,
    },
    /// Add files, and folders' media, to a pack. Content the pack has already is skipped.
    Add(add::AddArgs),
    /// Make a pack's media match a folder's: add what's new, update what changed, and remove
    /// what's gone. Tags stay where they're set.
    Sync(sync::SyncArgs),
    /// Remove media from a pack
    Rm {
        /// The pack (.lwpack file)
        pack: PathBuf,
        #[command(flatten)]
        select: Selectors,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Add, remove, rename, merge or delete tags
    Tag {
        #[command(subcommand)]
        command: LabelCommand,
    },
    /// Add, remove, rename, merge or delete artists
    Artist {
        #[command(subcommand)]
        command: LabelCommand,
    },
    /// Change a pack's title, name, author, description or version (an empty value clears an
    /// optional one)
    Set {
        /// The pack (.lwpack file)
        pack: PathBuf,
        #[arg(long)]
        title: Option<String>,
        /// Players' settings and saved progress follow the name: changing it starts them fresh.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        version: Option<String>,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Set a pack's icon from a still image, or remove it. The icon is a
    /// square: without --crop, the middle of the image.
    Icon {
        /// The pack (.lwpack file)
        pack: PathBuf,
        /// The image to make the icon from
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        image: Option<PathBuf>,
        /// The square to use, in the image's pixels: its left edge, top edge and size
        #[arg(long, value_name = "X,Y,SIZE", value_parser = parse_crop)]
        crop: Option<IconCrop>,
        /// Remove the pack's icon
        #[arg(long)]
        clear: bool,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Write a copy of a pack, without its unused space. The copy keeps the pack's name: to start
    /// a separate pack from it, `lw pack set --name` the copy.
    Copy {
        /// The pack (.lwpack file)
        pack: PathBuf,
        /// Where to write the copy
        to: PathBuf,
    },
    /// Rewrite a pack without its unused space
    Compact {
        /// The pack (.lwpack file)
        pack: PathBuf,
        #[command(flatten)]
        edit: EditArgs,
    },
}

#[derive(Subcommand, Debug)]
pub enum LabelCommand {
    /// Add it to media
    Add {
        /// The pack (.lwpack file)
        pack: PathBuf,
        /// The tag or artist
        label: String,
        #[command(flatten)]
        select: Selectors,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Take it off media
    Remove {
        /// The pack (.lwpack file)
        pack: PathBuf,
        /// The tag or artist
        label: String,
        #[command(flatten)]
        select: Selectors,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Rename it (to a name not in use: merge into one that is)
    Rename {
        /// The pack (.lwpack file)
        pack: PathBuf,
        from: String,
        to: String,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Move everything with FROM to TO, and delete FROM
    Merge {
        /// The pack (.lwpack file)
        pack: PathBuf,
        from: String,
        to: String,
        #[command(flatten)]
        edit: EditArgs,
    },
    /// Delete it, taking it off every file
    Delete {
        /// The pack (.lwpack file)
        pack: PathBuf,
        /// The tag or artist
        label: String,
        #[command(flatten)]
        edit: EditArgs,
    },
}

/// What every command that changes a pack takes.
#[derive(Args, Debug, Default, Clone, Copy)]
pub struct EditArgs {
    /// Throw away changes the pack editor has to this pack and hasn't saved, rather than refuse
    #[arg(long)]
    pub discard_draft: bool,
}

/// Where a command runs: the editor's data directory (for its drafts), and where it prints.
pub(crate) struct Env<'a> {
    pub data_dir: PathBuf,
    /// What the command answers with: listings, and what it did.
    pub out: &'a mut dyn Write,
    /// Notes beside that: unused space, a name change's effect, progress.
    pub err: &'a mut dyn Write,
    /// Whether `err` is a terminal, so progress is worth drawing.
    pub progress: bool,
    /// Whether to default the author to the remembered one, and remember the one given
    /// (`shared::user_config`). Off in tests, which mustn't touch the user's config.
    pub authoring: bool,
}

impl Env<'_> {
    fn default_author(&self) -> Option<String> {
        self.authoring.then(user_config::default_author).flatten()
    }

    /// As `lw mode new` and the editor do: the author given last is the default next time.
    fn remember_author(&mut self, author: &str) -> Result<()> {
        if self.authoring
            && let Err(error) = user_config::set_default_author(author)
        {
            writeln!(self.err, "couldn't remember the author: {error:#}")?;
        }
        Ok(())
    }
}

pub fn handle_pack_command(command: PackCommand) -> Result<()> {
    // Encodes run in a child copy of `lw` (`lw --encode-worker`, served in `crate::run`), so a
    // file that crashes a decoder fails its encode rather than the command. Images go through the
    // avifenc sidecar, which `crate::run` has already found (for the workers too).
    if let Ok(exe) = std::env::current_exe() {
        shared::encode::use_encode_worker(exe);
    }
    let data_dir = dirs::data_dir().ok_or_else(|| anyhow!("couldn't find the data directory"))?;
    let (mut out, mut err) = (io::stdout().lock(), io::stderr());
    let progress = err.is_terminal();
    run(
        command,
        &mut Env {
            data_dir,
            out: &mut out,
            err: &mut err,
            progress,
            authoring: true,
        },
    )
}

pub(crate) fn run(command: PackCommand, env: &mut Env<'_>) -> Result<()> {
    match command {
        PackCommand::New {
            pack,
            title,
            author,
            name,
        } => new(env, &pack, title, author, name),
        PackCommand::Info { pack } => info(env, &pack),
        PackCommand::Ls { pack, select, json } => ls(env, &pack, &select, json),
        PackCommand::Add(args) => add::add(env, args),
        PackCommand::Sync(args) => sync::sync(env, args),
        PackCommand::Rm { pack, select, edit } => edit_pack(env, &pack, edit, |edit, env| {
            let files = read_files(edit.connection(), None)?;
            let selected = select.select(&files, false)?;
            let ids: Vec<u64> = selected.iter().map(|file| file.id).collect();
            ops::library::remove_files(&edit.store(), &ids)?;
            writeln!(env.out, "removed {}", count(ids.len(), "file"))?;
            Ok(())
        }),
        PackCommand::Tag { command } => label(env, Label::Tag, command),
        PackCommand::Artist { command } => label(env, Label::Artist, command),
        PackCommand::Set {
            pack,
            title,
            name,
            author,
            description,
            version,
            edit,
        } => set(
            env,
            &pack,
            edit,
            [
                title.map(MetadataField::Title),
                name.map(MetadataField::Name),
                author.map(|value| MetadataField::Creator(Some(value))),
                description.map(|value| MetadataField::Description(Some(value))),
                version.map(|value| MetadataField::Version(Some(value))),
            ],
        ),
        PackCommand::Icon {
            pack,
            image,
            crop,
            clear: _,
            edit,
        } => icon(env, &pack, image.as_deref(), crop, edit),
        PackCommand::Copy { pack, to } => copy(env, &pack, &to),
        PackCommand::Compact { pack, edit } => compact(env, &pack, edit),
    }
}

/// Opens `pack`, runs `change` on it, and commits what it did, then says how much of the pack is
/// unused if that's worth compacting. An error anywhere leaves the pack as it was.
fn edit_pack(
    env: &mut Env<'_>,
    pack: &Path,
    args: EditArgs,
    change: impl FnOnce(&PackEdit, &mut Env<'_>) -> Result<()>,
) -> Result<()> {
    let edit = open(env, pack, args)?;
    change(&edit, env)?;
    let committed = smol::block_on(edit.commit())?;
    note_unused(env, &committed)
}

fn open(env: &Env<'_>, pack: &Path, args: EditArgs) -> Result<PackEdit> {
    PackEdit::open(
        pack,
        &env.data_dir,
        EditOptions {
            discard_draft: args.discard_draft,
        },
    )
    .with_context(|| format!("couldn't open {}", pack.display()))
}

/// The least unused space [`note_unused`] mentions.
const NOTE_UNUSED_BYTES: u64 = 1 << 20;

/// `design/pack-storage.md`'s note, once garbage passes the threshold the editor compacts at on
/// close. `lw` never compacts on its own.
///
/// Not for less than [`NOTE_UNUSED_BYTES`]: a new pack's first index is a few hundred KB, which
/// its first `add` leaves behind, and a note about that on every new pack would be noise.
fn note_unused(env: &mut Env<'_>, committed: &Committed) -> Result<()> {
    if committed.unused.worth_compacting && committed.unused.bytes >= NOTE_UNUSED_BYTES {
        writeln!(
            env.err,
            "{} unused; `lw pack compact` removes it",
            size(committed.unused.bytes)
        )?;
    }
    Ok(())
}

fn new(
    env: &mut Env<'_>,
    pack: &Path,
    title: Option<String>,
    author: Option<String>,
    name: Option<String>,
) -> Result<()> {
    let title = match title {
        Some(title) => title,
        None => pack
            .file_stem()
            .map(|stem| stem.to_string_lossy().trim().to_string())
            .filter(|stem| !stem.is_empty())
            .ok_or_else(|| anyhow!("give the pack a title with --title"))?,
    };
    let title = title.trim().to_string();
    if title.is_empty() {
        bail!("the pack needs a title");
    }
    let creator = match author {
        Some(author) => Some(author.trim().to_string()).filter(|author| !author.is_empty()),
        None => env.default_author(),
    };
    let name = name
        .map(|name| ops::lifecycle::validate_pack_name(name.trim()))
        .transpose()?;
    let edit = PackEdit::create(
        pack,
        &env.data_dir,
        &Metadata {
            name,
            title,
            creator: creator.clone(),
            ..Metadata::default()
        },
    )?;
    smol::block_on(edit.commit())?;
    if let Some(author) = &creator {
        env.remember_author(author)?;
    }
    let metadata = Metadata::read(&inspect(pack)?.index)?;
    writeln!(
        env.out,
        "created {} ({})",
        pack.display(),
        metadata
            .name
            .map(|name| name.to_string())
            .unwrap_or_default()
    )?;
    Ok(())
}

fn info(env: &mut Env<'_>, pack: &Path) -> Result<()> {
    let inspected = inspect(pack)?;
    let metadata = Metadata::read(&inspected.index)?;
    let files = read_files(&inspected.index, None)?;
    let (mut images, mut videos, mut audio) = (0, 0, 0);
    for file in &files {
        match file.file_info {
            FileInfo::Image { .. } => images += 1,
            FileInfo::Video { .. } => videos += 1,
            FileInfo::Audio { .. } => audio += 1,
        }
    }
    let out = &mut env.out;
    writeln!(out, "title:       {}", metadata.title)?;
    if let Some(name) = &metadata.name {
        writeln!(out, "name:        {name}")?;
    }
    if let Some(creator) = &metadata.creator {
        writeln!(out, "author:      {creator}")?;
    }
    if let Some(version) = &metadata.version {
        writeln!(out, "version:     {version}")?;
    }
    if let Some(description) = &metadata.description {
        writeln!(out, "description: {description}")?;
    }
    writeln!(
        out,
        "media:       {} ({}, {}, {audio} audio)",
        count(files.len(), "file"),
        count(images, "image"),
        count(videos, "video"),
    )?;
    let icon = shared::pack::read_icon_at(pack)?;
    writeln!(
        out,
        "icon:        {}",
        icon.map_or_else(|| "none".to_string(), |icon| size(icon.len() as u64))
    )?;
    writeln!(
        out,
        "size:        {}{}",
        size(inspected.size),
        unused_suffix(&inspected.unused)
    )?;
    Ok(())
}

/// `--crop`'s `X,Y,SIZE`.
fn parse_crop(value: &str) -> Result<IconCrop, String> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    let [x, y, size] = parts[..] else {
        return Err("expected X,Y,SIZE".into());
    };
    let number = |part: &str| {
        part.parse::<u32>()
            .map_err(|_| format!("{part:?} isn't a whole number of pixels"))
    };
    let crop = IconCrop {
        x: number(x)?,
        y: number(y)?,
        size: number(size)?,
    };
    if crop.size == 0 {
        return Err("the size can't be 0".into());
    }
    Ok(crop)
}

/// `lw pack icon`: renders `image` (`None`: `--clear`) as the pack's icon and commits it.
fn icon(
    env: &mut Env<'_>,
    pack: &Path,
    image: Option<&Path>,
    crop: Option<IconCrop>,
    args: EditArgs,
) -> Result<()> {
    let icon = image
        .map(|image| {
            if let (Some(crop), Ok((width, height))) = (crop, shared::encode::picture_size(image))
                && (crop.x + crop.size > width || crop.y + crop.size > height)
            {
                bail!(
                    "the crop doesn't fit in {} ({width}×{height})",
                    image.display()
                );
            }
            shared::encode::icon_webp(image, crop)
                .with_context(|| format!("couldn't make an icon from {}", image.display()))
        })
        .transpose()?;
    let setting = icon.is_some();
    edit_pack(env, pack, args, |edit, env| {
        let changed = ops::lifecycle::set_metadata(&edit.store(), MetadataField::Icon(icon))?;
        let what = match (setting, changed) {
            (true, _) => "set the icon",
            (false, true) => "removed the icon",
            (false, false) => "the pack has no icon",
        };
        writeln!(env.out, "{what}")?;
        Ok(())
    })
}

fn unused_suffix(unused: &Unused) -> String {
    match unused.bytes {
        0 => String::new(),
        bytes => format!(" ({} unused)", size(bytes)),
    }
}

/// One file as `ls --json` prints it.
#[derive(Serialize)]
struct Listed<'a> {
    name: &'a str,
    #[serde(flatten)]
    info: &'a FileInfo,
    size: u64,
    tags: Vec<&'a str>,
    artists: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    source_url: Option<&'a str>,
    /// Where it came from, for `sync`: its path in the folder it was added from.
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<&'a str>,
}

impl<'a> Listed<'a> {
    fn new(file: &'a MediaFile, origins: &'a HashMap<u64, String>) -> Self {
        Self {
            name: &file.file_name,
            info: &file.file_info,
            size: file.size,
            // The editor's own tags (`__lewdware-…`) are how it marks scenery and the like, not
            // the author's.
            tags: file
                .tags
                .iter()
                .map(String::as_str)
                .filter(|tag| !shared::tags::is_managed(tag))
                .collect(),
            artists: &file.artists,
            source_url: file.source_url.as_deref(),
            origin: origins.get(&file.id).map(String::as_str),
        }
    }
}

fn ls(env: &mut Env<'_>, pack: &Path, select: &Selectors, json: bool) -> Result<()> {
    let inspected = inspect(pack)?;
    let mut files = read_files(&inspected.index, None)?;
    files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    let selected = select.select(&files, true)?;
    if json {
        let origins = ops::library::origins(&inspected.index)?;
        let listed: Vec<Listed> = selected
            .into_iter()
            .map(|file| Listed::new(file, &origins))
            .collect();
        serde_json::to_writer_pretty(&mut env.out, &listed)?;
        writeln!(env.out)?;
    } else {
        for file in selected {
            writeln!(env.out, "{}", file.file_name)?;
        }
    }
    Ok(())
}

/// Tags or artists, which `lw pack` edits the same way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Label {
    Tag,
    Artist,
}

impl Label {
    fn noun(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::Artist => "artist",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Tag => "tags",
            Self::Artist => "artists",
        }
    }

    fn exists(self, edit: &PackEdit, name: &str) -> Result<bool> {
        Ok(edit.connection().query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE name = ?)",
                self.table()
            ),
            [name],
            |row| row.get(0),
        )?)
    }

    /// Fails if the pack has no such label: renaming, merging or deleting one that isn't there
    /// is most likely a typo.
    fn require(self, edit: &PackEdit, name: &str) -> Result<()> {
        if !self.exists(edit, name)? {
            bail!("no {} named {name}", self.noun());
        }
        Ok(())
    }

    fn of(self, file: &MediaFile) -> &[String] {
        match self {
            Self::Tag => &file.tags,
            Self::Artist => &file.artists,
        }
    }
}

fn label(env: &mut Env<'_>, label: Label, command: LabelCommand) -> Result<()> {
    let noun = label.noun();
    match command {
        LabelCommand::Add {
            pack,
            label: name,
            select,
            edit,
        } => edit_pack(env, &pack, edit, |edit, env| {
            let name = name.trim();
            if name.is_empty() {
                bail!("the {noun} needs a name");
            }
            let files = read_files(edit.connection(), None)?;
            let selected = select.select(&files, false)?;
            let ids: Vec<u64> = selected
                .iter()
                .filter(|file| !label.of(file).iter().any(|has| has == name))
                .map(|file| file.id)
                .collect();
            let store = edit.store();
            match label {
                Label::Tag => ops::add_tag_to_files(&store, &ids, name)?,
                Label::Artist => ops::add_artist_to_files(&store, &ids, name)?,
            }
            writeln!(
                env.out,
                "added {noun} {name} to {}",
                count(ids.len(), "file")
            )?;
            Ok(())
        }),
        LabelCommand::Remove {
            pack,
            label: name,
            select,
            edit,
        } => edit_pack(env, &pack, edit, |edit, env| {
            label.require(edit, &name)?;
            let files = read_files(edit.connection(), None)?;
            let selected = select.select(&files, false)?;
            let ids: Vec<u64> = selected
                .iter()
                .filter(|file| label.of(file).contains(&name))
                .map(|file| file.id)
                .collect();
            let store = edit.store();
            match label {
                Label::Tag => ops::remove_tag_from_files(&store, &ids, &name)?,
                Label::Artist => ops::remove_artist_from_files(&store, &ids, &name)?,
            }
            writeln!(
                env.out,
                "removed {noun} {name} from {}",
                count(ids.len(), "file")
            )?;
            Ok(())
        }),
        LabelCommand::Rename {
            pack,
            from,
            to,
            edit,
        } => edit_pack(env, &pack, edit, |edit, env| {
            label.require(edit, &from)?;
            let to = to.trim();
            if to.is_empty() {
                bail!("the {noun} needs a name");
            }
            let store = edit.store();
            match label {
                Label::Tag => ops::rename_tag(&store, &from, to)?,
                Label::Artist => ops::rename_artist(&store, &from, to)?,
            }
            writeln!(env.out, "renamed {noun} {from} to {to}")?;
            Ok(())
        }),
        LabelCommand::Merge {
            pack,
            from,
            to,
            edit,
        } => edit_pack(env, &pack, edit, |edit, env| {
            label.require(edit, &from)?;
            let to = to.trim();
            if to.is_empty() {
                bail!("the {noun} needs a name");
            }
            if from == to {
                bail!("can't merge a {noun} into itself");
            }
            let store = edit.store();
            match label {
                Label::Tag => ops::merge_tag(&store, &from, to)?,
                Label::Artist => ops::merge_artist(&store, &from, to)?,
            }
            writeln!(env.out, "merged {noun} {from} into {to}")?;
            Ok(())
        }),
        LabelCommand::Delete {
            pack,
            label: name,
            edit,
        } => edit_pack(env, &pack, edit, |edit, env| {
            label.require(edit, &name)?;
            let store = edit.store();
            match label {
                Label::Tag => ops::delete_tag(&store, &name)?,
                Label::Artist => ops::delete_artist(&store, &name)?,
            }
            writeln!(env.out, "deleted {noun} {name}")?;
            Ok(())
        }),
    }
}

fn set(
    env: &mut Env<'_>,
    pack: &Path,
    args: EditArgs,
    fields: [Option<MetadataField>; 5],
) -> Result<()> {
    let author = fields.iter().find_map(|field| match field {
        Some(MetadataField::Creator(Some(author))) => Some(author.clone()),
        _ => None,
    });
    let fields: Vec<MetadataField> = fields.into_iter().flatten().collect();
    if fields.is_empty() {
        bail!("give at least one of --title, --name, --author, --description or --version");
    }
    edit_pack(env, pack, args, |edit, env| {
        let before = Metadata::read(edit.connection())?;
        let mut changed = false;
        for field in fields {
            changed |= ops::lifecycle::set_metadata(&edit.store(), field)?;
        }
        let after = Metadata::read(edit.connection())?;
        if before.name.is_some() && after.name != before.name {
            writeln!(
                env.err,
                "players' settings and saved progress follow the pack's name, so they start \
                 fresh under {}",
                after
                    .name
                    .as_ref()
                    .map(|name| name.as_str())
                    .unwrap_or_default()
            )?;
        }
        writeln!(env.out, "{}", if changed { "updated" } else { "unchanged" })?;
        Ok(())
    })?;
    if let Some(author) = author {
        env.remember_author(&author)?;
    }
    Ok(())
}

fn copy(env: &mut Env<'_>, pack: &Path, to: &Path) -> Result<()> {
    let progress = Progress::new(env.progress, "copying");
    PackEdit::copy(pack, &env.data_dir, to, |done, total| {
        progress.show(done, total)
    })?;
    progress.finish();
    writeln!(env.out, "copied to {}", to.display())?;
    Ok(())
}

fn compact(env: &mut Env<'_>, pack: &Path, args: EditArgs) -> Result<()> {
    let edit = open(env, pack, args)?;
    let before = std::fs::metadata(pack)?.len();
    let progress = Progress::new(env.progress, "compacting");
    let compacted = {
        let progress = progress.clone();
        smol::block_on(edit.compact(move |done, total| progress.show(done, total)))?
    };
    progress.finish();
    match compacted {
        Compacted::Done => {
            let after = std::fs::metadata(pack)?.len();
            writeln!(env.out, "compacted: {} to {}", size(before), size(after))?;
        }
        Compacted::NotNeeded => writeln!(env.out, "nothing to compact")?,
        Compacted::Cancelled => bail!("the compaction was cancelled"),
    }
    Ok(())
}

/// A percentage redrawn on stderr, when that's a terminal.
#[derive(Clone)]
struct Progress {
    shown: Option<&'static str>,
}

impl Progress {
    fn new(terminal: bool, doing: &'static str) -> Self {
        Self {
            shown: terminal.then_some(doing),
        }
    }

    fn show(&self, done: u64, total: u64) {
        if let Some(doing) = self.shown {
            let percent = (done * 100).checked_div(total).unwrap_or(100);
            eprint!("\r{doing}… {percent}%");
        }
    }

    fn finish(&self) {
        if self.shown.is_some() {
            eprint!("\r\x1b[2K");
        }
    }
}

fn count(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    }
}

/// Bytes as people read them: `312 MB`.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} bytes"),
        _ if value < 10.0 => format!("{value:.1} {}", UNITS[unit]),
        _ => format!("{value:.0} {}", UNITS[unit]),
    }
}
