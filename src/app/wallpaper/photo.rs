//! Luôn làm mờ từ mẫu gốc hoặc JPEG cục bộ đã bỏ đường dẫn và EXIF.
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use super::Preset;
pub use crate::api::WallpaperEffects as Effects;
use gpui::{size, DevicePixels, RenderImage, SvgRenderer, SvgSize};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

use crate::app::media_cache;

use crate::api::WALLPAPER_MAX_BYTES as MAX_BYTES;
const EDGE: u32 = 1600;

struct Photo {
    bytes: Arc<[u8]>,
    image: Arc<RenderImage>,
    rendered_blur: u8,
}

impl Drop for Photo {
    fn drop(&mut self) {
        media_cache::queue_drop_image(self.image.clone());
    }
}

#[derive(Clone)]
pub struct Picture {
    photo: Arc<Photo>,
    pub effects: Effects,
}

fn normalize(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format()?,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 24_000_000 {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if w.max(h) > EDGE {
        image = image.thumbnail(EDGE, EDGE);
    }
    image.apply_orientation(orientation);
    if image.color().has_alpha() {
        let mut canvas =
            image::RgbaImage::from_pixel(image.width(), image.height(), image::Rgba([255; 4]));
        image::imageops::overlay(&mut canvas, &image, 0, 0);
        image = canvas.into();
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&image.into_rgb8())
        .ok()?;
    Some(jpeg)
}

impl Picture {
    pub fn image(&self) -> Arc<RenderImage> {
        self.photo.image.clone()
    }

    pub fn rendered_blur(&self) -> u8 {
        self.photo.rendered_blur
    }

    pub fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.photo.bytes, &other.photo.bytes) || self.photo.bytes == other.photo.bytes
    }

    pub fn with_effects(&self, effects: Effects) -> Self {
        Self {
            photo: self.photo.clone(),
            effects,
        }
    }

    pub fn import(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
        Self::render(normalize(&bytes)?.into(), Effects::default())
    }

    pub(super) fn render(bytes: Arc<[u8]>, effects: Effects) -> Option<Self> {
        if effects.opacity > 100 || effects.brightness.unsigned_abs() > 50 || effects.blur > 16 {
            return None;
        }
        let mut pixels = if let Some(id) = Preset::from_svg(&bytes) {
            let renderer = SvgRenderer::new(Arc::new(()));
            let svg = renderer.parse_svg(id.svg()).ok()?;
            let size = size(DevicePixels(1200), DevicePixels(900));
            let image = renderer
                .render_parsed(&svg, SvgSize::ExactSize(size))
                .ok()?;
            if effects.blur == 0 {
                return Some(Self {
                    photo: Arc::new(Photo {
                        bytes,
                        image,
                        rendered_blur: 0,
                    }),
                    effects,
                });
            }
            // GPUI trả BGRA, đổi lại RGBA trước khi qua cùng pipeline làm mờ với ảnh nhập.
            let mut rgba = image.as_bytes(0)?.to_vec();
            media_cache::rgba_to_bgra_in_place(&mut rgba);
            image::RgbaImage::from_raw(1200, 900, rgba)?.into()
        } else {
            let mut reader = ImageReader::with_format(Cursor::new(&*bytes), ImageFormat::Jpeg);
            let mut limits = Limits::default();
            limits.max_image_width = Some(EDGE);
            limits.max_image_height = Some(EDGE);
            reader.limits(limits);
            reader.decode().ok()?
        };
        if effects.blur > 0 {
            pixels = pixels.fast_blur(f32::from(effects.blur));
        }
        let image = media_cache::render_image_from_rgba(
            pixels.width(),
            pixels.height(),
            pixels.into_rgba8().into_raw(),
        )?;
        Some(Self {
            photo: Arc::new(Photo {
                bytes,
                image,
                rendered_blur: effects.blur,
            }),
            effects,
        })
    }

    pub fn adjust(&self, effects: Effects) -> Option<Self> {
        if self.photo.rendered_blur == effects.blur {
            Some(Self {
                photo: self.photo.clone(),
                effects,
            })
        } else {
            Self::render(self.photo.bytes.clone(), effects)
        }
    }

    pub fn source(&self) -> (&[u8], Effects) {
        (&self.photo.bytes, self.effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let image = image::RgbImage::from_fn(64, 32, |x, _| {
            image::Rgb(if x < 32 { [255, 0, 0] } else { [0, 0, 255] })
        });
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png).unwrap();
        png.into_inner()
    }

    #[test]
    fn roundtrip_blur_and_restore_preserve_source() {
        let original =
            Picture::render(normalize(&sample()).unwrap().into(), Effects::default()).unwrap();
        let effects = Effects {
            opacity: 80,
            brightness: -25,
            blur: 8,
        };
        let blurred = original.adjust(effects).unwrap();
        assert_ne!(original.image().as_bytes(0), blurred.image().as_bytes(0));
        let (source, effects) = blurred.source();
        let loaded = Picture::render(source.into(), effects).unwrap();
        assert_eq!(loaded.effects, effects);
        assert_eq!(loaded.image().as_bytes(0), blurred.image().as_bytes(0));
        let restored = loaded.adjust(Effects::default()).unwrap();
        assert_eq!(restored.image().as_bytes(0), original.image().as_bytes(0));
    }

    #[test]
    fn bundled_art_renders_and_blur_keeps_the_preset_id() {
        for id in Preset::ALL {
            let picture = Picture::render(id.svg().into(), Effects::default()).unwrap();
            let image = picture.image();
            let bytes = image.as_bytes(0).unwrap();
            assert_eq!(bytes.len(), 1200 * 900 * 4);
            assert!(bytes.chunks_exact(4).all(|p| p[3] == 255));
            assert!(bytes.chunks_exact(4).any(|p| p != &bytes[..4]));
        }
        let original = Picture::render(Preset::Tide.svg().into(), Effects::default()).unwrap();
        let effects = Effects {
            opacity: 80,
            brightness: -25,
            blur: 4,
        };
        let blurred = original.adjust(effects).unwrap();
        assert_eq!(blurred.source(), (Preset::Tide.svg(), effects));
        assert_ne!(original.image().as_bytes(0), blurred.image().as_bytes(0));
        let restored = blurred.adjust(Effects::default()).unwrap();
        assert_eq!(restored.image().as_bytes(0), original.image().as_bytes(0));
    }

    #[test]
    fn switching_chat_and_reset_preview_keep_saved_background_separate() {
        use crate::app::wallpaper::{Editor, Wallpapers};
        let picture =
            Picture::render(normalize(&sample()).unwrap().into(), Effects::default()).unwrap();
        let mut w = Wallpapers {
            active: Some("a".into()),
            ..Default::default()
        };
        w.common.picture = Some(picture.clone());
        let mut custom = picture;
        custom.effects.opacity = 80;
        w.thread.picture = Some(custom);
        let reset = Editor {
            tid: w.active.clone(),
            dirty: true,
            ..Default::default()
        };
        assert_eq!(w.preview(&reset).unwrap().effects.opacity, 60);
        assert_eq!(w.current("a").unwrap().effects.opacity, 80);
        // Sang hội thoại khác không rò nền riêng của "a", rơi ngay về nền chung 60 (không nháy trống).
        assert_eq!(w.current("b").unwrap().effects.opacity, 60);
        w.thread.picture = None;
        assert_eq!(w.current("a").unwrap().effects.opacity, 60);
        w.thread.loading = true;
        // Trong lúc đang nạp nền riêng vẫn giữ nền chung 60 để tránh chớp nền trống 60ms.
        assert_eq!(w.current("a").unwrap().effects.opacity, 60);
        assert!(w.preview(&Editor::default()).is_none());
    }

    #[test]
    fn bounds_input_and_persisted_data() {
        assert!(normalize(b"bad image").is_none());
        assert!(normalize(Preset::Bamboo.svg()).is_none());
        assert!(Picture::render(b"<svg/>".as_slice().into(), Effects::default()).is_none());
        assert!(normalize(&vec![0; MAX_BYTES as usize + 1]).is_none());
        assert!(Picture::render(b"invalid".as_slice().into(), Effects::default()).is_none());
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(3200, 32)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let jpeg = normalize(png.get_ref()).unwrap();
        let decoder = image::codecs::jpeg::JpegDecoder::new(Cursor::new(&jpeg)).unwrap();
        assert_eq!(decoder.dimensions(), (1600, 16));
        assert!(Picture::render(
            jpeg.into(),
            Effects {
                blur: 255,
                ..Effects::default()
            }
        )
        .is_none());
    }
}
