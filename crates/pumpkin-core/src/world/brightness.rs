/// Sunlight from here on counts as daylight. Spiders calm down at it, undead burn above it.
pub const DAYLIGHT_BRIGHTNESS: f32 = 0.5;

/// Vanilla `getLightLevelDependentMagicValue` curve. `raw_brightness` is 0–15.
#[must_use]
pub fn light_level_curve(raw_brightness: u8, ambient_light: f32) -> f32 {
    let brightness = f32::from(raw_brightness) / 15.0;
    let curved = brightness / 3.0f32.mul_add(-brightness, 4.0);
    (1.0 - curved).mul_add(ambient_light, curved)
}
