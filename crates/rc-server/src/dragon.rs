//! The ender dragon: how it flies, sits, spits and dies.

use std::f64::consts::PI;

use rc_data::{Rng, state_flags};
use rc_protocol::{BlockPos, Compound};

use crate::boss::Bolt;
use crate::clouds::Cloud;
use crate::entity::{Entity, Kind};
use crate::mobs::{Creature, Foe, Mob, block_at, distance};
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::props::Prop;
use crate::server::Server;
use crate::world::{Pid, World};

/// Ticks the dragon takes to dissolve
pub const FAREWELL: i32 = 200;
/// Parts of the dragon that clients can hit separately. The first two are head and neck.
pub const PARTS: i32 = 8;
/// Width and height of head, neck, body, tail and wings
const SIZES: [(f64, f64); 8] =
    [(1.0, 1.0), (3.0, 3.0), (5.0, 3.0), (2.0, 2.0), (2.0, 2.0), (2.0, 2.0), (4.0, 2.0), (4.0, 2.0)];
const HEAD: usize = 0;
const NECK: usize = 1;
const BODY: usize = 2;
const TAIL: usize = 3;
const WING: usize = 6;
/// Share of its health the dragon lets itself be deprived of while it sits
const PATIENCE: f32 = 0.25;
/// Ticks after damage during which it does not hit back
const DAZED: u32 = 10;
/// How often it breathes fire before it takes off again
const FLAMES: i32 = 4;
/// Memory of its last positions
const MEMORY: usize = 64;

/// The places between which it flies: three rings, and which of them are connected
const RINGS: [(i32, f64, i32); 3] = [(12, 60.0, 5), (8, 40.0, 15), (4, 20.0, 5)];
const LINKS: [u32; 24] = [
    6146, 8197, 8202, 16404, 32808, 32848, 65696, 131392, 131712, 263424, 526848, 525313, 1581057, 3166214, 2138120,
    6373424, 4358208, 12910976, 9044480, 9706496, 15216640, 13688832, 11763712, 8257536,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum Phase {
    Holding,
    Strafing,
    Approaching,
    Landing,
    Leaving,
    Flaming,
    Scanning,
    Roaring,
    Charging,
    Dying,
    #[default]
    Hovering,
}

impl Phase {
    const ALL: [Self; 11] = [
        Self::Holding,
        Self::Strafing,
        Self::Approaching,
        Self::Landing,
        Self::Leaving,
        Self::Flaming,
        Self::Scanning,
        Self::Roaring,
        Self::Charging,
        Self::Dying,
        Self::Hovering,
    ];

    pub fn sits(self) -> bool {
        matches!(self, Self::Flaming | Self::Scanning | Self::Roaring | Self::Hovering)
    }

    /// How steeply it climbs and dives
    fn pace(self) -> f64 {
        match self {
            Self::Charging | Self::Dying => 3.0,
            Self::Landing => 1.5,
            Self::Hovering => 1.0,
            _ => 0.6,
        }
    }
}

/// A way from place to place
#[derive(Clone, Debug, Default)]
struct Route {
    stops: Vec<[i32; 3]>,
    next: usize,
}

impl Route {
    fn done(&self) -> bool {
        self.next >= self.stops.len()
    }
}

/// Everything a dragon keeps in mind
#[derive(Clone, Debug)]
pub struct Drake {
    pub phase: Phase,
    /// Its last heights and directions, the most recent one at `now`
    past: Vec<(f64, f32)>,
    now: usize,
    /// How fast it is turning
    swing: f32,
    /// It is stuck in blocks that it cannot destroy.
    stuck: bool,
    /// The crystal that is healing it
    pub crystal: Option<i32>,
    goal: Option<[f64; 3]>,
    route: Option<Route>,
    /// Direction of its rounds while circling and while attacking
    clockwise: [bool; 2],
    prey: i32,
    charge: i32,
    timer: i32,
    flames: i32,
    flame: Option<i32>,
    /// Damage it took while sitting
    borne: f32,
    nodes: Vec<[i32; 3]>,
    parts: Option<[[f64; 3]; 8]>,
}

impl Default for Drake {
    fn default() -> Self {
        Self {
            phase: Phase::default(),
            past: Vec::new(),
            now: 0,
            swing: 0.0,
            stuck: false,
            crystal: None,
            goal: None,
            route: None,
            clockwise: [false; 2],
            prey: 0,
            charge: 0,
            timer: 0,
            flames: 0,
            flame: None,
            borne: 0.0,
            nodes: Vec::new(),
            parts: None,
        }
    }
}

fn wrap(degrees: f64) -> f64 {
    (degrees + 180.0).rem_euclid(360.0) - 180.0
}

fn normal(v: [f64; 3]) -> [f64; 3] {
    let length = distance(v, [0.0; 3]);
    if length < 1e-5 { [0.0; 3] } else { v.map(|part| part / length) }
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| a[i] * b[i]).sum()
}

/// Where the dragon flies to with this rotation. Its model looks backwards.
fn ahead(yaw: f32) -> [f64; 3] {
    let (sin, cos) = f64::from(yaw).to_radians().sin_cos();
    [sin, 0.0, -cos]
}

fn exact(node: [i32; 3]) -> [f64; 3] {
    node.map(f64::from)
}

impl Drake {
    pub fn store(&self, tag: &mut Compound, dying: i32) {
        tag.put("DragonPhase", self.phase as i32);
        tag.put("DragonDeathTime", dying);
        tag.put("sitting_damage_received", self.borne);
    }

    pub fn restore(tag: &Compound) -> Self {
        let phase = tag.int("DragonPhase").unwrap_or(10);
        let phase = Phase::ALL.get(phase as usize).copied().unwrap_or(Phase::Holding);
        let borne = tag.double("sitting_damage_received").unwrap_or(0.0) as f32;
        Self { phase, borne, ..Self::default() }
    }

    /// The bodies of its parts
    pub fn boxes(&self, pos: [f64; 3]) -> [Aabb; 8] {
        let parts = self.parts.unwrap_or([pos; 8]);
        std::array::from_fn(|i| Aabb::standing(parts[i], SIZES[i].0, SIZES[i].1))
    }

    /// Does it hit head or neck when something arrives at this place?
    pub fn is_head(&self, pos: [f64; 3], at: [f64; 3]) -> bool {
        let boxes = self.boxes(pos);
        let near = (0..8).min_by(|a, b| boxes[*a].distance(at).total_cmp(&boxes[*b].distance(at)));
        near.is_some_and(|part| part <= NECK)
    }

    fn record(&mut self, y: f64, yaw: f32) {
        if self.past.is_empty() {
            self.past = vec![(y, yaw); MEMORY];
        }
        self.now = (self.now + 1) % MEMORY;
        self.past[self.now] = (y, yaw);
    }

    fn ago(&self, ticks: usize) -> (f64, f32) {
        self.past.get((self.now + MEMORY - ticks) % MEMORY).copied().unwrap_or_default()
    }

    /// Sets the parts of the body to where they belong.
    fn assemble(&mut self, pos: [f64; 3], yaw: f32) {
        let tilt = (self.ago(5).0 - self.ago(10).0) * 10.0 * PI / 180.0;
        let (steep, flat) = tilt.sin_cos();
        let (sin, cos) = f64::from(yaw).to_radians().sin_cos();
        let (ahead, aside) = (f64::from(yaw).to_radians() - f64::from(self.swing) * 0.01).sin_cos();
        let lift = if self.phase.sits() { -1.0 } else { self.ago(5).0 - self.ago(0).0 };
        let mut parts = [[0.0; 3]; 8];
        parts[BODY] = [sin * 0.5, 0.0, -cos * 0.5];
        parts[WING] = [cos * 4.5, 2.0, sin * 4.5];
        parts[WING + 1] = [cos * -4.5, 2.0, sin * -4.5];
        for (part, reach) in [(HEAD, 6.5), (NECK, 5.5)] {
            parts[part] = [ahead * reach * flat, lift + steep * reach, -aside * reach * flat];
        }
        let base = self.ago(5);
        for i in 0..3 {
            let then = self.ago(12 + i * 2);
            let bend = f64::from(yaw).to_radians() + wrap(f64::from(then.1 - base.1)).to_radians();
            let (s, c) = bend.sin_cos();
            let reach = (i as f64 + 1.0) * 2.0;
            parts[TAIL + i] = [
                -(sin * 1.5 + s * reach) * flat,
                then.0 - base.0 - (reach + 1.5) * steep + 1.5,
                (cos * 1.5 + c * reach) * flat,
            ];
        }
        self.parts = Some(parts.map(|part| std::array::from_fn(|i| pos[i] + part[i])));
    }

    /// The nearest place of its rounds. Without crystals it stays further inside.
    fn closest(&self, at: [f64; 3], crystals: i32) -> usize {
        let at = at.map(f64::floor);
        let first = if crystals == 0 { 12 } else { 0 };
        let away = |i: &usize| distance(exact(self.nodes[*i]), at);
        let near = (first..self.nodes.len()).filter(|i| away(i) < 100.0);
        near.min_by(|a, b| away(a).total_cmp(&away(b))).unwrap_or(0)
    }

    /// The shortest way over the places. If there is none it goes as near as possible.
    fn find_route(&self, from: usize, to: usize, last: Option<[i32; 3]>, crystals: i32) -> Option<Route> {
        let first = if crystals == 0 { 12 } else { 0 };
        let away = |a: usize, b: usize| distance(exact(self.nodes[a]), exact(self.nodes[b]));
        let mut cost = [f64::INFINITY; 24];
        let mut before = [None; 24];
        let mut closed = [false; 24];
        cost[from] = 0.0;
        let mut best = from;
        while let Some(here) = (0..24)
            .filter(|i| !closed[*i] && cost[*i].is_finite())
            .min_by(|a, b| (cost[*a] + away(*a, to)).total_cmp(&(cost[*b] + away(*b, to))))
        {
            if here == to {
                best = to;
                break;
            }
            if away(here, to) < away(best, to) {
                best = here;
            }
            closed[here] = true;
            for next in (first..24).filter(|i| LINKS[here] & 1 << i != 0) {
                let way = cost[here] + away(here, next);
                if !closed[next] && way < cost[next] {
                    (cost[next], before[next]) = (way, Some(here));
                }
            }
        }
        if best == from && best != to {
            return None;
        }
        let mut stops: Vec<[i32; 3]> = last.into_iter().collect();
        let mut at = Some(best);
        while let Some(node) = at {
            stops.push(self.nodes[node]);
            at = before[node];
        }
        stops.reverse();
        Some(Route { stops, next: 0 })
    }

    fn advance(&mut self) {
        if let Some(route) = &mut self.route {
            route.next += 1;
        }
    }

    fn arrived(&self) -> bool {
        self.route.as_ref().is_some_and(Route::done)
    }

    /// Heads for the next stop of its way.
    fn follow(&mut self, rng: &mut Rng) {
        if let Some(route) = self.route.as_mut().filter(|route| !route.done()) {
            let [x, y, z] = exact(route.stops[route.next]);
            route.next += 1;
            self.goal = Some([x, y + f64::from(rng.f32()) * 20.0, z]);
        }
    }

    /// Is it at its goal, or does it have none?
    fn there(&self, pos: [f64; 3]) -> bool {
        self.goal.is_none_or(|goal| !(10.0..=150.0).contains(&distance(goal, pos)))
    }

    /// The next place of its rounds
    fn next_round(&mut self, pos: [f64; 3], strafing: bool, outside: bool, crystals: i32, rng: &mut Rng) {
        let here = self.closest(pos, crystals);
        let mut goal = here as i32;
        let clockwise = &mut self.clockwise[usize::from(strafing)];
        if rng.below(8) == 0 {
            *clockwise = !*clockwise;
            goal += 6;
        }
        goal += if *clockwise { 1 } else { -1 };
        self.route = self.find_route(here, ring(goal, outside), None, crystals);
        self.advance();
    }
}

/// The place with this number in the outer ring or in the middle one
fn ring(node: i32, outside: bool) -> usize {
    if outside { node.rem_euclid(12) as usize } else { (((node - 12) & 7) + 12) as usize }
}

/// The height of the point above a victim that it heads for
fn above(away: f64) -> f64 {
    (0.4 + away / 80.0 - 1.0).min(10.0)
}

impl World {
    /// Position above the highest block that stops movement
    pub fn crown(&self, x: i32, z: i32, leaves: bool) -> BlockPos {
        let flag = if leaves { state_flags::MOTION_BLOCKING } else { state_flags::MOTION_BLOCKING_NO_LEAVES };
        let low = self.dim.min_y();
        let top = self.surface(x, z).unwrap_or(low).min(self.dim.max_y());
        let solid = |y: &i32| self.data.has(self.block(BlockPos::new(x, *y, z)), flag);
        BlockPos::new(x, (low..=top).rev().find(solid).map_or(low, |y| y + 1), z)
    }
}

impl Mob {
    pub fn drake(&self) -> Option<&Drake> {
        self.craft.drake.as_deref()
    }

    /// The bodies of this creature that projectiles can hit
    pub fn targets(&self, pos: [f64; 3]) -> Vec<Aabb> {
        match self.drake() {
            Some(drake) => drake.boxes(pos).to_vec(),
            None => vec![self.body(pos)],
        }
    }
}

impl Server {
    /// One tick in the life of the dragon. `false` once it has dissolved.
    pub fn soar(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        let mut drake = mob.craft.drake.take().unwrap_or_default();
        let stays = if mob.alive() {
            self.fly(entity, mob, &mut drake);
            true
        } else {
            self.dissolve(entity, mob, &mut drake)
        };
        mob.craft.drake = Some(drake);
        self.report_dragon(entity.uuid, if mob.alive() { mob.health / mob.max_health() } else { 0.0 });
        if !stays {
            self.dragon_slain(entity.uuid);
        }
        stays
    }

    fn dissolve(&mut self, entity: &mut Entity, mob: &mut Mob, drake: &mut Drake) -> bool {
        mob.dying += 1;
        if mob.dying > FAREWELL {
            return false;
        }
        if mob.dying == 2 {
            self.end_phase(drake);
            self.proclaim(1028, block_at(entity.pos));
        }
        // The experience comes in portions, the largest at the end.
        let whole = if self.first_dragon(entity.uuid) { 12_000.0 } else { 500.0 };
        let share = if mob.dying > 150 && mob.dying % 5 == 0 { 0.08 } else { 0.0 };
        let last = if mob.dying == FAREWELL { 0.2 } else { 0.0 };
        for part in [share, last].into_iter().filter(|part| *part > 0.0) {
            if self.level.rules.mob_drops
                && let Some((pid, _)) = self.nearest_player(entity.pos, 150.0, |p| p.alive())
            {
                self.give_experience(pid, (whole * part) as i32);
            }
        }
        entity.pos[1] += 0.1;
        if let Some(parts) = &mut drake.parts {
            parts.iter_mut().for_each(|part| part[1] += 0.1);
        }
        mob.dying < FAREWELL
    }

    /// The nearest player it could attack
    fn rival(&self, from: [f64; 3], range: f64) -> Option<Creature> {
        let near = (self.level.difficulty > 0).then(|| self.nearest_player(from, range, |p| p.mode.mortal()));
        near.flatten().and_then(|(pid, _)| self.creature(self.players[pid].entity))
    }

    fn end_phase(&mut self, drake: &mut Drake) {
        if let Some(index) = drake.flame.take().and_then(|id| self.entities.by_id(id)) {
            self.remove_entity(index);
        }
    }

    pub fn set_phase(&mut self, drake: &mut Drake, phase: Phase) {
        if drake.phase == phase {
            return;
        }
        if drake.phase == Phase::Flaming {
            self.end_phase(drake);
        }
        drake.phase = phase;
        (drake.goal, drake.route, drake.timer, drake.charge, drake.prey) = (None, None, 0, 0, 0);
        drake.flames += i32::from(phase == Phase::Flaming);
    }

    fn fly(&mut self, entity: &mut Entity, mob: &mut Mob, drake: &mut Drake) {
        self.recover(entity, mob, drake);
        entity.yaw = wrap(f64::from(entity.yaw)) as f32;
        drake.record(entity.pos[1], entity.yaw);
        if drake.parts.is_none() {
            drake.assemble(entity.pos, entity.yaw);
        }
        if drake.nodes.is_empty() {
            for (count, reach, lift) in RINGS {
                for i in 0..count {
                    let (sin, cos) = (2.0 * (-PI + PI / f64::from(count) * f64::from(i))).sin_cos();
                    let (x, z) = ((reach * cos).floor() as i32, (reach * sin).floor() as i32);
                    drake.nodes.push([x, (self.world.crown(x, z, false).y + lift).max(73), z]);
                }
            }
        }
        let crystals = self.crystals_of(entity.uuid);
        let before = drake.phase;
        self.follow_phase(entity, mob, drake, crystals);
        if drake.phase != before {
            self.follow_phase(entity, mob, drake, crystals);
        }
        mob.dirty |= before != drake.phase;
        if let Some(goal) = drake.goal {
            self.sail(entity, drake, goal);
        }
        mob.head = entity.yaw;
        if mob.hurt_at.is_none_or(|at| entity.age >= at + DAZED) {
            self.batter(entity, drake);
        }
        drake.assemble(entity.pos, entity.yaw);
        drake.stuck = false;
        for part in [HEAD, NECK, BODY] {
            drake.stuck |= self.crush(entity, drake.boxes(entity.pos)[part]);
        }
    }

    fn sail(&self, entity: &mut Entity, drake: &mut Drake, goal: [f64; 3]) {
        let way: [f64; 3] = std::array::from_fn(|i| goal[i] - entity.pos[i]);
        let away = dot(way, way);
        let flat = way[0].hypot(way[2]);
        let pace = drake.phase.pace();
        let climb = if flat > 0.0 { (way[1] / flat).clamp(-pace, pace) } else { way[1] };
        entity.velocity[1] += climb * 0.01;
        let mut heading = ahead(entity.yaw);
        heading[1] = entity.velocity[1];
        let heading = normal(heading);
        let straight = ((dot(heading, normal(way)) + 0.5) / 1.5).max(0.0);
        if way[0].abs() > 1e-5 || way[2].abs() > 1e-5 {
            let speed = entity.velocity[0].hypot(entity.velocity[2]) + 1.0;
            let agile = if drake.phase == Phase::Landing { speed.min(40.0) } else { 0.7 / speed.min(40.0) } / speed;
            let bend = wrap(180.0 - way[0].atan2(way[2]).to_degrees() - f64::from(entity.yaw)).clamp(-50.0, 50.0);
            drake.swing = drake.swing * 0.8 + (bend * agile) as f32;
            entity.yaw += drake.swing * 0.1;
        }
        let near = 2.0 / (away + 1.0);
        let push = 0.06 * (straight * near + 1.0 - near);
        let forward = ahead(entity.yaw);
        (0..3).for_each(|i| entity.velocity[i] += forward[i] * push);
        let share = if drake.stuck { 0.8 } else { 1.0 };
        let next: [f64; 3] = std::array::from_fn(|i| entity.pos[i] + entity.velocity[i] * share);
        if self.world.is_loaded(rc_world::ChunkPos::at(next[0], next[2])) {
            entity.pos = next;
        }
        let slide = 0.8 + 0.15 * (dot(normal(entity.velocity), heading) + 1.0) / 2.0;
        let [x, y, z] = entity.velocity;
        entity.velocity = [x * slide, y * 0.91, z * slide];
    }

    // ---- Phases ----------------------------------------------------------------------

    fn follow_phase(&mut self, entity: &mut Entity, mob: &mut Mob, drake: &mut Drake, crystals: i32) {
        let pos = entity.pos;
        let fights = self.is_our_dragon(entity.uuid);
        match drake.phase {
            Phase::Hovering => _ = drake.goal.get_or_insert(pos),
            Phase::Holding if drake.there(pos) => self.circle(entity, drake, crystals, fights),
            Phase::Strafing => self.strafe(entity, mob, drake, crystals),
            Phase::Approaching if drake.there(pos) => {
                if drake.route.is_none() || drake.arrived() {
                    let here = drake.closest(pos, crystals);
                    let egg = self.world.crown(0, 0, false);
                    let goal = match self.rival(exact([egg.x, egg.y, egg.z]), f64::INFINITY) {
                        Some(foe) => {
                            let aim = normal([foe.pos[0], 0.0, foe.pos[2]]);
                            drake.closest([aim[0] * -40.0, 105.0, aim[2] * -40.0], crystals)
                        }
                        None => drake.closest([40.0, f64::from(egg.y), 0.0], crystals),
                    };
                    drake.route = drake.find_route(here, goal, Some([egg.x, egg.y, egg.z]), crystals);
                    drake.advance();
                }
                drake.follow(&mut self.rng);
                if drake.arrived() {
                    self.set_phase(drake, Phase::Landing);
                }
            }
            Phase::Landing => {
                let egg = self.world.crown(0, 0, false);
                let goal = *drake.goal.get_or_insert([0.5, f64::from(egg.y), 0.5]);
                if distance(goal, pos) < 1.0 {
                    drake.flames = 0;
                    self.set_phase(drake, Phase::Scanning);
                }
            }
            Phase::Leaving => self.take_off(entity, drake, crystals, fights),
            Phase::Flaming => self.breathe(entity, drake),
            Phase::Scanning => self.scan(entity, drake),
            Phase::Roaring => {
                drake.timer += 1;
                if drake.timer > 40 {
                    self.set_phase(drake, Phase::Flaming);
                }
            }
            Phase::Charging => {
                if drake.goal.is_none() || drake.timer > 10 {
                    self.set_phase(drake, Phase::Holding);
                } else if drake.timer > 0 || drake.there(pos) {
                    drake.timer += 1;
                }
            }
            Phase::Dying => {
                let egg = self.world.crown(0, 0, true);
                drake.goal.get_or_insert([0.5, f64::from(egg.y), 0.5]);
                mob.health = 1.0;
                if drake.there(pos) {
                    (mob.health, mob.dying, mob.dirty) = (0.0, 1, true);
                }
            }
            _ => {}
        }
    }

    fn circle(&mut self, entity: &Entity, drake: &mut Drake, crystals: i32, fights: bool) {
        if drake.arrived() {
            if self.rng.below(crystals as u32 + 3) == 0 {
                self.set_phase(drake, Phase::Approaching);
                return;
            }
            let egg = self.world.crown(0, 0, false);
            if let Some(foe) = self.rival(exact([egg.x, egg.y, egg.z]), f64::INFINITY) {
                let middle = [0.5, f64::from(egg.y) + 0.5, 0.5];
                let away = distance(foe.pos, middle).powi(2) / 512.0;
                if self.rng.below((away + 2.0) as u32) == 0 || self.rng.below(crystals as u32 + 2) == 0 {
                    self.hunt(entity.pos, drake, &foe, crystals);
                    return;
                }
            }
        }
        if drake.route.is_none() || drake.arrived() {
            drake.next_round(entity.pos, false, fights, crystals, &mut self.rng);
        }
        drake.follow(&mut self.rng);
    }

    /// From now on it flies attacks at this victim.
    fn hunt(&mut self, pos: [f64; 3], drake: &mut Drake, foe: &Creature, crystals: i32) {
        self.set_phase(drake, Phase::Strafing);
        drake.prey = foe.id;
        if drake.nodes.is_empty() {
            return;
        }
        let here = drake.closest(pos, crystals);
        let there = drake.closest(foe.pos, crystals);
        let place = foe.pos.map(f64::floor);
        let height = above((place[0] - pos[0]).hypot(place[2] - pos[2]));
        let last = [place[0] as i32, (foe.pos[1] + height).floor() as i32, place[2] as i32];
        drake.route = drake.find_route(here, there, Some(last), crystals);
        drake.advance();
        drake.follow(&mut self.rng);
    }

    fn strafe(&mut self, entity: &mut Entity, mob: &Mob, drake: &mut Drake, crystals: i32) {
        let Some(foe) = self.creature(drake.prey) else {
            self.set_phase(drake, Phase::Holding);
            return;
        };
        let pos = entity.pos;
        if drake.arrived() {
            let height = above((foe.pos[0] - pos[0]).hypot(foe.pos[2] - pos[2]));
            drake.goal = Some([foe.pos[0], foe.pos[1] + height, foe.pos[2]]);
        }
        if drake.there(pos) {
            if drake.route.is_none() || drake.arrived() {
                drake.next_round(pos, true, crystals > 0, crystals, &mut self.rng);
            }
            drake.follow(&mut self.rng);
        }
        if distance(foe.pos, pos) >= 64.0 || !self.sees(mob.eyes(pos), foe.eyes) {
            drake.charge = (drake.charge - 1).max(0);
            return;
        }
        drake.charge += 1;
        let aim = normal([foe.pos[0] - pos[0], 0.0, foe.pos[2] - pos[2]]);
        let angle = dot(ahead(entity.yaw), aim).clamp(-1.0, 1.0).acos().to_degrees() + 0.5;
        if drake.charge < 5 || angle >= 10.0 {
            return;
        }
        let head = drake.boxes(pos)[HEAD];
        let look = ahead(entity.yaw);
        let from = [
            (head.min[0] + head.max[0]) / 2.0 + look[0],
            (head.min[1] + head.max[1]) / 2.0 + 0.5,
            (head.min[2] + head.max[2]) / 2.0 + look[2],
        ];
        let middle = [foe.pos[0], (foe.body.min[1] + foe.body.max[1]) / 2.0, foe.pos[2]];
        self.tracker.emit(entity.cell, &packets::level_event(1017, block_at(pos), 0));
        let aim = std::array::from_fn(|i| middle[i] - from[i]);
        self.fire_bolt(entity.id, "dragon_fireball", Bolt::Breath, from, aim);
        self.set_phase(drake, Phase::Holding);
    }

    fn take_off(&mut self, entity: &Entity, drake: &mut Drake, crystals: i32, fights: bool) {
        let egg = self.world.crown(0, 0, false);
        let middle = [0.5, f64::from(egg.y) + 0.5, 0.5];
        if drake.timer > 0 && drake.route.is_some() {
            if distance(middle, entity.pos) >= 10.0 {
                self.set_phase(drake, Phase::Holding);
            }
            return;
        }
        drake.timer = 1;
        // It climbs steeply at first.
        let tilt = (6.0 / (distance(middle, entity.pos) / 4.0).max(1.0) * 7.5).to_radians();
        let look = ahead(entity.yaw).map(|v| v * 40.0 * tilt.cos());
        let here = drake.closest(entity.pos, crystals);
        let goal = drake.closest([look[0], 105.0, look[2]], crystals) as i32;
        drake.route = drake.find_route(here, ring(goal, fights && crystals > 0), None, crystals);
        drake.advance();
        drake.follow(&mut self.rng);
    }

    fn breathe(&mut self, entity: &Entity, drake: &mut Drake) {
        drake.timer += 1;
        if drake.timer >= 200 {
            self.set_phase(drake, if drake.flames >= FLAMES { Phase::Leaving } else { Phase::Scanning });
        } else if drake.timer == 10 {
            let head = drake.boxes(entity.pos)[HEAD];
            let [x, y, z]: [f64; 3] = std::array::from_fn(|i| (head.min[i] + head.max[i]) / 2.0);
            let look = normal([x - entity.pos[0], 0.0, z - entity.pos[2]]);
            let (x, z) = (x + look[0] * 2.5, z + look[2] * 2.5);
            let empty = |y: &f64| self.data.is_air(self.world.block(block_at([x, *y, z])));
            let floor = (0..).map(|down| y - f64::from(down)).take_while(|y| *y >= 0.0).find(|y| !empty(y));
            let at = [x, floor.unwrap_or(y).floor() + 1.0, z];
            let flame = self.spawn_prop(Prop::Cloud(Cloud::flame(entity.id)), at, 0.0);
            drake.flame = flame.and_then(|index| Some(self.entities.get(index)?.id));
        }
    }

    fn scan(&mut self, entity: &mut Entity, drake: &mut Drake) {
        drake.timer += 1;
        let pos = entity.pos;
        let fits = |p: &crate::player::Player| p.mode.mortal() && (p.pos[1] - pos[1]).abs() <= 10.0;
        let near = (self.level.difficulty > 0).then(|| self.nearest_player(pos, 20.0, fits)).flatten();
        if let Some((pid, _)) = near {
            if drake.timer > 25 {
                self.set_phase(drake, Phase::Roaring);
                return;
            }
            let foe = self.players[pid].pos;
            let aim = normal([foe[0] - pos[0], 0.0, foe[2] - pos[2]]);
            let angle = dot(ahead(entity.yaw), aim).clamp(-1.0, 1.0).acos().to_degrees() + 0.5;
            if angle > 10.0 {
                let head = drake.boxes(pos)[HEAD];
                let [dx, dz] = [0, 2].map(|i| foe[i] - (head.min[i] + head.max[i]) / 2.0);
                let bend = wrap(180.0 - dx.atan2(dz).to_degrees() - f64::from(entity.yaw)).clamp(-100.0, 100.0);
                let away = dx.hypot(dz) + 1.0;
                drake.swing = drake.swing * 0.8 + (bend * 0.7 / away.min(40.0) / away) as f32;
                entity.yaw += drake.swing;
            }
        } else if drake.timer >= 100 {
            let foe = self.rival(pos, 150.0);
            self.set_phase(drake, if foe.is_some() { Phase::Charging } else { Phase::Leaving });
            drake.goal = foe.map(|foe| foe.pos);
        }
    }

    // ---- Its body --------------------------------------------------------------------

    /// The wings throw everyone aside, head and neck bite.
    fn batter(&mut self, entity: &Entity, drake: &Drake) {
        let foe = Foe { id: entity.id, pos: entity.pos, name: "ender_dragon" };
        let boxes = drake.boxes(entity.pos);
        let middle = [0, 2].map(|i| (boxes[BODY].min[i] + boxes[BODY].max[i]) / 2.0);
        for wing in [boxes[WING], boxes[WING + 1]] {
            let area = wing.grown([4.0, 2.0, 4.0]).shifted([0.0, -2.0, 0.0]);
            let sits = drake.phase.sits();
            for pid in self.players_near(area) {
                let player = &self.players[pid];
                let way = [player.pos[0] - middle[0], player.pos[2] - middle[1]];
                if player.mode.mortal() && !sits && self.hurt_by(pid, "mob_attack", self.scaled(5.0), None, Some(foe)) {
                    self.push(pid, way, 4.0 / way[0].hypot(way[1]).max(0.32));
                }
            }
            for index in self.mobs_near(area) {
                let Some(victim) = self.entities.get_mut(index).filter(|e| e.id != entity.id) else { continue };
                let way = [victim.pos[0] - middle[0], victim.pos[2] - middle[1]];
                let away = (way[0].powi(2) + way[1].powi(2)).max(0.1);
                victim.velocity[0] += way[0] / away * 4.0;
                victim.velocity[1] += 0.2;
                victim.velocity[2] += way[1] / away * 4.0;
                if !sits {
                    self.hurt_mob(index, "mob_attack", 5.0, Some(entity.id));
                }
            }
        }
        for part in [boxes[HEAD], boxes[NECK]] {
            let area = part.grown([1.0; 3]);
            for pid in self.players_near(area) {
                if self.players[pid].mode.mortal() {
                    self.hurt_by(pid, "mob_attack", self.scaled(10.0), None, Some(foe));
                }
            }
            for index in self.mobs_near(area) {
                if self.entities.get(index).is_some_and(|e| e.id != entity.id) {
                    self.hurt_mob(index, "mob_attack", 10.0, Some(entity.id));
                }
            }
        }
    }

    /// Breaks through everything in its way. `true` if something withstands it.
    fn crush(&mut self, entity: &Entity, body: Aabb) -> bool {
        let hard = self.data.tag("minecraft:block", "minecraft:dragon_immune");
        let soft = self.data.tag("minecraft:block", "minecraft:dragon_transparent");
        let (mut stuck, mut broken) = (false, Vec::new());
        for pos in body.blocks() {
            let state = self.world.block(pos);
            let block = i32::from(self.data.block_of[usize::from(state)]);
            if self.data.is_air(state) || soft.contains(&block) {
                continue;
            }
            if self.level.rules.mob_griefing && !hard.contains(&block) {
                broken.push(pos);
            } else {
                stuck = true;
            }
        }
        for pos in &broken {
            self.world.spill(*pos);
            self.world.place(*pos, 0);
        }
        if !broken.is_empty() {
            let pos = broken[self.rng.below(broken.len() as u32) as usize];
            self.tracker.emit(entity.cell, &packets::level_event(2008, pos, 0));
        }
        stuck
    }

    /// Crystals nearby heal it.
    fn recover(&mut self, entity: &Entity, mob: &mut Mob, drake: &mut Drake) {
        drake.crystal = drake.crystal.filter(|id| self.entities.by_id(*id).is_some());
        if drake.crystal.is_some() && entity.age.is_multiple_of(10) && mob.health < mob.max_health() {
            mob.health = (mob.health + 1.0).min(mob.max_health());
            mob.dirty = true;
        }
        if self.rng.below(10) == 0 {
            let near = self.crystals_in(mob.body(entity.pos).grown([32.0; 3])).into_iter();
            let near = near.filter_map(|index| self.entities.get(index));
            let near = near.min_by(|a, b| distance(a.pos, entity.pos).total_cmp(&distance(b.pos, entity.pos)));
            drake.crystal = near.map(|crystal| crystal.id);
        }
    }

    /// Injures the dragon. The caller has already taken into account which part was hit.
    pub fn scar(&mut self, entity: &mut Entity, mob: &mut Mob, kind: &str, amount: f32, source: Option<i32>) -> bool {
        if kind == "generic_kill" {
            (mob.health, mob.dying, mob.dirty) = (0.0, FAREWELL, true);
            return true;
        }
        let mut drake = mob.craft.drake.take().unwrap_or_default();
        let hit = self.pierce_scales(entity, mob, &mut drake, kind, amount, source);
        mob.craft.drake = Some(drake);
        hit
    }

    fn pierce_scales(
        &mut self,
        entity: &mut Entity,
        mob: &mut Mob,
        drake: &mut Drake,
        kind: &str,
        amount: f32,
        source: Option<i32>,
    ) -> bool {
        let sits = drake.phase.sits();
        if drake.phase == Phase::Dying || amount < 0.01 || sits && matches!(kind, "arrow" | "trident" | "wind_charge") {
            return false;
        }
        let id = self.damage_type(kind);
        let always = self.data.tag("minecraft:damage_type", "minecraft:always_hurts_ender_dragons").contains(&id);
        let player = source.and_then(|id| self.players.by_entity(id));
        if player.is_none() && !always {
            return true;
        }
        let recent = mob.hurt_at.is_some_and(|at| entity.age < at + DAZED);
        if recent && amount <= mob.last_damage {
            return true;
        }
        let damage = if recent { amount - mob.last_damage } else { amount }.min(mob.health);
        mob.last_damage = amount;
        mob.health -= damage;
        mob.dirty = true;
        if let Some(pid) = player {
            mob.credit = Some((self.players[pid].name().to_owned(), self.world.tick));
        }
        if !recent {
            mob.hurt_at = Some(entity.age);
            self.tracker.emit(entity.cell, &packets::damage(entity.id, id, source));
            let from = source.and_then(|id| self.creature(id));
            if let Some(from) = from.filter(|_| !sits) {
                self.shove(entity, mob, [0, 2].map(|i| entity.pos[i] - from.pos[i]), 0.4);
            }
        }
        if mob.health > 0.0 {
            if !recent {
                self.sound("entity.ender_dragon.hurt", sound::HOSTILE, entity.pos, 5.0, 1.0);
            }
        } else if sits {
            self.perish(entity, mob, player);
            return true;
        } else {
            // It drags itself to the middle of the island before it dies.
            mob.health = 1.0;
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 3));
            self.set_phase(drake, Phase::Dying);
            if let Some(pid) = player {
                self.count_kill(pid, &entity.uuid.to_string(), false, mob.species.kind);
            }
        }
        if sits {
            drake.borne += damage;
            if drake.borne > PATIENCE * mob.max_health() {
                drake.borne = 0.0;
                self.set_phase(drake, Phase::Leaving);
            }
        }
        true
    }

    /// One of its crystals burst: it hurts if that one was healing it, and it wants revenge.
    pub fn enrage(&mut self, index: usize, crystal: i32, at: [f64; 3], by: Option<Pid>) {
        let culprit = by.map(|pid| self.players[pid].entity);
        let foe = match culprit {
            Some(id) => self.creature(id).filter(|_| by.is_some_and(|pid| self.players[pid].mode.mortal())),
            None => self.rival(at, 64.0),
        };
        let healed =
            |e: &Entity| matches!(&e.kind, Kind::Mob(mob) if mob.drake().is_some_and(|d| d.crystal == Some(crystal)));
        if self.entities.get(index).is_some_and(healed) {
            self.hurt_mob(index, "explosion", 10.0, culprit);
        }
        let Some(mut entity) = self.entities.take(index) else { return };
        let crystals = self.crystals_of(entity.uuid);
        if let Some(foe) = foe
            && let Kind::Mob(mob) = &mut entity.kind
            && let Some(mut drake) = mob.craft.drake.take()
        {
            if drake.phase == Phase::Holding && mob.alive() {
                self.hunt(entity.pos, &mut drake, &foe, crystals);
                self.tracker.emit(entity.cell, &mob.metadata(entity.id));
            }
            mob.craft.drake = Some(drake);
        }
        self.entities.put(index, entity);
    }
}

/// Damage that reaches the dragon: only head and neck feel it in full.
pub fn softened(amount: f32, head: bool) -> f32 {
    if head { amount } else { amount / 4.0 + amount.min(1.0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The usual three rings of places at one height
    fn drake() -> Drake {
        let ring = |count: usize, radius: f64| {
            (0..count).map(move |i| {
                let (sin, cos) = (2.0 * PI * i as f64 / count as f64).sin_cos();
                [(cos * radius).round() as i32, 70, (sin * radius).round() as i32]
            })
        };
        let nodes = ring(12, 60.0).chain(ring(8, 40.0)).chain(ring(4, 20.0)).collect();
        Drake { nodes, ..Drake::default() }
    }

    #[test]
    fn dragons_fly_from_place_to_place() {
        let drake = drake();
        assert_eq!(drake.closest([59.0, 70.0, 3.0], 5), 0);
        assert!(drake.closest([59.0, 70.0, 3.0], 0) >= 12, "without crystals it stays in the middle");
        let route = drake.find_route(0, 6, None, 5).unwrap();
        assert_eq!(route.stops.last(), Some(&drake.nodes[6]));
        assert!(route.stops.len() > 2, "{route:?}");
        let route = drake.find_route(12, 16, Some([0, 60, 0]), 0).unwrap();
        assert_eq!(route.stops.last(), Some(&[0, 60, 0]));
        assert!(route.stops.iter().rev().skip(1).all(|stop| !drake.nodes[..12].contains(stop)));
    }

    #[test]
    fn only_the_head_is_soft() {
        let mut drake = drake();
        let pos = [0.0, 80.0, 0.0];
        drake.record(80.0, 0.0);
        drake.assemble(pos, 0.0);
        let boxes = drake.boxes(pos);
        let middle = |i: usize| std::array::from_fn(|a| (boxes[i].min[a] + boxes[i].max[a]) / 2.0);
        assert!(drake.is_head(pos, middle(0)));
        assert!(!drake.is_head(pos, middle(BODY)) && !drake.is_head(pos, middle(WING)));
    }

    #[test]
    fn phases_survive_a_restart() {
        for phase in Phase::ALL {
            let mut tag = Compound::new();
            Drake { phase, borne: 12.5, ..drake() }.store(&mut tag, 7);
            let back = Drake::restore(&tag);
            assert_eq!((back.phase, back.borne, tag.int("DragonDeathTime")), (phase, 12.5, Some(7)));
        }
    }
}
