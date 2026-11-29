//! Theme manifest and Contract v1 validator for `GreeterWindow`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde::Deserialize;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ModelRc, VecModel};
use slint_interpreter::{
    CompilationResult, Compiler, ComponentDefinition, ComponentInstance, DiagnosticLevel, Image,
    SharedString, Struct, Value, ValueType,
};
use tracing::warn;

use crate::config::resolve_theme_entry;
use crate::ui::UiError;
pub use crate::ui::contract::{CONTRACT_VERSION, ROOT_COMPONENT_NAME};
use crate::ui::contract::{callback, field, prop};

const REQUIRED_PROPERTIES: &[(&str, ValueType)] = &[
    (prop::USERS, ValueType::Model),
    (prop::SESSIONS, ValueType::Model),
    (prop::SELECTED_USER_INDEX, ValueType::Number),
    (prop::SELECTED_SESSION_INDEX, ValueType::Number),
    (prop::ALLOW_MANUAL_USER, ValueType::Bool),
    (prop::TIME_TEXT, ValueType::String),
    (prop::DATE_TEXT, ValueType::String),
    (prop::HOSTNAME, ValueType::String),
    (prop::CAPS_LOCK, ValueType::Bool),
    (prop::AUTH_STATE, ValueType::String),
    (prop::PROMPT_MODE, ValueType::String),
    (prop::PROMPT_LABEL, ValueType::String),
    (prop::STATUS_MESSAGE, ValueType::String),
    (prop::IS_ERROR, ValueType::Bool),
    (prop::IS_AUTHENTICATING, ValueType::Bool),
    (prop::CAN_SHUTDOWN, ValueType::Bool),
    (prop::CAN_REBOOT, ValueType::Bool),
    (prop::CAN_SUSPEND, ValueType::Bool),
    (prop::CAN_HIBERNATE, ValueType::Bool),
    (prop::FALLBACK_NOTICE, ValueType::String),
    (prop::INPUT_VALUE, ValueType::String),
];

const REQUIRED_CALLBACKS: &[&str] = &[
    callback::SUBMIT_LOGIN,
    callback::SUBMIT_AUTH_RESPONSE,
    callback::CANCEL_LOGIN,
    callback::SELECT_USER,
    callback::SELECT_SESSION,
    callback::POWER_ACTION,
];

/// Parsed `theme.toml` metadata for an Ariel theme directory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ThemeManifest {
    /// Contract version implemented by the theme (must equal `1`).
    pub contract_version: u32,
    /// Human-readable theme name.
    pub name: String,
    /// Semantic version string.
    #[serde(default)]
    pub version: String,
    /// Theme author or maintainer.
    #[serde(default)]
    pub author: String,
    /// Short theme summary.
    #[serde(default)]
    pub description: String,
    /// Relative `.slint` entrypoint path (defaults to `"main.slint"`).
    #[serde(default = "default_entry_path")]
    pub entry: String,
}

fn default_entry_path() -> String {
    "main.slint".to_string()
}

/// Reads and validates `theme.toml` inside `theme_dir`, returning the manifest and sanitized entry path.
pub fn parse_and_validate_manifest(theme_dir: &Path) -> Result<(ThemeManifest, PathBuf), UiError> {
    let manifest_path = theme_dir.join("theme.toml");
    let raw = fs::read_to_string(&manifest_path).map_err(|source| UiError::ManifestRead {
        path: manifest_path.clone(),
        source,
    })?;
    let manifest: ThemeManifest =
        toml::from_str(&raw).map_err(|source| UiError::ManifestParse {
            path: manifest_path,
            source,
        })?;

    if manifest.contract_version != CONTRACT_VERSION {
        return Err(UiError::UnsupportedContractVersion {
            found: manifest.contract_version,
            expected: CONTRACT_VERSION,
        });
    }

    if manifest.name.trim().is_empty() {
        return Err(UiError::InvalidManifest("theme name cannot be empty"));
    }

    let entry_path = resolve_theme_entry(theme_dir, &manifest.entry)?;
    Ok((manifest, entry_path))
}

/// Compiles inline `.slint` source code and validates it against Contract v1.
pub fn validate_source(source: &str, virtual_path: &Path) -> Result<ComponentDefinition, UiError> {
    let compiler = Compiler::default();
    let result = spin_on::spin_on(
        compiler.build_from_source(source.to_string(), virtual_path.to_path_buf()),
    );
    validate_compilation_result(&result)
}

/// Checks compiler diagnostics and validates Contract v1 on the exported `GreeterWindow` component.
pub fn validate_compilation_result(
    result: &CompilationResult,
) -> Result<ComponentDefinition, UiError> {
    let mut errors = Vec::new();
    for diag in result.diagnostics() {
        match diag.level() {
            DiagnosticLevel::Error => errors.push(diag.to_string()),
            DiagnosticLevel::Warning => {
                warn!(diagnostic = %diag, "Slint compiler warning while loading theme");
            }
            _ => {}
        }
    }

    if !errors.is_empty() {
        return Err(UiError::CompileFailed(errors.join("\n")));
    }

    let definition = result
        .component(ROOT_COMPONENT_NAME)
        .ok_or(UiError::MissingRootComponent(ROOT_COMPONENT_NAME))?;

    validate_component_definition(&definition)?;
    Ok(definition)
}

/// Validates that `definition` declares all Contract v1 properties (with matching `ValueType`) and callbacks.
pub fn validate_component_definition(definition: &ComponentDefinition) -> Result<(), UiError> {
    let props: HashMap<String, ValueType> = definition.properties().collect();
    let callbacks: HashSet<String> = definition.callbacks().collect();
    let mut violations = Vec::new();

    for (name, expected_type) in REQUIRED_PROPERTIES {
        match props.get(*name) {
            None => violations.push(format!("missing required property '{name}'")),
            Some(found_type) if found_type != expected_type => violations.push(format!(
                "property '{name}' has type {found_type:?}, expected {expected_type:?}"
            )),
            Some(_) => {}
        }
    }

    for callback_name in REQUIRED_CALLBACKS {
        if !callbacks.contains(*callback_name) {
            violations.push(format!("missing required callback '{callback_name}'"));
        }
    }

    if !violations.is_empty() {
        return Err(UiError::ContractViolation(violations));
    }

    Ok(())
}

/// Verifies `UserInfo` and `SessionInfo` struct compatibility and writable `input_value`
/// on a live `ComponentInstance`.
///
/// `ComponentDefinition::properties()` reports array properties as `ValueType::Model` without
/// inspecting inner struct schemas, and does not distinguish `out`-only properties from `in-out`.
/// Probing dummy rows and writing `input_value` catches mismatches before the window is shown.
pub fn validate_instance_structs(instance: &ComponentInstance) -> Result<(), UiError> {
    let probe_user = Struct::from_iter([
        (
            field::USER_USERNAME.to_string(),
            Value::String(SharedString::new()),
        ),
        (
            field::USER_DISPLAY_NAME.to_string(),
            Value::String(SharedString::new()),
        ),
        (
            field::USER_AVATAR.to_string(),
            Value::Image(Image::default()),
        ),
        (field::USER_HAS_AVATAR.to_string(), Value::Bool(false)),
    ]);
    let users_probe = ModelRc::new(VecModel::from(vec![Value::Struct(probe_user)]));
    if let Err(err) = instance.set_property(prop::USERS, Value::Model(users_probe)) {
        return Err(UiError::ContractViolation(vec![format!(
            "UserInfo struct incompatible with Contract v1: {err}"
        )]));
    }

    let probe_session = Struct::from_iter([
        (
            field::SESSION_ID.to_string(),
            Value::String(SharedString::new()),
        ),
        (
            field::SESSION_NAME.to_string(),
            Value::String(SharedString::new()),
        ),
        (
            field::SESSION_TYPE.to_string(),
            Value::String(SharedString::new()),
        ),
    ]);
    let sessions_probe = ModelRc::new(VecModel::from(vec![Value::Struct(probe_session)]));
    if let Err(err) = instance.set_property(prop::SESSIONS, Value::Model(sessions_probe)) {
        return Err(UiError::ContractViolation(vec![format!(
            "SessionInfo struct incompatible with Contract v1: {err}"
        )]));
    }

    if let Err(err) = instance.set_property(prop::INPUT_VALUE, Value::String(SharedString::new())) {
        return Err(UiError::ContractViolation(vec![format!(
            "input_value property must be writable (in-out): {err}"
        )]));
    }

    // Reset probed models back to empty before populating real state.
    let _ = instance.set_property(prop::USERS, Value::Model(ModelRc::default()));
    let _ = instance.set_property(prop::SESSIONS, Value::Model(ModelRc::default()));

    Ok(())
}

/// Parses `theme.toml`, compiles the theme entrypoint, and validates Contract v1 definitions.
pub fn compile_theme_dir(
    theme_dir: &Path,
) -> Result<(ThemeManifest, ComponentDefinition), UiError> {
    let (manifest, entry_path) = parse_and_validate_manifest(theme_dir)?;

    let mut compiler = Compiler::default();
    compiler.set_include_paths(vec![theme_dir.to_path_buf()]);

    let result = spin_on::spin_on(compiler.build_from_path(&entry_path));
    let definition = validate_compilation_result(&result)?;
    Ok((manifest, definition))
}

/// Instantiates a validated `ComponentDefinition` and verifies runtime struct/property compatibility.
pub fn instantiate_and_validate(
    definition: &ComponentDefinition,
) -> Result<ComponentInstance, UiError> {
    let instance = definition
        .create()
        .map_err(|err| UiError::Instantiate(err.to_string()))?;
    validate_instance_structs(&instance)?;
    Ok(instance)
}

struct HeadlessSoftwarePlatform;

impl Platform for HeadlessSoftwarePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

/// Ensures a headless software-rendered Slint platform is registered on the current thread.
pub fn ensure_headless_platform() {
    let _ = slint::platform::set_platform(Box::new(HeadlessSoftwarePlatform));
}

/// Compiles and validates a theme directory against Contract v1 without needing a display server.
pub fn validate_theme_dir(theme_dir: &Path) -> Result<ThemeManifest, UiError> {
    let (manifest, definition) = compile_theme_dir(theme_dir)?;
    ensure_headless_platform();
    let _instance = instantiate_and_validate(&definition)?;
    Ok(manifest)
}
