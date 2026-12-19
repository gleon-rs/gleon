//! Shared gleon data model (`MIT OR Apache-2.0`).
//!
//! Everything the gleon CLI and other integrations (the Flutter package and other test frameworks through `gleon-ffi`) must
//! agree on lives here, so both sides read the same `.gleon/gleon.yaml` the same way and write
//! results in one format:
//!
//! - [`config`]: the workspace configuration and its validation;
//! - [`rules`]: which screenshot rule applies to a golden path;
//! - [`naming`]: canonical test names;
//! - [`platform`]: platform identity and storage keys;
//! - [`os_version`]: the version of the running OS, part of that identity;
//! - [`tolerance`]: how much two images may differ;
//! - [`compare`]: the comparison of a golden with a candidate (decoding, masks, engine, metrics,
//!   diff image), the one pipeline of the CLI and the integrations;
//! - [`case`]: the per-golden, per-platform case report
//!   (`.gleon/runs/latest/cases/<platform>/<name>.json`) and the images of a failure next to it;
//! - [`hash`]: content hashes of images (`sha256:<hex>`), shared by manifests and case reports;
//! - [`origin`]: the platform a golden PNG was recorded on, in a chunk of the PNG;
//! - [`workspace`]: which workspace a path belongs to (the nearest `.gleon/gleon.yaml` above
//!   it, within its repository);
//! - [`fs`]: atomic file writes.
//!
//! JSON Schemas for the config and the case report are committed under `schema/` and kept in sync
//! by a test.

pub mod case;
pub mod compare;
pub mod config;
pub mod fs;
pub mod hash;
pub mod naming;
pub mod origin;
pub mod os_version;
pub mod platform;
pub mod rules;
mod serde_skip;
pub mod tolerance;
pub mod workspace;
