//! Dynamic Slint UI engine (`slint-interpreter`), Contract v1 validation, and fallback loader.

use std::path::PathBuf;

use thiserror::Error;

use crate::config::ConfigError;

pub mod bridge;
pub mod contract;
pub mod fallback;
pub mod hot_reload;
pub mod loader;
pub mod validator;

/// Errors returned while compiling, validating, loading, or bridging the Slint UI.
#[derive(Debug, Error)]
pub enum UiError {
    /// Required embedded default theme asset is missing from the binary.
    #[error("embedded default theme asset missing: {0}")]
    EmbeddedAssetMissing(&'static str),

    /// Failed to read a theme manifest (`theme.toml`).
    #[error("failed to read theme manifest {path}: {source}")]
    ManifestRead {
        /// Path to `theme.toml`.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to parse `theme.toml`.
    #[error("failed to parse theme manifest {path}: {source}")]
    ManifestParse {
        /// Path to `theme.toml`.
        path: PathBuf,
        /// Underlying TOML parser error.
        #[source]
        source: toml::de::Error,
    },

    /// Theme targets an unsupported Contract version.
    #[error("unsupported theme contract_version {found} (expected {expected})")]
    UnsupportedContractVersion {
        /// Version declared by `theme.toml`.
        found: u32,
        /// Contract version supported by this build of Ariel.
        expected: u32,
    },

    /// Theme manifest metadata is invalid.
    #[error("invalid theme manifest: {0}")]
    InvalidManifest(&'static str),

    /// Configuration or path sanitization failure.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// Slint compiler reported one or more diagnostic errors.
    #[error("Slint compilation failed:\n{0}")]
    CompileFailed(String),

    /// Compiled document did not export the required root `GreeterWindow` component.
    #[error("theme does not export required root component '{0}'")]
    MissingRootComponent(&'static str),

    /// Compiled component failed Contract v1 property, struct, or callback validation.
    #[error("theme violated Contract v1:\n{}", .0.join("\n"))]
    ContractViolation(Vec<String>),

    /// Failed to instantiate `ComponentDefinition`.
    #[error("failed to instantiate GreeterWindow: {0}")]
    Instantiate(String),

    /// Failed to read or update a Slint property on `ComponentInstance`.
    #[error("failed to access Slint property '{property}': {message}")]
    PropertyAccess {
        /// Property name in `GreeterWindow`.
        property: String,
        /// Slint runtime error details.
        message: String,
    },

    /// Failed to register a Slint callback handler on `ComponentInstance`.
    #[error("failed to bind Slint callback '{callback}': {message}")]
    CallbackBind {
        /// Callback name in `GreeterWindow`.
        callback: String,
        /// Slint runtime error details.
        message: String,
    },

    /// Slint event loop or window show failed.
    #[error("Slint event loop error: {0}")]
    EventLoop(String),

    /// Filesystem watcher failed during `--hot-reload`.
    #[error("hot-reload watcher error: {0}")]
    Watcher(String),
}
