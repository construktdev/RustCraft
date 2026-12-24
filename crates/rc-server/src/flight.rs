//! What lifts players into the air: elytra, fireworks and wind charges. Also the totem that saves
//! them when they come down too hard.

use rc_protocol::BlockPos;
use rc_world::ItemStack;

use crate::blocks::Usage;
use crate::boss::Bolt;
use crate::combat::Mark;
use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::inventory::ARMOR;
use crate::missiles::Missile;
use crate::mobs::distance;
use crate::motion::Aabb;
use crate::packets::{self, Meta, sound};
use crate::play::Aim;
use crate::player::{GameMode, Player};
use crate::server::Server;
use crate::world::Pid;

/// Radius of a wind charge and how hard it pushes
const GUST: (f32, f64) = (1.2, 1.22);
/// Radius in which exploding fireworks injure
const SPARKS: f64 = 5.0;
/// Ticks in which nothing cushions a fall after the launch, since the feet are still on the ground
const LAUNCH: u64 = 10;

/// How a player moves through the air
#[derive(Clone, Copy, Debug, Default)]
pub struct Soar {
    /// Ticks since the elytra were opened, 0 = closed
    pub gliding: u32,
    /// Horizontal part of the last step while gliding
    pub pace: [f64; 2],
    /// Until when the spin attack of a trident lasts
    pub spin: Option<u64>,
    /// Height and tick at which a wind charge launched them. Only what lies below counts as a fall.
    pub gust: Option<(f64, u64)>,
}

impl Soar {
    /// How much of a fall counts. Whoever was lifted by a wind charge only falls from their launch.
    pub fn depth(&mut self, fall: f64, height: f64, ground: bool, tick: u64) -> f64 {
        let Some((launch, at)) = self.gust else { return fall };
        if ground && tick > at + LAUNCH {
            self.gust = None;
        }
        fall.min((launch - height).max(0.0))
    }
}

/// A chestplate slot with elytra that still hold together
fn winged(player: &Player) -> bool {
    let item = &player.items[ARMOR + 1];
    !item.is_empty() && rc_data::data().item(item.id).short_name() == "elytra" && !item.fragile()
}

impl Server {
    // ---- Elytra ----------------------------------------------------------------------

    fn may_glide(&self, pid: Pid) -> bool {
        let player = &self.players[pid];
        let free = !player.ground && !player.flying && player.vehicle.is_none() && player.present();
        free && player.effects.level("levitation") == 0 && winged(player)
    }

    /// The client opens the elytra in midair.
    pub fn spread_wings(&mut self, pid: Pid) {
        let wet = self.data.fluid[usize::from(self.world.block(self.players[pid].block()))] != 0;
        if self.players[pid].soar.gliding == 0 && !wet && self.may_glide(pid) {
            self.players[pid].soar = Soar { gliding: 1, spin: None, ..self.players[pid].soar };
        } else {
            self.fold_wings(pid);
        }
    }

    /// Ends the flight. Clients do not notice that by themselves.
    pub fn fold_wings(&mut self, pid: Pid) {
        let player = &mut self.players[pid];
        (player.soar.gliding, player.soar.pace) = (0, [0.0; 2]);
        player.out.send(Meta::new(player.entity).byte(0, player.visible_flags()).finish());
    }

    pub fn tick_glide(&mut self, pid: Pid) {
        if self.players[pid].soar.gliding == 0 {
            return;
        }
        let ladder = self.tables.of(self.data, self.world.block(self.players[pid].block())).climbable;
        if ladder || !self.may_glide(pid) {
            self.fold_wings(pid);
            return;
        }
        let player = &mut self.players[pid];
        player.soar.gliding += 1;
        if player.soar.gliding.is_multiple_of(20) && player.mode != GameMode::Creative {
            let unbreaking = player.enchantment(&player.items[ARMOR + 1], "unbreaking").max(0) as u32;
            if self.rng.below(unbreaking + 1) == 0 {
                player.items[ARMOR + 1].wear(self.data, 1);
            }
        }
    }

    /// Whoever flies into a wall pays for the lost speed.
    pub fn crash(&mut self, pid: Pid, step: [f64; 2]) {
        let player = &mut self.players[pid];
        let before = std::mem::replace(&mut player.soar.pace, step);
        let body = player.body().grown([0.0, -0.05, 0.0]);
        let blocked = |axis: usize| {
            let mut ahead = [0.0; 3];
            ahead[axis * 2] = before[axis].signum() * 0.02;
            before[axis].abs() > 1e-3
                && step[axis].abs() < before[axis].abs() * 0.9
                && self.world.collides(body.shifted(ahead))
        };
        let after: [f64; 2] = std::array::from_fn(|i| if blocked(i) { 0.0 } else { before[i] });
        if after == before {
            return;
        }
        self.players[pid].soar.pace = after;
        let harm = ((before[0].hypot(before[1]) - after[0].hypot(after[1])) * 10.0 - 3.0) as f32;
        if harm > 0.0 {
            let name = if harm > 4.0 { "entity.player.big_fall" } else { "entity.player.small_fall" };
            self.sound(name, sound::PLAYERS, self.players[pid].pos, 1.0, 1.0);
            self.hurt(pid, "fly_into_wall", harm, None);
        }
    }

    // ---- Fireworks -------------------------------------------------------------------

    /// Lets a rocket rise. `rider` is pulled along by it, `aimed` ones fly straight ahead.
    pub fn launch_rocket(
        &mut self,
        owner: i32,
        item: ItemStack,
        pos: [f64; 3],
        velocity: [f64; 3],
        rider: Option<i32>,
        aimed: bool,
    ) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", "minecraft:firework_rocket") else { return };
        let flight = item.rocket().0.clamp(0, 255) as u32;
        let fuse = 10 * (flight + 1) + self.rng.below(6) + self.rng.below(7);
        let bolt = Some(Bolt::Rocket { fuse, rider, aimed });
        self.spawn(Kind::Missile(Box::new(Missile { owner, kind, item, arrow: None, bolt })), pos, velocity);
        self.sound("entity.firework_rocket.launch", sound::AMBIENT, pos, 3.0, 1.0);
    }

    /// Places a rocket on a block, or in midair the rocket pulls its owner along.
    pub fn ignite_rocket(&mut self, pid: Pid, offhand: bool, spot: Option<[f64; 3]>) {
        let player = &self.players[pid];
        let gliding = player.soar.gliding > 0;
        // While gliding, clients use rockets without a block.
        if gliding == spot.is_some() {
            return;
        }
        let (owner, item) = (player.entity, player.hand(offhand).with_count(1));
        let pos = spot.unwrap_or(player.pos);
        let sway = [0; 2].map(|_| (self.rng.f64() - self.rng.f64()) * 0.002_297);
        self.launch_rocket(owner, item, pos, [sway[0], 0.05, sway[1]], gliding.then_some(owner), false);
        self.consume(pid, offhand);
    }

    /// `false` once it has burned out.
    pub fn tick_rocket(&mut self, index: usize, entity: &mut Entity) -> bool {
        let Kind::Missile(missile) = &entity.kind else { return false };
        let Some(Bolt::Rocket { fuse, rider, aimed }) = missile.bolt else { return false };
        let owner = missile.owner;
        let mut hit = false;
        if let Some(rider) = rider {
            if let Some(player) = self.players.by_entity(rider).and_then(|pid| self.players.get(pid)) {
                entity.pos = player.pos;
            }
        } else {
            if !aimed {
                entity.velocity = [entity.velocity[0] * 1.15, entity.velocity[1] + 0.04, entity.velocity[2] * 1.15];
            }
            let speed = distance(entity.velocity, [0.0; 3]).max(1e-9);
            let aim = entity.velocity.map(|v| v / speed);
            let block = self.world.raycast(entity.pos, aim, speed, Aim::Solid);
            let reach = block.map_or(speed, |hit| hit.distance);
            let victim = self.struck(entity.pos, aim, reach, owner, entity.age, &[]);
            let way = victim.map_or(block.map_or(speed, |hit| (hit.distance - 0.05).max(0.0)), |(_, away)| away);
            entity.pos = std::array::from_fn(|i| entity.pos[i] + aim[i] * way);
            // Rockets without a star just get stuck on blocks.
            let loaded = matches!(&entity.kind, Kind::Missile(missile) if !missile.item.rocket().1.is_empty());
            hit = victim.is_some() || block.is_some() && loaded;
        }
        self.rehome(index, entity);
        if hit || entity.age > fuse {
            self.sparkle(entity, rider);
            return false;
        }
        true
    }

    /// A rocket goes off. Without stars that is harmless.
    fn sparkle(&mut self, entity: &Entity, rider: Option<i32>) {
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 17));
        let Kind::Missile(missile) = &entity.kind else { return };
        let (owner, stars) = (missile.owner, missile.item.rocket().1.len());
        if stars == 0 {
            return;
        }
        let full = 5.0 + 2.0 * stars as f32;
        let from = entity.pos;
        let area = entity.body().grown([SPARKS; 3]);
        let harm = |id: i32, pos: [f64; 3], body: Aabb, server: &Self| {
            let away = distance(pos, from);
            if rider == Some(id) {
                return full;
            }
            let middle = [pos[0], (body.min[1] + body.max[1]) / 2.0, pos[2]];
            if away > SPARKS || !(server.sees(from, pos) || server.sees(from, middle)) {
                return 0.0;
            }
            full * ((SPARKS - away) / SPARKS).sqrt() as f32
        };
        for index in self.mobs_near(area) {
            let Some(victim) = self.entities.get(index) else { continue };
            let harm = harm(victim.id, victim.pos, victim.body(), self);
            if harm > 0.0 {
                self.hurt_mob(index, "fireworks", harm, Some(owner));
            }
        }
        let shooter = self.players.by_entity(owner);
        let foe = self.foe(owner);
        for pid in self.players_near(area) {
            let player = &self.players[pid];
            let harm = harm(player.entity, player.pos, player.body(), self);
            if harm > 0.0 && self.may_duel(shooter, pid) {
                self.hurt_by(pid, "fireworks", harm, shooter, foe);
            }
        }
    }

    // ---- Wind charges ----------------------------------------------------------------

    /// A wind charge bursts. It pushes everyone away and moves what can be moved.
    pub fn gust(&mut self, at: [f64; 3], owner: i32, victim: Option<Mark>) {
        let thrower = self.players.by_entity(owner);
        match victim {
            Some(Mark::Player(pid)) if self.may_duel(thrower, pid) => {
                self.hurt_by(pid, "wind_charge", 1.0, thrower, self.foe(owner));
            }
            Some(Mark::Mob(index)) if matches!(self.entities.get(index).map(|e| &e.kind), Some(Kind::Prop(_))) => {
                self.hit_prop(index, thrower, 1.0);
            }
            Some(Mark::Mob(index)) => _ = self.hurt_mob(index, "wind_charge", 1.0, Some(owner)),
            _ => {}
        }
        self.whirl(at, thrower, GUST);
    }

    /// Wind that starts at a point. Whoever caused it only falls from where it caught them.
    pub fn whirl(&mut self, at: [f64; 3], cause: Option<Pid>, (power, force): (f32, f64)) {
        let mut done = Vec::new();
        for pos in self.blast_area(at, power) {
            self.sway(pos, &mut done);
        }
        self.blow(at, power, force);
        if let Some(player) = cause.and_then(|pid| self.players.get_mut(pid))
            && distance(player.pos, at) < f64::from(power) * 2.0
        {
            player.soar.gust = Some((player.pos[1], self.world.tick));
        }
    }

    /// The wind presses buttons, slams doors and blows out candles.
    fn sway(&mut self, pos: BlockPos, done: &mut Vec<BlockPos>) {
        let data = self.data;
        let state = self.world.block(pos);
        let name = data.block(state).short_name();
        let powered = data.prop(state, "powered") == Some("true");
        match self.tables.of(data, state).usage {
            // Doors of iron resist, and so does whatever is held by redstone.
            Usage::Toggle if !powered && !name.starts_with("iron") => {
                let other = match data.prop(state, "half") {
                    Some("upper") => pos.offset(0, -1, 0),
                    _ => pos,
                };
                // Both halves of a door are one door.
                if !done.contains(&other) {
                    done.push(other);
                    self.toggle(None, pos, state);
                }
            }
            Usage::Lever => self.pull_lever(None, pos, state),
            Usage::Button if !powered => self.press_button(None, pos, state),
            Usage::Bell => self.ring(pos, state),
            Usage::Candle if data.prop(state, "lit") == Some("true") => {
                self.world.place(pos, data.with(state, "lit", "false"));
                self.click_sound(None, "block.candle.extinguish", pos, 1.0, 1.0);
            }
            _ => {}
        }
    }

    // ---- Totem -----------------------------------------------------------------------

    /// A totem in the hand prevents death. `true` if there was one.
    pub fn defy_death(&mut self, pid: Pid) -> bool {
        let player = &mut self.players[pid];
        let totem =
            |item: &ItemStack| !item.is_empty() && rc_data::data().item(item.id).short_name() == "totem_of_undying";
        let Some(offhand) = [false, true].into_iter().find(|hand| totem(player.hand(*hand))) else { return false };
        player.hand_mut(offhand).split(1);
        player.health = 1.0;
        self.clear_effects(pid);
        for (name, ticks, level) in [("regeneration", 900, 1), ("absorption", 100, 1), ("fire_resistance", 800, 0)] {
            if let Some(id) = self.data.effect_id(name) {
                self.add_effect(pid, Effect::new((id, ticks, level)), 1.0, None);
            }
        }
        let player = &mut self.players[pid];
        let packet = packets::entity_event(player.entity, 35);
        match player.cell {
            Some(cell) => _ = self.tracker.emit(cell, &packet),
            None => player.out.send(packet),
        }
        true
    }

    /// Is this player standing in water or in the rain?
    pub fn is_wet(&self, pid: Pid) -> bool {
        let player = &self.players[pid];
        let soaked = |pos: BlockPos| {
            let state = self.world.block(pos);
            self.data.fluid[usize::from(state)] == 1 || self.world.waterlogged(state)
        };
        let block = player.block();
        let sky = |block: BlockPos| self.world.surface(block.x, block.z).is_some_and(|top| top <= block.y);
        player.body().blocks().any(soaked) || self.level.rain > 0.2 && sky(block)
    }
}
