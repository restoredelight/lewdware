//! `lw`, the command-line tool for modes and packs. A library so that releases can run it from
//! the shared core (`core/`), as they do every other app.

mod mode;
mod pack;
mod update;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::mode::{ModeCommand, handle_mode_command};
use crate::pack::{PackCommand, handle_pack_command};

#[derive(Parser)]
#[command(name = "lw", bin_name = "lw")]
#[command(version, about = "Lewdware mode and pack management tool", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Tools for mode (.lwmode) files
    Mode {
        #[command(subcommand)]
        command: ModeCommand,
    },
    /// Create and edit packs (.lwpack files)
    Pack {
        #[command(subcommand)]
        command: PackCommand,
    },
    /// Check for and install updates
    Update {
        /// Download and install the update
        #[arg(long)]
        install: bool,
    },
}

/// Runs `lw` with this process's command line: `lw`'s own executable in development, and the
/// `lw` role of the shared core (`core/`) in a release.
pub fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Mode { command } => handle_mode_command(command),
        Commands::Pack { command } => handle_pack_command(command),
        Commands::Update { install } => update::run(install),
    }
}
