use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{BlastPhase, BlockInteraction, MAX_QUEUED_POWER, QueuedExplosion, RAY_COUNT};

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(in crate::world) struct BlastRequest {
    pub center: [f64; 3],
    pub power: f32,
    pub fire: bool,
    pub source: Option<Uuid>,
    pub interaction: BlockInteraction,
}

impl BlastRequest {
    pub(super) fn valid(self) -> bool {
        self.center.iter().all(|coordinate| coordinate.is_finite())
            && self.power > 64.0
            && self.power <= MAX_QUEUED_POWER
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct BlastSnapshot {
    pub request: BlastRequest,
    pub phase: SnapshotPhase,
}

#[derive(Deserialize, Serialize)]
pub(super) enum SnapshotPhase {
    Start,
    Rays {
        next: usize,
        resistance: Vec<([i32; 3], f32)>,
        positions: Vec<[i32; 3]>,
    },
    Entities {
        positions: Vec<[i32; 3]>,
        ordinary: VecDeque<Uuid>,
        multipart: VecDeque<Uuid>,
    },
    Terrain {
        positions: Vec<[i32; 3]>,
        next: usize,
    },
    Fire {
        positions: Vec<[i32; 3]>,
        next: usize,
    },
    Finished,
}

impl BlastSnapshot {
    pub(super) fn into_job(self, id: Uuid) -> Option<QueuedExplosion> {
        if !self.request.valid() || id.is_nil() {
            return None;
        }
        let phase = match self.phase {
            SnapshotPhase::Start => BlastPhase::Rays {
                next: 0,
                resistance: rustc_hash::FxHashMap::default(),
                positions: rustc_hash::FxHashSet::default(),
            },
            SnapshotPhase::Rays {
                next,
                resistance,
                positions,
            } if next < RAY_COUNT => BlastPhase::Rays {
                next,
                resistance: resistance
                    .into_iter()
                    .map(|(pos, amount)| (point(pos), amount))
                    .collect(),
                positions: positions.into_iter().map(point).collect(),
            },
            SnapshotPhase::Entities {
                positions,
                ordinary,
                multipart,
            } => BlastPhase::Entities {
                positions: positions.into_iter().map(point).collect(),
                ordinary,
                multipart,
            },
            SnapshotPhase::Terrain { positions, next } if next <= positions.len() => {
                BlastPhase::Terrain {
                    positions: positions.into_iter().map(point).collect(),
                    next,
                }
            }
            SnapshotPhase::Fire { positions, next } if next <= positions.len() => {
                BlastPhase::Fire {
                    positions: positions.into_iter().map(point).collect(),
                    next,
                }
            }
            _ => return None,
        };
        Some(QueuedExplosion {
            id,
            request: self.request,
            phase,
        })
    }
}

impl QueuedExplosion {
    pub(super) fn snapshot(&self) -> BlastSnapshot {
        let phase = match &self.phase {
            BlastPhase::Rays {
                next,
                resistance,
                positions,
            } => SnapshotPhase::Rays {
                next: *next,
                resistance: resistance
                    .iter()
                    .map(|(&pos, &amount)| (coords(pos), amount))
                    .collect(),
                positions: positions.iter().copied().map(coords).collect(),
            },
            BlastPhase::Entities {
                positions,
                ordinary,
                multipart,
            } => SnapshotPhase::Entities {
                positions: positions.iter().copied().map(coords).collect(),
                ordinary: ordinary.clone(),
                multipart: multipart.clone(),
            },
            BlastPhase::Terrain { positions, next } => SnapshotPhase::Terrain {
                positions: positions.iter().copied().map(coords).collect(),
                next: *next,
            },
            BlastPhase::Fire { positions, next } => SnapshotPhase::Fire {
                positions: positions.iter().copied().map(coords).collect(),
                next: *next,
            },
        };
        BlastSnapshot {
            request: self.request,
            phase,
        }
    }
}

const fn point([x, y, z]: [i32; 3]) -> BlockPos {
    BlockPos(Vector3::new(x, y, z))
}

const fn coords(pos: BlockPos) -> [i32; 3] {
    [pos.0.x, pos.0.y, pos.0.z]
}

pub(super) fn job_path(directory: &Path, id: Uuid) -> PathBuf {
    directory.join(format!("{id}.json"))
}

pub(super) fn write(path: &Path, snapshot: &BlastSnapshot) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    let mut writer = BufWriter::new(temporary.as_file_mut());
    serde_json::to_writer(&mut writer, snapshot)?;
    writer.flush()?;
    drop(writer);
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(super) fn read(path: &Path) -> io::Result<BlastSnapshot> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
}

pub(super) fn recover(directory: &Path) -> VecDeque<QueuedExplosion> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return VecDeque::new(),
        Err(error) => {
            tracing::error!(
                "Cannot recover queued blasts from {}: {error}",
                directory.display()
            );
            return VecDeque::new();
        }
    };
    let mut jobs = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        let snapshot = match read(&path) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::error!("Cannot read queued blast {id}: {error}");
                continue;
            }
        };
        if !matches!(snapshot.phase, SnapshotPhase::Finished) {
            if let Some(job) = snapshot.into_job(id) {
                jobs.push((
                    entry.metadata().ok().and_then(|meta| meta.created().ok()),
                    job,
                ));
            } else {
                tracing::error!("Invalid saved queued blast {id}");
            }
        }
    }
    jobs.sort_by_key(|(created, job)| (*created, job.id));
    jobs.into_iter().map(|(_, job)| job).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_jobs_resume_and_finished_jobs_remain_deduplicated() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let id = Uuid::new_v4();
        let queue = super::super::ExplosionQueue::open(dir.path());
        let path = job_path(&queue.directory, id);
        let request = BlastRequest {
            center: [1.5, 2.0, 3.5],
            power: 1453.0,
            fire: true,
            source: Some(Uuid::new_v4()),
            interaction: BlockInteraction::DestroyWithDecay,
        };
        assert!(queue.queue(id, request));
        assert!(queue.queue(
            id,
            BlastRequest {
                power: 70.0,
                ..request
            }
        ));
        let mut recovered = recover(&queue.directory);
        assert_eq!(recovered.len(), 1);
        let job = recovered
            .pop_front()
            .ok_or_else(|| io::Error::other("recover accepted request"))?;
        assert_eq!(job.request.center, request.center);
        assert_eq!(job.request.source, request.source);
        assert!(matches!(job.phase, BlastPhase::Rays { next: 0, .. }));

        let positions = vec![[1, 2, 3], [4, 5, 6]];
        write(
            &path,
            &BlastSnapshot {
                request,
                phase: SnapshotPhase::Terrain { positions, next: 1 },
            },
        )?;
        let job = recover(&queue.directory)
            .pop_front()
            .ok_or_else(|| io::Error::other("recover terrain cursor"))?;
        assert!(matches!(job.phase, BlastPhase::Terrain { next: 1, .. }));

        write(
            &path,
            &BlastSnapshot {
                request,
                phase: SnapshotPhase::Finished,
            },
        )?;
        assert!(recover(&queue.directory).is_empty());
        assert_eq!(read(&path)?.request.source, request.source);
        Ok(())
    }
}
