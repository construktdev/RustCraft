//! Moving items without hands: what hoppers, droppers and crafters put into containers and take out of them.

use rc_protocol::{BlockPos, Nbt};
use rc_world::ItemStack;
use rc_world::chunk::{BlockEntity, ChunkPos, Crafter};

use crate::blocks::{opposite, step};
use crate::entity::Kind;
use crate::motion::Aabb;
use crate::redstone::Part;
use crate::server::Server;
use crate::world::{TickKind, World};

/// Ticks between two moves of a hopper
const PAUSE: u64 = 8;

/// Something items can be put into
#[derive(Clone, Debug)]
pub enum Vessel {
    /// Ordinary container, two blocks for a double chest
    Blocks(Vec<BlockPos>),
    Composter(BlockPos),
    Jukebox(BlockPos),
    Pot(BlockPos),
    /// Entity with luggage: carts and boats with chests
    Cart(usize),
}

/// May the crafter take one more item in this slot? It fills evenly, the emptiest slot first.
fn spreads(crafter: &Crafter, slot: usize, item: &ItemStack) -> bool {
    let count = crafter.items[slot].count;
    crafter.locked >> slot & 1 == 0
        && !(slot + 1..9).any(|other| {
            let there = &crafter.items[other];
            let open = crafter.locked >> other & 1 == 0;
            count > 0 && open && (there.is_empty() || there.count < count && there.matches(item))
        })
}

impl World {
    fn vessel(&self, pos: BlockPos) -> Option<Vessel> {
        let state = self.block(pos);
        let name = self.data.block(state).short_name();
        match name {
            "composter" => return Some(Vessel::Composter(pos)),
            "jukebox" => return Some(Vessel::Jukebox(pos)),
            "decorated_pot" => return Some(Vessel::Pot(pos)),
            "ender_chest" | "campfire" | "soul_campfire" => return None,
            _ => {}
        }
        if self.entity(pos)?.slots().is_empty() {
            return None;
        }
        // The right half of a double chest contains the upper rows.
        let right = self.data.prop(state, "type") == Some("right");
        Some(Vessel::Blocks(match self.chest_partner(pos) {
            Some(other) if right => vec![pos, other],
            Some(other) => vec![other, pos],
            None => vec![pos],
        }))
    }

    fn single(&self, pos: BlockPos, key: &str) -> ItemStack {
        match self.entity(pos) {
            Some(BlockEntity::Other(tag)) => tag.compound(key).map(ItemStack::from_nbt).unwrap_or_default(),
            _ => ItemStack::EMPTY,
        }
    }

    fn set_single(&mut self, pos: BlockPos, key: &str, item: &ItemStack) {
        if let Some(BlockEntity::Other(tag)) = self.entity_mut(pos) {
            tag.0.retain(|(name, _)| name != key);
            if !item.is_empty() {
                tag.put(key, Nbt::Compound(item.to_nbt()));
            }
        }
        self.measure(pos);
    }
}

impl Server {
    /// Entities touching this area, with the chunk they are in
    pub fn bodies_near(&self, area: Aabb) -> Vec<(ChunkPos, usize)> {
        let low = ChunkPos::at(area.min[0] - 1.0, area.min[2] - 1.0);
        let high = ChunkPos::at(area.max[0] + 1.0, area.max[2] + 1.0);
        let cells = (low.z..=high.z).flat_map(|z| (low.x..=high.x).map(move |x| ChunkPos::new(x, z)));
        let all = cells.flat_map(|cell| self.tracker.entities(cell).iter().map(move |index| (cell, *index)));
        all.filter(|(_, index)| self.entities.get(*index).is_some_and(|e| e.body().touches(&area))).collect()
    }

    /// Container in this cell, or a cart or boat with luggage standing there
    pub fn vessel_at(&mut self, pos: BlockPos) -> Option<Vessel> {
        if let Some(vessel) = self.world.vessel(pos) {
            return Some(vessel);
        }
        let corner = [pos.x, pos.y, pos.z].map(f64::from);
        let area = Aabb { min: corner, max: corner.map(|v| v + 1.0) };
        let carts: Vec<usize> = self.props_near(area).filter(|index| self.luggage_of(*index).is_some()).collect();
        if carts.is_empty() {
            return None;
        }
        let index = carts[self.rng.below(carts.len() as u32) as usize];
        if let Some(mut entity) = self.entities.take(index) {
            self.unpack(&mut entity);
            self.entities.put(index, entity);
        }
        Some(Vessel::Cart(index))
    }

    fn luggage_of(&self, index: usize) -> Option<&Vec<ItemStack>> {
        let Kind::Prop(prop) = &self.entities.get(index)?.kind else { return None };
        prop.hull().map(|cart| &cart.items).filter(|items| !items.is_empty())
    }

    fn slot_count(&self, vessel: &Vessel) -> usize {
        match vessel {
            Vessel::Blocks(blocks) => {
                blocks.iter().map(|pos| self.world.entity(*pos).map_or(0, |e| e.slots().len())).sum()
            }
            Vessel::Cart(index) => self.luggage_of(*index).map_or(0, Vec::len),
            _ => 1,
        }
    }

    fn slot(&self, vessel: &Vessel, slot: usize) -> ItemStack {
        match vessel {
            Vessel::Blocks(blocks) => {
                let mut all = blocks.iter().filter_map(|pos| self.world.entity(*pos)).flat_map(BlockEntity::slots);
                all.nth(slot).cloned().unwrap_or_default()
            }
            Vessel::Cart(index) => self.luggage_of(*index).and_then(|i| i.get(slot)).cloned().unwrap_or_default(),
            Vessel::Jukebox(pos) => self.world.single(*pos, "RecordItem"),
            Vessel::Pot(pos) => self.world.single(*pos, "item"),
            Vessel::Composter(pos) => {
                let ripe = self.world.number(self.world.block(*pos), "level") == 8;
                let id = self.data.item_id("bone_meal").filter(|_| ripe);
                id.map_or(ItemStack::EMPTY, |id| ItemStack::new(id, 1))
            }
        }
    }

    fn set_slot(&mut self, vessel: &Vessel, slot: usize, item: ItemStack) {
        match vessel {
            Vessel::Blocks(blocks) => {
                let mut slot = slot;
                for pos in blocks {
                    let size = self.world.entity(*pos).map_or(0, |e| e.slots().len());
                    if slot >= size {
                        slot -= size;
                        continue;
                    }
                    if let Some(entity) = self.world.entity_mut(*pos) {
                        if let BlockEntity::Furnace(furnace) = entity
                            && slot == 0
                            && !furnace.items[0].matches(&item)
                        {
                            furnace.progress = 0;
                        }
                        entity.slots_mut()[slot] = item;
                    }
                    self.stocked(*pos, slot);
                    return;
                }
            }
            Vessel::Cart(index) => {
                let Some(entity) = self.entities.get_mut(*index) else { return };
                let cell = entity.cell;
                if let Kind::Prop(prop) = &mut entity.kind
                    && let Some(place) = prop.hull_mut().and_then(|cart| cart.items.get_mut(slot))
                {
                    *place = item;
                }
                self.world.touch(cell);
            }
            Vessel::Jukebox(pos) => self.load_jukebox(*pos, item),
            Vessel::Pot(pos) => self.world.set_single(*pos, "item", &item),
            Vessel::Composter(pos) => {
                if item.is_empty() {
                    self.empty_composter(*pos, false);
                }
            }
        }
    }

    /// Follow-up work after the content of a block changed
    pub fn stocked(&mut self, pos: BlockPos, slot: usize) {
        match self.world.entity(pos) {
            Some(BlockEntity::Furnace(_)) => _ = self.furnaces.insert(pos),
            Some(BlockEntity::Brewing(_)) => _ = self.stands.insert(pos),
            Some(BlockEntity::Shelf(_)) => self.world.touch_entity(pos),
            Some(BlockEntity::Books(_)) => {
                if let Some(BlockEntity::Books(books)) = self.world.entity_mut(pos) {
                    books.last = slot as i32;
                    let filled: [bool; 6] = std::array::from_fn(|i| !books.items[i].is_empty());
                    let state = self.world.block(pos);
                    let next = (0..6)
                        .fold(state, |state, i| self.world.flagged(state, &format!("slot_{i}_occupied"), filled[i]));
                    self.world.set(pos, next);
                }
            }
            _ => {}
        }
        self.world.measure(pos);
    }

    /// May this item go into the slot from this side? `side` is the face of the container it enters through.
    fn admits(&self, vessel: &Vessel, slot: usize, side: usize, item: &ItemStack) -> bool {
        let data = self.data;
        let kind = data.item(item.id);
        let name = kind.short_name();
        match vessel {
            Vessel::Cart(_) => true,
            Vessel::Jukebox(_) => kind.song.is_some() && self.slot(vessel, 0).is_empty(),
            Vessel::Pot(_) => true,
            Vessel::Composter(pos) => {
                side == 1 && kind.compost > 0.0 && self.world.number(self.world.block(*pos), "level") < 7
            }
            Vessel::Blocks(blocks) => match self.world.entity(blocks[0]) {
                Some(BlockEntity::Furnace(furnace)) => match side {
                    1 => slot == 0,
                    0 => false,
                    _ => {
                        let bucket = name == "bucket" && furnace.items[1].id != item.id;
                        slot == 1 && (self.recipes.fuel(item.id) > 0 || bucket)
                    }
                },
                Some(BlockEntity::Brewing(stand)) => match side {
                    1 => slot == 3 && crate::benches::accepts(data, crate::inventory::Kind::Brewing, 3, item),
                    0 => false,
                    _ if slot < 3 => {
                        stand.items[slot].is_empty()
                            && crate::benches::accepts(data, crate::inventory::Kind::Brewing, slot, item)
                    }
                    _ => slot == 4 && kind.brew_fuel > 0,
                },
                Some(BlockEntity::Crafter(crafter)) => spreads(crafter, slot, item),
                Some(BlockEntity::Books(books)) => {
                    let book = data.tag("minecraft:item", "minecraft:bookshelf_books").contains(&item.id);
                    book && books.items[slot].is_empty()
                }
                Some(BlockEntity::Shelf(shelf)) => shelf.items[slot].is_empty(),
                _ => {
                    let nested = data.block(self.world.block(blocks[0])).short_name().ends_with("shulker_box");
                    !(nested && name.ends_with("shulker_box"))
                }
            },
        }
    }

    /// May a hopper below take this item out?
    fn releases(&self, vessel: &Vessel, slot: usize, item: &ItemStack) -> bool {
        let name = self.data.item(item.id).short_name();
        match vessel {
            Vessel::Blocks(blocks) => match self.world.entity(blocks[0]) {
                Some(BlockEntity::Furnace(_)) => slot == 2 || slot == 1 && matches!(name, "bucket" | "water_bucket"),
                Some(BlockEntity::Brewing(_)) => slot < 3 || slot == 3 && name == "glass_bottle",
                _ => true,
            },
            Vessel::Jukebox(pos) => !self.world.songs.contains_key(pos),
            _ => true,
        }
    }

    /// Puts as much as fits into a container and returns the rest.
    pub fn insert(&mut self, vessel: &Vessel, side: usize, mut item: ItemStack) -> ItemStack {
        for slot in 0..self.slot_count(vessel) {
            if item.is_empty() {
                break;
            }
            if !self.admits(vessel, slot, side, &item) {
                continue;
            }
            if let Vessel::Composter(pos) = vessel {
                let one = item.split(1);
                self.compost(*pos, &one);
                break;
            }
            let mut there = self.slot(vessel, slot);
            if !there.is_empty() && !there.matches(&item) {
                continue;
            }
            let single = matches!(vessel, Vessel::Jukebox(_))
                || matches!(vessel, Vessel::Blocks(blocks) if match self.world.entity(blocks[0]) {
                    Some(BlockEntity::Books(_)) => true,
                    Some(BlockEntity::Brewing(_)) => slot < 3,
                    _ => false,
                });
            let limit = if single { 1 } else { item.max_stack() };
            let room = (limit - there.count).clamp(0, item.count);
            if room > 0 {
                let moved = item.split(room);
                if there.is_empty() {
                    there = moved;
                } else {
                    there.count += room;
                }
                self.set_slot(vessel, slot, there);
            }
        }
        item
    }

    /// One item more on the compost. At the very top it matures.
    pub fn compost(&mut self, pos: BlockPos, item: &ItemStack) -> bool {
        let state = self.world.block(pos);
        let level = self.world.number(state, "level");
        let raised = level == 0 || self.rng.f32() < self.data.item(item.id).compost;
        if raised {
            self.world.place(pos, self.world.numbered(state, "level", level + 1));
            if level == 6 {
                self.world.schedule(pos, 20, TickKind::Block);
            }
        }
        self.tracker.emit(ChunkPos::of(pos), &crate::packets::level_event(1500, pos, i32::from(raised)));
        raised
    }

    pub fn empty_composter(&mut self, pos: BlockPos, eject: bool) {
        let state = self.world.block(pos);
        self.world.place(pos, self.world.numbered(state, "level", 0));
        if eject {
            self.drop_at(step(pos, 1), ItemStack::new(self.data.item_id("bone_meal").unwrap_or(0), 1));
        }
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        self.sound("block.composter.empty", crate::packets::sound::BLOCKS, center, 1.0, 1.0);
    }

    /// Moves a single item from one container into another. `false` if nothing fits.
    fn pass_on(&mut self, from: &Vessel, to: &Vessel, side: usize, below: bool) -> bool {
        for slot in 0..self.slot_count(from) {
            let mut item = self.slot(from, slot);
            if item.is_empty() || below && !self.releases(from, slot, &item) {
                continue;
            }
            let one = item.split(1);
            if self.insert(to, side, one).is_empty() {
                self.set_slot(from, slot, item);
                return true;
            }
        }
        false
    }

    fn drained(&self, vessel: &Vessel) -> bool {
        (0..self.slot_count(vessel)).all(|slot| self.slot(vessel, slot).is_empty())
    }

    /// Takes something out of the container above or picks up what lies there.
    pub fn suck(&mut self, own: &Vessel, above: BlockPos, area: Aabb) -> bool {
        if let Some(from) = self.vessel_at(above) {
            return self.pass_on(&from, own, 1, true);
        }
        // Nothing falls through a solid block, only beehives and the like leave a gap.
        let state = self.world.block(above);
        let gap = self.data.block_set("does_not_block_hoppers").contains(self.data.block_of[usize::from(state)]);
        if self.data.is_full_cube(state) && !gap {
            return false;
        }
        for (cell, index) in self.bodies_near(area) {
            let Some(Kind::Item { stack, .. }) = self.entities.get(index).map(|e| &e.kind) else { continue };
            let stack = stack.clone();
            let before = stack.count;
            let rest = self.insert(own, 1, stack);
            if rest.count == before {
                continue;
            }
            self.world.touch(cell);
            if rest.is_empty() {
                self.remove_entity(index);
            } else if let Some(entity) = self.entities.get_mut(index) {
                if let Kind::Item { stack, .. } = &mut entity.kind {
                    *stack = rest;
                }
                let meta = entity.metadata();
                self.tracker.emit(cell, &meta);
            }
            return true;
        }
        false
    }

    pub fn tick_hoppers(&mut self) {
        let tick = self.world.tick;
        for index in std::mem::take(&mut self.hungry) {
            if self.luggage_of(index).is_some() {
                self.fill_cart(index);
            }
        }
        let due = self.world.hoppers.iter().filter(|(_, ready)| **ready <= tick).map(|(pos, _)| *pos);
        let mut due: Vec<BlockPos> = due.collect();
        due.sort_unstable_by_key(|pos| (pos.y, pos.z, pos.x));
        for pos in due {
            let Some(state) = self.world.get(pos).filter(|state| self.world.part(*state) == Part::Hopper) else {
                self.world.hoppers.remove(&pos);
                continue;
            };
            if !self.world.is_simulated(ChunkPos::of(pos)) || !self.world.flag(state, "enabled") {
                continue;
            }
            // It may have been filled by another one just now.
            if self.world.hoppers.get(&pos).is_some_and(|ready| *ready > tick) {
                continue;
            }
            let own = Vessel::Blocks(vec![pos]);
            let mut moved = false;
            if !self.drained(&own) {
                let facing = self.world.facing(state);
                let target = step(pos, facing);
                if let Some(to) = self.vessel_at(target) {
                    let empty = self.drained(&to);
                    moved = self.pass_on(&own, &to, opposite(facing), false);
                    if moved && empty && self.world.part_at(target) == Part::Hopper {
                        self.world.hoppers.insert(target, tick + PAUSE - 1);
                    }
                }
            }
            let full = (0..5).all(|slot| {
                let item = self.slot(&own, slot);
                !item.is_empty() && item.count >= item.max_stack()
            });
            if !full {
                let [x, y, z] = [pos.x, pos.y, pos.z].map(f64::from);
                // The funnel and the whole block above it
                let area = Aabb { min: [x, y + 0.6875, z], max: [x + 1.0, y + 2.0, z + 1.0] };
                moved |= self.suck(&own, step(pos, 1), area);
            }
            if moved {
                self.world.hoppers.insert(pos, tick + PAUSE);
            }
        }
    }

    /// The hopper of a minecart takes something in on every tick.
    pub fn fill_cart(&mut self, index: usize) {
        let Some(entity) = self.entities.get(index) else { return };
        let (body, [x, y, z]) = (entity.body(), entity.pos);
        let above = BlockPos::new(x.floor() as i32, (y + 1.5).floor() as i32, z.floor() as i32);
        self.suck(&Vessel::Cart(index), above, body.grown([0.25, 0.0, 0.25]));
    }

    /// The disc in a jukebox changes: a new one starts to play.
    pub fn load_jukebox(&mut self, pos: BlockPos, disc: ItemStack) {
        let state = self.world.block(pos);
        self.world.set_single(pos, "RecordItem", &disc);
        self.world.set(pos, self.world.flagged(state, "has_record", !disc.is_empty()));
        if self.world.songs.remove(&pos).is_some() {
            self.tracker.emit(ChunkPos::of(pos), &crate::packets::level_event(1011, pos, 0));
        }
        if let Some(id) = self.data.items.get(disc.id as usize).filter(|_| !disc.is_empty()).and_then(|i| i.song) {
            let seconds = self.data.songs.get(id as usize).map_or(0.0, |song| song.seconds);
            self.world.songs.insert(pos, self.world.tick + (seconds * 20.0).ceil() as u64 + 20);
            self.tracker.emit(ChunkPos::of(pos), &crate::packets::level_event(1010, pos, id));
        }
        self.world.poke_around(pos);
    }

    /// Ends songs that are over.
    pub fn tick_jukeboxes(&mut self) {
        let tick = self.world.tick;
        let over: Vec<BlockPos> = self.world.songs.iter().filter(|(_, end)| **end <= tick).map(|(p, _)| *p).collect();
        for pos in over {
            self.world.songs.remove(&pos);
            self.tracker.emit(ChunkPos::of(pos), &crate::packets::level_event(1011, pos, 0));
            self.world.poke_around(pos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crafters_fill_evenly() {
        let one = ItemStack::new(1, 1);
        let mut crafter = Crafter { locked: 0b10, ..Crafter::default() };
        assert!(spreads(&crafter, 0, &one) && !spreads(&crafter, 1, &one));
        crafter.items[0] = one.clone();
        assert!(!spreads(&crafter, 0, &one) && spreads(&crafter, 2, &one));
        crafter.locked = 0b1_1111_1110;
        assert!(spreads(&crafter, 0, &one));
    }
}
