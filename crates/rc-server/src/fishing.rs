//! Fishing: casting, waiting for a bite and reeling in.

use rc_data::loot::{self, LootContext};
use rc_protocol::BlockPos;
use rc_world::ItemStack;

use crate::boss::Bolt;
use crate::combat::Mark;
use crate::entity::{Entity, Kind};
use crate::missiles::{Missile, level_of};
use crate::mobs::{block_at, distance};
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::server::Server;
use crate::stats::Criterion;
use crate::world::Pid;

/// Length of the line
const LINE: f64 = 32.0;
/// Ticks until a float on dry land disappears
const STRANDED: u32 = 1200;

/// State of a float
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Float {
    /// Who hangs on the hook
    pub hooked: Option<i32>,
    /// Remaining ticks in which the fish can be pulled out
    pub nibble: u32,
    /// Lies in the water.
    bobbing: bool,
    /// Ticks until a fish becomes attentive, and until it then bites
    lured: i32,
    coming: i32,
    /// Direction from which the fish comes in degrees
    angle: f32,
    /// There is nothing but water around it, only then is there treasure.
    pub open: bool,
    /// Ticks spent above the water, 10 at most
    dry: u8,
    stranded: u32,
    /// Levels of lure and luck of the sea
    lure: u8,
    luck: u8,
}

impl Server {
    /// Casts the rod or reels in the line.
    pub fn use_rod(&mut self, pid: Pid, offhand: bool) {
        let pos = self.players[pid].pos;
        let pitch = 0.4 / (self.rng.f32() * 0.4 + 0.8);
        if self.players[pid].hook.is_some() {
            let harm = self.reel_in(pid, offhand);
            if harm > 0 {
                self.wear_hand(pid, offhand, harm);
            }
            self.sound("entity.fishing_bobber.retrieve", sound::NEUTRAL, pos, 1.0, pitch);
        } else {
            self.sound("entity.fishing_bobber.throw", sound::NEUTRAL, pos, 0.5, pitch);
            self.cast(pid, offhand);
        }
    }

    fn cast(&mut self, pid: Pid, offhand: bool) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", "minecraft:fishing_bobber") else { return };
        let player = &self.players[pid];
        let rod = player.hand(offhand);
        let level = |name: &str| level_of(rod, name).clamp(0, 255) as u8;
        let float = Float { lure: level("lure"), luck: level("luck_of_the_sea"), ..Float::default() };
        let (yaw, pitch) = (f64::from(player.yaw).to_radians(), f64::from(player.pitch).to_radians());
        let aim = [-yaw.sin(), (-pitch.tan()).clamp(-5.0, 5.0), yaw.cos()];
        let length = distance(aim, [0.0; 3]);
        let ([x, y, z], owner) = (player.eyes(), player.entity);
        let at = [x + aim[0] * 0.3, y, z + aim[2] * 0.3];
        let velocity = aim.map(|v| v * (0.6 / length + 0.5 + 0.010_336_5 * (self.rng.f64() - self.rng.f64())));
        let missile = Missile { owner, kind, item: ItemStack::EMPTY, arrow: None, bolt: Some(Bolt::Float(float)) };
        let index = self.spawn(Kind::Missile(Box::new(missile)), at, velocity);
        self.players[pid].hook = index.and_then(|i| self.entities.get(i)).map(|entity| entity.id);
    }

    /// Does this player still hold the rod to a float at this place?
    fn angling(&self, pid: Pid, at: [f64; 3]) -> bool {
        let player = &self.players[pid];
        let rod = |hand: bool| self.data.item(player.hand(hand).id).short_name() == "fishing_rod";
        player.present() && (rod(false) || rod(true)) && distance(player.pos, at) <= LINE
    }

    /// Pulls in the line with everything on it. The result is the wear on the rod.
    fn reel_in(&mut self, pid: Pid, offhand: bool) -> i32 {
        let Some(index) = self.players[pid].hook.take().and_then(|id| self.entities.by_id(id)) else { return 0 };
        let Some(entity) = self.entities.get(index) else { return 0 };
        let (id, cell, at, ground) = (entity.id, entity.cell, entity.pos, entity.ground);
        let Kind::Missile(missile) = &entity.kind else { return 0 };
        let Some(Bolt::Float(float)) = missile.bolt else { return 0 };
        let mut harm = 0;
        if self.angling(pid, at) {
            let way: [f64; 3] = std::array::from_fn(|i| (self.players[pid].pos[i] - at[i]) * 0.1);
            if let Some(victim) = float.hooked {
                self.tracker.emit(cell, &packets::entity_event(id, 31));
                harm = self.yank(victim, way);
            } else if float.nibble > 0 {
                let rise = distance(self.players[pid].pos, at).sqrt() * 0.08;
                for stack in self.catch(pid, offhand, at, float) {
                    self.spawn(Kind::Item { stack, delay: 0 }, at, [way[0], way[1] + rise, way[2]]);
                    let experience = 1 + self.rng.below(6) as i32;
                    self.give_experience(pid, experience);
                    self.count(pid, Criterion::Custom("fish_caught"), 1);
                }
                harm = 1;
            }
            if ground {
                harm = 2;
            }
        }
        self.remove_entity(index);
        harm
    }

    fn catch(&mut self, pid: Pid, offhand: bool, at: [f64; 3], float: Float) -> Vec<ItemStack> {
        let Some(table) = self.data.named_loot("gameplay/fishing") else { return Vec::new() };
        let context = LootContext {
            tool: self.players[pid].hand(offhand).id,
            biome: self.biome_name(block_at(at)),
            by_player: true,
            open_water: float.open,
            luck: i32::from(float.luck),
            ..LootContext::default()
        };
        loot::draw(self.data, table, &context, &mut self.rng).iter().map(ItemStack::from_drop).collect()
    }

    /// Pulls whoever hangs on the hook. The result is the wear on the rod.
    fn yank(&mut self, victim: i32, way: [f64; 3]) -> i32 {
        if let Some(pid) = self.players.by_entity(victim) {
            // Clients pull themselves, here it is only allowed.
            self.players[pid].budget += 20.0 * distance(way, [0.0; 3]);
            return 5;
        }
        let Some(entity) = self.entities.by_id(victim).and_then(|i| self.entities.get_mut(i)) else { return 5 };
        if entity.vehicle.is_none() {
            entity.velocity = std::array::from_fn(|i| entity.velocity[i] + way[i]);
            entity.ground = false;
            entity.set_resting(false);
            let motion = packets::motion(entity.id, entity.velocity);
            let cell = entity.cell;
            self.tracker.emit(cell, &motion);
        }
        if self
            .entities
            .by_id(victim)
            .and_then(|i| self.entities.get(i))
            .is_some_and(|e| matches!(e.kind, Kind::Item { .. }))
        {
            3
        } else {
            5
        }
    }

    /// `false` once the line is gone.
    pub fn tick_float(&mut self, index: usize, entity: &mut Entity) -> bool {
        let Kind::Missile(missile) = &entity.kind else { return false };
        let (Some(Bolt::Float(mut float)), owner) = (missile.bolt, missile.owner) else { return false };
        let held = self.players.by_entity(owner).is_some_and(|pid| self.angling(pid, entity.pos));
        float.stranded = if entity.ground { float.stranded + 1 } else { 0 };
        if !held || float.stranded >= STRANDED {
            return false;
        }
        let before = (float.hooked, float.nibble > 0);
        let block = block_at(entity.pos);
        let water = self.world.water_height(block);
        let mut moves = true;
        if let Some(victim) = float.hooked {
            moves = false;
            match self.whereabouts(victim) {
                Some(at) => (entity.pos, entity.velocity) = (at, [0.0; 3]),
                None => float.hooked = None,
            }
        } else if float.bobbing {
            self.bob(entity, &mut float, block, water);
        } else if water > 0.0 {
            let [x, y, z] = entity.velocity;
            (entity.velocity, float.bobbing, moves) = ([x * 0.3, y * 0.2, z * 0.3], true, false);
        } else {
            float.hooked = self.snag(entity, owner);
            if float.hooked.is_some() {
                entity.velocity = [0.0; 3];
            }
        }
        if moves && float.hooked.is_none() {
            let wanted = entity.velocity;
            self.drift(entity, if water > 0.0 { 0.0 } else { 0.03 });
            let stopped = [0, 2].iter().any(|i| wanted[*i] != 0.0 && entity.velocity[*i] == 0.0);
            if !float.bobbing && (entity.ground || stopped) {
                entity.velocity = [0.0; 3];
            }
            entity.velocity = entity.velocity.map(|v| v * 0.92);
        }
        self.rehome(index, entity);
        if let Kind::Missile(missile) = &mut entity.kind {
            missile.bolt = Some(Bolt::Float(float));
        }
        if (float.hooked, float.nibble > 0) != before {
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
        }
        if entity.age.is_multiple_of(5) {
            self.relay_prop(entity, true);
        }
        true
    }

    /// Place of the hook on whoever it is stuck in
    fn whereabouts(&self, victim: i32) -> Option<[f64; 3]> {
        if let Some(pid) = self.players.by_entity(victim) {
            let player = &self.players[pid];
            let body = player.body();
            return player
                .present()
                .then(|| [player.pos[0], body.min[1] + (body.max[1] - body.min[1]) * 0.8, player.pos[2]]);
        }
        let entity = self.entities.get(self.entities.by_id(victim)?)?;
        let gone = matches!(&entity.kind, Kind::Mob(mob) if !mob.alive());
        (!gone).then(|| [entity.pos[0], entity.pos[1] + entity.size().1 * 0.8, entity.pos[2]])
    }

    /// Whoever is in the way of the flying float ends up on the hook, even items lying around.
    fn snag(&self, entity: &Entity, owner: i32) -> Option<i32> {
        let speed = distance(entity.velocity, [0.0; 3]);
        if speed < 1e-6 {
            return None;
        }
        let aim = entity.velocity.map(|v| v / speed);
        let reach = self.world.raycast(entity.pos, aim, speed, Aim::Solid).map_or(speed, |hit| hit.distance);
        let someone = self.struck(entity.pos, aim, reach, owner, entity.age, &[]).map(|(mark, away)| {
            let id = match mark {
                Mark::Player(pid) => self.players[pid].entity,
                Mark::Mob(index) => self.entities.get(index).map_or(0, |e| e.id),
            };
            (id, away)
        });
        let items = self.tracker.entities(entity.cell).iter().filter_map(|index| {
            let item = self.entities.get(*index).filter(|e| matches!(e.kind, Kind::Item { .. }))?;
            Some((item.id, item.body().grown([0.3; 3]).ray(entity.pos, aim, reach)?.0))
        });
        items.chain(someone).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(id, _)| id)
    }

    /// The float sways on the water and waits for fish.
    fn bob(&mut self, entity: &mut Entity, float: &mut Float, block: BlockPos, water: f64) {
        let [x, y, z] = entity.velocity;
        let mut force = entity.pos[1] + y - f64::from(block.y) - water;
        if force.abs() < 0.01 {
            force += force.signum() * 0.1;
        }
        entity.velocity = [x * 0.9, y - force * self.rng.f64() * 0.2, z * 0.9];
        let idle = float.nibble == 0 && float.coming <= 0;
        float.open = idle || float.open && float.dry < 10 && self.open_water(block);
        if water <= 0.0 {
            float.dry = (float.dry + 1).min(10);
            return;
        }
        float.dry = float.dry.saturating_sub(1);
        if float.nibble > 0 {
            entity.velocity[1] -= 0.1 * self.rng.f64() * self.rng.f64();
        }
        self.lure(entity, float, block);
    }

    /// Fish become attentive, swim up and finally bite.
    fn lure(&mut self, entity: &mut Entity, float: &mut Float, block: BlockPos) {
        let sky = self.world.surface(block.x, block.z).is_some_and(|top| top <= block.y + 1);
        let mut pace = 1;
        pace += i32::from(self.rng.f32() < 0.25 && sky && self.pours());
        pace -= i32::from(self.rng.f32() < 0.5 && !sky);
        let [x, y, z] = entity.pos;
        let top = y.floor() + 1.0;
        let swims = |server: &Self, x: f64, z: f64| server.world.water_height(block_at([x, top - 1.0, z])) > 0.0;
        if float.nibble > 0 {
            float.nibble -= 1;
            if float.nibble == 0 {
                (float.lured, float.coming) = (0, 0);
            }
        } else if float.coming > 0 {
            float.coming -= pace;
            if float.coming > 0 {
                float.angle += (self.rng.f32() - self.rng.f32()) * 9.188;
                let (sin, cos) = f64::from(float.angle).to_radians().sin_cos();
                let away = f64::from(float.coming) * 0.1;
                let (x, z) = (x + sin * away, z + cos * away);
                if swims(self, x, z) {
                    if self.rng.f32() < 0.15 {
                        self.particles("bubble", [x, top - 0.1, z], 1, [sin, 0.1, cos], 0.0);
                    }
                    let (sin, cos) = (sin * 0.04, cos * 0.04);
                    self.particles("fishing", [x, top, z], 0, [cos, 0.01, -sin], 1.0);
                    self.particles("fishing", [x, top, z], 0, [-cos, 0.01, sin], 1.0);
                }
                return;
            }
            let pitch = 1.0 + (self.rng.f32() - self.rng.f32()) * 0.4;
            self.sound("entity.fishing_bobber.splash", sound::NEUTRAL, entity.pos, 0.25, pitch);
            for name in ["bubble", "fishing"] {
                self.particles(name, [x, y + 0.5, z], 6, [0.25, 0.0, 0.25], 0.2);
            }
            float.nibble = 20 + self.rng.below(21);
            entity.velocity[1] = -0.4 * (0.6 + self.rng.f64() * 0.4);
        } else if float.lured > 0 {
            float.lured -= pace;
            let left = float.lured as f32;
            let tease = 0.15
                + match left {
                    ..20.0 => (20.0 - left) * 0.05,
                    ..40.0 => (40.0 - left) * 0.02,
                    ..60.0 => (60.0 - left) * 0.01,
                    _ => 0.0,
                };
            if self.rng.f32() < tease {
                let (sin, cos) = (self.rng.f64() * std::f64::consts::TAU).sin_cos();
                let away = 2.5 + self.rng.f64() * 3.5;
                let (x, z) = (x + sin * away, z + cos * away);
                if swims(self, x, z) {
                    let drops = 2 + self.rng.below(2) as i32;
                    self.particles("splash", [x, top, z], drops, [0.1, 0.0, 0.1], 0.0);
                }
            }
            if float.lured <= 0 {
                float.angle = self.rng.f32() * 360.0;
                float.coming = 20 + self.rng.below(61) as i32;
            }
        } else {
            float.lured = 100 + self.rng.below(501) as i32 - i32::from(float.lure) * 100;
        }
    }

    /// Is there only water below and only air above, five blocks wide?
    fn open_water(&self, block: BlockPos) -> bool {
        // 1 = water, 2 = air
        let layer = |rise: i32| {
            let mut kinds = (-2..=2).flat_map(|x| (-2..=2).map(move |z| (x, z))).map(|(x, z)| {
                let state = self.world.block(block.offset(x, rise, z));
                match self.data.block(state).short_name() {
                    "lily_pad" => 2,
                    _ if self.data.is_air(state) => 2,
                    _ if self.world.is_source(state) && self.data.collision(state).is_empty() => 1,
                    _ => 0,
                }
            });
            let first = kinds.next().unwrap_or(0);
            if kinds.all(|kind| kind == first) { first } else { 0 }
        };
        let layers = [-1, 0, 1, 2].map(layer);
        layers[0] == 1 && !layers.contains(&0) && layers.is_sorted()
    }

    /// Shows particles to everyone nearby. Without a count, `spread` is the direction of a single one.
    pub fn particles(&mut self, name: &str, at: [f64; 3], count: i32, spread: [f64; 3], speed: f32) {
        let Some(kind) = self.data.registry_id("minecraft:particle_type", &format!("minecraft:{name}")) else { return };
        let packet = packets::particles(kind, at, count, spread.map(|v| v as f32), speed);
        self.tracker.emit(rc_world::ChunkPos::at(at[0], at[2]), &packet);
    }
}
