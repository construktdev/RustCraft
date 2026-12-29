//! Sculk sensors and shriekers: what they hear and how they answer.

use rc_protocol::BlockPos;

use crate::blocks::{opposite, step};
use crate::entity::Kind;
use crate::motion::Aabb;
use crate::redstone::Part;
use crate::server::Server;
use crate::world::{Effect, TickKind, World};

/// Frequencies of the events sensors can hear, from quiet steps to explosions
pub mod frequency {
    pub const STEP: u8 = 1;
    pub const LAND: u8 = 2;
    pub const USE: u8 = 3;
    pub const ACT: u8 = 4;
    pub const EQUIP: u8 = 5;
    pub const INTERACT: u8 = 6;
    pub const DAMAGE: u8 = 7;
    pub const EAT: u8 = 8;
    pub const CLOSE: u8 = 9;
    pub const OPEN: u8 = 10;
    pub const CHANGE: u8 = 11;
    pub const DESTROY: u8 = 12;
    pub const PLACE: u8 = 13;
    pub const APPEAR: u8 = 14;
    pub const DIE: u8 = 15;
}

/// How far sensors hear, calibrated ones and shriekers
const RANGE: f64 = 8.0;
const FAR_RANGE: f64 = 16.0;
/// Ticks a sensor stays active, a calibrated one, and how long both rest afterwards
const ACTIVE: u64 = 30;
const BRIEF: u64 = 10;
const REST: u64 = 10;
const SHRIEK: u64 = 90;
/// Distance between two steps
const STRIDE: f64 = 1.0 / 0.6;

/// Something audible that just happened
#[derive(Clone, Copy, Debug)]
pub struct Vibration {
    pub at: [f64; 3],
    pub frequency: u8,
    /// A player caused it, directly or through another sensor.
    pub player: bool,
    /// The clicking of a sensor, only shriekers hear it.
    pub clicking: bool,
}

/// A vibration on its way to a sensor
#[derive(Clone, Copy, Debug)]
pub struct Heard {
    due: u64,
    far: f64,
    vibration: Vibration,
}

/// Way of a creature since its last step
#[derive(Clone, Copy, Debug)]
pub struct Stride {
    pos: [f64; 3],
    way: f64,
    ground: bool,
    /// Tick of the last look
    seen: u64,
}

fn center(pos: BlockPos) -> [f64; 3] {
    [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5)
}

fn far(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt()
}

/// Strength of the signal by distance
fn strength(range: f64, far: f64) -> u8 {
    (15 - (15.0 / range * far).floor() as i32).clamp(1, 15) as u8
}

impl World {
    /// Makes something audible for sensors nearby.
    pub fn vibrate(&mut self, at: [f64; 3], frequency: u8, player: bool) {
        if !self.sensors.is_empty() {
            self.vibrations.push(Vibration { at, frequency, player, clicking: false });
        }
    }

    pub fn vibrate_block(&mut self, pos: BlockPos, frequency: u8, player: bool) {
        self.vibrate(center(pos), frequency, player);
    }

    fn calibrated(&self, state: u16) -> bool {
        self.data.block(state).has("facing")
    }

    /// Wool between source and sensor swallows the vibration, unless it finds a way past it.
    fn muffled(&self, from: [f64; 3], to: [f64; 3]) -> bool {
        let from = from.map(|v| v.floor() + 0.5);
        let steps = (far(from, to) * 8.0).ceil().max(1.0);
        (0..6).all(|face| {
            let nudge = [[0, -1, 0], [0, 1, 0], [0, 0, -1], [0, 0, 1], [-1, 0, 0], [1, 0, 0]][face];
            let start: [f64; 3] = std::array::from_fn(|i| from[i] + f64::from(nudge[i]) * 1e-5);
            (0..=steps as i32).any(|i| {
                let share = f64::from(i) / steps;
                let at: [i32; 3] = std::array::from_fn(|k| (start[k] + (to[k] - start[k]) * share).floor() as i32);
                self.wool.contains(self.block_id_at(BlockPos::new(at[0], at[1], at[2])))
            })
        })
    }

    /// Does the sensor or shrieker here react to this vibration? Returns the distance.
    fn hears(&self, pos: BlockPos, state: u16, vibration: &Vibration) -> Option<f64> {
        let shrieker = self.part(state) == Part::Shrieker;
        let far = far(vibration.at, center(pos));
        let ready = match () {
            () if shrieker => vibration.clicking && vibration.player && !self.flag(state, "shrieking"),
            () => !vibration.clicking && self.data.prop(state, "sculk_sensor_phase") == Some("inactive"),
        };
        let range = if self.calibrated(state) { FAR_RANGE } else { RANGE };
        if !ready || far > range {
            return None;
        }
        // Building or breaking the sensor itself is not heard.
        if far < 0.01 && matches!(vibration.frequency, frequency::PLACE | frequency::DESTROY) {
            return None;
        }
        if self.calibrated(state) {
            let back = opposite(self.facing(state));
            let wanted = self.signal(step(pos, back), back);
            if wanted != 0 && wanted != vibration.frequency {
                return None;
            }
        }
        (!self.muffled(vibration.at, center(pos))).then_some(far)
    }

    /// Lets all sensors listen to what happened and answer to what reached them.
    pub fn listen(&mut self) {
        let vibrations = std::mem::take(&mut self.vibrations);
        if self.sensors.is_empty() {
            return;
        }
        let tick = self.tick;
        let mut all: Vec<BlockPos> = self.sensors.keys().copied().collect();
        all.sort_unstable_by_key(|pos| (pos.y, pos.z, pos.x));
        for pos in all {
            let Some(state) = self.get(pos).filter(|s| matches!(self.part(*s), Part::Sensor | Part::Shrieker)) else {
                self.sensors.remove(&pos);
                continue;
            };
            match self.sensors.get(&pos).copied().flatten() {
                Some(heard) if heard.due <= tick => {
                    self.sensors.insert(pos, None);
                    self.answer(pos, state, heard);
                }
                Some(_) => {}
                None => {
                    // The nearest one wins, among equally near ones the highest frequency.
                    let heard = vibrations.iter().filter_map(|v| Some((self.hears(pos, state, v)?, *v)));
                    let best = heard.min_by(|(a, v), (b, w)| a.total_cmp(b).then(w.frequency.cmp(&v.frequency)));
                    if let Some((far, vibration)) = best {
                        let heard = Heard { due: tick + 1 + far as u64, far, vibration };
                        self.sensors.insert(pos, Some(heard));
                        self.effects.push(Effect::Ripple(vibration.at, pos, far as i32));
                    }
                }
            }
        }
    }

    fn answer(&mut self, pos: BlockPos, state: u16, heard: Heard) {
        if self.part(state) == Part::Shrieker {
            self.shriek(pos, state);
            return;
        }
        if self.data.prop(state, "sculk_sensor_phase") != Some("inactive") {
            return;
        }
        let calibrated = self.calibrated(state);
        let power = strength(if calibrated { FAR_RANGE } else { RANGE }, heard.far);
        let active = self.data.with(state, "sculk_sensor_phase", "active");
        if let Some(rc_world::chunk::BlockEntity::Other(tag)) = self.entity_mut(pos) {
            tag.put("last_vibration_frequency", i32::from(heard.vibration.frequency));
        }
        self.schedule(pos, if calibrated { BRIEF } else { ACTIVE }, TickKind::Block);
        self.set(pos, self.numbered(active, "power", power));
        self.measure(pos);
        if !self.waterlogged(state) {
            self.effects.push(Effect::Sound(pos, "block.sculk_sensor.clicking", 1.0, 0.9));
        }
        let Vibration { frequency, player, .. } = heard.vibration;
        self.vibrations.push(Vibration { at: center(pos), frequency, player, clicking: true });
        // Amethyst passes the vibration on with the same frequency.
        for face in 0..6 {
            let beside = step(pos, face);
            if self.data.block(self.block(beside)).short_name() == "amethyst_block" {
                self.vibrate_block(beside, frequency, player);
                self.effects.push(Effect::Sound(beside, "block.amethyst_block.resonate", 1.0, 1.0));
            }
        }
    }

    pub fn shriek(&mut self, pos: BlockPos, state: u16) {
        if self.flag(state, "shrieking") {
            return;
        }
        self.set(pos, self.flagged(state, "shrieking", true));
        self.schedule(pos, SHRIEK, TickKind::Block);
        self.effects.push(Effect::Level(3007, pos, 0));
    }

    /// End of a phase of a sensor or shrieker
    pub fn tick_sensor(&mut self, pos: BlockPos, state: u16) {
        if self.part(state) == Part::Shrieker {
            self.set(pos, self.flagged(state, "shrieking", false));
            return;
        }
        match self.data.prop(state, "sculk_sensor_phase") {
            Some("active") => {
                let resting = self.data.with(state, "sculk_sensor_phase", "cooldown");
                self.schedule(pos, REST, TickKind::Block);
                self.set(pos, self.numbered(resting, "power", 0));
                self.measure(pos);
            }
            Some("cooldown") => {
                self.set(pos, self.data.with(state, "sculk_sensor_phase", "inactive"));
                if !self.waterlogged(state) {
                    self.effects.push(Effect::Sound(pos, "block.sculk_sensor.clicking_stop", 1.0, 0.9));
                }
            }
            _ => {}
        }
    }
}

impl Server {
    /// Listens for steps and landings near sensors, then lets the sensors work.
    pub fn tick_sensors(&mut self) {
        if self.world.sensors.is_empty() {
            self.strides.clear();
            self.world.vibrations.clear();
            return;
        }
        let tick = self.world.tick;
        let mut walkers = Vec::new();
        for pos in self.world.sensors.keys() {
            let area = Aabb::standing(center(*pos), 0.0, 0.0).grown([FAR_RANGE; 3]);
            for pid in self.players_near(area) {
                let player = &self.players[pid];
                if !player.flying && player.vehicle.is_none() {
                    walkers.push((player.entity, player.pos, player.ground, player.sneaking, true));
                }
            }
            for (_, index) in self.bodies_near(area) {
                let Some(entity) = self.entities.get(index) else { continue };
                if matches!(entity.kind, Kind::Mob(_) | Kind::Item { .. }) && entity.vehicle.is_none() {
                    walkers.push((entity.id, entity.pos, entity.ground, false, false));
                }
            }
        }
        walkers.sort_unstable_by_key(|walker| walker.0);
        walkers.dedup_by_key(|walker| walker.0);
        for (id, pos, ground, quiet, player) in walkers {
            let fresh = Stride { pos, way: 0.0, ground, seen: tick };
            let stride = self.strides.entry(id).or_insert(fresh);
            if stride.seen + 1 < tick {
                *stride = fresh;
            }
            let landed = ground && !stride.ground;
            stride.way += (pos[0] - stride.pos[0]).hypot(pos[2] - stride.pos[2]);
            (stride.pos, stride.ground, stride.seen) = (pos, ground, tick);
            let stepped = ground && stride.way > STRIDE;
            if stepped {
                stride.way = 0.0;
            }
            // Wool and carpets dampen, and whoever sneaks makes no sound.
            let feet = BlockPos::new(pos[0].floor() as i32, pos[1].floor() as i32, pos[2].floor() as i32);
            let soft = [feet, step(feet, 0)].iter().any(|at| self.world.soft.contains(self.world.block_id_at(*at)));
            if !quiet && !soft && (landed || stepped) {
                self.world.vibrate(pos, if landed { frequency::LAND } else { frequency::STEP }, player);
            }
            if player && ground {
                for at in [feet, step(feet, 0)] {
                    let state = self.world.block(at);
                    if self.world.part(state) == Part::Shrieker {
                        self.world.shriek(at, state);
                    }
                }
            }
        }
        if tick.is_multiple_of(200) {
            self.strides.retain(|_, stride| stride.seen + 2 > tick);
        }
        self.world.listen();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_fade_with_distance() {
        assert_eq!([0.0, 1.0, 4.0, 8.0].map(|far| strength(RANGE, far)), [15, 14, 8, 1]);
        assert_eq!([0.0, 8.0, 16.0].map(|far| strength(FAR_RANGE, far)), [15, 8, 1]);
    }
}
