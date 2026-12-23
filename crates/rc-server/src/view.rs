//! Was ein Spieler von der Welt sieht: Auswahl, Reihenfolge und Dosierung der Chunks.

use rc_world::ChunkPos;

use crate::link::Outbox;
use crate::packets;
use crate::world::{Pid, World};

/// Kantenlaenge des Rasters fuer gesendete Chunks, groesser als jeder Sichtbereich.
const GRID: i32 = 71;
/// So viele der naechsten offenen Chunks werden gleichzeitig vorbereitet.
const WINDOW: usize = 48;

/// Gleiche Form wie im Client: ein Quadrat mit abgerundeten Ecken.
pub fn within(center: ChunkPos, radius: i32, pos: ChunkPos) -> bool {
    let (dx, dz) = ((pos.x - center.x).abs(), (pos.z - center.z).abs());
    let (x, z) = ((dx - 2).max(0), (dz - 2).max(0));
    x * x + z * z < radius * radius
}

/// Alle Chunks eines Quadrats mit diesem Radius.
pub fn square(center: ChunkPos, radius: i32) -> impl Iterator<Item = ChunkPos> {
    (-radius..=radius).flat_map(move |z| (-radius..=radius).map(move |x| center.offset(x, z)))
}

pub struct View {
    pub center: ChunkPos,
    /// 0 = noch keine Sicht
    pub radius: i32,
    /// Umkreis, in dem die Welt um diesen Spieler lebt
    pub simulated: i32,
    /// Umkreis, in dem er andere Entitaeten sieht
    pub watching: i32,
    /// Offene Chunks, der naechste steht am Ende.
    queue: Vec<ChunkPos>,
    sent: Vec<u64>,
    quota: f32,
    rate: f32,
    /// Noch unbestaetigte Stapel und wie viele davon erlaubt sind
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

    /// Der Client nennt nach jedem Stapel, wie viele Chunks je Tick er verkraftet.
    pub fn acknowledged(&mut self, rate: f32, max: f32) {
        self.open = (self.open - 1).max(0);
        self.rate = rate.clamp(0.01, max);
        self.limit = 10;
        if self.open == 0 {
            self.quota = 1.0;
        }
    }

    /// Verschiebt den Sichtbereich. `radius` 0 gibt ihn vollstaendig frei.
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
        // Erst neu belegen, dann freigeben: gemeinsame Chunks bleiben dadurch durchgehend belegt.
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

    /// Sendet, was bereitsteht und der Client verkraftet.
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
            // Auch ueber das Guthaben hinaus anfordern, damit der Nachschub bereitliegt.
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
