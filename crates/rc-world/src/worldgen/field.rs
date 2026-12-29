//! Finished chunks from unfinished neighbors.
//!
//! Trees and veins reach into neighboring chunks. A chunk is therefore only finished when all nine
//! chunks around it have been decorated, and those in turn need the terrain of their neighbors.
//! What several chunks need is kept here until nobody needs it any more.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, MutexGuard};
use rc_protocol::{BlockPos, Compound, Nbt};
use rustc_hash::FxHashMap;

use super::cells::Bounds;
use super::climate::{Area, Biomes};
use super::proto::{FLOOR, Guest, MOTION, Proto, SURFACE};
use super::shape::UP;
use super::structure::Zone;
use super::{HEIGHT, MIN_Y, World};
use crate::chunk::{BlockEntity, Chunk, ChunkPos, LOOSE, SECTIONS, Section, ZONES, container_size};
use crate::item::fill_container;
use crate::palette::{BiomeStorage, VOLUME};

/// No more unfinished chunks than this are kept.
const MAX_SLOTS: usize = 640;
/// After this many further chunks, an unfinished one is packed until it is needed again.
const IDLE: u64 = 16;
/// How often to look for idle chunks
const SWEEP: u64 = 8;
/// All nine neighbors have contributed their decoration.
const COMPLETE: u16 = 0x1FF;
/// A chunk and everything that contributes to it: this many chunks in each direction
const REACH: i32 = 3;
const WIDTH: i32 = 2 * REACH + 1;

#[derive(Default)]
struct Land {
    proto: Option<Box<Proto>>,
    /// Neighbors whose decoration is already included, one bit per chunk
    grown: u16,
    delivered: bool,
}

#[derive(Default)]
struct Slot {
    biomes: OnceLock<Arc<Biomes>>,
    land: Mutex<Land>,
    /// Has this chunk distributed its decoration?
    done: Mutex<bool>,
    used: AtomicU64,
    /// When its blocks were last needed
    worked: AtomicU64,
}

pub struct Field {
    pub world: World,
    slots: Mutex<FxHashMap<(i32, i32), Arc<Slot>>>,
    clock: AtomicU64,
    last: Mutex<Instant>,
    /// See [`IDLE`]
    idle: u64,
}

/// Window around a chunk that a thread is currently working on.
struct Window<'a> {
    world: &'a World,
    x: i32,
    z: i32,
    slots: Vec<Arc<Slot>>,
    now: u64,
}

impl Window<'_> {
    fn slot(&self, x: i32, z: i32) -> &Slot {
        &self.slots[((z - self.z + REACH) * WIDTH + x - self.x + REACH) as usize]
    }

    fn around(x: i32, z: i32) -> [(i32, i32); 9] {
        std::array::from_fn(|i| (x - 1 + i as i32 % 3, z - 1 + i as i32 / 3))
    }

    fn build(&self, x: i32, z: i32) {
        let mut land = self.slot(x, z).land.lock();
        if land.proto.is_some() {
            return;
        }
        let biomes = Self::around(x, z)
            .map(|(x, z)| self.slot(x, z).biomes.get_or_init(|| Arc::new(self.world.biomes(x, z))).clone());
        let area = Area::new(biomes.each_ref().map(|b| &**b), x, z, self.world.zoom);
        land.proto = Some(Box::new(self.world.terrain(x, z, biomes[4].clone(), &area)));
    }

    /// Locks a chunk including its neighbors, always in the same order.
    fn lock(&self, x: i32, z: i32) -> [MutexGuard<'_, Land>; 9] {
        let places = Self::around(x, z);
        places.iter().for_each(|(x, z)| self.build(*x, *z));
        places.map(|(x, z)| {
            let mut land = self.slot(x, z).land.lock();
            // It may have been packed since.
            self.slot(x, z).worked.store(self.now, Ordering::Relaxed);
            land.proto.as_mut().expect("just built").unpack();
            land
        })
    }

    fn protos<'g>(guards: &'g mut [MutexGuard<'_, Land>; 9]) -> [&'g mut Proto; 9] {
        guards.each_mut().map(|land| &mut **land.proto.as_mut().expect("just built"))
    }

    fn grow(&self, x: i32, z: i32) {
        let mut done = self.slot(x, z).done.lock();
        if !*done {
            let mut guards = self.lock(x, z);
            self.world.decorate(Self::protos(&mut guards), |_, _, _, _| ());
            // Seen from the neighbor, this chunk lies on the other side.
            guards.iter_mut().enumerate().for_each(|(i, land)| land.grown |= 1 << (8 - i));
            *done = true;
        }
    }

    /// Completes the middle chunk. `None` if it missed some decoration because it was discarded and
    /// rebuilt in the meantime.
    fn finish<T>(&self, read: impl FnOnce(&Proto) -> T) -> Option<T> {
        let (x, z) = (self.x, self.z);
        Self::around(x, z).iter().for_each(|(x, z)| self.grow(*x, *z));
        let mut guards = self.lock(x, z);
        if guards[4].grown != COMPLETE {
            return None;
        }
        if !guards[4].delivered {
            guards[4].delivered = true;
            self.world.settle(Self::protos(&mut guards));
        }
        Some(read(guards[4].proto.as_ref()?))
    }
}

impl Field {
    pub fn new(world: World) -> Self {
        Self { world, slots: Mutex::default(), clock: AtomicU64::new(0), last: Mutex::new(Instant::now()), idle: IDLE }
    }

    fn window(&self, x: i32, z: i32, own: bool) -> Window<'_> {
        let places = (-REACH..=REACH).flat_map(|dz| (-REACH..=REACH).map(move |dx| (x + dx, z + dz)));
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        let slots = if own {
            places.map(|_| Arc::default()).collect()
        } else {
            let mut slots = self.slots.lock();
            let take = |place| {
                let slot = slots.entry(place).or_default().clone();
                slot.used.store(now, Ordering::Relaxed);
                slot
            };
            let taken: Vec<_> = places.map(take).collect();
            if slots.len() > MAX_SLOTS {
                let mut ages: Vec<u64> = slots.values().map(|slot| slot.used.load(Ordering::Relaxed)).collect();
                let (_, limit, _) = ages.select_nth_unstable(MAX_SLOTS / 4);
                let limit = *limit;
                slots.retain(|_, slot| slot.used.load(Ordering::Relaxed) > limit);
            }
            taken
        };
        Window { world: &self.world, x, z, slots, now }
    }

    /// Reads a finished chunk.
    fn finished<T>(&self, x: i32, z: i32, mut read: impl FnMut(&Proto) -> T) -> T {
        *self.last.lock() = Instant::now();
        let window = self.window(x, z, false);
        let result = window.finish(&mut read).or_else(|| self.window(x, z, true).finish(&mut read));
        self.forget_around(x, z);
        self.pack_idle();
        result.expect("a private window is always complete")
    }

    /// Discards chunks whose neighbors are all finished.
    fn forget_around(&self, x: i32, z: i32) {
        let mut slots = self.slots.lock();
        let delivered = |slots: &FxHashMap<(i32, i32), Arc<Slot>>, place: &(i32, i32)| {
            slots.get(place).is_none_or(|slot| slot.land.try_lock().is_some_and(|land| land.delivered))
        };
        for (x, z) in Window::around(x, z) {
            if slots.contains_key(&(x, z)) && Window::around(x, z).iter().all(|place| delivered(&slots, place)) {
                slots.remove(&(x, z));
            }
        }
    }

    /// Packs chunks that wait for neighbors far away from the current work.
    fn pack_idle(&self) {
        let now = self.clock.load(Ordering::Relaxed);
        if !now.is_multiple_of(SWEEP) {
            return;
        }
        let idle = |slot: &&Arc<Slot>| slot.worked.load(Ordering::Relaxed) + self.idle < now;
        let idle: Vec<Arc<Slot>> = self.slots.lock().values().filter(idle).cloned().collect();
        for slot in idle {
            if let Some(proto) = slot.land.try_lock().as_mut().and_then(|land| land.proto.as_mut()) {
                proto.pack();
            }
        }
    }

    /// Frees the cache when nothing has had to be generated for a while.
    pub fn rest(&self) {
        if self.last.lock().elapsed() > Duration::from_secs(3) {
            let slots = std::mem::take(&mut *self.slots.lock());
            drop(slots);
            self.world.forget_contexts();
        }
    }

    pub fn chunk(&self, pos: ChunkPos) -> Chunk {
        self.finished(pos.x, pos.z, |proto| self.convert(pos, proto))
    }

    fn convert(&self, pos: ChunkPos, proto: &Proto) -> Chunk {
        let data = self.world.tables.data;
        let sections: [Arc<Section>; SECTIONS] = std::array::from_fn(|section| {
            let mut states = [0; VOLUME];
            for (column, blocks) in proto.blocks.as_chunks::<{ HEIGHT as usize }>().0.iter().enumerate() {
                for (y, state) in blocks[section * 16..][..16].iter().enumerate() {
                    states[y << 8 | column] = *state;
                }
            }
            let biome = |i: usize| {
                let [x, y, z] = [i & 3, section * 4 + (i >> 4), i >> 2 & 3].map(|v| v as i32);
                proto.biomes[super::climate::cell(x, y, z)]
            };
            Arc::new(Section::from_states(data, &states, BiomeStorage::from_array(std::array::from_fn(biome))))
        });
        let mut chunk = Chunk::new(pos, sections).within(self.world.tables.dim);
        chunk.rebuild_heights(data);
        let place = |index: u32| {
            let (column, y) = (index as i32 / HEIGHT, index as i32 % HEIGHT + MIN_Y);
            BlockPos::new(pos.x * 16 + (column & 15), y, pos.z * 16 + (column >> 4))
        };
        for (index, content) in &proto.entities {
            let p = place(*index);
            let name = data.block(proto.blocks[*index as usize]).short_name();
            let entity = match (content.string("LootTable"), container_size(name)) {
                (Some(table), Some(size)) => {
                    let seed = content.int("LootTableSeed").unwrap_or(0);
                    let biome = proto.biomes[super::climate::cell(p.x >> 2 & 3, (p.y - MIN_Y) >> 2, p.z >> 2 & 3)];
                    let biome = data.registry_name("minecraft:worldgen/biome", i32::from(biome)).unwrap_or_default();
                    BlockEntity::Container(fill_container(data, table, seed, size, biome))
                }
                _ => BlockEntity::from_nbt(name, content.clone()),
            };
            chunk.block_entities.insert(Chunk::entity_key(p), entity);
        }
        // Only coordinates in a row: a compound per tick would outweigh the blocks.
        let ticks = |places: &[u32]| {
            let coordinates = |index: &u32| {
                let p = place(*index);
                [p.x, p.y, p.z]
            };
            Nbt::IntArray(places.iter().flat_map(coordinates).collect())
        };
        let mut extra = Compound::new();
        for (key, places) in [("fluid_ticks", &proto.flows), ("block_ticks", &proto.wakes)] {
            if !places.is_empty() {
                extra.put(key, ticks(places));
            }
        }
        if !proto.guests.is_empty() {
            let guest = |guest: &Guest| guest.content.clone().with("Pos", guest.pos.map(Nbt::Double).to_vec()).into();
            extra.put(LOOSE, proto.guests.iter().map(guest).collect::<Vec<Nbt>>());
        }
        let zones = self.world.structures.as_ref().map(|known| known.zones(&self.world, pos.x, pos.z));
        if let Some(zones) = zones.filter(|zones| !zones.is_empty()) {
            let zone = |Zone { structure, bounds: Bounds { min, max } }: Zone| {
                let corners = Nbt::IntArray(vec![min.x, min.y, min.z, max.x, max.y, max.z]);
                Compound::new().with("id", structure).with("box", corners).into()
            };
            extra.put(ZONES, zones.into_iter().map(zone).collect::<Vec<Nbt>>());
        }
        chunk.extra = (!extra.0.is_empty()).then(|| Arc::new(extra));
        chunk
    }

    /// Spawn point: the first dry place in the chunks around the origin of the world.
    pub fn find_spawn(&self) -> BlockPos {
        let (cx, cz) = self.world.origin();
        let (mut x, mut z, mut dx, mut dz) = (0i32, 0i32, 0, -1);
        for _ in 0..121 {
            if let Some(p) = self.finished(cx + x, cz + z, |proto| self.dry_place(proto)) {
                return p;
            }
            if x == z || x < 0 && x == -z || x > 0 && x == 1 - z {
                (dx, dz) = (-dz, dx);
            }
            (x, z) = (x + dx, z + dz);
        }
        let y = self.finished(cx, cz, |proto| proto.height(SURFACE, 8, 8));
        BlockPos::new(cx * 16 + 8, y, cz * 16 + 8)
    }

    fn dry_place(&self, proto: &Proto) -> Option<BlockPos> {
        let tables = &self.world.tables;
        let columns = (0..16).flat_map(|x| (0..16).map(move |z| (x, z)));
        columns.into_iter().find_map(|(x, z)| {
            let [top, surface, floor] = [MOTION, SURFACE, FLOOR].map(|map| proto.height(map, x, z));
            if top <= MIN_Y || surface <= top && surface > floor {
                return None;
            }
            for y in (MIN_Y..=top.min(MIN_Y + HEIGHT - 1)).rev() {
                let state = proto.get(x, y, z);
                if tables.data.fluid[usize::from(state)] != 0 {
                    return None;
                }
                if tables.full_face(state, UP) {
                    return Some(BlockPos::new(proto.x * 16 + x, y + 1, proto.z * 16 + z));
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dim::Dim;

    /// Between two rows, the unfinished neighbors are packed. That must not leave any traces.
    #[test]
    fn packing_changes_nothing() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        if !path.exists() {
            return eprintln!("skipped: {} is missing", path.display());
        }
        let data = rc_data::init(&path).unwrap();
        let row = |dim, idle| {
            let mut field = Field::new(World::new(data, dim, 7, true).unwrap());
            field.idle = idle;
            let chunks: Vec<Chunk> = (0..4 * 22).map(|i| field.chunk(ChunkPos::new(i % 22, i / 22))).collect();
            let packed = field.slots.lock().values().any(|slot| {
                let land = slot.land.lock();
                land.proto.as_ref().is_some_and(|proto| proto.blocks.is_empty())
            });
            (chunks, packed)
        };
        std::thread::scope(|scope| {
            for dim in [Dim::Overworld, Dim::Nether] {
                scope.spawn(move || {
                    let ((small, packed), (large, whole)) = (row(dim, IDLE), row(dim, 1 << 40));
                    assert!(packed && !whole);
                    for (a, b) in small.iter().zip(&large) {
                        for (a, b) in a.sections.iter().zip(&b.sections) {
                            assert!((0..VOLUME).all(|cell| a.blocks.get(cell) == b.blocks.get(cell)));
                        }
                        assert_eq!(format!("{:?}", a.extra), format!("{:?}", b.extra));
                        assert_eq!(a.block_entities.len(), b.block_entities.len());
                    }
                });
            }
        });
    }
}
