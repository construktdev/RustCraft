//! What blocks hold on to: which of them need support, whether they find it, and how plants that
//! grow in strands adapt to their neighbors.

use rc_data::{Block, BlockSet, GameData, state_flags};
use rc_protocol::BlockPos;

use crate::blocks::{FACES, Pair, Placing, Tables, face_of, opposite, step};

const WATER: u8 = 1;
const UP: usize = 1;
/// Scaffolding this far from its base falls.
const OVERHANG: i32 = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Support {
    None,
    /// Ground from the set with this index
    On(u8),
    /// Closed top face below
    Floor,
    /// A rim below is enough, as for rails
    Rim,
    /// The center of the top face is enough, as for torches
    Center,
    /// Rim or center
    Plate,
    /// Any block below
    Below,
    /// Something solid below
    Solid,
    /// Attached to the side opposite `facing`
    Wall,
    /// Signs and banners on walls, less picky than the rest
    SolidWall,
    /// Buttons, levers: side by `face` and `facing`
    Face,
    /// Lanterns: standing or hanging
    Hanging,
    /// Closed bottom face above
    Ceiling,
    /// The center of the bottom face above
    CeilingCenter,
    /// Cocoa: a jungle log on the side of `facing`
    Log,
    Bell,
    /// Vines and lichen: every side for itself. Vines also hang from other vines.
    Cling {
        hangs: bool,
    },
    /// Strands of plants with a growing end
    Strand {
        up: bool,
        head: u16,
        body: u16,
    },
    /// Dripstone and the like, upright or hanging
    Spike,
    HangingMoss,
    MossCarpet,
    Propagule,
    BigDripleaf {
        stem: bool,
    },
    SmallDripleaf,
    Mushroom,
    Cactus,
    CactusFlower,
    Cane,
    /// Floats on water, or also on ice
    Afloat {
        ice: bool,
    },
    Seagrass,
    SeaPickle,
    ChorusPlant,
    ChorusFlower,
    Scaffolding,
    Snow,
    Wire,
    Fire,
}

/// Sets of blocks that others need as ground
#[derive(Default)]
pub struct Grounds {
    sets: Vec<BlockSet>,
    solid: BlockSet,
    jungle: BlockSet,
    vegetation: BlockSet,
    propagule: BlockSet,
    hanging_propagule: BlockSet,
    big_dripleaf: BlockSet,
    small_dripleaf: BlockSet,
    mushroom: BlockSet,
    cactus: BlockSet,
    cactus_flower: BlockSet,
    cane: BlockSet,
    ice: BlockSet,
    no_seagrass: BlockSet,
    no_kelp: BlockSet,
    chorus_plant: BlockSet,
    pub chorus_flower: BlockSet,
    snow: BlockSet,
    no_snow: BlockSet,
}

impl Grounds {
    pub fn new(data: &GameData) -> Self {
        let set = |name: &str| data.block_set(name);
        let with = |tag: &str, names: &[&str]| {
            let mut set = data.block_set(tag);
            names.iter().filter_map(|name| data.block_id(name)).for_each(|id| set.insert(id));
            set
        };
        Self {
            sets: Vec::new(),
            solid: with("blocks_fluid_flow", &["bamboo_sapling", "cobweb"]),
            jungle: set("supports_cocoa"),
            vegetation: set("supports_vegetation"),
            propagule: set("supports_mangrove_propagule"),
            hanging_propagule: set("supports_hanging_mangrove_propagule"),
            big_dripleaf: with("supports_big_dripleaf", &["big_dripleaf", "big_dripleaf_stem"]),
            small_dripleaf: set("supports_small_dripleaf"),
            mushroom: set("overrides_mushroom_light_requirement"),
            cactus: with("supports_cactus", &["cactus"]),
            cactus_flower: set("support_override_cactus_flower"),
            cane: set("supports_sugar_cane"),
            ice: with("supports_lily_pad", &["ice", "frosted_ice"]),
            no_seagrass: set("cannot_support_seagrass"),
            no_kelp: set("cannot_support_kelp"),
            chorus_plant: set("supports_chorus_plant"),
            chorus_flower: set("supports_chorus_flower"),
            snow: set("support_override_snow_layer"),
            no_snow: set("cannot_support_snow_layer"),
        }
    }

    fn on(&mut self, set: BlockSet) -> Support {
        self.sets.push(set);
        Support::On(self.sets.len() as u8 - 1)
    }

    /// What a type of block needs
    pub fn classify(&mut self, data: &GameData, block: &Block, id: u16, pair: Pair) -> Support {
        let name = block.short_name();
        let tagged = |tag: &str| data.block_set(tag).contains(id);
        let strand = |up: bool, head: &str| {
            let ids = data.block_id(head).zip(data.block_id(&format!("{head}_plant")));
            ids.map_or(Support::None, |(head, body)| Support::Strand { up, head, body })
        };
        match name {
            _ if pair == Pair::Door => Support::Floor,
            "cactus" => Support::Cactus,
            "cactus_flower" => Support::CactusFlower,
            "sugar_cane" => Support::Cane,
            "lily_pad" => Support::Afloat { ice: true },
            "frogspawn" => Support::Afloat { ice: false },
            "seagrass" | "tall_seagrass" => Support::Seagrass,
            "sea_pickle" => Support::SeaPickle,
            "kelp" | "kelp_plant" => strand(true, "kelp"),
            "twisting_vines" | "twisting_vines_plant" => strand(true, "twisting_vines"),
            "weeping_vines" | "weeping_vines_plant" => strand(false, "weeping_vines"),
            "cave_vines" | "cave_vines_plant" => strand(false, "cave_vines"),
            "vine" => Support::Cling { hangs: true },
            "glow_lichen" | "resin_clump" | "sculk_vein" => Support::Cling { hangs: false },
            "cocoa" => Support::Log,
            "bell" => Support::Bell,
            "pointed_dripstone" | "sulfur_spike" => Support::Spike,
            "hanging_roots" => Support::Ceiling,
            "spore_blossom" => Support::CeilingCenter,
            "pale_hanging_moss" => Support::HangingMoss,
            "pale_moss_carpet" => Support::MossCarpet,
            "mangrove_propagule" => Support::Propagule,
            "big_dripleaf" => Support::BigDripleaf { stem: false },
            "big_dripleaf_stem" => Support::BigDripleaf { stem: true },
            "small_dripleaf" => Support::SmallDripleaf,
            "brown_mushroom" | "red_mushroom" => Support::Mushroom,
            "chorus_plant" => Support::ChorusPlant,
            "chorus_flower" => Support::ChorusFlower,
            "scaffolding" => Support::Scaffolding,
            "snow" => Support::Snow,
            "redstone_wire" => Support::Wire,
            "fire" => Support::Fire,
            "soul_fire" => self.on(data.block_set("soul_fire_base_blocks")),
            "bamboo" | "bamboo_sapling" => self.on(data.block_set("supports_bamboo")),
            "flowering_azalea" => self.on(data.block_set("supports_azalea")),
            "dead_bush" | "short_dry_grass" | "tall_dry_grass" => self.on(data.block_set("supports_dry_vegetation")),
            "torchflower_crop" | "pitcher_crop" | "attached_melon_stem" | "attached_pumpkin_stem" => {
                self.on(data.block_set("supports_crops"))
            }
            "short_grass" | "fern" | "bush" | "firefly_bush" | "red_shrub" | "sweet_berry_bush" | "pink_petals"
            | "wildflowers" | "open_eyeblossom" | "closed_eyeblossom" => self.on(self.vegetation.clone()),
            "leaf_litter" => Support::Floor,
            "ladder" | "tripwire_hook" | "shelf_mushroom" => Support::Wall,
            "repeater" | "comparator" => Support::Rim,
            "cake" => Support::Solid,
            _ if name.ends_with("candle_cake") => Support::Solid,
            _ if name.ends_with("candle") => Support::Center,
            _ if name.ends_with("wall_torch") || name.ends_with("coral_wall_fan") => Support::Wall,
            _ if name.ends_with("amethyst_bud") || name == "amethyst_cluster" => Support::Wall,
            _ if name.ends_with("wall_hanging_sign") => Support::None,
            _ if name.ends_with("hanging_sign") => Support::CeilingCenter,
            _ if name.ends_with("wall_sign") || name.ends_with("wall_banner") => Support::SolidWall,
            _ if name.ends_with("_sign") || name.ends_with("_banner") => Support::Solid,
            _ if name == "torch" || name.ends_with("_torch") => Support::Center,
            _ if name.ends_with("_coral") || name.ends_with("_coral_fan") => Support::Floor,
            _ if name.ends_with("lantern") && block.has("hanging") => Support::Hanging,
            _ if block.has("face") && block.has("facing") && name != "grindstone" => Support::Face,
            _ if name == "moss_carpet" || tagged("wool_carpets") => Support::Below,
            _ if tagged("pressure_plates") => Support::Plate,
            _ if tagged("rails") => Support::Rim,
            _ => {
                let own = data.block_set(&format!("supports_{name}"));
                if !own.is_empty() {
                    self.on(own)
                } else if tagged("crops") {
                    self.on(data.block_set("supports_crops"))
                } else if pair == Pair::Plant || tagged("small_flowers") || tagged("saplings") {
                    self.on(self.vegetation.clone())
                } else {
                    Support::None
                }
            }
        }
    }
}

/// Does the shape of a block fill this face completely?
fn covers(shape: &[[f32; 6]], face: usize) -> bool {
    let axis = [1, 1, 2, 2, 0, 0][face];
    let (a, b) = [(1, 2), (0, 2), (0, 1)][axis];
    let near = |v: f32, edge: f32| (v - edge).abs() < 1e-4;
    let flush: Vec<&[f32; 6]> = shape
        .iter()
        .filter(|s| if face.is_multiple_of(2) { near(s[axis], 0.0) } else { near(s[axis + 3], 1.0) })
        .collect();
    let covered = |u: f32, v: f32| flush.iter().any(|s| s[a] <= u && u <= s[a + 3] && s[b] <= v && v <= s[b + 3]);
    !flush.is_empty() && (0..256).all(|i| covered(((i % 16) as f32 + 0.5) / 16.0, ((i / 16) as f32 + 0.5) / 16.0))
}

/// Directions sorted by how directly someone looks that way
pub fn gaze(yaw: f32, pitch: f32) -> [usize; 6] {
    let (yaw, pitch) = (yaw.to_radians(), pitch.to_radians());
    let [x, y, z] = [-yaw.sin() * pitch.cos(), -pitch.sin(), yaw.cos() * pitch.cos()];
    let along = [-y, y, -z, z, -x, x];
    let mut order = [0, 1, 2, 3, 4, 5];
    order.sort_by(|a, b| along[*b].total_cmp(&along[*a]));
    order
}

/// The surroundings of a block, reduced to what the rules need.
pub struct Scene<'a> {
    pub data: &'a GameData,
    pub tables: &'a Tables,
    pub block: &'a dyn Fn(BlockPos) -> u16,
    /// Brightness from 0 to 15
    pub light: &'a dyn Fn(BlockPos) -> u8,
}

impl Scene<'_> {
    fn at(&self, pos: BlockPos, face: usize) -> u16 {
        (self.block)(step(pos, face))
    }

    fn id(&self, state: u16) -> u16 {
        self.data.block_of[usize::from(state)]
    }

    fn air(&self, state: u16) -> bool {
        self.data.is_air(state)
    }

    fn same(&self, a: u16, b: u16) -> bool {
        self.id(a) == self.id(b)
    }

    fn is(&self, state: u16, name: &str) -> bool {
        self.data.block(state).short_name() == name
    }

    fn toward(&self, state: u16) -> usize {
        face_of(self.data.prop(state, "facing").unwrap_or("north"))
    }

    /// Is there still water in this state, whether by itself or as an addition?
    pub fn wet(&self, state: u16) -> bool {
        let data = self.data;
        let inherent = data.fluid[usize::from(state)] == WATER
            && (data.has(state, state_flags::FLUID_SOURCE) || !self.same(state, data.known.water));
        inherent || data.prop(state, "waterlogged") == Some("true")
    }

    /// Does the neighbor on this side turn a closed face towards the block?
    fn full(&self, pos: BlockPos, side: usize) -> bool {
        self.data.is_sturdy(self.at(pos, side), opposite(side))
    }

    /// Does what lies on this side burn?
    fn feeds(&self, pos: BlockPos, side: usize) -> bool {
        let beside = self.at(pos, side);
        self.tables.tinder(self.data, beside).catches > 0 && self.data.prop(beside, "waterlogged") != Some("true")
    }

    fn center(&self, pos: BlockPos, side: usize) -> bool {
        self.data.supports_center(self.at(pos, side), opposite(side))
    }

    fn grips(&self, pos: BlockPos, side: usize) -> bool {
        self.full(pos, side) || covers(self.data.collision(self.at(pos, side)), opposite(side))
    }

    /// Can vines or lichen hold on to this side?
    fn clings(&self, pos: BlockPos, state: u16, side: usize) -> bool {
        let hangs = matches!(self.tables.of(self.data, state).support, Support::Cling { hangs: true });
        let above = self.at(pos, UP);
        // Under a ceiling, the game looks at the upper face of the block that vines hang from.
        let grip = if hangs && side == UP {
            self.data.is_sturdy(above, UP) || covers(self.data.collision(above), UP)
        } else {
            self.grips(pos, side)
        };
        grip || hangs && side >= 2 && self.same(above, state) && self.data.prop(above, FACES[side]) == Some("true")
    }

    fn sides(&self, state: u16) -> impl Iterator<Item = usize> {
        (0..6).filter(move |side| self.data.prop(state, FACES[*side]) == Some("true"))
    }

    /// Vines and lichen without the sides that no longer hold. `None` if nothing is left.
    pub fn trimmed(&self, pos: BlockPos, state: u16) -> Option<u16> {
        let left = self.sides(state).filter(|side| !self.clings(pos, state, *side));
        let next = left.fold(state, |state, side| self.data.with(state, FACES[side], "false"));
        self.sides(next).next().map(|_| next)
    }

    /// The next side that vines or lichen can still take.
    pub fn cling(&self, pos: BlockPos, state: u16, order: impl Iterator<Item = usize>) -> Option<u16> {
        let free = |side: &usize| self.data.prop(state, FACES[*side]) == Some("false");
        let side = order.filter(free).find(|side| self.clings(pos, state, *side))?;
        Some(self.data.with(state, FACES[side], "true"))
    }

    /// Distance of scaffolding to its base
    fn overhang(&self, pos: BlockPos) -> i32 {
        let distance = |state: u16| {
            let known = self.is(state, "scaffolding").then(|| self.data.prop(state, "distance")).flatten();
            known.and_then(|v| v.parse::<i32>().ok())
        };
        let below = self.at(pos, 0);
        if distance(below).is_none() && self.full(pos, 0) {
            return 0;
        }
        let beside = (2..6).filter_map(|side| distance(self.at(pos, side))).map(|d| d + 1);
        beside.chain(distance(below)).min().unwrap_or(OVERHANG).min(OVERHANG)
    }

    /// Does this block find support at this position?
    pub fn supported(&self, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let grounds = &self.tables.grounds;
        let (below, above) = (self.at(pos, 0), self.at(pos, UP));
        let ground = self.id(below);
        let own = self.id(state);
        let traits = self.tables.of(data, state);
        let upper = data.prop(state, "half") == Some("upper");
        if traits.pair == Pair::Plant && upper {
            return ground == own && data.prop(below, "half") == Some("lower");
        }
        if traits.pair == Pair::Door && upper {
            return ground == own;
        }
        match traits.support {
            Support::None => true,
            Support::On(set) => grounds.sets[usize::from(set)].contains(ground),
            Support::Floor => self.full(pos, 0),
            Support::Rim => data.supports_rigid(below, UP),
            Support::Center => self.center(pos, 0),
            Support::Plate => data.supports_rigid(below, UP) || self.center(pos, 0),
            Support::Below => !self.air(below),
            Support::Solid => grounds.solid.contains(ground),
            Support::Wall => self.full(pos, opposite(self.toward(state))),
            Support::SolidWall => grounds.solid.contains(self.id(self.at(pos, opposite(self.toward(state))))),
            Support::Face => match data.prop(state, "face") {
                Some("floor") => self.full(pos, 0),
                Some("ceiling") => self.full(pos, UP),
                _ => self.full(pos, opposite(self.toward(state))),
            },
            Support::Hanging => self.center(pos, usize::from(data.prop(state, "hanging") == Some("true"))),
            Support::Ceiling => self.full(pos, UP),
            Support::CeilingCenter => self.center(pos, UP),
            Support::Log => grounds.jungle.contains(self.id(self.at(pos, self.toward(state)))),
            Support::Bell => match data.prop(state, "attachment") {
                Some("floor") => self.full(pos, 0),
                Some("ceiling") => self.center(pos, UP),
                _ => self.full(pos, self.toward(state)),
            },
            Support::Cling { hangs: true } => self.trimmed(pos, state).is_some(),
            Support::Cling { hangs: false } => self.trimmed(pos, state) == Some(state),
            Support::Strand { up, head, body } => {
                let root = usize::from(!up);
                let holder = self.id(self.at(pos, root));
                let barred = data.fluid[usize::from(state)] == WATER && grounds.no_kelp.contains(holder);
                holder == head || holder == body || self.full(pos, root) && !barred
            }
            Support::Spike => {
                let side = usize::from(data.prop(state, "vertical_direction") == Some("down"));
                let holder = self.at(pos, side);
                let direction = "vertical_direction";
                self.full(pos, side)
                    || self.same(holder, state) && data.prop(holder, direction) == data.prop(state, direction)
            }
            Support::HangingMoss => self.same(above, state) || self.grips(pos, UP),
            Support::MossCarpet => match data.prop(state, "bottom") {
                Some("true") => !self.air(below),
                _ => ground == own && data.prop(below, "bottom") == Some("true"),
            },
            Support::Propagule => match data.prop(state, "hanging") {
                Some("true") => grounds.hanging_propagule.contains(self.id(above)),
                _ => grounds.propagule.contains(ground),
            },
            Support::BigDripleaf { stem } => {
                let crowned = self.is(above, "big_dripleaf") || self.is(above, "big_dripleaf_stem");
                grounds.big_dripleaf.contains(ground) && (!stem || crowned)
            }
            Support::SmallDripleaf => {
                let wet = self.wet(state) || self.wet((self.block)(pos));
                grounds.small_dripleaf.contains(ground) || wet && grounds.vegetation.contains(ground)
            }
            Support::Mushroom => {
                grounds.mushroom.contains(ground)
                    || data.has(below, rc_data::state_flags::FULL_OPAQUE) && (self.light)(pos) < 13
            }
            Support::Cactus => {
                grounds.cactus.contains(ground)
                    && (2..6).all(|side| data.collision(self.at(pos, side)).is_empty())
                    && data.fluid[usize::from(above)] == 0
            }
            Support::CactusFlower => grounds.cactus_flower.contains(ground) || self.center(pos, 0),
            Support::Cane => {
                let shore = |side: usize| {
                    let beside = self.at(step(pos, 0), side);
                    data.fluid[usize::from(beside)] == WATER || self.wet(beside) || self.is(beside, "frosted_ice")
                };
                ground == own || grounds.cane.contains(ground) && (2..6).any(shore)
            }
            Support::Afloat { ice } => {
                let dry = data.fluid[usize::from((self.block)(pos))] == 0;
                dry && (self.wet(below) || ice && grounds.ice.contains(ground))
            }
            Support::Seagrass => self.full(pos, 0) && !grounds.no_seagrass.contains(ground),
            Support::SeaPickle => self.full(pos, 0) || data.collision(below).iter().any(|b| b[4] >= 1.0),
            Support::ChorusPlant => {
                let squeezed = !self.air(above) && !self.air(below);
                for side in 2..6 {
                    if self.same(self.at(pos, side), state) {
                        let root = self.at(step(pos, side), 0);
                        if squeezed {
                            return false;
                        }
                        if self.same(root, state) || grounds.chorus_plant.contains(self.id(root)) {
                            return true;
                        }
                    }
                }
                ground == own || grounds.chorus_plant.contains(ground)
            }
            Support::ChorusFlower => {
                if self.is(below, "chorus_plant") || grounds.chorus_flower.contains(ground) {
                    return true;
                }
                let stems = (2..6).filter(|side| self.is(self.at(pos, *side), "chorus_plant")).count();
                let free = (2..6).filter(|side| self.air(self.at(pos, *side))).count();
                self.air(below) && stems == 1 && free == 3
            }
            Support::Scaffolding => self.overhang(pos) < OVERHANG,
            Support::Snow => {
                let packed = self.is(below, "snow") && data.prop(below, "layers") == Some("8");
                !grounds.no_snow.contains(ground)
                    && (grounds.snow.contains(ground) || packed || covers(data.collision(below), UP))
            }
            Support::Wire => self.full(pos, 0) || self.is(below, "hopper"),
            Support::Fire => self.full(pos, 0) || (0..6).any(|side| self.feeds(pos, side)),
        }
    }

    /// Does a hanging sign find a holder to its left or right?
    pub fn bracketed(&self, pos: BlockPos, state: u16) -> bool {
        let across = if self.toward(state) < 4 { [4, 5] } else { [2, 3] };
        across.into_iter().any(|side| {
            let beside = self.at(pos, side);
            let sign = self.data.block(beside).short_name().ends_with("wall_hanging_sign");
            self.full(pos, side) || sign && self.toward(beside) / 2 == self.toward(state) / 2
        })
    }

    /// All ways to attach a block, the most obvious first. `state` is already oriented by the clicked face.
    pub fn attached(&self, pos: BlockPos, state: u16, face: usize, placing: &Placing) -> Vec<u16> {
        let data = self.data;
        let look = gaze(placing.yaw, placing.pitch);
        let order = || std::iter::once(opposite(face)).chain(look).filter(|side| *side >= 2);
        let name = data.block(state).short_name();
        match self.tables.of(data, state).support {
            // Crystals grow only from the clicked face.
            Support::Wall if data.with(state, "facing", "up") != data.with(state, "facing", "north") => vec![state],
            Support::Wall | Support::SolidWall => {
                order().map(|side| data.with(state, "facing", FACES[opposite(side)])).collect()
            }
            Support::Log => order().map(|side| data.with(state, "facing", FACES[side])).collect(),
            Support::Hanging => {
                let other = if data.prop(state, "hanging") == Some("true") { "false" } else { "true" };
                vec![state, data.with(state, "hanging", other)]
            }
            Support::Propagule => vec![data.with(state, "hanging", "false")],
            Support::Bell => {
                let ahead = look.into_iter().find(|side| *side >= 2).unwrap_or(2);
                let upright = |kind: &str| data.with(data.with(state, "attachment", kind), "facing", FACES[ahead]);
                let wall = || {
                    let side = opposite(face);
                    let kind = if self.full(pos, side) && self.full(pos, face) { "double_wall" } else { "single_wall" };
                    data.with(data.with(state, "attachment", kind), "facing", FACES[side])
                };
                match face {
                    0 => vec![upright("ceiling")],
                    1 => vec![upright("floor")],
                    _ => vec![wall(), upright("floor"), upright("ceiling")],
                }
            }
            Support::Spike => {
                let ways = if placing.pitch < 0.0 { ["down", "up"] } else { ["up", "down"] };
                // Two tips only grow together if one does not sneak.
                let state = data.with(state, "thickness", if placing.sneaking { "tip" } else { "tip_merge" });
                ways.map(|way| data.with(state, "vertical_direction", way)).to_vec()
            }
            Support::CeilingCenter if name.ends_with("hanging_sign") => {
                let chained = placing.sneaking || !self.full(pos, UP);
                let turn = data.prop(state, "rotation").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
                let turn = if chained { turn } else { (turn + 2) / 4 % 4 * 4 };
                let state = data.with(state, "rotation", &turn.to_string());
                vec![data.with(state, "attached", if chained { "true" } else { "false" })]
            }
            Support::None if name.ends_with("wall_hanging_sign") => {
                let sides = look.into_iter().filter(|side| *side >= 2 && (face < 2 || side / 2 != face / 2));
                let ways = sides.map(|side| data.with(state, "facing", FACES[opposite(side)]));
                ways.filter(|way| self.bracketed(pos, *way)).collect()
            }
            Support::On(_) if name == "bamboo" => {
                let below = self.at(pos, 0);
                if self.same(below, state) {
                    return vec![data.with(state, "age", data.prop(below, "age").unwrap_or("0"))];
                }
                let sprout = data.block_id("bamboo_sapling").filter(|id| *id != self.id(below));
                vec![sprout.map_or(state, |id| data.blocks[usize::from(id)].default_state)]
            }
            _ => vec![state],
        }
    }

    /// Adapts plants that consist of several blocks, dripstone and scaffolding to their neighbors.
    pub fn grown(&self, pos: BlockPos, state: u16) -> u16 {
        let data = self.data;
        let flag = |on: bool| if on { "true" } else { "false" };
        let turn_into = |id: u16| data.copy_props(state, data.blocks[usize::from(id)].default_state);
        match self.tables.of(data, state).support {
            Support::Strand { up, head, body } => {
                let next = self.id(self.at(pos, usize::from(up)));
                let wanted = if next == head || next == body { body } else { head };
                if self.id(state) == wanted { state } else { turn_into(wanted) }
            }
            Support::BigDripleaf { stem: false } => {
                let above = self.at(pos, UP);
                let covered = self.same(above, state) || self.is(above, "big_dripleaf_stem");
                data.block_id("big_dripleaf_stem").filter(|_| covered).map_or(state, turn_into)
            }
            // Without ground, flames lick at whatever burns around them.
            Support::Fire => {
                let floating = !self.full(pos, 0) && !self.feeds(pos, 0);
                (1..6).fold(state, |state, side| data.with(state, FACES[side], flag(floating && self.feeds(pos, side))))
            }
            Support::HangingMoss => data.with(state, "tip", flag(!self.same(self.at(pos, 0), state))),
            Support::Scaffolding => {
                let distance = self.overhang(pos);
                let bottom = distance > 0 && !self.same(self.at(pos, 0), state);
                data.with(data.with(state, "distance", &distance.to_string()), "bottom", flag(bottom))
            }
            Support::ChorusPlant => (0..6).fold(state, |state, side| {
                let beside = self.at(pos, side);
                let rooted = side == 0 && self.tables.grounds.chorus_plant.contains(self.id(beside));
                let linked = rooted || self.same(beside, state) || self.is(beside, "chorus_flower");
                data.with(state, FACES[side], flag(linked))
            }),
            Support::On(_) if self.is(state, "bamboo_sapling") && self.is(self.at(pos, UP), "bamboo") => {
                data.block_id("bamboo").map_or(state, turn_into)
            }
            Support::Spike => {
                let down = data.prop(state, "vertical_direction") == Some("down");
                let (ahead, behind) = (self.at(pos, usize::from(!down)), self.at(pos, usize::from(down)));
                let hangs = |other: u16| {
                    let direction = data.prop(other, "vertical_direction").filter(|_| self.same(other, state));
                    direction.map(|way| way == "down")
                };
                let thickness = |state: u16| data.prop(state, "thickness").unwrap_or("tip");
                let next = match hangs(ahead) {
                    None => "tip",
                    Some(other) if other != down => {
                        let merged = [ahead, state].into_iter().any(|s| thickness(s) == "tip_merge");
                        if merged { "tip_merge" } else { "tip" }
                    }
                    Some(_) if thickness(ahead).starts_with("tip") => "frustum",
                    Some(_) if hangs(behind) == Some(down) => "middle",
                    Some(_) => "base",
                };
                data.with(state, "thickness", next)
            }
            _ => state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: BlockPos = BlockPos { x: 0, y: 64, z: 0 };

    fn game() -> Option<(&'static GameData, Tables)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        if !path.exists() {
            return None;
        }
        let data = rc_data::init(&path).unwrap();
        Some((data, Tables::new(data)))
    }

    /// Does `block` hold here if only these neighbors exist?
    fn holds(data: &GameData, tables: &Tables, block: &str, around: &[(usize, &str)], light: u8) -> bool {
        let state = data.parse_state(block).unwrap();
        let near: Vec<(BlockPos, u16)> =
            around.iter().map(|(side, name)| (step(HERE, *side), data.parse_state(name).unwrap())).collect();
        let look = |pos: BlockPos| near.iter().find(|(at, _)| *at == pos).map_or(0, |(_, state)| *state);
        Scene { data, tables, block: &look, light: &|_| light }.supported(HERE, state)
    }

    #[test]
    fn nothing_that_needs_support_floats() {
        let Some((data, tables)) = game() else { return };
        let loose = [
            "cocoa",
            "vine[north=true]",
            "bell",
            "bamboo",
            "scaffolding",
            "pointed_dripstone",
            "amethyst_cluster",
            "oak_hanging_sign",
            "tube_coral",
            "hanging_roots",
            "spore_blossom",
            "glow_lichen[down=true]",
            "candle",
            "tripwire_hook",
            "chorus_plant",
            "crimson_roots",
            "weeping_vines",
            "twisting_vines",
            "cave_vines",
            "sea_pickle",
            "frogspawn",
            "pale_hanging_moss",
            "cactus_flower",
            "wither_rose",
            "torch",
            "candle_cake",
        ];
        for block in loose {
            assert!(!holds(data, &tables, block, &[], 15), "{block} floats");
        }
    }

    #[test]
    fn everything_holds_where_it_belongs() {
        let Some((data, tables)) = game() else { return };
        let fits = |block: &str, side: usize, other: &str| holds(data, &tables, block, &[(side, other)], 15);
        assert!(fits("cocoa[facing=west]", 4, "jungle_log") && !fits("cocoa[facing=west]", 4, "oak_log"));
        assert!(!fits("cocoa[facing=west]", 5, "jungle_log") && !fits("cocoa", 0, "grass_block"));
        assert!(fits("vine[east=true]", 5, "stone") && !fits("vine[east=true]", 4, "stone"));
        assert!(fits("vine[east=true]", 1, "vine[east=true]") && !fits("vine[east=true]", 1, "vine[west=true]"));
        assert!(fits("torch", 0, "oak_fence") && !fits("torch", 0, "oak_leaves"));
        assert!(fits("bell[attachment=ceiling]", 1, "stone") && !fits("bell[attachment=ceiling]", 0, "stone"));
        assert!(fits("pointed_dripstone[vertical_direction=down]", 1, "pointed_dripstone[vertical_direction=down]"));
        assert!(
            fits("scaffolding", 4, "scaffolding[distance=5]") && !fits("scaffolding", 4, "scaffolding[distance=6]")
        );
        assert!(fits("lily_pad", 0, "water") && !fits("lily_pad", 0, "water[level=3]"));
        assert!(holds(data, &tables, "red_mushroom", &[(0, "stone")], 7));
        assert!(!fits("red_mushroom", 0, "stone") && fits("red_mushroom", 0, "mycelium"));
    }

    #[test]
    fn strands_know_their_end() {
        let Some((data, tables)) = game() else { return };
        let grown = |block: &str, side: usize, other: &str| {
            let other = data.parse_state(other).unwrap();
            let look = |pos: BlockPos| if pos == step(HERE, side) { other } else { 0 };
            let scene = Scene { data, tables: &tables, block: &look, light: &|_| 15 };
            scene.grown(HERE, data.parse_state(block).unwrap())
        };
        let named = |state: u16| data.block(state).short_name();
        assert_eq!(named(grown("kelp", 1, "kelp")), "kelp_plant");
        assert_eq!(named(grown("cave_vines_plant", 1, "stone")), "cave_vines");
        assert_eq!(named(grown("bamboo_sapling", 1, "bamboo")), "bamboo");
        let spike = grown("pointed_dripstone", 1, "pointed_dripstone");
        assert_eq!(data.prop(spike, "thickness"), Some("frustum"));
        assert_eq!(data.prop(grown("scaffolding", 0, "stone"), "distance"), Some("0"));
    }
}
