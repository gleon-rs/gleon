//! The version of the running operating system: the part of a platform's identity that
//! `std::env::consts` lacks.
//!
//! Operating systems draw glyphs with their own font engines (Core Text on macOS, `DirectWrite`
//! on Windows), and a major update of the OS changes them: macOS 27 draws the text of goldens
//! recorded on macOS 26 with 14 to 21 of the 256 pixels of a tile changed, more than the text
//! tolerance of a golden's own platform allows. So a platform names the version of its OS
//! ([`crate::platform::PlatformInfo::os_version`]), read once per process ([`host`]):
//!
//! - macOS: the major version (`27`), from [`MACOS_VERSION_FILE`];
//! - Linux: the distribution and its release (`ubuntu26.04`), from [`OS_RELEASE_FILES`];
//! - Windows: the release family of its build (`10`, `11`; Windows Server 2025 shares the build
//!   of Windows 11 24H2, so it is `11` too);
//! - any other OS: none.
//!
//! The parsers ([`macos`], [`linux`], [`windows`]) are pure functions of what the OS reports, so
//! every host tests all of them.

use std::{borrow::Cow, sync::LazyLock};

use crate::platform::validate_segment;

/// The running OS as a platform names it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostOs {
    /// The OS version of the platform key (`27`, `ubuntu26.04`, `11`): one `[a-z0-9_.]`
    /// segment, never with `-`. `None` on an OS gleon names no version of.
    pub version: Option<String>,
    /// What the OS calls itself, in full, for case reports (`macOS 27.3 (26C62)`,
    /// `Ubuntu 26.04 LTS`, `Windows 10.0.26100`). `None` when it could not be read.
    pub detail: Option<String>,
}

/// The OS version of a macOS or Linux whose version could not be read.
pub const UNKNOWN: &str = "unknown";

/// The property list macOS reports its version in.
pub const MACOS_VERSION_FILE: &str = "/System/Library/CoreServices/SystemVersion.plist";

/// Where Linux distributions describe themselves, in order (`os-release(5)`).
pub const OS_RELEASE_FILES: [&str; 2] = ["/etc/os-release", "/usr/lib/os-release"];

/// The first build of Windows 11 (and of Windows Server 2025's family).
pub const WINDOWS_11_BUILD: u32 = 22_000;

/// The running OS, read once per process.
#[must_use]
pub fn host() -> &'static HostOs {
    static HOST: LazyLock<HostOs> = LazyLock::new(detect);
    &HOST
}

/// Under Miri, whose isolation aborts on opening a file: a fixed version, the same everywhere.
#[cfg(miri)]
fn detect() -> HostOs {
    HostOs {
        version: Some("0".to_owned()),
        detail: None,
    }
}

#[cfg(all(not(miri), target_os = "macos"))]
fn detect() -> HostOs {
    std::fs::read_to_string(MACOS_VERSION_FILE).map_or_else(|_| unknown(), |plist| macos(&plist))
}

#[cfg(all(not(miri), target_os = "linux"))]
fn detect() -> HostOs {
    OS_RELEASE_FILES
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .map_or_else(unknown, |os_release| linux(&os_release))
}

#[cfg(all(not(miri), windows))]
fn detect() -> HostOs {
    let version = windows_version::OsVersion::current();
    windows(version.major, version.minor, version.build)
}

#[cfg(all(not(miri), not(any(target_os = "macos", target_os = "linux", windows))))]
fn detect() -> HostOs {
    HostOs::default()
}

/// An OS whose version could not be read.
#[must_use]
pub fn unknown() -> HostOs {
    HostOs {
        version: Some(UNKNOWN.to_owned()),
        detail: None,
    }
}

/// macOS from its [`MACOS_VERSION_FILE`]: the major of `ProductVersion` (`27`), and the
/// product name, version and build (`macOS 27.3 (26C62)`).
#[must_use]
pub fn macos(plist: &str) -> HostOs {
    let Some(product_version) = plist_string(plist, "ProductVersion") else {
        return unknown();
    };
    let major = product_version.split('.').next().and_then(segment);
    let name = plist_string(plist, "ProductName").unwrap_or("macOS");
    let detail = plist_string(plist, "ProductBuildVersion").map_or_else(
        || format!("{name} {product_version}"),
        |build| format!("{name} {product_version} ({build})"),
    );
    HostOs {
        version: Some(major.unwrap_or_else(|| UNKNOWN.to_owned())),
        detail: Some(detail),
    }
}

/// Linux from its `os-release`: `ID` plus the first two components of `VERSION_ID`, and
/// `PRETTY_NAME`.
///
/// The version is `ubuntu26.04`, `debian13` or `alpine3.21`; the `ID` alone without a
/// `VERSION_ID` (a rolling release, `arch`), [`UNKNOWN`] without an `ID`. It is made one
/// segment of a key: lowercase, `-` as `_` (`opensuse-leap` is `opensuse_leap`), other
/// characters than `[a-z0-9_.]` left out.
#[must_use]
pub fn linux(os_release: &str) -> HostOs {
    let field = |name: &str| {
        os_release
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| unquote(value))
            .filter(|value| !value.is_empty())
    };
    let id = field("ID").as_deref().and_then(segment);
    let release = field("VERSION_ID").as_deref().and_then(|version| {
        let two: Vec<&str> = version.split('.').take(2).collect();
        segment(&two.join("."))
    });
    let version = match (id, release) {
        (Some(id), Some(release)) => segment(&format!("{id}{release}")),
        (Some(id), None) => Some(id),
        (None, _) => None,
    };
    HostOs {
        version: Some(version.unwrap_or_else(|| UNKNOWN.to_owned())),
        detail: field("PRETTY_NAME").or_else(|| field("NAME")),
    }
}

/// Windows from its version numbers: `11` from build [`WINDOWS_11_BUILD`] on, else `10` (Rust
/// runs on Windows 10 and newer), and the numbers themselves (`Windows 10.0.26100`).
#[must_use]
pub fn windows(major: u32, minor: u32, build: u32) -> HostOs {
    let family = if build >= WINDOWS_11_BUILD {
        "11"
    } else {
        "10"
    };
    HostOs {
        version: Some(family.to_owned()),
        detail: Some(format!("Windows {major}.{minor}.{build}")),
    }
}

/// The text of the first `<string>` element after `<key>{key}</key>` in an XML property list.
fn plist_string<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let (_, after_key) = plist.split_once(format!("<key>{key}</key>").as_str())?;
    let value = after_key.trim_start().strip_prefix("<string>")?;
    let (value, _) = value.split_once("</string>")?;
    Some(value.trim()).filter(|value| !value.is_empty())
}

/// An `os-release` value without its quotes (`"26.04"` is `26.04`).
fn unquote(value: &str) -> String {
    let value = value.trim();
    ['"', '\'']
        .iter()
        .find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote))
        .unwrap_or(value)
        .replace("\\\"", "\"")
}

/// `text` as one segment of a platform key: lowercase, `-` and spaces as `_`, characters other
/// than `[a-z0-9_.]` left out, no trailing `.`; `None` when no valid segment remains.
fn segment(text: &str) -> Option<String> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter_map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '_' | '.') => Some(c),
            '-' | ' ' => Some('_'),
            _ => None,
        })
        .collect();
    validate_segment(cleaned.trim_end_matches('.'))
        .ok()
        .map(Cow::into_owned)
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

    fn version(os: &HostOs) -> &str {
        os.version.as_deref().unwrap()
    }

    /// The property list of a Mac on macOS 27.3.
    const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>BuildID</key>
	<string>0A1B2C3D</string>
	<key>ProductBuildVersion</key>
	<string>26C62</string>
	<key>ProductCopyright</key>
	<string>1983-2026 Apple Inc.</string>
	<key>ProductName</key>
	<string>macOS</string>
	<key>ProductUserVisibleVersion</key>
	<string>27.3</string>
	<key>ProductVersion</key>
	<string>27.3</string>
</dict>
</plist>
"#;

    #[test]
    fn test_macos_names_its_major_version() {
        let os = macos(PLIST);
        assert_eq!(version(&os), "27");
        assert_eq!(os.detail.as_deref(), Some("macOS 27.3 (26C62)"));

        let without_build = PLIST.replace("<key>ProductBuildVersion</key>", "<key>Other</key>");
        assert_eq!(macos(&without_build).detail.as_deref(), Some("macOS 27.3"));
        assert_eq!(macos("<plist></plist>"), unknown());
    }

    #[test]
    fn test_linux_names_its_distribution_and_release() {
        let ubuntu = linux(
            "PRETTY_NAME=\"Ubuntu 26.04 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\nID=ubuntu\n",
        );
        assert_eq!(version(&ubuntu), "ubuntu26.04");
        assert_eq!(ubuntu.detail.as_deref(), Some("Ubuntu 26.04 LTS"));

        for (os_release, expected) in [
            ("ID=debian\nVERSION_ID=\"13\"\n", "debian13"),
            ("ID=alpine\nVERSION_ID=3.21.2\n", "alpine3.21"),
            (
                "ID='opensuse-leap'\nVERSION_ID='15.6'\n",
                "opensuse_leap15.6",
            ),
            (
                "ID=\"fedora-asahi-remix\"\nVERSION_ID=42\n",
                "fedora_asahi_remix42",
            ),
            ("# a comment\nID=arch\nBUILD_ID=rolling\n", "arch"),
            ("ID=Ubuntu\nVERSION_ID=\"26.\"\n", "ubuntu26"),
            // Characters a key cannot hold are left out.
            ("ID=\"red!hat\"\nVERSION_ID=9/x\n", "redhat9x"),
            ("ID=\"\"\nVERSION_ID=1\n", UNKNOWN),
            ("ID=..\n", UNKNOWN),
            ("", UNKNOWN),
        ] {
            assert_eq!(version(&linux(os_release)), expected, "{os_release:?}");
        }
        assert_eq!(
            linux("ID=arch\nNAME=\"Arch Linux\"\n").detail.as_deref(),
            Some("Arch Linux")
        );
    }

    #[test]
    fn test_windows_names_its_release_family() {
        for (build, expected) in [
            (19_045, "10"),
            (20_348, "10"),
            (21_999, "10"),
            (22_000, "11"),
            (26_100, "11"),
        ] {
            assert_eq!(version(&windows(10, 0, build)), expected, "{build}");
        }
        assert_eq!(
            windows(10, 0, 26_100).detail.as_deref(),
            Some("Windows 10.0.26100")
        );
    }

    #[test]
    fn test_versions_are_key_segments_without_hyphens() {
        for os in [
            macos(PLIST),
            linux("ID=opensuse-tumbleweed\n"),
            windows(10, 0, 1),
            unknown(),
        ] {
            let version = version(&os);
            assert_eq!(validate_segment(version).unwrap(), version);
            assert!(!version.contains('-'), "{version}");
        }
    }

    /// Every OS that integrations run on names a version.
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn test_the_host_names_a_version() {
        let version = host().version.as_deref().expect("a version");
        assert_eq!(validate_segment(version).unwrap(), version);
        assert!(!version.contains('-'), "{version}");
    }
}
