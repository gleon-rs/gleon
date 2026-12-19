//! Every text an integration shows: failure messages, warnings and the console line. Metric
//! summaries and tolerance descriptions are the model's (`gleon_model::case::text`), shared with
//! the reports of the CLI.
//!
//! The missing-golden message is Flutter's own; other integrations can show their own from the
//! `missing` verdict.

#![forbid(unsafe_code)]

use std::fmt::Write as _;

pub use gleon_model::case::text::{dimension_summary, metrics_summary, text_tolerance, tolerance};
use gleon_model::{
    case::{
        CaseOutcome, Metrics, TextMetrics,
        text::{MAX_DECIMALS, at_most_tight, color, decimal, percent, signed, similarity},
    },
    tolerance::{TextTolerance, Tolerance},
};

/// One-character console marker of `outcome`.
const fn symbol(outcome: CaseOutcome) -> &'static str {
    match outcome {
        CaseOutcome::Identical => "=",
        CaseOutcome::Match => "✓",
        CaseOutcome::Mismatch => "✗",
        CaseOutcome::DimensionMismatch => "≠",
        CaseOutcome::Error => "!",
        CaseOutcome::Updated => "↻",
        CaseOutcome::Missing => "?",
    }
}

/// Appends the text of a console line to `detail`: text can fail on its own, so its line shows
/// it too; ignored text only its share.
fn write_text_clause(
    detail: &mut String,
    text: Option<TextMetrics>,
    text_tolerance: Option<TextTolerance>,
) {
    match (text, text_tolerance) {
        (Some(text), Some(TextTolerance(share))) if share >= 1.0 => {
            let _infallible = write!(
                detail,
                "  text {}% of a tile (ignored)",
                percent(text.worst_tile_diff_ratio)
            );
        }
        (Some(text), Some(TextTolerance(share))) => {
            let _infallible = write!(
                detail,
                "  text {}% of a tile ({}, {}%)",
                percent(text.worst_tile_diff_ratio),
                at_most_tight(share),
                signed(decimal(text.headroom * 100.0, 2, MAX_DECIMALS))
            );
        }
        _ => {}
    }
}

/// The one-line console summary of a golden, e.g.
/// `gleon ✓ test/goldens/swatch.png  ssim 0.931 (≥0.800, +0.131)  color 5.2 (≤8, +2.8)  12 ms`.
pub fn console_line(
    golden_path: &str,
    outcome: CaseOutcome,
    tolerance: &Tolerance,
    text_tolerance: Option<TextTolerance>,
    total_ms: f64,
    metrics: Option<&Metrics>,
    message: Option<&str>,
) -> String {
    let detail = match (metrics, *tolerance) {
        (
            Some(&Metrics::Ssim {
                min_ssim,
                peak_excess,
                headroom,
                text,
                ..
            }),
            Tolerance::Ssim {
                min_similarity,
                color_tolerance,
            },
        ) => {
            let mut detail = format!(
                "ssim {} (≥{}, {})  color {} (≤{}, {})",
                similarity(min_ssim),
                similarity(min_similarity),
                signed(similarity(headroom.similarity)),
                color(peak_excess),
                decimal(color_tolerance, 0, 2),
                signed(color(headroom.color))
            );
            write_text_clause(&mut detail, text, text_tolerance);
            detail
        }
        (
            Some(&Metrics::Pixel {
                diff_pixels,
                tolerated_pixels,
                edge_pixels,
                diff_ratio,
                headroom,
                text,
                ..
            }),
            Tolerance::Pixel { .. } | Tolerance::Exact {},
        ) => {
            let max_diff_ratio = tolerance.max_diff_ratio();
            let mut detail = format!(
                "pixel {}% ({diff_pixels} px, {}, {}%)",
                percent(diff_ratio),
                at_most_tight(max_diff_ratio),
                signed(decimal(headroom * 100.0, 2, MAX_DECIMALS))
            );
            if tolerated_pixels > 0 {
                let _infallible = write!(detail, ", {tolerated_pixels} tolerated");
            }
            if edge_pixels > 0 {
                let _infallible = write!(detail, ", {edge_pixels} on edges");
            }
            write_text_clause(&mut detail, text, text_tolerance);
            detail
        }
        _ => match outcome {
            CaseOutcome::Identical | CaseOutcome::Updated | CaseOutcome::Missing => {
                outcome.as_str().to_owned()
            }
            CaseOutcome::Match
            | CaseOutcome::Mismatch
            | CaseOutcome::DimensionMismatch
            | CaseOutcome::Error => message.unwrap_or_else(|| outcome.as_str()).to_owned(),
        },
    };
    format!(
        "gleon {} {golden_path}  {detail}  {total_ms:.0} ms",
        symbol(outcome)
    )
}

/// Masks of a call or rule that reached beyond the image of `golden_uri`; the engine clipped
/// them, so they may hide less than intended.
pub fn clamped_masks(golden_uri: &str, count: usize) -> String {
    let (masks, reach, were) = if count == 1 {
        ("mask", "reaches", "was")
    } else {
        ("masks", "reach", "were")
    };
    format!(
        "gleon: {count} {masks} of golden \"{golden_uri}\" {reach} beyond the image and {were} \
         clipped to it."
    )
}

/// The call's text tolerance of `golden_uri` could not apply, so its text was compared like
/// everything else.
pub fn unused_text_tolerance(golden_uri: &str) -> String {
    format!(
        "gleon: the text tolerance of golden \"{golden_uri}\" did not apply: the candidate came \
         without text regions."
    )
}

/// The clause of a failure against a golden recorded on `origin`, another platform; `assumed`
/// when the golden has no stamp and the `fallback_platform` of its workspace is its origin.
pub fn recorded_on(origin: &str, assumed: bool) -> String {
    let assumed = if assumed {
        " (the `fallback_platform`)"
    } else {
        ""
    };
    format!(" The golden was recorded on {origin}{assumed}.")
}

/// The clause of a failure on the `fallback_platform` under `GLEON_REQUIRE_CANONICAL` against a
/// golden recorded on `origin`, another platform, compared as a golden of this platform.
pub fn required_canonical(origin: &str) -> String {
    format!(
        " The golden was recorded on {origin}, and GLEON_REQUIRE_CANONICAL compares it as a golden \
         of this platform (the `fallback_platform`): update it here."
    )
}

/// The warning on the `fallback_platform` for a golden recorded on `origin`, another platform.
pub fn non_canonical(golden_uri: &str, origin: &str) -> String {
    format!(
        "gleon: golden \"{golden_uri}\" was recorded on {origin}, not on this platform (the \
         `fallback_platform`), so its text is not compared here: update it here to record it \
         again."
    )
}

/// Flutter's message for a missing golden, with the command that records it.
pub fn missing_golden(golden_uri: &str) -> String {
    format!(
        "Could not be compared against non-existent file: \"{golden_uri}\". Record it with \
         `flutter test --update-goldens`."
    )
}

/// An invalid `.gleon/gleon.yaml`, or a golden whose name its rules cannot take.
pub fn config_error(config_path: &str, message: &str) -> String {
    format!("gleon: {config_path}: {message}")
}

/// Why update mode did not record a candidate that is no complete PNG
/// ([`gleon_model::origin::is_complete_png`]).
pub const INCOMPLETE_CANDIDATE: &str = "the candidate is not a complete PNG.";

/// Update mode did not record the candidate: no comparison could use it as the golden (no
/// complete PNG, or an image over the SSIM analysis budget). The golden stays as it was.
pub fn cannot_record(golden_uri: &str, message: &str) -> String {
    format!("Golden \"{golden_uri}\": gleon cannot record it: {message}")
}

/// The golden could not be read or compared (a corrupt PNG, an I/O error); never a pass.
pub fn could_not_compare(golden_uri: &str, message: &str) -> String {
    format!("Golden \"{golden_uri}\": gleon could not compare: {message}")
}

/// A failed comparison: `reason`, where the artifacts are, then where the case `report` of the
/// golden is (its absolute path: a golden a rule covers always records one) and what reads it,
/// or, for a golden no rule covers, a pointer to `.gleon/gleon.yaml`.
pub fn failure(golden_uri: &str, reason: &str, feedback: &str, report: Option<&str>) -> String {
    let mut message = format!("Golden \"{golden_uri}\": {reason}{feedback}");
    match report {
        Some(report) => {
            let _infallible = write!(
                message,
                "\nCase report: {report} (the gleon CLI turns the reports of a run into one: \
                 `gleon report html`)."
            );
        }
        None => message.push_str(
            "\nTip: a tolerance for this golden goes into .gleon/gleon.yaml (see the package \
             README).",
        ),
    }
    message
}

/// The warning of update mode for a golden it kept: recorded on `origin`, another platform, and
/// the new image passes against it with its text ignored; only `fallback`, the
/// `fallback_platform`, records it again.
pub fn kept_foreign(golden_uri: &str, origin: &str, fallback: &str) -> String {
    format!(
        "gleon: golden \"{golden_uri}\" was kept: it was recorded on {origin}, and the new image \
         passes against it with its text ignored; `--update-goldens` on {fallback} (the \
         `fallback_platform`) records it again."
    )
}

/// The warning, once per session, for a golden whose text differed but was not compared because
/// no platform is known to have recorded it (no stamp, no `fallback_platform`).
pub fn unknown_origin(golden_uri: &str) -> String {
    format!(
        "gleon: golden \"{golden_uri}\" has no platform stamp, so its text is not compared \
         (it differs here): record it with --update-goldens on the platform that should compare \
         text, or name that platform as the `fallback_platform` of .gleon/gleon.yaml."
    )
}

/// The warning, once per session, for a golden recorded on `origin`, another platform of this
/// OS (`host`): another version of it or another CPU, whose text differed but was not compared:
/// every version of an OS draws text its own way.
///
/// The stamp decides where text is compared, so naming `host` as the `fallback_platform` alone
/// changes nothing: the golden has to be recorded here again too (update mode on the fallback
/// platform records again what other platforms recorded).
pub fn other_os_version(golden_uri: &str, origin: &str, host: &str) -> String {
    format!(
        "gleon: golden \"{golden_uri}\" was recorded on {origin}, and this is {host}: its text \
         is not compared across versions or CPUs of an OS (it differs here). To compare its \
         text here, name {host} as the `fallback_platform` of .gleon/gleon.yaml, then record it \
         again here with --update-goldens."
    )
}

/// Where the failure artifacts of a failed comparison were written, and which of them shows the
/// differences (`diff`: its file name, when the failure has a diff image).
pub fn feedback(failures_dir: &str, diff: Option<&str>) -> String {
    let mut feedback = format!("\nFailure feedback can be found at {failures_dir}");
    if let Some(diff) = diff {
        let _infallible = write!(feedback, " (the differences: `{diff}`)");
    }
    feedback
}

/// Printed once per session when `GLEON_METRICS` asks for metrics without a workspace.
pub const MISSING_WORKSPACE_WARNING: &str = "gleon: GLEON_METRICS is set but there is no \
     .gleon/gleon.yaml: create it (see the package README); metrics are written to \
     .gleon/runs/latest/cases/.";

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
    use gleon_model::case::SsimHeadroom;

    use super::*;

    #[test]
    fn test_console_lines() {
        let ssim = Metrics::Ssim {
            min_ssim: 0.931,
            mean_ssim: 0.99,
            max_excess: 0.0,
            peak_excess: 5.2,
            changed_pixels: 10,
            changed_region: None,
            failing_pixels: 0,
            failing_region: None,
            headroom: SsimHeadroom {
                similarity: 0.131,
                color: 2.8,
            },
            text: None,
        };
        let default_ssim = Tolerance::Ssim {
            min_similarity: 0.8,
            color_tolerance: 8.0,
        };
        assert_eq!(
            console_line(
                "test/goldens/swatch.png",
                CaseOutcome::Match,
                &default_ssim,
                None,
                12.4,
                Some(&ssim),
                None
            ),
            "gleon ✓ test/goldens/swatch.png  ssim 0.931 (≥0.800, +0.131)  color 5.2 (≤8, +2.8)  12 ms"
        );
        let pixel = Metrics::Pixel {
            total_pixels: 100,
            diff_pixels: 2,
            tolerated_pixels: 0,
            edge_pixels: 0,
            diff_ratio: 0.02,
            headroom: -0.01,
            text: None,
        };
        assert_eq!(
            console_line(
                "a.png",
                CaseOutcome::Mismatch,
                &Tolerance::pixel(0.01),
                None,
                3.0,
                Some(&pixel),
                None
            ),
            "gleon ✗ a.png  pixel 2.00% (2 px, ≤1.00%, -1.00%)  3 ms"
        );
        // Pixels the options let pass are counted apart.
        let tolerated = Metrics::Pixel {
            total_pixels: 100,
            diff_pixels: 2,
            tolerated_pixels: 40,
            edge_pixels: 3,
            diff_ratio: 0.02,
            headroom: -0.01,
            text: None,
        };
        assert_eq!(
            console_line(
                "a.png",
                CaseOutcome::Mismatch,
                &Tolerance::pixel(0.01),
                None,
                3.0,
                Some(&tolerated),
                None
            ),
            "gleon ✗ a.png  pixel 2.00% (2 px, ≤1.00%, -1.00%), 40 tolerated, 3 on edges  3 ms"
        );
        let unchanged = Metrics::Pixel {
            total_pixels: 100_000,
            diff_pixels: 0,
            tolerated_pixels: 0,
            edge_pixels: 0,
            diff_ratio: 0.0,
            headroom: 0.0,
            text: None,
        };
        assert_eq!(
            console_line(
                "a.png",
                CaseOutcome::Match,
                &Tolerance::Exact {},
                None,
                0.6,
                Some(&unchanged),
                None
            ),
            "gleon ✓ a.png  pixel 0.00% (0 px, ≤0.00%, +0.00%)  1 ms"
        );
        // A positive threshold too small to show is not `≤<0.0001%`.
        assert_eq!(
            console_line(
                "a.png",
                CaseOutcome::Match,
                &Tolerance::pixel(1e-9),
                None,
                0.6,
                Some(&unchanged),
                None
            ),
            "gleon ✓ a.png  pixel 0.00% (0 px, <0.0001%, +0.00%)  1 ms"
        );
        let text_only = Metrics::Pixel {
            total_pixels: 100_000,
            diff_pixels: 0,
            tolerated_pixels: 0,
            edge_pixels: 0,
            diff_ratio: 0.0,
            headroom: 0.0,
            text: Some(TextMetrics {
                pixels: 300,
                diff_pixels: 46,
                worst_tile_diff_ratio: 0.18,
                headroom: -0.08,
            }),
        };
        assert_eq!(
            console_line(
                "a.png",
                CaseOutcome::Mismatch,
                &Tolerance::Exact {},
                Some(TextTolerance(0.1)),
                1.0,
                Some(&text_only),
                None
            ),
            "gleon ✗ a.png  pixel 0.00% (0 px, ≤0.00%, +0.00%)  text 18.00% of a tile (≤10.00%, \
             -8.00%)  1 ms"
        );
        // Ignored text (the default) shows only its share, not a 100% bound.
        assert_eq!(
            console_line(
                "a.png",
                CaseOutcome::Match,
                &Tolerance::Exact {},
                Some(TextTolerance::DEFAULT),
                1.0,
                Some(&text_only),
                None
            ),
            "gleon ✓ a.png  pixel 0.00% (0 px, ≤0.00%, +0.00%)  text 18.00% of a tile (ignored)  1 ms"
        );
        let line = |outcome, message| {
            console_line(
                "a.png",
                outcome,
                &Tolerance::Exact {},
                None,
                1.0,
                None,
                message,
            )
        };
        assert_eq!(
            line(CaseOutcome::Identical, None),
            "gleon = a.png  identical  1 ms"
        );
        assert_eq!(
            line(CaseOutcome::Updated, None),
            "gleon ↻ a.png  updated  1 ms"
        );
        assert_eq!(
            line(CaseOutcome::Error, Some("bad PNG")),
            "gleon ! a.png  bad PNG  1 ms"
        );
        assert_eq!(
            line(CaseOutcome::DimensionMismatch, None),
            "gleon ≠ a.png  dimension_mismatch  1 ms"
        );
        assert_eq!(
            line(CaseOutcome::Missing, Some("ignored")),
            "gleon ? a.png  missing  1 ms"
        );
    }

    #[test]
    fn test_messages() {
        assert_eq!(
            missing_golden("goldens/a.png"),
            "Could not be compared against non-existent file: \"goldens/a.png\". Record it \
             with `flutter test --update-goldens`."
        );
        assert_eq!(
            config_error("/w/.gleon/gleon.yaml", "bad"),
            "gleon: /w/.gleon/gleon.yaml: bad"
        );
        assert_eq!(
            could_not_compare("a.png", "boom"),
            "Golden \"a.png\": gleon could not compare: boom"
        );
        assert_eq!(
            feedback("/t/failures/", Some("a_gleonDiff.png")),
            "\nFailure feedback can be found at /t/failures/ (the differences: `a_gleonDiff.png`)"
        );
        let feedback = feedback("/t/failures/", None);
        assert_eq!(
            failure(
                "a.png",
                "x.",
                &feedback,
                Some("/t/.gleon/runs/latest/cases/macos-aarch64/a.json")
            ),
            "Golden \"a.png\": x.\nFailure feedback can be found at /t/failures/\nCase report: \
             /t/.gleon/runs/latest/cases/macos-aarch64/a.json (the gleon CLI turns the reports of \
             a run into one: `gleon report html`)."
        );
        assert_eq!(
            clamped_masks("a.png", 1),
            "gleon: 1 mask of golden \"a.png\" reaches beyond the image and was clipped to it."
        );
        assert_eq!(
            clamped_masks("a.png", 2),
            "gleon: 2 masks of golden \"a.png\" reach beyond the image and were clipped to it."
        );
        assert!(failure("a.png", "x.", &feedback, None).ends_with(
            "\nTip: a tolerance for this golden goes into .gleon/gleon.yaml (see the package \
             README)."
        ));
        assert_eq!(
            unused_text_tolerance("a.png"),
            "gleon: the text tolerance of golden \"a.png\" did not apply: the candidate came \
             without text regions."
        );
        assert_eq!(
            MISSING_WORKSPACE_WARNING,
            "gleon: GLEON_METRICS is set but there is no .gleon/gleon.yaml: create it (see the \
             package README); metrics are written to .gleon/runs/latest/cases/."
        );
        assert_eq!(
            kept_foreign("a.png", "linux-x86_64", "macos-aarch64"),
            "gleon: golden \"a.png\" was kept: it was recorded on linux-x86_64, and the new image \
             passes against it with its text ignored; `--update-goldens` on macos-aarch64 (the \
             `fallback_platform`) records it again."
        );
        assert!(
            unknown_origin("a.png").starts_with("gleon: golden \"a.png\" has no platform stamp")
        );
    }
}
