//! Several dimensions in one server.
//!
//! The game logic works on one world, `server.world`, with everything that belongs to it. A realm
//! bundles exactly that. The one being worked on lies open in the server, the others are parked and
//! are swapped in for as long as something happens there. All of them share the game loop, so nothing
//! ever runs in two dimensions at the same time.

use rc_protocol::BlockPos;
use rc_world::{ChunkPos, Dim};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::entity::{Entities, Kind};
use crate::packets::{self, game};
use crate::server::{Move, Server};
use crate::spawning::Census;
use crate::tracker::{Body, Tracker};
use crate::vibrations::Stride;
use crate::world::{Pid, World};

/// Everything that exists once per dimension
pub struct Realm {
    pub world: World,
    entities: Entities,
    tracker: Tracker,
    moves: Vec<Move>,
    census: Census,
    furnaces: FxHashSet<BlockPos>,
    stands: FxHashSet<BlockPos>,
    beacons: FxHashSet<BlockPos>,
    spawners: FxHashMap<BlockPos, i32>,
    simulated: Vec<ChunkPos>,
    hungry: Vec<usize>,
    callers: Vec<i32>,
    strides: FxHashMap<i32, Stride>,
}

impl Realm {
    pub fn new(world: World, threshold: Option<usize>) -> Self {
        Self {
            world,
            entities: Entities::default(),
            tracker: Tracker::new(threshold),
            moves: Vec::new(),
            census: Census::default(),
            furnaces: FxHashSet::default(),
            stands: FxHashSet::default(),
            beacons: FxHashSet::default(),
            spawners: FxHashMap::default(),
            simulated: Vec::new(),
            hungry: Vec::new(),
            callers: Vec::new(),
            strides: FxHashMap::default(),
        }
    }
}

impl Server {
    /// All dimensions of this server, the Overworld first
    pub fn dims(&self) -> Vec<Dim> {
        let mut dims: Vec<Dim> = self.parked.iter().map(|realm| realm.world.dim).collect();
        dims.push(self.world.dim);
        dims.sort_unstable();
        dims
    }

    pub fn has_dim(&self, dim: Dim) -> bool {
        self.world.dim == dim || self.parked.iter().any(|realm| realm.world.dim == dim)
    }

    /// Opens this dimension and parks the current one.
    fn enter(&mut self, dim: Dim) {
        if self.world.dim == dim {
            return;
        }
        let Some(realm) = self.parked.iter_mut().find(|realm| realm.world.dim == dim) else { return };
        std::mem::swap(&mut self.world, &mut realm.world);
        std::mem::swap(&mut self.entities, &mut realm.entities);
        std::mem::swap(&mut self.tracker, &mut realm.tracker);
        std::mem::swap(&mut self.moves, &mut realm.moves);
        std::mem::swap(&mut self.census, &mut realm.census);
        std::mem::swap(&mut self.furnaces, &mut realm.furnaces);
        std::mem::swap(&mut self.stands, &mut realm.stands);
        std::mem::swap(&mut self.beacons, &mut realm.beacons);
        std::mem::swap(&mut self.spawners, &mut realm.spawners);
        std::mem::swap(&mut self.simulated, &mut realm.simulated);
        std::mem::swap(&mut self.hungry, &mut realm.hungry);
        std::mem::swap(&mut self.callers, &mut realm.callers);
        std::mem::swap(&mut self.strides, &mut realm.strides);
        self.players.here = dim;
    }

    /// Does something in this dimension and returns to the current one.
    pub fn visit<R>(&mut self, dim: Dim, work: impl FnOnce(&mut Self) -> R) -> R {
        let back = self.world.dim;
        self.enter(dim);
        let result = work(self);
        self.enter(back);
        result
    }

    /// Does something where this player is.
    pub fn beside<R>(&mut self, pid: Pid, work: impl FnOnce(&mut Self) -> R) -> R {
        let dim = self.players.get(pid).map_or(self.world.dim, |player| player.dim);
        self.visit(dim, work)
    }

    /// Does something in all dimensions, one after the other.
    pub fn everywhere(&mut self, mut work: impl FnMut(&mut Self)) {
        for dim in Dim::ALL {
            if self.has_dim(dim) {
                self.visit(dim, &mut work);
            }
        }
    }

    /// Puts a player somewhere else, also into another dimension.
    pub fn journey(&mut self, pid: Pid, dim: Dim, pos: [f64; 3], yaw: f32, pitch: f32) {
        let old = self.players[pid].dim;
        if old == dim || !self.has_dim(dim) {
            self.visit(old, |server| server.teleport(pid, pos, yaw, pitch));
            return;
        }
        self.visit(old, |server| server.depart(pid));
        self.players[pid].dim = dim;
        self.visit(dim, |server| server.arrive(pid, pos, yaw, pitch));
    }

    /// Takes a player out of the current dimension. What they carry stays with them.
    pub fn depart(&mut self, pid: Pid) {
        self.wake(pid);
        self.close_window(pid, true);
        self.unseat(pid);
        self.stop_digging(pid);
        if let Some(float) = self.players[pid].hook.take().and_then(|id| self.entities.by_id(id)) {
            self.remove_entity(float);
        }
        self.hide_player(pid);
        let player = &mut self.players[pid];
        player.own.clear();
        player.contacts.clear();
        (player.trod, player.impulse) = (None, None);
    }

    /// Nobody here sees the player any more, and they see nothing.
    pub fn hide_player(&mut self, pid: Pid) {
        if let Some(cell) = self.players[pid].cell.take() {
            let entity = self.players[pid].entity;
            self.tracker.remove(cell, Body::Player(pid));
            self.transfer(Body::Player(pid), entity, Some(cell), None);
        }
        let view = std::mem::take(&mut self.players[pid].view);
        self.release_view(pid, view);
    }

    /// Moves an entity from the current dimension into another one, as a portal does. It is a new one
    /// there with the same traits. The result is its slot in the other dimension.
    pub fn send_entity(&mut self, index: usize, dim: Dim, pos: [f64; 3], yaw: f32) -> Option<usize> {
        let fixed = |kind: &Kind| matches!(kind, Kind::Prop(prop) if prop.fixed());
        let loaded =
            self.has_dim(dim) && self.visit(dim, |server| server.world.is_loaded(ChunkPos::at(pos[0], pos[2])));
        if !loaded || self.entities.get(index).is_none_or(|entity| fixed(&entity.kind)) {
            return None;
        }
        self.part(index);
        let entity = self.uproot(index)?;
        self.visit(dim, |server| server.replant(entity, pos, yaw))
    }

    fn arrive(&mut self, pid: Pid, pos: [f64; 3], yaw: f32, pitch: f32) {
        self.send_respawn(pid, true);
        let time = self.time_packet();
        let sky = self.world.dim.has_weather();
        let (difficulty, rain, thunder) = (self.level.difficulty, self.level.rain, self.level.thunder);
        let player = &mut self.players[pid];
        let abilities = player.abilities();
        player.out.send(packets::difficulty(difficulty));
        player.out.send(abilities);
        player.out.send(packets::held_slot(player.held));
        player.out.send(packets::entity_event(player.entity, 24 + player.level.min(4)));
        player.out.send(time);
        if sky && rain > 0.0 {
            player.out.send(packets::game_event(game::RAIN_START, 0.0));
            player.out.send(packets::game_event(game::RAIN_LEVEL, rain));
            player.out.send(packets::game_event(game::THUNDER_LEVEL, thunder));
        }
        self.teleport(pid, pos, yaw, pitch);
        self.refresh_player(pid);
    }
}
