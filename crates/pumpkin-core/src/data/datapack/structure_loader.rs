use std::fs;
use std::path::Path;
use std::sync::Arc;
use tracing::error;

/// Recursively scans `<namespace_dir>/structure/` for `.nbt` structure templates
/// and registers them into [`pumpkin_world::generation::structure::template::global_cache()`].
#[must_use]
pub fn load_structures_from_dir(namespace: &str, structure_dir: &Path) -> usize {
    let mut count = 0;
    visit_structure_dir(structure_dir, namespace, "", &mut count);
    count
}

fn visit_structure_dir(dir: &Path, namespace: &str, prefix: &str, count: &mut usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };

        if path.is_dir() {
            let next_prefix = if prefix.is_empty() {
                file_name
            } else {
                format!("{prefix}/{file_name}")
            };
            visit_structure_dir(&path, namespace, &next_prefix, count);
            continue;
        }

        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("nbt"))
        {
            continue;
        }

        let Some(stem) = path.file_stem() else {
            continue;
        };
        let stem = stem.to_string_lossy();
        let template_name = if prefix.is_empty() {
            stem.to_string()
        } else {
            format!("{prefix}/{stem}")
        };

        let resource_id = format!("{namespace}:{template_name}");
        match fs::read(&path) {
            Ok(bytes) => {
                pumpkin_world::generation::structure::template::global_cache()
                    .register_template(&resource_id, Arc::from(bytes.into_boxed_slice()));
                *count += 1;
            }
            Err(e) => {
                error!("Failed to read structure template '{resource_id}' from {path:?}: {e}");
            }
        }
    }
}

/// Recursively scans `<namespace_dir>/worldgen/template_pool/` for `.json` template pool definitions.
///
/// Registers them into [`pumpkin_world::generation::structure::structures::jigsaw::register_dynamic_template_pool_json`].
#[must_use]
pub fn load_template_pools_from_dir(namespace: &str, template_pool_dir: &Path) -> usize {
    let mut count = 0;
    visit_template_pool_dir(template_pool_dir, namespace, "", &mut count);
    count
}

fn visit_template_pool_dir(dir: &Path, namespace: &str, prefix: &str, count: &mut usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };

        if path.is_dir() {
            let next_prefix = if prefix.is_empty() {
                file_name
            } else {
                format!("{prefix}/{file_name}")
            };
            visit_template_pool_dir(&path, namespace, &next_prefix, count);
            continue;
        }

        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }

        let Some(stem) = path.file_stem() else {
            continue;
        };
        let stem = stem.to_string_lossy();
        let pool_name = if prefix.is_empty() {
            stem.to_string()
        } else {
            format!("{prefix}/{stem}")
        };

        let resource_id = format!("{namespace}:{pool_name}");
        match super::read_json_file(&path) {
            Ok(json_content) => {
                match pumpkin_world::generation::structure::structures::jigsaw::register_dynamic_template_pool_json(
                    &resource_id,
                    &json_content,
                ) {
                    Ok(_) => {
                        *count += 1;
                    }
                    Err(e) => {
                        error!("Failed to parse template pool '{resource_id}' from {path:?}: {e}");
                    }
                }
            }
            Err(e) => {
                error!("Failed to read template pool JSON '{resource_id}' from {path:?}: {e}");
            }
        }
    }
}

/// Recursively scans `<namespace_dir>/worldgen/processor_list/` for `.json` processor lists.
///
/// Registers them into [`pumpkin_world::generation::structure::template::processor::register_dynamic_processor_list`].
#[must_use]
pub fn load_processor_lists_from_dir(namespace: &str, processor_list_dir: &Path) -> usize {
    let mut count = 0;
    visit_processor_list_dir(processor_list_dir, namespace, "", &mut count);
    count
}

fn visit_processor_list_dir(dir: &Path, namespace: &str, prefix: &str, count: &mut usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };

        if path.is_dir() {
            let next_prefix = if prefix.is_empty() {
                file_name
            } else {
                format!("{prefix}/{file_name}")
            };
            visit_processor_list_dir(&path, namespace, &next_prefix, count);
            continue;
        }

        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }

        let Some(stem) = path.file_stem() else {
            continue;
        };
        let stem = stem.to_string_lossy();
        let list_name = if prefix.is_empty() {
            stem.to_string()
        } else {
            format!("{prefix}/{stem}")
        };

        let resource_id = format!("{namespace}:{list_name}");
        match super::read_json_file(&path) {
            Ok(json_content) => {
                match pumpkin_world::generation::structure::template::processor::register_dynamic_processor_list(
                    &resource_id,
                    &json_content,
                ) {
                    Ok(_) => {
                        *count += 1;
                    }
                    Err(e) => {
                        error!("Failed to parse processor list '{resource_id}' from {path:?}: {e}");
                    }
                }
            }
            Err(e) => {
                error!("Failed to read processor list JSON '{resource_id}' from {path:?}: {e}");
            }
        }
    }
}

pub(super) fn register_structure_bytes(resource_id: &str, bytes: Vec<u8>) {
    pumpkin_world::generation::structure::template::global_cache()
        .register_template(resource_id, Arc::from(bytes.into_boxed_slice()));
}

pub(super) fn register_template_pool_json(resource_id: &str, json_content: &str) -> bool {
    match pumpkin_world::generation::structure::structures::jigsaw::register_dynamic_template_pool_json(
        resource_id,
        json_content,
    ) {
        Ok(_) => true,
        Err(e) => {
            error!("Failed to parse template pool '{resource_id}': {e}");
            false
        }
    }
}

pub(super) fn register_processor_list_json(resource_id: &str, json_content: &str) -> bool {
    match pumpkin_world::generation::structure::template::processor::register_dynamic_processor_list(
        resource_id,
        json_content,
    ) {
        Ok(_) => true,
        Err(e) => {
            error!("Failed to parse processor list '{resource_id}': {e}");
            false
        }
    }
}

/// Clears all dynamically registered worldgen structures, template pools, and processor lists.
pub fn clear_dynamic_worldgen_data() {
    pumpkin_world::generation::structure::template::global_cache().clear_dynamic();
    pumpkin_world::generation::structure::structures::jigsaw::clear_dynamic_template_pools();
    pumpkin_world::generation::structure::template::processor::clear_dynamic_processors();
}
