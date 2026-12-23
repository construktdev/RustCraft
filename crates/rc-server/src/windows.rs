//! Offene Fenster: Truhen, Werkbaenke und Oefen zwischen Welt und Spieler.

use rc_data::state_flags;
use rc_protocol::{BlockPos, Text};
use rc_world::chunk::{BlockEntity, Furnace};
use rc_world::{ChunkPos, ItemStack};

use crate::blocks::Usage;
use crate::inbound::Click;
use crate::inventory::{ARMOR, Board, Kind, MAIN, OFFHAND, SLOTS, Window};
use crate::packets::{self, sound};
use crate::player::{GameMode, Player};
use crate::recipes::furnace_kind;
use crate::server::Server;
use crate::world::{Pid, World};

/// Steht fuer "Der Client zeigt hier vielleicht etwas anderes" und gleicht keinem Stapel.
const UNKNOWN: ItemStack = ItemStack { id: -1, count: 0, components: None };

/// Inhalt eines Behaelters oder Ofens an dieser Stelle.
fn stored(world: &World, pos: BlockPos) -> Option<&[ItemStack]> {
    match world.entity(pos)? {
        BlockEntity::Container(items) if !items.is_empty() => Some(items),
        BlockEntity::Furnace(furnace) => Some(&furnace.items),
        _ => None,
    }
}

impl Server {
    fn window_kind(&self, pid: Pid) -> Kind {
        self.players[pid].window.as_ref().map_or(Kind::Own, |w| w.kind)
    }

    /// Inhalt des offenen Fensters in der Zaehlung des Clients, dahinter die Nebenhand.
    /// `None`, wenn der zugehoerige Block verschwunden ist.
    fn window_slots(&self, pid: Pid) -> Option<Vec<ItemStack>> {
        let player = &self.players[pid];
        let Some(window) = &player.window else { return Some(player.items.to_vec()) };
        let size = window.kind.size();
        let mut slots = Vec::with_capacity(size + 37);
        match window.kind {
            Kind::Crafting => slots.extend_from_slice(&window.grid),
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

    /// Schreibt Geaendertes zurueck an seinen Ursprung.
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
        for (slot, (_, new)) in changed {
            if slot >= size {
                player.items[MAIN + slot - size] = new;
            } else if window.kind == Kind::Crafting {
                window.grid[slot] = new;
            } else if window.blocks.is_empty() {
                player.ender[slot] = new;
            } else {
                let each = size / window.blocks.len();
                let pos = window.blocks[slot / each];
                match self.world.entity_mut(pos) {
                    Some(BlockEntity::Container(items)) if items.len() == each => items[slot % each] = new,
                    Some(BlockEntity::Furnace(furnace)) => {
                        // Ein anderer Rohstoff beginnt von vorn.
                        if slot == 0 && !furnace.items[0].matches(&new) {
                            furnace.progress = 0;
                        }
                        furnace.items[slot] = new;
                        self.furnaces.insert(pos);
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn click(&mut self, pid: Pid, click: &Click) {
        let player = &mut self.players[pid];
        if click.window != player.window.as_ref().map_or(0, |w| w.id) {
            return;
        }
        if player.mode == GameMode::Spectator || click.state != player.state {
            // Der Client kannte den Stand nicht, auf den sein Klick wirken wuerde.
            self.resend_window(pid);
            if click.mode != 5 && self.players[pid].mode != GameMode::Spectator {
                self.apply_click(pid, click);
            }
            return;
        }
        self.apply_click(pid, click);
        let player = &mut self.players[pid];
        // Was der Client vorausberechnet hat, prueft der Abgleich am Tickende.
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
        };
        board.click(click.slot, click.button, click.mode, &mut drag);
        let Board { slots, cursor, dropped, smelted, .. } = board;
        (player.cursor, player.drag) = (cursor, drag);
        let output = before.get(2).map_or(0, |item| item.id);
        self.store_slots(pid, &before, slots);
        for item in dropped {
            self.throw(pid, item);
        }
        if let Kind::Furnace(kind) = kind
            && smelted > 0
        {
            let experience = self.recipes.experience(kind, output) * smelted as f32;
            // Den Bruchteil verlost, damit auch einzelne Stuecke im Mittel stimmen.
            let extra = self.rng.f32() < experience.fract();
            self.give_experience(pid, experience as i32 + i32::from(extra));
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
            player.items[0] = self.recipes.find(&player.items[1..5], 2);
        }
    }

    // ---- Abgleich ------------------------------------------------------------------------

    /// Schickt den vollstaendigen Inhalt des offenen Fensters.
    pub fn resend_window(&mut self, pid: Pid) {
        let Some(mut slots) = self.window_slots(pid) else { return };
        let player = &mut self.players[pid];
        player.state = (player.state + 1) & 0x7FFF;
        let window = player.window.as_ref().map_or(0, |w| w.id);
        if window != 0 {
            slots.pop();
        }
        let packet = packets::container_content(window, player.state, &slots, &player.cursor);
        player.out.send(packet);
        player.shown_cursor = player.cursor.clone();
        match &mut player.window {
            Some(open) => {
                open.shown = slots;
                open.values = [-1; 4];
            }
            None => player.shown = slots,
        }
    }

    /// Gleicht alle Fenster mit dem tatsaechlichen Inhalt ab.
    pub fn sync_windows(&mut self) {
        for pid in self.players.ids() {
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
        let there = source.is_some_and(|(pos, block)| {
            self.data.block_of[usize::from(self.world.block(pos))] == block && self.reaches(pid, pos)
        });
        let slots = self.window_slots(pid).filter(|_| there);
        let Some(mut slots) = slots else {
            self.close_window(pid, true);
            return;
        };
        slots.pop();
        let furnace = self.players[pid].window.as_ref().filter(|w| matches!(w.kind, Kind::Furnace(_))).and_then(|w| {
            match self.world.entity(*w.blocks.first()?)? {
                BlockEntity::Furnace(f) => {
                    let Kind::Furnace(kind) = w.kind else { return None };
                    let total = self.recipes.smelt(kind, f.items[0].id).map_or(200, |s| s.ticks);
                    Some([f.burn_left, f.burn_total, f.progress, total])
                }
                _ => None,
            }
        });
        let Player { window, state, out, .. } = &mut self.players[pid];
        let Some(window) = window else { return };
        for (slot, (item, shown)) in slots.into_iter().zip(&mut window.shown).enumerate() {
            if item != *shown {
                *state = (*state + 1) & 0x7FFF;
                out.send(packets::container_slot(window.id, *state, slot, &item));
                *shown = item;
            }
        }
        for (property, value) in (0i16..).zip(furnace.into_iter().flatten()) {
            let shown = &mut window.values[property as usize];
            if *shown != value {
                *shown = value;
                out.send(packets::container_data(window.id, property, value.clamp(0, 32767) as i16));
            }
        }
    }

    // ---- Oeffnen und Schliessen ------------------------------------------------------------

    pub fn open_block(&mut self, pid: Pid, pos: BlockPos, state: u16) {
        if self.players[pid].mode == GameMode::Spectator {
            return;
        }
        let data = self.data;
        let name = data.block(state).short_name();
        let chest = name.ends_with("chest");
        // Unter einem festen Block geht der Deckel nicht auf.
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
                "dispenser" => (Kind::Dispenser, "container.dispenser"),
                "dropper" => (Kind::Dispenser, "container.dropper"),
                "barrel" => (Kind::Chest(3), "container.barrel"),
                _ if name.ends_with("shulker_box") => (Kind::Shulker, "container.shulkerBox"),
                _ => match self.world.chest_partner(pos) {
                    Some(other) => {
                        // Die rechte Haelfte enthaelt die oberen drei Reihen.
                        let right = data.prop(state, "type") == Some("right");
                        blocks = if right { vec![pos, other] } else { vec![other, pos] };
                        (Kind::Chest(6), "container.chestDouble")
                    }
                    None => (Kind::Chest(3), "container.chest"),
                },
            },
            _ => return,
        };
        if chest && (shut(pos) || blocks.iter().any(|b| shut(*b))) {
            return;
        }
        // Behaelter ohne Eintrag stammen aus fremden Welten und bekommen hier ihren Platz.
        for block in &blocks {
            if kind != Kind::Crafting && stored(&self.world, *block).is_none() {
                self.world.set_entity(*block, BlockEntity::fresh(name));
            }
        }
        self.close_window(pid, true);
        let menu = data.registry_id("minecraft:menu", kind.menu()).unwrap_or(0);
        let grid = if kind == Kind::Crafting { vec![ItemStack::EMPTY; 10] } else { Vec::new() };
        let container = kind != Kind::Crafting && !matches!(kind, Kind::Furnace(_));
        let player = &mut self.players[pid];
        player.windows = player.windows % 100 + 1;
        let id = player.windows;
        player.out.send(packets::open_screen(id, menu, &Text::translate(title, Vec::new())));
        let source = (pos, data.block_of[usize::from(state)]);
        let lids = if blocks.is_empty() { vec![pos] } else { blocks.clone() };
        player.window = Some(Window { id, kind, source, blocks, grid, shown: Vec::new(), values: [-1; 4] });
        self.resend_window(pid);
        if container {
            self.show_lids(&lids, true);
        }
    }

    /// Zahl der Spieler, die diesen Behaelter offen haben.
    fn lid_viewers(&self, pos: BlockPos) -> usize {
        let open = |p: &Player| p.window.as_ref().is_some_and(|w| w.source.0 == pos || w.blocks.contains(&pos));
        self.players.iter().filter(|(_, p)| open(p)).count()
    }

    /// Bewegt Deckel und spielt den Klang beim ersten Oeffnen und letzten Schliessen.
    fn show_lids(&mut self, blocks: &[BlockPos], opened: bool) {
        for (i, pos) in blocks.iter().enumerate() {
            let state = self.world.block(*pos);
            let block = self.data.block_of[usize::from(state)];
            let name = self.data.block(state).short_name();
            let viewers = self.lid_viewers(*pos);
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
            }
        }
    }

    /// Schliesst das offene Fenster und raeumt Mauszeiger und Handwerksfelder leer.
    pub fn close_window(&mut self, pid: Pid, tell: bool) {
        let Some(player) = self.players.get_mut(pid) else { return };
        let mut window = player.window.take();
        if let Some(window) = window.as_ref().filter(|_| tell) {
            player.out.send(packets::container_close(window.id));
        }
        let mut loose = vec![std::mem::take(&mut player.cursor)];
        loose.extend(player.items[1..ARMOR].iter_mut().map(std::mem::take));
        player.items[0] = ItemStack::EMPTY;
        if let Some(window) = window.as_mut().filter(|w| w.kind == Kind::Crafting) {
            loose.extend(window.grid.drain(..).skip(1));
        }
        player.drag = Default::default();
        loose.iter_mut().for_each(|item| _ = player.collect(item));
        loose.into_iter().filter(|i| !i.is_empty()).for_each(|item| self.throw(pid, item));
        if let Some(window) = window {
            if window.kind != Kind::Crafting && !matches!(window.kind, Kind::Furnace(_)) {
                let blocks = if window.blocks.is_empty() { vec![window.source.0] } else { window.blocks };
                self.show_lids(&blocks, false);
            }
            // Rucksack und Leiste zeigte zuletzt das andere Fenster.
            self.resend_window(pid);
        }
    }

    // ---- Oefen ---------------------------------------------------------------------------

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

/// Ein Tick im Ofen. `false`, sobald darin nichts mehr geschieht.
pub fn burn(data: &rc_data::GameData, recipes: &crate::recipes::Recipes, kind: u8, furnace: &mut Furnace) -> bool {
    // Schmelz- und Raeucherofen arbeiten doppelt so schnell und verbrauchen entsprechend mehr.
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
