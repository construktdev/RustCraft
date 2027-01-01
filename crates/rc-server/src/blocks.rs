//! Behavior of the block types: how they are placed, what supports them and what they connect to.
//! The classification follows from properties and tags of the game data, so new blocks of the same
//! class work without further effort.

use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::BlockPos;
use rc_world::ChunkPos;
use rc_world::worldgen::Temperatures;
use rustc_hash::FxHashMap;

use crate::fire::Tinder;
use crate::inventory::Kind;
use crate::support::{Grounds, Scene, Support, gaze};
use crate::world::World;

/// Directions in the order of the block faces.
pub const FACES: [&str; 6] = ["down", "up", "north", "south", "west", "east"];
/// Compass directions clockwise from south, matching the yaw.
const BY_YAW: [usize; 4] = [3, 4, 2, 5];

pub const fn opposite(face: usize) -> usize {
    face ^ 1
}

pub fn step(pos: BlockPos, face: usize) -> BlockPos {
    let (x, y, z) = [(0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1), (-1, 0, 0), (1, 0, 0)][face];
    pos.offset(x, y, z)
}

pub fn face_of(name: &str) -> usize {
    FACES.iter().position(|f| *f == name).unwrap_or(2)
}

/// Horizontal rotation by 90 degrees, clockwise when seen from above.
pub fn clockwise(face: usize) -> usize {
    match face {
        2 => 5,
        5 => 3,
        3 => 4,
        4 => 2,
        other => other,
    }
}

pub fn horizontal(yaw: f32) -> usize {
    BY_YAW[((yaw / 90.0 + 0.5).floor() as i32 & 3) as usize]
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Connect {
    None,
    Fence { wooden: bool },
    Pane,
    Wall,
    Stairs,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pair {
    None,
    Door,
    Plant,
    Bed,
}

/// What a right-click does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Usage {
    None,
    /// Doors, trapdoors, gates by hand
    Toggle,
    Lever,
    Button,
    Crafting,
    Container,
    Furnace,
    EnderChest,
    Bed,
    Anchor,
    Sign,
    Cake,
    Candle,
    Composter,
    Bell,
    /// Dragon egg
    Egg,
    /// Workplaces with a window of their own
    Bench(Kind),
    Lectern,
    Cauldron,
    Campfire,
    /// Flower pot, empty or not
    Pot,
    Hive,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Growth {
    None,
    /// Age up to the maximum
    Crop,
    /// Like crops, but without light and farmland
    Wart,
    Sapling,
    Tall {
        max: i32,
    },
    /// Grass and mycelium spread
    Spreading,
    Leaves,
    Farmland,
    Ice,
    SnowLayer,
    /// Copper that has not finished aging
    Patina,
    /// Chorus flowers climb and branch out
    Chorus,
}

/// What blocks do to players who touch them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hazard {
    None,
    Fire,
    Cactus,
    Berries,
    Campfire,
    Magma,
}

#[derive(Clone, Copy, Debug)]
pub struct Traits {
    pub support: Support,
    pub connect: Connect,
    pub pair: Pair,
    pub usage: Usage,
    pub growth: Growth,
    pub hazard: Hazard,
    pub falls: bool,
    /// Washed away by fluids
    pub washes: bool,
    pub waterloggable: bool,
    pub leaves: bool,
    pub climbable: bool,
}

/// Uses of an axe
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Strip bark
    Strip,
    /// Scrape off one level of patina
    Scrape,
    /// Remove wax
    Unwax,
}

pub struct Tables {
    traits: Vec<Traits>,
    pub grounds: Grounds,
    leaf_anchor: BlockSet,
    gates: BlockSet,
    /// Bookshelves for the enchanting table and what may stand in between
    pub shelves: BlockSet,
    pub shelf_gaps: BlockSet,
    pub beacon_base: BlockSet,
    pub farmland_from: BlockSet,
    pub path_from: BlockSet,
    pub logs: BlockSet,
    /// What an axe turns a block into
    pub cuts: Vec<Option<(u16, Cut)>>,
    /// Waxed form of a block
    pub waxed: Vec<Option<u16>>,
    /// What copper turns into next
    pub older: Vec<Option<u16>>,
    /// How far unwaxed copper has aged, 0 to 3
    pub patina: Vec<Option<u8>>,
    pub rods: BlockSet,
    /// Block of a bubble column, and what lets one rise
    pub bubbles: u16,
    pub drags: BlockSet,
    pub lifts: BlockSet,
    /// Ground on which fire never dies
    pub eternal: BlockSet,
    /// The same in the End
    pub eternal_end: BlockSet,
    pub climate: Temperatures,
    tinder: Vec<Tinder>,
    /// Flowers bees look for, and plants their nectar helps along
    pub blossoms: BlockSet,
    pub nectar: BlockSet,
    /// Sponge, dry and wet
    pub sponges: [u16; 2],
    /// Plants and the flower pot each of them goes into
    pub potted: FxHashMap<u16, u16>,
}

/// Name of the block an axe leaves behind. Not every one of them exists.
fn cut(name: &str) -> (String, Cut) {
    if let Some(rest) = name.strip_prefix("waxed_") {
        return (rest.to_owned(), Cut::Unwax);
    }
    for (prefix, next) in [("exposed_", ""), ("weathered_", "exposed_"), ("oxidized_", "weathered_")] {
        match name.strip_prefix(prefix) {
            Some("copper") if next.is_empty() => return ("copper_block".into(), Cut::Scrape),
            Some(rest) => return (format!("{next}{rest}"), Cut::Scrape),
            None => {}
        }
    }
    (format!("stripped_{name}"), Cut::Strip)
}

impl Tables {
    pub fn new(data: &GameData) -> Self {
        let set = |name: &str| data.block_set(name);
        let [leaf_anchor, gates] = ["prevents_nearby_leaf_decay", "fence_gates"].map(set);
        let mut grounds = Grounds::new(data);
        let mut traits = classify(data, &mut grounds);
        let cuts = data.blocks.iter().map(|b| {
            let (name, cut) = cut(b.short_name());
            Some((data.block_id(&name)?, cut))
        });
        let cuts: Vec<Option<(u16, Cut)>> = cuts.collect();
        let mut older = vec![None; data.blocks.len()];
        let mut patina = vec![None; data.blocks.len()];
        for (block, (cut, name)) in (0u16..).zip(cuts.iter().zip(data.blocks.iter().map(|b| b.short_name()))) {
            let Some((younger, Cut::Scrape)) = *cut else { continue };
            older[usize::from(younger)] = Some(block);
            traits[usize::from(younger)].growth = Growth::Patina;
            let stage = ["exposed", "weathered", "oxidized"].iter().position(|stage| name.starts_with(stage));
            patina[usize::from(block)] = stage.map(|stage| stage as u8 + 1);
            patina[usize::from(younger)].get_or_insert(0);
        }
        let waxed = data.blocks.iter().map(|b| data.block_id(&format!("waxed_{}", b.short_name())));
        Self {
            traits,
            grounds,
            leaf_anchor,
            gates,
            shelves: set("enchantment_power_provider"),
            shelf_gaps: set("enchantment_power_transmitter"),
            beacon_base: set("beacon_base_blocks"),
            farmland_from: set("turns_into_farmland"),
            path_from: set("turns_into_dirt_path"),
            logs: set("logs"),
            cuts,
            waxed: waxed.collect(),
            older,
            patina,
            rods: set("lightning_rods"),
            bubbles: data.block_id("bubble_column").unwrap_or(0),
            drags: set("enables_bubble_column_drag_down"),
            lifts: set("enables_bubble_column_push_up"),
            eternal: set("infiniburn_overworld"),
            eternal_end: set("infiniburn_end"),
            climate: Temperatures::new(&data.worldgen).expect("complete biomes in the data file"),
            tinder: crate::fire::tinder(data),
            potted: potted(data),
            blossoms: set("bee_attractive"),
            nectar: set("bee_growables"),
            sponges: ["sponge", "wet_sponge"].map(|name| data.block_id(name).unwrap_or(0)),
        }
    }

    #[inline]
    pub fn of(&self, data: &GameData, state: u16) -> &Traits {
        &self.traits[usize::from(data.block_of[usize::from(state)])]
    }

    pub fn tinder(&self, data: &GameData, state: u16) -> Tinder {
        self.tinder[usize::from(data.block_of[usize::from(state)])]
    }

    /// The plant in this flower pot
    pub fn plant_in(&self, pot: u16) -> Option<u16> {
        self.potted.iter().find(|(_, full)| **full == pot).map(|(plant, _)| *plant)
    }
}

/// Every plant that fits into a flower pot
fn potted(data: &GameData) -> FxHashMap<u16, u16> {
    let pots = data.blocks.iter().zip(0u16..).filter_map(|(block, id)| {
        let plant = block.short_name().strip_prefix("potted_")?;
        // Azaleas go by another name in the pot.
        let plant = if plant.ends_with("azalea_bush") { plant.trim_end_matches("_bush") } else { plant };
        Some((data.block_id(plant)?, id))
    });
    pots.collect()
}

fn classify(data: &GameData, grounds: &mut Grounds) -> Vec<Traits> {
    let set = |name: &str| data.block_set(name);
    let (leaves, washed, climbable) = (set("leaves"), set("washed_away_by_fluids"), set("climbable"));
    let saplings = set("saplings");
    let (powders, anvils) = (set("concrete_powders"), set("anvil"));
    let (doors, fences, walls, bars) = (set("doors"), set("fences"), set("walls"), set("bars"));
    let (wooden_doors, wooden_fences) = (set("wooden_doors"), set("wooden_fences"));

    data.blocks
        .iter()
        .zip(0u16..)
        .map(|(block, id)| {
            let name = block.short_name();
            let state = block.default_state;
            let double = block.has("half") && data.prop(state, "half").is_some_and(|h| h == "lower" || h == "upper");
            let pair = match () {
                () if doors.contains(id) => Pair::Door,
                () if block.has("part") => Pair::Bed,
                () if double => Pair::Plant,
                () => Pair::None,
            };
            let support = grounds.classify(data, block, id, pair);
            let connect = match () {
                () if fences.contains(id) => Connect::Fence { wooden: wooden_fences.contains(id) },
                () if walls.contains(id) => Connect::Wall,
                () if bars.contains(id) || name.ends_with("glass_pane") => Connect::Pane,
                () if block.has("shape") && block.has("half") => Connect::Stairs,
                () => Connect::None,
            };
            let usage = match name {
                _ if name.ends_with("_door") || name.ends_with("trapdoor") => {
                    // Iron doors only open with redstone.
                    let by_hand = wooden_doors.contains(id) || !name.starts_with("iron_");
                    if by_hand { Usage::Toggle } else { Usage::None }
                }
                _ if name.ends_with("fence_gate") => Usage::Toggle,
                "lever" => Usage::Lever,
                _ if name.ends_with("_button") => Usage::Button,
                "crafting_table" => Usage::Crafting,
                "ender_chest" => Usage::EnderChest,
                "cake" => Usage::Cake,
                "composter" => Usage::Composter,
                "bell" => Usage::Bell,
                "dragon_egg" => Usage::Egg,
                "stonecutter" => Usage::Bench(Kind::Stonecutter),
                "smithing_table" => Usage::Bench(Kind::Smithing),
                "loom" => Usage::Bench(Kind::Loom),
                "cartography_table" => Usage::Bench(Kind::Cartography),
                "anvil" | "chipped_anvil" | "damaged_anvil" => Usage::Bench(Kind::Anvil),
                "grindstone" => Usage::Bench(Kind::Grindstone),
                "enchanting_table" => Usage::Bench(Kind::Enchanting),
                "brewing_stand" => Usage::Bench(Kind::Brewing),
                "beacon" => Usage::Bench(Kind::Beacon),
                "lectern" => Usage::Lectern,
                _ if name.ends_with("cauldron") => Usage::Cauldron,
                _ if rc_world::chunk::is_furnace(name) => Usage::Furnace,
                "crafter" => Usage::Container,
                _ if rc_world::chunk::container_size(name).is_some() => Usage::Container,
                "respawn_anchor" => Usage::Anchor,
                "campfire" | "soul_campfire" => Usage::Campfire,
                "beehive" | "bee_nest" => Usage::Hive,
                _ if name == "flower_pot" || name.starts_with("potted_") => Usage::Pot,
                _ if pair == Pair::Bed => Usage::Bed,
                _ if name.ends_with("_sign") => Usage::Sign,
                _ if block.has("candles") => Usage::Candle,
                _ => Usage::None,
            };
            let growth = match name {
                "nether_wart" => Growth::Wart,
                "chorus_flower" => Growth::Chorus,
                "wheat" | "carrots" | "potatoes" | "beetroots" | "sweet_berry_bush" => Growth::Crop,
                "cactus" | "sugar_cane" => Growth::Tall { max: 3 },
                "grass_block" | "mycelium" => Growth::Spreading,
                "farmland" => Growth::Farmland,
                "ice" => Growth::Ice,
                "snow" => Growth::SnowLayer,
                _ if saplings.contains(id) => Growth::Sapling,
                _ if leaves.contains(id) => Growth::Leaves,
                _ => Growth::None,
            };
            let falls =
                matches!(name, "sand" | "red_sand" | "gravel" | "suspicious_sand" | "suspicious_gravel" | "dragon_egg")
                    || powders.contains(id)
                    || anvils.contains(id);
            let hazard = match name {
                "fire" | "soul_fire" => Hazard::Fire,
                "cactus" => Hazard::Cactus,
                "sweet_berry_bush" => Hazard::Berries,
                "campfire" | "soul_campfire" => Hazard::Campfire,
                "magma_block" => Hazard::Magma,
                _ => Hazard::None,
            };
            Traits {
                support,
                connect,
                pair,
                usage,
                growth,
                hazard,
                falls,
                washes: washed.contains(id)
                    || support != Support::None
                        && data.collision(state).is_empty()
                        && !block.has("waterlogged")
                        && !name.ends_with("sign"),
                waterloggable: block.has("waterlogged"),
                leaves: leaves.contains(id),
                climbable: climbable.contains(id),
            }
        })
        .collect()
}

/// Circumstances under which a block is placed.
#[derive(Clone, Copy, Debug)]
pub struct Placing {
    pub clicked: BlockPos,
    pub face: usize,
    pub cursor: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
    pub sneaking: bool,
}

impl World {
    fn traits<'t>(&self, tables: &'t Tables, pos: BlockPos) -> &'t Traits {
        tables.of(self.data, self.block(pos))
    }

    pub fn block_id_at(&self, pos: BlockPos) -> u16 {
        self.data.block_of[usize::from(self.block(pos))]
    }

    /// Position and states that an item for `block` results in here. `None` if it does not fit.
    pub fn placement(
        &self,
        tables: &Tables,
        block: u16,
        wall_block: Option<u16>,
        placing: &Placing,
    ) -> Option<Vec<(BlockPos, u16)>> {
        let data = self.data;
        let clicked = self.get(placing.clicked)?;
        let clicked_block = data.block_of[usize::from(clicked)];

        // Stackable in the same cell: slabs, snow, candles, petals
        if clicked_block == block
            && let Some(state) = self.stack_onto(clicked, placing)
        {
            return Some(vec![(placing.clicked, state)]);
        }
        let (pos, face) = if data.has(clicked, state_flags::REPLACEABLE) && clicked_block != block {
            (placing.clicked, 1)
        } else {
            (step(placing.clicked, placing.face), placing.face)
        };
        let old = self.get(pos)?;
        if data.block_of[usize::from(old)] == block {
            let from_side = Placing { face: usize::from(placing.cursor[1] <= 0.5), ..*placing };
            if let Some(state) = self.stack_onto(old, &from_side) {
                return Some(vec![(pos, state)]);
            }
        }
        if let Support::Cling { .. } = tables.of(data, data.blocks[usize::from(block)].default_state).support {
            // Vines and lichen take one side after the other in the same cell.
            let (pos, old) = if clicked_block == block { (placing.clicked, clicked) } else { (pos, old) };
            let grown = data.block_of[usize::from(old)] == block;
            if !grown && !data.has(old, state_flags::REPLACEABLE | state_flags::AIR) {
                return None;
            }
            let fresh = data.blocks[usize::from(block)].default_state;
            let wet = data.fluid[usize::from(old)] == 1 && data.has(old, state_flags::FLUID_SOURCE);
            let state = if grown { old } else { data.with(fresh, "waterlogged", if wet { "true" } else { "false" }) };
            let first = (pos != placing.clicked).then_some(opposite(face));
            let order = first.into_iter().chain(gaze(placing.yaw, placing.pitch));
            return self.scene(tables, |scene| scene.cling(pos, state, order)).map(|state| vec![(pos, state)]);
        }
        if !data.has(old, state_flags::REPLACEABLE | state_flags::AIR) {
            return None;
        }

        let wall_state = wall_block.map(|b| data.blocks[usize::from(b)].default_state);
        let base = data.blocks[usize::from(block)].default_state;
        // Torches and signs: the wall form on walls, otherwise standing.
        let hangs = data.block(base).short_name().ends_with("hanging_sign");
        let candidates = match wall_state {
            Some(_) if hangs && face < 2 => [Some(base), None],
            Some(wall) if face >= 2 => [Some(wall), Some(base)],
            Some(_) if face == 0 => [None, None],
            _ => [Some(base), None],
        };
        let ways = candidates.into_iter().flatten().flat_map(|base| {
            let state = self.orient(tables, base, pos, face, placing);
            self.scene(tables, |scene| scene.attached(pos, state, face, placing))
        });
        // Seagrass and kelp cannot be planted on land.
        let still = |state: u16| data.fluid[usize::from(state)] == 1 && data.has(state, state_flags::FLUID_SOURCE);
        for mut state in ways {
            let aquatic = data.fluid[usize::from(state)] == 1 && !tables.of(data, state).waterloggable;
            if aquatic && !still(old) {
                continue;
            }
            if tables.of(data, state).waterloggable {
                state = data.with(state, "waterlogged", if still(old) { "true" } else { "false" });
            }
            if tables.of(data, state).usage == Usage::Campfire && still(old) {
                state = data.with(state, "lit", "false");
            }
            state = data.with(state, "persistent", "true");
            let mut parts = vec![(pos, state)];
            match tables.of(data, state).pair {
                Pair::None => {}
                Pair::Door | Pair::Plant => {
                    let above = pos.offset(0, 1, 0);
                    let over = self.get(above)?;
                    if !data.has(over, state_flags::REPLACEABLE | state_flags::AIR) || aquatic && !still(over) {
                        continue;
                    }
                    let upper = data.with(state, "waterlogged", if still(over) { "true" } else { "false" });
                    parts.push((above, data.with(upper, "half", "upper")));
                }
                Pair::Bed => {
                    let head = step(pos, face_of(data.prop(state, "facing").unwrap_or("north")));
                    if !data.has(self.get(head)?, state_flags::REPLACEABLE | state_flags::AIR) {
                        continue;
                    }
                    parts.push((head, data.with(state, "part", "head")));
                }
            }
            if self.supported(tables, pos, state) {
                parts[0].1 = self.connected(tables, pos, state);
                return Some(parts);
            }
        }
        None
    }

    /// Raises multi-part blocks by one level if possible.
    fn stack_onto(&self, state: u16, placing: &Placing) -> Option<u16> {
        let data = self.data;
        if let Some(kind) = data.prop(state, "type")
            && data.block(state).short_name().ends_with("_slab")
        {
            let fits = match kind {
                "bottom" => placing.face == 1 || placing.face >= 2 && placing.cursor[1] > 0.5,
                "top" => placing.face == 0 || placing.face >= 2 && placing.cursor[1] <= 0.5,
                _ => false,
            };
            return fits.then(|| data.with(data.with(state, "type", "double"), "waterlogged", "false"));
        }
        for (name, max) in
            [("layers", 8), ("candles", 4), ("pickles", 4), ("eggs", 4), ("flower_amount", 4), ("segment_amount", 4)]
        {
            let Some(count) = data.prop(state, name).and_then(|v| v.parse::<i32>().ok()) else { continue };
            let blocked = placing.sneaking && name != "layers" || name == "layers" && placing.face != 1;
            return (count < max && !blocked).then(|| data.with(state, name, &(count + 1).to_string()));
        }
        None
    }

    /// Orientation by view, clicked face and hit point.
    fn orient(&self, tables: &Tables, base: u16, pos: BlockPos, face: usize, placing: &Placing) -> u16 {
        let data = self.data;
        let block = data.block(base);
        let name = block.short_name();
        let look = horizontal(placing.yaw);
        let mut state = base;
        if name == "crafter" {
            let (front, top) = match placing.pitch {
                p if p > 45.0 => ("up", FACES[look]),
                p if p < -45.0 => ("down", FACES[opposite(look)]),
                _ => (FACES[opposite(look)], "up"),
            };
            return data.with(state, "orientation", &format!("{front}_{top}"));
        }
        if name.ends_with("rail") {
            return data.with(state, "shape", if look >= 4 { "east_west" } else { "north_south" });
        }
        if name == "redstone_wire" {
            // A single wire starts out as a cross.
            return FACES[2..].iter().fold(state, |state, side| data.with(state, side, "side"));
        }
        if block.has("axis") {
            state = data.with(state, "axis", ["y", "z", "x"][face / 2]);
        }
        if block.has("rotation") {
            let turned = if name.ends_with("_head") || name.ends_with("_skull") { 0.0 } else { 180.0 };
            let step = ((placing.yaw + turned) * 16.0 / 360.0 + 0.5).floor() as i32 & 15;
            state = data.with(state, "rotation", &step.to_string());
        }
        if block.has("face") {
            let (kind, facing) = match face {
                0 => ("ceiling", look),
                1 => ("floor", look),
                side => ("wall", side),
            };
            return data.with(data.with(state, "face", kind), "facing", FACES[facing]);
        }
        if block.has("half") && data.with(state, "half", "top") != data.with(state, "half", "bottom") {
            let upper = face == 0 || face >= 2 && placing.cursor[1] > 0.5;
            state = data.with(state, "half", if upper { "top" } else { "bottom" });
        }
        if name.ends_with("_slab") {
            let upper = face == 0 || face >= 2 && placing.cursor[1] > 0.5;
            state = data.with(state, "type", if upper { "top" } else { "bottom" });
        }
        if block.has("hanging") {
            state = data.with(state, "hanging", if face == 0 { "true" } else { "false" });
        }
        if block.has("facing") {
            let vertical = data.with(state, "facing", "up") != data.with(state, "facing", "north");
            let seen = match placing.pitch {
                p if vertical && p > 45.0 => 0,
                p if vertical && p < -45.0 => 1,
                _ => look,
            };
            let facing = match name {
                "hopper" => {
                    if face == 1 {
                        0
                    } else {
                        opposite(face)
                    }
                }
                "observer" => seen,
                "calibrated_sculk_sensor" => look,
                "end_rod" | "lightning_rod" | "ladder" => face,
                _ if name.ends_with("shulker_box")
                    || name.ends_with("amethyst_bud")
                    || name == "amethyst_cluster"
                    || name.ends_with("lightning_rod") =>
                {
                    face
                }
                _ if tables.of(data, state).support == Support::Wall => face,
                _ if name.ends_with("trapdoor") => {
                    if face >= 2 {
                        face
                    } else {
                        opposite(look)
                    }
                }
                _ if tables.of(data, state).connect == Connect::Stairs
                    || matches!(tables.of(data, state).pair, Pair::Door | Pair::Bed)
                    || name.ends_with("fence_gate") =>
                {
                    look
                }
                _ => opposite(seen),
            };
            state = data.with(state, "facing", FACES[facing]);
        }
        if tables.of(data, state).pair == Pair::Door {
            state = data.with(state, "hinge", self.door_hinge(tables, pos, look, state, placing));
        }
        if block.has("type") && name.ends_with("chest") {
            state = self.join_chest(pos, state, placing);
        }
        state
    }

    /// Doors hinge towards the closed side and form double doors.
    fn door_hinge(&self, tables: &Tables, pos: BlockPos, look: usize, door: u16, placing: &Placing) -> &'static str {
        let (right, left) = (clockwise(look), opposite(clockwise(look)));
        let is_door = |side: usize| {
            let state = self.block(step(pos, side));
            tables.of(self.data, state).pair == Pair::Door
                && self.data.prop(state, "facing") == self.data.prop(door, "facing")
        };
        let solid = |side: usize| {
            let at = step(pos, side);
            i32::from(self.data.is_full_cube(self.block(at)))
                + i32::from(self.data.is_full_cube(self.block(at.offset(0, 1, 0))))
        };
        match solid(right) - solid(left) {
            _ if is_door(left) && !is_door(right) => "right",
            _ if is_door(right) && !is_door(left) => "left",
            n if n > 0 => "right",
            n if n < 0 => "left",
            _ => {
                // Undecided: the clicked half tips the scales.
                let [x, _, z] = placing.cursor;
                let right_half = match look {
                    2 => x > 0.5,
                    3 => x < 0.5,
                    4 => z < 0.5,
                    _ => z > 0.5,
                };
                if right_half { "right" } else { "left" }
            }
        }
    }

    fn join_chest(&self, pos: BlockPos, state: u16, placing: &Placing) -> u16 {
        let data = self.data;
        if placing.sneaking {
            return state;
        }
        let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
        for (kind, side) in [("right", opposite(clockwise(facing))), ("left", clockwise(facing))] {
            let other = self.block(step(pos, side));
            if data.block_of[usize::from(other)] == data.block_of[usize::from(state)]
                && data.prop(other, "type") == Some("single")
                && data.prop(other, "facing") == data.prop(state, "facing")
            {
                return data.with(state, "type", kind);
            }
        }
        state
    }

    /// Position of the other half of a double chest.
    pub fn chest_partner(&self, pos: BlockPos) -> Option<BlockPos> {
        let state = self.block(pos);
        let facing = face_of(self.data.prop(state, "facing")?);
        match self.data.prop(state, "type")? {
            "right" => Some(step(pos, opposite(clockwise(facing)))),
            "left" => Some(step(pos, clockwise(facing))),
            _ => None,
        }
        .filter(|other| self.block_id_at(*other) == self.block_id_at(pos))
    }

    /// Turns a block into a related one, including its second half (doors, double chests), and keeps the
    /// content. Returns the cells it changed.
    pub fn transform(&mut self, pos: BlockPos, block: u16) -> Vec<BlockPos> {
        let data = self.data;
        let half = match data.prop(self.block(pos), "half") {
            Some("upper") => Some(pos.offset(0, -1, 0)),
            Some("lower") => Some(pos.offset(0, 1, 0)),
            _ => self.chest_partner(pos),
        };
        let half = half.filter(|other| self.block_id_at(*other) == self.block_id_at(pos));
        let cells: Vec<BlockPos> = std::iter::once(pos).chain(half).collect();
        for pos in &cells {
            let content = self.entity(*pos).cloned();
            let next = data.copy_props(self.block(*pos), data.blocks[usize::from(block)].default_state);
            self.place(*pos, next);
            if let Some(content) = content {
                self.set_entity(*pos, content);
            }
        }
        cells
    }

    /// Runs a check with the surroundings of blocks in this world.
    pub fn scene<T>(&self, tables: &Tables, check: impl FnOnce(&Scene) -> T) -> T {
        let light = |pos: BlockPos| {
            self.live(ChunkPos::of(pos)).map_or(0, |live| {
                live.chunk.sky_light(pos.x, pos.y, pos.z).max(live.chunk.block_light(pos.x, pos.y, pos.z))
            })
        };
        check(&Scene { data: self.data, tables, block: &|pos| self.block(pos), light: &light })
    }

    /// Does this block find support at this position?
    pub fn supported(&self, tables: &Tables, pos: BlockPos, state: u16) -> bool {
        self.scene(tables, |scene| scene.supported(pos, state))
    }

    pub fn waterlogged(&self, state: u16) -> bool {
        self.data.prop(state, "waterlogged") == Some("true")
    }

    /// Adapts fences, walls, panes and stairs to their neighbors.
    pub fn connected(&self, tables: &Tables, pos: BlockPos, state: u16) -> u16 {
        let data = self.data;
        let kind = tables.of(data, state).connect;
        match kind {
            Connect::None => {
                if tables.of(data, state).growth == Growth::Spreading || data.block(state).has("snowy") {
                    let above = data.block(self.block(pos.offset(0, 1, 0))).short_name();
                    let snowy = matches!(above, "snow" | "snow_block" | "powder_snow");
                    return data.with(state, "snowy", if snowy { "true" } else { "false" });
                }
                if data.block(state).has("signal_fire") {
                    // Hay below makes the smoke rise higher.
                    let hay = data.block(self.block(step(pos, 0))).short_name() == "hay_block";
                    return data.with(state, "signal_fire", if hay { "true" } else { "false" });
                }
                self.scene(tables, |scene| scene.grown(pos, state))
            }
            Connect::Stairs => data.with(state, "shape", self.stair_shape(tables, pos, state)),
            Connect::Fence { .. } | Connect::Pane | Connect::Wall => {
                let links: [bool; 6] =
                    std::array::from_fn(|face| face >= 2 && self.links(tables, kind, step(pos, face), face));
                if kind != Connect::Wall {
                    return (2..6).fold(state, |state, face| {
                        data.with(state, FACES[face], if links[face] { "true" } else { "false" })
                    });
                }
                let above = self.block(pos.offset(0, 1, 0));
                let covered = data.is_sturdy(above, 0) || tables.of(data, above).connect == Connect::Wall;
                let height = if covered { "tall" } else { "low" };
                let out =
                    (2..6).fold(state, |s, face| data.with(s, FACES[face], if links[face] { height } else { "none" }));
                let straight = links[2] == links[3] && links[4] == links[5] && links[2] != links[4];
                let post = !straight
                    || !data.is_air(above) && !data.is_sturdy(above, 0) && data.prop(above, "up") != Some("false");
                data.with(out, "up", if post { "true" } else { "false" })
            }
        }
    }

    fn links(&self, tables: &Tables, kind: Connect, neighbor: BlockPos, face: usize) -> bool {
        let data = self.data;
        let state = self.block(neighbor);
        let traits = tables.of(data, state);
        let block = data.block_of[usize::from(state)];
        if tables.gates.contains(block) && kind != Connect::Pane {
            // Gates only connect across their facing direction.
            let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
            return facing / 2 != face / 2;
        }
        match (kind, traits.connect) {
            (Connect::Fence { wooden: a }, Connect::Fence { wooden: b }) => a == b,
            (Connect::Pane | Connect::Wall, Connect::Pane | Connect::Wall) => true,
            _ => {
                let name = data.block(state).short_name();
                let refused = traits.leaves
                    || name.ends_with("shulker_box")
                    || matches!(name, "barrier" | "carved_pumpkin" | "jack_o_lantern" | "melon" | "pumpkin");
                !refused && data.is_sturdy(state, opposite(face))
            }
        }
    }

    fn stair_shape(&self, tables: &Tables, pos: BlockPos, state: u16) -> &'static str {
        let data = self.data;
        let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
        let half = data.prop(state, "half");
        let stairs = |face: usize| {
            let other = self.block(step(pos, face));
            let matching = tables.of(data, other).connect == Connect::Stairs && data.prop(other, "half") == half;
            matching.then(|| face_of(data.prop(other, "facing").unwrap_or("north")))
        };
        let left = opposite(clockwise(facing));
        // A stair next to it with the same orientation keeps the edge straight.
        let free = |face: usize| stairs(face) != Some(facing);
        if let Some(behind) = stairs(facing)
            && behind / 2 != facing / 2
            && free(opposite(behind))
        {
            return if behind == left { "outer_left" } else { "outer_right" };
        }
        if let Some(front) = stairs(opposite(facing))
            && front / 2 != facing / 2
            && free(front)
        {
            return if front == left { "inner_left" } else { "inner_right" };
        }
        "straight"
    }

    /// Distance of leaves to the nearest log, 7 = too far.
    pub fn leaf_distance(&self, tables: &Tables, pos: BlockPos) -> i32 {
        let near = |face| {
            let at = step(pos, face);
            let state = self.block(at);
            if tables.leaf_anchor.contains(self.data.block_of[usize::from(state)]) {
                return 0;
            }
            if !self.traits(tables, at).leaves {
                return 7;
            }
            self.data.prop(state, "distance").and_then(|d| d.parse().ok()).unwrap_or(7)
        };
        (0..6).map(near).min().map_or(7, |d| (d + 1).min(7))
    }
}
