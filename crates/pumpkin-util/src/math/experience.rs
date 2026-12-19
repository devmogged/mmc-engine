#[cfg(feature = "codegen")]
use proc_macro2::TokenStream;
#[cfg(feature = "codegen")]
use quote::{ToTokens, quote};
use serde::Deserialize;

use super::int_provider::IntProvider;

#[derive(Deserialize, Clone, Debug)]
pub struct Experience {
    /// The experience points, represented as an `IntProvider`.
    pub experience: IntProvider,
}

#[cfg(feature = "codegen")]
impl ToTokens for Experience {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let experience = self.experience.to_token_stream();

        tokens.extend(quote! {
            Experience { experience: #experience }
        });
    }
}

/// Returns the number of points required to progress within a specific level.
///
/// # Arguments
/// * `level` – The level to calculate points for.
#[must_use]
pub const fn points_in_level(level: i32) -> i32 {
    // Wraps like vanilla's int math for levels beyond ~238 million.
    points_in_level_wide(level) as i32
}

const fn points_in_level_wide(level: i32) -> i64 {
    let level = level as i64;
    match level {
        0..=15 => 2 * level + 7,
        16..=30 => 5 * level - 38,
        _ => 9 * level - 158,
    }
}

/// Adds `added` points to a player at `level` with `points` into that level,
/// carrying across level boundaries like vanilla's `giveExperiencePoints`.
///
/// Returns the new `(level, points_into_level)`.
#[must_use]
pub fn add_points_to_level(level: i32, points: i32, added: i32) -> (i32, i32) {
    let mut level = level.max(0);
    let mut points = i64::from(points) + i64::from(added);
    while points < 0 {
        if level == 0 {
            points = 0;
            break;
        }
        level -= 1;
        points += points_in_level_wide(level);
    }
    while level < i32::MAX && points >= points_in_level_wide(level) {
        points -= points_in_level_wide(level);
        level += 1;
    }
    (level, points.min(i64::from(i32::MAX)) as i32)
}

/// Calculates the total points required to reach a given level, saturating at `i32::MAX`.
///
/// # Arguments
/// * `level` – The target level.
#[must_use]
pub fn points_to_level(level: i32) -> i32 {
    let wide = f64::from(level);
    match level {
        0..=16 => (wide * wide + 6.0 * wide) as i32,
        17..=31 => (2.5f64.mul_add(wide * wide, -(40.5 * wide)) + 360.0) as i32,
        _ => (4.5f64.mul_add(wide * wide, -(162.5 * wide)) + 2220.0) as i32,
    }
}

// Only used for levels estimated from an i32 point total (at most 21864).
fn level_start_wide(level: i32) -> i64 {
    let level = i64::from(level);
    match level {
        0..=16 => level * level + 6 * level,
        17..=31 => (5 * level * level - 81 * level) / 2 + 360,
        _ => (9 * level * level - 325 * level) / 2 + 2220,
    }
}

/// Converts total experience points into a level and points within that level.
///
/// # Arguments
/// * `total_points` – The total accumulated experience points.
///
/// # Returns
/// A tuple `(level, points_into_level)` representing the current level and
/// remaining points within that level.
#[must_use]
pub fn total_to_level_and_points(total_points: i32) -> (i32, i32) {
    let mut level = match total_points {
        0..=352 => ((f64::from(total_points) + 9.0).sqrt() - 3.0) as i32,
        353..=1507 => (8.1 + (0.4 * (f64::from(total_points) - (7839.0 / 40.0))).sqrt()) as i32,
        _ => {
            ((325.0 / 18.0) + (2.0 / 9.0 * (f64::from(total_points) - (54215.0 / 72.0))).sqrt())
                as i32
        }
    };
    // The inverse is an estimate: floating-point rounding can land one level
    // low at an exact boundary. Use wide integer thresholds to correct it,
    // including the first threshold above i32::MAX.
    let total = i64::from(total_points);
    while level > 0 && level_start_wide(level) > total {
        level -= 1;
    }
    while level_start_wide(level + 1) <= total {
        level += 1;
    }
    let level_start = points_to_level(level);
    let points_into_level = total_points - level_start;

    (level, points_into_level)
}

/// Calculates the progress within a level as a value between 0.0 and 1.0.
///
/// # Arguments
/// * `points` – The points accumulated in the current level.
/// * `level` – The current level.
#[must_use]
pub fn progress_in_level(points: i32, level: i32) -> f32 {
    let max_points = points_in_level(level);
    let progress = (points as f32) / (max_points as f32);

    progress.clamp(0.0, 1.0)
}

/// The spendable experience balance, rather than the lifetime XP statistic.
/// Reject inconsistent or out-of-range inputs instead of silently clamping them.
#[must_use]
pub fn checked_balance(level: i32, points: i32) -> Option<i32> {
    let max_level = total_to_level_and_points(i32::MAX).0;
    if !(0..=max_level).contains(&level) || !(0..=points_in_level(level)).contains(&points) {
        return None;
    }
    points_to_level(level).checked_add(points)
}

/// Compute a replacement balance only for an exact matching preimage.
#[must_use]
pub fn compare_balance(
    level: i32,
    points: i32,
    expected: i32,
    delta: i32,
) -> Option<(i32, f32, i32)> {
    let current = checked_balance(level, points)?;
    if current != expected {
        return None;
    }
    let next = current.checked_add(delta).filter(|value| *value >= 0)?;
    let (level, points) = total_to_level_and_points(next);
    Some((level, progress_in_level(points, level), points))
}
