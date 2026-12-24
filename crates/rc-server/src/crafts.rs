//! Recipes with rules of their own: what comes out depends on more than the kind of ingredients.

use rc_data::GameData;
use rc_data::loot::{DYES, mix};
use rc_world::ItemStack;
use rc_world::item::Star;

use crate::props::color_of;

/// Colors of the dyes in fireworks, in the order of their numbers
const SPARKS: [i32; 16] = [
    0xF0_F0F0, 0xEB_8844, 0xC3_54CD, 0x66_89D3, 0xDE_CF2A, 0x41_CD34, 0xD8_8198, 0x43_4343, 0xAB_ABAB, 0x28_7697,
    0x7B_2FBE, 0x25_3192, 0x51_301A, 0x3B_511A, 0xB3_312C, 0x1E_1B1B,
];
/// Layers a banner can have so that it can still be copied
const LAYERS: usize = 6;

fn name(item: &ItemStack) -> &'static str {
    rc_data::data().item(item.id).short_name()
}

/// Result of a crafting grid of this width, if one of the special recipes applies.
pub fn special(data: &GameData, grid: &[ItemStack], width: usize) -> ItemStack {
    let used: Vec<&ItemStack> = grid.iter().filter(|item| !item.is_empty()).collect();
    if used.len() < 2 {
        return ItemStack::EMPTY;
    }
    let made = mend(data, &used)
        .or_else(|| tint(data, &used))
        .or_else(|| recolor(data, &used))
        .or_else(|| copy_banner(&used))
        .or_else(|| copy_book(&used))
        .or_else(|| emblazon(&used))
        .or_else(|| rocket(&used))
        .or_else(|| star(data, &used))
        .or_else(|| fade(data, &used))
        .or_else(|| stew(data, &used));
    // The remaining ones need their ingredients in certain places.
    made.or_else(|| (width == 3).then(|| pot(data, grid).or_else(|| tip(data, grid)))?).unwrap_or_default()
}

/// Cell whose item is only a template and stays in the grid
pub fn template(grid: &[ItemStack]) -> Option<usize> {
    let used = || grid.iter().enumerate().filter(|(_, item)| !item.is_empty());
    if let Some((cell, _)) = used().find(|(_, item)| name(item) == "written_book") {
        return Some(cell);
    }
    let banners = used().all(|(_, item)| name(item).ends_with("_banner"));
    used().find(|(_, item)| banners && item.patterns().is_none_or(|layers| !layers.is_empty())).map(|(cell, _)| cell)
}

/// Splits the grid into the only item that fits and everything else.
fn single<'a>(
    used: &[&'a ItemStack],
    fits: impl Fn(&ItemStack) -> bool,
) -> Option<(&'a ItemStack, Vec<&'a ItemStack>)> {
    let (found, rest): (Vec<&ItemStack>, Vec<&ItemStack>) = used.iter().partition(|item| fits(item));
    (found.len() == 1).then(|| (found[0], rest))
}

fn dyes(data: &GameData, items: &[&ItemStack]) -> Option<Vec<usize>> {
    let dyes = items.iter().map(|item| data.item(item.id).dye.map(|dye| dye as usize & 15));
    dyes.collect::<Option<Vec<_>>>().filter(|dyes| !dyes.is_empty())
}

/// Two damaged items of the same kind become one. Only curses remain on it.
fn mend(data: &GameData, used: &[&ItemStack]) -> Option<ItemStack> {
    let &[a, b] = used else { return None };
    let max = data.item(a.id).max_damage;
    if a.id != b.id || max <= 0 || a.count != 1 || b.count != 1 {
        return None;
    }
    let left = (max - a.damage()) + (max - b.damage()) + max * 5 / 100;
    let mut out = ItemStack::new(a.id, 1);
    out.set_damage((max - left).max(0));
    let curses = data.tag("minecraft:enchantment", "minecraft:curse");
    for (curse, level) in a.enchantments().into_iter().chain(b.enchantments()) {
        let id = data.registry_id("minecraft:enchantment", curse).filter(|id| curses.contains(id));
        let known = out.enchantments().iter().find(|(n, _)| *n == curse).map_or(0, |(_, level)| *level);
        if let Some(id) = id.filter(|_| level > known) {
            out.enchant(id, level);
        }
    }
    Some(out)
}

/// Leather takes on the mixture of all dyes and its previous color.
fn tint(data: &GameData, used: &[&ItemStack]) -> Option<ItemStack> {
    let (target, rest) = single(used, |item| {
        matches!(name(item), "leather_horse_armor" | "wolf_armor")
            || matches!(name(item).strip_prefix("leather_"), Some("helmet" | "chestplate" | "leggings" | "boots"))
    })?;
    let colors: Vec<i32> = target.dye().into_iter().chain(dyes(data, &rest)?.iter().map(|dye| DYES[*dye])).collect();
    let mut out = target.with_count(1);
    out.set_dye(mix(&colors));
    Some(out)
}

/// Shulker boxes and bundles keep their content when dyed.
fn recolor(data: &GameData, used: &[&ItemStack]) -> Option<ItemStack> {
    let kind = |item: &ItemStack| {
        ["shulker_box", "bundle"]
            .into_iter()
            .find(|kind| name(item) == *kind || name(item).ends_with(&format!("_{kind}")))
    };
    let (target, rest) = single(used, |item| kind(item).is_some())?;
    let &[dye] = rest.as_slice() else { return None };
    let color = crate::props::COLORS[data.item(dye.id).dye? as usize & 15];
    let mut out = target.with_count(1);
    out.id = data.item_id(&format!("{color}_{}", kind(target)?))?;
    (out.id != target.id).then_some(out)
}

fn copy_banner(used: &[&ItemStack]) -> Option<ItemStack> {
    let &[a, b] = used else { return None };
    if a.id != b.id || !name(a).ends_with("_banner") {
        return None;
    }
    let layers = [a.patterns()?.len(), b.patterns()?.len()];
    match layers {
        [1..=LAYERS, 0] => Some(a.with_count(1)),
        [0, 1..=LAYERS] => Some(b.with_count(1)),
        _ => None,
    }
}

/// Originals and copies of the original can be copied, copies of copies cannot.
fn copy_book(used: &[&ItemStack]) -> Option<ItemStack> {
    let (book, blank) = single(used, |item| name(item) == "written_book")?;
    if blank.is_empty() || blank.iter().any(|item| name(item) != "writable_book") || book.generation()? > 1 {
        return None;
    }
    let mut out = book.with_count(blank.len() as i32);
    out.age_book();
    Some(out)
}

/// A shield takes on the pattern of a banner.
fn emblazon(used: &[&ItemStack]) -> Option<ItemStack> {
    let (shield, rest) = single(used, |item| name(item) == "shield")?;
    let &[banner] = rest.as_slice() else { return None };
    let color = color_of(name(banner).strip_suffix("_banner")?)?;
    if !shield.patterns()?.is_empty() {
        return None;
    }
    let mut out = shield.with_count(1);
    out.set_patterns(&banner.patterns()?);
    out.set_base_color(color);
    Some(out)
}

fn rocket(used: &[&ItemStack]) -> Option<ItemStack> {
    let (_, rest) = single(used, |item| name(item) == "paper")?;
    let (powder, stars): (Vec<&ItemStack>, Vec<&ItemStack>) =
        rest.into_iter().partition(|item| name(item) == "gunpowder");
    if !(1..=3).contains(&powder.len()) || stars.iter().any(|item| name(item) != "firework_star") {
        return None;
    }
    let mut out = ItemStack::new(rc_data::data().item_id("firework_rocket")?, 3);
    let stars: Vec<Star> = stars.iter().filter_map(|item| item.star()).collect();
    out.set_rocket(powder.len() as i32, &stars);
    Some(out)
}

fn star(data: &GameData, used: &[&ItemStack]) -> Option<ItemStack> {
    let (_, rest) = single(used, |item| name(item) == "gunpowder")?;
    let skulls = data.tag("minecraft:item", "minecraft:skulls");
    let (mut out, mut shape, mut colors) = (Star::default(), None, Vec::new());
    for item in rest {
        let form = match name(item) {
            "fire_charge" => Some(1),
            "gold_nugget" => Some(2),
            "feather" => Some(4),
            _ => skulls.contains(&item.id).then_some(3),
        };
        match name(item) {
            _ if form.is_some() && shape.is_none() => shape = form,
            "diamond" if !out.trail => out.trail = true,
            "glowstone_dust" if !out.twinkle => out.twinkle = true,
            _ => colors.push(item),
        }
    }
    out.shape = shape.unwrap_or(0);
    out.colors = dyes(data, &colors)?.iter().map(|dye| SPARKS[*dye]).collect();
    let mut item = ItemStack::new(data.item_id("firework_star")?, 1);
    item.set_star(&out);
    Some(item)
}

/// Dyes give a star the colors it fades to.
fn fade(data: &GameData, used: &[&ItemStack]) -> Option<ItemStack> {
    let (item, rest) = single(used, |item| name(item) == "firework_star")?;
    let fades = dyes(data, &rest)?.iter().map(|dye| SPARKS[*dye]).collect();
    let mut out = item.with_count(1);
    out.set_star(&Star { fades, ..item.star().unwrap_or_default() });
    Some(out)
}

/// The flower decides what the stew does.
fn stew(data: &GameData, used: &[&ItemStack]) -> Option<ItemStack> {
    let (_, rest) = single(used, |item| name(item) == "bowl")?;
    let (flower, mushrooms) = single(&rest, |item| data.stews.iter().any(|stew| stew.0 == item.id))?;
    let fits = |item: &&ItemStack| data.tag("minecraft:item", "minecraft:mushrooms").contains(&item.id);
    if mushrooms.len() != 2 || !mushrooms.iter().all(fits) {
        return None;
    }
    let (_, effect, ticks) = *data.stews.iter().find(|stew| stew.0 == flower.id)?;
    let mut out = ItemStack::new(data.item_id("suspicious_stew")?, 1);
    out.set_stew(effect, ticks);
    Some(out)
}

/// Sherds and bricks at the four sides
fn pot(data: &GameData, grid: &[ItemStack]) -> Option<ItemStack> {
    let sides = [1, 3, 5, 7];
    let fits = data.tag("minecraft:item", "minecraft:decorated_pot_ingredients");
    let right = |cell: usize| sides.contains(&cell) == fits.contains(&grid[cell].id);
    if grid.len() != 9 || !(0..9).all(|cell| if sides.contains(&cell) { right(cell) } else { grid[cell].is_empty() }) {
        return None;
    }
    let mut out = ItemStack::new(data.item_id("decorated_pot")?, 1);
    out.set_shards(&sides.map(|cell| grid[cell].with_count(1)));
    Some(out)
}

/// Eight arrows around a lingering potion
fn tip(data: &GameData, grid: &[ItemStack]) -> Option<ItemStack> {
    let potion = grid.get(4).filter(|item| grid.len() == 9 && name(item) == "lingering_potion")?;
    if (0..9).any(|cell| cell != 4 && name(&grid[cell]) != "arrow") {
        return None;
    }
    let mut out = ItemStack::new(data.item_id("tipped_arrow")?, 8);
    out.copy_potion(potion);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Option<&'static GameData> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        (path.exists() && rc_data::init(&path).is_ok()).then(rc_data::data)
    }

    fn item(name: &str) -> ItemStack {
        ItemStack::new(rc_data::data().item_id(name).unwrap_or_else(|| panic!("{name}")), 1)
    }

    fn craft(items: &[ItemStack]) -> ItemStack {
        let mut grid = items.to_vec();
        grid.resize(9, ItemStack::EMPTY);
        special(rc_data::data(), &grid, 3)
    }

    #[test]
    fn worn_items_become_one() {
        let Some(data) = known() else { return };
        let (mut a, mut b) = (item("iron_pickaxe"), item("iron_pickaxe"));
        a.set_damage(200);
        b.set_damage(240);
        let curse = data.registry_id("minecraft:enchantment", "minecraft:vanishing_curse").unwrap();
        a.enchant(curse, 1);
        a.enchant(data.registry_id("minecraft:enchantment", "minecraft:efficiency").unwrap(), 3);
        let out = craft(&[a.clone(), b]);
        // 250 at most: 50 and 10 remain, plus 5 percent
        assert_eq!((name(&out), out.damage()), ("iron_pickaxe", 250 - 50 - 10 - 12));
        assert_eq!(out.enchantments(), [("minecraft:vanishing_curse", 1)]);
        assert!(craft(&[a.clone(), item("stone_pickaxe")]).is_empty());
        assert!(craft(&[a.clone(), a.clone(), a]).is_empty());
    }

    #[test]
    fn leather_takes_on_colors() {
        if known().is_none() {
            return;
        }
        let red = craft(&[item("red_dye"), item("leather_boots")]);
        assert_eq!(red.dye(), Some(0xB0_2E26));
        let mixed = craft(&[red, item("blue_dye"), item("white_dye")]);
        // Average (161, 123, 154), brightened to 200, the average of the brightest parts
        assert_eq!(mixed.dye(), Some(0xC8_99BF));
        assert!(craft(&[item("iron_boots"), item("red_dye")]).is_empty());
    }

    #[test]
    fn boxes_banners_and_books_are_copied() {
        if known().is_none() {
            return;
        }
        assert_eq!(name(&craft(&[item("lime_dye"), item("red_shulker_box")])), "lime_shulker_box");
        assert_eq!(name(&craft(&[item("bundle"), item("black_dye")])), "black_bundle");
        assert!(craft(&[item("red_dye"), item("red_bundle")]).is_empty());

        let mut banner = item("blue_banner");
        banner.set_patterns(&[(3, 14), (5, 0)]);
        let grid = [item("blue_banner"), banner.clone()];
        assert_eq!(craft(&grid).patterns(), banner.patterns());
        assert_eq!(template(&grid), Some(1));
        assert!(craft(&[item("red_banner"), banner.clone()]).is_empty());
        let shield = craft(&[item("shield"), banner.clone()]);
        assert_eq!((name(&shield), shield.patterns()), ("shield", banner.patterns()));
        assert!(craft(&[shield, banner]).is_empty(), "decorated shields stay as they are");
    }

    #[test]
    fn fireworks_carry_their_stars() {
        let Some(data) = known() else { return };
        let gunpowder = || item("gunpowder");
        let star = craft(&[gunpowder(), item("creeper_head"), item("red_dye"), item("lime_dye"), item("diamond")]);
        let plan = Star { shape: 3, colors: vec![0xB3_312C, 0x41_CD34], fades: vec![], trail: true, twinkle: false };
        assert_eq!(star.star(), Some(plan.clone()));
        let faded = craft(&[star, item("white_dye")]);
        assert_eq!(faded.star(), Some(Star { fades: vec![0xF0_F0F0], ..plan.clone() }));
        let rocket = craft(&[item("paper"), gunpowder(), gunpowder(), faded]);
        assert_eq!((rocket.count, rocket.rocket()), (3, (2, vec![Star { fades: vec![0xF0_F0F0], ..plan }])));
        assert_eq!(craft(&[item("paper"), gunpowder()]).rocket(), (1, vec![]));
        assert!(craft(&[gunpowder(), item("feather"), item("gold_nugget"), item("red_dye")]).is_empty());
        assert!(craft(&[gunpowder(), item("diamond")]).is_empty(), "a star without a color");

        let stew = craft(&[item("bowl"), item("red_mushroom"), item("brown_mushroom"), item("wither_rose")]);
        let wither = data.effect_id("wither").unwrap();
        assert_eq!(stew.stew(), [(wither, 140, 0)]);
    }

    #[test]
    fn pots_and_arrows_need_their_pattern() {
        let Some(data) = known() else { return };
        let (gap, brick) = (|| ItemStack::EMPTY, || item("brick"));
        let pot = [gap(), item("angler_pottery_sherd"), gap(), brick(), gap(), brick(), gap(), brick(), gap()];
        assert_eq!(name(&craft(&pot)), "decorated_pot");
        assert!(craft(&[brick(), brick(), brick(), brick()]).is_empty());
        let mut flask = item("lingering_potion");
        flask.set_potion(data.registry_id("minecraft:potion", "minecraft:poison").unwrap());
        let mut arrows = vec![item("arrow"); 9];
        arrows[4] = flask.clone();
        let out = craft(&arrows);
        assert_eq!((name(&out), out.count, out.potion_kind()), ("tipped_arrow", 8, flask.potion_kind()));
    }
}
