//! Where animals and monsters appear on their own.

use rc_data::{GameData, state_flags};
use rc_protocol::{BlockPos, Nbt};
use rc_world::chunk::{Chunk, HULL, MAX_Y, MIN_Y, ZONES};
use rc_world::worldgen::{Random, SEA_LEVEL, is_slime_chunk, population_seed};
use rc_world::{ChunkPos, Dim, ItemStack};
use rustc_hash::FxHashMap;
use serde_json::Value;

use crate::blocks::Hazard;
use crate::entity::Kind;
use crate::mobs::block_at;
use crate::motion::Aabb;
use crate::packets;
use crate::server::Server;
use crate::species::{self, CREATURE, GROUPS, Gait, MONSTER, Species};
use crate::world::Pid;

/// The caps apply to this many chunks, the surroundings of one player.
const AREA: usize = 289;
/// Nothing appears closer than this, neither to players nor to the spawn point.
const CLEAR: f64 = 24.0;
const MONSTER_LIGHT: u32 = 8;
/// So many ticks until the next egg mean that a chicken never lays any: it came with a rider.
const BARREN: i32 = i32::MAX;

/// A group whose members appear one after the other
#[derive(Default)]
pub struct Litter {
    size: u32,
    /// Zombies decide once for the whole group whether they are small.
    small: Option<bool>,
}

struct Entry {
    species: &'static Species,
    count: (i32, i32),
    weight: i32,
}

/// What lives in a biome.
#[derive(Default)]
pub struct Habitat {
    groups: [Vec<Entry>; GROUPS.len()],
    /// How often a new chunk already comes with animals
    herds: f32,
    /// Species that keep their distance from their own kind: how much each one counts, and how much
    /// is tolerated at one place
    costs: Vec<(&'static str, f64, f64)>,
}

/// What appears in the areas of a structure. Without an entry the biome applies.
type Dwellers = [Option<Vec<Entry>>; GROUPS.len()];

/// Structures with residents of their own
#[derive(Default)]
pub struct Lairs(FxHashMap<&'static str, Dwellers>);

#[derive(Default)]
pub struct Census {
    total: [usize; GROUPS.len()],
    /// Creatures in the surroundings of individual players
    local: FxHashMap<Pid, [usize; GROUPS.len()]>,
}

impl Habitat {
    /// The residents of all biomes, ordered by their ID.
    pub fn load(data: &'static GameData) -> Vec<Self> {
        let load = |name: &String| {
            let biome = data.worldgen.rule("biome", name);
            biome.map_or_else(|_| Self::default(), |biome| Self::read(&biome["attributes"]))
        };
        data.registry("minecraft:worldgen/biome").iter().map(load).collect()
    }

    fn read(attributes: &Value) -> Self {
        let value = |key: &str| {
            let value = &attributes[format!("minecraft:gameplay/{key}")];
            if value["argument"].is_null() { value } else { &value["argument"] }
        };
        let spawns = &value("natural_mob_spawns")["spawns_by_category"];
        let costs = value("natural_mob_spawns")["spawn_costs"].as_object().into_iter().flatten();
        let costs = costs.filter_map(|(name, cost)| {
            Some((species::by_name(name)?.name, cost["charge"].as_f64()?, cost["energy_budget"].as_f64()?))
        });
        Self {
            groups: std::array::from_fn(|i| entries(&spawns[GROUPS[i].0])),
            herds: value("creature_world_gen_spawn_probability").as_f64().unwrap_or(0.1) as f32,
            costs: costs.collect(),
        }
    }
}

fn entries(list: &Value) -> Vec<Entry> {
    let entry = |entry: &Value| {
        let count = &entry["count"];
        let bound = |key: &str| count.as_i64().or(count[key].as_i64()).unwrap_or(1) as i32;
        Some(Entry {
            species: species::by_name(entry["type"].as_str()?)?,
            count: (bound("min_inclusive"), bound("max_inclusive")),
            weight: entry["weight"].as_i64()? as i32,
        })
    };
    list.as_array().into_iter().flatten().filter_map(entry).collect()
}

impl Lairs {
    pub fn load(data: &'static GameData) -> Self {
        let mut lairs = FxHashMap::default();
        for (name, _) in data.worldgen.entries.get("structure").into_iter().flatten() {
            let Ok(json) = data.worldgen.rule("structure", name) else { continue };
            let rules = &json["spawn_overrides"];
            let group = |i: usize| rules.get(GROUPS[i].0).map(|rule| entries(&rule["spawns"]));
            if rules.as_object().is_some_and(|rules| !rules.is_empty()) {
                lairs.insert(&**name, std::array::from_fn(group));
            }
        }
        Self(lairs)
    }

    /// Special residents at this place, if a structure determines them there.
    fn at(&self, chunk: &Chunk, p: BlockPos, group: usize) -> Option<&[Entry]> {
        let zones = chunk.extra.as_ref()?.list(ZONES)?;
        let around = || {
            zones.iter().filter_map(Nbt::as_compound).filter_map(|zone| {
                let Some(Nbt::IntArray(corners)) = zone.get("box") else { return None };
                let [x0, y0, z0, x1, y1, z1] = corners[..] else { return None };
                let inside = (x0..=x1).contains(&p.x) && (y0..=y1).contains(&p.y) && (z0..=z1).contains(&p.z);
                zone.string("id").filter(|_| inside)
            })
        };
        // On the bricks of a fortress its residents appear even between its rooms.
        if group == MONSTER
            && p.y > MIN_Y
            && around().any(|id| id == HULL)
            && rc_data::data().block(chunk.get(p.x & 15, p.y - 1, p.z & 15)).short_name() == "nether_bricks"
        {
            return self.0.get("fortress")?[group].as_deref();
        }
        around().find_map(|id| self.0.get(id)?[group].as_deref())
    }
}

/// Who can appear at this place.
fn dwellers<'a>(habitats: &'a [Habitat], lairs: &'a Lairs, chunk: &Chunk, p: BlockPos, group: usize) -> &'a [Entry] {
    let biome = || habitats.get(usize::from(chunk.biome(p.x, p.y, p.z)));
    lairs.at(chunk, p, group).or_else(|| Some(&*biome()?.groups[group])).unwrap_or_default()
}

/// Largest number of creatures of this species appearing together
fn cluster(species: &str) -> usize {
    match species {
        "ghast" => 1,
        "salmon" => 5,
        "horse" | "donkey" | "mule" | "llama" | "zombie_horse" => 6,
        "wolf" | "cod" | "pufferfish" | "tropical_fish" => 8,
        _ => 4,
    }
}

/// A chicken that came with a rider and leaves like a monster
pub fn stray(mob: &crate::mobs::Mob) -> bool {
    mob.species.name == "chicken" && mob.egg > BARREN / 2
}

/// Chooses by weight. `dice` lies between 0 and the sum of all weights.
fn choose(entries: &[Entry], mut dice: i32) -> Option<&Entry> {
    entries.iter().find(|entry| {
        dice -= entry.weight;
        dice < 0
    })
}

fn total(entries: &[Entry]) -> i32 {
    entries.iter().map(|e| e.weight).sum()
}

impl Server {
    /// Lets creatures appear at random places every tick as long as there is room.
    pub fn populate(&mut self) {
        if !self.level.rules.spawn_mobs || self.players.is_empty() || self.simulated().is_empty() {
            return;
        }
        let tick = self.world.tick;
        self.count_mobs(tick.is_multiple_of(20));
        let chunks = std::mem::take(self.simulated());
        let area = chunks.len().min(AREA * self.players.len());
        let start = self.rng.below(chunks.len() as u32) as usize;
        for (group, (_, limit, _, lasting)) in GROUPS.iter().enumerate() {
            if group == MONSTER && (self.level.difficulty == 0 || !self.level.rules.spawn_monsters) {
                continue;
            }
            // Permanent animals are only added rarely.
            if *lasting && !tick.is_multiple_of(400) {
                continue;
            }
            let limit = limit * area / AREA;
            for pos in chunks[start..].iter().chain(&chunks[..start]) {
                if self.census.total[group] >= limit {
                    break;
                }
                self.try_spawning(*pos, group);
            }
        }
        *self.simulated() = chunks;
    }

    fn count_mobs(&mut self, nearby: bool) {
        self.census.total = Default::default();
        if nearby {
            self.census.local.clear();
        }
        for (_, entity) in self.entities.iter() {
            let Kind::Mob(mob) = &entity.kind else { continue };
            if mob.kept || mob.species.group >= GROUPS.len() {
                continue;
            }
            self.census.total[mob.species.group] += 1;
            if nearby {
                for (pid, player) in self.players.locals() {
                    if player.cell.is_some_and(|cell| cell.distance(entity.cell) <= 8) {
                        self.census.local.entry(pid).or_default()[mob.species.group] += 1;
                    }
                }
            }
        }
    }

    /// One attempt in a column of this chunk.
    fn try_spawning(&mut self, cell: ChunkPos, group: usize) {
        let Some(live) = self.world.live(cell) else { return };
        let (x, z) = (self.rng.below(16) as i32, self.rng.below(16) as i32);
        let top = live.chunk.surface_y(x, z);
        let floor = self.world.dim.min_y();
        let y = floor + self.rng.below((top - floor).max(0) as u32 + 1) as i32;
        let outside = y <= floor || y >= self.world.dim.max_y();
        if outside || self.data.has(live.chunk.get(x, y, z), state_flags::CONDUCTOR) {
            return;
        }
        let start = BlockPos::new(cell.x * 16 + x, y, cell.z * 16 + z);
        if dwellers(&self.habitats, &self.lairs, &live.chunk, start, group).is_empty() {
            return;
        }
        let mut born = 0;
        for _ in 0..3 {
            let mut at = start;
            let mut kind: Option<(&'static Species, i32)> = None;
            let mut litter = Litter::default();
            let mut tries = (self.rng.f32() * 4.0).ceil() as i32;
            let mut done = 0;
            while done < tries {
                done += 1;
                let mut sway = || self.rng.below(6) as i32 - self.rng.below(6) as i32;
                at = at.offset(sway(), 0, sway());
                let pos = [f64::from(at.x) + 0.5, f64::from(at.y), f64::from(at.z) + 0.5];
                let Some((pid, away)) = self.nearest_player(pos, GROUPS[group].2, |_| true) else { continue };
                let home = self.level.spawn;
                let from_home = [home.x - at.x, home.y - at.y, home.z - at.z].map(|d| f64::from(d).powi(2));
                let at_home = self.world.dim == Dim::Overworld && from_home.iter().sum::<f64>().sqrt() < CLEAR;
                if away <= CLEAR || at_home {
                    continue;
                }
                let full = self.census.local.get(&pid).is_some_and(|near| near[group] >= GROUPS[group].1);
                if full || !self.world.is_simulated(ChunkPos::of(at)) {
                    continue;
                }
                let Some(live) = self.world.live(ChunkPos::of(at)) else { break };
                let entries = dwellers(&self.habitats, &self.lairs, &live.chunk, at, group);
                let species = match kind {
                    // The next member may stand in another biome that does not know it.
                    Some((species, weight)) => {
                        if !entries.iter().any(|e| e.species.kind == species.kind && e.weight == weight) {
                            continue;
                        }
                        species
                    }
                    None => {
                        let sum = total(entries);
                        if sum == 0 {
                            break;
                        }
                        let Some(entry) = choose(entries, self.rng.below(sum as u32) as i32) else { break };
                        let (low, high) = entry.count;
                        tries = low + self.rng.below((high - low + 1).max(1) as u32) as i32;
                        if GROUPS[group].0 == "water_ambient"
                            && self.rng.f32() < 0.98
                            && self.biome_tagged(at, "reduce_water_ambient_spawns")
                        {
                            break;
                        }
                        kind = Some((entry.species, entry.weight));
                        entry.species
                    }
                };
                if !self.fits_place(species, at)
                    || !self.suits(species, at, false)
                    || !self.roomy(species, pos)
                    || !self.unobstructed(species, pos)
                    || !self.affordable(species, at)
                    || self.settle(species, pos, None, &mut litter).is_none()
                {
                    continue;
                }
                self.census.total[group] += 1;
                self.census.local.entry(pid).or_default()[group] += 1;
                born += 1;
                if born >= cluster(species.name) {
                    return;
                }
            }
        }
    }

    /// A creature appears together with everything that belongs to it: its age, a mount or a rider.
    pub fn settle(
        &mut self,
        species: &'static Species,
        pos: [f64; 3],
        yaw: Option<f32>,
        litter: &mut Litter,
    ) -> Option<usize> {
        let first = litter.size == 0;
        let mut dice = |percent: u32| self.rng.below(100) < percent;
        // The first animal of a group is always grown up.
        let later = |dice: &mut dyn FnMut(u32) -> bool, percent| !first && dice(percent);
        let young = species.baby.is_some()
            && match species.name {
                "zombie" | "husk" | "drowned" | "zombie_villager" | "zombified_piglin" => {
                    *litter.small.get_or_insert_with(|| dice(5))
                }
                "piglin" | "zoglin" => dice(20),
                "hoglin" => dice(20) || later(&mut dice, 5),
                "piglin_brute" | "strider" | "wolf" => false,
                "fox" | "axolotl" => litter.size >= 2,
                "rabbit" | "polar_bear" => !first,
                "panda" | "horse" | "donkey" | "mule" => later(&mut dice, 20),
                "dolphin" => later(&mut dice, 10),
                _ => later(&mut dice, 5),
            };
        litter.size += 1;
        let index = self.spawn_mob(species, pos, |mob| {
            if young {
                mob.growth = -24_000;
            }
        })?;
        if let (Some(yaw), Some(entity)) = (yaw, self.entities.get_mut(index)) {
            entity.yaw = yaw;
        }
        self.saddle_up(index, first);
        Some(index)
    }

    /// Zombie horses never come alone, and now and then the first husk of a group arrives on a camel. Whoever
    /// rides like this carries a spear.
    fn saddle_up(&mut self, index: usize, first: bool) {
        let Some(entity) = self.entities.get(index) else { return };
        let Kind::Mob(mob) = &entity.kind else { return };
        let (id, pos, baby) = (entity.id, entity.pos, mob.baby());
        let body = mob.body(pos);
        match mob.species.name {
            "zombie_horse" if !baby => {
                if let Some(rider) = self.seat_new("zombie", pos, id) {
                    self.arm(rider);
                }
            }
            "husk" if first && !baby && self.rng.below(10) == 0 => {
                let camel = species::by_name("camel_husk").filter(|camel| self.roomy(camel, pos));
                let camel = camel.and_then(|camel| self.spawn_mob(camel, pos, |_| {}));
                let Some(camel) = camel.and_then(|i| self.entities.get(i)).map(|e| e.id) else { return };
                self.arm(index);
                self.mount(id, camel);
                self.seat_new("parched", pos, camel);
            }
            // Small zombies like to ride on chickens.
            "zombie" | "husk" | "drowned" | "zombie_villager" | "zombified_piglin" if baby => {
                let chicken = if self.rng.below(20) == 0 {
                    let free = |i: &usize| {
                        self.entities.get(*i).is_some_and(|e| {
                            e.riders.is_empty() && matches!(&e.kind, Kind::Mob(mob) if mob.species.name == "chicken")
                        })
                    };
                    self.mobs_near(body.grown([5.0, 3.0, 5.0])).into_iter().find(free)
                } else if self.rng.below(20) == 0 {
                    species::by_name("chicken").and_then(|chicken| self.spawn_mob(chicken, pos, |_| {}))
                } else {
                    None
                };
                let Some(entity) = chicken.and_then(|i| self.entities.get_mut(i)) else { return };
                if let Kind::Mob(mob) = &mut entity.kind {
                    mob.egg = BARREN;
                }
                let chicken = entity.id;
                self.mount(id, chicken);
            }
            // Some striders carry a zombified piglin that steers them, others their young.
            "strider" if !baby => match self.rng.below(30) {
                0 if self.level.difficulty > 0 && self.level.rules.spawn_monsters => {
                    if let Some(rider) = self.seat_new("zombified_piglin", pos, id) {
                        self.equip(rider, "warped_fungus_on_a_stick");
                        if self.rng.below(20) == 0
                            && let Some(entity) = self.entities.get_mut(rider)
                            && let Kind::Mob(mob) = &mut entity.kind
                        {
                            (mob.growth, mob.dirty) = (-24_000, true);
                        }
                        let saddle = ItemStack::new(self.data.item_id("saddle").unwrap_or(0), 1);
                        if let Some(entity) = self.entities.get_mut(index)
                            && let Kind::Mob(mob) = &mut entity.kind
                        {
                            self.tracker.emit(entity.cell, &packets::equipment(id, &[(7, &saddle)]));
                            mob.bond.saddle = saddle;
                        }
                    }
                }
                1..4 => {
                    if let Some(rider) = self.seat_new("strider", pos, id)
                        && let Some(entity) = self.entities.get_mut(rider)
                        && let Kind::Mob(mob) = &mut entity.kind
                    {
                        (mob.growth, mob.dirty) = (-24_000, true);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Lets a creature appear in the saddle.
    fn seat_new(&mut self, name: &str, pos: [f64; 3], mount: i32) -> Option<usize> {
        let rider = self.spawn_mob(species::by_name(name)?, pos, |_| {})?;
        self.mount(self.entities.get(rider)?.id, mount);
        Some(rider)
    }

    fn arm(&mut self, index: usize) {
        self.equip(index, "iron_spear");
    }

    fn equip(&mut self, index: usize, item: &str) {
        let spear = ItemStack::new(self.data.item_id(item).unwrap_or(0), 1);
        let Some(entity) = self.entities.get_mut(index) else { return };
        let packet = packets::equipment(entity.id, &[(0, &spear)]);
        if let Kind::Mob(mob) = &mut entity.kind {
            mob.held = spear;
            self.tracker.emit(entity.cell, &packet);
        }
    }

    /// Is there enough space? Species whose size varies need it for their largest members.
    pub fn roomy(&self, species: &Species, pos: [f64; 3]) -> bool {
        let scale = match species.name {
            "slime" | "magma_cube" => 4.0,
            "sulfur_cube" => 2.0,
            _ => 1.0,
        };
        !self.world.collides(Aabb::standing(pos, species.width * scale, species.height * scale))
    }

    /// Nobody stands here yet, and it does not get wet.
    pub fn unobstructed(&self, species: &Species, pos: [f64; 3]) -> bool {
        let body = Aabb::standing(pos, species.width, species.height);
        let wet = |p: BlockPos| {
            let state = self.world.block(p);
            self.data.fluid[usize::from(state)] != 0 || self.world.waterlogged(state)
        };
        let swims = matches!(species.gait, Gait::Swim | Gait::Both) || species.name == "strider";
        (swims || !body.blocks().any(wet)) && self.mobs_near(body).is_empty() && self.players_near(body).is_empty()
    }

    /// In some biomes creatures keep their distance: every one of their kind nearby makes a place more
    /// expensive.
    fn affordable(&self, species: &Species, pos: BlockPos) -> bool {
        let costs = |pos: BlockPos| {
            let live = self.world.live(ChunkPos::of(pos))?;
            self.habitats.get(usize::from(live.chunk.biome(pos.x, pos.y, pos.z))).map(|habitat| &habitat.costs)
        };
        let cost = |list: Option<&Vec<_>>, name: &str| {
            list.and_then(|list| list.iter().find(|(other, ..): &&(&str, f64, f64)| *other == name).copied())
        };
        let Some((_, charge, budget)) = cost(costs(pos), species.name) else { return true };
        let mut energy = 0.0;
        for (_, entity) in self.entities.iter() {
            let Kind::Mob(mob) = &entity.kind else { continue };
            let there = block_at(entity.pos);
            if mob.kept || mob.species.group >= GROUPS.len() {
                continue;
            }
            if let Some((_, charge, _)) = cost(costs(there), mob.species.name) {
                let away = [there.x - pos.x, there.y - pos.y, there.z - pos.z].map(|d| f64::from(d).powi(2));
                energy += charge / away.iter().sum::<f64>().sqrt();
            }
        }
        energy * charge <= budget
    }

    /// Is the ground suitable: solid ground or water?
    fn fits_place(&self, species: &Species, pos: BlockPos) -> bool {
        let data = self.data;
        let here = self.world.block(pos);
        let above = self.world.block(pos.offset(0, 1, 0));
        if species.gait == Gait::Swim || matches!(species.name, "axolotl" | "drowned") {
            return data.fluid[usize::from(here)] == 1 && !data.is_full_cube(above);
        }
        if species.name == "strider" {
            return data.fluid[usize::from(here)] == 2;
        }
        let below = self.world.block(pos.offset(0, -1, 0));
        let name = data.block(below).short_name();
        if name == "magma_block" && !species.fireproof {
            return false;
        }
        let leafy = matches!(species.name, "ocelot" | "parrot") && self.tables.of(data, below).leaves;
        let firm = data.is_sturdy(below, 1) && data.emission[usize::from(below)] < 14;
        if !(leafy || firm) || name == "bedrock" || name == "barrier" || name.ends_with("glass") {
            return false;
        }
        [here, above].iter().all(|state| {
            let hazard = self.tables.of(data, *state).hazard;
            !data.is_full_cube(*state)
                && data.fluid[usize::from(*state)] == 0
                && !self.world.waterlogged(*state)
                && (hazard == Hazard::None || species.fireproof && hazard != Hazard::Cactus)
                && !self.block_tagged(*state, "prevent_mob_spawning_inside")
        })
    }

    fn block_tagged(&self, state: u16, tag: &str) -> bool {
        let block = i32::from(self.data.block_of[usize::from(state)]);
        self.data.tag("minecraft:block", &format!("minecraft:{tag}")).contains(&block)
    }

    /// May a spawner let this species appear here? It does not care about the ground.
    pub fn hatches(&mut self, species: &Species, pos: BlockPos) -> bool {
        matches!(species.name, "silverfish" | "endermite") || self.suits(species, pos, false)
    }

    /// The species' own demands on light, height and ground. `fresh` applies to new chunks.
    fn suits(&mut self, species: &Species, pos: BlockPos, fresh: bool) -> bool {
        let below = self.world.block(pos.offset(0, -1, 0));
        let above = self.world.block(pos.offset(0, 1, 0));
        let water = |state: u16| self.data.fluid[usize::from(state)] == 1;
        let (sky, block) = self.brightness(pos);
        let bright = sky.max(block) > 8;
        let shaded = if fresh { sky } else { sky - self.darkness() }.max(block);
        let on = |tag: &str| self.block_tagged(below, tag);
        match species.name {
            "bat" => {
                let top = self.world.live(ChunkPos::of(pos)).map_or(0, |live| live.chunk.top_y(pos.x, pos.z));
                pos.y < top && on("bats_spawnable_on") && self.rng.below(2) == 0 && shaded <= self.rng.below(4) as i32
            }
            "slime" => {
                if self.biome_tagged(pos, "allows_surface_slime_spawns") && (51..70).contains(&pos.y) {
                    let marsh = self.rng.f32() < 0.5 * self.moonlight() && self.rng.f32() < 0.5;
                    if marsh && shaded <= self.rng.below(8) as i32 {
                        return true;
                    }
                }
                pos.y < 40 && self.rng.below(10) == 0 && {
                    let cell = ChunkPos::of(pos);
                    is_slime_chunk(self.level.seed, cell.x, cell.z)
                }
            }
            "drowned" => {
                let (often, deep) = (self.biome_tagged(pos, "more_frequent_drowned_spawns"), pos.y < SEA_LEVEL - 5);
                water(self.world.block(pos))
                    && (often && self.rng.below(15) == 0 || !often && deep && self.rng.below(40) == 0)
                    && self.dark(sky, block)
            }
            "axolotl" => on("axolotls_spawnable_on"),
            "glow_squid" => pos.y <= SEA_LEVEL - 33 && sky.max(block) == 0,
            "nautilus" | "zombie_nautilus" => (SEA_LEVEL - 25..=SEA_LEVEL - 5).contains(&pos.y) && water(below),
            "tropical_fish" if self.biome_tagged(pos, "allows_tropical_fish_spawns_at_any_height") => {
                water(below) && water(above)
            }
            // Always under a roof, only rarely in the open sea
            "guardian" => {
                let roofed = (pos.y..SEA_LEVEL).any(|y| {
                    let state = self.world.block(BlockPos::new(pos.x, y, pos.z));
                    !water(state) && !self.data.has(state, state_flags::AIR)
                });
                water(self.world.block(pos)) && water(below) && (roofed || self.rng.below(20) == 0)
            }
            _ if species.gait == Gait::Swim => {
                (SEA_LEVEL - 13..=SEA_LEVEL).contains(&pos.y) && water(below) && water(above)
            }
            "turtle" => pos.y < SEA_LEVEL + 4 && self.data.block(below).short_name() == "sand" && bright,
            "ocelot" => {
                let grown =
                    self.data.block(below).short_name() == "grass_block" || self.tables.of(self.data, below).leaves;
                pos.y >= SEA_LEVEL && grown && self.rng.below(3) != 0
            }
            "polar_bear" if self.biome_tagged(pos, "polar_bears_spawn_on_alternate_blocks") => {
                bright && on("polar_bears_spawnable_on_alternate")
            }
            "armadillo" | "camel" | "fox" | "frog" | "goat" | "mooshroom" | "parrot" | "rabbit" => {
                bright && on(&format!("{}s_spawnable_on", if species.name == "fox" { "foxe" } else { species.name }))
            }
            "wolf" => bright && on("wolves_spawnable_on"),
            "pillager" => block <= 8,
            "ghast" => self.rng.below(20) == 0,
            "magma_cube" => true,
            // These monsters do not mind light as long as it is not too bright.
            "blaze" => shaded <= self.glare(),
            "piglin" | "zombified_piglin" => {
                self.data.block(below).short_name() != "nether_wart_block" && shaded <= self.glare()
            }
            "hoglin" => self.data.block(below).short_name() != "nether_wart_block",
            // Somewhere above it the lava has to end in air.
            "strider" => {
                let lava = |p: &BlockPos| self.data.fluid[usize::from(self.world.block(*p))] == 2;
                let top = (1..).map(|dy| pos.offset(0, dy, 0)).find(|p| !lava(p));
                top.is_some_and(|p| self.data.is_air(self.world.block(p)))
            }
            _ if species.group == MONSTER => {
                let open = !matches!(species.name, "husk" | "stray" | "parched" | "camel_husk") || sky == 15;
                open && self.dark(sky, block)
            }
            _ => bright && on("animals_spawnable_on"),
        }
    }

    /// Brightest place at which a monster still likes to be
    fn glare(&self) -> i32 {
        if self.world.dim.has_weather() { 12 } else { 11 }
    }

    /// Dark enough for monsters?
    fn dark(&mut self, sky: i32, block: i32) -> bool {
        if self.world.dim.is_hot() {
            return block < MONSTER_LIGHT as i32;
        }
        if sky > self.rng.below(32) as i32 || block > 0 {
            return false;
        }
        if !self.world.dim.has_weather() {
            // The End is never bright enough to bother them.
            return true;
        }
        let shade = if self.level.thunder > 0.9 { 10 } else { self.darkness() };
        (sky - shade).max(block) <= self.rng.below(MONSTER_LIGHT) as i32
    }

    /// Brightness of the moon, 1 at full moon and 0 at new moon
    pub fn moonlight(&self) -> f32 {
        let phase = self.level.clock.div_euclid(crate::level::DAY).rem_euclid(8);
        [1.0, 0.75, 0.5, 0.25, 0.0, 0.25, 0.5, 0.75][phase as usize]
    }

    /// Herds a new chunk comes with from the start. Depends only on the seed.
    pub fn first_herds(&mut self, cell: ChunkPos) {
        if !self.level.rules.spawn_mobs {
            return;
        }
        let Some(live) = self.world.live(cell) else { return };
        let biome = usize::from(live.chunk.biome(0, MAX_Y, 0));
        let Some(herds) = self.habitats.get(biome).map(|h| h.herds) else { return };
        let (west, north) = (cell.x * 16, cell.z * 16);
        let mut random = Random::linear(population_seed(self.level.seed, west, north));
        while random.f32() < herds {
            let entries = &self.habitats[biome].groups[CREATURE];
            let sum = total(entries);
            if sum == 0 {
                return;
            }
            let Some(entry) = choose(entries, random.below(sum)) else { return };
            let (species, (low, high)) = (entry.species, entry.count);
            let count = if low == high { low } else { low + random.below(high - low + 1) };
            let start = (west + random.below(16), north + random.below(16));
            let (mut x, mut z) = start;
            let mut litter = Litter::default();
            for _ in 0..count {
                for _ in 0..4 {
                    // If something is in the way, the next attempt stays at the same place.
                    let Some(placed) = self.place_herd(species, cell, (x, z), &mut random, &mut litter) else {
                        continue;
                    };
                    x += random.below(5) - random.below(5);
                    z += random.below(5) - random.below(5);
                    while ChunkPos::of(BlockPos::new(x, 0, z)) != cell {
                        x = start.0 + random.below(5) - random.below(5);
                        z = start.1 + random.below(5) - random.below(5);
                    }
                    if placed {
                        break;
                    }
                }
            }
        }
    }

    /// `None` if there is ground there but the animal does not fit.
    fn place_herd(
        &mut self,
        species: &'static Species,
        cell: ChunkPos,
        (x, z): (i32, i32),
        random: &mut Random,
        litter: &mut Litter,
    ) -> Option<bool> {
        // Striders come out of the lava itself.
        let y = self.surface(x, z) - i32::from(species.name == "strider");
        let block = BlockPos::new(x, y, z);
        if !self.fits_place(species, block) {
            return Some(false);
        }
        let inside = |v: i32, low: i32| {
            f64::from(v).clamp(f64::from(low) + species.width, f64::from(low) + 16.0 - species.width)
        };
        let pos = [inside(x, cell.x * 16), f64::from(y), inside(z, cell.z * 16)];
        if !self.roomy(species, pos) || !self.suits(species, block_at(pos), true) {
            return None;
        }
        let yaw = random.f32() * 360.0;
        Some(self.unobstructed(species, pos) && self.settle(species, pos, Some(yaw), litter).is_some())
    }

    /// Height above the ground or water, leaves do not count.
    pub fn surface(&self, x: i32, z: i32) -> i32 {
        let Some(live) = self.world.live(ChunkPos::of(BlockPos::new(x, 0, z))) else { return MIN_Y };
        let mut y = live.chunk.top_y(x, z);
        if self.world.dim.has_ceiling() {
            // First through the roof into the open
            while y > MIN_Y && !self.data.is_air(live.chunk.get(x, y - 1, z)) {
                y -= 1;
            }
        }
        while y > MIN_Y {
            let state = live.chunk.get(x, y - 1, z);
            let solid = !self.data.collision(state).is_empty() || self.data.fluid[usize::from(state)] != 0;
            if solid && !self.tables.of(self.data, state).leaves && !self.data.has(state, state_flags::AIR) {
                break;
            }
            y -= 1;
        }
        y
    }
}
