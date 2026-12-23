//! Behavior of the block types: how they are placed, what supports them and what they connect to.
//! The classification follows from properties and tags of the game data, so new blocks of the same
//! class work without further effort.

use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::BlockPos;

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
fn clockwise(face: usize) -> usize {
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
pub enum Support {
    None,
    /// Ground from a certain set
    Soil(Soil),
    /// Closed top face below
    Floor,
    /// Any block below
    Below,
    /// Attached to the side opposite `facing`
    Wall,
    /// Buttons, levers: side by `face` and `facing`
    Face,
    /// Lanterns: standing or hanging
    Hanging,
    Cactus,
    Cane,
    LilyPad,
    Seagrass,
    Kelp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Soil {
    Vegetation,
    Crops,
    Dry,
    NetherWart,
    Mushroom,
    Azalea,
    BigDripleaf,
    SmallDripleaf,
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
    Sign,
    Cake,
    Candle,
    Composter,
    Bell,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Growth {
    None,
    /// Age up to the maximum
    Crop,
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
    vegetation: BlockSet,
    crops: BlockSet,
    dry: BlockSet,
    azalea: BlockSet,
    big_dripleaf: BlockSet,
    small_dripleaf: BlockSet,
    cactus: BlockSet,
    cane: BlockSet,
    leaf_anchor: BlockSet,
    gates: BlockSet,
    pub farmland_from: BlockSet,
    pub path_from: BlockSet,
    pub logs: BlockSet,
    /// What an axe turns a block into
    pub cuts: Vec<Option<(u16, Cut)>>,
    /// Waxed form of a block
    pub waxed: Vec<Option<u16>>,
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
        let [azalea, big_dripleaf, small_dripleaf] =
            ["supports_azalea", "supports_big_dripleaf", "supports_small_dripleaf"].map(set);
        let sets = [
            "supports_vegetation",
            "supports_crops",
            "supports_dry_vegetation",
            "supports_cactus",
            "supports_sugar_cane",
            "prevents_nearby_leaf_decay",
            "fence_gates",
        ]
        .map(set);
        let [vegetation, crops, dry, cactus, cane, leaf_anchor, gates] = sets;
        let traits = classify(data);
        let cuts = data.blocks.iter().map(|b| {
            let (name, cut) = cut(b.short_name());
            Some((data.block_id(&name)?, cut))
        });
        let waxed = data.blocks.iter().map(|b| data.block_id(&format!("waxed_{}", b.short_name())));
        Self {
            traits,
            vegetation,
            crops,
            dry,
            azalea,
            big_dripleaf,
            small_dripleaf,
            cactus,
            cane,
            leaf_anchor,
            gates,
            farmland_from: set("turns_into_farmland"),
            path_from: set("turns_into_dirt_path"),
            logs: set("logs"),
            cuts: cuts.collect(),
            waxed: waxed.collect(),
        }
    }

    #[inline]
    pub fn of(&self, data: &GameData, state: u16) -> &Traits {
        &self.traits[usize::from(data.block_of[usize::from(state)])]
    }
}

fn classify(data: &GameData) -> Vec<Traits> {
    let set = |name: &str| data.block_set(name);
    let (leaves, washed, climbable) = (set("leaves"), set("washed_away_by_fluids"), set("climbable"));
    let (small_flowers, saplings, crops) = (set("small_flowers"), set("saplings"), set("crops"));
    let (carpets, plates, rails) = (set("wool_carpets"), set("pressure_plates"), set("rails"));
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
            let support = match name {
                _ if pair == Pair::Door => Support::Floor,
                "cactus" => Support::Cactus,
                "sugar_cane" => Support::Cane,
                "lily_pad" => Support::LilyPad,
                "seagrass" => Support::Seagrass,
                "kelp" | "kelp_plant" => Support::Kelp,
                "nether_wart" => Support::Soil(Soil::NetherWart),
                "dead_bush" | "short_dry_grass" | "tall_dry_grass" => Support::Soil(Soil::Dry),
                "brown_mushroom" | "red_mushroom" => Support::Soil(Soil::Mushroom),
                "melon_stem"
                | "pumpkin_stem"
                | "attached_melon_stem"
                | "attached_pumpkin_stem"
                | "torchflower_crop"
                | "pitcher_crop" => Support::Soil(Soil::Crops),
                "short_grass" | "fern" | "sweet_berry_bush" | "pink_petals" | "wildflowers" | "bush"
                | "firefly_bush" => Support::Soil(Soil::Vegetation),
                "azalea" | "flowering_azalea" => Support::Soil(Soil::Azalea),
                "big_dripleaf" | "big_dripleaf_stem" => Support::Soil(Soil::BigDripleaf),
                "small_dripleaf" => Support::Soil(Soil::SmallDripleaf),
                "leaf_litter" => Support::Floor,
                "tall_seagrass" => Support::Seagrass,
                _ if crops.contains(id) => Support::Soil(Soil::Crops),
                _ if pair == Pair::Plant => Support::Soil(Soil::Vegetation),
                _ if small_flowers.contains(id) || saplings.contains(id) => Support::Soil(Soil::Vegetation),
                "ladder" => Support::Wall,
                _ if name.ends_with("wall_torch")
                    || name.ends_with("wall_sign")
                    || name.ends_with("wall_banner")
                    || name.ends_with("coral_wall_fan") =>
                {
                    if name.ends_with("hanging_sign") {
                        Support::None
                    } else {
                        Support::Wall
                    }
                }
                "torch" | "soul_torch" | "redstone_torch" | "copper_torch" | "redstone_wire" | "repeater"
                | "comparator" | "snow" => Support::Floor,
                _ if name.ends_with("lantern") && block.has("hanging") => Support::Hanging,
                _ if block.has("face") && block.has("facing") && name != "grindstone" => Support::Face,
                _ if carpets.contains(id) || name == "moss_carpet" => Support::Below,
                _ if plates.contains(id) || rails.contains(id) => Support::Floor,
                _ if (name.ends_with("_sign") || name.ends_with("_banner")) && !name.ends_with("hanging_sign") => {
                    Support::Below
                }
                "cake" => Support::Below,
                _ => Support::None,
            };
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
                _ if rc_world::chunk::is_furnace(name) => Usage::Furnace,
                _ if rc_world::chunk::container_size(name).is_some() => Usage::Container,
                _ if pair == Pair::Bed => Usage::Bed,
                _ if name.ends_with("_sign") => Usage::Sign,
                _ if block.has("candles") => Usage::Candle,
                _ => Usage::None,
            };
            let growth = match name {
                "wheat" | "carrots" | "potatoes" | "beetroots" | "nether_wart" | "sweet_berry_bush" => Growth::Crop,
                "cactus" | "sugar_cane" => Growth::Tall { max: 3 },
                "grass_block" | "mycelium" => Growth::Spreading,
                "farmland" => Growth::Farmland,
                "ice" => Growth::Ice,
                "snow" => Growth::SnowLayer,
                _ if saplings.contains(id) => Growth::Sapling,
                _ if leaves.contains(id) => Growth::Leaves,
                _ => Growth::None,
            };
            let falls = matches!(name, "sand" | "red_sand" | "gravel" | "suspicious_sand" | "suspicious_gravel")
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

    /// Does the block at `pos` hold something attached from outside to its face `face`?
    fn holds(&self, tables: &Tables, pos: BlockPos, face: usize) -> bool {
        let state = self.block(pos);
        self.data.is_sturdy(state, face) && !tables.of(self.data, state).leaves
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
        if !data.has(old, state_flags::REPLACEABLE | state_flags::AIR) {
            return None;
        }

        let wall_state = wall_block.map(|b| data.blocks[usize::from(b)].default_state);
        let base = data.blocks[usize::from(block)].default_state;
        // Torches and signs: the wall form on walls, otherwise standing.
        let candidates = match wall_state {
            Some(wall) if face >= 2 => [Some(wall), Some(base)],
            Some(_) if face == 0 => [None, None],
            _ => [Some(base), None],
        };
        for base in candidates.into_iter().flatten() {
            let mut state = self.orient(tables, base, pos, face, placing);
            if tables.of(data, state).waterloggable {
                let wet = data.fluid[usize::from(old)] == 1 && data.has(old, state_flags::FLUID_SOURCE);
                state = data.with(state, "waterlogged", if wet { "true" } else { "false" });
            }
            state = data.with(state, "persistent", "true");
            let mut parts = vec![(pos, state)];
            match tables.of(data, state).pair {
                Pair::None => {}
                Pair::Door | Pair::Plant => {
                    let above = pos.offset(0, 1, 0);
                    if !data.has(self.get(above)?, state_flags::REPLACEABLE | state_flags::AIR) {
                        continue;
                    }
                    parts.push((above, data.with(state, "half", "upper")));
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

    /// Does this block find support at this position?
    pub fn supported(&self, tables: &Tables, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let below = pos.offset(0, -1, 0);
        let ground = self.block_id_at(below);
        let own = data.block_of[usize::from(state)];
        let traits = tables.of(data, state);
        if traits.pair == Pair::Plant && data.prop(state, "half") == Some("upper") {
            return ground == own && data.prop(self.block(below), "half") == Some("lower");
        }
        if traits.pair == Pair::Door && data.prop(state, "half") == Some("upper") {
            return ground == own;
        }
        match traits.support {
            Support::None => true,
            Support::Soil(soil) => match soil {
                Soil::Vegetation => tables.vegetation.contains(ground),
                Soil::Crops => tables.crops.contains(ground),
                Soil::Dry => tables.dry.contains(ground),
                Soil::NetherWart => data.blocks[usize::from(ground)].short_name() == "soul_sand",
                Soil::Azalea => tables.azalea.contains(ground),
                Soil::BigDripleaf => {
                    let name = data.blocks[usize::from(ground)].short_name();
                    tables.big_dripleaf.contains(ground) || name == "big_dripleaf" || name == "big_dripleaf_stem"
                }
                Soil::SmallDripleaf => {
                    let wet = self.waterlogged(state) || data.fluid[usize::from(self.block(pos))] == 1;
                    tables.small_dripleaf.contains(ground) || wet && tables.vegetation.contains(ground)
                }
                Soil::Mushroom => data.is_full_cube(self.block(below)),
            },
            Support::Floor => self.holds(tables, below, 1),
            Support::Below => {
                let block = self.block(below);
                !data.is_air(block) && data.fluid[usize::from(block)] == 0 || !data.collision(block).is_empty()
            }
            Support::Wall => {
                let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
                self.holds(tables, step(pos, opposite(facing)), facing)
            }
            Support::Face => {
                let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
                match data.prop(state, "face") {
                    Some("floor") => self.holds(tables, below, 1),
                    Some("ceiling") => self.holds(tables, pos.offset(0, 1, 0), 0),
                    _ => self.holds(tables, step(pos, opposite(facing)), facing),
                }
            }
            Support::Hanging => match data.prop(state, "hanging") {
                Some("true") => {
                    let above = self.block(pos.offset(0, 1, 0));
                    !data.collision(above).is_empty() && !tables.of(data, above).leaves
                }
                _ => {
                    let under = self.block(below);
                    data.is_sturdy(under, 1)
                        || matches!(tables.of(data, under).connect, Connect::Fence { .. } | Connect::Wall)
                }
            },
            Support::Cactus => {
                (ground == own || tables.cactus.contains(ground))
                    && (2..6).all(|side| data.collision(self.block(step(pos, side))).is_empty())
            }
            Support::Cane => {
                ground == own
                    || tables.cane.contains(ground)
                        && (2..6).any(|side| {
                            let beside = self.block(step(below, side));
                            data.fluid[usize::from(beside)] == 1
                                || self.waterlogged(beside)
                                || data.block(beside).short_name() == "frosted_ice"
                        })
            }
            Support::LilyPad => {
                let under = self.block(below);
                data.fluid[usize::from(under)] == 1 && data.has(under, state_flags::FLUID_SOURCE)
                    || data.block(under).short_name() == "ice"
            }
            Support::Seagrass => self.holds(tables, below, 1),
            Support::Kelp => {
                let name = data.blocks[usize::from(ground)].short_name();
                self.holds(tables, below, 1) || name == "kelp_plant" || name == "kelp"
            }
        }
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
                state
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
