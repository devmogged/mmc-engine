//! Per-seat passenger classes, rotation and dismount preferences.

use std::sync::PoisonError;

use pumpkin_protocol::java::client::play::CPlayerRotation;
use pumpkin_util::math::wrap_degrees;

use super::{Entity, EntityBase};

pub const PLAYER: u8 = 1;
pub const LIVING: u8 = 2;
pub const EQUINE: u8 = 4;
pub const OTHER: u8 = 8;
pub const ALL: u8 = PLAYER | LIVING | EQUINE | OTHER;

#[derive(Clone, Copy)]
pub struct SeatPolicy {
    pub allowed: u8,
    pub rotate: u8,
    pub yaw_limit: f32,
    pub floor_search: bool,
}

impl Entity {
    /// Set one policy for each configured stable seat. Empty clears the policies.
    pub fn set_seat_policies(&self, policies: Vec<SeatPolicy>) -> bool {
        let _mutation = self.checkpoint_mutation();
        if policies.iter().any(|policy| {
            (policy.allowed | policy.rotate) & !ALL != 0
                || !(0.0..=180.0).contains(&policy.yaw_limit)
        }) {
            return false;
        }
        let Some(cold) = self.cold() else {
            return false;
        };
        let mut seats = cold
            .stable_seats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(seats) = seats.as_mut() else {
            return false;
        };
        if !policies.is_empty() && policies.len() != seats.count {
            return false;
        }
        seats.policies = policies;
        seats.vehicle_yaw.clear();
        true
    }
}

pub(super) fn class(passenger: &dyn EntityBase) -> u8 {
    if passenger.get_player().is_some() {
        PLAYER
    } else if passenger.get_living_entity().is_some() {
        if passenger
            .get_mob()
            .and_then(crate::entity::mob::Mob::as_abstract_horse)
            .is_some()
        {
            LIVING | EQUINE
        } else {
            LIVING
        }
    } else {
        OTHER
    }
}

pub(super) fn position_yaw(vehicle: &Entity, passenger: &dyn EntityBase) {
    let entity = passenger.get_entity();
    let id = entity.entity_id;
    let yaw = vehicle.yaw.load();
    let (policy, delta) = {
        let Some(cold) = vehicle.cold() else {
            return;
        };
        let mut seats = cold
            .stable_seats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(seats) = seats.as_mut() else { return };
        let Some(policy) = seats
            .riders
            .get(&id)
            .and_then(|&index| seats.policies.get(index))
            .copied()
        else {
            return;
        };
        if policy.yaw_limit == 180. && policy.rotate == 0 {
            return;
        }
        let previous = seats.vehicle_yaw.insert(id, yaw).unwrap_or(yaw);
        let delta = if policy.rotate & class(passenger) != 0 {
            wrap_degrees(yaw - previous)
        } else {
            0.
        };
        (policy, delta)
    };
    let original = entity.yaw.load();
    let corrected = correct_yaw(original, yaw, delta, policy.yaw_limit);
    let correction = wrap_degrees(corrected - original);
    if correction.abs() > f32::EPSILON {
        entity.yaw.store(corrected);
        entity
            .head_yaw
            .store(wrap_degrees(entity.head_yaw.load() + correction));
        if let Some(player) = passenger.get_player() {
            player.try_send_client_packet(&CPlayerRotation::new(corrected, entity.pitch.load()));
        }
    }
    if policy.yaw_limit < 180. {
        entity.body_yaw.store(yaw);
    }
}

fn correct_yaw(rider: f32, vehicle: f32, delta: f32, limit: f32) -> f32 {
    let relative = wrap_degrees(rider + delta - vehicle);
    wrap_degrees(vehicle + relative.clamp(-limit, limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_preserves_the_look_offset_for_selected_seats() {
        assert!((correct_yaw(15., 30., 20., 105.) - 35.).abs() < f32::EPSILON);
        assert!((correct_yaw(15., 30., 0., 105.) - 15.).abs() < f32::EPSILON);
        assert!((correct_yaw(-179., 179., 0., 105.) + 179.).abs() < f32::EPSILON);
        assert!((correct_yaw(170., 0., 0., 105.) - 105.).abs() < f32::EPSILON);
    }
}
