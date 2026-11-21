//! Leaves a saved pack with a stale draft: unsaved changes made against a version of the pack
//! that's since been replaced (by an edit from another data folder). Opening the pack in the
//! editor then discards the draft and says so. Respects `XDG_DATA_HOME`, so
//! `pack-editor-gpui/scripts/ui-check.sh --stale-draft` points it at a throwaway directory.
//!
//!     cargo run -p pack-editor-core --example seed_stale_draft -- PACK [ELSEWHERE]
//!
//! `ELSEWHERE` is the other editor's data folder (a temporary one by default).

use anyhow::Result;
use pack_editor_core::pack::{ops::lifecycle::MetadataField, MediaPack};
use pack_editor_core::{recents, session::Session};
use std::path::PathBuf;
use std::sync::Arc;

/// Sets the pack's creator, the way the editor's Metadata view does.
fn set_creator(pack: &Arc<MediaPack>, creator: &str) -> Result<()> {
    Session::open(pack.clone())?.set_metadata(MetadataField::Creator(Some(creator.into())))?;
    Ok(())
}

fn main() -> Result<()> {
    smol::block_on(run())
}

async fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().expect("a pack path"));
    let scratch = tempfile::tempdir()?;
    let elsewhere = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch.path().to_path_buf());
    let data_dir = dirs::data_dir().expect("a data directory");

    let pack = Arc::new(MediaPack::new(path.clone(), &data_dir, "Stale draft pack", None).await?);
    set_creator(&pack, "Saved")?;
    pack.save().await?;
    pack.close().await;
    drop(pack);

    let pack = Arc::new(MediaPack::open(path.clone(), &data_dir).await?);
    set_creator(&pack, "Never saved")?;
    pack.close().await;
    drop(pack);

    let other = Arc::new(MediaPack::open(path.clone(), &elsewhere).await?);
    set_creator(&other, "Saved elsewhere")?;
    other.save().await?;
    other.close().await;
    drop(other);

    recents::remember_pack(&path, "Stale draft pack".into())?;
    println!("{}", path.display());
    Ok(())
}
