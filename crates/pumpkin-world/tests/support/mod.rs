use std::path::PathBuf;

pub(super) fn vanilla_worldgen_dir() -> PathBuf {
    // The Android test workflow pushes the built assets to the emulator.
    #[cfg(target_os = "android")]
    let assets = PathBuf::from("/data/local/tmp/assets");
    #[cfg(not(target_os = "android"))]
    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets");

    assets.join("datapack/data/minecraft/worldgen")
}
