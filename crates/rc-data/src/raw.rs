//! Serialisierte Form der Spieldaten, wie sie `rustcraft setup` ablegt.
//!
//! Enthalten sind nur technische Angaben (Namen, IDs, Zahlenwerte), die ein
//! kompatibler Server kennen muss. Die Datei entsteht auf dem Rechner des
//! Betreibers aus dessen eigener Installation und gehoert nicht ins Repository.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bei jeder inkompatiblen Aenderung an diesen Strukturen erhoehen.
pub const FORMAT: u32 = 5;

#[derive(Serialize, Deserialize, Default)]
pub struct RawData {
    pub format: u32,
    pub version: String,
    pub protocol: i32,
    pub data_version: i32,
    /// `play/clientbound` -> Paketname -> ID
    pub packets: BTreeMap<String, BTreeMap<String, i32>>,
    /// Eingebaute Registries, Eintraege nach ID sortiert.
    pub registries: BTreeMap<String, Vec<String>>,
    /// Registries, die der Client beim Verbinden erhaelt.
    pub synced: Vec<(String, Vec<String>)>,
    /// Registry -> Tag -> IDs
    pub tags: BTreeMap<String, BTreeMap<String, Vec<i32>>>,
    pub blocks: Vec<RawBlock>,
    pub states: Vec<RawState>,
    pub shapes: Vec<Vec<[f32; 6]>>,
    pub items: Vec<RawItem>,
    pub entities: Vec<RawEntity>,
    /// Merkmal wie `Sheep.DATA_WOOL_ID` -> Platz und Uebertragungsart
    pub fields: BTreeMap<String, (u8, i32)>,
    /// Verzauberungen nach ID
    pub enchantments: Vec<RawEnchantment>,
    /// Statuswirkungen nach ID
    pub effects: Vec<RawEffect>,
    /// Wirkungen je Trankart nach ID
    pub potions: Vec<Vec<Dose>>,
    /// Kennung in Todesmeldungen und Erschoepfung je Schadensart nach ID
    pub damage: Vec<(String, f32)>,
    pub recipes: Vec<RawRecipe>,
    pub smelting: Vec<RawSmelting>,
    /// `blocks/stone`, `entities/cow`, `chests/igloo_chest`, ...
    pub loot: BTreeMap<String, LootTable>,
    pub worldgen: Worldgen,
}

/// Grundlagen der Weltgenerierung. Die Rechenvorschriften stehen als Daten im Spiel und
/// werden hier unveraendert uebernommen, ausgewertet werden sie in `rc-world`.
#[derive(Serialize, Deserialize, Default)]
pub struct Worldgen {
    /// Gattung (`feature`, `noise`, ...) -> Name ohne `minecraft:` -> Inhalt
    pub entries: BTreeMap<String, BTreeMap<String, Value>>,
    /// Biomwahl der Oberwelt: Biom und je Achse Unter- und Obergrenze in Zehntausendsteln.
    /// Achsen: Temperatur, Feuchte, Festland, Abtragung, Tiefe, Eigenart; zuletzt der Aufschlag.
    pub climate: Vec<(u16, [i32; 13])>,
    /// Bauteile als gepacktes NBT in Base64
    pub templates: BTreeMap<String, String>,
}

/// Eine Wirkung: Kennung, Dauer in Ticks, Stufe ab 0
pub type Dose = (i32, i32, u8);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RawEffect {
    pub name: String,
    pub color: i32,
    /// Wirkt einmalig statt ueber eine Dauer
    pub instant: bool,
    /// Eigenschaft, Zuschlag je Stufe, Rechenart (0 plus, 1 vom Grundwert, 2 vom Gesamtwert)
    pub attributes: Vec<(String, f64, u8)>,
}

/// Folge eines Verzehrs
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Consumed {
    /// Wirkungen und ihre gemeinsame Wahrscheinlichkeit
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
    /// Grundwerte, leer bei allem, was nicht lebt
    pub attributes: BTreeMap<String, f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RawEnchantment {
    pub weight: i32,
    pub max_level: i32,
    /// Kosten der ersten Stufe und Aufschlag je weiterer
    pub min_cost: (i32, i32),
    pub max_cost: (i32, i32),
    pub items: Vec<i32>,
    /// Unvertraegliche Verzauberungen
    pub excludes: Vec<i32>,
}

#[derive(Serialize, Deserialize)]
pub struct RawBlock {
    pub name: String,
    /// Bauart im Spiel, etwa `FenceBlock`
    pub kind: String,
    pub first: u16,
    pub count: u16,
    pub default: u16,
    /// Name, Werte in ID-Reihenfolge, Abstand zwischen zwei Werten.
    pub props: Vec<(String, Vec<String>, u16)>,
    pub item: i32,
    pub resistance: f32,
    pub friction: f32,
    pub sound_volume: f32,
    pub sound_pitch: f32,
    pub sound_break: i32,
    pub sound_place: i32,
    pub block_entity: i32,
}

/// flags, Licht, Daempfung, Fluessigkeit, Fuellmenge, Haerte, Form, tragende Seiten
#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct RawState(pub u16, pub u8, pub u8, pub u8, pub u8, pub f32, pub u16, pub u32);

#[derive(Serialize, Deserialize, Default)]
pub struct RawItem {
    pub name: String,
    pub max_stack: u8,
    #[serde(default, skip_serializing_if = "is_default")]
    pub max_damage: i32,
    /// Naehrwert, Saettigung, immer essbar
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub food: Option<(i32, f32, bool)>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub consume_seconds: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consume_sound: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed: Vec<Consumed>,
    /// Pause zwischen zwei Benutzungen in Sekunden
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
    /// Brenndauer im gewoehnlichen Ofen in Ticks
    #[serde(default, skip_serializing_if = "is_default")]
    pub fuel: i32,
    /// Wahrscheinlichkeit, einen Komposter eine Stufe zu fuellen
    #[serde(default, skip_serializing_if = "is_default")]
    pub compost: f32,
    /// Empfaenglichkeit fuer Verzauberungen
    #[serde(default, skip_serializing_if = "is_default")]
    pub enchantable: i32,
}

#[derive(Serialize, Deserialize)]
pub struct RawTool {
    pub default_speed: f32,
    pub damage_per_block: i32,
    /// Bloecke (Namen oder `#tag`), Geschwindigkeit, richtiges Werkzeug
    pub rules: Vec<(Vec<String>, Option<f32>, Option<bool>)>,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

#[derive(Serialize, Deserialize)]
pub struct RawRecipe {
    /// 0 bei formlosen Rezepten
    pub width: u8,
    pub height: u8,
    /// Je Feld die passenden Item-IDs, leer = Feld bleibt frei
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

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Condition {
    Always,
    Never,
    ToolIs(Vec<i32>),
    ToolEnchanted(String),
    State(Vec<(String, String)>),
    Chance(f32),
    /// Wahrscheinlichkeit je Stufe einer Verzauberung
    TableBonus(String, Vec<f32>),
    /// Von einem Spieler erlegt
    ByPlayer,
    /// Brannte beim Tod
    Burning,
    /// Wahrscheinlichkeit ohne Pluenderung, mit Stufe 1 und je weiterer Stufe
    LootingChance(f32, f32, f32),
    /// Groesse von Schleimen
    Size(i32, i32),
    /// Aussehen, etwa die Farbe ungeschorener Schafe
    Look(String),
    Biome(Vec<String>),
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
    /// Zuschlag je Stufe Pluenderung und Obergrenze
    Looting(Amount, i32),
    Smelt(Condition),
    /// Verbleibende Haltbarkeit als Anteil
    Wear(f32, f32),
    Potion(i32),
    /// Eine zufaellige Verzauberung aus dieser Auswahl
    EnchantOne(Vec<i32>),
    /// Verzaubert wie am Tisch mit so vielen Stufen
    EnchantLevels(Vec<i32>, Amount),
    Enchant(Vec<(i32, i32)>),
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
    /// Verweis auf eine andere Tabelle
    Table {
        name: String,
        weight: i32,
        when: Condition,
        modifiers: Vec<Modifier>,
    },
    /// Das erste zutreffende Kind gewinnt.
    First {
        children: Vec<Entry>,
        when: Condition,
    },
    /// Alle Kinder.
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
