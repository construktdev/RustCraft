//! Animals and monsters: behavior, movement, combat and interaction with players.

use rc_data::loot::{self, LootContext};
use rc_data::{Rng, data};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::{ChunkPos, ItemStack};

use crate::bees::Forager;
use crate::blocks::Hazard;
use crate::boss::Craft;
use crate::combat::Blame;
use crate::effects::Effect;
use crate::ender::Ender;
use crate::entity::{Entity, Kind};
use crate::fiends::Fiend;
use crate::folk::Folk;
use crate::missiles::{Arrow, Missile};
use crate::motion::Aabb;
use crate::packets::{self, Buf, Meta};
use crate::paths::Walker;
use crate::piglins::Hoard;
use crate::play::Aim;
use crate::player::{GameMode, MAX_AIR, Relay};
use crate::raid::Band;
use crate::server::Server;
use crate::spears::{Joust, armory};
use crate::species::{self, Attack, CREATURE, GROUPS, Gait, MISC, Species, Temper};
use crate::stats::Criterion;
use crate::tame::{Bond, Rope};
use crate::tribes::Tribe;
use crate::vibrations::frequency;
use crate::world::Pid;

/// Sound categories for monsters and animals
const HOSTILE: i32 = 5;
const NEUTRAL: i32 = 6;
/// Timers with one-second accuracy, in ticks
const CHILDHOOD: i32 = 24_000;
const PAUSE: i32 = 6_000;
const LOVE: i32 = 600;
/// Falling over and disappearing
pub const DYING: i32 = 20;
/// A hit protects from further ones for this long.
const PROTECTED: u32 = 10;
/// A player counts as the victor for this long after their last hit.
const CREDIT: u64 = 100;
/// Swelling of a creeper until the bang
const FUSE: i32 = 30;
/// Without players within this distance the behavior rests.
const AWAKE: f64 = 72.0;

#[derive(Clone)]
pub struct Mob {
    pub species: &'static Species,
    pub health: f32,
    /// Below 0 a young animal, above 0 the pause until the next mating
    pub growth: i32,
    pub love: i32,
    pub fire: i32,
    pub air: i32,
    /// Never disappears on its own.
    pub kept: bool,
    /// Appearance, for sheep the wool color
    pub look: i32,
    pub sheared: bool,
    pub size: i32,
    /// Ticks until the next egg
    pub egg: i32,
    pub held: ItemStack,

    /// Dead for this many ticks, 0 = alive
    pub dying: i32,
    pub hurt_at: Option<u32>,
    pub last_damage: f32,
    /// Last player who injured it
    pub credit: Option<(String, u64)>,
    /// Whoever injured it last, and when
    pub attacker: Option<(i32, u64)>,
    pub target: Option<i32>,
    /// A peaceful creature stays angry for this long.
    pub anger: i32,
    pub cooldown: i32,
    pub swell: i32,
    pub swelling: bool,
    /// Struck by lightning, its explosion is twice as strong.
    pub charged: bool,
    pub path: Vec<BlockPos>,
    /// Target in the water or in the air
    pub goal: Option<[f64; 3]>,
    pub pace: f64,
    /// Where the rider wants to go, and how fast
    pub errand: Option<([f64; 3], f64)>,
    /// Movement in the last tick
    pub stride: [f64; 3],
    pub joust: Joust,
    /// Look for a new path at this time at the earliest
    pub repath: u32,
    pub panic: i32,
    pub mating: i32,
    pub head: f32,
    /// What it looks at and for how much longer
    pub gaze: Option<([f64; 3], i32)>,
    pub idle: i32,
    pub voice: i32,
    pub fall: f64,
    pub blocked: bool,
    pub stuck: i32,
    pub hop: i32,
    /// The appearance has changed.
    pub dirty: bool,

    /// Relationship to its owner, saddle and luggage
    pub bond: Bond,
    pub rope: Rope,
    /// Given name in its network form
    pub name: Option<Nbt>,
    /// On its way to its owner
    pub trailing: bool,
    /// Ticks of weakness left, the first half of a cure
    pub weak: i32,
    /// Ticks for which bane of arthropods slows it down
    pub lame: i32,
    /// Profession, offers and acquaintances of villagers and traders
    pub folk: Option<Box<Folk>>,
    /// Membership in a patrol or a raid
    pub band: Option<Box<Band>>,
    /// State of a boss or a spellcaster
    pub craft: Craft,
    /// State of a creature of the Nether
    pub fiend: Fiend,
    /// State of a creature of the End
    pub ender: Ender,
    /// Belongings of a piglin
    pub hoard: Hoard,
    pub tribe: Tribe,
    /// Ticks a skeleton horse has been waiting for a victim, `None` if it is not a trap
    pub trap: Option<i32>,
    /// State of a bee
    pub forager: Forager,
    /// Ticks since it last saw its target
    pub lost: i32,
}

impl std::fmt::Debug for Mob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} health)", self.species.name, self.health)
    }
}

/// A living target, player or mob
#[derive(Clone, Copy)]
pub struct Creature {
    pub id: i32,
    pub pos: [f64; 3],
    pub body: Aabb,
    pub eyes: [f64; 3],
    pub player: Option<Pid>,
    pub index: Option<usize>,
}

/// Cause of damage that is not a player
#[derive(Clone, Copy)]
pub struct Foe {
    pub id: i32,
    pub pos: [f64; 3],
    pub name: &'static str,
}

pub fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt()
}

pub fn block_at(pos: [f64; 3]) -> BlockPos {
    BlockPos::new(pos[0].floor() as i32, pos[1].floor() as i32, pos[2].floor() as i32)
}

/// Turns `from` towards `to` by at most `limit` degrees.
pub fn turn(from: f32, to: f32, limit: f32) -> f32 {
    let delta = (to - from + 180.0).rem_euclid(360.0) - 180.0;
    from + delta.clamp(-limit, limit)
}

pub fn facing(from: [f64; 3], to: [f64; 3]) -> f32 {
    (to[2] - from[2]).atan2(to[0] - from[0]).to_degrees() as f32 - 90.0
}

impl Mob {
    pub fn new(species: &'static Species, rng: &mut Rng) -> Self {
        let held = match species.name {
            "skeleton" | "stray" | "bogged" | "parched" | "illusioner" => "bow",
            "pillager" => "crossbow",
            "vindicator" => "iron_axe",
            "wither_skeleton" => "stone_sword",
            "zombified_piglin" | "piglin" => "golden_sword",
            "piglin_brute" => "golden_axe",
            _ => "",
        };
        let mut mob = Self {
            species,
            health: species.health,
            growth: 0,
            love: 0,
            fire: 0,
            air: MAX_AIR,
            kept: false,
            look: 0,
            sheared: false,
            size: 1,
            egg: 6000 + rng.below(6000) as i32,
            held: data().item_id(held).map_or(ItemStack::EMPTY, |id| ItemStack::new(id, 1)),
            dying: 0,
            hurt_at: None,
            last_damage: 0.0,
            credit: None,
            attacker: None,
            target: None,
            anger: 0,
            cooldown: 0,
            swell: 0,
            swelling: false,
            charged: false,
            path: Vec::new(),
            goal: None,
            pace: 1.0,
            errand: None,
            stride: [0.0; 3],
            joust: Joust::default(),
            repath: 0,
            panic: 0,
            mating: 0,
            head: 0.0,
            gaze: None,
            idle: 0,
            voice: 0,
            fall: 0.0,
            blocked: false,
            stuck: 0,
            hop: 10,
            dirty: false,
            bond: Bond::new(species, rng),
            rope: Rope::default(),
            name: None,
            trailing: false,
            weak: 0,
            lame: 0,
            folk: Folk::new(species),
            band: None,
            craft: Craft::default(),
            fiend: Fiend::default(),
            ender: Ender::default(),
            hoard: Hoard::default(),
            tribe: Tribe::default(),
            trap: None,
            forager: Forager::default(),
            lost: 0,
        };
        mob.health = mob.max_health();
        mob.kept = mob.boss();
        mob
    }

    pub fn alive(&self) -> bool {
        self.dying == 0
    }

    pub fn baby(&self) -> bool {
        self.growth < 0
    }

    pub fn max_health(&self) -> f32 {
        match self.species.name {
            _ if self.species.gait == Gait::Hop => (self.size * self.size) as f32,
            _ if self.bond.vigor > 0.0 => self.bond.vigor,
            "wolf" if self.bond.tame => 40.0,
            _ => self.species.health,
        }
    }

    pub fn resize(&mut self, size: i32) {
        self.size = size.clamp(1, 16);
        self.health = self.max_health();
    }

    pub fn scale(&self) -> f64 {
        if self.species.gait == Gait::Hop {
            f64::from(self.size)
        } else if self.baby() {
            0.5
        } else {
            1.0
        }
    }

    pub fn dimensions(&self) -> (f64, f64) {
        (self.species.width * self.scale(), self.species.height * self.scale())
    }

    pub fn body(&self, pos: [f64; 3]) -> Aabb {
        if self.species.name == "shulker" {
            return self.ender.shell.body(pos, self.ender.shell.open);
        }
        let (width, height) = self.dimensions();
        Aabb::standing(pos, width, height)
    }

    pub fn eyes(&self, pos: [f64; 3]) -> [f64; 3] {
        [pos[0], pos[1] + self.species.eyes * self.scale(), pos[2]]
    }

    pub fn speed(&self) -> f64 {
        let base = match () {
            () if self.species.gait == Gait::Hop => 0.2 + 0.1 * f64::from(self.size),
            () if self.bond.pace > 0.0 => self.bond.pace,
            () => self.species.speed,
        };
        // Small zombies run.
        let quick = self.baby() && self.species.ageless();
        // Angry zombified piglins hurry.
        let base = base
            + match self.species.name {
                _ if self.target.is_none() || quick => 0.0,
                "zombified_piglin" => 0.05,
                "enderman" => 0.15,
                _ => 0.0,
            };
        base * self.chill() * self.pace * if quick { 1.5 } else { 1.0 } * if self.lame > 0 { 0.4 } else { 1.0 }
    }

    pub fn walker(&self) -> Walker {
        let (width, height) = self.dimensions();
        let (swims, treads) = (self.species.gait == Gait::Both, self.treads_lava());
        Walker { width, height, swims, treads, fireproof: self.species.fireproof, drop: 3 }
    }

    pub fn halt(&mut self) {
        self.path.clear();
        self.goal = None;
    }

    pub fn glows(&self) -> bool {
        self.band.as_ref().is_some_and(|band| band.glow > 0)
    }

    /// Is it invisible right now?
    pub fn unseen(&self) -> bool {
        self.folk.as_ref().is_some_and(|folk| folk.hidden)
    }

    pub fn resting(&self) -> bool {
        self.path.is_empty() && self.goal.is_none()
    }

    /// Everything clients need to know about the appearance.
    pub fn metadata(&self, id: i32) -> Buf {
        let data = data();
        // A value in the wrong form would disconnect the client, so better none at all.
        let place = |name: &str, form: i32| data.field(name).filter(|(_, f)| *f == form).map(|(index, _)| index);
        let burning = self.species.name == "blaze" && self.fiend.charged;
        let mut meta = Meta::new(id)
            .byte(0, u8::from(self.fire > 0 || burning) | u8::from(self.unseen()) << 5 | u8::from(self.glows()) << 6);
        if let Some(index) = place("LivingEntity.DATA_HEALTH_ID", 3) {
            meta = meta.float(index, self.health.max(0.0));
        }
        if let Some(index) = place("LivingEntity.DATA_LIVING_ENTITY_FLAGS", 0)
            && !self.held.is_empty()
        {
            meta = meta.byte(index, u8::from(self.joust.lowered.is_some()));
        }
        if let Some(index) = place("Mob.DATA_MOB_FLAGS_ID", 0) {
            meta = meta.byte(index, u8::from(self.target.is_some()) << 2);
        }
        if let Some(index) = self.species.baby {
            meta = meta.boolean(index, self.baby());
        }
        if let Some(variant) = self.species.variant {
            meta = meta.raw(variant.index, variant.form, variant.encode(self.species.name, self.look));
        }
        match self.species.name {
            "sheep" => {
                if let Some(index) = place("Sheep.DATA_WOOL_ID", 0) {
                    meta = meta.byte(index, self.look as u8 & 15 | u8::from(self.sheared) << 4);
                }
            }
            "villager" | "zombie_villager" => {
                let owner = if self.species.name == "villager" { "Villager" } else { "ZombieVillager" };
                if let Some((index, form)) = data.field(&format!("{owner}.DATA_VILLAGER_DATA")) {
                    let level = self.folk.as_ref().map_or(1, |folk| folk.level);
                    meta = meta.villager(index, form, [self.look & 0xFF, self.look >> 8 & 0xFF, level]);
                }
            }
            "creeper" => {
                if let Some(index) = place("Creeper.DATA_SWELL_DIR", 1) {
                    meta = meta.varint(index, if self.swelling { 1 } else { -1 });
                }
                if let Some(index) = place("Creeper.DATA_IS_POWERED", 8) {
                    meta = meta.boolean(index, self.charged);
                }
            }
            "mooshroom" => {
                if let Some(index) = place("MushroomCow.DATA_TYPE", 1) {
                    meta = meta.varint(index, self.look & 1);
                }
            }
            "spider" | "cave_spider" => {
                if let Some(index) = place("Spider.DATA_FLAGS_ID", 0) {
                    meta = meta.byte(index, u8::from(self.blocked));
                }
            }
            _ if self.species.gait == Gait::Hop => {
                if let Some(index) = place("AbstractCubeMob.ID_SIZE", 1) {
                    meta = meta.varint(index, self.size);
                }
            }
            _ => {}
        }
        if let Some(name) = &self.name {
            meta = meta.name(name);
        }
        meta = self.ender_fields(self.fiend_fields(self.craft_fields(self.folk_fields(self.bond_fields(meta)))));
        self.bee_fields(meta).finish()
    }

    pub fn store(&self, tag: Compound) -> Compound {
        let mut tag = tag
            .with("Health", self.health)
            .with("Age", self.growth)
            .with("InLove", self.love)
            .with("Fire", self.fire as i16)
            .with("Air", self.air as i16)
            .with("PersistenceRequired", self.kept)
            .with("Look", self.look)
            .with("Sheared", self.sheared)
            .with("Size", self.size)
            .with("EggLayTime", self.egg);
        self.bond.store(&mut tag);
        self.rope.store(&mut tag);
        if !self.held.is_empty() {
            tag.put("HandItem", self.held.to_nbt());
        }
        if self.charged {
            tag.put("powered", true);
        }
        if let Some(name) = &self.name {
            tag.put("CustomName", name.clone());
        }
        if let Some(folk) = &self.folk {
            folk.store(&mut tag);
        }
        if let Some(band) = &self.band {
            band.store(&mut tag);
        }
        self.craft.store(&mut tag);
        if let Some(drake) = &self.craft.drake {
            drake.store(&mut tag, self.dying);
        }
        self.fiend.store(&mut tag);
        self.ender.store(self.species.name, &mut tag);
        self.hoard.store(&mut tag);
        if let Some(waited) = self.trap {
            tag.put("SkeletonTrap", true).put("SkeletonTrapTime", waited);
        }
        if self.species.name == "bee" {
            self.forager.store(&mut tag);
        }
        if self.tribe.tabu {
            tag.put(if self.species.name == "hoglin" { "CannotBeHunted" } else { "CannotHunt" }, true);
        }
        tag
    }

    pub fn restore(species: &'static Species, tag: &Compound, rng: &mut Rng) -> Self {
        let mut mob = Self::new(species, rng);
        let int = |key: &str, other: i32| tag.int(key).map_or(other, |v| v as i32);
        mob.size = int("Size", 1).clamp(1, 16);
        mob.bond.restore(tag);
        mob.health = tag.double("Health").map_or(mob.max_health(), |v| v as f32).clamp(0.5, mob.max_health());
        mob.growth = int("Age", 0);
        mob.love = int("InLove", 0);
        mob.fire = int("Fire", 0);
        mob.air = int("Air", MAX_AIR);
        mob.kept = int("PersistenceRequired", 0) != 0;
        mob.look = int("Look", 0);
        mob.sheared = int("Sheared", 0) != 0;
        mob.egg = int("EggLayTime", mob.egg);
        mob.rope = Rope::restore(tag);
        let hand = tag.compound("HandItem").or_else(|| tag.compound("equipment")?.compound("mainhand"));
        if let Some(held) = hand {
            mob.held = ItemStack::from_nbt(held);
        }
        mob.charged = int("powered", 0) != 0;
        mob.name = tag.get("CustomName").cloned();
        if let Some(folk) = &mut mob.folk {
            folk.restore(tag);
        }
        mob.band = Band::restore(tag);
        mob.craft.restore(tag);
        mob.dying = int("DragonDeathTime", 0).max(0);
        mob.fiend.restore(tag);
        mob.ender.restore(tag);
        mob.hoard.restore(tag);
        mob.forager.restore(tag);
        mob.trap = (int("SkeletonTrap", 0) != 0).then(|| int("SkeletonTrapTime", 0));
        mob.tribe.tabu = int("CannotHunt", 0) != 0 || int("CannotBeHunted", 0) != 0;
        mob
    }
}

impl Server {
    // ---- Spawning --------------------------------------------------------------------

    /// Places a creature in the world with a random appearance that fits the area.
    pub fn spawn_mob(&mut self, species: &'static Species, pos: [f64; 3], set: impl FnOnce(&mut Mob)) -> Option<usize> {
        let mut mob = Mob::new(species, &mut self.rng);
        mob.look = self.natural_look(species, block_at(pos));
        if species.gait == Gait::Hop {
            mob.resize(1 << self.rng.below(3));
        }
        if let Some(weapon) = armory(species.name, self.level.difficulty, &mut self.rng) {
            mob.held = ItemStack::new(self.data.item_id(weapon).unwrap_or(0), 1);
        }
        self.outfit(&mut mob);
        set(&mut mob);
        if mob.species.name == "piglin" && mob.baby() {
            (mob.held, mob.hoard.plates) = (ItemStack::EMPTY, Default::default());
        }
        let yaw = if species.name == "shulker" { 0.0 } else { self.rng.f32() * 360.0 };
        mob.head = yaw;
        self.release_mob(mob, pos, [0.0; 3], yaw)
    }

    pub fn release_mob(&mut self, mob: Mob, pos: [f64; 3], velocity: [f64; 3], yaw: f32) -> Option<usize> {
        self.spawn_turned(Kind::Mob(Box::new(mob)), pos, velocity, yaw)
    }

    pub fn biome_name(&self, pos: BlockPos) -> &'static str {
        let biome = self.world.live(ChunkPos::of(pos)).map_or(0, |live| live.chunk.biome(pos.x, pos.y, pos.z));
        self.data.registry_name("minecraft:worldgen/biome", i32::from(biome)).unwrap_or("minecraft:plains")
    }

    pub fn biome_tagged(&self, pos: BlockPos, tag: &str) -> bool {
        let biome = self.world.live(ChunkPos::of(pos)).map_or(0, |live| live.chunk.biome(pos.x, pos.y, pos.z));
        let tag = format!("minecraft:{tag}");
        self.data.tag("minecraft:worldgen/biome", &tag).contains(&i32::from(biome))
    }

    pub fn natural_look(&mut self, species: &Species, pos: BlockPos) -> i32 {
        let pick = |registry: &str, name: &str| {
            data().registry_id(&format!("minecraft:{registry}"), &format!("minecraft:{name}")).unwrap_or(0)
        };
        let climate = |server: &Self, group: &str| match () {
            () if server.biome_tagged(pos, &format!("spawns_cold_variant_{group}")) => "cold",
            () if server.biome_tagged(pos, &format!("spawns_warm_variant_{group}")) => "warm",
            () => "temperate",
        };
        match species.name {
            "cow" | "pig" | "chicken" => pick(&format!("{}_variant", species.name), climate(self, "farm_animals")),
            "frog" => pick("frog_variant", climate(self, "frogs")),
            "wolf" => pick(
                "wolf_variant",
                match rc_data::short(self.biome_name(pos)) {
                    "snowy_taiga" => "ashen",
                    "old_growth_pine_taiga" => "black",
                    "old_growth_spruce_taiga" => "chestnut",
                    "grove" => "snowy",
                    "forest" => "woods",
                    biome if biome.contains("savanna") => "spotted",
                    biome if biome.contains("badlands") => "striped",
                    biome if biome.contains("jungle") => "rusty",
                    _ => "pale",
                },
            ),
            "sheep" => match self.rng.below(1000) {
                0..50 => 15,
                50..100 => 7,
                100..150 => 8,
                150..180 => 12,
                180..182 => 6,
                _ => 0,
            },
            "rabbit" => match self.rng.below(100) {
                dice if self.biome_tagged(pos, "spawns_white_rabbits") => {
                    if dice < 80 {
                        1
                    } else {
                        3
                    }
                }
                _ if self.biome_tagged(pos, "spawns_gold_rabbits") => 4,
                0..50 => 0,
                50..90 => 5,
                _ => 2,
            },
            "fox" => i32::from(self.biome_tagged(pos, "spawns_snow_foxes")),
            "tropical_fish" => {
                let [size, pattern, base, color] = [2, 6, 16, 16].map(|n| self.rng.below(n) as i32);
                size | pattern << 8 | base << 16 | color << 24
            }
            _ => species.variant.map_or(0, |variant| {
                let count = if variant.registry.is_empty() {
                    variant.count
                } else {
                    self.data.registry(variant.registry).len() as i32
                };
                self.rng.below(count.max(1) as u32) as i32
            }),
        }
    }

    // ---- Who is where ----------------------------------------------------------------

    pub fn creature(&self, id: i32) -> Option<Creature> {
        if let Some(index) = self.entities.by_id(id) {
            return self.mob_creature(index);
        }
        let pid = self.players.by_entity(id)?;
        let player = self.players.get(pid).filter(|p| p.present())?;
        Some(Creature { id, pos: player.pos, body: player.body(), eyes: player.eyes(), player: Some(pid), index: None })
    }

    /// The creature behind some damage, if it is still there.
    pub fn foe(&self, id: i32) -> Option<Foe> {
        let entity = self.entities.get(self.entities.by_id(id)?)?;
        let Kind::Mob(mob) = &entity.kind else { return None };
        Some(Foe { id, pos: entity.pos, name: mob.species.name })
    }

    pub fn mob_creature(&self, index: usize) -> Option<Creature> {
        let entity = self.entities.get(index)?;
        let Kind::Mob(mob) = &entity.kind else { return None };
        mob.alive().then(|| Creature {
            id: entity.id,
            pos: entity.pos,
            body: mob.body(entity.pos),
            eyes: mob.eyes(entity.pos),
            player: None,
            index: Some(index),
        })
    }

    /// Living creatures whose body touches this area.
    pub fn mobs_near(&self, area: Aabb) -> Vec<usize> {
        let (low, high) =
            (ChunkPos::at(area.min[0] - 2.0, area.min[2] - 2.0), ChunkPos::at(area.max[0] + 2.0, area.max[2] + 2.0));
        let mut out = Vec::new();
        for z in low.z..=high.z {
            for x in low.x..=high.x {
                let here = self.tracker.entities(ChunkPos::new(x, z)).iter().copied();
                out.extend(here.filter(|i| {
                    self.entities.get(*i).is_some_and(|e| match &e.kind {
                        Kind::Mob(mob) => mob.alive() && mob.body(e.pos).touches(&area),
                        _ => false,
                    })
                }));
            }
        }
        out
    }

    pub fn nearest_mob(&self, pos: [f64; 3], range: f64, fits: impl Fn(&Mob) -> bool) -> Option<Creature> {
        let area = Aabb::standing(pos, 0.0, 0.0).grown([range, range.min(8.0), range]);
        let near = self
            .mobs_near(area)
            .into_iter()
            .filter(|i| matches!(self.entities.get(*i).map(|e| &e.kind), Some(Kind::Mob(mob)) if fits(mob)));
        near.filter_map(|i| self.mob_creature(i))
            .filter(|c| distance(c.pos, pos) <= range)
            .min_by(|a, b| distance(a.pos, pos).total_cmp(&distance(b.pos, pos)))
    }

    pub fn nearest_player(
        &self,
        pos: [f64; 3],
        range: f64,
        fits: impl Fn(&crate::player::Player) -> bool,
    ) -> Option<(Pid, f64)> {
        self.players
            .locals()
            .filter(|(_, p)| p.present() && p.cell.is_some() && fits(p))
            .map(|(pid, p)| (pid, distance(p.pos, pos)))
            .filter(|(_, d)| *d <= range)
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    pub fn sees(&self, from: [f64; 3], to: [f64; 3]) -> bool {
        let length = distance(from, to);
        length < 1e-6 || {
            let aim = std::array::from_fn(|i| (to[i] - from[i]) / length);
            self.world.raycast(from, aim, length, Aim::Solid).is_none()
        }
    }

    /// Brightness for monsters and animals: sky light by time of day, and block light
    pub fn brightness(&self, pos: BlockPos) -> (i32, i32) {
        if pos.y > self.world.dim.max_y() {
            return (15, 0);
        }
        self.world.live(ChunkPos::of(pos)).map_or((0, 0), |live| {
            let (x, z) = (pos.x & 15, pos.z & 15);
            (i32::from(live.chunk.sky_light(x, pos.y, z)), i32::from(live.chunk.block_light(x, pos.y, z)))
        })
    }

    /// The night or a storm swallows this much sky light.
    pub fn darkness(&self) -> i32 {
        if !self.world.dim.has_weather() {
            // No sun ever rises here.
            return if self.world.dim.has_sky() { 15 } else { 0 };
        }
        let time = self.level.clock.rem_euclid(crate::level::DAY) as f64 / crate::level::DAY as f64;
        let sun = ((time - 0.25) * std::f64::consts::TAU).cos() * 2.0 + 0.5;
        let clear =
            (1.0 - f64::from(self.level.rain) * 5.0 / 16.0) * (1.0 - f64::from(self.level.thunder) * 5.0 / 16.0);
        ((1.0 - sun.clamp(0.0, 1.0) * clear) * 11.0) as i32
    }

    // ---- The tick of a creature ------------------------------------------------------

    /// `false` if it disappears.
    pub fn tick_mob(&mut self, index: usize, entity: &mut Entity) -> bool {
        let resting = Kind::Item { stack: ItemStack::EMPTY, delay: 0 };
        let Kind::Mob(mut mob) = std::mem::replace(&mut entity.kind, resting) else { return false };
        let before = entity.pos;
        let keep = self.live_on(index, entity, &mut mob);
        mob.stride = std::array::from_fn(|i| entity.pos[i] - before[i]);
        if keep && std::mem::take(&mut mob.dirty) {
            self.tracker.emit(entity.cell, &mob.metadata(entity.id));
        }
        entity.kind = Kind::Mob(mob);
        if keep {
            self.spring_trap(entity);
            self.rehome(index, entity);
            self.carry(entity);
            self.relay_mob(entity);
        }
        keep
    }

    pub fn live_on(&mut self, index: usize, entity: &mut Entity, mob: &mut Mob) -> bool {
        if entity.pos[1] < f64::from(self.world.dim.min_y() - 64) {
            return false;
        }
        if mob.dying > 0 && mob.species.name == "ender_dragon" {
            return self.soar(entity, mob);
        }
        if mob.dying > 0 {
            mob.dying += 1;
            if mob.species.name != "shulker" {
                self.travel(entity, mob, None);
            }
            if mob.dying <= DYING {
                return true;
            }
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 60));
            self.divide(entity, mob);
            return false;
        }
        let nearest = self.nearest_player(entity.pos, f64::INFINITY, |_| true).map(|(_, d)| d);
        if (entity.age + entity.id as u32).is_multiple_of(20) && self.fades(mob, nearest) {
            return false;
        }
        mob.idle = if nearest.is_some_and(|d| d < 32.0) { 0 } else { mob.idle + 1 };
        if mob.species.name == "ender_dragon" {
            return self.soar(entity, mob);
        }
        self.endure(entity, mob);
        if !mob.alive() {
            return true;
        }
        self.age(entity, mob);
        if self.decay(entity, mob) || !self.stalk(mob) {
            return false;
        }
        self.warm_up(entity, mob);
        self.bewitch(entity, mob);
        if !mob.alive() {
            return true;
        }
        if mob.species.name == "wither" {
            self.rage(index, entity, mob);
            self.murmur(entity, mob);
            return true;
        }
        if mob.species.name == "shulker" {
            self.lurk(entity, mob, nearest.is_some_and(|d| d < AWAKE));
            if !mob.sealed() {
                self.murmur(entity, mob);
            }
            return true;
        }
        if mob.species.name == "endermite" && !mob.kept && mob.ender.wither() {
            return false;
        }
        if mob.bond.leaping > 0 {
            mob.bond.leaping -= 1;
            mob.dirty |= mob.bond.leaping == 0;
        }
        mob.weak = (mob.weak - 1).max(0);
        mob.lame = (mob.lame - 1).max(0);
        if mob.folk.is_some() && !self.grow_old(entity, mob) {
            return false;
        }
        if self.driven(entity, mob) {
            self.murmur(entity, mob);
            return true;
        }
        self.buck(entity, mob);
        self.frolic(entity, mob);
        mob.cooldown = (mob.cooldown - 1).max(0);
        mob.panic = (mob.panic - 1).max(0);
        if mob.anger > 0 {
            mob.anger -= 1;
            if mob.anger == 0 && mob.species.temper != Temper::Hostile {
                mob.target = None;
                mob.dirty = true;
            }
        }
        let step = if nearest.is_some_and(|d| d < AWAKE) {
            if !self.think(index, entity, mob) {
                return false;
            }
            self.steer(entity, mob)
        } else {
            mob.halt();
            None
        };
        if !mob.alive() {
            return true;
        }
        if entity.vehicle.is_none() {
            self.tug(entity, mob);
            self.travel(entity, mob, step);
            self.jostle(index, entity, mob);
        }
        self.gaze(entity, mob);
        self.exclaim(entity, mob);
        self.murmur(entity, mob);
        true
    }

    /// Does this creature disappear because no player is nearby?
    pub fn fades(&mut self, mob: &Mob, nearest: Option<f64>) -> bool {
        let species = mob.species;
        if self.level.difficulty == 0 && species.menacing() {
            return true;
        }
        let Some(near) = nearest else { return false };
        if mob.kept
            || mob.ender.loot != 0
            || species.name == "shulker"
            || species.group == MISC
            || GROUPS[species.group].3 && !crate::spawning::stray(mob)
        {
            return false;
        }
        near > GROUPS[species.group].2 || mob.idle > 600 && near > 32.0 && self.rng.below(40) == 0
    }

    /// Growth, eggs, wool.
    pub fn age(&mut self, entity: &mut Entity, mob: &mut Mob) {
        if mob.growth != 0 {
            let grown = mob.growth == -1;
            // Small zombies stay small.
            if !(mob.baby() && mob.species.ageless()) {
                mob.growth -= mob.growth.signum();
            }
            mob.dirty |= grown;
        }
        if mob.love > 0 {
            mob.love -= 1;
            if mob.love % 10 == 0 {
                self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 18));
            }
        }
        match mob.species.name {
            "chicken" if !mob.baby() => {
                mob.egg -= 1;
                if mob.egg <= 0 {
                    mob.egg = 6000 + self.rng.below(6000) as i32;
                    let look = self.data.registry_name("minecraft:chicken_variant", mob.look).map(rc_data::short);
                    let egg = match look {
                        Some("cold") => "blue_egg",
                        Some("warm") => "brown_egg",
                        _ => "egg",
                    };
                    self.mob_sound("entity.chicken.egg", mob, entity.pos);
                    let item = ItemStack::new(self.data.item_id(egg).unwrap_or(0), 1);
                    self.spawn(Kind::Item { stack: item, delay: 10 }, entity.pos, [0.0, 0.1, 0.0]);
                }
            }
            "bee" => self.buzz(entity, mob),
            "sheep" if self.rng.below(if mob.baby() { 50 } else { 1000 }) == 0 && mob.target.is_none() => {
                let below = block_at(entity.pos).offset(0, -1, 0);
                if entity.ground && self.world.block(below) == self.data.known.grass_block {
                    self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 10));
                    if self.level.rules.mob_griefing {
                        self.world.place(below, self.data.known.dirt);
                    }
                    mob.dirty |= mob.sheared;
                    mob.sheared = false;
                    if mob.baby() {
                        mob.growth = (mob.growth + 1200).min(-1);
                    }
                }
            }
            _ => {}
        }
    }

    /// Fire, lava, water, sun and tight spots.
    pub fn endure(&mut self, entity: &mut Entity, mob: &mut Mob) {
        let species = mob.species;
        let (mut wet, mut lava, mut danger) = (false, false, Hazard::None);
        for block in mob.body(entity.pos).blocks() {
            let state = self.world.block(block);
            match self.data.fluid[usize::from(state)] {
                1 => wet = true,
                2 => lava = true,
                _ => {
                    let hazard = self.tables.of(self.data, state).hazard;
                    // A campfire without flames is harmless.
                    let cold = hazard == Hazard::Campfire && self.data.prop(state, "lit") == Some("false");
                    if hazard != Hazard::None && !cold {
                        danger = hazard;
                    }
                }
            }
        }
        if lava && !species.fireproof {
            self.ignite(mob, 300);
            self.wound(entity, mob, "lava", 4.0, None);
        }
        match danger {
            Hazard::Fire if !species.fireproof => {
                self.ignite(mob, 160);
                self.wound(entity, mob, "in_fire", 1.0, None);
            }
            Hazard::Campfire if !species.fireproof => _ = self.wound(entity, mob, "campfire", 1.0, None),
            Hazard::Cactus => _ = self.wound(entity, mob, "cactus", 1.0, None),
            Hazard::Berries if !matches!(species.name, "fox" | "bee") && entity.velocity != [0.0; 3] => {
                self.wound(entity, mob, "sweet_berry_bush", 1.0, None);
            }
            _ => {}
        }
        let eyes = block_at(mob.eyes(entity.pos));
        let raining = self.pours() && self.brightness(eyes).0 == 15;
        if (wet || raining) && mob.fire > 0 {
            mob.fire = 0;
            mob.dirty = true;
        }
        if mob.fire > 0 {
            if mob.fire % 20 == 0 && !lava {
                self.wound(entity, mob, "on_fire", 1.0, None);
            }
            mob.fire -= 1;
            mob.dirty |= mob.fire == 0;
        }
        let under = self.data.fluid[usize::from(self.world.block(eyes))] == 1;
        let choking = if species.gait == Gait::Swim && species.name != "dolphin" {
            !wet
        } else {
            // There is air to breathe in a bubble column.
            under && !species.breathes_water() && self.world.block_id_at(eyes) != self.tables.bubbles
        };
        if choking {
            mob.air -= 1;
            if mob.air <= -20 {
                mob.air = 0;
                self.wound(entity, mob, "drown", if under { 2.0 } else { 1.0 }, None);
            }
        } else {
            mob.air = MAX_AIR;
        }
        let day = self.world.dim.has_weather() && self.level.is_day();
        // A helmet keeps the sun off.
        let shaded = !mob.hoard.plates[0].is_empty();
        if species.burns_in_sun && !shaded && mob.fire == 0 && !wet && !raining && day {
            let sky = self.brightness(eyes).0;
            if sky == 15 && self.rng.f32() * 30.0 < 1.2 {
                self.ignite(mob, 160);
            }
        }
        if species.dreads_water() && (wet || raining) {
            self.wound(entity, mob, "drown", 1.0, None);
        }
        let solid = self.data.has(self.world.block(eyes), rc_data::state_flags::SUFFOCATING);
        if solid && (entity.age + entity.id as u32).is_multiple_of(10) {
            self.wound(entity, mob, "in_wall", 1.0, None);
        }
    }

    pub fn ignite(&self, mob: &mut Mob, ticks: i32) {
        if !mob.species.fireproof {
            mob.dirty |= mob.fire == 0;
            mob.fire = mob.fire.max(ticks);
        }
    }

    // ---- Behavior --------------------------------------------------------------------

    /// Decides what happens next. `false` if it dissolves in the process.
    pub fn think(&mut self, index: usize, entity: &mut Entity, mob: &mut Mob) -> bool {
        let clock = entity.age.wrapping_add(entity.id as u32);
        if mob.bond.sits {
            mob.halt();
            return true;
        }
        if self.slumber(entity, mob) {
            return true;
        }
        if let Some((goal, pace)) = mob.errand.take() {
            self.go(entity, mob, goal, pace);
            return true;
        }
        if self.marvel(entity, mob) {
            return true;
        }
        self.triumph(mob);
        if self.glower(entity, mob) {
            return true;
        }
        if clock.is_multiple_of(10) {
            self.choose_target(entity, mob);
        }
        if self.recoil(entity, mob) {
            return true;
        }
        if self.covet(entity, mob) {
            return true;
        }
        let foe = mob.target.and_then(|id| self.creature(id));
        if mob.target.is_some() && foe.is_none() {
            mob.target = None;
            mob.dirty = true;
            mob.halt();
        }
        if let Some(foe) = foe {
            return self.fight(entity, mob, foe);
        }
        self.stand_down(mob);
        self.cool_off(mob);
        if mob.swelling || mob.swell > 0 {
            mob.dirty |= mob.swelling;
            mob.swelling = false;
            mob.swell = (mob.swell - 1).max(0);
        }
        if self.cower(entity, mob) || self.revel(entity, mob) {
            return true;
        }
        if mob.panic > 0 {
            if mob.resting() {
                let goal = self.stroll_goal(entity.pos, 5, None);
                self.go(entity, mob, goal, mob.species.flight);
            }
            return true;
        }
        if clock.is_multiple_of(10)
            && let Some(threat) = self.threat(entity, mob)
        {
            let goal = self.stroll_goal(entity.pos, 14, Some(threat));
            mob.repath = 0;
            self.go(entity, mob, goal, mob.species.flight);
            return true;
        }
        if mob.love > 0 && self.court(index, entity, mob) || self.roam(entity, mob) {
            return true;
        }
        if mob.folk.is_some() && self.dwell(entity, mob) {
            return true;
        }
        if mob.band.is_some() && self.march(entity, mob) {
            return true;
        }
        if self.attend(entity, mob) {
            return true;
        }
        if !mob.species.food.is_empty() && mob.species.name != "hoglin" && clock.is_multiple_of(5) {
            let food = &mob.species.food;
            let tempting = |p: &crate::player::Player| {
                [false, true].iter().any(|offhand| food.contains(&p.hand(*offhand).id) && !p.hand(*offhand).is_empty())
            };
            if let Some((pid, away)) = self.nearest_player(entity.pos, 10.0, tempting) {
                let to = self.players[pid].pos;
                mob.gaze = Some((self.players[pid].eyes(), 20));
                if away < 2.5 {
                    mob.halt();
                } else {
                    self.go(entity, mob, to, mob.species.tempted);
                }
                return true;
            }
        }
        if mob.baby() && !mob.species.ageless() && clock.is_multiple_of(20) {
            let name = mob.species.name;
            let (near, far) = if name == "hoglin" { (5.0, 16.0) } else { (3.0, 8.0) };
            let parent = self.nearest_mob(entity.pos, far, |other| other.species.name == name && !other.baby());
            if let Some(parent) = parent.filter(|p| distance(p.pos, entity.pos) > near) {
                self.go(entity, mob, parent.pos, mob.species.tempted);
                return true;
            }
        }
        if mob.species.name == "bee"
            && let Some(stays) = self.forage(entity, mob)
        {
            return stays;
        }
        let restless = match mob.species.gait {
            _ if mob.species.name == "strider" => 60,
            Gait::Fly => 10,
            Gait::Swim => 40,
            _ => 120,
        };
        if mob.resting() && self.rng.below(restless) == 0 && mob.idle < 100 {
            if mob.species.name == "ghast" {
                self.drift_about(entity, mob);
                return true;
            }
            let goal = self.stroll_goal(entity.pos, 10, None);
            self.go(entity, mob, goal, mob.species.stroll);
        }
        true
    }

    pub fn choose_target(&mut self, entity: &Entity, mob: &mut Mob) {
        if self.feud(entity, mob) {
            return;
        }
        let species = mob.species;
        let eyes = mob.eyes(entity.pos);
        if let Some(foe) = mob.target.and_then(|id| self.creature(id)) {
            let harmless = foe.player.is_some_and(|pid| !self.players[pid].mode.mortal() || self.level.difficulty == 0);
            // Out of sight for a while is out of mind, for angry ones it takes longer.
            mob.lost = if self.sees(eyes, foe.eyes) { 0 } else { mob.lost + 10 };
            let harmless = harmless || mob.lost > if mob.anger > 0 { 300 } else { 60 };
            if !harmless && distance(foe.pos, entity.pos) <= species.sight * 1.2 {
                return;
            }
            (mob.target, mob.lost) = (None, 0);
            mob.dirty = true;
        }
        if species.attack == Attack::None || mob.baby() && !species.monster() || mob.forager.stung {
            return;
        }
        let mut found = None;
        let seeks = match species.name {
            // Spiders only hunt in the dark.
            "spider" | "cave_spider" => {
                let (sky, block) = self.brightness(block_at(eyes));
                (sky - self.darkness()).max(block) < 12
            }
            _ => species.temper == Temper::Hostile,
        };
        if self.level.difficulty > 0 && seeks {
            found = self.noticed(entity, mob).map(|pid| self.players[pid].entity);
        }
        // Tame wolves leave everything but skeletons alone, tame cats hunt nothing at all.
        let tame = mob.bond.tame;
        if found.is_none() && !species.prey.is_empty() && (!tame || species.name == "wolf") && self.rng.below(10) == 0 {
            let prey = self.nearest_mob(entity.pos, species.sight, |other| {
                species.prey.contains(&other.species.name) && (!tame || other.species.undead)
            });
            found = prey.filter(|prey| self.sees(eyes, prey.eyes)).map(|prey| prey.id);
        }
        if found.is_some() {
            mob.target = found;
            mob.dirty = true;
            mob.repath = 0;
        }
    }

    /// Nearest player this creature sees and would attack
    pub fn noticed(&self, entity: &Entity, mob: &Mob) -> Option<Pid> {
        if self.level.difficulty == 0 {
            return None;
        }
        let (name, sight, eyes) = (mob.species.name, mob.species.sight, mob.eyes(entity.pos));
        let flat = matches!(name, "ghast" | "slime" | "magma_cube");
        let seen = |p: &crate::player::Player| {
            let hidden = if p.effects.level("invisibility") > 0 {
                0.1
            } else if p.sneaking {
                0.8
            } else {
                1.0
            };
            p.mode.mortal()
                && distance(p.pos, entity.pos) <= sight * hidden
                && mob.overlooks(entity.pos, &p.body())
                && !(name == "piglin" && self.gilded(p))
                && !(flat && (p.pos[1] - entity.pos[1]).abs() > 4.0)
                && self.sees(eyes, p.eyes())
        };
        self.nearest_player(entity.pos, sight, seen).map(|(pid, _)| pid)
    }

    pub fn threat(&self, entity: &Entity, mob: &Mob) -> Option<[f64; 3]> {
        if mob.bond.tame {
            return None;
        }
        mob.species.fears.iter().find_map(|(name, range)| {
            if *name == "player" {
                let calm = |p: &crate::player::Player| p.mode.mortal() && !(p.sneaking && mob.species.name == "fox");
                let (pid, _) = self.nearest_player(entity.pos, *range, calm)?;
                // Food in the hand takes away their shyness.
                let trusted = mob.species.food.contains(&self.players[pid].hand(false).id);
                return (!trusted).then(|| self.players[pid].pos);
            }
            self.nearest_mob(entity.pos, *range, |other| other.species.name == *name).map(|c| c.pos)
        })
    }

    /// Random place nearby, away from `threat` if desired.
    pub fn stroll_goal(&mut self, pos: [f64; 3], range: i32, threat: Option<[f64; 3]>) -> [f64; 3] {
        let mut best = (f64::NEG_INFINITY, pos);
        for _ in 0..6 {
            let mut spread = |r: i32| f64::from(self.rng.below(2 * r as u32 + 1) as i32 - r);
            let goal = [pos[0] + spread(range), pos[1] + spread(range.min(7)), pos[2] + spread(range)];
            let block = block_at(goal);
            let floor = (0..12).map(|d| block.offset(0, -d, 0)).find(|p| {
                !self.data.collision(self.world.block(*p)).is_empty()
                    || self.data.fluid[usize::from(self.world.block(*p))] != 0
            });
            // Land is preferred over water.
            let dry = floor.is_some_and(|p| self.data.fluid[usize::from(self.world.block(p))] == 0);
            let score = threat.map_or(self.rng.f64(), |t| distance(goal, t)) + if dry { 4.0 } else { 0.0 };
            if score > best.0 {
                best = (score, goal);
            }
        }
        best.1
    }

    /// Sets off. It only looks for new paths occasionally.
    pub fn go(&mut self, entity: &Entity, mob: &mut Mob, to: [f64; 3], pace: f64) {
        if entity.vehicle.is_some() && self.on_horseback(entity) {
            self.advance(entity, mob, to);
            return;
        }
        mob.pace = pace;
        let wet = self.data.fluid[usize::from(self.world.block(block_at(entity.pos)))] == 1;
        match mob.species.gait {
            Gait::Fly | Gait::Swim => {
                mob.goal = Some(to);
                return;
            }
            Gait::Both if wet => {
                mob.goal = Some(to);
                return;
            }
            Gait::Hop => {
                mob.goal = Some(to);
                return;
            }
            _ => mob.goal = None,
        }
        if entity.age < mob.repath || self.routes == 0 {
            return;
        }
        self.routes -= 1;
        mob.repath = entity.age + 10 + self.rng.below(10);
        let walker = mob.walker();
        let from = block_at([entity.pos[0], entity.pos[1] + 0.1, entity.pos[2]]);
        let Some(from) = self.world.footing(&self.tables, &walker, from) else { return };
        let mut goal = block_at([to[0], to[1] + 0.1, to[2]]);
        // A target in the air means the ground below it.
        for _ in 0..8 {
            if walker.treads && self.world.data.fluid[usize::from(self.world.block(goal))] == 2 {
                break;
            }
            if !self.data.collision(self.world.block(goal.offset(0, -1, 0))).is_empty() {
                break;
            }
            goal = goal.offset(0, -1, 0);
        }
        mob.path = self.world.route(&self.tables, &walker, from, goal);
        if mob.path.last().is_none_or(|end| *end != goal) {
            // Unreachable targets cost the most, so check less often.
            mob.repath += 20;
        }
        mob.path.reverse();
        mob.stuck = 0;
    }

    /// Looks for a partner. `true` as long as it is busy.
    pub fn court(&mut self, _index: usize, entity: &mut Entity, mob: &mut Mob) -> bool {
        let name = mob.species.name;
        let fits = |other: &Mob| {
            other.love > 0
                && (other.species.name == name
                    || matches!((name, other.species.name), ("horse", "donkey") | ("donkey", "horse")))
        };
        let Some(partner) = self.nearest_mob(entity.pos, 8.0, fits) else { return false };
        mob.gaze = Some((partner.eyes, 10));
        self.go(entity, mob, partner.pos, if name == "hoglin" { 0.6 } else { 1.0 });
        if distance(partner.pos, entity.pos) > 3.0 {
            mob.mating = 0;
            return true;
        }
        mob.mating += 1;
        if mob.mating < 60 {
            return true;
        }
        let Some(Kind::Mob(other)) = partner.index.and_then(|i| self.entities.get_mut(i)).map(|e| &mut e.kind) else {
            return false;
        };
        let theirs = (other.look, other.species.name, other.bond.clone());
        for one in [&mut *mob, &mut **other] {
            (one.love, one.mating, one.growth) = (0, 0, PAUSE);
        }
        let kind = if theirs.1 == name { mob.species } else { species::by_name("mule").unwrap_or(mob.species) };
        let look = if self.rng.below(2) == 0 { mob.look } else { theirs.0 };
        let bond = mob.bond.clone();
        self.spawn_mob(kind, entity.pos, |child| {
            child.growth = -CHILDHOOD;
            child.look =
                if child.species.variant.is_some() || matches!(name, "sheep" | "mooshroom") { look } else { 0 };
            child.kept = true;
            child.bond.inherit(&bond, &theirs.2);
            child.health = child.max_health();
        });
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 18));
        if let Some((pid, _)) = self.nearest_player(entity.pos, 16.0, |_| true) {
            let reward = 1 + self.rng.below(7) as i32;
            self.give_experience(pid, reward);
            self.count(pid, Criterion::Custom("animals_bred"), 1);
        }
        true
    }

    // ---- Attack ----------------------------------------------------------------------

    pub fn fight(&mut self, entity: &mut Entity, mob: &mut Mob, foe: Creature) -> bool {
        let eyes = mob.eyes(entity.pos);
        let away = distance(foe.pos, entity.pos);
        let visible = self.sees(eyes, foe.eyes);
        mob.gaze = Some((foe.eyes, 10));
        if mob.species.attack == Attack::Melee && self.joust(entity, mob, &foe, visible) {
            return true;
        }
        // Whoever holds a crossbow uses it.
        let crossbow = mob.species.name == "piglin" && self.data.item(mob.held.id).short_name() == "crossbow";
        if mob.species.name == "zombified_piglin" && visible {
            // Calls the others again and again.
            mob.fiend.timer -= 1;
            if mob.fiend.timer <= 0 {
                if mob.fiend.timer < 0 {
                    self.summon_kin(entity, mob, foe.id);
                }
                mob.fiend.timer = 80 + self.rng.below(41) as i32;
            }
        }
        let range = if crossbow { 8.0 } else { 15.0 };
        if crossbow {
            let charged = visible && away < range && mob.cooldown > 30;
            mob.dirty |= charged != mob.fiend.charged;
            mob.fiend.charged = charged;
        }
        match if crossbow { Attack::Bow } else { mob.species.attack } {
            Attack::Embers => self.salvo(entity, mob, &foe, visible),
            Attack::Fireball => self.bombard(entity, mob, &foe, visible),
            Attack::Swell => {
                let near = visible && away < if mob.swelling { 7.0 } else { 3.0 };
                if near != mob.swelling {
                    mob.swelling = near;
                    mob.dirty = true;
                    if near {
                        self.mob_sound("entity.creeper.primed", mob, entity.pos);
                    }
                }
                mob.swell = (mob.swell + if near { 1 } else { -1 }).max(0);
                if mob.swell >= FUSE {
                    let [x, y, z] = entity.pos;
                    let breaks = self.level.rules.mob_griefing;
                    let culprit = Foe { id: entity.id, pos: entity.pos, name: mob.species.name };
                    let power = if mob.charged { 6.0 } else { 3.0 };
                    self.blast([x, y, z], power, Blame::Mob(culprit), breaks, false);
                    return false;
                }
                if near {
                    mob.halt();
                } else {
                    self.go(entity, mob, foe.pos, 1.0);
                }
            }
            Attack::Bow if visible && away < range => {
                mob.halt();
                if away < 5.0 {
                    // Keeps its distance instead of getting beaten up.
                    let back = std::array::from_fn(|i| entity.pos[i] * 2.0 - foe.pos[i]);
                    self.go(entity, mob, back, if crossbow { 0.75 } else { 1.0 });
                }
                if mob.cooldown == 0 {
                    self.shoot(entity, mob, &foe);
                    mob.cooldown = match self.level.difficulty {
                        _ if crossbow => 45 + self.rng.below(20) as i32,
                        3 => 40,
                        _ => 60,
                    };
                }
            }
            Attack::Spell => self.conjure(entity, mob, &foe, visible),
            Attack::Beam => self.focus(entity, mob, &foe, visible),
            Attack::Brew if visible && away < 10.0 => {
                mob.halt();
                if mob.cooldown == 0 {
                    self.brew(entity, mob, &foe, away);
                    mob.cooldown = 60;
                }
            }
            _ => {
                let reach = if mob.species.gait == Gait::Hop { 0.1 } else { 0.83 };
                let area = mob.body(entity.pos).grown([reach, 0.0, reach]);
                self.go(entity, mob, foe.pos, if mob.species.name == "fox" { 1.2 } else { 1.0 });
                if mob.cooldown == 0 && visible && area.touches(&foe.body) {
                    self.bite(entity, mob, &foe);
                }
                if mob.species.climbs && entity.ground && (2.0..4.0).contains(&away) && self.rng.below(5) == 0 {
                    let flat = (foe.pos[0] - entity.pos[0]).hypot(foe.pos[2] - entity.pos[2]).max(1e-6);
                    for axis in [0, 2] {
                        entity.velocity[axis] =
                            entity.velocity[axis] * 0.2 + (foe.pos[axis] - entity.pos[axis]) / flat * 0.4;
                    }
                    entity.velocity[1] = 0.4;
                }
            }
        }
        true
    }

    pub fn bite(&mut self, entity: &mut Entity, mob: &mut Mob, foe: &Creature) {
        mob.cooldown = 20;
        let species = mob.species;
        let mut damage = species.damage;
        if species.gait == Gait::Hop {
            if species.name == "slime" && mob.size <= 1 {
                return;
            }
            damage = mob.size as f32 + if species.name == "magma_cube" { 2.0 } else { 0.0 };
        }
        let hoglin = matches!(species.name, "hoglin" | "zoglin");
        if hoglin {
            mob.cooldown = if mob.baby() { 15 } else { 40 };
            damage = if mob.baby() { 0.5 } else { damage / 2.0 + self.rng.below(damage as u32) as f32 };
        }
        if !mob.held.is_empty() {
            damage += self.data.item(mob.held.id).attack_damage;
        }
        if species.name == "iron_golem" {
            damage = 7.5 + self.rng.below(15) as f32;
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 4));
        } else if hoglin {
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 4));
            self.mob_sound(&format!("entity.{}.attack", species.name), mob, entity.pos);
        } else {
            self.tracker.emit(entity.cell, &packets::swing(entity.id, false, None));
        }
        let culprit = Foe { id: entity.id, pos: entity.pos, name: species.name };
        let blocked = foe.player.is_some_and(|pid| self.shielded(pid, entity.pos));
        let hit = match (foe.player, foe.index) {
            (Some(pid), _) => self.hurt_by(pid, "mob_attack", self.scaled(damage), None, Some(culprit)),
            (_, Some(index)) => self.hurt_mob(index, "mob_attack", damage, Some(entity.id)),
            _ => false,
        };
        // Not even a shield helps against being tossed.
        if hoglin && !mob.baby() && (hit || blocked) {
            self.toss(entity.pos, foe);
        }
        if !hit {
            return;
        }
        self.gore(entity, mob, foe);
        if let Some(index) = foe.index {
            if species.name.starts_with("zombie") || matches!(species.name, "husk" | "drowned") {
                self.infect(index);
            }
            self.strike_back(index, entity.id);
        }
        if let (Some(pid), Some((effect, normal, hard))) = (foe.player, species.venom) {
            let easy = if species.name == "wither_skeleton" { normal } else { 0 };
            let seconds = [0, easy, normal, hard][self.level.difficulty.min(3) as usize];
            if seconds > 0
                && let Some(id) = self.data.effect_id(effect)
            {
                self.add_effect(pid, Effect::new((id, seconds * 20, 0)), 1.0, None);
            }
        }
        if let Some(player) = foe.player.and_then(|pid| self.players.get_mut(pid))
            && mob.fire > 0
            && mob.held.is_empty()
        {
            player.ignite(80);
        }
        if species.name == "bee" {
            // The stinger stays in, the bee dies soon afterwards.
            mob.forager.stung = true;
            (mob.target, mob.anger) = (None, 0);
            mob.dirty = true;
        }
    }

    /// Whoever was bitten by another creature defends itself if it can.
    pub fn strike_back(&mut self, index: usize, foe: i32) {
        if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind)
            && mob.alive()
            && mob.species.attack != Attack::None
            && mob.species.temper != Temper::Timid
            && !crate::tribes::tribal(mob.species.name)
            && mob.target.is_none()
            && !(mob.baby() && !mob.species.monster())
        {
            (mob.target, mob.anger, mob.repath) = (Some(foe), 400, 0);
        }
    }

    /// Damage to players depends on the difficulty.
    pub fn scaled(&self, damage: f32) -> f32 {
        match self.level.difficulty {
            0 => 0.0,
            1 => (damage / 2.0 + 1.0).min(damage),
            2 => damage,
            _ => damage * 1.5,
        }
    }

    pub fn shoot(&mut self, entity: &Entity, mob: &Mob, foe: &Creature) {
        let eyes = mob.eyes(entity.pos);
        let from = [eyes[0], eyes[1] - 0.1, eyes[2]];
        let high = foe.body.min[1] + (foe.body.max[1] - foe.body.min[1]) / 3.0;
        let flat = (foe.pos[0] - from[0]).hypot(foe.pos[2] - from[2]);
        let aim = [foe.pos[0] - from[0], high - from[1] + flat * 0.2, foe.pos[2] - from[2]];
        let difficulty = i32::from(self.level.difficulty as u8);
        let potion = match mob.species.name {
            "bogged" => Some("poison"),
            "stray" => Some("slowness"),
            "parched" => Some("weakness"),
            _ => None,
        };
        let mut item =
            ItemStack::new(self.data.item_id(if potion.is_some() { "tipped_arrow" } else { "arrow" }).unwrap_or(0), 1);
        if let Some(kind) = potion.and_then(|p| self.data.registry_id("minecraft:potion", &format!("minecraft:{p}"))) {
            item.set_potion(kind);
        }
        let sway = (self.rng.f64() - self.rng.f64()) * 0.574;
        let magic = mob.held.enchantments();
        let magic =
            |name: &str| magic.iter().find(|(own, _)| rc_data::short(own) == name).map_or(0, |(_, level)| *level);
        let power = if magic("power") > 0 { f64::from(magic("power")) * 0.5 + 0.5 } else { 0.0 };
        let arrow = Arrow {
            damage: (2.0 + f64::from(difficulty) * 0.11 + sway).max(0.5) + power,
            punch: magic("punch"),
            fire: mob.fire > 0 || magic("flame") > 0,
            ..Arrow::default()
        };
        self.hurl(entity.id, "arrow", item, from, aim, (1.6, f64::from(14 - difficulty * 4)), Some(arrow));
        let pitch = 1.0 / (self.rng.f32() * 0.4 + 0.8);
        let bow = if self.data.item(mob.held.id).short_name() == "crossbow" {
            "item.crossbow.shoot"
        } else {
            "entity.skeleton.shoot"
        };
        self.sound(bow, HOSTILE, entity.pos, 1.0, pitch);
    }

    pub fn brew(&mut self, entity: &Entity, mob: &Mob, foe: &Creature, away: f64) {
        let level = |name: &str| foe.player.map_or(0, |pid| self.players[pid].effects.level(name));
        let healthy = foe.player.is_some_and(|pid| self.players[pid].health >= 8.0);
        let potion = match () {
            () if away >= 8.0 && level("slowness") == 0 => "slowness",
            () if healthy && level("poison") == 0 => "poison",
            () if away <= 3.0 && level("weakness") == 0 && self.rng.below(4) == 0 => "weakness",
            () => "harming",
        };
        let mut item = ItemStack::new(self.data.item_id("splash_potion").unwrap_or(0), 1);
        if let Some(kind) = self.data.registry_id("minecraft:potion", &format!("minecraft:{potion}")) {
            item.set_potion(kind);
        }
        let from = mob.eyes(entity.pos);
        let flat = (foe.pos[0] - from[0]).hypot(foe.pos[2] - from[2]);
        let aim = [foe.pos[0] - from[0], foe.eyes[1] - 1.1 - from[1] + flat * 0.2, foe.pos[2] - from[2]];
        self.hurl(entity.id, "splash_potion", item, from, aim, (0.75, 8.0), None);
        self.mob_sound("entity.witch.throw", mob, entity.pos);
    }

    /// Sends a projectile in the direction `aim`, speed and spread in `force`.
    pub fn hurl(
        &mut self,
        owner: i32,
        kind: &str,
        item: ItemStack,
        from: [f64; 3],
        aim: [f64; 3],
        force: (f64, f64),
        arrow: Option<Arrow>,
    ) {
        let Some(kind) = self.data.registry_id("minecraft:entity_type", &format!("minecraft:{kind}")) else { return };
        let length = aim.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-6);
        let velocity = std::array::from_fn(|i| {
            let spread = 0.017_227_5 * force.1 * (self.rng.f64() - self.rng.f64());
            (aim[i] / length + spread) * force.0
        });
        self.spawn(Kind::Missile(Box::new(Missile { owner, kind, item, arrow, bolt: None })), from, velocity);
    }

    // ---- Movement --------------------------------------------------------------------

    /// Next step on the path: direction and whether it has to jump for it.
    pub fn steer(&mut self, entity: &mut Entity, mob: &mut Mob) -> Option<([f64; 3], bool)> {
        if let Some(goal) = mob.goal {
            let near = distance(goal, entity.pos) < 1.0;
            let lost = mob.blocked && self.rng.below(10) == 0;
            if near || lost {
                mob.goal = None;
                return None;
            }
            return Some((goal, false));
        }
        let (width, _) = mob.dimensions();
        while let Some(next) = mob.path.last() {
            let center = [f64::from(next.x) + 0.5, f64::from(next.y), f64::from(next.z) + 0.5];
            let flat = (center[0] - entity.pos[0]).hypot(center[2] - entity.pos[2]);
            let reached = flat < if width > 0.75 { width / 2.0 } else { 0.75 - width / 2.0 };
            if reached && (center[1] - entity.pos[1]).abs() < 1.0 {
                mob.path.pop();
                mob.stuck = 0;
                continue;
            }
            mob.stuck += 1;
            if mob.stuck > 60 {
                // There is no way forward here.
                mob.halt();
                return None;
            }
            let rise = center[1] - entity.pos[1];
            let jump = rise > mob.species.step && flat < 1.0f64.max(width) + 0.3 || mob.blocked && rise > 0.1;
            return Some((center, jump));
        }
        None
    }

    pub fn travel(&mut self, entity: &mut Entity, mob: &mut Mob, step: Option<([f64; 3], bool)>) {
        let species = mob.species;
        let feet = self.world.block(block_at([entity.pos[0], entity.pos[1] + 0.3, entity.pos[2]]));
        let mut fluid = self.data.fluid[usize::from(feet)];
        if mob.treads_lava() && fluid == 2 {
            if self.crust(entity.pos).is_some_and(|crust| entity.pos[1] >= crust - 1e-6) {
                fluid = 0;
            } else {
                // Rises to the surface.
                entity.velocity[1] += 0.05;
            }
        }
        let floating = match species.gait {
            Gait::Fly => mob.alive(),
            Gait::Swim | Gait::Both => fluid == 1 && mob.alive(),
            _ => false,
        };
        // Ghasts keep looking at their victim.
        let aims = species.name == "ghast" && mob.target.is_some();
        if let Some((goal, _)) = step.filter(|_| !aims) {
            entity.yaw = turn(entity.yaw, facing(entity.pos, goal), if floating { 20.0 } else { 90.0 });
        }
        let wanted = if floating {
            self.glide(entity, mob, step.map(|(goal, _)| goal));
            entity.velocity
        } else {
            self.push_off(entity, mob, step, fluid);
            entity.velocity
        };
        let body = mob.body(entity.pos);
        let step_up = if entity.ground && !floating { species.step } else { 0.0 };
        let mut moved = self.world.walk(body, wanted, step_up);
        if mob.treads_lava()
            && let Some(crust) = self.crust(std::array::from_fn(|i| entity.pos[i] + moved[i]))
            && entity.pos[1] >= crust - 1e-6
            && entity.pos[1] + moved[1] < crust
        {
            moved[1] = crust - entity.pos[1];
        }
        let falling = !entity.ground && moved[1] < 0.0;
        entity.pos = std::array::from_fn(|i| entity.pos[i] + moved[i]);
        entity.ground = wanted[1] < 0.0 && moved[1] > wanted[1] + 1e-9;
        let blocked = [0, 2].iter().any(|i| (moved[*i] - wanted[*i]).abs() > 1e-7);
        mob.dirty |= species.climbs && blocked != mob.blocked;
        mob.blocked = blocked;
        for axis in 0..3 {
            if (moved[axis] - wanted[axis]).abs() > 1e-9 {
                entity.velocity[axis] = 0.0;
            }
        }
        if floating {
            mob.fall = 0.0;
            return;
        }
        if fluid != 0 {
            mob.fall = 0.0;
        } else if falling {
            mob.fall -= moved[1];
        }
        if entity.ground {
            let fall = std::mem::take(&mut mob.fall);
            if let Some(safe) = species.safe_fall
                && fall > safe
            {
                self.wound(entity, mob, "fall", (fall - safe).ceil() as f32, None);
            }
        }
        if species.climbs && mob.blocked {
            entity.velocity[1] = 0.2;
            mob.fall = 0.0;
        }
        // Friction and gravity for the next tick
        let slip = if fluid != 0 {
            if fluid == 1 { 0.8 } else { 0.5 }
        } else if entity.ground {
            let under = block_at([entity.pos[0], entity.pos[1] - 0.5, entity.pos[2]]);
            f64::from(self.data.block(self.world.block(under)).friction) * 0.91
        } else {
            0.91
        };
        entity.velocity[0] *= slip;
        entity.velocity[2] *= slip;
        entity.velocity[1] = if fluid == 0 {
            (entity.velocity[1] - 0.08) * 0.98
        } else {
            entity.velocity[1] * if fluid == 1 { 0.8 } else { 0.5 } - 0.02
        };
        if fluid == 1 {
            entity.velocity[1] = self.world.buoyed(&self.tables, body, entity.velocity[1]);
        }
        if matches!(species.name, "chicken" | "blaze") && !entity.ground && entity.velocity[1] < 0.0 {
            entity.velocity[1] *= 0.6;
        }
    }

    /// Swimming and flying: glides towards the target.
    pub fn glide(&self, entity: &mut Entity, mob: &Mob, goal: Option<[f64; 3]>) {
        let cruise = match mob.species.name {
            "dolphin" | "phantom" => 0.35,
            "vex" => 0.3,
            "ghast" => 0.25,
            "parrot" | "bat" | "allay" => 0.2,
            "squid" | "glow_squid" | "tadpole" | "happy_ghast" => 0.08,
            "bee" | "guardian" | "elder_guardian" => 0.15,
            _ => 0.1,
        } * if mob.panic > 0 { 1.6 } else { 1.0 };
        let mut wanted = [0.0; 3];
        if let Some(goal) = goal {
            let length = distance(goal, entity.pos).max(1e-6);
            wanted = std::array::from_fn(|i| (goal[i] - entity.pos[i]) / length * cruise);
        }
        let swimming = mob.species.gait != Gait::Fly;
        if swimming && wanted[1] > 0.0 {
            // Do not jump out of the water.
            let above = self.world.block(block_at([entity.pos[0], entity.pos[1] + 0.8, entity.pos[2]]));
            if self.data.fluid[usize::from(above)] != 1 {
                wanted[1] = if mob.species.gait == Gait::Both { wanted[1] } else { -0.02 };
            }
        }
        for axis in 0..3 {
            entity.velocity[axis] += (wanted[axis] - entity.velocity[axis]) * 0.15;
        }
        let flat = entity.velocity[0].hypot(entity.velocity[2]);
        entity.pitch = (-entity.velocity[1].atan2(flat.max(0.02)).to_degrees() as f32).clamp(-60.0, 60.0);
    }

    /// Running and hopping: force in the view direction as long as there is progress.
    pub fn push_off(&mut self, entity: &mut Entity, mob: &mut Mob, step: Option<([f64; 3], bool)>, fluid: u8) {
        let speed = mob.speed();
        let mut forward = step.is_some();
        let mut jump = step.is_some_and(|(_, jump)| jump);
        if mob.species.gait == Gait::Hop && mob.alive() {
            jump = false;
            if entity.ground {
                forward = false;
                mob.hop -= 1;
                if mob.hop <= 0 && step.is_some() {
                    let slow = if mob.species.name == "magma_cube" { 4 } else { 1 };
                    mob.hop = (10 + self.rng.below(20) as i32) * slow / if mob.target.is_some() { 3 } else { 1 };
                    (jump, forward) = (true, true);
                    let name =
                        format!("entity.{}.{}", mob.species.name, if mob.size > 1 { "jump" } else { "jump_small" });
                    if self.data.registry_id("minecraft:sound_event", &format!("minecraft:{name}")).is_some() {
                        self.mob_sound(&name, mob, entity.pos);
                    }
                }
            }
        }
        if fluid != 0 && mob.alive() && self.rng.below(5) > 0 {
            // Keeps itself above water.
            entity.velocity[1] += 0.04;
            if fluid == 2 && mob.species.name == "magma_cube" {
                entity.velocity[1] = 0.22 + 0.05 * f64::from(mob.size);
            }
        } else if jump && entity.ground {
            let extra = if mob.species.name == "magma_cube" { 0.1 * f64::from(mob.size) } else { 0.0 };
            entity.velocity[1] = 0.42 + extra;
        }
        if !forward {
            return;
        }
        let push = if fluid != 0 {
            0.02
        } else if entity.ground {
            let under = block_at([entity.pos[0], entity.pos[1] - 0.5, entity.pos[2]]);
            let slip = f64::from(self.data.block(self.world.block(under)).friction) * 0.91;
            speed * 0.216 / (slip * slip * slip)
        } else if mob.species.gait == Gait::Hop {
            0.06
        } else {
            0.02
        };
        let push = push * if fluid != 0 { 1.0 } else { (speed * 0.98).min(1.0) };
        let yaw = f64::from(entity.yaw).to_radians();
        entity.velocity[0] -= yaw.sin() * push;
        entity.velocity[2] += yaw.cos() * push;
    }

    /// Creatures push each other apart.
    pub fn jostle(&mut self, index: usize, entity: &mut Entity, mob: &Mob) {
        let area = mob.body(entity.pos);
        let mut others: Vec<[f64; 3]> = Vec::new();
        for other in self.tracker.entities(entity.cell) {
            if *other == index || others.len() > 8 {
                continue;
            }
            if let Some(found) = self.entities.get(*other)
                && let Kind::Mob(theirs) = &found.kind
                && theirs.alive()
                && theirs.body(found.pos).touches(&area)
            {
                others.push(found.pos);
            }
        }
        others.extend(self.players_near(area).into_iter().map(|pid| self.players[pid].pos));
        for pos in others {
            let (dx, dz) = (entity.pos[0] - pos[0], entity.pos[2] - pos[2]);
            let far = dx.abs().max(dz.abs());
            if far < 0.01 {
                entity.velocity[0] += (self.rng.f64() - 0.5) * 0.05;
                continue;
            }
            let root = far.sqrt();
            let push = 0.05 * (1.0 / root).min(1.0) * (1.0 - mob.species.steady);
            entity.velocity[0] += dx / root * push;
            entity.velocity[2] += dz / root * push;
        }
    }

    pub fn gaze(&mut self, entity: &mut Entity, mob: &mut Mob) {
        let floating = matches!(mob.species.gait, Gait::Fly | Gait::Swim);
        if mob.gaze.is_none() && self.rng.below(50) == 0 {
            let eyes = mob.eyes(entity.pos);
            let near = self.nearest_player(entity.pos, 8.0, |_| true).map(|(pid, _)| self.players[pid].eyes());
            let point = near.unwrap_or_else(|| {
                let angle = self.rng.f64() * std::f64::consts::TAU;
                [eyes[0] + angle.cos() * 4.0, eyes[1], eyes[2] + angle.sin() * 4.0]
            });
            mob.gaze = Some((point, 40 + self.rng.below(40) as i32));
        }
        let (yaw, pitch) = match &mut mob.gaze {
            Some((point, left)) => {
                *left -= 1;
                let point = *point;
                if *left <= 0 {
                    mob.gaze = None;
                }
                let eyes = mob.eyes(entity.pos);
                let flat = (point[0] - eyes[0]).hypot(point[2] - eyes[2]);
                (facing(eyes, point), -(point[1] - eyes[1]).atan2(flat).to_degrees() as f32)
            }
            None => (entity.yaw, 0.0),
        };
        mob.head = turn(mob.head, yaw, 15.0);
        if !floating {
            entity.pitch = turn(entity.pitch, pitch, 15.0).clamp(-40.0, 40.0);
        }
        if mob.resting() && !floating {
            // The body follows the head when it turns too far.
            let apart = turn(0.0, mob.head - entity.yaw, 180.0);
            if apart.abs() > 50.0 {
                entity.yaw = turn(entity.yaw, mob.head, 10.0);
            }
        } else {
            mob.head = entity.yaw + turn(0.0, mob.head - entity.yaw, 75.0);
        }
    }

    pub fn murmur(&mut self, entity: &Entity, mob: &mut Mob) {
        mob.voice += 1;
        if (self.rng.below(1000) as i32) < mob.voice {
            mob.voice = if mob.species.monster() { -80 } else { -120 };
            if let Some(name) = self.chatter(entity, mob) {
                self.mob_sound(&name, mob, entity.pos);
            } else if let Some(sound) = mob.species.ambient {
                self.voice(sound, mob, entity.pos);
            }
        }
    }

    pub fn voice(&mut self, sound: i32, mob: &Mob, pos: [f64; 3]) {
        let pitch = (self.rng.f32() - self.rng.f32()) * 0.2 + if mob.baby() { 1.5 } else { 1.0 };
        let group = if mob.species.monster() { HOSTILE } else { NEUTRAL };
        let packet = packets::sound(sound, group, pos, 1.0, pitch, self.rng.next_u64() as i64);
        self.tracker.emit(ChunkPos::at(pos[0], pos[2]), &packet);
    }

    pub fn mob_sound(&mut self, name: &str, mob: &Mob, pos: [f64; 3]) {
        if let Some(id) = self.sound_id(name) {
            self.voice(id, mob, pos);
        }
    }

    /// Reports position and view, every three ticks is enough.
    pub fn relay_mob(&mut self, entity: &mut Entity) {
        if !(entity.age + entity.id as u32).is_multiple_of(3) {
            return;
        }
        let Kind::Mob(mob) = &entity.kind else { return };
        let mut next = Relay::new(entity.pos, entity.yaw, entity.pitch, entity.ground);
        next.head = rc_protocol::buf::angle_byte(mob.head);
        let last = entity.relay;
        if next == last {
            return;
        }
        for packet in self.move_packets(entity.id, &last, &next, entity.yaw, entity.pitch) {
            self.tracker.emit(entity.cell, &packet);
        }
        entity.relay = next;
    }

    // ---- Damage and death ------------------------------------------------------------

    /// Injures a creature. `source` is the attacker's entity.
    pub fn hurt_mob(&mut self, index: usize, kind: &str, amount: f32, source: Option<i32>) -> bool {
        let Some(mut entity) = self.entities.take(index) else { return false };
        let resting = Kind::Item { stack: ItemStack::EMPTY, delay: 0 };
        let hit = match std::mem::replace(&mut entity.kind, resting) {
            Kind::Mob(mut mob) => {
                let hit = self.wound(&mut entity, &mut mob, kind, amount, source);
                if std::mem::take(&mut mob.dirty) {
                    self.tracker.emit(entity.cell, &mob.metadata(entity.id));
                }
                entity.kind = Kind::Mob(mob);
                hit
            }
            other => {
                entity.kind = other;
                false
            }
        };
        self.entities.put(index, entity);
        hit
    }

    pub fn injure(&mut self, entity: &mut Entity, mob: &mut Mob, kind: &str, amount: f32, source: Option<i32>) -> bool {
        let species = mob.species;
        if !mob.alive() || amount.is_nan() || amount <= 0.0 && source.is_none() {
            return false;
        }
        if species.name == "ender_dragon" {
            return self.scar(entity, mob, kind, amount, source);
        }
        let id = self.damage_type(kind);
        let is = |tag: &str| data().tag("minecraft:damage_type", &format!("minecraft:{tag}")).contains(&id);
        if species.fireproof && is("is_fire") {
            return false;
        }
        let comrade = source.and_then(|id| self.entities.get(self.entities.by_id(id)?));
        if species::RAIDERS.contains(&species.name)
            && matches!(comrade.map(|e| &e.kind), Some(Kind::Mob(other)) if species::RAIDERS.contains(&other.species.name))
        {
            // Raiders do not hurt each other.
            return false;
        }
        if mob.shrugs(is("is_projectile"), kind) {
            return false;
        }
        self.provoke(mob);
        let recent = mob.hurt_at.is_some_and(|at| entity.age < at + PROTECTED);
        if recent && amount <= mob.last_damage {
            return false;
        }
        let mut damage = if recent { amount - mob.last_damage } else { amount };
        if !is("bypasses_armor") {
            if species.name == "wolf" && !mob.bond.armor.is_empty() {
                // Wolf armor takes the whole blow until it breaks.
                if mob.bond.armor.wear(self.data, damage.ceil() as i32) {
                    self.sound("item.wolf_armor.break", NEUTRAL, entity.pos, 1.0, 1.0);
                    self.tracker.emit(entity.cell, &packets::equipment(entity.id, &[(6, &ItemStack::EMPTY)]));
                } else {
                    self.sound("item.wolf_armor.damage", NEUTRAL, entity.pos, 1.0, 1.0);
                }
                damage = 0.0;
            }
            let armor = species.armor + mob.plating();
            let effective = (armor - damage / (2.0 + species.toughness / 4.0)).clamp(armor * 0.2, 20.0);
            let breach = if is("is_player_attack") {
                self.breach(source.and_then(|id| self.players.by_entity(id)))
            } else {
                0.0
            };
            damage *= 1.0 - (effective / 25.0 - breach).clamp(0.0, 1.0);
        }
        mob.last_damage = amount;
        mob.health -= damage;
        mob.dirty = true;
        mob.idle = 0;
        let attacker = source.and_then(|id| self.creature(id));
        let player = attacker.and_then(|a| a.player);
        if let Some(pid) = player {
            mob.credit = Some((self.players[pid].name().to_owned(), self.world.tick));
        }
        if let Some(id) = source {
            mob.attacker = Some((id, self.world.tick));
        }
        let loudness = if mob.health > 0.0 { frequency::DAMAGE } else { frequency::DIE };
        self.world.vibrate(entity.pos, loudness, player.is_some());
        if !recent {
            mob.hurt_at = Some(entity.age);
            self.tracker.emit(entity.cell, &packets::damage(entity.id, id, source));
            if let Some(attacker) = attacker
                && !is("no_knockback")
            {
                let away = [entity.pos[0] - attacker.pos[0], entity.pos[2] - attacker.pos[2]];
                self.shove(entity, mob, away, 0.4);
            }
        }
        if let Some(pid) = player {
            self.accuse(entity, mob, pid, mob.health <= 0.0);
        }
        if mob.health <= 0.0 {
            self.perish(entity, mob, player);
            self.mourn(entity, mob, player);
            self.fall_of_boss(entity, mob);
            return true;
        }
        if !recent && let Some(sound) = species.hurt {
            self.voice(sound, mob, entity.pos);
        }
        self.react(entity, mob, attacker);
        self.recoil_shell(entity, mob);
        true
    }

    /// Flight, defense or help from its own kind.
    pub fn react(&mut self, entity: &mut Entity, mob: &mut Mob, attacker: Option<Creature>) {
        let species = mob.species;
        mob.bond.sits = false;
        mob.fiend.calm = 0;
        if let Some(attacker) = &attacker
            && self.affront(entity, mob, attacker)
        {
            mob.love = 0;
            return;
        }
        if attacker.is_some_and(|a| a.player.is_some_and(|pid| self.owned_by(mob, pid))) {
            return;
        }
        let Some(attacker) = attacker else {
            if species.temper == Temper::Timid {
                mob.panic = 60;
                mob.halt();
            }
            return;
        };
        mob.love = 0;
        if species.temper == Temper::Timid || species.attack == Attack::None || mob.baby() && !species.ageless() {
            mob.panic = 100;
            mob.repath = 0;
            mob.halt();
            return;
        }
        let harmless = attacker.player.is_some_and(|pid| self.players[pid].mode == GameMode::Creative);
        if harmless || attacker.id == entity.id {
            return;
        }
        mob.target = Some(attacker.id);
        mob.anger = 400 + self.rng.below(400) as i32;
        mob.repath = 0;
        if matches!(species.name, "wolf" | "bee" | "zombified_piglin" | "polar_bear" | "shulker" | "endermite") {
            self.summon_kin(entity, mob, attacker.id);
        }
    }

    /// Everyone of its kind nearby joins in.
    fn summon_kin(&mut self, entity: &Entity, mob: &Mob, foe: i32) {
        let species = mob.species;
        for index in self.mobs_near(mob.body(entity.pos).grown([species.sight, 10.0, species.sight])) {
            let anger = 400 + self.rng.below(381) as i32;
            if let Some(Kind::Mob(friend)) = self.entities.get_mut(index).map(|e| &mut e.kind)
                && friend.species.name == species.name
                && (!friend.bond.tame || friend.bond.owner == mob.bond.owner)
                && !friend.bond.sits
                && friend.target.is_none()
                && (!friend.baby() || species.ageless())
            {
                (friend.target, friend.anger, friend.dirty) = (Some(foe), anger, true);
            }
        }
    }

    pub fn shove(&mut self, entity: &mut Entity, mob: &Mob, direction: [f64; 2], strength: f64) {
        let strength = strength * (1.0 - mob.species.steady.min(1.0));
        let length = direction[0].hypot(direction[1]);
        if strength <= 0.0 || length < 1e-6 {
            return;
        }
        let [x, y, z] = entity.velocity;
        entity.velocity = [
            x / 2.0 + direction[0] / length * strength,
            if entity.ground { (y / 2.0 + strength).min(0.4) } else { y },
            z / 2.0 + direction[1] / length * strength,
        ];
        self.tracker.emit(entity.cell, &packets::motion(entity.id, entity.velocity));
    }

    /// Additional knockback, for example from enchanted weapons.
    pub fn push_mob(&mut self, index: usize, direction: [f64; 2], strength: f64) {
        let Some(mut entity) = self.entities.take(index) else { return };
        if let Kind::Mob(mob) = entity.kind.clone() {
            self.shove(&mut entity, &mob, direction, strength);
        }
        self.entities.put(index, entity);
    }

    pub fn ignite_mob(&mut self, index: usize, ticks: i32) {
        if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind)
            && !mob.species.fireproof
        {
            mob.dirty |= mob.fire == 0;
            mob.fire = mob.fire.max(ticks);
        }
    }

    /// Wool that falls off a sheep of this color when it is sheared
    pub fn fleece(&mut self, pos: [f64; 3], color: usize) {
        const NAMES: [&str; 16] = [
            "white_wool",
            "orange_wool",
            "magenta_wool",
            "light_blue_wool",
            "yellow_wool",
            "lime_wool",
            "pink_wool",
            "gray_wool",
            "light_gray_wool",
            "cyan_wool",
            "purple_wool",
            "blue_wool",
            "brown_wool",
            "green_wool",
            "red_wool",
            "black_wool",
        ];
        self.sound("entity.sheep.shear", NEUTRAL, pos, 1.0, 1.0);
        let wool = self.data.tag("minecraft:item", "minecraft:wool");
        let id = self.data.item_id(NAMES[color]).or(wool.first().copied()).unwrap_or(0);
        for _ in 0..1 + self.rng.below(3) {
            self.scatter([pos[0], pos[1] + 1.0, pos[2]], ItemStack::new(id, 1));
        }
    }

    /// Effect of a splash potion with an instant consequence.
    pub fn splash_mob(&mut self, index: usize, effect: &str, level: u8, share: f64, source: Option<i32>) {
        let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind) else { return };
        let strength = f64::from(1 << u32::from(level.min(4)));
        // For the undead it is the other way round.
        match (effect, mob.species.undead) {
            ("instant_health", false) | ("instant_damage", true) => {
                mob.health = (mob.health + (4.0 * strength * share) as f32).min(mob.max_health());
                mob.dirty = true;
            }
            ("instant_damage", false) | ("instant_health", true) => {
                self.hurt_mob(index, "indirect_magic", (6.0 * strength * share) as f32, source);
            }
            ("weakness", _) => mob.weak = mob.weak.max((1800.0 * share) as i32),
            _ => {}
        }
    }

    pub fn perish(&mut self, entity: &mut Entity, mob: &mut Mob, killer: Option<Pid>) {
        mob.dying = 1;
        mob.health = 0.0;
        mob.halt();
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 3));
        if let Some(sound) = mob.species.death {
            self.voice(sound, mob, entity.pos);
        }
        self.unleash(entity, &mut mob.rope, true);
        if !mob.bond.bags.is_empty() {
            let chest = ItemStack::new(self.data.item_id("chest").unwrap_or(0), 1);
            self.scatter(entity.pos, chest);
        }
        let belongings = [std::mem::take(&mut mob.bond.saddle), std::mem::take(&mut mob.bond.armor)];
        for item in belongings.into_iter().chain(std::mem::take(&mut mob.bond.bags)).chain(mob.hoard.empty()) {
            self.scatter(entity.pos, item);
        }
        let credit = mob.credit.as_ref().filter(|(_, at)| self.world.tick < at + CREDIT);
        let winner = killer.or_else(|| self.players.by_name(&credit?.0));
        if let Some(winner) = winner {
            self.count_kill(winner, &entity.uuid.to_string(), false, mob.species.kind);
        }
        if !self.level.rules.mob_drops {
            return;
        }
        self.drop_burden(entity, mob);
        if mob.baby() && !mob.species.ageless() {
            return;
        }
        if let Some(table) = mob.species.loot {
            let weapon = winner.map(|pid| self.players[pid].hand(false).clone()).unwrap_or_default();
            let enchantments = weapon.enchantments();
            let wool = mob.species.name == "sheep" && !mob.sheared;
            let context = LootContext {
                tool: weapon.id,
                enchantments: &enchantments,
                by_player: winner.is_some(),
                burning: mob.fire > 0,
                size: mob.size,
                captain: mob.band.as_ref().is_some_and(|band| band.captain),
                look: if wool { crate::props::COLORS[mob.look as usize & 15] } else { "" },
                ..LootContext::default()
            };
            let [x, y, z] = entity.pos;
            for drop in loot::draw(self.data, table, &context, &mut self.rng) {
                self.scatter([x, y + 0.2, z], ItemStack::from_drop(&drop));
            }
        }
        let looting = winner.map_or(0, |pid| self.players[pid].enchantment(self.players[pid].hand(false), "looting"));
        let gifts = mob.hoard.gifts;
        let given_to = |slot: usize| gifts & 1 << slot != 0;
        if given_to(4) {
            self.scatter(entity.pos, std::mem::take(&mut mob.held));
        }
        if winner.is_some() && !mob.held.is_empty() && self.rng.f32() < 0.085 + 0.01 * looting as f32 {
            let mut held = mob.held.clone();
            let max = self.data.item(held.id).max_damage;
            held.set_damage(self.rng.below(max.max(1) as u32) as i32);
            self.scatter(entity.pos, held);
        }
        for (slot, plate) in mob.hoard.plates.clone().into_iter().enumerate().filter(|(_, plate)| !plate.is_empty()) {
            if given_to(slot) || winner.is_some() && self.rng.f32() < 0.085 + 0.01 * looting as f32 {
                self.scatter(entity.pos, plate);
            }
        }
        if let Some(pid) = winner {
            let dice = self.rng.below(3) as i32;
            let reward = mob.species.reward(dice, mob.size);
            let reward = if mob.baby() { reward * 5 / 2 } else { reward };
            self.give_experience(pid, reward);
        }
    }

    pub fn scatter(&mut self, pos: [f64; 3], stack: ItemStack) {
        if stack.is_empty() {
            return;
        }
        let velocity = [self.rng.f64() * 0.2 - 0.1, 0.2, self.rng.f64() * 0.2 - 0.1];
        self.spawn(Kind::Item { stack, delay: 10 }, pos, velocity);
    }

    /// Large slimes split into small ones.
    pub fn divide(&mut self, entity: &Entity, mob: &Mob) {
        if mob.species.gait != Gait::Hop || mob.size <= 1 {
            return;
        }
        let quarter = mob.dimensions().0 / 4.0;
        for i in 0..2 + self.rng.below(3) {
            let side = |bit: u32| if i >> bit & 1 == 0 { -quarter } else { quarter };
            let [x, y, z] = entity.pos;
            let (size, kept) = (mob.size / 2, mob.kept);
            self.spawn_mob(mob.species, [x + side(0), y + 0.5, z + side(1)], |child| {
                child.resize(size);
                child.kept = kept;
            });
        }
    }

    // ---- Right-click -----------------------------------------------------------------

    /// A player uses something on a creature.
    pub fn interact(&mut self, pid: Pid, target: i32, offhand: bool, height: f32) {
        let Some(index) = self.entities.by_id(target) else { return };
        if let Some(entity) = self.entities.get(index)
            && matches!(entity.kind, Kind::Prop(_))
        {
            let player = &self.players[pid];
            if player.present() && entity.body().distance(player.eyes()) <= 6.0 {
                self.use_prop(pid, index, offhand, height);
            }
            return;
        }
        let Some(creature) = self.mob_creature(index) else { return };
        let player = &self.players[pid];
        if !player.present() || creature.body.distance(player.eyes()) > 6.0 {
            return;
        }
        if self.barter(pid, index, offhand) || self.tend(pid, index, offhand) || self.greet(pid, index, offhand) {
            return;
        }
        let item = self.players[pid].hand(offhand).clone();
        let name = self.data.item(item.id).short_name();
        let Some(entity) = self.entities.get_mut(index) else { return };
        let (pos, cell) = (entity.pos, entity.cell);
        let Kind::Mob(mob) = &mut entity.kind else { return };
        let species = mob.species;
        if item.is_empty() {
            return;
        }
        if let Some(egg) = name.strip_suffix("_spawn_egg") {
            if egg == species.name && species.baby.is_some() {
                self.spawn_mob(species, pos, |child| {
                    child.growth = -CHILDHOOD;
                    child.kept = true;
                });
                self.consume(pid, offhand);
            }
            return;
        }
        if species.food.contains(&item.id)
            && (species.group == CREATURE || matches!(species.name, "axolotl" | "hoglin"))
        {
            let shy = matches!(species.name, "wolf" | "cat" | "nautilus") && !mob.bond.tame;
            if shy || matches!(species.name, "parrot" | "mule" | "skeleton_horse" | "zombie_horse") {
                return;
            }
            if mob.baby() {
                // Food ages young animals by a tenth of the remaining time.
                mob.growth = (mob.growth - mob.growth / 10).min(-1);
            } else if mob.growth == 0 && mob.love == 0 {
                mob.love = LOVE;
            } else {
                return;
            }
            mob.kept = true;
            self.world.touch(cell);
            self.tracker.emit(cell, &packets::entity_event(target, 18));
            self.consume(pid, offhand);
            return;
        }
        let made = match (species.name, name) {
            ("sheep", "shears") if !mob.sheared && !mob.baby() => {
                mob.sheared = true;
                let color = mob.look as usize & 15;
                let meta = mob.metadata(target);
                self.tracker.emit(cell, &meta);
                self.world.touch(cell);
                self.fleece(pos, color);
                self.wear_hand(pid, offhand, 1);
                return;
            }
            ("sheep", dye) if dye.ends_with("_dye") => {
                const DYES: [&str; 16] = [
                    "white_dye",
                    "orange_dye",
                    "magenta_dye",
                    "light_blue_dye",
                    "yellow_dye",
                    "lime_dye",
                    "pink_dye",
                    "gray_dye",
                    "light_gray_dye",
                    "cyan_dye",
                    "purple_dye",
                    "blue_dye",
                    "brown_dye",
                    "green_dye",
                    "red_dye",
                    "black_dye",
                ];
                let Some(color) = DYES.iter().position(|d| *d == dye) else { return };
                if mob.look == color as i32 || mob.sheared {
                    return;
                }
                mob.look = color as i32;
                let meta = mob.metadata(target);
                self.tracker.emit(cell, &meta);
                self.world.touch(cell);
                self.sound("item.dye.use", NEUTRAL, pos, 1.0, 1.0);
                self.consume(pid, offhand);
                return;
            }
            ("cow" | "goat" | "mooshroom", "bucket") if !mob.baby() => {
                self.sound("entity.cow.milk", NEUTRAL, pos, 1.0, 1.0);
                "milk_bucket"
            }
            ("mooshroom", "bowl") if !mob.baby() => {
                self.sound("entity.mooshroom.milk", NEUTRAL, pos, 1.0, 1.0);
                "mushroom_stew"
            }
            ("creeper", "flint_and_steel") => {
                mob.swell = FUSE - 1;
                mob.swelling = true;
                mob.target = Some(self.players[pid].entity);
                self.wear_hand(pid, offhand, 1);
                return;
            }
            _ => return,
        };
        let mut full = ItemStack::new(self.data.item_id(made).unwrap_or(0), 1);
        self.consume(pid, offhand);
        if self.players[pid].mode != GameMode::Creative {
            if self.players[pid].hand(offhand).is_empty() {
                *self.players[pid].hand_mut(offhand) = full;
                return;
            }
            self.players[pid].collect(&mut full);
            self.throw(pid, full);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> bool {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        path.exists() && rc_data::init(&path).is_ok()
    }

    #[test]
    fn species_carry_the_values_of_the_game() {
        if !known() {
            return;
        }
        let zombie = species::by_name("zombie").unwrap();
        assert_eq!((zombie.health, zombie.damage, zombie.armor), (20.0, 3.0, 2.0));
        assert!((zombie.speed - 0.23).abs() < 1e-6 && zombie.sight == 35.0);
        assert!(zombie.burns_in_sun && zombie.undead && zombie.loot.is_some() && zombie.baby.is_some());
        let cow = species::by_name("minecraft:cow").unwrap();
        assert_eq!((cow.group, cow.temper, cow.health), (CREATURE, Temper::Timid, 10.0));
        assert!(cow.variant.is_some() && !cow.food.is_empty() && !cow.burns_in_sun);
        assert!(species::by_name("spider").unwrap().arthropod);
        assert!(species::by_name("chicken").unwrap().safe_fall.is_none());
        assert!(species::by_name("player").is_none() && species::by_name("armor_stand").is_none());
        assert!(species::names().count() > 70);
    }

    #[test]
    fn appearance_uses_the_forms_clients_expect() {
        if !known() {
            return;
        }
        for (name, form) in [
            ("LivingEntity.DATA_HEALTH_ID", 3),
            ("Mob.DATA_MOB_FLAGS_ID", 0),
            ("Sheep.DATA_WOOL_ID", 0),
            ("Creeper.DATA_SWELL_DIR", 1),
            ("Creeper.DATA_IS_POWERED", 8),
            ("MushroomCow.DATA_TYPE", 1),
            ("LivingEntity.DATA_LIVING_ENTITY_FLAGS", 0),
            ("AbstractBoat.DATA_ID_BUBBLE_TIME", 1),
            ("Enderman.DATA_CREEPY", 8),
            ("Spider.DATA_FLAGS_ID", 0),
            ("AbstractCubeMob.ID_SIZE", 1),
            ("AgeableMob.DATA_BABY_ID", 8),
            ("Zombie.DATA_BABY_ID", 8),
        ] {
            assert_eq!(data().field(name).map(|(_, f)| f), Some(form), "{name}");
        }
        let looks = ["cow", "pig", "chicken", "frog", "wolf", "cat", "axolotl", "parrot", "rabbit", "llama", "fox"];
        for name in looks.iter().chain(&["horse", "tropical_fish"]) {
            assert!(species::by_name(name).unwrap().variant.is_some(), "{name}");
        }
    }

    #[test]
    fn wounds_and_age_survive_storage() {
        if !known() {
            return;
        }
        let mut rng = Rng::new(1);
        let mut sheep = Mob::new(species::by_name("sheep").unwrap(), &mut rng);
        (sheep.health, sheep.growth, sheep.look, sheep.sheared, sheep.kept) = (3.5, -200, 14, true, true);
        let copy = Mob::restore(sheep.species, &sheep.store(Compound::new()), &mut rng);
        assert_eq!((copy.health, copy.growth, copy.look, copy.sheared, copy.kept), (3.5, -200, 14, true, true));
        let mut creeper = Mob::new(species::by_name("creeper").unwrap(), &mut rng);
        (creeper.charged, creeper.rope.fence) = (true, Some(BlockPos::new(4, -60, 9)));
        let copy = Mob::restore(creeper.species, &creeper.store(Compound::new()), &mut rng);
        assert_eq!((copy.charged, copy.rope), (true, creeper.rope));
        let mut husk = Mob::new(species::by_name("husk").unwrap(), &mut rng);
        husk.held = ItemStack::new(data().item_id("iron_spear").unwrap(), 1);
        let copy = Mob::restore(husk.species, &husk.store(Compound::new()), &mut rng);
        assert_eq!(copy.held, husk.held);
    }
}
