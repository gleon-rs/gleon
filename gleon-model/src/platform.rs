//! Platform identity: the `platform` / `fallback_platform` config values and their storage keys.
//!
//! A platform is an OS, the version of that OS, a CPU architecture, and for the CLI a renderer and
//! labels. The version is part of it because an OS update changes how glyphs are drawn
//! ([`crate::os_version`]): goldens recorded on macOS 26 are another platform's on macOS 27.

use std::{borrow::Cow, collections::BTreeMap, path::Path, sync::LazyLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Operating system of the running process, named like the CLI auto-detection names it (`macos`,
/// `linux`, `windows`).
pub const HOST_OS: &str = std::env::consts::OS;
/// CPU architecture of the running process, named like the CLI auto-detection names it (`aarch64`,
/// `x86_64`).
pub const HOST_ARCH: &str = std::env::consts::ARCH;

/// The version of the running OS as platforms name it (`27`, `ubuntu26.04`, `11`), `None` on an
/// OS gleon names no version of ([`crate::os_version::host`]).
#[must_use]
pub fn host_os_version() -> Option<&'static str> {
    crate::os_version::host().version.as_deref()
}

/// Errors that can occur during platform resolution.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum PlatformError {
    /// A structured override (OS/arch/renderer/labels) was supplied alongside an
    /// opaque platform string, which cannot be merged with it.
    #[error("Cannot apply structured overrides ({0}) to an opaque platform configuration")]
    OpaqueConflict(String),
    /// A platform segment (OS, arch, renderer, or label key/value) contained
    /// disallowed characters or was empty.
    #[error("Invalid character or pattern in platform segment: {0}")]
    InvalidSegment(String),
    /// A `GLEON_PLATFORM`-style key-value string could not be parsed.
    #[error("Failed to parse platform string: {0}")]
    ParseError(String),
    /// An integration's `fallback_platform` names no platform a process could run on, so it
    /// would never match one (an OS or architecture under another name, or no OS).
    #[error("{0}")]
    UnknownHost(String),
    /// Structured fields without an OS name no platform, so they have no key.
    #[error("platform.os is required: a platform is named after its OS")]
    MissingOs,
    /// An integration's `fallback_platform` names no OS version, so it cannot tell the versions
    /// of its OS apart (they draw text differently).
    #[error(
        "an OS version is required: name the platform with it, like this host: `{0}` (or \
         `{{os, os_version, arch}}`)"
    )]
    MissingOsVersion(String),
    /// A label key collided with a reserved key (e.g. `os`, `arch`).
    #[error("Label key '{0}' is reserved — use --{1} flag instead")]
    ReservedLabelKey(String, String),
}

/// The key of a platform ([`PlatformInfo::key`]): the name of its directories.
///
/// It names the directories of the platform's manifests, case reports and failure images:
/// lowercase `[a-z0-9_.-]` segments joined by `+` and `=`, valid as a file name on every OS.
///
/// Only canonical keys exist: the key of a platform ([`PlatformConfig::key`],
/// [`PlatformInfo::key`]) or a string that is exactly one ([`Self::parse`]), so two keys are
/// equal exactly when they name the same directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct PlatformKey(#[schemars(regex(pattern = r"^[a-z0-9_.+=-]+$"))] String);

impl PlatformKey {
    /// `key` if it is a platform key in its canonical form: what [`validate_key`] returns for it
    /// is `key` itself (lowercase, no surrounding spaces).
    ///
    /// # Errors
    /// Returns `PlatformError::InvalidSegment` for anything else.
    pub fn parse(key: &str) -> Result<Self, PlatformError> {
        if validate_key(key)? == key {
            Ok(Self(key.to_owned()))
        } else {
            Err(PlatformError::InvalidSegment(format!(
                "'{key}' is not a canonical platform key (lowercase, no surrounding spaces)"
            )))
        }
    }

    /// The key of the running process's platform ([`PlatformConfig::host`]),
    /// `<os>-<os version>-<arch>` (`macos-27-aarch64`, `linux-ubuntu26.04-x86_64`,
    /// `windows-11-x86_64`), `<os>-<arch>` on an OS gleon names no version of: the directory of
    /// its manifests, case reports and failure images.
    ///
    /// # Panics
    /// Never: the OS and architecture names of the standard library are valid segments, and so
    /// is the OS version ([`crate::os_version`]).
    #[must_use]
    pub fn host() -> &'static Self {
        static HOST: LazyLock<PlatformKey> = LazyLock::new(|| {
            #[expect(
                clippy::expect_used,
                reason = "OS and architecture names of the standard library are [a-z0-9_] words, \
                          and the OS version is a segment"
            )]
            PlatformConfig::host()
                .key()
                .expect("the host platform has a key")
        });
        &HOST
    }

    /// The key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The OS this key names, as far as a key tells it: its first segment (`macos` of
    /// `macos-27-aarch64`), or the value of `os=` (`ios-sim` of `os=ios-sim+arch=arm`). An opaque
    /// key's first segment is its OS only by convention.
    #[must_use]
    pub fn os(&self) -> &str {
        self.0.strip_prefix("os=").map_or_else(
            || self.0.split(['-', '+']).next().unwrap_or_default(),
            |rest| rest.split('+').next().unwrap_or_default(),
        )
    }
}

impl std::fmt::Display for PlatformKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<Path> for PlatformKey {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl std::borrow::Borrow<str> for PlatformKey {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for PlatformKey {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for PlatformKey {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl<'de> Deserialize<'de> for PlatformKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let key = Cow::<'de, str>::deserialize(deserializer)?;
        Self::parse(&key).map_err(serde::de::Error::custom)
    }
}

/// Resolved platform identity, used for baseline isolation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlatformInfo {
    /// Operating system (e.g. "macos", "linux", "windows").
    pub os: String,
    /// Version of the OS (e.g. "27", "ubuntu26.04", "11"; see [`crate::os_version`]).
    pub os_version: Option<String>,
    /// CPU architecture (e.g. "aarch64", "`x86_64`").
    pub arch: Option<String>,
    /// Optional renderer identifier (e.g. "flutter-3.22", "chrome-126").
    pub renderer: Option<String>,
    /// Arbitrary key-value labels for additional isolation axes.
    /// Sorted alphabetically by key (`BTreeMap` guarantees this).
    pub labels: BTreeMap<String, String>,
}

/// A parsed representation of structured platform fields.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, Default, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlatformFields {
    /// Operating system override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^[A-Za-z0-9_.-]+$"))]
    pub os: Option<String>,
    /// OS version override (`27` for macOS 27, `ubuntu26.04`, `11` for Windows 11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^[A-Za-z0-9_.-]+$"))]
    pub os_version: Option<String>,
    /// CPU architecture override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^[A-Za-z0-9_.-]+$"))]
    pub arch: Option<String>,
    /// Renderer identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^[A-Za-z0-9_.-]+$"))]
    pub renderer: Option<String>,
    /// Arbitrary key-value label overrides.
    // Names and values are segments of the key, like the other fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend(
        "propertyNames" = { "pattern": r"^[A-Za-z0-9_.-]+$" },
        "additionalProperties" = { "type": "string", "pattern": r"^[A-Za-z0-9_.-]+$" }
    ))]
    pub labels: Option<BTreeMap<String, String>>,
}

/// User- or config-supplied platform configuration, either an opaque string or
/// structured fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformConfig {
    /// Opaque string — validated and normalized (lowercased) for the storage key.
    Opaque(String),
    /// Structured fields — resolved dynamically.
    Structured(PlatformFields),
}

impl PlatformConfig {
    /// The auto-detected platform of the running process (OS, OS version and architecture),
    /// exactly what the CLI resolves when no flag, environment variable or config value overrides
    /// it.
    #[must_use]
    pub fn host() -> Self {
        Self::Structured(PlatformFields {
            os: Some(HOST_OS.to_owned()),
            os_version: host_os_version().map(str::to_owned),
            arch: Some(HOST_ARCH.to_owned()),
            renderer: None,
            labels: None,
        })
    }

    /// Whether this platform (the `fallback_platform` of an integration's workspace) is the
    /// running process's: the same OS and OS version, and the same architecture if it names one.
    /// Renderer and labels are not compared; an opaque value is read like `os-version-arch`.
    ///
    /// # Errors
    /// Returns [`PlatformError`] if the value names no OS or no OS version, an OS or
    /// architecture under a name no process reports ([`KNOWN_OS`], [`KNOWN_ARCH`], or an alias of
    /// them, [`OS_ALIASES`], [`ARCH_ALIASES`]; e.g. `macos-27-armv9` for `macos-27-aarch64`), or
    /// an OS version no process on its OS reports (`macos-27.3-aarch64`): such a value would
    /// silently never match, or match every version of its OS.
    pub fn matches_host(&self) -> Result<bool, PlatformError> {
        self.matches(HOST_OS, host_os_version(), HOST_ARCH)
    }

    /// [`Self::matches_host`] for the process that ran on `platform` (the platform of an
    /// integration's case report, [`Self::host`] there); `false` when `platform` names no OS.
    ///
    /// # Errors
    /// Returns [`PlatformError`] like [`Self::matches_host`], or if `platform` cannot be read.
    pub fn matches_platform(&self, platform: &Self) -> Result<bool, PlatformError> {
        let fields = platform.fields()?;
        // Read the way its key reads them: trimmed, lowercase, aliases as the names they stand
        // for (`Ubuntu26.04`, `arm64`); a value no key could hold names nothing.
        let read = |value: Option<&str>| {
            value
                .and_then(|value| validate_segment(value).ok())
                .map(Cow::into_owned)
        };
        let os = read(fields.os.as_deref()).map(|os| canonical_os(&os).into_owned());
        let os_version = read(fields.os_version.as_deref());
        let arch = read(fields.arch.as_deref()).map(|arch| canonical_arch(&arch).into_owned());
        os.map_or(Ok(false), |os| {
            self.matches(
                &os,
                os_version.as_deref(),
                arch.as_deref().unwrap_or_default(),
            )
        })
    }

    /// Checks that this platform names an OS with its version, and an architecture if any, the
    /// way a process reports them (aliases read as them): what integrations require of a
    /// `fallback_platform`, whatever the host is.
    ///
    /// # Errors
    /// Returns [`PlatformError`] like [`Self::matches_host`] does.
    pub fn validate_host_names(&self) -> Result<(), PlatformError> {
        self.host_names().map(drop)
    }

    fn matches(
        &self,
        os: &str,
        os_version: Option<&str>,
        arch: &str,
    ) -> Result<bool, PlatformError> {
        let (own_os, own_version, own_arch) = self.host_names()?;
        Ok(own_os == os
            && Some(own_version.as_str()) == os_version
            && own_arch.is_none_or(|own| own == arch))
    }

    /// The OS, its version and the architecture (if any) this platform names, under the names a
    /// process reports.
    fn host_names(&self) -> Result<(String, String, Option<String>), PlatformError> {
        let fields = self.fields()?;
        let os = known_name(fields.os.as_deref(), &OS_NAMES)?
            .ok_or_else(|| PlatformError::UnknownHost("an OS is required".to_owned()))?;
        let version = fields
            .os_version
            .as_deref()
            .ok_or_else(|| PlatformError::MissingOsVersion(PlatformKey::host().to_string()))
            .and_then(validate_segment)?;
        reportable_version(&os, &version)?;
        let arch = known_name(fields.arch.as_deref(), &ARCH_NAMES)?;
        Ok((
            os.into_owned(),
            version.into_owned(),
            arch.map(Cow::into_owned),
        ))
    }

    /// The fields of this platform; an opaque value is read as `key=value` pairs.
    fn fields(&self) -> Result<Cow<'_, PlatformFields>, PlatformError> {
        match self {
            Self::Opaque(key) => PlatformFields::parse_key_value(key)
                .map(Cow::Owned)
                .map_err(PlatformError::ParseError),
            Self::Structured(fields) => Ok(Cow::Borrowed(fields)),
        }
    }

    /// The key of this platform ([`PlatformInfo::key`]); an opaque value is its own key.
    ///
    /// # Errors
    /// Returns [`PlatformError::MissingOs`] for structured fields without an OS, or another
    /// [`PlatformError`] if invalid characters are present in fields.
    pub fn key(&self) -> Result<PlatformKey, PlatformError> {
        match self {
            Self::Opaque(s) => validate_segment(s).map(|key| PlatformKey(key.into_owned())),
            Self::Structured(fields) => {
                let info = PlatformInfo {
                    os: fields.os.clone().ok_or(PlatformError::MissingOs)?,
                    os_version: fields.os_version.clone(),
                    arch: fields.arch.clone(),
                    renderer: fields.renderer.clone(),
                    labels: fields.labels.clone().unwrap_or_default(),
                };
                info.key()
            }
        }
    }

    /// Checks every given field ([`validate_segment`]) without requiring an OS: the `platform`
    /// of a config overrides fields of the detected platform and may leave the OS to it.
    ///
    /// # Errors
    /// Returns `PlatformError::InvalidSegment` for the first invalid field.
    pub fn validate(&self) -> Result<(), PlatformError> {
        match self {
            Self::Opaque(s) => validate_segment(s).map(drop),
            Self::Structured(fields) => fields
                .os
                .iter()
                .chain(&fields.os_version)
                .chain(&fields.arch)
                .chain(&fields.renderer)
                .chain(
                    fields
                        .labels
                        .iter()
                        .flatten()
                        .flat_map(<[&String; 2]>::from),
                )
                .try_for_each(|segment| validate_segment(segment).map(drop)),
        }
    }
}

impl Serialize for PlatformConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Opaque(s) => serializer.serialize_str(s),
            Self::Structured(fields) => fields.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PlatformConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PlatformConfig;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string or a map representing structured platform config")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                validate_segment(v)
                    .map(|c| PlatformConfig::Opaque(canonical_opaque(&c).into_owned()))
                    .map_err(E::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&v)
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut fields =
                    PlatformFields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                // Normalized when read, like the keys: `{os: darwin, arch: arm64}` is
                // `macos-aarch64` wherever it is compared or printed.
                if let Some(os) = &fields.os {
                    fields.os = Some(canonical_os(os).into_owned());
                }
                if let Some(arch) = &fields.arch {
                    fields.arch = Some(canonical_arch(arch).into_owned());
                }
                Ok(PlatformConfig::Structured(fields))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

// Schema twin of `PlatformConfig`'s hand-written serde representation.
/// A platform: an opaque key, or structured fields.
///
/// Its key names its directories (manifests, case reports, failure images):
/// `<os>-<os_version>-<arch>` (`macos-27-aarch64`), `<os>-<arch>` without an OS version, `<os>`
/// alone; or `os=<os>+os_version=<os_version>+arch=<arch>` (the parts it has) when one contains
/// `-` (`os=ios-sim+arch=arm`) or when it names an OS version but no architecture
/// (`os=macos+os_version=27`); then `+<renderer>`, then `+<key>=<value>` per label, sorted by
/// key; all lowercase. An opaque value is its own key, so `macos-27-aarch64` names the same
/// platform as `{os: macos, os_version: "27", arch: aarch64}`.
#[derive(schemars::JsonSchema)]
#[serde(untagged)]
#[expect(
    dead_code,
    reason = "only describes the JSON shape for the schema generator"
)]
enum PlatformConfigSchema {
    /// Opaque `[a-z0-9_.-]` platform key.
    Opaque(#[schemars(regex(pattern = r"^[A-Za-z0-9_.-]+$"))] String),
    /// Structured platform fields.
    Structured(PlatformFields),
}

impl schemars::JsonSchema for PlatformConfig {
    fn schema_name() -> Cow<'static, str> {
        "PlatformConfig".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        PlatformConfigSchema::json_schema(generator)
    }
}

impl PlatformFields {
    /// Parses a key-value comma-separated string (`os=macos,os_version=27,arch=aarch64`) or a
    /// short one: `os-os_version-arch` (`macos-27-aarch64`), `os-arch` (`macos-aarch64`) or `os`.
    ///
    /// # Errors
    /// Returns a descriptive `String` error if a `key=value` segment is malformed
    /// (missing `=`, empty value), or if a hyphen-separated string is ambiguous (more than three
    /// segments).
    pub fn parse_key_value(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if s.is_empty() {
            return Ok(Self::default());
        }

        let mut fields = Self::default();
        if s.contains('=') {
            for part in s.split(',') {
                let (key, val) = part
                    .split_once('=')
                    .ok_or_else(|| format!("invalid format: no '=' found in '{part}'"))?;
                let key = key.trim();
                let val = val.trim();

                if val.is_empty() {
                    return Err(format!("Empty value for key '{key}'"));
                }

                match key {
                    "os" | "platform" => fields.os = Some(canonical_os(val).into_owned()),
                    "os_version" => fields.os_version = Some(val.to_string()),
                    "arch" | "architecture" => {
                        fields.arch = Some(canonical_arch(val).into_owned());
                    }
                    "renderer" => fields.renderer = Some(val.to_string()),
                    _ => {
                        let labels = fields.labels.get_or_insert_with(BTreeMap::new);
                        labels.insert(key.to_string(), val.to_string());
                    }
                }
            }
        } else {
            match *s.split('-').collect::<Vec<_>>() {
                [os] => fields.os = Some(canonical_os(os).into_owned()),
                [os, arch] => {
                    let (os, arch) =
                        known_pair(os, arch).unwrap_or((Cow::Borrowed(os), Cow::Borrowed(arch)));
                    fields.os = Some(os.into_owned());
                    fields.arch = Some(arch.into_owned());
                }
                [os, version, arch] => {
                    let (os, arch) =
                        known_pair(os, arch).unwrap_or((Cow::Borrowed(os), Cow::Borrowed(arch)));
                    fields.os = Some(os.into_owned());
                    fields.os_version = Some(version.to_owned());
                    fields.arch = Some(arch.into_owned());
                }
                _ => {
                    return Err(format!(
                        "invalid format: ambiguous platform string '{s}'. Use 'key=value' comma-separated format for complex platforms"
                    ));
                }
            }
        }

        Ok(fields)
    }
}

/// The OS names a process reports (`std::env::consts::OS`) on the platforms integrations run
/// their tests on.
pub const KNOWN_OS: &[&str] = &["linux", "macos", "windows", "android", "ios", "fuchsia"];

/// The architecture names a process reports (`std::env::consts::ARCH`) on those platforms.
pub const KNOWN_ARCH: &[&str] = &["x86_64", "aarch64", "x86", "arm"];

/// Other names of the operating systems of [`KNOWN_OS`], read as them wherever a platform is
/// parsed (configs, flags, `GLEON_PLATFORM`): `darwin` is `macos`.
pub const OS_ALIASES: &[(&str, &str)] = &[("darwin", "macos"), ("osx", "macos")];

/// Other names of the architectures of [`KNOWN_ARCH`], read as them wherever a platform is
/// parsed: the names of Dart's `Abi` and of the Flutter package's release assets (`arm64`,
/// `x64`), and `amd64`.
pub const ARCH_ALIASES: &[(&str, &str)] =
    &[("arm64", "aarch64"), ("x64", "x86_64"), ("amd64", "x86_64")];

/// `name` under its canonical name when it is an alias of `aliases` (ASCII case-insensitively),
/// else as it is.
fn canonical<'a>(name: &'a str, aliases: &[(&str, &'static str)]) -> Cow<'a, str> {
    Cow::Borrowed(
        aliases
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
            .map_or(name, |&(_, canonical)| canonical),
    )
}

/// The canonical OS name of `name` ([`OS_ALIASES`]).
#[must_use]
pub fn canonical_os(name: &str) -> Cow<'_, str> {
    canonical(name, OS_ALIASES)
}

/// The canonical architecture name of `name` ([`ARCH_ALIASES`]).
#[must_use]
pub fn canonical_arch(name: &str) -> Cow<'_, str> {
    canonical(name, ARCH_ALIASES)
}

/// An opaque platform value with its names canonical.
///
/// `<os>-<os_version>-<arch>` and `<os>-<arch>` when the OS and architecture are names a process
/// reports, under some alias ([`KNOWN_OS`], [`KNOWN_ARCH`], [`OS_ALIASES`], [`ARCH_ALIASES`];
/// the OS version as it is), and an OS alone (`darwin` is `macos`, as `GLEON_PLATFORM=darwin`
/// reads); any other value as it is (a custom key keeps its spelling: `custom-arm64` still names
/// its directories).
#[must_use]
pub fn canonical_opaque(value: &str) -> Cow<'_, str> {
    let normalized = match *value.split('-').collect::<Vec<_>>() {
        [os] => return canonical_os(os),
        [os, arch] => known_pair(os, arch).map(|(os, arch)| format!("{os}-{arch}")),
        [os, version, arch] => {
            known_pair(os, arch).map(|(os, arch)| format!("{os}-{version}-{arch}"))
        }
        _ => None,
    };
    match normalized {
        Some(normalized) if normalized != value => Cow::Owned(normalized),
        _ => Cow::Borrowed(value),
    }
}

/// `os` and `arch` of an `<os>-<arch>` value under their canonical names ([`canonical_os`],
/// [`canonical_arch`]) when both are names a process reports ([`KNOWN_OS`], [`KNOWN_ARCH`], ASCII
/// case-insensitively); `None` for a custom value, whose names are not aliases of them.
fn known_pair<'a>(os: &'a str, arch: &'a str) -> Option<(Cow<'a, str>, Cow<'a, str>)> {
    let (os, arch) = (canonical_os(os), canonical_arch(arch));
    let is_known = |name: &str, known: &[&str]| known.iter().any(|k| k.eq_ignore_ascii_case(name));
    (is_known(&os, KNOWN_OS) && is_known(&arch, KNOWN_ARCH)).then_some((os, arch))
}

/// The names of one dimension of a platform: what messages call it, the names a process reports
/// and their aliases.
struct Names {
    what: &'static str,
    known: &'static [&'static str],
    aliases: &'static [(&'static str, &'static str)],
}

/// The names of operating systems.
const OS_NAMES: Names = Names {
    what: "OS",
    known: KNOWN_OS,
    aliases: OS_ALIASES,
};

/// The names of architectures.
const ARCH_NAMES: Names = Names {
    what: "architecture",
    known: KNOWN_ARCH,
    aliases: ARCH_ALIASES,
};

/// `name` normalized ([`validate_segment`]) and canonical if it is one of `names` or an alias of
/// one, `None` if absent.
fn known_name<'a>(
    name: Option<&'a str>,
    names: &Names,
) -> Result<Option<Cow<'a, str>>, PlatformError> {
    let Some(name) = name else {
        return Ok(None);
    };
    // Read as the canonical name even when built in code (a flag, a test), not only when parsed.
    let clean = match validate_segment(name)? {
        Cow::Borrowed(valid) => canonical(valid, names.aliases),
        Cow::Owned(valid) => Cow::Owned(canonical(&valid, names.aliases).into_owned()),
    };
    if names.known.contains(&clean.as_ref()) {
        Ok(Some(clean))
    } else {
        let aliases: Vec<_> = names.aliases.iter().map(|(alias, _)| *alias).collect();
        Err(PlatformError::UnknownHost(format!(
            "{} '{name}' is not a name a process reports; use one of {} (also read as them: {})",
            names.what,
            names.known.join(", "),
            aliases.join(", ")
        )))
    }
}

/// Checks that a process on `os` could report `version` as its OS version
/// ([`crate::os_version`]): the major version on macOS (`27`), `10` or `11` on Windows, the
/// distribution and its release on Linux (`ubuntu26.04`; two components of the release at most,
/// as detection cuts them), never with `-`; or the version this host reports. Another version,
/// like `27.3`, `ubuntu26.04.1` or `ubuntu-26.04`, would silently never match.
fn reportable_version(os: &str, version: &str) -> Result<(), PlatformError> {
    if os == HOST_OS && host_os_version() == Some(version) {
        return Ok(());
    }
    let unknown = version == crate::os_version::UNKNOWN;
    let (reportable, form) = match os {
        "macos" => (
            unknown || version.bytes().all(|b| b.is_ascii_digit()),
            "macOS names its major version (`27`)",
        ),
        "windows" => (
            matches!(version, "10" | "11"),
            "Windows names its release family (`10`, `11`)",
        ),
        "linux" => {
            // The release ends the version: `26.04` of `ubuntu26.04`, never `26.04.1`.
            let release_dots = version
                .bytes()
                .rev()
                .take_while(|b| b.is_ascii_digit() || *b == b'.')
                .filter(|b| *b == b'.')
                .count();
            // The distribution: an `ID` holds a letter (`4mlinux` too), `26.04` alone names none.
            (
                version.bytes().any(|b| b.is_ascii_lowercase()) && release_dots <= 1,
                "Linux names its distribution and its release, two components at most \
                 (`ubuntu26.04`)",
            )
        }
        _ => (true, "an OS version is one segment"),
    };
    if reportable && !version.contains('-') && !version.ends_with('.') {
        return Ok(());
    }
    let like_host = if os == HOST_OS {
        format!(", like this host: `{}`", PlatformKey::host())
    } else {
        String::new()
    };
    Err(PlatformError::UnknownHost(format!(
        "OS version '{version}' of {os} is not one a process reports: {form}, without `-`\
         {like_host}"
    )))
}

/// Whether `c` may appear in a platform key ([`PlatformInfo::key`]): a segment character
/// (`[a-z0-9_.-]`) or one of its separators `+` and `=`.
#[must_use]
const fn is_key_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-' | '+' | '=')
}

/// Validates a platform key (the name of a manifests directory, or one given to a library
/// call), trimmed and lowercased.
///
/// It is made of `[a-z0-9_.+=-]` characters only: components joined by `+`, each a valid segment
/// or one `name=value` pair of them (see [`validate_segment`]: no empty part, no `.`/`..`, no
/// Windows device name, no trailing `.`), as [`PlatformInfo::key`] writes them.
///
/// # Errors
/// Returns `PlatformError::InvalidSegment` if the key is empty, contains other characters, has a
/// part that is not a valid segment, or a component with more than one `=`.
pub fn validate_key(s: &str) -> Result<Cow<'_, str>, PlatformError> {
    let trimmed = s.trim();
    let lowered = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    };
    let is_valid = lowered.chars().all(is_key_char)
        && lowered.split('+').all(|component| {
            component.matches('=').count() <= 1
                && component
                    .split('=')
                    .all(|part| !part.is_empty() && is_portable_segment(part))
        });
    if !is_valid {
        return Err(PlatformError::InvalidSegment(format!(
            "'{s}' is not a platform key: use [a-z0-9_.-] segments joined by '+', each at most \
             one name=value pair"
        )));
    }
    Ok(lowered)
}

/// The names Windows reserves for devices: a file or directory named like one (also with an
/// extension, `nul.txt`) opens the device instead.
const WINDOWS_DEVICE_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com0", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
    "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Whether the lowercase, non-empty `segment` names one directory on every file system: not `.`
/// or `..`, not a Windows device name (with or without extension), not ending in `.` (Windows
/// strips trailing dots, so `linux.` would be `linux` there).
fn is_portable_segment(segment: &str) -> bool {
    let stem = segment.split_once('.').map_or(segment, |(stem, _)| stem);
    !segment.ends_with('.') && !WINDOWS_DEVICE_NAMES.contains(&stem)
}

/// Validates that a user-provided segment contains only allowed characters.
/// Returns Ok(lowercased) or descriptive error.
///
/// # Errors
/// Returns `PlatformError::InvalidSegment` if the trimmed segment is empty, is
/// exactly `.` or `..`, is a Windows device name (`con`, `nul.txt`, `com1`, ...), ends in `.`, or
/// contains characters outside `[a-z0-9_.-]`.
pub fn validate_segment(s: &str) -> Result<Cow<'_, str>, PlatformError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::InvalidSegment(
            "Segment cannot be empty".into(),
        ));
    }

    // Only ASCII case-folding is applied: the charset check below rejects any non-ASCII
    // character regardless, so Unicode-aware lowercasing would only spend extra work
    // producing a string that's still invalid.
    let lowered = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    };

    if lowered.as_ref() == "." || lowered.as_ref() == ".." {
        return Err(PlatformError::InvalidSegment(
            "Segment cannot be '.' or '..' to avoid directory traversal".into(),
        ));
    }
    if !is_portable_segment(&lowered) {
        return Err(PlatformError::InvalidSegment(format!(
            "'{s}' is a Windows device name or ends in '.', which names no directory there"
        )));
    }
    if lowered
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        Ok(lowered)
    } else {
        let bad_chars: String = s
            .chars()
            .filter(|c| !c.is_ascii_alphanumeric() && *c != '-' && *c != '_' && *c != '.')
            .collect();
        Err(PlatformError::InvalidSegment(format!(
            "'{s}' contains invalid characters: '{bad_chars}'. Use [a-z0-9_.-] only"
        )))
    }
}

impl PlatformInfo {
    /// The key of this platform, which names its manifests directory, made of `[a-z0-9_.-]`
    /// segments and the separators `+` and `=` (valid file names on every OS):
    /// - `<os>-<os_version>-<arch>` (`macos-27-aarch64`, the key of an integration's process),
    ///   `<os>-<arch>` without an OS version, or `<os>` alone;
    /// - `os=<os>+os_version=<os_version>+arch=<arch>`, with the parts it has, when one contains
    ///   `-` (`os=ios-sim+arch=arm`) or when it names an OS version but no architecture
    ///   (`os=macos+os_version=27`, never `macos-27`, which is `{os: macos, arch: "27"}`), so no
    ///   two platforms share a key;
    /// - then `+<renderer>` and `+<key>=<value>` per label, sorted by key.
    ///
    /// An opaque platform's key is its value, so `macos-27-aarch64` names the same platform as
    /// `{os: macos, os_version: "27", arch: aarch64}` (and `custom-env` as
    /// `{os: custom, arch: env}`).
    ///
    /// # Errors
    /// Returns `PlatformError::InvalidSegment` if the OS, architecture, renderer,
    /// or any label key/value fails segment validation (see [`validate_segment`]).
    pub fn key(&self) -> Result<PlatformKey, PlatformError> {
        use std::fmt::Write as _;

        let invalid = |what: &str, value: &str, e: PlatformError| {
            PlatformError::InvalidSegment(format!("{what} '{value}' is invalid: {e}"))
        };
        let os = validate_segment(&self.os).map_err(|e| invalid("OS", &self.os, e))?;
        let version = self
            .os_version
            .as_deref()
            .map(|version| validate_segment(version).map_err(|e| invalid("OS version", version, e)))
            .transpose()?;
        let arch = self
            .arch
            .as_deref()
            .map(|arch| validate_segment(arch).map_err(|e| invalid("Architecture", arch, e)))
            .transpose()?;
        let has_hyphen = [Some(&os), version.as_ref(), arch.as_ref()]
            .into_iter()
            .flatten()
            .any(|segment| segment.contains('-'));
        let mut key = String::new();
        match (version, arch) {
            (None, None) => key.push_str(&os),
            (None, Some(arch)) if !has_hyphen => {
                let _infallible = write!(key, "{os}-{arch}");
            }
            (Some(version), Some(arch)) if !has_hyphen => {
                let _infallible = write!(key, "{os}-{version}-{arch}");
            }
            (version, arch) => {
                let _infallible = write!(key, "os={os}");
                if let Some(version) = version {
                    let _infallible = write!(key, "+os_version={version}");
                }
                if let Some(arch) = arch {
                    let _infallible = write!(key, "+arch={arch}");
                }
            }
        }
        if let Some(renderer) = &self.renderer {
            let renderer =
                validate_segment(renderer).map_err(|e| invalid("Renderer", renderer, e))?;
            let _infallible = write!(key, "+{renderer}");
        }
        for (k, v) in &self.labels {
            let label = validate_segment(k).map_err(|e| invalid("Label key", k, e))?;
            let value = validate_segment(v).map_err(|e| invalid("Label value", v, e))?;
            let _infallible = write!(key, "+{label}={value}");
        }
        // Valid segments joined by `+` and `=` (`os=...` only around valid ones): canonical.
        debug_assert!(validate_key(&key).is_ok_and(|valid| valid == key.as_str()));
        Ok(PlatformKey(key))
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
    use super::*;

    #[test]
    fn test_key() {
        let info = PlatformInfo {
            os: "MacOS".to_string(),
            os_version: None,
            arch: Some("aarch64".to_string()),
            renderer: None,
            labels: BTreeMap::new(),
        };
        assert_eq!(info.key().unwrap(), "macos-aarch64");

        let mut labels = BTreeMap::new();
        labels.insert("theme".to_string(), "dark".to_string());
        labels.insert("locale".to_string(), "en_US".to_string());

        let info_rich = PlatformInfo {
            os: "linux".to_string(),
            os_version: None,
            arch: Some("x86_64".to_string()),
            renderer: Some("flutter-3.22".to_string()),
            labels,
        };
        // Labels are sorted alphabetically: locale, theme
        assert_eq!(
            info_rich.key().unwrap(),
            "linux-x86_64+flutter-3.22+locale=en_us+theme=dark"
        );
        let versioned = PlatformInfo {
            os_version: Some("Ubuntu26.04".to_string()),
            ..info_rich
        };
        assert_eq!(
            versioned.key().unwrap(),
            "linux-ubuntu26.04-x86_64+flutter-3.22+locale=en_us+theme=dark"
        );
    }

    /// A platform any process could be, this one or not, passes; a name no process reports
    /// fails like `matches_host` does, without being compared with the host.
    #[test]
    fn test_validate_host_names_does_not_need_the_host() {
        let opaque = |value: &str| PlatformConfig::Opaque(value.to_owned());
        let other = if HOST_OS == "linux" {
            "windows-11-x64"
        } else {
            "linux-ubuntu26.04-x64"
        };
        assert_eq!(opaque(other).matches_host(), Ok(false));
        assert_eq!(opaque(other).validate_host_names(), Ok(()));
        let darwin = PlatformConfig::Structured(PlatformFields {
            os: Some("darwin".to_owned()),
            os_version: Some("27".to_owned()),
            ..PlatformFields::default()
        });
        assert_eq!(darwin.validate_host_names(), Ok(()));
        // Versions a process on its OS could report, whatever this host is.
        for valid in [
            "macos-26-x86_64",
            "macos-unknown-aarch64",
            "windows-10-x86",
            "linux-debian13-aarch64",
            "linux-arch-x86_64",
            "linux-opensuse_leap15.6-x86_64",
            "linux-4mlinux46.0-x86_64",
            "fuchsia-1-x86_64",
        ] {
            assert_eq!(opaque(valid).validate_host_names(), Ok(()), "{valid}");
        }
        for invalid in [
            "beos-1-aarch64",
            "my-custom-env",
            "macos-27-armv9",
            // Every version of an OS draws text its own way: a platform names its version.
            "macos-aarch64",
            "darwin",
            // As its OS reports it.
            "macos-27.3-aarch64",
            "windows-2025-x86_64",
            "linux-26.04-x86_64",
            "linux-ubuntu26.04.1-x86_64",
        ] {
            assert!(opaque(invalid).validate_host_names().is_err(), "{invalid}");
        }
    }

    /// `macos-arm64`, `linux-x64` and `darwin` (the names of Dart's `Abi` and of release assets)
    /// are read as the names a process reports, wherever a platform is parsed; custom keys stay.
    #[test]
    fn test_aliases_are_canonical_when_parsed() {
        let opaque = |yaml: &str| serde_yaml::from_str::<PlatformConfig>(yaml).unwrap();
        assert_eq!(
            opaque("macos-arm64"),
            PlatformConfig::Opaque("macos-aarch64".to_owned())
        );
        assert_eq!(
            opaque("Darwin-X64"),
            PlatformConfig::Opaque("macos-x86_64".to_owned())
        );
        assert_eq!(
            opaque("linux-amd64"),
            PlatformConfig::Opaque("linux-x86_64".to_owned())
        );
        // The OS version between them stays as it is.
        assert_eq!(
            opaque("Darwin-27-ARM64"),
            PlatformConfig::Opaque("macos-27-aarch64".to_owned())
        );
        assert_eq!(
            opaque("linux-ubuntu26.04-amd64"),
            PlatformConfig::Opaque("linux-ubuntu26.04-x86_64".to_owned())
        );
        // Aliases are names of platforms a process reports: a custom key keeps its spelling, so
        // it still names the directories it named.
        for custom in [
            "custom-env",
            "fuchsia-x86_64",
            "macos",
            "custom-arm64",
            "beos-x64",
            "darwin-custom",
            "beos-1-x64",
            "my-custom-env",
        ] {
            assert_eq!(
                opaque(custom),
                PlatformConfig::Opaque(custom.to_owned()),
                "{custom}"
            );
        }
        // An OS alone is read like `GLEON_PLATFORM=darwin` and `{os: darwin}`.
        for alias in ["darwin", "OSX"] {
            assert_eq!(
                opaque(alias),
                PlatformConfig::Opaque("macos".to_owned()),
                "{alias}"
            );
        }
        assert_eq!(canonical_opaque("my-custom-env"), "my-custom-env");
        assert_eq!(canonical_opaque("linux-x64"), "linux-x86_64");
        assert_eq!(canonical_opaque("custom-arm64"), "custom-arm64");
        assert_eq!(canonical_opaque("windows-11-x64"), "windows-11-x86_64");
        assert_eq!(canonical_opaque("a-b-c-d"), "a-b-c-d");
        // `GLEON_PLATFORM` reads it like the config does.
        let fields = PlatformFields::parse_key_value("custom-arm64").unwrap();
        assert_eq!(
            (fields.os.as_deref(), fields.arch.as_deref()),
            (Some("custom"), Some("arm64"))
        );
        let fields = PlatformFields::parse_key_value("Darwin-ARM64").unwrap();
        assert_eq!(
            (fields.os.as_deref(), fields.arch.as_deref()),
            (Some("macos"), Some("aarch64"))
        );
        assert_eq!(
            opaque("{os: darwin, arch: arm64, renderer: skia}"),
            PlatformConfig::Structured(PlatformFields {
                os: Some("macos".to_owned()),
                os_version: None,
                arch: Some("aarch64".to_owned()),
                renderer: Some("skia".to_owned()),
                labels: None,
            })
        );
        let fields = PlatformFields::parse_key_value("os=darwin,arch=x64").unwrap();
        assert_eq!(
            (fields.os.as_deref(), fields.arch.as_deref()),
            (Some("macos"), Some("x86_64"))
        );
        let fields = PlatformFields::parse_key_value("windows-x64").unwrap();
        assert_eq!(
            (fields.os.as_deref(), fields.arch.as_deref()),
            (Some("windows"), Some("x86_64"))
        );
        assert_eq!(canonical_os("Linux"), "Linux");
        assert_eq!(canonical_arch("ARM64"), "aarch64");
        // The error of an unknown name says which names are read.
        let err = PlatformConfig::Opaque("macos-27-armv9".to_owned())
            .matches_host()
            .unwrap_err()
            .to_string();
        assert!(err.contains("arm64, x64, amd64"), "{err}");
    }

    #[test]
    fn test_parse_key_value() {
        let fields = PlatformFields::parse_key_value(
            "platform=macos,arch=aarch64,renderer=flutter,theme=dark",
        )
        .unwrap();
        assert_eq!(fields.os.as_deref(), Some("macos"));
        assert_eq!(fields.arch.as_deref(), Some("aarch64"));
        assert_eq!(fields.renderer.as_deref(), Some("flutter"));
        assert_eq!(
            fields
                .labels
                .as_ref()
                .unwrap()
                .get("theme")
                .map(String::as_str),
            Some("dark")
        );

        let fields_simple = PlatformFields::parse_key_value("macos-aarch64").unwrap();
        assert_eq!(fields_simple.os.as_deref(), Some("macos"));
        assert_eq!(fields_simple.os_version, None);
        assert_eq!(fields_simple.arch.as_deref(), Some("aarch64"));

        // Three segments are the OS, its version and the architecture.
        for value in [
            "macos-27-aarch64",
            "darwin-27-arm64",
            "os=darwin,os_version=27,arch=arm64",
        ] {
            let fields = PlatformFields::parse_key_value(value).unwrap();
            assert_eq!(
                (
                    fields.os.as_deref(),
                    fields.os_version.as_deref(),
                    fields.arch.as_deref()
                ),
                (Some("macos"), Some("27"), Some("aarch64")),
                "{value}"
            );
            assert_eq!(fields.labels, None, "{value}: os_version is no label");
        }

        assert!(PlatformFields::parse_key_value("os=macos,arch=").is_err());
        assert!(PlatformFields::parse_key_value("macos-27-aarch64-extra").is_err());
    }

    #[test]
    fn test_deserialize_platform_config() {
        let yaml_simple = "\"macos-aarch64\"";
        let config: PlatformConfig = serde_yaml::from_str(yaml_simple).unwrap();
        assert_eq!(config, PlatformConfig::Opaque("macos-aarch64".to_string()));

        let yaml_struct = "
os: linux
arch: x86_64
renderer: chrome
labels:
  theme: dark
";
        let config_struct: PlatformConfig = serde_yaml::from_str(yaml_struct).unwrap();
        assert_eq!(
            config_struct,
            PlatformConfig::Structured(PlatformFields {
                os: Some("linux".to_string()),
                os_version: None,
                arch: Some("x86_64".to_string()),
                renderer: Some("chrome".to_string()),
                labels: {
                    let mut map = BTreeMap::new();
                    map.insert("theme".to_string(), "dark".to_string());
                    Some(map)
                }
            })
        );
    }

    #[test]
    fn test_platform_config_deserialization_from_value() {
        use serde::Deserialize;
        let val = serde_json::Value::String("custom-opaque".to_string());
        let config = PlatformConfig::deserialize(val).unwrap();
        assert_eq!(config, PlatformConfig::Opaque("custom-opaque".to_string()));
    }

    #[test]
    fn test_platform_config_expecting() {
        use serde::Deserialize;
        let val = serde_json::Value::Number(42.into());
        let err = PlatformConfig::deserialize(val).unwrap_err();
        assert!(
            err.to_string()
                .contains("a string or a map representing structured platform config")
        );
    }

    #[test]
    fn test_validate_segment_invalid() {
        assert!(validate_segment("mac os").is_err());
        assert!(validate_segment("mac/os").is_err());
        assert!(validate_segment("mac!").is_err());
        assert!(validate_segment(".").is_err());
        assert!(validate_segment("..").is_err());
    }

    #[test]
    fn test_validate_segment_empty_and_key_errors() {
        // Validate segment empty checks
        assert!(matches!(
            validate_segment("   "),
            Err(PlatformError::InvalidSegment(_))
        ));

        // OS invalid
        let info = PlatformInfo {
            os: "mac os".to_string(),
            os_version: None,
            arch: None,
            renderer: None,
            labels: BTreeMap::new(),
        };
        assert!(info.key().is_err());

        // OS version invalid
        let info = PlatformInfo {
            os: "macos".to_string(),
            os_version: Some("27/3".to_string()),
            arch: None,
            renderer: None,
            labels: BTreeMap::new(),
        };
        let err = info.key().unwrap_err().to_string();
        assert!(err.contains("OS version '27/3'"), "{err}");

        // Arch invalid
        let info = PlatformInfo {
            os: "macos".to_string(),
            os_version: None,
            arch: Some("x86 64".to_string()),
            renderer: None,
            labels: BTreeMap::new(),
        };
        assert!(info.key().is_err());

        // Renderer invalid
        let info = PlatformInfo {
            os: "macos".to_string(),
            os_version: None,
            arch: None,
            renderer: Some("chrome/126".to_string()),
            labels: BTreeMap::new(),
        };
        assert!(info.key().is_err());

        // Label key invalid
        let mut labels = BTreeMap::new();
        labels.insert("theme name".to_string(), "dark".to_string());
        let info = PlatformInfo {
            os: "macos".to_string(),
            os_version: None,
            arch: None,
            renderer: None,
            labels,
        };
        assert!(info.key().is_err());

        // Label value invalid
        let mut labels = BTreeMap::new();
        labels.insert("theme".to_string(), "dark side".to_string());
        let info = PlatformInfo {
            os: "macos".to_string(),
            os_version: None,
            arch: None,
            renderer: None,
            labels,
        };
        assert!(info.key().is_err());
    }

    #[test]
    fn test_platform_config_serialization() {
        let opaque = PlatformConfig::Opaque("custom-opaque".to_string());
        let serialized_opaque = serde_yaml::to_string(&opaque).unwrap();
        assert_eq!(serialized_opaque.trim(), "custom-opaque");

        let structured = PlatformConfig::Structured(PlatformFields {
            os: Some("linux".to_string()),
            os_version: Some("ubuntu26.04".to_string()),
            arch: Some("x86_64".to_string()),
            renderer: None,
            labels: None,
        });
        let serialized_struct = serde_yaml::to_string(&structured).unwrap();
        assert!(serialized_struct.contains("os: linux"));
        assert!(serialized_struct.contains("os_version: ubuntu26.04"));
        assert!(serialized_struct.contains("arch: x86_64"));
    }

    #[test]
    fn test_platform_config_json_deserialization() {
        let json = "\"custom-opaque\"";
        let config: PlatformConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config, PlatformConfig::Opaque("custom-opaque".to_string()));
    }

    #[test]
    fn test_parse_key_value_edge_cases() {
        let empty = PlatformFields::parse_key_value("").unwrap();
        assert_eq!(empty, PlatformFields::default());

        let simple_no_hyphen = PlatformFields::parse_key_value("macos").unwrap();
        assert_eq!(simple_no_hyphen.os.as_deref(), Some("macos"));
        assert_eq!(simple_no_hyphen.arch, None);

        assert_eq!(
            PlatformFields::parse_key_value("os=macos,arch").unwrap_err(),
            "invalid format: no '=' found in 'arch'"
        );
    }

    #[test]
    fn test_opaque_key_is_validated_and_lowercased() {
        assert_eq!(
            PlatformConfig::Opaque("Custom-Env".to_owned())
                .key()
                .unwrap(),
            "custom-env"
        );
        assert!(PlatformConfig::Opaque("bad key".to_owned()).key().is_err());
        assert_eq!(
            &PlatformConfig::host().key().unwrap(),
            PlatformKey::host(),
            "the manifests, case reports and failure images of a platform share the name"
        );
        assert_eq!(
            PlatformConfig::Opaque("macos-aarch64".to_owned()).key(),
            PlatformConfig::Structured(PlatformFields {
                os: Some("macos".to_owned()),
                arch: Some("aarch64".to_owned()),
                ..PlatformFields::default()
            })
            .key(),
            "an opaque `os-arch` names the same platform"
        );
        assert_eq!(
            PlatformConfig::Opaque("macos-27-aarch64".to_owned()).key(),
            PlatformConfig::Structured(PlatformFields {
                os: Some("macos".to_owned()),
                os_version: Some("27".to_owned()),
                arch: Some("aarch64".to_owned()),
                ..PlatformFields::default()
            })
            .key(),
            "an opaque `os-version-arch` names the same platform"
        );
    }

    /// The key of this process's platform, built by hand.
    fn host_key() -> String {
        match host_os_version() {
            Some(version) => format!("{HOST_OS}-{version}-{HOST_ARCH}"),
            None => format!("{HOST_OS}-{HOST_ARCH}"),
        }
    }

    #[test]
    fn test_host_key() {
        assert_eq!(PlatformKey::host().as_str(), host_key());
        assert!(!PlatformKey::host().as_str().contains(':'));
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            assert!(
                host_os_version().is_some(),
                "the OS of an integration has a version"
            );
        }
        assert_eq!(PlatformKey::host().os(), HOST_OS);
    }

    #[test]
    fn test_matches_the_host() {
        let opaque = |key: &str| PlatformConfig::Opaque(key.to_owned());
        let structured = |os: Option<&str>, version: Option<&str>, arch: Option<&str>| {
            PlatformConfig::Structured(PlatformFields {
                os: os.map(str::to_owned),
                os_version: version.map(str::to_owned),
                arch: arch.map(str::to_owned),
                renderer: Some("flutter-3.47.5".to_owned()),
                labels: None,
            })
        };
        // The host: macOS 27 on Apple silicon.
        let host = |platform: &PlatformConfig| platform.matches("macos", Some("27"), "aarch64");
        for (platform, matches) in [
            (opaque("macos-27-aarch64"), true),
            (opaque("MacOS-27-AArch64"), true),
            // Another version of the OS draws text its own way: another platform.
            (opaque("macos-26-aarch64"), false),
            (opaque("macos-27-x86_64"), false),
            (opaque("linux-arch-aarch64"), false),
            // Aliases: the names of release assets and of Dart's `Abi`.
            (opaque("macos-27-arm64"), true),
            (opaque("darwin-27-aarch64"), true),
            (opaque("Darwin-27-ARM64"), true),
            (opaque("linux-arch-x64"), false),
            (structured(Some("darwin"), Some("27"), Some("arm64")), true),
            (structured(Some("macos"), Some("27"), Some("aarch64")), true),
            (
                structured(Some("macos "), Some(" 27 "), Some(" AArch64")),
                true,
            ),
            (structured(Some("macos"), Some("27"), None), true),
            (structured(Some("macos"), Some("26"), None), false),
            (structured(Some("macos"), Some("27"), Some("x86_64")), false),
        ] {
            assert_eq!(host(&platform), Ok(matches), "{platform:?}");
        }
        // A process on an OS gleon names no version of matches no platform.
        assert_eq!(
            opaque("macos-27-aarch64").matches("macos", None, "aarch64"),
            Ok(false)
        );
        // Values that could never match, or would match every version of their OS, fail
        // instead of silently naming another platform.
        for (platform, needle) in [
            (opaque("macos-27-armv9"), "architecture 'armv9'"),
            (opaque("beos-27-aarch64"), "OS 'beos'"),
            (opaque("macos-27-aarch64-extra"), "ambiguous"),
            (
                structured(None, Some("27"), Some("aarch64")),
                "an OS is required",
            ),
            (opaque("macos-aarch64"), "an OS version is required"),
            (opaque("macos"), "an OS version is required"),
            (
                structured(Some("macos"), None, Some("aarch64")),
                "an OS version is required",
            ),
            (
                structured(Some("macos"), Some("2/7"), None),
                "invalid characters",
            ),
            // An OS version its OS never reports: the full version, a float, another form.
            (
                opaque("macos-27.3-aarch64"),
                "macOS names its major version",
            ),
            (
                structured(Some("darwin"), Some("27.0"), Some("arm64")),
                "macOS names its major version",
            ),
            (
                opaque("windows-10.0-x86_64"),
                "Windows names its release family",
            ),
            (
                opaque("linux-26.04-x86_64"),
                "its distribution and its release",
            ),
            (
                opaque("linux-alpine3.21.2-x86_64"),
                "two components at most",
            ),
            (
                structured(Some("linux"), Some("ubuntu-26.04"), Some("x86_64")),
                "without `-`",
            ),
            (
                structured(Some("fuchsia"), Some("1-2"), None),
                "without `-`",
            ),
        ] {
            let err = host(&platform).unwrap_err();
            assert!(err.to_string().contains(needle), "{platform:?}: {err}");
        }
        // A version of this host's OS it never reports names the version it does report.
        let err = opaque(&format!("{HOST_OS}-1.5-{HOST_ARCH}"))
            .matches_host()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("is not one a process reports")
                && err.contains(PlatformKey::host().as_str()),
            "{err}"
        );
        let err = opaque("macos-aarch64")
            .matches_host()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(PlatformKey::host().as_str()),
            "names this host: {err}"
        );
        assert_eq!(
            opaque(PlatformKey::host().as_str()).matches_host(),
            Ok(true)
        );
        assert_eq!(PlatformConfig::host().matches_host(), Ok(true));

        // The platform of another process (an integration's case report), read like the host.
        let tracking = structured(Some("macos"), Some("27"), None);
        for (platform, matches) in [
            (PlatformConfig::host(), tracking.matches_host().unwrap()),
            (structured(Some("macos"), Some("27"), Some("x86_64")), true),
            (opaque("macos-27-aarch64"), true),
            (opaque("macos-26-aarch64"), false),
            (opaque("macos-aarch64"), false),
            (opaque("linux-27-aarch64"), false),
            (structured(None, Some("27"), Some("aarch64")), false),
            // Read like its key: case, spaces and aliases do not matter.
            (structured(Some("MacOS"), Some(" 27 "), Some("ARM64")), true),
            (structured(Some("darwin"), Some("27"), Some("arm64")), true),
            (
                structured(Some("macos"), Some("2/7"), Some("aarch64")),
                false,
            ),
        ] {
            assert_eq!(
                tracking.matches_platform(&platform),
                Ok(matches),
                "{platform:?}"
            );
        }
        assert!(
            tracking
                .matches_platform(&opaque("macos-27-aarch64-extra"))
                .is_err()
        );
    }

    /// An opaque value is one segment: a renderer or labels need the structured form, so a key
    /// with `+` or `=` never reaches `parse_key_value` or `matches_host` as an opaque value.
    #[test]
    fn test_opaque_values_are_single_segments() {
        for key in ["linux-x86_64+chrome", "os=ios-sim+arch=arm"] {
            let err = serde_yaml::from_str::<PlatformConfig>(key).unwrap_err();
            assert!(err.to_string().contains("[a-z0-9_.-]"), "{key}: {err}");
        }
        let structured: PlatformConfig = serde_yaml::from_str(
            "{ os: linux, os_version: ubuntu26.04, arch: x86_64, renderer: chrome }",
        )
        .unwrap();
        assert_eq!(structured.key().unwrap(), "linux-ubuntu26.04-x86_64+chrome");
        assert_eq!(
            structured.matches("linux", Some("ubuntu26.04"), "x86_64"),
            Ok(true)
        );
    }

    #[test]
    fn test_platform_keys_given_by_users() {
        assert_eq!(
            validate_key(" Linux-x86_64+Chrome+theme=dark ").unwrap(),
            "linux-x86_64+chrome+theme=dark"
        );
        for bad in ["", "..", "linux:x86_64", "a/b", "a b"] {
            assert!(validate_key(bad).is_err(), "{bad:?}");
        }
        // A component is a segment or one `name=value` pair, as `PlatformInfo::key` writes it.
        for bad in ["a=b=c", "os=linux=x86_64", "linux-x86_64+theme=dark=high"] {
            assert!(validate_key(bad).is_err(), "{bad:?}");
            assert!(PlatformKey::parse(bad).is_err(), "{bad:?}");
        }
    }

    /// A key exists only in its canonical form: what `key()` of a platform returns, or a string
    /// that is exactly that (`parse`), so it always names exactly one directory.
    #[test]
    fn test_platform_keys_are_canonical_by_construction() {
        let key = PlatformKey::parse("os=ios-sim+arch=arm").unwrap();
        assert_eq!(key.as_str(), "os=ios-sim+arch=arm");
        assert_eq!(key.to_string(), "os=ios-sim+arch=arm");
        assert_eq!(key, "os=ios-sim+arch=arm");
        assert_eq!(
            Path::new("cases").join(&key),
            Path::new("cases/os=ios-sim+arch=arm")
        );
        for bad in [
            "Linux-x86_64",
            " linux",
            "linux ",
            "",
            "..",
            "a/b",
            "a\\b",
            "a:b",
            "con",
            "a+",
            "linux.",
        ] {
            assert!(PlatformKey::parse(bad).is_err(), "{bad:?}");
        }

        let structured = PlatformConfig::Structured(PlatformFields {
            os: Some("iOS-Sim".to_owned()),
            os_version: Some("27".to_owned()),
            arch: Some("arm".to_owned()),
            renderer: Some("flutter-3.47".to_owned()),
            labels: Some([("Theme".to_owned(), "dark".to_owned())].into()),
        });
        let without_arch = PlatformConfig::Structured(PlatformFields {
            os: Some("macos".to_owned()),
            os_version: Some("27".to_owned()),
            ..PlatformFields::default()
        });
        for config in [
            structured,
            without_arch,
            PlatformConfig::host(),
            PlatformConfig::Opaque("Custom-Env".to_owned()),
        ] {
            let key = config.key().unwrap();
            assert_eq!(PlatformKey::parse(key.as_str()).unwrap(), key, "{config:?}");
        }
        assert_eq!(PlatformKey::host(), &PlatformConfig::host().key().unwrap());
        assert_eq!(PlatformKey::host().as_str(), host_key());

        // Serialized as the string, deserialized only in the canonical form.
        assert_eq!(
            serde_json::to_string(&key).unwrap(),
            "\"os=ios-sim+arch=arm\""
        );
        assert_eq!(
            serde_json::from_str::<PlatformKey>("\"os=ios-sim+arch=arm\"").unwrap(),
            key
        );
        assert!(serde_json::from_str::<PlatformKey>("\"Linux\"").is_err());
        let mut keys = BTreeMap::<PlatformKey, u8>::new();
        keys.insert(key.clone(), 1);
        assert_eq!(keys.get("os=ios-sim+arch=arm"), Some(&1));
    }

    /// A key names a platform by its OS: structured fields without one name none.
    #[test]
    fn test_keys_need_an_os() {
        for fields in [
            PlatformFields::default(),
            PlatformFields {
                arch: Some("arm".to_owned()),
                renderer: Some("chrome".to_owned()),
                ..PlatformFields::default()
            },
        ] {
            let err = PlatformConfig::Structured(fields).key().unwrap_err();
            assert_eq!(err, PlatformError::MissingOs);
            assert!(err.to_string().contains("platform.os is required"), "{err}");
        }
    }

    /// Windows reserves device names as file names (with any extension) and strips trailing
    /// dots: a segment like that would name another directory there, or none.
    #[test]
    fn test_windows_reserved_names_and_trailing_dots_are_rejected() {
        for bad in [
            "con",
            "CON",
            "prn",
            "aux",
            "nul",
            "nul.x",
            "Aux.tar.gz",
            "com1",
            "COM9",
            "lpt1",
            "lpt9.txt",
            "linux.",
            "a..",
        ] {
            assert!(validate_segment(bad).is_err(), "{bad}");
        }
        for good in [
            "console",
            "com10",
            "lpt",
            "auxiliary",
            "nul_x",
            "linux.x",
            "connect",
            "x.con",
        ] {
            assert!(validate_segment(good).is_ok(), "{good}");
        }
        for bad in [
            "con",
            "linux-x86_64+con",
            "linux-x86_64+theme=nul",
            "os=aux+arch=arm",
            "linux.",
            "linux-x86_64+chrome.",
            "a++b",
            "+a",
            "a=",
            "a+",
            "a=+b",
        ] {
            assert!(validate_key(bad).is_err(), "{bad}");
        }
        assert_eq!(
            validate_key("os=ios-sim+arch=arm+theme=dark").unwrap(),
            "os=ios-sim+arch=arm+theme=dark"
        );
    }

    #[test]
    fn test_keys_are_file_names_and_unambiguous() {
        let info = PlatformInfo {
            os: "linux".to_string(),
            os_version: None,
            arch: Some("x86_64".to_string()),
            renderer: Some("chrome".to_string()),
            labels: {
                let mut map = BTreeMap::new();
                map.insert("theme".to_string(), "dark".to_string());
                map
            },
        };
        assert_eq!(info.key().unwrap(), "linux-x86_64+chrome+theme=dark");
        let versioned =
            |os: &str, version: Option<&str>, arch: Option<&str>, renderer: Option<&str>| {
                PlatformInfo {
                    os: os.to_owned(),
                    os_version: version.map(str::to_owned),
                    arch: arch.map(str::to_owned),
                    renderer: renderer.map(str::to_owned),
                    labels: BTreeMap::new(),
                }
                .key()
            };
        let key = |os: &str, arch: Option<&str>, renderer: Option<&str>| {
            PlatformInfo {
                os: os.to_owned(),
                os_version: None,
                arch: arch.map(str::to_owned),
                renderer: renderer.map(str::to_owned),
                labels: BTreeMap::new(),
            }
            .key()
        };
        assert_eq!(key("linux", None, Some("chrome")).unwrap(), "linux+chrome");
        assert_eq!(key("custom-env", None, None).unwrap(), "custom-env");
        // A `-` inside the OS or architecture switches to the explicit form, so these differ.
        assert_eq!(key("custom", Some("env"), None).unwrap(), "custom-env");
        assert_eq!(
            key("ios-simulator", Some("aarch64"), None).unwrap(),
            "os=ios-simulator+arch=aarch64"
        );
        assert_eq!(
            key("android", Some("arm64-v8a"), Some("flutter-3.47.5")).unwrap(),
            "os=android+arch=arm64-v8a+flutter-3.47.5"
        );
        assert_eq!(
            key("a-b", Some("c"), None).unwrap(),
            "os=a-b+arch=c",
            "not `a-b-c`, nor `a-b+c` of {{os: a-b, renderer: c}}"
        );
        assert_eq!(key("a-b", None, Some("c")).unwrap(), "a-b+c");
        // The OS version sits between OS and architecture; without an architecture, or with a
        // `-` in any of them, the explicit form, so `macos-27` stays `{os: macos, arch: "27"}`.
        assert_eq!(
            versioned("macos", Some("27"), Some("aarch64"), None).unwrap(),
            "macos-27-aarch64"
        );
        assert_eq!(
            versioned("linux", Some("ubuntu26.04"), Some("x86_64"), Some("chrome")).unwrap(),
            "linux-ubuntu26.04-x86_64+chrome"
        );
        assert_eq!(
            versioned("macos", Some("27"), None, None).unwrap(),
            "os=macos+os_version=27"
        );
        assert_eq!(key("macos", Some("27"), None).unwrap(), "macos-27");
        assert_eq!(
            versioned("linux", Some("opensuse-leap15.6"), Some("x86_64"), None).unwrap(),
            "os=linux+os_version=opensuse-leap15.6+arch=x86_64"
        );
        assert_eq!(
            versioned("ios-sim", Some("27"), Some("arm"), None).unwrap(),
            "os=ios-sim+os_version=27+arch=arm"
        );
        assert!(
            key("ios-simulator", Some("aarch64"), None)
                .unwrap()
                .as_str()
                .chars()
                .all(is_key_char)
        );
        assert!(
            !info
                .key()
                .unwrap()
                .as_str()
                .contains([':', '/', '\\', '*', '?', '"', '<', '>', '|']),
            "valid on Windows"
        );
    }

    /// The OS of a key, in both of its forms.
    #[test]
    fn test_the_os_of_a_key() {
        for (key, os) in [
            ("macos-27-aarch64", "macos"),
            ("linux-ubuntu26.04-x86_64+chrome", "linux"),
            ("macos-aarch64", "macos"),
            ("linux+chrome", "linux"),
            ("macos", "macos"),
            ("os=ios-sim+arch=arm", "ios-sim"),
            ("os=macos+os_version=27", "macos"),
            ("custom-env", "custom"),
        ] {
            assert_eq!(PlatformKey::parse(key).unwrap().os(), os, "{key}");
        }
    }
}
