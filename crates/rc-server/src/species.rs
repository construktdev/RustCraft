//! Was eine Tierart oder ein Monster ausmacht. Zahlenwerte stammen aus den Spieldaten,
//! das Temperament steht hier.

use std::sync::OnceLock;

use rc_data::raw::LootTable;
use rc_data::{GameData, data, short};

/// Gruppen mit eigener Obergrenze: Name, Tiere je Spielerumfeld, Sichtweite, bleibt fuer immer
pub const GROUPS: [(&str, usize, f64, bool); 7] = [
    ("monster", 70, 128.0, false),
    ("creature", 10, 128.0, true),
    ("ambient", 15, 128.0, false),
    ("axolotls", 5, 128.0, false),
    ("underground_water_creature", 5, 128.0, false),
    ("water_creature", 5, 128.0, false),
    ("water_ambient", 20, 64.0, false),
];
pub const MONSTER: usize = 0;
pub const CREATURE: usize = 1;
/// Alles ohne eigene Gruppe, etwa Dorfbewohner und Golems
pub const MISC: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gait {
    Walk,
    /// Huepft wie ein Schleim.
    Hop,
    Fly,
    Swim,
    /// An Land und im Wasser zu Hause
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Temper {
    /// Laeuft weg, wenn es verletzt wird.
    Timid,
    /// Wehrt sich.
    Neutral,
    /// Greift Spieler von sich aus an.
    Hostile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attack {
    None,
    Melee,
    Bow,
    /// Schwillt an und explodiert.
    Swell,
    /// Wirft Traenke.
    Brew,
}

pub struct Species {
    pub kind: i32,
    pub name: &'static str,
    pub width: f64,
    pub height: f64,
    pub eyes: f64,
    pub group: usize,
    pub fireproof: bool,
    pub undead: bool,
    pub arthropod: bool,
    gills: bool,
    pub health: f32,
    pub speed: f64,
    pub damage: f32,
    pub sight: f64,
    pub armor: f32,
    pub toughness: f32,
    /// Standfestigkeit gegen Stoesse, 1 = unverrueckbar
    pub steady: f64,
    pub step: f64,
    /// So tief faellt es ohne Schaden, `None` = beliebig tief
    pub safe_fall: Option<f64>,
    pub gait: Gait,
    pub temper: Temper,
    pub attack: Attack,
    /// Faktoren auf die Geschwindigkeit beim Umherlaufen, auf der Flucht und hinter Futter her
    pub stroll: f64,
    pub flight: f64,
    pub tempted: f64,
    pub burns_in_sun: bool,
    pub climbs: bool,
    pub teleports: bool,
    pub food: Vec<i32>,
    /// Beute, der es von sich aus nachstellt
    pub prey: &'static [&'static str],
    /// Wovor es weglaeuft und ab welcher Entfernung
    pub fears: &'static [(&'static str, f64)],
    /// Wirkung eines Bisses, Sekunden bei normaler und hoher Schwierigkeit
    pub venom: Option<(&'static str, i32, i32)>,
    pub ambient: Option<i32>,
    pub hurt: Option<i32>,
    pub death: Option<i32>,
    pub loot: Option<&'static LootTable>,
    pub variant: Option<Variant>,
    /// Merkmale, die der Client kennen muss
    pub baby: Option<u8>,
}

/// Aussehen: Platz des Merkmals, Uebertragungsart und Zahl der Moeglichkeiten
#[derive(Clone, Copy, Debug)]
pub struct Variant {
    pub index: u8,
    pub form: i32,
    /// Registry der Aussehen, leer bei durchnummerierten
    pub registry: &'static str,
    pub count: i32,
}

/// Lebt, laesst sich aber nicht wie ein Tier behandeln.
const EXCLUDED: [&str; 6] = ["player", "mannequin", "armor_stand", "ender_dragon", "wither", "shulker"];

impl Species {
    fn load(data: &'static GameData, kind: i32) -> Option<Self> {
        let entity = &data.entities[kind as usize];
        let name = short(&entity.name);
        if entity.attributes.is_empty() || EXCLUDED.contains(&name) {
            return None;
        }
        let value = |key: &str, other: f64| entity.attributes.get(key).copied().unwrap_or(other);
        let group = GROUPS.iter().position(|(group, ..)| *group == entity.category).unwrap_or(MISC);
        let tagged = |tag: &str| data.tag("minecraft:entity_type", &format!("minecraft:{tag}")).contains(&kind);
        let gait = match name {
            "slime" | "magma_cube" | "sulfur_cube" => Gait::Hop,
            "bat" | "bee" | "parrot" | "allay" | "vex" | "phantom" | "ghast" | "happy_ghast" | "blaze" => Gait::Fly,
            "squid" | "glow_squid" | "cod" | "salmon" | "tropical_fish" | "pufferfish" | "dolphin" | "tadpole"
            | "guardian" | "elder_guardian" | "nautilus" | "zombie_nautilus" => Gait::Swim,
            "axolotl" | "turtle" | "frog" | "drowned" => Gait::Both,
            _ => Gait::Walk,
        };
        let temper = match name {
            "enderman" | "zombified_piglin" | "wolf" | "bee" | "polar_bear" | "iron_golem" | "llama"
            | "trader_llama" | "dolphin" | "panda" | "goat" | "nautilus" => Temper::Neutral,
            "bat" | "zombie_horse" | "skeleton_horse" | "camel_husk" => Temper::Timid,
            _ if group == MONSTER => Temper::Hostile,
            _ => Temper::Timid,
        };
        let attack = match name {
            _ if temper == Temper::Timid && !matches!(name, "fox" | "axolotl" | "cat" | "ocelot" | "snow_golem") => {
                Attack::None
            }
            "skeleton" | "stray" | "bogged" | "parched" | "pillager" | "illusioner" => Attack::Bow,
            "creeper" => Attack::Swell,
            "witch" => Attack::Brew,
            "snow_golem" => Attack::None,
            _ => Attack::Melee,
        };
        let (stroll, flight, tempted) = match name {
            "cow" | "mooshroom" => (1.0, 2.0, 1.25),
            "pig" | "sheep" => (1.0, 1.25, 1.2),
            "chicken" => (1.0, 1.4, 1.0),
            "rabbit" => (0.6, 2.2, 1.0),
            "creeper" | "spider" | "cave_spider" => (0.8, 1.2, 1.0),
            "horse" | "donkey" | "mule" => (0.7, 1.2, 1.25),
            "iron_golem" => (0.6, 1.0, 1.0),
            "villager" | "wandering_trader" => (0.5, 0.75, 0.5),
            "cat" | "ocelot" => (0.8, 1.5, 0.6),
            _ => (1.0, 1.5, 1.1),
        };
        let food = data.tag(
            "minecraft:item",
            &format!(
                "minecraft:{}",
                match name {
                    "mooshroom" => "cow_food".to_owned(),
                    "donkey" | "mule" => "horse_food".to_owned(),
                    "trader_llama" => "llama_food".to_owned(),
                    other => format!("{other}_food"),
                }
            ),
        );
        let sound = |event: &str| {
            let name = if name == "mooshroom" { "cow" } else { name };
            data.registry_id("minecraft:sound_event", &format!("minecraft:entity.{name}.{event}"))
        };
        let baby = match name {
            "zombie" | "husk" | "drowned" | "zombie_villager" | "zombified_piglin" => data.field("Zombie.DATA_BABY_ID"),
            "piglin" => data.field("Piglin.DATA_BABY_ID"),
            "zoglin" => data.field("Zoglin.DATA_BABY_ID"),
            _ if group == MONSTER
                || matches!(gait, Gait::Swim) && !matches!(name, "squid" | "glow_squid" | "dolphin") =>
            {
                None
            }
            "bat" | "iron_golem" | "snow_golem" | "copper_golem" | "allay" => None,
            _ => data.field("AgeableMob.DATA_BABY_ID"),
        };
        Some(Self {
            kind,
            name,
            width: f64::from(entity.width),
            height: f64::from(entity.height),
            eyes: f64::from(entity.eyes),
            group,
            fireproof: entity.fireproof,
            undead: tagged("undead"),
            arthropod: tagged("arthropod"),
            gills: tagged("can_breathe_under_water"),
            health: value("max_health", 20.0) as f32,
            speed: value("movement_speed", 0.25),
            damage: value("attack_damage", 0.0) as f32,
            sight: value("follow_range", 16.0),
            armor: value("armor", 0.0) as f32,
            toughness: value("armor_toughness", 0.0) as f32,
            steady: value("knockback_resistance", 0.0),
            step: value("step_height", 0.6),
            safe_fall: (!tagged("fall_damage_immune")
                && gait != Gait::Fly
                && !matches!(name, "chicken" | "ocelot" | "cat"))
            .then(|| value("safe_fall_distance", 3.0)),
            gait,
            temper,
            attack,
            stroll,
            flight,
            tempted,
            burns_in_sun: tagged("burn_in_daylight"),
            climbs: matches!(name, "spider" | "cave_spider"),
            teleports: name == "enderman",
            food: food.to_vec(),
            prey: match name {
                "zombie" | "husk" | "drowned" | "zombie_villager" => &["villager", "wandering_trader", "iron_golem"],
                "skeleton" | "stray" | "bogged" | "parched" | "slime" | "spider" | "cave_spider" => &["iron_golem"],
                "vindicator" | "pillager" | "evoker" | "ravager" => &["villager", "wandering_trader", "iron_golem"],
                "wolf" => &["sheep", "rabbit", "fox", "skeleton", "stray", "bogged"],
                "fox" => &["chicken", "rabbit"],
                "cat" => &["rabbit"],
                "ocelot" => &["chicken"],
                "axolotl" => &["cod", "salmon", "tropical_fish", "pufferfish", "squid", "glow_squid", "drowned"],
                "iron_golem" => &[
                    "zombie",
                    "husk",
                    "drowned",
                    "zombie_villager",
                    "skeleton",
                    "stray",
                    "bogged",
                    "spider",
                    "slime",
                    "cave_spider",
                    "witch",
                    "pillager",
                    "vindicator",
                    "evoker",
                    "ravager",
                    "silverfish",
                    "endermite",
                ],
                _ => &[],
            },
            fears: match name {
                "rabbit" => &[("player", 8.0), ("wolf", 10.0), ("fox", 10.0)],
                "ocelot" | "cat" => &[("player", 7.0)],
                "fox" => &[("player", 12.0), ("wolf", 8.0), ("polar_bear", 8.0)],
                "creeper" => &[("ocelot", 6.0), ("cat", 6.0)],
                "skeleton" | "stray" | "bogged" => &[("wolf", 6.0)],
                "villager" | "wandering_trader" => &[
                    ("zombie", 8.0),
                    ("husk", 8.0),
                    ("drowned", 8.0),
                    ("zombie_villager", 8.0),
                    ("vindicator", 10.0),
                    ("pillager", 15.0),
                    ("evoker", 12.0),
                    ("ravager", 12.0),
                ],
                "cod" | "salmon" | "tropical_fish" => &[("player", 8.0)],
                "wolf" => &[("llama", 6.0)],
                _ => &[],
            },
            venom: match name {
                "cave_spider" => Some(("poison", 7, 15)),
                "bee" => Some(("poison", 10, 18)),
                "husk" => Some(("hunger", 7, 14)),
                "wither_skeleton" => Some(("wither", 10, 10)),
                "pufferfish" => Some(("poison", 5, 5)),
                _ => None,
            },
            ambient: sound("ambient"),
            hurt: sound("hurt"),
            death: sound("death"),
            loot: data.named_loot(&format!("entities/{name}")),
            variant: Variant::load(data, name),
            baby: baby.map(|(index, _)| index),
        })
    }

    pub fn monster(&self) -> bool {
        self.group == MONSTER
    }

    /// Kann nicht ertrinken.
    pub fn breathes_water(&self) -> bool {
        self.gills || self.undead || self.gait == Gait::Swim
    }

    /// Erfahrung, die ein Spieler fuer den Sieg bekommt. `dice` liegt zwischen 0 und 2.
    pub fn reward(&self, dice: i32, size: i32) -> i32 {
        match self.name {
            "slime" | "magma_cube" => size,
            "blaze" | "guardian" | "elder_guardian" | "evoker" | "breeze" => 10,
            "endermite" | "vex" => 3,
            "ravager" | "piglin_brute" => 20,
            "bat" | "villager" | "wandering_trader" | "iron_golem" | "snow_golem" | "copper_golem" | "allay"
            | "creaking" => 0,
            _ if self.monster() => 5,
            _ => 1 + dice,
        }
    }
}

impl Variant {
    fn load(data: &'static GameData, name: &str) -> Option<Self> {
        let (field, registry, count) = match name {
            "cow" => ("Cow.DATA_VARIANT_ID", "minecraft:cow_variant", 0),
            "pig" => ("Pig.DATA_VARIANT_ID", "minecraft:pig_variant", 0),
            "chicken" => ("Chicken.DATA_VARIANT_ID", "minecraft:chicken_variant", 0),
            "frog" => ("Frog.DATA_VARIANT_ID", "minecraft:frog_variant", 0),
            "wolf" => ("Wolf.DATA_VARIANT_ID", "minecraft:wolf_variant", 0),
            "cat" => ("Cat.DATA_VARIANT_ID", "minecraft:cat_variant", 0),
            "axolotl" => ("Axolotl.DATA_VARIANT", "", 4),
            "parrot" => ("Parrot.DATA_VARIANT_ID", "", 5),
            "rabbit" => ("Rabbit.DATA_TYPE_ID", "", 6),
            "llama" | "trader_llama" => ("Llama.DATA_VARIANT_ID", "", 4),
            "fox" => ("Fox.DATA_TYPE_ID", "", 2),
            "horse" => ("Horse.DATA_ID_TYPE_VARIANT", "", 7 * 5),
            "tropical_fish" => ("TropicalFish.DATA_ID_TYPE_VARIANT", "", i32::MAX),
            _ => return None,
        };
        let (index, form) = data.field(field)?;
        Some(Self { index, form, registry, count })
    }

    /// Uebertragene Zahl fuer ein Aussehen
    pub fn encode(&self, name: &str, look: i32) -> i32 {
        // Pferde: Farbe im unteren, Abzeichen im naechsten Byte
        if name == "horse" { look % 7 | look / 7 << 8 } else { look }
    }
}

/// Alle bekannten Arten nach der Kennung ihrer Entitaet.
fn all() -> &'static [Option<Species>] {
    static ALL: OnceLock<Vec<Option<Species>>> = OnceLock::new();
    ALL.get_or_init(|| (0..data().entities.len() as i32).map(|kind| Species::load(data(), kind)).collect())
}

pub fn species(kind: i32) -> Option<&'static Species> {
    all().get(usize::try_from(kind).ok()?)?.as_ref()
}

pub fn by_name(name: &str) -> Option<&'static Species> {
    let name = short(name);
    all().iter().flatten().find(|s| s.name == name)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    all().iter().flatten().map(|s| s.name)
}
