//! Creatures of the Nether: blazes, ghasts, hoglins and striders, their fireballs, and what becomes of
//! them in the Overworld.

use rc_protocol::{BlockPos, Compound};
use rc_world::ItemStack;

use crate::boss::Bolt;
use crate::combat::{Blame, Mark};
use crate::entity::{Entity, Kind};
use crate::mobs::{Creature, Foe, Mob, block_at, distance, facing};
use crate::packets::{self, Meta};
use crate::props::field;
use crate::server::Server;
use crate::species;
use crate::world::Pid;

/// Ticks in the Overworld after which piglins and hoglins turn into the undead
const TURNING: i32 = 300;
/// A ghast shoots from this far away.
const VOLLEY: f64 = 64.0;
/// Height at which something stands on lava, measured in its cell
const CRUST: f64 = 0.5;
/// How much slower a strider is away from lava
const SHIVER: f64 = 0.66;

/// State of the creatures of the Nether. Everyone else never uses it.
#[derive(Clone, Debug, Default)]
pub struct Fiend {
    /// Visibly about to shoot
    pub charged: bool,
    /// Shots of the current salvo and ticks until the next one
    step: i32,
    pub timer: i32,
    /// A blaze rises when its victim is this much higher.
    lift: f64,
    /// Ticks since a blaze last saw its victim
    unseen: i32,
    /// Something it fears is nearby.
    pub wary: bool,
    /// Ticks for which something it fears keeps a hoglin calm
    pub calm: i32,
    /// A strider away from lava freezes.
    pub cold: bool,
    /// Ticks spent in the Overworld
    pub turning: i32,
}

impl Fiend {
    pub fn store(&self, tag: &mut Compound) {
        if self.turning > 0 {
            tag.put("TimeInOverworld", self.turning);
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        self.turning = tag.int("TimeInOverworld").map_or(0, |v| v.clamp(0, i64::from(TURNING)) as i32);
    }
}

impl Mob {
    pub fn fiend_fields(&self, mut meta: Meta) -> Meta {
        match self.species.name {
            "blaze" => {
                if let Some(index) = field("Blaze.DATA_FLAGS_ID", 0) {
                    meta = meta.byte(index, u8::from(self.fiend.charged));
                }
            }
            "ghast" => {
                if let Some(index) = field("Ghast.DATA_IS_CHARGING", 8) {
                    meta = meta.boolean(index, self.fiend.charged);
                }
            }
            "piglin" => {
                if let Some(index) = field("Piglin.DATA_IS_DANCING", 8) {
                    meta = meta.boolean(index, self.tribe.dances);
                }
                if let Some(index) = field("Piglin.DATA_IS_CHARGING_CROSSBOW", 8) {
                    meta = meta.boolean(index, self.fiend.charged);
                }
            }
            "strider" => {
                if let Some(index) = field("Strider.DATA_SUFFOCATING", 8) {
                    meta = meta.boolean(index, self.fiend.cold);
                }
            }
            _ => {}
        }
        meta
    }

    /// Does it walk on lava like on solid ground?
    pub fn treads_lava(&self) -> bool {
        self.species.name == "strider"
    }

    /// Factor on the speed of a freezing strider
    pub fn chill(&self) -> f64 {
        if self.fiend.cold { SHIVER } else { 1.0 }
    }
}

impl Server {
    // ---- Fireballs -------------------------------------------------------------------

    /// A blaze keeps its distance, glows and then shoots three times. Up close it hits.
    pub fn salvo(&mut self, entity: &mut Entity, mob: &mut Mob, foe: &Creature, visible: bool) {
        if entity.age.is_multiple_of(100) || mob.fiend.lift == 0.0 {
            mob.fiend.lift = 0.5 + 6.891 * (self.rng.f64() - self.rng.f64());
        }
        if foe.eyes[1] > mob.eyes(entity.pos)[1] + mob.fiend.lift {
            entity.velocity[1] += (0.3 - entity.velocity[1]) * 0.3;
        }
        mob.fiend.timer -= 1;
        let away = distance(foe.pos, entity.pos);
        mob.fiend.unseen = if visible { 0 } else { mob.fiend.unseen + 1 };
        if !visible && mob.fiend.unseen >= 5 {
            mob.halt();
            return;
        }
        if away < 2.0 || !visible || away >= mob.species.sight {
            if away < 2.0 && visible && mob.fiend.timer <= 0 {
                self.bite(entity, mob, foe);
                mob.fiend.timer = 20;
            }
            self.go(entity, mob, foe.pos, 1.0);
            return;
        }
        mob.halt();
        if mob.fiend.timer > 0 {
            return;
        }
        mob.fiend.step += 1;
        mob.fiend.timer = match mob.fiend.step {
            1 => 60,
            2..=4 => 6,
            _ => 100,
        };
        let charged = mob.fiend.step <= 4;
        mob.dirty |= charged != mob.fiend.charged;
        mob.fiend.charged = charged;
        if mob.fiend.step > 1 {
            let from = [entity.pos[0], entity.pos[1] + mob.dimensions().1 / 2.0 + 0.5, entity.pos[2]];
            let middle = (foe.body.min[1] + foe.body.max[1]) / 2.0;
            // The farther away, the less precise
            let spread = 2.297 * away.sqrt() * 0.5;
            let mut sway = || (self.rng.f64() - self.rng.f64()) * spread;
            let aim =
                [foe.pos[0] - entity.pos[0] + sway(), middle - from[1] + 0.5, foe.pos[2] - entity.pos[2] + sway()];
            self.tracker.emit(entity.cell, &packets::level_event(1018, block_at(entity.pos), 0));
            self.fire_bolt(entity.id, "small_fireball", Bolt::Ember, from, aim);
        }
        if !charged {
            mob.fiend.step = 0;
        }
    }

    /// A ghast drifts about, screams and spits a fireball.
    pub fn bombard(&mut self, entity: &mut Entity, mob: &mut Mob, foe: &Creature, visible: bool) {
        if mob.resting() {
            self.drift_about(entity, mob);
        }
        entity.yaw = facing(entity.pos, foe.pos);
        mob.head = entity.yaw;
        if visible && distance(foe.pos, entity.pos) < VOLLEY {
            mob.fiend.timer += 1;
            let here = block_at(entity.pos);
            if mob.fiend.timer == 10 {
                self.tracker.emit(entity.cell, &packets::level_event(1015, here, 0));
            }
            if mob.fiend.timer == 20 {
                let yaw = f64::from(entity.yaw).to_radians();
                let half = mob.dimensions().1 / 2.0;
                let from =
                    [entity.pos[0] - yaw.sin() * 4.0, entity.pos[1] + half + 0.5, entity.pos[2] + yaw.cos() * 4.0];
                let middle = (foe.body.min[1] + foe.body.max[1]) / 2.0;
                let aim = [foe.pos[0] - from[0], middle - from[1], foe.pos[2] - from[2]];
                self.tracker.emit(entity.cell, &packets::level_event(1016, here, 0));
                self.fire_bolt(entity.id, "fireball", Bolt::Fireball, from, aim);
                mob.fiend.timer = -40;
            }
        } else if mob.fiend.timer > 0 {
            mob.fiend.timer -= 1;
        }
        let charged = mob.fiend.timer > 10;
        mob.dirty |= charged != mob.fiend.charged;
        mob.fiend.charged = charged;
    }

    /// Nobody is left to shoot at.
    pub fn cool_off(&self, mob: &mut Mob) {
        mob.dirty |= mob.fiend.charged;
        (mob.fiend.charged, mob.fiend.step) = (false, 0);
    }

    /// Picks a free place in the air for a ghast.
    pub fn drift_about(&mut self, entity: &Entity, mob: &mut Mob) {
        for _ in 0..4 {
            let goal = std::array::from_fn(|i| entity.pos[i] + (self.rng.f64() * 2.0 - 1.0) * 16.0);
            if self.world.is_loaded(rc_world::ChunkPos::at(goal[0], goal[2])) && !self.world.collides(mob.body(goal)) {
                (mob.goal, mob.pace) = (Some(goal), 1.0);
                return;
            }
        }
    }

    /// The fireball of a ghast hits.
    pub fn detonate(&mut self, at: [f64; 3], owner: i32, victim: Option<Mark>) {
        let shooter = self.players.by_entity(owner);
        let foe = self.foe(owner);
        match victim {
            Some(Mark::Player(pid)) => {
                let harm = if foe.is_some() { self.scaled(6.0) } else { 6.0 };
                self.hurt_by(pid, "fireball", harm, shooter, foe);
            }
            Some(Mark::Mob(index)) => {
                // Its own fireball is too much for a ghast.
                let ghast = matches!(self.entities.get(index).map(|e| &e.kind), Some(Kind::Mob(m)) if m.species.name == "ghast");
                let harm = if ghast && shooter.is_some() { 1000.0 } else { 6.0 };
                self.hurt_mob(index, "fireball", harm, Some(owner));
            }
            None => {}
        }
        let blame = match (shooter, foe) {
            (Some(pid), _) => Blame::Player(self.players[pid].name().to_owned()),
            (_, Some(foe)) => Blame::Mob(foe),
            _ => Blame::Nobody,
        };
        let breaks = self.level.rules.mob_griefing;
        self.blast(at, 1.0, blame, breaks, breaks);
    }

    /// A blow sends a fireball where the player looks. `false` if this is not one.
    pub fn deflect(&mut self, pid: Pid, index: usize) -> bool {
        if self.swat(index) {
            return true;
        }
        let player = &self.players[pid];
        let (id, way) = (player.entity, player.direction());
        let Some(entity) = self.entities.get_mut(index) else { return false };
        let Kind::Missile(missile) = &mut entity.kind else { return false };
        if !matches!(missile.bolt, Some(Bolt::Fireball | Bolt::Gust)) {
            return false;
        }
        missile.owner = id;
        entity.velocity = way;
        self.tracker.emit(entity.cell, &packets::motion(entity.id, way));
        true
    }

    // ---- Hoglins ---------------------------------------------------------------------

    /// Hoglins toss their victims into the air.
    pub fn toss(&mut self, from: [f64; 3], foe: &Creature) {
        let (dx, dz) = (foe.pos[0] - from[0], foe.pos[2] - from[2]);
        let angle = dz.atan2(dx) + (f64::from(self.rng.below(21)) - 10.0).to_radians();
        let (force, lift) = (self.rng.f64() * 0.5 + 0.2, self.rng.f64() * 0.5);
        let push = |steady: f64| {
            let left = (1.0 - steady).max(0.0);
            [angle.cos() * force * left, lift * left, angle.sin() * force * left]
        };
        if let Some(pid) = foe.player {
            let push = push(self.steadiness(&self.players[pid]));
            let player = &mut self.players[pid];
            let old = player.impulse.unwrap_or([0.0; 3]);
            player.impulse = Some(std::array::from_fn(|i| old[i] + push[i]));
        } else if let Some(entity) = foe.index.and_then(|index| self.entities.get_mut(index))
            && let Kind::Mob(mob) = &entity.kind
        {
            let push = push(mob.species.steady);
            (0..3).for_each(|i| entity.velocity[i] += push[i]);
            self.tracker.emit(entity.cell, &packets::motion(entity.id, entity.velocity));
        }
    }

    /// Nearest block of the kind that piglins or hoglins avoid
    pub fn repellent(&self, entity: &Entity, mob: &Mob) -> Option<[f64; 3]> {
        let tag = match mob.species.name {
            "piglin" => "minecraft:piglin_repellents",
            "hoglin" => "minecraft:hoglin_repellents",
            _ => return None,
        };
        let blocks = self.data.tag("minecraft:block", tag);
        let here = block_at(entity.pos);
        let mut best: Option<(i32, BlockPos)> = None;
        for (x, y, z) in (-4..=4).flat_map(|y| (-8..=8).flat_map(move |z| (-8..=8).map(move |x| (x, y, z)))) {
            let pos = here.offset(x, y, z);
            let state = self.world.block(pos);
            if state != 0 && blocks.contains(&i32::from(self.data.block_of[usize::from(state)])) {
                let away = x * x + y * y + z * z;
                if best.is_none_or(|(known, _)| away < known) {
                    best = Some((away, pos));
                }
            }
        }
        best.map(|(_, pos)| [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5))
    }

    /// Stays away from what it fears. `true` if it is on its way.
    pub fn recoil(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        if !matches!(mob.species.name, "piglin" | "hoglin") {
            return false;
        }
        mob.fiend.calm = (mob.fiend.calm - 1).max(0);
        if !(entity.age + entity.id as u32).is_multiple_of(20) {
            return false;
        }
        let place = self.repellent(entity, mob);
        mob.fiend.wary = place.is_some();
        let Some(place) = place else { return false };
        if mob.species.name == "hoglin" {
            (mob.target, mob.tribe.grudge, mob.fiend.calm) = (None, None, 200);
            mob.dirty = true;
        } else if mob.target.is_some() || !mob.resting() {
            return false;
        }
        let goal = self.stroll_goal(entity.pos, 12, Some(place));
        mob.repath = 0;
        self.go(entity, mob, goal, 1.0);
        true
    }

    // ---- Striders --------------------------------------------------------------------

    /// Height at which a strider stands when it is at this place, if there is the surface of lava.
    pub fn crust(&self, pos: [f64; 3]) -> Option<f64> {
        let cell = block_at(pos);
        let lava = |pos: BlockPos| self.data.fluid[usize::from(self.world.block(pos))] == 2;
        (lava(cell) && !lava(cell.offset(0, 1, 0))).then(|| f64::from(cell.y) + CRUST)
    }

    /// Away from lava a strider shivers and looks for the way back.
    pub fn warm_up(&mut self, entity: &Entity, mob: &mut Mob) {
        if mob.species.name != "strider" || !(entity.age + entity.id as u32).is_multiple_of(5) {
            return;
        }
        let cell = block_at([entity.pos[0], entity.pos[1] + 0.1, entity.pos[2]]);
        let lava = |pos: BlockPos| self.data.fluid[usize::from(self.world.block(pos))] == 2;
        let mount = entity.vehicle.and_then(|id| self.entities.get(self.entities.by_id(id)?));
        let carried = matches!(mount.map(|e| &e.kind), Some(Kind::Mob(m)) if m.treads_lava() && !m.fiend.cold);
        let cold = !(lava(cell) || lava(cell.offset(0, -1, 0)) || carried);
        if cold != mob.fiend.cold {
            (mob.fiend.cold, mob.dirty) = (cold, true);
            if let Some(packet) = mob.abilities(entity.id) {
                self.tracker.emit(entity.cell, &packet);
            }
        }
        if !cold || !mob.resting() || mob.target.is_some() || self.rng.below(4) != 0 {
            return;
        }
        let spots = (-8..=8).flat_map(|x| (-8..=8).flat_map(move |z| (-2..=1).map(move |y| (x, y, z))));
        let spots = spots.map(|(x, y, z)| (x * x + y * y + z * z, cell.offset(x, y, z)));
        let near = spots.filter(|(_, pos)| lava(*pos) && self.data.is_air(self.world.block(pos.offset(0, 1, 0))));
        if let Some((_, pos)) = near.min_by_key(|(away, _)| *away) {
            self.go(entity, mob, [f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5], 1.0);
        }
    }

    // ---- Overworld -------------------------------------------------------------------

    /// Piglins and hoglins do not tolerate the Overworld. `true` once something else stands in their place.
    pub fn decay(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let next = match mob.species.name {
            "piglin" | "piglin_brute" => "zombified_piglin",
            "hoglin" => "zoglin",
            _ => return false,
        };
        if self.world.dim.is_hot() {
            mob.fiend.turning = 0;
            return false;
        }
        mob.fiend.turning += 1;
        if mob.fiend.turning <= TURNING {
            return false;
        }
        let Some(species) = species::by_name(next) else { return false };
        let mut other = Mob::new(species, &mut self.rng);
        (other.growth, other.head, other.kept) = (mob.growth, mob.head, mob.kept);
        (other.name, other.held) = (mob.name.clone(), std::mem::take(&mut mob.held));
        other.hoard.plates = std::mem::take(&mut mob.hoard.plates);
        for item in mob.hoard.empty() {
            self.scatter(entity.pos, item);
        }
        self.mob_sound(&format!("entity.{}.converted_to_zombified", mob.species.name), mob, entity.pos);
        self.release_mob(other, entity.pos, entity.velocity, entity.yaw).is_some()
    }

    /// A small fireball sets fire to what it hits.
    pub fn sear(&mut self, owner: i32, block: Option<crate::play::Hit>, victim: Option<Mark>) {
        let (shooter, foe): (Option<Pid>, Option<Foe>) = (self.players.by_entity(owner), self.foe(owner));
        match victim {
            Some(Mark::Player(pid)) => {
                let harm = if foe.is_some() { self.scaled(5.0) } else { 5.0 };
                if self.hurt_by(pid, "fireball", harm, shooter, foe) {
                    let player = &mut self.players[pid];
                    player.fire = player.fire.max(100);
                }
            }
            Some(Mark::Mob(index)) => {
                let source = self.creature(owner).map(|c| c.id);
                if self.hurt_mob(index, "fireball", 5.0, source) {
                    self.ignite_mob(index, 100);
                }
            }
            None if foe.is_some() && !self.level.rules.mob_griefing => {}
            None => {
                if let Some(hit) = block
                    && !self.world.relight(hit.pos)
                {
                    self.world.kindle(&self.tables, crate::blocks::step(hit.pos, hit.face));
                }
            }
        }
    }

    /// Equipment and age that come with a natural appearance
    pub fn outfit(&mut self, mob: &mut Mob) {
        if mob.species.name != "piglin" {
            return;
        }
        const PLATES: [&str; 4] = ["golden_helmet", "golden_chestplate", "golden_leggings", "golden_boots"];
        for (slot, name) in mob.hoard.plates.iter_mut().zip(PLATES) {
            if self.rng.below(10) == 0 {
                *slot = ItemStack::new(self.data.item_id(name).unwrap_or(0), 1);
            }
        }
    }
}
