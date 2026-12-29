//! Boats and rafts: floating, rowing and picking up passengers.

use rc_protocol::BlockPos;

use crate::entity::{Entity, Kind};
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::player::GameMode;
use crate::props::{Cart, Load, Prop};
use crate::server::Server;
use crate::tame::Rope;
use crate::world::Pid;

/// Names with and without a chest
const NAMES: [[&str; 2]; 11] = [
    ["oak_boat", "oak_chest_boat"],
    ["spruce_boat", "spruce_chest_boat"],
    ["birch_boat", "birch_chest_boat"],
    ["jungle_boat", "jungle_chest_boat"],
    ["acacia_boat", "acacia_chest_boat"],
    ["cherry_boat", "cherry_chest_boat"],
    ["dark_oak_boat", "dark_oak_chest_boat"],
    ["pale_oak_boat", "pale_oak_chest_boat"],
    ["mangrove_boat", "mangrove_chest_boat"],
    ["poplar_boat", "poplar_chest_boat"],
    ["bamboo_raft", "bamboo_chest_raft"],
];

/// Width and height
pub const SIZE: (f64, f64) = (1.375, 0.5625);
/// Ticks under water after which everyone gets out
pub const SUNK: u8 = 60;
const GRAVITY: f64 = 0.04;
/// Ticks a boat withstands a bubble column
const BUBBLES: i32 = 60;
/// Ticks one stroke of an oar takes
const STROKE: u8 = 16;

#[derive(Clone, Debug)]
pub struct Boat {
    /// Row in [`NAMES`]
    pub kind: usize,
    /// Damage and cargo work the same way as for minecarts.
    pub hull: Cart,
    /// Which oars move, left and right
    pub oars: [bool; 2],
    stroke: [u8; 2],
    sunk: u8,
    /// It was in the air in the last tick.
    aloft: bool,
    pub rope: Rope,
    /// Ticks it has left above a bubble column before it is dragged down or thrown up
    pub bubbles: i32,
}

/// Where a boat is right now
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// Height of the water surface
    Water(f64),
    Under {
        flowing: bool,
    },
    /// Friction of the ground
    Land(f64),
    Air,
}

pub fn is_boat(name: &str) -> bool {
    NAMES.iter().flatten().any(|known| *known == name)
}

impl Boat {
    pub fn by_name(name: &str) -> Option<Self> {
        let kind = NAMES.iter().position(|names| names.contains(&name))?;
        let load = if NAMES[kind][1] == name { Load::Chest } else { Load::None };
        Some(Self {
            kind,
            hull: Cart::new(load),
            oars: [false; 2],
            stroke: [0; 2],
            sunk: 0,
            aloft: false,
            rope: Rope::default(),
            bubbles: 0,
        })
    }

    pub fn name(&self) -> &'static str {
        NAMES[self.kind][usize::from(self.hull.load == Load::Chest)]
    }

    pub fn seats(&self) -> usize {
        if self.hull.load == Load::Chest { 1 } else { 2 }
    }

    pub fn sunk(&self) -> bool {
        self.sunk >= SUNK
    }

    /// Seat of a passenger: to the side, up and forward
    pub fn seat(&self, place: usize, riders: usize) -> [f64; 3] {
        let raft = NAMES[self.kind][0].ends_with("raft");
        let forward = match (riders, place) {
            (..2, _) if self.hull.load == Load::Chest => 0.15,
            (..2, _) => 0.0,
            (_, 0) => 0.2,
            _ => -0.6,
        };
        [0.0, if raft { SIZE.1 * 0.888_888_9 } else { SIZE.1 / 3.0 }, forward]
    }
}

fn boat_of(entity: &mut Entity) -> Option<&mut Boat> {
    let Kind::Prop(prop) = &mut entity.kind else { return None };
    if let Prop::Boat(boat) = &mut **prop { Some(boat) } else { None }
}

impl Server {
    /// Is there a player at the oars? Their client then computes the movement.
    pub fn rower(&self, entity: &Entity) -> Option<Pid> {
        let boat = matches!(&entity.kind, Kind::Prop(prop) if matches!(**prop, Prop::Boat(_)));
        self.players.by_entity(*entity.riders.first().filter(|_| boat)?)
    }

    /// Puts a boat on the water or the ground in front of the player.
    pub fn launch_boat(&mut self, pid: Pid, offhand: bool, name: &str) {
        let player = &self.players[pid];
        let (eyes, aim, yaw) = (player.eyes(), player.direction(), player.yaw);
        let range = if player.mode == GameMode::Creative { 5.0 } else { 4.5 };
        let Some(hit) = self.world.raycast(eyes, aim, range, Aim::Fluids) else { return };
        let at: [f64; 3] = std::array::from_fn(|i| eyes[i] + aim[i] * hit.distance);
        // Slightly smaller, so that the block it stands on does not count.
        let body = Aabb::standing(at, SIZE.0, SIZE.1).grown([-1e-6; 3]);
        let Some(boat) = Boat::by_name(name) else { return };
        if self.world.collides(body) || self.boat_at(body) || !self.may_edit(pid, hit.pos) {
            return;
        }
        if self.spawn_prop(Prop::Boat(boat), at, yaw).is_some() {
            self.consume(pid, offhand);
        }
    }

    /// Is there a boat here? They are as solid as blocks.
    pub fn boat_at(&self, body: Aabb) -> bool {
        self.props_near(body).any(|i| {
            let kind = self.entities.get(i).map(|e| &e.kind);
            matches!(kind, Some(Kind::Prop(prop)) if matches!(**prop, Prop::Boat(_)))
        })
    }

    /// The client reports which oars it moves.
    pub fn paddle(&mut self, pid: Pid, oars: [bool; 2]) {
        let Some(index) = self.players[pid].vehicle.and_then(|id| self.entities.by_id(id)) else { return };
        if self.entities.get(index).and_then(|entity| self.rower(entity)) != Some(pid) {
            return;
        }
        let Some(entity) = self.entities.get_mut(index) else { return };
        let Some(boat) = boat_of(entity).filter(|boat| boat.oars != oars) else { return };
        boat.oars = oars;
        let (cell, meta) = (entity.cell, entity.metadata());
        self.tracker.emit(cell, &meta);
    }

    /// `false` if it disappears.
    pub fn tick_boat(&mut self, index: usize, entity: &mut Entity) -> bool {
        let place = self.boat_place(entity);
        let rower = self.rower(entity);
        let Some(boat) = boat_of(entity) else { return false };
        let healing = boat.hull.hurt > 0 || boat.hull.damage > 0.0;
        boat.hull.hurt = (boat.hull.hurt - 1).max(0);
        boat.hull.damage = (boat.hull.damage - 1.0).max(0.0);
        let healed = healing && boat.hull.hurt == 0 && boat.hull.damage == 0.0;
        boat.sunk = if matches!(place, Place::Under { .. }) { (boat.sunk + 1).min(SUNK) } else { 0 };
        let sinking = boat.sunk();
        let still = rower.is_none() && boat.oars != [false; 2];
        if still {
            boat.oars = [false; 2];
        }
        let mut dips = 0;
        for (stroke, moves) in boat.stroke.iter_mut().zip(boat.oars) {
            *stroke = if moves { (*stroke + 1) % STROKE } else { 0 };
            dips += u8::from(*stroke == 2);
        }
        let landed = boat.aloft && matches!(place, Place::Water(_));
        boat.aloft = place == Place::Air;
        if healed || still {
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
        }
        let paddle = match place {
            Place::Water(_) | Place::Under { .. } => "entity.boat.paddle_water",
            Place::Land(_) => "entity.boat.paddle_land",
            Place::Air => "",
        };
        for _ in (0..dips).filter(|_| !paddle.is_empty()) {
            let pitch = 0.8 + 0.4 * self.rng.f32();
            self.sound(paddle, sound::NEUTRAL, entity.pos, 1.0, pitch);
        }
        if sinking && !entity.riders.is_empty() {
            self.unload(entity);
        }
        if rower.is_some() && !sinking {
            entity.velocity = [0.0; 3];
        } else {
            self.float(entity, place, landed);
        }
        if let Some(mut rope) = entity.rope().copied() {
            self.tow(entity, &mut rope);
            if let Some(own) = entity.rope_mut() {
                *own = rope;
            }
        }
        self.simmer(entity);
        self.crush_lilies(entity);
        self.bump(index, entity, rower.is_some());
        self.rehome(index, entity);
        self.carry(entity);
        self.relay_prop(entity, false);
        // Once it lies still, checking now and then is enough. Passengers and visitors wake it up.
        let calm = entity.velocity.iter().all(|v| v.abs() < 1e-3);
        let led = entity.rope().is_some_and(|rope| rope.holder.is_some() && rope.fence.is_none());
        entity.set_resting(calm && entity.ground && entity.riders.is_empty() && !healing && !led);
        true
    }

    fn boat_place(&self, entity: &Entity) -> Place {
        let body = entity.body();
        let floor = |v: f64| v.floor() as i32;
        let corners = |y: i32| {
            let (xs, zs) = (floor(body.min[0])..=floor(body.max[0]), floor(body.min[2])..=floor(body.max[2]));
            xs.flat_map(move |x| zs.clone().map(move |z| BlockPos::new(x, y, z)))
        };
        let (mut under, mut flowing) = (false, false);
        for pos in corners(floor(body.max[1])) {
            let height = self.world.water_height(pos);
            if height > 0.0 && body.max[1] + 0.001 < f64::from(pos.y) + height {
                under = true;
                flowing |= !self.world.is_source(self.world.block(pos));
            }
        }
        if under {
            return Place::Under { flowing };
        }
        let surface = corners(floor(body.min[1]))
            .map(|pos| (pos, self.world.water_height(pos)))
            .filter(|(_, height)| *height > 0.0)
            .map(|(pos, height)| f64::from(pos.y) + height)
            .reduce(f64::max);
        if let Some(surface) = surface.filter(|surface| body.min[1] < *surface) {
            return Place::Water(surface);
        }
        // Whatever it touches from above brakes it, on average.
        let sole =
            Aabb { min: [body.min[0], body.min[1] - 0.001, body.min[2]], max: [body.max[0], body.min[1], body.max[2]] };
        let (mut slip, mut count) = (0.0, 0);
        for pos in corners(floor(sole.min[1])).chain(corners(floor(sole.min[1]) - 1)) {
            let state = self.world.block(pos);
            let block = self.data.block(state);
            let corner = [pos.x, pos.y, pos.z].map(f64::from);
            let touches = self.data.collision(state).iter().any(|shape| {
                let part = |from: usize| std::array::from_fn(|i| corner[i] + f64::from(shape[from + i]));
                Aabb { min: part(0), max: part(3) }.touches(&sole)
            });
            if touches && block.short_name() != "lily_pad" {
                slip += f64::from(block.friction);
                count += 1;
            }
        }
        if count == 0 { Place::Air } else { Place::Land(slip / f64::from(count)) }
    }

    /// Moves a boat nobody is rowing.
    fn float(&mut self, entity: &mut Entity, place: Place, landed: bool) {
        if landed && let Place::Water(surface) = place {
            // It lands on the surface instead of diving in.
            let rise = surface - SIZE.1 + 0.101 - entity.pos[1];
            if !self.world.collides(entity.body().shifted([0.0, rise, 0.0])) {
                entity.pos[1] += rise;
                entity.velocity[1] = 0.0;
            }
        }
        let (slip, fall, lift) = match place {
            Place::Water(surface) => (0.9, GRAVITY, (surface - entity.pos[1]) / SIZE.1),
            Place::Under { flowing: true } => (0.9, 7e-4, 0.0),
            Place::Under { flowing: false } => (0.45, GRAVITY, 0.01),
            Place::Air => (0.9, GRAVITY, 0.0),
            Place::Land(slip) => (slip, GRAVITY, 0.0),
        };
        let [x, y, z] = entity.velocity;
        entity.velocity = [x * slip, y - fall, z * slip];
        if lift > 0.0 {
            entity.velocity[1] = (entity.velocity[1] + lift * (GRAVITY / 0.65)) * 0.75;
        }
        self.drift(entity, 0.0);
    }

    /// On top of a bubble column a boat begins to wobble until it is dragged down or thrown up.
    fn simmer(&mut self, entity: &mut Entity) {
        let column = self.world.column(&self.tables, entity.body());
        let rowed = self.rower(entity).is_some();
        let (id, cell) = (entity.id, entity.cell);
        let Some(boat) = boat_of(entity) else { return };
        let before = boat.bubbles;
        boat.bubbles = match column {
            Some((_, true)) if before == 0 => BUBBLES,
            Some((_, true)) => before - 1,
            _ => 0,
        };
        let tips = before == 1 && boat.bubbles == 0;
        if (before == 0) != (boat.bubbles == 0) {
            self.tracker.emit(cell, &entity.metadata());
        }
        match column {
            Some((true, true)) if tips => {
                self.unload(entity);
                self.tracker.emit(cell, &packets::entity_event(id, 71));
                entity.velocity[1] -= 0.7;
            }
            Some((false, true)) if tips => {
                self.tracker.emit(cell, &packets::entity_event(id, 72));
                entity.velocity[1] = 0.6;
            }
            // Whoever rows feels the pull on their own.
            Some((_, false)) if !rowed => {
                entity.velocity[1] = self.world.buoyed(&self.tables, entity.body(), entity.velocity[1]);
            }
            _ => {}
        }
    }

    fn crush_lilies(&mut self, entity: &Entity) {
        for pos in entity.body().blocks().collect::<Vec<_>>() {
            if self.data.block(self.world.block(pos)).short_name() == "lily_pad" {
                self.world.break_block(pos, true, &mut self.rng);
            }
        }
    }

    /// Creatures that touch a boat get in or push it away.
    fn bump(&mut self, index: usize, entity: &mut Entity, rowed: bool) {
        let area = entity.body().grown([0.2, -0.01, 0.2]);
        let deep = entity.pos[1];
        let mut pushers: Vec<[f64; 3]> = Vec::new();
        for pid in self.players_near(area) {
            let player = &self.players[pid];
            if player.vehicle.is_none() && player.pos[1] <= deep {
                pushers.push(player.pos);
            }
        }
        for other in self.mobs_near(area) {
            let Some(found) = self.entities.get(other).filter(|e| e.vehicle.is_none()) else { continue };
            let Kind::Mob(mob) = &found.kind else { continue };
            let shy = self.data.tag("minecraft:entity_type", "minecraft:cannot_be_pushed_onto_boats");
            let fits = found.size().0 < SIZE.0 && !shy.contains(&mob.species.kind);
            let (id, pos) = (found.id, found.pos);
            if !(!rowed && fits && self.board(entity, id)) && pos[1] <= deep {
                pushers.push(pos);
            }
        }
        for other in self.props_near(area).filter(|i| *i != index) {
            let Some(found) = self.entities.get(other) else { continue };
            if matches!(&found.kind, Kind::Prop(prop) if matches!(**prop, Prop::Boat(_) | Prop::Cart(_))) {
                pushers.push(found.pos);
            }
        }
        if rowed {
            return;
        }
        for pos in pushers {
            let (dx, dz) = (entity.pos[0] - pos[0], entity.pos[2] - pos[2]);
            let far = dx.abs().max(dz.abs());
            if far > 0.01 {
                let push = 0.05 * (1.0 / far.sqrt()).min(1.0) / far.sqrt();
                entity.velocity[0] += dx * push;
                entity.velocity[2] += dz * push;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boats_know_their_names_and_seats() {
        let boat = Boat::by_name("oak_boat").unwrap();
        assert_eq!((boat.name(), boat.seats(), boat.hull.items.len()), ("oak_boat", 2, 0));
        let raft = Boat::by_name("bamboo_chest_raft").unwrap();
        assert_eq!((raft.name(), raft.seats(), raft.hull.items.len()), ("bamboo_chest_raft", 1, 27));
        assert!(raft.seat(0, 1)[1] > boat.seat(0, 1)[1]);
        assert!(boat.seat(0, 2)[2] > 0.0 && boat.seat(1, 2)[2] < 0.0);
        assert!(is_boat("pale_oak_chest_boat") && !is_boat("minecart"));
    }
}
