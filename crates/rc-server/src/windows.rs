//! Open windows: chests, crafting tables and furnaces between the world and the player.

use rc_data::state_flags;
use rc_protocol::{BlockPos, Text};
use rc_world::chunk::{BlockEntity, Furnace};
use rc_world::{ChunkPos, ItemStack};

use crate::benches::{Bench, Work};
use crate::blocks::{Usage, step};
use crate::entity::Kind as Holder;
use crate::inbound::Click;
use crate::inventory::{ARMOR, Board, Gear, Kind, MAIN, OFFHAND, SLOTS, Window};
use crate::packets::{self, sound};
use crate::player::{GameMode, Player};
use crate::props::{Load, Prop};
use crate::recipes::furnace_kind;
use crate::server::Server;
use crate::stats::{Criterion, Deed};
use crate::vibrations::frequency;
use crate::world::{Pid, World};

/// Stands for "the client may be showing something else here" and equals no stack.
const UNKNOWN: ItemStack = ItemStack { id: -1, count: 0, components: None };

/// Content of a container or furnace at this place.
fn stored(world: &World, pos: BlockPos) -> Option<&[ItemStack]> {
    match world.entity(pos)? {
        BlockEntity::Container(items) if !items.is_empty() => Some(items),
        BlockEntity::Parcel(parcel) if !parcel.items.is_empty() => Some(&parcel.items),
        BlockEntity::Furnace(furnace) => Some(&furnace.items),
        BlockEntity::Brewing(stand) => Some(&stand.items),
        BlockEntity::Crafter(crafter) => Some(&crafter.items),
        _ => None,
    }
}

impl Server {
    fn window_kind(&self, pid: Pid) -> Kind {
        self.players[pid].window.as_ref().map_or(Kind::Own, |w| w.kind)
    }

    /// Content of the open window in the client's numbering, followed by the off hand. `None` if
    /// the associated block has disappeared.
    fn window_slots(&self, pid: Pid) -> Option<Vec<ItemStack>> {
        let player = &self.players[pid];
        let Some(window) = &player.window else { return Some(player.items.to_vec()) };
        let size = window.kind.size();
        let mut slots = Vec::with_capacity(size + 37);
        match window.kind {
            kind if kind.loose() => slots.extend_from_slice(&window.grid),
            Kind::Lectern => slots.push(self.lectern_book(window.source.0)?),
            _ if let Some(host) = window.host => slots.extend(self.luggage(host)?),
            _ if window.blocks.is_empty() => slots.extend_from_slice(&player.ender),
            _ => {
                for pos in &window.blocks {
                    slots.extend_from_slice(stored(&self.world, *pos)?);
                }
            }
        }
        if slots.len() != size {
            return None;
        }
        slots.extend_from_slice(&player.items[MAIN..=OFFHAND]);
        Some(slots)
    }

    /// Writes what changed back to its origin.
    fn store_slots(&mut self, pid: Pid, before: &[ItemStack], after: Vec<ItemStack>) {
        let player = &mut self.players[pid];
        let changed = before.iter().zip(after).enumerate().filter(|(_, (old, new))| *old != new);
        let Some(window) = &mut player.window else {
            for (slot, (_, new)) in changed {
                player.items[slot] = new;
            }
            return;
        };
        let size = window.kind.size();
        let mut stowed = Vec::new();
        for (slot, (_, new)) in changed {
            if slot >= size {
                player.items[MAIN + slot - size] = new;
            } else if window.kind.loose() {
                window.grid[slot] = new;
            } else if let Some(host) = window.host {
                stowed.push((host, slot, new));
            } else if window.blocks.is_empty() {
                player.ender[slot] = new;
            } else {
                let each = size / window.blocks.len();
                let pos = window.blocks[slot / each];
                match self.world.entity_mut(pos) {
                    Some(BlockEntity::Container(items)) if items.len() == each => items[slot % each] = new,
                    Some(BlockEntity::Parcel(parcel)) => parcel.items[slot] = new,
                    Some(BlockEntity::Furnace(furnace)) => {
                        // A different raw material starts over.
                        if slot == 0 && !furnace.items[0].matches(&new) {
                            furnace.progress = 0;
                        }
                        furnace.items[slot] = new;
                        self.furnaces.insert(pos);
                    }
                    Some(BlockEntity::Brewing(stand)) => {
                        stand.items[slot] = new;
                        self.stands.insert(pos);
                    }
                    Some(BlockEntity::Crafter(crafter)) => crafter.items[slot] = new,
                    _ => {}
                }
            }
        }
        for (host, slot, item) in stowed {
            self.stow(host, slot, item);
        }
    }

    pub fn click(&mut self, pid: Pid, click: &Click) {
        let player = &mut self.players[pid];
        if click.window != player.window.as_ref().map_or(0, |w| w.id) {
            return;
        }
        if player.window.as_ref().is_some_and(|w| w.kind == Kind::Lectern) {
            self.resend_window(pid);
            return;
        }
        if player.mode == GameMode::Spectator || click.state != player.state {
            // The client did not know the state its click would act on.
            self.resend_window(pid);
            if click.mode != 5 && self.players[pid].mode != GameMode::Spectator {
                self.apply_click(pid, click);
            }
            return;
        }
        self.apply_click(pid, click);
        let player = &mut self.players[pid];
        // What the client predicted is checked by the synchronization at the end of the tick.
        let shown = player.window.as_mut().map_or(&mut player.shown, |w| &mut w.shown);
        for slot in &click.changed {
            if let Some(slot) = shown.get_mut(*slot as usize) {
                *slot = UNKNOWN;
            }
        }
        player.shown_cursor = UNKNOWN;
    }

    fn apply_click(&mut self, pid: Pid, click: &Click) {
        let Some(before) = self.window_slots(pid) else {
            self.close_window(pid, true);
            return;
        };
        let kind = self.window_kind(pid);
        let deal = self.deal(pid);
        let mut bench = self.bench(pid);
        if matches!(kind, Kind::Own | Kind::Crafting | Kind::Cartography) {
            let maps = before.iter().chain([&self.players[pid].cursor]).filter_map(ItemStack::map);
            let mut maps: Vec<i32> = maps.collect();
            maps.sort_unstable();
            maps.dedup();
            let tick = self.world.tick;
            let sheet = |id: i32| self.maps.sheet(id, tick).map(|(scale, locked)| (id, scale, locked));
            bench.sheets = maps.into_iter().filter_map(sheet).collect();
        }
        let source = self.players[pid].window.as_ref().map(|w| w.source.0);
        if let Some(BlockEntity::Crafter(crafter)) = source.and_then(|pos| self.world.entity(pos)) {
            bench.closed = crafter.locked;
        }
        let player = &mut self.players[pid];
        let mut drag = std::mem::take(&mut player.drag);
        let mut board = Board {
            data: self.data,
            recipes: &self.recipes,
            kind,
            slots: before.clone(),
            cursor: std::mem::take(&mut player.cursor),
            creative: player.mode == GameMode::Creative,
            dropped: Vec::new(),
            smelted: 0,
            crafted: (0, 0),
            deal,
            bench,
            work: Work::default(),
        };
        board.click(click.slot, click.button, click.mode, &mut drag);
        let Board { slots, cursor, dropped, smelted, crafted, deal, bench, work, .. } = board;
        (player.cursor, player.drag) = (cursor, drag);
        if let Some(window) = &mut player.window {
            window.bench = bench;
            window.bench.sheets = Vec::new();
        }
        let output = before.get(2).map_or(0, |item| item.id);
        self.store_slots(pid, &before, slots);
        self.finish_maps(pid);
        for mut item in dropped {
            self.finish_map(&mut item);
            self.throw(pid, item);
        }
        self.count(pid, Criterion::Deed(Deed::Crafted, crafted.0), crafted.1);
        for index in deal.made {
            self.conclude(pid, index);
            self.count(pid, Criterion::Custom("traded_with_villager"), 1);
        }
        if let Some(pos) = source.filter(|_| work.done > 0) {
            self.worked(pid, kind, pos, &work);
        }
        if let Kind::Furnace(kind) = kind
            && smelted > 0
        {
            self.count(pid, Criterion::Deed(Deed::Crafted, output), smelted);
            let experience = self.recipes.experience(kind, output) * smelted as f32;
            // Draw lots for the fraction, so that single pieces are right on average too.
            let extra = self.rng.f32() < experience.fract();
            self.give_experience(pid, experience as i32 + i32::from(extra));
        }
    }

    /// Maps that just came from a workplace. The result cell still keeps its preview.
    fn finish_maps(&mut self, pid: Pid) {
        for slot in 0..SLOTS {
            let player = &mut self.players[pid];
            let place = if slot == 0 { &mut player.cursor } else { &mut player.items[slot] };
            if place.map_change().is_some() {
                let mut item = std::mem::take(place);
                self.finish_map(&mut item);
                let player = &mut self.players[pid];
                *if slot == 0 { &mut player.cursor } else { &mut player.items[slot] } = item;
            }
        }
    }

    /// The player chose an offer in the list of a merchant.
    pub fn select_trade(&mut self, pid: Pid, index: i32) {
        let (Ok(index), Kind::Trade) = (usize::try_from(index), self.window_kind(pid)) else { return };
        let Some(before) = self.window_slots(pid) else { return };
        let mut board = Board {
            data: self.data,
            recipes: &self.recipes,
            kind: Kind::Trade,
            slots: before.clone(),
            cursor: ItemStack::EMPTY,
            creative: false,
            dropped: Vec::new(),
            smelted: 0,
            crafted: (0, 0),
            deal: self.deal(pid),
            bench: Bench::new(),
            work: Work::default(),
        };
        board.select(index);
        let slots = board.slots;
        self.store_slots(pid, &before, slots);
        if let Some(window) = &mut self.players[pid].window {
            window.choice = index;
        }
    }

    /// State of the workplace in the open window
    fn bench(&self, pid: Pid) -> Bench {
        let player = &self.players[pid];
        let mut bench = player.window.as_ref().map_or_else(Bench::new, |w| w.bench.clone());
        bench.levels = player.xp_level;
        bench
    }

    /// Changes a setting of the open workplace and works out the result anew.
    pub fn rework(&mut self, pid: Pid, change: impl FnOnce(&mut Bench, Kind)) {
        let Some(before) = self.window_slots(pid) else { return };
        let kind = self.window_kind(pid);
        let mut bench = self.bench(pid);
        change(&mut bench, kind);
        let mut board = Board {
            data: self.data,
            recipes: &self.recipes,
            kind,
            slots: before.clone(),
            cursor: ItemStack::EMPTY,
            creative: self.players[pid].mode == GameMode::Creative,
            dropped: Vec::new(),
            smelted: 0,
            crafted: (0, 0),
            deal: Default::default(),
            bench,
            work: Work::default(),
        };
        board.refresh();
        let Board { slots, bench, .. } = board;
        self.store_slots(pid, &before, slots);
        if let Some(window) = &mut self.players[pid].window {
            window.bench = bench;
        }
    }

    pub fn creative_slot(&mut self, pid: Pid, slot: i16, item: ItemStack) {
        if self.players[pid].mode != GameMode::Creative {
            self.resend_window(pid);
            return;
        }
        if slot < 0 {
            self.throw(pid, item);
            return;
        }
        let slot = slot as usize;
        if !(1..SLOTS).contains(&slot) {
            return;
        }
        let player = &mut self.players[pid];
        player.shown[slot] = item.clone();
        player.items[slot] = item;
        if slot < ARMOR {
            player.items[0] = self.recipes.make(&player.items[1..5], 2);
        }
    }

    // ---- Synchronization -----------------------------------------------------------------

    /// Sends the complete content of the open window.
    pub fn resend_window(&mut self, pid: Pid) {
        let Some(mut slots) = self.window_slots(pid) else { return };
        let player = &mut self.players[pid];
        player.state = (player.state + 1) & 0x7FFF;
        let window = player.window.as_ref().map_or(0, |w| w.id);
        if window != 0 {
            slots.pop();
        }
        if player.window.as_ref().is_some_and(|w| w.kind == Kind::Crafter) {
            slots.push(self.recipes.make(&slots[..9], 3));
        }
        if player.window.as_ref().is_some_and(|w| w.kind == Kind::Lectern) {
            slots.truncate(1);
        }
        let packet = packets::container_content(window, player.state, &slots, &player.cursor);
        player.out.send(packet);
        player.shown_cursor = player.cursor.clone();
        match &mut player.window {
            Some(open) => {
                open.shown = slots;
                open.values.clear();
            }
            None => player.shown = slots,
        }
    }

    /// Synchronizes all windows with the actual content.
    pub fn sync_windows(&mut self) {
        for pid in self.players.local_ids() {
            if self.players[pid].window.is_none() {
                let player = &mut self.players[pid];
                let Player { items, shown, state, out, .. } = player;
                for (slot, (item, shown)) in items.iter().zip(shown).enumerate() {
                    if item != shown {
                        *state = (*state + 1) & 0x7FFF;
                        out.send(packets::container_slot(0, *state, slot, item));
                        shown.clone_from(item);
                    }
                }
            } else {
                self.sync_open(pid);
            }
            let Some(player) = self.players.get_mut(pid) else { continue };
            if player.cursor != player.shown_cursor {
                player.shown_cursor = player.cursor.clone();
                let packet = packets::cursor_item(&player.cursor);
                player.out.send(packet);
            }
        }
    }

    fn sync_open(&mut self, pid: Pid) {
        let source = self.players[pid].window.as_ref().map(|w| w.source);
        let host = self.players[pid].window.as_ref().and_then(|w| w.host);
        let there = source.is_some_and(|(pos, block)| {
            if let Some(host) = host {
                return self.within_reach(pid, host);
            }
            self.data.block_of[usize::from(self.world.block(pos))] == block && self.reaches(pid, pos)
        });
        let slots = self.window_slots(pid).filter(|_| there);
        let Some(mut slots) = slots else {
            self.close_window(pid, true);
            return;
        };
        slots.pop();
        if self.window_kind(pid) == Kind::Crafter {
            slots.push(self.recipes.make(&slots[..9], 3));
        }
        let readings = self.readings(pid);
        let Player { window, state, out, .. } = &mut self.players[pid];
        let Some(window) = window else { return };
        for (slot, (item, shown)) in slots.into_iter().zip(&mut window.shown).enumerate() {
            if item != *shown {
                *state = (*state + 1) & 0x7FFF;
                out.send(packets::container_slot(window.id, *state, slot, &item));
                *shown = item;
            }
        }
        for (property, value) in (0i16..).zip(readings.iter().copied()) {
            if window.values.get(property as usize) != Some(&value) {
                let value = value.clamp(-1 << 15, (1 << 15) - 1) as i16;
                out.send(packets::container_data(window.id, property, value));
            }
        }
        window.values = readings;
    }

    // ---- Opening and closing ---------------------------------------------------------------

    /// Opens what an entity carries with it: minecarts and mounts.
    pub fn open_entity(&mut self, pid: Pid, id: i32) {
        if self.players[pid].mode == GameMode::Spectator || !self.within_reach(pid, id) {
            return;
        }
        let Some(index) = self.entities.by_id(id) else { return };
        if let Some(mut entity) = self.entities.take(index) {
            self.unpack(&mut entity);
            self.entities.put(index, entity);
        }
        let Some(entity) = self.entities.get(index) else { return };
        let title;
        let (kind, title) = match &entity.kind {
            Holder::Prop(prop) => match &**prop {
                Prop::Cart(cart) if cart.load == Load::Chest => (Kind::Chest(3), "entity.minecraft.chest_minecart"),
                Prop::Cart(cart) if cart.load == Load::Hopper => (Kind::Hopper, "entity.minecraft.hopper_minecart"),
                Prop::Boat(boat) if boat.hull.load == Load::Chest => {
                    title = format!("entity.minecraft.{}", boat.name());
                    (Kind::Chest(3), title.as_str())
                }
                _ => return,
            },
            Holder::Mob(mob) => {
                let gear = match mob.species.name {
                    "horse" | "zombie_horse" => Gear::Horse,
                    "llama" | "trader_llama" => Gear::Llama,
                    "nautilus" | "zombie_nautilus" => Gear::Nautilus,
                    "donkey" | "mule" | "skeleton_horse" | "camel" | "camel_husk" => Gear::None,
                    _ => return,
                };
                (Kind::Mount { columns: (mob.bond.bags.len() / 3) as u8, gear }, "")
            }
            _ => return,
        };
        self.show_window(pid, kind, title, Some(id), Vec::new());
    }

    /// Shows a window whose content does not lie in a block.
    pub fn show_window(&mut self, pid: Pid, kind: Kind, title: &str, host: Option<i32>, grid: Vec<ItemStack>) -> i32 {
        self.close_window(pid, true);
        let menu = self.data.registry_id("minecraft:menu", kind.menu()).unwrap_or(0);
        let player = &mut self.players[pid];
        player.windows = player.windows % 100 + 1;
        let id = player.windows;
        player.out.send(match (kind, host) {
            (Kind::Mount { columns, .. }, Some(host)) => packets::mount_screen(id, i32::from(columns), host),
            _ => packets::open_screen(id, menu, &Text::translate(title, Vec::new())),
        });
        player.window = Some(Window {
            id,
            kind,
            source: (player.block(), 0),
            blocks: Vec::new(),
            host,
            choice: 0,
            grid,
            shown: Vec::new(),
            values: Vec::new(),
            bench: Bench::new(),
        });
        self.resend_window(pid);
        id
    }

    pub fn open_block(&mut self, pid: Pid, pos: BlockPos, state: u16) {
        if self.players[pid].mode == GameMode::Spectator {
            return;
        }
        let data = self.data;
        let name = data.block(state).short_name();
        let chest = name.ends_with("chest");
        // The lid does not open under a solid block.
        let shut = |pos: BlockPos| data.has(self.world.block(pos.offset(0, 1, 0)), state_flags::FULL_OPAQUE);
        let mut blocks = vec![pos];
        let (kind, title) = match self.tables.of(data, state).usage {
            Usage::Crafting => (Kind::Crafting, "container.crafting"),
            Usage::Furnace => (
                Kind::Furnace(furnace_kind(name)),
                match name {
                    "blast_furnace" => "container.blast_furnace",
                    "smoker" => "container.smoker",
                    _ => "container.furnace",
                },
            ),
            Usage::EnderChest => {
                blocks.clear();
                (Kind::Chest(3), "container.enderchest")
            }
            Usage::Container => match name {
                "hopper" => (Kind::Hopper, "container.hopper"),
                "crafter" => (Kind::Crafter, "container.crafter"),
                "dispenser" => (Kind::Dispenser, "container.dispenser"),
                "dropper" => (Kind::Dispenser, "container.dropper"),
                "barrel" => (Kind::Chest(3), "container.barrel"),
                _ if name.ends_with("shulker_box") => (Kind::Shulker, "container.shulkerBox"),
                _ => match self.world.chest_partner(pos) {
                    Some(other) => {
                        // The right half contains the upper three rows.
                        let right = data.prop(state, "type") == Some("right");
                        blocks = if right { vec![pos, other] } else { vec![other, pos] };
                        (Kind::Chest(6), "container.chestDouble")
                    }
                    None => (Kind::Chest(3), "container.chest"),
                },
            },
            Usage::Lectern => (Kind::Lectern, "container.lectern"),
            Usage::Bench(kind) => {
                let title = match kind {
                    Kind::Stonecutter => "container.stonecutter",
                    Kind::Smithing => "container.upgrade",
                    Kind::Loom => "container.loom",
                    Kind::Cartography => "container.cartography_table",
                    Kind::Anvil => "container.repair",
                    Kind::Grindstone => "container.grindstone_title",
                    Kind::Enchanting => "container.enchant",
                    Kind::Brewing => "container.brewing",
                    _ => "container.beacon",
                };
                (kind, title)
            }
            _ => return,
        };
        if chest && (shut(pos) || blocks.iter().any(|b| shut(*b))) {
            return;
        }
        if kind == Kind::Shulker && self.lid_viewers(pos) == 0 && self.lid_blocked(pos, state) {
            return;
        }
        // Containers without an entry come from foreign worlds and get their place here.
        for block in &blocks {
            if !kind.loose() && kind != Kind::Lectern && stored(&self.world, *block).is_none() {
                self.world.set_entity(*block, BlockEntity::fresh(name));
            }
        }
        self.close_window(pid, true);
        if self.guarded(state) {
            self.enrage_piglins(pid, true);
        }
        let menu = data.registry_id("minecraft:menu", kind.menu()).unwrap_or(0);
        let grid = vec![ItemStack::EMPTY; if kind.loose() { kind.size() } else { 0 }];
        let container = kind.lidded();
        let player = &mut self.players[pid];
        player.windows = player.windows % 100 + 1;
        let id = player.windows;
        let name = match self.world.entity(pos) {
            Some(BlockEntity::Parcel(parcel)) => parcel.name.as_ref().and_then(rc_world::item::plain_text),
            _ => None,
        };
        let title = name.map_or_else(|| Text::translate(title, Vec::new()), Text::new);
        player.out.send(packets::open_screen(id, menu, &title));
        let source = (pos, data.block_of[usize::from(state)]);
        let lids = if blocks.is_empty() { vec![pos] } else { blocks.clone() };
        let (host, choice) = (None, 0);
        player.window = Some(Window {
            id,
            kind,
            source,
            blocks,
            host,
            choice,
            grid,
            shown: Vec::new(),
            values: Vec::new(),
            bench: Bench::new(),
        });
        self.resend_window(pid);
        if container {
            self.show_lids(&lids, true);
        }
    }

    /// Is something in the way of the lid of a shulker box? It rises by half a block.
    fn lid_blocked(&self, pos: BlockPos, state: u16) -> bool {
        let facing = self.world.facing(state);
        let axis = [1, 2, 0][facing / 2];
        let front = self.world.block(step(pos, facing));
        let near = |shape: &[f32; 6]| if facing % 2 == 1 { shape[axis] < 0.5 } else { shape[axis + 3] > 0.5 };
        self.data.collision(front).iter().any(near)
    }

    /// Number of players who have this container open.
    fn lid_viewers(&self, pos: BlockPos) -> usize {
        let at = |w: &Window| w.host.is_none() && (w.source.0 == pos || w.blocks.contains(&pos));
        let open = |p: &Player| p.window.as_ref().is_some_and(at);
        self.players.locals().filter(|(_, p)| open(p)).count()
    }

    /// Moves lids and plays the sound on the first opening and the last closing.
    fn show_lids(&mut self, blocks: &[BlockPos], opened: bool) {
        for (i, pos) in blocks.iter().enumerate() {
            let state = self.world.block(*pos);
            let block = self.data.block_of[usize::from(state)];
            let name = self.data.block(state).short_name();
            let viewers = self.lid_viewers(*pos);
            if name == "trapped_chest" {
                let before = self.world.watched.remove(pos).unwrap_or(0);
                if viewers > 0 {
                    self.world.watched.insert(*pos, viewers.min(255) as u8);
                }
                if usize::from(before) != viewers {
                    self.world.poke_both(*pos, state);
                }
            }
            let kind = match name {
                "barrel" => "barrel",
                "ender_chest" => "ender_chest",
                _ if name.ends_with("shulker_box") => "shulker_box",
                _ if name.ends_with("copper_chest") => "copper_chest",
                _ if name.ends_with("chest") => "chest",
                _ => continue,
            };
            if kind == "barrel" {
                self.world.place(*pos, self.data.with(state, "open", if viewers > 0 { "true" } else { "false" }));
            } else {
                self.tracker.emit(ChunkPos::of(*pos), &packets::block_event(*pos, 1, viewers.min(255) as u8, block));
            }
            if i == 0 && viewers == usize::from(opened) {
                let at = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
                let action = if opened { "open" } else { "close" };
                let pitch = 0.9 + self.rng.f32() * 0.1;
                self.sound(&format!("block.{kind}.{action}"), sound::BLOCKS, at, 0.5, pitch);
                self.world.vibrate(at, if opened { frequency::OPEN } else { frequency::CLOSE }, true);
            }
        }
    }

    /// A player locks or opens a slot of a crafter.
    pub fn lock_slot(&mut self, pid: Pid, window: i32, slot: i32, open: bool) {
        let Some(shown) = &self.players[pid].window else { return };
        if shown.id != window || shown.kind != Kind::Crafter || self.players[pid].mode == GameMode::Spectator {
            return;
        }
        let (pos, Ok(slot @ 0..9)) = (shown.source.0, usize::try_from(slot)) else { return };
        if let Some(BlockEntity::Crafter(crafter)) = self.world.entity_mut(pos)
            && (open || crafter.items[slot].is_empty())
        {
            crafter.locked = crafter.locked & !(1 << slot) | u16::from(!open) << slot;
        }
    }

    /// Closes the open window and clears the cursor and crafting grids.
    pub fn close_window(&mut self, pid: Pid, tell: bool) {
        let Some(player) = self.players.get_mut(pid) else { return };
        let mut window = player.window.take();
        if let Some(window) = window.as_ref().filter(|_| tell) {
            player.out.send(packets::container_close(window.id));
        }
        let mut loose = vec![std::mem::take(&mut player.cursor)];
        loose.extend(player.items[1..ARMOR].iter_mut().map(std::mem::take));
        player.items[0] = ItemStack::EMPTY;
        match window.as_mut() {
            Some(window) if window.kind.loose() => {
                let result = window.kind.result();
                loose.extend(
                    window.grid.drain(..).enumerate().filter(|(i, _)| Some(*i) != result).map(|(_, item)| item),
                );
            }
            _ => {}
        }
        player.drag = Default::default();
        loose.iter_mut().for_each(|item| _ = player.collect(item));
        loose.into_iter().filter(|i| !i.is_empty()).for_each(|item| self.throw(pid, item));
        if let Some(window) = window {
            if window.host.is_none() && window.kind.lidded() {
                let blocks = if window.blocks.is_empty() { vec![window.source.0] } else { window.blocks };
                self.show_lids(&blocks, false);
            }
            // Backpack and hotbar were last shown by the other window.
            self.resend_window(pid);
        }
    }

    // ---- Furnaces ------------------------------------------------------------------------

    pub fn tick_furnaces(&mut self) {
        if self.furnaces.is_empty() {
            return;
        }
        let list: Vec<BlockPos> = self.furnaces.iter().copied().collect();
        for pos in list {
            let chunk = ChunkPos::of(pos);
            if !self.world.is_simulated(chunk) {
                if !self.world.is_loaded(chunk) {
                    self.furnaces.remove(&pos);
                }
                continue;
            }
            let state = self.world.block(pos);
            let kind = furnace_kind(self.data.block(state).short_name());
            let Some(BlockEntity::Furnace(furnace)) = self.world.entity_mut(pos) else {
                self.furnaces.remove(&pos);
                continue;
            };
            let busy = burn(self.data, &self.recipes, kind, furnace);
            let lit = furnace.burn_left > 0;
            if !busy {
                self.furnaces.remove(&pos);
            }
            if (self.data.prop(state, "lit") == Some("true")) != lit {
                self.world.set(pos, self.data.with(state, "lit", if lit { "true" } else { "false" }));
            }
        }
    }
}

/// One tick in the furnace. `false` as soon as nothing happens in it any more.
pub fn burn(data: &rc_data::GameData, recipes: &crate::recipes::Recipes, kind: u8, furnace: &mut Furnace) -> bool {
    // Blast furnace and smoker work twice as fast and consume correspondingly more.
    let speed = if kind == 0 { 1 } else { 2 };
    let recipe = recipes.smelt(kind, furnace.items[0].id).filter(|_| !furnace.items[0].is_empty());
    let fits = recipe.filter(|r| {
        let out = &furnace.items[2];
        out.is_empty() || out.matches(&ItemStack::new(r.result, 1)) && out.count + r.count <= out.max_stack()
    });
    furnace.burn_left = (furnace.burn_left - 1).max(0);
    if let Some(recipe) = fits {
        if furnace.burn_left == 0 {
            let time = recipes.fuel(furnace.items[1].id) / speed;
            if time > 0 && !furnace.items[1].is_empty() {
                (furnace.burn_left, furnace.burn_total) = (time, time);
                let rest = data.item(furnace.items[1].id).remainder;
                furnace.items[1].split(1);
                if rest > 0 && furnace.items[1].is_empty() {
                    furnace.items[1] = ItemStack::new(rest, 1);
                }
            }
        }
        if furnace.burn_left > 0 {
            furnace.progress += speed;
            if furnace.progress >= recipe.ticks {
                furnace.progress = 0;
                furnace.items[0].split(1);
                let mut result = ItemStack::new(recipe.result, recipe.count);
                furnace.items[2].absorb(&mut result, 64);
            }
            return true;
        }
    } else {
        furnace.progress = 0;
    }
    if furnace.progress > 0 {
        furnace.progress = (furnace.progress - 2).max(0);
    }
    furnace.burn_left > 0 || furnace.progress > 0
}
