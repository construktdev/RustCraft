//! Fensterlogik: was ein Klick in einem Inventar bewirkt.
//!
//! Der Server legt den Fensterinhalt auf ein [`Board`], laesst den Klick darauf wirken
//! und schreibt Geaendertes zurueck. Das Regelwerk kommt dadurch ohne Zugriff auf Welt
//! und Netzwerk aus.

use rc_data::GameData;
use rc_protocol::BlockPos;
use rc_world::ItemStack;

use crate::recipes::Recipes;

/// Plaetze des Spielerinventars in der Zaehlung des Inventarfensters:
/// 0 Ergebnis, 1-4 Handwerk, 5-8 Ruestung, 9-35 Rucksack, 36-44 Leiste, 45 Nebenhand
pub const SLOTS: usize = 46;
pub const ARMOR: usize = 5;
pub const MAIN: usize = 9;
pub const HOTBAR: usize = 36;
pub const OFFHAND: usize = 45;
const OUTSIDE: i16 = -999;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Das eigene Inventar
    Own,
    Crafting,
    /// Behaelter mit so vielen Reihen zu neun Plaetzen
    Chest(u8),
    Furnace(u8),
    /// Werfer und Spender
    Dispenser,
    Hopper,
    Shulker,
}

impl Kind {
    /// Plaetze vor dem Spielerinventar.
    pub fn size(self) -> usize {
        match self {
            Self::Own => 9,
            Self::Crafting => 10,
            Self::Chest(rows) => usize::from(rows) * 9,
            Self::Furnace(_) => 3,
            Self::Dispenser => 9,
            Self::Hopper => 5,
            Self::Shulker => 27,
        }
    }

    pub fn menu(self) -> &'static str {
        match self {
            Self::Own => "",
            Self::Crafting => "minecraft:crafting",
            Self::Chest(6) => "minecraft:generic_9x6",
            Self::Chest(_) => "minecraft:generic_9x3",
            Self::Furnace(1) => "minecraft:blast_furnace",
            Self::Furnace(2) => "minecraft:smoker",
            Self::Furnace(_) => "minecraft:furnace",
            Self::Dispenser => "minecraft:generic_3x3",
            Self::Hopper => "minecraft:hopper",
            Self::Shulker => "minecraft:shulker_box",
        }
    }
}

/// Geoeffnetes Fenster eines Spielers.
pub struct Window {
    pub id: i32,
    pub kind: Kind,
    /// Angeklickter Block und seine Art. Aendert sie sich, schliesst das Fenster.
    pub source: (BlockPos, u16),
    /// Bloecke mit dem Inhalt, bei Doppeltruhen zwei. Leer bei der Endertruhe.
    pub blocks: Vec<BlockPos>,
    /// Handwerksfeld samt Ergebnis, nur bei Werkbaenken
    pub grid: Vec<ItemStack>,
    pub shown: Vec<ItemStack>,
    pub values: [i32; 4],
}

/// Laufendes Verteilen durch Ziehen mit gedrueckter Taste.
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
    /// Inhalt des Fensters. Ausser beim eigenen Inventar folgt die Nebenhand als
    /// zusaetzlicher, im Fenster unsichtbarer Platz.
    pub slots: Vec<ItemStack>,
    pub cursor: ItemStack,
    pub creative: bool,
    /// Vom Spieler hinausgeworfene Stapel
    pub dropped: Vec<ItemStack>,
    /// Aus einem Ofen entnommene Stueckzahl
    pub smelted: i32,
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

    /// Erstes Feld und Breite des Handwerksfelds.
    fn grid(&self) -> Option<(usize, usize)> {
        match self.kind {
            Kind::Own => Some((1, 2)),
            Kind::Crafting => Some((1, 3)),
            _ => None,
        }
    }

    fn is_result(&self, slot: usize) -> bool {
        slot == 0 && self.grid().is_some()
    }

    fn is_output(&self, slot: usize) -> bool {
        self.is_result(slot) || slot == 2 && matches!(self.kind, Kind::Furnace(_))
    }

    /// Ruestungsplatz (0 Kopf bis 3 Fuesse), den dieses Item belegt.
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
            Kind::Shulker if slot < 27 => !self.data.item(item.id).name.ends_with("shulker_box"),
            _ => true,
        }
    }

    fn limit(&self, slot: usize, item: &ItemStack) -> i32 {
        let single = self.kind == Kind::Own && (ARMOR..ARMOR + 4).contains(&slot);
        if single { 1 } else { item.max_stack() }
    }

    /// Fluch der Bindung haelt Ruestung fest.
    fn locked(&self, slot: usize) -> bool {
        self.kind == Kind::Own
            && (ARMOR..ARMOR + 4).contains(&slot)
            && !self.creative
            && self.slots[slot].enchantments().iter().any(|(n, _)| *n == "minecraft:binding_curse")
    }

    pub fn refresh(&mut self) {
        if let Some((start, width)) = self.grid() {
            self.slots[0] = self.recipes.find(&self.slots[start..start + width * width], width);
        }
    }

    /// Verbraucht die Zutaten eines entnommenen Ergebnisses.
    fn craft(&mut self) {
        let Some((start, width)) = self.grid() else { return };
        for slot in start..start + width * width {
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

    /// Nimmt bis zu `amount` Stueck heraus, bei Ergebnissen immer alles.
    fn take(&mut self, slot: usize, amount: i32) -> ItemStack {
        if self.is_result(slot) {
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

    /// Verteilt einen Stapel auf einen Bereich: erst auffuellen, dann freie Plaetze.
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

    /// Verschiebt einen Stapel per Umschaltklick in den jeweils anderen Teil.
    fn quick_move(&mut self, slot: usize) {
        let (main, hotbar, end) = (self.main(), self.hotbar(), self.offhand());
        if self.is_result(slot) {
            // Das ganze Ergebnis muss unterkommen, sonst bleibt es liegen.
            let kind = self.slots[slot].id;
            while !self.slots[slot].is_empty() && self.slots[slot].id == kind {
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
                _ => self.shift(&mut item, 0..main, false),
            }
            if item.count == count {
                // Kein Platz drueben: zwischen Rucksack und Leiste tauschen.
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

    /// Tauscht mit einem Platz der Leiste (Tasten 1-9) oder der Nebenhand (F).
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
            // Belegter Platz und Ergebnisfeld: den alten Inhalt woanders unterbringen.
            self.slots[other] = self.take(slot, i32::MAX);
            let mut held = held;
            self.give(&mut held);
        }
    }

    fn shiftable(&self, slot: usize) -> bool {
        !self.slots[slot].is_empty() && self.slots[self.main()..self.offhand()].iter().any(ItemStack::is_empty)
    }

    /// Doppelklick: gleiche Stapel zum Mauszeiger holen, angebrochene zuerst.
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
                    // Ein einzelnes Feld ist ein gewoehnlicher Klick.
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
