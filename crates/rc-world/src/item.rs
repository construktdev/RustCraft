//! Item stacks including data components.
//!
//! Components stay stored in their network form. The server therefore does not need to know every
//! kind of component and passes on unknown ones unchanged.

use std::sync::OnceLock;

use rc_data::loot::{self, Drop, LootContext};
use rc_data::raw::Dose;
use rc_data::{GameData, Rng, data};
use rc_protocol::buf::{DecodeError, Result};
use rc_protocol::{Compound, Nbt, Reader, Text, Write};

use crate::chunk::Lodger;

/// The server does not accept more components per stack.
const MAX_COMPONENTS: usize = 128;
/// A box full of written books is large.
const MAX_COMPONENT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Components {
    /// Sorted by ID
    pub add: Vec<(i32, Box<[u8]>)>,
    pub remove: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ItemStack {
    pub id: i32,
    pub count: i32,
    pub components: Option<Box<Components>>,
}

/// Finishing of a crafted map in the order of the game
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapChange {
    Lock,
    Scale,
}

/// Content of a potion or a tipped arrow.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Potion {
    /// A color of its own, otherwise it results from the effects
    pub color: Option<i32>,
    pub doses: Vec<Dose>,
}

/// One explosion of a firework
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Star {
    /// Small ball, large ball, star, creeper, burst
    pub shape: i32,
    pub colors: Vec<i32>,
    pub fades: Vec<i32>,
    pub trail: bool,
    pub twinkle: bool,
}

impl Star {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let shape = r.varint()?;
        let mut colors = || (0..r.len(MAX_COMPONENTS)?).map(|_| r.i32()).collect::<Result<Vec<i32>>>();
        Ok(Self { shape, colors: colors()?, fades: colors()?, trail: r.bool()?, twinkle: r.bool()? })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.varint(self.shape);
        for colors in [&self.colors, &self.fades] {
            out.varint(colors.len() as i32);
            colors.iter().for_each(|color| out.extend_from_slice(&color.to_be_bytes()));
        }
        out.boolean(self.trail);
        out.boolean(self.twinkle);
    }
}

/// IDs of the components the server evaluates itself.
struct Ids {
    damage: i32,
    potion: i32,
    enchantments: i32,
    stored: i32,
    custom_name: i32,
    unbreakable: i32,
    dye: i32,
    stew: i32,
    omen: i32,
    patterns: i32,
    title: i32,
    tooltip: i32,
    rarity: i32,
    repair_cost: i32,
    trim: i32,
    draft: i32,
    book: i32,
    map: i32,
    map_goals: i32,
    map_change: i32,
    charged: i32,
    bundle: i32,
    contents: i32,
    rocket: i32,
    star: i32,
    ghost: i32,
    shards: i32,
    base_color: i32,
    painting: i32,
    bees: i32,
    block_state: i32,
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
            dye: id("minecraft:dyed_color"),
            stew: id("minecraft:suspicious_stew_effects"),
            omen: id("minecraft:ominous_bottle_amplifier"),
            patterns: id("minecraft:banner_patterns"),
            title: id("minecraft:item_name"),
            tooltip: id("minecraft:tooltip_display"),
            rarity: id("minecraft:rarity"),
            repair_cost: id("minecraft:repair_cost"),
            trim: id("minecraft:trim"),
            draft: id("minecraft:writable_book_content"),
            book: id("minecraft:written_book_content"),
            map: id("minecraft:map_id"),
            map_goals: id("minecraft:map_decorations"),
            map_change: id("minecraft:map_post_processing"),
            charged: id("minecraft:charged_projectiles"),
            bundle: id("minecraft:bundle_contents"),
            contents: id("minecraft:container"),
            rocket: id("minecraft:fireworks"),
            star: id("minecraft:firework_explosion"),
            ghost: id("minecraft:intangible_projectile"),
            shards: id("minecraft:pot_decorations"),
            base_color: id("minecraft:base_color"),
            painting: id("minecraft:painting/variant"),
            bees: id("minecraft:bees"),
            block_state: id("minecraft:block_state"),
        }
    })
}

/// Components the server also saves in the commonly used notation. Other programs can then at least
/// display names, enchantments and wear.
#[derive(Clone, Copy)]
enum Form {
    Number,
    Levels,
    Unit,
    Text,
    Texts,
    Potion,
    Items,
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
            ("minecraft:map_id", Form::Number),
            ("minecraft:container", Form::Items),
            // Not text, but likewise a tag in both forms
            ("minecraft:custom_data", Form::Text),
            ("minecraft:map_decorations", Form::Text),
        ]
        .into_iter()
        .filter_map(|(name, form)| Some((data().registry_id("minecraft:data_component_type", name)?, name, form)))
        .collect()
    })
}

impl Form {
    /// Network form to file form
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
                // Self-mixed potions are only in the raw data.
                if r.varint().ok()? != 0 {
                    return None;
                }
                Nbt::Compound(out)
            }
            Self::Items => {
                let slot = |(slot, item): (usize, &ItemStack)| {
                    Nbt::from(Compound::new().with("slot", slot as i32).with("item", item.to_nbt()))
                };
                let items = read_contents(raw);
                let filled = items.iter().enumerate().filter(|(_, item)| !item.is_empty());
                Nbt::List(filled.map(slot).collect())
            }
            Self::Texts => {
                let count = r.len(256).ok()?;
                Nbt::List((0..count).map(|_| Nbt::read_network(&mut r).ok()?).collect::<Option<_>>()?)
            }
        })
    }

    /// File form to network form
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
            Self::Items => {
                let Nbt::List(list) = tag else { return None };
                let mut items = Vec::new();
                for tag in list.iter().filter_map(Nbt::as_compound) {
                    let slot =
                        tag.int("slot").and_then(|slot| usize::try_from(slot).ok()).filter(|slot| *slot < 256)?;
                    items.resize(items.len().max(slot + 1), ItemStack::EMPTY);
                    items[slot] = tag.compound("item").map(ItemStack::from_nbt).unwrap_or_default();
                }
                return write_contents(&items);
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

/// Components an item has without anyone having given them to it
fn inherent(item: &rc_data::Item, component: &str) -> bool {
    let name = item.short_name();
    match component {
        "attack_animation"
        | "attribute_modifiers"
        | "break_sound"
        | "enchantments"
        | "interact_animation"
        | "item_model"
        | "item_name"
        | "lore"
        | "max_stack_size"
        | "rarity"
        | "repair_cost"
        | "tooltip_display"
        | "use_effects" => true,
        "damage" | "max_damage" => item.max_damage > 0,
        "cooking_fuel" => item.fuel > 0,
        "brewing_fuel" => item.brew_fuel > 0,
        "compostable" => item.compost > 0.0,
        "equippable" => item.equip.is_some(),
        "enchantable" => item.enchantable > 0,
        "repairable" => !item.mended_by.is_empty(),
        "food" => item.food.is_some(),
        "consumable" => item.consume_seconds > 0.0,
        "tool" => item.tool.is_some(),
        "weapon" => item.tool.is_some() || item.spear.is_some() || name == "trident" || name == "mace",
        "kinetic_weapon" | "piercing_weapon" | "attack_range" => item.spear.is_some(),
        "jukebox_playable" => item.song.is_some(),
        "dye" => item.dye.is_some(),
        "provides_trim_material" => item.trim_material.is_some(),
        "provides_banner_patterns" => !item.patterns.is_empty(),
        "use_remainder" => item.remainder > 0 && item.consume_seconds > 0.0,
        "use_cooldown" => item.cooldown > 0,
        "banner_patterns" => name.ends_with("_banner") || name == "shield",
        "bundle_contents" => name.ends_with("bundle"),
        "container" => item.block.is_some_and(|block| {
            let block = data().blocks[usize::from(block)].short_name();
            crate::chunk::container_size(block).is_some()
                || block.ends_with("shulker_box")
                || block.ends_with("shelf")
                || crate::chunk::is_furnace(block)
                || matches!(block, "brewing_stand" | "crafter" | "campfire" | "soul_campfire")
        }),
        "potion_contents" => matches!(name, "potion" | "splash_potion" | "lingering_potion" | "tipped_arrow"),
        "entity_data" => name.ends_with("spawn_egg"),
        "stored_enchantments" => name == "enchanted_book",
        "charged_projectiles" => name == "crossbow",
        "fireworks" => name == "firework_rocket",
        "glider" => name == "elytra",
        "death_protection" => name == "totem_of_undying",
        "blocks_attacks" => name == "shield",
        "instrument" => name == "goat_horn",
        "writable_book_content" => name == "writable_book",
        "suspicious_stew_effects" => name == "suspicious_stew",
        "ominous_bottle_amplifier" => name == "ominous_bottle",
        "pot_decorations" => name == "decorated_pot",
        "bees" => matches!(name, "beehive" | "bee_nest"),
        _ => false,
    }
}

impl ItemStack {
    pub const EMPTY: Self = Self { id: 0, count: 0, components: None };

    pub fn new(id: i32, count: i32) -> Self {
        if id <= 0 || count <= 0 { Self::EMPTY } else { Self { id, count, components: None } }
    }

    /// Turns rolled loot into a stack.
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
        if let Some(color) = drop.color {
            stack.set_component(ids().dye, Some(color.to_be_bytes().to_vec()));
        }
        if let Some((effect, ticks)) = drop.stew {
            stack.set_stew(effect, ticks);
        }
        if let Some(level) = drop.omen {
            stack.set_omen(level);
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

    /// Same kind and same components, in other words stackable.
    pub fn matches(&self, other: &Self) -> bool {
        self.id == other.id && self.components == other.components
    }

    pub fn with_count(&self, count: i32) -> Self {
        if count <= 0 { Self::EMPTY } else { Self { count, ..self.clone() } }
    }

    /// Takes up to `amount` pieces.
    pub fn split(&mut self, amount: i32) -> Self {
        let taken = amount.clamp(0, self.count);
        let out = self.with_count(taken);
        self.count -= taken;
        if self.count <= 0 {
            *self = Self::EMPTY;
        }
        out
    }

    /// Fills this stack up from `other` and returns whether anything moved.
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

    /// Number of the map this item shows
    pub fn map(&self) -> Option<i32> {
        self.component(ids().map).and_then(|raw| Reader::new(raw).varint().ok())
    }

    pub fn set_map(&mut self, map: i32) {
        let mut out = Vec::new();
        out.varint(map);
        self.set_component(ids().map, Some(out));
    }

    /// Destinations on an explorer map: kind of marker, position and rotation in degrees
    pub fn map_goals(&self) -> Vec<(i32, [f64; 2], f32)> {
        let Some(raw) = self.component(ids().map_goals) else { return Vec::new() };
        let Ok(Some(Nbt::Compound(all))) = Nbt::read_network(&mut Reader::new(raw)) else { return Vec::new() };
        let goal = |(_, goal): &(String, Nbt)| {
            let goal = goal.as_compound()?;
            let kind = data().registry_id("minecraft:map_decoration_type", goal.string("type")?)?;
            Some((kind, [goal.double("x")?, goal.double("z")?], goal.double("rotation").unwrap_or(0.0) as f32))
        };
        all.0.iter().filter_map(goal).collect()
    }

    pub fn set_map_goal(&mut self, mark: i32, [x, z]: [f64; 2]) {
        let Some(kind) = data().registry_name("minecraft:map_decoration_type", mark) else { return };
        let goal = Compound::new().with("type", kind).with("x", x).with("z", z).with("rotation", Nbt::Float(180.0));
        let mut out = Vec::new();
        Nbt::Compound(Compound::new().with("+", goal)).write_network(&mut out);
        self.set_component(ids().map_goals, Some(out));
    }

    /// What still has to happen to a map that was just crafted
    pub fn map_change(&self) -> Option<MapChange> {
        match self.component(ids().map_change)? {
            [0] => Some(MapChange::Lock),
            _ => Some(MapChange::Scale),
        }
    }

    pub fn set_map_change(&mut self, change: Option<MapChange>) {
        self.set_component(ids().map_change, change.map(|change| vec![change as u8]));
    }

    /// Potency of an ominous bottle, 0 to 4
    pub fn omen(&self) -> i32 {
        self.component(ids().omen).and_then(|raw| Reader::new(raw).varint().ok()).unwrap_or(0).clamp(0, 4)
    }

    pub fn set_omen(&mut self, level: i32) {
        let mut out = Vec::new();
        out.varint(level.clamp(0, 4));
        self.set_component(ids().omen, Some(out));
    }

    /// Effects of a suspicious stew
    pub fn stew(&self) -> Vec<Dose> {
        let Some(raw) = self.component(ids().stew) else { return Vec::new() };
        let mut r = Reader::new(raw);
        let count = r.len(MAX_COMPONENTS).unwrap_or(0);
        (0..count).map_while(|_| Some((r.varint().ok()?, r.varint().ok()?, 0))).collect()
    }

    /// Kind of an ordinary potion
    pub fn potion_kind(&self) -> Option<i32> {
        let mut r = Reader::new(self.component(ids().potion)?);
        r.bool().ok()?.then(|| r.varint().ok())?
    }

    pub fn is_unbreakable(&self) -> bool {
        self.component(ids().unbreakable).is_some()
    }

    /// Enchantments as name and level.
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

    pub fn set_stew(&mut self, effect: i32, ticks: i32) {
        let mut out = vec![1];
        out.varint(effect);
        out.varint(ticks);
        self.set_component(ids().stew, Some(out));
    }

    pub fn enchant(&mut self, enchantment: i32, level: i32) {
        // Books store enchantments without being enchanted themselves.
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

    /// Enchantments as ID and level, those stored in books too
    pub fn magic(&self) -> Vec<(i32, i32)> {
        self.levels(self.magic_slot())
    }

    /// Only those that act on the item itself
    pub fn magic_on(&self) -> Vec<(i32, i32)> {
        self.levels(ids().enchantments)
    }

    /// Only those kept in a book
    pub fn stored(&self) -> Vec<(i32, i32)> {
        self.levels(ids().stored)
    }

    fn levels(&self, slot: i32) -> Vec<(i32, i32)> {
        let Some(raw) = self.component(slot) else { return Vec::new() };
        let mut r = Reader::new(raw);
        let count = r.varint().unwrap_or(0).clamp(0, 256);
        (0..count).map_while(|_| Some((r.varint().ok()?, r.varint().ok()?))).collect()
    }

    /// Books store enchantments without being enchanted themselves.
    fn magic_slot(&self) -> i32 {
        let book = data().item(self.id).short_name() == "enchanted_book";
        if book { ids().stored } else { ids().enchantments }
    }

    pub fn set_magic(&mut self, all: &[(i32, i32)]) {
        let mut out = Vec::new();
        out.varint(all.len() as i32);
        for (id, level) in all {
            out.varint(*id);
            out.varint(*level);
        }
        self.components.iter_mut().for_each(|c| c.add.retain(|c| ![ids().stored, ids().enchantments].contains(&c.0)));
        self.set_component(self.magic_slot(), (!all.is_empty()).then_some(out));
    }

    /// Surcharge in the anvil for earlier uses
    pub fn repair_cost(&self) -> i32 {
        self.component(ids().repair_cost).and_then(|raw| Reader::new(raw).varint().ok()).unwrap_or(0)
    }

    pub fn set_repair_cost(&mut self, cost: i32) {
        let mut out = Vec::new();
        out.varint(cost);
        self.set_component(ids().repair_cost, (cost > 0).then_some(out));
    }

    /// Material and pattern of an armor trim
    pub fn trim(&self) -> Option<(i32, i32)> {
        let mut r = Reader::new(self.component(ids().trim)?);
        // Definitions of their own begin with 0.
        let (material, pattern) = (r.varint().ok()?, r.varint().ok()?);
        (material > 0 && pattern > 0).then_some((material - 1, pattern - 1))
    }

    pub fn set_trim(&mut self, (material, pattern): (i32, i32)) {
        let mut out = Vec::new();
        out.varint(material + 1);
        out.varint(pattern + 1);
        self.set_component(ids().trim, Some(out));
    }

    /// Texts in a book that is still being written
    pub fn draft(&self) -> Vec<String> {
        let Some(raw) = self.component(ids().draft) else { return Vec::new() };
        let mut r = Reader::new(raw);
        let count = r.len(MAX_COMPONENTS).unwrap_or(0);
        let mut page = || {
            let text = r.string(1024).ok()?.to_owned();
            if r.bool().ok()? {
                r.string(1024).ok()?;
            }
            Some(text)
        };
        (0..count).map_while(|_| page()).collect()
    }

    pub fn set_draft(&mut self, pages: &[String]) {
        let mut out = Vec::new();
        out.varint(pages.len() as i32);
        for page in pages {
            out.string(page);
            out.boolean(false);
        }
        self.set_component(ids().draft, Some(out));
    }

    /// Turns a draft into a finished book.
    pub fn sign_book(&mut self, title: &str, author: &str, pages: &[String]) {
        let mut out = Vec::new();
        out.string(title);
        out.boolean(false);
        out.string(author);
        out.varint(0);
        out.varint(pages.len() as i32);
        for page in pages {
            Text::new(page.as_str()).write(&mut out);
            out.boolean(false);
        }
        out.boolean(true);
        self.set_component(ids().draft, None);
        self.set_component(ids().book, Some(out));
        self.id = data().item_id("written_book").unwrap_or(self.id);
    }

    /// Number of pages of a book
    pub fn pages(&self) -> usize {
        let written = || {
            let mut r = Reader::new(self.component(ids().book)?);
            r.string(32).ok()?;
            if r.bool().ok()? {
                r.string(32).ok()?;
            }
            r.string(32767).ok()?;
            r.varint().ok()?;
            r.varint().ok()
        };
        written().map_or_else(|| self.draft().len(), |count| count.max(0) as usize)
    }

    /// Effects of a potion, `None` for everything else.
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
            // Three switches, followed by a possible weaker effect behind it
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

    /// Name given in an anvil
    pub fn custom_name(&self) -> Option<Nbt> {
        Nbt::read_network(&mut Reader::new(self.component(ids().custom_name)?)).ok().flatten()
    }

    /// Name given in an anvil without its formatting
    pub fn plain_name(&self) -> Option<String> {
        plain_text(&self.custom_name()?)
    }

    pub fn clear_name(&mut self) {
        self.set_component(ids().custom_name, None);
    }

    /// Takes over the potion of another item.
    pub fn copy_potion(&mut self, from: &Self) {
        self.set_component(ids().potion, from.component(ids().potion).map(<[u8]>::to_vec));
    }

    /// Would the next use break it?
    pub fn fragile(&self) -> bool {
        let max = data().item(self.id).max_damage;
        max > 0 && self.damage() >= max - 1 && !self.is_unbreakable()
    }

    /// Flight duration and explosions of a rocket
    pub fn rocket(&self) -> (i32, Vec<Star>) {
        let read = || -> Option<(i32, Vec<Star>)> {
            let mut r = Reader::new(self.component(ids().rocket)?);
            let flight = r.varint().ok()?;
            let stars = (0..r.len(256).ok()?).map(|_| Star::read(&mut r)).collect::<Result<_>>().ok()?;
            Some((flight, stars))
        };
        read().unwrap_or((1, Vec::new()))
    }

    pub fn set_rocket(&mut self, flight: i32, stars: &[Star]) {
        let mut out = Vec::new();
        out.varint(flight);
        out.varint(stars.len() as i32);
        stars.iter().for_each(|star| star.write(&mut out));
        self.set_component(ids().rocket, Some(out));
    }

    pub fn star(&self) -> Option<Star> {
        Star::read(&mut Reader::new(self.component(ids().star)?)).ok()
    }

    pub fn set_star(&mut self, star: &Star) {
        let mut out = Vec::new();
        star.write(&mut out);
        self.set_component(ids().star, Some(out));
    }

    /// Projectiles that nobody gets back, such as the additional ones of a multishot
    pub fn is_ghost(&self) -> bool {
        self.component(ids().ghost).is_some()
    }

    pub fn set_ghost(&mut self, ghost: bool) {
        // An empty compound tag, unlike most properties without a value
        self.set_component(ids().ghost, ghost.then(|| vec![10, 0]));
    }

    /// What a crossbow is loaded with
    pub fn charged(&self) -> Vec<Self> {
        self.listed(ids().charged)
    }

    /// Items in a bundle
    pub fn bundled(&self) -> Vec<Self> {
        self.listed(ids().bundle)
    }

    fn listed(&self, slot: i32) -> Vec<Self> {
        let Some(raw) = self.component(slot) else { return Vec::new() };
        let mut r = Reader::new(raw);
        let count = r.len(MAX_COMPONENTS).unwrap_or(0);
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let Ok((item, whole)) = Self::read_template(&mut r, 0) else { break };
            out.push(item);
            // Behind an unknown component it is not clear where the next item begins.
            if !whole {
                break;
            }
        }
        out.retain(|item| !item.is_empty());
        out
    }

    pub fn set_charged(&mut self, items: &[Self]) {
        let mut out = Vec::new();
        out.varint(items.len() as i32);
        items.iter().for_each(|item| item.write_template(&mut out));
        self.set_component(ids().charged, (!items.is_empty()).then_some(out));
    }

    /// What lies in a shulker box, by slot. Empty slots at the end are missing.
    pub fn contents(&self) -> Vec<Self> {
        self.component(ids().contents).map(read_contents).unwrap_or_default()
    }

    pub fn set_contents(&mut self, items: &[Self]) {
        self.set_component(ids().contents, write_contents(items));
    }

    /// Sides of a decorated pot: back, left, right, front
    pub fn set_shards(&mut self, sides: &[Self; 4]) {
        let mut out = Vec::new();
        for side in sides {
            out.boolean(!side.is_empty());
            if !side.is_empty() {
                side.with_count(1).write_template(&mut out);
            }
        }
        self.set_component(ids().shards, Some(out));
    }

    /// Sides of a decorated pot by item ID: back, left, right, front
    fn shards(&self) -> Option<[Option<i32>; 4]> {
        let mut r = Reader::new(self.component(ids().shards)?);
        let mut sides = [None; 4];
        for side in &mut sides {
            if r.bool().ok()? {
                *side = Some(Self::read_template(&mut r, 0).ok()?.0.id);
            }
        }
        Some(sides)
    }

    /// What a block remembers of the item it was placed with: patterns of a banner or sides of a pot
    pub fn imprint(&self) -> Option<Compound> {
        let game = data();
        if let Some(sides) = self.shards() {
            let mut sherds = Compound::new();
            for (key, id) in SIDES.iter().zip(sides) {
                if let Some(id) = id {
                    sherds.put(key, Compound::new().with("id", &*game.item(id).name));
                }
            }
            return Some(Compound::new().with("sherds", sherds));
        }
        let names = game.registry("minecraft:banner_pattern");
        let layers = self.patterns().filter(|layers| !layers.is_empty())?.into_iter().filter_map(|(pattern, color)| {
            let color = DYE_NAMES.get(color as usize)?;
            Some(Compound::new().with("pattern", names.get(pattern as usize)?.as_str()).with("color", *color).into())
        });
        let mut tag = Compound::new().with("patterns", layers.collect::<Vec<Nbt>>());
        if let Some(name) = self.component(ids().custom_name) {
            tag.put("CustomName", Nbt::read_network(&mut Reader::new(name)).ok()??);
        }
        Some(tag)
    }

    /// Gives an item back what its block remembered.
    pub fn restore_imprint(&mut self, tag: &Compound) {
        let game = data();
        if let Some(sherds) = tag.compound("sherds") {
            let side = |key: &&str| {
                let id = sherds.compound(key).and_then(|side| side.string("id")).or_else(|| sherds.string(key));
                id.and_then(|name| game.item_id(name)).map_or(Self::EMPTY, |id| Self::new(id, 1))
            };
            self.set_shards(&SIDES.each_ref().map(side));
        }
        let layer = |layer: &Nbt| {
            let Nbt::Compound(layer) = layer else { return None };
            let color = DYE_NAMES.iter().position(|name| Some(*name) == layer.string("color"))?;
            Some((game.registry_id("minecraft:banner_pattern", layer.string("pattern")?)?, color as i32))
        };
        if let Some(layers) = tag.list("patterns") {
            self.set_patterns(&layers.iter().filter_map(layer).collect::<Vec<_>>());
        }
        if let Some(name) = tag.get("CustomName") {
            let mut out = Vec::new();
            name.write_network(&mut out);
            self.set_component(ids().custom_name, Some(out));
        }
    }

    /// Bees in a hive someone carries along
    pub fn bees(&self) -> Vec<Lodger> {
        let read = |raw: &[u8]| {
            let mut r = Reader::new(raw);
            let count = r.len(MAX_COMPONENTS).ok()?;
            let bee = |r: &mut Reader<'_>| {
                let kind = data().registry_name("minecraft:entity_type", r.varint().ok()?)?;
                let Some(Nbt::Compound(mut bee)) = Nbt::read_network(r).ok()? else { return None };
                bee.put("id", kind);
                Some(Lodger { bee, ticks: r.varint().ok()?, stay: r.varint().ok()? })
            };
            (0..count).map(|_| bee(&mut r)).collect::<Option<Vec<_>>>()
        };
        self.component(ids().bees).and_then(read).unwrap_or_default()
    }

    pub fn set_bees(&mut self, bees: &[Lodger]) {
        let Some(kind) = data().registry_id("minecraft:entity_type", "minecraft:bee") else { return };
        let mut out = Vec::new();
        out.varint(bees.len() as i32);
        for lodger in bees {
            out.varint(kind);
            let mut bee = lodger.bee.clone();
            bee.0.retain(|(key, _)| key != "id");
            Nbt::Compound(bee).write_network(&mut out);
            out.varint(lodger.ticks);
            out.varint(lodger.stay);
        }
        self.set_component(ids().bees, Some(out));
    }

    /// Property of the block this item was, such as the honey in a hive
    pub fn block_prop(&self, name: &str) -> Option<String> {
        let mut r = Reader::new(self.component(ids().block_state)?);
        let count = r.len(MAX_COMPONENTS).ok()?;
        let props = (0..count).map_while(|_| Some((r.string(64).ok()?, r.string(64).ok()?)));
        props.into_iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
    }

    pub fn set_block_prop(&mut self, name: &str, value: &str) {
        let mut out = Vec::new();
        out.varint(1);
        out.string(name);
        out.string(value);
        self.set_component(ids().block_state, Some(out));
    }

    /// Background of a decorated shield
    pub fn set_base_color(&mut self, color: i32) {
        let mut out = Vec::new();
        out.varint(color);
        self.set_component(ids().base_color, Some(out));
    }

    /// The picture a painting shows, `None` if it is chosen when hanging it up
    pub fn painting(&self) -> Option<i32> {
        Reader::new(self.component(ids().painting)?).varint().ok().filter(|id| *id > 0).map(|id| id - 1)
    }

    /// How often a written book was copied, 0 = original
    pub fn generation(&self) -> Option<i32> {
        let raw = self.component(ids().book)?;
        Reader::new(&raw[generation_at(raw)?..]).varint().ok()
    }

    /// Turns a written book into a copy of itself.
    pub fn age_book(&mut self) {
        let Some(raw) = self.component(ids().book) else { return };
        let (Some(at), Some(old)) = (generation_at(raw), self.generation()) else { return };
        let mut out = raw.to_vec();
        // Generations go up to 3 and therefore always take one byte.
        out[at] = (old + 1).clamp(0, 3) as u8;
        self.set_component(ids().book, Some(out));
    }

    /// Color of dyed leather
    pub fn dye(&self) -> Option<i32> {
        Reader::new(self.component(ids().dye)?).i32().ok()
    }

    pub fn set_dye(&mut self, color: i32) {
        self.set_component(ids().dye, Some(color.to_be_bytes().to_vec()));
    }

    pub fn is_dyed(&self) -> bool {
        self.component(ids().dye).is_some()
    }

    pub fn clear_dye(&mut self) {
        self.set_component(ids().dye, None);
    }

    /// Layers of a banner. `None` if one of them is defined in the item itself.
    pub fn patterns(&self) -> Option<Vec<(i32, i32)>> {
        let Some(raw) = self.component(ids().patterns) else { return Some(Vec::new()) };
        let mut r = Reader::new(raw);
        let count = r.len(MAX_COMPONENTS).ok()?;
        let mut layer = || Some((r.varint().ok().filter(|id| *id > 0)? - 1, r.varint().ok()?));
        (0..count).map(|_| layer()).collect()
    }

    /// Layers of a banner: pattern and color
    pub fn set_patterns(&mut self, layers: &[(i32, i32)]) {
        let mut out = Vec::new();
        out.varint(layers.len() as i32);
        for (pattern, color) in layers {
            out.varint(pattern + 1);
            out.varint(*color);
        }
        self.set_component(ids().patterns, (!layers.is_empty()).then_some(out));
    }

    /// Makes a banner a special one: its own name, uncommon, and the pattern is not listed.
    pub fn set_title(&mut self, name: &Text) {
        let mut out = Vec::new();
        name.write(&mut out);
        self.set_component(ids().title, Some(out));
        let mut hidden = Vec::new();
        hidden.boolean(false);
        hidden.varint(1);
        hidden.varint(ids().patterns);
        self.set_component(ids().tooltip, Some(hidden));
        self.set_component(ids().rarity, Some(vec![1]));
    }

    pub fn set_name(&mut self, name: &Text) {
        self.set_name_tag(&name.to_nbt());
    }

    pub fn set_name_tag(&mut self, name: &Nbt) {
        let mut out = Vec::new();
        name.write_network(&mut out);
        self.set_component(ids().custom_name, Some(out));
    }

    /// Writes the slot form of outgoing packets.
    pub fn write(&self, out: &mut Vec<u8>) {
        if self.is_empty() {
            out.varint(0);
            return;
        }
        out.varint(self.count);
        out.varint(self.id);
        self.write_patch(out);
    }

    /// Form in which an item is nested in a component of another
    fn write_template(&self, out: &mut Vec<u8>) {
        out.varint(self.id);
        out.varint(self.count);
        self.write_patch(out);
    }

    /// Reads a nested item. The length of unknown components is not known, so they end the item, and
    /// the second value is `false`.
    fn read_template(r: &mut Reader<'_>, depth: usize) -> Result<(Self, bool)> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::Invalid("Item depth"));
        }
        let (id, count) = (r.varint()?, r.varint()?);
        if id < 0 || id as usize >= data().items.len() {
            return Err(DecodeError::Invalid("Item-ID"));
        }
        let mut item = Self::new(id, count);
        let (add, remove) = (r.len(MAX_COMPONENTS)?, r.len(MAX_COMPONENTS)?);
        for _ in 0..add {
            let kind = r.varint()?;
            let mut start = r.clone();
            if skip_component(kind, r, depth).is_none() {
                return Ok((item, false));
            }
            let raw = start.take(start.remaining() - r.remaining())?;
            item.set_component(kind, Some(raw.to_vec()));
        }
        let remove = (0..remove).map(|_| r.varint()).collect::<Result<Vec<i32>>>()?;
        if !remove.is_empty() {
            item.components.get_or_insert_default().remove = remove;
        }
        Ok((item, true))
    }

    fn write_patch(&self, out: &mut Vec<u8>) {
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

    /// Reads the form in which clients send creative items: every component carries its length
    /// there, so unknown ones can be taken over safely.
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

    /// Reads the slot form with checksums and returns only kind and count.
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

    /// File form. Common components are in the commonly used notation, and all of them together
    /// additionally as raw data for this data version.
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

    /// Does it have this component, by itself or from its kind?
    pub fn carries(&self, component: i32) -> bool {
        if let Some(own) = &self.components {
            if own.add.iter().any(|(id, _)| *id == component) {
                return true;
            }
            if own.remove.contains(&component) {
                return false;
            }
        }
        let name = data().registry_name("minecraft:data_component_type", component).map_or("", rc_data::short);
        inherent(data().item(self.id), name)
    }

    /// Value of a component in the common notation. `None` also if the server cannot write it down.
    pub fn trait_value(&self, component: i32) -> Option<Nbt> {
        if let Some(raw) = self.component(component) {
            return readable().iter().find(|(id, ..)| *id == component).and_then(|(.., form)| form.decode(raw));
        }
        if !self.carries(component) {
            return None;
        }
        let item = data().item(self.id);
        Some(match rc_data::short(data().registry_name("minecraft:data_component_type", component)?) {
            "max_stack_size" => Nbt::Int(i32::from(item.max_stack)),
            "max_damage" => Nbt::Int(item.max_damage),
            "damage" | "repair_cost" => Nbt::Int(0),
            "enchantments" | "stored_enchantments" | "potion_contents" => Nbt::Compound(Compound::new()),
            "lore" | "container" | "bundle_contents" | "charged_projectiles" => Nbt::List(Vec::new()),
            _ => return None,
        })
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

    /// Wear through use. Returns `true` if the item breaks.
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

/// Text of a name without its formatting
pub fn plain_text(name: &Nbt) -> Option<String> {
    match name {
        Nbt::String(text) => Some(text.clone()),
        Nbt::Compound(parts) => parts.string("text").map(str::to_owned),
        _ => None,
    }
}

fn read_contents(raw: &[u8]) -> Vec<ItemStack> {
    let mut r = Reader::new(raw);
    let count = r.len(256).unwrap_or(0);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        match r.bool() {
            Ok(false) => out.push(ItemStack::EMPTY),
            Ok(true) => {
                let Ok((item, whole)) = ItemStack::read_template(&mut r, 0) else { break };
                out.push(item);
                if !whole {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    out
}

fn write_contents(items: &[ItemStack]) -> Option<Vec<u8>> {
    let count = items.iter().rposition(|item| !item.is_empty())? + 1;
    let mut out = Vec::new();
    out.varint(count as i32);
    for item in &items[..count] {
        out.boolean(!item.is_empty());
        if !item.is_empty() {
            item.write_template(&mut out);
        }
    }
    Some(out)
}

/// Sides of a decorated pot in files, in the order of the network
const SIDES: [&str; 4] = ["back", "left", "right", "front"];

/// Names of the dye colors by number
pub const DYE_NAMES: [&str; 16] = [
    "white",
    "orange",
    "magenta",
    "light_blue",
    "yellow",
    "lime",
    "pink",
    "gray",
    "light_gray",
    "cyan",
    "purple",
    "blue",
    "brown",
    "green",
    "red",
    "black",
];

/// Position of the generation in a written book, behind title and author
fn generation_at(raw: &[u8]) -> Option<usize> {
    let mut r = Reader::new(raw);
    r.string(32).ok()?;
    if r.bool().ok()? {
        r.string(32).ok()?;
    }
    r.string(32767).ok()?;
    Some(raw.len() - r.remaining())
}

/// Structure of components in the network form. `v` number, `i` four bytes, `b` truth value, `s` text,
/// `n` tag, `h` registry entry, `t` item, `e` status effect, `[…]` list, `?` only after a `true`
const SHAPES: &[(&str, &str)] = &[
    ("damage", "v"),
    ("max_damage", "v"),
    ("max_stack_size", "v"),
    ("unbreakable", ""),
    ("glider", ""),
    ("custom_data", "n"),
    ("custom_name", "n"),
    ("item_name", "n"),
    ("item_model", "s"),
    ("lore", "[n]"),
    ("rarity", "v"),
    ("repair_cost", "v"),
    ("tooltip_display", "b[v]"),
    ("enchantments", "[vv]"),
    ("stored_enchantments", "[vv]"),
    ("enchantment_glint_override", "b"),
    ("custom_model_data", "[i][b][s][i]"),
    ("dyed_color", "i"),
    ("map_color", "i"),
    ("map_id", "v"),
    ("map_decorations", "n"),
    ("map_post_processing", "v"),
    ("charged_projectiles", "[t]"),
    ("bundle_contents", "[t]"),
    ("container", "[?t]"),
    ("potion_contents", "?v?i[e]?s"),
    ("potion_duration_scale", "i"),
    ("suspicious_stew_effects", "[vv]"),
    ("ominous_bottle_amplifier", "v"),
    ("writable_book_content", "[s?s]"),
    ("written_book_content", "s?ssv[n?n]b"),
    ("trim", "hh"),
    ("firework_explosion", "v[i][i]bb"),
    ("fireworks", "v[v[i][i]bb]"),
    ("intangible_projectile", "n"),
    ("pot_decorations", "?t?t?t?t"),
    ("banner_patterns", "[hv]"),
    ("base_color", "v"),
    ("block_state", "[ss]"),
    ("bucket_entity_data", "n"),
    ("note_block_sound", "s"),
    ("recipes", "n"),
    ("container_loot", "n"),
    ("painting/variant", "h"),
];

/// Items may be nested this deep.
const MAX_DEPTH: usize = 8;

/// Moves past a component. `None` if its structure is not known.
fn skip_component(kind: i32, r: &mut Reader<'_>, depth: usize) -> Option<()> {
    static KNOWN: OnceLock<Vec<(i32, &'static [u8])>> = OnceLock::new();
    let known = KNOWN.get_or_init(|| {
        let id = |name: &str| data().registry_id("minecraft:data_component_type", &format!("minecraft:{name}"));
        SHAPES.iter().filter_map(|(name, shape)| Some((id(name)?, shape.as_bytes()))).collect()
    });
    let (_, shape) = known.iter().find(|(id, _)| *id == kind)?;
    walk(shape, r, depth)
}

/// Length of the first part of a structure
fn span(shape: &[u8]) -> usize {
    match shape[0] {
        b'?' => 1 + span(&shape[1..]),
        b'[' => {
            let mut end = 1;
            while shape[end] != b']' {
                end += span(&shape[end..]);
            }
            end + 1
        }
        _ => 1,
    }
}

fn walk(mut shape: &[u8], r: &mut Reader<'_>, depth: usize) -> Option<()> {
    while let Some(first) = shape.first() {
        let len = span(shape);
        match first {
            b'v' => _ = r.varint().ok()?,
            // A 0 introduces an entry defined on the spot.
            b'h' => _ = r.varint().ok().filter(|id| *id > 0)?,
            b'i' => _ = r.i32().ok()?,
            b'b' => _ = r.bool().ok()?,
            b's' => _ = r.string(32767).ok()?,
            b'n' => _ = Nbt::read_network(r).ok()?,
            b't' => _ = ItemStack::read_template(r, depth + 1).ok().filter(|(_, whole)| *whole)?,
            b'e' => {
                r.varint().ok()?;
                // Behind an effect there may be a weaker one that lasts longer.
                loop {
                    walk(b"vvbbb", r, depth)?;
                    if !r.bool().ok()? {
                        break;
                    }
                }
            }
            b'?' => {
                if r.bool().ok()? {
                    walk(&shape[1..len], r, depth)?;
                }
            }
            _ => {
                for _ in 0..r.len(MAX_COMPONENT_BYTES).ok()? {
                    walk(&shape[1..len - 1], r, depth)?;
                }
            }
        }
        shape = &shape[len..];
    }
    Some(())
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

/// Fills a container with `size` slots according to a loot table. Same seed, same content.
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
    // Larger stacks fall apart as long as there is room: that makes the chest look rummaged
    // through.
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

/// List of stacks with slot numbers, as saved by containers.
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
