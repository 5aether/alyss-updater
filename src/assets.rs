use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use gpui::{AssetSource, RenderImage, SharedString, TitlebarOptions};
use image::Frame;
use image::imageops::FilterType;

const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.png");
const SETTINGS_BYTES: &[u8] = include_bytes!("../assets/settings.png");
const CLOSE_BYTES: &[u8] = include_bytes!("../assets/close.png");
const APPLY_BYTES: &[u8] = include_bytes!("../assets/apply.png");
/// Embedded assets.
pub(crate) struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        match path {
            "icon.png" => Ok(Some(Cow::Borrowed(ICON_BYTES))),
            "settings.png" => Ok(Some(Cow::Borrowed(SETTINGS_BYTES))),
            "close.png" => Ok(Some(Cow::Borrowed(CLOSE_BYTES))),
            "apply.png" => Ok(Some(Cow::Borrowed(APPLY_BYTES))),
            _ => Ok(None),
        }
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        match path {
            "" => Ok(vec![
                "icon.png".into(),
                "settings.png".into(),
                "close.png".into(),
                "apply.png".into(),
            ]),
            _ => Ok(Vec::new()),
        }
    }
}

pub(crate) fn load_icon() -> Option<Arc<image::RgbaImage>> {
    image::load_from_memory(ICON_BYTES)
        .ok()
        .map(|icon| Arc::new(icon.to_rgba8()))
}

pub(crate) fn window_titlebar(title: &str) -> TitlebarOptions {
    TitlebarOptions {
        title: Some(title.to_string().into()),
        ..Default::default()
    }
}

/// Images shipped with the app, shown in the UI.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AppImage {
    Icon,
    Settings,
    Close,
    Apply,
}

static ICON_SOURCE: LazyLock<Option<image::RgbaImage>> =
    LazyLock::new(|| image::load_from_memory(ICON_BYTES).ok().map(|i| i.to_rgba8()));

static SETTINGS_SOURCE: LazyLock<Option<image::RgbaImage>> =
    LazyLock::new(|| image::load_from_memory(SETTINGS_BYTES).ok().map(|i| i.to_rgba8()));

static CLOSE_SOURCE: LazyLock<Option<image::RgbaImage>> =
    LazyLock::new(|| image::load_from_memory(CLOSE_BYTES).ok().map(|i| i.to_rgba8()));

static APPLY_SOURCE: LazyLock<Option<image::RgbaImage>> =
    LazyLock::new(|| image::load_from_memory(APPLY_BYTES).ok().map(|i| i.to_rgba8()));

static RENDER_CACHE: LazyLock<Mutex<HashMap<(u8, u32), Arc<RenderImage>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn source(key: AppImage) -> Option<&'static image::RgbaImage> {
    match key {
        AppImage::Icon => ICON_SOURCE.as_ref(),
        AppImage::Settings => SETTINGS_SOURCE.as_ref(),
        AppImage::Close => CLOSE_SOURCE.as_ref(),
        AppImage::Apply => APPLY_SOURCE.as_ref(),
    }
}

/// Return the image scaled to the exact physical pixels it is drawn at, with
/// a high-quality filter. GPUI's GPU sampler has no mipmaps, so drawing a large
/// texture at a small size would look rough; a pre-scaled texture stays crisp.
pub(crate) fn rendered_image(
    key: AppImage,
    logical_size: f32,
    scale_factor: f32,
) -> Arc<RenderImage> {
    // Round the scale to steps of 0.25 so the cache keeps few entries.
    let scale = (scale_factor * 4.0).ceil().clamp(4.0, 16.0) / 4.0;
    let pixels = (logical_size * scale).round().max(1.0) as u32;
    let cache_key = (key as u8, pixels);
    if let Some(image) = RENDER_CACHE.lock().unwrap().get(&cache_key) {
        return image.clone();
    }
    let frame = match source(key) {
        Some(src) => {
            // GPUI's RenderImage stores pixels in BGRA order, so swap R and B
            // after the high-quality resize to keep colors identical to the source.
            let resized = image::imageops::resize(src, pixels, pixels, FilterType::Lanczos3);
            let mut bgra = image::RgbaImage::new(resized.width(), resized.height());
            for (x, y, px) in resized.enumerate_pixels() {
                bgra.put_pixel(x, y, image::Rgba([px[2], px[1], px[0], px[3]]));
            }
            Frame::new(bgra)
        }
        None => Frame::new(image::RgbaImage::new(1, 1)),
    };
    let image = Arc::new(RenderImage::new([frame]));
    RENDER_CACHE.lock().unwrap().insert(cache_key, image.clone());
    image
}
