//! Compile-time embedded default theme assets and in-memory `Compiler` file loader.

use std::path::{Path, PathBuf};

use include_dir::{Dir, include_dir};
use slint_interpreter::{CompilationResult, Compiler, ComponentDefinition};

use crate::ui::UiError;
use crate::ui::validator;

const EMBEDDED_VIRTUAL_ROOT: &str = "/__ariel_embedded__";

static DEFAULT_THEME_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/themes/default");

/// Returns the embedded `themes/default/main.slint` source text.
pub fn embedded_main_source() -> Result<&'static str, UiError> {
    let file = DEFAULT_THEME_DIR
        .get_file("main.slint")
        .ok_or(UiError::EmbeddedAssetMissing("main.slint"))?;
    file.contents_utf8()
        .ok_or(UiError::EmbeddedAssetMissing("main.slint (non-UTF-8)"))
}

/// Attaches an in-memory file loader so imports inside embedded `themes/default/` resolve cleanly.
pub fn attach_embedded_file_loader(compiler: &mut Compiler) {
    compiler.set_file_loader(|path: &Path| {
        let lookup = path.to_path_buf();
        Box::pin(async move {
            let rel = lookup
                .strip_prefix(EMBEDDED_VIRTUAL_ROOT)
                .ok()
                .or_else(|| lookup.strip_prefix("/").ok())
                .unwrap_or(&lookup);
            let file = DEFAULT_THEME_DIR.get_file(rel)?;
            let contents = file.contents_utf8()?;
            Some(Ok(contents.to_string()))
        })
    });
}

/// Compiles and validates the embedded default theme via `slint-interpreter`.
pub fn compile_embedded_default() -> Result<ComponentDefinition, UiError> {
    let source = embedded_main_source()?;
    let mut compiler = Compiler::default();
    attach_embedded_file_loader(&mut compiler);

    let virtual_main = PathBuf::from(format!("{EMBEDDED_VIRTUAL_ROOT}/main.slint"));
    let result: CompilationResult =
        spin_on::spin_on(compiler.build_from_source(source.to_string(), virtual_main));

    validator::validate_compilation_result(&result)
}
