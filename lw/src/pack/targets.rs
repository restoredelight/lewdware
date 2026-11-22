//! Which media a command acts on (`design/lw-pack.md`, "Targets"): pack file names, exact or as
//! globs, narrowed or widened by `--tagged` and `--all`.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use clap::Args;
use globset::{GlobBuilder, GlobMatcher};
use pack_editor_core::pack::MediaFile;

/// How a command picks the media it acts on.
#[derive(Args, Debug, Default, Clone)]
pub struct Selectors {
    /// Only media with this tag (repeat for media with all of them). With no names, every file
    /// with it.
    #[arg(long, value_name = "TAG")]
    pub tagged: Vec<String>,
    /// Every file in the pack.
    #[arg(long, conflicts_with = "names")]
    pub all: bool,
    /// Pack file names, exact or as a glob ('*.webp': quote it, so the shell leaves it alone).
    #[arg(value_name = "NAMES", id = "names")]
    pub names: Vec<String>,
}

/// One name or glob from the command line.
enum Pattern {
    Exact(String),
    Glob(String, GlobMatcher),
}

impl Pattern {
    fn new(text: &str) -> Result<Self> {
        if !text.contains(['*', '?', '[', '{']) {
            return Ok(Self::Exact(text.to_string()));
        }
        let glob = GlobBuilder::new(text)
            .literal_separator(false)
            .build()
            .map_err(|error| anyhow::anyhow!("{text} isn't a valid pattern: {error}"))?;
        Ok(Self::Glob(text.to_string(), glob.compile_matcher()))
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Exact(exact) => exact == name,
            Self::Glob(_, glob) => glob.is_match(name),
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Exact(text) | Self::Glob(text, _) => text,
        }
    }
}

impl Selectors {
    /// Whether anything was given at all.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.tagged.is_empty() && !self.all
    }

    /// The files in `files` these select, in pack order. `everything_if_empty`: whether selecting
    /// nothing means every file (`ls`) or is refused (commands that change the pack).
    ///
    /// Every name has to match something: one that doesn't is an error, which also catches most
    /// globs the shell expanded against local files.
    pub fn select<'a>(
        &self,
        files: &'a [MediaFile],
        everything_if_empty: bool,
    ) -> Result<Vec<&'a MediaFile>> {
        if self.is_empty() && !everything_if_empty {
            bail!("name the media to act on, or select it with --tagged or --all");
        }
        let patterns = self
            .names
            .iter()
            .map(|name| Pattern::new(name))
            .collect::<Result<Vec<_>>>()?;
        let tagged = |file: &MediaFile| {
            self.tagged
                .iter()
                .all(|tag| file.tags.iter().any(|has| has == tag))
        };
        let mut unmatched: BTreeSet<usize> = (0..patterns.len()).collect();
        let mut selected = Vec::new();
        for file in files {
            let mut by_name = patterns.is_empty();
            for (i, pattern) in patterns.iter().enumerate() {
                if pattern.matches(&file.file_name) {
                    unmatched.remove(&i);
                    by_name = true;
                }
            }
            if by_name && tagged(file) {
                selected.push(file);
            }
        }
        if let Some(&first) = unmatched.first() {
            let missing: Vec<&str> = unmatched.iter().map(|&i| patterns[i].text()).collect();
            match missing.len() {
                1 => bail!("no media named {}", patterns[first].text()),
                _ => bail!("no media named {}", missing.join(", ")),
            }
        }
        Ok(selected)
    }
}
