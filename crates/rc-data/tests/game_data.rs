//! Checks the imported data. Without a local data file (see `rustcraft setup`) the tests are
//! skipped because the file is not in the repository.

use std::path::Path;

use rc_data::loot::{LootContext, roll};
use rc_data::{GameData, Rng, state_flags};

fn data() -> Option<&'static GameData> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    if !path.exists() {
        eprintln!("skipped: {} is missing, please run `rustcraft setup` first", path.display());
        return None;
    }
    Some(rc_data::init(&path).expect("Data file is readable"))
}

#[test]
fn every_state_decomposes_and_recomposes() {
    let Some(data) = data() else { return };
    for state in 0..data.block_of.len() as u16 {
        let block = data.block(state);
        assert!((block.first_state..block.first_state + block.state_count).contains(&state));
        let rebuilt = block
            .props
            .iter()
            .fold(block.first_state, |s, p| data.with(s, &p.name, data.prop(state, &p.name).unwrap()));
        assert_eq!(rebuilt, state, "{}", block.name);
    }
}

#[test]
fn states_parse_and_reject_nonsense() {
    let Some(data) = data() else { return };
    let log = data.parse_state("minecraft:oak_log[axis=x]").unwrap();
    assert_eq!(data.prop(log, "axis"), Some("x"));
    assert_eq!(data.parse_state("stone"), Some(data.known.stone));
    let stairs = data.parse_state("oak_stairs[facing=west, half=top]").unwrap();
    assert_eq!((data.prop(stairs, "facing"), data.prop(stairs, "half")), (Some("west"), Some("top")));
    for bad in ["", "nope", "oak_log[axis=q]", "oak_log[foo=bar]", "oak_log[axis=x"] {
        assert_eq!(data.parse_state(bad), None, "{bad}");
    }
}

#[test]
fn physical_flags_are_plausible() {
    let Some(data) = data() else { return };
    let k = &data.known;
    assert!(data.is_air(k.air) && data.is_air(k.cave_air) && !data.is_air(k.stone));
    assert!(data.has(k.stone, state_flags::MOTION_BLOCKING | state_flags::FULL_OPAQUE));
    assert!(data.has(k.water, state_flags::MOTION_BLOCKING) && data.fluid[usize::from(k.water)] == 1);
    assert!(data.has(k.oak_leaves, state_flags::MOTION_BLOCKING));
    assert!(!data.has(k.oak_leaves, state_flags::MOTION_BLOCKING_NO_LEAVES));
    assert!(data.is_full_cube(k.stone) && data.collision(k.short_grass).is_empty());
    assert_eq!(data.emission[usize::from(k.lava)], 15);
    assert_eq!(data.direct_bits, 16);
}

#[test]
fn tools_and_items() {
    let Some(data) = data() else { return };
    let block = |name| data.block_id(name).unwrap();
    let item = |name| data.item(data.item_id(name).unwrap());
    let diamond = item("diamond_pickaxe").tool.as_ref().unwrap();
    assert_eq!(diamond.against(block("obsidian")), (8.0, true));
    assert_eq!(diamond.against(block("dirt")).0, 1.0);
    let wood = item("wooden_pickaxe").tool.as_ref().unwrap();
    assert!(wood.against(block("stone")).1 && !wood.against(block("diamond_ore")).1);
    assert_eq!(item("apple").food.as_ref().unwrap().nutrition, 4);
    assert_eq!((item("ender_pearl").max_stack, item("diamond_sword").max_stack), (16, 1));
    let torch = item("torch");
    assert_eq!((torch.block, torch.wall_block), (Some(block("torch")), Some(block("wall_torch"))));
    assert_eq!(item("wheat_seeds").block, Some(block("wheat")));
    let spear = item("iron_spear").spear.as_ref().unwrap();
    assert_eq!((spear.reach, spear.delay, spear.factor), ([2.0, 4.5, 6.5], 12, 0.95));
    assert_eq!((spear.harm, spear.push, spear.unhorse), ((225, 4.6), (135, 5.1), (50, 11.0)));
    assert_eq!(spear.sounds, ["item.spear.attack", "item.spear.use", "item.spear.hit"]);
    assert!(item("trident").spear.is_none() && item("mace").spear.is_none());
}

#[test]
fn loot_follows_tool_and_state() {
    let Some(data) = data() else { return };
    let mut rng = Rng::new(7);
    let id = |name: &str| data.item_id(name).unwrap();
    let mut drops = |state: &str, tool: &str, enchantments: &'static [(&'static str, i32)]| {
        let state = data.parse_state(state).unwrap();
        let context = LootContext { state, tool: id(tool), enchantments, ..LootContext::default() };
        roll(data, data.loot_table(state).unwrap(), &context, &mut rng)
    };
    assert_eq!(drops("stone", "stone_pickaxe", &[]), [(id("cobblestone"), 1)]);
    assert_eq!(drops("stone", "stone_pickaxe", &[("minecraft:silk_touch", 1)]), [(id("stone"), 1)]);
    assert_eq!(drops("oak_leaves", "shears", &[]), [(id("oak_leaves"), 1)]);
    assert_eq!(drops("glass", "stone", &[]), []);
    let grown = drops("wheat[age=7]", "stone", &[]);
    assert_eq!(grown[0], (id("wheat"), 1));
    assert_eq!(drops("wheat[age=2]", "stone", &[]), [(id("wheat_seeds"), 1)]);
    // A double slab drops two pieces.
    assert_eq!(drops("oak_slab[type=double]", "stone", &[]), [(id("oak_slab"), 2)]);
    // Fortune III must yield clearly more coal on average.
    let total: i32 = (0..2000).map(|_| drops("coal_ore", "iron_pickaxe", &[("minecraft:fortune", 3)])[0].1).sum();
    assert!((4000..4800).contains(&total), "Sum {total}");
}

#[test]
fn recipes_registries_and_tags() {
    let Some(data) = data() else { return };
    let table = data.item_id("crafting_table").unwrap();
    let recipe = data.recipes.iter().find(|r| r.result == table).unwrap();
    assert_eq!((recipe.width, recipe.height, recipe.cells.len()), (2, 2, 4));
    assert!(recipe.cells[0].contains(&data.item_id("oak_planks").unwrap()));
    assert!(data.registry_id("minecraft:dimension_type", "minecraft:overworld").is_some());
    assert!(data.registry_id("minecraft:worldgen/biome", "minecraft:plains").is_some());
    assert!(data.block_set("logs").contains(data.block_id("oak_log").unwrap()));
    assert!(!data.block_set("logs").contains(data.block_id("stone").unwrap()));
    assert!(data.synced.iter().all(|(name, entries)| !entries.is_empty() || name.contains("test")));
}
