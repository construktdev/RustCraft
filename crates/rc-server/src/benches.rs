//! What the workplaces make: stonecutter, smithing table, loom, cartography table, anvil, grindstone,
//! enchanting table and brewing stand. Only rules, without access to the world or the network.

use rc_data::loot::choose_enchantments;
use rc_data::{GameData, Rng};
use rc_protocol::Text;
use rc_world::ItemStack;
use rc_world::chunk::Brewing;
use rc_world::item::MapChange;

use crate::inventory::Kind;

/// From this price on the anvil refuses.
const TOO_EXPENSIVE: i32 = 40;
const MAX_LAYERS: usize = 6;
/// Duration of a brewing process in ticks
const BREW_TICKS: i32 = 400;

/// What a workplace remembers while its window is open
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bench {
    /// Selected line in the list, -1 without a selection
    pub choice: i32,
    /// What the selection refers to: item in the stonecutter, pattern in the loom
    pub basis: i32,
    /// Name typed into the anvil
    pub name: Option<String>,
    /// Price in levels
    pub price: i32,
    /// Pieces of material the anvil needs for mending
    units: i32,
    /// The anvil changes nothing but the name.
    renames: bool,
    /// Levels the player has
    pub levels: i32,
    /// Size and lock of the maps within reach, by number
    pub sheets: Vec<(i32, u8, bool)>,
    /// Locked slots of a crafter
    pub closed: u16,
}

impl Bench {
    pub fn new() -> Self {
        Self { choice: -1, ..Self::default() }
    }
}

/// Consequences of taking a result
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Work {
    pub done: i32,
    /// Levels to pay
    pub levels: i32,
    /// Worth of the enchantments that were ground off
    pub worth: i32,
}

fn all(data: &GameData, registry: &str, tag: &str) -> Vec<i32> {
    data.tag(&format!("minecraft:{registry}"), &format!("minecraft:{tag}")).to_vec()
}

fn is_curse(data: &GameData, id: i32) -> bool {
    data.tag("minecraft:enchantment", "minecraft:curse").contains(&id)
}

fn is_banner(data: &GameData, item: &ItemStack) -> bool {
    data.item(item.id).short_name().ends_with("_banner")
}

fn compatible(data: &GameData, a: i32, b: i32) -> bool {
    let bars = |a: i32, b: i32| data.enchantments.get(a as usize).is_some_and(|e| e.excludes.contains(&b));
    !bars(a, b) && !bars(b, a)
}

/// Recipes of the stonecutter for this material as result and count
pub fn cuts(data: &GameData, item: i32) -> Vec<(i32, i32)> {
    let fits = data.cutting.iter().filter(|r| r.input.contains(&item));
    fits.map(|r| (r.result, i32::from(r.count).max(1))).collect()
}

/// Patterns the loom offers
pub fn patterns(data: &GameData, item: &ItemStack) -> Vec<i32> {
    if item.is_empty() { all(data, "banner_pattern", "no_item_required") } else { data.item(item.id).patterns.clone() }
}

/// May this item lie in this input of the workplace?
pub fn accepts(data: &GameData, kind: Kind, slot: usize, item: &ItemStack) -> bool {
    let info = data.item(item.id);
    let name = info.short_name();
    match (kind, slot) {
        (Kind::Smithing, 0) => data.smithing.iter().any(|r| r.template.contains(&item.id)),
        (Kind::Smithing, 1) => data.smithing.iter().any(|r| r.base.contains(&item.id)),
        (Kind::Smithing, 2) => data.smithing.iter().any(|r| r.addition.contains(&item.id)),
        (Kind::Loom, 0) => is_banner(data, item),
        (Kind::Loom, 1) => info.dye.is_some(),
        (Kind::Loom, 2) => !info.patterns.is_empty(),
        (Kind::Cartography, 0) => item.map().is_some(),
        (Kind::Cartography, 1) => matches!(name, "paper" | "map" | "glass_pane"),
        (Kind::Grindstone, _) => info.max_damage > 0 || !item.magic().is_empty(),
        (Kind::Enchanting, 1) => name == "lapis_lazuli",
        (Kind::Brewing, 0..=2) => {
            all(data, "item", "brewing_potion_inputs").contains(&item.id)
                || data.brewing.iter().any(|r| r.input.0 == item.id)
        }
        (Kind::Brewing, 3) => data.brewing.iter().any(|r| r.reagent.contains(&item.id)),
        (Kind::Brewing, _) => info.brew_fuel > 0,
        (Kind::Beacon, _) => all(data, "item", "beacon_payment_items").contains(&item.id),
        _ => true,
    }
}

/// What lies in the result cell
pub fn result(data: &GameData, kind: Kind, slots: &[ItemStack], bench: &mut Bench, creative: bool) -> ItemStack {
    match kind {
        Kind::Stonecutter => cut(data, &slots[0], bench),
        Kind::Smithing => forge(data, &slots[0], &slots[1], &slots[2]),
        Kind::Loom => weave(data, &slots[0], &slots[1], &slots[2], bench),
        Kind::Cartography => chart(data, &slots[0], &slots[1], bench),
        Kind::Anvil => mend(data, &slots[0], &slots[1], bench, creative).unwrap_or_else(|| {
            bench.price = 0;
            ItemStack::EMPTY
        }),
        Kind::Grindstone => grind(data, &slots[0], &slots[1]),
        _ => ItemStack::EMPTY,
    }
}

/// Uses up what the result was made of.
pub fn spend(data: &GameData, kind: Kind, slots: &mut [ItemStack], bench: &Bench, creative: bool, work: &mut Work) {
    work.done += 1;
    match kind {
        Kind::Stonecutter => _ = slots[0].split(1),
        Kind::Smithing => slots[..3].iter_mut().for_each(|item| _ = item.split(1)),
        // The pattern stays.
        Kind::Loom | Kind::Cartography => slots[..2].iter_mut().for_each(|item| _ = item.split(1)),
        Kind::Anvil => {
            work.levels += if creative { 0 } else { bench.price };
            slots[0] = ItemStack::EMPTY;
            if bench.units > 0 {
                slots[1].split(bench.units);
            } else if !bench.renames {
                slots[1] = ItemStack::EMPTY;
            }
        }
        Kind::Grindstone => {
            for item in &mut slots[..2] {
                let item = std::mem::take(item);
                let kinds = item.magic().into_iter().filter(|(id, _)| !is_curse(data, *id));
                let worth = |(id, level): (i32, i32)| {
                    data.enchantments.get(id as usize).map_or(0, |e| e.min_cost.0 + e.min_cost.1 * (level - 1))
                };
                work.worth += kinds.map(worth).sum::<i32>();
            }
        }
        _ => {}
    }
}

/// What becomes of a map on the cartography table
fn chart(data: &GameData, map: &ItemStack, extra: &ItemStack, bench: &Bench) -> ItemStack {
    let result = match data.item(extra.id).short_name() {
        "map" if all(data, "item", "clonable_maps").contains(&map.id) => return map.with_count(2),
        "paper" => altered(data, map, MapChange::Scale, &bench.sheets),
        "glass_pane" => altered(data, map, MapChange::Lock, &bench.sheets),
        _ => None,
    };
    result.unwrap_or_default()
}

/// An enlarged or locked map, provided that is still possible.
fn altered(data: &GameData, map: &ItemStack, change: MapChange, sheets: &[(i32, u8, bool)]) -> Option<ItemStack> {
    let id = map.map()?;
    let (_, scale, _) = sheets.iter().find(|(known, _, locked)| *known == id && !locked)?;
    if change == MapChange::Scale && (*scale >= 4 || !all(data, "item", "extendable_maps").contains(&map.id)) {
        return None;
    }
    let mut item = map.with_count(1);
    item.set_map_change(Some(change));
    Some(item)
}

/// Maps in the crafting grid: copied with empty ones or enlarged with paper all around.
pub fn copy_map(data: &GameData, grid: &[ItemStack], bench: &Bench) -> ItemStack {
    let mut maps = grid.iter().filter(|item| item.map().is_some());
    let (Some(map), None) = (maps.next(), maps.next()) else { return ItemStack::EMPTY };
    let count = |name: &str| grid.iter().filter(|item| data.item(item.id).short_name() == name).count();
    let used = grid.iter().filter(|item| !item.is_empty()).count();
    let blank = count("map");
    if blank > 0 && used == blank + 1 && all(data, "item", "clonable_maps").contains(&map.id) {
        return map.with_count(blank as i32 + 1);
    }
    if grid.len() == 9 && grid[4].map().is_some() && count("paper") == 8 {
        return altered(data, map, MapChange::Scale, &bench.sheets).unwrap_or_default();
    }
    ItemStack::EMPTY
}

fn cut(data: &GameData, item: &ItemStack, bench: &mut Bench) -> ItemStack {
    if bench.basis != item.id {
        (bench.basis, bench.choice) = (item.id, -1);
    }
    let chosen = usize::try_from(bench.choice).ok().and_then(|i| cuts(data, item.id).get(i).copied());
    chosen.map_or(ItemStack::EMPTY, |(id, count)| ItemStack::new(id, count))
}

fn forge(data: &GameData, template: &ItemStack, base: &ItemStack, addition: &ItemStack) -> ItemStack {
    let fits = |r: &&rc_data::raw::RawSmithing| {
        r.template.contains(&template.id) && r.base.contains(&base.id) && r.addition.contains(&addition.id)
    };
    let Some(recipe) = data.smithing.iter().find(fits) else { return ItemStack::EMPTY };
    let mut out = base.with_count(1);
    if recipe.trim {
        let Some(material) = data.item(addition.id).trim_material else { return ItemStack::EMPTY };
        let trim = (material, recipe.result);
        if base.trim() == Some(trim) {
            return ItemStack::EMPTY;
        }
        out.set_trim(trim);
    } else {
        out.id = recipe.result;
    }
    out
}

fn weave(data: &GameData, banner: &ItemStack, dye: &ItemStack, item: &ItemStack, bench: &mut Bench) -> ItemStack {
    let Some(color) = data.item(dye.id).dye.filter(|_| !banner.is_empty() && !dye.is_empty()) else {
        (bench.choice, bench.basis) = (-1, -1);
        return ItemStack::EMPTY;
    };
    let offered = patterns(data, item);
    // The list changes with the item in the third cell, the selected pattern stays selected.
    let chosen = usize::try_from(bench.choice).ok().and_then(|i| offered.get(i).copied());
    let same = offered.iter().position(|p| *p == bench.basis);
    let pick = match (&offered[..], chosen) {
        ([only], _) => Some((0, *only)),
        (_, Some(pattern)) if bench.basis < 0 || pattern == bench.basis => Some((bench.choice as usize, pattern)),
        _ if bench.choice >= 0 => same.map(|i| (i, bench.basis)),
        _ => None,
    };
    let layers = banner.patterns();
    let Some(((index, pattern), mut layers)) = pick.zip(layers).filter(|(_, l)| l.len() < MAX_LAYERS) else {
        (bench.choice, bench.basis) = (-1, -1);
        return ItemStack::EMPTY;
    };
    (bench.choice, bench.basis) = (index as i32, pattern);
    layers.push((pattern, color));
    let mut out = banner.with_count(1);
    out.set_patterns(&layers);
    out
}

/// Each use in an anvil makes the next one more expensive.
fn dearer(cost: i32) -> i32 {
    cost.saturating_mul(2).saturating_add(1)
}

/// Mends, combines and renames. `None` if nothing sensible comes out.
fn mend(data: &GameData, item: &ItemStack, other: &ItemStack, bench: &mut Bench, creative: bool) -> Option<ItemStack> {
    (bench.price, bench.units, bench.renames) = (0, 0, false);
    if item.is_empty() {
        return None;
    }
    let mut out = item.clone();
    let mut magic = item.magic();
    let max = data.item(item.id).max_damage;
    let wears = max > 0 && !item.is_unbreakable();
    let mut cost = 0;
    if !other.is_empty() {
        let book = data.item(other.id).short_name() == "enchanted_book";
        if wears && data.item(item.id).mended_by.contains(&other.id) {
            let mut step = out.damage().min(max / 4);
            if step <= 0 {
                return None;
            }
            while step > 0 && bench.units < other.count {
                out.set_damage(out.damage() - step);
                cost += 1;
                bench.units += 1;
                step = out.damage().min(max / 4);
            }
        } else {
            if !book && (item.id != other.id || !wears) {
                return None;
            }
            if wears && !book {
                let left = (max - item.damage()) + (max - other.damage()) + max * 12 / 100;
                let damage = (max - left).max(0);
                if damage < out.damage() {
                    out.set_damage(damage);
                    cost += 2;
                }
            }
            let (mut taken, mut refused) = (false, false);
            for (id, level) in other.magic() {
                let Some(kind) = data.enchantments.get(id as usize) else { continue };
                let own = magic.iter().find(|(o, _)| *o == id).map_or(0, |(_, level)| *level);
                let level = if own == level { level + 1 } else { level.max(own) }.min(kind.max_level);
                let clashes = magic.iter().filter(|(o, _)| *o != id && !compatible(data, *o, id)).count() as i32;
                cost += clashes;
                let bound = data.item(item.id).short_name() == "enchanted_book";
                if clashes > 0 || !(kind.items.contains(&item.id) || creative || bound) {
                    refused = true;
                    continue;
                }
                taken = true;
                magic.retain(|(o, _)| *o != id);
                magic.push((id, level));
                cost += level * if book { (kind.anvil_cost / 2).max(1) } else { kind.anvil_cost };
                if item.count > 1 {
                    cost = TOO_EXPENSIVE;
                }
            }
            if refused && !taken {
                return None;
            }
        }
    }
    let mut naming = 0;
    match bench.name.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
        None if item.custom_name().is_some() => {
            naming = 1;
            out.clear_name();
        }
        Some(_) if bench.name != item.plain_name() => {
            naming = 1;
            out.set_name(&Text::new(bench.name.clone().unwrap_or_default()));
        }
        _ => {}
    }
    cost += naming;
    if cost <= 0 {
        return None;
    }
    let before = item.repair_cost().max(0);
    bench.price = before.saturating_add(other.repair_cost().max(0)).saturating_add(cost);
    if naming == cost {
        bench.price = bench.price.min(TOO_EXPENSIVE - 1);
        bench.renames = true;
    }
    if bench.price >= TOO_EXPENSIVE && !creative {
        // The price stays visible so that the client can say what is wrong.
        return Some(ItemStack::EMPTY);
    }
    let known = before.max(other.repair_cost());
    out.set_repair_cost(if naming == cost { known } else { dearer(known) });
    out.set_magic(&magic);
    Some(out)
}

fn grind(data: &GameData, one: &ItemStack, two: &ItemStack) -> ItemStack {
    if one.count > 1 || two.count > 1 || one.is_empty() && two.is_empty() {
        return ItemStack::EMPTY;
    }
    let mut out = if one.is_empty() || two.is_empty() {
        let item = if one.is_empty() { two } else { one };
        if item.magic().is_empty() {
            return ItemStack::EMPTY;
        }
        item.clone()
    } else {
        if one.id != two.id {
            return ItemStack::EMPTY;
        }
        let max = data.item(one.id).max_damage;
        if max > 0 && !one.is_unbreakable() {
            let left = (max - one.damage()) + (max - two.damage()) + max * 5 / 100;
            let mut out = one.clone();
            out.set_damage((max - left).max(0));
            out
        } else if one.max_stack() < 2 || !one.matches(two) {
            return ItemStack::EMPTY;
        } else {
            one.with_count(2)
        }
    };
    let mut curses: Vec<(i32, i32)> = Vec::new();
    for (id, level) in one.magic().into_iter().chain(two.magic()).filter(|(id, _)| is_curse(data, *id)) {
        if !curses.iter().any(|(known, _)| *known == id) {
            curses.push((id, level));
        }
    }
    out.set_magic(&curses);
    if curses.is_empty() && data.item(out.id).short_name() == "enchanted_book" {
        out.id = data.item_id("book").unwrap_or(out.id);
    }
    out.set_repair_cost(curses.iter().fold(0, |cost, _| dearer(cost)));
    out
}

// ---- Enchanting --------------------------------------------------------------------------

/// Cells around an enchanting table where bookshelves count, each with the cell that has to be free
pub fn shelf_spots() -> impl Iterator<Item = ([i32; 3], [i32; 3])> {
    let square = (-2..=2).flat_map(|x| (-2..=2).map(move |z| (x, z)));
    let rim = square.filter(|(x, z): &(i32, i32)| x.abs() == 2 || z.abs() == 2);
    rim.flat_map(|(x, z)| (0..=1).map(move |y| ([x, y, z], [x / 2, y, z / 2])))
}

pub fn enchantable(data: &GameData, item: &ItemStack) -> bool {
    !item.is_empty() && data.item(item.id).enchantable > 0 && item.magic().is_empty()
}

/// What the table really gives for one of the three offers
pub fn blessing(data: &GameData, item: &ItemStack, seed: i32, slot: usize, price: i32) -> Vec<(i32, i32)> {
    let mut rng = Rng::new(i64::from(seed.wrapping_add(slot as i32)) as u64);
    let choices = all(data, "enchantment", "in_enchanting_table");
    let mut out = choose_enchantments(data, item.id, &choices, price, &mut rng);
    if data.item(item.id).short_name() == "book" && out.len() > 1 {
        out.remove(rng.below(out.len() as u32) as usize);
    }
    out
}

/// The three offers: price in levels and one enchantment as a hint
pub fn offers(data: &GameData, item: &ItemStack, seed: i32, shelves: i32) -> [(i32, i32, i32); 3] {
    let none = (0, -1, -1);
    if !enchantable(data, item) {
        return [none; 3];
    }
    let mut rng = Rng::new(i64::from(seed) as u64);
    let shelves = shelves.clamp(0, 15);
    std::array::from_fn(|slot| {
        let base = 1 + rng.below(8) as i32 + (shelves >> 1) + rng.below(shelves as u32 + 1) as i32;
        let price = match slot {
            0 => (base / 3).max(1),
            1 => base * 2 / 3 + 1,
            _ => base.max(shelves * 2),
        };
        if price < slot as i32 + 1 {
            return none;
        }
        let hint = blessing(data, item, seed, slot, price);
        let shown = hint.get((seed as u32 as usize).wrapping_add(slot) % hint.len().max(1));
        shown.map_or((price, -1, -1), |(id, level)| (price, *id, *level))
    })
}

/// Enchants an item, a book turns into an enchanted one.
pub fn bestow(data: &GameData, item: &ItemStack, magic: &[(i32, i32)]) -> ItemStack {
    let mut out = item.with_count(1);
    if data.item(item.id).short_name() == "book" {
        out.id = data.item_id("enchanted_book").unwrap_or(out.id);
    }
    out.set_magic(magic);
    out
}

// ---- Brewing -----------------------------------------------------------------------------

/// What this bottle turns into
fn brewed(data: &GameData, bottle: &ItemStack, reagent: i32) -> Option<ItemStack> {
    let kind = bottle.potion_kind()?;
    let fits = |r: &&rc_data::raw::RawBrewing| {
        r.input.0 == bottle.id && r.input.1.contains(&kind) && r.reagent.contains(&reagent)
    };
    let (id, potion) = data.brewing.iter().find(fits)?.output;
    let mut out = ItemStack::new(id, 1);
    out.set_potion(potion);
    Some(out)
}

/// What a tick in the brewing stand led to
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Brewed {
    /// Something still happens in it.
    pub busy: bool,
    pub finished: bool,
    /// What is left of the ingredient and has no room
    pub rest: Option<ItemStack>,
}

pub fn brew(data: &GameData, stand: &mut Brewing) -> Brewed {
    let mut out = Brewed::default();
    let uses = data.item(stand.items[4].id).brew_fuel;
    if stand.fuel <= 0 && uses > 0 && !stand.items[4].is_empty() {
        (stand.fuel, stand.fuel_total) = (uses, uses);
        stand.items[4].split(1);
    }
    let reagent = if stand.items[3].is_empty() { 0 } else { stand.items[3].id };
    let ready = reagent > 0 && stand.items[..3].iter().any(|b| brewed(data, b, reagent).is_some());
    if stand.left > 0 {
        stand.left -= 1;
        if !ready || stand.reagent != reagent {
            stand.left = 0;
        } else if stand.left == 0 {
            for bottle in &mut stand.items[..3] {
                if let Some(potion) = brewed(data, bottle, reagent) {
                    *bottle = potion;
                }
            }
            stand.items[3].split(1);
            let rest = data.item(reagent).remainder;
            if rest > 0 {
                let rest = ItemStack::new(rest, 1);
                if stand.items[3].is_empty() {
                    stand.items[3] = rest;
                } else {
                    out.rest = Some(rest);
                }
            }
            out.finished = true;
        }
        out.busy = true;
    } else if ready && stand.fuel > 0 {
        stand.fuel -= 1;
        (stand.left, stand.total, stand.reagent) = (BREW_TICKS, BREW_TICKS, reagent);
        out.busy = true;
    }
    out
}
