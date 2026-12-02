use image::{DynamicImage, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DIMENSION: u32 = 32_768;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionStatus {
    Compressed,
    BelowThreshold,
    Unsupported,
    AnimatedSkipped,
    ExistingCopy,
    NoSavings,
    Failed,
}

#[derive(Debug, Clone)]
pub struct CompressionOptions {
    pub minimum_size_bytes: u64,
    pub jpeg_quality: u8,
}

impl Default for CompressionOptions {
    fn default() -> Self {
        Self {
            minimum_size_bytes: 10 * 1024 * 1024,
            jpeg_quality: 85,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompressionResult {
    pub source_path: PathBuf,
    pub output_path: Option<PathBuf>,
    pub original_size: u64,
    pub compressed_size: u64,
    pub status: CompressionStatus,
    pub message: Option<String>,
}

impl CompressionResult {
    pub fn saved_bytes(&self) -> u64 {
        if self.status == CompressionStatus::Compressed {
            self.original_size.saturating_sub(self.compressed_size)
        } else {
            0
        }
    }

    pub fn saved_percent(&self) -> f64 {
        if self.original_size == 0 { 0.0 } else {
            self.saved_bytes() as f64 * 100.0 / self.original_size as f64
        }
    }
}

pub struct ImageCompressor;

impl ImageCompressor {
    pub fn is_supported(path: &Path) -> bool {
        matches!(
            path.extension().and_then(|value| value.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "bmp"
        )
    }

    pub fn compress(
        source_path: &Path,
        output_directory: &Path,
        options: &CompressionOptions,
    ) -> CompressionResult {
        let metadata = match fs::metadata(source_path) {
            Ok(value) => value,
            Err(error) => return failed(source_path, 0, error.to_string()),
        };
        let original_size = metadata.len();
        if original_size <= options.minimum_size_bytes {
            return result(source_path, original_size, 0, CompressionStatus::BelowThreshold, None, None);
        }
        let extension = source_path.extension().and_then(|value| value.to_str()).unwrap_or("").to_ascii_lowercase();
        if extension == "gif" {
            return result(source_path, original_size, 0, CompressionStatus::AnimatedSkipped, None, Some("Animated GIF files are not processed.".into()));
        }
        if !Self::is_supported(source_path) {
            return result(source_path, original_size, 0, CompressionStatus::Unsupported, None, None);
        }
        if extension == "webp" {
            match is_animated_webp(source_path) {
                Ok(true) => return result(source_path, original_size, 0, CompressionStatus::AnimatedSkipped, None, Some("Animated WebP files are not processed.".into())),
                Ok(false) => {}
                Err(error) => return result(source_path, original_size, 0, CompressionStatus::Unsupported, None, Some(format!("Could not inspect WebP animation metadata: {error}"))),
            }
        }
        if matches!(extension.as_str(), "jpg" | "jpeg") && jpeg_has_non_default_orientation(source_path).unwrap_or(false) {
            return result(source_path, original_size, 0, CompressionStatus::Unsupported, None, Some("Non-default EXIF orientation detected; skipped to preserve the original appearance.".into()));
        }

        let (width, height) = match image::image_dimensions(source_path) {
            Ok(value) => value,
            Err(error) => return failed(source_path, original_size, format!("Could not read image dimensions: {error}")),
        };
        let decoded_bytes = width as u64 * height as u64 * 4;
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION || decoded_bytes > MAX_DECODED_BYTES {
            return result(source_path, original_size, 0, CompressionStatus::Unsupported, None, Some("Image exceeds the 128 MiB decoded-image safety limit.".into()));
        }

        let reader = match ImageReader::open(source_path) {
            Ok(value) => value,
            Err(error) => return failed(source_path, original_size, format!("Could not open image: {error}")),
        };
        let reader = match reader.with_guessed_format() {
            Ok(value) => value,
            Err(error) => return failed(source_path, original_size, format!("Could not detect image format: {error}")),
        };
        let decoded = match reader.decode() {
            Ok(value) => value,
            Err(error) => return failed(source_path, original_size, format!("Image decoding failed: {error}")),
        };

        let output_extension = if extension == "bmp" { "png" } else { extension.as_str() };
        let stem = source_path.file_stem().and_then(|value| value.to_str()).unwrap_or("image");
        let output_name = format!("{stem}.compressed.{output_extension}");
        let _ = fs::create_dir_all(output_directory);
        let mut output_path = output_directory.join(output_name);
        if output_path.exists() {
            if let Ok(existing) = fs::metadata(&output_path) {
                if existing.len() < original_size {
                    return result(source_path, original_size, existing.len(), CompressionStatus::ExistingCopy, Some(output_path), None);
                }
            }
            let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            output_path = output_directory.join(format!("{stem}.compressed-{nonce}.{output_extension}"));
        }

        let temporary_path = output_path.with_extension(format!("{output_extension}.{}.tmp", std::process::id()));
        let encode_result = encode_image(&decoded, &temporary_path, output_extension, options.jpeg_quality);
        if let Err(error) = encode_result {
            let _ = fs::remove_file(&temporary_path);
            return failed(source_path, original_size, error);
        }
        let compressed_size = match fs::metadata(&temporary_path) {
            Ok(value) => value.len(),
            Err(error) => {
                let _ = fs::remove_file(&temporary_path);
                return failed(source_path, original_size, error.to_string());
            }
        };
        if compressed_size >= original_size {
            let _ = fs::remove_file(&temporary_path);
            return result(source_path, original_size, compressed_size, CompressionStatus::NoSavings, None, Some("Compressed image is not smaller than the original.".into()));
        }
        if let Err(error) = fs::rename(&temporary_path, &output_path) {
            let _ = fs::remove_file(&temporary_path);
            return failed(source_path, original_size, error.to_string());
        }
        result(source_path, original_size, compressed_size, CompressionStatus::Compressed, Some(output_path), None)
    }
}

fn encode_image(image: &DynamicImage, path: &Path, extension: &str, quality: u8) -> Result<(), String> {
    let file = File::create(path).map_err(|error| error.to_string())?;
    let mut writer = BufWriter::new(file);
    match extension {
        "jpg" | "jpeg" => JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100))
            .encode_image(image)
            .map_err(|error| error.to_string())?,
        "png" => image.write_to(&mut writer, ImageFormat::Png).map_err(|error| error.to_string())?,
        "webp" => image.write_to(&mut writer, ImageFormat::WebP).map_err(|error| error.to_string())?,
        "bmp" => image.write_to(&mut writer, ImageFormat::Png).map_err(|error| error.to_string())?,
        _ => return Err(format!("Unsupported output format: {extension}")),
    }
    writer.flush().map_err(|error| error.to_string())
}

fn result(
    source: &Path,
    original_size: u64,
    compressed_size: u64,
    status: CompressionStatus,
    output_path: Option<PathBuf>,
    message: Option<String>,
) -> CompressionResult {
    CompressionResult {
        source_path: source.to_path_buf(),
        output_path,
        original_size,
        compressed_size,
        status,
        message,
    }
}

fn failed(source: &Path, original_size: u64, message: String) -> CompressionResult {
    result(source, original_size, 0, CompressionStatus::Failed, None, Some(message))
}

/// Detects animated WebP without decoding the image or loading the complete file.
fn is_animated_webp(path: &Path) -> std::io::Result<bool> {
    let mut file = BufReader::new(File::open(path)?);
    let mut header = [0u8; 12];
    file.read_exact(&mut header)?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return Ok(false);
    }
    let riff_end = u32::from_le_bytes(header[4..8].try_into().unwrap()) as u64 + 8;
    loop {
        let position = file.stream_position()?;
        if position + 8 > riff_end { break; }
        let mut chunk = [0u8; 8];
        if file.read_exact(&mut chunk).is_err() { break; }
        let size = u32::from_le_bytes(chunk[4..8].try_into().unwrap()) as u64;
        if &chunk[0..4] == b"ANIM" || &chunk[0..4] == b"ANMF" {
            return Ok(true);
        }
        file.seek(SeekFrom::Current((size + (size & 1)) as i64))?;
    }
    Ok(false)
}

/// Reads EXIF orientation from JPEG APP1 segments. Re-encoding strips EXIF, so
/// non-default orientations are skipped rather than silently rotating the image.
fn jpeg_has_non_default_orientation(path: &Path) -> std::io::Result<bool> {
    let mut file = BufReader::new(File::open(path)?);
    let mut soi = [0u8; 2];
    file.read_exact(&mut soi)?;
    if soi != [0xFF, 0xD8] { return Ok(false); }
    loop {
        let mut marker_prefix = [0u8; 1];
        if file.read_exact(&mut marker_prefix).is_err() { break; }
        if marker_prefix[0] != 0xFF { continue; }
        let mut marker = [0u8; 1];
        file.read_exact(&mut marker)?;
        while marker[0] == 0xFF { file.read_exact(&mut marker)?; }
        if marker[0] == 0xD9 || marker[0] == 0xDA { break; }
        if matches!(marker[0], 0xD8 | 0x01 | 0xD0..=0xD7) { continue; }
        let mut length_bytes = [0u8; 2];
        file.read_exact(&mut length_bytes)?;
        let length = u16::from_be_bytes(length_bytes) as usize;
        if length < 2 { break; }
        let payload_length = length - 2;
        if marker[0] == 0xE1 && payload_length <= 65_533 {
            let mut payload = vec![0u8; payload_length];
            file.read_exact(&mut payload)?;
            if payload.starts_with(b"Exif\0\0") && exif_orientation(&payload[6..]).is_some_and(|value| value != 1) {
                return Ok(true);
            }
        } else {
            file.seek(SeekFrom::Current(payload_length as i64))?;
        }
    }
    Ok(false)
}

fn exif_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 { return None; }
    let little = match &tiff[0..2] { b"II" => true, b"MM" => false, _ => return None };
    let read_u16 = |offset: usize| -> Option<u16> {
        let bytes: [u8; 2] = tiff.get(offset..offset + 2)?.try_into().ok()?;
        Some(if little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) })
    };
    let read_u32 = |offset: usize| -> Option<u32> {
        let bytes: [u8; 4] = tiff.get(offset..offset + 4)?.try_into().ok()?;
        Some(if little { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) })
    };
    if read_u16(2)? != 42 { return None; }
    let ifd = read_u32(4)? as usize;
    let count = read_u16(ifd)? as usize;
    for index in 0..count {
        let entry = ifd.checked_add(2)?.checked_add(index.checked_mul(12)?)?;
        if read_u16(entry)? == 0x0112 && read_u16(entry + 2)? == 3 && read_u32(entry + 4)? == 1 {
            return read_u16(entry + 8);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_threshold_is_ten_mib() {
        assert_eq!(CompressionOptions::default().minimum_size_bytes, 10 * 1024 * 1024);
    }

    #[test]
    fn only_supported_still_image_extensions_are_selected() {
        assert!(ImageCompressor::is_supported(Path::new("large.jpg")));
        assert!(ImageCompressor::is_supported(Path::new("large.webp")));
        assert!(!ImageCompressor::is_supported(Path::new("animation.gif")));
        assert!(!ImageCompressor::is_supported(Path::new("scan.tiff")));
    }

    #[test]
    fn exact_threshold_is_skipped_without_decoding_or_creating_output() {
        let root = std::env::temp_dir().join(format!("picturemobver-compress-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = root.join("threshold.jpg");
        fs::write(&source, [1u8; 10]).unwrap();
        let output = root.join("output");
        let result = ImageCompressor::compress(
            &source,
            &output,
            &CompressionOptions { minimum_size_bytes: 10, jpeg_quality: 85 },
        );
        assert_eq!(result.status, CompressionStatus::BelowThreshold);
        assert_eq!(fs::read(&source).unwrap(), vec![1u8; 10]);
        assert!(!output.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn compression_creates_copy_and_preserves_source() {
        let root = std::env::temp_dir().join(format!("picturemobver-compress-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = root.join("noise.jpg");
        let output = root.join("compressed");
        let image = image::RgbImage::from_fn(1024, 1024, |x, y| {
            let seed = (x.wrapping_mul(73) ^ y.wrapping_mul(193) ^ (x * y)) as u8;
            image::Rgb([seed, seed.wrapping_mul(31), seed.wrapping_add(79)])
        });
        let mut file = File::create(&source).unwrap();
        JpegEncoder::new_with_quality(&mut file, 100).encode_image(&DynamicImage::ImageRgb8(image)).unwrap();
        let original = fs::read(&source).unwrap();

        let result = ImageCompressor::compress(
            &source,
            &output,
            &CompressionOptions { minimum_size_bytes: 1, jpeg_quality: 35 },
        );
        assert_eq!(result.status, CompressionStatus::Compressed);
        let compressed = result.output_path.unwrap();
        assert!(fs::metadata(&compressed).unwrap().len() < original.len() as u64);
        assert_eq!(fs::read(&source).unwrap(), original);
        let _ = fs::remove_dir_all(root);
    }
}
