//! Clouds that linger on the ground: potions and the breath of the dragon.

use rc_protocol::{BlockPos, Compound};
use rc_world::ItemStack;

use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::mobs::Foe;
use crate::motion::Aabb;
use crate::packets;
use crate::props::Prop;
use crate::server::Server;

/// Below this radius a cloud disappears.
const SMALLEST: f32 = 0.5;
/// Ticks until the same victim is affected again
const PAUSE: u32 = 20;
/// Effects of a lingering potion last this fraction of their time, instant ones have half their strength.
const SHARE: (f64, f64) = (0.25, 0.5);

#[derive(Clone, Debug)]
pub struct Cloud {
    pub radius: f32,
    /// Change of the radius per tick and per victim
    grow: f32,
    shrink: f32,
    /// Lifetime without the waiting time
    lasts: u32,
    delay: u32,
    /// It is still spreading and harmless.
    pub waits: bool,
    pub owner: i32,
    /// Potion it comes from, without one it is dragon breath
    pub flask: Option<ItemStack>,
    /// Damage of the breath
    harm: f32,
    /// Who is unaffected until when
    spared: Vec<(i32, u32)>,
}

impl Default for Cloud {
    fn default() -> Self {
        Self {
            radius: 3.0,
            grow: -3.0 / 600.0,
            shrink: -0.5,
            lasts: 600,
            delay: 10,
            waits: true,
            owner: -1,
            flask: None,
            harm: 6.0,
            spared: Vec::new(),
        }
    }
}

impl Cloud {
    /// What a fireball of the dragon leaves behind
    pub fn breath(owner: i32) -> Self {
        Self { grow: 4.0 / 600.0, shrink: 0.0, delay: 20, owner, ..Self::default() }
    }

    /// Breath in front of the sitting dragon
    pub fn flame(owner: i32) -> Self {
        Self { radius: 5.0, grow: 0.0, lasts: 200, harm: 3.0, ..Self::breath(owner) }
    }

    /// Dragon breath does not outlive unloading.
    pub fn store(&self, tag: Compound) -> Option<Compound> {
        let flask = self.flask.as_ref()?;
        Some(
            tag.with("Radius", self.radius)
                .with("RadiusPerTick", self.grow)
                .with("RadiusOnUse", self.shrink)
                .with("Duration", self.lasts as i32)
                .with("WaitTime", self.delay as i32)
                .with("ReapplicationDelay", PAUSE as i32)
                .with("potion_duration_scale", SHARE.0 as f32)
                .with("Potion", flask.to_nbt()),
        )
    }

    pub fn restore(tag: &Compound) -> Option<Self> {
        let float = |key: &str, other: f32| tag.double(key).map_or(other, |v| v as f32);
        let fresh = Self::default();
        Some(Self {
            radius: float("Radius", fresh.radius),
            grow: float("RadiusPerTick", fresh.grow),
            shrink: float("RadiusOnUse", fresh.shrink),
            lasts: tag.int("Duration").unwrap_or(600).max(0) as u32,
            delay: tag.int("WaitTime").unwrap_or(10).max(0) as u32,
            flask: Some(ItemStack::from_nbt(tag.compound("Potion")?)),
            ..fresh
        })
    }
}

impl Server {
    /// Leaves a cloud behind where a lingering potion broke.
    pub fn linger(&mut self, at: [f64; 3], flask: &ItemStack, owner: i32) {
        if flask.potion().is_some_and(|potion| !potion.doses.is_empty()) {
            let cloud = Cloud { owner, flask: Some(flask.with_count(1)), ..Cloud::default() };
            self.spawn_prop(Prop::Cloud(cloud), at, 0.0);
        }
    }

    /// `false` once a cloud has dispersed.
    pub fn smolder(&mut self, entity: &mut Entity) -> bool {
        let age = entity.age;
        let Kind::Prop(prop) = &mut entity.kind else { return false };
        let Prop::Cloud(cloud) = &mut **prop else { return false };
        if age >= cloud.lasts + cloud.delay {
            return false;
        }
        let waited = std::mem::replace(&mut cloud.waits, age < cloud.delay);
        if cloud.waits {
            return true;
        }
        cloud.radius += cloud.grow;
        if cloud.radius < SMALLEST {
            return false;
        }
        let breath = cloud.flask.is_none();
        let mut shown = !waited && !age.is_multiple_of(10);
        if age.is_multiple_of(if breath { 20 } else { 5 }) {
            let before = cloud.radius;
            let (at, mut own) = (entity.pos, cloud.clone());
            if breath {
                self.scorch(at, &own);
            } else {
                self.vaporize(at, age, &mut own);
            }
            shown &= own.radius == before;
            let Kind::Prop(prop) = &mut entity.kind else { return false };
            if own.radius < SMALLEST {
                return false;
            }
            **prop = Prop::Cloud(own);
        }
        if !shown {
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
        }
        true
    }

    /// Dragon breath burns whoever stands in it.
    fn scorch(&mut self, at: [f64; 3], cloud: &Cloud) {
        let foe = Foe { id: cloud.owner, pos: at, name: "ender_dragon" };
        let area = Aabb::standing(at, f64::from(cloud.radius) * 2.0, 0.5);
        for pid in self.players_near(area) {
            let pos = self.players[pid].pos;
            if (pos[0] - at[0]).hypot(pos[2] - at[2]) <= f64::from(cloud.radius) {
                self.hurt_by(pid, "indirect_magic", cloud.harm, None, Some(foe));
            }
        }
        for index in self.mobs_near(area) {
            let Some(victim) = self.entities.get(index).filter(|e| e.id != cloud.owner) else { continue };
            if (victim.pos[0] - at[0]).hypot(victim.pos[2] - at[2]) <= f64::from(cloud.radius) {
                self.splash_mob(index, "instant_damage", 0, f64::from(cloud.harm) / 6.0, Some(cloud.owner));
            }
        }
    }

    /// Gives the effects of the potion to everyone in the cloud. Each victim uses up some of it.
    fn vaporize(&mut self, at: [f64; 3], age: u32, cloud: &mut Cloud) {
        cloud.spared.retain(|(_, until)| *until > age);
        let Some(potion) = cloud.flask.as_ref().and_then(ItemStack::potion) else { return };
        let area = Aabb::standing(at, f64::from(cloud.radius) * 2.0, 0.5);
        let thrower = self.players.by_entity(cloud.owner);
        let source = Some(cloud.owner).filter(|owner| *owner >= 0);
        let within = |pos: [f64; 3], radius: f32| (pos[0] - at[0]).hypot(pos[2] - at[2]) <= f64::from(radius);
        let instant = |id: i32| self.data.effects.get(id as usize).is_some_and(|e| e.instant);
        let share = |id: i32| if instant(id) { SHARE.1 } else { SHARE.0 };
        for index in self.mobs_near(area) {
            let Some(victim) = self.entities.get(index) else { continue };
            let (id, pos) = (victim.id, victim.pos);
            if cloud.radius < SMALLEST || !within(pos, cloud.radius) || cloud.spared.iter().any(|s| s.0 == id) {
                continue;
            }
            cloud.spared.push((id, age + PAUSE));
            for (id, _, level) in &potion.doses {
                if let Some(effect) = self.data.effects.get(*id as usize) {
                    self.splash_mob(index, rc_data::short(&effect.name), *level, share(*id), source);
                }
            }
            cloud.radius += cloud.shrink;
        }
        for pid in self.players_near(area) {
            let (id, pos) = (self.players[pid].entity, self.players[pid].pos);
            if cloud.radius < SMALLEST || !within(pos, cloud.radius) || cloud.spared.iter().any(|s| s.0 == id) {
                continue;
            }
            cloud.spared.push((id, age + PAUSE));
            for (id, ticks, level) in &potion.doses {
                let ticks = (f64::from(*ticks) * SHARE.0) as i32;
                self.add_effect(pid, Effect::new((*id, ticks.max(1), *level)), share(*id), thrower);
            }
            cloud.radius += cloud.shrink;
        }
    }

    /// Water from a broken bottle puts out fires, also on creatures.
    pub fn douse(&mut self, at: [f64; 3], thrower: i32) {
        let block = crate::mobs::block_at(at);
        for pos in std::iter::once(block).chain((0..6).map(|face| crate::blocks::step(block, face))) {
            self.douse_block(pos);
        }
        for index in self.mobs_near(Aabb::standing(at, 0.25, 0.25).grown([4.0, 2.0, 4.0])) {
            if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind) {
                mob.dirty |= mob.fire > 0;
                mob.fire = 0;
                let (sore, shy) = (mob.species.dreads_water(), mob.species.teleports);
                if sore && self.entities.get(index).is_some_and(|e| crate::mobs::distance(e.pos, at) < 4.0) {
                    self.hurt_mob(index, "indirect_magic", 1.0, Some(thrower));
                    if shy {
                        self.spook(index);
                    }
                }
            }
        }
        for pid in self.players_near(Aabb::standing(at, 0.25, 0.25).grown([4.0, 2.0, 4.0])) {
            self.players[pid].fire = 0;
        }
    }

    fn douse_block(&mut self, pos: BlockPos) {
        let state = self.world.block(pos);
        let name = self.data.block(state).short_name();
        let lit = self.data.prop(state, "lit") == Some("true");
        if matches!(name, "fire" | "soul_fire") {
            self.world.place(pos, 0);
        } else if lit && (name.ends_with("candle") || name.ends_with("candle_cake") || name.ends_with("campfire")) {
            self.world.place(pos, self.data.with(state, "lit", "false"));
        } else {
            return;
        }
        let packet = packets::level_event(1009, pos, 0);
        self.tracker.emit(rc_world::ChunkPos::of(pos), &packet);
        if name.ends_with("candle") {
            self.click_sound(None, "block.candle.extinguish", pos, 1.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_potions_outlive_unloading() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        if !path.exists() || rc_data::init(&path).is_err() {
            return;
        }
        assert!(Cloud::breath(7).store(Compound::new()).is_none());
        let data = rc_data::data();
        let mut flask = ItemStack::new(data.item_id("lingering_potion").unwrap(), 1);
        flask.set_potion(data.registry_id("minecraft:potion", "minecraft:poison").unwrap());
        let cloud = Cloud { radius: 2.25, flask: Some(flask), ..Cloud::default() };
        let back = Cloud::restore(&cloud.store(Compound::new()).unwrap()).unwrap();
        assert_eq!((back.radius, back.lasts, back.delay), (2.25, 600, 10));
        assert_eq!(back.flask.unwrap().potion().unwrap().doses.len(), 1);
    }
}
