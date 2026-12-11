use std::{any::Any, sync::Arc};
use thiserror::Error;

use crate::{concurrent_store::LegacyStore, scheduler::TaskScheduler};

#[derive(Error, Debug)]
pub enum PluginInitError {
    #[error("Engine creation failed: {0}")]
    EngineCreationFailed(wasmtime::Error),
    #[error("Failed to setup linker: {0}")]
    LinkerSetupFailed(wasmtime::Error),
    #[error("Could not identify the plugin API version (does not export pumpkin:plugin/metadata?)")]
    UnknownApiVersion(),
    #[error("Plugin is built against an unsupported version of the API: {0}")]
    UnsupportedApiVersion(String),
    #[error("Plugin API 0.1 supports WASI 0.2 only, but the plugin imports `{0}`")]
    UnsupportedWasi(String),
    #[error("Plugin was built against a different iteration of the API: {0}")]
    ApiMismatch(wasmtime::Error),
    #[error("Failed to read plugin file: {0}")]
    FileReadFailed(std::io::Error),
    #[error("Failed to load plugin as component: {0}")]
    ComponentNewFailed(wasmtime::Error),
    #[error("Failed to create cache data for plugin: {0}")]
    ComponentCacheSerializeFailed(wasmtime::Error),
    #[error("Failed to write cache file for plugin: {0}")]
    ComponentCacheWriteFailed(std::io::Error),
    #[error("Failed to instantiate plugin: {0}")]
    InstantiationFailed(wasmtime::Error),
    #[error("Calling `init_plugin` failed: {0}")]
    CallInitPluginFailed(wasmtime::Error),
    #[error("Calling `get_metadata` failed: {0}")]
    CallGetMetadataFailed(wasmtime::Error),
    #[error("Failed to get absolute path: {0}")]
    PathResolutionFailed(std::io::Error),
    #[error("Failed to create cache: {0}")]
    CacheCreationFailed(wasmtime::Error),
}

/// What a plugin component declares at its top level, read without compiling it.
///
/// A compiled `Component` belongs to one `Engine`, and the engine depends on the plugin's API
/// version, so this has to be known first.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct ComponentNames {
    /// The version of the exported `pumpkin:plugin/metadata` interface, such as `0.1.0`.
    pub metadata_version: Option<String>,
    /// The first imported WASI 0.3 interface, if any.
    pub wasi_p3_import: Option<String>,
    /// The guest binding language inferred from the WebAssembly `producers` custom section.
    pub binding_language: Option<String>,
}

/// Scans the top-level imports and exports of a component binary, along with any `producers`
/// custom sections used to identify the guest binding language.
///
/// # Errors
/// Returns [`PluginInitError::ComponentNewFailed`] when the bytes are not a valid component.
pub fn scan_component_names(wasm_bytes: &[u8]) -> Result<ComponentNames, PluginInitError> {
    let malformed = |error: wasmparser::BinaryReaderError| {
        PluginInitError::ComponentNewFailed(wasmtime::Error::msg(error.to_string()))
    };
    let mut names = ComponentNames::default();
    let mut language_detector = LanguageDetector::default();
    // Nested components and modules repeat the same section kinds; only depth 0 is the plugin.
    let mut depth = 0usize;
    for payload in wasmparser::Parser::new(0).parse_all(wasm_bytes) {
        match payload.map_err(malformed)? {
            wasmparser::Payload::ModuleSection { .. }
            | wasmparser::Payload::ComponentSection { .. } => depth += 1,
            wasmparser::Payload::End(_) => depth = depth.saturating_sub(1),
            wasmparser::Payload::ComponentImportSection(imports) if depth == 0 => {
                for import in imports {
                    let name = import.map_err(malformed)?.name.full_name();
                    if names.wasi_p3_import.is_none() && is_wasi_p3_import(&name) {
                        names.wasi_p3_import = Some(name.into_owned());
                    }
                }
            }
            wasmparser::Payload::ComponentExportSection(exports) if depth == 0 => {
                for export in exports {
                    let name = export.map_err(malformed)?.name.full_name();
                    if let Some(version) = name.strip_prefix("pumpkin:plugin/metadata@") {
                        names.metadata_version = Some(version.to_owned());
                    }
                }
            }
            wasmparser::Payload::CustomSection(section) => {
                if let wasmparser::KnownCustom::Producers(producers) = section.as_known() {
                    language_detector.observe_section(producers);
                }
            }
            _ => {}
        }
    }
    names.binding_language = language_detector.finish();
    Ok(names)
}

#[derive(Default)]
struct LanguageDetector {
    best: Option<(u8, String)>,
    saw_cpp: bool,
}

impl LanguageDetector {
    fn observe_section(&mut self, producers: wasmparser::ProducersSectionReader<'_>) {
        let mut section_has_rust = false;
        let mut section_candidates: Vec<(u8, String)> = Vec::new();

        for field in producers.into_iter().flatten() {
            for value in field.values.into_iter().flatten() {
                match field.name {
                    "processed-by" | "sdk" => {
                        if let Some((priority, lang)) = Self::classify_tool(value.name) {
                            if lang == "rust" {
                                section_has_rust = true;
                            } else if lang == "cpp" {
                                self.saw_cpp = true;
                            }
                            section_candidates.push((priority, lang.to_owned()));
                        }
                    }
                    "language" => {
                        if let Some((priority, lang)) = Self::classify_language(value.name) {
                            if lang == "rust" {
                                section_has_rust = true;
                            } else if lang == "cpp" {
                                self.saw_cpp = true;
                            }
                            section_candidates.push((priority, lang));
                        }
                    }
                    _ => {}
                }
            }
        }

        for (priority, lang) in section_candidates {
            // Rust on WASI links `wasi-libc` (compiled in C) into the same core module, so a C entry
            // inside a section that also declares Rust is from libc rather than a C guest plugin.
            if section_has_rust && lang == "c" && priority < 3 {
                continue;
            }
            if self.best.as_ref().is_none_or(|(p, _)| priority > *p) {
                self.best = Some((priority, lang));
            }
        }
    }

    fn classify_tool(tool: &str) -> Option<(u8, &'static str)> {
        let lower = tool.trim().to_ascii_lowercase();
        if lower.contains("componentize-py") {
            Some((4, "python"))
        } else if lower.contains("componentize-js")
            || lower.contains("componentizejs")
            || lower == "jco"
            || lower.contains("starlingmonkey")
        {
            Some((4, "javascript"))
        } else if lower.contains("componentize-dotnet") || lower.contains("wit-bindgen-csharp") {
            Some((4, "csharp"))
        } else if lower.contains("wit-bindgen-go") || lower == "tinygo" {
            Some((4, "go"))
        } else if lower.contains("wit-bindgen-moonbit") {
            Some((4, "moonbit"))
        } else if lower.contains("wit-bindgen-teavm-java") {
            Some((4, "java"))
        } else if lower.contains("wit-bindgen-c") {
            Some((3, "c"))
        } else if lower.contains("wit-bindgen-rust") || lower.contains("cargo-component") {
            Some((3, "rust"))
        } else if lower == "clang++" {
            Some((2, "cpp"))
        } else if lower == "clang" {
            Some((1, "c"))
        } else if lower == "rustc" {
            Some((1, "rust"))
        } else {
            None
        }
    }

    fn classify_language(language: &str) -> Option<(u8, String)> {
        let lower = language.trim().to_ascii_lowercase();
        match lower.as_str() {
            "" | "wat" => None,
            "rust" => Some((1, "rust".to_owned())),
            "c_plus_plus" | "c++" | "cpp" => Some((2, "cpp".to_owned())),
            "c" => Some((2, "c".to_owned())),
            "c#" | "csharp" => Some((4, "csharp".to_owned())),
            "javascript" | "js" => Some((4, "javascript".to_owned())),
            "typescript" | "ts" => Some((4, "typescript".to_owned())),
            "python" | "py" => Some((4, "python".to_owned())),
            "go" | "golang" => Some((4, "go".to_owned())),
            other => Some((4, other.to_owned())),
        }
    }

    fn finish(self) -> Option<String> {
        self.best.map(|(_, lang)| {
            if lang == "c" && self.saw_cpp {
                "cpp".to_owned()
            } else {
                lang
            }
        })
    }
}

fn is_wasi_p3_import(name: &str) -> bool {
    name.starts_with("wasi:")
        && name
            .rsplit_once('@')
            .is_some_and(|(_, version)| version.starts_with("0.3."))
}

#[derive(Copy, Clone)]
pub enum PluginApiVersion {
    V0_1,
    V0_2,
}

pub struct WasmPlugin {
    /// The guest exports of the plugin, as generated for `api_version`.
    pub plugin_instance: Arc<dyn Any + Send + Sync>,
    pub api_version: PluginApiVersion,
    pub binding_language: Option<String>,
    pub store: LegacyStore,
    pub task_scheduler: Arc<TaskScheduler>,
}

impl WasmPlugin {
    /// The guest exports of this plugin. Each API version's host only ever sees plugins of its own version.
    ///
    /// # Panics
    /// Panics when `T` is not the type generated for this plugin's API version.
    #[must_use]
    pub fn instance<T: 'static>(&self) -> &T {
        self.plugin_instance
            .downcast_ref()
            .unwrap_or_else(|| panic!("Unexpected plugin version in host path."))
    }
}

impl Drop for WasmPlugin {
    fn drop(&mut self) {
        self.store.discard();
    }
}
