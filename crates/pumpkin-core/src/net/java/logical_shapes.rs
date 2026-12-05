//! Sparse logical state identities paired with vanilla chunk and block updates.
use pumpkin_data::block_state::BlockStateId;
use pumpkin_protocol::java::client::play::CCustomPayload;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

use super::JavaClient;

pub(crate) const CAPABILITY: u32 = 32;
const CHANNEL: &str = "moddedmc:logical_shapes";

pub(crate) fn negotiated(channel: &str, answer: &[u8]) -> bool {
    channel == "moddedmc:negotiate"
        && answer.get(..2) == Some(&[0, 1])
        && answer.get(2..6).is_some_and(|flags| {
            u32::from_be_bytes([flags[0], flags[1], flags[2], flags[3]]) & CAPABILITY != 0
        })
}

pub(crate) fn index(x: i32, y: i32, z: i32) -> u16 {
    ((x & 15) | ((z & 15) << 4) | ((y & 15) << 8)) as u16
}

pub(crate) fn payload(section: Vector3<i32>, replace: bool, entries: &[(u16, u32)]) -> Vec<u8> {
    let mut data = Vec::with_capacity(16 + entries.len() * 6);
    data.extend_from_slice(&[1, u8::from(!replace)]);
    for coordinate in [section.x, section.y, section.z] {
        data.extend_from_slice(&coordinate.to_be_bytes());
    }
    data.extend_from_slice(&(entries.len() as u16).to_be_bytes());
    for (position, state) in entries {
        data.extend_from_slice(&position.to_be_bytes());
        data.extend_from_slice(&state.to_be_bytes());
    }
    data
}

pub(crate) fn delta(section: Vector3<i32>, updates: &[(BlockPos, BlockStateId)]) -> Vec<u8> {
    let entries: Vec<_> = updates
        .iter()
        .map(|(pos, state)| {
            let p = pos.0;
            (
                index(p.x, p.y, p.z),
                if state.is_vanilla() {
                    0
                } else {
                    state.as_u32()
                },
            )
        })
        .collect();
    payload(section, false, &entries)
}

pub(crate) fn send(client: &JavaClient, data: &[u8]) {
    if client.logical_shapes {
        client.try_send_packet(&CCustomPayload::new(CHANNEL, data));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_payload_uses_unsigned_local_index_and_signed_section_coordinates() {
        let result = payload(
            Vector3::new(-1, -4, 2),
            true,
            &[(index(-1, -1, 33), 400_001)],
        );
        assert_eq!(
            &result[..16],
            &[
                1, 0, 255, 255, 255, 255, 255, 255, 255, 252, 0, 0, 0, 2, 0, 1
            ]
        );
        assert_eq!(&result[16..], &[15, 31, 0, 6, 26, 129]);
    }

    #[test]
    fn capability_requires_the_exact_protocol_and_negotiated_bit() {
        assert!(negotiated("moddedmc:negotiate", &[0, 1, 0, 0, 0, 32]));
        assert!(!negotiated("moddedmc:negotiate", &[0, 1, 0, 0, 0, 16]));
        assert!(!negotiated("other:negotiate", &[0, 1, 0, 0, 0, 32]));
        assert!(!negotiated("moddedmc:negotiate", &[0, 1, 32]));
    }
}
