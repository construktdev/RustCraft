//! What a player sees of the world: selection, order and pacing of the chunks.

use rc_world::ChunkPos;

use crate::link::Outbox;
use crate::packets;
use crate::world::{Pid, World};

/// Edge length of the grid for sent chunks, larger than any view area.
const GRID: i32 = 71;
/// This many of the nearest pending chunks are prepared at the same time.
const WINDOW: usize = 48;

/// Same shape as in the client: a square with rounded corners.
pub fn within(center: ChunkPos, radius: i32, pos: ChunkPos) -> bool {
    let (dx, dz) = ((pos.x - center.x).abs(), (pos.z - center.z).abs());
    let (x, z) = ((dx - 2).max(0), (dz - 2).max(0));
    x * x + z * z < radius * radius
}

/// All chunks of a square with this radius.
pub fn square(center: ChunkPos, radius: i32) -> impl Iterator<Item = ChunkPos> {
    (-radius..=radius).flat_map(move |z| (-radius..=radius).map(move |x| center.offset(x, z)))
}

pub struct View {
    pub center: ChunkPos,
    /// 0 = no view yet
    pub radius: i32,
    /// Radius within which the world around this player is alive
    pub simulated: i32,
    /// Radius within which they see other entities
    pub watching: i32,
    /// Pending chunks, the nearest one is at the end.
    queue: Vec<ChunkPos>,
    sent: Vec<u64>,
    quota: f32,
    rate: f32,
    /// Batches not yet confirmed and how many of them are allowed
    open: i32,
    limit: i32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            center: ChunkPos::default(),
            radius: 0,
            simulated: 0,
            watching: -1,
            queue: Vec::new(),
            sent: vec![0; (GRID * GRID) as usize / 64 + 1],
            quota: 0.0,
            rate: 9.0,
            open: 0,
            limit: 1,
        }
    }
}

impl View {
    fn cell(pos: ChunkPos) -> (usize, u64) {
        let index = (pos.z.rem_euclid(GRID) * GRID + pos.x.rem_euclid(GRID)) as usize;
        (index / 64, 1 << (index % 64))
    }

    pub fn has(&self, pos: ChunkPos) -> bool {
        let (word, bit) = Self::cell(pos);
        self.radius > 0 && within(self.center, self.radius, pos) && self.sent[word] & bit != 0
    }

    fn mark(&mut self, pos: ChunkPos, on: bool) {
        let (word, bit) = Self::cell(pos);
        if on {
            self.sent[word] |= bit;
        } else {
            self.sent[word] &= !bit;
        }
    }

    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// After every batch the client states how many chunks per tick it can handle.
    pub fn acknowledged(&mut self, rate: f32, max: f32) {
        self.open = (self.open - 1).max(0);
        self.rate = rate.clamp(0.01, max);
        self.limit = 10;
        if self.open == 0 {
            self.quota = 1.0;
        }
    }

    /// Moves the view area. `radius` 0 releases it completely.
    pub fn recenter(
        &mut self,
        pid: Pid,
        world: &mut World,
        center: ChunkPos,
        radius: i32,
        simulated: i32,
        out: &mut Outbox,
    ) {
        let (old, old_radius, old_simulated) = (self.center, self.radius, self.simulated);
        if (old, old_radius, old_simulated) == (center, radius, simulated) {
            return;
        }
        if radius > 0 {
            if old_radius != radius {
                out.send(packets::chunk_radius(radius));
            }
            out.send(packets::chunk_center(center));
        }
        // Claim the new first, then release: that way shared chunks stay claimed throughout.
        let inside = |c: ChunkPos, r: i32, pos: ChunkPos| r > 0 && within(c, r, pos);
        if radius > 0 {
            for pos in square(center, radius + 1) {
                if inside(center, radius, pos) && !inside(old, old_radius, pos) {
                    world.retain(pos);
                }
            }
            square(center, simulated).for_each(|pos| world.simulate(pos, 1));
        }
        if old_radius > 0 {
            for pos in square(old, old_radius + 1) {
                if inside(old, old_radius, pos) && !inside(center, radius, pos) {
                    let (word, bit) = Self::cell(pos);
                    if self.sent[word] & bit != 0 {
                        self.mark(pos, false);
                        if let Some(live) = world.live_mut(pos) {
                            live.viewers.retain(|v| *v != pid);
                        }
                        if radius > 0 {
                            out.send(packets::forget_chunk(pos));
                        }
                    }
                    world.release(pos);
                }
            }
            square(old, old_simulated).for_each(|pos| world.simulate(pos, -1));
        }
        (self.center, self.radius, self.simulated) = (center, radius, simulated);
        self.queue.clear();
        if radius > 0 {
            let open = square(center, radius + 1).filter(|pos| within(center, radius, *pos) && !self.has(*pos));
            self.queue = open.collect();
            let distance = |pos: &ChunkPos| {
                let (dx, dz) = (i64::from(pos.x - center.x), i64::from(pos.z - center.z));
                std::cmp::Reverse(dx * dx + dz * dz)
            };
            self.queue.sort_unstable_by_key(distance);
        }
    }

    /// Sends what is ready and what the client can handle.
    pub fn stream(&mut self, pid: Pid, world: &mut World, out: &mut Outbox) {
        if self.queue.is_empty() {
            return;
        }
        self.quota = (self.quota + self.rate).min(self.rate.max(1.0));
        let budget = if self.open < self.limit { self.quota as usize } else { 0 };
        let mut batch = 0;
        let mut kept = Vec::new();
        for _ in 0..WINDOW.max(budget) {
            let Some(pos) = self.queue.pop() else { break };
            // Request beyond the allowance too, so that more is ready to follow.
            let ready = world.request(pos);
            let packet = if ready && batch < budget { world.packet(pos) } else { None };
            let Some((bytes, updates)) = packet else {
                kept.push(pos);
                continue;
            };
            if batch == 0 {
                out.send(packets::batch_start());
            }
            batch += 1;
            out.shared(bytes);
            updates.into_iter().for_each(|update| out.send(update));
            self.mark(pos, true);
            if let Some(live) = world.live_mut(pos) {
                live.viewers.push(pid);
            }
        }
        self.queue.extend(kept.into_iter().rev());
        if batch > 0 {
            out.send(packets::batch_finished(batch as i32));
            self.quota -= batch as f32;
            self.open += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_never_mixes_two_visible_chunks() {
        let center = ChunkPos::new(-1000, 77);
        let mut view = View { center, radius: 32, ..View::default() };
        let all: Vec<_> = square(center, 33).filter(|p| within(center, 32, *p)).collect();
        for pos in &all {
            assert!(!view.has(*pos), "{pos:?}");
            view.mark(*pos, true);
        }
        assert!(all.iter().all(|p| view.has(*p)));
        view.mark(all[5], false);
        assert_eq!(all.iter().filter(|p| view.has(**p)).count(), all.len() - 1);
    }
}
