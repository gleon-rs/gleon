use crate::{
    config::{ConfigError, GleonConfig},
    platform::{
        PlatformEnv, PlatformError, PlatformInfo, PlatformKey, PlatformOverrides, PlatformResolver,
    },
};

/// Errors that can occur while resolving a `ResolvedContext` from CLI arguments.
#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    /// Loading or parsing the `gleon.yaml` configuration file failed.
    #[error("Configuration error: {0}")]
    Config(#[from] ConfigError),
    /// Resolving the platform identity failed.
    #[error("Platform error: {0}")]
    Platform(#[from] PlatformError),
}

/// Traverses parent directories starting from `start_dir` to find `.gleon/gleon.yaml`, within the
/// repository of `start_dir` and never in the home directory `home` or above
/// ([`crate::paths::find_workspace_root`]).
///
/// Returns `Some((config_path, root_dir))` if found, or `None` if not found.
#[must_use]
pub fn find_config_and_root(
    start_dir: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let paths =
        crate::paths::find_workspace_root(start_dir, home, gleon_model::workspace::has_config)?;
    Some((paths.config_file(), paths.base_dir().to_path_buf()))
}

/// Platform/branch/config overrides used to resolve a [`ResolvedContext`], independent of any
/// CLI argument-parsing library.
#[derive(Debug, Clone, Default)]
pub struct ContextOptions {
    /// Explicit path to a `gleon.yaml` configuration file, bypassing directory discovery.
    pub config_path: Option<std::path::PathBuf>,
    /// OS platform override.
    pub os: Option<String>,
    /// OS version platform override.
    pub os_version: Option<String>,
    /// CPU architecture platform override.
    pub arch: Option<String>,
    /// Renderer platform override.
    pub renderer: Option<String>,
    /// Additional platform isolation labels.
    pub labels: Vec<(String, String)>,
    /// Opaque platform override string.
    pub platform: Option<String>,
    /// Branch name override.
    pub branch: Option<String>,
    /// The version of the running CLI binary (its `CARGO_PKG_VERSION`): the
    /// `required_version` of the config must accept it, and `gleon init` writes it as the floor. `None` for
    /// callers that are no CLI (tests), which check no version.
    pub cli_version: Option<&'static str>,
}

/// Fully resolved runtime context for a `gleon` command invocation,
/// combining CLI arguments, discovered configuration, platform identity, and Git state.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolvedContext {
    /// The loaded `gleon.yaml` configuration, or `None` if none was found.
    pub config: Option<GleonConfig>,
    /// The resolved platform identity used for baseline isolation.
    pub platform: PlatformInfo,
    /// The resolved fallback platform key, if a fallback platform was configured.
    pub fallback_platform_key: Option<PlatformKey>,
    /// The resolved current branch name.
    pub branch: String,
    /// The resolved repository/configuration root directory.
    pub base_dir: std::path::PathBuf,
    /// The resolved Git HEAD commit SHA, or `None` if not inside a Git repository or offline.
    pub commit_sha: Option<String>,
    /// The version of the running CLI ([`ContextOptions::cli_version`]).
    pub cli_version: Option<semver::Version>,
}

impl Default for ResolvedContext {
    fn default() -> Self {
        Self {
            config: None,
            platform: PlatformInfo {
                os: "unknown".to_string(),
                os_version: None,
                arch: None,
                renderer: None,
                labels: std::collections::BTreeMap::new(),
            },
            fallback_platform_key: None,
            branch: "main".to_string(),
            base_dir: std::path::PathBuf::from("."),
            commit_sha: None,
            cli_version: None,
        }
    }
}

impl ResolvedContext {
    /// Where the baselines of the workspace live ([`GleonConfig::baselines`]): manifests without
    /// a config.
    #[must_use]
    pub fn baselines(&self) -> gleon_model::config::Baselines {
        self.config
            .as_ref()
            .map_or_else(Default::default, |config| config.baselines)
    }

    /// Builds a `ResolvedContext` from resolved options, reading configuration from disk
    /// and platform/environment variables from the real OS process environment.
    ///
    /// # Errors
    /// Returns `ContextError::Config` if the `gleon.yaml` configuration fails to load
    /// or parse, or `ContextError::Platform` if the platform identity cannot be resolved.
    pub fn from_options(
        options: &ContextOptions,
        base_dir: &std::path::Path,
    ) -> Result<Self, ContextError> {
        Self::resolve(options, base_dir, &crate::env::OsEnv)
    }

    /// Builds a `ResolvedContext` from resolved options using an injectable `EnvProvider`,
    /// allowing environment variables to be mocked in tests.
    ///
    /// # Errors
    /// Returns `ContextError::Config` if the `gleon.yaml` configuration fails to load
    /// or parse, or `ContextError::Platform` if the platform identity or fallback platform
    /// cannot be resolved, or if the baselines of the workspace are golden files and its fallback
    /// platform is no OS, OS version and architecture a process reports
    /// ([`crate::platform::PlatformConfig::validate_host_names`]).
    pub fn resolve(
        options: &ContextOptions,
        base_dir: &std::path::Path,
        env_provider: &dyn crate::env::EnvProvider,
    ) -> Result<Self, ContextError> {
        let platform_env = PlatformEnv::from_provider(env_provider);
        // Only the CLI enforces `required_version`; integrations check its syntax alone.
        let cli_version = options
            .cli_version
            .map(|text| {
                semver::Version::parse(text)
                    .map_err(|_| ConfigError::InvalidVersionFormat(text.to_owned()))
            })
            .transpose()?;

        let home = crate::env::home(env_provider);
        let (config, resolved_base_dir) = load_config(
            options.config_path.as_deref(),
            base_dir,
            cli_version.as_ref(),
            home.as_deref(),
        )?;

        let overrides = PlatformOverrides {
            os: options.os.as_deref(),
            os_version: options.os_version.as_deref(),
            arch: options.arch.as_deref(),
            renderer: options.renderer.as_deref(),
            labels: &options.labels,
            platform: options.platform.as_deref(),
        };
        let platform = PlatformResolver::resolve(
            &overrides,
            &platform_env,
            config.as_ref().and_then(|c| c.platform.as_ref()),
        )?;

        let env_fallback = platform_env.fallback_platform.as_ref().map(|fb_env| {
            crate::platform::PlatformFields::parse_key_value(fb_env).map_or_else(
                |_| crate::platform::PlatformConfig::Opaque(fb_env.clone()),
                crate::platform::PlatformConfig::Structured,
            )
        });
        let fallback = env_fallback.as_ref().or_else(|| {
            config
                .as_ref()
                .and_then(|config| config.fallback_platform.as_ref())
        });
        // The fallback platform of an integration's golden files is a process's OS, OS version
        // and architecture: one no process runs on would silently never match.
        if config
            .as_ref()
            .is_some_and(|config| config.baselines == gleon_model::config::Baselines::Goldens)
        {
            fallback
                .map(crate::platform::PlatformConfig::validate_host_names)
                .transpose()?;
        }
        let fallback_platform_key = fallback
            .map(crate::platform::PlatformConfig::key)
            .transpose()?;

        // Only recorded (`gleon dashboard`), so a run outside a repository still has one.
        let branch = crate::git::GitResolver::resolve_branch(
            options.branch.as_deref(),
            &resolved_base_dir,
            env_provider,
        )
        .unwrap_or_else(|| "main".to_owned());
        let commit_sha = crate::git::GitResolver::get_head_commit_sha(&resolved_base_dir);

        Ok(Self {
            config,
            platform,
            fallback_platform_key,
            branch,
            base_dir: resolved_base_dir,
            commit_sha,
            cli_version,
        })
    }
}

/// The config of the workspace and its root: the explicit `config_path` (relative to
/// `base_dir`), else the nearest `.gleon/gleon.yaml` above `base_dir`, else none; loaded for the
/// CLI of `cli_version` ([`GleonConfig::load`]). No walk reaches past a repository root
/// or into `home` ([`crate::paths::find_workspace_root`]).
fn load_config(
    config_path: Option<&std::path::Path>,
    base_dir: &std::path::Path,
    cli_version: Option<&semver::Version>,
    home: Option<&std::path::Path>,
) -> Result<(Option<GleonConfig>, std::path::PathBuf), ContextError> {
    let found = if let Some(path) = config_path {
        tracing::debug!("Loading configuration from explicitly provided path: {path:?}");
        let resolved_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            base_dir.join(path)
        };
        let cfg = GleonConfig::load(&resolved_path, cli_version)?;
        // A loaded file has a parent: `resolved_path` is absolute or joined to `base_dir`.
        let config_dir = resolved_path.parent().unwrap_or(base_dir);
        let workspace =
            |start| crate::paths::find_workspace_root(start, home, crate::paths::has_gleon_dir);
        let root = workspace(config_dir)
            .or_else(|| workspace(base_dir))
            .map_or_else(|| base_dir.to_path_buf(), |p| p.base_dir().to_path_buf());
        (Some(cfg), root)
    } else if let Some((config_path, root_dir)) = find_config_and_root(base_dir, home) {
        tracing::debug!(
            "Discovered gleon.yaml at {:?} (root: {:?})",
            config_path,
            root_dir
        );
        let cfg = GleonConfig::load(&config_path, cli_version)?;
        (Some(cfg), root_dir)
    } else {
        (None, base_dir.to_path_buf())
    };
    Ok(found)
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
    use std::{fs::File, io::Write, path::PathBuf};

    use tempfile::tempdir;

    use super::*;

    struct EmptyEnv;
    impl crate::env::EnvProvider for EmptyEnv {
        fn get_var(&self, _key: &str) -> Option<String> {
            None
        }
    }

    struct MapEnv(std::collections::HashMap<&'static str, &'static str>);
    impl crate::env::EnvProvider for MapEnv {
        fn get_var(&self, key: &str) -> Option<String> {
            self.0.get(key).map(|v| (*v).to_string())
        }
    }

    fn create_mock_git_repo(path: &std::path::Path, head_content: &str) {
        let git_dir = path.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        std::fs::create_dir_all(git_dir.join("refs")).unwrap();
        std::fs::write(git_dir.join("HEAD"), head_content).unwrap();
    }

    #[test]
    fn test_from_cli_with_config_path() {
        let dir = tempdir().unwrap();
        create_mock_git_repo(dir.path(), "ref: refs/heads/main\n");
        let config_path = dir.path().join("my_config.yaml");
        let mut file = File::create(&config_path).unwrap();
        writeln!(
            file,
            "required_version: \">=0.1.0\"\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: {{ threshold: 0.01 }}"
        )
        .unwrap();

        let options = ContextOptions {
            config_path: Some(config_path),
            ..Default::default()
        };

        let context = ResolvedContext::resolve(&options, dir.path(), &EmptyEnv).unwrap();
        assert!(context.config.is_some());
        assert_eq!(context.branch, "main");
    }

    /// A config requiring a newer CLI is refused before anything runs.
    #[test]
    fn test_a_config_for_a_newer_cli_is_refused() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("my_config.yaml");
        std::fs::write(
            &config_path,
            "required_version: \">=99.0.0\"\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: { threshold: 0.01 }\n",
        )
        .unwrap();
        let options = ContextOptions {
            config_path: Some(config_path),
            cli_version: Some("0.3.0"),
            ..Default::default()
        };
        let error = ResolvedContext::resolve(&options, dir.path(), &EmptyEnv).unwrap_err();
        assert!(
            matches!(
                &error,
                ContextError::Config(ConfigError::IncompatibleVersion(required, current))
                    if required == ">=99.0.0" && current == "0.3.0"
            ),
            "{error}"
        );

        let options = ContextOptions {
            cli_version: Some("dev"),
            ..options
        };
        let error = ResolvedContext::resolve(&options, dir.path(), &EmptyEnv).unwrap_err();
        assert!(
            matches!(
                &error,
                ContextError::Config(ConfigError::InvalidVersionFormat(version)) if version == "dev"
            ),
            "{error}"
        );
    }

    #[test]
    fn test_from_cli_with_relative_config_path() {
        let dir = tempdir().unwrap();
        create_mock_git_repo(dir.path(), "ref: refs/heads/main\n");
        let sub_dir = dir.path().join("configs");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let config_file = sub_dir.join("custom.yaml");
        let mut file = File::create(&config_file).unwrap();
        writeln!(
            file,
            "required_version: \">=0.1.0\"\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: {{ threshold: 0.01 }}"
        )
        .unwrap();

        let relative_path = PathBuf::from("configs/custom.yaml");
        let options = ContextOptions {
            config_path: Some(relative_path),
            ..Default::default()
        };

        let context = ResolvedContext::resolve(&options, dir.path(), &EmptyEnv).unwrap();
        assert!(context.config.is_some());
    }

    #[test]
    fn test_resolve_derives_base_dir_from_explicit_config_path() {
        let external_dir = tempdir().unwrap();
        let unrelated_dir = tempdir().unwrap();
        create_mock_git_repo(external_dir.path(), "ref: refs/heads/feature\n");

        let gleon_dir = external_dir.path().join(".gleon");
        std::fs::create_dir_all(&gleon_dir).unwrap();
        let config_path = gleon_dir.join("gleon.yaml");
        let mut file = File::create(&config_path).unwrap();
        writeln!(
            file,
            "required_version: \">=0.1.0\"\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: {{ threshold: 0.01 }}"
        )
        .unwrap();

        let options = ContextOptions {
            config_path: Some(config_path),
            ..Default::default()
        };

        // Pass unrelated_dir as the base_dir argument; resolve must derive base_dir from config_path's root.
        let context = ResolvedContext::resolve(&options, unrelated_dir.path(), &EmptyEnv).unwrap();
        // Resolved, like every workspace root the walk finds.
        assert_eq!(
            context.base_dir,
            gleon_model::fs::canonical(external_dir.path()).unwrap()
        );
        assert_eq!(context.branch, "feature");
    }

    #[test]
    fn test_from_cli_no_config_no_default_file() {
        let dir = tempdir().unwrap();
        create_mock_git_repo(dir.path(), "ref: refs/heads/main\n");
        let options = ContextOptions {
            ..Default::default()
        };

        let context = ResolvedContext::resolve(&options, dir.path(), &EmptyEnv).unwrap();
        assert!(context.config.is_none());
        assert_eq!(context.branch, "main");
    }

    #[test]
    fn test_from_cli_no_config_with_default_file() {
        let dir = tempdir().unwrap();
        create_mock_git_repo(dir.path(), "ref: refs/heads/main\n");
        let gleon_dir = dir.path().join(".gleon");
        std::fs::create_dir_all(&gleon_dir).unwrap();
        let default_path = gleon_dir.join("gleon.yaml");
        let mut file = File::create(&default_path).unwrap();
        writeln!(
            file,
            "required_version: \">=0.1.0\"\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: {{ threshold: 0.01 }}"
        )
        .unwrap();

        let options = ContextOptions {
            ..Default::default()
        };

        let context = ResolvedContext::resolve(&options, dir.path(), &EmptyEnv).unwrap();
        assert!(context.config.is_some());
        assert_eq!(context.branch, "main");
    }

    #[test]
    fn test_from_cli_production_wrapper() {
        let dir = tempdir().unwrap();
        create_mock_git_repo(dir.path(), "ref: refs/heads/main\n");
        let options = ContextOptions {
            branch: Some("main".to_string()),
            os: Some("linux".to_string()),
            arch: Some("x86_64".to_string()),
            ..Default::default()
        };
        let context = ResolvedContext::from_options(&options, dir.path()).unwrap();
        assert_eq!(context.branch, "main");
    }

    #[test]
    fn test_from_cli_errors() {
        let dir = tempdir().unwrap();

        // 1. Platform resolver error
        let options_platform_err = ContextOptions {
            branch: Some("main".to_string()),
            platform: Some("custom-opaque".to_string()),
            ..Default::default()
        };
        let env_conflict = MapEnv(std::collections::HashMap::from([("GLEON_OS", "linux")]));
        let result = ResolvedContext::resolve(&options_platform_err, dir.path(), &env_conflict);
        assert!(result.is_err());

        // 2. A branch name Git would refuse is only recorded, so it fails no command.
        let options_branch = ContextOptions {
            branch: Some("feature x".to_string()),
            ..Default::default()
        };
        let context = ResolvedContext::resolve(&options_branch, dir.path(), &EmptyEnv).unwrap();
        assert_eq!(context.branch, "feature x");
    }

    #[test]
    fn test_from_cli_root_discovery() {
        let dir = tempdir().unwrap();
        let root_dir = dir.path();
        let nested_dir = root_dir.join("src/features/billing");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let gleon_dir = root_dir.join(".gleon");
        std::fs::create_dir_all(&gleon_dir).unwrap();

        let config_path = gleon_dir.join("gleon.yaml");
        let yaml_content = "required_version: \">=0.1.0\"\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: { threshold: 0.01 }";
        std::fs::write(&config_path, yaml_content).unwrap();

        let options = ContextOptions::default();

        // Call from nested_dir
        let ctx = ResolvedContext::resolve(&options, &nested_dir, &EmptyEnv).unwrap();

        assert!(ctx.config.is_some());
        assert_eq!(ctx.base_dir, gleon_model::fs::canonical(root_dir).unwrap());
    }

    #[test]
    fn test_from_cli_corrupted_discovered_config() {
        let dir = tempdir().unwrap();
        let root_dir = dir.path();
        let gleon_dir = root_dir.join(".gleon");
        std::fs::create_dir_all(&gleon_dir).unwrap();
        let config_path = gleon_dir.join("gleon.yaml");
        std::fs::write(&config_path, "invalid_yaml: : : [bad syntax]").unwrap();

        let options = ContextOptions::default();

        let result = ResolvedContext::resolve(&options, root_dir, &EmptyEnv);

        assert!(result.is_err());
        assert!(matches!(result, Err(ContextError::Config(_))));
    }

    #[test]
    fn test_fallback_platform_key_resolution() {
        let dir = tempdir().unwrap();
        let root_dir = dir.path();
        let gleon_dir = root_dir.join(".gleon");
        std::fs::create_dir_all(&gleon_dir).unwrap();
        let config_path = gleon_dir.join("gleon.yaml");
        let yaml_content = "required_version: \">=0.1.0\"\nfallback_platform:\n  os: linux\n  arch: x86_64\nscreenshots:\n  - include: \"*.png\"\n    mode: pixel\n    diff: { threshold: 0.01 }";
        std::fs::write(&config_path, yaml_content).unwrap();

        let options = ContextOptions::default();

        // 1. Resolve from config
        let ctx = ResolvedContext::resolve(&options, root_dir, &EmptyEnv).unwrap();
        assert_eq!(ctx.fallback_platform_key.unwrap(), "linux-x86_64");

        // 2. Resolve from env (overrides config)
        let env = MapEnv(std::collections::HashMap::from([(
            "GLEON_FALLBACK_PLATFORM",
            "macos-aarch64",
        )]));
        let ctx_env = ResolvedContext::resolve(&options, root_dir, &env).unwrap();
        assert_eq!(ctx_env.fallback_platform_key.unwrap(), "macos-aarch64");

        // 3. An opaque value in the config names the manifests of the resolved platform. The
        // version is explicit: on a Linux host it is detected otherwise.
        std::fs::write(
            &config_path,
            yaml_content.replace(
                "fallback_platform:\n  os: linux\n  arch: x86_64",
                "fallback_platform: linux-ubuntu26.04-x86_64",
            ),
        )
        .unwrap();
        let linux = ContextOptions {
            os: Some("linux".to_owned()),
            os_version: Some("ubuntu26.04".to_owned()),
            arch: Some("x86_64".to_owned()),
            ..ContextOptions::default()
        };
        let ctx = ResolvedContext::resolve(&linux, root_dir, &EmptyEnv).unwrap();
        assert_eq!(ctx.fallback_platform_key, Some(ctx.platform.key().unwrap()));
    }

    /// In a workspace of golden files the fallback platform, from the config or the environment,
    /// is one an integration's process could run on; in one of manifests any key names its
    /// directory.
    #[test]
    fn test_the_fallback_platform_of_goldens_names_a_host() {
        let dir = tempdir().unwrap();
        let root_dir = dir.path();
        std::fs::create_dir_all(root_dir.join(".gleon")).unwrap();
        let write = |baselines: &str, fallback: &str| {
            std::fs::write(
                root_dir.join(".gleon/gleon.yaml"),
                format!(
                    "required_version: \">=0.1.0\"\nbaselines: {baselines}\n\
                     fallback_platform: {fallback}\n\
                     screenshots:\n  - include: \"**/*.png\"\n    mode: exact\n"
                ),
            )
            .unwrap();
        };
        let options = ContextOptions::default();
        let resolve =
            |env: &dyn crate::env::EnvProvider| ResolvedContext::resolve(&options, root_dir, env);

        write("goldens", "macos-27-aarch64");
        let ctx = resolve(&EmptyEnv).unwrap();
        assert_eq!(ctx.fallback_platform_key.unwrap(), "macos-27-aarch64");
        for fallback in ["macos-aarch64", "macos-27.3-aarch64", "my-custom-env"] {
            write("goldens", fallback);
            let err = resolve(&EmptyEnv).unwrap_err();
            assert!(
                matches!(err, ContextError::Platform(_)),
                "{fallback}: {err}"
            );
        }
        // The environment overrides the config, and is checked like it.
        let env = |value: &'static str| {
            MapEnv(std::collections::HashMap::from([(
                "GLEON_FALLBACK_PLATFORM",
                value,
            )]))
        };
        let ctx = resolve(&env("linux-ubuntu26.04-x64")).unwrap();
        assert_eq!(
            ctx.fallback_platform_key.unwrap(),
            "linux-ubuntu26.04-x86_64"
        );
        write("goldens", "macos-27-aarch64");
        let err = resolve(&env("linux-x86_64")).unwrap_err();
        assert!(
            err.to_string().contains("an OS version is required"),
            "{err}"
        );

        write("manifests", "my-custom-env");
        let ctx = resolve(&EmptyEnv).unwrap();
        assert_eq!(ctx.fallback_platform_key.unwrap(), "my-custom-env");
    }

    #[test]
    fn test_resolved_context_default() {
        let ctx = ResolvedContext::default();
        assert_eq!(ctx.platform.os, "unknown");
        assert_eq!(ctx.platform.arch, None);
        assert_eq!(ctx.platform.renderer, None);
        assert_eq!(ctx.branch, "main");
    }

    #[test]
    fn test_invalid_fallback_platform_error() {
        let temp = tempdir().unwrap();
        let root_dir = temp.path();

        let options = ContextOptions::default();

        // Invalid fallback in env
        let env_invalid = MapEnv(std::collections::HashMap::from([(
            "GLEON_FALLBACK_PLATFORM",
            "INVALID/OS",
        )]));
        let err = ResolvedContext::resolve(&options, root_dir, &env_invalid).unwrap_err();
        assert!(matches!(err, ContextError::Platform(_)));

        // Invalid fallback in config
        let gleon_dir = root_dir.join(".gleon");
        std::fs::create_dir_all(&gleon_dir).unwrap();
        let config_path = gleon_dir.join("invalid_gleon.yaml");
        let invalid_cfg = GleonConfig {
            fallback_platform: Some(crate::platform::PlatformConfig::Opaque(
                "INVALID/OS".to_string(),
            )),
            ..Default::default()
        };
        let yaml_str = serde_yaml::to_string(&invalid_cfg).unwrap();
        std::fs::write(&config_path, yaml_str).unwrap();

        let options_cfg = ContextOptions {
            config_path: Some(config_path),
            ..options
        };
        let err_cfg = ResolvedContext::resolve(&options_cfg, root_dir, &EmptyEnv).unwrap_err();
        assert!(matches!(
            err_cfg,
            ContextError::Config(_) | ContextError::Platform(_)
        ));
    }

    #[test]
    #[cfg(not(miri))]
    fn test_context_resolve_head_commit_sha() {
        fn run_check(predicate: impl Fn(&std::path::Path) -> bool) {
            let cur = std::env::current_dir().unwrap();
            let Some(paths) = crate::paths::find_workspace_root(&cur, None, predicate) else {
                return;
            };
            let ctx =
                ResolvedContext::resolve(&ContextOptions::default(), paths.base_dir(), &EmptyEnv)
                    .unwrap();
            assert!(ctx.commit_sha.is_some());
        }

        run_check(|dir| dir.join(".git").exists());
        run_check(|_| false);
    }
}
