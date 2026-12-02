use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use picturemobver_core::retouch::{
    InpaintingEngine, RetouchMethod, RetouchRequest, RetouchResult,
};
use std::collections::VecDeque;
use std::path::Path;

/// Local, classical inpainting. The original file is only read; output is written
/// to the explicitly supplied destination path.
///
/// The implementation follows the same shape as OpenCV's Telea/Navier-Stokes
/// algorithms: the mask is filled from its boundary inward, then optionally
/// smoothed with a diffusion pass. It has no native OpenCV dependency.
pub struct LocalInpaintingEngine;

impl LocalInpaintingEngine {
    pub fn process(request: &RetouchRequest) -> Result<RetouchResult, String> {
        if !request.source_path.is_file() {
            return Err("Source image was not found.".into());
        }
        if request.strokes.is_empty() || request.strokes.iter().all(|stroke| stroke.points.is_empty())
        {
            return Err("Paint a mask over the area to retouch first.".into());
        }
        if !request.inpaint_radius.is_finite()
            || request.inpaint_radius <= 0.0
            || request.inpaint_radius > 100.0
        {
            return Err("Inpainting radius must be between 0 and 100.".into());
        }

        let source = image::open(&request.source_path)
            .map_err(|_| "The image could not be decoded.".to_string())?;
        let (width, height) = source.dimensions();
        let has_alpha = matches!(source, DynamicImage::ImageRgba8(_) | DynamicImage::ImageLumaA8(_));
        let rgba: RgbaImage = source.to_rgba8();
        let mut mask = vec![false; (width * height) as usize];
        draw_mask(&mut mask, width, height, request);

        if !mask.iter().any(|value| *value) {
            return Err("The mask is empty. Paint over the area to retouch.".into());
        }

        let mut result = rgba.clone();
        inpaint(&mut result, &mask, width, height, request);

        if let Some(parent) = request.destination_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        result
            .save(&request.destination_path)
            .map_err(|error| format!("Could not save the result: {error}"))?;
        Ok(RetouchResult {
            output_path: request.destination_path.clone(),
            width,
            height,
            has_alpha,
        })
    }
}

impl InpaintingEngine for LocalInpaintingEngine {
    fn inpaint(&self, request: &RetouchRequest) -> Result<RetouchResult, String> {
        Self::process(request)
    }
}

fn draw_mask(
    mask: &mut [bool],
    width: u32,
    height: u32,
    request: &RetouchRequest,
) {
    for stroke in &request.strokes {
        if stroke.points.is_empty() {
            continue;
        }
        let radius = (stroke.brush_size / 2.0).round().max(1.0) as i32;
        let points: Vec<(i32, i32)> = stroke
            .points
            .iter()
            .map(|point| {
                (
                    point.x.round().clamp(0.0, width as f64 - 1.0) as i32,
                    point.y.round().clamp(0.0, height as f64 - 1.0) as i32,
                )
            })
            .collect();
        if points.len() == 1 {
            stamp(mask, width, height, points[0], radius);
            continue;
        }
        for pair in points.windows(2) {
            let (x0, y0) = pair[0];
            let (x1, y1) = pair[1];
            let dx = (x1 - x0).abs();
            let dy = (y1 - y0).abs();
            let steps = dx.max(dy).max(1);
            for step in 0..=steps {
                let x = x0 + (x1 - x0) * step / steps;
                let y = y0 + (y1 - y0) * step / steps;
                stamp(mask, width, height, (x, y), radius);
            }
        }
    }
}

fn stamp(mask: &mut [bool], width: u32, height: u32, center: (i32, i32), radius: i32) {
    let radius_sq = radius * radius;
    for y in (center.1 - radius)..=(center.1 + radius) {
        if y < 0 || y >= height as i32 {
            continue;
        }
        for x in (center.0 - radius)..=(center.0 + radius) {
            if x < 0 || x >= width as i32 {
                continue;
            }
            let dx = x - center.0;
            let dy = y - center.1;
            if dx * dx + dy * dy <= radius_sq {
                mask[(y as u32 * width + x as u32) as usize] = true;
            }
        }
    }
}

fn inpaint(
    image: &mut RgbaImage,
    mask: &[bool],
    width: u32,
    height: u32,
    request: &RetouchRequest,
) {
    let mut known: Vec<bool> = mask.iter().map(|value| !*value).collect();
    let mut queue: VecDeque<(u32, u32)> = VecDeque::new();
    let mut queued = vec![false; mask.len()];

    for y in 0..height {
        for x in 0..width {
            let index = (y * width + x) as usize;
            if known[index] {
                continue;
            }
            if neighbors(x, y, width, height)
                .into_iter()
                .any(|(nx, ny)| known[(ny * width + nx) as usize])
            {
                queue.push_back((x, y));
                queued[index] = true;
            }
        }
    }

    let radius = request.inpaint_radius.max(1.0);
    let search = radius.ceil() as i32;

    // Boundary propagation. For each masked pixel we average known pixels in a
    // square neighborhood with inverse-distance weights. This is the discrete
    // analogue of the Telea fast-marching step.
    while let Some((x, y)) = queue.pop_front() {
        let index = (y * width + x) as usize;
        if known[index] {
            continue;
        }
        let mut sum = [0f64; 4];
        let mut weight_sum = 0f64;
        for dy in -search..=search {
            let ny = y as i32 + dy;
            if ny < 0 || ny >= height as i32 {
                continue;
            }
            for dx in -search..=search {
                let nx = x as i32 + dx;
                if nx < 0 || nx >= width as i32 {
                    continue;
                }
                let neighbor_index = (ny as u32 * width + nx as u32) as usize;
                if !known[neighbor_index] {
                    continue;
                }
                let distance = ((dx * dx + dy * dy) as f64).sqrt();
                if distance > radius {
                    continue;
                }
                let weight = 1.0 / (distance + 0.5);
                let pixel = image.get_pixel(nx as u32, ny as u32);
                for channel in 0..4 {
                    sum[channel] += pixel[channel] as f64 * weight;
                }
                weight_sum += weight;
            }
        }
        if weight_sum > 0.0 {
            let pixel = Rgba([
                (sum[0] / weight_sum).round().clamp(0.0, 255.0) as u8,
                (sum[1] / weight_sum).round().clamp(0.0, 255.0) as u8,
                (sum[2] / weight_sum).round().clamp(0.0, 255.0) as u8,
                (sum[3] / weight_sum).round().clamp(0.0, 255.0) as u8,
            ]);
            image.put_pixel(x, y, pixel);
            known[index] = true;
        }
        for (nx, ny) in neighbors(x, y, width, height) {
            let neighbor_index = (ny * width + nx) as usize;
            if !known[neighbor_index] && !queued[neighbor_index] {
                queued[neighbor_index] = true;
                queue.push_back((nx, ny));
            }
        }
    }

    // A masked pixel can remain if it was completely isolated from known pixels;
    // fill it with the average of the whole image.
    let fallback = average_image(image);
    for (index, is_masked) in mask.iter().enumerate() {
        if *is_masked && !known[index] {
            image.put_pixel(
                (index as u32) % width,
                (index as u32) / width,
                fallback,
            );
        }
    }

    if request.method == RetouchMethod::NavierStokes {
        // Diffusion pass: smooth the filled area while keeping the boundary fixed.
        let iterations = (request.inpaint_radius * 3.0).round().clamp(4.0, 60.0) as u32;
        let mut buffer = image.clone();
        for _ in 0..iterations {
            for y in 1..height.saturating_sub(1) {
                for x in 1..width.saturating_sub(1) {
                    let index = (y * width + x) as usize;
                    if !mask[index] {
                        continue;
                    }
                    let mut sum = [0u32; 4];
                    for (nx, ny) in neighbors(x, y, width, height) {
                        let pixel = buffer.get_pixel(nx, ny);
                        for channel in 0..4 {
                            sum[channel] += pixel[channel] as u32;
                        }
                    }
                    let count = neighbors(x, y, width, height).len() as u32;
                    if count > 0 {
                        image.put_pixel(
                            x,
                            y,
                            Rgba([
                                (sum[0] / count) as u8,
                                (sum[1] / count) as u8,
                                (sum[2] / count) as u8,
                                (sum[3] / count) as u8,
                            ]),
                        );
                    }
                }
            }
            buffer.clone_from(image);
        }
    }
}

fn neighbors(x: u32, y: u32, width: u32, height: u32) -> Vec<(u32, u32)> {
    let mut result = Vec::with_capacity(8);
    for dy in -1i32..=1 {
        for dx in -1i32..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = x as i32 + dx;
            let ny = y as i32 + dy;
            if nx >= 0 && ny >= 0 && nx < width as i32 && ny < height as i32 {
                result.push((nx as u32, ny as u32));
            }
        }
    }
    result
}

fn average_image(image: &RgbaImage) -> Rgba<u8> {
    let mut sum = [0u64; 4];
    let count = (image.width() * image.height()).max(1) as u64;
    for pixel in image.pixels() {
        for channel in 0..4 {
            sum[channel] += pixel[channel] as u64;
        }
    }
    Rgba([
        (sum[0] / count) as u8,
        (sum[1] / count) as u8,
        (sum[2] / count) as u8,
        (sum[3] / count) as u8,
    ])
}

/// Builds the default retouch destination: `<temp>\PictureMobver\Retouch\<name>_retouched[_N].png`.
pub fn default_retouch_destination(source: &Path) -> std::path::PathBuf {
    let directory = crate::temp_directory().join("Retouch");
    let _ = std::fs::create_dir_all(&directory);
    let stem = source
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".into());
    let mut candidate = directory.join(format!("{stem}_retouched.png"));
    let mut index = 1;
    while candidate.exists() {
        candidate = directory.join(format!("{stem}_retouched_{index}.png"));
        index += 1;
    }
    candidate
}
