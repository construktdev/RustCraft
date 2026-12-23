//! Who sees whom: entities are sorted by chunk, and so are viewers.
//!
//! Everything that happens around a chunk in one tick ends up, framed once, in its buffer. Every
//! viewer receives the same buffer. The effort therefore grows with the number of events and not
//! with events times viewers.

use bytes::BytesMut;
use rc_world::ChunkPos;
use rustc_hash::FxHashMap;

use crate::link;
use crate::player::Players;
use crate::world::Pid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    Player(Pid),
    Entity(usize),
}

#[derive(Default)]
struct Cell {
    players: Vec<Pid>,
    entities: Vec<usize>,
    watchers: Vec<Pid>,
    buffer: BytesMut,
}

pub struct Tracker {
    cells: FxHashMap<ChunkPos, Cell>,
    dirty: Vec<ChunkPos>,
    threshold: Option<usize>,
}

impl Tracker {
    pub fn new(threshold: Option<usize>) -> Self {
        Self { cells: FxHashMap::default(), dirty: Vec::new(), threshold }
    }

    /// Reports an event to all viewers of this chunk. Returns the occupied range.
    pub fn emit(&mut self, pos: ChunkPos, payload: &[u8]) -> (usize, usize) {
        let Some(cell) = self.cells.get_mut(&pos).filter(|c| !c.watchers.is_empty()) else { return (0, 0) };
        if cell.buffer.is_empty() {
            self.dirty.push(pos);
        }
        let start = cell.buffer.len();
        link::frame(self.threshold, payload, &mut cell.buffer);
        (start, cell.buffer.len())
    }

    /// Reports an event of a player to everyone except themselves.
    pub fn emit_from(&mut self, players: &mut Players, pid: Pid, payload: &[u8]) {
        let player = &mut players[pid];
        let Some(pos) = player.cell else { return };
        let (start, end) = self.emit(pos, payload);
        if end > start {
            match player.own.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => player.own.push((start, end)),
            }
        }
    }

    pub fn watchers(&self, pos: ChunkPos) -> &[Pid] {
        self.cells.get(&pos).map_or(&[], |c| &c.watchers)
    }

    pub fn players(&self, pos: ChunkPos) -> &[Pid] {
        self.cells.get(&pos).map_or(&[], |c| &c.players)
    }

    pub fn entities(&self, pos: ChunkPos) -> &[usize] {
        self.cells.get(&pos).map_or(&[], |c| &c.entities)
    }

    pub fn members(&self, pos: ChunkPos) -> impl Iterator<Item = Body> {
        let players = self.players(pos).iter().map(|p| Body::Player(*p));
        players.chain(self.entities(pos).iter().map(|e| Body::Entity(*e)))
    }

    pub fn add(&mut self, pos: ChunkPos, body: Body) {
        let cell = self.cells.entry(pos).or_default();
        match body {
            Body::Player(pid) => cell.players.push(pid),
            Body::Entity(index) => cell.entities.push(index),
        }
    }

    pub fn remove(&mut self, pos: ChunkPos, body: Body) {
        if let Some(cell) = self.cells.get_mut(&pos) {
            let (list, id) = match body {
                Body::Player(pid) => (&mut cell.players, pid),
                Body::Entity(index) => (&mut cell.entities, index),
            };
            if let Some(i) = list.iter().position(|m| *m == id) {
                list.swap_remove(i);
            }
            self.tidy(pos);
        }
    }

    pub fn watch(&mut self, pos: ChunkPos, pid: Pid) {
        self.cells.entry(pos).or_default().watchers.push(pid);
    }

    pub fn unwatch(&mut self, pos: ChunkPos, pid: Pid) {
        if let Some(cell) = self.cells.get_mut(&pos) {
            if let Some(i) = cell.watchers.iter().position(|w| *w == pid) {
                cell.watchers.swap_remove(i);
            }
            self.tidy(pos);
        }
    }

    fn tidy(&mut self, pos: ChunkPos) {
        let empty =
            |c: &Cell| c.players.is_empty() && c.entities.is_empty() && c.watchers.is_empty() && c.buffer.is_empty();
        if self.cells.get(&pos).is_some_and(empty) {
            self.cells.remove(&pos);
        }
    }

    /// Distributes the collected events of the tick.
    pub fn flush(&mut self, players: &mut Players) {
        for pos in std::mem::take(&mut self.dirty) {
            let Some(cell) = self.cells.get_mut(&pos) else { continue };
            let bytes = cell.buffer.split().freeze();
            for pid in &cell.watchers {
                let Some(player) = players.get_mut(*pid) else { continue };
                if player.cell == Some(pos) && !player.own.is_empty() {
                    let mut at = 0;
                    for (start, end) in player.own.drain(..) {
                        if start > at {
                            player.out.shared(bytes.slice(at..start));
                        }
                        at = end;
                    }
                    if at < bytes.len() {
                        player.out.shared(bytes.slice(at..));
                    }
                } else {
                    player.out.shared(bytes.clone());
                }
            }
            self.tidy(pos);
        }
    }
}
