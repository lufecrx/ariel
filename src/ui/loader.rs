//! Dynamic `.slint` theme loader with automatic fallback to the embedded default theme.

use std::path::{Path, PathBuf};

use slint_interpreter::ComponentInstance;
use tracing::{info, warn};

use crate::config::resolve_theme_dir;
use crate::ui::UiError;
use crate::ui::fallback;
use crate::ui::validator;

/// Instantiated Slint greeter UI along with fallback metadata.
pub struct LoadedUi {
    /// Live Slint `ComponentInstance` bound to the main UI thread.
    pub instance: ComponentInstance,
    /// `true` when an external theme failed and the embedded fallback was activated.
    pub using_fallback: bool,
    /// Optional non-empty banner message describing why fallback occurred.
    pub fallback_notice: Option<String>,
}

/// Resolves the on-disk directory to watch during `--hot-reload`.
pub fn resolve_watch_dir(
    theme_spec: &str,
    themes_root: &Path,
    allow_explicit_absolute: bool,
    allow_explicit_relative: bool,
) -> Result<PathBuf, UiError> {
    if theme_spec == "default" && !themes_root.join("default").exists() {
        return Err(UiError::InvalidManifest(
            "--hot-reload requires an external on-disk theme directory (e.g., --theme ./themes/default)",
        ));
    }

    Ok(resolve_theme_dir(
        theme_spec,
        themes_root,
        allow_explicit_absolute,
        allow_explicit_relative,
    )?)
}

/// Loads, validates, and instantiates the configured theme, falling back safely if enabled.
pub fn load_greeter_ui(
    theme_spec: &str,
    themes_root: &Path,
    allow_explicit_absolute: bool,
    allow_explicit_relative: bool,
    fallback_on_error: bool,
) -> Result<LoadedUi, UiError> {
    if theme_spec == "default" && !themes_root.join("default").exists() {
        return instantiate_embedded_default(false, None);
    }

    match try_load_external_theme(
        theme_spec,
        themes_root,
        allow_explicit_absolute,
        allow_explicit_relative,
    ) {
        Ok(instance) => {
            info!(theme = theme_spec, "loaded external Slint theme");
            Ok(LoadedUi {
                instance,
                using_fallback: false,
                fallback_notice: None,
            })
        }
        Err(err) if fallback_on_error => {
            warn!(
                theme = theme_spec,
                error = %err,
                "failed to load configured theme; falling back to embedded default theme"
            );
            let notice = format!(
                "Theme '{theme_spec}' failed to load ({err}); using built-in default theme."
            );
            instantiate_embedded_default(true, Some(notice))
        }
        Err(err) => Err(err),
    }
}

/// Resolves, compiles, validates, and instantiates an external theme directory.
pub fn try_load_external_theme(
    theme_spec: &str,
    themes_root: &Path,
    allow_explicit_absolute: bool,
    allow_explicit_relative: bool,
) -> Result<ComponentInstance, UiError> {
    let theme_dir = resolve_theme_dir(
        theme_spec,
        themes_root,
        allow_explicit_absolute,
        allow_explicit_relative,
    )?;
    load_external_theme_dir(&theme_dir)
}

/// Compiles, validates, and instantiates an already-resolved theme directory.
pub fn load_external_theme_dir(theme_dir: &Path) -> Result<ComponentInstance, UiError> {
    let (_manifest, definition) = validator::compile_theme_dir(theme_dir)?;
    validator::instantiate_and_validate(&definition)
}

fn instantiate_embedded_default(
    using_fallback: bool,
    fallback_notice: Option<String>,
) -> Result<LoadedUi, UiError> {
    let definition = fallback::compile_embedded_default()?;
    let instance = validator::instantiate_and_validate(&definition)?;

    Ok(LoadedUi {
        instance,
        using_fallback,
        fallback_notice,
    })
}
