//! Skeleton horses that lightning leaves behind, and the horsemen they lure players to.

use rc_data::loot::choose_enchantments;
use rc_world::ItemStack;

use crate::blocks::step;
use crate::entity::{Entity, Kind};
use crate::mobs::{Mob, block_at};
use crate::props::Prop;
use crate::server::Server;
use crate::species;
use crate::world::Pid;

/// Chance per point of difficulty that a bolt brings a trap
const LURE: f32 = 0.01;
/// The trap snaps shut once a player is this close.
const SNARE: f64 = 10.0;
/// Without a victim it is gone after this many ticks.
const WAIT: i32 = 18_000;
/// Horsemen besides the one on the trap itself
const ESCORT: usize = 3;
/// Entity ticks until the usual protection after a hit begins. Together, nothing hurts the newcomers for three
/// seconds.
const SHELTER: u32 = 50;

impl Server {
    /// How hard the world is by now: 0 when peaceful, up to 6.75. It rises with its age and the moon.
    fn hardship(&self) -> f32 {
        let old = ((self.level.age - 72_000) as f32 / 1_440_000.0).clamp(0.0, 1.0) * 0.25;
        let moon = (self.moonlight() * 0.25).min(old);
        let local = if self.level.difficulty == 1 { moon * 0.5 } else { moon };
        self.level.difficulty as f32 * (0.75 + old + local)
    }

    /// Lightning from the sky sometimes comes with a horse that is not what it seems.
    pub fn set_trap(&mut self, at: [f64; 3]) -> bool {
        let below = self.world.block_id_at(step(block_at(at), 0));
        if !self.level.rules.spawn_mobs || self.tables.rods.contains(below) || self.rng.f32() >= self.hardship() * LURE
        {
            return false;
        }
        self.lay_trap(at)
    }

    /// Lets such a bolt strike near a player, just out of reach.
    pub fn send_trap(&mut self, pid: Pid) -> bool {
        let Some(spot) = self.landing(self.players[pid].pos, (SNARE + 2.0, SNARE + 6.0)) else { return false };
        self.spawn_prop(Prop::Lightning, spot, 0.0);
        self.lay_trap(spot)
    }

    fn lay_trap(&mut self, at: [f64; 3]) -> bool {
        let Some(horse) = species::by_name("skeleton_horse") else { return false };
        self.spawn_mob(horse, at, |mob| mob.trap = Some(0)).is_some()
    }

    /// A trap waits for its victim. `false` if nobody ever came.
    pub fn stalk(&self, mob: &mut Mob) -> bool {
        mob.trap = mob.trap.map(|waited| waited + 1);
        mob.trap.is_none_or(|waited| waited <= WAIT)
    }

    /// If someone is close enough, there is another flash, and four horsemen stand there.
    pub fn spring_trap(&mut self, entity: &mut Entity) {
        let at = entity.pos;
        let Kind::Mob(mob) = &mut entity.kind else { return };
        if mob.trap.is_none() || !mob.alive() || self.nearest_player(at, SNARE, |player| player.alive()).is_none() {
            return;
        }
        mob.trap = None;
        (mob.bond.tame, mob.kept, mob.growth, mob.dirty) = (true, true, 0, true);
        self.spawn_prop(Prop::Lightning, at, 0.0);
        if let Some(rider) = self.raise_rider(at) {
            self.board(entity, rider);
        }
        let Some(horse) = species::by_name("skeleton_horse") else { return };
        for _ in 0..ESCORT {
            let shelter = |mob: &mut Mob| {
                (mob.bond.tame, mob.kept) = (true, true);
                mob.shelter();
            };
            let Some(index) = self.spawn_mob(horse, at, shelter) else { continue };
            let mut push = || (self.rng.f64() - self.rng.f64()) * 1.1485;
            let push = [push(), 0.0, push()];
            let Some(steed) = self.entities.get_mut(index) else { continue };
            steed.velocity = push;
            let steed = steed.id;
            if let Some(rider) = self.raise_rider(at) {
                self.mount(rider, steed);
            }
        }
    }

    /// A skeleton with an iron helmet and an enchanted bow
    fn raise_rider(&mut self, at: [f64; 3]) -> Option<i32> {
        let helmet = self.gild("iron_helmet");
        let bow = self.gild("bow");
        let index = self.spawn_mob(species::by_name("skeleton")?, at, |mob| {
            mob.kept = true;
            mob.held = bow;
            mob.hoard.plates[0] = helmet;
            mob.shelter();
        })?;
        self.entities.get(index).map(|e| e.id)
    }

    /// Equipment of a horseman. The harder the world, the more magic is in it.
    fn gild(&mut self, name: &str) -> ItemStack {
        let mut item = ItemStack::new(self.data.item_id(name).unwrap_or(0), 1);
        let hardship = self.hardship();
        let special = ((hardship - 2.0) / 2.0).clamp(0.0, 1.0);
        let levels = 5 + (special * self.rng.below(18) as f32) as i32;
        let choices = self.data.tag("minecraft:enchantment", "minecraft:on_mob_spawn_equipment");
        for (id, level) in choose_enchantments(self.data, item.id, choices, levels, &mut self.rng) {
            item.enchant(id, level);
        }
        item
    }

    /// Does this creature sit on a skeleton horse? Then it is the one to say where they go.
    pub fn on_horseback(&self, entity: &Entity) -> bool {
        let mount = entity.vehicle.and_then(|id| self.entities.get(self.entities.by_id(id)?));
        matches!(mount.map(|e| &e.kind), Some(Kind::Mob(mob)) if mob.species.name == "skeleton_horse")
    }
}

impl Mob {
    /// Protects a newcomer from any damage for a while.
    fn shelter(&mut self) {
        (self.hurt_at, self.last_damage) = (Some(SHELTER), f32::MAX);
    }
}
