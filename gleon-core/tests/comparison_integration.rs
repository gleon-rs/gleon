#![cfg(not(miri))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::pedantic,
    clippy::nursery,
    missing_docs,
    reason = "test code: panics are assertions, and pedantic/nursery style lints are not enforced in tests"
)]

use std::path::Path;

use gleon_engine::{
    ComparisonResult, Measurement, PixelAnalysis, PixelOptions, PixelRegions, SsimPolicy,
    compare_images, compare_images_as,
    config::{DEFAULT_COLOR_TOLERANCE, DEFAULT_MIN_SIMILARITY, Policy},
};
use image::{Rgba, RgbaImage};

fn load_fixture(name: &str) -> RgbaImage {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    image::open(&path)
        .unwrap_or_else(|e| panic!("failed to load fixture at {path:?}: {e}"))
        .into_rgba8()
}

/// Exact: pixel mode, no share of differing pixels, strict options.
const EXACT: Policy = Policy::Pixel {
    max_diff_ratio: 0.0,
    options: PixelOptions::STRICT,
};

#[test]
fn test_integration_1_pixel_difference() {
    let baseline = load_fixture("baseline_gradient_100x100.png");
    let actual = load_fixture("diff_1px_black_center_100x100.png");

    let config = EXACT;

    let result = compare_images(&baseline, &actual, &config, &PixelRegions::NONE);

    assert!(
        matches!(
            result,
            ComparisonResult::Mismatch {
                measurement: Measurement::Pixel(PixelAnalysis { diff_pixels: 1, .. }),
                ..
            }
        ),
        "Expected exactly 1 pixel mismatch, got: {result:?}"
    );

    let ComparisonResult::Mismatch { diff_image, .. } = result else {
        panic!("Expected Mismatch, but got Match");
    };
    let diff_pixel = diff_image.get_pixel(50, 50);
    assert_eq!(*diff_pixel, Rgba([255, 0, 255, 255]));
}

#[test]
fn test_integration_16_pixels_corners() {
    let baseline = load_fixture("baseline_gradient_100x100.png");
    let actual = load_fixture("diff_16px_corners_100x100.png");

    let config = EXACT;

    let result = compare_images(&baseline, &actual, &config, &PixelRegions::NONE);

    assert!(
        matches!(
            result,
            ComparisonResult::Mismatch {
                measurement: Measurement::Pixel(PixelAnalysis {
                    diff_pixels: 16,
                    ..
                }),
                ..
            }
        ),
        "Expected exactly 16 pixels mismatch, got: {result:?}"
    );
    let ComparisonResult::Mismatch { diff_image, .. } = result else {
        panic!("Expected Mismatch, but got Match");
    };

    // Check corner pixels in the diff image
    assert_eq!(*diff_image.get_pixel(0, 0), Rgba([255, 0, 255, 255]));
    assert_eq!(*diff_image.get_pixel(99, 99), Rgba([255, 0, 255, 255]));

    // Unchanged pixel should be darkened (divided by 2)
    let b_orig = baseline.get_pixel(50, 50);
    let d_match = diff_image.get_pixel(50, 50);
    assert_eq!(
        *d_match,
        Rgba([b_orig[0] / 2, b_orig[1] / 2, b_orig[2] / 2, b_orig[3]])
    );
}

#[test]
fn test_integration_transparency_difference() {
    let baseline = load_fixture("baseline_gradient_100x100.png");
    let actual = load_fixture("diff_rounded_corners_100x100.png");

    let config = EXACT;

    let result = compare_images(&baseline, &actual, &config, &PixelRegions::NONE);

    assert!(
        matches!(
            result,
            ComparisonResult::Mismatch {
                measurement: Measurement::Pixel(PixelAnalysis {
                    diff_pixels: 10,
                    ..
                }),
                ..
            }
        ),
        "Expected exactly 10 pixels mismatch due to alpha channel difference, got: {result:?}"
    );
}

#[test]
fn test_integration_dimension_mismatch_real_files() {
    let baseline = load_fixture("baseline_gradient_100x100.png");
    let actual = load_fixture("200x100.png");

    let config = EXACT;
    let result = compare_images(&baseline, &actual, &config, &PixelRegions::NONE);

    assert!(
        matches!(
            &result,
            ComparisonResult::DimensionMismatch {
                baseline_size: (100, 100),
                actual_size: (200, 100),
                diff_image: Some(diff),
            } if diff.dimensions() == (200, 100)
        ),
        "Expected DimensionMismatch with a diff, got: {result:?}"
    );
}

#[test]
#[cfg(not(miri))]
fn test_integration_ssim_large_diff() {
    let baseline = load_fixture("baseline_gradient_100x100.png");
    let actual = load_fixture("diff_16px_corners_100x100.png");

    let config = Policy::Ssim(SsimPolicy {
        min_similarity: 0.999, // Too strict similarity
        color_tolerance: DEFAULT_COLOR_TOLERANCE,
    });

    let result = compare_images(&baseline, &actual, &config, &PixelRegions::NONE);

    assert!(
        matches!(
            result,
            ComparisonResult::Mismatch {
                measurement: Measurement::Ssim { .. },
                ..
            }
        ),
        "Expected SSIM mismatch, got: {result:?}"
    );
}

/// On real renders, a comparison that keeps no diff (`gleon status`) decides and measures like
/// one that renders it (`gleon diff`): pixel and SSIM failures and passes, and another size.
#[test]
fn test_integration_without_diff_decides_like_with_diff() {
    // A 1% pixel threshold: one differing pixel of 10,000 passes.
    let pixel = Policy::Pixel {
        max_diff_ratio: 0.01,
        options: PixelOptions::STRICT,
    };
    let ssim = Policy::Ssim(SsimPolicy {
        min_similarity: DEFAULT_MIN_SIMILARITY,
        color_tolerance: DEFAULT_COLOR_TOLERANCE,
    });
    for (baseline, actual, policy, expected) in [
        (
            "dashboard_baseline.png",
            "dashboard_actual.png",
            ssim,
            "mismatch",
        ),
        (
            "dashboard_baseline.png",
            "dashboard_actual.png",
            pixel,
            "mismatch",
        ),
        (
            "aa_edge_baseline_10x10.png",
            "aa_edge_actual_10x10.png",
            ssim,
            "match",
        ),
        (
            "baseline_gradient_100x100.png",
            "diff_1px_black_center_100x100.png",
            pixel,
            "match",
        ),
        ("baseline_100x100.png", "200x100.png", pixel, "size"),
    ] {
        let (baseline, actual) = (load_fixture(baseline), load_fixture(actual));
        let rendered = compare_images(&baseline, &actual, &policy, &PixelRegions::NONE);
        let skipped: ComparisonResult<()> =
            compare_images_as(&baseline, &actual, &policy, &PixelRegions::NONE);
        let decided = match (&rendered, &skipped) {
            (
                ComparisonResult::Match { measurement: a },
                ComparisonResult::Match { measurement: b },
            ) => {
                assert_eq!(a, b);
                "match"
            }
            (
                ComparisonResult::Mismatch {
                    measurement: a,
                    clusters: found,
                    diff_image,
                },
                ComparisonResult::Mismatch {
                    measurement: b,
                    clusters: same,
                    diff_image: (),
                },
            ) => {
                assert_eq!(a, b);
                assert_eq!(same.count, 0, "a verdict alone is not located");
                assert!(found.count > 0, "{found:?}");
                assert_eq!(diff_image.dimensions(), baseline.dimensions());
                "mismatch"
            }
            (
                ComparisonResult::DimensionMismatch {
                    diff_image: Some(_),
                    ..
                },
                ComparisonResult::DimensionMismatch {
                    diff_image: None, ..
                },
            ) => "size",
            other => panic!("{policy:?} decided apart: {other:?}"),
        };
        assert_eq!(decided, expected, "{policy:?}");
    }
}
