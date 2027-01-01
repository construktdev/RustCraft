//! Workplaces without a running server.

use std::path::Path;

use rc_data::GameData;
use rc_protocol::Text;
use rc_server::benches::{Bench, Work, blessing, brew, offers};
use rc_server::inventory::{Board, Drag, Kind};
use rc_server::recipes::Recipes;
use rc_world::ItemStack;
use rc_world::chunk::{BlockEntity, Brewing};
use rc_world::item::MapChange;

fn data() -> Option<&'static GameData> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    path.exists().then(|| rc_data::init(&path).expect("game data"))
}

fn stack(data: &GameData, name: &str, count: i32) -> ItemStack {
    ItemStack::new(data.item_id(name).unwrap_or_else(|| panic!("{name} is missing")), count)
}

fn magic(data: &GameData, name: &str) -> i32 {
    data.registry_id("minecraft:enchantment", &format!("minecraft:{name}")).unwrap()
}

/// A window with these inputs and what lies in its result cell
fn board<'a>(data: &'static GameData, recipes: &'a Recipes, kind: Kind, inputs: &[ItemStack]) -> Board<'a> {
    let mut slots = vec![ItemStack::EMPTY; kind.size() + 37];
    slots[..inputs.len()].clone_from_slice(inputs);
    let mut board = Board {
        data,
        recipes,
        kind,
        slots,
        cursor: ItemStack::EMPTY,
        creative: false,
        dropped: Vec::new(),
        smelted: 0,
        crafted: (0, 0),
        deal: Default::default(),
        bench: Bench::new(),
        work: Work::default(),
    };
    board.bench.levels = 100;
    board.refresh();
    board
}

fn shown<'a>(board: &'a Board<'_>) -> &'a ItemStack {
    &board.slots[board.kind.result().unwrap()]
}

fn name(data: &'static GameData, item: &ItemStack) -> &'static str {
    if item.is_empty() { "" } else { data.item(item.id).short_name() }
}

#[test]
fn stonecutters_cut_whole_stacks() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let mut b = board(data, &recipes, Kind::Stonecutter, &[stack(data, "stone", 10)]);
    assert!(shown(&b).is_empty(), "nothing without a selection");
    let options = rc_server::benches::cuts(data, stack(data, "stone", 1).id);
    let slab = data.item_id("stone_slab").unwrap();
    b.bench.choice = options.iter().position(|(id, _)| *id == slab).unwrap() as i32;
    b.refresh();
    assert_eq!((name(data, shown(&b)), shown(&b).count), ("stone_slab", 2));
    b.click(1, 0, 1, &mut Drag::default());
    let slabs: i32 = b.slots.iter().filter(|i| i.id == slab).map(|i| i.count).sum();
    assert_eq!((slabs, b.work.done, b.slots[0].is_empty()), (20, 10, true));
    b.slots[0] = stack(data, "granite", 1);
    b.refresh();
    assert!(b.bench.choice == -1 && shown(&b).is_empty(), "other material, other list");
}

#[test]
fn smithing_keeps_what_the_item_had() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let mut sword = stack(data, "diamond_sword", 1);
    sword.set_magic(&[(magic(data, "sharpness"), 5)]);
    let upgrade = stack(data, "netherite_upgrade_smithing_template", 2);
    let mut b = board(data, &recipes, Kind::Smithing, &[upgrade, sword, stack(data, "netherite_ingot", 3)]);
    b.click(3, 0, 0, &mut Drag::default());
    assert_eq!(name(data, &b.cursor), "netherite_sword");
    assert_eq!(b.cursor.magic(), [(magic(data, "sharpness"), 5)]);
    assert_eq!([0, 1, 2].map(|i| b.slots[i].count), [1, 0, 2]);

    let template = stack(data, "bolt_armor_trim_smithing_template", 1);
    let plate = stack(data, "iron_chestplate", 1);
    let b = board(data, &recipes, Kind::Smithing, &[template.clone(), plate, stack(data, "amethyst_shard", 1)]);
    let trimmed = shown(&b).clone();
    let id = |kind: &str, name: &str| data.registry_id(&format!("minecraft:{kind}"), &format!("minecraft:{name}"));
    assert_eq!(trimmed.trim(), id("trim_material", "amethyst").zip(id("trim_pattern", "bolt")));
    let again = board(data, &recipes, Kind::Smithing, &[template, trimmed, stack(data, "amethyst_shard", 1)]);
    assert!(shown(&again).is_empty());
}

#[test]
fn maps_are_copied_and_enlarged() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let mut map = stack(data, "filled_map", 1);
    map.set_map(7);
    let made = |kind: Kind, inputs: &[ItemStack], sheet: (i32, u8, bool)| {
        let mut b = board(data, &recipes, kind, inputs);
        b.bench.sheets = vec![sheet];
        b.refresh();
        let item = shown(&b);
        (item.count, item.map(), item.map_change())
    };
    let blank = stack(data, "map", 1);

    // The first cell of a crafting table is the result.
    let grid = [ItemStack::EMPTY, map.clone(), blank.clone(), blank.clone()];
    assert_eq!(made(Kind::Crafting, &grid, (7, 0, false)), (3, Some(7), None));
    let mut grid = vec![stack(data, "paper", 1); 10];
    (grid[0], grid[5]) = (ItemStack::EMPTY, map.clone());
    assert_eq!(made(Kind::Crafting, &grid, (7, 3, false)), (1, Some(7), Some(MapChange::Scale)));
    assert_eq!(made(Kind::Crafting, &grid, (7, 4, false)).0, 0, "largest size");
    assert_eq!(made(Kind::Crafting, &grid, (7, 0, true)).0, 0, "locked");

    let with = |other: &str| [map.clone(), stack(data, other, 1)];
    assert_eq!(made(Kind::Cartography, &with("paper"), (7, 0, false)), (1, Some(7), Some(MapChange::Scale)));
    assert_eq!(made(Kind::Cartography, &with("glass_pane"), (7, 0, false)), (1, Some(7), Some(MapChange::Lock)));
    assert_eq!(made(Kind::Cartography, &with("map"), (7, 0, true)), (2, Some(7), None));
    assert_eq!(made(Kind::Cartography, &with("glass_pane"), (7, 0, true)).0, 0, "locked twice");
}

#[test]
fn looms_stack_up_to_six_layers() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let mut banner = stack(data, "white_banner", 1);
    for layer in 1..=6 {
        let mut b = board(data, &recipes, Kind::Loom, &[banner, stack(data, "red_dye", 1)]);
        assert!(shown(&b).is_empty());
        b.bench.choice = layer;
        b.refresh();
        banner = shown(&b).clone();
        assert_eq!(banner.patterns().unwrap().len(), layer as usize);
        assert_eq!(banner.patterns().unwrap().last().unwrap().1, 14, "red");
    }
    let mut b = board(data, &recipes, Kind::Loom, &[banner, stack(data, "red_dye", 1)]);
    b.bench.choice = 1;
    b.refresh();
    assert!(shown(&b).is_empty());
    // A pattern item with a single pattern needs no selection and is not used up.
    let creeper = stack(data, "creeper_banner_pattern", 1);
    let mut b =
        board(data, &recipes, Kind::Loom, &[stack(data, "blue_banner", 1), stack(data, "lime_dye", 1), creeper]);
    b.click(3, 0, 0, &mut Drag::default());
    assert_eq!((b.cursor.patterns().unwrap().len(), b.slots[2].count, b.slots[0].count), (1, 1, 0));
}

#[test]
fn anvils_mend_combine_and_rename() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let max = data.item(data.item_id("diamond_pickaxe").unwrap()).max_damage;
    let mut pick = stack(data, "diamond_pickaxe", 1);
    pick.set_damage(max - 1);
    let mut b = board(data, &recipes, Kind::Anvil, &[pick.clone(), stack(data, "diamond", 9)]);
    assert_eq!((b.bench.price, shown(&b).damage(), shown(&b).repair_cost()), (4, max - 1 - max / 4 * 4, 1));
    b.click(2, 0, 0, &mut Drag::default());
    assert_eq!((b.work.levels, b.slots[1].count, b.slots[0].count), (4, 5, 0));

    // Books: Sharpness costs its level, Silk Touch and Fortune exclude each other.
    let book = |kinds: &[(&str, i32)]| {
        let mut book = stack(data, "enchanted_book", 1);
        book.set_magic(&kinds.iter().map(|(n, l)| (magic(data, n), *l)).collect::<Vec<_>>());
        book
    };
    let sword = stack(data, "diamond_sword", 1);
    let b = board(data, &recipes, Kind::Anvil, &[sword.clone(), book(&[("sharpness", 4)])]);
    assert_eq!((b.bench.price, shown(&b).magic()), (4, vec![(magic(data, "sharpness"), 4)]));
    let b = board(data, &recipes, Kind::Anvil, &[shown(&b).clone(), book(&[("sharpness", 4)])]);
    assert_eq!((shown(&b).magic(), shown(&b).repair_cost()), (vec![(magic(data, "sharpness"), 5)], 3));
    let mut silk = stack(data, "diamond_pickaxe", 1);
    silk.set_magic(&[(magic(data, "silk_touch"), 1)]);
    let b = board(data, &recipes, Kind::Anvil, &[silk, book(&[("fortune", 3)])]);
    assert!(shown(&b).is_empty() && b.bench.price == 0);

    // A new name costs one level and does not make later work dearer.
    let mut b = board(data, &recipes, Kind::Anvil, &[sword]);
    b.bench.name = Some("Excalibur".to_owned());
    b.refresh();
    assert_eq!((b.bench.price, shown(&b).repair_cost()), (1, 0));
    assert_eq!(shown(&b).plain_name().as_deref(), Some("Excalibur"));
    b.bench.levels = 0;
    b.click(2, 0, 0, &mut Drag::default());
    b.click(2, 0, 1, &mut Drag::default());
    assert!(b.cursor.is_empty() && b.slots[0].count == 1, "too poor");

    let mut worn = pick;
    worn.set_repair_cost(63);
    let b = board(data, &recipes, Kind::Anvil, &[worn, stack(data, "diamond", 1)]);
    assert!(shown(&b).is_empty() && b.bench.price == 64, "too expensive");
}

#[test]
fn grindstones_remove_all_but_curses() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let mut boots = stack(data, "iron_boots", 1);
    boots.set_magic(&[(magic(data, "protection"), 2), (magic(data, "binding_curse"), 1)]);
    boots.set_repair_cost(7);
    let mut b = board(data, &recipes, Kind::Grindstone, &[boots]);
    b.click(2, 0, 0, &mut Drag::default());
    assert_eq!((b.cursor.magic(), b.cursor.repair_cost()), (vec![(magic(data, "binding_curse"), 1)], 1));
    // Protection II is worth 1 + 11.
    assert_eq!((b.work.worth, b.slots[0].count), (12, 0));

    let mut book = stack(data, "enchanted_book", 1);
    book.set_magic(&[(magic(data, "mending"), 1)]);
    let b = board(data, &recipes, Kind::Grindstone, &[book]);
    assert_eq!((name(data, shown(&b)), shown(&b).components.is_none()), ("book", true));

    let mut sword = stack(data, "stone_sword", 1);
    let max = data.item(sword.id).max_damage;
    sword.set_damage(100);
    let b = board(data, &recipes, Kind::Grindstone, &[sword.clone(), sword]);
    assert_eq!(shown(&b).damage(), max - (2 * (max - 100) + max / 20));
}

#[test]
fn enchanting_keeps_its_promises() {
    let Some(data) = data() else { return };
    let treasure = ["mending", "vanishing_curse", "binding_curse", "frost_walker"].map(|n| magic(data, n));
    for seed in 0..300 {
        for item in ["diamond_sword", "book", "golden_helmet", "bow"] {
            let item = stack(data, item, 1);
            let full = offers(data, &item, seed, 15);
            assert_eq!(full[2].0, full[2].0.clamp(30, 30));
            for (slot, (price, id, level)) in full.into_iter().enumerate().filter(|(_, o)| o.0 > 0) {
                let given = blessing(data, &item, seed, slot, price);
                assert!(given.contains(&(id, level)) || given.is_empty() && id == -1);
                assert!(given.iter().all(|(id, _)| !treasure.contains(id)));
            }
            assert!(offers(data, &item, seed, 0).iter().all(|o| o.0 <= 8));
        }
    }
    let mut done = stack(data, "diamond_sword", 1);
    done.set_magic(&[(magic(data, "looting"), 1)]);
    assert_eq!(offers(data, &done, 1, 15), [(0, -1, -1); 3]);
    assert_eq!(offers(data, &stack(data, "dirt", 1), 1, 15), [(0, -1, -1); 3]);
}

#[test]
fn stands_brew_step_by_step() {
    let Some(data) = data() else { return };
    let potion = |name: &str| data.registry_id("minecraft:potion", &format!("minecraft:{name}")).unwrap();
    let mut stand = Brewing::default();
    stand.items[0] = stack(data, "potion", 1);
    stand.items[0].set_potion(potion("water"));
    stand.items[1] = stack(data, "glass_bottle", 1);
    stand.items[4] = stack(data, "blaze_powder", 2);
    let steps = [
        ("nether_wart", "potion", "awkward"),
        ("golden_carrot", "potion", "night_vision"),
        ("redstone", "potion", "long_night_vision"),
        ("gunpowder", "splash_potion", "long_night_vision"),
        ("dragon_breath", "lingering_potion", "long_night_vision"),
    ];
    for (reagent, bottle, kind) in steps {
        stand.items[3] = stack(data, reagent, 1);
        let ticks = (1..1000).find(|_| brew(data, &mut stand).finished).unwrap();
        assert_eq!(ticks, 401, "{reagent}");
        assert_eq!((name(data, &stand.items[0]), stand.items[0].potion_kind()), (bottle, Some(potion(kind))));
    }
    assert_eq!((stand.fuel, stand.items[4].count), (15, 1));
    assert_eq!(name(data, &stand.items[1]), "glass_bottle");
    assert_eq!(name(data, &stand.items[3]), "glass_bottle", "what the dragon's breath was in");
    assert!(!brew(data, &mut stand).busy);
}

#[test]
fn stands_remember_what_they_brew() {
    let Some(data) = data() else { return };
    let mut stand = Brewing::default();
    stand.items[1] = stack(data, "potion", 1);
    stand.items[1].set_potion(data.registry_id("minecraft:potion", "minecraft:water").unwrap());
    stand.items[3] = stack(data, "nether_wart", 2);
    stand.items[4] = stack(data, "blaze_powder", 1);
    (0..100).for_each(|_| _ = brew(data, &mut stand));
    let left = stand.left;
    let saved = BlockEntity::Brewing(Box::new(stand)).to_nbt();
    let BlockEntity::Brewing(mut stand) = BlockEntity::from_nbt("brewing_stand", saved) else { panic!() };
    assert_eq!((stand.left, stand.fuel, stand.items[3].count), (left, 19, 2));
    assert_eq!((1..1000).find(|_| brew(data, &mut stand).finished), Some(left));
}

#[test]
fn books_survive_signing() {
    let Some(data) = data() else { return };
    let mut book = stack(data, "writable_book", 1);
    let pages = ["One".to_owned(), "Two".to_owned()];
    book.set_draft(&pages);
    assert_eq!((book.draft(), book.pages()), (pages.to_vec(), 2));
    book.sign_book("Title", "Anna", &pages);
    assert_eq!((name(data, &book), book.pages(), book.draft().len()), ("written_book", 2, 0));
    assert_eq!(ItemStack::from_nbt(&book.to_nbt()), book);
    book.set_name(&Text::new("X"));
    book.clear_name();
    assert!(book.custom_name().is_none());
}
