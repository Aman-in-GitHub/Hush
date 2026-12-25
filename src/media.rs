use std::{
    io::{Cursor, Read as _},
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::Arc,
};

use anyhow::{Result, anyhow, ensure};
use gpui_kit::RenderImage;
use hayro::{
    PixmapSettings, RenderCache, RenderSettings, hayro_interpret::InterpreterSettings,
    hayro_syntax::Pdf, vello_cpu::color::palette::css::WHITE,
};
use image::{
    AnimationDecoder as _, DynamicImage, Frame, ImageDecoder as _, ImageFormat, ImageReader, Rgba,
    RgbaImage,
    codecs::{gif::GifDecoder, jpeg::JpegEncoder},
    imageops::{self, FilterType},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    player, style,
    vault::{Preview, Store, Stored},
};

const IMAGE: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "ico", "qoi", "tga", "pnm",
    "ppm", "heic", "heif", "avif", "jxl",
];
const VIDEO: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "wmv", "flv", "mpg", "mpeg", "m2ts", "mts", "3gp",
    "ogv", "vob",
];
const AUDIO: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "oga", "opus", "m4a", "aac", "wma", "aif", "aiff", "alac", "ape",
    "mka", "amr",
];

const MAX_TEXT_LEN: u64 = 4 * 1024 * 1024;
const MAX_ANIMATION_LEN: usize = 512 * 1024 * 1024;
const TEXT_PREVIEW_LEN: usize = 240;
const THUMBNAIL_SIDE: u32 = 560;
const THUMBNAIL_QUALITY: u8 = 85;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Image,
    Video,
    Audio,
    Pdf,
    Text,
    Other,
}

impl Kind {
    pub fn detect(name: &str, start: &[u8], len: u64) -> Self {
        let extension = Path::new(name)
            .extension()
            .map(|extension| extension.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let is = |list: &[&str]| list.contains(&extension.as_str());
        if is(IMAGE) {
            Self::Image
        } else if is(VIDEO) {
            Self::Video
        } else if is(AUDIO) {
            Self::Audio
        } else if extension == "pdf" {
            Self::Pdf
        } else if len <= MAX_TEXT_LEN && is_text(start) {
            Self::Text
        } else {
            Self::Other
        }
    }
}

fn is_text(start: &[u8]) -> bool {
    let is_utf8 = match str::from_utf8(start) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    };
    is_utf8 && !start.contains(&0)
}

pub fn preview(store: &Store, file: Stored, kind: Kind) -> Result<Preview> {
    Ok(match kind {
        Kind::Image => Preview::Image(write_thumbnail(
            store,
            decode_image(store, file, &store.read(file)?, THUMBNAIL_SIDE)?,
        )?),
        Kind::Video => {
            let probe = player::probe(store.clone(), file, Some(THUMBNAIL_SIDE))?;
            Preview::Media {
                poster: probe
                    .poster
                    .map(|poster| write_thumbnail(store, poster))
                    .transpose()?,
                seconds: probe.seconds,
            }
        }
        Kind::Audio => Preview::Media {
            poster: None,
            seconds: player::probe(store.clone(), file, None)?.seconds,
        },
        Kind::Pdf => {
            let pdf = open_pdf(store, file)?;
            Preview::Image(write_thumbnail(
                store,
                render_page(&pdf, 0, THUMBNAIL_SIDE)?,
            )?)
        }
        Kind::Text => {
            let mut start = Zeroizing::new(Vec::new());
            store
                .open(file)?
                .take(4 * TEXT_PREVIEW_LEN as u64)
                .read_to_end(&mut start)?;
            text_preview(&String::from_utf8_lossy(&start))
        }
        Kind::Other => Preview::None,
    })
}

pub fn text_preview(text: &str) -> Preview {
    Preview::Text(text.trim_start().chars().take(TEXT_PREVIEW_LEN).collect())
}

pub fn load_thumbnail(store: &Store, file: Stored) -> Result<Arc<RenderImage>> {
    let image = image::load_from_memory_with_format(&store.read(file)?, ImageFormat::Jpeg)?;
    Ok(to_render_image([Frame::new(image.into_rgba8())]))
}

pub fn load_image(store: &Store, file: Stored, max_side: u32) -> Result<Arc<RenderImage>> {
    let contents = store.read(file)?;
    if let Ok(frames) = decode_animation(&contents) {
        return Ok(to_render_image(frames));
    }
    let image = decode_image(store, file, &contents, max_side)?;
    Ok(to_render_image([Frame::new(image)]))
}

pub fn load_page(pdf: &Pdf, index: usize, width: u32) -> Result<Arc<RenderImage>> {
    let page = render_page(pdf, index, width)?;
    Ok(to_render_image([Frame::new(page)]))
}

pub fn open_pdf(store: &Store, file: Stored) -> Result<Pdf> {
    let contents = store.read(file)?.to_vec();
    let pdf = guard(move || Pdf::new(contents))?
        .map_err(|_| anyhow!("This PDF is damaged or protected by its own password"))?;
    ensure!(!pdf.pages().is_empty(), "This PDF has no pages");
    Ok(pdf)
}

fn render_page(pdf: &Pdf, index: usize, width: u32) -> Result<RgbaImage> {
    let page = pdf
        .pages()
        .get(index)
        .ok_or_else(|| anyhow!("This page is missing"))?;
    let scale = width as f32 / page.render_dimensions().0.max(1.);
    let pixmap = guard(|| {
        hayro::render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        )
    })?;
    RgbaImage::from_raw(
        pixmap.width().into(),
        pixmap.height().into(),
        pixmap.data_as_u8_slice().to_vec(),
    )
    .ok_or_else(|| anyhow!("This page could not be shown"))
}

fn guard<T>(work: impl FnOnce() -> T) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(work)).map_err(|_| anyhow!("This file is damaged"))
}

fn decode_image(store: &Store, file: Stored, contents: &[u8], max_side: u32) -> Result<RgbaImage> {
    let decode = || -> Result<DynamicImage> {
        let mut decoder = ImageReader::new(Cursor::new(contents))
            .with_guessed_format()?
            .into_decoder()?;
        let orientation = decoder.orientation()?;
        let mut image = DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        Ok(image)
    };
    if let Ok(image) = decode() {
        return Ok(shrink(image, max_side).into_rgba8());
    }
    player::probe(store.clone(), file, Some(max_side))?
        .poster
        .ok_or_else(|| anyhow!("This image could not be shown"))
}

fn shrink(image: DynamicImage, max_side: u32) -> DynamicImage {
    if image.width().max(image.height()) > max_side {
        image.resize(max_side, max_side, FilterType::CatmullRom)
    } else {
        image
    }
}

fn decode_animation(contents: &[u8]) -> Result<Vec<Frame>> {
    ensure!(image::guess_format(contents)? == ImageFormat::Gif);
    let mut frames = Vec::new();
    let mut len = 0;
    for frame in GifDecoder::new(Cursor::new(contents))?.into_frames() {
        let frame = frame?;
        len += frame.buffer().len();
        ensure!(len <= MAX_ANIMATION_LEN);
        frames.push(frame);
    }
    ensure!(!frames.is_empty());
    Ok(frames)
}

fn write_thumbnail(store: &Store, image: RgbaImage) -> Result<Stored> {
    let image = shrink(image.into(), THUMBNAIL_SIDE);
    let [_, red, green, blue] = style::SURFACE.to_be_bytes();
    let background = Rgba([red, green, blue, u8::MAX]);
    let mut flat = RgbaImage::from_pixel(image.width(), image.height(), background);
    imageops::overlay(&mut flat, &image, 0, 0);
    let flat = DynamicImage::from(flat).into_rgb8();

    let mut contents = Vec::new();
    flat.write_with_encoder(JpegEncoder::new_with_quality(
        &mut contents,
        THUMBNAIL_QUALITY,
    ))?;
    store.write(&contents[..])
}

fn to_render_image(frames: impl IntoIterator<Item = Frame>) -> Arc<RenderImage> {
    let mut frames: Vec<_> = frames.into_iter().collect();
    for pixel in frames
        .iter_mut()
        .flat_map(|frame| frame.buffer_mut().pixels_mut())
    {
        pixel.0.swap(0, 2);
    }
    Arc::new(RenderImage::new(frames))
}

pub fn format_seconds(seconds: u32) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}
