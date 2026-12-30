//! Creatures of the End: endermen that steal blocks and hate being stared at, endermites, and shulkers with
//! their bullets.

use rc_data::data;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::{ChunkPos, ItemStack};

use crate::blocks::{opposite, step};
use crate::boss::Bolt;
use crate::combat::Mark;
use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::lair::pack_shift;
use crate::missiles::Missile;
use crate::mobs::{Mob, block_at, distance};
use crate::motion::Aabb;
use crate::packets::{self, Meta, sound};
use crate::play::Aim;
use crate::server::Server;

/// An endermite exists for this many ticks.
const FLEETING: i32 = 2400;
/// Color of a shulker nobody has dyed
const PLAIN: u8 = 16;
/// How far a shulker opens to shoot and to look around, in hundredths
const WIDE: u8 = 100;
const AJAR: u8 = 30;
/// Speed of a bullet when it chooses a direction
const PULL: f64 = 0.15;
/// Unit vectors of the six faces: down, up, north, south, west, east
const WAYS: [[i32; 3]; 6] = [[0, -1, 0], [0, 1, 0], [0, 0, -1], [0, 0, 1], [-1, 0, 0], [1, 0, 0]];

/// State of the creatures of the End. Everyone else never uses it.
#[derive(Clone, Debug)]
pub struct Ender {
    /// Block an enderman carries, 0 = none
    pub loot: u16,
    /// Someone looked it in the eyes.
    pub stared: bool,
    /// Who stares at it, and ticks until it takes that personally
    rival: Option<i32>,
    patience: i32,
    /// Ticks for which its target has been far away
    apart: i32,
    /// Age at which it chose its target
    since: u32,
    /// Age of an endermite
    pub life: i32,
    pub shell: Shell,
}

/// State of a shulker
#[derive(Clone, Copy, Debug)]
pub struct Shell {
    /// Side on which it holds on
    pub face: u8,
    /// How far it wants to be open, in hundredths, and how far it is
    pub peek: u8,
    pub open: f32,
    pub color: u8,
    /// Is it fighting, and ticks until the next shot or until it closes again
    fights: bool,
    timer: i32,
}

/// A shulker bullet: whom it follows, its direction, ticks until the next turn and its pull
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seeker {
    pub target: i32,
    pub way: Option<u8>,
    pub steps: i32,
    pub pull: [f64; 3],
    /// It has left its shooter and may hit it now.
    pub away: bool,
}

impl Default for Ender {
    fn default() -> Self {
        let shell = Shell { face: 0, peek: 0, open: 0.0, color: PLAIN, fights: false, timer: 0 };
        Self { loot: 0, stared: false, rival: None, patience: 0, apart: 0, since: 0, life: 0, shell }
    }
}

/// How far the lid sticks out at this opening
fn lift(open: f32) -> f64 {
    0.5 - ((0.5 + f64::from(open)) * std::f64::consts::PI).sin() * 0.5
}

impl Shell {
    /// Space it takes up at this opening
    pub fn body(&self, pos: [f64; 3], open: f32) -> Aabb {
        Self::space(self.face, pos, lift(open))
    }

    fn space(face: u8, pos: [f64; 3], lift: f64) -> Aabb {
        let way = WAYS[opposite(usize::from(face))].map(|v| f64::from(v) * lift);
        Aabb::standing(pos, 1.0, 1.0).swept(way)
    }

    /// Turns the head on the shell towards a point. `None` if that is right above it.
    fn aim(&self, way: [f64; 3]) -> Option<f32> {
        let up = WAYS[opposite(usize::from(self.face))].map(f64::from);
        let forward = match opposite(usize::from(self.face)) {
            0 => [0.0, 0.0, -1.0],
            1 => [0.0, 0.0, 1.0],
            _ => [0.0, -1.0, 0.0],
        };
        let right = [
            up[1] * forward[2] - up[2] * forward[1],
            up[2] * forward[0] - up[0] * forward[2],
            up[0] * forward[1] - up[1] * forward[0],
        ];
        let along = |axis: [f64; 3]| (0..3).map(|i| axis[i] * way[i]).sum::<f64>();
        let (side, front) = (along(right), along(forward));
        (side.abs() > 1e-5 || front.abs() > 1e-5).then(|| (-side).atan2(front).to_degrees() as f32)
    }
}

impl Ender {
    /// Another tick in the life of an endermite. `true` if it was the last one.
    pub fn wither(&mut self) -> bool {
        self.life += 1;
        self.life >= FLEETING
    }

    pub fn store(&self, name: &str, tag: &mut Compound) {
        match name {
            "enderman" if self.loot != 0 => {
                tag.put("carriedBlockState", data().describe(self.loot).as_str());
            }
            "endermite" => _ = tag.put("Lifetime", self.life),
            "shulker" => {
                tag.put("AttachFace", self.shell.face as i8);
                tag.put("Peek", self.shell.peek as i8);
                tag.put("Color", self.shell.color as i8);
            }
            _ => {}
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        let byte = |key: &str| tag.int(key).and_then(|v| u8::try_from(v).ok());
        self.loot = tag
            .get("carriedBlockState")
            .and_then(|state| match state {
                Nbt::String(name) => data().parse_state(name),
                other => rc_world::storage::state_from_nbt(data(), other),
            })
            .unwrap_or(0);
        self.life = tag.int("Lifetime").map_or(0, |v| v.clamp(0, i64::from(FLEETING)) as i32);
        self.shell.face = byte("AttachFace").filter(|face| *face < 6).unwrap_or(0);
        self.shell.peek = byte("Peek").unwrap_or(0).min(WIDE);
        self.shell.open = f32::from(self.shell.peek) / 100.0;
        self.shell.color = byte("Color").unwrap_or(PLAIN).min(PLAIN);
    }
}

impl Mob {
    pub fn ender_fields(&self, mut meta: Meta) -> Meta {
        let place = |name: &str| data().field(name);
        match self.species.name {
            "enderman" => {
                if let Some((index, form)) = place("Enderman.DATA_CARRY_STATE") {
                    meta = meta.raw(index, form, i32::from(self.ender.loot));
                }
                for (name, on) in [("CREEPY", self.target.is_some()), ("STARED_AT", self.ender.stared)] {
                    if let Some((index, 8)) = place(&format!("Enderman.DATA_{name}")) {
                        meta = meta.boolean(index, on);
                    }
                }
            }
            "shulker" => {
                let shell = &self.ender.shell;
                if let Some((index, form)) = place("Shulker.DATA_ATTACH_FACE_ID") {
                    meta = meta.raw(index, form, i32::from(shell.face));
                }
                for (name, value) in [("PEEK", shell.peek), ("COLOR", shell.color)] {
                    if let Some((index, 0)) = place(&format!("Shulker.DATA_{name}_ID")) {
                        meta = meta.byte(index, value);
                    }
                }
            }
            _ => {}
        }
        meta
    }

    /// Is this a shulker that has withdrawn into its shell?
    pub fn sealed(&self) -> bool {
        self.species.name == "shulker" && self.ender.shell.peek == 0
    }

    /// Does this shulker look in that direction? It only watches a flat disc around itself.
    pub fn overlooks(&self, pos: [f64; 3], body: &Aabb) -> bool {
        let axis = [1, 2, 0][usize::from(self.ender.shell.face) / 2];
        let mut reach = [self.species.sight; 3];
        reach[axis] = 4.0;
        self.species.name != "shulker" || self.body(pos).grown(reach).touches(body)
    }
}

impl Server {
    // ---- Teleporting -----------------------------------------------------------------

    /// Place where someone ends up who teleports to `to`: the next ground below, if there is space.
    pub fn foothold(&self, to: [f64; 3], width: f64, height: f64, shun: &str) -> Option<[f64; 3]> {
        let tagged = |state: u16, tag: &str| {
            let block = i32::from(self.data.block_of[usize::from(state)]);
            self.data.tag("minecraft:block", tag).contains(&block)
        };
        if !self.world.is_loaded(ChunkPos::at(to[0], to[2])) {
            return None;
        }
        let (mut at, start) = (to, block_at(to));
        let low = self.world.dim.min_y();
        let ground = (low..start.y).rev().find_map(|y| {
            let state = self.world.block(BlockPos::new(start.x, y, start.z));
            let firm = tagged(state, "minecraft:entities_can_teleport_to");
            at[1] -= if firm { 0.0 } else { 1.0 };
            firm.then_some(state)
        })?;
        let body = Aabb::standing(at, width, height);
        let shunned = |state: u16| !shun.is_empty() && tagged(state, shun);
        let bad = |pos: BlockPos| {
            let state = self.world.block(pos);
            self.data.fluid[usize::from(state)] != 0 || self.world.waterlogged(state) || shunned(state)
        };
        (!shunned(ground) && !self.world.collides(body) && !body.blocks().any(bad)).then_some(at)
    }

    /// An enderman teleports to a certain place if it can.
    fn blink(&mut self, entity: &mut Entity, to: [f64; 3]) -> bool {
        if entity.vehicle.is_some() {
            return false;
        }
        let shun = "minecraft:enderman_does_not_teleport_to";
        let Some(at) = self.foothold(to, 0.6, 2.9, shun) else { return false };
        let below = self.world.block(block_at([at[0], at[1] - 1.0, at[2]]));
        if self.data.fluid[usize::from(below)] == 1 || self.world.waterlogged(below) {
            return false;
        }
        let from = entity.pos;
        (entity.pos, entity.velocity) = (at, [0.0; 3]);
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 46));
        let shift = pack_shift(block_at(from), block_at(at), [127; 3]);
        self.tracker.emit(ChunkPos::at(from[0], from[2]), &packets::level_event(2018, block_at(from), shift));
        for spot in [from, at] {
            self.sound("entity.enderman.teleport", sound::HOSTILE, spot, 1.0, 1.0);
        }
        true
    }

    /// An enderman teleports somewhere nearby.
    pub fn vanish(&mut self, entity: &mut Entity) -> bool {
        let [x, y, z] = entity.pos;
        let to = [
            x + (self.rng.f64() - 0.5) * 64.0,
            y + f64::from(self.rng.below(64)) - 32.0,
            z + (self.rng.f64() - 0.5) * 64.0,
        ];
        self.blink(entity, to)
    }

    /// It tries until it succeeds.
    fn dodge(&mut self, entity: &mut Entity, mob: &mut Mob) {
        if entity.vehicle.is_none() && (0..64).any(|_| self.vanish(entity)) {
            mob.halt();
        }
    }

    /// Something thrown burst next to an enderman.
    pub fn spook(&mut self, index: usize) {
        let Some(mut entity) = self.entities.take(index) else { return };
        let resting = Kind::Item { stack: ItemStack::EMPTY, delay: 0 };
        let mut kind = std::mem::replace(&mut entity.kind, resting);
        if let Kind::Mob(mob) = &mut kind
            && mob.species.teleports
            && mob.alive()
        {
            self.dodge(&mut entity, mob);
        }
        entity.kind = kind;
        self.entities.put(index, entity);
    }

    /// Sixteen blocks towards its target
    fn close_in(&mut self, entity: &mut Entity, goal: [f64; 3]) -> bool {
        let chest = [entity.pos[0], entity.pos[1] + 1.45, entity.pos[2]];
        let away = distance(chest, goal).max(1e-6);
        let way: [f64; 3] = std::array::from_fn(|i| (chest[i] - goal[i]) / away * 16.0);
        let [x, y, z] = entity.pos;
        let to = [
            x + (self.rng.f64() - 0.5) * 8.0 - way[0],
            y + f64::from(self.rng.below(16)) - 8.0 - way[1],
            z + (self.rng.f64() - 0.5) * 8.0 - way[2],
        ];
        self.blink(entity, to)
    }

    // ---- Endermen --------------------------------------------------------------------

    /// Injures any creature. Endermen evade much of it.
    pub fn wound(&mut self, entity: &mut Entity, mob: &mut Mob, kind: &str, amount: f32, source: Option<i32>) -> bool {
        if !mob.species.teleports || !mob.alive() {
            return self.injure(entity, mob, kind, amount, source);
        }
        let shot = self.data.tag("minecraft:damage_type", "minecraft:is_projectile").contains(&self.damage_type(kind));
        if shot && entity.vehicle.is_none() {
            self.dodge(entity, mob);
            return false;
        }
        let hit = self.injure(entity, mob, kind, amount, source);
        let forced = matches!(kind, "generic_kill" | "out_of_world");
        if mob.alive() && !forced && source.is_none_or(|id| self.creature(id).is_none()) && self.rng.below(10) != 0 {
            self.vanish(entity);
        }
        hit
    }

    /// Does this player look an enderman in the eyes?
    pub fn stares(&self, player: &crate::player::Player, eyes: [f64; 3]) -> bool {
        let head = &player.items[crate::inventory::ARMOR];
        let away = distance(player.eyes(), eyes);
        let look = player.direction();
        let aim: f64 = (0..3).map(|i| look[i] * (eyes[i] - player.eyes()[i]) / away.max(1e-6)).sum();
        self.data.item(head.id).short_name() != "carved_pumpkin"
            && aim > 1.0 - 0.025 / away
            && self.sees(player.eyes(), eyes)
    }

    fn starer(&self, eyes: [f64; 3], sight: f64) -> Option<i32> {
        let stares = |p: &crate::player::Player| p.mode.mortal() && self.stares(p, eyes);
        self.nearest_player(eyes, sight, stares).map(|(pid, _)| self.players[pid].entity)
    }

    /// An enderman reacts to stares, teleports and moves blocks. `true` if it stands frozen.
    pub fn glower(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if !mob.species.teleports {
            return false;
        }
        self.pilfer(entity, mob);
        let eyes = mob.eyes(entity.pos);
        let foe = mob.target.and_then(|id| self.creature(id));
        let Some(foe) = foe else {
            mob.ender.since = 0;
            return self.suspect(entity, mob, eyes);
        };
        mob.ender.rival = None;
        if mob.ender.since == 0 {
            mob.ender.since = entity.age.max(1);
        }
        let spot = block_at(entity.pos);
        let day = self.world.dim.has_weather() && self.level.is_day() && self.darkness() < 4;
        if day && entity.age >= mob.ender.since + 600 && self.brightness(spot).0 == 15 && self.rng.f32() * 30.0 < 1.2 {
            self.forget(mob);
            self.vanish(entity);
            return false;
        }
        let Some(pid) = foe.player else { return false };
        let away = distance(foe.pos, entity.pos);
        if self.stares(&self.players[pid], eyes) {
            mob.ender.apart = 0;
            if away < 4.0 {
                self.vanish(entity);
            }
            if away <= 16.0 {
                // As long as it is watched it does not move.
                mob.halt();
                mob.gaze = Some((foe.eyes, 2));
                return true;
            }
        } else if away > 16.0 {
            mob.ender.apart += 1;
            if mob.ender.apart > 30 && self.close_in(entity, foe.eyes) {
                mob.ender.apart = 0;
                mob.repath = 0;
            }
        }
        false
    }

    fn forget(&self, mob: &mut Mob) {
        (mob.target, mob.anger, mob.ender.stared, mob.dirty) = (None, 0, false, true);
        mob.halt();
    }

    /// Without a target: by day it leaves, and it notices who stares at it.
    fn suspect(&mut self, entity: &mut Entity, mob: &mut Mob, eyes: [f64; 3]) -> bool {
        let day = self.world.dim.has_weather() && self.level.is_day() && self.darkness() < 4;
        if day
            && entity.age >= 600
            && self.brightness(block_at(entity.pos)).0 == 15
            && self.rng.f32() * 30.0 < 1.2
            && self.vanish(entity)
        {
            mob.halt();
            return false;
        }
        if let Some(id) = mob.ender.rival {
            let pid = self.players.by_entity(id).filter(|pid| self.players[*pid].present());
            let Some(pid) = pid.filter(|pid| self.stares(&self.players[*pid], eyes)) else {
                mob.ender.rival = None;
                return false;
            };
            mob.gaze = Some((self.players[pid].eyes(), 2));
            mob.ender.patience -= 1;
            if mob.ender.patience <= 0 {
                (mob.target, mob.anger, mob.repath) = (Some(id), 400 + self.rng.below(381) as i32, 0);
                (mob.ender.rival, mob.ender.apart, mob.dirty) = (None, 0, true);
            }
            return false;
        }
        if mob.ender.stared {
            (mob.ender.stared, mob.dirty) = (false, true);
        }
        if self.level.difficulty > 0
            && entity.age.is_multiple_of(2)
            && let Some(id) = self.starer(eyes, mob.species.sight)
        {
            (mob.ender.rival, mob.ender.patience) = (Some(id), 5);
            (mob.ender.stared, mob.dirty) = (true, true);
        }
        false
    }

    /// Picks up a block or puts it down again.
    fn pilfer(&mut self, entity: &Entity, mob: &mut Mob) {
        let holds = mob.ender.loot != 0;
        if self.rng.below(if holds { 2000 } else { 20 }) != 0 || !self.level.rules.mob_griefing {
            return;
        }
        let [x, y, z] = entity.pos;
        let mut near = |v: f64, reach: f64| v - reach + self.rng.f64() * 2.0 * reach;
        if !holds {
            let spot = [near(x, 2.0), near(y + 1.5, 1.5), near(z, 2.0)];
            let pos = block_at(spot);
            let state = self.world.block(pos);
            let block = i32::from(self.data.block_of[usize::from(state)]);
            if !self.data.tag("minecraft:block", "minecraft:enderman_holdable").contains(&block) {
                return;
            }
            let level = f64::from(pos.y) + 0.5;
            let from = [x.floor() + 0.5, level, z.floor() + 0.5];
            let to = [f64::from(pos.x) + 0.5, level, f64::from(pos.z) + 0.5];
            let away = distance(from, to);
            let first = if away < 1e-6 {
                Some(pos)
            } else {
                let aim = std::array::from_fn(|i| (to[i] - from[i]) / away);
                self.world.raycast(from, aim, away, Aim::Blocks).map(|hit| hit.pos)
            };
            if first == Some(pos) {
                self.world.place(pos, 0);
                self.world.vibrate(entity.pos, crate::vibrations::frequency::DESTROY, false);
                (mob.ender.loot, mob.dirty) = (self.data.blocks[block as usize].default_state, true);
            }
            return;
        }
        let pos = block_at([near(x, 1.0), near(y + 1.0, 1.0), near(z, 1.0)]);
        let below = self.world.block(pos.offset(0, -1, 0));
        if self.world.get(pos).is_none_or(|state| !self.data.is_air(state))
            || self.data.is_air(below)
            || below == self.data.known.bedrock
            || !self.data.is_full_cube(below)
        {
            return;
        }
        let state = self.world.connected(&self.tables, pos, mob.ender.loot);
        let cell = Aabb::standing([f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5], 1.0, 1.0);
        let free = self.players_near(cell).is_empty()
            && self.mobs_near(cell).is_empty()
            && self.props_near(cell).next().is_none();
        if self.world.supported(&self.tables, pos, state) && free {
            self.world.place(pos, state);
            self.world.vibrate(entity.pos, crate::vibrations::frequency::PLACE, false);
            (mob.ender.loot, mob.dirty) = (0, true);
        }
    }

    /// Whoever kills an enderman gets the block it carried.
    pub fn drop_burden(&mut self, entity: &Entity, mob: &mut Mob) {
        let state = std::mem::take(&mut mob.ender.loot);
        if state == 0 {
            return;
        }
        let mut axe = ItemStack::new(self.data.item_id("diamond_axe").unwrap_or(0), 1);
        if let Some(silk) = self.data.registry_id("minecraft:enchantment", "minecraft:silk_touch") {
            axe.enchant(silk, 1);
        }
        self.world.drop_loot(block_at(entity.pos), state, &axe, &mut self.rng);
    }

    // ---- Shulkers --------------------------------------------------------------------

    /// Can a shulker hold on to this side of a cell and open its lid there?
    fn clings(&self, pos: BlockPos, face: u8) -> bool {
        let anchor = step(pos, usize::from(face));
        let Some(state) = self.world.get(anchor) else { return false };
        if !self.data.is_air(self.world.block(pos)) || !self.data.is_sturdy(state, opposite(usize::from(face))) {
            return false;
        }
        let middle = [f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5];
        let space = Shell::space(face, middle, 1.0).grown([-1e-6; 3]);
        !self.world.collides(space) && !self.crowded(space)
    }

    /// Is there already a shulker?
    fn crowded(&self, space: Aabb) -> bool {
        self.mobs_near(space).into_iter().any(
            |i| matches!(self.entities.get(i).map(|e| &e.kind), Some(Kind::Mob(m)) if m.species.name == "shulker" && m.alive()),
        )
    }

    /// Teleports a shulker up to eight blocks away.
    fn relocate(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if !mob.alive() {
            return false;
        }
        let from = block_at(entity.pos);
        for _ in 0..5 {
            let [x, y, z] = std::array::from_fn(|_| self.rng.below(17) as i32 - 8);
            let to = from.offset(x, y, z);
            let middle = [f64::from(to.x) + 0.5, f64::from(to.y), f64::from(to.z) + 0.5];
            let cell = Aabb::standing(middle, 1.0, 1.0).grown([-1e-6; 3]);
            if to.y <= self.world.dim.min_y()
                || self.world.get(to).is_none_or(|state| !self.data.is_air(state))
                || self.crowded(cell)
            {
                continue;
            }
            let Some(face) = (0..6).find(|face| self.clings(to, *face)) else { continue };
            let anchor = self.world.block(step(to, usize::from(face)));
            let block = i32::from(self.data.block_of[usize::from(anchor)]);
            if self.data.tag("minecraft:block", "minecraft:shulker_does_not_teleport_to").contains(&block) {
                continue;
            }
            let shell = &mut mob.ender.shell;
            (shell.face, shell.peek, mob.target, mob.dirty) = (face, 0, None, true);
            self.sound("entity.shulker.teleport", sound::HOSTILE, entity.pos, 1.0, 1.0);
            entity.pos = middle;
            let shift = pack_shift(from, to, [8; 3]);
            self.tracker.emit(entity.cell, &packets::level_event(2016, from, shift));
            return true;
        }
        false
    }

    fn peek(&mut self, entity: &Entity, mob: &mut Mob, peek: u8) {
        (mob.ender.shell.peek, mob.dirty) = (peek, true);
        let name = if peek == 0 { "entity.shulker.close" } else { "entity.shulker.open" };
        self.sound(name, sound::HOSTILE, entity.pos, 1.0, 1.0);
    }

    /// Everything a shulker does in a tick
    pub fn lurk(&mut self, entity: &mut Entity, mob: &mut Mob, near: bool) {
        entity.velocity = [0.0; 3];
        entity.yaw = 0.0;
        if entity.vehicle.is_none() {
            let [x, y, z] = entity.pos;
            let spot = [x.floor() + 0.5, (y + 0.5).floor(), z.floor() + 0.5];
            if spot != entity.pos {
                entity.pos = spot;
                (mob.ender.shell.peek, mob.dirty) = (0, true);
            }
            let pos = block_at(spot);
            if !self.clings(pos, mob.ender.shell.face) {
                if let Some(face) = (0..6).find(|face| self.clings(pos, *face)) {
                    (mob.ender.shell.face, mob.dirty) = (face, true);
                } else {
                    self.relocate(entity, mob);
                }
            }
        } else if mob.ender.shell.face != 0 {
            (mob.ender.shell.face, mob.dirty) = (0, true);
        }
        self.swing_lid(entity, mob);
        if near {
            if (entity.age + entity.id as u32).is_multiple_of(10) {
                self.choose_target(entity, mob);
            }
            self.snipe(entity, mob);
        }
    }

    /// The lid moves and pushes whatever is in its way.
    fn swing_lid(&mut self, entity: &Entity, mob: &mut Mob) {
        let shell = &mut mob.ender.shell;
        let (before, wanted) = (shell.open, f32::from(shell.peek) / 100.0);
        if before == wanted {
            return;
        }
        shell.open = if before > wanted { (before - 0.05).max(wanted) } else { (before + 0.05).min(wanted) };
        let push = lift(shell.open) - lift(before);
        if push <= 0.0 {
            return;
        }
        let way = WAYS[opposite(usize::from(shell.face))].map(|v| f64::from(v) * push);
        // Players push themselves away, their clients know the shulker.
        for index in self.mobs_near(shell.body(entity.pos, shell.open)) {
            let Some(other) = self.entities.get(index) else { continue };
            if matches!(&other.kind, Kind::Mob(mob) if mob.species.name == "shulker") {
                continue;
            }
            let moved = self.world.sweep(other.body(), way);
            if let Some(other) = self.entities.get_mut(index) {
                (0..3).for_each(|i| other.pos[i] += moved[i]);
            }
        }
    }

    /// Shoots at its target or looks around now and then.
    fn snipe(&mut self, entity: &mut Entity, mob: &mut Mob) {
        let foe = mob.target.and_then(|id| self.creature(id)).filter(|_| self.level.difficulty > 0);
        let Some(foe) = foe else {
            mob.target = None;
            if std::mem::take(&mut mob.ender.shell.fights) {
                mob.ender.shell.timer = 0;
                self.peek(entity, mob, 0);
            } else if mob.ender.shell.timer > 0 {
                mob.ender.shell.timer -= 1;
                if mob.ender.shell.timer == 0 {
                    self.peek(entity, mob, 0);
                }
            } else if self.rng.below(40) == 0 && self.clings(block_at(entity.pos), mob.ender.shell.face) {
                mob.ender.shell.timer = 20 * (1 + self.rng.below(3) as i32);
                self.peek(entity, mob, AJAR);
            }
            return;
        };
        if !std::mem::replace(&mut mob.ender.shell.fights, true) {
            mob.ender.shell.timer = 20;
            self.peek(entity, mob, WIDE);
        }
        mob.ender.shell.timer -= 1;
        let eyes = mob.eyes(entity.pos);
        if let Some(head) = mob.ender.shell.aim(std::array::from_fn(|i| foe.eyes[i] - eyes[i])) {
            mob.head = head;
        }
        if distance(entity.pos, foe.pos) >= 20.0 {
            mob.target = None;
        } else if mob.ender.shell.timer <= 0 {
            mob.ender.shell.timer = 20 + self.rng.below(10) as i32 * 10;
            let body = mob.body(entity.pos);
            let from = std::array::from_fn(|i| (body.min[i] + body.max[i]) / 2.0);
            self.shoot_bullet(entity.id, foe.id, from, mob.ender.shell.face / 2);
            let pitch = (self.rng.f32() - self.rng.f32()) * 0.2 + 1.0;
            self.sound("entity.shulker.shoot", sound::HOSTILE, entity.pos, 2.0, pitch);
        }
    }

    /// An injured shulker often leaves.
    pub fn recoil_shell(&mut self, entity: &mut Entity, mob: &mut Mob) {
        if mob.species.name == "shulker" && mob.health < mob.max_health() * 0.5 && self.rng.below(4) == 0 {
            self.relocate(entity, mob);
        }
    }

    /// An open shulker hit by a bullet teleports and may leave a second one behind.
    fn split_shell(&mut self, index: usize) {
        let Some(mut entity) = self.entities.take(index) else { return };
        let resting = Kind::Item { stack: ItemStack::EMPTY, delay: 0 };
        let (from, mut kind) = (entity.pos, std::mem::replace(&mut entity.kind, resting));
        let mut old = None;
        if let Kind::Mob(mob) = &mut kind
            && mob.species.name == "shulker"
            && !mob.sealed()
        {
            let body = mob.body(from);
            if self.relocate(&mut entity, mob) {
                old = Some((body, mob.species, mob.ender.shell.color));
                self.tracker.emit(entity.cell, &mob.metadata(entity.id));
                mob.dirty = false;
            }
        }
        entity.kind = kind;
        self.entities.put(index, entity);
        let Some((body, species, color)) = old else { return };
        let kin = |i: &usize| matches!(self.entities.get(*i).map(|e| &e.kind), Some(Kind::Mob(m)) if m.species.name == "shulker" && m.alive());
        let count = self.mobs_near(body.grown([8.0; 3])).iter().filter(|i| kin(i)).count();
        if self.rng.f32() >= (count as f32 - 1.0) / 5.0 {
            self.spawn_mob(species, from, |mob| mob.ender.shell.color = color);
        }
    }

    // ---- Shulker bullets -------------------------------------------------------------

    fn shoot_bullet(&mut self, owner: i32, target: i32, from: [f64; 3], axis: u8) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", "minecraft:shulker_bullet") else { return };
        let mut seeker = Seeker { target, way: Some(1), steps: 0, pull: [0.0; 3], away: false };
        self.turn_bullet(&mut seeker, from, Some(axis));
        let missile = Missile { owner, kind, item: ItemStack::EMPTY, arrow: None, bolt: Some(Bolt::Seeker(seeker)) };
        self.spawn(Kind::Missile(Box::new(missile)), from, [0.0; 3]);
    }

    /// Chooses the next direction, never along `avoid` again. Axes: 0 = y, 1 = z, 2 = x.
    fn turn_bullet(&mut self, seeker: &mut Seeker, pos: [f64; 3], avoid: Option<u8>) {
        let here = block_at(pos);
        let target = self.creature(seeker.target);
        let rise = target.map_or(0.5, |foe| (foe.body.max[1] - foe.body.min[1]) * 0.5);
        let goal = target.map_or(here.offset(0, -1, 0), |foe| block_at([foe.pos[0], foe.pos[1] + rise, foe.pos[2]]));
        let center = [goal.x, goal.y, goal.z].map(|v| f64::from(v) + 0.5);
        let mut aim = [center[0], f64::from(goal.y) + rise, center[2]];
        seeker.way = None;
        if distance(center, pos) >= 2.0 {
            let free = |way: u8| self.data.is_air(self.world.block(step(here, usize::from(way))));
            let mut ways = Vec::new();
            for (axis, from, to) in [(2, here.x, goal.x), (0, here.y, goal.y), (1, here.z, goal.z)] {
                let way = axis * 2 + u8::from(to > from);
                if avoid != Some(axis) && from != to && free(way) {
                    ways.push(way);
                }
            }
            let mut way = self.rng.below(6) as u8;
            if ways.is_empty() {
                for _ in 0..5 {
                    if self.data.is_air(self.world.block(step(here, usize::from(way)))) {
                        break;
                    }
                    way = self.rng.below(6) as u8;
                }
            } else {
                way = ways[self.rng.below(ways.len() as u32) as usize];
            }
            seeker.way = Some(way);
            aim = std::array::from_fn(|i| pos[i] + f64::from(WAYS[usize::from(way)][i]));
        }
        let away = distance(aim, pos);
        seeker.pull = std::array::from_fn(|i| if away == 0.0 { 0.0 } else { (aim[i] - pos[i]) / away * PULL });
        seeker.steps = 10 + self.rng.below(5) as i32 * 10;
    }

    /// Moves a shulker bullet. `false` if it is gone.
    pub fn tick_seeker(&mut self, index: usize, entity: &mut Entity, mut seeker: Seeker) -> bool {
        let Kind::Missile(missile) = &entity.kind else { return false };
        let owner = missile.owner;
        if self.level.difficulty == 0 || entity.pos[1] < f64::from(self.world.dim.min_y() - 64) {
            return false;
        }
        let foe = self.creature(seeker.target);
        if foe.is_some() {
            seeker.pull = seeker.pull.map(|v| (v * 1.025).clamp(-1.0, 1.0));
            (0..3).for_each(|i| entity.velocity[i] += (seeker.pull[i] - entity.velocity[i]) * 0.2);
        } else {
            entity.velocity[1] -= 0.04;
        }
        seeker.away |= self.creature(owner).is_none_or(|own| !own.body.touches(&entity.body().grown([1.0; 3])));
        let speed = distance(entity.velocity, [0.0; 3]);
        if speed > 1e-6 {
            let aim = entity.velocity.map(|v| v / speed);
            let wall = self.world.raycast(entity.pos, aim, speed, Aim::Solid);
            let reach = wall.as_ref().map_or(speed, |hit| hit.distance);
            let age = if seeker.away { 6 } else { 0 };
            if let Some((mark, _)) = self.struck(entity.pos, aim, reach, owner, age, &[]) {
                self.lift_off(owner, mark);
                return false;
            }
            if let Some(hit) = wall {
                let at = std::array::from_fn(|i| entity.pos[i] + aim[i] * hit.distance);
                self.struck_block(hit.pos, hit.face, at, false);
                self.particles("explosion", at, 2, [0.2; 3], 0.0);
                self.sound("entity.shulker_bullet.hit", sound::HOSTILE, at, 1.0, 1.0);
                return false;
            }
        }
        (0..3).for_each(|i| entity.pos[i] += entity.velocity[i]);
        if !self.world.is_loaded(ChunkPos::at(entity.pos[0], entity.pos[2])) {
            return false;
        }
        if let Some(foe) = foe {
            let mut turns = false;
            if seeker.steps > 0 {
                seeker.steps -= 1;
                turns = seeker.steps == 0;
            }
            if turns {
                let last = seeker.way.map(|way| way / 2);
                self.turn_bullet(&mut seeker, entity.pos, last);
            }
            if let Some(way) = seeker.way {
                let (here, goal) = (block_at(entity.pos), block_at(foe.pos));
                let ahead = self.world.block(step(here, usize::from(way)));
                let level = match way / 2 {
                    0 => here.y == goal.y,
                    1 => here.z == goal.z,
                    _ => here.x == goal.x,
                };
                if level || self.data.is_sturdy(ahead, 1) {
                    self.turn_bullet(&mut seeker, entity.pos, Some(way / 2));
                }
            }
        }
        if let Kind::Missile(missile) = &mut entity.kind {
            missile.bolt = Some(Bolt::Seeker(seeker));
        }
        self.rehome(index, entity);
        true
    }

    /// Whoever is hit by a bullet floats away.
    fn lift_off(&mut self, owner: i32, mark: Mark) {
        match mark {
            Mark::Player(pid) => {
                let foe = self.foe(owner);
                if self.hurt_by(pid, "mob_projectile", self.scaled(4.0), None, foe)
                    && let Some(id) = self.data.effect_id("levitation")
                {
                    self.add_effect(pid, Effect::new((id, 200, 0)), 1.0, None);
                }
            }
            Mark::Mob(index) if matches!(self.entities.get(index).map(|e| &e.kind), Some(Kind::Prop(_))) => {
                self.hit_prop(index, None, 4.0, false);
            }
            Mark::Mob(index) => {
                if self.hurt_mob(index, "mob_projectile", 4.0, Some(owner)) {
                    self.split_shell(index);
                }
            }
        }
    }

    /// A blow or a shot destroys a bullet. `false` if this is not one.
    pub fn swat(&mut self, index: usize) -> bool {
        let Some(entity) = self.entities.get(index) else { return false };
        if !matches!(&entity.kind, Kind::Missile(m) if matches!(m.bolt, Some(Bolt::Seeker(_)))) {
            return false;
        }
        let at = entity.pos;
        self.sound("entity.shulker_bullet.hurt", sound::HOSTILE, at, 1.0, 1.0);
        self.particles("crit", at, 15, [0.2; 3], 0.0);
        self.remove_entity(index);
        true
    }

    /// Bullets within an area
    pub fn bullets_near(&self, area: Aabb) -> Vec<usize> {
        let cell = ChunkPos::at(area.min[0], area.min[2]);
        let bullet = |i: &usize| {
            self.entities.get(*i).is_some_and(|e| {
                matches!(&e.kind, Kind::Missile(m) if matches!(m.bolt, Some(Bolt::Seeker(_))))
                    && e.body().touches(&area)
            })
        };
        crate::view::square(cell, 1)
            .flat_map(|cell| self.tracker.entities(cell).iter().copied())
            .filter(bullet)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mobs::{facing, turn};

    #[test]
    fn shells_open_away_from_the_wall() {
        let mut shell = Ender::default().shell;
        let closed = shell.body([0.5, 10.0, 0.5], 0.0);
        assert_eq!((closed.min, closed.max), ([0.0, 10.0, 0.0], [1.0, 11.0, 1.0]));
        let open = shell.body([0.5, 10.0, 0.5], 1.0);
        assert_eq!((open.min, open.max), ([0.0, 10.0, 0.0], [1.0, 12.0, 1.0]));
        // It hangs on the block to the east and opens to the west.
        shell.face = 5;
        let open = shell.body([0.5, 10.0, 0.5], 1.0);
        assert_eq!((open.min, open.max), ([-1.0, 10.0, 0.0], [1.0, 11.0, 1.0]));
    }

    #[test]
    fn heads_turn_like_everyone_elses_on_the_ground() {
        let shell = Ender::default().shell;
        for way in [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [-1.0, 2.0, 1.0]] {
            let head = shell.aim(way).unwrap();
            assert!((turn(0.0, head, 360.0) - turn(0.0, facing([0.0; 3], way), 360.0)).abs() < 1e-3, "{way:?}");
        }
        assert_eq!(shell.aim([0.0, 3.0, 0.0]), None);
    }

    #[test]
    fn creatures_of_the_end_survive_a_restart() {
        if crate::circuits::game_data().is_none() {
            return;
        }
        let mut ender = Ender { loot: data().parse_state("minecraft:grass_block").unwrap(), ..Ender::default() };
        ender.life = 77;
        (ender.shell.face, ender.shell.peek, ender.shell.color) = (3, 30, 5);
        let back = |name: &str| {
            let mut tag = Compound::new();
            ender.store(name, &mut tag);
            let mut other = Ender::default();
            other.restore(&tag);
            other
        };
        assert_eq!(back("enderman").loot, ender.loot);
        let mut mite = back("endermite");
        assert_eq!(mite.life, 77);
        assert_eq!((77..).take_while(|_| !mite.wither()).count(), 2400 - 77 - 1);
        let shell = back("shulker").shell;
        assert_eq!((shell.face, shell.peek, shell.color), (3, 30, 5));
        assert_eq!(back("zombie").shell.color, PLAIN);
    }
}
