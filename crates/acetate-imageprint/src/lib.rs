//! Perceptual image hashing and quality analysis for duplicate cover detection.
//!
//! Computes compact perceptual hashes (64-bit DCT pHash, 64-bit dHash, center-crop pHash,
//! and a 4×4 RGB color signature) alongside quality telemetry (estimated JPEG quality and
//! chroma subsampling from JPEG headers, 8×8 blockiness to detect heavy JPEG compression
//! even when re-saved as PNG, and high-frequency rolloff to flag likely upscales).

use std::f32::consts::PI;

use anyhow::{Context, Result};
use image::{DynamicImage, GenericImageView, GrayImage};
use serde::{Deserialize, Serialize};

const MAX_SIDE: u32 = 12_000;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

/// Perceptual fingerprint and quality telemetry for a single cover image blob.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePrint {
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    pub mime: String,
    pub phash: u64,
    pub dhash: u64,
    pub crop_phash: Option<u64>,
    /// 4×4 RGB thumbnail (16 cells × 3 bytes).
    pub color_sig: Vec<u8>,
    /// Bits per pixel (`size_bytes * 8 / (width * height)`).
    pub bpp: f32,
    /// Estimated JPEG quality (1..=100) from DQT luminance quantization table, if JPEG.
    pub jpeg_quality: Option<u8>,
    /// JPEG chroma subsampling ("4:4:4", "4:2:2", "4:2:0"), if JPEG.
    pub chroma_subsampling: Option<String>,
    /// High-frequency energy ratio (native Laplacian vs 2× downsampled Laplacian).
    /// Low values on large images indicate upscaling.
    pub hf_ratio: f32,
    /// Estimated effective shorter-side resolution in pixels from multi-scale sharpness rolloff.
    /// `None` for legacy prints computed before multi-scale analysis.
    #[serde(default)]
    pub effective_side: Option<u32>,
    /// 8×8 block boundary discontinuity ratio (~1.0 = clean, >1.20 = noticeable JPEG blocking).
    pub blockiness: f32,
    pub likely_upscaled: bool,
    pub has_jpeg_artifacts: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// Same artwork (re-encoded, resized, or slightly compressed).
    VisualDuplicate,
    /// Cropped, bordered, or noticeably altered variant of the same artwork.
    Variant,
}

impl MatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchKind::VisualDuplicate => "visual_duplicate",
            MatchKind::Variant => "variant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageMatch {
    pub kind: MatchKind,
    pub phash_dist: u8,
    pub dhash_dist: u8,
    pub color_dist: f32,
    /// Full 128×128 pixel comparison metrics when computed via [`compare_images`].
    #[serde(default)]
    pub pixel_metrics: Option<PixelMetrics>,
}

/// Computes perceptual hashes and quality telemetry from raw image bytes.
pub fn analyze_bytes(bytes: &[u8]) -> Result<ImagePrint> {
    let size_bytes = bytes.len() as u64;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("detecting image format")?;
    let format = reader.format().context("unknown image format")?;
    let mime = match format {
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::WebP => "image/webp",
        image::ImageFormat::Gif => "image/gif",
        _ => "application/octet-stream",
    }
    .to_string();

    let (jpeg_quality, chroma_subsampling) = if format == image::ImageFormat::Jpeg {
        parse_jpeg_headers(bytes)
    } else {
        (None, None)
    };

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);

    let img = reader.decode().context("decoding image")?;
    let (width, height) = img.dimensions();
    let pixels = (width as f64 * height as f64).max(1.0);
    let bpp = ((size_bytes as f64 * 8.0) / pixels) as f32;

    let small32 = fast_downsample_32x32_rgb(&img, 0, 0, width, height);
    let phash = compute_phash_from_32x32(&small32);
    let dhash = compute_dhash_from_32x32(&small32);
    let color_sig = compute_color_sig_from_32x32(&small32);

    let ar = (width.max(height) as f32) / (width.min(height).max(1) as f32);
    let crop_phash = if ar > 1.12 {
        let side = width.min(height);
        let x = (width - side) / 2;
        let y = (height - side) / 2;
        let crop32 = fast_downsample_32x32_rgb(&img, x, y, side, side);
        Some(compute_phash_from_32x32(&crop32))
    } else {
        None
    };

    let min_side = width.min(height);
    let r_32 = sharpness_ratio_32x32(&small32);
    let patches = sample_luma_patches(&img, width, height);
    let (hf_ratio, effective_side, blockiness) = if !patches.is_empty() {
        let (hf, eff) = estimate_sharpness_and_effective_side(&patches, min_side, r_32);
        let blk = compute_blockiness_patches(&patches);
        (hf, Some(eff), blk)
    } else {
        (1.0, Some(min_side), 1.0)
    };

    // Flag likely upscaled when a large image (>= 800px) has an estimated effective resolution
    // substantially below its nominal dimensions (>= 1.45× upscale).
    let upscale_ratio = effective_side.map_or(1.0, |eff| (min_side as f32) / (eff.max(1) as f32));
    let likely_upscaled = min_side >= 800 && upscale_ratio >= 1.45;
    let has_jpeg_artifacts = if mime == "image/jpeg" {
        let vis = (640.0 / (min_side.max(640) as f32)).sqrt();
        jpeg_quality.is_some_and(|q| q < 72) || (blockiness - 1.0) * vis >= 0.45
    } else {
        blockiness >= 1.22
    };

    Ok(ImagePrint {
        width,
        height,
        size_bytes,
        mime,
        phash,
        dhash,
        crop_phash,
        color_sig,
        bpp,
        jpeg_quality,
        chroma_subsampling,
        hf_ratio,
        effective_side,
        blockiness,
        likely_upscaled,
        has_jpeg_artifacts,
    })
}

/// Compact, cache-friendly subset of `ImagePrint` for fast O(N²) candidate filtering.
/// Fits in 24 bytes with zero heap indirection.
#[derive(Debug, Clone, Copy)]
pub struct FastKey {
    pub phash: u64,
    pub dhash: u64,
    pub crop_phash: u64,
    pub has_crop: bool,
}

impl FastKey {
    pub fn from_print(p: &ImagePrint) -> Self {
        Self {
            phash: p.phash,
            dhash: p.dhash,
            crop_phash: p.crop_phash.unwrap_or(0),
            has_crop: p.crop_phash.is_some(),
        }
    }

    /// Ultra-fast rejection check (~1 ns) that eliminates >99.99% of non-matching pairs
    /// without touching `color_sig` or floating-point math.
    #[inline(always)]
    pub fn is_candidate(self, other: Self) -> bool {
        if (self.phash ^ other.phash).count_ones() <= 10 && (self.dhash ^ other.dhash).count_ones() <= 14 {
            return true;
        }
        if self.has_crop && (self.crop_phash ^ other.phash).count_ones() <= 6 {
            return true;
        }
        if other.has_crop && (other.crop_phash ^ self.phash).count_ones() <= 6 {
            return true;
        }
        if self.has_crop && other.has_crop && (self.crop_phash ^ other.crop_phash).count_ones() <= 6 {
            return true;
        }
        false
    }
}

/// Median-thresholded 63-bit DCT pHash has ~31 bits set on any non-flat image.
/// Very low popcount indicates a solid or nearly flat image that would spuriously collide.
#[inline(always)]
fn is_degenerate_phash(h: u64) -> bool {
    h.count_ones() < 12
}

/// Decodes raw image bytes with the same dimension and allocation limits as `analyze_bytes`.
pub fn decode_bytes(bytes: &[u8]) -> Result<DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("detecting image format")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    reader.decode().context("decoding image")
}

/// High-resolution visual comparison result computed from properly downsampled 128×128 RGB frames.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PixelMetrics {
    pub ssim: f32,
    pub p02_ssim: f32,
    pub mae: f32,
    pub mean_chroma: f32,
    pub p98_chroma: f32,
}

/// Returns true when two covers are practically indistinguishable: tight 128×128 pixel
/// match, matching `has_jpeg_artifacts`, and either:
/// - exact same nominal dimensions and `likely_upscaled` flag, or
/// - at least one side is `likely_upscaled` and their estimated `effective_side` values
///   agree within 1.15× (same low-res source upscaled differently).
///
/// Intentionally separate from [`quality_score`]: this answers whether two images carry
/// the same visual detail, not which one scores higher.
pub fn is_practically_identical(a: &ImagePrint, b: &ImagePrint, m: &PixelMetrics) -> bool {
    let pixels_match =
        m.ssim >= 0.985 && m.p02_ssim >= 0.95 && m.mae <= 2.5 && m.mean_chroma <= 3.0 && m.p98_chroma <= 10.0;
    if !pixels_match || a.has_jpeg_artifacts != b.has_jpeg_artifacts {
        return false;
    }
    if a.width == b.width && a.height == b.height && a.likely_upscaled == b.likely_upscaled {
        return true;
    }
    if (a.likely_upscaled || b.likely_upscaled)
        && let (Some(ea), Some(eb)) = (a.effective_side, b.effective_side)
    {
        let lo = ea.min(eb).max(1) as f32;
        let hi = ea.max(eb) as f32;
        return hi / lo <= 1.15;
    }
    false
}

fn format_rank(mime: &str) -> u8 {
    match mime {
        "image/png" => 2,
        "image/webp" => 1,
        _ => 0,
    }
}

/// Picks the preferred cover to keep when two covers are practically identical.
///
/// Orders by native over upscaled (`!likely_upscaled`), then lossless/better format
/// (`PNG > WebP > JPEG/other`), then lower file size (avoids keeping bloated re-encodes
/// or larger upscales of the same effective resolution), then higher existing usage count.
/// Returns `Ordering::Greater` if `a` wins, `Ordering::Less` if `b` wins, or
/// `Ordering::Equal` when the caller should fall back to a deterministic tiebreaker.
pub fn pick_identical_winner(a: &ImagePrint, a_uses: u64, b: &ImagePrint, b_uses: u64) -> std::cmp::Ordering {
    (!a.likely_upscaled)
        .cmp(&(!b.likely_upscaled))
        .then_with(|| format_rank(&a.mime).cmp(&format_rank(&b.mime)))
        .then_with(|| b.size_bytes.cmp(&a.size_bytes))
        .then_with(|| a_uses.cmp(&b_uses))
}

fn compute_128x128_metrics(a: &image::RgbImage, b: &image::RgbImage) -> PixelMetrics {
    const W: u32 = 128;
    const H: u32 = 128;
    const BLK: u32 = 8;
    const C1: f32 = 6.5025; // (0.01 * 255)^2
    const C2: f32 = 58.5225; // (0.03 * 255)^2

    let mut abs_err_sum = 0.0f64;
    let block_count = ((W / BLK) * (H / BLK)) as usize;
    let mut block_ssims = Vec::with_capacity(block_count);
    let mut block_chromas = Vec::with_capacity(block_count);

    for by in (0..H).step_by(BLK as usize) {
        for bx in (0..W).step_by(BLK as usize) {
            let mut sum_x = 0.0f32;
            let mut sum_y = 0.0f32;
            let mut sum_x2 = 0.0f32;
            let mut sum_y2 = 0.0f32;
            let mut sum_xy = 0.0f32;
            let mut chroma_sum = 0.0f32;
            let n = (BLK * BLK) as f32;

            for dy in 0..BLK {
                for dx in 0..BLK {
                    let pa = a.get_pixel(bx + dx, by + dy);
                    let pb = b.get_pixel(bx + dx, by + dy);
                    abs_err_sum += (pa[0] as f32 - pb[0] as f32).abs() as f64
                        + (pa[1] as f32 - pb[1] as f32).abs() as f64
                        + (pa[2] as f32 - pb[2] as f32).abs() as f64;
                    let la = rgb_to_luma(pa[0], pa[1], pa[2]);
                    let lb = rgb_to_luma(pb[0], pb[1], pb[2]);
                    sum_x += la;
                    sum_y += lb;
                    sum_x2 += la * la;
                    sum_y2 += lb * lb;
                    sum_xy += la * lb;

                    // Chroma vector (R - Y, G - Y, B - Y) catches color-graded or
                    // re-tinted covers whose luminance SSIM remains high.
                    let dcr = (pa[0] as f32 - la) - (pb[0] as f32 - lb);
                    let dcg = (pa[1] as f32 - la) - (pb[1] as f32 - lb);
                    let dcb = (pa[2] as f32 - la) - (pb[2] as f32 - lb);
                    chroma_sum += (dcr * dcr + dcg * dcg + dcb * dcb).sqrt();
                }
            }

            let mu_x = sum_x / n;
            let mu_y = sum_y / n;
            let var_x = (sum_x2 / n - mu_x * mu_x).max(0.0);
            let var_y = (sum_y2 / n - mu_y * mu_y).max(0.0);
            let cov_xy = sum_xy / n - mu_x * mu_y;

            let num = (2.0 * mu_x * mu_y + C1) * (2.0 * cov_xy + C2);
            let den = (mu_x * mu_x + mu_y * mu_y + C1) * (var_x + var_y + C2);
            let ssim = if den > 0.0 { num / den } else { 1.0 };
            block_ssims.push(ssim.clamp(-1.0, 1.0));
            block_chromas.push(chroma_sum / n);
        }
    }

    let ssim_sum: f32 = block_ssims.iter().copied().sum();
    let mean_ssim = ssim_sum / block_ssims.len().max(1) as f32;
    let chroma_sum: f32 = block_chromas.iter().copied().sum();
    let mean_chroma = chroma_sum / block_chromas.len().max(1) as f32;
    block_ssims.sort_by(|x, y| x.total_cmp(y));
    block_chromas.sort_by(|x, y| x.total_cmp(y));
    let p02_idx = ((block_ssims.len() as f32 * 0.02).floor() as usize).min(block_ssims.len().saturating_sub(1));
    let p98_idx = ((block_chromas.len() as f32 * 0.98).floor() as usize).min(block_chromas.len().saturating_sub(1));
    let p02_ssim = block_ssims[p02_idx];
    let p98_chroma = block_chromas[p98_idx];
    let mae = (abs_err_sum / (W as f64 * H as f64 * 3.0)) as f32;

    PixelMetrics {
        ssim: mean_ssim,
        p02_ssim,
        mae,
        mean_chroma,
        p98_chroma,
    }
}

/// Compact pre-downsampled cover image ready for repeated 128×128 pair comparisons.
///
/// Retains only the 128×128 RGB frame (~48 KiB) plus precomputed 32×32 perceptual hashes
/// and color signature, so a cover participating in many same-owner pairs is read, decoded,
/// and resized once without keeping full-resolution frames in RAM.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    width: u32,
    height: u32,
    rgb_128: image::RgbImage,
    phash: u64,
    dhash: u64,
    color_sig: Vec<u8>,
}

impl PreparedImage {
    /// Downsamples an already-decoded image for repeated calls to [`compare_prepared`].
    pub fn from_image(img: &DynamicImage) -> Self {
        let (width, height) = img.dimensions();
        let resized = image::imageops::resize(img, 128, 128, image::imageops::FilterType::Triangle);
        let rgb_128 = DynamicImage::ImageRgba8(resized).to_rgb8();
        let small = fast_downsample_32x32_rgb(img, 0, 0, width, height);
        Self {
            width,
            height,
            rgb_128,
            phash: compute_phash_from_32x32(&small),
            dhash: compute_dhash_from_32x32(&small),
            color_sig: compute_color_sig_from_32x32(&small),
        }
    }

    /// Decodes raw image bytes with the standard limits and prepares them for comparison.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let img = decode_bytes(bytes)?;
        Ok(Self::from_image(&img))
    }
}

/// Compares two pre-prepared cover images using the same 128×128 metrics and thresholds
/// as [`compare_images`].
pub fn compare_prepared(a: &PreparedImage, b: &PreparedImage) -> Option<ImageMatch> {
    let ar_a = (a.width as f32) / (a.height.max(1) as f32);
    let ar_b = (b.width as f32) / (b.height.max(1) as f32);
    let ar_ratio = ar_a.max(ar_b) / ar_a.min(ar_b).max(0.01);

    if ar_ratio > 1.06 {
        return None;
    }

    let m = compute_128x128_metrics(&a.rgb_128, &b.rgb_128);
    if m.ssim >= 0.94
        && m.p02_ssim >= 0.85
        && m.mae <= 8.0
        && m.mean_chroma <= 12.0
        && m.p98_chroma <= 35.0
    {
        let phash_dist = (a.phash ^ b.phash).count_ones() as u8;
        let dhash_dist = (a.dhash ^ b.dhash).count_ones() as u8;
        let color_dist = color_distance(&a.color_sig, &b.color_sig);
        return Some(ImageMatch {
            kind: MatchKind::VisualDuplicate,
            phash_dist,
            dhash_dist,
            color_dist,
            pixel_metrics: Some(m),
        });
    }

    None
}

/// Compares two decoded images directly at 128×128 using area/bilinear downsampling,
/// mean luminance SSIM, 2nd-percentile block SSIM (to catch localized edits like badges
/// or different text), RGB MAE, and mean / 98th-percentile block chroma distance (to
/// reject re-tinted or color-graded covers with matching structure). Only flags exact
/// visual duplicates (re-encoded, resized, or slightly compressed copies of the same
/// artwork); distinct variants are intentionally ignored.
pub fn compare_images(img_a: &DynamicImage, img_b: &DynamicImage) -> Option<ImageMatch> {
    let (wa, ha) = img_a.dimensions();
    let (wb, hb) = img_b.dimensions();
    let ar_a = (wa as f32) / (ha.max(1) as f32);
    let ar_b = (wb as f32) / (hb.max(1) as f32);
    let ar_ratio = ar_a.max(ar_b) / ar_a.min(ar_b).max(0.01);

    if ar_ratio > 1.06 {
        return None;
    }

    let ra = image::imageops::resize(img_a, 128, 128, image::imageops::FilterType::Triangle);
    let rb = image::imageops::resize(img_b, 128, 128, image::imageops::FilterType::Triangle);
    let ra_rgb = DynamicImage::ImageRgba8(ra).to_rgb8();
    let rb_rgb = DynamicImage::ImageRgba8(rb).to_rgb8();
    let m = compute_128x128_metrics(&ra_rgb, &rb_rgb);

    if m.ssim >= 0.94
        && m.p02_ssim >= 0.85
        && m.mae <= 8.0
        && m.mean_chroma <= 12.0
        && m.p98_chroma <= 35.0
    {
        let small_a = fast_downsample_32x32_rgb(img_a, 0, 0, wa, ha);
        let small_b = fast_downsample_32x32_rgb(img_b, 0, 0, wb, hb);
        let phash_dist = (compute_phash_from_32x32(&small_a) ^ compute_phash_from_32x32(&small_b)).count_ones() as u8;
        let dhash_dist = (compute_dhash_from_32x32(&small_a) ^ compute_dhash_from_32x32(&small_b)).count_ones() as u8;
        let color_dist = color_distance(&compute_color_sig_from_32x32(&small_a), &compute_color_sig_from_32x32(&small_b));
        return Some(ImageMatch {
            kind: MatchKind::VisualDuplicate,
            phash_dist,
            dhash_dist,
            color_dist,
            pixel_metrics: Some(m),
        });
    }

    None
}

/// Compares two prints and returns a match if they are visually duplicate or variants.
pub fn compare(a: &ImagePrint, b: &ImagePrint) -> Option<ImageMatch> {
    let phash_dist = (a.phash ^ b.phash).count_ones() as u8;
    let dhash_dist = (a.dhash ^ b.dhash).count_ones() as u8;

    let deg_a = is_degenerate_phash(a.phash);
    let deg_b = is_degenerate_phash(b.phash);

    if deg_a || deg_b {
        // Solid / near-flat covers only match if both are flat with virtually identical color.
        if deg_a && deg_b && phash_dist == 0 && dhash_dist == 0 {
            let color_dist = color_distance(&a.color_sig, &b.color_sig);
            let ar_a = (a.width as f32) / (a.height.max(1) as f32);
            let ar_b = (b.width as f32) / (b.height.max(1) as f32);
            let ar_ratio = ar_a.max(ar_b) / ar_a.min(ar_b).max(0.01);
            if color_dist <= 8.0 && ar_ratio <= 1.08 {
                return Some(ImageMatch {
                    kind: MatchKind::VisualDuplicate,
                    phash_dist,
                    dhash_dist,
                    color_dist,
                    pixel_metrics: None,
                });
            }
        }
        return None;
    }

    if phash_dist <= 10 && dhash_dist <= 14 {
        let color_dist = color_distance(&a.color_sig, &b.color_sig);
        let ar_a = (a.width as f32) / (a.height.max(1) as f32);
        let ar_b = (b.width as f32) / (b.height.max(1) as f32);
        let ar_ratio = ar_a.max(ar_b) / ar_a.min(ar_b).max(0.01);

        if phash_dist <= 6 && dhash_dist <= 10 && color_dist <= 22.0 && ar_ratio <= 1.08 {
            return Some(ImageMatch {
                kind: MatchKind::VisualDuplicate,
                phash_dist,
                dhash_dist,
                color_dist,
                pixel_metrics: None,
            });
        }
        if color_dist <= 32.0 {
            return Some(ImageMatch {
                kind: MatchKind::Variant,
                phash_dist,
                dhash_dist,
                color_dist,
                pixel_metrics: None,
            });
        }
    }

    // Center-square crop match (e.g. 16:9 YouTube thumbnail vs 1:1 square album cover).
    let crop_a = a.crop_phash.filter(|&c| !is_degenerate_phash(c));
    let crop_b = b.crop_phash.filter(|&c| !is_degenerate_phash(c));
    let crop_dists = [
        crop_a.map(|c| (c ^ b.phash).count_ones() as u8),
        crop_b.map(|c| (c ^ a.phash).count_ones() as u8),
        match (crop_a, crop_b) {
            (Some(ca), Some(cb)) => Some((ca ^ cb).count_ones() as u8),
            _ => None,
        },
    ];
    if let Some(best_crop) = crop_dists.into_iter().flatten().min()
        && best_crop <= 6
        && center_color_distance(&a.color_sig, &b.color_sig) <= 36.0
    {
        let color_dist = color_distance(&a.color_sig, &b.color_sig);
        return Some(ImageMatch {
            kind: MatchKind::Variant,
            phash_dist: best_crop,
            dhash_dist,
            color_dist,
            pixel_metrics: None,
        });
    }

    None
}

/// Computes a heuristic quality score for ranking candidate A vs B (higher = better).
/// Used only as a UI recommendation; never auto-merges.
pub fn quality_score(p: &ImagePrint, has_sources: bool) -> f32 {
    let min_side = p.width.min(p.height) as f32;
    let eff_side = p.effective_side.map(|s| s as f32).unwrap_or_else(|| {
        if p.likely_upscaled {
            min_side * p.hf_ratio.clamp(0.25, 0.85)
        } else {
            min_side
        }
    });
    let mut score = (eff_side.min(3000.0) / 100.0).ln_1p() * 25.0;

    // Modest upscale penalty so a native image beats an upscaled copy of the same
    // effective resolution, without overriding a genuinely higher effective resolution
    // (which is already reflected in `eff_side`).
    if p.likely_upscaled {
        let ratio = (min_side / eff_side.max(1.0)).max(1.0);
        score -= (ratio.log2() * 2.5).clamp(1.5, 7.5);
    }
    if p.blockiness > 1.20 {
        // 8×8 JPEG blocks occupy a much smaller fraction of the artwork at high
        // resolutions, and the boundary/interior gradient ratio is naturally inflated
        // when pixel-to-pixel interior gradients are finer. Weight by relative block
        // size and cap so normal Q75 high-res masters aren't ranked below thumbnails.
        let vis = 640.0 / min_side.max(640.0);
        score -= ((p.blockiness - 1.20) * 20.0 * vis).min(12.0);
    }

    // Format & compression quality.
    if p.mime == "image/png" || p.mime == "image/webp" {
        if !p.has_jpeg_artifacts {
            score += 8.0;
        }
    } else if let Some(q) = p.jpeg_quality {
        score += (q as f32 - 75.0) * 0.35;
        if p.chroma_subsampling.as_deref() == Some("4:4:4") {
            score += 3.0;
        }
    }

    // Modest bonus for higher bits-per-pixel (capped) and known provenance.
    score += p.bpp.min(8.0) * 1.2;
    if has_sources {
        score += 4.0;
    }
    score
}

/// Fast O(1)-work box-sampled 32×32 RGB downsample of a region `(x0, y0, rw, rh)`.
/// Samples a 4×4 sub-grid inside each of the 32×32 cells (16,384 pixel reads total,
/// independent of image resolution — ~20× faster than full-image resampling on 3000×3000).
fn fast_downsample_32x32_rgb(img: &DynamicImage, x0: u32, y0: u32, rw: u32, rh: u32) -> [[(u8, u8, u8); 32]; 32] {
    let mut out = [[(0u8, 0u8, 0u8); 32]; 32];
    let rw = rw.max(1);
    let rh = rh.max(1);
    for (cy, row) in out.iter_mut().enumerate() {
        for (cx, cell) in row.iter_mut().enumerate() {
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            for sy in 0..4u32 {
                let py = y0 + (((cy as u64 * 4 + sy as u64) * rh as u64) / 128) as u32;
                let py = py.min(y0 + rh - 1);
                for sx in 0..4u32 {
                    let px = x0 + (((cx as u64 * 4 + sx as u64) * rw as u64) / 128) as u32;
                    let px = px.min(x0 + rw - 1);
                    let p = img.get_pixel(px, py);
                    r_sum += p[0] as u32;
                    g_sum += p[1] as u32;
                    b_sum += p[2] as u32;
                }
            }
            *cell = ((r_sum / 16) as u8, (g_sum / 16) as u8, (b_sum / 16) as u8);
        }
    }
    out
}

#[inline]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> f32 {
    0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32
}

/// 64-bit DCT perceptual hash from a 32×32 RGB grid (2D DCT → top-left 8×8 excluding DC).
fn compute_phash_from_32x32(small: &[[(u8, u8, u8); 32]; 32]) -> u64 {
    let mut grid = [[0.0f32; 32]; 32];
    for (y, row) in grid.iter_mut().enumerate() {
        for (x, cell) in row.iter_mut().enumerate() {
            let (r, g, b) = small[y][x];
            *cell = rgb_to_luma(r, g, b);
        }
    }

    // Precompute cosine table for 32-point DCT (only need first 8 output frequencies).
    let mut cos = [[0.0f32; 32]; 8];
    for (k, row) in cos.iter_mut().enumerate() {
        for (n, cell) in row.iter_mut().enumerate() {
            *cell = ((2.0 * n as f32 + 1.0) * k as f32 * PI / 64.0).cos();
        }
    }

    // Row-wise 1D DCT (first 8 columns).
    let mut tmp = [[0.0f32; 8]; 32];
    for y in 0..32 {
        for u in 0..8 {
            let mut sum = 0.0f32;
            for x in 0..32 {
                sum += grid[y][x] * cos[u][x];
            }
            tmp[y][u] = sum;
        }
    }

    // Column-wise 1D DCT (first 8 rows).
    let mut vals = [0.0f32; 64];
    for v in 0..8 {
        for u in 0..8 {
            let mut sum = 0.0f32;
            for y in 0..32 {
                sum += tmp[y][u] * cos[v][y];
            }
            vals[v * 8 + u] = sum;
        }
    }

    // Median of the 63 AC coefficients (skip DC at index 0).
    let mut ac = vals[1..].to_vec();
    ac.sort_by(|a, b| a.total_cmp(b));
    let median = ac[ac.len() / 2];

    let mut hash = 0u64;
    for (i, &v) in vals.iter().enumerate() {
        if i == 0 {
            continue;
        }
        if v > median {
            hash |= 1u64 << i;
        }
    }
    hash
}

/// 64-bit horizontal difference hash (9×8 grayscale) derived from the 32×32 RGB grid.
fn compute_dhash_from_32x32(small: &[[(u8, u8, u8); 32]; 32]) -> u64 {
    let mut row_vals = [[0.0f32; 9]; 8];
    for (y, row) in row_vals.iter_mut().enumerate() {
        let y0 = y * 4;
        let y1 = y0 + 4;
        for (x, cell) in row.iter_mut().enumerate() {
            let x0 = (x * 32) / 9;
            let x1 = (((x + 1) * 32) / 9).max(x0 + 1);
            let mut sum = 0.0f32;
            let mut cnt = 0u32;
            for row_s in &small[y0..y1] {
                for &(r, g, b) in &row_s[x0..x1] {
                    sum += rgb_to_luma(r, g, b);
                    cnt += 1;
                }
            }
            *cell = sum / cnt.max(1) as f32;
        }
    }
    let mut hash = 0u64;
    let mut bit = 0;
    for row in &row_vals {
        for x in 0..8 {
            if row[x] > row[x + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

/// 4×4 RGB average thumbnail (48 bytes) derived from the 32×32 RGB grid.
fn compute_color_sig_from_32x32(small: &[[(u8, u8, u8); 32]; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    for cy in 0..4 {
        for cx in 0..4 {
            let (mut r_sum, mut g_sum, mut b_sum) = (0u32, 0u32, 0u32);
            for row_s in &small[(cy * 8)..((cy + 1) * 8)] {
                for &(r, g, b) in &row_s[(cx * 8)..((cx + 1) * 8)] {
                    r_sum += r as u32;
                    g_sum += g as u32;
                    b_sum += b as u32;
                }
            }
            out.push((r_sum / 64) as u8);
            out.push((g_sum / 64) as u8);
            out.push((b_sum / 64) as u8);
        }
    }
    out
}

/// Mean per-cell RGB Euclidean distance between two 4×4 color signatures.
pub fn color_distance(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != 48 || b.len() != 48 {
        return 0.0;
    }
    let mut sum = 0.0f32;
    for i in 0..16 {
        let dr = a[i * 3] as f32 - b[i * 3] as f32;
        let dg = a[i * 3 + 1] as f32 - b[i * 3 + 1] as f32;
        let db = a[i * 3 + 2] as f32 - b[i * 3 + 2] as f32;
        sum += (dr * dr + dg * dg + db * db).sqrt();
    }
    sum / 16.0
}

/// Mean per-cell RGB Euclidean distance between the central 2×2 cells of two 4×4 color signatures.
/// Used to verify color consistency on center-crop matches (ignoring letterboxed/pillarboxed borders).
fn center_color_distance(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != 48 || b.len() != 48 {
        return 0.0;
    }
    // Center 2×2 cells in row-major 4×4 grid: (1,1)=5, (2,1)=6, (1,2)=9, (2,2)=10.
    const CENTER_CELLS: [usize; 4] = [5, 6, 9, 10];
    let mut sum = 0.0f32;
    for &i in &CENTER_CELLS {
        let dr = a[i * 3] as f32 - b[i * 3] as f32;
        let dg = a[i * 3 + 1] as f32 - b[i * 3 + 1] as f32;
        let db = a[i * 3 + 2] as f32 - b[i * 3 + 2] as f32;
        sum += (dr * dr + dg * dg + db * db).sqrt();
    }
    sum / 4.0
}

/// Samples a 3×3 grid of 8px-aligned 192×192 luma patches for large images (covering the
/// center, rule-of-thirds regions, and edges without decoding the full image to luma), or a
/// single centered window up to 512×512 for smaller images.
fn sample_luma_patches(img: &DynamicImage, width: u32, height: u32) -> Vec<GrayImage> {
    if width >= 768 && height >= 768 {
        let ps = 256u32;
        let xs = [width / 5, width / 2, (width * 4) / 5];
        let ys = [height / 5, height / 2, (height * 4) / 5];
        let mut out = Vec::with_capacity(9);
        for cy in ys {
            for cx in xs {
                let x0 = ((cx.saturating_sub(ps / 2)).min(width - ps) / 8) * 8;
                let y0 = ((cy.saturating_sub(ps / 2)).min(height - ps) / 8) * 8;
                out.push(img.crop_imm(x0, y0, ps, ps).to_luma8());
            }
        }
        out
    } else {
        let cw = (width.min(512) / 8) * 8;
        let ch = (height.min(512) / 8) * 8;
        if cw >= 32 && ch >= 32 {
            let x0 = ((width - cw) / 2 / 8) * 8;
            let y0 = ((height - ch) / 2 / 8) * 8;
            vec![img.crop_imm(x0, y0, cw, ch).to_luma8()]
        } else {
            Vec::new()
        }
    }
}

struct LumaF32 {
    w: usize,
    h: usize,
    data: Vec<f32>,
}

impl LumaF32 {
    fn from_gray(img: &GrayImage) -> Self {
        let (w, h) = img.dimensions();
        let data = img.as_raw().iter().map(|&v| v as f32).collect();
        Self { w: w as usize, h: h as usize, data }
    }

    fn downsample_2x(&self) -> Self {
        let hw = self.w / 2;
        let hh = self.h / 2;
        let mut out = Vec::with_capacity(hw * hh);
        for y in 0..hh {
            let r0 = (y * 2) * self.w;
            let r1 = r0 + self.w;
            for x in 0..hw {
                let x2 = x * 2;
                let avg = 0.25 * (self.data[r0 + x2] + self.data[r0 + x2 + 1] + self.data[r1 + x2] + self.data[r1 + x2 + 1]);
                out.push(avg);
            }
        }
        Self { w: hw, h: hh, data: out }
    }

    /// Returns `(raw_lap_sum, clean_lap_sum, grad_sum, count)` over interior pixels.
    ///
    /// For each pixel, `lap = |4c - n - s - l - r|` and `grad = |c-n| + |c-s| + |c-l| + |c-r|`.
    /// By the triangle inequality `0 <= lap <= grad`, and on a monotonic ramp of width `s` pixels
    /// `sum(lap) / sum(grad) = 1 / s` — invariant to image resolution, edge density, global
    /// contrast, and linear background gradients. Subtracting a 2.0 quantization floor from
    /// `lap` suppresses 1-unit u8 staircase noise on heavily blurred smooth ramps.
    fn lap_and_grad_stats(&self) -> (f64, f64, f64, u64) {
        if self.w < 3 || self.h < 3 {
            return (0.0, 0.0, 0.0, 0);
        }
        let mut raw_lap_sum = 0.0f64;
        let mut clean_lap_sum = 0.0f64;
        let mut grad_sum = 0.0f64;
        let mut count = 0u64;
        for y in 1..(self.h - 1) {
            let row = y * self.w;
            let prev = row - self.w;
            let next = row + self.w;
            for x in 1..(self.w - 1) {
                let c = self.data[row + x];
                let n = self.data[prev + x];
                let s = self.data[next + x];
                let l = self.data[row + x - 1];
                let r = self.data[row + x + 1];
                let lap = (4.0 * c - n - s - l - r).abs();
                let grad = (c - n).abs() + (c - s).abs() + (c - l).abs() + (c - r).abs();
                raw_lap_sum += lap as f64;
                clean_lap_sum += (lap - 2.0).max(0.0) as f64;
                grad_sum += grad as f64;
                count += 1;
            }
        }
        (raw_lap_sum, clean_lap_sum, grad_sum, count)
    }
}

/// Dimensionless scale-invariant edge sharpness ratio (`clean_lap / grad`) on the
/// full-image 32×32 luma thumbnail. Serves as the coarse full-artwork reference so
/// heavily blurred high-res covers (where local patches are smooth across all octaves)
/// are caught without penalizing sharp high-res images with sparse edges.
fn sharpness_ratio_32x32(small: &[[(u8, u8, u8); 32]; 32]) -> f32 {
    let mut data = Vec::with_capacity(32 * 32);
    for row in small {
        for &(r, g, b) in row {
            data.push(rgb_to_luma(r, g, b));
        }
    }
    let img = LumaF32 { w: 32, h: 32, data };
    let (_, clean_lap, grad, count) = img.lap_and_grad_stats();
    if count == 0 || grad / (count as f64) < 1.0 {
        0.0
    } else {
        (clean_lap / grad) as f32
    }
}

/// Estimates both the native 1×/2× `hf_ratio` and the effective shorter-side resolution
/// by walking a multi-scale 2× box-downsample pyramid independently for each sampled patch
/// using the scale-invariant edge sharpness ratio `sum(clean_lap) / sum(grad)`, anchored
/// against the full-image 32×32 ratio (`r_32`).
///
/// Evaluating each patch independently across its own dyadic pyramid and aggregating the
/// sharpest active patches ensures photographs with shallow depth of field or large smooth
/// backgrounds keep their true in-focus resolution, while genuinely upscaled or globally
/// blurred images have no sharp patches anywhere at native scale.
fn estimate_sharpness_and_effective_side(patches: &[GrayImage], min_side: u32, r_32: f32) -> (f32, u32) {
    let mut lap0_sum = 0.0f64;
    let mut lap0_cnt = 0u64;
    let mut lap1_sum = 0.0f64;
    let mut lap1_cnt = 0u64;
    let mut patch_results: Vec<(f64, f32)> = Vec::with_capacity(patches.len());

    // Cap `r_32`'s reference contribution at 0.70: on a tiny 32×32 grid almost every pixel is
    // an edge/extremum so `r_32` approaches ~0.95 even when natural sharp patches plateau at
    // ~0.55–0.70. Capping keeps `r_32` effective for heavily blurred covers (where all local
    // levels stay well below 0.40) without dragging down sharp high-res artwork.
    let coarse_ref = r_32.min(0.70);
    const SHARPNESS_THRESHOLD: f32 = 0.55;

    for gray in patches {
        let mut cur = LumaF32::from_gray(gray);
        let mut level_ratios: Vec<f32> = Vec::with_capacity(6);
        let mut max_mean_grad = 0.0f64;

        for level in 0..6 {
            if cur.w < 16 || cur.h < 16 {
                break;
            }
            let (rl, cl, g, c) = cur.lap_and_grad_stats();
            if c == 0 {
                break;
            }
            if level == 0 {
                lap0_sum += rl;
                lap0_cnt += c;
            } else if level == 1 {
                lap1_sum += rl;
                lap1_cnt += c;
            }
            let mean_grad = g / (c as f64);
            if mean_grad > max_mean_grad {
                max_mean_grad = mean_grad;
            }
            let ratio = if g < 1.0 { 0.0 } else { (cl / g) as f32 };
            level_ratios.push(ratio);

            if cur.w < 32 || cur.h < 32 {
                break;
            }
            cur = cur.downsample_2x();
        }

        // Skip flat / solid-color patches (e.g. uniform sky or studio backdrop).
        if level_ratios.len() < 2 || max_mean_grad < 1.0 {
            continue;
        }

        let max_ratio = level_ratios.iter().copied().fold(coarse_ref, f32::max);
        if max_ratio < 0.08 {
            patch_results.push((max_mean_grad, min_side as f32));
            continue;
        }

        let norm: Vec<f32> = level_ratios.iter().map(|&r| r / max_ratio).collect();
        let mut octaves_lost = 0.0f32;
        if norm[0] < SHARPNESS_THRESHOLD {
            if let Some(k) = norm.iter().position(|&v| v >= SHARPNESS_THRESHOLD) {
                let prev = norm[k - 1];
                let curr = norm[k];
                let t = if curr > prev {
                    ((SHARPNESS_THRESHOLD - prev) / (curr - prev)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                octaves_lost = (k - 1) as f32 + t;
            } else {
                // Even the coarsest local patch level stayed below threshold (heavy blur / extreme upscale);
                // interpolate from the last patch level toward the 32×32 full-image reference.
                let last_idx = (norm.len() - 1) as f32;
                let last_val = *norm.last().unwrap_or(&0.0);
                let coarse_octaves = ((min_side as f32) / 32.0).max(1.0).log2().max(last_idx);
                let t = if 1.0 > last_val {
                    ((SHARPNESS_THRESHOLD - last_val) / (1.0 - last_val)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                octaves_lost = last_idx + t * (coarse_octaves - last_idx);
            }
        }
        patch_results.push((max_mean_grad, (min_side as f32) / 2.0f32.powf(octaves_lost)));
    }

    let hf_ratio = if lap0_cnt == 0 || lap1_cnt == 0 {
        1.0
    } else {
        let l0 = (lap0_sum / lap0_cnt as f64) as f32;
        let l1 = (lap1_sum / lap1_cnt as f64) as f32;
        if l1 < 0.5 { 1.0 } else { l0 / l1 }
    };

    if patch_results.is_empty() {
        return (hf_ratio, min_side);
    }

    // Keep only patches with substantial artwork structure (>= 25% of the strongest
    // patch's gradient) so smooth background patches with faint JPEG blocking cannot
    // masquerade as sharp detail, then take the median across structural patches.
    let best_grad = patch_results.iter().map(|&(g, _)| g).fold(0.0f64, f64::max);
    let mut patch_effs: Vec<f32> = patch_results
        .into_iter()
        .filter(|&(g, _)| g >= best_grad * 0.25)
        .map(|(_, eff)| eff)
        .collect();
    patch_effs.sort_by(|a, b| a.total_cmp(b));
    let eff = patch_effs[patch_effs.len() / 2];
    let effective_side = (eff.round() as u32).clamp(1, min_side);
    (hf_ratio, effective_side)
}

/// 8×8 blockiness ratio pooled across sampled 8px-aligned patches: mean gradient across
/// 8-pixel grid boundaries divided by mean interior pixel gradient.
/// Values near 1.0 are clean; >1.20 indicates JPEG blockiness.
fn compute_blockiness_patches(patches: &[GrayImage]) -> f32 {
    let mut b_sum = 0.0f64;
    let mut b_cnt = 0u64;
    let mut i_sum = 0.0f64;
    let mut i_cnt = 0u64;

    for luma in patches {
        let (w, h) = luma.dimensions();
        if w < 32 || h < 32 {
            continue;
        }
        let cw = (w / 8) * 8;
        let ch = (h / 8) * 8;
        for y in 0..(ch - 1) {
            for x in 0..(cw - 1) {
                let p = luma.get_pixel(x, y)[0] as i32;
                let dx = (p - luma.get_pixel(x + 1, y)[0] as i32).abs() as f64;
                let dy = (p - luma.get_pixel(x, y + 1)[0] as i32).abs() as f64;

                if (x + 1) % 8 == 0 {
                    b_sum += dx;
                    b_cnt += 1;
                } else {
                    i_sum += dx;
                    i_cnt += 1;
                }
                if (y + 1) % 8 == 0 {
                    b_sum += dy;
                    b_cnt += 1;
                } else {
                    i_sum += dy;
                    i_cnt += 1;
                }
            }
        }
    }
    if b_cnt == 0 || i_cnt == 0 {
        return 1.0;
    }
    let b_mean = b_sum / b_cnt as f64;
    let i_mean = i_sum / i_cnt as f64;
    if i_mean < 1.0 {
        return 1.0;
    }
    (b_mean / i_mean) as f32
}

/// Standard IJG luminance quantization table (zig-zag order) for estimating JPEG quality.
const IJG_LUMA_STD: [u16; 64] = [
    16, 11, 12, 14, 12, 10, 16, 14, 13, 14, 18, 17, 16, 19, 24, 40,
    26, 24, 22, 22, 24, 49, 35, 37, 29, 40, 58, 51, 61, 60, 57, 51,
    56, 55, 64, 72, 92, 78, 64, 68, 87, 69, 55, 56, 80, 109, 81, 87,
    95, 98, 103, 104, 103, 62, 77, 113, 121, 112, 100, 120, 92, 101, 103, 99,
];

/// Parses JPEG DQT (quantization table 0) and SOF0/SOF2 (chroma subsampling) without decoding.
fn parse_jpeg_headers(bytes: &[u8]) -> (Option<u8>, Option<String>) {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return (None, None);
    }
    let mut pos = 2usize;
    let mut quality = None;
    let mut subsampling = None;

    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            pos += 1;
            continue;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;

        // Start of Scan or End of Image: headers done.
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        // Standalone markers without length.
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > bytes.len() {
            break;
        }
        let len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if len < 2 || pos + len > bytes.len() {
            break;
        }
        let seg = &bytes[pos + 2..pos + len];
        pos += len;

        // DQT: Quantization table
        if marker == 0xDB && quality.is_none() {
            let mut off = 0;
            while off < seg.len() {
                let pq_tq = seg[off];
                let precision = pq_tq >> 4;
                let table_id = pq_tq & 0x0F;
                off += 1;
                let entry_size = if precision == 0 { 1 } else { 2 };
                if off + 64 * entry_size > seg.len() {
                    break;
                }
                if table_id == 0 {
                    let mut ratio_sum = 0.0f64;
                    let mut n = 0;
                    for i in 1..64 {
                        let q = if precision == 0 {
                            seg[off + i] as u16
                        } else {
                            u16::from_be_bytes([seg[off + i * 2], seg[off + i * 2 + 1]])
                        };
                        if q > 0 {
                            ratio_sum += (q as f64) / (IJG_LUMA_STD[i] as f64);
                            n += 1;
                        }
                    }
                    if n > 0 {
                        let scale = (ratio_sum / n as f64) * 100.0;
                        let est = if scale <= 1.0 {
                            100.0
                        } else if scale < 100.0 {
                            (200.0 - scale) / 2.0
                        } else {
                            5000.0 / scale
                        };
                        quality = Some(est.round().clamp(1.0, 100.0) as u8);
                    }
                }
                off += 64 * entry_size;
            }
        }

        // SOF0 / SOF1 / SOF2: Frame header (chroma subsampling)
        if matches!(marker, 0xC0..=0xC2) && subsampling.is_none() && seg.len() >= 6 {
            let components = seg[5] as usize;
            if components == 3 && seg.len() >= 6 + 9 {
                let y_samp = seg[6 + 1];
                let h_factor = y_samp >> 4;
                let v_factor = y_samp & 0x0F;
                subsampling = Some(match (h_factor, v_factor) {
                    (1, 1) => "4:4:4".to_string(),
                    (2, 1) => "4:2:2".to_string(),
                    (2, 2) => "4:2:0".to_string(),
                    (1, 2) => "4:4:0".to_string(),
                    _ => format!("{h_factor}x{v_factor}"),
                });
            }
        }
    }
    (quality, subsampling)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::imageops::FilterType;
    use image::{ImageBuffer, Rgb};

    fn make_pattern(w: u32, h: u32) -> DynamicImage {
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            let r = (((x * 7 + y * 3) % 256) as f32 * 0.5 + ((x as f32 / 12.0).sin() * 60.0 + 60.0)) as u8;
            let g = (((x * 3 + y * 11) % 256) as f32 * 0.5 + ((y as f32 / 15.0).cos() * 60.0 + 60.0)) as u8;
            let b = (((x ^ y) % 256) as u8).saturating_add(20);
            Rgb([r, g, b])
        });
        DynamicImage::ImageRgb8(img)
    }

    fn encode_png(img: &DynamicImage) -> Vec<u8> {
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png).unwrap();
        buf
    }

    fn encode_jpeg(img: &DynamicImage, quality: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        img.to_rgb8().write_with_encoder(enc).unwrap();
        buf
    }

    #[test]
    fn reencoded_and_resized_match_as_visual_duplicate() {
        let orig = make_pattern(600, 600);
        let small = orig.resize_exact(300, 300, FilterType::Lanczos3);

        let p_orig = analyze_bytes(&encode_png(&orig)).unwrap();
        let p_jpg = analyze_bytes(&encode_jpeg(&small, 75)).unwrap();

        let m = compare(&p_orig, &p_jpg).expect("should match");
        assert_eq!(m.kind, MatchKind::VisualDuplicate);
        assert!(p_jpg.jpeg_quality.is_some());
        assert!(p_jpg.jpeg_quality.unwrap() >= 65 && p_jpg.jpeg_quality.unwrap() <= 85);
        assert!(quality_score(&p_orig, false) > quality_score(&p_jpg, false));
    }

    #[test]
    fn upscaled_image_is_flagged_and_ranked_below_clean_original() {
        let small = make_pattern(300, 300);
        let upscaled = small.resize_exact(1200, 1200, FilterType::Triangle);

        let p_clean = analyze_bytes(&encode_png(&small)).unwrap();
        let p_up = analyze_bytes(&encode_png(&upscaled)).unwrap();

        assert!(p_up.likely_upscaled, "expected eff_side={:?} hf_ratio={} to flag upscale", p_up.effective_side, p_up.hf_ratio);
        assert!(!p_clean.likely_upscaled);
        assert!(compare(&p_clean, &p_up).is_some());
        assert!(
            quality_score(&p_clean, false) > quality_score(&p_up, false),
            "clean 300px ({}) should beat 1200px upscaled from 300px ({})",
            quality_score(&p_clean, false),
            quality_score(&p_up, false)
        );
    }

    #[test]
    fn high_res_upscale_still_beats_tiny_thumbnail() {
        // Simulates a 3000x3000 cover upscaled from a 1500x1500 master vs a 300x300 thumbnail,
        // and also verifies that a 3000x3000 upscaled from 300x300 still loses to the native 300x300.
        let master = make_pattern(1500, 1500);
        let upscaled_3k = master.resize_exact(3000, 3000, FilterType::Triangle);
        let thumb_300 = master.resize_exact(300, 300, FilterType::Lanczos3);
        let upscaled_3k_from_300 = thumb_300.resize_exact(3000, 3000, FilterType::Triangle);

        let p_master = analyze_bytes(&encode_jpeg(&master, 92)).unwrap();
        let p_3k = analyze_bytes(&encode_jpeg(&upscaled_3k, 92)).unwrap();
        let p_300 = analyze_bytes(&encode_jpeg(&thumb_300, 92)).unwrap();
        let p_3k_bad = analyze_bytes(&encode_jpeg(&upscaled_3k_from_300, 92)).unwrap();

        let eff_3k = p_3k.effective_side.unwrap();
        assert!(
            (1000..=2200).contains(&eff_3k),
            "expected 3000px upscaled from 1500px to estimate ~1500px effective, got {eff_3k}"
        );
        assert!(
            quality_score(&p_3k, false) > quality_score(&p_300, false) + 5.0,
            "3000px upscaled from 1500px ({}) must beat 300px thumbnail ({})",
            quality_score(&p_3k, false),
            quality_score(&p_300, false)
        );
        assert!(
            quality_score(&p_master, false) > quality_score(&p_3k, false),
            "native 1500px ({}) should beat 3000px upscaled from 1500px ({})",
            quality_score(&p_master, false),
            quality_score(&p_3k, false)
        );
        assert!(
            p_3k_bad.likely_upscaled,
            "3000px upscaled from 300px should be flagged upscaled (eff_side={:?})",
            p_3k_bad.effective_side
        );
        assert!(
            quality_score(&p_300, false) > quality_score(&p_3k_bad, false),
            "native 300px ({}) should beat 3000px upscaled from 300px ({})",
            quality_score(&p_300, false),
            quality_score(&p_3k_bad, false)
        );
    }

    #[test]
    fn legacy_print_without_effective_side_still_ranks_3k_above_300() {
        let master = make_pattern(600, 600);
        let mut p_3k = analyze_bytes(&encode_jpeg(&master, 90)).unwrap();
        p_3k.width = 3000;
        p_3k.height = 3000;
        p_3k.effective_side = None;
        p_3k.likely_upscaled = true;
        p_3k.hf_ratio = 0.45;

        let thumb = master.resize_exact(300, 300, FilterType::Lanczos3);
        let p_300 = analyze_bytes(&encode_jpeg(&thumb, 90)).unwrap();

        assert!(
            quality_score(&p_3k, false) > quality_score(&p_300, false),
            "legacy 3000px print ({}) should still beat 300px ({})",
            quality_score(&p_3k, false),
            quality_score(&p_300, false)
        );
    }

    #[test]
    fn blurred_high_res_cover_loses_to_sharp_lower_res_cover() {
        // Simulates a sharp 1280x1280 original vs a heavily blurred 3000x3000 variant.
        let sharp_1280 = make_pattern(1280, 1280);
        // Heavy blur at 600px then upscaled to 3000px (fast way to create a ~30px blur radius at 3000px).
        let blurred_3k = sharp_1280
            .resize_exact(600, 600, FilterType::Triangle)
            .blur(8.0)
            .resize_exact(3000, 3000, FilterType::Triangle);

        let p_sharp = analyze_bytes(&encode_jpeg(&sharp_1280, 85)).unwrap();
        let p_blur = analyze_bytes(&encode_jpeg(&blurred_3k, 75)).unwrap();

        assert!(
            p_blur.likely_upscaled,
            "heavily blurred 3000px cover should be flagged upscaled (eff_side={:?}, hf_ratio={})",
            p_blur.effective_side,
            p_blur.hf_ratio
        );
        assert!(
            quality_score(&p_sharp, false) > quality_score(&p_blur, false) + 10.0,
            "sharp 1280px ({}) must beat blurred 3000px ({}) [eff_blur={:?}]",
            quality_score(&p_sharp, false),
            quality_score(&p_blur, false),
            p_blur.effective_side
        );
    }

    #[test]
    fn solid_color_covers_of_different_colors_do_not_match() {
        let black = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(500, 500, Rgb([5, 5, 5])));
        let dark_red = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(500, 500, Rgb([40, 5, 5])));
        let p_black = analyze_bytes(&encode_png(&black)).unwrap();
        let p_red = analyze_bytes(&encode_png(&dark_red)).unwrap();
        assert!(compare(&p_black, &p_red).is_none());
    }

    #[test]
    fn low_quality_jpeg_has_higher_blockiness_and_lower_score() {
        let orig = make_pattern(512, 512);
        let p_hi = analyze_bytes(&encode_jpeg(&orig, 95)).unwrap();
        let p_lo = analyze_bytes(&encode_jpeg(&orig, 25)).unwrap();

        assert!(p_lo.jpeg_quality.unwrap() < 40);
        assert!(p_hi.jpeg_quality.unwrap() > 85);
        assert!(p_lo.has_jpeg_artifacts);
        assert!(quality_score(&p_hi, false) > quality_score(&p_lo, false));
    }

    #[test]
    fn high_res_q75_jpeg_with_higher_blockiness_beats_640_thumbnail() {
        let base = analyze_bytes(&encode_jpeg(&make_pattern(640, 640), 75)).unwrap();

        // Case 1: 3000x3000 Q75 with higher effective resolution (940px) and higher raw
        // blockiness (1.58) vs 640x640 Q75 (640px, blockiness 1.26).
        let p_640 = ImagePrint {
            width: 640,
            height: 640,
            size_bytes: 62_394,
            bpp: 1.22,
            jpeg_quality: Some(75),
            chroma_subsampling: Some("4:2:0".into()),
            hf_ratio: 0.68,
            effective_side: Some(640),
            blockiness: 1.26,
            likely_upscaled: false,
            has_jpeg_artifacts: false,
            ..base.clone()
        };
        let p_3k_soft = ImagePrint {
            width: 3000,
            height: 3000,
            size_bytes: 645_681,
            bpp: 0.57,
            jpeg_quality: Some(75),
            chroma_subsampling: Some("4:2:0".into()),
            hf_ratio: 0.53,
            effective_side: Some(940),
            blockiness: 1.58,
            likely_upscaled: true,
            has_jpeg_artifacts: false,
            ..base.clone()
        };
        assert!(
            quality_score(&p_3k_soft, false) > quality_score(&p_640, false) + 2.0,
            "3000px (eff 940, blk 1.58) score {} should beat 640px (blk 1.26) score {} by >2.0",
            quality_score(&p_3k_soft, false),
            quality_score(&p_640, false)
        );

        // Case 2: Sharp 3000x3000 Q75 with very high raw blockiness (1.93) vs clean 640x640 Q75.
        let p_3k_sharp = ImagePrint {
            width: 3000,
            height: 3000,
            size_bytes: 1_500_000,
            bpp: 1.34,
            jpeg_quality: Some(75),
            chroma_subsampling: Some("4:2:0".into()),
            hf_ratio: 0.85,
            effective_side: Some(3000),
            blockiness: 1.93,
            likely_upscaled: false,
            has_jpeg_artifacts: false,
            ..base
        };
        assert!(
            quality_score(&p_3k_sharp, false) > quality_score(&p_640, false) + 20.0,
            "sharp 3000px (blk 1.93) score {} should decisively beat 640px score {}",
            quality_score(&p_3k_sharp, false),
            quality_score(&p_640, false)
        );
    }

    /// Generates a realistic album-cover-like image: smooth sky/vignette gradient,
    /// crisp geometric shapes and high-contrast borders, plus subtle photographic grain.
    fn make_realistic_cover(w: u32, h: u32, with_grain: bool) -> DynamicImage {
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            // Smooth studio/sky gradient background
            let mut r = 30.0 + 140.0 * fy;
            let mut g = 40.0 + 110.0 * (1.0 - fx * 0.6) * fy;
            let mut b = 80.0 + 120.0 * (1.0 - fy);

            // Crisp central subject (circle + diagonal stripe + crisp frame)
            let dx = fx - 0.5;
            let dy = fy - 0.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < 0.28 {
                r = 220.0 - 40.0 * fy;
                g = 65.0 + 30.0 * fx;
                b = 55.0;
            }
            if (fx - 0.15).abs() < 0.02 || (fy - 0.82).abs() < 0.015 {
                r = 245.0;
                g = 245.0;
                b = 240.0;
            }
            if dist > 0.34 && dist < 0.36 {
                r = 15.0;
                g = 15.0;
                b = 20.0;
            }

            if with_grain {
                // Deterministic pseudo-random subtle film grain (±4 luma)
                let h = x.wrapping_mul(374761393).wrapping_add(y.wrapping_mul(668265263));
                let h = (h ^ (h >> 13)).wrapping_mul(1274126177);
                let n = ((h >> 24) as f32 / 255.0 - 0.5) * 8.0;
                r += n;
                g += n;
                b += n;
            }

            Rgb([
                r.clamp(0.0, 255.0) as u8,
                g.clamp(0.0, 255.0) as u8,
                b.clamp(0.0, 255.0) as u8,
            ])
        });
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn realistic_high_res_cover_beats_300_thumbnail() {
        for with_grain in [false, true] {
            let full = make_realistic_cover(1999, 1999, with_grain);
            let thumb = full.resize_exact(300, 300, FilterType::Lanczos3);
            let soft = full.blur(0.8);
            let up_3k_from_300 = thumb.resize_exact(3000, 3000, FilterType::Triangle);

            let p_full = analyze_bytes(&encode_jpeg(&full, 80)).unwrap();
            let p_thumb = analyze_bytes(&encode_jpeg(&thumb, 75)).unwrap();
            let p_soft = analyze_bytes(&encode_jpeg(&soft, 80)).unwrap();
            let p_3k_300 = analyze_bytes(&encode_jpeg(&up_3k_from_300, 75)).unwrap();

            assert!(
                !p_full.likely_upscaled,
                "unscaled 1999px realistic cover (grain={with_grain}) should not be flagged upscaled (eff={:?})",
                p_full.effective_side
            );
            assert!(
                quality_score(&p_full, false) > quality_score(&p_thumb, false) + 20.0,
                "unscaled 1999px (grain={with_grain}, score={}) must decisively beat 300px (score={})",
                quality_score(&p_full, false),
                quality_score(&p_thumb, false)
            );
            assert!(
                p_3k_300.likely_upscaled,
                "300->3000 upscale (grain={with_grain}) should be flagged upscaled (eff={:?})",
                p_3k_300.effective_side
            );
            assert!(
                quality_score(&p_thumb, false) > quality_score(&p_3k_300, false),
                "native 300px ({}) should beat 300->3000 upscale ({})",
                quality_score(&p_thumb, false),
                quality_score(&p_3k_300, false)
            );
            assert!(
                quality_score(&p_soft, false) > quality_score(&p_thumb, false) + 20.0,
                "mildly soft 1999px ({}) should still decisively beat 300px ({})",
                quality_score(&p_soft, false),
                quality_score(&p_thumb, false)
            );
        }
    }

    #[test]
    fn bundled_brand_images_beat_300_thumbnails() {
        for rel in ["../../assets/brand/acetate.jpg", "../../assets/brand/acetate-simple.jpg"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let bytes = std::fs::read(&path).unwrap();
            let img = image::load_from_memory(&bytes).unwrap();
            let thumb = img.resize_exact(300, 300, FilterType::Lanczos3);
            let p_full = analyze_bytes(&bytes).unwrap();
            let p_thumb = analyze_bytes(&encode_jpeg(&thumb, 75)).unwrap();
            assert!(
                quality_score(&p_full, false) > quality_score(&p_thumb, false) + 2.0,
                "{rel} ({}x{}, eff={:?}, score={}) should beat its 300px thumbnail (score={})",
                p_full.width,
                p_full.height,
                p_full.effective_side,
                quality_score(&p_full, false),
                quality_score(&p_thumb, false),
            );
        }
    }

    #[test]
    fn compare_images_matches_reencoded_and_resized_as_visual_duplicate() {
        let orig = make_realistic_cover(800, 800, false);
        let small = orig.resize_exact(320, 320, FilterType::Lanczos3);
        let jpg_bytes = encode_jpeg(&small, 75);
        let jpg_img = decode_bytes(&jpg_bytes).unwrap();

        let m = compare_images(&orig, &jpg_img).expect("expected duplicate match");
        assert_eq!(m.kind, MatchKind::VisualDuplicate);
    }

    #[test]
    fn compare_images_downgrades_localized_badge_edit_from_visual_duplicate() {
        let orig = make_realistic_cover(600, 600, false);
        let mut with_badge = orig.to_rgb8();
        // Stamp a high-contrast Parental-Advisory-sized badge in the bottom-right corner.
        for y in 470..560 {
            for x in 430..565 {
                let c = if (x + y) % 12 < 6 { 250 } else { 10 };
                with_badge.put_pixel(x, y, Rgb([c, c, c]));
            }
        }
        let edited = DynamicImage::ImageRgb8(with_badge);
        let m = compare_images(&orig, &edited);
        assert_ne!(
            m.as_ref().map(|x| x.kind),
            Some(MatchKind::VisualDuplicate),
            "localized badge edit must not be called VisualDuplicate"
        );
    }

    #[test]
    fn compare_images_rejects_different_covers_and_solid_colors() {
        let a = make_realistic_cover(500, 500, false);
        let b = make_pattern(500, 500);
        assert!(compare_images(&a, &b).is_none());

        let black = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(500, 500, Rgb([5, 5, 5])));
        let dark_red = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(500, 500, Rgb([40, 5, 5])));
        assert!(compare_images(&black, &dark_red).is_none());
    }

    #[test]
    fn compare_images_ignores_center_cropped_16_9_variant() {
        let wide = make_realistic_cover(960, 540, false);
        let sq = wide.crop_imm(210, 0, 540, 540);
        assert!(compare_images(&wide, &sq).is_none());
    }

    #[test]
    fn compare_images_rejects_retinted_cover_with_same_structure() {
        let orig = make_realistic_cover(500, 500, false);
        let mut retinted = orig.to_rgb8();
        for p in retinted.pixels_mut() {
            // Preserve approximate luminance while shifting chroma strongly to red.
            let y = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            p[0] = (y * 1.45).clamp(0.0, 255.0) as u8;
            p[1] = (y * 0.72).clamp(0.0, 255.0) as u8;
            p[2] = (y * 0.72).clamp(0.0, 255.0) as u8;
        }
        assert!(
            compare_images(&orig, &DynamicImage::ImageRgb8(retinted)).is_none(),
            "strongly re-tinted cover must not be flagged as a duplicate or variant"
        );
    }

    #[test]
    fn identical_helpers_separate_visual_match_and_tiebreak() {
        let exact = PixelMetrics {
            ssim: 0.995,
            p02_ssim: 0.98,
            mae: 0.8,
            mean_chroma: 0.9,
            p98_chroma: 3.0,
        };
        let print = |w: u32, h: u32, eff: u32, mime: &str, size_bytes: u64, upscaled: bool| ImagePrint {
            width: w,
            height: h,
            size_bytes,
            mime: mime.to_string(),
            phash: 0,
            dhash: 0,
            crop_phash: None,
            color_sig: vec![],
            bpp: 1.0,
            jpeg_quality: None,
            chroma_subsampling: None,
            hf_ratio: 1.0,
            effective_side: Some(eff),
            blockiness: 1.0,
            likely_upscaled: upscaled,
            has_jpeg_artifacts: false,
        };

        let small_jpg = print(1000, 1000, 1000, "image/jpeg", 180_000, false);
        let big_jpg = print(1000, 1000, 1000, "image/jpeg", 250_000, false);
        let eq_png = print(1000, 1000, 1000, "image/png", 1_200_000, false);
        assert!(is_practically_identical(&small_jpg, &big_jpg, &exact));

        // Still within compare_images loose duplicate gate, but NOT practically identical.
        let slightly_different = PixelMetrics {
            ssim: 0.96,
            p02_ssim: 0.88,
            mae: 5.0,
            mean_chroma: 6.0,
            p98_chroma: 18.0,
        };
        assert!(!is_practically_identical(&small_jpg, &big_jpg, &slightly_different));

        // Subtle localized change caught by p02_ssim.
        let badge = PixelMetrics { p02_ssim: 0.92, ..exact };
        assert!(!is_practically_identical(&small_jpg, &big_jpg, &badge));

        // Native images with different nominal dimensions are NOT identical.
        let native_640 = print(640, 640, 640, "image/jpeg", 30_000, false);
        let native_1500 = print(1500, 1500, 1500, "image/jpeg", 200_000, false);
        assert!(!is_practically_identical(&native_640, &native_1500, &exact));

        // Native 640 vs upscaled 1500 with matching effective_side ARE identical, and native wins.
        let up_1500 = print(1500, 1500, 600, "image/jpeg", 155_000, true);
        assert!(is_practically_identical(&native_640, &up_1500, &exact));
        assert_eq!(pick_identical_winner(&native_640, 1, &up_1500, 5), std::cmp::Ordering::Greater);

        // Two upscales of the same low-res source ARE identical, and smaller file wins.
        let up_3000 = print(3000, 3000, 610, "image/jpeg", 310_000, true);
        assert!(is_practically_identical(&up_1500, &up_3000, &exact));
        assert_eq!(pick_identical_winner(&up_1500, 1, &up_3000, 5), std::cmp::Ordering::Greater);

        // Same resolution, both native: lossless PNG beats smaller JPEG.
        assert_eq!(pick_identical_winner(&eq_png, 1, &small_jpg, 5), std::cmp::Ordering::Greater);

        // Same resolution and format: smaller file size wins.
        assert_eq!(pick_identical_winner(&small_jpg, 1, &big_jpg, 5), std::cmp::Ordering::Greater);

        // Same resolution, format, and size: more existing uses wins.
        assert_eq!(pick_identical_winner(&small_jpg, 3, &small_jpg, 1), std::cmp::Ordering::Greater);
        assert_eq!(pick_identical_winner(&small_jpg, 2, &small_jpg, 2), std::cmp::Ordering::Equal);
    }

    #[test]
    fn compare_prepared_matches_compare_images_across_cases() {
        let orig = make_realistic_cover(500, 500, false);
        let resized = orig.resize_exact(320, 320, image::imageops::FilterType::Lanczos3);
        let wide = make_realistic_cover(960, 540, false);
        let other = make_realistic_cover(500, 500, true);
        let mut retinted = orig.to_rgb8();
        for p in retinted.pixels_mut() {
            let y = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            p[0] = (y * 1.45).clamp(0.0, 255.0) as u8;
            p[1] = (y * 0.72).clamp(0.0, 255.0) as u8;
            p[2] = (y * 0.72).clamp(0.0, 255.0) as u8;
        }
        let retinted = DynamicImage::ImageRgb8(retinted);

        let images = [&orig, &resized, &wide, &other, &retinted];
        let prepared: Vec<PreparedImage> = images.iter().map(|img| PreparedImage::from_image(img)).collect();

        for i in 0..images.len() {
            for j in i..images.len() {
                assert_eq!(
                    compare_prepared(&prepared[i], &prepared[j]),
                    compare_images(images[i], images[j]),
                    "mismatch for pair ({i}, {j})"
                );
            }
        }
    }
}
