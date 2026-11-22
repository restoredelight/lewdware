//! Rendering a pack's icon (`design/pack-icons.md`): a square crop of a picture, scaled to at
//! most [`ICON_SIZE`], as WebP. Whoever sets the icon renders it once, here, and the pack stores
//! the result.

use std::path::Path;

use anyhow::{Context, Result, bail};
use ffmpeg_next::{format, media};

use super::av::{self, Rotation};
use super::transcode::thumbnail_webp;

/// The side of a pack icon. A smaller source is kept at its own size rather than scaled up.
pub const ICON_SIZE: u32 = 512;

/// A square in a picture, in its pixels as it's shown (after any rotation it's stored with).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IconCrop {
    pub x: u32,
    pub y: u32,
    pub size: u32,
}

impl IconCrop {
    /// The largest square in the middle of a `width`×`height` picture.
    pub fn centred(width: u32, height: u32) -> Self {
        let size = width.min(height);
        Self {
            x: (width - size) / 2,
            y: (height - size) / 2,
            size,
        }
    }

    /// This crop moved and shrunk as little as it takes to fit in `width`×`height`.
    pub fn clamped(self, width: u32, height: u32) -> Self {
        let size = self.size.min(width).min(height).max(1);
        Self {
            x: self.x.min(width - size),
            y: self.y.min(height - size),
            size,
        }
    }
}

/// The picture to make an icon of: the stream in `input`, and its size as shown.
struct Picture {
    input: format::context::Input,
    stream: usize,
    rotation: Rotation,
    width: u32,
    height: u32,
}

fn open_picture(path: &Path) -> Result<Picture> {
    // Probe the actual content, so a video renamed to .png cannot become an icon source.
    let (media, _) = super::file_info(path)?.context("Choose an image for the pack icon")?;
    anyhow::ensure!(
        matches!(media.info, super::FileInfo::Image { .. }),
        "Choose a still image for the pack icon"
    );
    let input = av::open_input(path)?;
    // An `.ico` (Edgeware's pack icon) holds one stream per size: the largest is the best.
    let is_ico = input.format().name().split(',').any(|name| name == "ico");
    let stream = if is_ico {
        input
            .streams()
            .filter(|stream| stream.parameters().medium() == media::Type::Video)
            .max_by_key(|stream| unsafe {
                let parameters = stream.parameters();
                let parameters = &*parameters.as_ptr();
                i64::from(parameters.width) * i64::from(parameters.height)
            })
    } else {
        input.streams().best(media::Type::Video)
    }
    .context("there's no picture in it")?;
    let rotation = Rotation::of(&stream);
    let (width, height) = unsafe {
        let parameters = &*stream.parameters().as_ptr();
        (
            parameters.width.max(0) as u32,
            parameters.height.max(0) as u32,
        )
    };
    if width == 0 || height == 0 {
        bail!("the picture has no size");
    }
    let (width, height) = if rotation.swaps {
        (height, width)
    } else {
        (width, height)
    };
    let stream = stream.index();
    Ok(Picture {
        input,
        stream,
        rotation,
        width,
        height,
    })
}

/// The size of the picture in `path` as it's shown, for choosing a crop: the largest picture in an `.ico`.
pub fn picture_size(path: &Path) -> Result<(u32, u32)> {
    let picture = open_picture(path)?;
    Ok((picture.width, picture.height))
}

/// Renders an icon from the picture in `path` (any still image ffmpeg decodes): `crop` of it, or its middle square, scaled to fit in
/// [`ICON_SIZE`], as WebP. Keeps transparency.
pub fn icon_webp(path: &Path, crop: Option<IconCrop>) -> Result<Vec<u8>> {
    let mut picture = open_picture(path)?;
    let crop = crop
        .unwrap_or_else(|| IconCrop::centred(picture.width, picture.height))
        .clamped(picture.width, picture.height);
    let frame = av::first_frame(&mut picture.input, picture.stream)?;
    let out = crop.size.min(ICON_SIZE);
    let spec = format!(
        "[in]{rotation}crop={size}:{size}:{x}:{y},scale={out}:{out}:flags=lanczos,\
         format=bgra[out]",
        rotation = picture.rotation.filters,
        size = crop.size,
        x = crop.x,
        y = crop.y,
    );
    let icon = av::filter_frame(&frame, &spec, &["out"])?.remove(0);
    thumbnail_webp(icon)
}
