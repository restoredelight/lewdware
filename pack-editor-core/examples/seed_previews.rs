//! Seed real preview fixtures without transcoding or importing. Takes a JSON manifest:
//! [{"path":"/tmp/clip.mp4","info":{"type":"video","width":640,"height":360,
//! "duration":4.0,"audio":true,"transparent":false}}]. Respects XDG_DATA_HOME.
use anyhow::Result;
use pack_editor_core::{
    pack::{MediaPack, RawMedia},
    recents,
};
use serde::Deserialize;
use shared::encode::FileInfo;
use std::path::PathBuf;

#[derive(Deserialize)]
struct Fixture {
    path: PathBuf,
    info: FileInfo,
}

fn main() -> Result<()> {
    smol::block_on(run())
}

async fn run() -> Result<()> {
    let manifest = std::env::args()
        .nth(1)
        .expect("seed_previews MANIFEST.json [PACK.lwpack]");
    let fixtures: Vec<Fixture> = serde_json::from_slice(&std::fs::read(manifest)?)?;
    let data = dirs::data_dir().expect("data directory");
    let destination = std::env::args().nth(2).map(PathBuf::from);
    let pack = match &destination {
        Some(path) => MediaPack::new(path.clone(), &data, "Preview fixtures", None).await?,
        None => MediaPack::new_unsaved(&data, "Preview fixtures", None).await?,
    };
    for (n, fixture) in fixtures.iter().enumerate() {
        let bytes = std::fs::read(&fixture.path)?;
        let name = fixture.path.file_name().unwrap().to_string_lossy();
        let p = fixture.info.to_parts();
        let media = RawMedia {
            file_name: format!("{n:02} {name}"),
            file_type: p.file_type.as_str().to_string(),
            width: p.width,
            height: p.height,
            transparent: p.transparent,
            duration: p.duration,
            audio: p.audio,
            hash: blake3::hash(&bytes).as_bytes().to_vec(),
        };
        pack.append_raw_media(media, bytes, None).await?;
    }
    if let Some(path) = destination {
        pack.save().await?;
        recents::remember_pack(&path, pack.title())?;
    } else {
        recents::remember_draft(pack.draft_id().expect("an untitled draft"), pack.title())?;
    }
    println!("{}", pack.dir().display());
    pack.close().await;
    Ok(())
}
