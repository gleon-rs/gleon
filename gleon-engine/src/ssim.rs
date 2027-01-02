//! Rendering-noise-tolerant comparison: a shift-tolerant envelope gate plus a coarse-scale SSIM gate.
//!
//! Decision policy (part of [`crate::POLICY_VERSION`]), designed for UI goldens: anti-aliasing, sub-pixel glyph
//! placement and imperceptible color drift must pass; changed, added or removed content, color and
//! alpha changes, and loss of structure (blur) must fail.
//!
//! 1. **Envelope gate (full resolution).** A pixel is *explained* if each premultiplied RGBA
//!    channel of one image lies within the min–max range of the other image's 3x3 neighborhood,
//!    widened by `color_tolerance` plus a fraction of that neighborhood's contrast. Checked in both
//!    directions, so removed content is caught as well as added content. Re-rasterization and
//!    shifts below one pixel only produce values interpolated between neighbors, while new content
//!    or a color change falls outside the envelope. Unexplained pixels are grouped into 8-connected
//!    regions; a region fails if it has at least [`MIN_REGION_PIXELS`] pixels or a strong excess.
//! 2. **Structural gate (half resolution).** Luma (Rec. 601, composited over white) is 2x box
//!    downsampled, where sub-pixel shifts halve, and local SSIM is computed with an 11x11 Gaussian
//!    window (σ = 1.5, Wang et al. 2004). The gate is the *minimum* local SSIM, so a small change
//!    on a large image is not diluted; it catches structural loss such as blur that stays inside
//!    the envelope.
//! 3. **Bounded work.** Both gates are exactly neutral away from differing pixels, so all work is
//!    limited to the bounding box of differing pixels plus the window radius.
//!
//! Calibrated on `tests/ssim_corpus.rs`. Known limits, by construction: moving thin features such
//! as glyphs by half a pixel or more (typical of different font engines across operating systems)
//! is indistinguishable from changed content at pixel level and fails, so keep per-platform
//! goldens; low-contrast color changes of one-pixel lines can pass. Use the exact or pixel modes
//! where every pixel matters.

use image::RgbaImage;
use serde::{Deserialize, Serialize};

use crate::{
    Pixels,
    clusters::{Clusters, Grid},
    par,
};

/// Largest image (in pixels, 4096x4096) admitted to [`analyze`].
///
/// The analysis workspace grows with the changed area, so it is bounded separately from, and
/// well below, the decoder budget: realistic goldens (a full `MaterialApp` capture is 2400x1800, a
/// 5K screen 14.7 MP) fit, decoder-limit images cannot exhaust memory. Worst case measured at the
/// budget (every pixel changed, half the frame text, so the actual image is copied and the text
/// classified): 357 MiB peak RSS for the whole process, both 64 MiB images included
/// (`memory_at_the_analysis_budget` in `tests/ssim_corpus.rs`).
pub const MAX_ANALYSIS_PIXELS: u64 = 4096 * 4096;

/// Returns whether a `width` x `height` image fits [`MAX_ANALYSIS_PIXELS`].
#[must_use]
pub const fn fits_analysis_budget(width: u32, height: u32) -> bool {
    (width as u64) * (height as u64) <= MAX_ANALYSIS_PIXELS
}

/// Unexplained regions of at least this many pixels fail.
pub const MIN_REGION_PIXELS: usize = 3;
/// Smaller unexplained regions still fail if a pixel exceeds its envelope by this much (8-bit).
const STRONG_EXCESS: f32 = 64.0;
/// Fraction of the neighborhood contrast added to the envelope (edges and text wiggle more).
const CONTRAST_ALLOWANCE: f32 = 0.5;

/// Gaussian window radius in pixels (window side = `2 * RADIUS + 1`).
const RADIUS: usize = 5;
/// Gaussian window standard deviation.
const SIGMA: f32 = 1.5;
/// SSIM stabilizers for an 8-bit dynamic range: `(0.01 * 255)^2` and `(0.03 * 255)^2`.
const C1: f32 = 6.5025;
const C2: f32 = 58.5225;
/// Rows per parallel work band.
const BAND_ROWS: usize = 64;

/// Thresholds of the decision policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SsimPolicy {
    /// Minimum local SSIM `[0, 1]` (at half resolution) every neighborhood must reach.
    pub min_similarity: f64,
    /// Tolerated deviation (8-bit channel units) beyond the local envelope.
    pub color_tolerance: f64,
}

/// An axis-aligned pixel rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Region {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Region {
    /// This region clipped to a `width` x `height` image; `None` if nothing of it is inside.
    #[must_use]
    pub fn clipped(&self, width: u32, height: u32) -> Option<Self> {
        let (x, y) = (self.x.min(width), self.y.min(height));
        let clipped = Self {
            x,
            y,
            width: self.x.saturating_add(self.width).min(width) - x,
            height: self.y.saturating_add(self.height).min(height) - y,
        };
        (clipped.width > 0 && clipped.height > 0).then_some(clipped)
    }
}

/// The metrics of the policy inside one region of the images (see
/// [`SsimAnalysis::changed_local`]), from the planes the analysis computed anyway.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SsimRegion {
    /// The region, in full-resolution pixels.
    pub region: Region,
    /// Lowest local SSIM of the windows centered in the region (at half resolution).
    pub min_ssim: f64,
    /// Mean local SSIM of those windows: unlike [`SsimAnalysis::mean_ssim`] not diluted by the
    /// unchanged rest of the image.
    pub mean_ssim: f64,
    /// Largest envelope deviation over the region's changed pixels, as
    /// [`SsimAnalysis::peak_excess`].
    pub peak_excess: f64,
    /// Pixels of the region whose RGBA bytes differ.
    pub changed_pixels: u64,
    /// Pixels of the region failing the policy.
    pub failing_pixels: u64,
}

/// Result of [`analyze`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SsimAnalysis {
    /// Mean local SSIM over the whole (half-resolution) image; diagnostic only.
    pub mean_ssim: f64,
    /// Lowest local SSIM (the structural gate's value).
    pub min_ssim: f64,
    /// Largest deviation beyond the local envelope *and* `color_tolerance` among failing regions,
    /// in 8-bit channel units (0 when the envelope gate passed): how far the failure overshoots.
    pub max_excess: f64,
    /// Largest deviation beyond the local envelope over *all* changed pixels, in 8-bit channel
    /// units, with `color_tolerance` **not** subtracted (the contrast allowance is), clamped at 0.
    ///
    /// Comparable with `color_tolerance` directly: `peak_excess <= color_tolerance` means every
    /// changed pixel is explained, so `color_tolerance - peak_excess` is the color headroom of a
    /// passing comparison. A larger value does not always fail, because isolated unexplained
    /// regions below [`MIN_REGION_PIXELS`] with a weak excess are tolerated. 0 for identical
    /// images or when every changed pixel lies inside its neighbors' envelope.
    pub peak_excess: f64,
    /// Number of full-resolution pixels whose RGBA bytes differ.
    pub changed_pixels: u64,
    /// Bounding box of all changed pixels, tolerated or not (`None` for identical images).
    pub changed_region: Option<Region>,
    /// Number of full-resolution pixels failing the policy.
    pub failing_pixels: u64,
    /// Bounding box of the changed pixels responsible for the failure, and of every failing area
    /// without a changed pixel (`None` when the policy passed).
    pub failing_region: Option<Region>,
    /// The metrics inside [`Self::changed_region`] (`None` for identical images): where the
    /// noise (or the change) is, without the unchanged rest diluting the mean.
    pub changed_local: Option<SsimRegion>,
    /// The metrics inside [`Self::failing_region`] (`None` when the policy passed).
    pub failing_local: Option<SsimRegion>,
}

impl SsimAnalysis {
    /// Whether the images are considered equivalent under the policy.
    #[must_use]
    pub const fn passed(&self) -> bool {
        self.failing_pixels == 0
    }
}

/// Half-open pixel rectangle `[x0, x1) x [y0, y1)`.
#[derive(Debug, Clone, Copy)]
struct Rect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Rect {
    const fn width(self) -> usize {
        self.x1 - self.x0
    }

    const fn height(self) -> usize {
        self.y1 - self.y0
    }

    const fn contains(self, x: usize, y: usize) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    fn expand(self, by: usize, width: usize, height: usize) -> Self {
        Self {
            x0: self.x0.saturating_sub(by),
            y0: self.y0.saturating_sub(by),
            x1: (self.x1 + by).min(width),
            y1: (self.y1 + by).min(height),
        }
    }
}

/// Accumulates a bounding box of points.
#[derive(Debug, Clone, Copy, Default)]
struct BBox(Option<Rect>);

impl BBox {
    fn add(&mut self, x: usize, y: usize) {
        let point = Rect {
            x0: x,
            y0: y,
            x1: x + 1,
            y1: y + 1,
        };
        self.0 = Some(self.0.map_or(point, |r| Rect {
            x0: r.x0.min(x),
            y0: r.y0.min(y),
            x1: r.x1.max(x + 1),
            y1: r.y1.max(y + 1),
        }));
    }

    fn to_region(self) -> Option<Region> {
        self.0.map(|r| Region {
            x: to_u32(r.x0),
            y: to_u32(r.y0),
            width: to_u32(r.width()),
            height: to_u32(r.height()),
        })
    }
}

/// Full-resolution image accessor.
#[derive(Clone, Copy)]
struct Img<'a> {
    pixels: Pixels<'a>,
    width: usize,
    height: usize,
}

impl Img<'_> {
    fn rgba(self, x: usize, y: usize) -> [u8; 4] {
        self.pixels.rgba(x, y)
    }

    /// Premultiplied RGBA in 8-bit units, so alpha changes show in the color channels too.
    fn premultiplied(self, x: usize, y: usize) -> [f32; 4] {
        let rgba = self.rgba(x, y);
        let alpha = f32::from(rgba[3]) / 255.0;
        [
            f32::from(rgba[0]) * alpha,
            f32::from(rgba[1]) * alpha,
            f32::from(rgba[2]) * alpha,
            f32::from(rgba[3]),
        ]
    }
}

/// How far `value` lies outside `other`'s 3x3 envelope at `(x, y)`, minus the contrast allowance
/// (the color tolerance is applied by the caller, so the value is comparable with it directly).
///
/// Neighbors are premultiplied on the fly: precomputing premultiplied planes was measured slower
/// on full-screen changes (memory traffic outweighs the arithmetic).
fn envelope_excess(value: [f32; 4], other: Img<'_>, x: usize, y: usize) -> f32 {
    let mut lo = [f32::MAX; 4];
    let mut hi = [f32::MIN; 4];
    for ny in y.saturating_sub(1)..=(y + 1).min(other.height - 1) {
        for nx in x.saturating_sub(1)..=(x + 1).min(other.width - 1) {
            let p = other.premultiplied(nx, ny);
            for c in 0..4 {
                lo[c] = lo[c].min(p[c]);
                hi[c] = hi[c].max(p[c]);
            }
        }
    }
    let contrast = (0..4).map(|c| hi[c] - lo[c]).fold(0.0f32, f32::max);
    let allowance = CONTRAST_ALLOWANCE * contrast;
    (0..4)
        .map(|c| (lo[c] - value[c]).max(value[c] - hi[c]) - allowance)
        .fold(f32::MIN, f32::max)
}

/// Symmetric envelope excess at `(x, y)`; above the color tolerance means unexplained.
fn pixel_excess(base: Img<'_>, cand: Img<'_>, x: usize, y: usize) -> f32 {
    envelope_excess(cand.premultiplied(x, y), base, x, y).max(envelope_excess(
        base.premultiplied(x, y),
        cand,
        x,
        y,
    ))
}

/// Envelope gate result over the changed rect.
struct EnvelopeGate {
    /// Excess of every pixel of the changed rect (`f32::MIN` for unchanged ones).
    excess: Vec<f32>,
    /// Failing mask over the changed rect.
    failing: Vec<bool>,
    /// Largest excess beyond the tolerance among *failing* regions; tolerated regions don't
    /// count, so it always explains an envelope failure.
    max_excess: f32,
    /// Largest excess over all changed pixels, tolerance not subtracted (see
    /// [`SsimAnalysis::peak_excess`]); `f32::MIN` when no pixel differs.
    peak_excess: f32,
}

/// A coordinate or the index of a pixel: the analysis budget is far below 2^32 pixels.
fn to_u32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The indices of the pixel at `index` of a plane over `rect` and of its (up to 8) neighbors in
/// the plane.
fn neighbors(index: u32, rect: Rect) -> impl Iterator<Item = usize> {
    let (index, width, height) = (index as usize, rect.width(), rect.height());
    let (x, y) = (index % width, index / width);
    (y.saturating_sub(1)..=(y + 1).min(height - 1)).flat_map(move |near_y| {
        (x.saturating_sub(1)..=(x + 1).min(width - 1)).map(move |near_x| near_y * width + near_x)
    })
}

/// Unexplained pixels over `changed`, grouped into regions.
fn envelope_gate(base: Img<'_>, cand: Img<'_>, changed: Rect, tolerance: f32) -> EnvelopeGate {
    let cw = changed.width();
    // Excess of every changed pixel (`f32::MIN` for unchanged ones), and its peak in the same pass.
    let mut excess = vec![f32::MIN; cw * changed.height()];
    let peak_excess = par::map_chunks_mut(
        &mut excess,
        cw,
        |row, out| {
            let y = changed.y0 + row;
            let mut peak = f32::MIN;
            for (col, e) in out.iter_mut().enumerate() {
                let x = changed.x0 + col;
                if base.rgba(x, y) != cand.rgba(x, y) {
                    *e = pixel_excess(base, cand, x, y);
                    peak = peak.max(*e);
                }
            }
            peak
        },
        || f32::MIN,
        f32::max,
    );
    // 8-connected components of unexplained pixels. Indices are `u32` (the analysis budget is far
    // below 2^32 pixels) and no per-component list is kept: a failing component is re-flooded to
    // mark it, so the workspace stays at a few bytes per pixel.
    let unexplained = |i: usize| excess[i] > tolerance;
    let mut max_excess = 0.0f32;
    let mut failing = vec![false; excess.len()];
    let mut seen = vec![false; excess.len()];
    let mut stack: Vec<u32> = Vec::new();
    for start in 0..excess.len() {
        if seen[start] || !unexplained(start) {
            continue;
        }
        seen[start] = true;
        stack.push(to_u32(start));
        let (mut size, mut strongest) = (0usize, f32::MIN);
        while let Some(i) = stack.pop() {
            size += 1;
            strongest = strongest.max(excess[i as usize]);
            for n in neighbors(i, changed) {
                if !seen[n] && unexplained(n) {
                    seen[n] = true;
                    stack.push(to_u32(n));
                }
            }
        }
        if size >= MIN_REGION_PIXELS || strongest - tolerance >= STRONG_EXCESS {
            max_excess = max_excess.max(strongest - tolerance);
            failing[start] = true;
            stack.push(to_u32(start));
            while let Some(i) = stack.pop() {
                for n in neighbors(i, changed) {
                    if !failing[n] && unexplained(n) {
                        failing[n] = true;
                        stack.push(to_u32(n));
                    }
                }
            }
        }
    }
    EnvelopeGate {
        excess,
        failing,
        max_excess,
        peak_excess,
    }
}

/// Luma (0–255) of a straight-alpha pixel composited over white.
fn luma_over_white([r, g, b, a]: [u8; 4]) -> f32 {
    let alpha = f32::from(a) / 255.0;
    let over = |c: u8| f32::from(c).mul_add(alpha, 255.0 * (1.0 - alpha));
    0.114f32.mul_add(over(b), 0.299f32.mul_add(over(r), 0.587 * over(g)))
}

/// Half-resolution luma over coarse rect `crop` (coarse pixel = mean of up to 2x2 full pixels).
fn coarse_luma(img: Img<'_>, crop: Rect) -> Vec<f32> {
    let mut out = Vec::with_capacity(crop.width() * crop.height());
    for cy in crop.y0..crop.y1 {
        for cx in crop.x0..crop.x1 {
            let (mut sum, mut n) = (0.0f32, 0.0f32);
            for y in (2 * cy)..(2 * cy + 2).min(img.height) {
                for x in (2 * cx)..(2 * cx + 2).min(img.width) {
                    sum += luma_over_white(img.rgba(x, y));
                    n += 1.0;
                }
            }
            out.push(sum / n);
        }
    }
    out
}

fn gaussian_weights() -> [f32; 2 * RADIUS + 1] {
    let mut weights = [0.0f32; 2 * RADIUS + 1];
    let mut offset = -5.0f32;
    for w in &mut weights {
        *w = (-(offset * offset) / (2.0 * SIGMA * SIGMA)).exp();
        offset += 1.0;
    }
    let sum: f32 = weights.iter().sum();
    for w in &mut weights {
        *w /= sum;
    }
    weights
}

/// Local SSIM for eval rows `band` of the coarse image, written to `values` (one per eval-rect
/// pixel of those rows). Returns the band's SSIM sum and minimum.
fn ssim_band(
    luma_b: &[f32],
    luma_a: &[f32],
    crop: Rect,
    eval: Rect,
    band: (usize, usize),
    weights: &[f32; 2 * RADIUS + 1],
    values: &mut [f32],
) -> (f64, f32) {
    let cw = crop.width();
    let ew = eval.width();
    let clamp = |v: usize, offset: usize, lo: usize, hi: usize| {
        (v + offset).saturating_sub(RADIUS).clamp(lo, hi - 1)
    };

    // Horizontal pass over the rows the band's windows can touch.
    let rows_lo = band.0.saturating_sub(RADIUS).max(crop.y0);
    let rows_hi = (band.1 + RADIUS).min(crop.y1);
    let plane = (rows_hi - rows_lo) * ew;
    let mut h = vec![0.0f32; 5 * plane];
    for (ri, y) in (rows_lo..rows_hi).enumerate() {
        let row = (y - crop.y0) * cw;
        for (ei, x) in (eval.x0..eval.x1).enumerate() {
            let mut acc = [0.0f32; 5];
            for (k, w) in weights.iter().enumerate() {
                let sx = clamp(x, k, crop.x0, crop.x1) - crop.x0;
                let (vb, va) = (luma_b[row + sx], luma_a[row + sx]);
                acc[0] = w.mul_add(vb, acc[0]);
                acc[1] = w.mul_add(va, acc[1]);
                acc[2] = (w * vb).mul_add(vb, acc[2]);
                acc[3] = (w * va).mul_add(va, acc[3]);
                acc[4] = (w * vb).mul_add(va, acc[4]);
            }
            for (q, value) in acc.into_iter().enumerate() {
                h[q * plane + ri * ew + ei] = value;
            }
        }
    }

    // Vertical pass and SSIM for the band's eval rows.
    let (mut sum, mut min) = (0.0f64, 1.0f32);
    for (bi, y) in (band.0..band.1).enumerate() {
        for ei in 0..ew {
            let mut acc = [0.0f32; 5];
            for (k, w) in weights.iter().enumerate() {
                let base = (clamp(y, k, crop.y0, crop.y1) - rows_lo) * ew + ei;
                for (q, value) in acc.iter_mut().enumerate() {
                    *value = w.mul_add(h[q * plane + base], *value);
                }
            }
            let [mb, ma, bb, aa, ba] = acc;
            let var_b = mb.mul_add(-mb, bb).max(0.0);
            let var_a = ma.mul_add(-ma, aa).max(0.0);
            let cov = mb.mul_add(-ma, ba);
            let ssim = ((2.0 * mb).mul_add(ma, C1) * 2.0f32.mul_add(cov, C2))
                / (mb.mul_add(mb, ma.mul_add(ma, C1)) * (var_b + var_a + C2));
            sum += f64::from(ssim);
            min = min.min(ssim);
            values[bi * ew + ei] = ssim;
        }
    }
    (sum, min)
}

/// Local SSIM around `changed` (full-resolution rect); returns the coarse eval rect, the local
/// SSIM of each of its pixels (the gate fails where it is below `min_similarity`), their sum and
/// their minimum.
fn structural_gate(base: Img<'_>, cand: Img<'_>, changed: Rect) -> (Rect, Vec<f32>, f64, f32) {
    let (cw, ch) = (base.width.div_ceil(2), base.height.div_ceil(2));
    let coarse_changed = Rect {
        x0: changed.x0 / 2,
        y0: changed.y0 / 2,
        x1: changed.x1.div_ceil(2),
        y1: changed.y1.div_ceil(2),
    };
    let eval = coarse_changed.expand(RADIUS, cw, ch);
    let crop = eval.expand(RADIUS, cw, ch);
    let (luma_b, luma_a) = (coarse_luma(base, crop), coarse_luma(cand, crop));
    let weights = gaussian_weights();
    let ew = eval.width();
    let mut values = vec![1.0f32; ew * eval.height()];
    let (sum, min) = par::map_chunks_mut(
        &mut values,
        ew * BAND_ROWS,
        |band_index, band_values| {
            let y0 = eval.y0 + band_index * BAND_ROWS;
            let y1 = (y0 + BAND_ROWS).min(eval.y1);
            ssim_band(
                &luma_b,
                &luma_a,
                crop,
                eval,
                (y0, y1),
                &weights,
                band_values,
            )
        },
        || (0.0, 1.0),
        |a, b| (a.0 + b.0, a.1.min(b.1)),
    );
    (eval, values, sum, min)
}

/// Bounding box and count of pixels whose RGBA bytes differ, or `None` if the images are identical.
///
/// Row by row: an equal row is one `memcmp` (every row of a passing frame, most rows of a failing
/// one), and only the rows that differ are scanned pixel by pixel.
fn diff_bbox(base: Img<'_>, cand: Img<'_>) -> Option<(Rect, u64)> {
    let mut bbox = BBox::default();
    let mut count = 0u64;
    let row_bytes = base.width.max(1) * 4;
    let rows = base
        .pixels
        .raw()
        .chunks_exact(row_bytes)
        .zip(cand.pixels.raw().chunks_exact(row_bytes));
    for (y, (expected, found)) in rows.enumerate() {
        if expected == found {
            continue;
        }
        let pixels = expected
            .as_chunks::<4>()
            .0
            .iter()
            .zip(found.as_chunks::<4>().0);
        for (x, (b, a)) in pixels.enumerate() {
            if b != a {
                bbox.add(x, y);
                count += 1;
            }
        }
    }
    bbox.0.map(|rect| (rect, count))
}

/// Compares two images of identical dimensions under the decision policy.
///
/// # Panics
/// Panics if `baseline` and `actual` have different dimensions, or if they exceed
/// [`MAX_ANALYSIS_PIXELS`] (check [`fits_analysis_budget`] first; `compare_images` does).
#[must_use]
pub fn analyze<'a>(
    baseline: impl Into<Pixels<'a>>,
    actual: impl Into<Pixels<'a>>,
    policy: &SsimPolicy,
) -> SsimAnalysis {
    analyze_with(baseline, actual, policy, false).analysis
}

/// What [`analyze_with`] found.
pub(crate) struct Analyzed {
    /// What the policy measured.
    pub(crate) analysis: SsimAnalysis,
    /// Where it failed ([`locate`]), when asked to explain; none for a pass.
    pub(crate) clusters: Clusters,
    /// The diff visualization of a failure, when asked to explain.
    pub(crate) diff: Option<RgbaImage>,
}

/// [`analyze`], and when asked to `explain` the clusters of a failure and its diff visualization:
/// the baseline faded out, tolerated differences in yellow, failing pixels in red (`None` for a
/// pass).
///
/// # Panics
/// Like [`analyze`].
pub(crate) fn analyze_with<'a>(
    baseline: impl Into<Pixels<'a>>,
    actual: impl Into<Pixels<'a>>,
    policy: &SsimPolicy,
    explain: bool,
) -> Analyzed {
    let (baseline, actual) = (baseline.into(), actual.into());
    assert_eq!(
        baseline.dimensions(),
        actual.dimensions(),
        "Image dimensions must match for SSIM analysis"
    );
    let (image_width, image_height) = baseline.dimensions();
    assert!(
        fits_analysis_budget(image_width, image_height),
        "Image exceeds the SSIM analysis budget"
    );
    let (width, height) = (image_width as usize, image_height as usize);
    let base = Img {
        pixels: baseline,
        width,
        height,
    };
    let cand = Img {
        pixels: actual,
        width,
        height,
    };

    let Some((changed, changed_pixels)) = diff_bbox(base, cand) else {
        return Analyzed {
            analysis: IDENTICAL,
            clusters: Clusters::default(),
            diff: None,
        };
    };

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the tolerance is an 8-bit channel amount; f32 precision is ample"
    )]
    let tolerance = policy.color_tolerance as f32;
    let EnvelopeGate {
        excess,
        failing: envelope_fails,
        max_excess,
        peak_excess,
    } = envelope_gate(base, cand, changed, tolerance);
    let (coarse_eval, coarse_ssim, ssim_sum, min_ssim) = structural_gate(base, cand, changed);
    let failing = failing_mask(
        base,
        changed,
        &envelope_fails,
        coarse_eval,
        &coarse_ssim,
        policy.min_similarity,
    );
    let (failing_region, clusters) = locate(base, cand, &failing, explain);
    let Failing {
        rect: fail_rect,
        mask: failing,
        pixels: failing_pixels,
        inside_changed,
    } = failing;

    let coarse_total = (width.div_ceil(2) * height.div_ceil(2)) as u64;
    let coarse_evaluated = (coarse_eval.width() * coarse_eval.height()) as u64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel counts are far below 2^52, so the f64 conversion is exact"
    )]
    let mean_ssim = (ssim_sum + (coarse_total - coarse_evaluated) as f64) / coarse_total as f64;
    let diff_image =
        (explain && failing_pixels > 0).then(|| render_diff(base, cand, fail_rect, &failing));
    let planes = Planes {
        changed,
        excess: &excess,
        coarse_eval,
        coarse_ssim: &coarse_ssim,
        fail_rect,
        failing: &failing,
    };
    let analysis = SsimAnalysis {
        mean_ssim,
        min_ssim: f64::from(min_ssim),
        max_excess: f64::from(max_excess),
        peak_excess: f64::from(peak_excess.max(0.0)),
        changed_pixels,
        changed_region: BBox(Some(changed)).to_region(),
        failing_pixels,
        failing_region: failing_region.to_region(),
        // Every changed pixel lies inside `changed`: only its windows need a scan.
        changed_local: Some(SsimRegion {
            changed_pixels,
            peak_excess: f64::from(peak_excess.max(0.0)),
            failing_pixels: inside_changed,
            ..planes.windows(changed)
        }),
        failing_local: failing_region.0.map(|rect| planes.local(rect)),
    };
    Analyzed {
        analysis,
        clusters,
        diff: diff_image,
    }
}

/// The analysis of identical images.
const IDENTICAL: SsimAnalysis = SsimAnalysis {
    mean_ssim: 1.0,
    min_ssim: 1.0,
    max_excess: 0.0,
    peak_excess: 0.0,
    changed_pixels: 0,
    changed_region: None,
    failing_pixels: 0,
    failing_region: None,
    changed_local: None,
    failing_local: None,
};

/// The full-resolution pixels failing the policy.
struct Failing {
    /// The rect the mask covers: the coarse eval rect at full resolution.
    rect: Rect,
    /// Failing pixels over `rect`.
    mask: Vec<bool>,
    /// Their number.
    pixels: u64,
    /// Failing pixels inside the bounding box of the changed pixels.
    inside_changed: u64,
}

/// The failing mask: envelope failures over `changed` plus the pixels under coarse windows of
/// `coarse_ssim` (over `coarse_eval`) below `min_similarity`.
fn failing_mask(
    base: Img<'_>,
    changed: Rect,
    envelope_fails: &[bool],
    coarse_eval: Rect,
    coarse_ssim: &[f32],
    min_similarity: f64,
) -> Failing {
    let rect = Rect {
        x0: coarse_eval.x0 * 2,
        y0: coarse_eval.y0 * 2,
        x1: (coarse_eval.x1 * 2).min(base.width),
        y1: (coarse_eval.y1 * 2).min(base.height),
    };
    let fw = rect.width();
    let mut mask = vec![false; fw * rect.height()];
    let (mut pixels, mut inside_changed) = (0u64, 0u64);
    for y in rect.y0..rect.y1 {
        for x in rect.x0..rect.x1 {
            let in_changed = changed.contains(x, y);
            let envelope =
                in_changed && envelope_fails[(y - changed.y0) * changed.width() + (x - changed.x0)];
            let structural = f64::from(
                coarse_ssim
                    [(y / 2 - coarse_eval.y0) * coarse_eval.width() + (x / 2 - coarse_eval.x0)],
            ) < min_similarity;
            if envelope || structural {
                mask[(y - rect.y0) * fw + (x - rect.x0)] = true;
                pixels += 1;
                inside_changed += u64::from(in_changed);
            }
        }
    }
    Failing {
        rect,
        mask,
        pixels,
        inside_changed,
    }
}

/// Where the policy failed: the bounding box of the pixels a failure is reported at, and their
/// clusters when asked to `group` them.
///
/// Those are the failing pixels that changed: the unchanged ones under the same failing windows
/// would only widen every cluster by the window. An area of connected failing pixels (8-connected)
/// none of which changed is reported whole, whatever fails elsewhere: a change around it that
/// passes at its own pixels can fail the window in its middle.
fn locate(base: Img<'_>, cand: Img<'_>, failing: &Failing, group: bool) -> (BBox, Clusters) {
    let (mut bounds, rect) = (BBox::default(), failing.rect);
    if failing.pixels == 0 {
        return (bounds, Clusters::default());
    }
    let width = rect.width();
    let differs = |x: usize, y: usize| base.rgba(x, y) != cand.rgba(x, y);
    let mut grid = group.then(|| Grid::new(base.width, base.height));
    let mut report = |x: usize, y: usize| {
        bounds.add(x, y);
        if let Some(grid) = &mut grid {
            grid.add(x, y);
        }
    };

    // The unchanged failing pixels; what stays set below is connected to no changed one.
    let mut apart = failing.mask.clone();
    let (mut unchanged, mut pending) = (failing.pixels, Vec::<u32>::new());
    for (x, y) in set_pixels(&failing.mask, rect).filter(|&(x, y)| differs(x, y)) {
        apart[(y - rect.y0) * width + (x - rect.x0)] = false;
        unchanged -= 1;
        report(x, y);
    }
    if unchanged > 0 {
        for start in 0..apart.len() {
            // A failing neighbor that is not set (any more) changed, or is connected to one that did.
            let is_connected = |near: usize| failing.mask[near] && !apart[near];
            if !apart[start] || !neighbors(to_u32(start), rect).any(is_connected) {
                continue;
            }
            apart[start] = false;
            pending.push(to_u32(start));
            while let Some(index) = pending.pop() {
                for near in neighbors(index, rect) {
                    if std::mem::take(&mut apart[near]) {
                        pending.push(to_u32(near));
                    }
                }
            }
        }
        for (x, y) in set_pixels(&apart, rect) {
            report(x, y);
        }
    }
    (bounds, grid.map_or_default(Grid::clusters))
}

/// The pixels of the image set in `mask` (over `rect`), row by row.
fn set_pixels(mask: &[bool], rect: Rect) -> impl Iterator<Item = (usize, usize)> + '_ {
    let rows = mask.chunks_exact(rect.width().max(1));
    rows.zip(rect.y0..).flat_map(move |(row, y)| {
        let cells = row.iter().zip(rect.x0..);
        cells.filter_map(move |(&set, x)| set.then_some((x, y)))
    })
}

/// The planes of one analysis, for the metrics of a region ([`SsimRegion`]).
struct Planes<'a> {
    /// The bounding box of the changed pixels: none lies outside it.
    changed: Rect,
    /// Envelope excess over `changed` (`f32::MIN` for unchanged pixels).
    excess: &'a [f32],
    coarse_eval: Rect,
    /// Local SSIM over `coarse_eval`.
    coarse_ssim: &'a [f32],
    fail_rect: Rect,
    /// Failing mask over `fail_rect`.
    failing: &'a [bool],
}

impl Planes<'_> {
    /// The metrics inside `rect` (full resolution, inside the image): the windows centered in
    /// its half-resolution projection, the changed and failing pixels in it, row by row over the
    /// planes the analysis computed.
    fn local(&self, rect: Rect) -> SsimRegion {
        let (mut peak, mut changed_pixels) = (f32::MIN, 0u64);
        if let Some(inside) = intersect(rect, self.changed) {
            let width = self.changed.width();
            for y in inside.y0..inside.y1 {
                let row = (y - self.changed.y0) * width;
                let (from, to) = (inside.x0 - self.changed.x0, inside.x1 - self.changed.x0);
                let excess = &self.excess[row + from..row + to];
                changed_pixels += excess.iter().filter(|&&e| e > f32::MIN).count() as u64;
                peak = excess.iter().copied().fold(peak, f32::max);
            }
        }
        let failing_pixels = intersect(rect, self.fail_rect).map_or(0, |inside| {
            let width = self.fail_rect.width();
            (inside.y0..inside.y1)
                .map(|y| {
                    let row = (y - self.fail_rect.y0) * width;
                    let (from, to) = (inside.x0 - self.fail_rect.x0, inside.x1 - self.fail_rect.x0);
                    self.failing[row + from..row + to]
                        .iter()
                        .filter(|&&failing| failing)
                        .count() as u64
                })
                .sum()
        });
        SsimRegion {
            peak_excess: f64::from(peak.max(0.0)),
            changed_pixels,
            failing_pixels,
            ..self.windows(rect)
        }
    }

    /// The region `rect` with the SSIM of the windows centered in its half-resolution projection;
    /// no pixels counted.
    fn windows(&self, rect: Rect) -> SsimRegion {
        let eval = self.coarse_eval;
        let (cx0, cy0) = ((rect.x0 / 2).max(eval.x0), (rect.y0 / 2).max(eval.y0));
        // Empty (never reversed) when `rect` lies beside the evaluated windows.
        let (cx1, cy1) = (
            rect.x1.div_ceil(2).min(eval.x1).max(cx0),
            rect.y1.div_ceil(2).min(eval.y1).max(cy0),
        );
        let (mut sum, mut min, mut windows) = (0.0f64, 1.0f32, 0u64);
        for cy in cy0..cy1 {
            let row = (cy - eval.y0) * eval.width();
            for &ssim in &self.coarse_ssim[row + cx0 - eval.x0..row + cx1 - eval.x0] {
                sum += f64::from(ssim);
                min = min.min(ssim);
                windows += 1;
            }
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "window counts are far below 2^52, so the f64 conversion is exact"
        )]
        let mean_ssim = if windows == 0 {
            1.0
        } else {
            sum / windows as f64
        };
        #[expect(
            clippy::expect_used,
            reason = "a non-empty rect always has a bounding box"
        )]
        let region = BBox(Some(rect)).to_region().expect("the rect is a region");
        SsimRegion {
            region,
            min_ssim: f64::from(min),
            mean_ssim,
            peak_excess: 0.0,
            changed_pixels: 0,
            failing_pixels: 0,
        }
    }
}

/// The part of `a` inside `b`, if any.
fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let rect = Rect {
        x0: a.x0.max(b.x0),
        y0: a.y0.max(b.y0),
        x1: a.x1.min(b.x1),
        y1: a.y1.min(b.y1),
    };
    (rect.x0 < rect.x1 && rect.y0 < rect.y1).then_some(rect)
}

/// The diff visualization of a passing analysis of `baseline` and `actual` (of the same size):
/// the baseline faded towards white with the changed pixels in yellow, for a comparison that
/// fails for another reason (its text).
pub(crate) fn passing_diff<'a>(baseline: Pixels<'a>, actual: Pixels<'a>) -> RgbaImage {
    let (width, height) = baseline.dimensions();
    let img = |pixels: Pixels<'a>| Img {
        pixels,
        width: width as usize,
        height: height as usize,
    };
    let none = Rect {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };
    render_diff(img(baseline), img(actual), none, &[])
}

/// A baseline pixel as the SSIM diff draws it: its luma faded towards white.
pub(crate) fn faded(pixel: [u8; 4]) -> [u8; 4] {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "luma is within [0, 255], so the faded value is within [170, 255]"
    )]
    let faded = luma_over_white(pixel).mul_add(1.0 / 3.0, 170.0) as u8;
    [faded, faded, faded, 255]
}

/// Baseline faded towards white, tolerated differences in yellow, failing pixels in red.
fn render_diff(base: Img<'_>, cand: Img<'_>, rect: Rect, failing: &[bool]) -> RgbaImage {
    let fw = rect.width();
    let mut diff = vec![0u8; base.pixels.raw().len()];
    let pixels = diff.as_chunks_mut::<4>().0.iter_mut().zip(
        base.pixels
            .raw()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(cand.pixels.raw().as_chunks::<4>().0),
    );
    for (i, (pixel, (b, a))) in pixels.enumerate() {
        let (x, y) = (i % base.width, i / base.width);
        *pixel = if rect.contains(x, y) && failing[(y - rect.y0) * fw + (x - rect.x0)] {
            [255, 0, 0, 255]
        } else if b != a {
            [255, 200, 0, 255]
        } else {
            faded(*b)
        };
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the dimensions came from u32 image sizes"
    )]
    let (width, height) = (base.width as u32, base.height as u32);
    #[expect(
        clippy::expect_used,
        reason = "`diff` has the length of the baseline's pixels"
    )]
    RgbaImage::from_raw(width, height, diff).expect("the diff has width * height * 4 bytes")
}

#[cfg(all(test, not(miri)))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::pedantic,
    clippy::nursery,
    reason = "test code: panics are assertions, and pedantic/nursery style lints are not enforced in tests"
)]
mod tests {
    use image::{ImageBuffer, Rgba};

    use super::*;

    const POLICY: SsimPolicy = SsimPolicy {
        min_similarity: 0.8,
        color_tolerance: 8.0,
    };

    #[test]
    fn test_a_rect_beside_the_analyzed_planes_has_no_metrics() {
        let eval = Rect {
            x0: 0,
            y0: 0,
            x1: 4,
            y1: 4,
        };
        let planes = Planes {
            changed: eval,
            excess: &[],
            coarse_eval: eval,
            coarse_ssim: &[0.5; 16],
            fail_rect: eval,
            failing: &[],
        };
        // Rows overlap the evaluated windows and the changed pixels, columns do not.
        let region = planes.local(Rect {
            x0: 12,
            y0: 0,
            x1: 16,
            y1: 4,
        });
        assert_eq!((region.min_ssim, region.mean_ssim), (1.0, 1.0));
        assert_eq!(
            (
                region.changed_pixels,
                region.failing_pixels,
                region.peak_excess
            ),
            (0, 0, 0.0)
        );
    }

    fn solid(w: u32, h: u32, c: [u8; 4]) -> RgbaImage {
        ImageBuffer::from_pixel(w, h, Rgba(c))
    }

    #[test]
    fn test_identical_images_pass_with_perfect_scores() {
        let img = solid(40, 30, [10, 20, 30, 255]);
        let a = analyze(&img, &img, &POLICY);
        assert!(a.passed());
        assert_eq!((a.mean_ssim, a.min_ssim, a.max_excess), (1.0, 1.0, 0.0));
        assert_eq!((a.peak_excess, a.changed_pixels), (0.0, 0));
        assert_eq!((a.changed_region, a.failing_region), (None, None));
        let identical = analyze_with(&img, &img, &POLICY, true);
        assert!(identical.diff.is_none());
        assert_eq!(identical.clusters, Clusters::default());
    }

    #[test]
    fn test_peak_excess_is_measured_before_subtracting_the_tolerance() {
        // A uniform +2 blue drift: on a flat area each pixel lies 2 units outside its neighbors'
        // envelope and there is no contrast allowance, so the peak is exactly 2 for any tolerance.
        let base = solid(64, 64, [63, 81, 181, 255]);
        let cand = solid(64, 64, [63, 81, 183, 255]);
        let whole = Some(Region {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        });

        let tolerant = analyze(&base, &cand, &POLICY);
        assert!(tolerant.passed(), "{tolerant:?}");
        assert_eq!(tolerant.peak_excess, 2.0);
        assert_eq!(tolerant.max_excess, 0.0, "nothing failed");
        assert_eq!(tolerant.changed_pixels, 64 * 64);
        assert_eq!(tolerant.changed_region, whole);

        // Without tolerance the same drift fails; the peak is unchanged and the failing excess is
        // the peak minus the (zero) tolerance.
        let strict = analyze(
            &base,
            &cand,
            &SsimPolicy {
                color_tolerance: 0.0,
                ..POLICY
            },
        );
        assert!(!strict.passed(), "{strict:?}");
        assert_eq!(strict.peak_excess, 2.0);
        assert_eq!(strict.max_excess, 2.0);
        assert_eq!(strict.changed_region, whole);
    }

    #[test]
    fn test_changes_inside_the_envelope_have_zero_peak_excess() {
        // A one-pixel step moved by one pixel stays inside the 3x3 envelope of the other image.
        let base = RgbaImage::from_fn(32, 32, |x, _| {
            if x < 16 {
                Rgba([0, 0, 0, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let cand = RgbaImage::from_fn(32, 32, |x, _| {
            if x < 17 {
                Rgba([0, 0, 0, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let a = analyze(&base, &cand, &POLICY);
        assert_eq!(a.peak_excess, 0.0, "{a:?}");
        assert_eq!(a.changed_pixels, 32);
    }

    /// For a verdict alone the analysis is the same, without the diff and the clusters that
    /// explain a failure.
    #[test]
    fn test_analyze_without_diff_renders_nothing_else_alike() {
        let base = solid(64, 64, [255, 255, 255, 255]);
        let mut cand = base.clone();
        cand.put_pixel(20, 30, Rgba([0, 0, 0, 255]));
        let rendered = analyze_with(&base, &cand, &POLICY, true);
        let skipped = analyze_with(&base, &cand, &POLICY, false);
        assert!(!skipped.analysis.passed());
        assert!(rendered.diff.is_some() && skipped.diff.is_none());
        assert_eq!(rendered.analysis, skipped.analysis);
        assert_eq!(rendered.clusters.count, 1);
        assert_eq!(skipped.clusters, Clusters::default());
        assert_eq!(analyze(&base, &cand, &POLICY), skipped.analysis);
    }

    #[test]
    fn test_single_saturated_pixel_in_flat_area_fails_and_is_localized() {
        let base = solid(200, 200, [255, 255, 255, 255]);
        let mut cand = base.clone();
        cand.put_pixel(120, 80, Rgba([0, 0, 0, 255]));
        let a = analyze(&base, &cand, &POLICY);
        assert!(!a.passed(), "{a:?}");
        assert!(a.mean_ssim > 0.99, "mean is diluted: {a:?}");
        assert_eq!(
            a.failing_region,
            Some(Region {
                x: 120,
                y: 80,
                width: 1,
                height: 1
            })
        );
        let found = analyze_with(&base, &cand, &POLICY, true);
        assert!(found.diff.is_some());
        // The one failing pixel is the one cluster.
        assert_eq!(
            found.clusters,
            Clusters {
                count: 1,
                largest: vec![crate::Cluster {
                    rect: a.failing_region.unwrap(),
                    pixels: 1,
                }],
            }
        );
    }

    #[test]
    fn test_imperceptible_color_drift_passes() {
        let base = solid(64, 64, [63, 81, 181, 255]);
        let cand = solid(64, 64, [63, 81, 183, 255]);
        let a = analyze(&base, &cand, &POLICY);
        assert!(a.passed(), "{a:?}");
    }

    #[test]
    fn test_hue_shift_with_similar_luma_fails() {
        let base = solid(64, 64, [0x21, 0x96, 0xF3, 255]);
        let cand = solid(64, 64, [0x4C, 0xAF, 0x50, 255]);
        let a = analyze(&base, &cand, &POLICY);
        assert!(!a.passed(), "{a:?}");
    }

    #[test]
    fn test_alpha_change_is_detected() {
        let base = solid(32, 32, [255, 255, 255, 255]);
        let cand = solid(32, 32, [255, 255, 255, 0]);
        assert!(!analyze(&base, &cand, &POLICY).passed());
    }

    #[test]
    fn test_tolerated_envelope_noise_does_not_inflate_max_excess() {
        // A lone pixel with a moderate excess (below STRONG_EXCESS, region < MIN_REGION_PIXELS) is
        // tolerated by the envelope gate; a strict structural gate fails on it instead, and the
        // reported excess must not blame the tolerated envelope noise.
        let strict = SsimPolicy {
            min_similarity: 0.95,
            ..POLICY
        };
        let base = solid(64, 64, [128, 128, 128, 255]);
        let mut cand = base.clone();
        cand.put_pixel(30, 30, Rgba([160, 160, 160, 255]));
        let a = analyze(&base, &cand, &strict);
        assert!(!a.passed(), "{a:?}");
        assert!(a.min_ssim < 0.95, "{a:?}");
        assert_eq!(a.max_excess, 0.0, "{a:?}");
    }

    #[test]
    fn test_analysis_budget_boundaries() {
        assert!(fits_analysis_budget(4096, 4096));
        assert!(fits_analysis_budget(2400, 1800));
        assert!(!fits_analysis_budget(4097, 4096));
    }

    /// Failing pixels far from each other are clusters of their own, each with the bounds of its
    /// changed pixels; the bounding box of all of them would be most of the image. A pass has
    /// none.
    #[test]
    fn test_failing_pixels_apart_are_clusters_of_their_own() {
        let base = solid(200, 120, [255, 255, 255, 255]);
        let mut cand = base.clone();
        for (x, y) in (20..23).flat_map(|x| (10..13).map(move |y| (x, y))) {
            cand.put_pixel(x, y, Rgba([0, 0, 0, 255]));
        }
        for (x, y) in (150..154).flat_map(|x| (90..94).map(move |y| (x, y))) {
            cand.put_pixel(x, y, Rgba([0, 0, 0, 255]));
        }
        let found = analyze_with(&base, &cand, &POLICY, true);
        let cluster = |x, y, side, pixels| crate::Cluster {
            rect: Region {
                x,
                y,
                width: side,
                height: side,
            },
            pixels,
        };
        assert_eq!(
            found.clusters,
            Clusters {
                count: 2,
                largest: vec![cluster(150, 90, 4, 16), cluster(20, 10, 3, 9)],
            }
        );
        // More pixels fail than changed: those under the windows the structural gate fails.
        assert!(found.analysis.failing_pixels >= 25, "{:?}", found.analysis);

        let drift = solid(200, 120, [253, 253, 253, 255]);
        let tolerated = analyze_with(&base, &drift, &POLICY, true);
        assert!(tolerated.analysis.passed());
        assert_eq!(tolerated.clusters, Clusters::default());
    }

    /// Recolors the 6x6 ring around the 2x2 pixels at (`x`, `y`): within the color tolerance, and
    /// only the window centered on the unchanged pixels inside sees enough of it to fail.
    fn draw_ring(image: &mut RgbaImage, x: u32, y: u32) {
        for (at_x, at_y) in (x - 2..x + 4).flat_map(|at_x| (y - 2..y + 4).map(move |y| (at_x, y))) {
            if !((x..x + 2).contains(&at_x) && (y..y + 2).contains(&at_y)) {
                image.put_pixel(at_x, at_y, Rgba([247, 247, 247, 255]));
            }
        }
    }

    /// A failure is reported where the diff marks it: failing pixels none of which changed are a
    /// cluster too, alone and beside a failure whose pixels did change.
    #[test]
    fn test_failing_pixels_that_did_not_change_are_a_cluster() {
        let base = solid(200, 120, [255, 255, 255, 255]);
        let mut alone = base.clone();
        draw_ring(&mut alone, 150, 90);
        let inside = crate::Cluster {
            rect: Region {
                x: 150,
                y: 90,
                width: 2,
                height: 2,
            },
            pixels: 4,
        };
        let found = analyze_with(&base, &alone, &POLICY, true);
        assert_eq!(found.analysis.failing_region, Some(inside.rect));
        assert_eq!(
            found.clusters,
            Clusters {
                count: 1,
                largest: vec![inside],
            }
        );

        let mut both = alone;
        both.put_pixel(10, 10, Rgba([0, 0, 0, 255]));
        let found = analyze_with(&base, &both, &POLICY, true);
        let diff = found.diff.unwrap();
        for (x, y) in [(10, 10), (150, 90)] {
            assert_eq!(*diff.get_pixel(x, y), Rgba([255, 0, 0, 255]), "({x}, {y})");
        }
        let dot = crate::Cluster {
            rect: Region {
                x: 10,
                y: 10,
                width: 1,
                height: 1,
            },
            pixels: 1,
        };
        assert_eq!(
            found.clusters,
            Clusters {
                count: 2,
                largest: vec![inside, dot],
            }
        );
        assert_eq!(
            found.analysis.failing_region,
            Some(Region {
                x: 10,
                y: 10,
                width: 142,
                height: 82,
            }),
            "the bounds of both"
        );
    }

    /// On generated frames the clusters are those of the red pixels of the diff, without the
    /// unchanged ones that failing pixels connect to a changed one.
    #[test]
    fn test_clusters_match_the_failing_pixels_of_the_diff() {
        const SIZE: (u32, u32) = (96, 80);
        let base = solid(SIZE.0, SIZE.1, [255, 255, 255, 255]);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |below: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % u64::from(below)) as u32
        };
        let mut mixed = 0;
        for frame in 0..150 {
            let mut cand = base.clone();
            for _ in 0..=next(3) {
                let (x, y) = (1 + next(SIZE.0 / 2 - 3), 1 + next(SIZE.1 / 2 - 3));
                draw_ring(&mut cand, x * 2, y * 2);
            }
            for _ in 0..next(3) {
                cand.put_pixel(next(SIZE.0), next(SIZE.1), Rgba([0, 0, 0, 255]));
            }
            let found = analyze_with(&base, &cand, &POLICY, true);
            let Some(diff) = found.diff else {
                assert_eq!(found.clusters, Clusters::default(), "frame {frame}");
                continue;
            };
            let failing = |x: u32, y: u32| *diff.get_pixel(x, y) == Rgba([255, 0, 0, 255]);
            let mut seen = vec![false; (SIZE.0 * SIZE.1) as usize];
            let mut grid = Grid::new(SIZE.0 as usize, SIZE.1 as usize);
            let mut bounds = BBox::default();
            let (mut with_change, mut without) = (0, 0);
            for (x, y) in (0..SIZE.1).flat_map(|y| (0..SIZE.0).map(move |x| (x, y))) {
                // The failing pixels connected to this one.
                let mut area = Vec::new();
                let mut pending = vec![(x, y)];
                while let Some((x, y)) = pending.pop() {
                    let index = (y * SIZE.0 + x) as usize;
                    if seen[index] || !failing(x, y) {
                        continue;
                    }
                    seen[index] = true;
                    area.push((x, y));
                    for near_y in y.saturating_sub(1)..=(y + 1).min(SIZE.1 - 1) {
                        for near_x in x.saturating_sub(1)..=(x + 1).min(SIZE.0 - 1) {
                            pending.push((near_x, near_y));
                        }
                    }
                }
                if area.is_empty() {
                    continue;
                }
                let changed = |&(x, y): &(u32, u32)| base.get_pixel(x, y) != cand.get_pixel(x, y);
                if area.iter().any(changed) {
                    with_change += 1;
                    area.retain(changed);
                } else {
                    without += 1;
                }
                for (x, y) in area {
                    grid.add(x as usize, y as usize);
                    bounds.add(x as usize, y as usize);
                }
            }
            mixed += u32::from(with_change > 0 && without > 0);
            assert_eq!(found.clusters, grid.clusters(), "frame {frame}");
            assert_eq!(
                found.analysis.failing_region,
                bounds.to_region(),
                "frame {frame}"
            );
        }
        assert!(mixed > 10, "only {mixed} frames fail in both ways");
    }

    #[test]
    fn test_images_smaller_than_the_window_are_handled() {
        let base = solid(3, 2, [0, 0, 0, 255]);
        let mut cand = base.clone();
        cand.put_pixel(1, 1, Rgba([255, 255, 255, 255]));
        assert!(!analyze(&base, &cand, &POLICY).passed());
        let one = solid(1, 1, [1, 2, 3, 255]);
        assert!(analyze(&one, &one, &POLICY).passed());
    }

    #[test]
    fn test_local_metrics_of_the_changed_and_failing_regions() {
        let base = ImageBuffer::from_pixel(200, 120, Rgba([255, 255, 255, 255]));
        let policy = SsimPolicy {
            min_similarity: 0.8,
            color_tolerance: 8.0,
        };
        // Identical images have no regions.
        let same = analyze(&base, &base, &policy);
        assert_eq!((same.changed_local, same.failing_local), (None, None));

        // A failing 3x3 dot: its regions are measured where it is, not diluted.
        let mut dot = base.clone();
        for (x, y) in (100..103).flat_map(|x| (60..63).map(move |y| (x, y))) {
            dot.put_pixel(x, y, Rgba([0, 0, 0, 255]));
        }
        let a = analyze(&base, &dot, &policy);
        let changed = a.changed_local.unwrap();
        assert_eq!(Some(changed.region), a.changed_region);
        assert_eq!(changed.changed_pixels, 9);
        assert!(changed.mean_ssim < a.mean_ssim, "{changed:?} vs {a:?}");
        assert_eq!(changed.min_ssim, a.min_ssim);
        let failing = a.failing_local.unwrap();
        assert_eq!(Some(failing.region), a.failing_region);
        assert_eq!(failing.failing_pixels, 9);
        assert!(failing.peak_excess > 64.0);

        // Tolerated drift: a changed region, no failing one.
        let drift = ImageBuffer::from_pixel(200, 120, Rgba([254, 255, 255, 255]));
        let a = analyze(&base, &drift, &policy);
        assert!(a.passed());
        assert!(a.changed_local.is_some());
        assert_eq!(a.failing_local, None);
    }
}
