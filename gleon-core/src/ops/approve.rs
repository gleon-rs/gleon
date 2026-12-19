//! Baseline approval: promotes the candidates of failed cases to baselines.
//!
//! The cases come from the case reports of the latest run (or of downloaded copies of
//! `.gleon/runs/latest`, e.g. the CI artifacts of other machines), each failed one with its
//! candidate image in the artifacts directory. A case of `gleon diff` ([`CLI_TOOL`]) becomes a
//! manifest plus blob on the platform the case ran on; a case of an integration whose goldens are
//! PNG files in the repository (no `golden.blob`) overwrites that file.
//!
//! Every candidate is checked before anything is written, so a bad one approves nothing.

use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    path::{Component, Path, PathBuf},
};

use gleon_model::{
    case::{CaseOutcome, CaseReport, RunId, Sha256Hex},
    compare::{self, CompareError},
    fs::Durability,
    platform::{PlatformConfig, PlatformError, PlatformKey},
    rules::{RuleSet, Selection},
    tolerance::Tolerance,
};
use rayon::prelude::*;
use thiserror::Error;

use crate::{
    cases::{Cases, CasesError, check_run_dir},
    config::Baselines,
    context::ResolvedContext,
    manifest::{ManifestError, SingleTestManifest, WorkspaceIndex},
    ops::{
        common::{CoreError, build_manifest, ensure_initialized, phash_of},
        diff::CLI_TOOL,
    },
    paths::GleonPaths,
};

/// Where an approved candidate goes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Target {
    /// The manifest and blob of the test `name` on the platform `platform_key` (`gleon diff`).
    Manifest {
        platform_key: PlatformKey,
        name: String,
    },
    /// A golden file of an integration, inside the workspace.
    File(PathBuf),
}

/// A candidate to approve.
struct Candidate<'a> {
    report: &'a CaseReport,
    /// The key of the platform the case ran on.
    platform_key: PlatformKey,
    /// Its hash: a kept candidate always has one (`CaseReport::validate`).
    sha256: &'a Sha256Hex,
    file: PathBuf,
    target: Target,
}

impl Candidate<'_> {
    /// The case as approved.
    fn approved(&self) -> ApprovedCase {
        ApprovedCase {
            platform: self.platform_key.clone(),
            name: self.report.name.clone(),
        }
    }
}

/// A checked candidate and what approving it writes.
enum Approval<'a> {
    /// The candidate becomes the golden file `golden`.
    File {
        candidate: &'a Candidate<'a>,
        golden: &'a Path,
    },
    /// The candidate becomes a blob and the manifest of its test on `platform_key`.
    Manifest {
        candidate: &'a Candidate<'a>,
        platform_key: &'a PlatformKey,
        phash: String,
        width: u32,
        height: u32,
    },
}

const MAX_IMAGE_FILE_SIZE: u64 = 64 * 1024 * 1024; // 64 MB

/// The bytes of the candidate, size-checked and checked to be the candidate its case report
/// describes.
fn read_candidate(candidate: &Candidate<'_>) -> Result<Vec<u8>, ApproveError> {
    use std::io::Read as _;

    let path = &candidate.file;
    let io_error = |source| ApproveError::Io {
        path: path.clone(),
        source,
    };
    let file = std::fs::File::open(path).map_err(io_error)?;
    let size = file.metadata().map_err(io_error)?.len();
    let too_large = |size| ApproveError::ImageTooLarge {
        path: path.clone(),
        size,
        limit: MAX_IMAGE_FILE_SIZE,
    };
    if size > MAX_IMAGE_FILE_SIZE {
        return Err(too_large(size));
    }
    let mut bytes = Vec::new();
    // Bounded again: the file may grow after its size was read.
    let read = file
        .take(MAX_IMAGE_FILE_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)? as u64;
    if read > MAX_IMAGE_FILE_SIZE {
        return Err(too_large(read));
    }
    if Sha256Hex::of(&bytes) != *candidate.sha256 {
        return Err(ApproveError::CandidateChanged {
            name: candidate.report.name.clone(),
            path: path.clone(),
        });
    }
    Ok(bytes)
}

/// Writes `blob`, the blob of `candidate` (read again), unless the cache holds it already.
///
/// Blobs are named by their content and written atomically: one that holds the bytes its name
/// says is this one (cases often share a candidate), and a durable write costs an fsync. A
/// symbolic link or a file of other bytes (a changed cache) is no blob
/// (`storage::holds_blob`, as `gleon stage` checks): it is replaced, never written through.
fn save_candidate_blob(blob: &Path, candidate: &Candidate<'_>) -> Result<(), ApproveError> {
    if crate::storage::holds_blob(blob, candidate.sha256) {
        return Ok(());
    }
    crate::storage::save_blob(blob, &read_candidate(candidate)?).map_err(|source| {
        ApproveError::Io {
            path: blob.to_path_buf(),
            source,
        }
    })
}

/// The tolerances the baseline of `report` at `target` may be compared under, each of which it
/// must fit ([`compare::check_size`]).
///
/// `gleon diff` compares a manifest under the rule of the workspace (`rules`, its config) for the
/// screenshot alone: once no rule selects it, nothing compares it. An integration compares a
/// golden file under the tolerance of its test call, else the rule's, else exact: the case
/// recorded the one its run used (a call's is never in the config), the rule may have changed
/// since. Without a config the recorded tolerance is all there is.
fn baseline_tolerances(
    rules: Option<&RuleSet>,
    target: &Target,
    report: &CaseReport,
) -> [Option<Tolerance>; 2] {
    let recorded = Some(report.comparison.tolerance);
    let of_rule = rules.map(|rules| match rules.select(&report.golden.path) {
        Selection::Rule(index) => Some(rules.rule(index).tolerance),
        Selection::Excluded | Selection::Unmatched => None,
    });
    match (target, of_rule) {
        (Target::Manifest { .. } | Target::File(_), None) => [recorded, None],
        (Target::Manifest { .. }, Some(of_rule)) => [of_rule, None],
        (Target::File(_), Some(of_rule)) => [recorded, of_rule],
    }
}

/// Reads and checks the candidate: an image the tolerances of its baseline can compare (from the
/// header, before the pixels are decoded), decoded in full (a golden file or blob must hold a
/// whole image, not a valid header alone), and measured for a manifest.
fn check<'a>(
    candidate: &'a Candidate<'a>,
    rules: Option<&RuleSet>,
) -> Result<Approval<'a>, ApproveError> {
    let bytes = read_candidate(candidate)?;
    let decode_error = |e| match e {
        ManifestError::Image(source) => ApproveError::ImageDecode {
            path: candidate.file.clone(),
            source,
        },
        other => CoreError::Manifest(other).into(),
    };
    let (width, height) = SingleTestManifest::validate_image_bytes(&bytes).map_err(decode_error)?;
    baseline_tolerances(rules, &candidate.target, candidate.report)
        .into_iter()
        .flatten()
        .try_for_each(|tolerance| compare::check_size(&tolerance, width, height))
        .map_err(|source| ApproveError::Uncomparable {
            name: candidate.report.name.clone(),
            source,
        })?;
    let image = SingleTestManifest::decode_validated(&bytes).map_err(decode_error)?;
    Ok(match &candidate.target {
        Target::File(golden) => Approval::File { candidate, golden },
        Target::Manifest { platform_key, .. } => Approval::Manifest {
            candidate,
            platform_key,
            phash: phash_of(image),
            width,
            height,
        },
    })
}

/// Errors that can occur during baseline approval.
#[derive(Debug, Error)]
pub enum ApproveError {
    /// A case of `gleon diff` (a manifest baseline) in a workspace whose baselines are golden
    /// files: approving it would create manifests and blobs there.
    #[error(
        "'{name}' is a case of `gleon diff`, whose baselines are manifests, but this workspace \
         keeps golden files (`baselines: goldens` in .gleon/gleon.yaml): approve it in a \
         manifest workspace, or remove the report (`gleon clean`)"
    )]
    ManifestCaseInGoldensWorkspace {
        /// The test name of the case.
        name: String,
    },

    /// No failed case with a candidate image to approve.
    #[error(
        "No failed cases with candidate images{filters} to approve in {paths}: run the tests (or \
         `gleon diff`) first, or pass the downloaded `.gleon/runs/latest` of a CI run with \
         --from{skipped}"
    )]
    NothingToApprove {
        /// The run directories that were read, listed for the message.
        paths: String,
        /// The filters, listed for the message (` matching 'a', 'b'`), or empty.
        filters: String,
        /// The warning about the skipped cases of integrations on its own line, or empty.
        skipped: String,
    },

    /// The candidate image of a case is not the one its report describes.
    #[error(
        "The candidate of '{name}' at '{path}' does not match its case report: the run changed \
         it, run the tests again"
    )]
    CandidateChanged {
        /// The test name.
        name: String,
        /// The candidate image.
        path: PathBuf,
    },

    /// An integration's golden path that approve does not write: no `.png` file, inside a hidden
    /// directory such as `.git/`, `.github/` or `.gleon/`, a symlink or a path leading outside the
    /// workspace through one, or an existing file that is no PNG.
    #[error(
        "Refusing to write the golden '{path}' of '{name}': approve only replaces PNG goldens \
         inside the workspace, outside hidden directories and not through symlinks"
    )]
    UnsafeGoldenPath {
        /// The test name.
        name: String,
        /// The golden path of the case report.
        path: String,
    },

    /// A case of an integration whose baseline is a blob: no integration keeps manifests yet.
    #[error(
        "Cannot approve '{name}' of '{tool}': its baseline is a blob, which only `gleon diff` \
         cases are approved into"
    )]
    UnsupportedBaseline {
        /// The test name.
        name: String,
        /// The integration that wrote the case.
        tool: String,
    },

    /// Two cases (of two platforms or two runs) offer different candidates for the same baseline.
    #[error(
        "Different candidates for '{name}': '{first}' and '{second}': {}",
        ConflictHint { name, first: first_platform, second: second_platform }
    )]
    ConflictingCandidates {
        /// The test name.
        name: String,
        /// The first candidate file.
        first: PathBuf,
        /// The key of the platform of the first candidate.
        first_platform: PlatformKey,
        /// The second candidate file.
        second: PathBuf,
        /// The key of the platform of the second candidate.
        second_platform: PlatformKey,
    },

    /// Image file exceeds maximum allowed size.
    #[error("Image file '{path}' exceeds maximum size of {limit} bytes (actual: {size} bytes)")]
    ImageTooLarge {
        /// The path to the oversized image.
        path: PathBuf,
        /// The image's actual size in bytes.
        size: u64,
        /// The maximum allowed size in bytes.
        limit: u64,
    },

    /// A candidate no comparison under the tolerance of its baseline could use
    /// ([`compare::check_size`]: under SSIM larger than the analysis budget), which `gleon diff`
    /// or the integration would fail.
    #[error("'{name}' cannot be compared under its tolerance: {source}")]
    Uncomparable {
        /// The test name of the case.
        name: String,
        /// Why it cannot be compared.
        #[source]
        source: CompareError,
    },

    /// Error decoding image file.
    #[error("Image decode error for '{path}'")]
    ImageDecode {
        /// The path to the image that failed to decode.
        path: PathBuf,
        /// The underlying decode error.
        #[source]
        source: image::ImageError,
    },

    /// A candidate cannot be read, or a golden or blob cannot be written.
    #[error("cannot access '{path}': {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },

    /// The `fallback_platform` names no OS, OS version and architecture an integration's process
    /// could run on, so none of its case reports would be the canonical one.
    #[error("the `fallback_platform` of the workspace: {0}")]
    FallbackPlatform(#[source] PlatformError),

    /// The case reports cannot be read.
    #[error(transparent)]
    Cases(#[from] CasesError),

    /// Error shared across `ops::*` operations.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// How to approve one of two conflicting candidates: a `<platform>/<name>` filter when their
/// platforms differ, else one run at a time (a filter cannot tell the runs of one platform apart).
struct ConflictHint<'a> {
    name: &'a str,
    first: &'a PlatformKey,
    second: &'a PlatformKey,
}

impl std::fmt::Display for ConflictHint<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            name,
            first,
            second,
        } = self;
        if first == second {
            f.write_str("approve one run at a time")
        } else {
            write!(
                f,
                "approve one platform (`{first}/{name}` or `{second}/{name}`)"
            )
        }
    }
}

/// An approved case: the test `name` on the platform keyed `platform`, shown as
/// `<platform>/<name>` (its place under `cases/`); ordered by platform, then name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ApprovedCase {
    /// The key of the platform the case ran on.
    pub platform: PlatformKey,
    /// The test name.
    pub name: String,
}

impl std::fmt::Display for ApprovedCase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.platform, self.name)
    }
}

/// Result summary of approving screenshots.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApproveResult {
    /// The cases approved, sorted by platform key, then name.
    pub approved: Vec<ApprovedCase>,
    /// What reading the runs skipped (see [`Cases::warnings`]), then the cases of integrations on
    /// other platforms whose golden the fallback platform reported too.
    pub warnings: Vec<String>,
}

/// Whether `report`, which ran on the platform keyed `key`, names `filter` (whole names): its test
/// name, `<platform>/<test name>` (as under `cases/`) or golden path starts with it.
///
/// A bare platform key matches every case of that platform. Test names and `<platform>/<test
/// name>` are both tried, so `linux-x86_64/foo` matches the test `linux-x86_64/foo` of every
/// platform and the test `foo` of `linux-x86_64`.
fn matches_filter(report: &CaseReport, key: &PlatformKey, filter: &Path) -> bool {
    let matches_golden = |golden: &str| {
        let golden = Path::new(golden);
        golden.starts_with(filter) || golden.with_extension("").starts_with(filter)
    };
    let name = Path::new(&report.name);
    name.starts_with(filter)
        || filter
            .strip_prefix(key.as_str())
            .is_ok_and(|rest| name.starts_with(rest))
        || matches_golden(&report.golden.path)
}

/// Whether `file` resolves inside `base_dir`: its nearest existing directory, symlinks followed,
/// lies there (the missing ones are created inside it).
fn resolves_inside(base_dir: &Path, file: &Path) -> bool {
    let Ok(base) = base_dir.canonicalize() else {
        return false;
    };
    file.ancestors()
        .skip(1)
        .find_map(|dir| dir.canonicalize().ok())
        .is_some_and(|dir| dir.starts_with(base))
}

/// The golden file of an integration case inside the workspace at `base_dir`, if approve may
/// write it: a `.png` path outside hidden directories, not a symlink nor through one out of the
/// workspace, and no file there that is not a PNG. The case reports may come from a CI artifact
/// of untrusted code, so they never pick another file.
fn golden_file(base_dir: &Path, report: &CaseReport) -> Result<PathBuf, ApproveError> {
    use std::io::Read as _;

    let path = Path::new(&report.golden.path);
    let file = base_dir.join(path);
    let is_link = std::fs::symlink_metadata(&file).is_ok_and(|meta| meta.file_type().is_symlink());
    // The PNG header (the signature and the 25 bytes of the header chunk) is enough to tell.
    let mut head = Vec::new();
    let replaces_no_png = std::fs::File::open(&file)
        .and_then(|file| file.take(33).read_to_end(&mut head))
        .is_ok_and(|_| gleon_model::origin::png_size(&head).is_none());
    if !is_png_outside_hidden_dirs(path)
        || is_link
        || replaces_no_png
        || !resolves_inside(base_dir, &file)
    {
        return Err(ApproveError::UnsafeGoldenPath {
            name: report.name.clone(),
            path: report.golden.path.clone(),
        });
    }
    Ok(file)
}

/// Whether `path` names a `.png` file outside hidden directories.
fn is_png_outside_hidden_dirs(path: &Path) -> bool {
    let is_png = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
    is_png
        && !path.components().any(|component| {
            matches!(component, Component::Normal(name) if name.to_string_lossy().starts_with('.'))
        })
}

/// Where the candidate of `report`, which ran on the platform keyed `platform_key`, goes.
fn target(
    base_dir: &Path,
    baselines: Baselines,
    report: &CaseReport,
    platform_key: &PlatformKey,
) -> Result<Target, ApproveError> {
    if report.source.tool == CLI_TOOL {
        if baselines == Baselines::Goldens {
            return Err(ApproveError::ManifestCaseInGoldensWorkspace {
                name: report.name.clone(),
            });
        }
        return Ok(Target::Manifest {
            platform_key: platform_key.clone(),
            name: report.name.clone(),
        });
    }
    if report.golden.blob.is_some() {
        return Err(ApproveError::UnsupportedBaseline {
            name: report.name.clone(),
            tool: report.source.tool.clone(),
        });
    }
    golden_file(base_dir, report).map(Target::File)
}

/// Whether an integration's `report` ran on `tracking` (the `fallback_platform` of
/// `.gleon/gleon.yaml`), matched the way integrations match it
/// ([`PlatformConfig::matches_platform`]): its candidate wins over other platforms'. `tracking`
/// is checked first ([`check_tracking`]); a report whose platform cannot be read is not
/// canonical.
fn is_canonical(report: &CaseReport, tracking: Option<&PlatformConfig>) -> bool {
    report.source.tool != CLI_TOOL
        && tracking.is_some_and(|tracking| {
            tracking
                .matches_platform(&report.platform)
                .unwrap_or_default()
        })
}

/// Checks `tracking` when a case report of the `loaded` runs comes from an integration: it is
/// matched with their platforms, so one no process runs on (no OS version, another form of it)
/// is an error instead of a fallback platform that is never the canonical one. Without such a
/// report it names a directory of manifests, whatever its key.
fn check_tracking(
    loaded: &[(&Path, Cases)],
    tracking: Option<&PlatformConfig>,
) -> Result<(), ApproveError> {
    let Some(tracking) = tracking else {
        return Ok(());
    };
    let integration = loaded
        .iter()
        .flat_map(|(_, cases)| cases.reports())
        .any(|report| report.source.tool != CLI_TOOL);
    if integration {
        tracking
            .validate_host_names()
            .map_err(ApproveError::FallbackPlatform)?;
    }
    Ok(())
}

/// The candidates of the failed cases of the `loaded` runs that match `filters`, one per
/// baseline, and the cases skipped because the fallback platform (`tracking`) reported their
/// golden too: passed, it is canonical; failed, its own candidate replaces it.
fn candidates_of<'a>(
    base_dir: &Path,
    baselines: Baselines,
    filters: &[PathBuf],
    loaded: &'a [(&'a Path, Cases)],
    tracking: Option<&PlatformConfig>,
) -> Result<(Vec<Candidate<'a>>, Vec<ApprovedCase>), ApproveError> {
    // The goldens of integrations the fallback platform reported, whatever their outcome.
    let canonical = loaded
        .iter()
        .flat_map(|(_, cases)| cases.reports())
        .filter(|report| is_canonical(report, tracking))
        .map(|report| report.golden.path.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut candidates = Vec::<Candidate<'a>>::new();
    let mut skipped = Vec::new();
    // The index in `candidates` of the candidate of each target.
    let mut by_target = HashMap::<Target, usize>::new();
    for (_, cases) in loaded {
        for (platform_key, report) in cases.keyed() {
            let can_approve = matches!(
                report.outcome,
                CaseOutcome::Mismatch | CaseOutcome::DimensionMismatch | CaseOutcome::Missing
            ) && (filters.is_empty()
                || filters
                    .iter()
                    .any(|filter| matches_filter(report, platform_key, filter)));
            if !can_approve {
                continue;
            }
            // A valid report keeps its candidate under `.gleon/runs/`, inside the run directory.
            let (Some(file), Some(sha256)) = (
                report
                    .artifacts
                    .as_ref()
                    .and_then(|artifacts| cases.artifact_path(artifacts.candidate.as_ref()?)),
                report.candidate.sha256.as_ref(),
            ) else {
                continue;
            };
            let candidate = Candidate {
                report,
                platform_key: platform_key.clone(),
                sha256,
                file,
                target: target(base_dir, baselines, report, platform_key)?,
            };
            if report.source.tool != CLI_TOOL
                && !is_canonical(report, tracking)
                && canonical.contains(report.golden.path.as_str())
            {
                skipped.push(candidate.approved());
                continue;
            }
            match by_target.entry(candidate.target.clone()) {
                Entry::Occupied(first) => {
                    let first = &candidates[*first.get()];
                    if first.sha256 != candidate.sha256 {
                        return Err(ApproveError::ConflictingCandidates {
                            name: report.name.clone(),
                            first: first.file.clone(),
                            first_platform: first.platform_key.clone(),
                            second: candidate.file,
                            second_platform: candidate.platform_key,
                        });
                    }
                    // The same candidate from another run (e.g. two jobs of one platform).
                }
                Entry::Vacant(slot) => {
                    let _ = slot.insert(candidates.len());
                    candidates.push(candidate);
                }
            }
        }
    }
    // Once per case (two runs of one platform report it twice), in the order of approvals.
    skipped.sort_unstable();
    skipped.dedup();
    Ok((candidates, skipped))
}

/// The warning about the `skipped` cases of integrations, if any.
fn skipped_cases(skipped: &[ApprovedCase]) -> Option<String> {
    (!skipped.is_empty()).then(|| {
        format!(
            "Skipped {} case(s) of other platforms whose golden the `fallback_platform` reported \
             too: {}.",
            skipped.len(),
            ListedCases(skipped)
        )
    })
}

/// The cases as `<platform>/<name>`, separated by `, `.
#[derive(Debug, Clone, Copy)]
pub struct ListedCases<'a>(pub &'a [ApprovedCase]);

impl std::fmt::Display for ListedCases<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, case) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{case}")?;
        }
        Ok(())
    }
}

/// The order approvals are written in: golden files, then the manifests of the fallback platform
/// `fallback`, then those of every other platform, each platform's together. Another platform
/// prunes an override equal to the fallback platform's baseline against its manifests, so these
/// must be final by then.
fn write_order<'a>(
    approval: &Approval<'a>,
    fallback: Option<&PlatformKey>,
) -> (u8, Option<&'a PlatformKey>) {
    match approval {
        Approval::File { .. } => (0, None),
        Approval::Manifest { platform_key, .. } if Some(*platform_key) == fallback => (1, None),
        Approval::Manifest { platform_key, .. } => (2, Some(*platform_key)),
    }
}

/// The manifests of the platform keyed `key` in `indexes`, loaded on first use.
fn index_of<'i, 'k>(
    indexes: &'i mut HashMap<&'k PlatformKey, WorkspaceIndex>,
    paths: &GleonPaths,
    key: &'k PlatformKey,
) -> Result<&'i mut WorkspaceIndex, ApproveError> {
    Ok(match indexes.entry(key) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry
            .insert(WorkspaceIndex::load(paths.manifests_dir(key)).map_err(CoreError::Manifest)?),
    })
}

/// `paths` without `.` components: paths from the shell (`./shots/a`) filter like their plain
/// form.
fn plain_filters(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .map(|path| {
            path.components()
                .filter(|component| *component != Component::CurDir)
                .collect()
        })
        .collect()
}

/// [`ApproveError::NothingToApprove`] in `runs` with `filters`, after the `skipped` warning.
fn nothing_to_approve(
    runs: &[PathBuf],
    filters: &[PathBuf],
    skipped: Option<String>,
) -> ApproveError {
    let quoted = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| format!("'{}'", path.display()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    ApproveError::NothingToApprove {
        paths: quoted(runs),
        filters: if filters.is_empty() {
            String::new()
        } else {
            format!(" matching {}", quoted(filters))
        },
        skipped: skipped.map_or_else(String::new, |skipped| format!("\n{skipped}")),
    }
}

/// Promotes the candidates of the failed cases of a run to baselines.
///
/// Failed cases are `mismatch`, `dimension_mismatch` and `missing`. Cases of `gleon diff` become
/// manifests and blobs on the platform of the case, cases of integrations without manifests
/// overwrite their golden PNG file, stamped with the platform of the case
/// ([`gleon_model::origin`]); when the fallback platform (`fallback_platform`) reported a golden
/// (passed: it is canonical; failed: its candidate replaces it), the cases of other platforms for
/// it are skipped with a warning. Every candidate is checked before the first write.
///
/// `runs` are directories standing in for `.gleon/runs/latest` (the downloaded runs of CI jobs,
/// with `cases/` and `artifacts/`), each read as it is; without them the latest run of the
/// workspace is read, picked with `run_id` (`GLEON_RUN_ID`). `paths` keeps only the cases whose
/// test name, `<platform>/<test name>` (as under `cases/`) or golden path starts with one of them
/// (whole names, `./` ignored); a bare platform key keeps every case of that platform.
///
/// Manifests of the fallback platform (`fallback_platform`) are written before those of the other
/// platforms, which drop an override equal to its new baseline. The approved cases are listed
/// sorted by platform, then name.
///
/// # Errors
///
/// Returns an error if the workspace is not initialized, if one of `runs` is no run directory,
/// if the runs have no failed case with a candidate image (after filtering), if the case reports
/// or a candidate cannot be read, if a candidate is not the one its report describes, exceeds the
/// maximum size or fails to decode, if no comparison under the tolerances of its baseline could
/// use a candidate ([`ApproveError::Uncomparable`]), if a golden path is not one approve writes,
/// if two cases (of
/// two platforms or two runs) offer different candidates for one baseline, or if writing
/// manifests, blobs or goldens fails.
pub fn approve_workspace(
    context: &ResolvedContext,
    paths: &[PathBuf],
    runs: &[PathBuf],
    run_id: Option<&RunId>,
) -> Result<ApproveResult, ApproveError> {
    let base_dir = context.base_dir.as_path();
    let gleon_paths = ensure_initialized(base_dir)?;
    let own_run = [gleon_paths.runs_latest()];
    let (runs, run_id) = if runs.is_empty() {
        (&own_run[..], run_id)
    } else {
        for run in runs {
            check_run_dir(run)?;
        }
        (runs, None)
    };
    let loaded = runs
        .iter()
        .map(|run| Cases::load(run, run_id).map(|cases| (run.as_path(), cases)))
        .collect::<Result<Vec<_>, _>>()?;

    let filters = plain_filters(paths);
    let tracking = context
        .config
        .as_ref()
        .and_then(|config| config.fallback_platform.as_ref());
    check_tracking(&loaded, tracking)?;
    let (candidates, skipped) =
        candidates_of(base_dir, context.baselines(), &filters, &loaded, tracking)?;
    let skipped = skipped_cases(&skipped);
    if candidates.is_empty() {
        return Err(nothing_to_approve(runs, &filters, skipped));
    }

    // Checked (and decoded) in parallel, one image in memory per thread; nothing is written
    // unless every candidate is fine.
    let rules = context.config.as_ref().map(RuleSet::new);
    let mut approvals = candidates
        .par_iter()
        .map(|candidate| check(candidate, rules.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    let fallback = context.fallback_platform_key.as_ref();
    approvals.sort_by_key(|approval| write_order(approval, fallback));

    let blobs_dir = gleon_paths.blob_scheme_dir("sha256");
    // The manifests of each platform, loaded once and updated as approvals are written: the
    // fallback platform's are its final ones when another platform compares with them.
    let mut indexes = HashMap::<&PlatformKey, WorkspaceIndex>::new();
    let mut approved = Vec::with_capacity(approvals.len());
    for approval in approvals {
        let write = |path: &Path, bytes: &[u8]| {
            gleon_model::fs::write_atomically(path, bytes, Durability::Durable).map_err(|source| {
                ApproveError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            })
        };
        let (candidate, platform_key, phash, width, height) = match approval {
            Approval::File { candidate, golden } => {
                // Read again: it must still be the checked candidate. Stamped with the platform
                // it was recorded on, whose text compares it.
                let png = read_candidate(candidate)?;
                let stamped = gleon_model::origin::stamp(&png, &candidate.platform_key);
                write(golden, stamped.as_deref().unwrap_or(&png))?;
                approved.push(candidate.approved());
                continue;
            }
            Approval::Manifest {
                candidate,
                platform_key,
                phash,
                width,
                height,
            } => (candidate, platform_key, phash, width, height),
        };
        let report = candidate.report;
        let sha256_hex = candidate.sha256.as_str();
        save_candidate_blob(&blobs_dir.join(sha256_hex), candidate)?;

        let new_manifest = build_manifest(sha256_hex, &phash, width, height)?;
        let matches_fallback = match fallback.filter(|&fallback| fallback != platform_key) {
            Some(fallback) => index_of(&mut indexes, &gleon_paths, fallback)?
                .get(&report.name)
                .is_some_and(|fb_manifest| fb_manifest.hash == new_manifest.hash),
            None => false,
        };
        let workspace_index = index_of(&mut indexes, &gleon_paths, platform_key)?;
        let manifests_dir = gleon_paths.manifests_dir(platform_key);

        if matches_fallback {
            // If a local override existed on disk, remove it to keep repository sparse
            let _ = workspace_index
                .remove_test(&manifests_dir, &report.name)
                .map_err(CoreError::Manifest)?;
            tracing::debug!(
                "Approved test '{}' matches fallback platform manifest — pruned/skipped local override.",
                report.name
            );
        } else {
            workspace_index
                .save_test(&manifests_dir, &report.name, &new_manifest)
                .map_err(CoreError::Manifest)?;
        }

        approved.push(candidate.approved());
    }

    approved.sort_unstable();
    Ok(ApproveResult {
        approved,
        warnings: loaded
            .iter()
            .flat_map(|(_, cases)| cases.warnings().iter().cloned())
            .chain(skipped)
            .collect(),
    })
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
    use gleon_model::{compare::CompareError, platform::PlatformFields, tolerance::Tolerance};
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::{
        cases::fixtures::{report, report_on},
        config::GleonConfig,
        manifest::ImageHash,
    };

    /// A workspace with `.gleon/` and the context of its host platform.
    fn workspace() -> (tempfile::TempDir, ResolvedContext) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".gleon")).unwrap();
        let ctx = ResolvedContext {
            base_dir: temp.path().to_path_buf(),
            ..ResolvedContext::default()
        };
        (temp, ctx)
    }

    /// A 10x10 PNG of `shade`.
    fn png(shade: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbaImage::from_pixel(10, 10, image::Rgba([shade, 0, 0, 255]))
            .write_to(&mut io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn windows() -> PlatformConfig {
        PlatformConfig::Structured(PlatformFields {
            os: Some("windows".to_owned()),
            arch: Some("x86_64".to_owned()),
            ..PlatformFields::default()
        })
    }

    fn linux() -> PlatformConfig {
        PlatformConfig::Structured(PlatformFields {
            os: Some("linux".to_owned()),
            arch: Some("x86_64".to_owned()),
            ..PlatformFields::default()
        })
    }

    /// Records a failed case `name` of `tool` with `candidate` in the run directory
    /// `runs_latest` (run `run-1`, platform `platform`); its golden is `goldens/<name>.png`.
    fn failed_case_on(
        runs_latest: &Path,
        name: &str,
        tool: &str,
        outcome: CaseOutcome,
        candidate: &[u8],
        platform: PlatformConfig,
    ) -> CaseReport {
        let key = platform.key().unwrap();
        let mut case = report_on(name, outcome, platform);
        // One run: the goldens of this run need not exist on disk.
        case.run_id = Some(RunId::new("run-1").unwrap());
        case.source.tool = tool.to_owned();
        case.golden.path = format!("goldens/{name}.png");
        case.candidate.sha256 = Some(Sha256Hex::of(candidate));
        let file = runs_latest.join(format!("artifacts/{key}/{name}/candidate.png"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, candidate).unwrap();
        write_case(runs_latest, &case);
        case
    }

    fn failed_case(
        runs_latest: &Path,
        name: &str,
        tool: &str,
        outcome: CaseOutcome,
        candidate: &[u8],
    ) -> CaseReport {
        failed_case_on(runs_latest, name, tool, outcome, candidate, linux())
    }

    fn write_case(runs_latest: &Path, case: &CaseReport) {
        let key = case.platform_key().unwrap();
        let json = runs_latest.join(format!("cases/{key}/{}.json", case.name));
        std::fs::create_dir_all(json.parent().unwrap()).unwrap();
        std::fs::write(json, serde_json::to_vec(case).unwrap()).unwrap();
    }

    fn runs_latest(ctx: &ResolvedContext) -> PathBuf {
        ctx.base_dir.join(".gleon/runs/latest")
    }

    fn manifest_of(ctx: &ResolvedContext, platform_key: &str, name: &str) -> SingleTestManifest {
        let file = ctx
            .base_dir
            .join(".gleon/manifests")
            .join(platform_key)
            .join(format!("{name}.json"));
        SingleTestManifest::load(file).unwrap()
    }

    const LINUX: &str = "linux-x86_64";

    /// The platform of an integration on macOS 27 (`macos-27-aarch64`).
    fn macos() -> PlatformConfig {
        PlatformConfig::Structured(PlatformFields {
            os: Some("macos".to_owned()),
            os_version: Some("27".to_owned()),
            arch: Some("aarch64".to_owned()),
            ..PlatformFields::default()
        })
    }

    const MACOS: &str = "macos-27-aarch64";

    /// A config whose `fallback_platform` is `fallback` (YAML).
    fn tracked_on(fallback: &str) -> Option<GleonConfig> {
        let yaml = format!(
            "required_version: \">=0.1.0\"\nfallback_platform: {fallback}\n\
             screenshots:\n  - include: \"**/*.png\"\n    mode: pixel\n    diff: {{ threshold: 0.01 }}\n"
        );
        Some(GleonConfig::from_yaml_str(&yaml).unwrap())
    }

    /// The approved cases as `<platform>/<name>`.
    fn approved(res: &ApproveResult) -> Vec<String> {
        res.approved.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn test_approve_error_display() {
        let err: ApproveError = CoreError::NotInitialized.into();
        assert!(err.to_string().contains("not initialized"));

        let nothing = ApproveError::NothingToApprove {
            paths: "'foo'".to_owned(),
            filters: " matching 'a/b'".to_owned(),
            skipped: String::new(),
        };
        assert!(
            nothing.to_string().starts_with(
                "No failed cases with candidate images matching 'a/b' to approve in 'foo'"
            ),
            "{nothing}"
        );

        let decode = ApproveError::ImageDecode {
            path: PathBuf::from("bar.png"),
            source: image::ImageError::Limits(image::error::LimitError::from_kind(
                image::error::LimitErrorKind::DimensionError,
            )),
        };
        assert!(
            decode
                .to_string()
                .contains("Image decode error for 'bar.png'")
        );

        let too_large = ApproveError::Uncomparable {
            name: "ssim/a".to_owned(),
            source: CompareError::TooLarge {
                width: 4097,
                height: 4096,
            },
        };
        assert_eq!(
            too_large.to_string(),
            "'ssim/a' cannot be compared under its tolerance: 4097x4096 exceeds the SSIM \
             analysis budget of 16777216 pixels; use exact or pixel mode or a smaller capture"
        );
        assert!(std::error::Error::source(&too_large).is_some());
    }

    #[test]
    fn test_approve_not_initialized() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = ResolvedContext {
            base_dir: temp.path().to_path_buf(),
            ..ResolvedContext::default()
        };
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::Core(CoreError::NotInitialized))
        ));
    }

    #[test]
    fn test_approve_without_failed_cases() {
        let (_temp, ctx) = workspace();
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::NothingToApprove { .. })
        ));

        // Passing cases and errors have nothing to approve.
        let latest = runs_latest(&ctx);
        for (name, outcome) in [("a", CaseOutcome::Match), ("b", CaseOutcome::Error)] {
            write_case(&latest, &report(name, outcome));
        }
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::NothingToApprove { .. })
        ));
        let err = approve_workspace(&ctx, &[], &[PathBuf::from("relative")], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::Cases(CasesError::NotARun { ref path }) if path == Path::new("relative")),
            "{err}"
        );
        std::fs::create_dir_all(latest.join("cases")).unwrap();
        let err = approve_workspace(&ctx, &[PathBuf::from("b")], &[latest], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::NothingToApprove { ref filters, .. } if filters == " matching 'b'"),
            "{err}"
        );
    }

    /// A goldens workspace never gets manifests: a case of `gleon diff` there is refused before
    /// anything is written.
    #[test]
    fn test_approve_refuses_manifest_cases_in_a_goldens_workspace() {
        let (temp, mut ctx) = workspace();
        ctx.config = Some(GleonConfig {
            baselines: Baselines::Goldens,
            ..GleonConfig::default()
        });
        let latest = runs_latest(&ctx);
        failed_case(&latest, "shots/a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::ManifestCaseInGoldensWorkspace { ref name } if name == "shots/a"),
            "{err}"
        );
        assert!(!temp.path().join(".gleon/manifests").exists());
        assert!(!temp.path().join(".gleon/blobs").exists());
    }

    /// Paths from the shell (`./shots/a`) filter like their plain form.
    #[test]
    fn test_approve_filters_ignore_a_leading_dot() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "shots/a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        failed_case(&latest, "shots/b", CLI_TOOL, CaseOutcome::Mismatch, &png(2));
        let res = approve_workspace(&ctx, &[PathBuf::from("./shots/a")], &[], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/shots/a"]);
    }

    /// One bad candidate approves nothing: every candidate is checked before the first write.
    #[test]
    fn test_approve_writes_nothing_when_a_candidate_is_bad() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        failed_case(&latest, "b", "gleon_flutter", CaseOutcome::Missing, &png(2));
        failed_case(&latest, "z", CLI_TOOL, CaseOutcome::Mismatch, &png(3));
        std::fs::write(
            latest.join("artifacts/linux-x86_64/z/candidate.png"),
            png(9),
        )
        .unwrap();
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::CandidateChanged { ref name, .. }) if name == "z"
        ));
        assert!(!temp.path().join(".gleon/manifests").exists());
        assert!(!temp.path().join(".gleon/blobs").exists());
        assert!(!temp.path().join("goldens/b.png").exists());

        std::fs::remove_file(latest.join("artifacts/linux-x86_64/z/candidate.png")).unwrap();
        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::Io { ref path, .. } if path.ends_with("z/candidate.png")),
            "{err}"
        );
        assert!(err.to_string().contains("candidate.png"), "{err}");
    }

    /// A golden that cannot be written fails with its path, after the checks passed.
    #[test]
    fn test_approve_names_the_golden_it_cannot_write() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "g", "gleon_flutter", CaseOutcome::Missing, &png(1));
        std::fs::create_dir_all(temp.path().join("goldens/g.png/inside")).unwrap();
        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::Io { ref path, .. } if path.ends_with("goldens/g.png")),
            "{err}"
        );
    }

    /// A golden that is a symlink, or lies behind one leading out of the workspace, is never
    /// written: approve would write wherever it points.
    #[cfg(unix)]
    #[test]
    fn test_approve_does_not_write_through_symlinks() {
        let (temp, ctx) = workspace();
        let outside = tempfile::tempdir().unwrap();
        let latest = runs_latest(&ctx);
        std::fs::create_dir_all(temp.path().join("goldens")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("target.txt"),
            temp.path().join("goldens/a.png"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join("linked")).unwrap();
        for golden in ["goldens/a.png", "linked/b.png", "linked/new/c.png"] {
            let mut case =
                failed_case(&latest, "g", "gleon_flutter", CaseOutcome::Missing, &png(1));
            case.golden.path = golden.to_owned();
            write_case(&latest, &case);
            let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
            assert!(
                matches!(err, ApproveError::UnsafeGoldenPath { .. }),
                "{golden}: {err}"
            );
        }
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    /// Whether approving `ctx`'s run fails with the SSIM budget of the case `ssim/a`
    /// (4097x4096), and wrote nothing.
    fn refuses_over_budget(ctx: &ResolvedContext) -> bool {
        let refused = matches!(
            approve_workspace(ctx, &[], &[], None),
            Err(ApproveError::Uncomparable {
                ref name,
                source: CompareError::TooLarge {
                    width: 4097,
                    height: 4096,
                },
            }) if name == "ssim/a"
        );
        refused
            && !ctx.base_dir.join(".gleon/manifests").exists()
            && !ctx.base_dir.join(".gleon/blobs").exists()
    }

    /// A candidate over the SSIM analysis budget would become a baseline no comparison can use
    /// (`gleon diff` fails it): refused from its header, nothing written. Without a config the
    /// case's own tolerance decides.
    #[test]
    fn test_approve_refuses_an_ssim_candidate_over_the_analysis_budget() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        let mut case = failed_case(
            &latest,
            "ssim/a",
            CLI_TOOL,
            CaseOutcome::DimensionMismatch,
            include_bytes!("../../tests/fixtures/ssim_budget_4097x4096.png"),
        );
        case.comparison.tolerance = Tolerance::Ssim {
            min_similarity: 0.8,
            color_tolerance: 8.0,
        };
        write_case(&latest, &case);
        assert!(refuses_over_budget(&ctx));
    }

    /// The tolerances a baseline must fit: `gleon diff` compares a manifest under the rule of its
    /// screenshot alone (none, once no rule selects it), an integration compares a golden file
    /// under its test call's tolerance (recorded in the case) or the rule's; without a config the
    /// recorded one is all there is.
    #[test]
    fn test_baseline_tolerances_follow_who_compares_the_baseline() {
        let ssim = Tolerance::Ssim {
            min_similarity: 0.8,
            color_tolerance: 8.0,
        };
        let mut report = report("shots/a", CaseOutcome::Missing);
        report.golden.path = "shots/a.png".to_owned();
        report.comparison.tolerance = ssim;
        let config = |yaml: &str| RuleSet::new(&GleonConfig::from_yaml_str(yaml).unwrap());
        let ruled = config("screenshots:\n  - include: 'shots/*.png'\n    mode: exact\n");
        let excluded = config(
            "exclude: ['shots/a.png']\nscreenshots:\n  - include: 'shots/*.png'\n    mode: exact\n",
        );
        let manifest = Target::Manifest {
            platform_key: PlatformKey::host().clone(),
            name: "shots/a".to_owned(),
        };
        let file = Target::File(PathBuf::from("shots/a.png"));
        let exact = Tolerance::Exact {};
        for (rules, target, expected) in [
            (None, &manifest, [Some(ssim), None]),
            (Some(&ruled), &manifest, [Some(exact), None]),
            (Some(&excluded), &manifest, [None, None]),
            (None, &file, [Some(ssim), None]),
            (Some(&ruled), &file, [Some(ssim), Some(exact)]),
            (Some(&excluded), &file, [Some(ssim), None]),
        ] {
            assert_eq!(baseline_tolerances(rules, target, &report), expected);
        }
    }

    /// An integration's golden file is checked like a manifest: an image no comparison under its
    /// tolerance could use, or a candidate with a valid header but a broken body, is refused and
    /// the golden stays as it is.
    #[test]
    fn test_approve_checks_integration_goldens_before_writing() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        let golden = temp.path().join("goldens/g.png");
        let mut case = failed_case(
            &latest,
            "g",
            "gleon_flutter",
            CaseOutcome::Missing,
            include_bytes!("../../tests/fixtures/ssim_budget_4097x4096.png"),
        );
        case.comparison.tolerance = Tolerance::Ssim {
            min_similarity: 0.8,
            color_tolerance: 8.0,
        };
        write_case(&latest, &case);
        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::Uncomparable { ref name, .. } if name == "g"),
            "{err}"
        );
        assert!(!golden.exists());

        failed_case(
            &latest,
            "g",
            "gleon_flutter",
            CaseOutcome::Missing,
            include_bytes!("../../tests/fixtures/truncated_100x100.png"),
        );
        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::ImageDecode { ref path, .. } if path.ends_with("g/candidate.png")),
            "{err}"
        );
        assert!(!golden.exists());
    }

    /// A directory where the blob goes is neither used nor replaced: the error names its path.
    #[test]
    fn test_approve_reports_a_directory_in_place_of_the_blob() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        let sha = hex::encode(Sha256::digest(png(1)));
        let blob = temp.path().join(".gleon/blobs/sha256").join(&sha);
        std::fs::create_dir_all(&blob).unwrap();

        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::Io { ref path, .. } if path.ends_with(&sha)),
            "{err}"
        );
        assert!(blob.is_dir());
    }

    /// A blob that is a symbolic link is no blob (`storage::holds_blob`): approving writes the
    /// candidate's bytes in its place instead of trusting the link.
    #[cfg(unix)]
    #[test]
    fn test_approve_replaces_a_linked_blob() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        let blobs = temp.path().join(".gleon/blobs/sha256");
        std::fs::create_dir_all(&blobs).unwrap();
        let elsewhere = temp.path().join("elsewhere.png");
        std::fs::write(&elsewhere, png(1)).unwrap();
        let blob = blobs.join(hex::encode(Sha256::digest(png(1))));
        std::os::unix::fs::symlink(&elsewhere, &blob).unwrap();

        approve_workspace(&ctx, &[], &[], None).unwrap();
        let meta = std::fs::symlink_metadata(&blob).unwrap();
        assert!(meta.is_file() && !meta.file_type().is_symlink());
        assert_eq!(std::fs::read(&blob).unwrap(), png(1));
    }

    /// A blob is kept only when it holds the bytes its name says (`storage::holds_blob`), as
    /// `gleon stage` keeps one: a changed cache is healed by approving, not trusted for being a
    /// regular file.
    #[test]
    fn test_approve_replaces_a_blob_holding_other_bytes() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        let blobs = temp.path().join(".gleon/blobs/sha256");
        std::fs::create_dir_all(&blobs).unwrap();
        let blob = blobs.join(Sha256Hex::of(&png(1)).as_str());
        std::fs::write(&blob, png(2)).unwrap();

        approve_workspace(&ctx, &[], &[], None).unwrap();
        assert_eq!(std::fs::read(&blob).unwrap(), png(1));
    }

    /// The baseline is compared under the rule of the workspace for its screenshot, not the
    /// tolerance the run used: a rule switched to SSIM after the run refuses the candidate.
    #[test]
    fn test_approve_checks_the_budget_under_the_current_rule() {
        let (_temp, mut ctx) = workspace();
        let latest = runs_latest(&ctx);
        // Recorded under `exact`.
        failed_case(
            &latest,
            "ssim/a",
            CLI_TOOL,
            CaseOutcome::DimensionMismatch,
            include_bytes!("../../tests/fixtures/ssim_budget_4097x4096.png"),
        );
        ctx.config = Some(
            GleonConfig::from_yaml_str(
                "screenshots:\n  - include: 'goldens/ssim/*.png'\n    mode: ssim\n",
            )
            .unwrap(),
        );
        assert!(refuses_over_budget(&ctx));
    }

    #[test]
    fn test_approve_picks_the_run_of_the_caller() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        let other = RunId::new("other").unwrap();
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], Some(&other)),
            Err(ApproveError::NothingToApprove { .. })
        ));
        let run = RunId::new("run-1").unwrap();
        let res = approve_workspace(&ctx, &[], &[], Some(&run)).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/a"]);
    }

    #[test]
    fn test_approve_cli_cases_as_manifests_of_their_platform() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(
            &latest,
            "auth/login",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(1),
        );
        failed_case(
            &latest,
            "author/profile",
            CLI_TOOL,
            CaseOutcome::Missing,
            &png(2),
        );

        // "auth" matches `auth/login`, not `author/profile` (whole names).
        let filtered = approve_workspace(&ctx, &[PathBuf::from("auth")], &[], None).unwrap();
        assert_eq!(approved(&filtered), ["linux-x86_64/auth/login"]);
        // The manifests of the platform the case ran on, not of this machine.
        assert_ne!(ctx.platform.key().unwrap(), LINUX);
        let manifest = manifest_of(&ctx, LINUX, "auth/login");
        let sha = hex::encode(Sha256::digest(png(1)));
        assert_eq!(manifest.hash.value(), sha);
        assert!(temp.path().join(".gleon/blobs/sha256").join(&sha).is_file());
        assert!(
            !temp.path().join("goldens").exists(),
            "no PNG golden for CLI cases"
        );

        // A golden path filter works too.
        let by_path =
            approve_workspace(&ctx, &[PathBuf::from("goldens/author")], &[], None).unwrap();
        assert_eq!(approved(&by_path), ["linux-x86_64/author/profile"]);
    }

    #[test]
    fn test_approve_several_runs_of_several_platforms() {
        let (temp, ctx) = workspace();
        let linux_run = temp.path().join("download/linux/latest");
        let macos_run = temp.path().join("download/macos/latest");
        failed_case(&linux_run, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        failed_case_on(
            &macos_run,
            "a",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(2),
            macos(),
        );

        let res = approve_workspace(&ctx, &[], &[linux_run, macos_run], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/a", "macos-27-aarch64/a"]);
        let sha = |shade| hex::encode(Sha256::digest(png(shade)));
        assert_eq!(manifest_of(&ctx, LINUX, "a").hash.value(), sha(1));
        assert_eq!(
            manifest_of(&ctx, "macos-27-aarch64", "a").hash.value(),
            sha(2)
        );
    }

    /// One job of a CI matrix failed before comparing any golden: its run holds only the run
    /// file of `gleon test`. It is an empty run, not a reason to approve nothing.
    #[test]
    fn test_approve_reads_an_empty_run_next_to_others() {
        let (temp, ctx) = workspace();
        let linux_run = temp.path().join("download/linux/latest");
        let empty_run = temp.path().join("download/windows/latest");
        failed_case(&linux_run, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        crate::cases::RunInfo {
            run_id: RunId::new("run-2").unwrap(),
            platform: windows().key().unwrap(),
            started_at: chrono::Utc::now(),
            command: vec!["flutter".to_owned(), "test".to_owned()],
        }
        .write(&empty_run)
        .unwrap();

        let res = approve_workspace(&ctx, &[], &[linux_run, empty_run], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/a"]);
    }

    #[test]
    fn test_approve_integration_cases_write_their_golden_file() {
        let (temp, ctx) = workspace();
        let downloaded = temp.path().join("download/runs-latest");
        failed_case(
            &downloaded,
            "test/goldens/a",
            "gleon_flutter",
            CaseOutcome::Mismatch,
            &png(3),
        );
        failed_case(
            &downloaded,
            "test/goldens/b",
            "gleon_flutter",
            CaseOutcome::DimensionMismatch,
            &png(4),
        );

        let res = approve_workspace(&ctx, &[], &[downloaded], None).unwrap();
        assert_eq!(
            approved(&res),
            ["linux-x86_64/test/goldens/a", "linux-x86_64/test/goldens/b"]
        );
        assert_eq!(
            std::fs::read(temp.path().join("goldens/test/goldens/a.png")).unwrap(),
            stamped(&png(3), LINUX)
        );
        assert_eq!(
            std::fs::read(temp.path().join("goldens/test/goldens/b.png")).unwrap(),
            stamped(&png(4), LINUX)
        );
        assert!(!temp.path().join(".gleon/manifests").exists());
    }

    /// One golden file, two candidates (e.g. the same golden rendered on two hosts): ambiguous.
    #[test]
    fn test_approve_refuses_conflicting_candidates() {
        let (temp, ctx) = workspace();
        let first = temp.path().join("download/a/latest");
        let second = temp.path().join("download/b/latest");
        let third = temp.path().join("download/c/latest");
        failed_case(&first, "g", "gleon_flutter", CaseOutcome::Mismatch, &png(1));
        failed_case(
            &second,
            "g",
            "gleon_flutter",
            CaseOutcome::Mismatch,
            &png(2),
        );
        failed_case(&third, "g", "gleon_flutter", CaseOutcome::Mismatch, &png(1));

        let err = approve_workspace(&ctx, &[], &[first.clone(), second.clone()], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::ConflictingCandidates { ref name, .. } if name == "g"),
            "{err}"
        );
        // One platform in two runs: a platform filter would not tell them apart.
        assert!(
            err.to_string().ends_with("approve one run at a time"),
            "{err}"
        );
        assert!(!err.to_string().contains("approve one platform"), "{err}");
        assert!(!temp.path().join("goldens/g.png").exists());
        // The same candidate twice is one approval.
        let res = approve_workspace(&ctx, &[], &[first, third], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/g"]);
    }

    /// The golden file approve writes from the candidate `png` of a case of `platform`: stamped
    /// with that platform.
    fn stamped(png: &[u8], platform: &str) -> Vec<u8> {
        gleon_model::origin::stamp(png, &PlatformKey::parse(platform).unwrap()).unwrap()
    }

    /// Integrations record goldens on any platform: each approved golden is stamped with the
    /// platform of its case. When the fallback platform (`fallback_platform`) offers a candidate
    /// for a golden, it wins over the others, whatever the order of the runs; they are skipped
    /// with a warning (once per case, sorted).
    #[test]
    fn test_approve_prefers_the_candidates_of_the_fallback_platform() {
        let (temp, mut ctx) = workspace();
        ctx.config = tracked_on(MACOS);
        let macos_run = temp.path().join("download/metrics-macos-arm64");
        let linux_run = temp.path().join("download/metrics-linux-x64");
        let windows_run = temp.path().join("download/metrics-windows-x64");
        failed_case_on(
            &macos_run,
            "test/goldens/a",
            "gleon_flutter",
            CaseOutcome::Mismatch,
            &png(1),
            macos(),
        );
        for (run, shade) in [(&linux_run, 2), (&windows_run, 4)] {
            let platform = if shade == 2 { linux() } else { windows() };
            failed_case_on(
                run,
                "test/goldens/a",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &png(shade),
                platform,
            );
        }
        failed_case(
            &linux_run,
            "test/goldens/b",
            "gleon_flutter",
            CaseOutcome::Missing,
            &png(3),
        );
        // Another job of the same platform: the same candidate is one approval.
        let linux_job = temp.path().join("download/metrics-linux-x64-2");
        failed_case(
            &linux_job,
            "test/goldens/b",
            "gleon_flutter",
            CaseOutcome::Missing,
            &png(3),
        );
        let skipped = "Skipped 2 case(s) of other platforms whose golden the \
                       `fallback_platform` reported too: linux-x86_64/test/goldens/a, \
                       windows-x86_64/test/goldens/a.";

        let res = approve_workspace(
            &ctx,
            &[],
            &[
                linux_job,
                linux_run.clone(),
                windows_run.clone(),
                macos_run.clone(),
            ],
            None,
        )
        .unwrap();
        assert_eq!(
            approved(&res),
            [
                "linux-x86_64/test/goldens/b",
                "macos-27-aarch64/test/goldens/a"
            ]
        );
        assert_eq!(res.warnings, [skipped]);
        let golden = |name: &str| temp.path().join(format!("goldens/test/goldens/{name}.png"));
        assert_eq!(std::fs::read(golden("a")).unwrap(), stamped(&png(1), MACOS));
        assert_eq!(std::fs::read(golden("b")).unwrap(), stamped(&png(3), LINUX));

        // Without a candidate of the fallback platform, or without one, other platforms
        // disagreeing on a golden are a conflict.
        for config in [tracked_on(MACOS), None] {
            ctx.config = config;
            let err = approve_workspace(&ctx, &[], &[linux_run.clone(), windows_run.clone()], None)
                .unwrap_err();
            assert!(
                matches!(err, ApproveError::ConflictingCandidates { .. }),
                "{err}"
            );
        }
    }

    /// A golden the fallback platform passed is its own: another platform's failure of it is
    /// skipped (approving it would replace the canonical golden with that platform's render), while
    /// goldens the fallback platform did not report are approved from any platform.
    #[test]
    fn test_approve_keeps_goldens_the_fallback_platform_passed() {
        let (temp, mut ctx) = workspace();
        ctx.config = tracked_on(MACOS);
        let macos_run = temp.path().join("download/metrics-macos-arm64");
        let linux_run = temp.path().join("download/metrics-linux-x64");
        let mut pass = report_on("test/goldens/a", CaseOutcome::Match, macos());
        pass.run_id = Some(RunId::new("run-1").unwrap());
        pass.source.tool = "gleon_flutter".to_owned();
        pass.golden.path = "goldens/test/goldens/a.png".to_owned();
        write_case(&macos_run, &pass);
        failed_case(
            &linux_run,
            "test/goldens/a",
            "gleon_flutter",
            CaseOutcome::Mismatch,
            &png(2),
        );
        let skipped = "Skipped 1 case(s) of other platforms whose golden the \
                       `fallback_platform` reported too: linux-x86_64/test/goldens/a.";

        let err = approve_workspace(&ctx, &[], &[macos_run.clone(), linux_run.clone()], None)
            .unwrap_err();
        assert!(
            matches!(&err, ApproveError::NothingToApprove { .. })
                && err.to_string().ends_with(&format!("--from\n{skipped}")),
            "{err}"
        );
        assert!(!temp.path().join("goldens/test/goldens/a.png").exists());

        failed_case(
            &linux_run,
            "test/goldens/b",
            "gleon_flutter",
            CaseOutcome::Missing,
            &png(3),
        );
        let res = approve_workspace(&ctx, &[], &[macos_run, linux_run], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/test/goldens/b"]);
        assert_eq!(res.warnings, [skipped]);
    }

    /// The fallback platform of integrations is matched the way gleon-ffi matches its host: by
    /// OS and OS version, and by architecture when it names one. Renderer and labels do not count, nor does the
    /// `GLEON_FALLBACK_PLATFORM` of the CLI, which integrations never read.
    #[test]
    fn test_approve_matches_the_fallback_platform_like_integrations() {
        for fallback in [
            "{os: macos, os_version: \"27\"}",
            "{os: macos, os_version: \"27\", arch: aarch64, renderer: impeller}",
            "macos-27-aarch64",
        ] {
            let (temp, mut ctx) = workspace();
            ctx.config = tracked_on(fallback);
            ctx.fallback_platform_key = Some(PlatformKey::parse(LINUX).unwrap());
            let run = temp.path().join("download/metrics");
            failed_case_on(
                &run,
                "test/goldens/a",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &png(1),
                macos(),
            );
            failed_case(
                &run,
                "test/goldens/a",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &png(2),
            );

            let res = approve_workspace(&ctx, &[], &[run], None).unwrap();
            assert_eq!(
                approved(&res),
                ["macos-27-aarch64/test/goldens/a"],
                "{fallback}"
            );
            assert_eq!(res.warnings.len(), 1, "{fallback}: {:?}", res.warnings);
            assert_eq!(
                std::fs::read(temp.path().join("goldens/test/goldens/a.png")).unwrap(),
                stamped(&png(1), MACOS),
                "{fallback}"
            );
        }

        // Another version of macOS is another platform: neither candidate is the canonical one.
        for fallback in [
            "macos-26-aarch64",
            "{os: macos, os_version: \"26\", arch: aarch64}",
        ] {
            let (temp, mut ctx) = workspace();
            ctx.config = tracked_on(fallback);
            let run = temp.path().join("download/metrics");
            failed_case_on(
                &run,
                "test/goldens/a",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &png(1),
                macos(),
            );
            failed_case(
                &run,
                "test/goldens/a",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &png(2),
            );
            let err = approve_workspace(&ctx, &[], &[run], None).unwrap_err();
            assert!(
                matches!(err, ApproveError::ConflictingCandidates { .. }),
                "{fallback}: {err}"
            );
        }

        // A fallback platform no process runs on would never be the canonical one: an error,
        // before anything is written.
        for (fallback, needle) in [
            ("{os: macos, arch: aarch64}", "an OS version is required"),
            ("macos-aarch64", "an OS version is required"),
            ("macos-27.3-aarch64", "macOS names its major version"),
        ] {
            let (temp, mut ctx) = workspace();
            ctx.config = tracked_on(fallback);
            let run = temp.path().join("download/metrics");
            failed_case_on(
                &run,
                "test/goldens/a",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &png(1),
                macos(),
            );
            let err = approve_workspace(&ctx, &[], &[run], None).unwrap_err();
            assert!(
                matches!(err, ApproveError::FallbackPlatform(_)),
                "{fallback}: {err}"
            );
            let message = err.to_string();
            assert!(
                message.contains("`fallback_platform`") && message.contains(needle),
                "{fallback}: {message}"
            );
            assert!(
                !temp.path().join("goldens/test/goldens/a.png").exists(),
                "{fallback}: nothing written"
            );
        }
    }

    /// Passes have nothing to approve, whatever golden they compared.
    #[test]
    fn test_approve_ignores_passes() {
        let (temp, ctx) = workspace();
        let run = temp.path().join("download/metrics-windows-x64");
        let mut pass = report("test/goldens/a", CaseOutcome::Match);
        pass.source.tool = "gleon_flutter".to_owned();
        pass.golden.sha256 = Some(Sha256Hex::of(&png(5)));
        pass.validate().unwrap();
        write_case(&run, &pass);

        let err = approve_workspace(&ctx, &[], &[run], None).unwrap_err();
        assert!(
            matches!(&err, ApproveError::NothingToApprove { .. }),
            "{err}"
        );
    }

    /// Case reports may come from CI artifacts of untrusted code: they never pick another file.
    #[test]
    fn test_approve_writes_only_png_goldens_outside_hidden_directories() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        let candidate = png(1);
        std::fs::write(temp.path().join("notes.png"), "not a png").unwrap();
        for path in [
            ".github/workflows/ci.yml",
            ".git/hooks/pre-commit.png",
            "src/.hidden/a.png",
            "README.md",
            "notes.png",
        ] {
            let mut case = failed_case(
                &latest,
                "g",
                "gleon_flutter",
                CaseOutcome::Mismatch,
                &candidate,
            );
            case.golden.path = path.to_owned();
            write_case(&latest, &case);
            let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
            assert!(
                matches!(err, ApproveError::UnsafeGoldenPath { .. }),
                "{path}: {err}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(temp.path().join("notes.png")).unwrap(),
            "not a png"
        );

        let mut blob = failed_case(&latest, "g", "gleon_web", CaseOutcome::Mismatch, &candidate);
        blob.golden.blob = Some(ImageHash::new("sha256", "1".repeat(64)).unwrap());
        write_case(&latest, &blob);
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::UnsupportedBaseline { .. })
        ));
    }

    #[test]
    fn test_approve_rejects_candidates_that_do_not_match_their_report() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        std::fs::write(
            latest.join("artifacts/linux-x86_64/a/candidate.png"),
            png(9),
        )
        .unwrap();
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::CandidateChanged { ref name, .. }) if name == "a"
        ));

        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, b"not a png");
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::ImageDecode { .. })
        ));
        failed_case(
            &latest,
            "a",
            "gleon_flutter",
            CaseOutcome::Mismatch,
            b"not a png",
        );
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::ImageDecode { .. })
        ));

        // A report listing a candidate outside its artifacts directory is invalid: skipped, it
        // approves nothing.
        let mut case = report("b", CaseOutcome::Missing);
        case.run_id = Some(RunId::new("run-1").unwrap());
        case.artifacts.as_mut().unwrap().candidate = Some("goldens/b.png".to_owned());
        write_case(&latest, &case);
        assert!(matches!(
            approve_workspace(&ctx, &[PathBuf::from("b")], &[], None),
            Err(ApproveError::NothingToApprove { .. })
        ));
    }

    #[test]
    fn test_approve_rejects_file_exceeding_max_size() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "big", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        let file =
            std::fs::File::create(latest.join("artifacts/linux-x86_64/big/candidate.png")).unwrap();
        file.set_len(65 * 1024 * 1024).unwrap();
        assert!(matches!(
            approve_workspace(&ctx, &[], &[], None),
            Err(ApproveError::ImageTooLarge { .. })
        ));
    }

    #[test]
    fn test_approve_removes_redundant_override_when_matching_fallback() {
        let (temp, mut ctx) = workspace();
        let gleon_dir = temp.path().join(".gleon");
        let macos_key = "macos-27-aarch64";
        ctx.fallback_platform_key = Some(PlatformKey::parse(macos_key).unwrap());

        let candidate = png(5);
        let sha = hex::encode(Sha256::digest(&candidate));
        failed_case(
            &runs_latest(&ctx),
            "test1",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &candidate,
        );
        let dhash = ImageHash::new("dhash", "0000000000000000").unwrap();
        SingleTestManifest::new(
            ImageHash::new("sha256", &sha).unwrap(),
            dhash.clone(),
            10,
            10,
        )
        .unwrap()
        .save(
            gleon_dir
                .join("manifests")
                .join(macos_key)
                .join("test1.json"),
        )
        .unwrap();
        let linux_override = gleon_dir.join("manifests").join(LINUX).join("test1.json");
        SingleTestManifest::new(
            ImageHash::new("sha256", "9".repeat(64)).unwrap(),
            dhash,
            10,
            10,
        )
        .unwrap()
        .save(&linux_override)
        .unwrap();

        let res = approve_workspace(&ctx, &[], &[], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/test1"]);
        assert!(
            !linux_override.exists(),
            "the fallback already has this baseline"
        );
        assert!(gleon_dir.join("blobs/sha256").join(&sha).exists());
    }

    /// Two platforms of one run in one workspace (a container on a bind-mounted checkout) each
    /// keep their case: both are approved, each into its platform's manifests.
    #[test]
    fn test_approve_one_run_of_two_platforms() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        failed_case_on(
            &latest,
            "a",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(2),
            macos(),
        );

        let res = approve_workspace(&ctx, &[], &[], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/a", "macos-27-aarch64/a"]);
        let sha = |shade| hex::encode(Sha256::digest(png(shade)));
        assert_eq!(manifest_of(&ctx, LINUX, "a").hash.value(), sha(1));
        assert_eq!(
            manifest_of(&ctx, "macos-27-aarch64", "a").hash.value(),
            sha(2)
        );
    }

    /// Two platforms rendering one shared golden differently: the error names both candidate
    /// files, and a `<platform>/<name>` filter approves one of them.
    #[test]
    fn test_approve_names_both_candidates_and_a_platform_filter_picks_one() {
        let (temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        let name = "test/goldens/a";
        failed_case(
            &latest,
            name,
            "gleon_flutter",
            CaseOutcome::Mismatch,
            &png(1),
        );
        failed_case_on(
            &latest,
            name,
            "gleon_flutter",
            CaseOutcome::Mismatch,
            &png(2),
            macos(),
        );

        let err = approve_workspace(&ctx, &[], &[], None).unwrap_err();
        let ApproveError::ConflictingCandidates {
            name: conflict,
            first,
            second,
            first_platform,
            second_platform,
        } = &err
        else {
            panic!("{err}");
        };
        assert_eq!(
            (first_platform.as_str(), second_platform.as_str()),
            ("linux-x86_64", "macos-27-aarch64")
        );
        assert_eq!(conflict, name);
        assert_ne!(first, second);
        assert!(
            first.ends_with("linux-x86_64/test/goldens/a/candidate.png"),
            "{err}"
        );
        assert!(
            second.ends_with("macos-27-aarch64/test/goldens/a/candidate.png"),
            "{err}"
        );
        assert!(
            err.to_string().contains(&format!(
                "approve one platform (`linux-x86_64/{name}` or `macos-27-aarch64/{name}`)"
            )),
            "{err}"
        );
        assert!(!temp.path().join("goldens/test/goldens/a.png").exists());

        let filter = PathBuf::from(format!("linux-x86_64/{name}"));
        let res = approve_workspace(&ctx, &[filter], &[], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/test/goldens/a"]);
        assert_eq!(
            std::fs::read(temp.path().join("goldens/test/goldens/a.png")).unwrap(),
            stamped(&png(1), LINUX)
        );
    }

    /// The manifest of `name` on the platform keyed `key`, if any.
    fn manifest_file(ctx: &ResolvedContext, key: &str, name: &str) -> PathBuf {
        ctx.base_dir
            .join(".gleon/manifests")
            .join(key)
            .join(format!("{name}.json"))
    }

    /// Two other platforms rendering like the new baseline of the fallback platform keep no
    /// override, and one that differs keeps its own: each compares with the final manifests of
    /// the fallback platform, whatever the order of the candidates.
    #[test]
    fn test_approve_prunes_every_platform_against_the_new_fallback() {
        let (_temp, mut ctx) = workspace();
        ctx.fallback_platform_key = Some(PlatformKey::parse("macos-27-aarch64").unwrap());
        let latest = runs_latest(&ctx);
        let windows = PlatformConfig::Opaque("windows-x86_64".to_owned());
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(5));
        failed_case_on(
            &latest,
            "a",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(5),
            windows.clone(),
        );
        failed_case_on(
            &latest,
            "a",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(5),
            macos(),
        );
        failed_case(&latest, "b", CLI_TOOL, CaseOutcome::Mismatch, &png(7));
        failed_case_on(
            &latest,
            "b",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(6),
            windows,
        );
        failed_case_on(
            &latest,
            "b",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(7),
            macos(),
        );

        let res = approve_workspace(&ctx, &[], &[], None).unwrap();
        assert_eq!(
            approved(&res),
            [
                "linux-x86_64/a",
                "linux-x86_64/b",
                "macos-27-aarch64/a",
                "macos-27-aarch64/b",
                "windows-x86_64/a",
                "windows-x86_64/b"
            ]
        );
        let sha = |shade| hex::encode(Sha256::digest(png(shade)));
        assert_eq!(
            manifest_of(&ctx, "macos-27-aarch64", "a").hash.value(),
            sha(5)
        );
        assert_eq!(
            manifest_of(&ctx, "macos-27-aarch64", "b").hash.value(),
            sha(7)
        );
        for (key, name) in [
            ("linux-x86_64", "a"),
            ("linux-x86_64", "b"),
            ("windows-x86_64", "a"),
        ] {
            assert!(!manifest_file(&ctx, key, name).exists(), "{key}/{name}");
        }
        assert_eq!(
            manifest_of(&ctx, "windows-x86_64", "b").hash.value(),
            sha(6)
        );
    }

    /// Without candidates of the fallback platform, the others compare with its manifests on
    /// disk.
    #[test]
    fn test_approve_prunes_against_the_fallback_on_disk() {
        let (_temp, mut ctx) = workspace();
        ctx.fallback_platform_key = Some(PlatformKey::parse("macos-27-aarch64").unwrap());
        let latest = runs_latest(&ctx);
        let sha = |shade| hex::encode(Sha256::digest(png(shade)));
        SingleTestManifest::new(
            ImageHash::new("sha256", sha(5)).unwrap(),
            ImageHash::new("dhash", "0000000000000000").unwrap(),
            10,
            10,
        )
        .unwrap()
        .save(manifest_file(&ctx, "macos-27-aarch64", "a"))
        .unwrap();
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(5));
        let windows = PlatformConfig::Opaque("windows-x86_64".to_owned());
        failed_case_on(
            &latest,
            "a",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(6),
            windows,
        );

        let res = approve_workspace(&ctx, &[], &[], None).unwrap();
        assert_eq!(approved(&res), ["linux-x86_64/a", "windows-x86_64/a"]);
        assert!(!manifest_file(&ctx, "linux-x86_64", "a").exists());
        assert_eq!(
            manifest_of(&ctx, "windows-x86_64", "a").hash.value(),
            sha(6)
        );
        assert_eq!(
            manifest_of(&ctx, "macos-27-aarch64", "a").hash.value(),
            sha(5)
        );
    }

    /// A filter is a test name, a golden path or `<platform>/<test name>` prefix: a bare platform
    /// key approves every case of that platform. A test named like a platform directory
    /// (`linux-x86_64/foo`) matches by its name on every platform, and `foo` of that platform too.
    #[test]
    fn test_approve_filters_by_platform() {
        let (_temp, ctx) = workspace();
        let latest = runs_latest(&ctx);
        failed_case(&latest, "a/one", CLI_TOOL, CaseOutcome::Mismatch, &png(1));
        failed_case(&latest, "b/two", CLI_TOOL, CaseOutcome::Mismatch, &png(2));
        failed_case(&latest, "foo", CLI_TOOL, CaseOutcome::Mismatch, &png(3));
        failed_case_on(
            &latest,
            "a/one",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(4),
            macos(),
        );
        let mac_foo = "linux-x86_64/foo";
        failed_case_on(
            &latest,
            mac_foo,
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(5),
            macos(),
        );
        let filter = |filters: &[&str]| {
            let filters: Vec<_> = filters.iter().map(PathBuf::from).collect();
            approved(&approve_workspace(&ctx, &filters, &[], None).unwrap())
        };

        assert_eq!(
            filter(&["linux-x86_64"]),
            [
                "linux-x86_64/a/one",
                "linux-x86_64/b/two",
                "linux-x86_64/foo",
                "macos-27-aarch64/linux-x86_64/foo"
            ],
            "a bare key, and the test named after it"
        );
        assert_eq!(
            filter(&["macos-27-aarch64"]),
            [
                "macos-27-aarch64/a/one",
                "macos-27-aarch64/linux-x86_64/foo"
            ]
        );
        assert_eq!(filter(&["linux-x86_64/a"]), ["linux-x86_64/a/one"]);
        assert_eq!(
            filter(&["macos-27-aarch64/a/one"]),
            ["macos-27-aarch64/a/one"]
        );
        assert_eq!(
            filter(&["linux-x86_64/foo"]),
            ["linux-x86_64/foo", "macos-27-aarch64/linux-x86_64/foo"]
        );
        assert_eq!(
            filter(&["a"]),
            ["linux-x86_64/a/one", "macos-27-aarch64/a/one"]
        );
        // Whole names: no case of the platform `linux`.
        let err = approve_workspace(&ctx, &[PathBuf::from("linux")], &[], None).unwrap_err();
        assert!(
            matches!(err, ApproveError::NothingToApprove { .. }),
            "{err}"
        );
    }

    /// The fallback platform's manifests are written before another platform's are compared
    /// with them: a candidate equal to the new baseline of the fallback is no override.
    #[test]
    fn test_approve_writes_the_fallback_platform_first() {
        let (temp, mut ctx) = workspace();
        ctx.fallback_platform_key = Some(PlatformKey::parse("macos-27-aarch64").unwrap());
        let latest = runs_latest(&ctx);
        // Sorted by platform, Linux comes first.
        failed_case(&latest, "a", CLI_TOOL, CaseOutcome::Mismatch, &png(5));
        failed_case_on(
            &latest,
            "a",
            CLI_TOOL,
            CaseOutcome::Mismatch,
            &png(5),
            macos(),
        );

        let res = approve_workspace(&ctx, &[], &[], None).unwrap();
        assert_eq!(
            approved(&res),
            ["linux-x86_64/a", "macos-27-aarch64/a"],
            "sorted, whatever the order of writing"
        );
        let manifests = temp.path().join(".gleon/manifests");
        assert_eq!(
            manifest_of(&ctx, "macos-27-aarch64", "a").hash.value(),
            hex::encode(Sha256::digest(png(5)))
        );
        assert!(
            !manifests.join(LINUX).join("a.json").exists(),
            "Linux renders like the fallback: no override"
        );
    }
}
