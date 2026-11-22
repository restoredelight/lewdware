//! Making a pack's icon (`design/pack-icons.md`, "Setting the icon"): a picture to crop, from
//! the pack or from a file, with what the crop dialog shows of it, rendered to the icon once a
//! square is chosen. The result goes to `Session::set_metadata(MetadataField::Icon(..))`.

use std::path::Path;

use anyhow::{Context as _, Result};
use shared::encode::{FileType, IconCrop};
use tempfile::NamedTempFile;

use crate::pack::{MediaFile, MediaPack};

/// A picture an icon can be made from: the file, its size as shown, and a preview to choose the
/// square on.
pub struct IconSource {
    /// A copy of the media, for one from the pack; `None` for a file, which is read in place.
    _copy: Option<NamedTempFile>,
    path: std::path::PathBuf,
    /// The picture's size in its own pixels, which [`IconCrop`]s are in.
    pub width: u32,
    pub height: u32,
    /// A JPEG of the picture fitted inside 800×600, to show while choosing.
    pub preview: Vec<u8>,
}

impl IconSource {
    /// The picture in the file at `path`: any still image ffmpeg reads.
    pub async fn from_file(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        blocking::unblock(move || Self::open(None, path)).await
    }

    /// The pack's media `file`, which has to be an image.
    pub async fn from_media(pack: &MediaPack, file: &MediaFile) -> Result<Self> {
        let id = file.id;
        anyhow::ensure!(
            matches!(file.file_info, shared::encode::FileInfo::Image { .. }),
            "Choose an image for the pack icon"
        );
        let (bytes, file_type) = pack.get_view()?.get_file_data(id).await?;
        let suffix = match file_type {
            FileType::Image => ".avif",
            _ => anyhow::bail!("Choose an image for the pack icon"),
        };
        blocking::unblock(move || {
            let mut copy = tempfile::Builder::new().suffix(suffix).tempfile()?;
            std::io::Write::write_all(&mut copy, &bytes)?;
            let path = copy.path().to_path_buf();
            Self::open(Some(copy), path)
        })
        .await
    }

    fn open(copy: Option<NamedTempFile>, path: std::path::PathBuf) -> Result<Self> {
        let (width, height) =
            shared::encode::picture_size(&path).context("there's no picture in it")?;
        let preview = shared::encode::preview_jpeg(&path, false)?;
        Ok(Self {
            _copy: copy,
            path,
            width,
            height,
            preview,
        })
    }

    /// The middle square, where a crop starts.
    pub fn centred(&self) -> IconCrop {
        IconCrop::centred(self.width, self.height)
    }

    /// Renders `crop` of the picture as the icon: a square WebP of at most 512×512.
    pub async fn render(self: std::sync::Arc<Self>, crop: IconCrop) -> Result<Vec<u8>> {
        blocking::unblock(move || {
            shared::encode::icon_webp(&self.path, Some(crop.clamped(self.width, self.height)))
        })
        .await
    }
}
