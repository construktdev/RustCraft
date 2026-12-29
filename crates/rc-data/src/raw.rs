//! Serialized form of the game data as stored by `rustcraft setup`.
//!
//! It contains only technical information (names, IDs, numeric values) that a compatible server has
//! to know. The file is created on the operator's machine from their own installation and does not
//! belong in the repository.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

/// Increase on every incompatible change to these structures.
pub const FORMAT: u32 = 13;

#[derive(Serialize, Deserialize, Default)]
pub struct RawData {
    pub format: u32,
    pub version: String,
    pub protocol: i32,
    pub data_version: i32,
    /// `play/clientbound` -> packet name -> ID
    pub packets: BTreeMap<String, BTreeMap<String, i32>>,
    /// Built-in registries, entries sorted by ID.
    pub registries: BTreeMap<String, Vec<String>>,
    /// Registries the client receives when connecting.
    pub synced: Vec<(String, Vec<String>)>,
    /// Registry -> tag -> IDs
    pub tags: BTreeMap<String, BTreeMap<String, Vec<i32>>>,
    pub blocks: Vec<RawBlock>,
    pub states: Vec<RawState>,
    pub shapes: Vec<Vec<[f32; 6]>>,
    pub items: Vec<RawItem>,
    pub entities: Vec<RawEntity>,
    /// Metadata field such as `Sheep.DATA_WOOL_ID` -> index and serializer
    pub fields: BTreeMap<String, (u8, i32)>,
    /// Enchantments by ID
    pub enchantments: Vec<RawEnchantment>,
    /// Flower, effect and duration of suspicious stews
    pub stews: Vec<(i32, i32, i32)>,
    /// Width and height of the paintings by ID
    pub paintings: Vec<(u8, u8)>,
    /// Songs by ID
    pub songs: Vec<RawSong>,
    /// Status effects by ID
    pub effects: Vec<RawEffect>,
    /// Effects per potion type by ID
    pub potions: Vec<Vec<Dose>>,
    /// Key in death messages and exhaustion per damage type by ID
    pub damage: Vec<(String, f32)>,
    pub recipes: Vec<RawRecipe>,
    pub smelting: Vec<RawSmelting>,
    /// Recipes of the stonecutter in the order in which clients list them
    pub cutting: Vec<RawCutting>,
    pub smithing: Vec<RawSmithing>,
    pub brewing: Vec<RawBrewing>,
    /// `blocks/stone`, `entities/cow`, `chests/igloo_chest`, ...
    pub loot: BTreeMap<String, LootTable>,
    /// `farmer/level_1`, `wandering_trader/common`, ...
    pub trades: BTreeMap<String, TradeSet>,
    pub charts: Vec<Chart>,
    pub worldgen: Worldgen,
}

/// Foundations of world generation. The rules are data in the game and are copied here unchanged,
/// they are evaluated in `rc-world`.
#[derive(Serialize, Deserialize, Default)]
pub struct Worldgen {
    /// Kind (`feature`, `noise`, ...) -> name without `minecraft:` -> content. As text, because it is
    /// only needed at the start and takes more than ten times the memory once it is parsed.
    pub entries: BTreeMap<String, BTreeMap<String, Box<RawValue>>>,
    /// Biome selection of the Overworld: biome and, per axis, lower and upper limit in
    /// ten-thousandths. Axes: temperature, humidity, continentalness, erosion, depth, weirdness;
    /// the offset comes last.
    pub climate: Vec<(u16, [i32; 13])>,
    /// The same for the Nether
    pub nether_climate: Vec<(u16, [i32; 13])>,
    /// Structure templates as packed NBT, in the file as Base64
    pub templates: BTreeMap<String, Packed>,
}

/// All rules of the world generation in parsed form, ordered like [`Worldgen::entries`]
pub type Rules = BTreeMap<String, BTreeMap<String, Value>>;

impl Worldgen {
    /// Parses a single entry.
    pub fn rule(&self, kind: &str, name: &str) -> Result<Value, String> {
        let entry = self.entries.get(kind).and_then(|entries| entries.get(crate::short(name)));
        parse(kind, name, entry.ok_or_else(|| format!("worldgen/{kind}/{name} is missing"))?)
    }

    /// Parses all entries of a kind.
    pub fn section(&self, kind: &str) -> Result<BTreeMap<String, Value>, String> {
        let entries = self.entries.get(kind).ok_or_else(|| format!("worldgen/{kind} is missing"))?;
        entries.iter().map(|(name, entry)| Ok((name.clone(), parse(kind, name, entry)?))).collect()
    }

    /// Parses everything. The result is large and should not be kept.
    pub fn rules(&self) -> Result<Rules, String> {
        self.entries.keys().map(|kind| Ok((kind.clone(), self.section(kind)?))).collect()
    }
}

fn parse(kind: &str, name: &str, entry: &RawValue) -> Result<Value, String> {
    serde_json::from_str(entry.get()).map_err(|e| format!("worldgen/{kind}/{name}: {e}"))
}

/// Bytes that are written as Base64.
pub struct Packed(pub Box<[u8]>);

impl Serialize for Packed {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Packed {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let text = String::deserialize(from)?;
        STANDARD.decode(text).map(|bytes| Self(bytes.into())).map_err(D::Error::custom)
    }
}

/// An effect: ID, duration in ticks, level starting at 0
pub type Dose = (i32, i32, u8);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RawEffect {
    pub name: String,
    pub color: i32,
    /// Acts once instead of over a duration
    pub instant: bool,
    /// Attribute, bonus per level, operation (0 add, 1 of the base value, 2 of the total)
    pub attributes: Vec<(String, f64, u8)>,
}

/// Consequence of consuming something
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Consumed {
    /// Effects and their shared probability
    Apply(Vec<Dose>, f32),
    Remove(Vec<i32>),
    RemoveAll,
    Teleport,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RawEntity {
    pub name: String,
    pub width: f32,
    pub height: f32,
    pub eyes: f32,
    /// `monster`, `creature`, `misc`, ...
    pub category: String,
    pub fireproof: bool,
    /// Base values, empty for everything that is not alive
    pub attributes: BTreeMap<String, f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RawEnchantment {
    pub weight: i32,
    pub max_level: i32,
    /// Cost of the first level and surcharge for each further one
    pub min_cost: (i32, i32),
    pub max_cost: (i32, i32),
    /// Price per level in the anvil
    pub anvil_cost: i32,
    pub items: Vec<i32>,
    /// Incompatible enchantments
    pub excludes: Vec<i32>,
}

#[derive(Serialize, Deserialize)]
pub struct RawBlock {
    pub name: String,
    /// Class in the game, such as `FenceBlock`
    pub kind: String,
    pub first: u16,
    pub count: u16,
    pub default: u16,
    /// Name, values in ID order, stride between two values.
    pub props: Vec<(String, Vec<String>, u16)>,
    pub item: i32,
    pub resistance: f32,
    pub friction: f32,
    pub sound_volume: f32,
    pub sound_pitch: f32,
    pub sound_break: i32,
    pub sound_place: i32,
    pub block_entity: i32,
    /// What a note block on top of it sounds like, such as `harp`
    pub instrument: String,
    /// Comparators can read it.
    pub measurable: bool,
}

/// flags, light, light dampening, fluid, fluid amount, hardness, shape, supporting faces, color on
/// maps, reaction to pistons
#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct RawState(pub u16, pub u8, pub u8, pub u8, pub u8, pub f32, pub u16, pub u32, pub u8, pub u8);

/// A piece of music on a disc
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RawSong {
    pub seconds: f32,
    /// Signal a comparator reads from the jukebox
    pub signal: u8,
}

#[derive(Serialize, Deserialize, Default)]
pub struct RawItem {
    pub name: String,
    pub max_stack: u8,
    #[serde(default, skip_serializing_if = "is_default")]
    pub max_damage: i32,
    /// Nutrition, saturation, always edible
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub food: Option<(i32, f32, bool)>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub consume_seconds: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consume_sound: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed: Vec<Consumed>,
    /// Pause between two uses in seconds
    #[serde(default, skip_serializing_if = "is_default")]
    pub cooldown: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub attack_damage: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub attack_speed: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub armor: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub toughness: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<RawTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remainder: Option<String>,
    /// Burn time in an ordinary furnace in ticks
    #[serde(default, skip_serializing_if = "is_default")]
    pub fuel: i32,
    /// Probability of filling a composter by one level
    #[serde(default, skip_serializing_if = "is_default")]
    pub compost: f32,
    /// Enchantability
    #[serde(default, skip_serializing_if = "is_default")]
    pub enchantable: i32,
    /// Items that mend this one in an anvil
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mended_by: Vec<i32>,
    /// Number of potions a brewing stand makes with this as fuel
    #[serde(default, skip_serializing_if = "is_default")]
    pub brew_fuel: i32,
    /// Color, the material of an armor trim and patterns for banners as IDs
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dye: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_material: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spear: Option<Spear>,
    /// Song on a disc
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song: Option<i32>,
}

/// How an item stabs and charges. Limits are the last tick of a charge and the least speed in
/// blocks per second.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Spear {
    /// Closest and farthest victim, the latter also in creative mode
    pub reach: [f32; 3],
    /// Bonus on the hitbox of victims
    pub margin: f32,
    /// Ticks until a lowered spear is ready
    pub delay: u32,
    /// Damage per speed
    pub factor: f32,
    pub harm: (u32, f32),
    pub push: (u32, f32),
    pub unhorse: (u32, f32),
    /// Ticks the motion of a jab takes
    pub swing: i32,
    /// Jab, charge and hit
    pub sounds: [String; 3],
}

#[derive(Serialize, Deserialize)]
pub struct RawTool {
    pub default_speed: f32,
    pub damage_per_block: i32,
    /// Blocks (names or `#tag`), speed, correct tool
    pub rules: Vec<(Vec<String>, Option<f32>, Option<bool>)>,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

#[derive(Serialize, Deserialize)]
pub struct RawRecipe {
    /// 0 for shapeless recipes
    pub width: u8,
    pub height: u8,
    /// The matching item IDs per slot, empty = slot stays free
    pub cells: Vec<Vec<i32>>,
    pub result: i32,
    pub count: u8,
}

#[derive(Serialize, Deserialize)]
pub struct RawSmelting {
    /// `smelting`, `blasting`, `smoking`
    pub kind: String,
    pub input: Vec<i32>,
    pub result: i32,
    pub count: u8,
    pub ticks: u32,
    pub experience: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RawCutting {
    pub input: Vec<i32>,
    pub result: i32,
    pub count: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RawSmithing {
    pub template: Vec<i32>,
    pub base: Vec<i32>,
    pub addition: Vec<i32>,
    /// The new item or the ID of the trim pattern
    pub result: i32,
    pub trim: bool,
}

/// Item and kind of potion before and after
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RawBrewing {
    pub input: (i32, Vec<i32>),
    pub reagent: Vec<i32>,
    pub output: (i32, i32),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Condition {
    Always,
    Never,
    ToolIs(Vec<i32>),
    ToolEnchanted(String),
    State(Vec<(String, String)>),
    Chance(f32),
    /// Probability per level of an enchantment
    TableBonus(String, Vec<f32>),
    /// Killed by a player
    ByPlayer,
    /// Was burning on death
    Burning,
    /// Probability without looting, with level 1 and per further level
    LootingChance(f32, f32, f32),
    /// Size of slimes
    Size(i32, i32),
    /// Appearance, such as the color of unshorn sheep
    Look(String),
    Biome(Vec<String>),
    /// Leader of a patrol
    Captain,
    /// Fished out of open water
    OpenWater,
    Not(Box<Condition>),
    Any(Vec<Condition>),
    All(Vec<Condition>),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Amount {
    Constant(f32),
    Uniform(f32, f32),
    Binomial(i32, f32),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Modifier {
    SetCount(Amount, bool, Condition),
    OreDrops(String),
    UniformBonus(String, i32),
    BinomialBonus(String, i32, f32),
    Limit(Option<i32>, Option<i32>),
    /// Bonus per level of looting and upper limit
    Looting(Amount, i32),
    Smelt(Condition),
    /// Remaining durability as a fraction
    Wear(f32, f32),
    Potion(i32),
    /// A random enchantment from this selection
    EnchantOne(Vec<i32>),
    /// Enchanted as at the table with this many levels
    EnchantLevels(Vec<i32>, Amount),
    Enchant(Vec<(i32, i32)>),
    /// A random potion from this selection
    PotionOne(Vec<i32>),
    /// Leather in a random mixture of this many colors
    Dye(Amount),
    /// Suspicious stew with one of these effects
    Stew(Vec<(i32, i32)>),
    /// Potency of an ominous bottle
    Omen(Amount),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Entry {
    Empty {
        weight: i32,
        when: Condition,
    },
    Item {
        item: i32,
        weight: i32,
        when: Condition,
        modifiers: Vec<Modifier>,
    },
    /// Reference to another table
    Table {
        name: String,
        weight: i32,
        /// Additional weight per point of luck
        #[serde(default)]
        quality: i32,
        when: Condition,
        modifiers: Vec<Modifier>,
    },
    /// The first child that applies wins.
    First {
        children: Vec<Entry>,
        when: Condition,
    },
    /// All children.
    All {
        children: Vec<Entry>,
        when: Condition,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Pool {
    pub rolls: Amount,
    pub when: Condition,
    pub entries: Vec<Entry>,
    pub modifiers: Vec<Modifier>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct LootTable {
    pub pools: Vec<Pool>,
    pub modifiers: Vec<Modifier>,
}

/// An explorer map: item and what it leads to
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Chart {
    pub item: i32,
    /// Structures without `minecraft:`
    pub goals: Vec<String>,
    /// Marker at the destination by ID
    pub mark: i32,
    pub zoom: u8,
}

/// Offers of a merchant from which some are drawn.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TradeSet {
    pub amount: i32,
    pub trades: Vec<Trade>,
}

/// An offer. Items are ID and count.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Trade {
    pub wants: (i32, i32),
    /// Potion type the first item has to contain
    pub potion: Option<i32>,
    pub also: Option<(i32, i32)>,
    pub gives: (i32, i32),
    pub modifiers: Vec<Modifier>,
    /// The offer lapses if the item could not be enchanted.
    pub enchanted: bool,
    /// Enchantments cost extra, these twice as much
    pub surcharge: Option<Vec<i32>>,
    pub uses: i32,
    pub experience: i32,
    /// How strongly reputation and demand affect the price
    pub sway: f32,
    /// Origins of the villagers who offer it, empty = all
    pub homes: Vec<String>,
}

impl Trade {
    pub fn lives_in(&self, home: &str) -> bool {
        self.homes.is_empty() || self.homes.iter().any(|name| name == home)
    }
}
