//! Leaves a saved pack with a stale draft: unsaved changes made against a version of the pack
//! that's since been replaced (by an edit from another data folder). Opening the pack in the
//! editor then discards the draft and says so. Respects `XDG_DATA_HOME`, so
//! `pack-editor-gpui/scripts/ui-check.sh --stale-draft` points it at a throwaway directory.
//!
//!     cargo run -p pack-editor-core --example seed_stale_draft -- PACK [ELSEWHERE]
//!
//! `ELSEWHERE` is the other editor's data folder (a temporary one by default).

use anyhow::Result;
use pack_editor_core::{pack::MediaPack, recents};
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().expect("a pack path"));
    let scratch = tempfile::tempdir()?;
    let elsewhere = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch.path().to_path_buf());
    let data_dir = dirs::data_dir().expect("a data directory");

    let pack = MediaPack::new(path.clone(), &data_dir, "Stale draft pack").await?;
    pack.set_metadata_creator(Some("Saved".into()), "Creator".into())
        .await?;
    pack.save(|_, _| {}).await?;
    pack.close().await;
    drop(pack);

    let pack = MediaPack::open(path.clone(), &data_dir).await?;
    pack.set_metadata_creator(Some("Never saved".into()), "Creator".into())
        .await?;
    pack.close().await;
    drop(pack);

    let other = MediaPack::open(path.clone(), &elsewhere).await?;
    other
        .set_metadata_creator(Some("Saved elsewhere".into()), "Creator".into())
        .await?;
    other.save(|_, _| {}).await?;
    other.close().await;
    drop(other);

    recents::remember_pack(&path, "Stale draft pack".into())?;
    println!("{}", path.display());
    Ok(())
}
