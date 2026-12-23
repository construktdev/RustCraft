//! Gegenstandsstapel samt Datenkomponenten.
//!
//! Komponenten bleiben in ihrer Netzwerkform gespeichert. Der Server muss dadurch
//! nicht jede Komponentenart kennen und gibt unbekannte unveraendert weiter.

use std::sync::OnceLock;

use rc_data::loot::{self, Drop, LootContext};
use rc_data::raw::Dose;
use rc_data::{GameData, Rng, data};
use rc_protocol::buf::{DecodeError, Result};
use rc_protocol::{Compound, Nbt, Reader, Text, Write};

/// Mehr Komponenten akzeptiert der Server je Stapel nicht.
const MAX_COMPONENTS: usize = 128;
const MAX_COMPONENT_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Components {
    /// Nach Kennung sortiert
    pub add: Vec<(i32, Box<[u8]>)>,
    pub remove: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ItemStack {
    pub id: i32,
    pub count: i32,
    pub components: Option<Box<Components>>,
}

/// Inhalt eines Tranks oder eines getraenkten Pfeils.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Potion {
    /// Eigene Farbe, sonst ergibt sie sich aus den Wirkungen
    pub color: Option<i32>,
    pub doses: Vec<Dose>,
}

/// Kennungen der Komponenten, die der Server selbst auswertet.
struct Ids {
    damage: i32,
    potion: i32,
    enchantments: i32,
    stored: i32,
    custom_name: i32,
    unbreakable: i32,
}

fn ids() -> &'static Ids {
    static IDS: OnceLock<Ids> = OnceLock::new();
    IDS.get_or_init(|| {
        let id = |name| data().registry_id("minecraft:data_component_type", name).unwrap_or(-1);
        Ids {
            damage: id("minecraft:damage"),
            potion: id("minecraft:potion_contents"),
            enchantments: id("minecraft:enchantments"),
            stored: id("minecraft:stored_enchantments"),
            custom_name: id("minecraft:custom_name"),
            unbreakable: id("minecraft:unbreakable"),
        }
    })
}

/// Komponenten, die der Server auch in der allgemein ueblichen Schreibweise speichert.
/// Andere Programme zeigen damit wenigstens Namen, Verzauberungen und Abnutzung an.
#[derive(Clone, Copy)]
enum Form {
    Number,
    Levels,
    Unit,
    Text,
    Texts,
    Potion,
}

fn readable() -> &'static [(i32, &'static str, Form)] {
    static FORMS: OnceLock<Vec<(i32, &'static str, Form)>> = OnceLock::new();
    FORMS.get_or_init(|| {
        [
            ("minecraft:damage", Form::Number),
            ("minecraft:repair_cost", Form::Number),
            ("minecraft:enchantments", Form::Levels),
            ("minecraft:stored_enchantments", Form::Levels),
            ("minecraft:unbreakable", Form::Unit),
            ("minecraft:custom_name", Form::Text),
            ("minecraft:item_name", Form::Text),
            ("minecraft:lore", Form::Texts),
            ("minecraft:potion_contents", Form::Potion),
        ]
        .into_iter()
        .filter_map(|(name, form)| Some((data().registry_id("minecraft:data_component_type", name)?, name, form)))
        .collect()
    })
}

impl Form {
    /// Netzwerkform in Dateiform
    fn decode(self, raw: &[u8]) -> Option<Nbt> {
        let mut r = Reader::new(raw);
        Some(match self {
            Self::Number => Nbt::Int(r.varint().ok()?),
            Self::Levels => {
                let names = data().registry("minecraft:enchantment");
                let mut levels = Compound::new();
                for _ in 0..r.len(MAX_COMPONENTS).ok()? {
                    let (id, level) = (r.varint().ok()?, r.varint().ok()?);
                    levels.put(names.get(id as usize)?, level);
                }
                Nbt::Compound(levels)
            }
            Self::Unit => Nbt::Compound(Compound::new()),
            Self::Text => Nbt::read_network(&mut r).ok()??,
            Self::Potion => {
                let mut out = Compound::new();
                if r.bool().ok()? {
                    out.put("potion", data().registry_name("minecraft:potion", r.varint().ok()?)?);
                }
                if r.bool().ok()? {
                    out.put("custom_color", r.i32().ok()?);
                }
                // Selbst gemischte Traenke stehen nur in den Rohdaten.
                if r.varint().ok()? != 0 {
                    return None;
                }
                Nbt::Compound(out)
            }
            Self::Texts => {
                let count = r.len(256).ok()?;
                Nbt::List((0..count).map(|_| Nbt::read_network(&mut r).ok()?).collect::<Option<_>>()?)
            }
        })
    }

    /// Dateiform in Netzwerkform
    fn encode(self, tag: &Nbt) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        match self {
            Self::Number => out.varint(tag.as_i64()? as i32),
            Self::Levels => {
                let known = |(name, level): &(String, Nbt)| {
                    Some((data().registry_id("minecraft:enchantment", name)?, level.as_i64()? as i32))
                };
                let levels: Vec<(i32, i32)> = tag.as_compound()?.0.iter().filter_map(known).collect();
                out.varint(levels.len() as i32);
                for (id, level) in levels {
                    out.varint(id);
                    out.varint(level);
                }
            }
            Self::Unit => {}
            Self::Potion => {
                let parts = tag.as_compound();
                let name = parts.map_or_else(|| tag.as_str(), |p| p.string("potion"));
                let color = parts.and_then(|p| p.int("custom_color"));
                let kind = name.and_then(|n| data().registry_id("minecraft:potion", n));
                out.boolean(kind.is_some());
                kind.into_iter().for_each(|kind| out.varint(kind));
                out.boolean(color.is_some());
                color.into_iter().for_each(|color| out.extend_from_slice(&(color as i32).to_be_bytes()));
                out.varint(0);
                out.boolean(false);
            }
            Self::Text => tag.write_network(&mut out),
            Self::Texts => {
                let Nbt::List(lines) = tag else { return None };
                out.varint(lines.len() as i32);
                lines.iter().for_each(|line| line.write_network(&mut out));
            }
        }
        Some(out)
    }
}

impl ItemStack {
    pub const EMPTY: Self = Self { id: 0, count: 0, components: None };

    pub fn new(id: i32, count: i32) -> Self {
        if id <= 0 || count <= 0 { Self::EMPTY } else { Self { id, count, components: None } }
    }

    /// Macht aus ausgewuerfelter Beute einen Stapel.
    pub fn from_drop(drop: &Drop) -> Self {
        let mut stack = Self::new(drop.item, drop.count);
        if stack.is_empty() {
            return stack;
        }
        if let Some(left) = drop.wear {
            let max = data().item(drop.item).max_damage as f32;
            stack.set_damage(((1.0 - left.clamp(0.0, 1.0)) * max) as i32);
        }
        if let Some(potion) = drop.potion {
            stack.set_potion(potion);
        }
        for (id, level) in &drop.enchantments {
            stack.enchant(*id, *level);
        }
        stack
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count <= 0 || self.id <= 0
    }

    pub fn max_stack(&self) -> i32 {
        i32::from(data().item(self.id).max_stack)
    }

    /// Gleiche Art und gleiche Komponenten, also stapelbar.
    pub fn matches(&self, other: &Self) -> bool {
        self.id == other.id && self.components == other.components
    }

    pub fn with_count(&self, count: i32) -> Self {
        if count <= 0 { Self::EMPTY } else { Self { count, ..self.clone() } }
    }

    /// Entnimmt bis zu `amount` Stueck.
    pub fn split(&mut self, amount: i32) -> Self {
        let taken = amount.clamp(0, self.count);
        let out = self.with_count(taken);
        self.count -= taken;
        if self.count <= 0 {
            *self = Self::EMPTY;
        }
        out
    }

    /// Fuellt diesen Stapel aus `other` auf und liefert, ob sich etwas bewegt hat.
    pub fn absorb(&mut self, other: &mut Self, limit: i32) -> bool {
        if other.is_empty() || !self.is_empty() && !self.matches(other) {
            return false;
        }
        let room = limit.min(other.max_stack()) - if self.is_empty() { 0 } else { self.count };
        if room <= 0 {
            return false;
        }
        let moved = other.split(room);
        if self.is_empty() {
            *self = moved;
        } else {
            self.count += moved.count;
        }
        true
    }

    fn component(&self, id: i32) -> Option<&[u8]> {
        self.components.as_ref()?.add.iter().find(|c| c.0 == id).map(|c| &*c.1)
    }

    fn set_component(&mut self, id: i32, value: Option<Vec<u8>>) {
        let mut components = self.components.take().unwrap_or_default();
        components.add.retain(|c| c.0 != id);
        if let Some(value) = value {
            let at = components.add.partition_point(|c| c.0 < id);
            components.add.insert(at, (id, value.into()));
        }
        self.components = (!components.add.is_empty() || !components.remove.is_empty()).then_some(components);
    }

    pub fn damage(&self) -> i32 {
        self.component(ids().damage).and_then(|raw| Reader::new(raw).varint().ok()).unwrap_or(0)
    }

    pub fn set_damage(&mut self, damage: i32) {
        let value = (damage > 0).then(|| {
            let mut out = Vec::new();
            out.varint(damage);
            out
        });
        self.set_component(ids().damage, value);
    }

    pub fn is_unbreakable(&self) -> bool {
        self.component(ids().unbreakable).is_some()
    }

    /// Verzauberungen als Name und Stufe.
    pub fn enchantments(&self) -> Vec<(&'static str, i32)> {
        let Some(raw) = self.component(ids().enchantments) else { return Vec::new() };
        let names = data().synced.iter().find(|(n, _)| n == "minecraft:enchantment").map(|(_, e)| e);
        let mut r = Reader::new(raw);
        let count = r.varint().unwrap_or(0).clamp(0, 256);
        (0..count)
            .map_while(|_| Some((r.varint().ok()?, r.varint().ok()?)))
            .filter_map(|(id, level)| Some((names?.get(id as usize)?.as_str(), level)))
            .collect()
    }

    pub fn enchant(&mut self, enchantment: i32, level: i32) {
        // Buecher bewahren Verzauberungen auf, ohne selbst verzaubert zu sein.
        let book = data().item(self.id).short_name() == "enchanted_book";
        let slot = if book { ids().stored } else { ids().enchantments };
        let mut all: Vec<(i32, i32)> = Vec::new();
        if let Some(raw) = self.component(slot) {
            let mut r = Reader::new(raw);
            for _ in 0..r.varint().unwrap_or(0) {
                if let (Ok(id), Ok(level)) = (r.varint(), r.varint()) {
                    all.push((id, level));
                }
            }
        }
        all.retain(|(id, _)| *id != enchantment);
        if level > 0 {
            all.push((enchantment, level));
        }
        let mut out = Vec::new();
        out.varint(all.len() as i32);
        for (id, level) in &all {
            out.varint(*id);
            out.varint(*level);
        }
        self.set_component(slot, (!all.is_empty()).then_some(out));
    }

    /// Wirkungen eines Tranks, `None` bei allem anderen.
    pub fn potion(&self) -> Option<Potion> {
        let mut r = Reader::new(self.component(ids().potion)?);
        let mut out = Potion::default();
        if r.bool().ok()? {
            out.doses.extend_from_slice(data().potions.get(r.varint().ok()? as usize)?);
        }
        if r.bool().ok()? {
            out.color = Some(r.i32().ok()?);
        }
        for _ in 0..r.len(MAX_COMPONENTS).ok()? {
            let (id, level, ticks) = (r.varint().ok()?, r.varint().ok()?, r.varint().ok()?);
            out.doses.push((id, ticks, level.clamp(0, 255) as u8));
            // Drei Schalter, danach eine etwaige schwaechere Wirkung dahinter
            while {
                r.bool().ok()?;
                r.bool().ok()?;
                r.bool().ok()?;
                r.bool().ok()?
            } {
                r.varint().ok()?;
                r.varint().ok()?;
            }
        }
        Some(out)
    }

    pub fn set_potion(&mut self, kind: i32) {
        let mut out = vec![1];
        out.varint(kind);
        out.extend_from_slice(&[0, 0, 0]);
        self.set_component(ids().potion, Some(out));
    }

    pub fn set_name(&mut self, name: &Text) {
        let mut out = Vec::new();
        name.write(&mut out);
        self.set_component(ids().custom_name, Some(out));
    }

    /// Schreibt die Slot-Form der ausgehenden Pakete.
    pub fn write(&self, out: &mut Vec<u8>) {
        if self.is_empty() {
            out.varint(0);
            return;
        }
        out.varint(self.count);
        out.varint(self.id);
        match &self.components {
            None => {
                out.varint(0);
                out.varint(0);
            }
            Some(c) => {
                out.varint(c.add.len() as i32);
                out.varint(c.remove.len() as i32);
                for (id, raw) in &c.add {
                    out.varint(*id);
                    out.extend_from_slice(raw);
                }
                c.remove.iter().for_each(|id| out.varint(*id));
            }
        }
    }

    /// Liest die Form, in der Clients Kreativ-Gegenstaende senden: jede Komponente
    /// traegt dort ihre Laenge, unbekannte lassen sich also sicher uebernehmen.
    pub fn read_delimited(r: &mut Reader<'_>) -> Result<Self> {
        let count = r.varint()?;
        if count <= 0 {
            return Ok(Self::EMPTY);
        }
        let id = r.varint()?;
        if id <= 0 || id as usize >= data().items.len() {
            return Err(DecodeError::Invalid("Item-ID"));
        }
        let add = r.len(MAX_COMPONENTS)?;
        let remove = r.len(MAX_COMPONENTS)?;
        let mut components = Components::default();
        for _ in 0..add {
            let kind = r.varint()?;
            let len = r.len(MAX_COMPONENT_BYTES)?;
            components.add.push((kind, r.take(len)?.into()));
        }
        for _ in 0..remove {
            components.remove.push(r.varint()?);
        }
        components.add.sort_by_key(|c| c.0);
        let mut stack = Self { id, count, components: None };
        stack.count = count.min(stack.max_stack().max(1));
        if add + remove > 0 {
            stack.components = Some(Box::new(components));
        }
        Ok(stack)
    }

    /// Liest die Slot-Form mit Pruefsummen und liefert nur Art und Anzahl.
    pub fn read_hashed(r: &mut Reader<'_>) -> Result<(i32, i32)> {
        if !r.bool()? {
            return Ok((0, 0));
        }
        let id = r.varint()?;
        let count = r.varint()?;
        for _ in 0..r.len(MAX_COMPONENTS)? {
            r.varint()?;
            r.i32()?;
        }
        for _ in 0..r.len(MAX_COMPONENTS)? {
            r.varint()?;
        }
        Ok((id, count))
    }

    /// Dateiform. Haeufige Komponenten stehen in der allgemein ueblichen Schreibweise,
    /// alle zusammen zusaetzlich als Rohdaten fuer diese Datenversion.
    pub fn to_nbt(&self) -> Compound {
        let game = data();
        let mut out = Compound::new().with("id", &*game.item(self.id).name).with("count", self.count);
        let Some(components) = &self.components else { return out };
        let mut common = Compound::new();
        for (id, name, form) in readable() {
            if let Some(tag) = self.component(*id).and_then(|raw| form.decode(raw)) {
                common.put(name, tag);
            }
        }
        if !common.is_empty() {
            out.put("components", common);
        }
        let mut raw = Vec::new();
        raw.varint(components.add.len() as i32);
        for (id, value) in &components.add {
            raw.varint(*id);
            raw.byte_array(value);
        }
        raw.varint(components.remove.len() as i32);
        components.remove.iter().for_each(|id| raw.varint(*id));
        out.put("rustcraft_components", Compound::new().with("version", game.data_version).with("raw", raw));
        out
    }

    pub fn from_nbt(tag: &Compound) -> Self {
        let game = data();
        let Some(id) = tag.string("id").and_then(|name| game.item_id(name)) else { return Self::EMPTY };
        let mut stack = Self::new(id, tag.int("count").or_else(|| tag.int("Count")).unwrap_or(1) as i32);
        if stack.is_empty() {
            return stack;
        }
        if let Some(own) = tag.compound("rustcraft_components")
            && own.int("version") == Some(i64::from(game.data_version))
            && let Some(components) = own.byte_array("raw").and_then(|raw| read_raw(raw).ok())
        {
            stack.components = Some(Box::new(components));
            return stack;
        }
        if let Some(components) = tag.compound("components") {
            for (id, name, form) in readable() {
                if let Some(raw) = components.get(name).and_then(|tag| form.encode(tag)) {
                    stack.set_component(*id, Some(raw));
                }
            }
        }
        stack
    }

    /// Abnutzung durch Benutzung. Liefert `true`, wenn der Gegenstand zerbricht.
    pub fn wear(&mut self, game: &GameData, amount: i32) -> bool {
        let max = game.item(self.id).max_damage;
        if max <= 0 || amount <= 0 || self.is_unbreakable() {
            return false;
        }
        let damage = self.damage() + amount;
        if damage >= max {
            *self = Self::EMPTY;
            return true;
        }
        self.set_damage(damage);
        false
    }
}

fn read_raw(raw: &[u8]) -> Result<Components> {
    let mut r = Reader::new(raw);
    let mut out = Components::default();
    for _ in 0..r.len(MAX_COMPONENTS)? {
        let id = r.varint()?;
        let len = r.len(MAX_COMPONENT_BYTES)?;
        out.add.push((id, r.take(len)?.into()));
    }
    for _ in 0..r.len(MAX_COMPONENTS)? {
        out.remove.push(r.varint()?);
    }
    Ok(out)
}

/// Liste von Stapeln mit Platznummern, wie sie Behaelter speichern.
/// Fuellt einen Behaelter mit `size` Plaetzen nach einer Beutetabelle. Gleicher Startwert,
/// gleicher Inhalt.
pub fn fill_container(game: &GameData, table: &str, seed: i64, size: usize, biome: &str) -> Vec<ItemStack> {
    let mut out = vec![ItemStack::EMPTY; size];
    let Some(table) = game.named_loot(table) else { return out };
    let mut rng = Rng::new(seed as u64);
    let context = LootContext { biome, ..LootContext::default() };
    let mut stacks: Vec<ItemStack> = Vec::new();
    for drop in loot::draw(game, table, &context, &mut rng) {
        let mut left = ItemStack::from_drop(&drop);
        while !left.is_empty() {
            let part = left.split(left.max_stack());
            stacks.push(part);
        }
    }
    // Groessere Stapel zerfallen, solange Platz ist: so wirkt die Truhe durchwuehlt.
    while stacks.len() < size {
        let large: Vec<usize> = (0..stacks.len()).filter(|i| stacks[*i].count > 1).collect();
        if large.is_empty() || rng.below(3) == 0 {
            break;
        }
        let index = large[rng.below(large.len() as u32) as usize];
        let half = 1 + rng.below((stacks[index].count / 2) as u32) as i32;
        let part = stacks[index].split(half);
        stacks.push(part);
    }
    let mut free: Vec<usize> = (0..size).collect();
    for stack in stacks {
        if free.is_empty() {
            break;
        }
        out[free.swap_remove(rng.below(free.len() as u32) as usize)] = stack;
    }
    out
}

pub fn items_to_nbt(items: &[ItemStack]) -> Vec<Nbt> {
    items
        .iter()
        .enumerate()
        .filter(|(_, stack)| !stack.is_empty())
        .map(|(slot, stack)| {
            let mut tag = stack.to_nbt();
            tag.put("Slot", slot as i8);
            Nbt::Compound(tag)
        })
        .collect()
}

pub fn items_from_nbt(list: &[Nbt], size: usize) -> Vec<ItemStack> {
    let mut out = vec![ItemStack::EMPTY; size];
    for tag in list.iter().filter_map(Nbt::as_compound) {
        let slot = tag.int("Slot").unwrap_or(-1) & 0xFF;
        if let Some(target) = out.get_mut(slot as usize) {
            *target = ItemStack::from_nbt(tag);
        }
    }
    out
}
