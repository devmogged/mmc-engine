use std::sync::{MutexGuard, PoisonError};

use pumpkin_protocol::{
    codec::var_int::VarInt,
    java::client::play::{CMapItemData, MapPatch},
};
use rustc_hash::FxHashMap;

use super::{ClientPlatform, Player};
use crate::world::map::MapData;

#[derive(Default)]
pub(super) struct MapReceipts {
    pub(super) hands: [Option<(i32, u64)>; 2],
    frames: FxHashMap<i32, (u64, u64)>,
}

impl MapReceipts {
    /// A rejected packet must leave the last successful receipt intact.
    fn queue_frame(&mut self, id: i32, revision: (u64, u64), send: impl FnOnce(bool) -> bool) {
        let previous = self.frames.get(&id);
        if previous != Some(&revision) && send(previous.is_none_or(|old| old.0 != revision.0)) {
            self.frames.insert(id, revision);
        }
    }
}

impl Player {
    pub(super) fn map_receipts(&self) -> MutexGuard<'_, MapReceipts> {
        self.map_receipts
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn send_framed_map(&self, id: i32, map: &MapData) {
        let ClientPlatform::Java(client) = self.client.as_ref() else {
            return;
        };
        let revision = (map.raster_revision(), map.decoration_revision);
        self.map_receipts().queue_frame(id, revision, |raster| {
            let icons = map.decoration_icons().collect::<Vec<_>>();
            let packet = CMapItemData {
                map_id: VarInt(id),
                scale: map.scale,
                tracking_position: map.tracking_position,
                locked: map.locked,
                icons: Some(&icons),
                data: raster.then_some(MapPatch {
                    columns: 128,
                    rows: 128,
                    x: 0,
                    z: 0,
                    data: &*map.colors,
                }),
            };
            client
                .serialize_packet(&packet)
                .is_ok_and(|bytes| client.try_enqueue_packet_data(bytes))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::MapReceipts;

    #[test]
    fn frame_retries_failed_delivery_and_sends_only_changed_data() {
        let mut receipts = MapReceipts::default();
        let mut patches = Vec::new();
        for (revision, accepted) in [
            ((0, 0), false),
            ((0, 0), true),
            ((0, 0), true),
            ((0, 1), false),
            ((0, 1), true),
            ((1, 1), true),
        ] {
            receipts.queue_frame(42, revision, |raster| {
                patches.push(raster);
                accepted
            });
        }
        assert_eq!(patches, [true, true, false, false, true]);
        let mut reconnected = MapReceipts::default();
        reconnected.queue_frame(42, (1, 1), |raster| {
            patches.push(raster);
            true
        });
        assert_eq!(patches.len(), 6);
        assert_eq!(patches.last(), Some(&true));
    }
}
