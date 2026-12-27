//! Bounded, read-only inspection of one deliberately copied synthetic entity-region artifact.
//!
//! This uses the existing Pump v2/v3 region decoders and strict named Java NBT reader. It never
//! opens a live world, loads configuration, repairs a region or writes anything. Results describe
//! saved records, not the live entity registry, and cannot establish a same-tick live count.

use std::{io, path::Path};

use pumpkin_nbt::{Nbt, compound::NbtCompound, tag::NbtTag};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::chunk::{
    format::{
        anvil::{CHUNK_COUNT, WORLD_DATA_VERSION},
        pump_v2::{
            self, GROUP_ENTRY_BYTES_V3, HEADER_BYTES_V3, PRESENCE_BYTES_V3, SIGNATURE_V2,
            SIGNATURE_V3, V2Chunk, V3GroupEntry,
        },
    },
    io::converter::{RegionFormat, parse_region_file_name},
};

#[cfg(unix)]
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 32 * 1024 * 1024;
const MAX_RECORDS: usize = 4096;
const MAX_PASSENGER_DEPTH: usize = 16;
#[cfg(unix)]
const SCRATCH_PREFIX: &str = "mmc-saved-entity-inspect-";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn is_identifier(id: &str) -> bool {
    let Some((namespace, path)) = id.split_once(':') else {
        return false;
    };
    id.len() <= 128
        && !namespace.is_empty()
        && !path.is_empty()
        && namespace.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
        })
        && path.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b'/')
        })
}

fn marker_name_is_valid(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_sha256(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(unix)]
fn read_snapshot(path: &Path, expected_sha256: &str) -> io::Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    use std::{
        fs::{self, File},
        io::Read,
        os::unix::fs::MetadataExt,
    };

    // This is an explicitly private, caller-created scratch location under the existing temp
    // directory. Only a direct read-only regular file with a single link is admissible.
    let temp = std::env::temp_dir();
    let parent = path.parent().ok_or_else(|| invalid("missing scratch parent"))?;
    let scratch_name = parent
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(SCRATCH_PREFIX))
        .ok_or_else(|| invalid("expected a private synthetic scratch directory"))?;
    if scratch_name.is_empty()
        || !temp.is_absolute()
        || !path.is_absolute()
        || parent.parent() != Some(temp.as_path())
        || temp.canonicalize()? != temp
        || path.canonicalize()? != path
    {
        return Err(invalid("inspection path must be a direct, unlinked scratch file"));
    }

    let parent_meta = fs::symlink_metadata(parent)?;
    let named_meta = fs::symlink_metadata(path)?;
    if !parent_meta.is_dir()
        || parent_meta.mode() & 0o077 != 0
        || !named_meta.is_file()
        || named_meta.mode() & 0o222 != 0
        || named_meta.nlink() != 1
        || named_meta.uid() != parent_meta.uid()
        || named_meta.len() == 0
        || named_meta.len() > MAX_FILE_BYTES
    {
        return Err(invalid("scratch directory or artifact metadata is inadmissible"));
    }

    let file = File::open(path)?;
    let same_file = |meta: &fs::Metadata| {
        meta.is_file()
            && meta.dev() == named_meta.dev()
            && meta.ino() == named_meta.ino()
            && meta.uid() == named_meta.uid()
            && meta.nlink() == 1
            && meta.mode() & 0o222 == 0
            && meta.len() == named_meta.len()
    };
    if !same_file(&file.metadata()?) {
        return Err(invalid("scratch artifact changed before reading"));
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != named_meta.len()
        || !same_file(&file.metadata()?)
        || !same_file(&fs::symlink_metadata(path)?)
        || format!("{:x}", Sha256::digest(&bytes)) != expected_sha256
    {
        return Err(invalid("scratch artifact bytes do not match the selected digest"));
    }
    // Everything subsequently decoded comes from this verified immutable memory snapshot.
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_snapshot(_path: &Path, _expected_sha256: &str) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "saved entity inspection requires a Unix private scratch file",
    ))
}

fn chunk_coords(region: [i32; 2], slot: usize) -> io::Result<[i32; 2]> {
    let coordinate = |r: i32, offset: usize| {
        r.checked_mul(32)
            .and_then(|base| base.checked_add(offset as i32))
            .ok_or_else(|| invalid("region coordinates are out of range"))
    };
    Ok([coordinate(region[0], slot % 32)?, coordinate(region[1], slot / 32)?])
}

struct DecodedRegion {
    chunks: Vec<V2Chunk>,
    slots: [bool; CHUNK_COUNT],
    bytes: usize,
}

impl Default for DecodedRegion {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            slots: [false; CHUNK_COUNT],
            bytes: 0,
        }
    }
}

impl DecodedRegion {
    fn add(&mut self, chunk: V2Chunk) -> io::Result<()> {
        let slot = usize::from(chunk.index);
        if slot >= CHUNK_COUNT || self.slots[slot] {
            return Err(invalid("duplicate or out-of-range region slot"));
        }
        self.bytes = self
            .bytes
            .checked_add(chunk.payload.len())
            .ok_or_else(|| invalid("decoded entity payload limit exceeded"))?;
        if chunk.payload.is_empty()
            || chunk.payload.len() > MAX_CHUNK_BYTES
            || self.bytes > MAX_DECODED_BYTES
        {
            return Err(invalid("decoded entity payload limit exceeded"));
        }
        self.slots[slot] = true;
        self.chunks.push(chunk);
        Ok(())
    }
}

fn decode_v3_snapshot(raw: &[u8], region: [i32; 2]) -> io::Result<DecodedRegion> {
    let header: &[u8; HEADER_BYTES_V3] = raw
        .get(..HEADER_BYTES_V3)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| invalid("truncated Pump v3 header"))?;
    let shift = header[16];
    if !(2..=5).contains(&shift) {
        return Err(invalid("invalid Pump v3 group shift"));
    }
    let table_end =
        HEADER_BYTES_V3 + PRESENCE_BYTES_V3 + pump_v2::v3_group_count(shift) * GROUP_ENTRY_BYTES_V3;
    let table = raw
        .get(HEADER_BYTES_V3..table_end)
        .ok_or_else(|| invalid("truncated Pump v3 index"))?;
    let index = pump_v2::parse_v3_header_and_index(header, table, raw.len() as u64)
        .map_err(|_| invalid("invalid Pump v3 header/index"))?;
    if [index.region_x, index.region_z] != region
        || pump_v2::encode_v3_header_and_index(&index).as_slice() != &raw[..table_end]
    {
        return Err(invalid("Pump v3 index is not the selected canonical region"));
    }

    let mut decoded = DecodedRegion::default();
    let mut cursor = table_end;
    for (gid, entry) in index.groups.iter().enumerate() {
        if entry.chunk_count == 0 {
            if *entry != V3GroupEntry::default() {
                return Err(invalid("noncanonical empty Pump v3 group"));
            }
            continue;
        }
        let end = cursor
            .checked_add(entry.compressed_len as usize)
            .ok_or_else(|| invalid("invalid Pump v3 group length"))?;
        if entry.offset != cursor as u64 {
            return Err(invalid("Pump v3 groups overlap or leave unaccounted bytes"));
        }
        let body = raw
            .get(cursor..end)
            .ok_or_else(|| invalid("truncated Pump v3 group"))?;
        let chunks = pump_v2::decode_v3_group(entry, body)
            .map_err(|_| invalid("invalid Pump v3 group payload"))?;
        if chunks.len() != usize::from(entry.chunk_count) {
            return Err(invalid("Pump v3 group count does not match its index"));
        }
        for chunk in chunks {
            let slot = usize::from(chunk.index);
            if !index.has_slot(slot) || pump_v2::v3_group_id(slot, shift) != gid {
                return Err(invalid("Pump v3 group does not match its presence index"));
            }
            decoded.add(chunk)?;
        }
        cursor = end;
    }
    if cursor != raw.len()
        || decoded.slots.iter().enumerate().any(|(slot, seen)| *seen != index.has_slot(slot))
    {
        return Err(invalid("Pump v3 presence or file length does not match decoded groups"));
    }
    Ok(decoded)
}

fn decode_snapshot(raw: &[u8], region: [i32; 2]) -> io::Result<(u8, DecodedRegion)> {
    if raw.starts_with(&SIGNATURE_V3) {
        return Ok((3, decode_v3_snapshot(raw, region)?));
    }
    if raw.starts_with(&SIGNATURE_V2) {
        let file = pump_v2::decode_region(raw).map_err(|_| invalid("invalid Pump v2 region"))?;
        if [file.region_x, file.region_z] != region || raw.get(19) != Some(&0) {
            return Err(invalid("Pump v2 header is not the selected region"));
        }
        let mut decoded = DecodedRegion::default();
        for chunk in file.chunks {
            decoded.add(chunk)?;
        }
        return Ok((2, decoded));
    }
    Err(invalid("unsupported Pump entity region version (expected v2 or v3)"))
}

fn item_summary(record: &NbtCompound, marker: Option<&str>) -> io::Result<Value> {
    let item = record.get_compound("Item").ok_or_else(|| invalid("item record has no Item"))?;
    let id = item
        .get_string("id")
        .filter(|id| is_identifier(id))
        .ok_or_else(|| invalid("invalid saved item identifier"))?;
    let count = item
        .get_int("count")
        .filter(|count| (1..=99).contains(count))
        .ok_or_else(|| invalid("invalid saved item count"))?;
    let components = item
        .get_compound("components")
        .ok_or_else(|| invalid("saved Item components are not a compound"))?;
    let mut summary = json!({"id": id, "count": count});
    if let Some(key) = marker {
        let custom_data = match components.get("minecraft:custom_data") {
            None => None,
            Some(NbtTag::Compound(data)) => Some(data),
            Some(_) => return Err(invalid("saved Item custom_data is not a compound")),
        };
        let value = match custom_data.and_then(|data| data.get(key)) {
            None => None,
            Some(NbtTag::Int(value)) => Some(*value),
            Some(_) => return Err(invalid("selected saved item marker is not an int")),
        };
        summary["marker"] = json!(value);
    }
    Ok(summary)
}

struct Selection<'a> {
    entity_type: &'a str,
    uuid: Option<Uuid>,
    marker: Option<&'a str>,
}

#[derive(Default)]
struct Scan {
    total_records: usize,
    rows: Vec<Value>,
}

impl Scan {
    fn record(
        &mut self,
        tag: &NbtTag,
        chunk: [i32; 2],
        depth: usize,
        selection: &Selection<'_>,
    ) -> io::Result<()> {
        self.total_records += 1;
        if self.total_records > MAX_RECORDS || depth > MAX_PASSENGER_DEPTH {
            return Err(invalid("saved entity record or passenger depth limit exceeded"));
        }
        let NbtTag::Compound(record) = tag else {
            return Err(invalid("saved entity record is not a compound"));
        };
        let id = record
            .get_string("id")
            .filter(|id| is_identifier(id))
            .ok_or_else(|| invalid("invalid saved entity type"))?;
        let uuid = record
            .get_uuid("UUID")
            .ok_or_else(|| invalid("invalid saved entity UUID"))?;
        let Some([NbtTag::Double(x), NbtTag::Double(y), NbtTag::Double(z)]) =
            record.get_list("Pos")
        else {
            return Err(invalid("invalid saved entity Pos"));
        };
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return Err(invalid("non-finite saved entity Pos"));
        }
        let matches = id == selection.entity_type && selection.uuid.is_none_or(|selected| selected == uuid);
        let item = if id == "minecraft:item" {
            Some(item_summary(record, selection.marker.filter(|_| matches))?)
        } else {
            None
        };
        if matches {
            let mut row = json!({
                "entity_type": id,
                "uuid": uuid.to_string(),
                "chunk": chunk,
                "passenger_depth": depth,
                "position": [x, y, z]
            });
            if let Some(item) = item {
                row["item"] = item;
            }
            // Do not deduplicate saved UUIDs: repeated stored records are evidence in their own right.
            self.rows.push(row);
        }

        if let Some(passengers) = record.get("Passengers") {
            let NbtTag::List(passengers) = passengers else {
                return Err(invalid("saved Passengers is not a list"));
            };
            for passenger in passengers {
                self.record(passenger, chunk, depth + 1, selection)?;
            }
        }
        Ok(())
    }

    fn chunk(&mut self, payload: &[u8], chunk: [i32; 2], selection: &Selection<'_>) -> io::Result<()> {
        let root = Nbt::read_strict_java(payload)
            .map_err(|_| invalid("malformed complete named Java entity NBT"))?;
        if !root.name.is_empty()
            || root.child_tags.len() != 3
            || root.get_int("DataVersion") != Some(WORLD_DATA_VERSION)
            || root.get_int_array("Position") != Some(chunk.as_slice())
            || root.get("Position-X").is_some()
            || root.get("Position-Z").is_some()
        {
            return Err(invalid("unexpected current native entity chunk envelope"));
        }
        let Some(NbtTag::List(entities)) = root.get("Entities") else {
            return Err(invalid("saved entity chunk has no explicit Entities list"));
        };
        for tag in entities {
            self.record(tag, chunk, 0, selection)?;
        }
        Ok(())
    }
}

/// Inspect one digest-pinned, current native synthetic entity-region scratch artifact.
///
/// The caller must explicitly copy an authorized artifact into a private direct child of the
/// system temp directory named `mmc-saved-entity-inspect-*`, make the copy read-only, and pass the
/// known digest. No path discovery, live-world loading or NBT export is performed. Only exact
/// selected saved entity type/optional UUID, finite position and item ID/count/optional integer
/// marker are reported. Legacy v1, noncurrent NBT envelopes and unsupported forms fail closed.
pub fn inspect_saved_entities(
    path: &Path,
    expected_sha256: &str,
    entity_type: &str,
    uuid: Option<&str>,
    marker: Option<&str>,
) -> io::Result<String> {
    if !valid_sha256(expected_sha256)
        || !is_identifier(entity_type)
        || marker.is_some_and(|key| entity_type != "minecraft:item" || !marker_name_is_valid(key))
    {
        return Err(invalid("invalid selected SHA-256, entity identifier or marker"));
    }
    let uuid = uuid
        .map(|value| {
            Uuid::parse_str(value)
                .ok()
                .filter(|uuid| uuid.to_string() == value)
                .ok_or_else(|| invalid("invalid canonical selected UUID"))
        })
        .transpose()?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("missing region filename"))?;
    let Some((region, RegionFormat::Pump)) = parse_region_file_name(name) else {
        return Err(invalid("expected a Pump entity region filename"));
    };
    if name != format!("r.{}.{}.pump", region.x, region.y) {
        return Err(invalid("noncanonical Pump region filename"));
    }
    let region = [region.x, region.y];
    // Check both extremal chunks even if the selected region contains no saved chunks.
    chunk_coords(region, 0)?;
    chunk_coords(region, CHUNK_COUNT - 1)?;
    let raw = read_snapshot(path, expected_sha256)?;
    let (version, mut decoded) = decode_snapshot(&raw, region)?;
    decoded.chunks.sort_unstable_by_key(|chunk| chunk.index);
    let selection = Selection {
        entity_type,
        uuid,
        marker,
    };
    let mut scan = Scan::default();
    for chunk in &decoded.chunks {
        scan.chunk(
            &chunk.payload,
            chunk_coords(region, usize::from(chunk.index))?,
            &selection,
        )?;
    }
    serde_json::to_string(&json!({
        "scope": "saved_synthetic_entity_region_only",
        "live_count_verified": false,
        "sha256": expected_sha256,
        "pump_version": version,
        "region": region,
        "saved_chunks": decoded.chunks.len(),
        "total_saved_records_including_passengers": scan.total_records,
        "selected_entity_type": entity_type,
        "selected_uuid": uuid.map(|value| value.to_string()),
        "selected_item_marker": marker,
        "matched_saved_records": scan.rows.len(),
        "records": scan.rows
    }))
    .map_err(io::Error::other)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use bytes::Bytes;
    use pumpkin_util::math::vector2::Vector2;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
    };

    use crate::chunk::{format::pump::PumpFile, io::RegionFile};

    fn item_record() -> NbtTag {
        let mut data = NbtCompound::new();
        data.put_int("PaidMarker", 8841);
        let mut components = NbtCompound::new();
        components.put_compound("minecraft:custom_data", data);
        let mut item = NbtCompound::new();
        item.put_string("id", "minecraft:diamond".to_owned());
        item.put_int("count", 3);
        item.put_compound("components", components);
        let mut record = NbtCompound::new();
        record.put_string("id", "minecraft:item".to_owned());
        record.put_uuid("UUID", Uuid::from_u128(17));
        record.put("Pos", NbtTag::List(vec![1024.5_f64.into(), 100.0_f64.into(), 1025.5_f64.into()]));
        record.put_compound("Item", item);
        NbtTag::Compound(record)
    }

    fn envelope(position: [i32; 2], records: Vec<NbtTag>) -> Bytes {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", WORLD_DATA_VERSION);
        root.put("Position", NbtTag::IntArray(position.to_vec()));
        root.put_list("Entities", records);
        Nbt::from(root).write()
    }

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::Builder::new().prefix(SCRATCH_PREFIX).tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("r.2.2.pump");
        (dir, path)
    }

    fn actual_region(path: &Path, payload: Bytes) -> (Vec<u8>, String) {
        let mut region = PumpFile::open_v2(path, Vector2::new(2, 2)).unwrap();
        region.stage_chunk(0, PumpFile::encode_chunk(payload, &()).unwrap());
        region.flush(true).unwrap();
        drop(region);
        fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
        let bytes = fs::read(path).unwrap();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        (bytes, sha)
    }

    #[test]
    fn current_writer_snapshot_is_read_only_and_keeps_selected_record_custody() {
        let (_dir, path) = scratch();
        let (before, sha) = actual_region(&path, envelope([64, 64], vec![item_record()]));
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let result = inspect_saved_entities(&path, &sha, "minecraft:item", None, Some("PaidMarker")).unwrap();
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["pump_version"], 3);
        assert_eq!(result["live_count_verified"], false);
        assert_eq!(result["saved_chunks"], 1);
        assert_eq!(result["matched_saved_records"], 1);
        assert_eq!(result["records"][0]["uuid"], Uuid::from_u128(17).to_string());
        assert_eq!(result["records"][0]["position"], json!([1024.5, 100.0, 1025.5]));
        assert_eq!(result["records"][0]["item"], json!({"id": "minecraft:diamond", "count": 3, "marker": 8841}));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o400);
        assert!(inspect_saved_entities(&path, &"0".repeat(64), "minecraft:item", None, None).is_err());
    }

    #[test]
    fn existing_region_codecs_reject_missing_or_inconsistent_slots() {
        let payload = envelope([64, 64], vec![item_record()]);
        let v2 = pump_v2::encode_region(
            2,
            2,
            &[V2Chunk { index: 0, timestamp: 17, payload: payload.clone() }],
        )
        .unwrap();
        let (version, decoded) = decode_snapshot(&v2, [2, 2]).unwrap();
        assert_eq!(version, 2);
        assert_eq!(decoded.chunks.len(), 1);
        assert_eq!(decoded.chunks[0].payload, payload);
        assert!(decode_snapshot(&v2, [2, 3]).is_err());

        let (_dir, path) = scratch();
        let (v3, _) = actual_region(&path, payload);
        assert!(decode_snapshot(&v3[..v3.len() - 1], [2, 2]).is_err());
        let header: &[u8; HEADER_BYTES_V3] = v3[..HEADER_BYTES_V3].try_into().unwrap();
        let table_end = HEADER_BYTES_V3
            + PRESENCE_BYTES_V3
            + pump_v2::v3_group_count(header[16]) * GROUP_ENTRY_BYTES_V3;
        let mut index = pump_v2::parse_v3_header_and_index(
            header,
            &v3[HEADER_BYTES_V3..table_end],
            v3.len() as u64,
        )
        .unwrap();
        index.set_slot(0, false);
        let mut inconsistent = pump_v2::encode_v3_header_and_index(&index);
        inconsistent.extend_from_slice(&v3[table_end..]);
        assert!(decode_snapshot(&inconsistent, [2, 2]).is_err());
    }

    #[test]
    fn malformed_envelopes_and_linked_or_untrusted_artifacts_fail_closed() {
        let (dir, path) = scratch();
        let (_, sha) = actual_region(&path, envelope([65, 64], vec![item_record()]));
        assert!(inspect_saved_entities(&path, &sha, "minecraft:item", None, None).is_err());
        let linked = dir.path().join("r.2.3.pump");
        symlink(&path, &linked).unwrap();
        assert!(inspect_saved_entities(&linked, &sha, "minecraft:item", None, None).is_err());
        fs::remove_file(&linked).unwrap();
        fs::hard_link(&path, &linked).unwrap();
        assert!(inspect_saved_entities(&path, &sha, "minecraft:item", None, None).is_err());
        fs::remove_file(linked).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(inspect_saved_entities(&path, &sha, "minecraft:item", None, None).is_err());

        let selection = Selection { entity_type: "minecraft:item", uuid: None, marker: None };
        let mut scan = Scan::default();
        let mut wrong = NbtCompound::new();
        wrong.put_int("DataVersion", WORLD_DATA_VERSION);
        wrong.put("Position", NbtTag::IntArray(vec![64, 64]));
        assert!(scan.chunk(&Nbt::from(wrong).write(), [64, 64], &selection).is_err());
        let complete = envelope([64, 64], vec![item_record()]);
        assert!(scan.chunk(&complete[..complete.len() - 1], [64, 64], &selection).is_err());
        assert!(scan.chunk(&envelope([64, 64], vec![NbtTag::Int(1)]), [64, 64], &selection).is_err());
    }

    #[test]
    fn later_malformed_chunk_prevents_any_result_and_duplicate_saved_uuid_is_not_hidden() {
        let (_dir, path) = scratch();
        let mut root = item_record().extract_compound().unwrap().clone();
        root.put_list("Passengers", vec![item_record()]);
        let (_, sha) = actual_region(&path, envelope([64, 64], vec![NbtTag::Compound(root)]));
        let report = inspect_saved_entities(&path, &sha, "minecraft:item", None, None).unwrap();
        let report: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(report["matched_saved_records"], 2);
        assert_eq!(report["records"][0]["uuid"], report["records"][1]["uuid"]);
        assert_eq!(report["records"][0]["passenger_depth"], 0);
        assert_eq!(report["records"][1]["passenger_depth"], 1);

        let (_dir, later) = scratch();
        let mut file = PumpFile::open_v2(&later, Vector2::new(2, 2)).unwrap();
        file.stage_chunk(0, PumpFile::encode_chunk(envelope([64, 64], vec![item_record()]), &()).unwrap());
        file.stage_chunk(1, PumpFile::encode_chunk(envelope([64, 64], Vec::new()), &()).unwrap());
        file.flush(true).unwrap();
        drop(file);
        fs::set_permissions(&later, fs::Permissions::from_mode(0o400)).unwrap();
        let sha = format!("{:x}", Sha256::digest(fs::read(&later).unwrap()));
        assert!(inspect_saved_entities(&later, &sha, "minecraft:item", None, None).is_err());
    }
}
