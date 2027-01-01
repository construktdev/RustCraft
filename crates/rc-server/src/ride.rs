//! Sitting on something: minecarts, cushions and animals, and who steers them.

use rc_protocol::BlockPos;
use rc_world::ItemStack;

use crate::combat::Mark;
use crate::entity::{Entity, Kind};
use crate::mobs::{Mob, block_at, distance};
use crate::motion::Aabb;
use crate::packets::{self, Buf, sound};
use crate::player::{GameMode, WIDTH};
use crate::props::Prop;
use crate::server::Server;
use crate::world::Pid;

/// A player sits this much lower than the seat.
const PLAYER_SEAT: f64 = 0.6;
/// Steps of a mount per packet at most
const MAX_STRIDE: f64 = 10.0;

/// Number of seats
fn seats(entity: &Entity) -> usize {
    match &entity.kind {
        Kind::Prop(prop) => match &**prop {
            Prop::Boat(boat) => boat.seats(),
            other => usize::from(matches!(other, Prop::Cart(_) | Prop::Cushion(_))),
        },
        Kind::Mob(mob) => match mob.species.name {
            "camel" | "camel_husk" => 2,
            "happy_ghast" => 4,
            _ => 1,
        },
        _ => 0,
    }
}

/// Seat relative to the feet: to the side, up and forward
fn seat(entity: &Entity, place: usize) -> [f64; 3] {
    let mob = match &entity.kind {
        Kind::Mob(mob) => mob,
        Kind::Prop(prop) => match &**prop {
            Prop::Boat(boat) => return boat.seat(place, entity.riders.len()),
            Prop::Cart(_) => return [0.0, 0.1875, 0.0],
            _ => return [0.0, 0.25, 0.0],
        },
        _ => return [0.0; 3],
    };
    let [x, y, z] = match mob.species.name {
        "horse" => [0.0, 1.44375, 0.0],
        "skeleton_horse" | "zombie_horse" => [0.0, 1.31875, 0.0],
        "donkey" => [0.0, 1.1125, 0.0],
        "mule" => [0.0, 1.2125, 0.0],
        "llama" | "trader_llama" => [0.0, 1.37, -0.3],
        "camel" | "camel_husk" => match (entity.riders.len(), place) {
            (..2, _) => [0.0, 2.0, 0.0],
            (_, 0) => [0.0, 2.0, 0.5],
            _ => [0.0, 2.0, -0.7],
        },
        "pig" => [0.0, 0.86875, 0.0],
        "nautilus" | "zombie_nautilus" => [0.0, 1.1375, 0.0],
        "happy_ghast" => [[0.0, 4.0, 1.7], [-1.7, 4.0, 0.0], [0.0, 4.0, -1.7], [1.7, 4.0, 0.0]][place & 3],
        "ravager" => [0.0, 2.2625, -0.0625],
        _ => [0.0, mob.species.height, 0.0],
    };
    [x, y, z].map(|v| v * mob.scale())
}

/// Position of the seat in the world.
fn seat_at(entity: &Entity, place: usize) -> [f64; 3] {
    let [side, up, forward] = seat(entity, place);
    let (sin, cos) = f64::from(entity.yaw).to_radians().sin_cos();
    [entity.pos[0] + side * cos - forward * sin, entity.pos[1] + up, entity.pos[2] + side * sin + forward * cos]
}

/// How much lower than the seat a creature sits
fn sinks(mob: &Mob) -> f64 {
    match mob.species.name {
        "zombie" | "husk" | "drowned" | "skeleton" | "stray" | "bogged" | "parched" | "zombie_villager" => 0.7,
        "pillager" | "vindicator" | "evoker" | "illusioner" => 0.6,
        _ => 0.0,
    }
}

impl Mob {
    /// Does it obey whoever holds this in their hands? Without a saddle nobody can steer.
    fn obeys(&self, holds: impl Fn(&str) -> bool) -> bool {
        let saddled = !self.bond.saddle.is_empty();
        match self.species.name {
            "horse" | "donkey" | "mule" | "skeleton_horse" | "zombie_horse" => saddled && self.bond.tame,
            "camel" | "camel_husk" => saddled,
            "nautilus" | "zombie_nautilus" => saddled && self.bond.tame,
            "pig" => saddled && holds("carrot_on_a_stick"),
            "strider" => saddled && holds("warped_fungus_on_a_stick"),
            "happy_ghast" => !self.bond.armor.is_empty(),
            _ => false,
        }
    }
}

impl Server {
    /// Player who steers this creature. Its client then computes the movement.
    pub fn driver(&self, riders: &[i32], mob: &Mob) -> Option<Pid> {
        let pid = self.players.by_entity(*riders.first()?)?;
        let player = &self.players[pid];
        let holds =
            |name: &str| [false, true].iter().any(|hand| self.data.item(player.hand(*hand).id).short_name() == name);
        mob.obeys(holds).then_some(pid)
    }

    /// Packets that place someone on their seat for a new viewer.
    pub fn seating(&self, id: i32, riders: &[i32], vehicle: Option<i32>) -> Vec<Buf> {
        let mut out = Vec::new();
        if !riders.is_empty() {
            out.push(packets::passengers(id, riders));
        }
        let carrier = vehicle.and_then(|v| self.entities.get(self.entities.by_id(v)?));
        if let Some(carrier) = carrier {
            out.push(packets::passengers(carrier.id, &carrier.riders));
        }
        out
    }

    // ---- Getting on ------------------------------------------------------------------

    /// Seats someone on an entity that is currently being worked on.
    pub fn board(&mut self, entity: &mut Entity, rider: i32) -> bool {
        if entity.riders.len() >= seats(entity) || entity.riders.contains(&rider) || rider == entity.id {
            return false;
        }
        if let Some(pid) = self.players.by_entity(rider) {
            if !self.players[pid].present() || self.players[pid].sleeping.is_some() {
                return false;
            }
            self.unseat(pid);
            let player = &mut self.players[pid];
            player.vehicle = Some(entity.id);
            (player.fall, player.airborne, player.teleport) = (0.0, 0, None);
        } else {
            let Some(found) = self.entities.by_id(rider).and_then(|i| self.entities.get_mut(i)) else { return false };
            if found.vehicle.is_some() || !found.riders.is_empty() {
                return false;
            }
            found.vehicle = Some(entity.id);
            found.velocity = [0.0; 3];
        }
        entity.riders.push(rider);
        entity.set_resting(false);
        self.tracker.emit(entity.cell, &packets::passengers(entity.id, &entity.riders));
        self.carry(entity);
        true
    }

    pub fn mount(&mut self, rider: i32, vehicle: i32) -> bool {
        let Some(index) = self.entities.by_id(vehicle) else { return false };
        let Some(mut entity) = self.entities.take(index) else { return false };
        let seated = self.board(&mut entity, rider);
        self.entities.put(index, entity);
        seated
    }

    /// Whoever sat in a minecart, a boat or a saddle when it was saved gets back on.
    pub fn resume_ride(&mut self, index: usize) {
        let Some(entity) = self.entities.get(index) else { return };
        let (id, body) = (entity.id, entity.body().grown([0.5, 1.0, 0.5]));
        let cart = self.props_near(body).find(|i| {
            self.entities.get(*i).is_some_and(|e| {
                let holds = matches!(&e.kind, Kind::Prop(prop) if matches!(**prop, Prop::Cart(_) | Prop::Boat(_)));
                holds && e.riders.len() < seats(e)
            })
        });
        let mount = |i: &usize| {
            self.entities.get(*i).is_some_and(|e| {
                let bears =
                    matches!(&e.kind, Kind::Mob(mob) if matches!(mob.species.name, "zombie_horse" | "skeleton_horse" | "camel_husk" | "strider" | "chicken" | "hoglin"));
                bears && *i != index && e.riders.len() < seats(e)
            })
        };
        let cart = cart.or_else(|| self.mobs_near(body.grown([0.0, 1.0, 0.0])).into_iter().find(mount));
        if let Some(cart) = cart.and_then(|i| self.entities.get(i)).map(|e| e.id) {
            self.mount(id, cart);
        }
    }

    // ---- Getting off -----------------------------------------------------------------

    /// Frees the seat of a player without moving them.
    pub fn unseat(&mut self, pid: Pid) {
        let Some(player) = self.players.get_mut(pid) else { return };
        let Some(vehicle) = player.vehicle.take() else { return };
        self.vacate(vehicle, self.players[pid].entity);
    }

    fn vacate(&mut self, vehicle: i32, rider: i32) {
        let Some(entity) = self.entities.by_id(vehicle).and_then(|i| self.entities.get_mut(i)) else { return };
        entity.riders.retain(|id| *id != rider);
        let packet = packets::passengers(vehicle, &entity.riders);
        self.tracker.emit(entity.cell, &packet);
    }

    /// A player gets off and stands next to their vehicle.
    pub fn get_off(&mut self, pid: Pid) {
        let Some(player) = self.players.get(pid) else { return };
        let Some(vehicle) = player.vehicle else { return };
        let (yaw, pitch, pos) = (player.yaw, player.pitch, player.pos);
        let place = self.entities.by_id(vehicle).and_then(|i| self.entities.get(i));
        let place = place.map(|entity| (entity.pos, entity.size(), entity.yaw));
        let spot = place.map_or(pos, |(at, size, facing)| self.spot_beside(at, size, facing));
        self.teleport(pid, spot, yaw, pitch);
    }

    /// Throws someone out of the saddle.
    pub fn unhorse(&mut self, rider: Mark) {
        match rider {
            Mark::Player(pid) => self.get_off(pid),
            Mark::Mob(index) => {
                let Some(entity) = self.entities.get_mut(index) else { return };
                let id = entity.id;
                if let Some(vehicle) = entity.vehicle.take() {
                    self.vacate(vehicle, id);
                }
            }
        }
    }

    /// Throws a single rider off an entity that is currently being worked on.
    pub fn throw_off(&mut self, entity: &mut Entity, rider: i32) {
        entity.riders.retain(|id| *id != rider);
        let others = std::mem::replace(&mut entity.riders, vec![rider]);
        self.unload(entity);
        entity.riders = others;
        self.tracker.emit(entity.cell, &packets::passengers(entity.id, &entity.riders));
    }

    /// Everyone gets off an entity that is currently being worked on.
    pub fn unload(&mut self, entity: &mut Entity) {
        for rider in std::mem::take(&mut entity.riders) {
            let spot = self.spot_beside(entity.pos, entity.size(), entity.yaw);
            if let Some(pid) = self.players.by_entity(rider) {
                let player = &mut self.players[pid];
                if player.vehicle.take().is_some() {
                    let (yaw, pitch) = (player.yaw, player.pitch);
                    self.tracker.emit(entity.cell, &packets::passengers(entity.id, &[]));
                    self.teleport(pid, spot, yaw, pitch);
                }
            } else if let Some(found) = self.entities.by_id(rider).and_then(|i| self.entities.get_mut(i)) {
                found.vehicle = None;
                found.pos = spot;
            }
        }
        self.tracker.emit(entity.cell, &packets::passengers(entity.id, &[]));
    }

    /// Resolves all connections of an entity before it disappears.
    pub fn part(&mut self, index: usize) {
        let Some(entity) = self.entities.get_mut(index) else { return };
        let id = entity.id;
        if let Some(vehicle) = entity.vehicle.take() {
            self.vacate(vehicle, id);
        }
        if self.entities.get(index).is_some_and(|e| !e.riders.is_empty())
            && let Some(mut entity) = self.entities.take(index)
        {
            self.unload(&mut entity);
            self.entities.put(index, entity);
        }
    }

    /// Free place next to a vehicle, otherwise on top of it.
    fn spot_beside(&self, at: [f64; 3], (width, height): (f64, f64), yaw: f32) -> [f64; 3] {
        let reach = width / 2.0 + 0.5;
        for turn in [90.0f32, -90.0, 180.0, 0.0, 135.0, -135.0, 45.0, -45.0] {
            let (sin, cos) = f64::from(yaw + turn).to_radians().sin_cos();
            let [x, z] = [at[0] - sin * reach, at[2] + cos * reach];
            for rise in [0, 1, -1] {
                let block = block_at([x, at[1] + 0.1, z]).offset(0, rise, 0);
                let under = self.data.collision(self.world.block(block.offset(0, -1, 0)));
                let Some(top) = under.iter().map(|b| f64::from(b[4])).reduce(f64::max) else { continue };
                let spot = [x, f64::from(block.y - 1) + top, z];
                if !self.world.collides(Aabb::standing([x, spot[1] + 1e-3, z], WIDTH, 1.8)) {
                    return spot;
                }
            }
        }
        [at[0], at[1] + height, at[2]]
    }

    // ---- On the way ------------------------------------------------------------------

    /// Takes everyone along who sits on this entity.
    pub fn carry(&mut self, entity: &mut Entity) {
        if entity.riders.is_empty() {
            return;
        }
        let id = entity.id;
        let before = entity.riders.len();
        entity.riders.retain(|rider| match self.players.by_entity(*rider) {
            Some(pid) => self.players[pid].vehicle == Some(id) && self.players[pid].alive(),
            None => {
                let found = self.entities.by_id(*rider).and_then(|i| self.entities.get(i));
                // Whoever is having their own turn right now is not in their place.
                found.is_none_or(|e| e.vehicle == Some(id)) && self.entities.by_id(*rider).is_some()
            }
        });
        if entity.riders.len() != before {
            self.tracker.emit(entity.cell, &packets::passengers(id, &entity.riders));
        }
        let boat = matches!(&entity.kind, Kind::Prop(prop) if matches!(**prop, Prop::Boat(_)));
        for (place, rider) in entity.riders.clone().into_iter().enumerate() {
            let mut at = seat_at(entity, place);
            if let Some(pid) = self.players.by_entity(rider) {
                at[1] -= PLAYER_SEAT;
                let player = &mut self.players[pid];
                player.pos = at;
                (player.fall, player.airborne, player.ground) = (0.0, 0, false);
            } else if let Some(index) = self.entities.by_id(rider)
                && let Some(mut found) = self.entities.take(index)
            {
                if let Kind::Mob(mob) = &mut found.kind {
                    at[1] -= sinks(mob);
                    mob.fall = 0.0;
                    if boat {
                        (found.yaw, mob.head) = (entity.yaw, entity.yaw);
                    }
                }
                (found.pos, found.velocity) = (at, [0.0; 3]);
                self.rehome(index, &mut found);
                self.entities.put(index, found);
            }
        }
    }

    /// The client reports where it steered its mount.
    pub fn move_vehicle(&mut self, pid: Pid, to: [f64; 3], look: [f32; 2], ground: bool) {
        let Some(index) = self.players[pid].vehicle.and_then(|id| self.entities.by_id(id)) else { return };
        let Some(mut entity) = self.entities.take(index) else { return };
        let (steers, step) = match &entity.kind {
            Kind::Mob(mob) => (self.driver(&entity.riders, mob), mob.species.step.max(1.0) + 0.2),
            _ => (self.rower(&entity), 0.0),
        };
        if steers != Some(pid) {
            self.entities.put(index, entity);
            return;
        }
        let delta: [f64; 3] = std::array::from_fn(|i| to[i] - entity.pos[i]);
        let across = delta[0].hypot(delta[2]);
        let (width, height) = entity.size();
        let slim = |pos: [f64; 3]| Aabb::standing([pos[0], pos[1] + 0.06, pos[2]], width - 0.12, height - 0.12);
        let player = &mut self.players[pid];
        player.budget -= across;
        let hasty = player.budget < 0.0 || across > MAX_STRIDE || delta[1].abs() > MAX_STRIDE * 4.0;
        let stuck = self.world.collides(slim(entity.pos));
        let moved = self.world.walk(slim(entity.pos), delta, step);
        let off = (delta[0] - moved[0]).hypot(delta[2] - moved[2]);
        let through = !stuck && (off > 0.25 || self.world.collides(slim(to)));
        if hasty || through || to.iter().any(|v| v.abs() > 3.0e7) {
            self.players[pid].budget = MAX_STRIDE;
            let packet = packets::move_vehicle(entity.pos, entity.yaw, entity.pitch);
            self.players[pid].out.send(packet);
        } else {
            if let Kind::Mob(mob) = &mut entity.kind {
                mob.fall = if delta[1] < 0.0 { mob.fall - delta[1] } else { 0.0 };
                mob.head = look[0];
            }
            entity.pos = to;
            (entity.yaw, entity.pitch) = (look[0].rem_euclid(360.0), look[1].clamp(-90.0, 90.0));
            entity.ground = ground;
            entity.velocity = if matches!(entity.kind, Kind::Mob(_)) { delta } else { [0.0; 3] };
            self.rehome(index, &mut entity);
            self.carry(&mut entity);
            self.players[pid].active = self.world.tick;
        }
        self.entities.put(index, entity);
    }

    /// The rider lets their mount jump. The leap itself is computed by the client.
    pub fn leap(&mut self, pid: Pid, force: i32) {
        let Some(index) = self.players[pid].vehicle.and_then(|id| self.entities.by_id(id)) else { return };
        let Some(entity) = self.entities.get_mut(index) else { return };
        let (pos, cell, id) = (entity.pos, entity.cell, entity.id);
        let Kind::Mob(mob) = &mut entity.kind else { return };
        if mob.bond.saddle.is_empty() || force <= 0 {
            return;
        }
        let name = match mob.species.name {
            "camel" => "entity.camel.dash",
            "camel_husk" => "entity.camel_husk.dash",
            "horse" => "entity.horse.jump",
            _ => "",
        };
        mob.bond.leaping = 10;
        let meta = mob.metadata(id);
        self.tracker.emit(cell, &meta);
        if !name.is_empty() {
            self.sound(name, sound::NEUTRAL, pos, 1.0, 1.0);
        }
    }

    /// A mount is not steered by itself while someone holds the reins. `true` if it is so.
    pub fn driven(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if self.driver(&entity.riders, mob).is_none() {
            return false;
        }
        mob.halt();
        (mob.panic, mob.target) = (0, None);
        entity.velocity = [0.0; 3];
        let wet = self.data.fluid[usize::from(self.world.block(block_at(entity.pos)))] != 0;
        if wet || matches!(mob.species.name, "happy_ghast" | "nautilus" | "zombie_nautilus") {
            mob.fall = 0.0;
        }
        if entity.ground {
            let fall = std::mem::take(&mut mob.fall);
            if let Some(safe) = mob.species.safe_fall
                && fall > safe
            {
                // Mounts cushion half of the impact, also for their riders.
                let damage = ((fall - safe) * 0.5).ceil() as f32;
                self.wound(entity, mob, "fall", damage, None);
                for rider in entity.riders.clone() {
                    if let Some(pid) = self.players.by_entity(rider) {
                        self.hurt(pid, "fall", damage, None);
                    }
                }
            }
        }
        true
    }

    /// Someone wants to ride. Sneaking players do not get on.
    pub fn climb_on(&mut self, pid: Pid, index: usize) -> bool {
        let Some(entity) = self.entities.get(index) else { return false };
        let Kind::Mob(mob) = &entity.kind else { return false };
        let saddled = !mob.bond.saddle.is_empty();
        let willing = match mob.species.name {
            "horse" | "donkey" | "mule" | "llama" | "trader_llama" | "camel" => true,
            "skeleton_horse" | "zombie_horse" | "nautilus" | "zombie_nautilus" => mob.bond.tame,
            "pig" | "strider" | "camel_husk" => saddled,
            "happy_ghast" => !mob.bond.armor.is_empty(),
            _ => false,
        };
        if !willing || mob.baby() || !mob.alive() || self.players[pid].sneaking {
            return false;
        }
        let (rider, vehicle) = (self.players[pid].entity, entity.id);
        self.mount(rider, vehicle)
    }

    /// An unbroken horse tries to get rid of its rider.
    pub fn buck(&mut self, entity: &mut Entity, mob: &mut Mob) {
        let wild = matches!(mob.species.name, "horse" | "donkey" | "mule" | "llama" | "trader_llama");
        if !wild || mob.bond.tame || entity.riders.is_empty() {
            return;
        }
        mob.panic = mob.panic.max(10);
        if self.rng.below(50) != 0 {
            return;
        }
        let Some(pid) = self.players.by_entity(entity.riders[0]) else { return };
        let most = if mob.species.name.ends_with("llama") { 30 } else { 100 };
        if (self.rng.below(most) as i32) < mob.bond.temper {
            self.win_over(entity, mob, pid);
            return;
        }
        mob.bond.temper += 5;
        mob.bond.leaping = 20;
        mob.dirty = true;
        // The seat has to know the shape of the animal.
        let (at, size, yaw) = (entity.pos, mob.dimensions(), entity.yaw);
        entity.riders.clear();
        self.players[pid].vehicle = None;
        self.tracker.emit(entity.cell, &packets::passengers(entity.id, &[]));
        let spot = self.spot_beside(at, size, yaw);
        let (look, pitch) = (self.players[pid].yaw, self.players[pid].pitch);
        self.teleport(pid, spot, look, pitch);
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 6));
        let sound = if mob.species.name.ends_with("llama") { "llama" } else { mob.species.name };
        self.mob_sound(&format!("entity.{sound}.angry"), mob, entity.pos);
    }

    // ---- Luggage ---------------------------------------------------------------------

    pub fn open_mount(&mut self, pid: Pid) {
        if let Some(vehicle) = self.players[pid].vehicle {
            self.open_entity(pid, vehicle);
        }
    }

    /// Contents of a minecart or the saddlebags of an animal, as its window shows them
    pub fn luggage(&self, id: i32) -> Option<Vec<ItemStack>> {
        match &self.entities.get(self.entities.by_id(id)?)?.kind {
            Kind::Prop(prop) => prop.hull().map(|cart| cart.items.clone()),
            Kind::Mob(mob) => {
                let gear = [&mob.bond.saddle, &mob.bond.armor].into_iter();
                mob.alive().then(|| gear.chain(&mob.bond.bags).cloned().collect())
            }
            _ => None,
        }
    }

    /// Puts something into a slot of a minecart or an animal.
    pub fn stow(&mut self, id: i32, slot: usize, item: ItemStack) {
        let Some(entity) = self.entities.by_id(id).and_then(|i| self.entities.get_mut(i)) else { return };
        let (cell, pos) = (entity.cell, entity.pos);
        match &mut entity.kind {
            Kind::Prop(prop) => {
                if let Some(cart) = prop.hull_mut()
                    && let Some(place) = cart.items.get_mut(slot)
                {
                    *place = item;
                }
            }
            Kind::Mob(mob) => {
                let place = match slot {
                    0 => Some(&mut mob.bond.saddle),
                    1 => Some(&mut mob.bond.armor),
                    _ => mob.bond.bags.get_mut(slot - 2),
                };
                let Some(place) = place else { return };
                let fresh = place.is_empty() && !item.is_empty();
                *place = item.clone();
                if slot < 2 {
                    let sound = mob.gear_sound(slot);
                    self.tracker.emit(cell, &packets::equipment(id, &[(7 - slot as u8, &item)]));
                    if fresh {
                        self.sound(sound, sound::NEUTRAL, pos, 0.5, 1.0);
                    }
                }
            }
            _ => return,
        }
        self.world.touch(cell);
    }

    /// Is this entity still within reach of an open window?
    pub fn within_reach(&self, pid: Pid, id: i32) -> bool {
        let player = &self.players[pid];
        let entity = self.entities.by_id(id).and_then(|i| self.entities.get(i));
        entity.is_some_and(|e| {
            let dead = matches!(&e.kind, Kind::Mob(mob) if !mob.alive());
            !dead && player.mode != GameMode::Spectator && distance(e.pos, player.pos) < 8.0 + e.size().0
        })
    }

    /// Finds the fence knot at this place or ties a new one.
    pub fn knot_at(&mut self, pos: BlockPos) -> Option<i32> {
        let at = [f64::from(pos.x) + 0.5, f64::from(pos.y) + 0.375, f64::from(pos.z) + 0.5];
        let near = Aabb::standing(at, 0.2, 0.2);
        let known = self.props_near(near).find_map(|i| {
            let entity = self.entities.get(i)?;
            matches!(&entity.kind, Kind::Prop(prop) if matches!(**prop, Prop::Knot)).then_some(entity.id)
        });
        known.or_else(|| {
            let index = self.spawn_prop(Prop::Knot, at, 0.0)?;
            self.sound("item.lead.tied", sound::NEUTRAL, at, 1.0, 1.0);
            self.entities.get(index).map(|e| e.id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::species;
    use rc_data::Rng;

    #[test]
    fn mounts_only_obey_with_a_saddle() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        if !path.exists() || rc_data::init(&path).is_err() {
            return;
        }
        let mut rng = Rng::new(7);
        let saddle = ItemStack::new(rc_data::data().item_id("saddle").unwrap(), 1);
        let mut horse = Mob::new(species::by_name("horse").unwrap(), &mut rng);
        assert!(!horse.obeys(|_| true));
        horse.bond.saddle = saddle.clone();
        assert!(!horse.obeys(|_| true), "wild horses throw everyone off");
        horse.bond.tame = true;
        assert!(horse.obeys(|_| false));
        let mut pig = Mob::new(species::by_name("pig").unwrap(), &mut rng);
        pig.bond.saddle = saddle;
        assert!(!pig.obeys(|_| false) && pig.obeys(|item| item == "carrot_on_a_stick"));
    }
}
