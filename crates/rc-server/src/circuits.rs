//! Circuits in a small world, measured tick by tick.

use rc_data::{GameData, Rng};
use rc_protocol::{BlockPos, Compound};
use rc_world::ItemStack;
use rc_world::chunk::BlockEntity;

use crate::blocks::Tables;
use crate::physics::MAX_UPDATES;
use crate::world::{Act, Effect, World};

struct Lab {
    world: World,
    tables: Tables,
    rng: Rng,
    /// Everything that happened outside the blocks
    seen: Vec<(u64, Effect)>,
}

fn at(x: i32, y: i32, z: i32) -> BlockPos {
    BlockPos::new(x, y, z)
}

pub fn game_data() -> Option<&'static GameData> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
    path.exists().then(|| rc_data::init(&path).ok()).flatten()
}

/// Every test gets a folder of its own. Without game data there is none.
fn lab(name: &str) -> Option<Lab> {
    let data = game_data()?;
    let mut lab = Lab { world: World::lab(data, name), tables: Tables::new(data), rng: Rng::new(5), seen: Vec::new() };
    for x in -16..32 {
        for z in -16..32 {
            lab.world.set(at(x, 0, z), data.parse_state("stone").unwrap());
        }
    }
    lab.world.fresh.clear();
    Some(lab)
}

impl Lab {
    fn data(&self) -> &'static GameData {
        self.world.data
    }

    fn put(&mut self, pos: BlockPos, block: &str) {
        // By hand, wire starts out as a cross.
        let cross = "redstone_wire[north=side,south=side,west=side,east=side]";
        let block = if block == "redstone_wire" { cross } else { block };
        let state = self.data().parse_state(block).unwrap_or_else(|| panic!("{block}"));
        self.world.place(pos, state);
        self.settle();
    }

    fn settle(&mut self) {
        self.world.calm(&self.tables, &mut self.rng);
        let tick = self.world.tick;
        self.seen.extend(self.world.effects.drain(..).map(|effect| (tick, effect)));
    }

    /// The same order as in the server
    fn tick(&mut self) {
        self.world.tick += 1;
        self.settle();
        self.world.handling = true;
        self.world.begin_ticks();
        let mut left = MAX_UPDATES;
        while self.world.run_ticks(&self.tables, &mut self.rng, &mut left) {
            self.settle();
        }
        self.world.handling = false;
        let (tables, rng) = (&self.tables, &mut self.rng);
        self.world.run_block_events(|world| world.digest(tables, rng, &mut left));
        self.settle();
        for pos in self.world.travelers() {
            self.world.travel(pos);
        }
        self.settle();
    }

    fn run(&mut self, ticks: u32) {
        (0..ticks).for_each(|_| self.tick());
    }

    fn prop(&self, pos: BlockPos, name: &str) -> &'static str {
        self.data().prop(self.world.block(pos), name).unwrap_or("missing")
    }

    fn name(&self, pos: BlockPos) -> &'static str {
        self.data().block(self.world.block(pos)).short_name()
    }

    /// Ticks until the property has this value
    fn wait(&mut self, pos: BlockPos, name: &str, value: &str) -> u32 {
        (0..200)
            .find(|_| {
                let done = self.prop(pos, name) == value;
                if !done {
                    self.tick();
                }
                done
            })
            .unwrap_or_else(|| panic!("{name}={value} never came, it is {}", self.prop(pos, name)))
    }

    fn lever(&mut self, pos: BlockPos, on: bool) {
        self.put(pos, &format!("lever[face=floor,facing=north,powered={on}]"));
    }

    fn acts(&self) -> Vec<(BlockPos, Act)> {
        let act = |effect: &Effect| if let Effect::Act(pos, act) = effect { Some((*pos, *act)) } else { None };
        self.seen.iter().filter_map(|(_, effect)| act(effect)).collect()
    }
}

#[test]
fn wire_loses_one_level_per_block() {
    let Some(mut lab) = lab("wire") else { return };
    for x in 1..=16 {
        lab.put(at(x, 1, 0), "redstone_wire");
    }
    lab.lever(at(0, 1, 0), true);
    for x in 1..=16 {
        assert_eq!(lab.prop(at(x, 1, 0), "power"), (16 - x).to_string());
    }
    assert_eq!((lab.prop(at(5, 1, 0), "east"), lab.prop(at(5, 1, 0), "north")), ("side", "none"));
    lab.lever(at(0, 1, 0), false);
    assert!((1..=16).all(|x| lab.prop(at(x, 1, 0), "power") == "0"));
}

#[test]
fn wire_climbs_steps_unless_they_are_covered() {
    let Some(mut lab) = lab("steps") else { return };
    lab.put(at(2, 1, 0), "stone");
    lab.put(at(1, 1, 0), "redstone_wire");
    lab.put(at(2, 2, 0), "redstone_wire");
    lab.lever(at(0, 1, 0), true);
    assert_eq!((lab.prop(at(1, 1, 0), "east"), lab.prop(at(2, 2, 0), "power")), ("up", "14"));
    lab.put(at(1, 2, 0), "stone");
    assert_eq!((lab.prop(at(1, 1, 0), "east"), lab.prop(at(2, 2, 0), "power")), ("side", "0"));
    // Glass does not cut the wire.
    lab.put(at(1, 2, 0), "glass");
    assert_eq!(lab.prop(at(2, 2, 0), "power"), "14");
}

#[test]
fn weakly_charged_blocks_feed_components_but_no_wire() {
    let Some(mut lab) = lab("weak") else { return };
    lab.put(at(1, 1, 0), "redstone_wire");
    lab.put(at(2, 1, 0), "stone");
    lab.put(at(3, 1, 0), "redstone_wire");
    lab.put(at(2, 2, 0), "redstone_lamp");
    lab.lever(at(0, 1, 0), true);
    assert_eq!((lab.prop(at(3, 1, 0), "power"), lab.prop(at(2, 2, 0), "lit")), ("0", "true"));
    // A repeater charges the block strongly.
    lab.put(at(1, 1, 0), "repeater[facing=west]");
    lab.run(3);
    assert_eq!(lab.prop(at(3, 1, 0), "power"), "15");
}

#[test]
fn repeaters_delay_lock_and_stretch() {
    let Some(mut lab) = lab("repeater") else { return };
    for delay in 1..=4 {
        lab.lever(at(0, 1, 0), false);
        lab.put(at(1, 1, 0), &format!("repeater[facing=west,delay={delay}]"));
        lab.run(12);
        lab.lever(at(0, 1, 0), true);
        assert_eq!(lab.wait(at(1, 1, 0), "powered", "true"), delay * 2);
        lab.lever(at(0, 1, 0), false);
        assert_eq!(lab.wait(at(1, 1, 0), "powered", "false"), delay * 2);
    }
    // A pulse of one tick still comes out four redstone ticks long.
    lab.lever(at(0, 1, 0), true);
    lab.tick();
    lab.lever(at(0, 1, 0), false);
    assert_eq!(lab.wait(at(1, 1, 0), "powered", "true"), 7);
    assert_eq!(lab.wait(at(1, 1, 0), "powered", "false"), 8);
    // A repeater from the side locks it.
    lab.lever(at(1, 1, 2), true);
    lab.put(at(1, 1, 1), "repeater[facing=south]");
    lab.run(4);
    assert_eq!(lab.prop(at(1, 1, 0), "locked"), "true");
    lab.lever(at(0, 1, 0), true);
    lab.run(20);
    assert_eq!(lab.prop(at(1, 1, 0), "powered"), "false");
    lab.lever(at(1, 1, 2), false);
    lab.run(12);
    assert_eq!(lab.prop(at(1, 1, 0), "powered"), "true");
}

#[test]
fn torches_invert_and_burn_out() {
    let Some(mut lab) = lab("torch") else { return };
    lab.put(at(1, 1, 0), "stone");
    lab.put(at(2, 1, 0), "redstone_wall_torch[facing=east]");
    let lever = |lab: &mut Lab, on: bool| lab.put(at(0, 1, 0), &format!("lever[face=wall,facing=west,powered={on}]"));
    lever(&mut lab, false);
    lever(&mut lab, true);
    assert_eq!(lab.wait(at(2, 1, 0), "lit", "false"), 2);
    lever(&mut lab, false);
    assert_eq!(lab.wait(at(2, 1, 0), "lit", "true"), 2);
    lab.run(100);
    for _ in 0..8 {
        lever(&mut lab, true);
        lab.run(3);
        lever(&mut lab, false);
        lab.run(3);
    }
    assert_eq!(lab.prop(at(2, 1, 0), "lit"), "false", "it has to burn out");
    assert!(lab.seen.iter().any(|(_, effect)| matches!(effect, Effect::Level(1502, ..))));
    lab.run(170);
    assert_eq!(lab.prop(at(2, 1, 0), "lit"), "true", "and to recover");
}

#[test]
fn comparators_compare_subtract_and_measure() {
    let Some(mut lab) = lab("comparator") else { return };
    let side = at(1, 1, 1);
    // Back: 13 from a wire, side: 10
    lab.put(at(0, 1, 0), "daylight_detector[power=13]");
    lab.put(side, "redstone_wire[power=0]");
    lab.put(at(1, 1, 2), "daylight_detector[power=10]");
    lab.put(at(1, 1, 0), "comparator[facing=west]");
    lab.put(at(2, 1, 0), "redstone_wire");
    lab.run(3);
    assert_eq!((lab.prop(side, "power"), lab.prop(at(2, 1, 0), "power")), ("10", "13"));
    lab.put(at(1, 1, 0), "comparator[facing=west,mode=subtract]");
    lab.run(3);
    assert_eq!(lab.prop(at(2, 1, 0), "power"), "3");
    lab.put(at(1, 1, 0), "comparator[facing=west]");
    lab.put(at(1, 1, 2), "daylight_detector[power=14]");
    lab.run(3);
    assert_eq!(lab.prop(at(2, 1, 0), "power"), "0");
    lab.put(side, "air");
    // Containers, directly and through a solid block
    let stone = lab.data().item_id("stone").unwrap();
    for behind in [0, -1] {
        lab.put(at(0, 1, 0), "stone");
        lab.put(at(behind, 1, 0), "hopper[enabled=true]");
        for (count, level) in [(0, "0"), (1, "1"), (64 * 2, "6"), (64 * 5, "15")] {
            let Some(BlockEntity::Container(items)) = lab.world.entity_mut(at(behind, 1, 0)) else { panic!() };
            for (i, item) in items.iter_mut().enumerate() {
                let count = (count - i as i32 * 64).clamp(0, 64);
                *item = if count > 0 { ItemStack::new(stone, count) } else { ItemStack::EMPTY };
            }
            lab.world.measure(at(behind, 1, 0));
            lab.run(3);
            assert_eq!(lab.prop(at(2, 1, 0), "power"), level, "{count} items at {behind}");
        }
    }
    for (block, level) in [("cake[bites=2]", "10"), ("composter[level=8]", "8"), ("water_cauldron[level=2]", "2")] {
        lab.put(at(0, 1, 0), block);
        lab.run(3);
        assert_eq!(lab.prop(at(2, 1, 0), "power"), level, "{block}");
    }
    let frame = at(-1, 1, 0);
    lab.put(frame, "air");
    lab.put(at(0, 1, 0), "stone");
    lab.world.show_frame(frame, 4, Some(5));
    lab.run(3);
    assert_eq!(lab.prop(at(2, 1, 0), "power"), "5");
}

#[test]
fn observers_pulse_and_lamps_linger() {
    let Some(mut lab) = lab("observer") else { return };
    lab.put(at(1, 1, 0), "observer[facing=west]");
    lab.put(at(2, 1, 0), "redstone_lamp");
    lab.run(10);
    lab.put(at(0, 1, 0), "stone");
    assert_eq!(lab.wait(at(1, 1, 0), "powered", "true"), 2);
    assert_eq!(lab.prop(at(2, 1, 0), "lit"), "true");
    assert_eq!(lab.wait(at(1, 1, 0), "powered", "false"), 2);
    assert_eq!(lab.wait(at(2, 1, 0), "lit", "false"), 4);
}

#[test]
fn copper_bulbs_flip_with_every_pulse() {
    let Some(mut lab) = lab("bulb") else { return };
    lab.put(at(1, 1, 0), "copper_bulb");
    for lit in ["true", "false"] {
        lab.lever(at(0, 1, 0), true);
        assert_eq!(lab.prop(at(1, 1, 0), "lit"), lit);
        lab.lever(at(0, 1, 0), false);
        assert_eq!((lab.prop(at(1, 1, 0), "lit"), lab.prop(at(1, 1, 0), "powered")), (lit, "false"));
    }
}

#[test]
fn pistons_push_twelve_blocks_and_no_more() {
    let Some(mut lab) = lab("limit") else { return };
    lab.put(at(0, 1, 0), "piston[facing=east]");
    for x in 1..=12 {
        lab.put(at(x, 1, 0), if x == 7 { "gold_block" } else { "dirt" });
    }
    lab.lever(at(-1, 1, 0), true);
    lab.run(1);
    assert_eq!((lab.name(at(1, 1, 0)), lab.prop(at(0, 1, 0), "extended")), ("moving_piston", "true"));
    lab.run(2);
    let row = [1, 2, 8, 13].map(|x| lab.name(at(x, 1, 0)));
    assert_eq!(row, ["piston_head", "dirt", "gold_block", "dirt"]);
    lab.lever(at(-1, 1, 0), false);
    lab.run(4);
    assert_eq!((lab.name(at(1, 1, 0)), lab.prop(at(0, 1, 0), "extended")), ("air", "false"));
    lab.put(at(1, 1, 0), "dirt");
    lab.lever(at(-1, 1, 0), true);
    lab.run(4);
    assert_eq!(lab.prop(at(0, 1, 0), "extended"), "false", "13 blocks are too many");
}

#[test]
fn obsidian_stays_and_torches_pop() {
    let Some(mut lab) = lab("stays") else { return };
    lab.put(at(0, 1, 0), "piston[facing=east]");
    lab.put(at(1, 1, 0), "obsidian");
    lab.lever(at(-1, 1, 0), true);
    lab.run(4);
    assert_eq!(lab.prop(at(0, 1, 0), "extended"), "false");
    lab.put(at(1, 1, 0), "chest");
    lab.run(4);
    assert_eq!(lab.name(at(1, 1, 0)), "chest");
    lab.put(at(1, 1, 0), "torch");
    lab.run(4);
    assert_eq!(lab.name(at(1, 1, 0)), "piston_head");
    assert!(lab.seen.iter().any(|(_, effect)| matches!(effect, Effect::Drop(..))));
}

#[test]
fn sticky_pistons_pull_and_drop_on_short_pulses() {
    let Some(mut lab) = lab("sticky") else { return };
    lab.put(at(0, 1, 0), "sticky_piston[facing=east]");
    lab.put(at(1, 1, 0), "gold_block");
    lab.lever(at(-1, 1, 0), true);
    lab.run(4);
    assert_eq!(lab.name(at(2, 1, 0)), "gold_block");
    lab.lever(at(-1, 1, 0), false);
    lab.run(4);
    assert_eq!((lab.name(at(1, 1, 0)), lab.name(at(2, 1, 0))), ("gold_block", "air"));
    // One tick is too short to take the block back along.
    lab.lever(at(-1, 1, 0), true);
    lab.run(1);
    lab.lever(at(-1, 1, 0), false);
    lab.run(6);
    assert_eq!((lab.name(at(1, 1, 0)), lab.name(at(2, 1, 0))), ("air", "gold_block"));
    assert_eq!(lab.prop(at(0, 1, 0), "extended"), "false");
}

#[test]
fn slime_and_honey_carry_neighbors_but_not_each_other() {
    let Some(mut lab) = lab("slime") else { return };
    lab.put(at(0, 3, 0), "sticky_piston[facing=east]");
    lab.put(at(1, 3, 0), "slime_block");
    lab.put(at(1, 4, 0), "gold_block");
    lab.put(at(1, 3, 1), "honey_block");
    lab.put(at(1, 3, -1), "obsidian");
    lab.put(at(-1, 3, 0), "redstone_block");
    lab.run(4);
    assert_eq!(
        [at(2, 3, 0), at(2, 4, 0), at(1, 3, 1)].map(|p| lab.name(p)),
        ["slime_block", "gold_block", "honey_block"]
    );
    lab.put(at(-1, 3, 0), "air");
    lab.run(4);
    assert_eq!([at(1, 3, 0), at(1, 4, 0)].map(|p| lab.name(p)), ["slime_block", "gold_block"]);
}

#[test]
fn pistons_also_listen_above() {
    let Some(mut lab) = lab("quasi") else { return };
    lab.put(at(0, 1, 0), "piston[facing=east]");
    // This only reaches the cell above the piston, which nobody tells the piston about.
    lab.put(at(0, 3, 0), "redstone_block");
    lab.run(4);
    assert_eq!(lab.prop(at(0, 1, 0), "extended"), "false");
    lab.put(at(0, 1, 1), "stone");
    lab.run(4);
    assert_eq!(lab.prop(at(0, 1, 0), "extended"), "true");
}

#[test]
fn powered_rails_reach_eight_further() {
    let Some(mut lab) = lab("rails") else { return };
    for x in 0..12 {
        lab.put(at(x, 1, 0), "powered_rail[shape=east_west]");
    }
    lab.put(at(0, 1, 1), "redstone_block");
    let live: Vec<bool> = (0..12).map(|x| lab.prop(at(x, 1, 0), "powered") == "true").collect();
    assert_eq!(live.iter().filter(|on| **on).count(), 9, "{live:?}");
    lab.put(at(0, 1, 1), "air");
    assert!((0..12).all(|x| lab.prop(at(x, 1, 0), "powered") == "false"));
}

#[test]
fn a_signal_switches_the_points() {
    let Some(mut lab) = lab("points") else { return };
    for (x, z) in [(1, 0), (-1, 0)] {
        lab.put(at(x, 1, z), "rail[shape=east_west]");
    }
    lab.put(at(0, 1, 1), "rail[shape=north_south]");
    lab.put(at(0, 1, 0), "rail");
    lab.world.join_rails(at(0, 1, 0));
    lab.settle();
    assert_eq!(lab.prop(at(0, 1, 0), "shape"), "south_east");
    lab.lever(at(0, 1, -1), true);
    assert_eq!(lab.prop(at(0, 1, 0), "shape"), "south_west");
    lab.lever(at(0, 1, -1), false);
    assert_eq!(lab.prop(at(0, 1, 0), "shape"), "south_east");
}

#[test]
fn doors_gates_and_hoppers_obey() {
    let Some(mut lab) = lab("doors") else { return };
    for (y, half) in [(1, "lower"), (2, "upper")] {
        let state = lab.data().parse_state(&format!("iron_door[half={half},facing=east]")).unwrap();
        lab.world.place(at(1, y, 0), state);
    }
    lab.put(at(0, 1, 1), "iron_trapdoor[half=bottom,facing=east]");
    lab.put(at(-1, 1, 0), "oak_fence_gate[facing=east]");
    lab.put(at(0, 1, -1), "hopper[facing=down]");
    for on in [true, false] {
        lab.lever(at(0, 1, 0), on);
        let shown = on.to_string();
        for pos in [at(1, 1, 0), at(1, 2, 0), at(0, 1, 1), at(-1, 1, 0)] {
            assert_eq!((lab.prop(pos, "open"), lab.prop(pos, "powered")), (shown.as_str(), shown.as_str()));
        }
        assert_eq!(lab.prop(at(0, 1, -1), "enabled"), (!on).to_string());
    }
    assert_eq!(lab.seen.iter().filter(|(_, effect)| matches!(effect, Effect::Swing(..))).count(), 6);
}

#[test]
fn dispensers_tnt_bells_and_notes_act() {
    let Some(mut lab) = lab("acts") else { return };
    let around = [
        (at(1, 1, 0), "dispenser[facing=up]", Act::Dispense),
        (at(-1, 1, 0), "crafter", Act::Craft),
        (at(0, 1, 1), "tnt", Act::Prime),
        (at(0, 1, -1), "note_block", Act::Note),
    ];
    for (pos, block, _) in around {
        lab.put(pos, block);
    }
    lab.lever(at(0, 1, 0), true);
    assert!(!lab.acts().contains(&(at(1, 1, 0), Act::Dispense)));
    lab.run(4);
    for (pos, _, act) in around {
        // Here nobody takes the lit TNT away, so it reports more than once.
        let count = lab.acts().iter().filter(|seen| **seen == (pos, act)).count();
        assert!(count == 1 || count > 1 && act == Act::Prime, "{act:?}: {count}");
    }
    lab.lever(at(0, 1, 0), false);
    lab.run(8);
    assert_eq!(lab.acts().iter().filter(|(_, act)| *act == Act::Dispense).count(), 1);
}

#[test]
fn tripwires_need_two_hooks() {
    let Some(mut lab) = lab("tripwire") else { return };
    lab.put(at(-1, 1, 0), "stone");
    lab.put(at(5, 1, 0), "stone");
    lab.put(at(0, 1, 0), "tripwire_hook[facing=east]");
    for x in 1..4 {
        lab.put(at(x, 1, 0), "tripwire");
    }
    assert_eq!(lab.prop(at(0, 1, 0), "attached"), "false");
    lab.put(at(4, 1, 0), "tripwire_hook[facing=west]");
    lab.run(1);
    assert_eq!([0, 2, 4].map(|x| lab.prop(at(x, 1, 0), "attached")), ["true"; 3]);
    lab.put(at(2, 1, 0), "air");
    assert_eq!(lab.prop(at(0, 1, 0), "powered"), "true", "cutting it sets it off");
    lab.run(12);
    assert_eq!((lab.prop(at(0, 1, 0), "powered"), lab.prop(at(4, 1, 0), "attached")), ("false", "false"));
}

#[test]
fn note_blocks_know_their_instrument() {
    let Some(mut lab) = lab("notes") else { return };
    lab.put(at(0, 2, 0), "note_block");
    for (below, voice) in
        [("stone", "basedrum"), ("oak_planks", "bass"), ("gold_block", "bell"), ("sand", "snare"), ("dirt", "harp")]
    {
        lab.put(at(0, 1, 0), below);
        assert_eq!(lab.prop(at(0, 2, 0), "instrument"), voice);
    }
}

#[test]
fn shelves_join_when_powered() {
    let Some(mut lab) = lab("shelves") else { return };
    for x in 0..4 {
        lab.put(at(x, 1, 0), "oak_shelf[facing=north]");
        lab.put(at(x, 1, 1), "redstone_block");
    }
    // Whoever looks south sees the east end on the left.
    let row = [3, 2, 1, 0].map(|x| lab.prop(at(x, 1, 0), "side_chain"));
    assert_eq!(row, ["unconnected", "left", "center", "right"]);
    assert_eq!(lab.world.shelves(at(1, 1, 0)), [at(2, 1, 0), at(1, 1, 0), at(0, 1, 0)]);
    lab.put(at(1, 1, 1), "air");
    assert_eq!([2, 1, 0].map(|x| lab.prop(at(x, 1, 0), "side_chain")), ["unconnected"; 3]);
}

#[test]
fn sensors_answer_and_rest() {
    let Some(mut lab) = lab("sensor") else { return };
    let sensor = at(0, 1, 0);
    lab.put(sensor, "sculk_sensor");
    lab.world.vibrate([4.5, 1.5, 0.5], 12, true);
    let mut ticks = 0;
    while lab.prop(sensor, "sculk_sensor_phase") == "inactive" {
        lab.world.listen();
        lab.tick();
        ticks += 1;
        assert!(ticks < 20);
    }
    assert_eq!((ticks, lab.prop(sensor, "power")), (6, "8"));
    assert_eq!(lab.world.reading(sensor, 2), Some(12));
    assert_eq!(lab.wait(sensor, "sculk_sensor_phase", "cooldown"), 29);
    assert_eq!(lab.wait(sensor, "sculk_sensor_phase", "inactive"), 10);
    // Wool in between swallows everything.
    lab.put(at(2, 1, 0), "white_wool");
    lab.world.vibrations.clear();
    lab.world.vibrate([4.5, 1.5, 0.5], 12, true);
    (0..12).for_each(|_| lab.world.listen());
    assert!(lab.world.sensors[&sensor].is_none());
}

#[test]
fn moving_blocks_survive_saving() {
    let Some(mut lab) = lab("resume") else { return };
    lab.put(at(0, 1, 0), "piston[facing=east]");
    lab.put(at(1, 1, 0), "gold_block");
    lab.lever(at(-1, 1, 0), true);
    lab.run(1);
    lab.world.moving.clear();
    assert!(matches!(lab.world.entity(at(2, 1, 0)), Some(BlockEntity::Other(tag)) if *tag != Compound::new()));
    lab.world.resume_moving(rc_world::ChunkPos::of(at(0, 1, 0)));
    lab.run(4);
    assert_eq!((lab.name(at(1, 1, 0)), lab.name(at(2, 1, 0))), ("piston_head", "gold_block"));
}

/// A shulker box as an item with a named, enchanted sword and a potion inside
fn parcel(data: &GameData) -> ItemStack {
    let mut sword = ItemStack::new(data.item_id("diamond_sword").unwrap(), 1);
    sword.enchant(data.registry_id("minecraft:enchantment", "minecraft:sharpness").unwrap(), 4);
    sword.set_name(&rc_protocol::Text::new("Edge"));
    sword.set_damage(7);
    let mut potion = ItemStack::new(data.item_id("potion").unwrap(), 1);
    potion.set_potion(3);
    let mut out = ItemStack::new(data.item_id("red_shulker_box").unwrap(), 1);
    out.set_contents(&[sword, ItemStack::EMPTY, potion, ItemStack::new(data.item_id("stone").unwrap(), 64)]);
    out.set_name(&rc_protocol::Text::new("Tools"));
    out
}

fn dropped(lab: &mut Lab) -> Vec<ItemStack> {
    let item = |(_, effect)| if let Effect::Drop(_, item) = effect { Some(item) } else { None };
    lab.seen.drain(..).filter_map(item).collect()
}

#[test]
fn shulker_boxes_keep_everything() {
    let Some(mut lab) = lab("parcel") else { return };
    let (data, spot) = (lab.data(), at(1, 1, 0));
    let item = parcel(data);
    assert_eq!(item.contents().len(), 4);
    // Saved with its chunk, by the own and by the common notation
    assert_eq!(ItemStack::from_nbt(&item.to_nbt()), item);
    let mut common = item.to_nbt();
    common.0.retain(|(key, _)| key != "rustcraft_components");
    let foreign = ItemStack::from_nbt(&common);
    assert_eq!((foreign.contents()[3].count, foreign.plain_name()), (64, Some("Tools".into())));

    let place = |lab: &mut Lab| {
        lab.put(spot, "red_shulker_box[facing=up]");
        lab.world.set_entity(spot, BlockEntity::from_item("red_shulker_box", &item).unwrap());
        lab.settle();
        lab.seen.clear();
    };
    // Broken without a player
    place(&mut lab);
    lab.world.break_block(spot, true, &mut Rng::new(1));
    lab.settle();
    assert_eq!(dropped(&mut lab), std::slice::from_ref(&item));
    // Mined in creative mode, where only full ones drop
    place(&mut lab);
    lab.world.spill(spot);
    lab.put(spot, "air");
    assert_eq!(dropped(&mut lab), std::slice::from_ref(&item));
    lab.put(spot, "red_shulker_box");
    lab.world.spill(spot);
    lab.settle();
    assert!(dropped(&mut lab).is_empty());
    // Crushed by a piston
    lab.put(at(0, 1, 0), "piston[facing=east]");
    place(&mut lab);
    lab.lever(at(-1, 1, 0), true);
    lab.run(4);
    assert_eq!(dropped(&mut lab), [item]);
}

#[test]
fn command_blocks_are_saved() {
    use rc_world::chunk::Order;
    let order = Order {
        command: "say hello".into(),
        name: Some("Bell".into()),
        result: 3,
        output: Some("[10:00:00] hello".into()),
        last: Some(77),
        powered: true,
        auto: true,
        met: true,
        ..Order::new()
    };
    let tag = order.to_nbt();
    let BlockEntity::Order(back) = BlockEntity::from_nbt("repeating_command_block", tag.clone()) else { panic!() };
    assert_eq!(back.to_nbt(), tag);
    assert_eq!((back.command.as_str(), back.result, back.last, back.auto), ("say hello", 3, Some(77), true));
    // Only freshly placed chains are always active, and players do not see the commands of others.
    let auto = |name: &str| matches!(BlockEntity::fresh(name), BlockEntity::Order(order) if order.auto);
    assert!(auto("chain_command_block") && !auto("command_block") && !auto("repeating_command_block"));
    assert_eq!(BlockEntity::Order(back).client_nbt(), rc_protocol::Compound::new());
}

#[test]
fn lava_is_quicker_in_the_heat() {
    let mut reach = Vec::new();
    for (dim, name) in [(rc_world::Dim::Overworld, "cold-lava"), (rc_world::Dim::Nether, "hot-lava")] {
        let Some(mut lab) = lab(name) else { return };
        lab.world.dim = dim;
        // A channel, so that it only runs in one direction
        for x in 1..16 {
            lab.put(at(x, 1, 1), "stone");
            lab.put(at(x, 1, -1), "stone");
        }
        lab.put(at(0, 1, 0), "stone");
        lab.put(at(1, 1, 0), "lava");
        lab.run(75);
        let count = |lab: &Lab| (2..16).filter(|x| lab.name(at(*x, 1, 0)) == "lava").count();
        let early = count(&lab);
        lab.run(300);
        reach.push((early, count(&lab)));
    }
    assert_eq!(reach, [(2, 3), (7, 7)]);
}

#[test]
fn the_heat_changes_water_and_fire() {
    let Some(mut lab) = lab("heat") else { return };
    let water = lab.data().known.water;
    lab.world.pour(at(3, 1, 3), water);
    assert_eq!(lab.name(at(3, 1, 3)), "water");
    lab.world.dim = rc_world::Dim::Nether;
    lab.world.pour(at(6, 1, 6), water);
    lab.settle();
    assert_eq!(lab.name(at(6, 1, 6)), "air");
    lab.put(at(8, 1, 8), "soul_sand");
    lab.put(at(9, 1, 8), "netherrack");
    assert!(lab.world.kindle(&lab.tables, at(8, 2, 8)) && lab.world.kindle(&lab.tables, at(9, 2, 8)));
    lab.run(400);
    assert_eq!([lab.name(at(8, 2, 8)), lab.name(at(9, 2, 8))], ["soul_fire", "fire"]);
    // Basalt next to blue ice on soul soil
    lab.put(at(12, 0, 0), "soul_soil");
    lab.put(at(13, 1, 0), "blue_ice");
    lab.put(at(12, 1, 0), "lava");
    lab.run(2);
    assert_eq!(lab.name(at(12, 1, 0)), "basalt");
}

#[test]
fn chorus_grows_until_every_flower_is_dead() {
    let Some(mut lab) = lab("chorus") else { return };
    let (stem, flower) = ("chorus_plant", "chorus_flower");
    let (mut stems, mut branches) = (0, 0);
    for round in 0..4 {
        let root = at(-8 + 16 * (round % 2), 1, -8 + 16 * (round / 2));
        lab.put(root.offset(0, -1, 0), "end_stone");
        lab.put(root, flower);
        let cells: Vec<_> = (-1..=1).flat_map(|x| (-1..=1).map(move |z| (x, z))).collect();
        let chunks: Vec<_> =
            cells.iter().map(|(x, z)| rc_world::ChunkPos::of(root.offset(x * 16, 0, z * 16))).collect();
        let spots = || (0..30).flat_map(|y| (-7..=7).flat_map(move |x| (-7..=7).map(move |z| (x, y, z))));
        let alive = |lab: &Lab| {
            spots().any(|(x, y, z)| {
                let pos = root.offset(x, y, z);
                lab.name(pos) == flower && lab.prop(pos, "age") != "5"
            })
        };
        for _ in 0..3000 {
            if !alive(&lab) {
                break;
            }
            let Lab { world, tables, rng, .. } = &mut lab;
            world.random_ticks(tables, &chunks, 200, rng);
            lab.run(2);
        }
        assert!(!alive(&lab), "it never stops growing");
        assert_eq!(lab.name(root), stem);
        let here: Vec<_> = spots().map(|(x, y, z)| root.offset(x, y, z)).collect();
        stems += here.iter().filter(|pos| lab.name(**pos) == stem).count();
        branches += here.iter().filter(|pos| lab.name(**pos) == flower).count();
        // Its stems know their neighbors.
        assert_eq!((lab.prop(root, "down"), lab.prop(root, "up")), ("true", "true"));
    }
    assert!(stems > 8 && branches > 4, "{stems} stems, {branches} flowers");
    assert!(!lab.seen.iter().any(|(_, effect)| matches!(effect, Effect::Drop(..))), "nothing breaks while it grows");
}

#[test]
fn a_sponge_drinks_what_is_within_reach() {
    let Some(mut lab) = lab("sponge") else { return };
    // A trough of water in a frame of stone
    for x in 0..12 {
        for z in 0..3 {
            let block = if z == 1 && (1..11).contains(&x) { "water" } else { "stone" };
            lab.put(at(x, 1, z), block);
        }
    }
    lab.put(at(3, 1, 1), "oak_slab[type=bottom,waterlogged=true]");
    lab.put(at(4, 1, 1), "seagrass");
    lab.put(at(2, 1, 1), "sponge");
    assert_eq!(lab.name(at(2, 1, 1)), "wet_sponge");
    assert_eq!(lab.prop(at(3, 1, 1), "waterlogged"), "false");
    assert_eq!([4, 8].map(|x| lab.name(at(x, 1, 1))), ["air", "air"]);
    assert_eq!(lab.name(at(9, 1, 1)), "water", "it only reaches six blocks far");
    // A wet one takes nothing more in, and dries in the heat.
    lab.put(at(20, 1, 20), "wet_sponge");
    lab.put(at(21, 1, 20), "water");
    assert_eq!((lab.name(at(20, 1, 20)), lab.name(at(21, 1, 20))), ("wet_sponge", "water"));
    lab.world.dim = rc_world::Dim::Nether;
    lab.put(at(25, 1, 25), "wet_sponge");
    assert_eq!(lab.name(at(25, 1, 25)), "sponge");
}

#[test]
fn fire_eats_its_way_through_wood() {
    let Some(mut lab) = lab("blaze") else { return };
    let cells: Vec<BlockPos> = (0..125).map(|i| at(i % 5, 1 + i / 25, i / 5 % 5)).collect();
    cells.iter().for_each(|pos| lab.put(*pos, "oak_planks"));
    lab.put(at(12, 1, 2), "tnt");
    lab.put(at(12, 1, 3), "netherrack");
    let burning = |lab: &Lab| cells.iter().filter(|pos| lab.name(**pos) != "oak_planks").count();

    // As long as nobody is near, nothing happens.
    lab.world.embers.reach = 0;
    assert!(lab.world.kindle(&lab.tables, at(5, 2, 2)));
    lab.run(1000);
    assert_eq!((lab.name(at(5, 2, 2)), lab.prop(at(5, 2, 2), "west")), ("fire", "true"));
    assert_eq!(burning(&lab), 0);

    lab.world.embers.reach = 16;
    lab.world.embers.players = vec![at(5, 1, 5)];
    assert!(lab.world.kindle(&lab.tables, at(12, 2, 3)));
    lab.run(12_000);
    assert!(burning(&lab) > 60, "only {} planks burnt", burning(&lab));
    assert!(lab.acts().contains(&(at(12, 1, 2), Act::Prime)));
    // Stone does not burn, and a flame on it dies soon.
    lab.world.embers.reach = -1;
    assert!(lab.world.kindle(&lab.tables, at(25, 1, 25)));
    lab.run(600);
    assert_eq!((lab.name(at(25, 1, 25)), lab.name(at(25, 0, 25))), ("air", "stone"));
}

#[test]
fn everything_flammable_burns_as_in_the_game() {
    let Some(data) = game_data() else { return };
    let tables = Tables::new(data);
    let odds = |name: &str| {
        let tinder = tables.tinder(data, data.parse_state(name).unwrap_or_else(|| panic!("{name}")));
        (tinder.catches, tinder.burns)
    };
    for (name, wanted) in [
        ("oak_planks", (5, 20)),
        ("birch_stairs", (5, 20)),
        ("bamboo_mosaic_slab", (5, 20)),
        ("cherry_fence_gate", (5, 20)),
        ("stripped_spruce_wood", (5, 5)),
        ("mangrove_leaves", (30, 60)),
        ("red_wool", (30, 60)),
        ("red_carpet", (60, 20)),
        ("poppy", (60, 100)),
        ("sunflower", (60, 100)),
        ("tnt", (15, 100)),
        ("oak_shelf", (30, 20)),
        ("crimson_planks", (0, 0)),
        ("warped_shelf", (0, 0)),
        ("chest", (0, 0)),
        ("oak_door", (0, 0)),
        ("stone", (0, 0)),
        ("fire", (0, 0)),
    ] {
        assert_eq!(odds(name), wanted, "{name}");
    }
    assert!(tables.potted.len() > 35);
    let azalea = data.block_id("azalea").unwrap();
    assert_eq!(tables.potted.get(&azalea).copied(), data.block_id("potted_azalea_bush"));
}

#[test]
fn campfires_drown_and_smoke() {
    let Some(mut lab) = lab("campfire") else { return };
    let (fire, hive) = (at(3, 1, 3), at(3, 4, 3));
    lab.put(at(3, 0, 3), "hay_block");
    lab.put(fire, "campfire[lit=true]");
    assert_eq!(lab.prop(fire, "signal_fire"), "true");
    assert!(lab.world.smoky(hive) && !lab.world.smoky(at(3, 7, 3)));
    lab.put(at(3, 3, 3), "stone");
    assert!(!lab.world.smoky(hive), "stone holds the smoke back");
    lab.put(at(3, 3, 3), "air");
    lab.put(fire, "campfire[lit=true,waterlogged=true]");
    assert_eq!(lab.prop(fire, "lit"), "false");
    assert!(!lab.world.smoky(hive) && !lab.world.relight(fire));
    lab.put(fire, "campfire[lit=false]");
    assert!(lab.world.relight(fire) && lab.world.smoky(hive));
}

#[test]
fn hives_keep_their_bees_and_flee_from_fire() {
    let Some(mut lab) = lab("hives") else { return };
    let bee = rc_world::chunk::Lodger { bee: Compound::new().with("HasNectar", true), ticks: 40, stay: 600 };
    let fill = |lab: &mut Lab, pos: BlockPos| {
        lab.put(pos, "bee_nest[honey_level=3]");
        let Some(BlockEntity::Hive(hive)) = lab.world.entity_mut(pos) else { panic!("no hive") };
        hive.bees.push(bee.clone());
        lab.seen.clear();
    };
    let swarms =
        |lab: &Lab| lab.seen.iter().filter(|(_, e)| matches!(e, Effect::Swarm(_, _, bees) if bees.len() == 1)).count();
    let nest = at(4, 2, 4);

    // Silk touch takes everything along, and it survives being placed again.
    fill(&mut lab, nest);
    let mut pick = ItemStack::new(lab.data().item_id("iron_axe").unwrap(), 1);
    let silk = lab.data().synced.iter().find(|(name, _)| name == "minecraft:enchantment").unwrap();
    pick.enchant(silk.1.iter().position(|name| name == "minecraft:silk_touch").unwrap() as i32, 1);
    let state = lab.world.block(nest);
    lab.world.drop_loot(nest, state, &pick, &mut Rng::new(1));
    lab.world.spill(nest);
    lab.settle();
    let item = lab.seen.iter().find_map(|(_, e)| if let Effect::Drop(_, item) = e { Some(item.clone()) } else { None });
    let item = ItemStack::from_nbt(&item.expect("a nest").to_nbt());
    assert_eq!((item.block_prop("honey_level").as_deref(), swarms(&lab)), (Some("3"), 0));
    assert_eq!(item.bees().len(), 1);
    assert_eq!((item.bees()[0].ticks, item.bees()[0].bee.int("HasNectar")), (40, Some(1)));
    assert!(matches!(BlockEntity::from_item("bee_nest", &item), Some(BlockEntity::Hive(hive)) if hive.bees.len() == 1));

    // Without it the bees come out, and so they do next to a fire.
    fill(&mut lab, at(8, 2, 4));
    lab.world.demolish(at(8, 2, 4), &mut Rng::new(1));
    lab.settle();
    assert_eq!(swarms(&lab), 1);
    fill(&mut lab, at(12, 1, 4));
    lab.world.kindle(&lab.tables, at(13, 1, 4));
    lab.settle();
    assert_eq!(swarms(&lab), 1);
}
