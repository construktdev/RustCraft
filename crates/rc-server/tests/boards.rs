//! Windows and recipes without a running server.
//!
//! The most important rule here: no click may duplicate or swallow items.

use std::collections::BTreeMap;
use std::path::Path;

use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use rc_data::GameData;
use rc_server::benches::{Bench, Work};
use rc_server::folk::Offer;
use rc_server::inventory::{ARMOR, Board, Drag, Kind, MAIN, OFFHAND, SLOTS};
use rc_server::recipes::Recipes;
use rc_server::windows::burn;
use rc_world::ItemStack;
use rc_world::chunk::Furnace;

fn data() -> Option<&'static GameData> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("Skipped: {} is missing, see `rustcraft setup`", path.display());
        return None;
    }
    Some(rc_data::init(&path).expect("game data"))
}

fn stack(data: &GameData, name: &str, count: i32) -> ItemStack {
    ItemStack::new(data.item_id(name).unwrap_or_else(|| panic!("{name} is missing")), count)
}

fn board<'a>(data: &'static GameData, recipes: &'a Recipes, kind: Kind) -> Board<'a> {
    // Every foreign window is followed by the backpack, hotbar and off hand.
    let size = if kind == Kind::Own { SLOTS } else { kind.size() + 37 };
    let slots = vec![ItemStack::EMPTY; size];
    Board {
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
    }
}

fn tally(board: &Board<'_>) -> BTreeMap<i32, i32> {
    let mut out = BTreeMap::new();
    for item in board.slots.iter().chain([&board.cursor]).chain(&board.dropped).filter(|i| !i.is_empty()) {
        *out.entry(item.id).or_default() += item.count;
    }
    out
}

#[test]
fn clicks_never_create_or_destroy_items() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let mut rng = SmallRng::seed_from_u64(263);
    // Nothing can be crafted from any of this, so the result cell stays empty.
    let names =
        ["bedrock", "barrier", "diamond_sword", "diamond_helmet", "egg", "ender_pearl", "shield", "black_shulker_box"];
    let kinds = [
        Kind::Own,
        Kind::Crafting,
        Kind::Chest(3),
        Kind::Chest(6),
        Kind::Furnace(0),
        Kind::Dispenser,
        Kind::Hopper,
        Kind::Shulker,
        Kind::Stonecutter,
        Kind::Smithing,
        Kind::Loom,
        Kind::Cartography,
        Kind::Enchanting,
        Kind::Brewing,
        Kind::Beacon,
    ];
    let mut clicks = 0;
    for round in 0..1600 {
        let kind = kinds[round % kinds.len()];
        let mut board = board(data, &recipes, kind);
        // Two worn items of a kind would be repaired in a crafting grid.
        let names = names.map(|name| match name {
            "diamond_sword" if board.grid().is_some() => "saddle",
            "diamond_helmet" if board.grid().is_some() => "carved_pumpkin",
            "shield" if board.grid().is_some() => "totem_of_undying",
            name => name,
        });
        // What lies in a result cell is always worked out from the others.
        for slot in (0..board.slots.len()).filter(|slot| kind.result() != Some(*slot)) {
            if rng.random_range(0..3) > 0 && !(kind == Kind::Own && (ARMOR..ARMOR + 4).contains(&slot)) {
                let mut item = stack(data, names[rng.random_range(0..names.len())], 1);
                item.count = rng.random_range(1..=item.max_stack());
                board.slots[slot] = item;
            }
        }
        let before = tally(&board);
        let mut drag = Drag::default();
        let mut trace = Vec::new();
        for _ in 0..120 {
            let slot =
                if rng.random_range(0..25) == 0 { -999 } else { rng.random_range(-1..=board.slots.len() as i16) };
            // Even nonsensical buttons and kinds must have no consequences.
            let (button, mode) = match rng.random_range(0..9) {
                0..3 => (rng.random_range(0..2), 0),
                3 => (rng.random_range(0..2), 1),
                4 => ([0, 3, 8, 40, 9, -1][rng.random_range(0..6)], 2),
                5 => (rng.random_range(0..2), 4),
                6 => (rng.random_range(0..2), 6),
                7 => (rng.random_range(0..11), 5),
                _ => (rng.random_range(-128..=127), rng.random_range(-1..8)),
            };
            trace.push((slot, button, mode));
            board.click(slot, button as i8, mode, &mut drag);
            clicks += 1;
            assert_eq!(tally(&board), before, "{kind:?} after {trace:?}");
            let over = board.slots.iter().chain([&board.cursor]).find(|i| i.count > i.max_stack() || i.count < 0);
            assert!(over.is_none(), "{kind:?}: stack {over:?} after {trace:?}");
        }
    }
    assert_eq!(clicks, 192_000);
}

#[test]
fn crafting_uses_up_exactly_its_ingredients() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let (log, planks) = (stack(data, "oak_log", 3), stack(data, "oak_planks", 4));
    let mut own = board(data, &recipes, Kind::Own);
    own.slots[1] = log.clone();
    own.refresh();
    assert_eq!(own.slots[0], planks);
    // Take individually
    own.click(0, 0, 0, &mut Drag::default());
    assert_eq!((own.cursor.count, own.slots[1].count), (4, 2));
    // Everything at once with the shift key
    own.click(-999, 0, 0, &mut Drag::default());
    own.click(0, 0, 1, &mut Drag::default());
    assert!(own.slots[0].is_empty() && own.slots[1].is_empty());
    assert_eq!(tally(&own), BTreeMap::from([(planks.id, 12)]));

    // What no longer fits is not crafted in the first place.
    let mut full = board(data, &recipes, Kind::Own);
    full.slots[1] = log;
    full.slots[MAIN..OFFHAND].fill(stack(data, "bedrock", 64));
    full.slots[MAIN] = planks.with_count(58);
    full.refresh();
    full.click(0, 0, 1, &mut Drag::default());
    assert_eq!((full.slots[MAIN].count, full.slots[1].count, full.dropped.len()), (62, 2, 0));

    // A bucket is left over when crafting a cake.
    let mut table = board(data, &recipes, Kind::Crafting);
    let row = |names: [&str; 3]| names.map(|name| stack(data, name, 1));
    let cake = [row(["milk_bucket"; 3]), row(["sugar", "egg", "sugar"]), row(["wheat"; 3])].concat();
    table.slots[1..10].clone_from_slice(&cake);
    table.refresh();
    assert_eq!(data.item(table.slots[0].id).short_name(), "cake");
    table.click(0, 0, 0, &mut Drag::default());
    assert!(table.slots[1..4].iter().all(|i| data.item(i.id).short_name() == "bucket"));
    assert!(table.slots[4..10].iter().all(ItemStack::is_empty));
}

#[test]
fn recipes_match_shapes_mirrors_and_tags() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let find = |rows: &[&str]| -> String {
        let width = if rows.len() > 2 { 3 } else { 2 };
        let mut grid = vec![ItemStack::EMPTY; width * width];
        for (y, row) in rows.iter().enumerate() {
            for (x, key) in row.chars().enumerate() {
                let name = match key {
                    'C' => "cobblestone",
                    'S' => "stick",
                    'D' => "diamond",
                    'K' => "charcoal",
                    'B' => "birch_planks",
                    'O' => "oak_planks",
                    'R' => "red_dye",
                    'Y' => "yellow_dye",
                    _ => continue,
                };
                grid[y * width + x] = stack(data, name, 1);
            }
        }
        let made = recipes.find(&grid, width);
        if made.is_empty() { String::new() } else { format!("{} {}", made.count, data.item(made.id).short_name()) }
    };
    assert_eq!(find(&["DDD", " S ", " S "]), "1 diamond_pickaxe");
    assert_eq!(find(&["CC ", "CS ", " S "]), "1 stone_axe");
    assert_eq!(find(&[" CC", " SC", " S "]), "1 stone_axe", "mirrored and shifted");
    assert_eq!(find(&["CC ", "C S", "  S"]), "", "Sticks in the wrong place");
    assert_eq!(find(&["BO", "OB"]), "1 crafting_table", "Planks of different trees");
    assert_eq!(find(&["K ", "S "]), "4 torch");
    assert_eq!(find(&["Y ", " R"]), "2 orange_dye", "Order does not matter");
    assert_eq!(find(&["  ", "  "]), "");
}

#[test]
fn furnaces_know_times_fuel_and_kinds() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let id = |name: &str| data.item_id(name).unwrap();
    let smelt =
        |kind: u8, name: &str| recipes.smelt(kind, id(name)).map(|s| (data.item(s.result).short_name(), s.ticks));
    let kinds @ [furnace, blast, _] = ["furnace", "blast_furnace", "smoker"].map(rc_server::recipes::furnace_kind);
    assert_eq!(kinds.map(|kind| smelt(kind, "raw_iron")), [Some(("iron_ingot", 200)), Some(("iron_ingot", 200)), None]);
    assert_eq!(kinds.map(|kind| smelt(kind, "beef").is_some()), [true, false, true]);
    assert_eq!(smelt(furnace, "bedrock"), None);
    let fuels = ["coal", "lava_bucket", "stick", "oak_slab", "crimson_planks", "bedrock"];
    assert_eq!(fuels.map(|n| recipes.fuel(id(n))), [1600, 20_000, 100, 150, 0, 0]);
    let chances = ["oak_sapling", "cactus", "apple", "bread", "cake", "stone"].map(|n| data.item(id(n)).compost);
    assert_eq!(chances, [0.3, 0.5, 0.65, 0.85, 1.0, 0.0]);

    // A piece of coal smelts eight ingots everywhere, in the blast furnace in half the time.
    for (kind, seconds) in [(furnace, 80), (blast, 40)] {
        let items = [stack(data, "raw_iron", 10), stack(data, "coal", 1), ItemStack::EMPTY];
        let mut oven = Furnace { items, burn_left: 0, burn_total: 0, progress: 0 };
        let lit = (0..10_000).take_while(|_| burn(data, &recipes, kind, &mut oven)).count();
        assert_eq!((oven.items[0].count, oven.items[2].count), (2, 8), "Furnace type {kind}");
        assert!((seconds * 20..seconds * 20 + 3).contains(&lit), "Furnace type {kind}: {lit} ticks");
    }
}

#[test]
fn trades_take_exactly_their_price() {
    let Some(data) = data() else { return };
    let recipes = Recipes::new(data);
    let id = |name: &str| data.item_id(name).unwrap();
    let offer = Offer {
        wants: (id("emerald"), 5),
        potion: None,
        also: Some((id("book"), 1)),
        gives: ItemStack::new(id("bread"), 6),
        uses: 0,
        limit: 3,
        experience: 1,
        sway: 0.05,
        demand: 0,
        special: 0,
    };
    let mut table = board(data, &recipes, Kind::Trade);
    table.deal.offers = vec![offer];
    table.slots[3] = ItemStack::new(id("emerald"), 64);
    table.slots[4] = ItemStack::new(id("book"), 10);
    table.select(0);
    assert_eq!((table.slots[0].count, table.slots[1].count, table.slots[2].count), (64, 10, 6));
    // A shift-click buys until the shelf is empty.
    table.click(2, 0, 1, &mut Drag::default());
    assert_eq!((table.slots[0].count, table.slots[1].count), (49, 7));
    assert!(table.slots[2].is_empty());
    assert_eq!(table.deal.made.len(), 3);
    let bread: i32 = table.slots.iter().filter(|item| item.id == id("bread")).map(|item| item.count).sum();
    assert_eq!(bread, 18);
    table.click(2, 0, 1, &mut Drag::default());
    assert_eq!(table.deal.made.len(), 3);
}
