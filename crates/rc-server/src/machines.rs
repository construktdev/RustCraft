//! What redstone sets off outside the blocks: plates feel who stands on them, dispensers throw things,
//! crafters craft, bells ring.

use rc_protocol::BlockPos;
use rc_world::ItemStack;
use rc_world::chunk::{BlockEntity, ChunkPos};

use crate::blocks::{Placing, face_of, opposite, step};
use crate::boss::Bolt;
use crate::cargo::Vessel;
use crate::entity::Kind;
use crate::missiles::{Arrow, Missile};
use crate::motion::Aabb;
use crate::packets::{self, sound};
use crate::props::{Load, Prop};
use crate::redstone::{Part, fill_level};
use crate::server::Server;
use crate::vibrations::frequency;
use crate::world::{Act, Pid, TickKind, Update};

/// Numbers under which clients know the sounds and particles of the machines
const CLICK: i32 = 1000;
const FAIL: i32 = 1001;
const LAUNCH: i32 = 1002;
const ROCKET: i32 = 1004;
const FIREBALL: i32 = 1018;
const CRAFTED: i32 = 1049;
const NOT_CRAFTED: i32 = 1050;
const GUST: i32 = 1051;
const SMOKE: i32 = 2000;
const PALE_SMOKE: i32 = 2010;
/// Scatter of dispensed things
const SPREAD: f64 = 0.017_227_5;
/// Ticks a crafter keeps its mouth open
const CHEWING: u64 = 6;

/// What becomes of a dispensed item
enum Outcome {
    /// Done with this sound, the rest goes back.
    Done(ItemStack, i32),
    /// It could not be used here and stays.
    Failed,
    /// It has no use of its own and is thrown out.
    Eject,
}

fn cube(pos: BlockPos) -> Aabb {
    let corner = [pos.x, pos.y, pos.z].map(f64::from);
    Aabb { min: corner, max: corner.map(|v| v + 1.0) }
}

fn vector(face: usize) -> [f64; 3] {
    let away = step(BlockPos::new(0, 0, 0), face);
    [away.x, away.y, away.z].map(f64::from)
}

/// Place on the front of a block from left to right
fn across(facing: usize, [x, _, z]: [f32; 3]) -> f32 {
    match facing {
        2 => 1.0 - x,
        3 => x,
        4 => z,
        _ => 1.0 - z,
    }
}

/// Strength a target gives for a hit: the closer to the center, the stronger.
fn accuracy(pos: BlockPos, at: [f64; 3], face: usize) -> u8 {
    let corner = [pos.x, pos.y, pos.z].map(f64::from);
    let depth = [1, 2, 0][face / 2];
    let off = (0..3).filter(|axis| *axis != depth).map(|axis| (at[axis] - corner[axis] - 0.5).abs());
    let off = off.fold(0.0, f64::max);
    ((15.0 * ((0.5 - off) / 0.5).clamp(0.0, 1.0)).ceil() as u8).max(1)
}

impl Server {
    pub fn act(&mut self, pos: BlockPos, act: Act) {
        let state = self.world.block(pos);
        match (act, self.world.part(state)) {
            (Act::Press, _) => self.weigh(pos),
            (Act::Dispense, Part::Dispenser) => self.dispense(pos, state),
            (Act::Craft, Part::Crafter) => self.craft(pos, state),
            (Act::Prime, Part::Tnt) if self.level.rules.tnt_explodes => {
                self.world.place(pos, 0);
                self.ignite_tnt(pos, 80, None);
                self.world.vibrate_block(pos, frequency::OPEN, false);
            }
            (Act::Ring, Part::Bell) => {
                self.ring(pos, state);
                self.world.vibrate_block(pos, frequency::CHANGE, false);
            }
            (Act::Note, Part::Note) => self.play_note(pos),
            (Act::Order, Part::Command) => self.run_order(pos, state),
            (Act::Haunt, _) => self.haunt(pos),
            _ => {}
        }
    }

    // ---- Doors, notes ----------------------------------------------------------------

    /// Sound of a door, trapdoor or gate in this state
    pub fn swing_sound(&self, state: u16) -> String {
        let name = self.data.block(state).short_name();
        let kind = match () {
            () if name.ends_with("fence_gate") => "fence_gate",
            () if name.ends_with("trapdoor") => "trapdoor",
            () => "door",
        };
        let wood = match name {
            n if n.starts_with("iron") => "iron_",
            n if n.starts_with("cherry") => "cherry_wood_",
            n if n.starts_with("bamboo") => "bamboo_wood_",
            n if n.starts_with("crimson") || n.starts_with("warped") => "nether_wood_",
            n if n.contains("copper") => "copper_",
            _ if kind == "fence_gate" => "",
            _ => "wooden_",
        };
        let action = if self.world.flag(state, "open") { "open" } else { "close" };
        format!("block.{wood}{kind}.{action}")
    }

    /// Lets a note block sound, unless something lies on it.
    pub fn play_note(&mut self, pos: BlockPos) {
        let state = self.world.block(pos);
        let instrument = self.data.prop(state, "instrument").unwrap_or("harp");
        let voice = match instrument {
            "zombie" | "skeleton" | "creeper" | "wither_skeleton" | "piglin" => {
                format!("block.note_block.imitate.{instrument}")
            }
            "dragon" => "block.note_block.imitate.ender_dragon".into(),
            "custom_head" => return,
            _ => format!("block.note_block.{instrument}"),
        };
        let head = voice.contains("imitate");
        if !head && !self.data.is_air(self.world.block(step(pos, 1))) {
            return;
        }
        let note = f32::from(self.world.number(state, "note"));
        let pitch = if head { 1.0 } else { 2f32.powf((note - 12.0) / 12.0) };
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        self.sound(&voice, 2, center, 3.0, pitch);
        let block = self.data.block_of[usize::from(state)];
        self.tracker.emit(ChunkPos::of(pos), &packets::block_event(pos, 0, 0, block));
        self.world.vibrate_block(pos, frequency::OPEN, false);
    }

    // ---- Plates, tripwires, detector rails ---------------------------------------------

    /// Looks for everyone who has stepped on something that reacts to it.
    pub fn tread(&mut self) {
        let mut found = Vec::new();
        let look = |server: &Self, body: Aabb, id: usize, found: &mut Vec<BlockPos>| {
            for pos in body.grown([-1e-5; 3]).blocks() {
                let state = server.world.block(pos);
                let idle = match server.world.part(state) {
                    Part::Plate | Part::Tripwire => !server.world.flag(state, "powered"),
                    Part::Scale => server.world.number(state, "power") == 0,
                    Part::DetectorRail => id != usize::MAX && !server.world.flag(state, "powered"),
                    Part::Button => id != usize::MAX && !server.world.flag(state, "powered"),
                    _ => false,
                };
                if idle {
                    found.push(pos);
                }
            }
        };
        for (_, player) in self.players.locals().filter(|(_, p)| p.present()) {
            look(self, player.body(), usize::MAX, &mut found);
        }
        for (index, entity) in self.entities.iter() {
            if !entity.dozes() && self.world.is_simulated(entity.cell) {
                look(self, entity.body(), index, &mut found);
            }
        }
        found.sort_unstable_by_key(|pos| (pos.y, pos.z, pos.x));
        found.dedup();
        for pos in found {
            self.weigh(pos);
        }
        self.light_ores();
    }

    /// Redstone ore glows under the feet of whoever walks on it.
    fn light_ores(&mut self) {
        let feet =
            |pos: [f64; 3]| BlockPos::new(pos[0].floor() as i32, (pos[1] - 0.01).floor() as i32, pos[2].floor() as i32);
        let players = self.players.locals().map(|(_, p)| p).filter(|p| p.present() && p.ground && !p.sneaking);
        let mobs = self.entities.iter().map(|(_, e)| e).filter(|e| e.ground && matches!(e.kind, Kind::Mob(_)));
        let under: Vec<BlockPos> = players.map(|p| feet(p.pos)).chain(mobs.map(|e| feet(e.pos))).collect();
        under.into_iter().for_each(|pos| self.light_ore(pos));
    }

    pub fn light_ore(&mut self, pos: BlockPos) {
        let state = self.world.block(pos);
        if self.world.part(state) == Part::Ore && !self.world.flag(state, "lit") {
            self.world.place(pos, self.world.flagged(state, "lit", true));
        }
    }

    /// Number of living creatures and of everything else in this area
    fn load_on(&self, area: Aabb) -> (usize, usize) {
        let mut living = self.players_near(area).len();
        let mut others = 0;
        for (_, index) in self.bodies_near(area) {
            match self.entities.get(index).map(|e| &e.kind) {
                Some(Kind::Mob(mob)) if mob.species.name != "bat" => living += 1,
                Some(Kind::Prop(prop)) if matches!(&**prop, Prop::Stand(stand) if !stand.marker) => living += 1,
                Some(Kind::Prop(prop)) if !matches!(**prop, Prop::Cart(_) | Prop::Boat(_)) => {}
                Some(Kind::Mob(_)) | None => {}
                Some(_) => others += 1,
            }
        }
        (living, others)
    }

    /// Checks who weighs on a plate, a tripwire, a button or a detector rail.
    pub fn weigh(&mut self, pos: BlockPos) {
        let state = self.world.block(pos);
        let part = self.world.part(state);
        let name = self.data.block(state).short_name();
        let was = self.world.flag(state, "powered");
        let [x, y, z] = [pos.x, pos.y, pos.z].map(f64::from);
        let plate = Aabb { min: [x + 0.0625, y, z + 0.0625], max: [x + 0.9375, y + 0.25, z + 0.9375] };
        let stone = name.contains("stone");
        match part {
            Part::Plate => {
                let (living, others) = self.load_on(plate);
                let on = living > 0 || !stone && others > 0;
                self.world.set(pos, self.world.flagged(state, "powered", on));
                if on {
                    self.world.schedule(pos, 20, TickKind::Block);
                }
                if on != was {
                    let kind = if stone { "stone_".into() } else { wood_sound(name) };
                    self.clack(pos, &format!("block.{kind}pressure_plate"), on);
                }
            }
            Part::Scale => {
                let (living, others) = self.load_on(plate);
                let most = if name.starts_with("light") { 15 } else { 150 };
                let power = ((living + others).min(most) * 15).div_ceil(most) as u8;
                let before = self.world.number(state, "power");
                self.world.set(pos, self.world.numbered(state, "power", power));
                if power > 0 {
                    self.world.schedule(pos, 10, TickKind::Block);
                }
                if (power > 0) != (before > 0) {
                    self.clack(pos, "block.metal_pressure_plate", power > 0);
                }
            }
            Part::Tripwire => {
                let (low, high) = if self.world.flag(state, "attached") { (0.0625, 0.156_25) } else { (0.0, 0.5) };
                let area = Aabb { min: [x, y + low, z], max: [x + 1.0, y + high, z + 1.0] };
                let bat = |index: usize| {
                    matches!(self.entities.get(index).map(|e| &e.kind),
                        Some(Kind::Mob(mob)) if mob.species.name == "bat")
                };
                let on = !self.players_near(area).is_empty()
                    || self.bodies_near(area).into_iter().any(|(_, index)| !bat(index));
                if on != was {
                    let next = self.world.flagged(state, "powered", on);
                    self.world.set(pos, next);
                    self.world.tell_hooks(pos, next);
                }
                if on {
                    self.world.schedule(pos, 10, TickKind::Block);
                }
            }
            Part::Button => {
                let area = knob(pos, self.data.prop(state, "face"), self.world.facing(state));
                let arrow = |index: usize| {
                    matches!(self.entities.get(index).map(|e| &e.kind),
                        Some(Kind::Missile(missile)) if missile.arrow.is_some())
                };
                // Only wooden buttons notice arrows.
                let on = !stone && self.bodies_near(area).into_iter().any(|(_, index)| arrow(index));
                if on != was {
                    self.world.set(pos, self.world.flagged(state, "powered", on));
                    let kind = if stone { "stone_".into() } else { wood_sound(name) };
                    self.clack(pos, &format!("block.{kind}button"), on);
                }
                if on {
                    self.world.schedule(pos, 30, TickKind::Block);
                }
            }
            Part::DetectorRail => self.weigh_carts(pos, state),
            _ => {}
        }
    }

    /// Clicks when something is pressed or released.
    fn clack(&mut self, pos: BlockPos, name: &str, on: bool) {
        let action = if on { "click_on" } else { "click_off" };
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        let pitch = if name.ends_with("button") { if on { 0.6 } else { 0.5 } } else { 1.0 };
        self.sound(&format!("{name}.{action}"), sound::BLOCKS, center, 0.3, pitch);
        self.world.vibrate_block(pos, if on { frequency::OPEN } else { frequency::CLOSE }, false);
    }

    fn weigh_carts(&mut self, pos: BlockPos, state: u16) {
        let area = cube(pos);
        let area = Aabb {
            min: [area.min[0] + 0.2, area.min[1], area.min[2] + 0.2],
            max: [area.max[0] - 0.2, area.max[1] - 0.2, area.max[2] - 0.2],
        };
        let carts: Vec<usize> = self.props_near(area).filter(|index| self.cart(*index)).collect();
        let on = !carts.is_empty();
        if on != self.world.flag(state, "powered") {
            self.world.set(pos, self.world.flagged(state, "powered", on));
        }
        let mut load = 0;
        for index in carts {
            if let Some(mut entity) = self.entities.take(index) {
                self.unpack(&mut entity);
                if let Kind::Prop(prop) = &entity.kind
                    && let Some(hull) = prop.hull().filter(|hull| !hull.items.is_empty())
                {
                    load = fill_level(hull.items.iter(), hull.items.len());
                }
                self.entities.put(index, entity);
            }
        }
        if on {
            self.world.schedule(pos, 20, TickKind::Block);
        }
        let before = if on { self.world.loads.insert(pos, load) } else { self.world.loads.remove(&pos) };
        if before != on.then_some(load) {
            self.world.fresh.push(Update::Measure(pos));
        }
    }

    fn cart(&self, index: usize) -> bool {
        matches!(self.entities.get(index).map(|e| &e.kind),
            Some(Kind::Prop(prop)) if matches!(**prop, Prop::Cart(_)))
    }

    /// A projectile hits a block that reacts to it.
    pub fn struck_block(&mut self, pos: BlockPos, face: usize, at: [f64; 3], arrow: bool) {
        let state = self.world.block(pos);
        match self.world.part(state) {
            Part::Target if !self.world.awaits_tick(pos) => {
                let power = accuracy(pos, at, face);
                self.world.place(pos, self.world.numbered(state, "power", power));
                self.world.schedule(pos, if arrow { 20 } else { 8 }, TickKind::Block);
            }
            Part::Bell => self.ring(pos, state),
            Part::Tripwire | Part::Button => self.weigh(pos),
            _ => {}
        }
    }

    // ---- By hand ---------------------------------------------------------------------

    /// A player starts to hit a block.
    pub fn touch_part(&mut self, pos: BlockPos, state: u16) {
        match self.world.part(state) {
            Part::Ore => self.light_ore(pos),
            Part::Note => self.play_note(pos),
            _ => {}
        }
    }

    /// A player clicks a component. `false` if nothing comes of it.
    pub fn use_part(&mut self, pid: Pid, pos: BlockPos, state: u16, face: usize, cursor: [f32; 3]) -> bool {
        let part = self.world.part(state);
        if part == Part::Ore {
            self.light_ore(pos);
            return false;
        }
        if part == Part::Command {
            let allowed = self.commands_blocks(pid);
            if allowed {
                self.open_order(pid, pos, state);
            }
            return allowed;
        }
        let books = self.data.block(state).short_name() == "chiseled_bookshelf";
        let known = matches!(
            part,
            Part::Wire | Part::Repeater | Part::Comparator | Part::Daylight | Part::Note | Part::Jukebox | Part::Shelf
        );
        if !known && !books || !self.may_edit(pid, pos) {
            return false;
        }
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        match part {
            Part::Wire => return self.world.turn_wire(pos, state),
            Part::Repeater => {
                let delay = self.world.number(state, "delay") % 4 + 1;
                self.world.place(pos, self.world.numbered(state, "delay", delay));
            }
            Part::Comparator => {
                let compare = self.data.prop(state, "mode") == Some("subtract");
                let next = self.data.with(state, "mode", if compare { "compare" } else { "subtract" });
                self.click_sound(Some(pid), "block.comparator.click", pos, 0.3, if compare { 0.5 } else { 0.55 });
                self.world.set(pos, next);
                self.world.refresh_comparator(pos, next);
            }
            Part::Daylight => {
                let next = self.world.flagged(state, "inverted", !self.world.flag(state, "inverted"));
                self.world.place(pos, next);
                self.measure_daylight(pos, next);
                self.world.vibrate(center, frequency::CHANGE, true);
            }
            Part::Note => {
                // Heads go on top of it.
                let item = self.players[pid].hand(false);
                let heads = self.data.tag("minecraft:item", "minecraft:noteblock_top_instruments");
                if face == 1 && heads.contains(&item.id) {
                    return false;
                }
                let note = (self.world.number(state, "note") + 1) % 25;
                self.world.place(pos, self.world.numbered(state, "note", note));
                self.play_note(pos);
            }
            Part::Jukebox => return self.use_jukebox(pid, pos, state),
            Part::Shelf => return self.use_shelf(pid, pos, state, face, cursor),
            _ => return self.use_bookshelf(pid, pos, state, face, cursor),
        }
        true
    }

    fn use_jukebox(&mut self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        if self.world.flag(state, "has_record") {
            let disc = match self.world.entity(pos) {
                Some(BlockEntity::Other(tag)) => tag.compound("RecordItem").map(ItemStack::from_nbt),
                _ => None,
            };
            self.load_jukebox(pos, ItemStack::EMPTY);
            self.drop_at(step(pos, 1), disc.unwrap_or_default());
            return true;
        }
        let disc = self.players[pid].hand(false).with_count(1);
        if disc.is_empty() || self.data.item(disc.id).song.is_none() {
            return false;
        }
        self.load_jukebox(pos, disc);
        self.consume(pid, false);
        self.world.vibrate_block(pos, frequency::CHANGE, true);
        true
    }

    /// Swaps what lies in a shelf with the hand, or a powered row of shelves with the hotbar.
    fn use_shelf(&mut self, pid: Pid, pos: BlockPos, state: u16, face: usize, cursor: [f32; 3]) -> bool {
        let facing = self.world.facing(state);
        if face != facing {
            return false;
        }
        let row = self.world.shelves(pos);
        if row.is_empty() {
            let slot = (across(facing, cursor) * 3.0).floor().clamp(0.0, 2.0) as usize;
            let Some(BlockEntity::Shelf(shelf)) = self.world.entity_mut(pos) else { return false };
            let hand = self.players[pid].hand_mut(false);
            if hand.is_empty() && shelf.items[slot].is_empty() {
                return false;
            }
            let name = match (hand.is_empty(), shelf.items[slot].is_empty()) {
                (true, _) => "block.shelf.take_item",
                (_, true) => "block.shelf.place_item",
                _ => "block.shelf.single_swap",
            };
            std::mem::swap(hand, &mut shelf.items[slot]);
            self.stocked(pos, slot);
            self.click_sound(None, name, pos, 1.0, 1.0);
            return true;
        }
        let first = 9 - row.len() * 3;
        let mut moved = false;
        for (i, at) in row.iter().enumerate() {
            let Some(BlockEntity::Shelf(shelf)) = self.world.entity_mut(*at) else { continue };
            for (slot, item) in shelf.items.iter_mut().enumerate() {
                let place = &mut self.players[pid].items[crate::inventory::HOTBAR + first + i * 3 + slot];
                moved |= !place.is_empty() || !item.is_empty();
                std::mem::swap(place, item);
            }
            self.stocked(*at, 0);
        }
        if moved {
            self.click_sound(None, "block.shelf.multi_swap", pos, 1.0, 1.0);
        }
        true
    }

    fn use_bookshelf(&mut self, pid: Pid, pos: BlockPos, state: u16, face: usize, cursor: [f32; 3]) -> bool {
        let facing = self.world.facing(state);
        if face != facing {
            return false;
        }
        let column = (across(facing, cursor) * 3.0).floor().clamp(0.0, 2.0) as usize;
        let slot = column + if cursor[1] >= 0.5 { 0 } else { 3 };
        let hand = self.players[pid].hand(false).clone();
        let fits = self.data.tag("minecraft:item", "minecraft:bookshelf_books").contains(&hand.id);
        let Some(BlockEntity::Books(books)) = self.world.entity_mut(pos) else { return false };
        let (book, action) = if books.items[slot].is_empty() {
            if !fits {
                return false;
            }
            books.items[slot] = hand.with_count(1);
            (hand, "insert")
        } else {
            (std::mem::take(&mut books.items[slot]), "pickup")
        };
        self.stocked(pos, slot);
        let enchanted = if self.data.item(book.id).short_name() == "enchanted_book" { ".enchanted" } else { "" };
        self.click_sound(None, &format!("block.chiseled_bookshelf.{action}{enchanted}"), pos, 1.0, 1.0);
        if action == "insert" {
            self.consume(pid, false);
        } else {
            let mut book = book;
            if !self.players[pid].collect(&mut book) {
                self.throw(pid, book);
            }
        }
        self.world.vibrate_block(pos, frequency::CHANGE, true);
        true
    }

    // ---- Daylight --------------------------------------------------------------------

    pub fn tick_daylight(&mut self) {
        if !self.world.tick.is_multiple_of(20) {
            return;
        }
        for pos in self.world.daylight.iter().copied().collect::<Vec<_>>() {
            match self.world.get(pos) {
                Some(state) if self.world.part(state) == Part::Daylight => self.measure_daylight(pos, state),
                _ => _ = self.world.daylight.remove(&pos),
            }
        }
    }

    pub fn measure_daylight(&mut self, pos: BlockPos, state: u16) {
        let sky = self.brightness(pos).0 - self.darkness();
        let power = if self.world.flag(state, "inverted") {
            15 - sky
        } else if sky > 0 {
            let angle = sun_angle(self.level.clock);
            let noon = if angle < std::f64::consts::PI { 0.0 } else { std::f64::consts::TAU };
            (f64::from(sky) * (angle + (noon - angle) * 0.2).cos()).round() as i32
        } else {
            0
        };
        let next = self.world.numbered(state, "power", power.clamp(0, 15) as u8);
        if next != state {
            self.world.place(pos, next);
        }
    }

    // ---- Crafters --------------------------------------------------------------------

    fn craft(&mut self, pos: BlockPos, state: u16) {
        let Some(BlockEntity::Crafter(crafter)) = self.world.entity(pos) else { return };
        let grid = crafter.items.clone();
        let result = self.recipes.make(&grid, 3);
        if result.is_empty() {
            self.tracker.emit(ChunkPos::of(pos), &packets::level_event(NOT_CRAFTED, pos, 0));
            return;
        }
        let kept = crate::crafts::template(&grid).filter(|_| self.recipes.find(&grid, 3).is_empty());
        let mut rests = Vec::new();
        if let Some(BlockEntity::Crafter(crafter)) = self.world.entity_mut(pos) {
            crafter.busy = CHEWING as i32;
            for (slot, item) in crafter.items.iter_mut().enumerate().filter(|(_, item)| !item.is_empty()) {
                if Some(slot) == kept {
                    rests.push(item.with_count(1));
                }
                let rest = self.data.item(item.id).remainder;
                if rest > 0 {
                    rests.push(ItemStack::new(rest, 1));
                }
                item.split(1);
            }
        }
        self.world.chewing.push((pos, self.world.tick + CHEWING));
        self.world.set(pos, self.world.flagged(state, "crafting", true));
        self.world.measure(pos);
        let front = self.data.prop(state, "orientation").and_then(|o| o.split('_').next()).map_or(2, face_of);
        for item in std::iter::once(result).chain(rests) {
            let rest = match self.vessel_at(step(pos, front)) {
                Some(vessel) => self.insert(&vessel, opposite(front), item),
                None => item,
            };
            if !rest.is_empty() {
                self.eject(pos, front, rest);
                self.tracker.emit(ChunkPos::of(pos), &packets::level_event(CRAFTED, pos, 0));
                self.tracker.emit(ChunkPos::of(pos), &packets::level_event(PALE_SMOKE, pos, front as i32));
            }
        }
        self.world.vibrate_block(pos, frequency::OPEN, false);
    }

    /// Closes the mouths of crafters.
    pub fn tick_crafters(&mut self) {
        let tick = self.world.tick;
        let (done, open) = std::mem::take(&mut self.world.chewing).into_iter().partition(|(_, end)| *end <= tick);
        self.world.chewing = open;
        let done: Vec<(BlockPos, u64)> = done;
        for (pos, _) in done {
            let state = self.world.block(pos);
            if self.world.part(state) == Part::Crafter {
                if let Some(BlockEntity::Crafter(crafter)) = self.world.entity_mut(pos) {
                    crafter.busy = 0;
                }
                self.world.set(pos, self.world.flagged(state, "crafting", false));
            }
        }
    }

    // ---- Dispensers and droppers ---------------------------------------------------------

    /// Throws an item out of an opening.
    fn eject(&mut self, pos: BlockPos, facing: usize, stack: ItemStack) {
        let away = vector(facing);
        let corner = [pos.x, pos.y, pos.z].map(f64::from);
        let mut at: [f64; 3] = std::array::from_fn(|i| corner[i] + 0.5 + away[i] * 0.7);
        at[1] -= if facing < 2 { 0.125 } else { 0.156_25 };
        let speed = self.rng.f64() * 0.1 + 0.2;
        let mut sway = || SPREAD * 6.0 * (self.rng.f64() - self.rng.f64());
        let velocity = [away[0] * speed + sway(), 0.2 + sway(), away[2] * speed + sway()];
        self.spawn(Kind::Item { stack, delay: 10 }, at, velocity);
    }

    fn dispense(&mut self, pos: BlockPos, state: u16) {
        let facing = self.world.facing(state);
        let dropper = self.data.block(state).short_name() == "dropper";
        let filled = self.world.entity(pos).map_or(&[][..], BlockEntity::slots);
        let filled: Vec<usize> = (0..filled.len()).filter(|slot| !filled[*slot].is_empty()).collect();
        let chunk = ChunkPos::of(pos);
        self.world.vibrate_block(pos, frequency::OPEN, false);
        if filled.is_empty() {
            self.tracker.emit(chunk, &packets::level_event(FAIL, pos, 0));
            return;
        }
        let slot = filled[self.rng.below(filled.len() as u32) as usize];
        let Some(entity) = self.world.entity_mut(pos) else { return };
        let mut stack = std::mem::take(&mut entity.slots_mut()[slot]);
        let mut event = CLICK;
        if dropper {
            if let Some(vessel) = self.vessel_at(step(pos, facing)) {
                let one = stack.split(1);
                let rest = self.insert(&vessel, opposite(facing), one.clone());
                if !rest.is_empty() {
                    if stack.is_empty() { stack = one } else { stack.count += 1 }
                }
                self.refill(pos, slot, stack);
                return;
            }
            let one = stack.split(1);
            self.eject(pos, facing, one);
        } else {
            match self.apply(pos, facing, &stack) {
                Outcome::Eject => {
                    let one = stack.split(1);
                    self.eject(pos, facing, one);
                }
                Outcome::Failed => event = FAIL,
                Outcome::Done(rest, sound) => {
                    event = sound;
                    stack.split(1);
                    if stack.is_empty() {
                        stack = rest;
                    } else if !rest.is_empty() {
                        // It goes into another slot, or out if there is none.
                        let rest = self.insert(&Vessel::Blocks(vec![pos]), 1, rest);
                        if !rest.is_empty() {
                            self.eject(pos, facing, rest);
                        }
                    }
                }
            }
        }
        self.refill(pos, slot, stack);
        self.tracker.emit(chunk, &packets::level_event(event, pos, 0));
        self.tracker.emit(chunk, &packets::level_event(SMOKE, pos, facing as i32));
    }

    fn refill(&mut self, pos: BlockPos, slot: usize, stack: ItemStack) {
        if let Some(entity) = self.world.entity_mut(pos) {
            entity.slots_mut()[slot] = stack;
        }
        self.world.measure(pos);
    }

    /// Shoots a projectile out of a dispenser.
    fn fire(&mut self, pos: BlockPos, facing: usize, kind: &str, item: ItemStack, speed: f64, spread: f64) {
        let Some(id) = self.data.registry_id("minecraft:entity_type", &format!("minecraft:{kind}")) else { return };
        let away = vector(facing);
        let corner = [pos.x, pos.y, pos.z].map(f64::from);
        let bolt = match kind {
            "small_fireball" => Some(Bolt::Ember),
            "wind_charge" => Some(Bolt::Gust),
            _ => None,
        };
        let reach = if bolt.is_some() { 1.0 } else { 0.7 };
        let lift = if bolt.is_some() { 0.0 } else { 0.1 };
        let at = [
            corner[0] + 0.5 + away[0] * reach,
            corner[1] + 0.5 + away[1] * reach + lift,
            corner[2] + 0.5 + away[2] * reach,
        ];
        let velocity = away.map(|v| (v + SPREAD * spread * (self.rng.f64() - self.rng.f64())) * speed);
        let arrow = kind.ends_with("arrow").then(|| Arrow { damage: 2.0, keep: true, ..Arrow::default() });
        self.spawn(Kind::Missile(Box::new(Missile { owner: -1, kind: id, item, arrow, bolt })), at, velocity);
    }

    /// What a dispenser does with this item.
    fn apply(&mut self, pos: BlockPos, facing: usize, stack: &ItemStack) -> Outcome {
        let data = self.data;
        let info = data.item(stack.id);
        let name = info.short_name();
        let item = stack.with_count(1);
        let front = step(pos, facing);
        let there = self.world.block(front);
        let block = data.block_of[usize::from(there)];
        let there_name = data.block(there).short_name();
        let used = |event: i32| Outcome::Done(ItemStack::EMPTY, event);
        let plain = |name: &str| ItemStack::new(data.item_id(name).unwrap_or(0), 1);
        let center = [f64::from(front.x) + 0.5, f64::from(front.y), f64::from(front.z) + 0.5];
        let worn = |mut item: ItemStack| {
            item.wear(data, 1);
            item
        };
        match name {
            "arrow" | "tipped_arrow" | "spectral_arrow" => {
                let kind = if name == "spectral_arrow" { name } else { "arrow" };
                self.fire(pos, facing, kind, item, 1.1, 6.0);
                used(LAUNCH)
            }
            "egg" | "blue_egg" | "brown_egg" | "snowball" => {
                self.fire(pos, facing, if name == "snowball" { name } else { "egg" }, item, 1.1, 6.0);
                used(LAUNCH)
            }
            "splash_potion" | "lingering_potion" | "experience_bottle" => {
                self.fire(pos, facing, name, item, 1.375, 3.0);
                used(LAUNCH)
            }
            "fire_charge" => {
                self.fire(pos, facing, "small_fireball", item, 1.0, 6.666_666_5);
                used(FIREBALL)
            }
            "wind_charge" => {
                self.fire(pos, facing, name, item, 1.0, 6.666_666_5);
                used(GUST)
            }
            "firework_rocket" => {
                let away = vector(facing);
                let corner = [pos.x, pos.y, pos.z].map(f64::from);
                let at = std::array::from_fn(|i| corner[i] + 0.5 + away[i] * 0.6);
                self.launch_rocket(-1, item, at, away.map(|v| v * 0.5), None, true);
                used(ROCKET)
            }
            "tnt" => {
                self.ignite_tnt(front, 80, None);
                used(CLICK)
            }
            "water_bucket" | "lava_bucket" => {
                let water = name == "water_bucket";
                if water && self.world.dim.is_hot() {
                    self.world.pour(front, data.known.water);
                } else if water && self.tables.of(data, there).waterloggable && !self.world.waterlogged(there) {
                    self.world.place(front, self.world.flagged(there, "waterlogged", true));
                } else if data.is_air(there) || data.has(there, rc_data::state_flags::REPLACEABLE) {
                    self.world.place(front, if water { data.known.water } else { data.known.lava });
                } else {
                    return Outcome::Eject;
                }
                Outcome::Done(plain("bucket"), CLICK)
            }
            "bucket" => {
                let source = data.has(there, rc_data::state_flags::FLUID_SOURCE);
                let filled = match data.fluid[usize::from(there)] {
                    _ if there_name == "powder_snow" => "powder_snow_bucket",
                    1 if source => "water_bucket",
                    2 if source => "lava_bucket",
                    _ if self.world.waterlogged(there) => "water_bucket",
                    _ => return Outcome::Eject,
                };
                let dry = self.world.waterlogged(there);
                self.world.place(front, if dry { self.world.flagged(there, "waterlogged", false) } else { 0 });
                Outcome::Done(plain(filled), CLICK)
            }
            "powder_snow_bucket" => {
                let Some(snow) = data.parse_state("powder_snow").filter(|_| data.is_air(there)) else {
                    return Outcome::Eject;
                };
                self.world.place(front, snow);
                Outcome::Done(plain("bucket"), CLICK)
            }
            "flint_and_steel" => {
                if there_name == "tnt" {
                    self.act(front, Act::Prime);
                } else if data.prop(there, "lit") == Some("false")
                    && (there_name.contains("candle") || there_name.ends_with("campfire"))
                    && !self.world.waterlogged(there)
                {
                    self.world.place(front, self.world.flagged(there, "lit", true));
                } else if !self.world.kindle(front, &mut self.rng) {
                    return Outcome::Failed;
                }
                Outcome::Done(worn(item), CLICK)
            }
            "bone_meal" => {
                if !self.world.fertilize(&self.tables, front, &mut self.rng) {
                    return Outcome::Failed;
                }
                self.tracker.emit(ChunkPos::of(front), &packets::level_event(1505, front, 15));
                used(CLICK)
            }
            "honeycomb" => {
                let Some(waxed) = self.tables.waxed[usize::from(block)] else { return Outcome::Eject };
                for at in self.world.transform(front, waxed) {
                    self.tracker.emit(ChunkPos::of(at), &packets::level_event(3003, at, 0));
                }
                used(CLICK)
            }
            "glowstone" => {
                let charges = self.world.number(there, "charges");
                if there_name != "respawn_anchor" {
                    return Outcome::Eject;
                }
                if charges >= 4 {
                    return Outcome::Failed;
                }
                self.world.place(front, self.world.numbered(there, "charges", charges + 1));
                self.sound("block.respawn_anchor.charge", sound::BLOCKS, center, 1.0, 1.0);
                used(CLICK)
            }
            "shears" => {
                if self.world.number(there, "honey_level") == 5 {
                    self.world.place(front, self.world.numbered(there, "honey_level", 0));
                    self.drop_at(front, ItemStack::new(data.item_id("honeycomb").unwrap_or(0), 3));
                    self.sound("block.beehive.shear", sound::BLOCKS, center, 1.0, 1.0);
                    return Outcome::Done(worn(item), CLICK);
                }
                let sheep = self.mobs_near(cube(front)).into_iter().find(|index| self.shear(*index));
                if sheep.is_some() { Outcome::Done(worn(item), CLICK) } else { Outcome::Failed }
            }
            "glass_bottle" => {
                if self.world.number(there, "honey_level") == 5 {
                    self.world.place(front, self.world.numbered(there, "honey_level", 0));
                    return Outcome::Done(plain("honey_bottle"), CLICK);
                }
                if data.fluid[usize::from(there)] != 1 {
                    return Outcome::Eject;
                }
                let mut bottle = plain("potion");
                bottle.set_potion(data.registry_id("minecraft:potion", "minecraft:water").unwrap_or(0));
                Outcome::Done(bottle, CLICK)
            }
            "potion" => {
                let water = data.registry_id("minecraft:potion", "minecraft:water");
                let soaks = data.block_set("convertable_to_mud").contains(block);
                let Some(mud) = data.parse_state("mud").filter(|_| soaks && item.potion_kind() == water) else {
                    return Outcome::Eject;
                };
                self.world.place(front, mud);
                self.sound("item.bottle.empty", sound::BLOCKS, center, 1.0, 1.0);
                Outcome::Done(plain("glass_bottle"), CLICK)
            }
            "armor_stand" => {
                if self.world.collides(Aabb::standing(center, 0.5, 1.975)) {
                    return Outcome::Eject;
                }
                let yaw = [0.0, 0.0, 180.0, 0.0, 90.0, 270.0][facing];
                let spawned = Prop::by_name(name).and_then(|stand| self.spawn_prop(stand, center, yaw));
                if spawned.is_some() { used(CLICK) } else { Outcome::Eject }
            }
            _ if name.ends_with("minecart") => self.dispense_cart(front, name),
            _ if crate::boats::is_boat(name) => {
                let wet = |at: BlockPos| data.fluid[usize::from(self.world.block(at))] == 1;
                let lift = match () {
                    () if wet(front) => 1.0,
                    () if data.is_air(there) && wet(step(front, 0)) => 0.0,
                    () => return Outcome::Eject,
                };
                let Some(boat) = crate::boats::Boat::by_name(name) else { return Outcome::Eject };
                let away = vector(facing);
                let at = [center[0] + away[0] * 0.2, center[1] + lift, center[2] + away[2] * 0.2];
                let yaw = [0.0, 0.0, 180.0, 0.0, 90.0, 270.0][facing];
                self.spawn_prop(Prop::Boat(boat), at, yaw);
                used(CLICK)
            }
            _ if let Some(species) = name.strip_suffix("_spawn_egg").and_then(crate::species::by_name) => {
                self.spawn_mob(species, center, |_| {});
                used(CLICK)
            }
            _ if name.ends_with("shulker_box") => self.dispense_block(front, facing, &item),
            _ if matches!(name, "carved_pumpkin" | "wither_skeleton_skull") && self.awakens(front, &item) => {
                used(CLICK)
            }
            _ if info.equip.is_some() => {
                if self.dress(front, &item) {
                    used(CLICK)
                } else {
                    Outcome::Eject
                }
            }
            _ => Outcome::Eject,
        }
    }

    /// Shears a sheep. `false` if there is nothing to shear.
    fn shear(&mut self, index: usize) -> bool {
        let Some(entity) = self.entities.get_mut(index) else { return false };
        let (id, cell, pos) = (entity.id, entity.cell, entity.pos);
        let Kind::Mob(mob) = &mut entity.kind else { return false };
        if mob.species.name != "sheep" || mob.sheared || mob.baby() || !mob.alive() {
            return false;
        }
        mob.sheared = true;
        let (color, meta) = (mob.look as usize & 15, mob.metadata(id));
        self.tracker.emit(cell, &meta);
        self.world.touch(cell);
        self.fleece(pos, color);
        true
    }

    fn dispense_cart(&mut self, front: BlockPos, name: &str) -> Outcome {
        let below = step(front, 0);
        let on = |at: BlockPos| crate::rails::shape(self.data, self.world.block(at));
        let (at, shape) = match (on(front), on(below)) {
            (Some(shape), _) => (front, shape),
            (None, Some(shape)) if self.data.is_air(self.world.block(front)) => (below, shape),
            _ => return Outcome::Eject,
        };
        let Some(cart) = Prop::by_name(name) else { return Outcome::Eject };
        let rise = if shape.is_slope() { 0.5 } else { 0.0 };
        let at = [f64::from(at.x) + 0.5, f64::from(at.y) + 0.0625 + rise, f64::from(at.z) + 0.5];
        self.spawn_prop(cart, at, 0.0);
        Outcome::Done(ItemStack::EMPTY, CLICK)
    }

    fn dispense_block(&mut self, front: BlockPos, facing: usize, item: &ItemStack) -> Outcome {
        let Some(block) = self.data.item(item.id).block else { return Outcome::Eject };
        let open = |at: BlockPos| self.data.is_air(self.world.block(at));
        if !open(front) {
            return Outcome::Failed;
        }
        // It stands on the ground if there is any, otherwise it sticks to the dispenser.
        let face = if open(step(front, 0)) { facing } else { 1 };
        let placing = Placing {
            clicked: step(front, opposite(face)),
            face,
            cursor: [0.5; 3],
            yaw: 0.0,
            pitch: 0.0,
            sneaking: false,
        };
        let parts = self.world.placement(&self.tables, block, None, &placing);
        let Some((at, state)) = parts.and_then(|parts| parts.first().copied()) else { return Outcome::Failed };
        self.world.place(at, state);
        if let Some(entity) = BlockEntity::from_item(self.data.block(state).short_name(), item) {
            self.world.set_entity(at, entity);
        }
        Outcome::Done(ItemStack::EMPTY, CLICK)
    }

    /// Sets the last block of a golem or wither. `false` if nothing comes of it.
    fn awakens(&mut self, front: BlockPos, item: &ItemStack) -> bool {
        let Some(block) = self.data.item(item.id).block.filter(|_| self.data.is_air(self.world.block(front))) else {
            return false;
        };
        let before = self.entities.len();
        self.world.place(front, self.data.blocks[usize::from(block)].default_state);
        self.awaken(front);
        if self.entities.len() == before {
            self.world.place(front, 0);
        }
        self.entities.len() != before
    }

    /// Puts armor on whoever stands in front of the dispenser.
    fn dress(&mut self, front: BlockPos, item: &ItemStack) -> bool {
        let Some(slot) = self.data.item(item.id).equip.as_deref() else { return false };
        let area = cube(front);
        if let Some(place) = ["head", "chest", "legs", "feet"].iter().position(|name| *name == slot) {
            for pid in self.players_near(area) {
                let worn = &mut self.players[pid].items[crate::inventory::ARMOR + place];
                if worn.is_empty() {
                    *worn = item.clone();
                    return true;
                }
            }
        }
        let place = ["mainhand", "offhand", "feet", "legs", "chest", "head"].iter().position(|name| *name == slot);
        let Some(place) = place else { return false };
        for index in self.props_near(area).collect::<Vec<_>>() {
            let Some(entity) = self.entities.get_mut(index) else { continue };
            let (id, cell) = (entity.id, entity.cell);
            if let Kind::Prop(prop) = &mut entity.kind
                && let Prop::Stand(stand) = &mut **prop
                && !stand.marker
                && stand.items[place].is_empty()
            {
                stand.items[place] = item.clone();
                self.tracker.emit(cell, &packets::equipment(id, &[(place as u8, item)]));
                self.world.touch(cell);
                return true;
            }
        }
        false
    }

    // ---- Activator rails ---------------------------------------------------------------

    /// A cart rolls over an activator rail.
    pub fn activate_cart(&mut self, entity: &mut crate::entity::Entity, on: bool) {
        let riders = entity.riders.clone();
        let (id, cell, pos) = (entity.id, entity.cell, entity.pos);
        let Kind::Prop(prop) = &mut entity.kind else { return };
        let Prop::Cart(cart) = &mut **prop else { return };
        match cart.load {
            Load::Hopper => cart.locked = on,
            Load::Command if on => self.call_cart(id, &mut cart.ready),
            Load::Tnt if on && cart.fuse < 0 => {
                cart.fuse = 80;
                self.tracker.emit(cell, &packets::entity_event(id, 10));
                self.sound("entity.tnt.primed", sound::BLOCKS, pos, 1.0, 1.0);
            }
            Load::None if on => {
                if cart.hurt == 0 {
                    (cart.hurt, cart.side, cart.damage) = (10, -cart.side, 50.0);
                    let meta = entity.metadata();
                    self.tracker.emit(cell, &meta);
                }
                for rider in riders {
                    self.throw_off(entity, rider);
                }
            }
            _ => {}
        }
    }
}

/// Space a button takes up
fn knob(pos: BlockPos, base: Option<&str>, facing: usize) -> Aabb {
    let corner = [pos.x, pos.y, pos.z].map(f64::from);
    let (mut min, mut max) = ([0.3125, 0.375, 0.3125], [0.6875, 0.625, 0.6875]);
    let face = match base {
        Some("floor") => 1,
        Some("ceiling") => 0,
        _ => facing,
    };
    let depth = [1, 2, 0][face / 2];
    if depth == 1 {
        let across = [2, 0][usize::from(facing >= 4)];
        (min[across], max[across]) = (0.375, 0.625);
    }
    (min[depth], max[depth]) = if face % 2 == 1 { (0.0, 0.125) } else { (0.875, 1.0) };
    Aabb { min: std::array::from_fn(|i| corner[i] + min[i]), max: std::array::from_fn(|i| corner[i] + max[i]) }
}

/// First part of the sound names of wooden plates and buttons
pub fn wood_sound(name: &str) -> String {
    match name {
        n if n.starts_with("cherry") => "cherry_wood_",
        n if n.starts_with("bamboo") => "bamboo_wood_",
        n if n.starts_with("crimson") || n.starts_with("warped") => "nether_wood_",
        _ => "wooden_",
    }
    .into()
}

/// Position of the sun, 0 at noon
fn sun_angle(clock: i64) -> f64 {
    let share = (clock as f64 / 24_000.0 - 0.25).rem_euclid(1.0);
    let even = 0.5 - (share * std::f64::consts::PI).cos() / 2.0;
    (share + (even - share) / 3.0) * std::f64::consts::TAU
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_reward_the_center() {
        let pos = BlockPos::new(0, 0, 0);
        assert_eq!(accuracy(pos, [0.5, 0.5, 0.0], 2), 15);
        assert_eq!(accuracy(pos, [0.0, 0.5, 0.0], 2), 1);
        assert_eq!(accuracy(pos, [0.25, 0.5, 0.0], 2), 8);
    }

    #[test]
    fn the_sun_is_highest_at_noon() {
        assert!(sun_angle(6000).abs() < 1e-9);
        assert!((sun_angle(18_000) - std::f64::consts::PI).abs() < 1e-9);
    }
}
