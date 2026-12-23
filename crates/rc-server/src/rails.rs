//! Rails and the minecarts on them.

use rc_data::GameData;
use rc_protocol::BlockPos;

use crate::entity::{Entity, Kind};
use crate::mobs::block_at;
use crate::motion::Aabb;
use crate::props::{Load, Prop};
use crate::server::Server;
use crate::world::World;

/// Course of a rail: both ends as seen from the center of its block
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub name: &'static str,
    ends: [[i32; 3]; 2],
}

const NORTH: [i32; 3] = [0, 0, -1];
const SOUTH: [i32; 3] = [0, 0, 1];
const WEST: [i32; 3] = [-1, 0, 0];
const EAST: [i32; 3] = [1, 0, 0];

const fn low([x, _, z]: [i32; 3]) -> [i32; 3] {
    [x, -1, z]
}

const SHAPES: [Shape; 10] = [
    Shape { name: "north_south", ends: [NORTH, SOUTH] },
    Shape { name: "east_west", ends: [WEST, EAST] },
    Shape { name: "ascending_east", ends: [low(WEST), EAST] },
    Shape { name: "ascending_west", ends: [WEST, low(EAST)] },
    Shape { name: "ascending_north", ends: [NORTH, low(SOUTH)] },
    Shape { name: "ascending_south", ends: [low(NORTH), SOUTH] },
    Shape { name: "south_east", ends: [SOUTH, EAST] },
    Shape { name: "south_west", ends: [SOUTH, WEST] },
    Shape { name: "north_west", ends: [NORTH, WEST] },
    Shape { name: "north_east", ends: [NORTH, EAST] },
];

impl Shape {
    pub fn is_slope(&self) -> bool {
        self.ends.iter().any(|end| end[1] != 0)
    }

    /// Horizontal direction in which it goes uphill
    fn uphill(&self) -> [f64; 2] {
        let Some(down) = self.ends.iter().find(|end| end[1] != 0) else { return [0.0; 2] };
        [-f64::from(down[0]), -f64::from(down[2])]
    }

    /// Point on the rail closest to this place, relative to the block.
    fn project(&self, x: f64, z: f64) -> [f64; 3] {
        let top = |end: [i32; 3]| if self.is_slope() { f64::from(end[1] + 1) } else { 0.0 };
        let [a, b] = self.ends.map(|e| [0.5 + f64::from(e[0]) * 0.5, top(e), 0.5 + f64::from(e[2]) * 0.5]);
        let way: [f64; 3] = std::array::from_fn(|i| b[i] - a[i]);
        let share = ((x - a[0]) * way[0] + (z - a[2]) * way[2]) / (way[0] * way[0] + way[2] * way[2]);
        let share = share.clamp(0.0, 1.0);
        [a[0] + way[0] * share, 0.0625 + a[1] + way[1] * share, a[2] + way[2] * share]
    }
}

pub fn shape(data: &GameData, state: u16) -> Option<Shape> {
    let block = data.block(state);
    if !block.short_name().ends_with("rail") {
        return None;
    }
    let name = data.prop(state, "shape")?;
    SHAPES.iter().find(|shape| shape.name == name).copied()
}

impl World {
    /// Rail at the height of this cell or one above or below it.
    fn rail_near(&self, pos: BlockPos) -> Option<BlockPos> {
        [0, 1, -1].map(|y| pos.offset(0, y, 0)).into_iter().find(|p| shape(self.data, self.block(*p)).is_some())
    }

    /// Does the rail at `pos` lead to the column of `other`?
    fn leads_to(&self, pos: BlockPos, other: BlockPos) -> bool {
        shape(self.data, self.block(pos))
            .is_some_and(|s| s.ends.iter().any(|e| pos.x + e[0] == other.x && pos.z + e[2] == other.z))
    }

    /// Neighbors this rail could join: those already leading here and those with a loose end.
    fn joints(&self, pos: BlockPos) -> Vec<([i32; 3], i32)> {
        let sides = [NORTH, SOUTH, WEST, EAST].into_iter();
        sides
            .filter_map(|side| {
                let rail = self.rail_near(pos.offset(side[0], 0, side[2]))?;
                let ends = shape(self.data, self.block(rail))?.ends;
                let bound = ends.iter().filter(|e| {
                    self.rail_near(rail.offset(e[0], 0, e[2]))
                        .is_some_and(|next| next != pos && self.leads_to(next, rail))
                });
                (self.leads_to(rail, pos) || bound.count() < 2).then_some((side, rail.y - pos.y))
            })
            .collect()
    }

    fn aligned(&self, pos: BlockPos, state: u16) -> u16 {
        let joints = self.joints(pos);
        let rise = |side: [i32; 3]| joints.iter().find(|(s, _)| *s == side).map(|(_, y)| *y);
        let [n, s, w, e] = [NORTH, SOUTH, WEST, EAST].map(rise);
        let bends = self.data.block(state).short_name() == "rail";
        let own = shape(self.data, state).map_or("north_south", |s| s.name);
        let mut name = match (n.is_some() || s.is_some(), w.is_some() || e.is_some()) {
            (false, false) => return state,
            (true, false) => "north_south",
            (false, true) => "east_west",
            (true, true) if !bends => {
                if own.contains("east") || own.contains("west") {
                    "east_west"
                } else {
                    "north_south"
                }
            }
            (true, true) if s.is_some() && e.is_some() => "south_east",
            (true, true) if s.is_some() && w.is_some() => "south_west",
            (true, true) if n.is_some() && w.is_some() => "north_west",
            (true, true) => "north_east",
        };
        if name == "north_south" {
            name = if n == Some(1) {
                "ascending_north"
            } else if s == Some(1) {
                "ascending_south"
            } else {
                name
            };
        } else if name == "east_west" {
            name = if e == Some(1) {
                "ascending_east"
            } else if w == Some(1) {
                "ascending_west"
            } else {
                name
            };
        }
        self.data.with(state, "shape", name)
    }

    /// Joins a freshly laid rail with its neighbors.
    pub fn join_rails(&mut self, pos: BlockPos) {
        let state = self.block(pos);
        if shape(self.data, state).is_none() {
            return;
        }
        let next = self.aligned(pos, state);
        self.set(pos, next);
        for side in [NORTH, SOUTH, WEST, EAST] {
            let Some(rail) = self.rail_near(pos.offset(side[0], 0, side[2])) else { continue };
            if self.leads_to(pos, rail) && !self.leads_to(rail, pos) {
                let state = self.aligned(rail, self.block(rail));
                self.set(rail, state);
            }
        }
    }
}

impl Server {
    /// Rail under a minecart.
    fn track(&self, pos: [f64; 3]) -> Option<(BlockPos, Shape)> {
        let block = block_at(pos);
        [block.offset(0, -1, 0), block].into_iter().find_map(|p| Some((p, shape(self.data, self.world.block(p))?)))
    }

    /// Place on the track for a position near it.
    fn on_track(&self, pos: [f64; 3]) -> Option<[f64; 3]> {
        let (block, shape) = self.track(pos)?;
        let corner = [block.x, block.y, block.z].map(f64::from);
        let at = shape.project(pos[0] - corner[0], pos[2] - corner[2]);
        Some(std::array::from_fn(|i| corner[i] + at[i]))
    }

    pub fn tick_cart(&mut self, index: usize, entity: &mut Entity) -> bool {
        let before = entity.pos;
        let wet = self.data.fluid[usize::from(self.world.block(block_at(entity.pos)))] == 1;
        let Kind::Prop(prop) = &mut entity.kind else { return false };
        let Prop::Cart(cart) = &mut **prop else { return false };
        let healing = cart.hurt > 0 || cart.damage > 0.0;
        cart.hurt = (cart.hurt - 1).max(0);
        cart.damage = (cart.damage - 1.0).max(0.0);
        let load = cart.load;
        let burning = cart.fuel > 0;
        cart.fuel = (cart.fuel - 1).max(0);
        if burning && cart.fuel == 0 {
            cart.push = [0.0; 2];
        }
        let push = cart.push;
        if cart.fuse >= 0 {
            cart.fuse -= 1;
            if cart.fuse < 0 {
                let speed = entity.velocity[0].hypot(entity.velocity[2]).min(5.0);
                let power = 4.0 + self.rng.f64() * 1.5 * speed;
                self.unload(entity);
                self.blast(entity.pos, power as f32, None, true, None);
                return false;
            }
        }
        if burning && cart.fuel == 0 || healing && cart.hurt == 0 && cart.damage == 0.0 {
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
        }
        entity.velocity[1] -= if wet { 0.005 } else { 0.04 };
        let top = if wet { 0.2 } else { 0.4 } * if load == Load::Furnace { 0.5 } else { 1.0 };
        if let Some((block, shape)) = self.track(entity.pos) {
            self.roll(entity, block, shape, top, wet, push, load);
        } else {
            for axis in [0, 2] {
                entity.velocity[axis] = entity.velocity[axis].clamp(-top, top);
            }
            if entity.ground {
                entity.velocity = entity.velocity.map(|v| v * 0.5);
            }
            self.drift(entity, 0.0);
            if !entity.ground {
                entity.velocity = entity.velocity.map(|v| v * 0.95);
            }
        }
        let (dx, dz) = (before[0] - entity.pos[0], before[2] - entity.pos[2]);
        if dx * dx + dz * dz > 1e-3 {
            // A cart has no front, so it never turns around on the spot.
            let yaw = dz.atan2(dx).to_degrees() as f32;
            let apart = (yaw - entity.yaw + 180.0).rem_euclid(360.0) - 180.0;
            entity.yaw = (if apart.abs() > 90.0 { yaw + 180.0 } else { yaw }).rem_euclid(360.0);
        }
        self.nudge(index, entity, load);
        self.rehome(index, entity);
        self.carry(entity);
        self.relay_prop(entity, false);
        if load == Load::Hopper && entity.age.is_multiple_of(4) {
            self.gather(entity);
        }
        true
    }

    /// Follows the rails for one tick.
    fn roll(
        &mut self,
        entity: &mut Entity,
        block: BlockPos,
        shape: Shape,
        top: f64,
        wet: bool,
        push: [f64; 2],
        load: Load,
    ) {
        let data = self.data;
        let state = self.world.block(block);
        let powered = data.block(state).short_name() == "powered_rail";
        let live = powered && data.prop(state, "powered") == Some("true");
        let start = self.on_track(entity.pos);
        let loaded = !entity.riders.is_empty();
        let [mut vx, mut vz] = [entity.velocity[0], entity.velocity[2]];
        let uphill = shape.uphill();
        let pull = 0.007_812_5 * if wet { 0.2 } else { 1.0 };
        vx -= uphill[0] * pull;
        vz -= uphill[1] * pull;

        let [a, b] = shape.ends;
        let (dx, dz) = (f64::from(b[0] - a[0]), f64::from(b[2] - a[2]));
        let (dx, dz) = if vx * dx + vz * dz < 0.0 { (-dx, -dz) } else { (dx, dz) };
        let length = dx.hypot(dz);
        let speed = vx.hypot(vz).min(2.0);
        [vx, vz] = [speed * dx / length, speed * dz / length];
        if let Some(rider) = entity.riders.first().and_then(|id| self.players.by_entity(*id)) {
            // Whoever leans forward gets a standing cart moving.
            let (keys, yaw) = (self.players[rider].keys, f64::from(self.players[rider].yaw).to_radians());
            if keys & 1 != 0 && vx * vx + vz * vz < 0.01 {
                vx -= yaw.sin() * 0.001;
                vz += yaw.cos() * 0.001;
            }
        }
        if powered && !live {
            let still = vx.hypot(vz) < 0.03;
            [vx, vz] = if still { [0.0; 2] } else { [vx * 0.5, vz * 0.5] };
        }

        let corner = [block.x, block.y, block.z].map(f64::from);
        let snapped = shape.project(entity.pos[0] - corner[0], entity.pos[2] - corner[2]);
        entity.pos =
            [corner[0] + snapped[0], corner[1] + if shape.is_slope() { 1.0 } else { 0.0 }, corner[2] + snapped[2]];
        let pace = if loaded { 0.75 } else { 1.0 };
        let wanted = [(vx * pace).clamp(-top, top), 0.0, (vz * pace).clamp(-top, top)];
        let moved = self.world.sweep(entity.body(), wanted);
        entity.pos = std::array::from_fn(|i| entity.pos[i] + moved[i]);
        for (axis, v) in [(0, &mut vx), (2, &mut vz)] {
            if (moved[axis] - wanted[axis]).abs() > 1e-9 {
                *v = 0.0;
            }
        }
        let now = block_at(entity.pos);
        if let Some(end) = shape.ends.iter().find(|e| e[1] != 0 && now.x - block.x == e[0] && now.z - block.z == e[2]) {
            entity.pos[1] += f64::from(end[1]);
        }
        let slow = if loaded { 0.997 } else { 0.96 };
        if load == Load::Furnace && push != [0.0; 2] {
            let force = push[0].hypot(push[1]).max(1e-6);
            // The furnace always pushes the way the cart is already rolling.
            let along =
                if vx * vx + vz * vz > 1e-3 { [vx, vz].map(|v| v / vx.hypot(vz)) } else { push.map(|v| v / force) };
            [vx, vz] = [vx * 0.8 + along[0] * 0.2, vz * 0.8 + along[1] * 0.2];
        }
        [vx, vz] = [vx * slow, vz * slow];
        if let (Some(start), Some(end)) = (start, self.on_track(entity.pos)) {
            let speed = vx.hypot(vz);
            if speed > 0.0 {
                let gained = ((speed + (start[1] - end[1]) * 0.05) / speed).max(0.0);
                [vx, vz] = [vx * gained, vz * gained];
            }
            entity.pos[1] = end[1];
        }
        if (now.x, now.z) != (block.x, block.z) {
            let speed = vx.hypot(vz);
            [vx, vz] = [speed * f64::from(now.x - block.x), speed * f64::from(now.z - block.z)];
        }
        if live {
            let speed = vx.hypot(vz);
            if speed > 0.01 {
                [vx, vz] = [vx + vx / speed * 0.06, vz + vz / speed * 0.06];
            } else {
                // Pushes off from a wall at the end of the line.
                for end in shape.ends {
                    let wall = block.offset(end[0], 0, end[2]);
                    if data.is_full_cube(self.world.block(wall)) {
                        [vx, vz] = [f64::from(-end[0]) * 0.02, f64::from(-end[2]) * 0.02];
                    }
                }
            }
        }
        entity.velocity = [vx, 0.0, vz];
        entity.ground = true;
    }

    /// Whoever touches a cart pushes it, and creatures get into empty ones that roll past.
    fn nudge(&mut self, index: usize, entity: &mut Entity, load: Load) {
        let area = entity.body().grown([0.2, 0.0, 0.2]);
        let fast = entity.velocity[0].hypot(entity.velocity[2]) > 0.1;
        let mut pushers: Vec<([f64; 3], f64)> = Vec::new();
        for pid in self.players_near(area) {
            let player = &self.players[pid];
            if player.vehicle.is_none() {
                pushers.push((player.pos, 0.05));
            }
        }
        for other in self.mobs_near(area) {
            let Some(found) = self.entities.get(other) else { continue };
            if found.vehicle.is_some() {
                continue;
            }
            let golem = matches!(&found.kind, Kind::Mob(mob) if mob.species.width > 1.3);
            if load == Load::None && fast && entity.riders.is_empty() && !golem {
                let id = found.id;
                self.board(entity, id);
                continue;
            }
            pushers.push((found.pos, 0.05));
        }
        let own = Aabb { min: area.min, max: area.max };
        for other in self.props_near(own).filter(|i| *i != index).collect::<Vec<_>>() {
            let Some(found) = self.entities.get(other) else { continue };
            if matches!(&found.kind, Kind::Prop(prop) if matches!(**prop, Prop::Cart(_))) {
                pushers.push((found.pos, 0.05));
            }
        }
        for (pos, strength) in pushers {
            let (dx, dz) = (entity.pos[0] - pos[0], entity.pos[2] - pos[2]);
            let far = dx.hypot(dz);
            if far > 1e-2 {
                let push = (1.0 / far).min(1.0) * strength;
                entity.velocity[0] += dx / far * push;
                entity.velocity[2] += dz / far * push;
            }
        }
    }

    /// A hopper on wheels collects what lies around.
    fn gather(&mut self, entity: &mut Entity) {
        let area = entity.body().grown([0.25, 0.0, 0.25]);
        for index in self.tracker.entities(entity.cell).to_vec() {
            let Some(found) = self.entities.get_mut(index) else { continue };
            if !found.body().touches(&area) {
                continue;
            }
            let Kind::Item { stack, .. } = &mut found.kind else { continue };
            let Kind::Prop(prop) = &mut entity.kind else { return };
            let Prop::Cart(cart) = &mut **prop else { return };
            let before = stack.count;
            for fill in [true, false] {
                for slot in cart.items.iter_mut().filter(|slot| slot.is_empty() != fill) {
                    if !stack.is_empty() {
                        slot.absorb(stack, 64);
                    }
                }
            }
            let (left, cell, meta) = (stack.count, found.cell, found.metadata());
            if left == 0 {
                self.remove_entity(index);
            } else if left != before {
                self.tracker.emit(cell, &meta);
            }
            if left != before {
                self.world.touch(entity.cell);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> Shape {
        *SHAPES.iter().find(|s| s.name == name).unwrap()
    }

    #[test]
    fn carts_sit_on_the_middle_of_the_rail() {
        assert_eq!(named("north_south").project(0.9, 0.25), [0.5, 0.0625, 0.25]);
        assert_eq!(named("east_west").project(0.25, 0.9), [0.25, 0.0625, 0.5]);
        let corner = named("south_east").project(0.5, 1.0);
        assert!((corner[0] - 0.5).abs() < 1e-9 && (corner[2] - 1.0).abs() < 1e-9, "{corner:?}");
    }

    #[test]
    fn slopes_rise_by_one_block() {
        for (name, low, high) in [
            ("ascending_east", [0.0, 0.5], [1.0, 0.5]),
            ("ascending_west", [1.0, 0.5], [0.0, 0.5]),
            ("ascending_north", [0.5, 1.0], [0.5, 0.0]),
            ("ascending_south", [0.5, 0.0], [0.5, 1.0]),
        ] {
            let shape = named(name);
            let (bottom, top) = (shape.project(low[0], low[1]), shape.project(high[0], high[1]));
            assert!((bottom[1] - 0.0625).abs() < 1e-9 && (top[1] - 1.0625).abs() < 1e-9, "{name}: {bottom:?} {top:?}");
        }
        assert_eq!(named("ascending_east").uphill(), [1.0, 0.0]);
        assert_eq!(named("ascending_north").uphill(), [0.0, -1.0]);
    }
}
