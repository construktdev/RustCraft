//! Visitors: patrols, raids on villages and wandering traders.

use rc_protocol::{BlockPos, Compound, Nbt, Text, Uuid};
use rc_world::{ChunkPos, ItemStack};

use crate::effects::Effect;
use crate::entity::{Entity, Kind};
use crate::level::DAY;
use crate::mobs::{Mob, block_at, distance};
use crate::motion::Aabb;
use crate::packets::{self, boss_bar, sound};
use crate::player::Player;
use crate::server::Server;
use crate::species;
use crate::tame::{uuid_from, uuid_nbt};
use crate::world::Pid;

/// Raiders per wave, the last column is the bonus wave of a strong omen.
const WAVES: [(&str, [u32; 8]); 5] = [
    ("vindicator", [0, 0, 2, 0, 1, 4, 2, 5]),
    ("evoker", [0, 0, 0, 0, 0, 1, 1, 2]),
    ("pillager", [0, 4, 3, 3, 4, 4, 4, 2]),
    ("witch", [0, 0, 0, 0, 3, 0, 0, 1]),
    ("ravager", [0, 0, 0, 1, 0, 1, 0, 2]),
];
/// Ticks between two waves
const PAUSE: i32 = 300;
/// Ticks after which even the longest raid ends
const LONGEST: i32 = 48_000;
/// Ticks for which the result is shown
const EPILOGUE: i32 = 600;
/// Distance up to which players take part
const BATTLEFIELD: f64 = 96.0;
/// Distance up to which villagers belong to the same village
const VILLAGE: f64 = 48.0;
const STAY: i32 = 48_000;

/// Membership of a creature in a patrol or raid
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Band {
    pub captain: bool,
    /// Raid it belongs to
    pub raid: Option<i32>,
    /// Place it marches to
    pub goal: Option<BlockPos>,
    /// Ticks for which the bell makes it glow
    pub glow: i32,
}

impl Band {
    pub fn store(&self, tag: &mut Compound) {
        tag.put("PatrolLeader", self.captain).put("Patrolling", true);
        if let Some(raid) = self.raid {
            tag.put("RaidId", raid);
        }
        if let Some(goal) = self.goal {
            tag.put("patrol_target", Nbt::IntArray(vec![goal.x, goal.y, goal.z]));
        }
    }

    pub fn restore(tag: &Compound) -> Option<Box<Self>> {
        let captain = tag.int("PatrolLeader").unwrap_or(0) != 0;
        let raid = tag.int("RaidId").map(|id| id as i32);
        let goal = match tag.get("patrol_target") {
            Some(Nbt::IntArray(at)) if at.len() == 3 => Some(BlockPos::new(at[0], at[1], at[2])),
            _ => None,
        };
        let known = captain || raid.is_some() || tag.int("Patrolling").unwrap_or(0) != 0;
        known.then(|| Box::new(Self { captain, raid, goal, glow: 0 }))
    }
}

/// The banner on the head of a captain
pub fn ominous_banner() -> ItemStack {
    let data = rc_data::data();
    let mut banner = ItemStack::new(data.item_id("white_banner").unwrap_or(0), 1);
    // Pattern and color, from the bottom up
    let layers = [
        ("rhombus", 9),
        ("stripe_bottom", 8),
        ("stripe_center", 7),
        ("border", 8),
        ("stripe_middle", 15),
        ("half_horizontal", 8),
        ("circle", 8),
        ("border", 15),
    ];
    let known = data.synced.iter().find(|(name, _)| name == "minecraft:banner_pattern").map(|(_, list)| list);
    let layers: Option<Vec<(i32, i32)>> = known.and_then(|known| {
        let id = |name: &str| known.iter().position(|k| rc_data::short(k) == name);
        layers.iter().map(|(name, color)| Some((id(name)? as i32, *color))).collect()
    });
    banner.set_patterns(&layers.unwrap_or_default());
    banner.set_title(&Text::translate("block.minecraft.ominous_banner", Vec::new()));
    banner
}

/// A bar at the top of the screen and who can see it
#[derive(Debug)]
pub struct Bar {
    id: Uuid,
    seen: Vec<i32>,
    /// Whether it brings music and fog with it
    dread: bool,
}

impl Bar {
    pub fn new(id: Uuid) -> Self {
        Self { id, seen: Vec::new(), dread: false }
    }

    pub fn dread(id: Uuid) -> Self {
        Self { dread: true, ..Self::new(id) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Open,
    Won,
    Lost,
}

#[derive(Debug)]
struct Raid {
    id: i32,
    center: BlockPos,
    omen: i32,
    /// Waves that already came and that come in total
    wave: i32,
    waves: i32,
    /// Combined health of the current wave at its start
    strength: f32,
    pause: i32,
    ticks: i32,
    heroes: Vec<Uuid>,
    outcome: Outcome,
    epilogue: i32,
    bar: Bar,
    /// After loading, the raiders first have to show up.
    settling: i32,
}

impl Raid {
    fn new(id: i32, center: BlockPos, omen: i32, difficulty: i32, uuid: Uuid) -> Self {
        let waves = [0, 3, 5, 7][difficulty.clamp(0, 3) as usize] + i32::from(omen > 1);
        Self {
            id,
            center,
            omen,
            wave: 0,
            waves,
            strength: 0.0,
            pause: PAUSE,
            ticks: 0,
            heroes: Vec::new(),
            outcome: Outcome::Open,
            epilogue: EPILOGUE,
            bar: Bar::new(uuid),
            settling: 0,
        }
    }

    fn middle(&self) -> [f64; 3] {
        [f64::from(self.center.x) + 0.5, f64::from(self.center.y), f64::from(self.center.z) + 0.5]
    }

    fn store(&self) -> Nbt {
        let heroes = self.heroes.iter().map(|id| uuid_nbt(*id)).collect();
        let tag = Compound::new()
            .with("Id", self.id)
            .with("Center", Nbt::IntArray(vec![self.center.x, self.center.y, self.center.z]))
            .with("Omen", self.omen)
            .with("Wave", self.wave)
            .with("Waves", self.waves)
            .with("Strength", self.strength)
            .with("Pause", self.pause)
            .with("Ticks", self.ticks)
            .with("Heroes", Nbt::List(heroes));
        Nbt::Compound(tag)
    }

    fn restore(tag: &Compound, uuid: Uuid) -> Option<Self> {
        let int = |key: &str| tag.int(key).map(|v| v as i32);
        let Some(Nbt::IntArray(at)) = tag.get("Center") else { return None };
        let [x, y, z] = at[..] else { return None };
        let mut raid = Self::new(int("Id")?, BlockPos::new(x, y, z), int("Omen")?, 1, uuid);
        (raid.wave, raid.waves) = (int("Wave")?.max(0), int("Waves")?.clamp(1, 8));
        raid.strength = tag.double("Strength").unwrap_or(0.0) as f32;
        raid.pause = int("Pause").unwrap_or(PAUSE);
        raid.ticks = int("Ticks").unwrap_or(0);
        raid.heroes = tag.list("Heroes").unwrap_or_default().iter().filter_map(|id| uuid_from(Some(id))).collect();
        raid.settling = 200;
        Some(raid)
    }
}

/// How many raiders of a kind certainly come with this wave
fn wave_size(kind: usize, wave: i32, bonus: bool) -> u32 {
    WAVES[kind].1[if bonus { 7 } else { wave.clamp(0, 7) as usize }]
}

/// Everything that comes by without being asked
#[derive(Debug, Default)]
pub struct Saga {
    raids: Vec<Raid>,
    next_raid: i32,
    /// Ticks until the next patrol
    patrol: i32,
    /// Ticks until the next visit of a trader is possible and its probability in percent
    trader: i32,
    chance: u32,
    /// Bars of the bosses by entity
    pub bars: Vec<(i32, Bar)>,
}

impl Saga {
    pub fn store(&self) -> Compound {
        let open = self.raids.iter().filter(|raid| raid.outcome == Outcome::Open);
        Compound::new()
            .with("Raids", Nbt::List(open.map(Raid::store).collect()))
            .with("NextRaid", self.next_raid)
            .with("PatrolDelay", self.patrol)
            .with("TraderDelay", self.trader)
            .with("TraderChance", self.chance as i32)
    }

    pub fn restore(tag: &Compound) -> Self {
        let int = |key: &str, other: i32| tag.int(key).map_or(other, |v| v as i32);
        let raids = tag.list("Raids").unwrap_or_default().iter().filter_map(Nbt::as_compound);
        Self {
            raids: raids.filter_map(|raid| Raid::restore(raid, fresh_id())).collect(),
            next_raid: int("NextRaid", 1),
            patrol: int("PatrolDelay", 12_000),
            trader: int("TraderDelay", DAY as i32),
            chance: int("TraderChance", 25).clamp(25, 75) as u32,
            bars: Vec::new(),
        }
    }
}

pub fn fresh_id() -> Uuid {
    Uuid(rand::random())
}

impl Mob {
    fn captain(&self) -> bool {
        self.band.as_ref().is_some_and(|band| band.captain)
    }

    pub fn raid(&self) -> Option<i32> {
        self.band.as_ref()?.raid
    }
}

impl Server {
    // ---- Bars ------------------------------------------------------------------------

    /// Shows a bar to everyone who fits, and takes it away from everyone else.
    pub fn show_bar(&mut self, bar: &mut Bar, title: &Text, share: f32, color: i32, fits: impl Fn(&Player) -> bool) {
        let update = packets::boss_bar_update(bar.id, title, share, color);
        let here = self.world.dim;
        for (_, player) in self.players.iter_mut() {
            let known = bar.seen.contains(&player.entity);
            match (known, player.dim == here && fits(player)) {
                (false, true) => {
                    player.out.send(packets::boss_bar_show(bar.id, title, share, color, bar.dread));
                    bar.seen.push(player.entity);
                }
                (true, true) => update.iter().for_each(|part| player.out.send(part.clone())),
                (true, false) => {
                    player.out.send(packets::boss_bar_hide(bar.id));
                    bar.seen.retain(|id| *id != player.entity);
                }
                _ => {}
            }
        }
    }

    pub fn hide_bar(&mut self, bar: &mut Bar) {
        for id in std::mem::take(&mut bar.seen) {
            if let Some(pid) = self.players.anywhere(id) {
                self.players[pid].out.send(packets::boss_bar_hide(bar.id));
            }
        }
    }

    // ---- Places ----------------------------------------------------------------------

    /// Center of the village at this place: where its residents live and work
    pub fn village_at(&self, pos: [f64; 3]) -> Option<BlockPos> {
        let area = Aabb::standing(pos, 0.0, 0.0).grown([VILLAGE, 32.0, VILLAGE]);
        let (mut sum, mut count) = ([0i64; 3], 0);
        for index in self.mobs_near(area) {
            let Some(Kind::Mob(mob)) = self.entities.get(index).map(|e| &e.kind) else { continue };
            let Some(folk) = mob.folk.as_ref().filter(|_| mob.species.name == "villager") else { continue };
            for place in [folk.bed, folk.job, folk.bell].into_iter().flatten() {
                sum = [sum[0] + i64::from(place.x), sum[1] + i64::from(place.y), sum[2] + i64::from(place.z)];
                count += 1;
            }
        }
        (count > 0).then(|| {
            let [x, y, z] = sum.map(|v| v.div_euclid(count) as i32);
            BlockPos::new(x, y, z)
        })
    }

    /// Dry surface at a random place in this ring
    pub fn landing(&mut self, center: [f64; 3], (near, far): (f64, f64)) -> Option<[f64; 3]> {
        for _ in 0..20 {
            let (sin, cos) = (self.rng.f64() * std::f64::consts::TAU).sin_cos();
            let reach = near + self.rng.f64() * (far - near);
            let (x, z) = ((center[0] + sin * reach).floor() as i32, (center[2] + cos * reach).floor() as i32);
            if !self.world.is_loaded(ChunkPos::of(BlockPos::new(x, 0, z))) {
                continue;
            }
            let y = self.surface(x, z);
            let under = self.world.block(BlockPos::new(x, y - 1, z));
            let spot = [f64::from(x) + 0.5, f64::from(y), f64::from(z) + 0.5];
            let free = !self.world.collides(Aabb::standing([spot[0], spot[1] + 0.01, spot[2]], 0.6, 1.95));
            if free && self.data.fluid[usize::from(under)] == 0 && !self.data.collision(under).is_empty() {
                return Some(spot);
            }
        }
        None
    }

    // ---- Schedule --------------------------------------------------------------------

    pub fn tick_saga(&mut self) {
        self.tick_raids();
        if self.world.tick.is_multiple_of(10) {
            self.tick_bars();
        }
        if self.players.is_empty() || !self.level.rules.spawn_mobs {
            return;
        }
        self.saga.patrol -= 1;
        if self.saga.patrol <= 0 {
            self.saga.patrol = 12_000 + self.rng.below(1200) as i32;
            let due = self.level.clock >= 5 * DAY && self.level.is_day() && self.level.difficulty > 0;
            if due && self.level.rules.spawn_patrols && self.rng.below(5) == 0 {
                self.send_patrol(None);
            }
        }
        self.saga.trader -= 1;
        if self.saga.trader <= 0 {
            self.saga.trader = DAY as i32;
            if !self.level.rules.spawn_wandering_traders {
                return;
            }
            let chance = self.saga.chance.max(25);
            self.saga.chance = (chance + 25).min(75);
            if self.rng.below(100) < chance && self.rng.below(10) == 0 && self.send_trader(None) {
                self.saga.chance = 25;
            }
        }
    }

    fn someone(&mut self) -> Option<Pid> {
        let present: Vec<Pid> = self.players.locals().filter(|(_, p)| p.present()).map(|(pid, _)| pid).collect();
        (!present.is_empty()).then(|| present[self.rng.below(present.len() as u32) as usize])
    }

    /// A patrol of pillagers appears near a player.
    pub fn send_patrol(&mut self, near: Option<Pid>) -> bool {
        let Some(pid) = near.or_else(|| self.someone()) else { return false };
        let pos = self.players[pid].pos;
        if near.is_none() && self.village_at(pos).is_some() {
            return false;
        }
        let Some(spot) = self.landing(pos, (24.0, 48.0)) else { return false };
        if self.biome_tagged(block_at(spot), "without_patrol_spawns") {
            return false;
        }
        let Some(pillager) = species::by_name("pillager") else { return false };
        let size = 2 + self.rng.below(1 + self.level.difficulty.max(0) as u32);
        let goal = self.far_goal(spot);
        for i in 0..size {
            let place = if i == 0 { Some(spot) } else { self.landing(spot, (0.0, 5.0)) };
            self.spawn_mob(pillager, place.unwrap_or(spot), |mob| {
                mob.band = Some(Box::new(Band { captain: i == 0, goal: Some(goal), ..Band::default() }));
            });
        }
        true
    }

    fn far_goal(&mut self, from: [f64; 3]) -> BlockPos {
        let mut side = || self.rng.below(1000) as i32 - 500;
        block_at(from).offset(side(), 0, side())
    }

    /// A wandering trader arrives with two llamas.
    pub fn send_trader(&mut self, near: Option<Pid>) -> bool {
        let Some(pid) = near.or_else(|| self.someone()) else { return false };
        let pos = self.players[pid].pos;
        let village = self.village_at(pos).map(|p| [f64::from(p.x) + 0.5, f64::from(p.y), f64::from(p.z) + 0.5]);
        let range = if near.is_some() { (4.0, 8.0) } else { (8.0, 48.0) };
        let Some(spot) = self.landing(village.unwrap_or(pos), range) else { return false };
        if self.biome_tagged(block_at(spot), "without_wandering_trader_spawns") {
            return false;
        }
        let kinds = (species::by_name("wandering_trader"), species::by_name("trader_llama"));
        let (Some(trader), Some(llama)) = kinds else { return false };
        let arrived = self.spawn_mob(trader, spot, |mob| {
            mob.kept = true;
            if let Some(folk) = &mut mob.folk {
                folk.stay = STAY;
            }
        });
        let Some(holder) = arrived.and_then(|i| self.entities.get(i)).map(|e| e.id) else { return false };
        for _ in 0..2 {
            let place = self.landing(spot, (1.0, 4.0)).unwrap_or(spot);
            self.spawn_mob(llama, place, |mob| (mob.rope.holder, mob.kept) = (Some(holder), true));
        }
        self.sound("entity.wandering_trader.reappeared", sound::NEUTRAL, spot, 1.0, 1.0);
        true
    }

    /// The llamas of a trader leave together with it.
    pub fn take_leave(&mut self, trader: i32) {
        for index in self.leashed_to(trader).collect::<Vec<_>>() {
            let llama = matches!(self.entities.get(index).map(|e| &e.kind),
                Some(Kind::Mob(mob)) if mob.species.name == "trader_llama");
            if llama {
                self.remove_entity(index);
            }
        }
    }

    // ---- Omens -----------------------------------------------------------------------

    /// Someone with a bad omen has entered a village.
    pub fn portend(&mut self, pid: Pid, level: u8) {
        let player = &self.players[pid];
        if self.level.difficulty == 0 || !self.level.rules.raids || !player.present() {
            return;
        }
        let (pos, cell) = (player.pos, ChunkPos::at(player.pos[0], player.pos[2]));
        if !self.world.is_loaded(cell) || self.village_at(pos).is_none() {
            return;
        }
        if let (Some(bad), Some(raid)) = (self.data.effect_id("bad_omen"), self.data.effect_id("raid_omen")) {
            self.remove_effect(pid, bad);
            self.add_effect(pid, Effect::new((raid, 600, level)), 1.0, None);
            self.sound("event.mob_effect.raid_omen", sound::PLAYERS, pos, 1.0, 1.0);
        }
    }

    /// The omen comes true. `false` if there is no village here.
    pub fn start_raid(&mut self, pid: Pid, level: i32) -> bool {
        let (pos, difficulty) = (self.players[pid].pos, self.level.difficulty);
        if difficulty == 0 || !self.level.rules.raids {
            return false;
        }
        let Some(center) = self.village_at(pos) else { return false };
        let open = |raid: &&mut Raid| raid.outcome == Outcome::Open && distance(raid.middle(), pos) < BATTLEFIELD;
        if let Some(raid) = self.saga.raids.iter_mut().find(open) {
            raid.omen = (raid.omen + level).min(5);
            return true;
        }
        self.saga.next_raid += 1;
        let raid = Raid::new(self.saga.next_raid, center, level.clamp(1, 5), difficulty, fresh_id());
        self.saga.raids.push(raid);
        true
    }

    /// Ends all raids at once.
    pub fn stop_raids(&mut self) -> usize {
        let raids = std::mem::take(&mut self.saga.raids);
        let count = raids.len();
        for mut raid in raids {
            self.hide_bar(&mut raid.bar);
            self.disband(raid.id);
        }
        count
    }

    fn disband(&mut self, raid: i32) {
        for (_, entity) in self.entities.iter_mut() {
            if let Kind::Mob(mob) = &mut entity.kind
                && mob.raid() == Some(raid)
            {
                // From now on they are ordinary monsters again.
                (mob.band, mob.kept) = (None, false);
            }
        }
    }

    // ---- Raids -----------------------------------------------------------------------

    fn tick_raids(&mut self) {
        for mut raid in std::mem::take(&mut self.saga.raids) {
            if self.tick_raid(&mut raid) {
                self.saga.raids.push(raid);
            } else {
                self.hide_bar(&mut raid.bar);
                self.disband(raid.id);
            }
        }
    }

    /// Advances a raid. `false` if it is over.
    fn tick_raid(&mut self, raid: &mut Raid) -> bool {
        let middle = raid.middle();
        if !self.world.is_simulated(ChunkPos::of(raid.center)) {
            return true;
        }
        if self.level.difficulty == 0 || !self.level.rules.raids {
            return false;
        }
        raid.ticks += 1;
        let shows = raid.ticks % 10 == 1;
        let here = move |player: &Player| distance(player.pos, middle) < BATTLEFIELD;
        if raid.outcome != Outcome::Open {
            raid.epilogue -= 1;
            if shows {
                let word = if raid.outcome == Outcome::Won { "victory" } else { "defeat" };
                let title = Text::translate(&format!("event.minecraft.raid.{word}.full"), Vec::new());
                self.show_bar(&mut raid.bar, &title, f32::from(raid.outcome == Outcome::Lost), boss_bar::RED, here);
            }
            return raid.epilogue > 0;
        }
        if raid.ticks > LONGEST {
            return false;
        }
        if raid.settling > 0 {
            raid.settling -= 1;
            return true;
        }
        if raid.ticks % 20 == 0 && self.village_at(middle).is_none() {
            // Nobody is left to defend.
            if raid.wave == 0 {
                return false;
            }
            raid.outcome = Outcome::Lost;
            raid.ticks = 0;
            return true;
        }
        let (mut left, mut health) = (0, 0.0);
        for (_, entity) in self.entities.iter() {
            if let Kind::Mob(mob) = &entity.kind
                && mob.raid() == Some(raid.id)
                && mob.alive()
            {
                left += 1;
                health += mob.health;
            }
        }
        let title = Text::translate("event.minecraft.raid", Vec::new());
        if left > 0 {
            if shows {
                let title = if left <= 2 {
                    let rest =
                        Text::translate("event.minecraft.raid.raiders_remaining", vec![Text::new(left.to_string())]);
                    title.push(" - ").push(rest)
                } else {
                    title
                };
                let share = (health / raid.strength.max(1.0)).clamp(0.0, 1.0);
                self.show_bar(&mut raid.bar, &title, share, boss_bar::RED, here);
            }
            return true;
        }
        if raid.wave >= raid.waves {
            self.celebrate(raid);
            return true;
        }
        raid.pause -= 1;
        if raid.pause > 0 {
            if shows {
                let share = (PAUSE - raid.pause) as f32 / PAUSE as f32;
                self.show_bar(&mut raid.bar, &title, share, boss_bar::RED, here);
            }
            return true;
        }
        raid.pause = PAUSE;
        self.send_wave(raid)
    }

    /// The next wave gathers outside the village. `false` if there is no place for it.
    fn send_wave(&mut self, raid: &mut Raid) -> bool {
        let middle = raid.middle();
        let spot = self.landing(middle, (32.0, 52.0)).or_else(|| self.landing(middle, (16.0, 32.0)));
        let Some(spot) = spot else { return false };
        raid.wave += 1;
        raid.strength = 0.0;
        let bonus = raid.omen > 1 && raid.wave == raid.waves;
        let difficulty = self.level.difficulty;
        let mut led = false;
        for (kind, (name, _)) in WAVES.iter().enumerate() {
            let extra = match *name {
                "vindicator" | "pillager" => [0, 1, 1, 2][difficulty.clamp(0, 3) as usize],
                "witch" => u32::from(difficulty > 1 && raid.wave > 2 && raid.wave != 4),
                "ravager" => u32::from(difficulty > 1 && bonus),
                _ => 0,
            };
            let count = wave_size(kind, raid.wave, bonus) + self.rng.below(extra + 1);
            for number in 0..count {
                let captain = !led && !matches!(*name, "witch" | "ravager");
                led |= captain;
                let place = self.landing(spot, (0.0, 5.0)).unwrap_or(spot);
                let beast = self.recruit(raid, name, place, captain);
                let rider = match (*name, raid.wave) {
                    ("ravager", 5) => "pillager",
                    ("ravager", 7..) if number == 0 => "evoker",
                    ("ravager", 7..) => "vindicator",
                    _ => continue,
                };
                if let (Some(beast), Some(rider)) = (beast, self.recruit(raid, rider, place, false)) {
                    self.mount(rider, beast);
                }
            }
        }
        // Everyone on the battlefield hears from which direction they come.
        if let Some(horn) = self.sound_id("event.raid.horn") {
            for (_, player) in self.players.locals_mut().filter(|(_, p)| distance(p.pos, middle) < BATTLEFIELD) {
                let away = distance(spot, player.pos).max(1.0);
                let from = std::array::from_fn(|i| player.pos[i] + (spot[i] - player.pos[i]) / away * 13.0);
                player.out.send(packets::sound(horn, sound::NEUTRAL, from, 64.0, 1.0, 0));
            }
        }
        true
    }

    fn recruit(&mut self, raid: &mut Raid, name: &str, pos: [f64; 3], captain: bool) -> Option<i32> {
        let band = Band { captain, raid: Some(raid.id), goal: Some(raid.center), glow: 0 };
        let index =
            self.spawn_mob(species::by_name(name)?, pos, |mob| (mob.band, mob.kept) = (Some(Box::new(band)), true));
        let entity = self.entities.get(index?)?;
        if let Kind::Mob(mob) = &entity.kind {
            raid.strength += mob.health;
        }
        Some(entity.id)
    }

    fn celebrate(&mut self, raid: &mut Raid) {
        raid.outcome = Outcome::Won;
        raid.ticks = 0;
        let Some(hero) = self.data.effect_id("hero_of_the_village") else { return };
        let level = (raid.omen - 1).clamp(0, 4) as u8;
        for pid in self.players.local_ids() {
            if self.players[pid].present() && raid.heroes.contains(&self.players[pid].profile.id) {
                self.add_effect(pid, Effect::new((hero, 48_000, level)), 1.0, None);
            }
        }
        for index in self.mobs_near(Aabb::standing(raid.middle(), 0.0, 0.0).grown([VILLAGE, 32.0, VILLAGE])) {
            let Some(entity) = self.entities.get(index) else { continue };
            if matches!(&entity.kind, Kind::Mob(mob) if mob.species.name == "villager") {
                let (id, cell, pos) = (entity.id, entity.cell, entity.pos);
                self.tracker.emit(cell, &packets::entity_event(id, 14));
                self.sound("entity.villager.celebrate", sound::NEUTRAL, pos, 1.0, 1.0);
            }
        }
    }

    /// Someone fell who belonged to a patrol or a raid.
    pub fn mourn(&mut self, entity: &Entity, mob: &Mob, killer: Option<Pid>) {
        if let (Some(raid), Some(pid)) = (mob.raid(), killer) {
            let who = self.players[pid].profile.id;
            if let Some(raid) = self.saga.raids.iter_mut().find(|r| r.id == raid)
                && !raid.heroes.contains(&who)
            {
                raid.heroes.push(who);
            }
        }
        if mob.captain() && self.level.rules.mob_drops {
            self.scatter(entity.pos, ominous_banner());
        }
    }

    // ---- On the march ----------------------------------------------------------------

    /// Leads members of a patrol or raid to their goal. `true` if they are on their way.
    pub fn march(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if let Some(band) = &mut mob.band
            && band.glow > 0
        {
            band.glow -= 1;
            mob.dirty |= band.glow == 0;
        }
        let Some(band) = &mob.band else { return false };
        let (Some(goal), raid) = (band.goal, band.raid) else { return false };
        let to = [f64::from(goal.x) + 0.5, f64::from(goal.y), f64::from(goal.z) + 0.5];
        let away = (to[0] - entity.pos[0]).hypot(to[2] - entity.pos[2]);
        if away < if raid.is_some() { 12.0 } else { 10.0 } {
            if raid.is_some() {
                return false;
            }
            let next = self.far_goal(entity.pos);
            if let Some(band) = &mut mob.band {
                band.goal = Some(next);
            }
            return true;
        }
        if mob.resting() {
            // Long distances are covered in stages, with a little spread around obstacles.
            let stage = away.min(14.0);
            let mut spread = || self.rng.f64() * 6.0 - 3.0;
            let x = entity.pos[0] + (to[0] - entity.pos[0]) / away * stage + spread();
            let z = entity.pos[2] + (to[2] - entity.pos[2]) / away * stage + spread();
            if !self.world.is_loaded(ChunkPos::at(x, z)) {
                return false;
            }
            let y = f64::from(self.surface(x.floor() as i32, z.floor() as i32));
            self.go(entity, mob, [x, y, z], if raid.is_some() { 1.0 } else { 0.7 });
        }
        true
    }

    /// The bell of a village: raiders nearby start to glow.
    pub fn ring(&mut self, pos: BlockPos, state: u16) {
        let center = [f64::from(pos.x) + 0.5, f64::from(pos.y) + 0.5, f64::from(pos.z) + 0.5];
        self.sound("block.bell.use", sound::BLOCKS, center, 2.0, 1.0);
        let face = self
            .data
            .prop(state, "facing")
            .and_then(|name| ["down", "up", "north", "south", "west", "east"].iter().position(|f| *f == name))
            .unwrap_or(2) as u8;
        let block = self.data.block_of[usize::from(state)];
        self.tracker.emit(ChunkPos::of(pos), &packets::block_event(pos, 1, face, block));
        let mut found = false;
        for index in self.mobs_near(Aabb::standing(center, 0.0, 0.0).grown([48.0; 3])) {
            if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind)
                && let Some(band) = mob.band.as_mut().filter(|band| band.raid.is_some())
            {
                (band.glow, mob.dirty, found) = (60, true, true);
            }
        }
        if found {
            self.sound("block.bell.resonate", sound::BLOCKS, center, 1.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waves_grow_with_the_difficulty() {
        let raid = |omen, difficulty| Raid::new(1, BlockPos::new(0, 64, 0), omen, difficulty, Uuid(1)).waves;
        assert_eq!([raid(1, 1), raid(1, 2), raid(1, 3)], [3, 5, 7]);
        assert_eq!(raid(2, 2), 6);
        let total = |wave| (0..WAVES.len()).map(|kind| wave_size(kind, wave, false)).sum::<u32>();
        assert_eq!([total(1), total(3), total(5)], [4, 4, 10]);
        assert!((1..=7).all(|wave| total(wave) > 0));
    }

    #[test]
    fn raids_and_patrols_survive_storage() {
        let mut saga = Saga::restore(&Compound::new());
        assert_eq!((saga.patrol, saga.trader, saga.chance), (12_000, 24_000, 25));
        let mut raid = Raid::new(7, BlockPos::new(-3, 70, 12), 2, 2, Uuid(5));
        (raid.wave, raid.strength) = (3, 88.0);
        raid.heroes.push(Uuid(42));
        saga.raids.push(raid);
        (saga.patrol, saga.chance) = (77, 50);
        let copy = Saga::restore(&saga.store());
        assert_eq!((copy.patrol, copy.chance, copy.raids.len()), (77, 50, 1));
        let raid = &copy.raids[0];
        assert_eq!((raid.id, raid.center, raid.wave, raid.waves), (7, BlockPos::new(-3, 70, 12), 3, 6));
        assert_eq!(raid.heroes, [Uuid(42)]);

        let band = Band { captain: true, raid: Some(7), goal: Some(BlockPos::new(1, 2, 3)), glow: 0 };
        let mut tag = Compound::new();
        band.store(&mut tag);
        assert_eq!(Band::restore(&tag).as_deref(), Some(&band));
        assert!(Band::restore(&Compound::new()).is_none());
    }
}
