//! Bosses and magic: wither, ender dragon, elder guardian, evoker and creatures built by hand.

use std::f64::consts::TAU;

use rc_protocol::{BlockPos, Compound, Nbt, Text};
use rc_world::ItemStack;
use rc_world::chunk::{MAX_Y, MIN_Y};

use crate::clouds::Cloud;
use crate::combat::Blame;
use crate::combat::Mark;
use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::fishing::Float;
use crate::missiles::Missile;
use crate::mobs::{Creature, Foe, Mob, block_at, distance, facing, turn};
use crate::motion::Aabb;
use crate::packets::{self, Meta, boss_bar, sound};
use crate::play::Aim;
use crate::props::{Prop, field};
use crate::raid::{Bar, fresh_id};
use crate::server::Server;
use crate::species;
use crate::world::Pid;

/// Ticks in which a freshly built wither gathers its strength
const BIRTH: i32 = 220;
/// Ticks the dragon takes to dissolve
const FAREWELL: i32 = 200;
/// Radius and height of the circles the dragon flies
const CIRCLE: (f64, f64) = (36.0, 18.0);
/// Distance up to which bars are visible
const AUDIENCE: f64 = 100.0;
/// Parts of the dragon that clients can hit separately. The first is the head.
pub const PARTS: i32 = 8;

/// Special projectiles without an item
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bolt {
    /// Skull of the wither, the blue ones are slower
    Skull { charged: bool },
    /// Fireball of the dragon
    Breath,
    /// Small fireball of a blaze or out of a dispenser
    Ember,
    /// Exploding fireball of a ghast
    Fireball,
    /// Wind charge
    Gust,
    /// Firework rocket: ticks until it goes off, who is pulled along by it, and whether it was aimed
    Rocket { fuse: u32, rider: Option<i32>, aimed: bool },
    /// Float of a fishing rod
    Float(Float),
}

/// State of bosses and spellcasters. Everyone else never uses it.
#[derive(Clone, Debug, Default)]
pub struct Craft {
    /// The wither cannot be hurt for this many ticks yet.
    pub birth: i32,
    /// Targets of the three heads and when each shoots next
    heads: [i32; 3],
    ready: [u32; 3],
    /// Ticks until the wither breaks through the blocks around it
    wrath: i32,
    /// Place around which the dragon circles
    home: Option<[f64; 3]>,
    angle: f64,
    phase: i32,
    timer: i32,
    /// Crystal that heals the dragon
    crystal: Option<i32>,
    /// Spell, its remaining ticks and until it takes effect
    spell: i32,
    cast: i32,
    /// Earliest age for summoning and for fangs
    again: [u32; 2],
    /// Target of the guardian's beam and since how many ticks
    beam: i32,
    charge: i32,
    /// Ticks after which a summoned vex fades, 0 = never
    pub life: i32,
}

impl Craft {
    pub fn store(&self, tag: &mut Compound) {
        if self.birth > 0 {
            tag.put("Invul", self.birth);
        }
        if self.life > 0 {
            tag.put("LifeTicks", self.life);
        }
        if let Some(home) = self.home {
            tag.put("DragonHome", home.into_iter().map(Nbt::Double).collect::<Vec<_>>());
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        let int = |key: &str| tag.int(key).map_or(0, |v| v as i32);
        (self.birth, self.life) = (int("Invul").clamp(0, BIRTH), int("LifeTicks").max(0));
        let home = tag.list("DragonHome").map(|h| h.iter().filter_map(Nbt::as_f64).collect::<Vec<_>>());
        self.home = home.and_then(|home| home.try_into().ok());
    }
}

impl Mob {
    pub fn boss(&self) -> bool {
        matches!(self.species.name, "wither" | "ender_dragon")
    }

    /// Below half its health arrows no longer harm the wither.
    fn armored(&self) -> bool {
        self.species.name == "wither" && self.health <= self.max_health() / 2.0
    }

    /// Does this damage bounce off?
    pub fn shrugs(&self, projectile: bool, kind: &str) -> bool {
        if kind == "generic_kill" || kind == "out_of_world" {
            return false;
        }
        match self.species.name {
            "wither" => {
                self.craft.birth > 0 || projectile && self.armored() || matches!(kind, "drown" | "wither_skull")
            }
            "ender_dragon" => !matches!(kind, "player_attack" | "arrow" | "thrown" | "explosion" | "trident" | "magic"),
            _ => false,
        }
    }

    pub fn craft_fields(&self, mut meta: Meta) -> Meta {
        let craft = &self.craft;
        let mut number = |name: &str, value: i32| {
            if let Some(index) = field(name, 1) {
                let old = std::mem::replace(&mut meta, Meta::new(0));
                meta = old.varint(index, value);
            }
        };
        match self.species.name {
            "wither" => {
                for (name, target) in ["A", "B", "C"].iter().zip(craft.heads) {
                    number(&format!("WitherBoss.DATA_TARGET_{name}"), target);
                }
                number("WitherBoss.DATA_ID_INV", craft.birth);
            }
            "ender_dragon" => number("EnderDragon.DATA_PHASE", if self.alive() { craft.phase } else { 9 }),
            "guardian" | "elder_guardian" => number("Guardian.DATA_ID_ATTACK_TARGET", craft.beam),
            "evoker" | "illusioner" => {
                if let Some(index) = field("SpellcasterIllager.DATA_SPELL_CASTING_ID", 0) {
                    meta = meta.byte(index, craft.spell as u8);
                }
            }
            _ => {}
        }
        meta
    }
}

fn spin(angle: f64, reach: f64) -> [f64; 2] {
    [angle.cos() * reach, angle.sin() * reach]
}

impl Server {
    // ---- Bars ------------------------------------------------------------------------

    /// Shows the health of all bosses to everyone nearby.
    pub fn tick_bars(&mut self) {
        let mut bars = std::mem::take(&mut self.saga.bars);
        let mut live = Vec::new();
        for (_, entity) in self.entities.iter() {
            if let Kind::Mob(mob) = &entity.kind
                && mob.boss()
                && mob.alive()
            {
                live.push((entity.id, mob.species.name, mob.health / mob.max_health(), entity.pos));
            }
        }
        bars.retain_mut(|(id, bar)| {
            let stays = live.iter().any(|(other, ..)| other == id);
            if !stays {
                self.hide_bar(bar);
            }
            stays
        });
        for (id, name, share, pos) in live {
            let place = bars.iter().position(|(other, _)| *other == id).unwrap_or_else(|| {
                bars.push((id, Bar::new(fresh_id())));
                bars.len() - 1
            });
            let color = if name == "wither" { boss_bar::PURPLE } else { boss_bar::PINK };
            let title = Text::translate(&format!("entity.minecraft.{name}"), Vec::new());
            self.show_bar(&mut bars[place].1, &title, share.clamp(0.0, 1.0), color, |p| {
                distance(p.pos, pos) < AUDIENCE
            });
        }
        self.saga.bars = bars;
    }

    // ---- Wither ----------------------------------------------------------------------

    /// One tick in the life of a wither.
    pub fn rage(&mut self, index: usize, entity: &mut Entity, mob: &mut Mob) {
        if mob.craft.birth > 0 {
            mob.craft.birth -= 1;
            mob.halt();
            entity.velocity = [0.0; 3];
            if mob.craft.birth % 10 == 0 {
                mob.health = (mob.health + 10.0).min(mob.max_health());
                mob.dirty = true;
            }
            if mob.craft.birth == 0 {
                let foe = Foe { id: entity.id, pos: entity.pos, name: "wither" };
                self.blast(mob.eyes(entity.pos), 7.0, Blame::Mob(foe), self.level.rules.mob_griefing, false);
                self.sound_everywhere("entity.wither.spawn");
            }
            return;
        }
        if entity.age.is_multiple_of(20) {
            mob.health = (mob.health + 1.0).min(mob.max_health());
            mob.dirty = true;
        }
        self.aim_heads(index, entity, mob);
        let target = self.creature(mob.craft.heads[0]);

        // It hovers a little above its victim, later at eye level.
        let mut motion = entity.velocity;
        motion[1] *= 0.6;
        if let Some(foe) = &target {
            let hover = if mob.armored() { 0.0 } else { 5.0 };
            if entity.pos[1] < foe.pos[1] + hover {
                let lift = motion[1].max(0.0);
                motion[1] = lift + 0.3 - lift * 0.6;
            }
            let [dx, dz] = [foe.pos[0] - entity.pos[0], foe.pos[2] - entity.pos[2]];
            let flat = dx.hypot(dz);
            if flat > 3.0 {
                motion[0] += dx / flat * 0.3 - motion[0] * 0.6;
                motion[2] += dz / flat * 0.3 - motion[2] * 0.6;
            }
            entity.yaw = turn(entity.yaw, facing(entity.pos, foe.pos), 20.0);
            mob.gaze = Some((foe.eyes, 10));
        }
        let moved = self.world.walk(mob.body(entity.pos), motion, 0.6);
        entity.pos = std::array::from_fn(|i| entity.pos[i] + moved[i]);
        entity.velocity = std::array::from_fn(|i| moved[i] * 0.91);
        mob.head = entity.yaw;

        if mob.craft.wrath > 0 {
            mob.craft.wrath -= 1;
            if mob.craft.wrath == 0 && self.level.rules.mob_griefing {
                self.break_through(entity, mob);
            }
        }
    }

    fn aim_heads(&mut self, index: usize, entity: &mut Entity, mob: &mut Mob) {
        let before = mob.craft.heads;
        for head in 0..3 {
            let known = self.creature(mob.craft.heads[head]);
            let fits = |foe: &Creature| {
                let mortal = foe.player.is_none_or(|pid| self.players[pid].mode.mortal());
                mortal && distance(foe.pos, entity.pos) < 40.0 && self.sees(mob.eyes(entity.pos), foe.eyes)
            };
            let known = known.filter(|foe| fits(foe));
            let foe = match known {
                None if entity.age % 10 == head as u32 => self.prey_of_wither(index, entity, mob),
                known => known,
            };
            mob.craft.heads[head] = foe.as_ref().map_or(0, |foe| foe.id);
            let Some(foe) = foe.filter(|_| entity.age >= mob.craft.ready[head]) else { continue };
            let from = self.head_of(entity, head);
            let pause = if head == 0 { 40 } else { 40 + self.rng.below(20) };
            mob.craft.ready[head] = entity.age + pause;
            let aim = [foe.eyes[0] - from[0], foe.body.min[1] + 0.9 - from[1], foe.eyes[2] - from[2]];
            let charged = head == 0 && self.rng.below(1000) == 0;
            self.fire_bolt(entity.id, "wither_skull", Bolt::Skull { charged }, from, aim);
            self.sound("entity.wither.shoot", sound::HOSTILE, from, 1.0, 1.0);
        }
        mob.dirty |= before != mob.craft.heads;
    }

    /// Everything that is alive and not undead
    fn prey_of_wither(&self, index: usize, entity: &Entity, mob: &Mob) -> Option<Creature> {
        let eyes = mob.eyes(entity.pos);
        let player = (self.level.difficulty > 0)
            .then(|| self.nearest_player(entity.pos, 40.0, |p| p.mode.mortal() && self.sees(eyes, p.eyes())))
            .flatten();
        if let Some(player) = player.and_then(|(pid, _)| self.creature(self.players[pid].entity)) {
            return Some(player);
        }
        let area = Aabb::standing(entity.pos, 0.0, 0.0).grown([20.0, 8.0, 20.0]);
        let near = self.mobs_near(area).into_iter().filter(|i| *i != index);
        let alive = near.filter(|i| {
            matches!(self.entities.get(*i).map(|e| &e.kind), Some(Kind::Mob(m)) if !m.species.undead && !m.boss()
                && m.species.name != "ghast")
        });
        let seen = alive.filter_map(|i| self.mob_creature(i)).filter(|c| self.sees(eyes, c.eyes));
        seen.min_by(|a, b| distance(a.pos, entity.pos).total_cmp(&distance(b.pos, entity.pos)))
    }

    fn head_of(&self, entity: &Entity, head: usize) -> [f64; 3] {
        let [x, y, z] = entity.pos;
        if head == 0 {
            return [x, y + 3.0, z];
        }
        let side = f64::from(entity.yaw + 180.0 * (head as f32 - 1.0)).to_radians();
        [x + side.cos() * 1.3, y + 2.2, z + side.sin() * 1.3]
    }

    pub fn fire_bolt(&mut self, owner: i32, name: &str, bolt: Bolt, from: [f64; 3], aim: [f64; 3]) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", &format!("minecraft:{name}")) else { return };
        let length = distance(aim, [0.0; 3]).max(1e-6);
        let missile = Missile { owner, kind, item: ItemStack::EMPTY, arrow: None, bolt: Some(bolt) };
        self.spawn(Kind::Missile(Box::new(missile)), from, aim.map(|v| v / length * 0.1));
    }

    fn break_through(&mut self, entity: &Entity, mob: &Mob) {
        let hard = self.data.tag("minecraft:block", "minecraft:wither_immune");
        let mut broke = false;
        for pos in mob.body(entity.pos).grown([0.9, 0.5, 0.9]).blocks().collect::<Vec<_>>() {
            let state = self.world.block(pos);
            let block = i32::from(self.data.block_of[usize::from(state)]);
            if self.data.is_air(state) || self.data.fluid[usize::from(state)] != 0 || hard.contains(&block) {
                continue;
            }
            self.world.drop_loot(pos, state, &ItemStack::EMPTY, &mut self.rng);
            self.world.spill(pos);
            self.world.place(pos, 0);
            broke = true;
        }
        if broke {
            self.sound("entity.wither.break_block", sound::HOSTILE, entity.pos, 1.0, 1.0);
        }
    }

    /// Bosses take a wound personally.
    pub fn provoke(&mut self, mob: &mut Mob) {
        if mob.species.name == "wither" && mob.craft.wrath == 0 {
            mob.craft.wrath = 20;
        }
    }

    /// Loot that is in no table
    pub fn fall_of_boss(&mut self, entity: &Entity, mob: &Mob) {
        if mob.species.name == "wither" && self.level.rules.mob_drops {
            self.scatter(entity.pos, ItemStack::new(self.data.item_id("nether_star").unwrap_or(0), 1));
        }
        if mob.species.name == "ender_dragon" {
            self.sound_everywhere("entity.ender_dragon.death");
        }
    }

    /// A sound everyone in this dimension hears no matter how far away they are
    fn sound_everywhere(&mut self, name: &str) {
        let Some(id) = self.sound_id(name) else { return };
        for (_, player) in self.players.locals_mut() {
            player.out.send(packets::sound(id, sound::HOSTILE, player.pos, 1.0, 1.0, 0));
        }
    }

    // ---- Special projectiles ---------------------------------------------------------

    /// Skulls and fireballs accelerate instead of falling. `false` if one is gone.
    pub fn tick_bolt(&mut self, index: usize, entity: &mut Entity, bolt: Bolt) -> bool {
        let Kind::Missile(missile) = &entity.kind else { return false };
        let owner = missile.owner;
        let speed = distance(entity.velocity, [0.0; 3]);
        if entity.age > 600 || speed < 1e-6 {
            return false;
        }
        let aim = entity.velocity.map(|v| v / speed);
        let block = self.world.raycast(entity.pos, aim, speed, Aim::Solid);
        let reach = block.as_ref().map_or(speed, |hit| hit.distance);
        // The shooter does not hit itself.
        let victim = self.struck(entity.pos, aim, reach, owner, 0, &[]);
        if victim.is_some() || block.is_some() {
            let way = victim.as_ref().map_or(reach, |(_, away)| *away);
            let at: [f64; 3] = std::array::from_fn(|i| entity.pos[i] + aim[i] * way);
            let victim = victim.map(|(mark, _)| mark);
            if let Some(hit) = block.as_ref().filter(|_| victim.is_none()) {
                self.struck_block(hit.pos, hit.face, at, false);
            }
            if bolt == Bolt::Gust {
                // It bursts slightly in front of the wall, otherwise the wall would take the brunt.
                let out = block.filter(|_| victim.is_none()).map_or([0, 0, 0], |hit| {
                    let next = crate::blocks::step(BlockPos::new(0, 0, 0), hit.face);
                    [next.x, next.y, next.z]
                });
                self.gust(std::array::from_fn(|i| at[i] + f64::from(out[i]) * 0.25), owner, victim);
            } else if bolt == Bolt::Ember {
                self.sear(owner, block.filter(|_| victim.is_none()), victim);
            } else if bolt == Bolt::Fireball {
                self.detonate(at, owner, victim);
            } else {
                self.burst(at, bolt, owner, victim);
            }
            return false;
        }
        entity.pos = std::array::from_fn(|i| entity.pos[i] + entity.velocity[i]);
        if !self.world.is_loaded(rc_world::ChunkPos::at(entity.pos[0], entity.pos[2])) {
            return false;
        }
        if bolt != Bolt::Gust {
            let drag = if bolt == (Bolt::Skull { charged: true }) { 0.73 } else { 0.95 };
            entity.velocity = std::array::from_fn(|i| (entity.velocity[i] + aim[i] * 0.1) * drag);
        }
        self.rehome(index, entity);
        true
    }

    fn burst(&mut self, at: [f64; 3], bolt: Bolt, owner: i32, victim: Option<Mark>) {
        let name = if bolt == Bolt::Breath { "ender_dragon" } else { "wither" };
        let foe = Foe { id: owner, pos: at, name };
        if bolt == Bolt::Breath {
            self.spawn_prop(Prop::Cloud(Cloud::breath(owner)), at, 0.0);
            self.sound("entity.dragon_fireball.explode", sound::HOSTILE, at, 1.0, 1.0);
            return;
        }
        let hit = match victim {
            Some(Mark::Player(pid)) => {
                let hit = self.hurt_by(pid, "wither_skull", self.scaled(8.0), None, Some(foe));
                let seconds = [0, 0, 10, 40][self.level.difficulty.clamp(0, 3) as usize];
                if let Some(wither) = self.data.effect_id("wither").filter(|_| hit && seconds > 0) {
                    self.add_effect(pid, Effect::new((wither, seconds * 20, 1)), 1.0, None);
                }
                hit && !self.is_alive(pid)
            }
            Some(Mark::Mob(index)) => {
                self.hurt_mob(index, "wither_skull", 8.0, Some(owner))
                    && matches!(self.entities.get(index).map(|e| &e.kind), Some(Kind::Mob(mob)) if !mob.alive())
            }
            None => false,
        };
        if let Some(Kind::Mob(shooter)) =
            self.entities.by_id(owner).and_then(|i| self.entities.get_mut(i)).map(|e| &mut e.kind)
            && hit
        {
            shooter.health = (shooter.health + 5.0).min(shooter.max_health());
        }
        self.blast(at, 1.0, Blame::Mob(foe), self.level.rules.mob_griefing, false);
    }

    // ---- Dragon ----------------------------------------------------------------------

    /// One tick in the life of the dragon. `false` once it has dissolved.
    pub fn soar(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if !mob.alive() {
            mob.dying += 1;
            entity.pos[1] += 0.1;
            entity.yaw = (entity.yaw + 5.0).rem_euclid(360.0);
            // The experience comes in portions, the largest at the end.
            let share = if mob.dying == FAREWELL { 100 } else { 40 };
            if (mob.dying > 150 && mob.dying % 5 == 0 || mob.dying == FAREWELL)
                && self.level.rules.mob_drops
                && let Some((pid, _)) = self.nearest_player(entity.pos, 150.0, |p| p.alive())
            {
                self.give_experience(pid, share);
            }
            return mob.dying < FAREWELL;
        }
        let home = *mob.craft.home.get_or_insert(entity.pos);
        let prey = self.nearest_player(home, 150.0, |p| p.mode.mortal()).map(|(pid, _)| pid);
        let prey = prey.filter(|_| self.level.difficulty > 0);
        let craft = &mut mob.craft;
        craft.timer += 1;
        let before = craft.phase;
        let [cx, cz] = spin(craft.angle, CIRCLE.0);
        let orbit = [home[0] + cx, home[1] + CIRCLE.1 + (craft.angle * 1.7).sin() * 5.0, home[2] + cz];
        let (goal, pace) = match (craft.phase, prey) {
            (1, Some(pid)) => {
                let pos = self.players[pid].pos;
                ([pos[0], pos[1] + 12.0, pos[2]], 0.7)
            }
            (8, Some(pid)) => (self.players[pid].pos, 1.2),
            _ => (orbit, 0.8),
        };
        let away = distance(goal, entity.pos);
        match (craft.phase, prey) {
            (1, Some(pid)) => {
                let foe = self.players[pid].eyes();
                let from = head(entity);
                if craft.timer > 20 && distance(foe, from) < 64.0 && self.sees(from, foe) {
                    let aim = std::array::from_fn(|i| foe[i] - from[i]);
                    self.fire_bolt(entity.id, "dragon_fireball", Bolt::Breath, from, aim);
                    self.sound("entity.ender_dragon.shoot", sound::HOSTILE, entity.pos, 10.0, 1.0);
                    (craft.phase, craft.timer) = (0, 0);
                } else if craft.timer > 200 {
                    (craft.phase, craft.timer) = (0, 0);
                }
            }
            (8, Some(_)) if away > 4.0 && craft.timer < 120 => {}
            (0, _) => {
                if away < 12.0 {
                    craft.angle = (craft.angle + TAU / 8.0) % TAU;
                    if prey.is_some() && craft.timer > 60 && self.rng.below(4) == 0 {
                        (craft.phase, craft.timer) = (if self.rng.below(2) == 0 { 1 } else { 8 }, 0);
                    }
                }
            }
            _ => (craft.phase, craft.timer) = (0, 0),
        }
        mob.dirty |= before != craft.phase;
        for axis in 0..3 {
            let wanted = (goal[axis] - entity.pos[axis]) / away.max(1e-6) * pace;
            entity.velocity[axis] += (wanted - entity.velocity[axis]) * 0.06;
            entity.pos[axis] += entity.velocity[axis];
        }
        entity.pos[1] = entity.pos[1].clamp(f64::from(MIN_Y), f64::from(MAX_Y) + 40.0);
        // Its model looks backwards.
        let ahead = std::array::from_fn(|i| entity.pos[i] + entity.velocity[i]);
        entity.yaw = turn(entity.yaw, facing(entity.pos, ahead) + 180.0, 6.0);
        mob.head = entity.yaw;
        self.collide(entity, mob);
        if self.level.rules.mob_griefing && entity.age.is_multiple_of(4) {
            self.crush(entity, mob);
        }
        self.recover(entity, mob);
        if self.rng.below(200) == 0 {
            self.sound("entity.ender_dragon.growl", sound::HOSTILE, entity.pos, 2.5, 1.0);
        }
        true
    }

    /// The body rams, the wings throw everyone aside.
    fn collide(&mut self, entity: &Entity, mob: &Mob) {
        let foe = Foe { id: entity.id, pos: entity.pos, name: "ender_dragon" };
        let body = mob.body(entity.pos);
        for pid in self.players_near(body.grown([3.0, 0.0, 3.0])) {
            let player = &self.players[pid];
            if !player.mode.mortal() {
                continue;
            }
            let near = body.touches(&player.body());
            let way = [player.pos[0] - entity.pos[0], player.pos[2] - entity.pos[2]];
            let harm = if near { 10.0 } else { 5.0 };
            if self.hurt_by(pid, "mob_attack", self.scaled(harm), None, Some(foe)) {
                self.push(pid, way, 1.5);
            }
        }
    }

    fn crush(&mut self, entity: &Entity, mob: &Mob) {
        let hard = self.data.tag("minecraft:block", "minecraft:dragon_immune");
        let soft = self.data.tag("minecraft:block", "minecraft:dragon_transparent");
        let mut last = None;
        for pos in mob.body(entity.pos).blocks().collect::<Vec<_>>() {
            let state = self.world.block(pos);
            let block = i32::from(self.data.block_of[usize::from(state)]);
            if !self.data.is_air(state) && !hard.contains(&block) && !soft.contains(&block) {
                self.world.place(pos, 0);
                last = Some((pos, state));
            }
        }
        if let Some((pos, state)) = last {
            self.tracker.emit(entity.cell, &packets::level_event(2001, pos, i32::from(state)));
        }
    }

    /// Crystals nearby heal it.
    fn recover(&mut self, entity: &Entity, mob: &mut Mob) {
        if !entity.age.is_multiple_of(10) {
            return;
        }
        let area = mob.body(entity.pos).grown([32.0; 3]);
        let crystals = self.props_near(area).filter_map(|i| self.entities.get(i));
        let crystals = crystals.filter(|e| matches!(&e.kind, Kind::Prop(p) if matches!(**p, Prop::Crystal(_))));
        let near = crystals.min_by(|a, b| distance(a.pos, entity.pos).total_cmp(&distance(b.pos, entity.pos)));
        mob.craft.crystal = near.map(|e| e.id);
        if mob.craft.crystal.is_some() && mob.health < mob.max_health() {
            mob.health = (mob.health + 1.0).min(mob.max_health());
            mob.dirty = true;
        }
    }

    /// If the crystal that is healing it bursts, the dragon suffers too.
    pub fn crystal_broken(&mut self, id: i32, by: Option<Pid>) {
        let hangs = |e: &Entity| matches!(&e.kind, Kind::Mob(mob) if mob.craft.crystal == Some(id));
        let dragons: Vec<usize> = self.entities.iter().filter(|(_, e)| hangs(e)).map(|(i, _)| i).collect();
        let source = by.map(|pid| self.players[pid].entity);
        for index in dragons {
            self.hurt_mob(index, "explosion", 10.0, source);
        }
    }

    // ---- Magic -----------------------------------------------------------------------

    /// An evoker fights with spells and stays away from everyone.
    pub fn conjure(&mut self, entity: &mut Entity, mob: &mut Mob, foe: &Creature, visible: bool) {
        if mob.craft.cast > 0 {
            mob.halt();
            mob.craft.cast -= 1;
            let lasts = if mob.craft.spell == 1 { 100 } else { 40 };
            if mob.craft.cast == lasts - 20 {
                self.sound("entity.evoker.cast_spell", sound::HOSTILE, entity.pos, 1.0, 1.0);
                if mob.craft.spell == 1 {
                    self.summon_vexes(entity, mob, foe);
                } else {
                    self.raise_fangs(entity, foe);
                }
            }
            if mob.craft.cast == 0 {
                (mob.craft.spell, mob.dirty) = (0, true);
            }
            return;
        }
        let area = mob.body(entity.pos).grown([16.0; 3]);
        let vexes = self.mobs_near(area).into_iter().filter(
            |i| matches!(self.entities.get(*i).map(|e| &e.kind), Some(Kind::Mob(m)) if m.species.name == "vex"),
        );
        let few = (vexes.count() as u32) < self.rng.below(8) + 1;
        let spell = match () {
            () if !visible => 0,
            () if entity.age >= mob.craft.again[0] && few => 1,
            () if entity.age >= mob.craft.again[1] => 2,
            () => 0,
        };
        if spell > 0 {
            let (lasts, pause, name) = [(100, 340, "prepare_summon"), (40, 100, "prepare_attack")][spell - 1];
            mob.craft.spell = spell as i32;
            mob.craft.cast = lasts;
            mob.craft.again[spell - 1] = entity.age + pause;
            mob.dirty = true;
            self.sound(&format!("entity.evoker.{name}"), sound::HOSTILE, entity.pos, 1.0, 1.0);
            return;
        }
        let away = distance(foe.pos, entity.pos);
        if away < 8.0 {
            let back = std::array::from_fn(|i| entity.pos[i] * 2.0 - foe.pos[i]);
            self.go(entity, mob, back, 0.8);
        } else if away > 12.0 || !visible {
            self.go(entity, mob, foe.pos, 1.0);
        }
    }

    fn summon_vexes(&mut self, entity: &Entity, mob: &Mob, foe: &Creature) {
        let Some(vex) = species::by_name("vex") else { return };
        let sword = ItemStack::new(self.data.item_id("iron_sword").unwrap_or(0), 1);
        for _ in 0..3 {
            let mut side = || f64::from(self.rng.below(5) as i32 - 2);
            let at = [entity.pos[0] + side(), entity.pos[1] + 1.0, entity.pos[2] + side()];
            let life = 20 * (30 + self.rng.below(90) as i32);
            let (target, sword, band) = (foe.id, sword.clone(), mob.band.clone());
            self.spawn_mob(vex, at, |vex| {
                (vex.craft.life, vex.target, vex.held) = (life, Some(target), sword);
                vex.kept = band.is_some();
            });
        }
    }

    fn raise_fangs(&mut self, entity: &Entity, foe: &Creature) {
        let [x, _, z] = entity.pos;
        let toward = (foe.pos[2] - z).atan2(foe.pos[0] - x);
        let (low, high) = (foe.pos[1].min(entity.pos[1]), foe.pos[1].max(entity.pos[1]) + 1.0);
        let mut places = Vec::new();
        if distance(foe.pos, entity.pos) < 3.0 {
            places.extend((0..5).map(|i| (toward + f64::from(i) * TAU / 5.0, 1.5, 0)));
            places.extend((0..8).map(|i| (toward + f64::from(i) * TAU / 8.0 + 1.257, 2.5, 3)));
        } else {
            places.extend((0..16).map(|i| (toward, 1.25 * f64::from(i + 1), i)));
        }
        for (angle, reach, delay) in places {
            let [dx, dz] = spin(angle, reach);
            let floor = self.floor_between([x + dx, high, z + dz], low);
            if let Some(y) = floor {
                let fangs = Prop::Fangs { warmup: delay + 1, owner: entity.id };
                self.spawn_prop(fangs, [x + dx, y, z + dz], angle.to_degrees() as f32);
            }
        }
    }

    /// Highest floor below this point, but not below `low`
    fn floor_between(&self, [x, high, z]: [f64; 3], low: f64) -> Option<f64> {
        let mut block = block_at([x, high, z]);
        while f64::from(block.y) >= low.floor() - 1.0 {
            let under = block.offset(0, -1, 0);
            let top = self.data.collision(self.world.block(under)).iter().map(|b| f64::from(b[4])).reduce(f64::max);
            if let Some(top) = top.filter(|_| self.data.collision(self.world.block(block)).is_empty()) {
                return Some(f64::from(under.y) + top);
            }
            block = under;
        }
        None
    }

    /// Guardians charge a beam that only takes effect at the end.
    pub fn focus(&mut self, entity: &mut Entity, mob: &mut Mob, foe: &Creature, visible: bool) {
        let elder = mob.species.name == "elder_guardian";
        let away = distance(foe.pos, entity.pos);
        if !visible || away > 15.0 {
            self.lose_focus(mob);
            self.go(entity, mob, foe.pos, 1.0);
            return;
        }
        mob.halt();
        if mob.craft.beam != foe.id {
            if mob.cooldown > 0 {
                return;
            }
            (mob.craft.beam, mob.craft.charge, mob.dirty) = (foe.id, 0, true);
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 21));
        }
        mob.craft.charge += 1;
        if mob.craft.charge < if elder { 60 } else { 80 } {
            return;
        }
        let hard = self.level.difficulty == 3;
        let magic = 1.0 + if hard { 2.0 } else { 0.0 } + if elder { 2.0 } else { 0.0 };
        let culprit = Foe { id: entity.id, pos: entity.pos, name: mob.species.name };
        let damage = magic + self.scaled(mob.species.damage);
        match (foe.player, foe.index) {
            (Some(pid), _) => _ = self.hurt_by(pid, "indirect_magic", damage, None, Some(culprit)),
            (_, Some(index)) => _ = self.hurt_mob(index, "indirect_magic", damage, Some(entity.id)),
            _ => {}
        }
        self.lose_focus(mob);
        mob.cooldown = 60;
    }

    pub fn lose_focus(&self, mob: &mut Mob) {
        mob.dirty |= mob.craft.beam != 0;
        (mob.craft.beam, mob.craft.charge) = (0, 0);
    }

    /// Abilities that work without a target. Called every tick.
    pub fn bewitch(&mut self, entity: &mut Entity, mob: &mut Mob) {
        match mob.species.name {
            "vex" if mob.craft.life > 0 => {
                mob.craft.life -= 1;
                if mob.craft.life == 0 {
                    // Summoned vexes wither away.
                    mob.craft.life = 20;
                    self.wound(entity, mob, "starve", 1.0, None);
                }
            }
            "guardian" | "elder_guardian" if mob.target.is_none() && mob.craft.beam != 0 => self.lose_focus(mob),
            "evoker" if mob.target.is_none() && mob.craft.spell != 0 => {
                (mob.craft.spell, mob.craft.cast, mob.dirty) = (0, 0, true);
            }
            _ => {}
        }
        let clock = entity.age.wrapping_add(entity.id as u32);
        if mob.species.name == "elder_guardian" && clock.is_multiple_of(1200) {
            let Some(fatigue) = self.data.effect_id("mining_fatigue") else { return };
            for pid in self.players.local_ids() {
                let player = &self.players[pid];
                if player.mode.mortal() && player.alive() && distance(player.pos, entity.pos) < 50.0 {
                    self.players[pid].out.send(packets::game_event(10, 1.0));
                    self.add_effect(pid, Effect::new((fatigue, 6000, 2)), 1.0, None);
                }
            }
        }
    }

    // ---- Built by hand ---------------------------------------------------------------

    /// A block was placed: does it complete a golem or a wither?
    pub fn awaken(&mut self, pos: BlockPos) {
        let name = |pos: BlockPos| self.data.block(self.world.block(pos)).short_name();
        let sides = [(1, 0), (0, 1)];
        let (parts, kind, height) = match name(pos) {
            "wither_skeleton_skull" | "wither_skeleton_wall_skull" => {
                let base = |pos: BlockPos| matches!(name(pos), "soul_sand" | "soul_soil");
                let skull = |pos: BlockPos| name(pos).starts_with("wither_skeleton_");
                let frame = sides.iter().flat_map(|side| [-1, 0, 1].map(|shift| (*side, shift))).find_map(
                    |((dx, dz), shift)| {
                        let mid = pos.offset(dx * shift, 0, dz * shift);
                        let row = |y: i32| [-1, 0, 1].map(|i| mid.offset(dx * i, y, dz * i));
                        let stem = mid.offset(0, -2, 0);
                        let clear = [-1, 1].iter().all(|i| name(stem.offset(dx * i, 0, dz * i)) == "air");
                        (row(0).into_iter().all(skull) && row(-1).into_iter().all(base) && base(stem) && clear)
                            .then(|| [row(0).to_vec(), row(-1).to_vec(), vec![stem]].concat())
                    },
                );
                let Some(frame) = frame.filter(|_| self.level.difficulty > 0) else { return };
                (frame, "wither", 0.55)
            }
            "carved_pumpkin" | "jack_o_lantern" => {
                let (chest, legs) = (pos.offset(0, -1, 0), pos.offset(0, -2, 0));
                if name(chest) == "snow_block" && name(legs) == "snow_block" {
                    (vec![pos, chest, legs], "snow_golem", 0.05)
                } else if name(chest) == "iron_block" && name(legs) == "iron_block" {
                    let arms = sides.map(|(dx, dz)| [chest.offset(dx, 0, dz), chest.offset(-dx, 0, -dz)]);
                    let Some(arms) = arms.into_iter().find(|arms| arms.iter().all(|arm| name(*arm) == "iron_block"))
                    else {
                        return;
                    };
                    ([vec![pos, chest, legs], arms.to_vec()].concat(), "iron_golem", 0.05)
                } else {
                    return;
                }
            }
            _ => return,
        };
        let Some(species) = species::by_name(kind) else { return };
        let Some(foot) = parts.iter().min_by_key(|pos| pos.y).copied() else { return };
        for part in parts {
            let state = self.world.block(part);
            self.world.place(part, 0);
            self.tracker.emit(rc_world::ChunkPos::of(part), &packets::level_event(2001, part, i32::from(state)));
        }
        let at = [f64::from(foot.x) + 0.5, f64::from(foot.y) + height, f64::from(foot.z) + 0.5];
        self.spawn_mob(species, at, |mob| {
            mob.kept = true;
            if kind == "wither" {
                mob.craft.birth = BIRTH;
                mob.health = mob.max_health() / 3.0;
            }
        });
    }
}

/// Place of the dragon's head
pub fn head(entity: &Entity) -> [f64; 3] {
    let (sin, cos) = f64::from(entity.yaw + 180.0).to_radians().sin_cos();
    [entity.pos[0] - sin * 6.5, entity.pos[1] + 2.0, entity.pos[2] + cos * 6.5]
}

/// Damage that reaches the dragon: only its head feels it in full.
pub fn softened(amount: f32, head: bool) -> f32 {
    if head { amount } else { amount / 4.0 + amount.min(1.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_data::Rng;

    fn mob(name: &str) -> Option<Mob> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        if !path.exists() || rc_data::init(&path).is_err() {
            return None;
        }
        Some(Mob::new(species::by_name(name).unwrap(), &mut Rng::new(4)))
    }

    #[test]
    fn withers_shrug_off_arrows_when_weakened() {
        let Some(mut wither) = mob("wither") else { return };
        assert_eq!((wither.health, wither.kept), (300.0, true));
        assert!(!wither.shrugs(true, "arrow"));
        wither.health = 150.0;
        assert!(wither.shrugs(true, "arrow") && !wither.shrugs(false, "player_attack"));
        wither.craft.birth = 10;
        assert!(wither.shrugs(false, "player_attack") && !wither.shrugs(false, "generic_kill"));
        let copy = Mob::restore(wither.species, &wither.store(Compound::new()), &mut Rng::new(1));
        assert_eq!((copy.craft.birth, copy.health), (10, 150.0));
    }

    #[test]
    fn only_the_head_of_the_dragon_is_vulnerable() {
        assert_eq!(softened(8.0, true), 8.0);
        assert_eq!(softened(8.0, false), 3.0);
        let Some(dragon) = mob("ender_dragon") else { return };
        assert_eq!(dragon.max_health(), 200.0);
        assert!(dragon.shrugs(false, "in_wall") && !dragon.shrugs(true, "arrow"));
    }
}
