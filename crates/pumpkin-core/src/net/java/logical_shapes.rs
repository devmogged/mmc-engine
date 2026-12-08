//! Sparse logical state identities paired with vanilla chunk and block updates.
use std::sync::OnceLock;

use pumpkin_data::block_state::BlockStateId;
use pumpkin_protocol::java::client::play::CCustomPayload;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use pumpkin_world::chunk::palette::BlockPalette;

use super::JavaClient;

const CAPABILITY: u32 = 32;
const RUNS_CAPABILITY: u32 = 128;
const CHANNEL: &str = "moddedmc:logical_shapes";
const ENTRY_VERSION: u8 = 1;
const RUN_VERSION: u8 = 2;
const HEADER_BYTES: usize = 16;
const ENTRY_BYTES: usize = 6;
const RUN_BYTES: usize = 8;

pub fn negotiated(channel: &str, answer: &[u8]) -> (bool, bool) {
    let [0, 1, a, b, c, d, ..] = answer else {
        return (false, false);
    };
    let flags = u32::from_be_bytes([*a, *b, *c, *d]);
    let shapes = channel == "moddedmc:negotiate" && flags & CAPABILITY != 0;
    (shapes, shapes && flags & RUNS_CAPABILITY != 0)
}

pub const fn index(x: i32, y: i32, z: i32) -> u16 {
    ((x & 15) | ((z & 15) << 4) | ((y & 15) << 8)) as u16
}

fn payload_header(
    section: Vector3<i32>,
    version: u8,
    replace: bool,
    count: usize,
    record_bytes: usize,
) -> Vec<u8> {
    let mut data = Vec::with_capacity(HEADER_BYTES + count * record_bytes);
    data.extend_from_slice(&[version, u8::from(!replace)]);
    for coordinate in [section.x, section.y, section.z] {
        data.extend_from_slice(&coordinate.to_be_bytes());
    }
    data.extend_from_slice(&(count as u16).to_be_bytes());
    data
}

fn payload(section: Vector3<i32>, replace: bool, entries: &[(u16, u32)]) -> Vec<u8> {
    let mut data = payload_header(section, ENTRY_VERSION, replace, entries.len(), ENTRY_BYTES);
    for (position, state) in entries {
        data.extend_from_slice(&position.to_be_bytes());
        data.extend_from_slice(&state.to_be_bytes());
    }
    data
}

pub enum SectionSnapshot {
    Entries(Vec<u8>),
    Runs {
        data: Vec<u8>,
        legacy: OnceLock<Vec<u8>>,
    },
}

impl SectionSnapshot {
    fn from_runs(
        section: Vector3<i32>,
        run_count: usize,
        runs: impl IntoIterator<Item = (u16, u16, u32)>,
    ) -> Self {
        let mut data = payload_header(section, RUN_VERSION, true, run_count, RUN_BYTES);
        for (start, length, state) in runs {
            data.extend_from_slice(&start.to_be_bytes());
            data.extend_from_slice(&length.to_be_bytes());
            data.extend_from_slice(&state.to_be_bytes());
        }
        Self::Runs {
            data,
            legacy: OnceLock::new(),
        }
    }

    fn wire_data(&self, supports_runs: bool) -> &[u8] {
        match self {
            Self::Entries(data) => data,
            Self::Runs { data, .. } if supports_runs => data,
            Self::Runs { data, legacy } => legacy.get_or_init(|| expand_runs(data)),
        }
    }
}

fn is_unit_cube(
    mut iter: impl Iterator<Item = pumpkin_util::math::boundingbox::BoundingBox>,
) -> bool {
    matches!(
        (iter.next(), iter.next()),
        (Some(b), None)
            if b.min.x == 0.0
                && b.min.y == 0.0
                && b.min.z == 0.0
                && b.max.x == 1.0
                && b.max.y == 1.0
                && b.max.z == 1.0
    )
}

/// Returns whether the companion needs a logical state id for `state`.
/// Full-cube custom blocks on full-cube carriers (other than custom chests) are omitted from
/// `logical_block_shapes.json` and `chest_materials.json`, so sending them has no effect.
fn needs_logical_identity(state: BlockStateId) -> bool {
    if state.is_vanilla() {
        return false;
    }
    let Some(entry) = pumpkin_data::content::state(state.as_u32()) else {
        return true;
    };
    if matches!(
        entry.entity,
        Some("minecraft:chest" | "minecraft:trapped_chest")
    ) {
        return true;
    }
    let s = entry.state;
    let carrier = entry.carrier.to_state();
    !(is_unit_cube(s.get_block_selection_shapes())
        && is_unit_cube(s.get_block_collision_shapes())
        && is_unit_cube(carrier.get_block_selection_shapes())
        && is_unit_cube(carrier.get_block_collision_shapes()))
}

pub fn snapshot(section: Vector3<i32>, palette: &BlockPalette) -> Option<SectionSnapshot> {
    if let BlockPalette::Homogeneous(state) = palette {
        return needs_logical_identity(*state).then(|| {
            SectionSnapshot::from_runs(
                section,
                1,
                [(0, BlockPalette::VOLUME as u16, state.as_u32())],
            )
        });
    }
    if !palette.contains_matching(needs_logical_identity) {
        return None;
    }
    // The palette iterator and wire indices both use y, z, x order.
    let entries: Vec<_> = palette
        .iter()
        .enumerate()
        .filter(|(_, state)| needs_logical_identity(*state))
        .map(|(index, state)| (index as u16, state.as_u32()))
        .collect();
    Some(encode_snapshot(section, &entries))
}

fn encode_snapshot(section: Vector3<i32>, entries: &[(u16, u32)]) -> SectionSnapshot {
    let same_run = |left: &(u16, u32), right: &(u16, u32)| {
        left.0.checked_add(1) == Some(right.0) && left.1 == right.1
    };
    let run_count = entries.chunk_by(same_run).count();
    if run_count * RUN_BYTES >= entries.len() * ENTRY_BYTES {
        return SectionSnapshot::Entries(payload(section, true, entries));
    }

    let runs = entries.chunk_by(same_run).map(|run| {
        let (start, state) = run[0];
        (start, run.len() as u16, state)
    });
    SectionSnapshot::from_runs(section, run_count, runs)
}

fn expand_runs(data: &[u8]) -> Vec<u8> {
    let (runs, _) = data[HEADER_BYTES..].as_chunks::<RUN_BYTES>();
    let entry_count: u16 = runs
        .iter()
        .map(|run| u16::from_be_bytes([run[2], run[3]]))
        .sum();
    let mut legacy = Vec::with_capacity(HEADER_BYTES + usize::from(entry_count) * ENTRY_BYTES);
    legacy.extend_from_slice(&data[..HEADER_BYTES - 2]);
    legacy[0] = ENTRY_VERSION;
    legacy.extend_from_slice(&entry_count.to_be_bytes());
    for run in runs {
        let start = u16::from_be_bytes([run[0], run[1]]);
        let length = u16::from_be_bytes([run[2], run[3]]);
        for position in start..start + length {
            legacy.extend_from_slice(&position.to_be_bytes());
            legacy.extend_from_slice(&run[4..]);
        }
    }
    legacy
}

pub fn delta(section: Vector3<i32>, updates: &[(BlockPos, BlockStateId)]) -> Vec<u8> {
    let entries: Vec<_> = updates
        .iter()
        .map(|(pos, state)| {
            let p = pos.0;
            (
                index(p.x, p.y, p.z),
                if needs_logical_identity(*state) {
                    state.as_u32()
                } else {
                    0
                },
            )
        })
        .collect();
    payload(section, false, &entries)
}

pub fn send(client: &JavaClient, data: &[u8]) {
    if client.logical_shapes {
        client.try_send_packet(&CCustomPayload::new(CHANNEL, data));
    }
}

pub fn send_snapshot(client: &JavaClient, snapshot: &SectionSnapshot) {
    if client.logical_shapes {
        let data = snapshot.wire_data(client.logical_shape_runs);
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
    fn snapshot_runs_preserve_holes_and_expand_for_legacy_clients() {
        let section = Vector3::new(-1, -4, 2);
        let entries = [
            (0, 42),
            (1, 42),
            (2, 42),
            (4093, 64),
            (4094, 64),
            (4095, 64),
        ];
        let snapshot = encode_snapshot(section, &entries);
        let wire = snapshot.wire_data(true);
        assert_eq!(&wire[..2], &[2, 0]);
        assert_eq!(&wire[14..16], &[0, 2]);
        assert_eq!(
            &wire[16..],
            &[0, 0, 0, 3, 0, 0, 0, 42, 15, 253, 0, 3, 0, 0, 0, 64]
        );
        assert_eq!(snapshot.wire_data(false), payload(section, true, &entries));
    }

    #[test]
    fn sparse_snapshots_keep_the_smaller_entry_encoding() {
        let section = Vector3::new(0, 0, 0);
        let entries = [(0, 42), (4095, 64)];
        assert_eq!(
            encode_snapshot(section, &entries).wire_data(true),
            payload(section, true, &entries)
        );
    }

    #[test]
    fn capability_requires_the_exact_protocol_and_negotiated_bits() {
        let channel = "moddedmc:negotiate";
        assert_eq!(negotiated(channel, &[0, 1, 0, 0, 0, 32]), (true, false));
        assert_eq!(negotiated(channel, &[0, 1, 0, 0, 0, 160]), (true, true));
        assert_eq!(negotiated(channel, &[0, 1, 0, 0, 0, 128]), (false, false));
        assert_eq!(
            negotiated("other:negotiate", &[0, 1, 0, 0, 0, 160]),
            (false, false)
        );
        assert_eq!(negotiated(channel, &[0, 1, 32]), (false, false));
    }
}
