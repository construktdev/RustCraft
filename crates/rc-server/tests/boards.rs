//! Fenster und Rezepte ohne laufenden Server.
//!
//! Der wichtigste Satz hier: Kein Klick darf Gegenstaende vermehren oder verschlucken.

use std::collections::BTreeMap;
use std::path::Path;

use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use rc_data::GameData;
use rc_server::inventory::{ARMOR, Board, Drag, Kind, MAIN, OFFHAND, SLOTS};
use rc_server::recipes::Recipes;
use rc_server::windows::burn;
use rc_world::ItemStack;
use rc_world::chunk::Furnace;

fn data() -> Option<&'static GameData> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("Uebersprungen: {} fehlt, siehe `rustcraft setup`", path.display());
        return None;
    }
    Some(rc_data::init(&path).expect("Spieldaten"))
}

fn stack(data: &GameData, name: &str, count: i32) -> ItemStack {
    ItemStack::new(data.item_id(name).unwrap_or_else(|| panic!("{name} fehlt")), count)
}

fn board<'a>(data: &'static GameData, recipes: &'a Recipes, kind: Kind) -> Board<'a> {
    // Hinter jedem fremden Fenster folgen Rucksack, Leiste und die Nebenhand.
    let size = if kind == Kind::Own { SLOTS } else { kind.size() + 37 };
    let slots = vec![ItemStack::EMPTY; size];
    Board { data, recipes, kind, slots, cursor: ItemStack::EMPTY, creative: false, dropped: Vec::new(), smelted: 0 }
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
    // Aus nichts davon laesst sich etwas herstellen, das Ergebnisfeld bleibt also leer.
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
    ];
    let mut clicks = 0;
    for round in 0..1600 {
        let kind = kinds[round % kinds.len()];
        let mut board = board(data, &recipes, kind);
        let result = matches!(kind, Kind::Own | Kind::Crafting);
        for slot in usize::from(result)..board.slots.len() {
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
            // Auch unsinnige Tasten und Arten muessen folgenlos bleiben.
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
            assert_eq!(tally(&board), before, "{kind:?} nach {trace:?}");
            let over = board.slots.iter().chain([&board.cursor]).find(|i| i.count > i.max_stack() || i.count < 0);
            assert!(over.is_none(), "{kind:?}: Stapel {over:?} nach {trace:?}");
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
    // Einzeln entnehmen
    own.click(0, 0, 0, &mut Drag::default());
    assert_eq!((own.cursor.count, own.slots[1].count), (4, 2));
    // Mit Umschalttaste alles auf einmal
    own.click(-999, 0, 0, &mut Drag::default());
    own.click(0, 0, 1, &mut Drag::default());
    assert!(own.slots[0].is_empty() && own.slots[1].is_empty());
    assert_eq!(tally(&own), BTreeMap::from([(planks.id, 12)]));

    // Was nicht mehr hineinpasst, wird gar nicht erst hergestellt.
    let mut full = board(data, &recipes, Kind::Own);
    full.slots[1] = log;
    full.slots[MAIN..OFFHAND].fill(stack(data, "bedrock", 64));
    full.slots[MAIN] = planks.with_count(58);
    full.refresh();
    full.click(0, 0, 1, &mut Drag::default());
    assert_eq!((full.slots[MAIN].count, full.slots[1].count, full.dropped.len()), (62, 2, 0));

    // Ein Eimer bleibt beim Herstellen eines Kuchens uebrig.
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
    assert_eq!(find(&[" CC", " SC", " S "]), "1 stone_axe", "gespiegelt und versetzt");
    assert_eq!(find(&["CC ", "C S", "  S"]), "", "Stiele an der falschen Stelle");
    assert_eq!(find(&["BO", "OB"]), "1 crafting_table", "Bretter verschiedener Baeume");
    assert_eq!(find(&["K ", "S "]), "4 torch");
    assert_eq!(find(&["Y ", " R"]), "2 orange_dye", "Reihenfolge egal");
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

    // Ein Stueck Kohle schmilzt ueberall acht Barren, im Schmelzofen in der halben Zeit.
    for (kind, seconds) in [(furnace, 80), (blast, 40)] {
        let items = [stack(data, "raw_iron", 10), stack(data, "coal", 1), ItemStack::EMPTY];
        let mut oven = Furnace { items, burn_left: 0, burn_total: 0, progress: 0 };
        let lit = (0..10_000).take_while(|_| burn(data, &recipes, kind, &mut oven)).count();
        assert_eq!((oven.items[0].count, oven.items[2].count), (2, 8), "Ofenart {kind}");
        assert!((seconds * 20..seconds * 20 + 3).contains(&lit), "Ofenart {kind}: {lit} Ticks");
    }
}
