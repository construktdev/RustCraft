//! Evaluation of the loot tables for blocks, creatures and chests.

use crate::raw::{Amount, Condition, Entry, LootTable, Modifier};
use crate::{GameData, Rng};

/// References between tables end at this depth at the latest.
const MAX_DEPTH: u32 = 8;

/// Circumstances the loot depends on.
#[derive(Clone, Copy, Default)]
pub struct LootContext<'a> {
    pub state: u16,
    pub tool: i32,
    /// Enchantments of the tool as name and level
    pub enchantments: &'a [(&'a str, i32)],
    /// A player was involved.
    pub by_player: bool,
    pub burning: bool,
    pub size: i32,
    pub look: &'a str,
    pub biome: &'a str,
    pub captain: bool,
    /// Whoever fishes in open water also finds treasure.
    pub open_water: bool,
    pub luck: i32,
}

/// A rolled stack including its special features
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drop {
    pub item: i32,
    pub count: i32,
    /// Remaining durability as a fraction
    pub wear: Option<f32>,
    pub potion: Option<i32>,
    pub enchantments: Vec<(i32, i32)>,
    pub color: Option<i32>,
    /// Effect and duration of a suspicious stew
    pub stew: Option<(i32, i32)>,
    pub omen: Option<i32>,
}

impl LootContext<'_> {
    fn level(&self, name: &str) -> i32 {
        self.enchantments.iter().find(|(n, _)| *n == name).map_or(0, |(_, level)| *level)
    }
}

/// Rolls the loot. The result is item IDs with counts.
pub fn roll(data: &GameData, table: &LootTable, context: &LootContext<'_>, rng: &mut Rng) -> Vec<(i32, i32)> {
    draw(data, table, context, rng).into_iter().map(|drop| (drop.item, drop.count)).collect()
}

/// Applies the special features of an offer to its item.
pub fn refine(data: &GameData, modifiers: &[Modifier], rng: &mut Rng, drop: &mut Drop) {
    apply(data, modifiers, &LootContext::default(), rng, drop);
}

/// Rolls the loot with all special features.
pub fn draw(data: &GameData, table: &LootTable, context: &LootContext<'_>, rng: &mut Rng) -> Vec<Drop> {
    let mut out = Vec::new();
    fill(data, table, context, rng, &mut out, 0);
    out.retain(|drop| drop.count > 0);
    out
}

fn fill(data: &GameData, table: &LootTable, context: &LootContext<'_>, rng: &mut Rng, out: &mut Vec<Drop>, depth: u32) {
    let first = out.len();
    for pool in &table.pools {
        if !test(data, &pool.when, context, rng) {
            continue;
        }
        for _ in 0..amount(&pool.rolls, rng) {
            let start = out.len();
            pick(data, &pool.entries, context, rng, out, depth);
            for drop in &mut out[start..] {
                apply(data, &pool.modifiers, context, rng, drop);
            }
        }
    }
    for drop in &mut out[first..] {
        apply(data, &table.modifiers, context, rng, drop);
    }
}

/// Weighted choice of one entry among those that apply.
fn pick(data: &GameData, entries: &[Entry], context: &LootContext<'_>, rng: &mut Rng, out: &mut Vec<Drop>, depth: u32) {
    let mut candidates: Vec<(&Entry, i32)> = Vec::new();
    for entry in entries {
        expand(data, entry, context, rng, &mut candidates);
    }
    let total: i32 = candidates.iter().map(|c| c.1).sum();
    if total <= 0 {
        return;
    }
    let mut remaining = rng.below(total as u32) as i32;
    for (entry, weight) in candidates {
        remaining -= weight;
        if remaining >= 0 {
            continue;
        }
        match entry {
            Entry::Item { item, modifiers, .. } => {
                let mut drop = Drop { item: *item, count: 1, ..Drop::default() };
                apply(data, modifiers, context, rng, &mut drop);
                out.push(drop);
            }
            Entry::Table { name, modifiers, .. } if depth < MAX_DEPTH => {
                let start = out.len();
                if let Some(table) = data.named_loot(name) {
                    fill(data, table, context, rng, out, depth + 1);
                }
                for drop in &mut out[start..] {
                    apply(data, modifiers, context, rng, drop);
                }
            }
            _ => {}
        }
        return;
    }
}

/// Resolves alternatives and groups into simple entries.
fn expand<'a>(
    data: &GameData,
    entry: &'a Entry,
    context: &LootContext<'_>,
    rng: &mut Rng,
    out: &mut Vec<(&'a Entry, i32)>,
) -> bool {
    match entry {
        Entry::Empty { weight, when } | Entry::Item { weight, when, .. } | Entry::Table { weight, when, .. } => {
            let hit = test(data, when, context, rng);
            if hit {
                let bonus = if let Entry::Table { quality, .. } = entry { quality * context.luck } else { 0 };
                out.push((entry, (weight + bonus).max(0)));
            }
            hit
        }
        Entry::First { children, when } => {
            test(data, when, context, rng) && children.iter().any(|c| expand(data, c, context, rng, out))
        }
        Entry::All { children, when } => {
            let hit = test(data, when, context, rng);
            if hit {
                for child in children {
                    expand(data, child, context, rng, out);
                }
            }
            hit
        }
    }
}

fn test(data: &GameData, condition: &Condition, context: &LootContext<'_>, rng: &mut Rng) -> bool {
    match condition {
        Condition::Always => true,
        Condition::Never => false,
        Condition::ToolIs(items) => items.contains(&context.tool),
        Condition::ToolEnchanted(name) => context.level(name) > 0,
        Condition::State(props) => {
            props.iter().all(|(key, value)| data.prop(context.state, key) == Some(value.as_str()))
        }
        Condition::Chance(chance) => rng.f32() < *chance,
        Condition::TableBonus(name, chances) => {
            let index = (context.level(name).max(0) as usize).min(chances.len().saturating_sub(1));
            chances.get(index).is_some_and(|chance| rng.f32() < *chance)
        }
        Condition::ByPlayer => context.by_player,
        Condition::Burning => context.burning,
        Condition::LootingChance(plain, first, more) => {
            let level = context.level("minecraft:looting");
            rng.f32() < if level > 0 { first + more * (level - 1) as f32 } else { *plain }
        }
        Condition::Size(min, max) => (*min..=*max).contains(&context.size),
        Condition::Look(look) => context.look == look,
        Condition::Captain => context.captain,
        Condition::OpenWater => context.open_water,
        Condition::Biome(names) => names.iter().any(|name| crate::short(name) == crate::short(context.biome)),
        Condition::Not(inner) => !test(data, inner, context, rng),
        Condition::Any(list) => list.iter().any(|c| test(data, c, context, rng)),
        Condition::All(list) => list.iter().all(|c| test(data, c, context, rng)),
    }
}

fn apply(data: &GameData, modifiers: &[Modifier], context: &LootContext<'_>, rng: &mut Rng, drop: &mut Drop) {
    for modifier in modifiers {
        match modifier {
            Modifier::SetCount(value, add, when) => {
                if test(data, when, context, rng) {
                    let value = amount(value, rng);
                    drop.count = if *add { drop.count + value } else { value };
                }
            }
            Modifier::OreDrops(name) => {
                let level = context.level(name);
                if level > 0 {
                    drop.count *= (rng.below(level as u32 + 2) as i32 - 1).max(0) + 1;
                }
            }
            Modifier::UniformBonus(name, multiplier) => {
                drop.count += rng.below((multiplier * context.level(name)).max(0) as u32 + 1) as i32;
            }
            Modifier::BinomialBonus(name, extra, probability) => {
                drop.count += binomial(context.level(name) + extra, *probability, rng);
            }
            Modifier::Limit(min, max) => {
                drop.count = drop.count.max(min.unwrap_or(i32::MIN)).min(max.unwrap_or(i32::MAX));
            }
            Modifier::Looting(value, limit) => {
                let level = context.level("minecraft:looting");
                if level > 0 {
                    let share = match value {
                        Amount::Uniform(min, max) => min + rng.f32() * (max - min),
                        other => amount(other, rng) as f32,
                    };
                    drop.count += (level as f32 * share).round() as i32;
                    if *limit > 0 {
                        drop.count = drop.count.min(*limit);
                    }
                }
            }
            Modifier::Smelt(when) => {
                if test(data, when, context, rng) {
                    let made = data.smelting.iter().find(|r| r.kind == "smelting" && r.input.contains(&drop.item));
                    drop.item = made.map_or(drop.item, |recipe| recipe.result);
                }
            }
            Modifier::Wear(min, max) => drop.wear = Some(min + rng.f32() * (max - min)),
            Modifier::Potion(kind) => drop.potion = Some(*kind),
            Modifier::EnchantOne(choices) => {
                let book = matches!(data.item(drop.item).short_name(), "book" | "enchanted_book");
                let fits = |id: &&i32| {
                    book || data.enchantments.get(**id as usize).is_some_and(|e| e.items.contains(&drop.item))
                };
                let choices: Vec<i32> = choices.iter().filter(fits).copied().collect();
                if !choices.is_empty() {
                    let id = choices[rng.below(choices.len() as u32) as usize];
                    let level = 1 + rng.below(data.enchantments[id as usize].max_level.max(1) as u32) as i32;
                    drop.enchantments.push((id, level));
                }
                bind(data, drop);
            }
            Modifier::EnchantLevels(choices, levels) => {
                let levels = amount(levels, rng);
                drop.enchantments = choose_enchantments(data, drop.item, choices, levels, rng);
                bind(data, drop);
            }
            Modifier::Enchant(levels) => {
                drop.enchantments.extend(levels);
                bind(data, drop);
            }
            Modifier::PotionOne(kinds) if !kinds.is_empty() => {
                drop.potion = Some(kinds[rng.below(kinds.len() as u32) as usize]);
            }
            Modifier::Dye(count) => {
                let dyes: Vec<i32> =
                    (0..amount(count, rng).max(1)).map(|_| DYES[rng.below(DYES.len() as u32) as usize]).collect();
                drop.color = Some(mix(&dyes));
            }
            Modifier::Stew(effects) if !effects.is_empty() => {
                drop.stew = Some(effects[rng.below(effects.len() as u32) as usize]);
            }
            Modifier::PotionOne(_) | Modifier::Stew(_) => {}
            Modifier::Omen(level) => drop.omen = Some(amount(level, rng)),
        }
    }
}

fn amount(value: &Amount, rng: &mut Rng) -> i32 {
    match value {
        Amount::Constant(v) => v.round() as i32,
        Amount::Uniform(min, max) => {
            let (min, max) = (min.round() as i32, max.round() as i32);
            min + rng.below((max - min).max(0) as u32 + 1) as i32
        }
        Amount::Binomial(n, p) => binomial(*n, *p, rng),
    }
}

/// Colors of the dyes in the order of their numbers
pub const DYES: [i32; 16] = [
    0xF9_FFFE, 0xF9_801D, 0xC7_4EBD, 0x3A_B3DA, 0xFE_D83D, 0x80_C71F, 0xF3_8BAA, 0x47_4F52, 0x9D_9D97, 0x16_9C9C,
    0x89_32B8, 0x3C_44AA, 0x83_5432, 0x5E_7C16, 0xB0_2E26, 0x1D_1D21,
];

/// Mixes colors the way leather takes them on: the average, but no darker than its parts.
pub fn mix(colors: &[i32]) -> i32 {
    let count = colors.len().max(1) as i32;
    let parts = |color: i32| [color >> 16 & 0xFF, color >> 8 & 0xFF, color & 0xFF];
    let brightest = |color: [i32; 3]| color.into_iter().max().unwrap_or(0);
    let sum = colors.iter().fold([0; 3], |sum: [i32; 3], c| std::array::from_fn(|i| sum[i] + parts(*c)[i]));
    let mean = sum.map(|v| v / count);
    let wanted = colors.iter().map(|c| brightest(parts(*c))).sum::<i32>() as f32 / count as f32;
    let shown = brightest(mean).max(1) as f32;
    mean.iter().fold(0, |out, v| out << 8 | ((*v as f32 * wanted / shown) as i32).min(255))
}

fn binomial(n: i32, p: f32, rng: &mut Rng) -> i32 {
    (0..n).filter(|_| rng.f32() < p).count() as i32
}

/// An enchanted book is a different item from an empty one.
fn bind(data: &GameData, drop: &mut Drop) {
    if data.item(drop.item).short_name() == "book" && !drop.enchantments.is_empty() {
        drop.item = data.item_id("enchanted_book").unwrap_or(drop.item);
    }
}

/// Enchantments as at the table: high costs bring high levels and more often several.
pub fn choose_enchantments(data: &GameData, item: i32, choices: &[i32], levels: i32, rng: &mut Rng) -> Vec<(i32, i32)> {
    let ability = data.item(item).enchantable;
    let mut out: Vec<(i32, i32)> = Vec::new();
    if ability <= 0 {
        return out;
    }
    let half = (ability / 4 + 1) as u32;
    let mut cost = levels + 1 + (rng.below(half) + rng.below(half)) as i32;
    let sway = (rng.f32() + rng.f32() - 1.0) * 0.15;
    cost = (cost as f32 * (1.0 + sway)).round().max(1.0) as i32;
    let book = data.item(item).short_name() == "book";
    let mut open: Vec<(i32, i32, i32)> = Vec::new();
    for id in choices {
        let Some(kind) = data.enchantments.get(*id as usize).filter(|e| book || e.items.contains(&item)) else {
            continue;
        };
        let at = |(base, step): (i32, i32), level: i32| base + step * (level - 1);
        let level =
            (1..=kind.max_level).rev().find(|l| (at(kind.min_cost, *l)..=at(kind.max_cost, *l)).contains(&cost));
        open.extend(level.map(|level| (*id, level, kind.weight)));
    }
    loop {
        let total: i32 = open.iter().map(|e| e.2).sum();
        if total <= 0 {
            return out;
        }
        let mut left = rng.below(total as u32) as i32;
        let found = open.iter().position(|e| {
            left -= e.2;
            left < 0
        });
        let Some((id, level, _)) = found.map(|i| open[i]) else { return out };
        out.push((id, level));
        let kinds = &data.enchantments;
        open.retain(|(other, ..)| {
            *other != id
                && !kinds[id as usize].excludes.contains(other)
                && !kinds[*other as usize].excludes.contains(&id)
        });
        if rng.below(50) as i32 > cost {
            return out;
        }
        cost /= 2;
    }
}
