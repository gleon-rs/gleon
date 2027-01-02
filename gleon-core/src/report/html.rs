//! HTML report generation.

use std::borrow::Cow;

use gleon_model::{
    case::{CaseErrorKind, CaseReport, Metrics, text},
    platform::PlatformKey,
};
use minijinja::{context, value::Serde};
use serde::Serialize;

use super::{
    ReportError,
    format::{CaseSummary, case_name, image_link},
};
use crate::cases::Cases;

/// Flat view of a single failed case for the HTML report template.
#[derive(Serialize)]
struct HtmlFailureDto<'a> {
    /// The test name, with its platform in a run of several ([`case_name`]).
    name: Cow<'a, str>,
    image: &'a str,
    /// The outcome (`mismatch`, `dimension_mismatch`, `missing`, `error`); the template shows the
    /// images a case kept.
    outcome: &'static str,
    /// The class of an error (`image` for undecodable images).
    error_kind: Option<&'static str>,
    error: String,
    actual_path: Option<String>,
    baseline_path: Option<String>,
    diff_path: Option<String>,
    diff_count: Option<u64>,
    actual_size: Option<String>,
    baseline_size: Option<String>,
    /// The regions of the comparison besides the whole image, with their metrics.
    regions: Vec<String>,
}

fn size(width: Option<u32>, height: Option<u32>) -> Option<String> {
    Some(format!("{}x{}", width?, height?))
}

fn html_failure_dto<'a>(
    cases: &Cases,
    key: &PlatformKey,
    report: &'a CaseReport,
    report_dir: &std::path::Path,
) -> HtmlFailureDto<'a> {
    let image = |path: Option<&String>| Some(image_link(&cases.artifact_path(path?)?, report_dir));
    let artifacts = report.artifacts.as_ref();
    let actual_path = image(artifacts.and_then(|a| a.candidate.as_ref()));
    let baseline_path = image(artifacts.and_then(|a| a.golden.as_ref()));
    let diff_path = image(artifacts.and_then(|a| a.diff.as_ref()));
    HtmlFailureDto {
        name: case_name(cases, key, report),
        image: &report.golden.path,
        outcome: report.outcome.as_str(),
        error_kind: report.error_kind.map(CaseErrorKind::as_str),
        error: CaseSummary(report).to_string(),
        actual_path,
        baseline_path,
        diff_path,
        // The marked pixels of the diff image: strict differences, and those of text that failed
        // its tolerance.
        diff_count: match report.metrics {
            Some(Metrics::Pixel {
                diff_pixels, text, ..
            }) => {
                let failed_text = text.filter(|text| text.headroom < 0.0);
                Some(diff_pixels.saturating_add(failed_text.map_or(0, |text| text.diff_pixels)))
            }
            _ => None,
        },
        actual_size: size(report.candidate.width, report.candidate.height),
        baseline_size: size(report.golden.width, report.golden.height),
        regions: report
            .regions
            .iter()
            .filter_map(|region| text::region_summary(region, report.clusters.as_ref()))
            .chain(report.clusters.iter().flat_map(text::cluster_summaries))
            .collect(),
    }
}

impl super::ReportGenerator {
    /// Generates a single self-contained HTML report string of the failed cases, most telling first,
    /// linking their images relative to `report_dir` (where the page goes; `""` for the working
    /// directory). Skips generation entirely if 100% of tests passed by returning None.
    ///
    /// # Panics
    ///
    /// Panics if the bundled template cannot be retrieved (impossible in normal builds).
    ///
    /// # Errors
    ///
    /// Returns [`ReportError::Render`] if template rendering fails.
    pub fn generate_html(
        cases: &Cases,
        report_dir: &std::path::Path,
    ) -> Result<Option<String>, ReportError> {
        let total_tests = cases.reports().len();
        let failed_tests = cases.failures().count();

        if failed_tests == 0 {
            return Ok(None);
        }

        let failures: Vec<_> = cases
            .failures_by_severity()
            .into_iter()
            .map(|(key, report)| html_failure_dto(cases, key, report, report_dir))
            .collect();

        let ctx = context! {
            total_tests => total_tests,
            failed_tests => failed_tests,
            failures => Serde(failures),
        };

        super::render("report.html", ctx).map(Some)
    }
}

#[cfg(test)]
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
    use std::path::{Path, PathBuf};

    use gleon_model::{
        case::CaseOutcome,
        platform::{PlatformConfig, PlatformKey},
    };

    use super::*;
    use crate::{
        cases::fixtures::{every_outcome, report, report_on},
        report::ReportGenerator,
    };

    #[test]
    fn test_generate_html_skips_on_success() {
        let cases = Cases::new(
            "runs/latest",
            vec![
                report("a", CaseOutcome::Identical),
                report("b", CaseOutcome::Match),
                report("c", CaseOutcome::Updated),
            ],
        );
        assert!(
            ReportGenerator::generate_html(&cases, Path::new(""))
                .unwrap()
                .is_none()
        );
        let empty = Cases::new("runs/latest", Vec::new());
        assert!(
            ReportGenerator::generate_html(&empty, Path::new(""))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_generate_html_links_the_artifacts_relative_to_the_report() {
        let cases = Cases::new(
            "/w/.gleon/runs/latest",
            vec![report("billing/form", CaseOutcome::Mismatch)],
        );
        let html = ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
            .unwrap()
            .unwrap();
        let host = PlatformKey::host();
        assert!(
            html.contains(&format!(
                "artifacts&#x2f;{host}&#x2f;billing&#x2f;form&#x2f;candidate.png"
            )),
            "{html}"
        );
        assert!(html.contains(&format!(
            "artifacts&#x2f;{host}&#x2f;billing&#x2f;form&#x2f;diff.png"
        )));
        assert!(html.contains("Mismatch: 5.00% (5 of 100px) differ"));
        assert!(html.contains("(5 diffs)"));
        assert!(!html.contains("&#x2f;w&#x2f;"), "paths are relative");
    }

    /// A mismatch of text only marks its text pixels in the diff image: they are its diffs, not
    /// the zero strict differences; text within its tolerance marks none.
    #[test]
    fn test_generate_html_counts_the_text_diffs() {
        let mut mismatch = report("billing/form", CaseOutcome::Mismatch);
        mismatch.metrics = Some(Metrics::Pixel {
            total_pixels: 100,
            diff_pixels: 0,
            tolerated_pixels: 0,
            edge_pixels: 0,
            diff_ratio: 0.0,
            headroom: 0.0,
            text: Some(gleon_model::case::TextMetrics {
                pixels: 300,
                diff_pixels: 46,
                worst_tile_diff_ratio: 0.18,
                headroom: -0.08,
            }),
        });
        let html = |report| {
            let cases = Cases::new("/w/.gleon/runs/latest", vec![report]);
            ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
                .unwrap()
                .unwrap()
        };
        assert!(html(mismatch.clone()).contains("(46 diffs)"));

        // Text within its tolerance (another OS's rasterization) marks nothing in the diff.
        if let Some(Metrics::Pixel {
            text: Some(text), ..
        }) = &mut mismatch.metrics
        {
            text.headroom = 0.82;
        }
        assert!(html(mismatch).contains("(0 diffs)"));
    }

    /// The regions of an SSIM comparison (where the change is, where it fails) are listed with
    /// their own metrics.
    #[test]
    fn test_generate_html_lists_the_regions_of_a_comparison() {
        use gleon_engine::Region;
        use gleon_model::case::{Cluster, Clusters, RegionKind, RegionMetrics, SsimHeadroom};

        let ssim = |min_ssim, mean_ssim| Metrics::Ssim {
            min_ssim,
            mean_ssim,
            max_excess: 0.0,
            peak_excess: 3.0,
            changed_pixels: 9,
            changed_region: None,
            failing_pixels: 9,
            failing_region: None,
            headroom: SsimHeadroom {
                similarity: min_ssim - 0.8,
                color: 5.0,
            },
            text: None,
        };
        let rect = |x, width| {
            Some(Region {
                x,
                y: 2,
                width,
                height: 4,
            })
        };
        let mut mismatch = report("a", CaseOutcome::Mismatch);
        mismatch.regions = vec![
            RegionMetrics::whole_image(ssim(0.5, 0.99)),
            RegionMetrics {
                kind: RegionKind::Changed,
                rect: rect(1, 30),
                metrics: ssim(0.5, 0.71),
            },
            RegionMetrics {
                kind: RegionKind::Failing,
                rect: rect(7, 16),
                metrics: ssim(0.5, 0.62),
            },
        ];
        // A failure in several places lists them after the regions, largest first; the failing
        // region bounds them all.
        let cluster = |x, pixels| Cluster {
            rect: Region {
                x,
                y: 2,
                width: 3,
                height: 4,
            },
            pixels,
        };
        mismatch.clusters = Some(Clusters {
            count: 2,
            largest: vec![cluster(7, 6), cluster(20, 3)],
        });
        let cases = Cases::new("/w/.gleon/runs/latest", vec![mismatch]);
        let html = ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
            .unwrap()
            .unwrap();
        assert!(
            html.contains("changed area (1, 2) 30x4px: min local SSIM 0.500, mean 0.710"),
            "{html}"
        );
        assert!(
            !html.contains("<li>failing area"),
            "one area of several: {html}"
        );
        let lines = [
            "<li>all failing areas (7, 2) 16x4px: min local SSIM 0.500, mean 0.620</li>",
            "<li>area (7, 2) 3x4px: 6px</li>",
            "<li>area (20, 2) 3x4px: 3px</li>",
        ];
        let places = lines.map(|line| html.find(line));
        assert!(places.iter().all(Option::is_some), "{html}");
        assert!(places.is_sorted(), "{places:?}");
    }

    /// A pixel failure has no regions of its own: the list is that of its areas, and a failure in
    /// one place has none (its summary names the place).
    #[test]
    fn test_generate_html_lists_the_areas_of_a_pixel_failure() {
        use gleon_engine::Region;
        use gleon_model::case::{Cluster, Clusters};

        const LIST: &str = "<ul class=\"test-regions\">";
        let html = |xs: &[u32]| {
            let mut mismatch = report("a", CaseOutcome::Mismatch);
            mismatch.clusters = Some(Clusters {
                count: xs.len() as u64,
                largest: xs
                    .iter()
                    .map(|&x| Cluster {
                        rect: Region {
                            x,
                            y: 2,
                            width: 1,
                            height: 2,
                        },
                        pixels: 2,
                    })
                    .collect(),
            });
            let cases = Cases::new("/w/.gleon/runs/latest", vec![mismatch]);
            ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
                .unwrap()
                .unwrap()
        };
        let several = html(&[0, 9]);
        assert!(several.contains(LIST), "{several}");
        assert!(several.contains("<li>area (0, 2) 1x2px: 2px</li><li>area (9, 2) 1x2px: 2px</li>"));
        let one = html(&[0]);
        assert!(!one.contains(LIST), "{one}");
        assert!(one.contains("differ at (0, 2) 1x2px"), "{one}");
    }

    /// Every color of the page is defined: an undefined variable falls back in silence.
    #[test]
    fn test_the_template_defines_its_css_variables() {
        let html = html_of_a_mismatch();
        for used in html.split("var(").skip(1) {
            let name = used.split([')', ',']).next().unwrap();
            assert!(html.contains(&format!("{name}:")), "{name} is undefined");
        }
    }

    fn html_of_a_mismatch() -> String {
        let cases = Cases::new("/w", vec![report("a", CaseOutcome::Mismatch)]);
        ReportGenerator::generate_html(&cases, Path::new("/w"))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn test_generate_html_relativizes_against_a_relative_report_dir() {
        // `gleon report html --out report.html` yields a report_dir of "" (relative) while the
        // run directory may be absolute. Returning the absolute path verbatim embeds
        // `file:///Users/...` links that break the moment the artifact leaves the runner.
        let cwd = std::env::current_dir().unwrap();
        let cases = Cases::new(
            cwd.join(".gleon/runs/latest"),
            vec![report("billing", CaseOutcome::Mismatch)],
        );

        let html = ReportGenerator::generate_html(&cases, Path::new(""))
            .unwrap()
            .unwrap();

        let cwd_str = cwd.to_string_lossy().replace('/', "&#x2f;");
        assert!(
            !html.contains(&cwd_str),
            "absolute paths must be relativized against the report dir"
        );
        assert!(html.contains(&format!(
            ".gleon&#x2f;runs&#x2f;latest&#x2f;artifacts&#x2f;{}&#x2f;billing",
            PlatformKey::host()
        )));
    }

    #[test]
    fn test_generate_html_every_outcome() {
        let cases = Cases::new(PathBuf::from("/w/.gleon/runs/latest"), every_outcome());
        let html = ReportGenerator::generate_html(&cases, Path::new(""))
            .unwrap()
            .unwrap();
        assert!(html.contains("Failed: 4"));
        assert!(html.contains("Total: 7"));
        assert!(html.contains("Dimension Mismatch: golden is 10x10px, test image is 20x10px"));
        assert!(html.contains("Baseline (10x10)"));
        assert!(html.contains("Error (image): candidate image: corrupt"));
        assert!(html.contains("Failed to decode image file."));
        assert!(html.contains("Missing Baseline: no golden yet"));
        // The candidate of a new golden is shown.
        assert!(html.contains("New screenshot (10x10)"));
        assert!(html.contains(&format!(
            "artifacts&#x2f;{}&#x2f;test&#x2f;missing&#x2f;candidate.png",
            PlatformKey::host()
        )));
        assert!(!html.contains("test&#x2f;identical"));
        assert!(!html.contains("test&#x2f;updated"));
    }

    #[test]
    fn test_generate_html_without_images_shows_no_comparison() {
        let mut mismatch = report("a", CaseOutcome::Mismatch);
        mismatch.artifacts = None;
        let cases = Cases::new("/w/.gleon/runs/latest", vec![mismatch]);
        let html = ReportGenerator::generate_html(&cases, Path::new(""))
            .unwrap()
            .unwrap();
        assert!(!html.contains("slider-container"), "no images, no slider");
        assert!(html.contains("Mismatch: 5.00%"));
    }

    /// The images a case kept are shown, whatever it lacks: a mismatch without its diff still
    /// compares golden and candidate, a size that is unknown is left out.
    #[test]
    fn test_generate_html_shows_what_a_case_kept() {
        let mut mismatch = report("a", CaseOutcome::Mismatch);
        mismatch.artifacts.as_mut().unwrap().diff = None;
        let mut dimensions = report("b", CaseOutcome::DimensionMismatch);
        dimensions.candidate.width = None;
        dimensions.artifacts.as_mut().unwrap().diff = None;
        let cases = Cases::new("/w/.gleon/runs/latest", vec![mismatch, dimensions]);
        let html = ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
            .unwrap()
            .unwrap();
        assert!(html.contains("slider-container"), "{html}");
        assert!(!html.contains("Diff Image"), "{html}");
        assert!(html.contains("Actual</div>"), "{html}");
        assert!(!html.contains("None"), "{html}");
    }

    /// A dimension mismatch shows its diff of both sizes next to the two images.
    #[test]
    fn test_generate_html_shows_the_diff_of_a_dimension_mismatch() {
        let cases = Cases::new(
            "/w/.gleon/runs/latest",
            vec![report("b", CaseOutcome::DimensionMismatch)],
        );
        let html = ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
            .unwrap()
            .unwrap();
        assert!(html.contains("Diff Image (both sizes)"), "{html}");
        assert!(html.contains("diff.png"), "{html}");
    }

    /// A run of two platforms names the platform of each case; a run of one does not.
    #[test]
    fn test_generate_html_names_the_platforms_of_a_joint_run() {
        let linux = PlatformConfig::Opaque("linux-x86_64".to_owned());
        let macos = PlatformConfig::Opaque("macos-aarch64".to_owned());
        let cases = Cases::new(
            "/w/.gleon/runs/latest",
            vec![
                report_on("a", CaseOutcome::Mismatch, macos),
                report_on("a", CaseOutcome::Mismatch, linux.clone()),
            ],
        );
        let html = ReportGenerator::generate_html(&cases, Path::new("/w/.gleon/runs/latest"))
            .unwrap()
            .unwrap();
        assert!(html.contains("a (linux-x86_64)"), "{html}");
        assert!(html.contains("a (macos-aarch64)"), "{html}");
        assert!(html.contains("artifacts&#x2f;macos-aarch64&#x2f;a&#x2f;diff.png"));

        let one = Cases::new(
            "/w/.gleon/runs/latest",
            vec![report_on("a", CaseOutcome::Mismatch, linux)],
        );
        let html = ReportGenerator::generate_html(&one, Path::new("/w/.gleon/runs/latest"))
            .unwrap()
            .unwrap();
        assert!(!html.contains("(linux-x86_64)"), "{html}");
    }
}
