//! Spieldaten zur Laufzeit: Bloecke, Items, Registries, Tags, Rezepte und Paket-IDs.
//!
//! Alles wird aus einer lokal erzeugten Datei geladen (siehe [`setup`]). Zugriffe in
//! heissen Schleifen laufen ueber flache Tabellen, die mit der Zustands-ID indiziert sind.

pub mod ids;
pub mod import;
pub mod loot;
pub mod raw;
pub mod setup;

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write as _};
use std::path::Path;
use std::sync::OnceLock;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use crate::ids::Packets;
use crate::raw::{
    Consumed, Dose, LootTable, RawData, RawEffect, RawEnchantment, RawEntity, RawRecipe, RawSmelting, Worldgen,
};

pub mod state_flags {
    pub const AIR: u16 = 1;
    /// Voller, undurchsichtiger Wuerfel
    pub const FULL_OPAQUE: u16 = 1 << 1;
    pub const MOTION_BLOCKING: u16 = 1 << 2;
    pub const MOTION_BLOCKING_NO_LEAVES: u16 = 1 << 3;
    pub const REPLACEABLE: u16 = 1 << 4;
    pub const RANDOM_TICK: u16 = 1 << 5;
    pub const FLUID_SOURCE: u16 = 1 << 6;
    pub const SKY_PROPAGATES: u16 = 1 << 7;
    pub const NEEDS_TOOL: u16 = 1 << 8;
    pub const FLAMMABLE: u16 = 1 << 9;
    /// Gilt der Weltgenerierung als fest
    pub const SOLID: u16 = 1 << 10;
    /// Die Kollisionsform fuellt das ganze Feld
    pub const FULL_COLLISION: u16 = 1 << 11;
    /// Leitet Redstone-Signale weiter
    pub const CONDUCTOR: u16 = 1 << 12;
    /// Gibt selbst ein Redstone-Signal ab
    pub const SIGNAL: u16 = 1 << 13;
    /// Auf dem Block koennen Mobs erscheinen
    pub const SPAWNABLE: u16 = 1 << 14;
    /// Wer mit dem Kopf darin steckt, erstickt
    pub const SUFFOCATING: u16 = 1 << 15;
}

/// Kleiner, schneller Zufallsgenerator (SplitMix64). Nicht fuer Kryptografie.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ z >> 31
    }

    /// Gleichverteilt in `0..n`, bei `n == 0` immer 0.
    #[inline]
    pub fn below(&mut self, n: u32) -> u32 {
        (((self.next_u64() >> 32) * u64::from(n)) >> 32) as u32
    }

    /// Gleichverteilt in `[0, 1)`.
    #[inline]
    pub fn f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32
    }

    #[inline]
    pub fn f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Debug)]
pub struct Property {
    pub name: Box<str>,
    pub values: Vec<Box<str>>,
    stride: u16,
}

#[derive(Debug)]
pub struct Block {
    pub name: Box<str>,
    /// Bauart im Spiel, etwa `FenceBlock`. Danach richtet sich das Verhalten.
    pub kind: Box<str>,
    pub first_state: u16,
    pub state_count: u16,
    pub default_state: u16,
    pub props: Vec<Property>,
    /// Item beim Aufheben, 0 = keines
    pub item: i32,
    pub resistance: f32,
    pub friction: f32,
    pub sound_volume: f32,
    pub sound_pitch: f32,
    pub sound_break: i32,
    pub sound_place: i32,
    pub block_entity: i32,
}

impl Block {
    /// Name ohne `minecraft:`.
    pub fn short_name(&self) -> &str {
        short(&self.name)
    }

    pub fn has(&self, property: &str) -> bool {
        self.props.iter().any(|p| &*p.name == property)
    }
}

#[derive(Debug)]
pub struct Tool {
    pub default_speed: f32,
    pub damage_per_block: i32,
    /// Bloecke, Geschwindigkeit, richtiges Werkzeug
    rules: Vec<(BlockSet, Option<f32>, Option<bool>)>,
}

impl Tool {
    /// Abbaugeschwindigkeit und ob der Block mit diesem Werkzeug Beute liefert.
    pub fn against(&self, block: u16) -> (f32, bool) {
        let speed = self.rules.iter().find_map(|(set, speed, _)| speed.filter(|_| set.contains(block)));
        let correct = self.rules.iter().find_map(|(set, _, correct)| correct.filter(|_| set.contains(block)));
        (speed.unwrap_or(self.default_speed), correct.unwrap_or(false))
    }
}

#[derive(Debug)]
pub struct Food {
    pub nutrition: i32,
    pub saturation: f32,
    pub always: bool,
}

#[derive(Debug)]
pub struct Item {
    pub name: Box<str>,
    pub max_stack: u8,
    pub max_damage: i32,
    pub food: Option<Food>,
    /// Dauer des Verzehrs, 0 bei allem Ungeniessbaren
    pub consume_seconds: f32,
    pub consume_sound: Option<Box<str>>,
    pub consumed: Vec<Consumed>,
    /// Pause zwischen zwei Benutzungen in Ticks
    pub cooldown: u32,
    /// Zuschlag auf den Grundschaden von 1
    pub attack_damage: f32,
    pub attack_speed: f32,
    pub armor: f32,
    pub toughness: f32,
    pub equip: Option<Box<str>>,
    pub tool: Option<Tool>,
    pub remainder: i32,
    /// Brenndauer im gewoehnlichen Ofen in Ticks, 0 = brennt nicht
    pub fuel: i32,
    /// Wahrscheinlichkeit, einen Komposter eine Stufe zu fuellen
    pub compost: f32,
    /// Empfaenglichkeit fuer Verzauberungen
    pub enchantable: i32,
    /// Block, den dieses Item setzt
    pub block: Option<u16>,
    /// Wandvariante des Blocks (Fackeln, Schilder, Banner)
    pub wall_block: Option<u16>,
}

impl Item {
    pub fn short_name(&self) -> &str {
        short(&self.name)
    }
}

/// Bitmenge ueber Block-IDs.
#[derive(Clone, Debug, Default)]
pub struct BlockSet(Vec<u64>);

impl BlockSet {
    pub fn insert(&mut self, block: u16) {
        let word = usize::from(block / 64);
        if self.0.len() <= word {
            self.0.resize(word + 1, 0);
        }
        self.0[word] |= 1 << (block % 64);
    }

    #[inline]
    pub fn contains(&self, block: u16) -> bool {
        self.0.get(usize::from(block / 64)).is_some_and(|w| w >> (block % 64) & 1 != 0)
    }
}

macro_rules! known_states {
    ($($field:ident),* $(,)?) => {
        /// Grundzustaende haeufig benoetigter Bloecke.
        #[derive(Clone, Copy, Debug, Default)]
        pub struct Known { $(pub $field: u16,)* }

        impl Known {
            fn load(names: &HashMap<Box<str>, u16>, blocks: &[Block]) -> Result<Self, String> {
                Ok(Self { $($field: {
                    let id = names.get(concat!("minecraft:", stringify!($field)))
                        .ok_or(concat!("Block fehlt in den Spieldaten: ", stringify!($field)))?;
                    blocks[usize::from(*id)].default_state
                },)* })
            }
        }
    };
}

known_states! {
    air, cave_air, void_air, stone, granite, diorite, andesite, tuff, deepslate, bedrock, dirt, coarse_dirt,
    grass_block, podzol, mud, sand, sandstone, red_sand, red_sandstone, terracotta,
    orange_terracotta, yellow_terracotta, white_terracotta, gravel, clay, snow, snow_block, ice,
    packed_ice, water, lava, calcite, oak_log, oak_leaves, birch_log, birch_leaves, spruce_log, spruce_leaves,
    acacia_log, acacia_leaves, jungle_log, jungle_leaves, dark_oak_log, dark_oak_leaves,
    cherry_log, cherry_leaves, short_grass, tall_grass, fern, dandelion, poppy, azure_bluet, oxeye_daisy,
    cornflower, blue_orchid, lily_of_the_valley, dead_bush, cactus, sugar_cane, lily_pad, seagrass,
    kelp, kelp_plant, brown_mushroom, red_mushroom, sweet_berry_bush, moss_block, moss_carpet, glow_lichen,
    pumpkin, melon, coal_ore, deepslate_coal_ore, iron_ore, deepslate_iron_ore, copper_ore, deepslate_copper_ore,
    gold_ore, deepslate_gold_ore, redstone_ore, deepslate_redstone_ore, lapis_ore,
    deepslate_lapis_ore, diamond_ore, deepslate_diamond_ore, emerald_ore, deepslate_emerald_ore,
    farmland, dirt_path, fire, cobblestone, obsidian, crafting_table, chest,
}

pub struct GameData {
    pub version: String,
    pub protocol: i32,
    pub data_version: i32,
    pub packets: Packets,
    pub blocks: Vec<Block>,
    pub items: Vec<Item>,
    pub known: Known,

    // Tabellen je Blockzustand
    pub flags: Vec<u16>,
    pub emission: Vec<u8>,
    pub dampening: Vec<u8>,
    /// 0 = keine, 1 = Wasser, 2 = Lava
    pub fluid: Vec<u8>,
    pub fluid_level: Vec<u8>,
    pub hardness: Vec<f32>,
    pub block_of: Vec<u16>,
    shape: Vec<u16>,
    shapes: Vec<Vec<[f32; 6]>>,
    /// Je sechs Bit: welche Seiten ganz, in der Mitte und am Rand tragen
    sturdy: Vec<u32>,

    /// Bits je Eintrag, wenn Zustands-IDs direkt uebertragen werden.
    pub direct_bits: u8,
    pub synced: Vec<(String, Vec<String>)>,
    pub tags: BTreeMap<String, BTreeMap<String, Vec<i32>>>,
    pub recipes: Vec<RawRecipe>,
    pub smelting: Vec<RawSmelting>,
    loot: Vec<Option<LootTable>>,
    /// Beutetabellen nach Namen, etwa `entities/cow`
    tables: BTreeMap<String, LootTable>,
    /// Entitaetsarten nach ID
    pub entities: Vec<RawEntity>,
    fields: BTreeMap<String, (u8, i32)>,
    pub enchantments: Vec<RawEnchantment>,
    /// Statuswirkungen nach ID
    pub effects: Vec<RawEffect>,
    /// Wirkungen je Trankart nach ID
    pub potions: Vec<Vec<Dose>>,
    /// Kennung in Todesmeldungen und Erschoepfung je Schadensart nach ID
    pub damage: Vec<(String, f32)>,
    pub worldgen: Worldgen,
    block_names: HashMap<Box<str>, u16>,
    item_names: HashMap<Box<str>, i32>,
    registry_ids: HashMap<String, HashMap<String, i32>>,
    registries: BTreeMap<String, Vec<String>>,
}

impl GameData {
    pub fn build(raw: RawData) -> Result<Self, String> {
        if raw.format != raw::FORMAT {
            return Err(format!(
                "Datenformat {} passt nicht zu {}. Bitte `rustcraft setup` erneut ausfuehren.",
                raw.format,
                raw::FORMAT
            ));
        }
        let packets = Packets::load(&raw.packets)?;
        let block_names: HashMap<Box<str>, u16> =
            raw.blocks.iter().zip(0..).map(|(b, i)| (b.name.as_str().into(), i)).collect();
        let item_names: HashMap<Box<str>, i32> =
            raw.items.iter().zip(0..).map(|(item, i)| (item.name.as_str().into(), i)).collect();

        let mut block_of = vec![0u16; raw.states.len()];
        for (block, id) in raw.blocks.iter().zip(0u16..) {
            block_of[usize::from(block.first)..usize::from(block.first + block.count)].fill(id);
        }

        let blocks: Vec<Block> = raw
            .blocks
            .into_iter()
            .map(|b| Block {
                name: b.name.into(),
                kind: b.kind.into(),
                first_state: b.first,
                state_count: b.count,
                default_state: b.default,
                props: b
                    .props
                    .into_iter()
                    .map(|(name, values, stride)| Property {
                        name: name.into(),
                        values: values.into_iter().map(Into::into).collect(),
                        stride,
                    })
                    .collect(),
                item: b.item,
                resistance: b.resistance,
                friction: b.friction,
                sound_volume: b.sound_volume,
                sound_pitch: b.sound_pitch,
                sound_break: b.sound_break,
                sound_place: b.sound_place,
                block_entity: b.block_entity,
            })
            .collect();

        let block_tags = raw.tags.get("minecraft:block").cloned().unwrap_or_default();
        let to_set = |names: &[String]| {
            let mut set = BlockSet::default();
            for name in names {
                match name.strip_prefix('#') {
                    Some(tag) => {
                        block_tags.get(tag).into_iter().flatten().for_each(|id| set.insert(*id as u16));
                    }
                    None => block_names.get(name.as_str()).into_iter().for_each(|id| set.insert(*id)),
                }
            }
            set
        };

        // Zu jedem Item die Bloecke, die es ergeben: gleicher Name zuerst, Wandvarianten extra.
        let mut placed: Vec<(Option<u16>, Option<u16>)> = vec![(None, None); raw.items.len()];
        for (block, id) in blocks.iter().zip(0u16..).filter(|(b, _)| b.item > 0) {
            let slot = &mut placed[block.item as usize];
            let name = block.short_name();
            if name.starts_with("wall_") || name.contains("_wall_") {
                slot.1 = Some(id);
            } else if slot.0.is_none() || *block.name == *raw.items[block.item as usize].name {
                slot.0 = Some(id);
            }
        }

        let items = raw
            .items
            .into_iter()
            .zip(placed)
            .map(|(item, (block, wall_block))| Item {
                max_stack: item.max_stack.max(1),
                max_damage: item.max_damage,
                food: item.food.map(|(nutrition, saturation, always)| Food { nutrition, saturation, always }),
                consume_seconds: item.consume_seconds,
                consume_sound: item.consume_sound.map(|s| short(&s).into()),
                consumed: item.consumed,
                cooldown: (item.cooldown * 20.0).round() as u32,
                attack_damage: item.attack_damage,
                attack_speed: item.attack_speed,
                armor: item.armor,
                toughness: item.toughness,
                equip: item.equip.map(Into::into),
                tool: item.tool.map(|t| Tool {
                    default_speed: t.default_speed,
                    damage_per_block: t.damage_per_block,
                    rules: t.rules.iter().map(|(names, speed, ok)| (to_set(names), *speed, *ok)).collect(),
                }),
                remainder: item.remainder.and_then(|n| item_names.get(n.as_str()).copied()).unwrap_or(0),
                fuel: item.fuel,
                compost: item.compost,
                enchantable: item.enchantable,
                name: item.name.into(),
                block,
                wall_block,
            })
            .collect();

        let mut loot: Vec<Option<LootTable>> = (0..blocks.len()).map(|_| None).collect();
        let mut tables = BTreeMap::new();
        for (name, table) in raw.loot {
            let block = name.strip_prefix("blocks/").and_then(|n| block_names.get(format!("minecraft:{n}").as_str()));
            match block {
                Some(id) => loot[usize::from(*id)] = Some(table),
                None => _ = tables.insert(name, table),
            }
        }

        let registry_ids = raw
            .registries
            .iter()
            .chain(raw.synced.iter().map(|(n, e)| (n, e)))
            .map(|(name, entries)| (name.clone(), entries.iter().cloned().zip(0..).collect()))
            .collect();

        let direct_bits = (usize::BITS - (raw.states.len() - 1).leading_zeros()) as u8;
        Ok(Self {
            known: Known::load(&block_names, &blocks)?,
            version: raw.version,
            protocol: raw.protocol,
            data_version: raw.data_version,
            packets,
            blocks,
            items,
            flags: raw.states.iter().map(|s| s.0).collect(),
            emission: raw.states.iter().map(|s| s.1).collect(),
            dampening: raw.states.iter().map(|s| s.2).collect(),
            fluid: raw.states.iter().map(|s| s.3).collect(),
            fluid_level: raw.states.iter().map(|s| s.4).collect(),
            hardness: raw.states.iter().map(|s| s.5).collect(),
            shape: raw.states.iter().map(|s| s.6).collect(),
            block_of,
            sturdy: raw.states.iter().map(|s| s.7).collect(),
            shapes: raw.shapes,
            direct_bits,
            synced: raw.synced,
            tags: raw.tags,
            recipes: raw.recipes,
            smelting: raw.smelting,
            loot,
            tables,
            entities: raw.entities,
            fields: raw.fields,
            enchantments: raw.enchantments,
            effects: raw.effects,
            potions: raw.potions,
            damage: raw.damage,
            worldgen: raw.worldgen,
            block_names,
            item_names,
            registry_ids,
            registries: raw.registries,
        })
    }

    #[inline]
    pub fn block(&self, state: u16) -> &Block {
        &self.blocks[usize::from(self.block_of[usize::from(state)])]
    }

    #[inline]
    pub fn has(&self, state: u16, flag: u16) -> bool {
        self.flags[usize::from(state)] & flag != 0
    }

    #[inline]
    pub fn is_air(&self, state: u16) -> bool {
        self.has(state, state_flags::AIR)
    }

    /// Kollisionsboxen relativ zur Blockecke.
    #[inline]
    pub fn collision(&self, state: u16) -> &[[f32; 6]] {
        &self.shapes[usize::from(self.shape[usize::from(state)])]
    }

    /// Fuellt der Block seine Zelle fuer Bewegungen vollstaendig aus?
    pub fn is_full_cube(&self, state: u16) -> bool {
        self.collision(state) == [[0.0, 0.0, 0.0, 1.0, 1.0, 1.0]]
    }

    /// Traegt diese Seite (0 unten, 1 oben, 2 Nord, 3 Sued, 4 West, 5 Ost) andere Bloecke?
    #[inline]
    pub fn is_sturdy(&self, state: u16, face: usize) -> bool {
        self.sturdy[usize::from(state)] >> face & 1 != 0
    }

    /// Traegt die Mitte dieser Seite, etwa eine Fackel?
    #[inline]
    pub fn supports_center(&self, state: u16, face: usize) -> bool {
        self.sturdy[usize::from(state)] >> (6 + face) & 1 != 0
    }

    /// Traegt der Rand dieser Seite, etwa eine Schiene?
    #[inline]
    pub fn supports_rigid(&self, state: u16, face: usize) -> bool {
        self.sturdy[usize::from(state)] >> (12 + face) & 1 != 0
    }

    /// Wert einer Eigenschaft, etwa `prop(state, "facing")`.
    pub fn prop(&self, state: u16, name: &str) -> Option<&str> {
        let block = self.block(state);
        let property = block.props.iter().find(|p| &*p.name == name)?;
        let index = (state - block.first_state) / property.stride.max(1) % property.values.len() as u16;
        Some(&property.values[usize::from(index)])
    }

    /// Setzt eine Eigenschaft. Fehlt sie oder der Wert, bleibt der Zustand gleich.
    pub fn with(&self, state: u16, name: &str, value: &str) -> u16 {
        let block = self.block(state);
        let Some(property) = block.props.iter().find(|p| &*p.name == name) else { return state };
        let Some(target) = property.values.iter().position(|v| &**v == value) else { return state };
        let current = (state - block.first_state) / property.stride.max(1) % property.values.len() as u16;
        state - current * property.stride + target as u16 * property.stride
    }

    /// Uebernimmt gemeinsame Eigenschaften, etwa beim Wechsel einer Blockvariante.
    pub fn copy_props(&self, from: u16, to: u16) -> u16 {
        self.block(from)
            .props
            .iter()
            .fold(to, |state, p| self.prop(from, &p.name).map_or(state, |value| self.with(state, &p.name, value)))
    }

    pub fn block_id(&self, name: &str) -> Option<u16> {
        match name.contains(':') {
            true => self.block_names.get(name).copied(),
            false => self.block_names.get(format!("minecraft:{name}").as_str()).copied(),
        }
    }

    pub fn item_id(&self, name: &str) -> Option<i32> {
        match name.contains(':') {
            true => self.item_names.get(name).copied(),
            false => self.item_names.get(format!("minecraft:{name}").as_str()).copied(),
        }
    }

    pub fn item(&self, id: i32) -> &Item {
        self.items.get(id as usize).unwrap_or(&self.items[0])
    }

    /// Umkehrung von [`Self::parse_state`], nennt nur vom Grundzustand Abweichendes.
    pub fn describe(&self, state: u16) -> String {
        let block = self.block(state);
        let differs = |p: &&Property| self.prop(state, &p.name) != self.prop(block.default_state, &p.name);
        let props: Vec<String> = block
            .props
            .iter()
            .filter(differs)
            .map(|p| format!("{}={}", p.name, self.prop(state, &p.name).unwrap_or_default()))
            .collect();
        if props.is_empty() { block.name.to_string() } else { format!("{}[{}]", block.name, props.join(",")) }
    }

    /// Liest `stone` oder `minecraft:oak_log[axis=x]`.
    pub fn parse_state(&self, text: &str) -> Option<u16> {
        let (name, props) = match text.split_once('[') {
            Some((name, props)) => (name, props.strip_suffix(']')?),
            None => (text, ""),
        };
        let block = &self.blocks[usize::from(self.block_id(name)?)];
        let mut state = block.default_state;
        for pair in props.split(',').filter(|p| !p.trim().is_empty()) {
            let (key, value) = pair.split_once('=')?;
            let property = block.props.iter().find(|p| &*p.name == key.trim())?;
            property.values.iter().find(|v| &***v == value.trim())?;
            state = self.with(state, key.trim(), value.trim());
        }
        Some(state)
    }

    /// Kennung einer eingebauten oder synchronisierten Registry.
    pub fn registry_id(&self, registry: &str, entry: &str) -> Option<i32> {
        self.registry_ids.get(registry)?.get(entry).copied()
    }

    /// Alle Eintraege einer Registry, der Index ist die Kennung.
    pub fn registry(&self, name: &str) -> &[String] {
        match self.synced.iter().find(|(n, _)| n == name) {
            Some((_, entries)) => entries,
            None => self.registries.get(name).map_or(&[], Vec::as_slice),
        }
    }

    /// Kennung einer Statuswirkung, etwa `speed`.
    pub fn effect_id(&self, name: &str) -> Option<i32> {
        self.effects.iter().position(|e| e.name == short(name)).map(|id| id as i32)
    }

    /// Umkehrung von [`Self::registry_id`].
    pub fn registry_name(&self, registry: &str, id: i32) -> Option<&str> {
        self.registry(registry).get(usize::try_from(id).ok()?).map(String::as_str)
    }

    pub fn tag(&self, registry: &str, tag: &str) -> &[i32] {
        self.tags.get(registry).and_then(|t| t.get(tag)).map_or(&[], Vec::as_slice)
    }

    /// Blocktag als Bitmenge, `name` ohne `minecraft:`.
    pub fn block_set(&self, name: &str) -> BlockSet {
        let mut set = BlockSet::default();
        for id in self.tag("minecraft:block", &format!("minecraft:{name}")) {
            set.insert(*id as u16);
        }
        set
    }

    pub fn loot_table(&self, state: u16) -> Option<&LootTable> {
        self.loot[usize::from(self.block_of[usize::from(state)])].as_ref()
    }

    /// Breite und Hoehe der Entitaetsart.
    pub fn entity_size(&self, kind: i32) -> (f32, f32) {
        self.entities.get(kind as usize).map_or((0.25, 0.25), |e| (e.width, e.height))
    }

    /// Beutetabelle nach Namen, etwa `chests/igloo_chest`.
    pub fn named_loot(&self, name: &str) -> Option<&LootTable> {
        self.tables.get(short(name))
    }

    /// Platz und Uebertragungsart eines Merkmals wie `Sheep.DATA_WOOL_ID`.
    pub fn field(&self, name: &str) -> Option<(u8, i32)> {
        self.fields.get(name).copied()
    }
}

pub fn short(name: &str) -> &str {
    name.strip_prefix("minecraft:").unwrap_or(name)
}

static DATA: OnceLock<GameData> = OnceLock::new();

/// Global geladene Spieldaten. Vor dem ersten Aufruf muss [`init`] gelaufen sein.
#[inline]
pub fn data() -> &'static GameData {
    DATA.get().expect("Spieldaten sind noch nicht geladen")
}

/// Laedt die Datendatei einmalig fuer den gesamten Prozess.
pub fn init(path: &Path) -> Result<&'static GameData, String> {
    if let Some(data) = DATA.get() {
        return Ok(data);
    }
    let data = GameData::build(load(path)?)?;
    Ok(DATA.get_or_init(|| data))
}

pub fn load(path: &Path) -> Result<RawData, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_reader(BufReader::new(GzDecoder::new(BufReader::new(file))))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Schreibt erst in eine Nebendatei, damit ein Abbruch keine halbe Datei hinterlaesst.
pub fn save(raw: &RawData, path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(error)?;
    }
    let temporary = path.with_extension("tmp");
    let mut out = GzEncoder::new(BufWriter::new(File::create(&temporary).map_err(error)?), Compression::new(6));
    serde_json::to_writer(&mut out, raw).map_err(|e| e.to_string())?;
    out.finish().and_then(|mut w| w.flush()).map_err(error)?;
    fs::rename(&temporary, path).map_err(error)
}
