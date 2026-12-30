//! Workplaces in the world: what happens to blocks and players when someone works at them.

use rc_data::state_flags;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::chunk::BlockEntity;
use rc_world::{ChunkPos, ItemStack};

use crate::benches::{self, Work};
use crate::effects::Effect;
use crate::entity::Kind as Body;
use crate::inventory::{HOTBAR, Kind, OFFHAND};
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::play::Aim;
use crate::player::GameMode;
use crate::props::Prop;
use crate::server::Server;
use crate::world::{Pid, TickKind};

const PRIMARY: &str = "primary_effect";
const SECONDARY: &str = "secondary_effect";
/// Effects of a beacon by the number of layers they need
const POWERS: [&[&str]; 3] = [&["speed", "haste"], &["resistance", "jump_boost"], &["strength"]];

fn middle(pos: BlockPos) -> [f64; 3] {
    [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5)
}

impl Server {
    // ---- Windows -------------------------------------------------------------------------

    fn bench_kind(&self, pid: Pid, window: i32) -> Option<(Kind, BlockPos)> {
        let open = self.players[pid].window.as_ref().filter(|w| w.id == window)?;
        Some((open.kind, open.source.0))
    }

    /// Values of the open window for the client, such as prices and progress
    pub fn readings(&self, pid: Pid) -> Vec<i32> {
        let Some(window) = &self.players[pid].window else { return Vec::new() };
        let entity = || self.world.entity(window.source.0);
        match (window.kind, entity()) {
            (Kind::Furnace(kind), Some(BlockEntity::Furnace(f))) => {
                let total = self.recipes.smelt(kind, f.items[0].id).map_or(200, |s| s.ticks);
                vec![f.burn_left, f.burn_total, f.progress, total]
            }
            (Kind::Brewing, Some(BlockEntity::Brewing(b))) => vec![b.left, b.fuel, b.total, b.fuel_total],
            (Kind::Stonecutter | Kind::Loom, _) => vec![window.bench.choice],
            (Kind::Anvil, _) => vec![window.bench.price],
            (Kind::Enchanting, _) => {
                let seed = self.players[pid].fortune;
                let offers = benches::offers(self.data, &window.grid[0], seed, self.shelves(window.source.0));
                let mut out: Vec<i32> = offers.iter().map(|o| o.0).collect();
                out.push(i32::from((seed & !15) as i16));
                out.extend(offers.iter().map(|o| o.1));
                out.extend(offers.iter().map(|o| o.2));
                out
            }
            (Kind::Beacon, Some(BlockEntity::Other(tag))) => {
                let power = |key| tag.string(key).and_then(|n| self.data.effect_id(n)).map_or(0, |id| id + 1);
                vec![self.pyramid(window.source.0), power(PRIMARY), power(SECONDARY)]
            }
            (Kind::Crafter, Some(BlockEntity::Crafter(crafter))) => {
                let ready = self.world.flag(self.world.block(window.source.0), "triggered");
                (0..9).map(|slot| i32::from(crafter.locked >> slot & 1)).chain([i32::from(ready)]).collect()
            }
            (Kind::Lectern, Some(BlockEntity::Other(tag))) => vec![tag.int("Page").unwrap_or(0) as i32],
            _ => Vec::new(),
        }
    }

    /// Someone took results from a workplace.
    pub fn worked(&mut self, pid: Pid, kind: Kind, pos: BlockPos, work: &Work) {
        self.pay_levels(pid, work.levels);
        let worth = (work.worth + 1) / 2;
        if worth > 0 {
            let extra = self.rng.below(worth as u32) as i32;
            self.give_experience(pid, worth + extra);
        }
        let event = |kind| packets::level_event(kind, pos, 0);
        let packet = match kind {
            Kind::Stonecutter | Kind::Loom | Kind::Cartography => {
                let name = match kind {
                    Kind::Stonecutter => "ui.stonecutter.take_result",
                    Kind::Loom => "ui.loom.take_result",
                    _ => "ui.cartography_table.take_result",
                };
                self.sound(name, sound::BLOCKS, middle(pos), 1.0, 1.0);
                return;
            }
            Kind::Smithing => event(1044),
            Kind::Grindstone => event(1042),
            Kind::Anvil => event(self.batter_anvil(pid, pos)),
            _ => return,
        };
        self.tracker.emit(ChunkPos::of(pos), &packet);
    }

    /// An anvil suffers from time to time. Returns the event for clients.
    fn batter_anvil(&mut self, pid: Pid, pos: BlockPos) -> i32 {
        let state = self.world.block(pos);
        if self.players[pid].mode == GameMode::Creative || self.rng.f32() >= 0.12 {
            return 1030;
        }
        let next = match self.data.block(state).short_name() {
            "anvil" => "chipped_anvil",
            "chipped_anvil" => "damaged_anvil",
            _ => {
                self.world.place(pos, 0);
                return 1029;
            }
        };
        if let Some(id) = self.data.block_id(next) {
            self.world.place(pos, self.data.copy_props(state, self.data.blocks[usize::from(id)].default_state));
            // For everyone who has it open it is still the same anvil.
            for (_, player) in self.players.locals_mut() {
                if let Some(window) = player.window.as_mut().filter(|w| w.source.0 == pos) {
                    window.source.1 = id;
                }
            }
        }
        1030
    }

    fn pay_levels(&mut self, pid: Pid, levels: i32) {
        if levels > 0 {
            let player = &mut self.players[pid];
            player.xp_level = (player.xp_level - levels).max(0);
            player.out.send(packets::experience(player.xp_progress, player.xp_level, player.xp_total));
        }
    }

    /// A button in the open window
    pub fn press(&mut self, pid: Pid, window: i32, button: i32) {
        if self.players[pid].mode == GameMode::Spectator {
            return;
        }
        match self.bench_kind(pid, window) {
            Some((Kind::Stonecutter | Kind::Loom, _)) => self.rework(pid, |bench, kind| {
                bench.choice = button.max(-1);
                if kind == Kind::Loom {
                    bench.basis = -1;
                }
            }),
            Some((Kind::Enchanting, pos)) => {
                if let Some(slot) = usize::try_from(button).ok().filter(|s| *s < 3) {
                    self.enchant_at(pid, pos, slot);
                }
            }
            Some((Kind::Lectern, pos)) => self.browse(pid, pos, button),
            _ => {}
        }
    }

    pub fn rename(&mut self, pid: Pid, name: &str) {
        let name: String = name.chars().filter(|c| *c != '\u{a7}' && !c.is_control()).collect();
        if self.players[pid].window.as_ref().is_some_and(|w| w.kind == Kind::Anvil) && name.chars().count() <= 50 {
            self.rework(pid, |bench, _| bench.name = Some(name));
        }
    }

    // ---- Enchanting ----------------------------------------------------------------------

    /// Bookshelves that support an enchanting table
    fn shelves(&self, pos: BlockPos) -> i32 {
        let is = |set: &rc_data::BlockSet, at: [i32; 3]| {
            let state = self.world.block(pos.offset(at[0], at[1], at[2]));
            set.contains(self.data.block_of[usize::from(state)])
        };
        let (shelves, gaps) = (&self.tables.shelves, &self.tables.shelf_gaps);
        benches::shelf_spots().filter(|(shelf, gap)| is(shelves, *shelf) && is(gaps, *gap)).count() as i32
    }

    fn enchant_at(&mut self, pid: Pid, pos: BlockPos, slot: usize) {
        let (data, shelves) = (self.data, self.shelves(pos));
        let player = &mut self.players[pid];
        let Some(window) = &mut player.window else { return };
        let creative = player.mode == GameMode::Creative;
        let cost = slot as i32 + 1;
        let (price, ..) = benches::offers(data, &window.grid[0], player.fortune, shelves)[slot];
        let affordable = player.xp_level >= cost.max(price) && window.grid[1].count >= cost;
        if price <= 0 || !creative && !affordable {
            return;
        }
        let magic = benches::blessing(data, &window.grid[0], player.fortune, slot, price);
        if magic.is_empty() {
            return;
        }
        window.grid[0] = benches::bestow(data, &window.grid[0], &magic);
        if !creative {
            window.grid[1].split(cost);
        }
        player.fortune = self.rng.next_u64() as i32;
        self.pay_levels(pid, if creative { 0 } else { cost });
        let pitch = self.rng.f32() * 0.1 + 0.9;
        self.sound("block.enchantment_table.use", sound::BLOCKS, middle(pos), 1.0, pitch);
    }

    // ---- Brewing -------------------------------------------------------------------------

    pub fn tick_stands(&mut self) {
        for pos in self.stands.iter().copied().collect::<Vec<_>>() {
            let chunk = ChunkPos::of(pos);
            if !self.world.is_simulated(chunk) {
                if !self.world.is_loaded(chunk) {
                    self.stands.remove(&pos);
                }
                continue;
            }
            let data = self.data;
            let Some(BlockEntity::Brewing(stand)) = self.world.entity_mut(pos) else {
                self.stands.remove(&pos);
                continue;
            };
            let brewed = benches::brew(data, stand);
            let bottles: [bool; 3] = std::array::from_fn(|i| !stand.items[i].is_empty());
            let state = self.world.block(pos);
            let next = bottles.iter().enumerate().fold(state, |state, (i, there)| {
                data.with(state, &format!("has_bottle_{i}"), if *there { "true" } else { "false" })
            });
            if next != state {
                self.world.set(pos, next);
            }
            if brewed.finished {
                self.tracker.emit(chunk, &packets::level_event(1035, pos, 0));
            }
            if let Some(rest) = brewed.rest {
                self.drop_at(pos, rest);
            }
            if !brewed.busy {
                self.stands.remove(&pos);
            }
        }
    }

    // ---- Beacons -------------------------------------------------------------------------

    /// Complete layers below a beacon, 0 if something blocks its beam
    fn pyramid(&self, pos: BlockPos) -> i32 {
        let data = self.data;
        let clear = |y: i32| {
            let state = self.world.block(BlockPos::new(pos.x, y, pos.z));
            data.dampening[usize::from(state)] < 15 || state == data.known.bedrock
        };
        if !(pos.y + 1..self.world.dim.max_y()).all(clear) {
            return 0;
        }
        let layer = |depth: &i32| {
            let solid = |x: i32, z: i32| {
                let state = self.world.block(pos.offset(x, -depth, z));
                self.tables.beacon_base.contains(data.block_of[usize::from(state)])
            };
            pos.y - depth >= self.world.dim.min_y() && (-depth..=*depth).all(|x| (-depth..=*depth).all(|z| solid(x, z)))
        };
        (1..=4).take_while(layer).count() as i32
    }

    pub fn set_beacon(&mut self, pid: Pid, primary: Option<i32>, secondary: Option<i32>) {
        let Some(window) = self.players[pid].window.as_ref().filter(|w| w.kind == Kind::Beacon) else { return };
        let pos = window.source.0;
        let levels = self.pyramid(pos);
        let name = |id: Option<i32>| id.and_then(|id| self.data.effects.get(id as usize)).map(|e| e.name.clone());
        let (first, second) = (name(primary), name(secondary));
        let known = |power: &String| POWERS.iter().take(levels as usize).any(|tier| tier.contains(&power.as_str()));
        let extra = |power: &String| levels >= 4 && (power == "regeneration" || Some(power) == first.as_ref());
        let fits = first.as_ref().is_some_and(known) && second.as_ref().is_none_or(extra);
        if window.grid[0].is_empty() || !fits {
            return;
        }
        if let Some(window) = &mut self.players[pid].window {
            window.grid[0].split(1);
        }
        let mut tag = Compound::new().with("Levels", levels);
        for (key, power) in [(PRIMARY, first), (SECONDARY, second)] {
            if let Some(power) = power {
                tag.put(key, format!("minecraft:{power}"));
            }
        }
        self.world.set_entity(pos, BlockEntity::Other(tag));
        self.beacons.insert(pos);
        self.sound("block.beacon.power_select", sound::BLOCKS, middle(pos), 1.0, 1.0);
    }

    pub fn tick_beacons(&mut self) {
        if !self.world.tick.is_multiple_of(80) {
            return;
        }
        for pos in self.beacons.iter().copied().collect::<Vec<_>>() {
            let Some(BlockEntity::Other(tag)) = self.world.entity(pos) else {
                self.beacons.remove(&pos);
                continue;
            };
            let power = |key| tag.string(key).and_then(|name| self.data.effect_id(name));
            let (primary, secondary) = (power(PRIMARY), power(SECONDARY));
            let levels = self.pyramid(pos);
            let Some(primary) = primary.filter(|_| levels > 0) else { continue };
            let double = levels >= 4 && secondary == Some(primary);
            let mut doses = vec![(primary, u8::from(double))];
            doses.extend(secondary.filter(|id| levels >= 4 && *id != primary).map(|id| (id, 0)));
            let reach = f64::from(levels * 10 + 10);
            let [x, y, z] = [pos.x, pos.y, pos.z].map(f64::from);
            let zone = Aabb { min: [x - reach, y - reach, z - reach], max: [x + 1.0 + reach, 1e6, z + 1.0 + reach] };
            for pid in self.players.local_ids() {
                let body = self.players[pid].body();
                if (0..3).all(|i| body.min[i] < zone.max[i] && body.max[i] > zone.min[i]) {
                    for (id, level) in &doses {
                        let effect = Effect::new((*id, (9 + levels * 2) * 20, *level));
                        self.add_effect(pid, Effect { ambient: true, ..effect }, 1.0, None);
                    }
                }
            }
            self.sound("block.beacon.ambient", sound::BLOCKS, middle(pos), 1.0, 1.0);
        }
    }

    // ---- Books ---------------------------------------------------------------------------

    /// Puts a book on a lectern or opens it. `false` if nothing happens.
    pub fn use_lectern(&mut self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        if self.data.prop(state, "has_book") == Some("true") {
            self.open_block(pid, pos, state);
            return true;
        }
        let item = self.players[pid].hand(false).clone();
        let books = self.data.tag("minecraft:item", "minecraft:lectern_books");
        if !books.contains(&item.id) || !self.may_edit(pid, pos) {
            return false;
        }
        self.world.place(pos, self.data.with(state, "has_book", "true"));
        let book = Nbt::Compound(item.with_count(1).to_nbt());
        self.world.set_entity(pos, BlockEntity::Other(Compound::new().with("Book", book).with("Page", 0)));
        self.consume(pid, false);
        self.sound("item.book.put", sound::BLOCKS, middle(pos), 1.0, 1.0);
        true
    }

    /// The book on a lectern
    pub fn lectern_book(&self, pos: BlockPos) -> Option<ItemStack> {
        let Some(BlockEntity::Other(tag)) = self.world.entity(pos) else { return None };
        tag.compound("Book").map(ItemStack::from_nbt).filter(|book| !book.is_empty())
    }

    /// Turns pages: 1 back, 2 forward, from 100 on directly. 3 takes the book.
    fn browse(&mut self, pid: Pid, pos: BlockPos, button: i32) {
        let Some(mut book) = self.lectern_book(pos) else { return };
        if button == 3 {
            if !self.may_edit(pid, pos) {
                return;
            }
            let state = self.world.block(pos);
            self.world.set_entity(pos, BlockEntity::Other(Compound::new()));
            let empty = self.world.flagged(state, "powered", false);
            self.world.place(pos, self.data.with(empty, "has_book", "false"));
            self.close_window(pid, true);
            if !self.players[pid].collect(&mut book) {
                self.throw(pid, book);
            }
            return;
        }
        let Some(BlockEntity::Other(tag)) = self.world.entity_mut(pos) else { return };
        let page = tag.int("Page").unwrap_or(0) as i32;
        let wanted = match button {
            1 => page - 1,
            2 => page + 1,
            100.. => button - 100,
            _ => return,
        };
        let (before, page) = (page, wanted.clamp(0, book.pages().max(1) as i32 - 1));
        tag.put("Page", page);
        if page == before {
            return;
        }
        // Every page turned gives a short signal.
        let state = self.world.block(pos);
        if !self.world.flag(state, "powered") {
            self.world.place(pos, self.world.flagged(state, "powered", true));
        }
        self.world.schedule(pos, 2, TickKind::Block);
        self.sound("item.book.page_turn", sound::BLOCKS, middle(pos), 1.0, 1.0);
    }

    /// The player wrote in a book and perhaps signed it.
    pub fn edit_book(&mut self, pid: Pid, slot: i32, pages: &[String], title: Option<&str>) {
        let slot = match slot {
            0..=8 => HOTBAR + slot as usize,
            40 => OFFHAND,
            _ => return,
        };
        let player = &mut self.players[pid];
        let author = player.name().to_owned();
        let book = &mut player.items[slot];
        if book.is_empty() || self.data.item(book.id).short_name() != "writable_book" {
            return;
        }
        match title.map(str::trim) {
            Some("") => {}
            Some(title) => book.sign_book(title, &author, pages),
            None => book.set_draft(pages),
        }
    }

    // ---- Cauldrons -----------------------------------------------------------------------

    /// Replaces one piece in the hand by something else.
    pub fn exchange(&mut self, pid: Pid, offhand: bool, mut item: ItemStack) {
        if self.players[pid].mode == GameMode::Creative {
            return;
        }
        let hand = self.players[pid].hand_mut(offhand);
        hand.split(1);
        if hand.is_empty() {
            *hand = item;
        } else if !self.players[pid].collect(&mut item) {
            self.throw(pid, item);
        }
    }

    fn water_bottle(&self) -> ItemStack {
        let mut bottle = ItemStack::new(self.data.item_id("potion").unwrap_or(0), 1);
        bottle.set_potion(self.data.registry_id("minecraft:potion", "minecraft:water").unwrap_or(0));
        bottle
    }

    /// Fills an empty bottle with the breath of the dragon. `false` if there is none nearby.
    fn fill_breath(&mut self, pid: Pid, offhand: bool) -> bool {
        let area = self.players[pid].body().grown([2.0; 3]);
        let breath = |i: &usize| match self.entities.get(*i).map(|e| &e.kind) {
            Some(Body::Prop(prop)) => matches!(&**prop, Prop::Cloud(cloud) if cloud.flask.is_none()),
            _ => false,
        };
        let Some(index) = self.props_near(area).find(breath) else { return false };
        if let Some(entity) = self.entities.get_mut(index)
            && let Body::Prop(prop) = &mut entity.kind
            && let Prop::Cloud(cloud) = &mut **prop
        {
            cloud.radius -= 0.5;
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
        }
        let breath = ItemStack::new(self.data.item_id("dragon_breath").unwrap_or(0), 1);
        self.exchange(pid, offhand, breath);
        self.sound("item.bottle.fill_dragonbreath", sound::NEUTRAL, self.players[pid].pos, 1.0, 1.0);
        true
    }

    /// Fills an empty bottle at a body of water. `false` if there is none.
    pub fn fill_bottle(&mut self, pid: Pid, offhand: bool) -> bool {
        if self.fill_breath(pid, offhand) {
            return true;
        }
        let player = &self.players[pid];
        let Some(hit) = self.world.raycast(player.eyes(), player.direction(), 4.5, Aim::Fluids) else { return false };
        let state = self.world.block(hit.pos);
        let source = self.data.fluid[usize::from(state)] == 1 && self.data.has(state, state_flags::FLUID_SOURCE);
        if !source && !self.world.waterlogged(state) {
            return false;
        }
        self.exchange(pid, offhand, self.water_bottle());
        self.sound("item.bottle.fill", sound::BLOCKS, middle(hit.pos), 1.0, 1.0);
        true
    }

    /// Fills, empties or washes in a cauldron. `false` if the item has no use there.
    pub fn use_cauldron(&mut self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let item = self.players[pid].hand(false).clone();
        let name = data.item(item.id).short_name();
        let content = data.block(state).short_name();
        let level = data.prop(state, "level").and_then(|l| l.parse::<i32>().ok()).unwrap_or(3);
        let vessel = |name: &str, level: i32| {
            let state = data.block_id(name).map_or(0, |id| data.blocks[usize::from(id)].default_state);
            data.with(state, "level", &level.to_string())
        };
        let lowered =
            || if level <= 1 { vessel("cauldron", 0) } else { data.with(state, "level", &(level - 1).to_string()) };
        let plain = |name: &str| ItemStack::new(data.item_id(name).unwrap_or(0), 1);
        let water = data.registry_id("minecraft:potion", "minecraft:water");
        let washable = content == "water_cauldron";
        let (next, left, sound) = match name {
            "water_bucket" => (vessel("water_cauldron", 3), plain("bucket"), "item.bucket.empty"),
            "lava_bucket" => (vessel("lava_cauldron", 3), plain("bucket"), "item.bucket.empty_lava"),
            "powder_snow_bucket" => {
                (vessel("powder_snow_cauldron", 3), plain("bucket"), "item.bucket.empty_powder_snow")
            }
            "bucket" if level == 3 => {
                let (full, sound) = match content {
                    "water_cauldron" => ("water_bucket", "item.bucket.fill"),
                    "lava_cauldron" => ("lava_bucket", "item.bucket.fill_lava"),
                    "powder_snow_cauldron" => ("powder_snow_bucket", "item.bucket.fill_powder_snow"),
                    _ => return false,
                };
                (vessel("cauldron", 0), plain(full), sound)
            }
            "glass_bottle" if washable => (lowered(), self.water_bottle(), "item.bottle.fill"),
            "potion" if water.is_some() && item.potion_kind() == water => {
                let next = match content {
                    "cauldron" => vessel("water_cauldron", 1),
                    "water_cauldron" if level < 3 => data.with(state, "level", &(level + 1).to_string()),
                    _ => return false,
                };
                (next, plain("glass_bottle"), "item.bottle.empty")
            }
            _ if washable && item.is_dyed() => {
                let mut clean = item.with_count(1);
                clean.clear_dye();
                (lowered(), clean, "")
            }
            _ if washable && name.ends_with("_banner") && item.patterns().is_some_and(|l| !l.is_empty()) => {
                let mut layers = item.patterns().unwrap_or_default();
                layers.pop();
                let mut clean = item.with_count(1);
                clean.set_patterns(&layers);
                (lowered(), clean, "")
            }
            _ if washable && name.ends_with("_shulker_box") => {
                let mut clean = item.with_count(1);
                clean.id = data.item_id("shulker_box").unwrap_or(clean.id);
                (lowered(), clean, "")
            }
            _ => return false,
        };
        if self.may_edit(pid, pos) {
            self.world.place(pos, next);
            self.exchange(pid, false, left);
            if !sound.is_empty() {
                self.sound(sound, sound::BLOCKS, middle(pos), 1.0, 1.0);
            }
        }
        true
    }
}
