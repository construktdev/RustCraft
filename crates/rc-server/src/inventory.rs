//! Window logic: what a click in an inventory does.
//!
//! The server lays the window content on a [`Board`], lets the click act on it and writes back what
//! changed. The rules therefore get by without access to the world or the network.

use rc_data::GameData;
use rc_protocol::BlockPos;
use rc_world::ItemStack;

use crate::benches::{self, Bench, Work};
use crate::folk::Offer;
use crate::recipes::Recipes;

/// Slots of the player inventory as counted by the inventory window: 0 result, 1-4 crafting, 5-8
/// armor, 9-35 backpack, 36-44 hotbar, 45 off hand
pub const SLOTS: usize = 46;
pub const ARMOR: usize = 5;
pub const MAIN: usize = 9;
pub const HOTBAR: usize = 36;
pub const OFFHAND: usize = 45;
const OUTSIDE: i16 = -999;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// The player's own inventory
    Own,
    Crafting,
    /// Container with this many rows of nine slots
    Chest(u8),
    Furnace(u8),
    /// Dropper and dispenser
    Dispenser,
    Hopper,
    /// Nine slots that can be locked. The preview of the result follows after the player inventory.
    Crafter,
    Shulker,
    /// Saddle, body armor and this many columns of luggage
    Mount {
        columns: u8,
        gear: Gear,
    },
    /// Two inputs and the goods of a merchant
    Trade,
    Stonecutter,
    /// Template, item, material, result
    Smithing,
    /// Banner, dye, pattern, result
    Loom,
    Cartography,
    Anvil,
    Grindstone,
    /// Item and lapis lazuli
    Enchanting,
    /// Three bottles, ingredient, fuel
    Brewing,
    Beacon,
    /// Shows only the book, without the player inventory
    Lectern,
}

/// What an animal wears besides its saddle
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gear {
    None,
    Horse,
    Llama,
    Nautilus,
}

/// Offers of the merchant behind an open window
#[derive(Clone, Debug, Default)]
pub struct Deal {
    pub offers: Vec<Offer>,
    /// Offer the player selected in the list
    pub choice: usize,
    /// Offer whose goods are on display
    pub active: Option<usize>,
    /// Trades concluded by this click
    pub made: Vec<usize>,
}

impl Kind {
    /// Slots before the player inventory.
    pub fn size(self) -> usize {
        match self {
            Self::Own => 9,
            Self::Crafting => 10,
            Self::Chest(rows) => usize::from(rows) * 9,
            Self::Furnace(_) => 3,
            Self::Dispenser | Self::Crafter => 9,
            Self::Hopper => 5,
            Self::Shulker => 27,
            Self::Mount { columns, .. } => 2 + 3 * usize::from(columns),
            Self::Trade | Self::Cartography | Self::Anvil | Self::Grindstone => 3,
            Self::Stonecutter | Self::Enchanting => 2,
            Self::Smithing | Self::Loom => 4,
            Self::Brewing => 5,
            Self::Beacon | Self::Lectern => 1,
        }
    }

    pub fn menu(self) -> &'static str {
        match self {
            // The window of a mount has a packet of its own.
            Self::Own | Self::Mount { .. } => "",
            Self::Trade => "minecraft:merchant",
            Self::Crafting => "minecraft:crafting",
            Self::Chest(6) => "minecraft:generic_9x6",
            Self::Chest(_) => "minecraft:generic_9x3",
            Self::Furnace(1) => "minecraft:blast_furnace",
            Self::Furnace(2) => "minecraft:smoker",
            Self::Furnace(_) => "minecraft:furnace",
            Self::Dispenser => "minecraft:generic_3x3",
            Self::Hopper => "minecraft:hopper",
            Self::Crafter => "minecraft:crafter_3x3",
            Self::Shulker => "minecraft:shulker_box",
            Self::Stonecutter => "minecraft:stonecutter",
            Self::Smithing => "minecraft:smithing",
            Self::Loom => "minecraft:loom",
            Self::Cartography => "minecraft:cartography_table",
            Self::Anvil => "minecraft:anvil",
            Self::Grindstone => "minecraft:grindstone",
            Self::Enchanting => "minecraft:enchantment",
            Self::Brewing => "minecraft:brewing_stand",
            Self::Beacon => "minecraft:beacon",
            Self::Lectern => "minecraft:lectern",
        }
    }

    /// Cell in which a result appears that takes its ingredients along
    pub fn result(self) -> Option<usize> {
        match self {
            Self::Own | Self::Crafting => Some(0),
            Self::Stonecutter => Some(1),
            Self::Trade | Self::Cartography | Self::Anvil | Self::Grindstone => Some(2),
            Self::Smithing | Self::Loom => Some(3),
            _ => None,
        }
    }

    /// Workplaces whose result follows from [`benches::result`]
    fn makes(self) -> bool {
        self.result().is_some() && !matches!(self, Self::Own | Self::Crafting | Self::Trade)
    }

    /// The content lies there only as long as the window is open.
    pub fn loose(self) -> bool {
        self != Self::Own && self.result().is_some() || matches!(self, Self::Enchanting | Self::Beacon)
    }

    /// Containers with a lid or at least with a sound on opening
    pub fn lidded(self) -> bool {
        matches!(self, Self::Chest(_) | Self::Dispenser | Self::Hopper | Self::Shulker)
    }
}

/// Open window of a player.
pub struct Window {
    pub id: i32,
    pub kind: Kind,
    /// Clicked block and its kind. If it changes, the window closes.
    pub source: (BlockPos, u16),
    /// Blocks with the content, two for double chests. Empty for the ender chest.
    pub blocks: Vec<BlockPos>,
    /// Entity that holds the content instead of a block
    pub host: Option<i32>,
    /// Selected offer of a merchant
    pub choice: usize,
    /// What only lies here while the window is open: crafting grid or goods for a merchant
    pub grid: Vec<ItemStack>,
    pub shown: Vec<ItemStack>,
    /// Values shown to the client, such as the progress of a furnace
    pub values: Vec<i32>,
    pub bench: Bench,
}

/// Distribution in progress by dragging with the button held down.
#[derive(Default, Debug)]
pub struct Drag {
    active: bool,
    kind: i8,
    slots: Vec<usize>,
}

pub struct Board<'a> {
    pub data: &'a GameData,
    pub recipes: &'a Recipes,
    pub kind: Kind,
    /// Content of the window. Except for the player's own inventory, the off hand follows as an
    /// additional slot that is invisible in the window.
    pub slots: Vec<ItemStack>,
    pub cursor: ItemStack,
    pub creative: bool,
    /// Stacks thrown out by the player
    pub dropped: Vec<ItemStack>,
    /// Number of pieces taken from a furnace
    pub smelted: i32,
    /// Item that was crafted in this click, and how many of it
    pub crafted: (i32, i32),
    pub deal: Deal,
    pub bench: Bench,
    pub work: Work,
}

impl Board<'_> {
    fn main(&self) -> usize {
        self.kind.size()
    }

    fn hotbar(&self) -> usize {
        self.main() + 27
    }

    fn offhand(&self) -> usize {
        self.hotbar() + 9
    }

    /// First cell and width of the crafting grid.
    pub fn grid(&self) -> Option<(usize, usize)> {
        match self.kind {
            Kind::Own => Some((1, 2)),
            Kind::Crafting => Some((1, 3)),
            _ => None,
        }
    }

    fn is_result(&self, slot: usize) -> bool {
        self.kind.result() == Some(slot)
    }

    fn is_output(&self, slot: usize) -> bool {
        self.is_result(slot) || slot == 2 && matches!(self.kind, Kind::Furnace(_))
    }

    /// Armor slot (0 head to 3 feet) this item occupies.
    fn armor_slot(&self, item: &ItemStack) -> Option<usize> {
        let slot = self.data.item(item.id).equip.as_deref()?;
        ["head", "chest", "legs", "feet"].iter().position(|name| *name == slot)
    }

    fn accepts(&self, slot: usize, item: &ItemStack) -> bool {
        if self.is_output(slot) {
            return false;
        }
        match self.kind {
            Kind::Own if (ARMOR..ARMOR + 4).contains(&slot) => self.armor_slot(item) == Some(slot - ARMOR),
            Kind::Furnace(_) if slot == 1 => {
                self.recipes.fuel(item.id) > 0 || self.data.item(item.id).short_name() == "bucket"
            }
            Kind::Mount { gear, .. } if slot < 2 => {
                let name = self.data.item(item.id).short_name();
                match gear {
                    Gear::Llama => slot == 1 && name.ends_with("_carpet"),
                    _ if slot == 0 => name == "saddle",
                    Gear::Horse => name.ends_with("_horse_armor"),
                    Gear::Nautilus => name.ends_with("_nautilus_armor"),
                    Gear::None => false,
                }
            }
            _ if slot < self.main() && (self.kind.makes() || self.kind.loose() || self.kind == Kind::Brewing) => {
                self.kind == Kind::Crafting || benches::accepts(self.data, self.kind, slot, item)
            }
            Kind::Crafter if slot < 9 => self.bench.closed >> slot & 1 == 0,
            Kind::Shulker if slot < 27 => !self.data.item(item.id).name.ends_with("shulker_box"),
            _ => true,
        }
    }

    fn limit(&self, slot: usize, item: &ItemStack) -> i32 {
        let single = match self.kind {
            Kind::Own => (ARMOR..ARMOR + 4).contains(&slot),
            Kind::Mount { .. } => slot < 2,
            Kind::Enchanting | Kind::Beacon => slot == 0,
            Kind::Brewing => slot < 3,
            _ => false,
        };
        if single { 1 } else { item.max_stack() }
    }

    /// Curse of binding holds armor in place.
    fn locked(&self, slot: usize) -> bool {
        self.kind == Kind::Own
            && (ARMOR..ARMOR + 4).contains(&slot)
            && !self.creative
            && self.slots[slot].enchantments().iter().any(|(n, _)| *n == "minecraft:binding_curse")
    }

    /// Puts the goods on display that match what lies on the table.
    fn display(&mut self) {
        let Deal { offers, choice, active, .. } = &mut self.deal;
        let (one, two) = (&self.slots[0], &self.slots[1]);
        let fits = |offer: &Offer| offer.pays(one, two) || offer.pays(two, one);
        *active = match offers.get(*choice).filter(|offer| fits(offer)) {
            Some(_) => Some(*choice),
            None if *choice == 0 => offers.iter().position(fits),
            None => None,
        };
        *active = active.filter(|i| !offers[*i].sold_out());
        self.slots[2] = active.map_or(ItemStack::EMPTY, |i| offers[i].gives.clone());
    }

    /// Takes the price of the displayed goods.
    fn settle(&mut self) {
        // Which offer is on display does not survive from one click to the next.
        self.display();
        let Some(index) = self.deal.active else { return };
        let offer = &mut self.deal.offers[index];
        let (first, second) = if offer.pays(&self.slots[0], &self.slots[1]) { (0, 1) } else { (1, 0) };
        self.slots[first].split(offer.price());
        self.slots[second].split(offer.also.map_or(0, |(_, count)| count));
        offer.uses += 1;
        self.deal.made.push(index);
        self.refresh();
    }

    /// The player clicked an offer in the list: lays the price on the table.
    pub fn select(&mut self, index: usize) {
        if self.kind != Kind::Trade || index >= self.deal.offers.len() {
            return;
        }
        self.deal.choice = index;
        let (main, end) = (self.main(), self.offhand());
        for slot in 0..2 {
            let mut item = std::mem::take(&mut self.slots[slot]);
            self.shift(&mut item, main..end, true);
            self.slots[slot] = item;
        }
        if self.slots[0].is_empty() && self.slots[1].is_empty() {
            let offer = self.deal.offers[index].clone();
            for source in main..end {
                let item = &self.slots[source];
                let slot = if offer.takes(item) {
                    0
                } else if !item.is_empty() && offer.also.is_some_and(|(id, _)| id == item.id) {
                    1
                } else {
                    continue;
                };
                let mut item = std::mem::take(&mut self.slots[source]);
                self.slots[slot].absorb(&mut item, 64);
                self.slots[source] = item;
            }
        }
        self.refresh();
    }

    pub fn refresh(&mut self) {
        if self.kind == Kind::Trade {
            self.display();
        }
        if let Some(slot) = self.kind.result().filter(|_| self.kind.makes()) {
            self.slots[slot] = benches::result(self.data, self.kind, &self.slots, &mut self.bench, self.creative);
        }
        if let Some((start, width)) = self.grid() {
            let grid = &self.slots[start..start + width * width];
            self.slots[0] = self.recipes.make(grid, width);
            if self.slots[0].is_empty() {
                self.slots[0] = benches::copy_map(self.data, &self.slots[start..start + width * width], &self.bench);
            }
        }
    }

    /// Uses up the ingredients of a result that was taken.
    fn craft(&mut self) {
        if self.kind == Kind::Trade {
            self.settle();
            return;
        }
        if self.grid().is_some() || matches!(self.kind, Kind::Smithing | Kind::Stonecutter) {
            let result = (0..self.slots.len()).find(|slot| self.is_result(*slot)).map(|slot| &self.slots[slot]);
            self.crafted = result.map_or((0, 0), |item| (item.id, self.crafted.1 + item.count));
        }
        if self.kind.makes() {
            benches::spend(self.data, self.kind, &mut self.slots, &self.bench, self.creative, &mut self.work);
            self.refresh();
            return;
        }
        let Some((start, width)) = self.grid() else { return };
        let template = crate::crafts::template(&self.slots[start..start + width * width]).map(|cell| start + cell);
        for slot in (start..start + width * width).filter(|slot| Some(*slot) != template) {
            let item = self.slots[slot].split(1);
            let remainder = self.data.item(item.id).remainder;
            if !item.is_empty() && remainder > 0 {
                let mut rest = ItemStack::new(remainder, 1);
                if !self.slots[slot].absorb(&mut rest, 64) {
                    self.give(&mut rest);
                }
            }
        }
        self.refresh();
    }

    fn give(&mut self, item: &mut ItemStack) {
        let main = self.main();
        self.shift(item, main..self.offhand(), false);
        if !item.is_empty() {
            self.dropped.push(std::mem::take(item));
        }
    }

    /// An anvil only hands over what the player can pay for.
    fn affordable(&self) -> bool {
        self.kind != Kind::Anvil || self.creative || self.bench.levels - self.work.levels >= self.bench.price
    }

    /// Takes out up to `amount` pieces, for results always everything.
    fn take(&mut self, slot: usize, amount: i32) -> ItemStack {
        if self.is_result(slot) {
            if !self.affordable() {
                return ItemStack::EMPTY;
            }
            let item = self.slots[slot].clone();
            if !item.is_empty() {
                self.craft();
            }
            return item;
        }
        let item = self.slots[slot].split(amount);
        if self.is_output(slot) {
            self.smelted += item.count;
        }
        item
    }

    /// Distributes a stack over a range: first fill up, then free slots.
    fn shift(&mut self, item: &mut ItemStack, range: std::ops::Range<usize>, reverse: bool) {
        let order: Vec<usize> = if reverse { range.rev().collect() } else { range.collect() };
        for fill in [true, false] {
            for slot in &order {
                if item.is_empty() {
                    return;
                }
                if self.slots[*slot].is_empty() != fill && self.accepts(*slot, item) {
                    let limit = self.limit(*slot, item);
                    self.slots[*slot].absorb(item, limit);
                }
            }
        }
    }

    /// Moves a stack to the respective other part by shift-click.
    fn quick_move(&mut self, slot: usize) {
        let (main, hotbar, end) = (self.main(), self.hotbar(), self.offhand());
        if self.is_result(slot) {
            // The entire result has to fit, otherwise it stays.
            let kind = self.slots[slot].id;
            while !self.slots[slot].is_empty() && self.slots[slot].id == kind && self.affordable() {
                let mut item = self.slots[slot].clone();
                let before = self.slots.clone();
                self.shift(&mut item, main..end, true);
                if !item.is_empty() {
                    self.slots = before;
                    break;
                }
                self.craft();
            }
            return;
        }
        let mut item = self.slots[slot].clone();
        let count = item.count;
        self.slots[slot] = ItemStack::EMPTY;
        if slot < main {
            self.shift(
                &mut item,
                main..end,
                self.is_output(slot) || matches!(self.kind, Kind::Chest(_) | Kind::Shulker),
            );
        } else {
            match self.kind {
                Kind::Own => {
                    let armor = self.armor_slot(&item).map(|a| ARMOR + a);
                    let shield = self.data.item(item.id).equip.as_deref() == Some("offhand");
                    if let Some(armor) = armor.filter(|a| self.slots[*a].is_empty()) {
                        self.shift(&mut item, armor..armor + 1, false);
                    } else if shield && slot != OFFHAND && self.slots[OFFHAND].is_empty() {
                        self.shift(&mut item, OFFHAND..OFFHAND + 1, false);
                    }
                }
                Kind::Crafting => self.shift(&mut item, 1..10, false),
                Kind::Furnace(kind) => {
                    if self.recipes.smelt(kind, item.id).is_some() {
                        self.shift(&mut item, 0..1, false);
                    } else if self.recipes.fuel(item.id) > 0 {
                        self.shift(&mut item, 1..2, false);
                    }
                }
                // Fuel and lapis lazuli have a place of their own that comes first.
                Kind::Brewing => {
                    self.shift(&mut item, 4..5, false);
                    self.shift(&mut item, 0..4, false);
                }
                Kind::Enchanting => {
                    self.shift(&mut item, 1..2, false);
                    if !self.accepts(1, &item) {
                        self.shift(&mut item, 0..1, false);
                    }
                }
                _ => self.shift(&mut item, 0..main, false),
            }
            if item.count == count {
                // No room over there: swap between backpack and hotbar.
                match slot {
                    s if s >= end => self.shift(&mut item, main..end, false),
                    s if s >= hotbar => self.shift(&mut item, main..hotbar, false),
                    _ => self.shift(&mut item, hotbar..end, false),
                }
            }
        }
        if self.is_output(slot) {
            self.smelted += count - item.count;
        }
        if self.slots[slot].is_empty() {
            self.slots[slot] = item;
        } else {
            self.give(&mut item);
        }
    }

    pub fn click(&mut self, slot: i16, button: i8, mode: i32, drag: &mut Drag) {
        if mode == 5 {
            self.drag(slot, button, drag);
            self.refresh();
            return;
        }
        *drag = Drag::default();
        if slot == OUTSIDE {
            if mode == 0 && !self.cursor.is_empty() {
                let amount = if button == 0 { self.cursor.count } else { 1 };
                let item = self.cursor.split(amount);
                self.dropped.push(item);
            }
            return;
        }
        let visible = if self.kind == Kind::Own { SLOTS } else { self.offhand() };
        let Some(slot) = usize::try_from(slot).ok().filter(|s| *s < visible) else { return };
        match mode {
            0 => self.pick(slot, button),
            1 if !self.locked(slot) && !self.slots[slot].is_empty() => self.quick_move(slot),
            2 => self.swap(slot, button),
            3 if self.creative && self.cursor.is_empty() && !self.slots[slot].is_empty() => {
                self.cursor = self.slots[slot].with_count(self.slots[slot].max_stack());
            }
            4 if self.cursor.is_empty() && !self.locked(slot) => {
                let amount = if button == 0 { 1 } else { self.slots[slot].count };
                let item = self.take(slot, amount);
                if !item.is_empty() {
                    self.dropped.push(item);
                }
            }
            6 => self.gather(slot, button),
            _ => {}
        }
        self.refresh();
    }

    fn pick(&mut self, slot: usize, button: i8) {
        let all = button == 0;
        if self.slots[slot].is_empty() {
            if !self.cursor.is_empty() && self.accepts(slot, &self.cursor) {
                let amount = if all { self.cursor.count } else { 1 }.min(self.limit(slot, &self.cursor));
                self.slots[slot] = self.cursor.split(amount);
            }
            return;
        }
        if self.locked(slot) {
            return;
        }
        if self.cursor.is_empty() {
            let count = self.slots[slot].count;
            self.cursor = self.take(slot, if all { count } else { (count + 1) / 2 });
        } else if self.accepts(slot, &self.cursor) {
            let limit = self.limit(slot, &self.cursor);
            if self.slots[slot].matches(&self.cursor) {
                let mut part = self.cursor.split(if all { self.cursor.count } else { 1 });
                self.slots[slot].absorb(&mut part, limit);
                self.cursor_back(part);
            } else if self.cursor.count <= limit {
                std::mem::swap(&mut self.slots[slot], &mut self.cursor);
            }
        } else if self.slots[slot].matches(&self.cursor)
            && self.slots[slot].count + self.cursor.count <= self.cursor.max_stack()
        {
            let taken = self.take(slot, i32::MAX);
            self.cursor.count += taken.count;
        }
    }

    fn cursor_back(&mut self, rest: ItemStack) {
        if self.cursor.is_empty() {
            self.cursor = rest;
        } else {
            self.cursor.count += rest.count;
        }
    }

    /// Swaps with a slot of the hotbar (keys 1-9) or the off hand (F).
    fn swap(&mut self, slot: usize, button: i8) {
        let other = match button {
            0..=8 => self.hotbar() + button as usize,
            40 => self.offhand(),
            _ => return,
        };
        if other == slot || self.locked(slot) {
            return;
        }
        let held = self.slots[other].clone();
        if held.is_empty() {
            let count = self.slots[slot].count;
            self.slots[other] = self.take(slot, count);
        } else if self.slots[slot].is_empty() {
            if self.accepts(slot, &held) {
                let limit = self.limit(slot, &held);
                self.slots[slot] = self.slots[other].split(limit);
            }
        } else if self.accepts(slot, &held) && held.count <= self.limit(slot, &held) {
            self.slots.swap(slot, other);
        } else if self.is_output(slot) && self.shiftable(slot) {
            // Occupied slot and result cell: put the old content elsewhere.
            self.slots[other] = self.take(slot, i32::MAX);
            let mut held = held;
            self.give(&mut held);
        }
    }

    fn shiftable(&self, slot: usize) -> bool {
        !self.slots[slot].is_empty() && self.slots[self.main()..self.offhand()].iter().any(ItemStack::is_empty)
    }

    /// Double-click: gather identical stacks on the cursor, partial ones first.
    fn gather(&mut self, slot: usize, button: i8) {
        if self.cursor.is_empty() || !self.slots[slot].is_empty() {
            return;
        }
        let max = self.cursor.max_stack();
        let count = if self.kind == Kind::Own { SLOTS } else { self.offhand() };
        let order: Vec<usize> = if button == 0 { (0..count).collect() } else { (0..count).rev().collect() };
        for full in [false, true] {
            for slot in &order {
                if self.cursor.count >= max {
                    return;
                }
                let item = &self.slots[*slot];
                let wanted = !item.is_empty() && item.matches(&self.cursor) && (full || item.count < max);
                if wanted && !self.is_result(*slot) && !self.locked(*slot) {
                    let taken = self.take(*slot, max - self.cursor.count);
                    self.cursor.count += taken.count;
                }
            }
        }
    }

    fn drag(&mut self, slot: i16, button: i8, drag: &mut Drag) {
        let (stage, kind) = (button & 3, button >> 2 & 3);
        match stage {
            0 if kind < 2 || kind == 2 && self.creative => *drag = Drag { active: true, kind, slots: Vec::new() },
            1 if drag.active && drag.kind == kind => {
                let visible = if self.kind == Kind::Own { SLOTS } else { self.offhand() };
                let Some(slot) = usize::try_from(slot).ok().filter(|s| *s < visible) else { return };
                let item = &self.slots[slot];
                let fits = (item.is_empty() || item.matches(&self.cursor)) && self.accepts(slot, &self.cursor);
                let enough = kind == 2 || self.cursor.count > drag.slots.len() as i32;
                if fits && enough && !drag.slots.contains(&slot) {
                    drag.slots.push(slot);
                }
            }
            2 if drag.active && drag.kind == kind => {
                let slots = std::mem::take(&mut drag.slots);
                *drag = Drag::default();
                match slots[..] {
                    [] => {}
                    // A single cell is an ordinary click.
                    [slot] if kind < 2 => self.pick(slot, kind),
                    _ if self.cursor.is_empty() => {}
                    _ => {
                        let each = match kind {
                            0 => self.cursor.count / slots.len() as i32,
                            1 => 1,
                            _ => self.cursor.max_stack(),
                        };
                        let source = self.cursor.clone();
                        for slot in slots {
                            let limit = self.limit(slot, &source);
                            let mut part = if kind == 2 { source.with_count(each) } else { self.cursor.split(each) };
                            self.slots[slot].absorb(&mut part, limit);
                            if kind != 2 && !part.is_empty() {
                                self.cursor_back(part);
                            }
                        }
                    }
                }
            }
            _ => *drag = Drag::default(),
        }
    }
}
