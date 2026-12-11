use std::cell::RefCell;
use std::sync::Arc;

use pumpkin_data::{Block, BlockDirection, BlockId, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use tracing::error;

use super::World;

/// Default limit for Vanilla for updating neighbors
const MAX_CHAINED_UPDATES: usize = 1_000_000;

#[derive(Clone, Copy)]
enum UpdateKind {
    Neighbor {
        position: BlockPos,
        source_position: BlockPos,
        source_block: BlockId,
        include_fluid: bool,
    },
    Shape {
        position: BlockPos,
        direction: BlockDirection,
        neighbor_position: BlockPos,
        neighbor_state_id: BlockStateId,
        flags: BlockFlags,
    },
}

impl UpdateKind {
    const fn position(&self) -> &BlockPos {
        match self {
            Self::Neighbor { position, .. } | Self::Shape { position, .. } => position,
        }
    }
}

const MAX_RETAINED_STACK_CAPACITY: usize = 4096;

struct QueuedUpdate<W> {
    /// `None` reuses the active cascade's primary world without cloning `Arc<World>`.
    world: Option<W>,
    kind: UpdateKind,
}

struct UpdateStack<W> {
    /// Pointer identity of the active cascade's primary world (`0` when idle).
    primary_world_id: usize,
    remaining: Vec<QueuedUpdate<W>>,
    staged: Vec<QueuedUpdate<W>>,
    submitted: usize,
    limit: usize,
    gave_up: bool,
    active: bool,
}

impl<W: Clone> UpdateStack<W> {
    const fn new(limit: usize) -> Self {
        Self {
            primary_world_id: 0,
            remaining: Vec::new(),
            staged: Vec::new(),
            submitted: 0,
            limit,
            gave_up: false,
            active: false,
        }
    }

    fn reset(&mut self, limit: usize) {
        self.primary_world_id = 0;
        self.remaining.clear();
        self.staged.clear();
        if self.remaining.capacity() > MAX_RETAINED_STACK_CAPACITY {
            self.remaining.shrink_to(MAX_RETAINED_STACK_CAPACITY);
        }
        if self.staged.capacity() > MAX_RETAINED_STACK_CAPACITY {
            self.staged.shrink_to(MAX_RETAINED_STACK_CAPACITY);
        }
        self.submitted = 0;
        self.limit = limit;
        self.gave_up = false;
        self.active = false;
    }

    fn stage_with(&mut self, world: &W, world_id: usize, kinds: impl Iterator<Item = UpdateKind>) {
        let is_primary = if self.primary_world_id == 0 {
            self.primary_world_id = world_id;
            true
        } else {
            self.primary_world_id == world_id
        };
        for kind in kinds {
            if self.submitted >= self.limit {
                if !self.gave_up {
                    self.gave_up = true;
                    error!(
                        "block updates chained beyond {}, updates starting at {} have been skipped",
                        self.limit,
                        kind.position()
                    );
                }
                return;
            }
            self.submitted += 1;
            self.staged.push(QueuedUpdate {
                world: if is_primary {
                    None
                } else {
                    Some(world.clone())
                },
                kind,
            });
        }
    }

    fn promote_staged(&mut self) {
        // pass in newly submitted updates to be run before older siblings
        self.remaining.extend(self.staged.drain(..).rev());
    }
}

// allow each Rayon worker to drain its cascade while reusing Vec buffers across cascades
thread_local! {
    static PENDING_UPDATES: RefCell<UpdateStack<Arc<World>>> =
        const { RefCell::new(UpdateStack::new(MAX_CHAINED_UPDATES)) };
}

struct CascadeGuard;

impl Drop for CascadeGuard {
    fn drop(&mut self) {
        let _ = PENDING_UPDATES.try_with(|pending| pending.borrow_mut().reset(MAX_CHAINED_UPDATES));
    }
}

pub(super) fn update_neighbors_at(
    world: &Arc<World>,
    position: &BlockPos,
    source_block: &Block,
    except: Option<BlockDirection>,
) {
    let source_block = source_block.id;
    let source_position = *position;
    submit(
        world,
        BlockDirection::update_order()
            .into_iter()
            .filter(|direction| except != Some(*direction))
            .map(|direction| UpdateKind::Neighbor {
                position: position.offset(direction.to_offset()),
                source_position,
                source_block,
                include_fluid: true,
            }),
    );
}

pub(super) fn update_neighbor(world: &Arc<World>, position: &BlockPos, source_block: &Block) {
    submit(
        world,
        std::iter::once(UpdateKind::Neighbor {
            position: *position,
            source_position: *position,
            source_block: source_block.id,
            include_fluid: false,
        }),
    );
}

pub(super) fn update_neighbors_in_front(
    world: &Arc<World>,
    front_pos: &BlockPos,
    source_block: &Block,
    except: BlockDirection,
) {
    let source_block = source_block.id;
    let front = *front_pos;
    let first = std::iter::once(UpdateKind::Neighbor {
        position: front,
        source_position: front,
        source_block,
        include_fluid: false,
    });
    let rest = BlockDirection::update_order()
        .into_iter()
        .filter(move |direction| *direction != except)
        .map(move |direction| UpdateKind::Neighbor {
            position: front.offset(direction.to_offset()),
            source_position: front,
            source_block,
            include_fluid: true,
        });
    submit(world, first.chain(rest));
}

pub(super) fn update_neighbors_batch(
    world: &Arc<World>,
    positions: &[BlockPos],
    source_block: &Block,
) {
    if positions.is_empty() {
        return;
    }
    let source_block = source_block.id;
    submit(
        world,
        positions.iter().map(|&position| UpdateKind::Neighbor {
            position,
            source_position: position,
            source_block,
            include_fluid: false,
        }),
    );
}

pub(super) fn update_shape(
    world: &Arc<World>,
    position: &BlockPos,
    direction: BlockDirection,
    flags: BlockFlags,
) {
    let neighbor_position = position.offset(direction.to_offset());
    // captures the source state when an update is submitted
    let neighbor_state_id = world.get_block_state_id(&neighbor_position);
    update_shape_with_state(
        world,
        position,
        direction,
        neighbor_position,
        neighbor_state_id,
        flags,
    );
}

pub(super) fn update_shape_with_state(
    world: &Arc<World>,
    position: &BlockPos,
    direction: BlockDirection,
    neighbor_position: BlockPos,
    neighbor_state_id: BlockStateId,
    flags: BlockFlags,
) {
    submit(
        world,
        std::iter::once(UpdateKind::Shape {
            position: *position,
            direction,
            neighbor_position,
            neighbor_state_id,
            flags,
        }),
    );
}

pub(super) fn update_shapes_around(
    world: &Arc<World>,
    position: &BlockPos,
    neighbor_state_id: BlockStateId,
    flags: BlockFlags,
) {
    let neighbor_position = *position;
    submit(
        world,
        BlockDirection::abstract_block_update_order()
            .into_iter()
            .map(|direction| UpdateKind::Shape {
                position: neighbor_position.offset(direction.to_offset()),
                direction: direction.opposite(),
                neighbor_position,
                neighbor_state_id,
                flags,
            }),
    );
}

#[cfg(test)]
fn cascade_in_progress() -> bool {
    PENDING_UPDATES.with(|pending| pending.borrow().active)
}

fn submit(world: &Arc<World>, updates: impl Iterator<Item = UpdateKind>) {
    let world_id = Arc::as_ptr(world) as usize;
    let already_active = PENDING_UPDATES.with(|pending| {
        let mut stack = pending.borrow_mut();
        if stack.active {
            stack.stage_with(world, world_id, updates);
            true
        } else {
            stack.reset(MAX_CHAINED_UPDATES);
            stack.active = true;
            stack.stage_with(world, world_id, updates);
            stack.promote_staged();
            false
        }
    });
    if already_active {
        return;
    }

    let _guard = CascadeGuard;
    run_cascade(world);
}

fn run_cascade(primary_world: &Arc<World>) {
    loop {
        let update = PENDING_UPDATES.with(|pending| {
            let mut stack = pending.borrow_mut();
            if !stack.staged.is_empty() {
                stack.promote_staged();
            }
            stack.remaining.pop()
        });
        let Some(update) = update else {
            break;
        };
        execute(primary_world, update);
    }
}

fn execute(primary_world: &Arc<World>, update: QueuedUpdate<Arc<World>>) {
    let QueuedUpdate { world, kind } = update;
    let world = world.as_ref().unwrap_or(primary_world);
    match kind {
        UpdateKind::Neighbor {
            position,
            source_position,
            source_block,
            include_fluid,
        } => {
            world.execute_neighbor_update(
                &position,
                &source_position,
                source_block.to_block(),
                include_fluid,
            );
        }
        UpdateKind::Shape {
            position,
            direction,
            neighbor_position,
            neighbor_state_id,
            flags,
        } => {
            world.execute_shape_update(
                &position,
                direction,
                &neighbor_position,
                neighbor_state_id,
                flags,
            );
        }
    }
}
