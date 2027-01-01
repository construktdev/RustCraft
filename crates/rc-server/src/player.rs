//! State of a player and their saved data.

use std::sync::Arc;
use std::time::Instant;

use rc_data::GameData;
use rc_protocol::{BlockPos, Compound, Nbt, Text};
use rc_world::item::{items_from_nbt, items_to_nbt};
use rc_world::{ChunkPos, Dim, ItemStack};
use rustc_hash::FxHashMap;

use crate::effects::Effects;
use crate::flight::Soar;
use crate::inbound::ClientSettings;
use crate::inventory::{ARMOR, Drag, HOTBAR, MAIN, OFFHAND, SLOTS, Window};
use crate::link::{Link, Outbox};
use crate::motion::Aabb;
use crate::net::{Join, Profile};
use crate::packets::{self, Buf, Meta};
use crate::scores;
use crate::view::View;
use crate::world::Pid;

pub const WIDTH: f64 = 0.6;
pub const MAX_HEALTH: f32 = 20.0;
pub const MAX_AIR: i32 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameMode {
    Survival,
    Creative,
    Adventure,
    Spectator,
}

impl GameMode {
    pub const NAMES: [&str; 4] = ["survival", "creative", "adventure", "spectator"];

    pub fn from_id(id: i32) -> Option<Self> {
        [Self::Survival, Self::Creative, Self::Adventure, Self::Spectator].get(usize::try_from(id).ok()?).copied()
    }

    /// Name, first letters (`c`, `sp`) or number.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.to_ascii_lowercase();
        let index = match text.as_str() {
            "0" | "s" => 0,
            "1" | "c" => 1,
            "2" | "a" => 2,
            "3" | "sp" => 3,
            name => Self::NAMES.iter().position(|n| *n == name)?,
        };
        Self::from_id(index as i32)
    }

    pub fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }

    pub fn mortal(self) -> bool {
        matches!(self, Self::Survival | Self::Adventure)
    }

    pub fn may_build(self) -> bool {
        matches!(self, Self::Survival | Self::Creative)
    }

    pub fn may_fly(self) -> bool {
        matches!(self, Self::Creative | Self::Spectator)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pose {
    Standing = 0,
    Gliding = 1,
    Sleeping = 2,
    Swimming = 3,
    Spinning = 4,
    Sneaking = 5,
    Dying = 7,
}

impl Pose {
    pub fn height(self) -> f64 {
        match self {
            Self::Standing => 1.8,
            Self::Sneaking => 1.5,
            Self::Swimming | Self::Gliding | Self::Spinning => 0.6,
            Self::Sleeping | Self::Dying => 0.2,
        }
    }

    pub fn eyes(self) -> f64 {
        match self {
            Self::Standing => 1.62,
            Self::Sneaking => 1.27,
            Self::Swimming | Self::Gliding | Self::Spinning => 0.4,
            Self::Sleeping | Self::Dying => 0.2,
        }
    }
}

/// Position last transmitted to other players. Later packets only state differences.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Relay {
    /// In 1/4096 block
    pub pos: [i64; 3],
    pub yaw: u8,
    pub pitch: u8,
    pub head: u8,
    pub ground: bool,
}

impl Relay {
    pub fn new(pos: [f64; 3], yaw: f32, pitch: f32, ground: bool) -> Self {
        let yaw = rc_protocol::buf::angle_byte(yaw);
        // Rounded as in the client, so that both use the same starting position.
        let pos = pos.map(|v| (v * 4096.0 + 0.5).floor() as i64);
        Self { pos, yaw, pitch: rc_protocol::buf::angle_byte(pitch), head: yaw, ground }
    }

    pub fn position(&self) -> [f64; 3] {
        self.pos.map(|v| v as f64 / 4096.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Digging {
    pub pos: BlockPos,
    pub start: u64,
    pub stage: u8,
    /// The client is already finished, the server is still calculating.
    pub finished: bool,
}

/// Eating or drinking until the given tick.
#[derive(Clone, Copy, Debug)]
pub struct Consuming {
    pub offhand: bool,
    pub until: u64,
}

pub struct Player {
    pub entity: i32,
    pub profile: Profile,
    pub link: Arc<Link>,
    pub out: Outbox,
    pub settings: ClientSettings,
    /// Permission level 0 to 4
    pub level: u8,
    pub joined: u64,

    pub dim: Dim,
    pub pos: [f64; 3],
    /// Position in the previous tick
    pub before: [f64; 3],
    /// Positions at the end of the last ticks, the latest first
    pub trail: [[f64; 3]; 3],
    pub yaw: f32,
    pub pitch: f32,
    pub ground: bool,
    /// Unconfirmed teleport, until then movements of the client do not count
    pub teleport: Option<(i32, u64)>,
    pub teleports: i32,
    /// Allowance of horizontal distance against clients that are too fast
    pub budget: f64,
    /// Tick in which a piston last pushed them
    pub pushed: u64,
    pub airborne: u32,
    /// Push that is sent at the end of the tick
    pub impulse: Option<[f64; 3]>,

    pub mode: GameMode,
    pub flying: bool,
    pub health: f32,
    pub food: i32,
    pub saturation: f32,
    pub exhaustion: f32,
    pub food_timer: i32,
    /// Extra hearts that absorb damage first
    pub absorption: f32,
    pub effects: Effects,
    pub air: i32,
    pub fire: i32,
    pub fall: f64,
    pub xp_level: i32,
    pub xp_progress: f32,
    pub xp_total: i32,
    /// Decides what the enchanting table offers
    pub fortune: i32,
    /// Tick of death
    pub dead: Option<u64>,
    /// Wants to return to life as soon as the surroundings of the bed are loaded.
    pub reviving: bool,
    /// Has beaten the game once and seen the credits.
    pub seen_credits: bool,
    /// The credits are rolling. Until they are over, the player is nowhere.
    pub credits: bool,
    pub last_hurt: u64,
    pub last_damage: f32,
    pub last_attack: u64,
    pub last_attacker: Option<(String, u64)>,
    /// Network ID of whoever hurt this player last, and when
    pub attacker: Option<(i32, u64)>,
    pub sneaking: bool,
    pub sprinting: bool,
    /// Entity this player sits on
    pub vehicle: Option<i32>,
    pub soar: Soar,
    /// Float of the fishing rod they cast
    pub hook: Option<i32>,
    /// Movement keys held down: forward, back, left, right, jump, sneak, sprint
    pub keys: u8,
    pub pose: Pose,
    pub sleeping: Option<(BlockPos, u64)>,
    pub respawn: Option<BlockPos>,
    /// Dimension the respawn point lies in
    pub respawn_dim: Dim,
    /// The saved data when loading. What RustCraft does not know of it, it writes back unchanged.
    kept: Compound,
    pub consuming: Option<Consuming>,
    /// Shield raised since this tick, `true` = in the off hand
    pub blocking: Option<(u64, bool)>,
    /// Bow drawn since this tick, `true` = in the off hand
    pub drawing: Option<(u64, bool)>,
    /// Whom the lowered spear has touched, and until when it spares them
    pub contacts: Vec<(i32, u64)>,
    /// Block in which the boots last worked
    pub trod: Option<BlockPos>,
    /// Level of soul speed as long as it carries
    pub soul: i32,
    /// Items on cooldown and until when
    pub cooldowns: Vec<(i32, u64)>,
    pub digging: Option<Digging>,
    pub ack: Option<i32>,

    pub items: [ItemStack; SLOTS],
    pub held: usize,
    pub ender: Vec<ItemStack>,
    pub cursor: ItemStack,
    pub drag: Drag,
    pub window: Option<Window>,
    pub windows: i32,
    /// Inventory and cursor as the client last knew them
    pub shown: Vec<ItemStack>,
    pub shown_cursor: ItemStack,
    pub state: i32,

    pub view: View,
    /// Chunk in which others see this player, `None` = invisible
    pub cell: Option<ChunkPos>,
    pub own: Vec<(usize, usize)>,
    pub relay: Relay,
    pub worn: [ItemStack; 6],
    pub flags: u8,
    pub shown_pose: Pose,
    pub shown_health: (f32, i32, f32),
    /// Knows the scoreboard and only needs its changes
    pub board: bool,
    /// Values last entered for objectives that follow them, and when
    pub tracked: (u32, [i32; 6]),
    /// Marks from `/tag`
    pub tags: Vec<String>,
    pub shown_absorption: f32,
    pub shown_air: i32,
    pub shown_fire: bool,
    /// Way through a portal
    pub passage: crate::portals::Passage,

    pub ping: i32,
    pub keep_alive: Option<(i64, Instant)>,
    pub last_keep_alive: Instant,
    /// Sees the bar with the server values
    pub boss_bar: bool,
    pub active: u64,
    pub chat_credit: f32,
    pub saved_at: u64,
}

impl Player {
    pub fn new(entity: i32, join: &Join, level: u8, threshold: Option<usize>, tick: u64) -> Self {
        Self {
            entity,
            profile: join.profile.clone(),
            link: join.link.clone(),
            out: Outbox::new(threshold),
            settings: join.settings.clone(),
            level,
            joined: tick,
            dim: Dim::default(),
            pos: [0.0; 3],
            before: [0.0; 3],
            trail: [[0.0; 3]; 3],
            yaw: 0.0,
            pitch: 0.0,
            ground: false,
            teleport: None,
            teleports: 0,
            budget: 0.0,
            pushed: 0,
            airborne: 0,
            impulse: None,
            mode: GameMode::Survival,
            flying: false,
            health: MAX_HEALTH,
            food: 20,
            saturation: 5.0,
            exhaustion: 0.0,
            food_timer: 0,
            absorption: 0.0,
            effects: Effects::default(),
            air: MAX_AIR,
            fire: 0,
            fall: 0.0,
            xp_level: 0,
            xp_progress: 0.0,
            xp_total: 0,
            fortune: join.profile.id.0 as i32,
            dead: None,
            reviving: false,
            seen_credits: false,
            credits: false,
            last_hurt: 0,
            last_damage: 0.0,
            last_attack: 0,
            last_attacker: None,
            attacker: None,
            sneaking: false,
            sprinting: false,
            vehicle: None,
            soar: Soar::default(),
            hook: None,
            keys: 0,
            pose: Pose::Standing,
            sleeping: None,
            respawn: None,
            respawn_dim: Dim::default(),
            kept: Compound::new(),
            consuming: None,
            blocking: None,
            drawing: None,
            contacts: Vec::new(),
            trod: None,
            soul: 0,
            cooldowns: Vec::new(),
            digging: None,
            ack: None,
            items: std::array::from_fn(|_| ItemStack::EMPTY),
            held: 0,
            ender: vec![ItemStack::EMPTY; 27],
            cursor: ItemStack::EMPTY,
            drag: Drag::default(),
            window: None,
            windows: 0,
            shown: vec![ItemStack::EMPTY; SLOTS],
            shown_cursor: ItemStack::EMPTY,
            state: 0,
            view: View::default(),
            cell: None,
            own: Vec::new(),
            relay: Relay::default(),
            worn: std::array::from_fn(|_| ItemStack::EMPTY),
            flags: 0,
            shown_pose: Pose::Standing,
            shown_health: (-1.0, 0, 0.0),
            board: false,
            tracked: (0, [0; 6]),
            tags: Vec::new(),
            shown_absorption: 0.0,
            shown_air: MAX_AIR,
            shown_fire: false,
            passage: Default::default(),
            ping: 0,
            keep_alive: None,
            last_keep_alive: Instant::now(),
            boss_bar: false,
            active: tick,
            chat_credit: 3.0,
            saved_at: tick,
        }
    }

    pub fn name(&self) -> &str {
        &self.profile.name
    }

    pub fn chunk(&self) -> ChunkPos {
        ChunkPos::at(self.pos[0], self.pos[2])
    }

    pub fn block(&self) -> BlockPos {
        let [x, y, z] = self.pos.map(|v| v.floor() as i32);
        BlockPos::new(x, y, z)
    }

    pub fn eyes(&self) -> [f64; 3] {
        [self.pos[0], self.pos[1] + self.pose.eyes(), self.pos[2]]
    }

    pub fn body(&self) -> Aabb {
        Aabb::standing(self.pos, WIDTH, self.pose.height())
    }

    /// Distance per tick. Packets do not arrive evenly, hence the average of several ticks.
    pub fn motion(&self) -> [f64; 3] {
        std::array::from_fn(|i| (self.pos[i] - self.trail[2][i]) / 3.0)
    }

    /// Total level of an enchantment on the armor
    pub fn plated(&self, name: &str) -> i32 {
        self.items[ARMOR..ARMOR + 4].iter().map(|item| self.enchantment(item, name)).sum()
    }

    /// Sets the player on fire, fire protection shortens it.
    pub fn ignite(&mut self, ticks: i32) {
        let share = (1.0 - 0.15 * f64::from(self.plated("fire_protection"))).max(0.0);
        self.fire = self.fire.max((f64::from(ticks) * share) as i32);
    }

    /// View direction as a unit vector.
    pub fn direction(&self) -> [f64; 3] {
        let (yaw, pitch) = (f64::from(self.yaw).to_radians(), f64::from(self.pitch).to_radians());
        [-yaw.sin() * pitch.cos(), -pitch.sin(), yaw.cos() * pitch.cos()]
    }

    pub fn hand(&self, offhand: bool) -> &ItemStack {
        &self.items[if offhand { OFFHAND } else { HOTBAR + self.held }]
    }

    pub fn hand_mut(&mut self, offhand: bool) -> &mut ItemStack {
        &mut self.items[if offhand { OFFHAND } else { HOTBAR + self.held }]
    }

    pub fn alive(&self) -> bool {
        self.dead.is_none()
    }

    /// Takes part in the game: alive and able to touch things.
    pub fn present(&self) -> bool {
        self.dead.is_none() && self.mode != GameMode::Spectator
    }

    pub fn message(&mut self, text: impl Into<Text>) {
        self.out.send(packets::system_chat(&text.into(), false));
    }

    pub fn exhaust(&mut self, amount: f32) {
        if self.mode.mortal() {
            self.exhaustion = (self.exhaustion + amount).min(40.0);
        }
    }

    pub fn armor_points(&self, data: &GameData) -> (f32, f32) {
        self.items[ARMOR..ARMOR + 4].iter().filter(|i| !i.is_empty()).fold((0.0, 0.0), |(armor, tough), item| {
            let item = data.item(item.id);
            (armor + item.armor, tough + item.toughness)
        })
    }

    pub fn enchantment(&self, item: &ItemStack, name: &str) -> i32 {
        item.enchantments().iter().find(|(n, _)| rc_data::short(n) == name).map_or(0, |(_, level)| *level)
    }

    /// Visible flags: fire, sneaking, sprinting, swimming, invisible, glowing, gliding.
    pub fn visible_flags(&self) -> u8 {
        u8::from(self.fire > 0)
            | u8::from(self.sneaking) << 1
            | u8::from(self.sprinting) << 3
            | u8::from(self.pose == Pose::Swimming) << 4
            | u8::from(self.effects.level("invisibility") > 0) << 5
            | u8::from(self.effects.level("glowing") > 0) << 6
            | u8::from(self.soar.gliding > 0) << 7
    }

    /// What the hands do. Bit 0 = active, bit 1 = off hand, bit 2 = spin attack
    pub fn hand_flags(&self) -> u8 {
        let held = self.blocking.or(self.drawing).map(|(_, offhand)| offhand);
        let hand = self.consuming.map(|c| c.offhand).or(held);
        hand.map_or(0, |offhand| 1 | u8::from(offhand) << 1) | u8::from(self.soar.spin.is_some()) << 2
    }

    /// Everything others need to know about the appearance.
    pub fn metadata(&self) -> Buf {
        let mut meta = Meta::new(self.entity);
        if self.absorption > 0.0 {
            meta = meta.float(17, self.absorption);
        }
        if !self.effects.is_empty() {
            meta = meta.swirl(&self.swirl());
        }
        meta.byte(0, self.visible_flags())
            .pose(self.pose as i32)
            .float(9, if self.alive() { MAX_HEALTH } else { 0.0 })
            .optional_position(14, self.sleeping.map(|(pos, _)| pos))
            .main_hand(self.settings.left_handed)
            .byte(16, self.settings.skin_parts)
            .finish()
    }

    /// Equipment in the order of the packet: hands, feet, legs, chest, head.
    pub fn equipment(&self) -> [&ItemStack; 6] {
        [
            self.hand(false),
            &self.items[OFFHAND],
            &self.items[ARMOR + 3],
            &self.items[ARMOR + 2],
            &self.items[ARMOR + 1],
            &self.items[ARMOR],
        ]
    }

    pub fn abilities(&self) -> Buf {
        let creative = self.mode == GameMode::Creative;
        let invulnerable = !self.mode.mortal();
        let flags = u8::from(invulnerable)
            | u8::from(self.flying) << 1
            | u8::from(self.mode.may_fly()) << 2
            | u8::from(creative) << 3;
        packets::abilities(flags, 0.05, 0.1)
    }

    /// Puts as much as possible into the inventory and leaves the rest in `item`.
    pub fn collect(&mut self, item: &mut ItemStack) -> bool {
        let before = item.count;
        let limit = item.max_stack();
        // Hands first, then partial stacks, then free slots.
        let held = HOTBAR + self.held;
        let order = || [held, OFFHAND].into_iter().chain(HOTBAR..HOTBAR + 9).chain(MAIN..HOTBAR);
        for slot in order() {
            if !self.items[slot].is_empty() {
                self.items[slot].absorb(item, limit);
            }
        }
        for slot in (HOTBAR..HOTBAR + 9).chain(MAIN..HOTBAR) {
            if self.items[slot].is_empty() {
                self.items[slot].absorb(item, limit);
            }
        }
        item.count != before
    }

    pub fn to_nbt(&self, data: &GameData) -> Compound {
        // Slots in the file: 0-8 hotbar, 9-35 backpack.
        let mut inventory = vec![ItemStack::EMPTY; 36];
        inventory[..9].clone_from_slice(&self.items[HOTBAR..HOTBAR + 9]);
        inventory[9..].clone_from_slice(&self.items[MAIN..HOTBAR]);
        let mut equipment = Compound::new();
        for (name, slot) in EQUIPMENT {
            if !self.items[slot].is_empty() {
                equipment.put(name, self.items[slot].to_nbt());
            }
        }
        let doubles = |v: [f64; 3]| v.into_iter().map(Nbt::Double).collect::<Vec<_>>();
        let creative = self.mode == GameMode::Creative;
        let abilities = Compound::new()
            .with("flying", self.flying)
            .with("mayfly", self.mode.may_fly())
            .with("invulnerable", self.mode.may_fly())
            .with("instabuild", creative)
            .with("mayBuild", matches!(self.mode, GameMode::Survival | GameMode::Creative))
            .with("flySpeed", 0.05f32)
            .with("walkSpeed", 0.1f32);
        let mut out = self
            .kept
            .clone()
            .with("DataVersion", data.data_version)
            .with("Tags", scores::tags_to_nbt(&self.tags))
            .with("Dimension", self.dim.name())
            .with("Pos", doubles(self.pos))
            .with("Rotation", vec![Nbt::Float(self.yaw), Nbt::Float(self.pitch)])
            .with("OnGround", self.ground)
            .with("fall_distance", self.fall)
            .with("Health", if self.alive() || self.credits { self.health } else { 0.0 })
            .with("AbsorptionAmount", self.absorption)
            .with("active_effects", self.effects.to_nbt())
            .with("Air", self.air as i16)
            .with("Fire", self.fire as i16)
            .with("foodLevel", self.food)
            .with("foodSaturationLevel", self.saturation)
            .with("foodExhaustionLevel", self.exhaustion)
            .with("foodTickTimer", self.food_timer)
            .with("XpLevel", self.xp_level)
            .with("XpP", self.xp_progress)
            .with("XpTotal", self.xp_total)
            .with("XpSeed", self.fortune)
            .with("seenCredits", self.seen_credits)
            .with("playerGameType", self.mode as i32)
            .with("SelectedItemSlot", self.held as i32)
            .with("Inventory", items_to_nbt(&inventory))
            .with("equipment", equipment)
            .with("EnderItems", items_to_nbt(&self.ender))
            .with("abilities", abilities);
        if let Some(pos) = self.respawn {
            let pos = Nbt::IntArray(vec![pos.x, pos.y, pos.z]);
            out.put("respawn", Compound::new().with("dimension", self.respawn_dim.name()).with("pos", pos));
        }
        out
    }

    /// Takes over saved data. `false` if it comes from another dimension and the position is
    /// therefore not valid.
    pub fn load_nbt(&mut self, data: &GameData, tag: &Compound) -> bool {
        // From older versions only what is known, because once saved everything counts as current.
        if tag.int("DataVersion") == Some(i64::from(data.data_version)) {
            self.kept = tag.clone();
            self.kept.0.retain(|(key, _)| !matches!(key.as_str(), "DeathTime" | "HurtTime"));
        }
        let int = |key: &str, default: i32| tag.int(key).map_or(default, |v| v as i32);
        let float = |key: &str, default: f32| tag.double(key).map_or(default, |v| v as f32);
        let finite = |v: f32, default: f32| if v.is_finite() { v } else { default };
        self.tags = scores::tags_from_nbt(tag);
        self.mode = GameMode::from_id(int("playerGameType", 0)).unwrap_or(GameMode::Survival);
        self.effects = Effects::from_nbt(tag.list("active_effects").unwrap_or_default());
        self.health = finite(float("Health", MAX_HEALTH), MAX_HEALTH).clamp(0.0, self.max_health());
        let spare = self.affected("max_absorption", 0.0) as f32;
        self.absorption = finite(float("AbsorptionAmount", 0.0), 0.0).clamp(0.0, spare);
        self.air = int("Air", MAX_AIR).clamp(-20, MAX_AIR);
        self.fire = int("Fire", 0).max(0);
        self.fall = tag.double("fall_distance").filter(|f| f.is_finite()).unwrap_or(0.0);
        self.food = int("foodLevel", 20).clamp(0, 20);
        self.saturation = finite(float("foodSaturationLevel", 5.0), 0.0).clamp(0.0, 20.0);
        self.exhaustion = finite(float("foodExhaustionLevel", 0.0), 0.0).clamp(0.0, 40.0);
        self.food_timer = int("foodTickTimer", 0);
        self.xp_level = int("XpLevel", 0).max(0);
        self.xp_progress = finite(float("XpP", 0.0), 0.0).clamp(0.0, 1.0);
        self.xp_total = int("XpTotal", 0).max(0);
        self.fortune = int("XpSeed", self.fortune);
        self.seen_credits = int("seenCredits", 0) != 0;
        self.held = int("SelectedItemSlot", 0).clamp(0, 8) as usize;
        let mut inventory = items_from_nbt(tag.list("Inventory").unwrap_or_default(), 36);
        for (slot, item) in inventory.drain(..).enumerate() {
            self.items[if slot < 9 { HOTBAR + slot } else { slot }] = item;
        }
        if let Some(equipment) = tag.compound("equipment") {
            for (name, slot) in EQUIPMENT {
                self.items[slot] = equipment.compound(name).map_or(ItemStack::EMPTY, ItemStack::from_nbt);
            }
        }
        self.ender = items_from_nbt(tag.list("EnderItems").unwrap_or_default(), 27);
        self.flying = self.mode.may_fly() && tag.compound("abilities").and_then(|a| a.int("flying")) == Some(1);
        if let Some(respawn) = tag.compound("respawn")
            && let Some(dim) = respawn.string("dimension").map_or(Some(Dim::Overworld), Dim::by_name)
            && let Some(Nbt::IntArray(pos)) = respawn.get("pos")
            && let [x, y, z] = pos[..]
        {
            (self.respawn, self.respawn_dim) = (Some(BlockPos::new(x, y, z)), dim);
            self.kept.0.retain(|(key, _)| key != "respawn");
        }
        let numbers =
            |key: &str| -> Vec<f64> { tag.list(key).unwrap_or_default().iter().filter_map(Nbt::as_f64).collect() };
        let home = tag.string("Dimension").map_or(Some(Dim::Overworld), Dim::by_name);
        self.dim = home.unwrap_or_default();
        if let [x, y, z] = numbers("Pos")[..]
            && [x, y, z].iter().all(|v| v.abs() < 3.0e7)
        {
            self.pos = [x, y, z];
            if let [yaw, pitch] = numbers("Rotation")[..] {
                self.yaw = finite(yaw as f32, 0.0);
                self.pitch = finite(pitch as f32, 0.0).clamp(-90.0, 90.0);
            }
            return home.is_some();
        }
        false
    }
}

/// Names in the saved data and slots in the inventory
const EQUIPMENT: [(&str, usize); 5] =
    [("head", ARMOR), ("chest", ARMOR + 1), ("legs", ARMOR + 2), ("feet", ARMOR + 3), ("offhand", OFFHAND)];

/// All players on the server. A [`Pid`] stays valid as long as someone is online.
#[derive(Default)]
pub struct Players {
    slots: Vec<Option<Box<Player>>>,
    entities: FxHashMap<i32, Pid>,
    /// The dimension being worked on
    pub here: Dim,
}

impl Players {
    pub fn insert(&mut self, player: Player) -> Pid {
        let entity = player.entity;
        let pid = self.slots.iter().position(Option::is_none).unwrap_or(self.slots.len());
        if pid == self.slots.len() {
            self.slots.push(None);
        }
        self.slots[pid] = Some(Box::new(player));
        self.entities.insert(entity, pid);
        pid
    }

    pub fn remove(&mut self, pid: Pid) -> Option<Box<Player>> {
        let player = self.slots.get_mut(pid)?.take()?;
        self.entities.remove(&player.entity);
        Some(player)
    }

    pub fn len(&self) -> usize {
        self.entities.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    pub fn get(&self, pid: Pid) -> Option<&Player> {
        self.slots.get(pid)?.as_deref()
    }

    pub fn get_mut(&mut self, pid: Pid) -> Option<&mut Player> {
        self.slots.get_mut(pid)?.as_deref_mut()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Pid, &Player)> {
        self.slots.iter().enumerate().filter_map(|(pid, p)| Some((pid, p.as_deref()?)))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Pid, &mut Player)> {
        self.slots.iter_mut().enumerate().filter_map(|(pid, p)| Some((pid, p.as_deref_mut()?)))
    }

    pub fn ids(&self) -> Vec<Pid> {
        self.iter().map(|(pid, _)| pid).collect()
    }

    /// Everyone in the dimension being worked on. Positions only mean something among them.
    pub fn locals(&self) -> impl Iterator<Item = (Pid, &Player)> {
        self.iter().filter(|(_, p)| p.dim == self.here)
    }

    pub fn locals_mut(&mut self) -> impl Iterator<Item = (Pid, &mut Player)> {
        let here = self.here;
        self.iter_mut().filter(move |(_, p)| p.dim == here)
    }

    pub fn local_ids(&self) -> Vec<Pid> {
        self.locals().map(|(pid, _)| pid).collect()
    }

    /// Player with this entity ID in any dimension
    pub fn anywhere(&self, entity: i32) -> Option<Pid> {
        self.entities.get(&entity).copied()
    }

    /// Player with this entity ID, if they are in the dimension being worked on
    pub fn by_entity(&self, entity: i32) -> Option<Pid> {
        self.entities.get(&entity).copied().filter(|pid| self.get(*pid).is_some_and(|p| p.dim == self.here))
    }

    /// Exact name first, otherwise an unambiguous beginning.
    pub fn by_name(&self, name: &str) -> Option<Pid> {
        if let Some((pid, _)) = self.iter().find(|(_, p)| p.name().eq_ignore_ascii_case(name)) {
            return Some(pid);
        }
        let name = name.to_ascii_lowercase();
        let mut found =
            self.iter().filter(|(_, p)| !name.is_empty() && p.name().to_ascii_lowercase().starts_with(&name));
        match (found.next(), found.next()) {
            (Some((pid, _)), None) => Some(pid),
            _ => None,
        }
    }
}

impl std::ops::Index<Pid> for Players {
    type Output = Player;

    fn index(&self, pid: Pid) -> &Player {
        self.slots[pid].as_deref().expect("Player is no longer there")
    }
}

impl std::ops::IndexMut<Pid> for Players {
    fn index_mut(&mut self, pid: Pid) -> &mut Player {
        self.slots[pid].as_deref_mut().expect("Player is no longer there")
    }
}
