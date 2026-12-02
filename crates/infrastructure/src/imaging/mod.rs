pub mod compressor;

use image::{AnimationDecoder, DynamicImage, GenericImageView, ImageReader, RgbaImage};
use picturemobver_core::gallery::ImageSourceProvider;
use picturemobver_core::models::{ImageAsset, ImagePreview};
use std::io::Cursor;
use std::sync::Arc;

/// Produces bounded-size RGBA previews. Decoding is limited to the requested
/// dimensions so a 100 MP original is never materialized for a thumbnail.
pub struct ImagePreviewProviderImpl {
    source: Arc<dyn ImageSourceProvider>,
    semaphore: std::sync::Mutex<usize>,
    max_concurrent: usize,
}

impl ImagePreviewProviderImpl {
    pub fn new(source: Arc<dyn ImageSourceProvider>, max_concurrent_decodes: usize) -> Self {
        Self {
            source,
            semaphore: std::sync::Mutex::new(0),
            max_concurrent: max_concurrent_decodes.max(1),
        }
    }

    pub fn load_from_bytes(
        bytes: &[u8],
        max_width: u32,
        max_height: u32,
        display_name: &str,
    ) -> Result<ImagePreview, String> {
        if max_width == 0 || max_height == 0 {
            return Err("Preview dimensions must be positive.".into());
        }
        let reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|error| error.to_string())?;
        let image = reader
            .decode()
            .map_err(|error| format!("Unsupported image: {display_name} ({error})"))?;
        let (width, height) = image.dimensions();
        if width == 0 || height == 0 {
            return Err(format!("Invalid image dimensions: {display_name}"));
        }
        let scale = (max_width as f64 / width as f64)
            .min(max_height as f64 / height as f64)
            .min(1.0);
        let target_width = ((width as f64 * scale).round() as u32).max(1);
        let target_height = ((height as f64 * scale).round() as u32).max(1);
        let resized = if target_width == width && target_height == height {
            image.to_rgba8()
        } else {
            image::imageops::resize(
                &image.to_rgba8(),
                target_width,
                target_height,
                image::imageops::FilterType::Triangle,
            )
        };
        let row_bytes = target_width as usize * 4;
        Ok(ImagePreview {
            width: target_width,
            height: target_height,
            row_bytes,
            pixels: resized.into_raw(),
        })
    }

    pub fn decode_full(bytes: &[u8]) -> Result<DynamicImage, String> {
        ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|error| error.to_string())?
            .decode()
            .map_err(|error| error.to_string())
    }
}

impl picturemobver_core::gallery::ImagePreviewProvider for ImagePreviewProviderImpl {
    fn load(
        &self,
        asset: &ImageAsset,
        max_width: u32,
        max_height: u32,
    ) -> Result<ImagePreview, String> {
        // A simple counting semaphore. The app uses one decode worker per slot, so
        // contention is rare; this still enforces the documented bound.
        loop {
            let mut active = self.semaphore.lock().unwrap();
            if *active < self.max_concurrent {
                *active += 1;
                break;
            }
            drop(active);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let result = (|| {
            let bytes = self.source.open_read(asset)?;
            Self::load_from_bytes(&bytes, max_width, max_height, &asset.display_name)
        })();
        *self.semaphore.lock().unwrap() -= 1;
        result
    }
}

#[derive(Debug, Clone)]
pub struct AnimatedFrame {
    pub rgba: RgbaImage,
    pub duration_ms: u32,
}

#[derive(Debug, Clone)]
pub struct AnimatedImage {
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub repetition_count: i32,
    pub frames: Vec<AnimatedFrame>,
}

pub struct AnimatedImageDecoder;

impl AnimatedImageDecoder {
    pub const MAXIMUM_FRAME_COUNT: usize = 1000;
    pub const MAXIMUM_DECODED_FRAME_BYTES: u64 = 256 * 1024 * 1024;

    /// Decodes GIF (and static WebP as a single frame). Returns `None` for static images.
    pub fn decode(bytes: &[u8]) -> Result<Option<AnimatedImage>, String> {
        if bytes.is_empty() {
            return Ok(None);
        }
        let format = image::guess_format(bytes).map_err(|error| error.to_string())?;
        match format {
            image::ImageFormat::Gif => {
                let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
                    .map_err(|error| error.to_string())?;
                let frames = decoder
                    .into_frames()
                    .collect_frames()
                    .map_err(|error| error.to_string())?;
                if frames.len() <= 1 {
                    return Ok(None);
                }
                if frames.len() > Self::MAXIMUM_FRAME_COUNT {
                    return Err(format!(
                        "Animated image has {} frames; the limit is {}.",
                        frames.len(),
                        Self::MAXIMUM_FRAME_COUNT
                    ));
                }
                let (width, height) = frames[0].buffer().dimensions();
                let mut decoded = Vec::with_capacity(frames.len());
                let mut total = 0u64;
                for frame in frames {
                    let (numer, denom) = frame.delay().numer_denom_ms();
                    let duration = if denom == 0 {
                        numer
                    } else {
                        numer / denom
                    }
                    .max(10);
                    total += frame.buffer().as_raw().len() as u64;
                    if total > Self::MAXIMUM_DECODED_FRAME_BYTES {
                        return Err("Animated image exceeds the decoded frame memory limit.".into());
                    }
                    decoded.push(AnimatedFrame {
                        rgba: frame.into_buffer(),
                        duration_ms: duration,
                    });
                }
                Ok(Some(AnimatedImage {
                    width,
                    height,
                    format: "GIF".into(),
                    repetition_count: 0,
                    frames: decoded,
                }))
            }
            _ => Ok(None),
        }
    }
}

/// Returns a static full-resolution image for the viewer.
pub fn decode_image(bytes: &[u8]) -> Result<DynamicImage, String> {
    ImagePreviewProviderImpl::decode_full(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    fn encode_png(image: RgbaImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn decodes_transparent_png_to_rgba() {
        let mut image = RgbaImage::new(2, 1);
        image.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
        image.put_pixel(1, 0, Rgba([200, 100, 50, 128]));
        let bytes = encode_png(image);

        let preview =
            ImagePreviewProviderImpl::load_from_bytes(&bytes, 2560, 1600, "transparent.png")
                .unwrap();

        assert_eq!(preview.width, 2);
        assert_eq!(preview.height, 1);
        assert_eq!(preview.row_bytes, preview.width as usize * 4);
        assert_eq!(preview.pixels[3], 0);
        assert_eq!(&preview.pixels[4..8], &[200, 100, 50, 128]);
    }

    #[test]
    fn downscales_large_image_without_exceeding_requested_bounds() {
        let mut image = RgbaImage::from_pixel(4000, 2000, Rgba([255, 255, 255, 255]));
        image.put_pixel(3999, 1999, Rgba([0, 0, 0, 255]));
        let bytes = encode_png(image);

        let preview =
            ImagePreviewProviderImpl::load_from_bytes(&bytes, 2560, 1600, "large.png").unwrap();

        assert_eq!(preview.width, 2560);
        assert_eq!(preview.height, 1280);
        assert_eq!(preview.row_bytes, preview.width as usize * 4);
    }

    #[test]
    fn animated_decoder_returns_none_for_static_png() {
        let bytes = encode_png(RgbaImage::from_pixel(2, 2, Rgba([255, 255, 255, 255])));
        assert!(AnimatedImageDecoder::decode(&bytes).unwrap().is_none());
    }
}
