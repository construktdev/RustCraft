//! Fire: what it takes hold of, how it spreads and what it leaves behind.

use rc_data::{GameData, Rng};
use rc_protocol::BlockPos;
use rc_world::{ChunkPos, Dim};

use crate::blocks::{Tables, step};
use crate::redstone::Part;
use crate::world::{Act, Effect, TickKind, World};

const OLDEST: i32 = 15;
/// Out of how many attempts a neighbor to the side or above and below burns away
const RESISTANCE: [u32; 2] = [300, 250];

/// How easily a block catches fire and how quickly it burns away
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tinder {
    pub catches: u8,
    pub burns: u8,
}

/// How far fire dares to go from the players
#[derive(Clone, Debug)]
pub struct Embers {
    /// Distance to the nearest player, 0 for nowhere and negative for everywhere
    pub reach: i32,
    pub players: Vec<BlockPos>,
    pub difficulty: i32,
}

impl Default for Embers {
    fn default() -> Self {
        Self { reach: -1, players: Vec::new(), difficulty: 2 }
    }
}

/// What burns, for each block
pub fn tinder(data: &GameData) -> Vec<Tinder> {
    let set = |name: &str| data.block_set(name);
    let timber = ["planks", "wooden_slabs", "wooden_stairs", "wooden_fences", "fence_gates"].map(set);
    let (logs, leaves) = (set("logs_that_burn"), set("leaves"));
    let (wool, carpets, flowers) = (set("wool"), set("wool_carpets"), set("flowers"));
    let kinds = data.blocks.iter().zip(0u16..).map(|(block, id)| {
        let name = block.short_name();
        let (catches, burns) = match name {
            // Wood from the Nether and what only looks like a flower
            "chorus_flower" | "mangrove_propagule" => (0, 0),
            _ if name.starts_with("crimson_") || name.starts_with("warped_") => (0, 0),
            "bookshelf" | "chiseled_bookshelf" | "lectern" | "bee_nest" => (30, 20),
            "beehive"
            | "composter"
            | "mangrove_roots"
            | "bamboo_mosaic"
            | "bamboo_mosaic_slab"
            | "bamboo_mosaic_stairs" => (5, 20),
            "bamboo_block" | "stripped_bamboo_block" | "coal_block" => (5, 5),
            "tnt" | "vine" | "glow_lichen" => (15, 100),
            "cave_vines" | "cave_vines_plant" => (15, 60),
            "target" => (15, 20),
            "hay_block" => (60, 20),
            "bamboo" | "scaffolding" => (60, 60),
            "dried_kelp_block" | "azalea" | "flowering_azalea" | "hanging_roots" => (30, 60),
            "pale_moss_block" | "pale_moss_carpet" | "pale_hanging_moss" => (5, 100),
            "short_grass" | "tall_grass" | "fern" | "large_fern" | "short_dry_grass" | "tall_dry_grass"
            | "dead_bush" | "bush" | "red_shrub" | "firefly_bush" | "sweet_berry_bush" | "leaf_litter"
            | "big_dripleaf" | "big_dripleaf_stem" | "small_dripleaf" => (60, 100),
            _ if name.ends_with("_shelf") => (30, 20),
            _ if timber.iter().any(|set| set.contains(id)) => (5, 20),
            _ if logs.contains(id) => (5, 5),
            _ if leaves.contains(id) || wool.contains(id) || name.contains("_wool_") => (30, 60),
            _ if carpets.contains(id) => (60, 20),
            _ if flowers.contains(id) => (60, 100),
            _ => (0, 0),
        };
        Tinder { catches, burns }
    });
    kinds.collect()
}

impl World {
    /// Does rain fall on this cell right now?
    pub fn rained_on(&self, tables: &Tables, pos: BlockPos) -> bool {
        self.raining
            && self.live(ChunkPos::of(pos)).is_some_and(|live| {
                let biome = live.chunk.biome(pos.x, pos.y, pos.z);
                pos.y >= live.chunk.top_y(pos.x, pos.z) && tables.climate.rains(biome, pos.x, pos.y, pos.z)
            })
    }

    /// Rain on this cell or right beside it keeps fire down.
    fn damp(&self, tables: &Tables, pos: BlockPos) -> bool {
        self.raining
            && std::iter::once(pos).chain((2..6).map(|face| step(pos, face))).any(|p| self.rained_on(tables, p))
    }

    /// Water inside a block protects it.
    pub fn tinder(&self, tables: &Tables, pos: BlockPos) -> Tinder {
        let state = self.block(pos);
        if self.waterlogged(state) { Tinder::default() } else { tables.tinder(self.data, state) }
    }

    /// How easily something next to this cell catches fire, 0 if nothing burns
    fn fuel(&self, tables: &Tables, pos: BlockPos) -> u8 {
        (0..6).map(|face| self.tinder(tables, step(pos, face)).catches).max().unwrap_or(0)
    }

    /// Lights a fire here. `false` if none can exist.
    pub fn kindle(&mut self, tables: &Tables, pos: BlockPos) -> bool {
        if !self.get(pos).is_some_and(|state| self.data.is_air(state)) {
            return false;
        }
        if let Some(gate) = self.gate_around(pos) {
            self.open_gate(gate);
            return true;
        }
        let ground = self.block(step(pos, 0));
        if matches!(self.data.block(ground).short_name(), "soul_sand" | "soul_soil") {
            // Burns without end.
            self.place(pos, self.data.known.soul_fire);
            return true;
        }
        self.set_alight(tables, pos, 0)
    }

    /// Puts fire of this age into a cell, licking at whatever burns around it. `false` if it finds no hold.
    fn set_alight(&mut self, tables: &Tables, pos: BlockPos, age: i32) -> bool {
        let fire = self.data.with(self.data.known.fire, "age", &age.min(OLDEST).to_string());
        if !self.supported(tables, pos, fire) {
            return false;
        }
        let fire = self.connected(tables, pos, fire);
        self.place(pos, fire).is_some()
    }

    /// Something burning hits a campfire that is out. `false` if this is none.
    pub fn relight(&mut self, pos: BlockPos) -> bool {
        let state = self.block(pos);
        let cold = self.data.block(state).short_name().ends_with("campfire") && !self.flag(state, "lit");
        cold && !self.waterlogged(state) && self.place(pos, self.flagged(state, "lit", true)).is_some()
    }

    /// May fire do anything here, or is everyone too far away?
    fn embers_glow(&self, pos: BlockPos) -> bool {
        let near = |player: &BlockPos| {
            let [x, y, z] = [player.x - pos.x, player.y - pos.y, player.z - pos.z].map(i64::from);
            x * x + y * y + z * z <= i64::from(self.embers.reach).pow(2)
        };
        self.embers.reach < 0 || self.embers.reach > 0 && self.embers.players.iter().any(near)
    }

    /// Fire has its turn: it ages, eats away at its neighbors and leaps over to others.
    pub fn burn(&mut self, tables: &Tables, pos: BlockPos, state: u16, rng: &mut Rng) {
        let data = self.data;
        self.schedule(pos, 30 + u64::from(rng.below(10)), TickKind::Block);
        if !self.embers_glow(pos) {
            return;
        }
        let ground = self.block(step(pos, 0));
        let eternal = if self.dim == Dim::End { &tables.eternal_end } else { &tables.eternal };
        let eternal = eternal.contains(data.block_of[usize::from(ground)]);
        let age = data.prop(state, "age").and_then(|age| age.parse::<i32>().ok()).unwrap_or(0);
        if !eternal && rng.f32() < 0.2 + age as f32 * 0.03 && self.damp(tables, pos) {
            self.place(pos, 0);
            return;
        }
        let older = (age + rng.below(3) as i32 / 2).min(OLDEST);
        if older != age {
            self.set(pos, data.with(state, "age", &older.to_string()));
        }
        if !eternal {
            if self.fuel(tables, pos) == 0 {
                if age > 3 || !data.is_sturdy(ground, 1) {
                    self.place(pos, 0);
                }
                return;
            }
            if age == OLDEST && rng.below(4) == 0 && self.tinder(tables, step(pos, 0)).catches == 0 {
                self.place(pos, 0);
                return;
            }
        }
        for face in [5, 4, 0, 1, 2, 3] {
            self.consume(tables, step(pos, face), RESISTANCE[usize::from(face < 2)], age, rng);
        }
        self.leap(tables, pos, age, rng);
    }

    /// A block next to a fire may burn away. Now and then the fire moves into its place.
    fn consume(&mut self, tables: &Tables, pos: BlockPos, resistance: u32, age: i32, rng: &mut Rng) {
        if rng.below(resistance) >= u32::from(self.tinder(tables, pos).burns) {
            return;
        }
        let state = self.block(pos);
        if self.part(state) == Part::Tnt {
            self.effects.push(Effect::Act(pos, Act::Prime));
            return;
        }
        self.spill(pos);
        let stays = rng.below(age as u32 + 10) < 5 && !self.rained_on(tables, pos);
        let next = age + rng.below(5) as i32 / 4;
        if !stays || !self.set_alight(tables, pos, next) {
            self.place(pos, 0);
        }
    }

    /// Sparks fly to free cells nearby, preferably upwards.
    fn leap(&mut self, tables: &Tables, pos: BlockPos, age: i32, rng: &mut Rng) {
        let cells = (-1..=1).flat_map(|x| (-1..=1).flat_map(move |z| (-1..=4).map(move |y| (x, y, z))));
        for (x, y, z) in cells.filter(|cell| *cell != (0, 0, 0)) {
            let at = pos.offset(x, y, z);
            if !self.get(at).is_some_and(|state| self.data.is_air(state)) {
                continue;
            }
            let fuel = i32::from(self.fuel(tables, at));
            if fuel == 0 {
                continue;
            }
            let odds = (fuel + 40 + self.embers.difficulty * 7) / (age + 30);
            let distance = 100 * y.max(1) as u32;
            if odds > 0 && rng.below(distance) as i32 <= odds && !self.damp(tables, at) {
                self.set_alight(tables, at, age + rng.below(5) as i32 / 4);
            }
        }
    }
}
