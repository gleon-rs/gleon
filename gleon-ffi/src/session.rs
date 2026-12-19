//! Per-process state of an integration: the workspaces of its goldens, their compiled configs
//! (compiled again when a file changes) and the inputs the integration passes in.

#![forbid(unsafe_code)]

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use gleon_engine::config::Zone;
use gleon_model::{
    case::{RUN_ID_ENV, RunId},
    config::{
        ArtifactsDir, GITIGNORE_LINES, GleonConfig, METRICS_ENV, MetricsConfig,
        REQUIRE_CANONICAL_ENV, env_flag,
    },
    fs::{canonical, strip_dir},
    platform::PlatformKey,
    rules::{RuleMatch, RuleSet},
    tolerance::{TextTolerance, Tolerance},
    workspace,
};

use crate::{error::Failure, text};

/// Inputs of a session, as passed by the integration.
#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    /// Whether goldens belong to workspaces: the nearest directory above a golden with
    /// `.gleon/gleon.yaml`. Without, every golden compares under the call's tolerance, else
    /// exactly, and nothing is recorded.
    pub finds_workspaces: bool,
    /// Raw `GLEON_METRICS` value, `None` when unset.
    pub metrics_env: Option<String>,
    /// Raw `GLEON_ARTIFACTS_DIR` value, `None` when unset.
    pub artifacts_env: Option<String>,
    /// Raw `GLEON_RUN_ID` value, `None` when unset.
    pub run_id_env: Option<String>,
    /// Raw `GLEON_REQUIRE_CANONICAL` value, `None` when unset.
    pub require_canonical_env: Option<String>,
    /// The home directory of the user (`HOME`, `USERPROFILE`), which is never a workspace root
    /// (see [`gleon_model::workspace`]); `None` when unknown.
    pub home: Option<PathBuf>,
    /// Who calls.
    pub integration: Integration,
}

/// The integration calling the engine: recorded in case reports, and naming its failure
/// artifacts in its own convention.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Integration {
    /// Name, e.g. `gleon_flutter`.
    pub tool: String,
    /// Version.
    pub tool_version: String,
    /// Renderer identifier (`flutter-3.47.5`), when known.
    pub renderer: Option<String>,
    /// File names of failure artifacts.
    pub artifacts: ArtifactNames,
}

/// File name patterns of the failure artifacts; `{name}` is the golden's file name without its
/// extension. Flutter uses `{name}_masterImage.png`, `{name}_testImage.png`, `{name}_gleonDiff.png`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactNames {
    /// The golden, copied as is.
    pub golden: String,
    /// The candidate of this run.
    pub candidate: String,
    /// The diff visualization (mismatches only).
    pub diff: String,
}

impl ArtifactNames {
    /// The placeholder replaced by the golden's name.
    pub const PLACEHOLDER: &str = "{name}";

    /// Checks that each pattern names one file of the failures directory per golden, distinct
    /// from the others even on case-insensitive file systems (macOS, Windows).
    ///
    /// # Errors
    /// Returns why a pattern is invalid.
    pub fn validate(&self) -> Result<(), String> {
        let patterns = [&self.golden, &self.candidate, &self.diff];
        if patterns
            .iter()
            .any(|pattern| !pattern.contains(Self::PLACEHOLDER))
        {
            return Err(format!(
                "every failure artifact pattern must contain `{}`",
                Self::PLACEHOLDER
            ));
        }
        if patterns.iter().any(|pattern| pattern.contains(['/', '\\'])) {
            return Err("failure artifact patterns are file names, without `/` or `\\`".to_owned());
        }
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        if same(&self.golden, &self.candidate)
            || same(&self.golden, &self.diff)
            || same(&self.candidate, &self.diff)
        {
            return Err("the failure artifact patterns must differ (ignoring case)".to_owned());
        }
        Ok(())
    }
}

/// A workspace: the directory containing `.gleon/gleon.yaml`.
#[derive(Debug)]
pub struct Workspace {
    /// The root, with symbolic links resolved.
    pub root: PathBuf,
    config: Mutex<Option<Cached>>,
    has_gitignore: AtomicBool,
}

/// A parsed, validated config with its globs compiled.
#[derive(Debug)]
struct Compiled {
    metrics: MetricsConfig,
    rules: RuleSet,
    /// The artifacts directory, `GLEON_ARTIFACTS_DIR` applied.
    artifacts: Arc<ArtifactsDir>,
    /// Where the regressions of the goldens its rules match are tracked, seen from here.
    tracking: Tracking,
}

/// The canonical platform of a golden (the `fallback_platform` of its workspace), seen from the
/// running platform: where goldens without a stamp were recorded, and the platform that records
/// again what other platforms recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tracking {
    /// No `fallback_platform`, no workspace, or a golden the workspace excludes.
    Unknown,
    /// This platform is the `fallback_platform`.
    Here,
    /// The platform of this key is the `fallback_platform`.
    Elsewhere(PlatformKey),
}

/// The config compiled from one version of the file (or why it is invalid).
#[derive(Debug)]
struct Cached {
    text: String,
    compiled: Result<Arc<Compiled>, String>,
}

impl Workspace {
    const fn new(root: PathBuf) -> Self {
        Self {
            root,
            config: Mutex::new(None),
            has_gitignore: AtomicBool::new(false),
        }
    }

    /// `<root>/.gleon`.
    pub fn gleon_dir(&self) -> PathBuf {
        self.root.join(".gleon")
    }

    /// `<root>/.gleon/gleon.yaml`.
    fn config_path(&self) -> PathBuf {
        self.gleon_dir().join("gleon.yaml")
    }

    /// `.gleon/gleon.yaml` as shown in messages, with the separators of the platform.
    pub fn config_display(&self) -> String {
        self.config_path().display().to_string()
    }

    /// Creates `.gleon/.gitignore` (the lines of `gleon init`, which ignore `runs/`) unless it
    /// exists; tried until it succeeds once per session.
    ///
    /// # Errors
    /// Returns the I/O error of creating it.
    pub fn ensure_gitignore(&self) -> io::Result<()> {
        if self.has_gitignore.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut lines = GITIGNORE_LINES.join("\n");
        lines.push('\n');
        gleon_model::fs::create_new(
            &self.gleon_dir().join(".gitignore"),
            lines.as_bytes(),
            gleon_model::fs::Durability::Atomic,
        )?;
        self.has_gitignore.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// The config, compiled again only when the file's content changed (long-lived processes such
    /// as watch modes see every edit). Reading the small file per golden costs microseconds next
    /// to the golden itself; compiling happens outside the lock. `artifacts_env` is the session's
    /// `GLEON_ARTIFACTS_DIR`, the same for every call.
    fn compiled(&self, artifacts_env: Option<&ArtifactsDir>) -> Result<Arc<Compiled>, String> {
        let text = std::fs::read_to_string(self.config_path())
            .map_err(|e| format!("cannot read it: {e}"))?;
        let cached = self
            .cache()
            .as_ref()
            .filter(|cached| cached.text == text)
            .map(|cached| cached.compiled.clone());
        if let Some(compiled) = cached {
            return compiled;
        }
        let compiled = compile(&text, artifacts_env);
        *self.cache() = Some(Cached {
            text,
            compiled: compiled.clone(),
        });
        compiled
    }

    fn cache(&self) -> MutexGuard<'_, Option<Cached>> {
        // Nothing panics while the lock is held; a poisoned cache is still consistent.
        self.config.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The path of the canonical `file` ([`canonical_file`]) relative to the root, `/`-separated
    /// with the case as on disk, or `None` when it lies outside. The file and its directories may
    /// be missing (a new golden). Windows paths compare case-insensitively.
    pub fn relative_path(&self, file: &Path) -> Option<String> {
        let inside = strip_dir(file, &self.root)?;
        let mut relative = String::new();
        for part in inside {
            if !relative.is_empty() {
                relative.push('/');
            }
            relative.push_str(&part.as_os_str().to_string_lossy());
        }
        (!relative.is_empty()).then_some(relative)
    }
}

fn compile(text: &str, artifacts_env: Option<&ArtifactsDir>) -> Result<Arc<Compiled>, String> {
    let config = GleonConfig::from_yaml_str(text).map_err(|e| e.to_string())?;
    let rules = RuleSet::new(&config);
    Ok(Arc::new(Compiled {
        metrics: config.metrics,
        artifacts: Arc::new(config.artifacts_dir(artifacts_env, None)),
        rules,
        tracking: match &config.fallback_platform {
            None => Tracking::Unknown,
            Some(tracking) => match tracking.matches_host() {
                Ok(true) => Tracking::Here,
                Ok(false) => Tracking::Elsewhere(tracking.key().map_err(|e| e.to_string())?),
                Err(e) => return Err(format!("fallback_platform: {e}")),
            },
        },
    }))
}

/// [`canonical`] of a file that may not exist yet: its nearest existing ancestor resolved, the
/// missing components kept as they are.
fn canonical_file(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match canonical(existing) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(existing.file_name().ok_or(e)?);
                existing = existing
                    .parent()
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
            }
            resolved => {
                return Ok(missing
                    .into_iter()
                    .rev()
                    .fold(resolved?, |dir, name| dir.join(name)));
            }
        }
    }
}

/// The workspaces found so far: by directory of a golden, and by root so that every golden of a
/// workspace shares one compiled config.
#[derive(Debug, Default)]
struct Workspaces {
    by_dir: HashMap<PathBuf, Option<Arc<Workspace>>>,
    by_root: HashMap<PathBuf, Arc<Workspace>>,
}

/// Per-process state; tests create their own with injected inputs.
#[derive(Debug)]
pub struct Session {
    /// Why every call fails (invalid inputs, an invalid `GLEON_METRICS`), if it does.
    failure: Option<Failure>,
    finds_workspaces: bool,
    workspaces: Mutex<Workspaces>,
    /// `GLEON_METRICS`: `None` when unset, else whether it turns metrics on.
    metrics_override: Option<bool>,
    /// `GLEON_ARTIFACTS_DIR`, when set.
    artifacts_override: Option<ArtifactsDir>,
    /// `GLEON_RUN_ID`, when set.
    pub run_id: Option<RunId>,
    /// `GLEON_REQUIRE_CANONICAL`: the `fallback_platform` compares every golden as its own.
    require_canonical: bool,
    /// The home directory (resolved), never a workspace root.
    home: Option<PathBuf>,
    /// Who calls.
    pub integration: Integration,
    warned: AtomicBool,
    warned_origin: AtomicBool,
    warned_os_version: AtomicBool,
}

/// What one comparison uses and whether it records a case report.
#[derive(Debug)]
pub struct Plan {
    /// The effective tolerance: the call's, else the rule's, else exact.
    pub tolerance: Tolerance,
    /// The call's masks followed by the rule's.
    pub masks: Vec<Zone>,
    /// The explicit tolerance of text: the call's, else the rule's (see
    /// [`TextTolerance::resolve`] for the default).
    pub text: Option<TextTolerance>,
    /// Where the regressions of the golden are tracked, seen from here.
    pub tracking: Tracking,
    /// Whether this platform, the `fallback_platform`, compares every golden as its own
    /// (`GLEON_REQUIRE_CANONICAL`), wherever it was recorded.
    pub requires_canonical: bool,
    /// What the workspace of the golden makes of it.
    pub membership: Membership,
}

/// What the workspace of a golden makes of it.
#[derive(Debug)]
pub enum Membership {
    /// No workspace (none found, or the integration finds none): compared like without the
    /// config, stamped, its origin read from its stamp alone.
    Outside,
    /// The workspace excludes it (`exclude`, a pruned directory): the one opt-out, compared and
    /// written like Flutter does (no stamp, no origin, text compared as pixels).
    Excluded,
    /// In a workspace that has no rule for it: compared exactly unless the call says otherwise,
    /// stamped and tracked on the `fallback_platform`, recorded nowhere.
    Unmatched,
    /// Matched by a rule: where its images and case report go.
    Matched(InWorkspace),
}

impl Plan {
    /// The golden inside its workspace, when a rule of the workspace matches it.
    pub const fn in_workspace(&self) -> Option<&InWorkspace> {
        match &self.membership {
            Membership::Matched(golden) => Some(golden),
            Membership::Outside | Membership::Excluded | Membership::Unmatched => None,
        }
    }

    /// Whether the workspace excludes the golden ([`Membership::Excluded`]).
    pub const fn is_excluded(&self) -> bool {
        matches!(self.membership, Membership::Excluded)
    }

    /// How to record the case report, when metrics are on.
    pub fn record(&self) -> Option<Record> {
        self.in_workspace().and_then(|golden| golden.record)
    }
}

/// A golden matched by a rule of its workspace: where its images and case report go.
#[derive(Debug)]
pub struct InWorkspace {
    /// The workspace.
    pub workspace: Arc<Workspace>,
    /// Canonical test name of the shared golden, the same on every platform: the name of its case
    /// report and artifacts folder under this platform's directory.
    pub name: String,
    /// The golden relative to the root, `/`-separated.
    pub golden_path: String,
    /// The artifacts directory, relative to the root.
    pub artifacts: Arc<ArtifactsDir>,
    /// How to record the case report, when metrics are on.
    pub record: Option<Record>,
}

/// How to record a case report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    /// Whether to print the console line.
    pub console: bool,
}

/// The rule matching a golden inside its workspace.
struct Rule {
    tolerance: Tolerance,
    text: Option<TextTolerance>,
    masks: Vec<Zone>,
    golden: InWorkspace,
}

/// What the workspace of a golden says about it, with where its regressions are tracked.
enum Resolution {
    /// See [`Membership::Outside`].
    Outside,
    /// See [`Membership::Excluded`].
    Excluded,
    /// See [`Membership::Unmatched`].
    Unmatched(Tracking),
    /// See [`Membership::Matched`].
    Matched(Tracking, Rule),
}

impl Session {
    /// Creates a session; an invalid environment override fails every call.
    #[must_use]
    pub fn new(options: SessionOptions) -> Self {
        let config_error = |message: String| Failure::config(format!("gleon: {message}"));
        let metrics_override = env_flag(METRICS_ENV, options.metrics_env.as_deref())
            .map_err(|e| config_error(e.to_string()));
        let artifacts_override = ArtifactsDir::from_env(options.artifacts_env.as_deref())
            .map_err(|e| config_error(e.to_string()));
        let run_id = RunId::from_env(options.run_id_env.as_deref())
            .map_err(|e| config_error(format!("{RUN_ID_ENV}: {e}")));
        let require_canonical = env_flag(
            REQUIRE_CANONICAL_ENV,
            options.require_canonical_env.as_deref(),
        )
        .map_err(|e| config_error(e.to_string()));
        let failure = metrics_override
            .as_ref()
            .err()
            .or_else(|| artifacts_override.as_ref().err())
            .or_else(|| run_id.as_ref().err())
            .or_else(|| require_canonical.as_ref().err())
            .cloned();
        Self {
            failure,
            finds_workspaces: options.finds_workspaces,
            workspaces: Mutex::default(),
            metrics_override: metrics_override.unwrap_or_default(),
            artifacts_override: artifacts_override.unwrap_or_default(),
            run_id: run_id.unwrap_or_default(),
            require_canonical: require_canonical.ok().flatten().unwrap_or_default(),
            // Resolved like the goldens' paths, so a home behind a symbolic link is recognized.
            home: options
                .home
                .as_deref()
                .and_then(|home| workspace::home(home.as_os_str())),
            integration: options.integration,
            warned: AtomicBool::new(false),
            warned_origin: AtomicBool::new(false),
            warned_os_version: AtomicBool::new(false),
        }
    }

    /// A session whose every call fails with `failure`.
    #[must_use]
    pub fn failed(failure: Failure) -> Self {
        Self {
            failure: Some(failure),
            ..Self::new(SessionOptions::default())
        }
    }

    /// Why every call of this session fails.
    #[cfg(test)]
    pub const fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    /// The warning, returned once per session, when `GLEON_METRICS` asks for metrics but a golden
    /// of `plan` has no workspace to record them in.
    pub fn missing_workspace_warning(&self, plan: &Plan) -> Option<&'static str> {
        (self.metrics_override == Some(true)
            && matches!(plan.membership, Membership::Outside)
            && !self.warned.swap(true, Ordering::Relaxed))
        .then_some(text::MISSING_WORKSPACE_WARNING)
    }

    /// The warning, returned once per session, for a golden whose text differed but was not
    /// compared because no platform is known to have recorded it.
    pub fn unknown_origin_warning(&self, golden_uri: &str) -> Option<String> {
        (!self.warned_origin.swap(true, Ordering::Relaxed))
            .then(|| text::unknown_origin(golden_uri))
    }

    /// The warning, returned once per session, for a golden of another platform of this OS
    /// (`origin`, typically another version of it) whose text differed but was not compared.
    pub fn other_os_version_warning(&self, golden_uri: &str, origin: &str) -> Option<String> {
        (!self.warned_os_version.swap(true, Ordering::Relaxed))
            .then(|| text::other_os_version(golden_uri, origin, PlatformKey::host().as_str()))
    }

    /// The workspace of the canonical `golden` (which may be missing): the nearest directory
    /// above it with `.gleon/gleon.yaml` within its repository ([`gleon_model::workspace`]),
    /// looked up once per directory.
    fn workspace_of(&self, golden: &Path) -> Option<Arc<Workspace>> {
        let dir = golden.parent()?.to_path_buf();
        if let Some(known) = self.lock().by_dir.get(&dir) {
            return known.clone();
        }
        // Walked outside the lock; a concurrent lookup of the same directory finds the same.
        let root = workspace::find_root(&dir, self.home.as_deref(), workspace::has_config);
        let mut workspaces = self.lock();
        let workspace = root.map(|root| {
            workspaces
                .by_root
                .entry(root.clone())
                .or_insert_with(|| Arc::new(Workspace::new(root)))
                .clone()
        });
        workspaces.by_dir.insert(dir, workspace.clone());
        workspace
    }

    fn lock(&self) -> MutexGuard<'_, Workspaces> {
        // Nothing panics while the lock is held; a poisoned map is still consistent.
        self.workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Plans the comparison of `golden` (which may be missing): the call's `tolerance` beats the
    /// `.gleon/gleon.yaml` rule of its workspace, which beats exact; the call's `masks` come
    /// first.
    ///
    /// # Errors
    /// Returns the failure of the session, or an invalid config or golden name.
    pub fn plan(
        &self,
        golden: &Path,
        tolerance: Option<Tolerance>,
        mut masks: Vec<Zone>,
        text: Option<TextTolerance>,
    ) -> Result<Plan, Failure> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        // Resolved once: the workspace lookup and the path inside it both need it. A path that
        // cannot be resolved fails the call instead of silently comparing outside a workspace.
        let canonical = if self.finds_workspaces {
            Some(canonical_file(golden).map_err(|e| {
                Failure::io(format!(
                    "gleon: cannot resolve the golden {}: {e}",
                    golden.display()
                ))
            })?)
        } else {
            None
        };
        let workspace = canonical
            .as_deref()
            .and_then(|canonical| Some((self.workspace_of(canonical)?, canonical)));
        let resolution = match workspace {
            Some((workspace, canonical)) => self.resolve(workspace, canonical)?,
            None => Resolution::Outside,
        };
        let (tracking, membership, rule_tolerance, rule_text) = match resolution {
            Resolution::Outside => (Tracking::Unknown, Membership::Outside, None, None),
            Resolution::Excluded => (Tracking::Unknown, Membership::Excluded, None, None),
            Resolution::Unmatched(tracking) => (tracking, Membership::Unmatched, None, None),
            Resolution::Matched(
                tracking,
                Rule {
                    tolerance,
                    text,
                    masks: rule_masks,
                    golden,
                },
            ) => {
                masks.extend(rule_masks);
                (tracking, Membership::Matched(golden), Some(tolerance), text)
            }
        };
        Ok(Plan {
            tolerance: tolerance.or(rule_tolerance).unwrap_or(Tolerance::Exact {}),
            masks,
            text: text.or(rule_text),
            requires_canonical: self.require_canonical && tracking == Tracking::Here,
            tracking,
            membership,
        })
    }

    /// What `workspace` says about the golden `canonical` (resolved) in it: every golden of the
    /// workspace but an excluded one is tracked on its `fallback_platform`, with or without a
    /// rule.
    fn resolve(&self, workspace: Arc<Workspace>, canonical: &Path) -> Result<Resolution, Failure> {
        let Some(golden_path) = workspace.relative_path(canonical) else {
            return Ok(Resolution::Outside);
        };
        let config_error = |message: String| {
            Failure::config(text::config_error(&workspace.config_display(), &message))
        };
        let compiled = workspace
            .compiled(self.artifacts_override.as_ref())
            .map_err(config_error)?;
        let (name, tolerance, text, masks) = match compiled
            .rules
            .resolve(&golden_path)
            .map_err(|e| config_error(e.to_string()))?
        {
            RuleMatch::Matched {
                name,
                tolerance,
                text_tolerance,
                masks,
                ..
            } => (name, tolerance, text_tolerance, masks),
            RuleMatch::Excluded => return Ok(Resolution::Excluded),
            // A workspace may name only its `fallback_platform`.
            RuleMatch::Unmatched => return Ok(Resolution::Unmatched(compiled.tracking.clone())),
        };
        let is_recorded = self.metrics_override.unwrap_or(compiled.metrics.enabled);
        let rule = Rule {
            tolerance,
            text,
            masks,
            golden: InWorkspace {
                workspace,
                name,
                golden_path,
                artifacts: Arc::clone(&compiled.artifacts),
                record: is_recorded.then_some(Record {
                    console: compiled.metrics.console,
                }),
            },
        };
        Ok(Resolution::Matched(compiled.tracking.clone(), rule))
    }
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
    use std::fs;

    use gleon_engine::config::Dimension;
    use gleon_model::platform::{HOST_ARCH, host_os_version};

    use super::*;
    use crate::error::ErrorKind;

    const YAML: &str = r#"
required_version: ">=0.1.0"
screenshots:
  - include: "test/goldens/**/*.png"
    mode: ssim
    diff: { min_similarity: 0.6, color_tolerance: 64 }
    masks:
      - path: "**/clock.png"
        zones: [{ x: 0, y: 0, width: "25%", height: 10 }]
metrics:
  enabled: true
  console: false
"#;

    /// A workspace with `yaml` and an empty `test/goldens/<golden>`; returns its canonical root.
    fn workspace(yaml: &str, golden: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path()).unwrap();
        fs::create_dir_all(root.join(".gleon")).unwrap();
        fs::write(root.join(".gleon/gleon.yaml"), yaml).unwrap();
        let golden = root.join("test/goldens").join(golden);
        fs::create_dir_all(golden.parent().unwrap()).unwrap();
        fs::write(&golden, b"").unwrap();
        (dir, root)
    }

    fn session(metrics_env: Option<&str>) -> Session {
        Session::new(SessionOptions {
            finds_workspaces: true,
            metrics_env: metrics_env.map(str::to_owned),
            ..SessionOptions::default()
        })
    }

    /// The golden of a plan a rule matched.
    fn matched(plan: Plan) -> InWorkspace {
        match plan.membership {
            Membership::Matched(golden) => golden,
            other => panic!("no rule matched: {other:?}"),
        }
    }

    fn pixel_mask(x: u32) -> Zone {
        Zone {
            x,
            y: 0,
            width: Dimension::Pixels(1),
            height: Dimension::Pixels(1),
        }
    }

    #[test]
    fn test_finds_the_workspace_above_the_golden_and_plans_the_rule() {
        let (_dir, root) = workspace(YAML, "Clock.png");
        let session = session(None);
        let golden = root.join("test/goldens/Clock.png");
        let plan = session
            .plan(&golden, None, vec![pixel_mask(5)], None)
            .unwrap();
        assert_eq!(
            plan.tolerance,
            Tolerance::Ssim {
                min_similarity: 0.6,
                color_tolerance: 64.0
            }
        );
        assert_eq!(plan.masks.len(), 2, "the call's masks, then the rule's");
        assert_eq!(plan.masks[0], pixel_mask(5));
        let golden_in = plan.in_workspace().unwrap();
        assert_eq!(golden_in.name, "test/goldens/clock");
        assert_eq!(golden_in.golden_path, "test/goldens/Clock.png");
        assert_eq!(golden_in.record, Some(Record { console: false }));
        assert_eq!(golden_in.workspace.root, root);
        assert_eq!(golden_in.artifacts.as_str(), ".gleon/runs/latest/artifacts");

        let call = Tolerance::Exact {};
        assert_eq!(
            session
                .plan(&golden, Some(call), vec![], None)
                .unwrap()
                .tolerance,
            call,
            "the call beats the rule"
        );
    }

    #[test]
    fn test_a_missing_golden_is_planned_by_its_directory() {
        let (_dir, root) = workspace(YAML, "a.png");
        let session = session(None);
        let plan = session
            .plan(&root.join("test/goldens/new.png"), None, vec![], None)
            .unwrap();
        assert_eq!(matched(plan).golden_path, "test/goldens/new.png");
        let plan = session
            .plan(&root.join("test/gone/new.png"), None, vec![], None)
            .unwrap();
        assert!(
            plan.in_workspace().is_none(),
            "a missing directory is outside"
        );
    }

    /// An unreadable directory is an I/O error, not a golden outside any workspace (which would
    /// compare exact and warn about a missing `.gleon/gleon.yaml`).
    #[cfg(unix)]
    #[test]
    fn test_an_unresolvable_golden_fails_instead_of_leaving_the_workspace() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, root) = workspace(YAML, "a.png");
        let locked = root.join("test/goldens");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // A privileged process (root in a container) reads it anyway: nothing to test there.
        let is_readable = fs::canonicalize(locked.join("a.png")).is_ok();
        let planned = session(None).plan(&locked.join("a.png"), None, vec![], None);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        if !is_readable {
            let failure = planned.map(drop).unwrap_err();
            assert_eq!(failure.kind, ErrorKind::Io);
            assert!(
                failure
                    .message
                    .starts_with("gleon: cannot resolve the golden"),
                "{}",
                failure.message
            );
        }
    }

    #[test]
    fn test_a_golden_outside_the_given_workspace_has_no_rule() {
        let (_dir, root) = workspace(YAML, "Clock.png");
        let other = tempfile::tempdir().unwrap();
        let golden = other.path().join("Clock.png");
        let resolution = session(None).resolve(
            Arc::new(Workspace::new(root)),
            &canonical_file(&golden).unwrap(),
        );
        assert!(matches!(resolution, Ok(Resolution::Outside)));
    }

    /// Only the CLI enforces `required_version`: an integration plans with a config that asks
    /// for any CLI version (its syntax is still checked by the parse).
    #[test]
    fn test_integrations_do_not_enforce_the_required_version() {
        let yaml = YAML.replace(">=0.1.0", ">=99.0.0");
        let (_dir, root) = workspace(&yaml, "a.png");
        let plan = session(None)
            .plan(&root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap();
        assert!(plan.in_workspace().is_some(), "the rule applies");
    }

    /// `baselines: goldens` (what `gleon init` writes for Flutter) tells the CLI not to scan the
    /// goldens; integrations plan them by the rules either way.
    #[test]
    fn test_integrations_plan_the_rules_of_a_goldens_workspace() {
        let yaml = format!("baselines: goldens\n{YAML}");
        let (_dir, root) = workspace(&yaml, "Clock.png");
        let plan = session(None)
            .plan(&root.join("test/goldens/Clock.png"), None, vec![], None)
            .unwrap();
        assert_eq!(
            plan.tolerance,
            Tolerance::Ssim {
                min_similarity: 0.6,
                color_tolerance: 64.0
            }
        );
        assert_eq!(matched(plan).name, "test/goldens/clock");
    }

    #[test]
    fn test_metrics_env_overrides_the_config() {
        let (_dir, root) = workspace(YAML, "a.png");
        let golden = root.join("test/goldens/a.png");
        let plan = session(Some("0"))
            .plan(&golden, None, vec![], None)
            .unwrap();
        assert!(plan.record().is_none());
        assert!(
            plan.in_workspace().is_some(),
            "images are kept without metrics"
        );
        let (_off, off_root) = workspace(
            "required_version: \">=0.1.0\"\nscreenshots: [{ include: \"**/*.png\", mode: exact }]",
            "a.png",
        );
        let session = session(Some("TRUE"));
        let plan = session
            .plan(&off_root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap();
        assert!(plan.record().unwrap().console, "console defaults to on");
    }

    #[test]
    fn test_an_invalid_metrics_env_fails_every_call() {
        let (_dir, root) = workspace(YAML, "a.png");
        let session = session(Some(" yes "));
        let failure = session.failure().unwrap();
        assert_eq!(failure.kind, ErrorKind::Config);
        assert_eq!(
            failure.message,
            "gleon: GLEON_METRICS must be 1, 0, true or false (got 'yes')"
        );
        let error = session
            .plan(&root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap_err();
        assert_eq!(&error, failure);
    }

    #[test]
    fn test_invalid_environment_overrides_fail_every_call() {
        for (options, message) in [
            (
                SessionOptions {
                    artifacts_env: Some("build/out".to_owned()),
                    ..SessionOptions::default()
                },
                "gleon: GLEON_ARTIFACTS_DIR: 'build/out' must be `.gleon/runs/latest/artifacts`",
            ),
            (
                SessionOptions {
                    run_id_env: Some("a/b".to_owned()),
                    ..SessionOptions::default()
                },
                "gleon: GLEON_RUN_ID: a run id must be",
            ),
            (
                SessionOptions {
                    metrics_env: Some("x".to_owned()),
                    run_id_env: Some("a/b".to_owned()),
                    ..SessionOptions::default()
                },
                "gleon: GLEON_METRICS must be",
            ),
        ] {
            let failure = Session::new(options).failure().cloned().unwrap();
            assert_eq!(failure.kind, ErrorKind::Config);
            assert!(failure.message.starts_with(message), "{failure:?}");
        }
        let session = Session::new(SessionOptions {
            artifacts_env: Some(" ".to_owned()),
            run_id_env: Some(" 42 ".to_owned()),
            ..SessionOptions::default()
        });
        assert!(session.failure().is_none());
        assert_eq!(session.run_id.unwrap().as_str(), "42");
    }

    #[test]
    fn test_plans_carry_the_artifacts_dir_of_the_rule() {
        let (_dir, root) = workspace(&format!("{YAML}artifacts: .gleon/runs/shots\n"), "a.png");
        let golden = root.join("test/goldens/a.png");
        let plan = session(Some("0"))
            .plan(&golden, None, vec![], None)
            .unwrap();
        let golden_in = matched(plan);
        assert_eq!(
            (golden_in.artifacts.as_str(), golden_in.name.as_str()),
            (".gleon/runs/shots", "test/goldens/a")
        );
        let overridden = Session::new(SessionOptions {
            finds_workspaces: true,
            artifacts_env: Some(".gleon/runs/ram".to_owned()),
            ..SessionOptions::default()
        });
        let plan = overridden.plan(&golden, None, vec![], None).unwrap();
        assert_eq!(matched(plan).artifacts.as_str(), ".gleon/runs/ram");
    }

    #[test]
    fn test_unmatched_and_outside_goldens_compare_exact_without_records() {
        let (_dir, root) = workspace(YAML, "a.png");
        fs::write(root.join("lib.png"), b"").unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let session = session(None);
        for (golden, is_inside) in [
            (root.join("lib.png"), true),
            (outside.path().to_path_buf(), false),
        ] {
            let plan = session.plan(&golden, None, vec![], None).unwrap();
            assert_eq!(plan.tolerance, Tolerance::Exact {});
            assert!(
                if is_inside {
                    matches!(plan.membership, Membership::Unmatched)
                } else {
                    matches!(plan.membership, Membership::Outside)
                },
                "{:?}",
                plan.membership
            );
        }
    }

    #[test]
    fn test_without_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let golden = dir.path().join("a.png");
        fs::write(&golden, b"").unwrap();
        let (_ws, root) = workspace(YAML, "a.png");
        let ignoring = Session::new(SessionOptions::default());
        for (session, golden) in [
            (session(None), golden),
            (ignoring, root.join("test/goldens/a.png")),
        ] {
            let plan = session
                .plan(&golden, None, vec![pixel_mask(1)], None)
                .unwrap();
            assert_eq!((plan.tolerance, plan.masks.len()), (Tolerance::Exact {}, 1));
            assert!(
                matches!(plan.membership, Membership::Outside),
                "{}",
                golden.display()
            );
        }
    }

    #[test]
    fn test_each_golden_finds_its_own_workspace() {
        let (_one, first) = workspace(YAML, "a.png");
        let (_two, second) = workspace(YAML, "b.png");
        fs::create_dir_all(first.join("test/goldens/deep")).unwrap();
        let session = session(None);
        let record = |golden: PathBuf| matched(session.plan(&golden, None, vec![], None).unwrap());
        let a = record(first.join("test/goldens/a.png"));
        let deep = record(first.join("test/goldens/deep/c.png"));
        let b = record(second.join("test/goldens/b.png"));
        assert!(
            Arc::ptr_eq(&a.workspace, &deep.workspace),
            "one workspace per root"
        );
        assert_eq!(
            b.workspace.root, second,
            "a second workspace in the same process"
        );
        let missing = record(first.join("test/goldens/new/dir/d.png"));
        assert_eq!(missing.golden_path, "test/goldens/new/dir/d.png");
        assert!(Arc::ptr_eq(&a.workspace, &missing.workspace));
    }

    /// The home directory of the session ends the search for a workspace: a stray
    /// `~/.gleon/gleon.yaml` never covers a scratch project without a repository, also when the
    /// home is named through a symbolic link.
    #[cfg(unix)]
    #[test]
    fn test_the_home_directory_is_never_a_workspace() {
        let (_dir, home) = workspace(YAML, "a.png");
        let golden = home.join("scratch/app/test/goldens/a.png");
        fs::create_dir_all(golden.parent().unwrap()).unwrap();
        let link = tempfile::tempdir().unwrap();
        let linked_home = link.path().join("home");
        std::os::unix::fs::symlink(&home, &linked_home).unwrap();

        for named in [home.clone(), linked_home] {
            let session = Session::new(SessionOptions {
                finds_workspaces: true,
                home: Some(named.clone()),
                ..SessionOptions::default()
            });
            let plan = session.plan(&golden, None, vec![], None).unwrap();
            assert!(
                matches!(plan.membership, Membership::Outside),
                "{}",
                named.display()
            );
        }
        let plan = session(None).plan(&golden, None, vec![], None).unwrap();
        assert!(
            !matches!(plan.membership, Membership::Outside),
            "without a home the stray config applies"
        );
    }

    /// `fallback_platform` names the platform tracking the regressions of the goldens of the
    /// workspace, matched by a rule or not; every platform compares the golden the integration
    /// passes. An excluded golden is compared like without the file.
    #[test]
    fn test_goldens_follow_the_fallback_platform() {
        let host = PlatformKey::host();
        let config = |platform: &str| {
            format!(
                "required_version: \">=0.1.0\"\nfallback_platform: {platform}\n\
                 exclude: \"test/goldens/skip_*.png\"\n\
                 screenshots: [{{ include: \"test/goldens/*.png\", mode: exact }}]"
            )
        };
        let (_dir, root) = workspace(&config(host.as_str()), "a.png");
        let golden = root.join("test/goldens/a.png");
        let plan = session(None).plan(&golden, None, vec![], None).unwrap();
        assert_eq!(plan.tracking, Tracking::Here);

        // Another version of this OS is another platform.
        let version = if host_os_version() == Some("1") {
            "2"
        } else {
            "1"
        };
        let other = format!("{}-{version}-{HOST_ARCH}", host.os());
        let (_dir, root) = workspace(&config(&other), "a.png");
        let plan = session(None)
            .plan(&root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap();
        assert_eq!(
            plan.tracking,
            Tracking::Elsewhere(PlatformKey::parse(&other).unwrap())
        );

        let ios = PlatformKey::parse("os=ios+os_version=27").unwrap();
        let (_dir, root) = workspace(&config("{ os: ios, os_version: \"27\" }"), "a.png");
        let excluded = session(None)
            .plan(&root.join("test/goldens/skip_a.png"), None, vec![], None)
            .unwrap();
        assert!(matches!(excluded.membership, Membership::Excluded));
        assert_eq!(
            excluded.tracking,
            Tracking::Unknown,
            "excluded: the opt-out"
        );
        let unmatched = session(None)
            .plan(&root.join("test/other/a.png"), None, vec![], None)
            .unwrap();
        assert!(matches!(unmatched.membership, Membership::Unmatched));
        assert_eq!(
            unmatched.tracking,
            Tracking::Elsewhere(ios.clone()),
            "unmatched: tracked like the rest of the workspace"
        );
        let golden = root.join("test/goldens/a.png");
        let plan = session(None).plan(&golden, None, vec![], None).unwrap();
        assert_eq!(plan.tracking, Tracking::Elsewhere(ios.clone()));
        assert_eq!(
            ios.os(),
            "ios",
            "a key without an architecture names its OS"
        );
        assert_eq!(matched(plan).golden_path, "test/goldens/a.png");

        let (_dir, root) = workspace(
            "required_version: \">=0.1.0\"\nscreenshots: [{ include: \"test/goldens/*.png\", mode: exact }]",
            "a.png",
        );
        let plan = session(None)
            .plan(&root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap();
        assert_eq!(plan.tracking, Tracking::Unknown, "no fallback_platform");
    }

    /// A `fallback_platform` that could never name a platform fails every golden of the
    /// workspace instead of silently treating every platform as another one.
    #[test]
    fn test_a_fallback_platform_no_process_reports_is_a_config_error() {
        for (platform, needle) in [
            ("macos-27-armv9", "architecture 'armv9'"),
            ("beos-1-aarch64", "OS 'beos'"),
            ("macos-27-aarch64-extra", "ambiguous"),
            ("{ arch: aarch64 }", "platform.os is required"),
            // Every version of an OS draws text its own way: the platform names its version.
            ("macos-aarch64", "an OS version is required"),
            ("{ os: linux, arch: x86_64 }", "an OS version is required"),
        ] {
            let yaml = format!(
                "required_version: \">=0.1.0\"\nfallback_platform: {platform}\n\
                 screenshots: [{{ include: \"**/*.png\", mode: exact }}]"
            );
            let (_dir, root) = workspace(&yaml, "a.png");
            let error = session(None)
                .plan(&root.join("test/goldens/a.png"), None, vec![], None)
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::Config);
            assert!(
                error.message.contains("fallback_platform: ") && error.message.contains(needle),
                "{platform}: {error:?}"
            );
        }
    }

    #[test]
    fn test_config_errors_name_the_config() {
        let (_dir, root) = workspace(
            "required_version: \">=0.1.0\"\nscreenshots:\n  - include: []\n    mode: exact\n",
            "a.png",
        );
        let error = session(None)
            .plan(&root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.starts_with(&format!(
            "gleon: {}: ",
            Workspace::new(root.clone()).config_display()
        )));
        assert!(error.message.contains("at least one glob"), "{error:?}");

        let (_dir, root) = workspace(YAML, "with space.png");
        let error = session(None)
            .plan(
                &root.join("test/goldens/with space.png"),
                None,
                vec![],
                None,
            )
            .unwrap_err();
        assert!(
            error.message.contains("not a valid gleon test path"),
            "{error:?}"
        );

        let (_dir, root) = workspace(YAML, "a.png");
        fs::write(root.join(".gleon/gleon.yaml"), [0xff, 0xfe]).unwrap();
        let error = session(None)
            .plan(&root.join("test/goldens/a.png"), None, vec![], None)
            .unwrap_err();
        assert!(error.message.contains("cannot read it"), "{error:?}");
    }

    #[test]
    fn test_the_config_is_compiled_again_when_it_changes() {
        let (_dir, root) = workspace(YAML, "a.png");
        let session = session(None);
        let golden = root.join("test/goldens/a.png");
        let console = |session: &Session| {
            session
                .plan(&golden, None, vec![], None)
                .unwrap()
                .record()
                .unwrap()
                .console
        };
        assert!(!console(&session));
        // Same size and, on coarse file systems, the same timestamp: only the content differs.
        fs::write(
            root.join(".gleon/gleon.yaml"),
            YAML.replace("console: false", "console: true "),
        )
        .unwrap();
        assert!(console(&session));
        fs::remove_file(root.join(".gleon/gleon.yaml")).unwrap();
        let error = session.plan(&golden, None, vec![], None).unwrap_err();
        assert!(error.message.contains("cannot read it"), "{error:?}");
    }

    #[test]
    fn test_the_missing_workspace_warning_is_given_once() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("a.png");
        let plan_of =
            |session: &Session, golden: &Path| session.plan(golden, None, vec![], None).unwrap();
        let requested = session(Some(" true "));
        let plan = plan_of(&requested, &outside);
        assert_eq!(
            requested.missing_workspace_warning(&plan),
            Some(text::MISSING_WORKSPACE_WARNING)
        );
        assert_eq!(requested.missing_workspace_warning(&plan), None);
        for value in [None, Some(""), Some("0"), Some("FALSE")] {
            let session = session(value);
            let plan = plan_of(&session, &outside);
            assert_eq!(session.missing_workspace_warning(&plan), None);
        }
        let (_dir, root) = workspace(YAML, "a.png");
        let session = session(Some("1"));
        let plan = plan_of(&session, &root.join("test/goldens/a.png"));
        assert_eq!(session.missing_workspace_warning(&plan), None);
    }

    #[test]
    fn test_the_gitignore_is_created_once_and_never_replaced() {
        let (_dir, root) = workspace(YAML, "a.png");
        let workspace = Workspace::new(root.clone());
        let gitignore = root.join(".gleon/.gitignore");
        workspace.ensure_gitignore().unwrap();
        assert_eq!(
            fs::read_to_string(&gitignore).unwrap(),
            "blobs/\nruns/\n.env\n.env.local\ncredentials\ndashboard.html\nhistory.json\n"
        );
        fs::write(&gitignore, "mine\n").unwrap();
        workspace.ensure_gitignore().unwrap();
        Workspace::new(root).ensure_gitignore().unwrap();
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "mine\n");
    }

    #[test]
    fn test_relative_paths() {
        let (_dir, root) = workspace(YAML, "a.png");
        let workspace = Workspace::new(root.clone());
        assert_eq!(
            workspace
                .relative_path(&root.join("test/goldens/a.png"))
                .as_deref(),
            Some("test/goldens/a.png")
        );
        assert_eq!(workspace.relative_path(&root), None, "the root itself");
        assert_eq!(
            workspace.relative_path(&root.join("gone.png")).as_deref(),
            Some("gone.png"),
            "a missing file in an existing directory"
        );
        assert_eq!(
            workspace.relative_path(&root.join("gone/a.png")).as_deref(),
            Some("gone/a.png"),
            "missing directories too"
        );
        assert_eq!(
            workspace.relative_path(Path::new("gone.png")),
            None,
            "a bare name is in the working directory, outside"
        );
    }

    #[test]
    fn test_artifact_patterns() {
        let names = |golden: &str, candidate: &str, diff: &str| ArtifactNames {
            golden: golden.to_owned(),
            candidate: candidate.to_owned(),
            diff: diff.to_owned(),
        };
        assert_eq!(
            names("{name}_g.png", "{name}_t.png", "{name}_d.png").validate(),
            Ok(())
        );
        for (invalid, needle) in [
            (
                names("master.png", "{name}_t.png", "{name}_d.png"),
                "must contain `{name}`",
            ),
            (
                names("../{name}.png", "{name}_t.png", "{name}_d.png"),
                "without `/`",
            ),
            (
                names("{name}.png", "{name}.PNG", "{name}_d.png"),
                "must differ",
            ),
            (
                names("{name}_g.png", "{name}_t.png", "{name}_t.png"),
                "must differ",
            ),
            (
                names("{name}_g.png", "{name}_t.png", "{name}_G.png"),
                "must differ",
            ),
        ] {
            assert!(
                invalid.validate().unwrap_err().contains(needle),
                "{invalid:?}"
            );
        }
    }
}
