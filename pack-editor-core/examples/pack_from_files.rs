//! Builds a `.lwpack` from media files through the real import pipeline (the same encodes the
//! editor runs), for test and benchmark packs without clicking through the editor.
//!
//!     cargo run -p pack-editor-core --release --example pack_from_files -- OUT.lwpack FILES...
//!
//! Encodes in software (SVT-AV1), as on a machine without a hardware AV1 encoder. Respects
//! `XDG_DATA_HOME` for the draft's working directory.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use pack_editor_core::events::ImportEvent;
use pack_editor_core::pack::MediaPack;
use pack_editor_core::session::lifecycle::{media_paths, Imports};
use shared::encode::HardwareEncoder;

fn main() -> Result<()> {
    smol::block_on(run())
}

async fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let out = PathBuf::from(args.next().context("usage: OUT.lwpack FILES...")?);
    let files = media_paths(args.map(PathBuf::from));
    if files.is_empty() {
        bail!("no media files given");
    }

    let name = out
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Pack".into());
    let data_dir = dirs::data_dir().context("a data directory")?;
    let pack = Arc::new(MediaPack::new_unsaved(&data_dir, &name, None).await?);

    let imports = Imports::new(pack.clone());
    let events = Arc::new(|event: ImportEvent| match event {
        ImportEvent::Added(file) => eprintln!("added {}", file.file_name),
        ImportEvent::Skipped(name) => eprintln!("skipped {name}"),
        ImportEvent::Error(error) => eprintln!("error: {error:?}"),
        _ => {}
    });
    imports
        .files(files, events, HardwareEncoder::SoftwareFallback)
        .await;

    pack.save_as(&out, |_, _| {}).await?;
    pack.close_and_discard().await;
    eprintln!("wrote {}", out.display());
    Ok(())
}
