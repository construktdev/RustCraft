//! Monster spawners, as they stand in dungeons, mineshafts, strongholds and fortresses.

use rc_protocol::{BlockPos, Compound};
use rc_world::ChunkPos;
use rc_world::chunk::BlockEntity;

use crate::entity::Kind;
use crate::mobs::block_at;
use crate::motion::Aabb;
use crate::packets;
use crate::server::Server;
use crate::spawning::Litter;
use crate::species::{self, Species};

/// Ticks until the first round of a new spawner
const FIRST: i32 = 20;
/// A spawner whose round failed completely tries again right away. Once it knows nothing to do, it rests.
const REST: i32 = 200;

/// Settings of a spawner. Worlds from elsewhere may have changed all of them.
struct Rules {
    species: Option<&'static Species>,
    pause: (i32, i32),
    count: i32,
    crowd: usize,
    range: f64,
    spread: f64,
}

impl Rules {
    fn read(tag: &Compound) -> Self {
        let number =
            |key: &str, other: i32, most: i32| tag.int(key).map_or(other, |v| v.clamp(0, i64::from(most)) as i32);
        let name = tag.compound("SpawnData").and_then(|data| data.compound("entity")?.string("id"));
        let low = number("MinSpawnDelay", 200, 32_767);
        Self {
            species: name.and_then(species::by_name),
            pause: (low, number("MaxSpawnDelay", 800, 32_767).max(low + 1)),
            count: number("SpawnCount", 4, 16),
            crowd: number("MaxNearbyEntities", 6, 200) as usize,
            range: f64::from(number("RequiredPlayerRange", 16, 256)),
            spread: f64::from(number("SpawnRange", 4, 16)),
        }
    }
}

/// Delay a spawner was saved with
pub fn delay_of(tag: &Compound) -> i32 {
    tag.int("Delay").map_or(FIRST, |v| v.clamp(0, 32_767) as i32)
}

impl Server {
    pub fn is_spawner(&self, pos: BlockPos) -> bool {
        self.data.block(self.world.block(pos)).short_name() == "spawner"
    }

    /// Lets the spawners near players do their work.
    pub fn tick_spawners(&mut self) {
        if self.spawners.is_empty() || !self.level.rules.spawner_blocks_work {
            return;
        }
        for pos in self.spawners.keys().copied().collect::<Vec<_>>() {
            let chunk = ChunkPos::of(pos);
            if !self.world.is_simulated(chunk) {
                if !self.world.is_loaded(chunk) {
                    self.spawners.remove(&pos);
                }
                continue;
            }
            let rules = match self.world.entity(pos) {
                Some(BlockEntity::Other(tag)) if self.is_spawner(pos) => Rules::read(tag),
                _ => {
                    self.spawners.remove(&pos);
                    continue;
                }
            };
            let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
            let awake = |p: &crate::player::Player| p.alive() && p.mode != crate::player::GameMode::Spectator;
            if self.nearest_player(center, rules.range, awake).is_none() {
                continue;
            }
            let Some(left) = self.spawners.get_mut(&pos) else { continue };
            *left -= 1;
            if *left >= 0 {
                continue;
            }
            *left = 0;
            let next = match rules.species {
                Some(species) => {
                    if !self.brood(pos, species, &rules) {
                        continue;
                    }
                    let (low, high) = rules.pause;
                    low + self.rng.below((high - low) as u32) as i32
                }
                None => REST,
            };
            self.rewind(pos, next);
        }
    }

    /// One round. `true` if something came out of it or there is already enough around.
    fn brood(&mut self, pos: BlockPos, species: &'static Species, rules: &Rules) -> bool {
        let mut done = false;
        for _ in 0..rules.count {
            let mut sway = || (self.rng.f64() - self.rng.f64()) * rules.spread + 0.5;
            let (dx, dz) = (sway(), sway());
            let height = pos.y + self.rng.below(3) as i32 - 1;
            let at = [f64::from(pos.x) + dx, f64::from(height), f64::from(pos.z) + dz];
            if !self.roomy(species, at) || !self.hatches(species, block_at(at)) {
                continue;
            }
            let block = [pos.x, pos.y, pos.z].map(f64::from);
            let area = Aabb { min: block, max: block.map(|v| v + 1.0) }.grown([rules.spread; 3]);
            let same = |i: &usize| matches!(self.entities.get(*i).map(|e| &e.kind), Some(Kind::Mob(mob)) if mob.species.name == species.name);
            if self.mobs_near(area).iter().filter(|i| same(i)).count() >= rules.crowd {
                return true;
            }
            if !self.unobstructed(species, at) {
                continue;
            }
            let Some(index) = self.settle(species, at, None, &mut Litter::default()) else { return true };
            let Some(entity) = self.entities.get(index) else { return true };
            // Smoke and flames around the spawner and around whatever has just appeared
            self.tracker.emit(ChunkPos::of(pos), &packets::level_event(2004, pos, 0));
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 20));
            done = true;
        }
        done
    }

    /// Starts the next pause. Clients turn the figure in the cage faster until then.
    fn rewind(&mut self, pos: BlockPos, delay: i32) {
        self.spawners.insert(pos, delay);
        if let Some(BlockEntity::Other(tag)) = self.world.entity_mut(pos) {
            tag.put("Delay", delay as i16);
        }
        let block = self.data.block_of[usize::from(self.world.block(pos))];
        self.tracker.emit(ChunkPos::of(pos), &packets::block_event(pos, 1, 0, block));
    }

    /// A spawn egg decides what a spawner produces from now on.
    pub fn imprint_spawner(&mut self, pos: BlockPos, species: &Species) {
        let entity = Compound::new().with("id", format!("minecraft:{}", species.name));
        let mut tag = match self.world.entity(pos) {
            Some(BlockEntity::Other(tag)) => tag.clone(),
            _ => Compound::new(),
        };
        tag.put("SpawnData", Compound::new().with("entity", entity));
        tag.put("Delay", FIRST as i16);
        self.world.set_entity(pos, BlockEntity::Other(tag));
        self.spawners.insert(pos, FIRST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_a_spawner_have_the_usual_values() {
        if crate::circuits::game_data().is_none() {
            return;
        }
        let entity = Compound::new().with("id", "minecraft:blaze");
        let tag = Compound::new().with("SpawnData", Compound::new().with("entity", entity));
        let rules = Rules::read(&tag);
        assert_eq!(rules.species.map(|s| s.name), Some("blaze"));
        assert_eq!((rules.pause, rules.count, rules.crowd), ((200, 800), 4, 6));
        assert_eq!((rules.range, rules.spread, delay_of(&tag)), (16.0, 4.0, 20));
        let odd = Rules::read(&Compound::new().with("MinSpawnDelay", 900).with("SpawnCount", -3));
        assert_eq!((odd.pause, odd.count, odd.species.is_none()), ((900, 901), 0, true));
    }
}
