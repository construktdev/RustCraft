//! Worauf Bloecke angewiesen sind und wie sie sich ihren Nachbarn anpassen.

use rc_data::{BlockSet, GameData, state_flags};
use rc_protocol::BlockPos;

use super::cells::{Bounds, Cells};
use super::region::Region;
use super::tables::covered;

pub const DOWN: usize = 0;
pub const UP: usize = 1;
pub const NORTH: usize = 2;
pub const SOUTH: usize = 3;
pub const WEST: usize = 4;
pub const EAST: usize = 5;

/// Waagerechte Seiten im Uhrzeigersinn
pub const HORIZONTAL: [usize; 4] = [NORTH, EAST, SOUTH, WEST];
pub const ALL: [usize; 6] = [DOWN, UP, NORTH, SOUTH, WEST, EAST];
pub const FACES: [&str; 6] = ["down", "up", "north", "south", "west", "east"];

pub const fn opposite(face: usize) -> usize {
    face ^ 1
}

/// Naechste waagerechte Seite im Uhrzeigersinn.
pub const fn clockwise(face: usize) -> usize {
    match face {
        NORTH => EAST,
        EAST => SOUTH,
        SOUTH => WEST,
        _ => NORTH,
    }
}

pub const fn counterclockwise(face: usize) -> usize {
    opposite(clockwise(face))
}

/// 0 senkrecht, 1 Nord-Sued, 2 West-Ost
pub const fn axis(face: usize) -> usize {
    face / 2
}

pub const AXES: [&str; 3] = ["y", "z", "x"];

pub fn face_of(name: &str) -> Option<usize> {
    FACES.iter().position(|f| *f == name)
}

/// Was ein Block braucht, um stehen zu bleiben.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    Nothing,
    /// Einen Boden aus der Menge
    Soil,
    /// Unten den Boden, oben die untere Haelfte
    Halves,
    SmallDripleaf,
    Seagrass,
    TallSeagrass,
    /// Ganze Flaeche, Mitte oder Rand der Oberseite darunter
    Floor,
    Center,
    Rigid,
    Plate,
    /// Festes oder ueberhaupt etwas darunter
    Solid,
    Ground,
    /// Ganze Flaeche oder etwas Festes dahinter
    Wall,
    SolidWall,
    Ceiling,
    CeilingCenter,
    Blossom,
    /// Je nach Ausrichtung Boden, Decke oder Wand
    Mount,
    Lantern,
    Bell,
    Door,
    Wire,
    Cocoa,
    Cactus,
    CactusFlower,
    Cane,
    /// Ruhendes Wasser darunter
    Afloat,
    Mushroom,
    SeaPickle,
    Propagule,
    Snow,
    MossCarpet,
    Moss,
    Grown,
    Dripleaf,
    DripleafStem,
    Faces,
    Vine,
    Spike,
}

/// Von welcher Seite aus ein haltloser Block verschwindet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Never,
    Any,
    Below,
    Above,
    /// Gegenueber der Blickrichtung oder in ihr
    Back,
    Front,
    Mount,
}

/// Woran sich ein Block anpasst.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    None,
    Halves,
    Door,
    Bed,
    Fence,
    Pane,
    Wall,
    Gate,
    Stairs,
    Snowy,
    Mushroom,
    Faces,
    Vine,
    MossCarpet,
    Moss,
    Head,
    Body,
    Spike,
    Chest,
    Wire,
    Tripwire,
    Campfire,
    Sulfur,
    Bell,
    Powder,
    Shoot,
    Bamboo,
    Dripleaf,
    Stem,
}

#[derive(Clone, Copy, Debug)]
struct Rule {
    need: Need,
    side: Side,
    link: Link,
    /// Faellt oder zerbricht erst mit Verzoegerung
    delayed: bool,
    /// Menge des noetigen Bodens
    soil: u16,
    /// Zweite Blockart derselben Pflanze
    partner: u16,
    /// Waechst nach oben statt nach unten
    upward: bool,
}

/// Regeln je Block und die Mengen, auf die sie sich beziehen.
pub struct Shapes {
    rules: Vec<Rule>,
    soils: Vec<BlockSet>,
    /// Je Block: im fertigen Chunk erneut betrachten, hier oder darueber
    revisits: Vec<Option<i32>>,
    block_of: Vec<u16>,
    fences: BlockSet,
    wooden: BlockSet,
    walls: BlockSet,
    panes: BlockSet,
    /// Nichts schliesst sich ihnen nur wegen einer vollen Seite an.
    loners: BlockSet,
    posts: BlockSet,
    snow: BlockSet,
    spikes: BlockSet,
    copper_chests: BlockSet,
    unstable: BlockSet,
    mushroom_grounds: BlockSet,
    no_seagrass: BlockSet,
    no_kelp: BlockSet,
    no_snow: BlockSet,
    always_snow: BlockSet,
    cane_waters: BlockSet,
    propagule_ceiling: BlockSet,
    continuous: BlockSet,
    periodic: BlockSet,
}

const VEGETATION: &str = "supports_vegetation";

/// Regel zu einer Bauart, dazu der Tag des noetigen Bodens.
fn rule_of(kind: &str, name: &str) -> (Need, Side, Link, String) {
    let plain = |need, side| (need, side, Link::None, String::new());
    let linked = |link| (Need::Nothing, Side::Never, link, String::new());
    let soil = |tag: &str| (Need::Soil, Side::Any, Link::None, tag.to_owned());
    match kind {
        "SaplingBlock"
        | "FlowerBlock"
        | "EyeblossomBlock"
        | "TallGrassBlock"
        | "BushBlock"
        | "FireflyBushBlock"
        | "SweetBerryBushBlock"
        | "FlowerBedBlock" => soil(VEGETATION),
        "AzaleaBlock" => soil("supports_azalea"),
        "WitherRoseBlock" => soil("supports_wither_rose"),
        "DryVegetationBlock" | "ShortDryGrassBlock" | "TallDryGrassBlock" => soil("supports_dry_vegetation"),
        "CropBlock" | "CarrotBlock" | "PotatoBlock" | "BeetrootBlock" | "TorchflowerCropBlock" => {
            soil("supports_crops")
        }
        "NetherWartBlock" | "NetherSproutsBlock" | "NetherFungusBlock" | "NetherRootsBlock" | "StemBlock" => {
            soil(&format!("supports_{name}"))
        }
        "AttachedStemBlock" => {
            let tag = format!("supports_{}", name.trim_start_matches("attached_"));
            (Need::Soil, Side::Any, Link::Stem, tag)
        }
        "DoublePlantBlock" | "TallFlowerBlock" => (Need::Halves, Side::Any, Link::Halves, VEGETATION.to_owned()),
        "PitcherCropBlock" => (Need::Halves, Side::Any, Link::None, "supports_crops".to_owned()),
        "SmallDripleafBlock" => (Need::SmallDripleaf, Side::Any, Link::Halves, "supports_small_dripleaf".to_owned()),
        "TallSeagrassBlock" => (Need::TallSeagrass, Side::Any, Link::Halves, String::new()),
        "SeagrassBlock" => plain(Need::Seagrass, Side::Any),
        "LeafLitterBlock" => plain(Need::Floor, Side::Any),
        "LilyPadBlock" => (Need::Afloat, Side::Any, Link::None, "supports_lily_pad".to_owned()),
        "FrogspawnBlock" => (Need::Afloat, Side::Any, Link::None, "supports_frogspawn".to_owned()),
        "MushroomBlock" => plain(Need::Mushroom, Side::Any),
        "CactusFlowerBlock" => (Need::CactusFlower, Side::Any, Link::None, "support_override_cactus_flower".to_owned()),
        "SeaPickleBlock" => plain(Need::SeaPickle, Side::Any),
        "MangrovePropaguleBlock" => (Need::Propagule, Side::Any, Link::None, "supports_mangrove_propagule".to_owned()),
        "BambooSaplingBlock" => (Need::Soil, Side::Any, Link::Shoot, "supports_bamboo".to_owned()),
        "BambooStalkBlock" => (Need::Soil, Side::Never, Link::Bamboo, "supports_bamboo".to_owned()),
        "CactusBlock" => (Need::Cactus, Side::Never, Link::None, "supports_cactus".to_owned()),
        "SugarCaneBlock" => (Need::Cane, Side::Never, Link::None, "supports_sugar_cane".to_owned()),
        "SnowLayerBlock" => plain(Need::Snow, Side::Any),
        "CarpetBlock" | "WoolCarpetBlock" => plain(Need::Ground, Side::Any),
        "MossyCarpetBlock" => (Need::MossCarpet, Side::Any, Link::MossCarpet, String::new()),
        "BaseCoralPlantBlock" | "CoralPlantBlock" | "BaseCoralFanBlock" | "CoralFanBlock" => {
            plain(Need::Floor, Side::Below)
        }
        "BaseCoralWallFanBlock"
        | "CoralWallFanBlock"
        | "AmethystClusterBlock"
        | "LadderBlock"
        | "WallTorchBlock"
        | "RedstoneWallTorchBlock"
        | "ShelfMushroomBlock"
        | "TripWireHookBlock" => plain(Need::Wall, Side::Back),
        "WallBannerBlock" | "WallSignBlock" => plain(Need::SolidWall, Side::Back),
        "BannerBlock" | "StandingSignBlock" | "CakeBlock" | "CandleCakeBlock" => plain(Need::Solid, Side::Below),
        "TorchBlock" | "RedstoneTorchBlock" => plain(Need::Center, Side::Below),
        "CandleBlock" => plain(Need::Center, Side::Never),
        "PressurePlateBlock" | "WeightedPressurePlateBlock" => plain(Need::Plate, Side::Below),
        "RailBlock" | "PoweredRailBlock" | "DetectorRailBlock" => plain(Need::Rigid, Side::Never),
        "ComparatorBlock" | "RepeaterBlock" => plain(Need::Rigid, Side::Below),
        "RedstoneWireBlock" => (Need::Wire, Side::Below, Link::Wire, String::new()),
        "TripWireBlock" => linked(Link::Tripwire),
        "CocoaBlock" => (Need::Cocoa, Side::Front, Link::None, "supports_cocoa".to_owned()),
        "HangingRootsBlock" => plain(Need::Ceiling, Side::Above),
        "SporeBlossomBlock" => plain(Need::Blossom, Side::Above),
        "CeilingHangingSignBlock" => plain(Need::CeilingCenter, Side::Above),
        "ButtonBlock" | "LeverBlock" => plain(Need::Mount, Side::Mount),
        "LanternBlock" | "WeatheringLanternBlock" => plain(Need::Lantern, Side::Mount),
        "BellBlock" => (Need::Bell, Side::Never, Link::Bell, String::new()),
        "DoorBlock" | "WeatheringCopperDoorBlock" => (Need::Door, Side::Never, Link::Door, String::new()),
        "BedBlock" | "StrawBedBlock" => linked(Link::Bed),
        "BigDripleafBlock" => (Need::Dripleaf, Side::Below, Link::Dripleaf, "supports_big_dripleaf".to_owned()),
        "BigDripleafStemBlock" => (Need::DripleafStem, Side::Never, Link::None, "supports_big_dripleaf".to_owned()),
        "CaveVinesBlock" | "KelpBlock" | "TwistingVinesBlock" | "WeepingVinesBlock" => {
            (Need::Grown, Side::Never, Link::Head, String::new())
        }
        "CaveVinesPlantBlock" | "KelpPlantBlock" | "TwistingVinesPlantBlock" | "WeepingVinesPlantBlock" => {
            (Need::Grown, Side::Never, Link::Body, String::new())
        }
        "HangingMossBlock" => (Need::Moss, Side::Never, Link::Moss, String::new()),
        "MultifaceBlock" | "GlowLichenBlock" | "SculkVeinBlock" => {
            (Need::Faces, Side::Never, Link::Faces, String::new())
        }
        "VineBlock" => (Need::Vine, Side::Never, Link::Vine, String::new()),
        "PointedDripstoneBlock" | "SulfurSpikeBlock" => (Need::Spike, Side::Never, Link::Spike, String::new()),
        "FenceBlock" => linked(Link::Fence),
        "IronBarsBlock" | "StainedGlassPaneBlock" | "WeatheringCopperBarsBlock" => linked(Link::Pane),
        "WallBlock" => linked(Link::Wall),
        "FenceGateBlock" => linked(Link::Gate),
        "StairBlock" | "WeatheringCopperStairBlock" => linked(Link::Stairs),
        "SnowyBlock" | "GrassBlock" | "MyceliumBlock" => linked(Link::Snowy),
        "HugeMushroomBlock" => linked(Link::Mushroom),
        "ChestBlock" | "TrappedChestBlock" | "CopperChestBlock" | "WeatheringCopperChestBlock" => linked(Link::Chest),
        "CampfireBlock" => linked(Link::Campfire),
        "PotentSulfurBlock" => linked(Link::Sulfur),
        "ConcretePowderBlock" => linked(Link::Powder),
        _ => plain(Need::Nothing, Side::Never),
    }
}

impl Shapes {
    pub fn new(data: &GameData) -> Self {
        let mut names: Vec<String> = vec![String::new()];
        let block = |name: &str| data.block_id(name).unwrap_or(u16::MAX);
        let rules = data
            .blocks
            .iter()
            .map(|b| {
                let name = b.short_name();
                let (need, side, link, soil) = rule_of(&b.kind, name);
                let soil = names.iter().position(|n| *n == soil).unwrap_or_else(|| {
                    names.push(soil);
                    names.len() - 1
                });
                let partner = match link {
                    Link::Head => block(&format!("{name}_plant")),
                    Link::Body => block(name.trim_end_matches("_plant")),
                    Link::Powder => block(name.trim_end_matches("_powder")),
                    Link::Stem => block(name.trim_start_matches("attached_")),
                    _ => u16::MAX,
                };
                let falls = matches!(
                    &*b.kind,
                    "SandBlock"
                        | "ColoredFallingBlock"
                        | "ConcretePowderBlock"
                        | "AnvilBlock"
                        | "DragonEggBlock"
                        | "BrushableBlock"
                );
                let breaks = side == Side::Never
                    && matches!(
                        need,
                        Need::Soil
                            | Need::Cactus
                            | Need::Cane
                            | Need::Grown
                            | Need::Moss
                            | Need::DripleafStem
                            | Need::Spike
                    );
                Rule {
                    need,
                    side,
                    link,
                    delayed: falls || breaks,
                    soil: soil as u16,
                    partner,
                    upward: matches!(name, "kelp" | "kelp_plant" | "twisting_vines" | "twisting_vines_plant"),
                }
            })
            .collect();
        let kinds = |wanted: &dyn Fn(&str) -> bool| {
            let mut set = BlockSet::default();
            (0..).zip(&data.blocks).filter(|(_, b)| wanted(&b.kind)).for_each(|(id, _)| set.insert(id));
            set
        };
        let mut loners = kinds(&|kind| kind.ends_with("LeavesBlock") || kind == "ShulkerBoxBlock");
        for name in ["barrier", "carved_pumpkin", "jack_o_lantern", "melon", "pumpkin"] {
            loners.insert(block(name));
        }
        Self {
            rules,
            soils: names.iter().map(|name| data.block_set(name)).collect(),
            revisits: data
                .blocks
                .iter()
                .map(|b| match b.short_name() {
                    "brown_mushroom" | "red_mushroom" => Some(0),
                    "soul_sand" | "magma_block" => Some(1),
                    _ => None,
                })
                .collect(),
            block_of: data.block_of.clone(),
            fences: data.block_set("fences"),
            wooden: data.block_set("wooden_fences"),
            walls: data.block_set("walls"),
            panes: kinds(&|k| matches!(k, "IronBarsBlock" | "StainedGlassPaneBlock" | "WeatheringCopperBarsBlock")),
            loners,
            posts: data.block_set("wall_post_override"),
            snow: data.block_set("snow"),
            spikes: data.block_set("speleothems"),
            copper_chests: data.block_set("copper_chests"),
            unstable: data.block_set("unstable_bottom_center"),
            mushroom_grounds: data.block_set("overrides_mushroom_light_requirement"),
            no_seagrass: data.block_set("cannot_support_seagrass"),
            no_kelp: data.block_set("cannot_support_kelp"),
            no_snow: data.block_set("cannot_support_snow_layer"),
            always_snow: data.block_set("support_override_snow_layer"),
            cane_waters: data.block_set("supports_sugar_cane_adjacently"),
            propagule_ceiling: data.block_set("supports_hanging_mangrove_propagule"),
            continuous: data.block_set("causes_continuous_geyser_eruptions"),
            periodic: data.block_set("causes_periodic_geyser_eruptions"),
        }
    }

    /// Soll der Block im fertigen Chunk noch einmal betrachtet werden, er selbst oder der darueber?
    #[inline]
    pub fn revisits(&self, state: u16) -> Option<i32> {
        self.revisits[usize::from(self.block_of[usize::from(state)])]
    }

    #[inline]
    fn rule(&self, state: u16) -> Rule {
        self.rules[usize::from(self.block_of[usize::from(state)])]
    }
}

impl Region<'_> {
    fn block(&self, state: u16) -> u16 {
        self.tables.data.block_of[usize::from(state)]
    }

    pub fn same(&self, a: u16, b: u16) -> bool {
        self.block(a) == self.block(b)
    }

    fn facing(&self, state: u16) -> usize {
        self.tables.data.prop(state, "facing").and_then(face_of).unwrap_or(NORTH)
    }

    fn is_set(&self, state: u16, name: &str) -> bool {
        self.tables.data.prop(state, name) == Some("true")
    }

    fn put(&self, state: u16, name: &str, value: bool) -> u16 {
        self.tables.data.with(state, name, if value { "true" } else { "false" })
    }

    /// Traegt die Mitte dieser Seite etwas Haengendes oder Stehendes?
    fn holds_center(&self, p: BlockPos, face: usize) -> bool {
        let state = self.get(p);
        !(face == DOWN && self.tables.shapes.unstable.contains(self.block(state)))
            && self.tables.data.supports_center(state, face)
    }

    /// Richtung, in der ein angebrachter Block haengt.
    fn mount(&self, state: u16) -> usize {
        let data = self.tables.data;
        if let Some(hanging) = data.prop(state, "hanging") {
            return if hanging == "true" { UP } else { DOWN };
        }
        match data.prop(state, "face").or_else(|| data.prop(state, "attachment")) {
            Some("floor") => DOWN,
            Some("ceiling") => UP,
            Some("wall") => opposite(self.facing(state)),
            _ => self.facing(state),
        }
    }

    fn is_spike(&self, state: u16, tip: usize) -> bool {
        self.tables.shapes.spikes.contains(self.block(state))
            && self.tables.data.prop(state, "vertical_direction") == Some(FACES[tip])
    }

    /// Kann der Block hier stehen?
    pub fn survives(&self, state: u16, p: BlockPos) -> bool {
        let (data, shapes) = (self.tables.data, &self.tables.shapes);
        let rule = shapes.rule(state);
        let below = p.step(DOWN);
        let on_soil = || shapes.soils[usize::from(rule.soil)].contains(self.block(self.get(below)));
        let solid = |p| self.has(p, state_flags::SOLID);
        let upper = || data.prop(state, "half") == Some("upper");
        let on_lower_half = || {
            let other = self.get(below);
            self.same(other, state) && data.prop(other, "half") == Some("lower")
        };
        let no_fluid = || data.fluid[usize::from(self.get(p))] == 0;
        match rule.need {
            Need::Nothing => true,
            Need::Soil => on_soil(),
            Need::Halves => {
                if upper() {
                    on_lower_half()
                } else {
                    on_soil()
                }
            }
            Need::SmallDripleaf => {
                if upper() {
                    return on_lower_half();
                }
                let ground = self.block(self.get(below));
                on_soil() || self.is_water_source(p) && self.tables.vegetation_grounds.contains(ground)
            }
            Need::Seagrass | Need::TallSeagrass => {
                if rule.need == Need::TallSeagrass && upper() {
                    return on_lower_half();
                }
                let ground = self.get(below);
                data.is_sturdy(ground, UP)
                    && !shapes.no_seagrass.contains(self.block(ground))
                    && (rule.need == Need::Seagrass || self.is_full_water(p))
            }
            Need::Floor => self.is_sturdy(below, UP),
            Need::Center => self.holds_center(below, UP),
            Need::Rigid => data.supports_rigid(self.get(below), UP),
            Need::Plate => data.supports_rigid(self.get(below), UP) || self.holds_center(below, UP),
            Need::Solid => solid(below),
            Need::Ground => !self.is_air(below),
            Need::Wall => {
                let facing = self.facing(state);
                self.is_sturdy(p.step(opposite(facing)), facing)
            }
            Need::SolidWall => solid(p.step(opposite(self.facing(state)))),
            Need::Ceiling => self.is_sturdy(p.step(UP), DOWN),
            Need::CeilingCenter => data.supports_center(self.get(p.step(UP)), DOWN),
            Need::Blossom => self.holds_center(p.step(UP), DOWN) && !self.is_water(p),
            Need::Mount => {
                let side = self.mount(state);
                self.is_sturdy(p.step(side), opposite(side))
            }
            Need::Lantern => {
                let side = self.mount(state);
                self.holds_center(p.step(side), opposite(side))
            }
            Need::Bell => {
                let side = self.mount(state);
                let held = p.step(side);
                if side == UP { self.holds_center(held, DOWN) } else { self.is_sturdy(held, opposite(side)) }
            }
            Need::Door => {
                if upper() {
                    self.same(self.get(below), state)
                } else {
                    self.is_sturdy(below, UP)
                }
            }
            Need::Wire => self.carries_wire(self.get(below)),
            Need::Cocoa => {
                let trunk = self.get(p.step(self.facing(state)));
                shapes.soils[usize::from(rule.soil)].contains(self.block(trunk))
            }
            Need::Cactus => {
                let crowded = HORIZONTAL.iter().any(|side| {
                    let near = p.step(*side);
                    solid(near) || data.fluid[usize::from(self.get(near))] == 2
                });
                !crowded
                    && (self.same(self.get(below), state) || on_soil())
                    && !self.tables.is_liquid(self.get(p.step(UP)))
            }
            Need::CactusFlower => on_soil() || data.supports_center(self.get(below), UP),
            Need::Cane => {
                let wet = |side: &usize| {
                    let near = self.get(below.step(*side));
                    data.fluid[usize::from(near)] == 1 || shapes.cane_waters.contains(self.block(near))
                };
                self.same(self.get(below), state) || on_soil() && HORIZONTAL.iter().any(wet)
            }
            Need::Afloat => (self.is_water_source(below) || on_soil()) && no_fluid(),
            // Beim Erzeugen gilt ueberall volles Tageslicht, das vertragen Pilze nur auf wenigen Boeden.
            Need::Mushroom => shapes.mushroom_grounds.contains(self.block(self.get(below))),
            Need::SeaPickle => {
                let ground = self.get(below);
                data.is_sturdy(ground, UP) || data.collision(ground).iter().any(|b| b[4] >= 1.0)
            }
            Need::Propagule => {
                if self.is_set(state, "hanging") {
                    shapes.propagule_ceiling.contains(self.block(self.get(p.step(UP))))
                } else {
                    on_soil()
                }
            }
            Need::Snow => {
                let ground = self.get(below);
                let block = self.block(ground);
                !shapes.no_snow.contains(block)
                    && (shapes.always_snow.contains(block)
                        || self.tables.full_face(ground, UP)
                        || self.same(ground, state) && data.prop(ground, "layers") == Some("8"))
            }
            Need::MossCarpet => {
                let ground = self.get(below);
                if self.is_set(state, "bottom") {
                    !data.is_air(ground)
                } else {
                    self.same(ground, state) && self.is_set(ground, "bottom")
                }
            }
            Need::Moss => {
                let above = self.get(p.step(UP));
                self.tables.attaches(above, DOWN) || self.same(above, state)
            }
            Need::Grown => {
                let (grows, root) = if rule.upward { (UP, below) } else { (DOWN, p.step(UP)) };
                let root = self.get(root);
                let refused = shapes.no_kelp.contains(self.block(root));
                !(refused && data.block(state).short_name().starts_with("kelp"))
                    && (self.is_grown(root, state) || data.is_sturdy(root, grows))
            }
            Need::Dripleaf => {
                let ground = self.get(below);
                self.same(ground, state) || self.block(ground) == self.tables.dripleaf[1] || on_soil()
            }
            Need::DripleafStem => {
                let above = self.get(p.step(UP));
                (self.same(self.get(below), state) || on_soil())
                    && (self.same(above, state) || self.block(above) == self.tables.dripleaf[0])
            }
            Need::Faces => {
                let held = |face: &usize| !self.tables.has_face(state, *face) || self.attaches(p, *face);
                self.has_faces(state) && ALL.iter().all(held)
            }
            Need::Vine => self.has_faces(self.held_vine(state, p)),
            Need::Spike => {
                let tip = if data.prop(state, "vertical_direction") == Some("up") { UP } else { DOWN };
                let root = p.step(opposite(tip));
                let behind = self.get(root);
                data.is_sturdy(behind, tip) || self.is_spike(behind, tip) && self.same(behind, state)
            }
        }
    }

    /// Liegt hier ein ganzer Block Wasser, gleich ob Quelle oder fallend?
    fn is_full_water(&self, p: BlockPos) -> bool {
        let state = usize::from(self.get(p));
        self.tables.data.fluid[state] == 1 && self.tables.data.fluid_level[state] == 8
    }

    /// Kopf oder Stiel derselben Rankpflanze?
    fn is_grown(&self, state: u16, plant: u16) -> bool {
        let block = self.block(state);
        block == self.block(plant) || block == self.tables.shapes.rule(plant).partner
    }

    /// Koennen sich Flechten und Ranken an den Nachbarn dieser Seite heften?
    pub fn attaches(&self, p: BlockPos, face: usize) -> bool {
        self.tables.attaches(self.get(p.step(face)), opposite(face))
    }

    fn has_faces(&self, state: u16) -> bool {
        self.tables.faces(state) != 0
    }

    /// Kann eine Ranke an dieser Seite haengen?
    pub fn vine_holds(&self, state: u16, p: BlockPos, face: usize) -> bool {
        if face == DOWN {
            return false;
        }
        if self.attaches(p, face) {
            return true;
        }
        let above = self.get(p.step(UP));
        face != UP && self.same(above, state) && self.tables.has_face(above, face)
    }

    /// Die Ranke ohne die Seiten, die keinen Halt mehr haben.
    fn held_vine(&self, mut state: u16, p: BlockPos) -> u16 {
        if self.is_set(state, "up") {
            // Das Spiel prueft hier die Oberseite des Blocks darueber.
            state = self.put(state, "up", self.tables.attaches(self.get(p.step(UP)), UP));
        }
        for face in HORIZONTAL {
            if self.tables.has_face(state, face) {
                state = self.put(state, FACES[face], self.vine_holds(state, p, face));
            }
        }
        state
    }

    fn wall_side(&self, state: u16, face: usize) -> &str {
        self.tables.data.prop(state, FACES[face]).unwrap_or("none")
    }

    /// Moosteppich mit den Seiten, die an dieser Stelle moeglich sind.
    pub fn draped(&self, mut state: u16, p: BlockPos, create: bool) -> u16 {
        let data = self.tables.data;
        let bottom = self.is_set(state, "bottom");
        let (above, below) = (self.get(p.step(UP)), self.get(p.step(DOWN)));
        for face in HORIZONTAL {
            let mut side = match self.attaches(p, face) {
                true if create || bottom => "low",
                true => data.prop(state, FACES[face]).unwrap_or("none"),
                false => "none",
            };
            if side == "low" {
                if self.same(above, state) && self.wall_side(above, face) != "none" && !self.is_set(above, "bottom") {
                    side = "tall";
                }
                if !bottom && self.same(below, state) && self.wall_side(below, face) == "none" {
                    side = "none";
                }
            }
            state = data.with(state, FACES[face], side);
        }
        state
    }

    pub fn is_draped(&self, state: u16) -> bool {
        self.is_set(state, "bottom") || HORIZONTAL.iter().any(|face| self.wall_side(state, *face) != "none")
    }

    /// Schliesst sich ein Zauntor in dieser Richtung an?
    fn is_gate(&self, state: u16, face: usize) -> bool {
        self.tables.shapes.rule(state).link == Link::Gate && axis(self.facing(state)) == axis(clockwise(face))
    }

    /// Verbindet sich ein Zaun, eine Scheibe oder eine Mauer mit dem Nachbarn an der Seite `face`?
    fn connects(&self, link: Link, own: u16, neighbour: u16, face: usize) -> bool {
        let shapes = &self.tables.shapes;
        let block = self.block(neighbour);
        let firm = self.tables.data.is_sturdy(neighbour, opposite(face)) && !shapes.loners.contains(block);
        firm || match link {
            Link::Fence => {
                let wooden = |block| shapes.wooden.contains(block);
                shapes.fences.contains(block) && wooden(block) == wooden(self.block(own))
                    || self.is_gate(neighbour, face)
            }
            Link::Pane => shapes.panes.contains(block) || shapes.walls.contains(block),
            _ => shapes.walls.contains(block) || shapes.panes.contains(block) || self.is_gate(neighbour, face),
        }
    }

    /// Mauer mit den angegebenen Anschluessen. Was darueber liegt, bestimmt Hoehe und Pfosten.
    fn wall(&self, state: u16, above: u16, sides: [bool; 4]) -> u16 {
        const SIDES: [[f32; 4]; 4] = [
            [0.4375, 0.0, 0.5625, 0.5625],
            [0.4375, 0.4375, 1.0, 0.5625],
            [0.4375, 0.4375, 0.5625, 1.0],
            [0.0, 0.4375, 0.5625, 0.5625],
        ];
        const POST: [f32; 4] = [0.4375, 0.4375, 0.5625, 0.5625];
        let data = self.tables.data;
        let resting: Vec<[f32; 4]> = data
            .collision(above)
            .iter()
            .filter(|b| b[1] <= 0.0 && b[4] > 0.0)
            .map(|b| [b[0], b[2], b[3], b[5]])
            .collect();
        let covers = |area| covered(&resting, area);
        let height = |i: usize| match sides[i] {
            false => "none",
            true if covers(SIDES[i]) => "tall",
            true => "low",
        };
        let heights: [&str; 4] = std::array::from_fn(height);
        let state =
            heights.iter().zip(HORIZONTAL).fold(state, |state, (height, face)| data.with(state, FACES[face], height));
        let shapes = &self.tables.shapes;
        let [north, east, south, west] = heights.map(|h| h != "none");
        let both_tall = |a: usize, b: usize| heights[a] == "tall" && heights[b] == "tall";
        let post = if shapes.rule(above).link == Link::Wall && self.is_set(above, "up") {
            true
        } else if !(north || east || south || west) || north != south || west != east {
            true
        } else if both_tall(0, 2) || both_tall(1, 3) {
            false
        } else {
            shapes.posts.contains(self.block(above)) || covers(POST)
        };
        self.put(state, "up", post)
    }

    fn stair_shape(&self, state: u16, p: BlockPos) -> &'static str {
        let data = self.tables.data;
        let facing = self.facing(state);
        let half = data.prop(state, "half");
        let stairs = |side: usize| {
            let other = self.get(p.step(side));
            (self.tables.shapes.rule(other).link == Link::Stairs && data.prop(other, "half") == half)
                .then(|| self.facing(other))
        };
        // Eine gleich ausgerichtete Treppe nebenan laesst keine Ecke zu.
        let free = |side: usize| stairs(side) != Some(facing);
        let turned = |other: usize| axis(other) != axis(facing);
        if let Some(other) = stairs(facing).filter(|o| turned(*o) && free(opposite(*o))) {
            return if other == counterclockwise(facing) { "outer_left" } else { "outer_right" };
        }
        if let Some(other) = stairs(opposite(facing)).filter(|o| turned(*o) && free(*o)) {
            return if other == counterclockwise(facing) { "inner_left" } else { "inner_right" };
        }
        "straight"
    }

    /// Staerke eines Tropfsteins aus seinen Nachbarn.
    fn spike_shape(&self, state: u16, p: BlockPos) -> &'static str {
        let data = self.tables.data;
        let tip = if data.prop(state, "vertical_direction") == Some("up") { UP } else { DOWN };
        let front = self.get(p.step(tip));
        let shape = |state| data.prop(state, "thickness").unwrap_or("tip");
        if self.is_spike(front, opposite(tip)) && self.same(front, state) {
            return if shape(state) == "tip_merge" || shape(front) == "tip_merge" { "tip_merge" } else { "tip" };
        }
        if !self.is_spike(front, tip) {
            return "tip";
        }
        if shape(front).starts_with("tip") {
            return "frustum";
        }
        if self.is_spike(self.get(p.step(opposite(tip))), tip) { "middle" } else { "base" }
    }

    fn carries_wire(&self, state: u16) -> bool {
        self.tables.data.is_sturdy(state, UP) || self.tables.is(state, self.tables.blocks.hopper)
    }

    /// Zieht dieser Block eine Redstone-Leitung an? Ohne Seite zaehlen nur Leitungen selbst.
    fn draws_wire(&self, state: u16, face: Option<usize>) -> bool {
        let data = self.tables.data;
        match &*data.block(state).kind {
            "RedstoneWireBlock" => true,
            "RepeaterBlock" => face.is_some_and(|face| axis(self.facing(state)) == axis(face)),
            "ObserverBlock" => face == Some(self.facing(state)),
            _ => face.is_some() && data.has(state, state_flags::SIGNAL),
        }
    }

    fn wire_side(&self, p: BlockPos, face: usize) -> &'static str {
        let data = self.tables.data;
        let side = p.step(face);
        let near = self.get(side);
        let climbs = !self.has(p.step(UP), state_flags::CONDUCTOR);
        let holds = data.block(near).kind.ends_with("TrapDoorBlock") || self.carries_wire(near);
        if climbs && holds && self.draws_wire(self.get(side.step(UP)), None) {
            return if data.is_sturdy(near, opposite(face)) { "up" } else { "side" };
        }
        let below = || !data.has(near, state_flags::CONDUCTOR) && self.draws_wire(self.get(side.step(DOWN)), None);
        if self.draws_wire(near, Some(face)) || below() { "side" } else { "none" }
    }

    /// Leitung mit allen fehlenden Anschluessen. `old` entscheidet, ob ein Punkt ein Punkt bleibt.
    fn wired(&self, old: u16, p: BlockPos) -> u16 {
        let data = self.tables.data;
        let sides = HORIZONTAL.map(|face| self.wire_side(p, face));
        let dot = HORIZONTAL.iter().all(|face| self.wall_side(old, *face) == "none");
        let mut on = sides.map(|s| s != "none");
        let mut state = sides.iter().zip(HORIZONTAL).fold(old, |s, (side, face)| data.with(s, FACES[face], side));
        if dot && on == [false; 4] {
            return state;
        }
        let [north, east, south, west] = on;
        let (no_length, no_width) = (!north && !south, !east && !west);
        on = [!north && no_width, !east && no_length, !south && no_width, !west && no_length];
        for (missing, face) in on.iter().zip(HORIZONTAL) {
            if *missing {
                state = data.with(state, FACES[face], "side");
            }
        }
        state
    }

    /// Passt einen Block an den Nachbarn an der Seite `face` an.
    pub fn adapt(&mut self, state: u16, p: BlockPos, face: usize, neighbour: u16) -> u16 {
        let data = self.tables.data;
        let rule = self.tables.shapes.rule(state);
        let air = self.tables.blocks.air;
        if data.fluid[usize::from(state)] != 0 {
            let sources = [state, neighbour].map(|s| data.has(s, state_flags::FLUID_SOURCE));
            if sources != [false; 2] || !self.tables.is_liquid(state) {
                self.flow(p);
            }
        }
        if rule.delayed && !(rule.need != Need::Nothing && self.survives(state, p)) {
            self.wake(p);
        }
        let from_side = match rule.side {
            Side::Never => false,
            Side::Any => true,
            Side::Below => face == DOWN,
            Side::Above => face == UP,
            Side::Back => face == opposite(self.facing(state)),
            Side::Front => face == self.facing(state),
            Side::Mount => face == self.mount(state),
        };
        if from_side && !self.survives(state, p) {
            return air;
        }
        let level = face >= NORTH;
        let same = self.same(neighbour, state);
        match rule.link {
            Link::None => state,
            Link::Halves => {
                let upper = data.prop(state, "half") == Some("upper");
                let towards = if upper { DOWN } else { UP };
                let paired = same && data.prop(neighbour, "half") != data.prop(state, "half");
                if face == towards && !paired { air } else { state }
            }
            Link::Door => {
                let half = data.prop(state, "half").unwrap_or("lower");
                let towards = if half == "upper" { DOWN } else { UP };
                if face == towards {
                    let paired = data.block(neighbour).kind.ends_with("DoorBlock")
                        && !data.block(neighbour).kind.ends_with("TrapDoorBlock")
                        && data.prop(neighbour, "half") != Some(half);
                    if paired { data.with(neighbour, "half", half) } else { air }
                } else if half == "lower" && face == DOWN && !self.survives(state, p) {
                    air
                } else {
                    state
                }
            }
            Link::Bed => {
                let part = data.prop(state, "part");
                let facing = self.facing(state);
                if face != if part == Some("foot") { facing } else { opposite(facing) } {
                    state
                } else if same && data.prop(neighbour, "part") != part {
                    self.put(state, "occupied", self.is_set(neighbour, "occupied"))
                } else {
                    air
                }
            }
            Link::Fence | Link::Pane if level => {
                self.put(state, FACES[face], self.connects(rule.link, state, neighbour, face))
            }
            Link::Wall if face != DOWN => {
                let sides = HORIZONTAL.map(|side| match side == face {
                    true => self.connects(Link::Wall, state, neighbour, face),
                    false => self.wall_side(state, side) != "none",
                });
                self.wall(state, self.get(p.step(UP)), sides)
            }
            Link::Gate if axis(clockwise(self.facing(state))) == axis(face) => {
                let is_wall = |state| self.tables.shapes.walls.contains(self.block(state));
                let inside = is_wall(neighbour) || is_wall(self.get(p.step(opposite(face))));
                self.put(state, "in_wall", inside)
            }
            Link::Stairs if level => data.with(state, "shape", self.stair_shape(state, p)),
            Link::Snowy if face == UP => {
                self.put(state, "snowy", self.tables.shapes.snow.contains(self.block(neighbour)))
            }
            Link::Mushroom if same => self.put(state, FACES[face], false),
            Link::Faces => {
                let kept = match self.tables.has_face(state, face) && !self.tables.attaches(neighbour, opposite(face)) {
                    true => self.put(state, FACES[face], false),
                    false => state,
                };
                if self.has_faces(kept) { kept } else { air }
            }
            Link::Vine if face != DOWN => {
                let kept = self.held_vine(state, p);
                if self.has_faces(kept) { kept } else { air }
            }
            Link::MossCarpet => {
                let kept = self.draped(state, p, false);
                if self.is_draped(kept) { kept } else { air }
            }
            Link::Moss => {
                let tip = !self.same(self.get(p.step(DOWN)), state);
                self.put(state, "tip", tip)
            }
            Link::Head | Link::Body => self.grown(state, p, face, neighbour, rule),
            Link::Spike if !level => {
                let tip = if data.prop(state, "vertical_direction") == Some("up") { UP } else { DOWN };
                if face == opposite(tip) && !self.survives(state, p) {
                    return state;
                }
                data.with(state, "thickness", self.spike_shape(state, p))
            }
            Link::Chest => {
                let copper = |state| self.tables.shapes.copper_chests.contains(self.block(state));
                let joins = same || copper(state) && copper(neighbour);
                let kind = |state| data.prop(state, "type").unwrap_or("single");
                let towards = |state| match kind(state) {
                    "left" => clockwise(self.facing(state)),
                    _ => counterclockwise(self.facing(state)),
                };
                if joins && level {
                    let fits = kind(state) == "single"
                        && kind(neighbour) != "single"
                        && self.facing(state) == self.facing(neighbour)
                        && towards(neighbour) == opposite(face);
                    let other = if kind(neighbour) == "left" { "right" } else { "left" };
                    if fits { data.with(state, "type", other) } else { state }
                } else if towards(state) == face {
                    data.with(state, "type", "single")
                } else {
                    state
                }
            }
            Link::Wire if face == UP => self.wired(state, p),
            Link::Wire if level => {
                let side = self.wire_side(p, face);
                let on = |state, face| self.wall_side(state, face) != "none";
                let cross = HORIZONTAL.iter().all(|face| on(state, *face));
                if (side != "none") == on(state, face) && !cross {
                    data.with(state, FACES[face], side)
                } else {
                    let open = HORIZONTAL.iter().fold(state, |s, face| data.with(s, FACES[*face], "side"));
                    self.wired(data.with(open, FACES[face], side), p)
                }
            }
            Link::Tripwire if level => {
                let hook = &*data.block(neighbour).kind == "TripWireHookBlock";
                let joins = if hook { self.facing(neighbour) == opposite(face) } else { same };
                self.put(state, FACES[face], joins)
            }
            Link::Campfire if face == DOWN => {
                self.put(state, "signal_fire", self.tables.is(neighbour, self.tables.blocks.hay_block))
            }
            Link::Sulfur => self.fumes(state, p),
            Link::Bell => self.hung_bell(state, p, face, neighbour),
            Link::Powder => {
                let wet = ALL[1..].iter().any(|face| {
                    let near = self.get(p.step(*face));
                    data.fluid[usize::from(near)] == 1 && !data.is_sturdy(near, opposite(*face))
                });
                if wet { data.blocks[usize::from(rule.partner)].default_state } else { state }
            }
            Link::Shoot if face == UP && self.tables.is(neighbour, self.tables.blocks.bamboo) => {
                self.tables.blocks.bamboo
            }
            Link::Bamboo if face == UP && same => {
                if data.prop(neighbour, "age") > data.prop(state, "age") {
                    data.with(state, "age", "1")
                } else {
                    state
                }
            }
            Link::Dripleaf if face == UP && same => {
                data.copy_props(state, data.blocks[usize::from(self.tables.dripleaf[1])].default_state)
            }
            Link::Stem if face == self.facing(state) => {
                let fruit = data.block(state).short_name().trim_start_matches("attached_").trim_end_matches("_stem");
                if data.block(neighbour).short_name() == fruit {
                    state
                } else {
                    data.with(data.blocks[usize::from(rule.partner)].default_state, "age", "7")
                }
            }
            _ => state,
        }
    }

    /// Rankpflanzen bestehen aus einem Kopf und beliebig vielen Stielen.
    fn grown(&mut self, state: u16, p: BlockPos, face: usize, neighbour: u16, rule: Rule) -> u16 {
        let data = self.tables.data;
        let grows = if rule.upward { UP } else { DOWN };
        let partner = data.copy_props(state, data.blocks[usize::from(rule.partner)].default_state);
        if rule.link == Link::Body {
            if face != grows || self.is_grown(neighbour, state) {
                return state;
            }
            let age = self.random.below(25);
            return data.with(partner, "age", &age.to_string());
        }
        let covered = match face == opposite(grows) {
            true => self.survives(state, p) && self.is_grown(self.get(p.step(grows)), state),
            false => face == grows && self.is_grown(neighbour, state),
        };
        if covered { partner } else { state }
    }

    /// Schwefel raucht je nachdem, was darueber und darunter liegt.
    fn fumes(&self, state: u16, p: BlockPos) -> u16 {
        let data = self.tables.data;
        let shapes = &self.tables.shapes;
        let below = self.get(p.step(DOWN));
        let steady = data.fluid[usize::from(below)] == 0 || data.has(below, state_flags::FLUID_SOURCE);
        let mode = if !self.is_water_source(p.step(UP)) {
            "dry"
        } else if steady && shapes.continuous.contains(self.block(below)) {
            "continuous"
        } else if steady && shapes.periodic.contains(self.block(below)) {
            if data.prop(state, "potent_sulfur_state") == Some("erupting") { "erupting" } else { "dormant" }
        } else {
            "wet"
        };
        data.with(state, "potent_sulfur_state", mode)
    }

    fn hung_bell(&self, state: u16, p: BlockPos, face: usize, neighbour: u16) -> u16 {
        let data = self.tables.data;
        let attachment = data.prop(state, "attachment").unwrap_or("floor");
        let side = self.mount(state);
        if side == face && attachment != "double_wall" && !self.survives(state, p) {
            return self.tables.blocks.air;
        }
        if axis(face) != axis(self.facing(state)) {
            return state;
        }
        if attachment == "double_wall" && !data.is_sturdy(neighbour, face) {
            return data.with(data.with(state, "attachment", "single_wall"), "facing", FACES[opposite(face)]);
        }
        if attachment == "single_wall" && opposite(side) == face && data.is_sturdy(neighbour, self.facing(state)) {
            return data.with(state, "attachment", "double_wall");
        }
        state
    }

    /// Passt einen Block der Reihe nach an alle Nachbarn an.
    pub fn settle(&mut self, state: u16, p: BlockPos) -> u16 {
        [WEST, EAST, NORTH, SOUTH, DOWN, UP]
            .into_iter()
            .fold(state, |state, face| self.adapt(state, p, face, self.get(p.step(face))))
    }

    /// Gleicht die Raender einer frisch gesetzten Gruppe mit ihrer Umgebung ab.
    pub fn settle_edges(&mut self, bounds: Bounds, filled: &Filled) {
        // Je Durchgang: aeussere, mittlere und innere Achse, dann die beiden Seiten der inneren.
        const PASSES: [([usize; 3], [usize; 2]); 3] =
            [([0, 1, 2], [NORTH, SOUTH]), ([2, 0, 1], [DOWN, UP]), ([1, 2, 0], [WEST, EAST])];
        let size = bounds.size();
        for (axes, faces) in PASSES {
            let [outer, middle, inner] = axes.map(|a| size[a]);
            for a in 0..outer {
                for b in 0..middle {
                    let at = |c: i32| {
                        let mut offset = [0; 3];
                        [offset[axes[0]], offset[axes[1]], offset[axes[2]]] = [a, b, c];
                        bounds.min.offset(offset[0], offset[1], offset[2])
                    };
                    let mut last = false;
                    for c in 0..=inner {
                        let full = c < inner && filled.contains(at(c));
                        if full && !last {
                            self.settle_face(at(c), faces[0]);
                        } else if last && !full {
                            self.settle_face(at(c - 1), faces[1]);
                        }
                        last = full;
                    }
                }
            }
        }
    }

    fn settle_face(&mut self, p: BlockPos, face: usize) {
        let other = p.step(face);
        let (state, neighbour) = (self.get(p), self.get(other));
        let new = self.adapt(state, p, face, neighbour);
        if new != state {
            self.set(p, new);
        }
        let changed = self.adapt(neighbour, other, opposite(face), new);
        if changed != neighbour {
            self.set(other, changed);
        }
    }
}

/// Belegte Felder eines Quaders.
pub struct Filled {
    bounds: Bounds,
    bits: Vec<u64>,
}

impl Filled {
    pub fn new(bounds: Bounds) -> Self {
        let cells: i32 = bounds.size().iter().product();
        Self { bounds, bits: vec![0; cells as usize / 64 + 1] }
    }

    fn index(&self, p: BlockPos) -> usize {
        let [dx, dy, _] = self.bounds.size();
        let min = self.bounds.min;
        ((p.x - min.x) + dx * ((p.y - min.y) + dy * (p.z - min.z))) as usize
    }

    pub fn insert(&mut self, p: BlockPos) {
        let index = self.index(p);
        self.bits[index / 64] |= 1 << (index % 64);
    }

    pub fn contains(&self, p: BlockPos) -> bool {
        let index = self.index(p);
        self.bits[index / 64] >> (index % 64) & 1 != 0
    }

    pub fn of(bounds: Bounds, cells: &Cells) -> Self {
        let mut filled = Self::new(bounds);
        cells.iter().for_each(|p| filled.insert(p));
        filled
    }
}
