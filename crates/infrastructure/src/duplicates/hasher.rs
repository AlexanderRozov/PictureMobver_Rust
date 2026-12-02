use image::{DynamicImage, GenericImageView, ImageDecoder, Rgba, RgbaImage};
use picturemobver_core::duplicates::DuplicateFileRecord;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

const DCT_INPUT_SIZE: u32 = 32;
const MAXIMUM_IMAGE_DIMENSION: u32 = 32_768;
const MAXIMUM_DECODED_PIXELS: u64 = 100_000_000;

/// Computes a byte-exact SHA-256 and, for static images, perceptual hashes.
/// Animated GIF/WebP files intentionally receive SHA-256 only.
pub struct ImageFileHasher;

impl ImageFileHasher {
    pub fn hash(path: &Path) -> Result<DuplicateFileRecord, String> {
        let full_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let before = fs::metadata(&full_path).map_err(|error| error.to_string())?;
        if !before.is_file() {
            return Err("Image file no longer exists.".into());
        }
        let length_before = before.len() as i64;
        let last_write_before = before
            .modified()
            .map_err(|error| error.to_string())?;
        let last_write = chrono::DateTime::<chrono::Utc>::from(last_write_before);

        let mut file = fs::File::open(&full_path).map_err(|error| error.to_string())?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 128 * 1024];
        loop {
            let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let sha256 = format!("{:X}", hasher.finalize());

        let format = image::ImageReader::open(&full_path)
            .map_err(|error| error.to_string())?
            .with_guessed_format()
            .map_err(|error| error.to_string())?
            .format()
            .map(|value| format!("{value:?}").to_ascii_uppercase())
            .unwrap_or_else(|| {
                full_path
                    .extension()
                    .map(|value| value.to_string_lossy().to_ascii_uppercase())
                    .unwrap_or_default()
            });

        let bytes = fs::read(&full_path).map_err(|error| error.to_string())?;
        let is_animated = is_animated(&bytes, &format);
        let mut width = 0;
        let mut height = 0;
        let mut p_hash = None;
        let mut d_hash = None;

        if let Ok(image) = decode_oriented(&bytes) {
            let (w, h) = image.dimensions();
            width = w as i32;
            height = h as i32;
            if w == 0
                || h == 0
                || w > MAXIMUM_IMAGE_DIMENSION
                || h > MAXIMUM_IMAGE_DIMENSION
                || (w as u64) * (h as u64) > MAXIMUM_DECODED_PIXELS
            {
                return Err(format!(
                    "Image dimensions are outside the supported limit ({w}x{h})."
                ));
            }
            if !is_animated {
                let normalized = normalize(&image);
                p_hash = Some(compute_p_hash(&normalized));
                d_hash = Some(compute_d_hash(&normalized));
            }
        } else if !is_animated {
            return Err("The file is not a supported image.".into());
        }

        let after = fs::metadata(&full_path).map_err(|error| error.to_string())?;
        if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
            return Err("The file changed while it was being hashed. Run the scan again.".into());
        }

        Ok(DuplicateFileRecord {
            full_path,
            size_bytes: length_before,
            last_write_time_utc: last_write,
            sha256,
            p_hash,
            d_hash,
            is_animated,
            width,
            height,
            format,
        })
    }
}

/// Decodes an image and applies its EXIF orientation, matching the C# hasher so a
/// rotated JPEG produces the same perceptual hashes as its physically rotated copy.
fn decode_oriented(bytes: &[u8]) -> Result<DynamicImage, String> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn is_animated(bytes: &[u8], format: &str) -> bool {    if format == "GIF" {
        if let Ok(decoder) = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)) {
            use image::AnimationDecoder;
            if let Ok(frames) = decoder.into_frames().collect_frames() {
                return frames.len() > 1;
            }
        }
    }
    false
}

/// Resize preserving aspect ratio into a 32x32 white canvas.
fn normalize(image: &DynamicImage) -> RgbaImage {
    let (width, height) = image.dimensions();
    let scale = (DCT_INPUT_SIZE as f64 / width as f64)
        .min(DCT_INPUT_SIZE as f64 / height as f64);
    let target_width = ((width as f64 * scale).round() as u32).max(1);
    let target_height = ((height as f64 * scale).round() as u32).max(1);
    let resized = image::imageops::resize(
        &image.to_rgba8(),
        target_width,
        target_height,
        image::imageops::FilterType::Triangle,
    );
    let mut canvas = RgbaImage::from_pixel(DCT_INPUT_SIZE, DCT_INPUT_SIZE, Rgba([255, 255, 255, 255]));
    let left = (DCT_INPUT_SIZE - target_width) / 2;
    let top = (DCT_INPUT_SIZE - target_height) / 2;
    image::imageops::overlay(&mut canvas, &resized, left as i64, top as i64);
    canvas
}

fn luminance(pixel: Rgba<u8>) -> f64 {
    (299.0 * pixel[0] as f64 + 587.0 * pixel[1] as f64 + 114.0 * pixel[2] as f64) / 1000.0
}

fn compute_d_hash(bitmap: &RgbaImage) -> u64 {
    let mut hash = 0u64;
    for y in 0..8u32 {
        for x in 0..8u32 {
            let sample_y = y * (DCT_INPUT_SIZE - 1) / 7;
            let left_x = x * (DCT_INPUT_SIZE - 1) / 8;
            let right_x = (x + 1) * (DCT_INPUT_SIZE - 1) / 8;
            let left = luminance(*bitmap.get_pixel(left_x, sample_y));
            let right = luminance(*bitmap.get_pixel(right_x, sample_y));
            if left > right {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

fn compute_p_hash(bitmap: &RgbaImage) -> u64 {
    let mut samples = [[0f64; DCT_INPUT_SIZE as usize]; DCT_INPUT_SIZE as usize];
    for y in 0..DCT_INPUT_SIZE {
        for x in 0..DCT_INPUT_SIZE {
            samples[y as usize][x as usize] = luminance(*bitmap.get_pixel(x, y));
        }
    }

    let mut coefficients = Vec::with_capacity(63);
    for v in 0..8u32 {
        for u in 0..8u32 {
            if u == 0 && v == 0 {
                continue;
            }
            let mut sum = 0.0;
            for y in 0..DCT_INPUT_SIZE {
                for x in 0..DCT_INPUT_SIZE {
                    sum += samples[y as usize][x as usize]
                        * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI
                            / (2.0 * DCT_INPUT_SIZE as f64))
                            .cos()
                        * ((2 * y + 1) as f64 * v as f64 * std::f64::consts::PI
                            / (2.0 * DCT_INPUT_SIZE as f64))
                            .cos();
                }
            }
            coefficients.push(sum);
        }
    }
    let mut ordered = coefficients.clone();
    ordered.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = ordered[ordered.len() / 2];
    let mut hash = 0u64;
    for (index, coefficient) in coefficients.iter().enumerate() {
        if *coefficient > median {
            hash |= 1u64 << index;
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use picturemobver_core::duplicates::hamming_distance;
    use std::io::Cursor;
    use std::path::PathBuf;

    fn unique_path(extension: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let index = COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "picturemobver-hasher-{}-{index}.{extension}",
            std::process::id()
        ))
    }

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    #[test]
    fn static_image_produces_sha_and_perceptual_hashes() {
        let path = unique_path("png");
        let mut image = RgbaImage::from_pixel(64, 48, Rgba([255, 255, 255, 255]));
        for y in 8..40 {
            for x in 8..52 {
                image.put_pixel(x, y, Rgba([0, 0, 139, 255]));
            }
        }
        DynamicImage::ImageRgba8(image)
            .save_with_format(&path, ImageFormat::Png)
            .unwrap();

        let result = ImageFileHasher::hash(&path).unwrap();

        assert_eq!(result.sha256.len(), 64);
        assert!(result.p_hash.is_some());
        assert!(result.d_hash.is_some());
        assert!(!result.is_animated);
        assert_eq!(result.width, 64);
        assert_eq!(result.height, 48);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn exif_rotated_jpeg_matches_physically_rotated_pixels() {
        let exif_path = unique_path("jpg");
        let rotated_path = unique_path("jpg");
        let mut source = RgbaImage::from_pixel(80, 48, Rgba([255, 255, 255, 255]));
        for y in 0..48u32 {
            for x in 0..80u32 {
                source.put_pixel(
                    x,
                    y,
                    Rgba([
                        (x * 3) as u8,
                        (y * 5) as u8,
                        ((x * 7 + y * 11) % 256) as u8,
                        255,
                    ]),
                );
            }
        }
        for y in 7..19u32 {
            for x in 8..24u32 {
                source.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        let source = DynamicImage::ImageRgba8(source);
        let source_jpeg = encode(&source, ImageFormat::Jpeg);
        std::fs::write(&exif_path, add_exif_orientation(&source_jpeg, 6)).unwrap();

        let mut rotated = source.clone();
        rotated.apply_orientation(image::metadata::Orientation::Rotate90);
        std::fs::write(&rotated_path, encode(&rotated, ImageFormat::Jpeg)).unwrap();

        let exif_hash = ImageFileHasher::hash(&exif_path).unwrap();
        let rotated_hash = ImageFileHasher::hash(&rotated_path).unwrap();

        assert_eq!(exif_hash.width, 48);
        assert_eq!(exif_hash.height, 80);
        assert!(
            hamming_distance(
                exif_hash.p_hash.unwrap(),
                rotated_hash.p_hash.unwrap()
            ) <= 8
        );
        assert!(
            hamming_distance(
                exif_hash.d_hash.unwrap(),
                rotated_hash.d_hash.unwrap()
            ) <= 10
        );
        let _ = std::fs::remove_file(&exif_path);
        let _ = std::fs::remove_file(&rotated_path);
    }

    fn add_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        // Minimal big-endian EXIF/TIFF APP1 segment with one Orientation tag (0x0112).
        let mut payload = [
            0x45, 0x78, 0x69, 0x66, 0x00, 0x00, 0x4D, 0x4D, 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08,
            0x00, 0x01, 0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ]
        .to_vec();
        payload[24] = (orientation >> 8) as u8;
        payload[25] = orientation as u8;

        let segment_length = payload.len() + 2;
        let mut result = Vec::with_capacity(jpeg.len() + payload.len() + 4);
        result.push(jpeg[0]);
        result.push(jpeg[1]);
        result.push(0xFF);
        result.push(0xE1);
        result.push((segment_length >> 8) as u8);
        result.push(segment_length as u8);
        result.extend_from_slice(&payload);
        result.extend_from_slice(&jpeg[2..]);
        result
    }
}
