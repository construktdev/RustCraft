//! What the world does on its own: neighbor updates, fluids, growth and decay.

use rc_data::loot::{self, LootContext};
use rc_data::{Rng, state_flags};
use rc_protocol::BlockPos;
use rc_world::ItemStack;
use rc_world::chunk::BlockEntity;
use rc_world::chunk::{Chunk, ChunkPos, MIN_Y};

use crate::blocks::{Growth, Pair, Tables, face_of, step};
use crate::support::Support;
use crate::world::{Effect, TickKind, World, around};

/// Upper limit per tick. The rest follows in the next one, the server stays responsive.
const MAX_UPDATES: usize = 60_000;
const MAX_TICKS: usize = 40_000;

const WATER: u8 = 1;
const LAVA: u8 = 2;

impl World {
    /// Processes due block ticks and triggered neighbors.
    pub fn run_updates(&mut self, tables: &Tables, rng: &mut Rng) {
        for _ in 0..MAX_TICKS {
            let Some((pos, kind)) = self.next_due() else { break };
            if self.get(pos).is_none() {
                continue;
            }
            match kind {
                // Wait at the edge of what is loaded until it becomes clear where it can flow.
                TickKind::Fluid if !self.surrounded(pos) => self.schedule(pos, 40, kind),
                TickKind::Fluid => self.tick_fluid(tables, pos, rng),
                TickKind::Block => self.tick_block(tables, pos, rng),
            }
        }
        for _ in 0..MAX_UPDATES {
            let Some(pos) = self.neighbors.pop_front() else { break };
            self.refresh(tables, pos, rng);
        }
    }

    /// Are the adjacent cells loaded too?
    fn surrounded(&self, pos: BlockPos) -> bool {
        let inside = |v: i32| (1..15).contains(&(v & 15));
        (inside(pos.x) && inside(pos.z)) || around(pos).iter().all(|p| self.is_loaded(ChunkPos::of(*p)))
    }

    /// Checks a block after something next to it has changed.
    fn refresh(&mut self, tables: &Tables, pos: BlockPos, rng: &mut Rng) {
        let Some(state) = self.get(pos) else { return };
        let data = self.data;
        if self.fluid_kind(state) != 0 {
            if self.fluid_kind(state) == LAVA && self.harden(pos, state) {
                return;
            }
            let delay = if self.fluid_kind(state) == LAVA { 30 } else { 5 };
            self.schedule(pos, delay, TickKind::Fluid);
        }
        if data.is_air(state) {
            return;
        }
        let traits = tables.of(data, state);
        if traits.falls && self.can_fall_into(pos.offset(0, -1, 0)) {
            self.schedule(pos, 2, TickKind::Block);
        }
        match traits.pair {
            Pair::Bed => {
                let facing = face_of(data.prop(state, "facing").unwrap_or("north"));
                let head = data.prop(state, "part") == Some("head");
                let other = step(pos, if head { facing ^ 1 } else { facing });
                if self.get(other).is_some_and(|o| data.block(o).name != data.block(state).name) {
                    self.replace_with_fluid(pos, state);
                    return;
                }
            }
            Pair::Door | Pair::Plant if data.prop(state, "half") == Some("lower") => {
                let above = pos.offset(0, 1, 0);
                if self.get(above).is_some_and(|o| data.block(o).name != data.block(state).name) {
                    self.replace_with_fluid(pos, state);
                    return;
                }
            }
            _ => {}
        }
        if let Support::Cling { .. } = traits.support
            && self.surrounded(pos)
            && let Some(left) = self.scene(tables, |scene| scene.trimmed(pos, state)).filter(|left| *left != state)
        {
            self.place(pos, left);
            return;
        }
        if traits.support != Support::None && self.surrounded(pos) && !self.supported(tables, pos, state) {
            self.break_block(pos, true, rng);
            return;
        }
        if traits.leaves {
            let distance = self.leaf_distance(tables, pos).to_string();
            let next = data.with(state, "distance", &distance);
            if next != state {
                self.place(pos, next);
            }
            return;
        }
        if data.prop(state, "type").is_some_and(|t| t == "left" || t == "right") && self.chest_partner(pos).is_none() {
            self.place(pos, data.with(state, "type", "single"));
            return;
        }
        let next = self.connected(tables, pos, state);
        if next != state {
            // Connections only change the appearance, but stairs and walls have further effects.
            self.place(pos, next);
        }
    }

    fn tick_block(&mut self, tables: &Tables, pos: BlockPos, rng: &mut Rng) {
        let state = self.block(pos);
        let data = self.data;
        if tables.of(data, state).falls && self.can_fall_into(pos.offset(0, -1, 0)) {
            self.place(pos, 0);
            self.effects.push(Effect::Fall(pos, state));
        } else if data.block(state).short_name().ends_with("_button") && data.prop(state, "powered") == Some("true") {
            self.place(pos, data.with(state, "powered", "false"));
            self.effects.push(Effect::Sound(pos, "block.stone_button.click_off", 0.3, 0.5));
        } else if data.block(state).short_name() == "composter" && data.prop(state, "level") == Some("7") {
            self.place(pos, data.with(state, "level", "8"));
            self.effects.push(Effect::Sound(pos, "block.composter.ready", 1.0, 1.0));
        } else if data.block(state).short_name() == "frosted_ice" {
            self.thaw(pos, state, rng);
        }
    }

    fn frosted(&self, pos: BlockPos) -> bool {
        self.data.block(self.block(pos)).short_name() == "frosted_ice"
    }

    /// Ice from frost walker breaks up, faster at the edge than in the middle.
    fn thaw(&mut self, pos: BlockPos, state: u16, rng: &mut Rng) {
        let age = |state: u16| self.data.prop(state, "age").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        let edge = around(pos).iter().filter(|p| self.frosted(**p)).count() < 4;
        let due = (edge || rng.below(3) == 0) && i32::from(self.light_above(pos)) > 11 - age(state);
        if due && age(state) >= 3 {
            self.place(pos, self.data.known.water);
            return;
        }
        if due {
            self.place(pos, self.data.with(state, "age", &(age(state) + 1).to_string()));
        }
        self.schedule(pos, 20 + u64::from(rng.below(20)), TickKind::Block);
    }

    pub fn can_fall_into(&self, pos: BlockPos) -> bool {
        pos.y >= MIN_Y
            && self.get(pos).is_some_and(|state| {
                self.data.has(state, state_flags::AIR | state_flags::REPLACEABLE)
                    || self.data.fluid[usize::from(state)] != 0 && self.data.collision(state).is_empty()
            })
    }

    /// Removes a block and leaves water behind if it was waterlogged.
    pub fn replace_with_fluid(&mut self, pos: BlockPos, state: u16) {
        let wet = self.waterlogged(state) || self.submerged_plant(state);
        self.place(pos, if wet { self.data.known.water } else { 0 });
    }

    /// Seagrass and kelp always stand in water without carrying it as a property.
    fn submerged_plant(&self, state: u16) -> bool {
        self.data.fluid[usize::from(state)] == WATER && !self.is_plain_fluid(state)
    }

    fn is_plain_fluid(&self, state: u16) -> bool {
        let block = self.data.block_of[usize::from(state)];
        let k = &self.data.known;
        [k.water, k.lava].iter().any(|s| self.data.block_of[usize::from(*s)] == block)
    }

    /// Breaks a block without a player, for example because it lacks support.
    pub fn break_block(&mut self, pos: BlockPos, drops: bool, rng: &mut Rng) {
        let Some(state) = self.get(pos).filter(|s| !self.data.is_air(*s)) else { return };
        if drops {
            self.drop_loot(pos, state, &ItemStack::EMPTY, rng);
        }
        self.spill(pos);
        self.effects.push(Effect::Broken(pos, state));
        self.replace_with_fluid(pos, state);
    }

    /// Rolls the loot of a block and stores it as a consequence.
    pub fn drop_loot(&mut self, pos: BlockPos, state: u16, tool: &ItemStack, rng: &mut Rng) {
        let Some(table) = self.data.loot_table(state) else { return };
        let enchantments = tool.enchantments();
        let context = LootContext { state, tool: tool.id, enchantments: &enchantments, ..LootContext::default() };
        for (item, mut count) in loot::roll(self.data, table, &context, rng) {
            let max = i32::from(self.data.item(item).max_stack);
            let name = self.data.item(item).short_name();
            let keeps = name == "decorated_pot" || name.ends_with("_banner");
            while count > 0 {
                let mut stack = ItemStack::new(item, count.min(max));
                if keeps && let Some(BlockEntity::Other(tag)) = self.entity(pos) {
                    stack.restore_imprint(tag);
                }
                self.effects.push(Effect::Drop(pos, stack));
                count -= max;
            }
        }
    }

    /// Scatters the content of a container.
    pub fn spill(&mut self, pos: BlockPos) {
        if let Some(entity) = self.entity_mut(pos) {
            let items = entity.take_items();
            self.effects.extend(items.into_iter().map(|item| Effect::Drop(pos, item)));
        }
    }

    // ---- Fluids -------------------------------------------------------------------

    /// Kind of fluid in this cell, also in waterlogged blocks.
    fn fluid_kind(&self, state: u16) -> u8 {
        match self.data.fluid[usize::from(state)] {
            0 if self.waterlogged(state) => WATER,
            kind => kind,
        }
    }

    /// Height of the water in this block, 0 = dry
    pub fn water_height(&self, pos: BlockPos) -> f64 {
        let state = self.block(pos);
        match () {
            () if self.fluid_kind(state) != WATER => 0.0,
            () if self.fluid_kind(self.block(step(pos, 1))) == WATER => 1.0,
            () => f64::from(self.fluid_amount(state).0) / 9.0,
        }
    }

    pub fn is_source(&self, state: u16) -> bool {
        self.fluid_kind(state) == WATER && self.fluid_amount(state).1
    }

    /// Level 1 to 8 and whether it is a source.
    fn fluid_amount(&self, state: u16) -> (i32, bool) {
        if !self.is_plain_fluid(state) {
            return (8, true);
        }
        match self.data.prop(state, "level").and_then(|l| l.parse::<i32>().ok()).unwrap_or(0) {
            0 => (8, true),
            level if level >= 8 => (8, false),
            level => (8 - level, false),
        }
    }

    fn fluid_state(&self, kind: u8, amount: i32, falling: bool) -> u16 {
        let k = &self.data.known;
        let base = if kind == WATER { k.water } else { k.lava };
        let level = if falling { 8 } else { 8 - amount.clamp(1, 8) };
        self.data.with(base, "level", &level.to_string())
    }

    /// Lava solidifies as soon as it touches water.
    fn harden(&mut self, pos: BlockPos, state: u16) -> bool {
        let wet = (1..6).any(|face| self.fluid_kind(self.block(step(pos, face))) == WATER);
        if wet {
            let k = &self.data.known;
            let result = if self.fluid_amount(state).1 { k.obsidian } else { k.cobblestone };
            self.place(pos, result);
            self.effects.push(Effect::Sound(pos, "block.lava.extinguish", 0.5, 2.2));
        }
        wet
    }

    /// Direction of flow in the plane, length at most 1.
    pub fn flow(&self, pos: BlockPos) -> [f64; 2] {
        let state = self.block(pos);
        let kind = self.fluid_kind(state);
        if kind == 0 {
            return [0.0; 2];
        }
        let own = self.fluid_amount(state).0;
        let mut flow = [0.0f64; 2];
        for (face, x, z) in [(2, 0.0, -1.0), (3, 0.0, 1.0), (4, -1.0, 0.0), (5, 1.0, 0.0)] {
            let side = step(pos, face);
            let beside = self.block(side);
            let amount = if self.fluid_kind(beside) == kind {
                self.fluid_amount(beside).0
            } else if self.data.collision(beside).is_empty()
                && self.fluid_kind(self.block(side.offset(0, -1, 0))) == kind
            {
                // Beyond it there is a drop, the pull is correspondingly stronger.
                self.fluid_amount(self.block(side.offset(0, -1, 0))).0 - 8
            } else {
                own
            };
            flow[0] += x * f64::from(own - amount);
            flow[1] += z * f64::from(own - amount);
        }
        let length = flow[0].hypot(flow[1]);
        if length < 1e-6 { [0.0; 2] } else { flow.map(|v| v / length) }
    }

    fn tick_fluid(&mut self, tables: &Tables, pos: BlockPos, rng: &mut Rng) {
        let mut state = self.block(pos);
        let kind = self.fluid_kind(state);
        if kind == 0 {
            return;
        }
        let (mut amount, source) = self.fluid_amount(state);
        let drop = if kind == WATER { 1 } else { 2 };
        if !source {
            let next = self.settle(pos, kind, drop);
            if next != state {
                self.place(pos, next);
                state = next;
            }
            if self.fluid_kind(state) == 0 {
                return;
            }
            amount = self.fluid_amount(state).0;
        }
        let below = pos.offset(0, -1, 0);
        let under = self.get(below);
        if let Some(under) = under
            && self.floods(tables, under, kind)
        {
            if kind == LAVA && self.fluid_kind(under) == WATER {
                self.place(below, self.data.known.stone);
                self.effects.push(Effect::Sound(below, "block.lava.extinguish", 0.5, 2.2));
            } else {
                self.flood(tables, below, self.fluid_state(kind, 8, true), rng);
            }
            let sources = (2..6)
                .filter(|face| {
                    let beside = self.block(step(pos, *face));
                    self.fluid_kind(beside) == kind && self.fluid_amount(beside).1
                })
                .count();
            if sources < 3 {
                return;
            }
        } else if !source && under.is_none_or(|under| self.fluid_kind(under) == kind) {
            return;
        }
        let falling = !source && self.data.prop(state, "level").is_some_and(|l| l == "8");
        let spread = if falling { 7 } else { amount - drop };
        if spread <= 0 {
            return;
        }
        let target = self.fluid_state(kind, spread, false);
        for face in self.downhill(tables, pos, kind) {
            let side = step(pos, face);
            let old = self.block(side);
            // Only fill up what contains less.
            if self.fluid_kind(old) != kind || self.fluid_amount(old).0 < spread {
                self.flood(tables, side, target, rng);
            }
        }
    }

    /// Level that results from the neighbors.
    fn settle(&self, pos: BlockPos, kind: u8, drop: i32) -> u16 {
        let (mut best, mut sources) = (0, 0);
        for face in 2..6 {
            let beside = self.block(step(pos, face));
            if self.fluid_kind(beside) == kind {
                let (amount, source) = self.fluid_amount(beside);
                sources += i32::from(source);
                best = best.max(amount);
            }
        }
        if kind == WATER && sources >= 2 {
            let below = self.block(pos.offset(0, -1, 0));
            let firm = !self.data.collision(below).is_empty() && self.fluid_kind(below) == 0;
            if firm || self.fluid_kind(below) == WATER && self.fluid_amount(below).1 {
                return self.data.known.water;
            }
        }
        if self.fluid_kind(self.block(pos.offset(0, 1, 0))) == kind {
            return self.fluid_state(kind, 8, true);
        }
        if best - drop <= 0 { 0 } else { self.fluid_state(kind, best - drop, false) }
    }

    /// Can the fluid spread into this cell?
    fn floods(&self, tables: &Tables, state: u16, kind: u8) -> bool {
        let data = self.data;
        let there = self.fluid_kind(state);
        if there == kind {
            return self.is_plain_fluid(state) && !self.fluid_amount(state).1;
        }
        if there != 0 {
            return kind == LAVA && self.is_plain_fluid(state);
        }
        data.is_air(state)
            || tables.of(data, state).washes
            || data.has(state, state_flags::REPLACEABLE) && data.collision(state).is_empty()
    }

    fn flood(&mut self, tables: &Tables, pos: BlockPos, fluid: u16, rng: &mut Rng) {
        let old = self.block(pos);
        if old == fluid {
            return;
        }
        if !self.data.is_air(old) && self.fluid_kind(old) == 0 && tables.of(self.data, old).washes {
            self.drop_loot(pos, old, &ItemStack::EMPTY, rng);
            self.effects.push(Effect::Broken(pos, old));
        }
        self.place(pos, fluid);
    }

    /// Directions with the shortest way to a drop, otherwise all open ones.
    fn downhill(&self, tables: &Tables, pos: BlockPos, kind: u8) -> Vec<usize> {
        let reach = if kind == WATER { 4 } else { 2 };
        let open = |at: BlockPos| {
            self.get(at)
                .is_some_and(|s| self.floods(tables, s, kind) || self.fluid_kind(s) == kind && !self.fluid_amount(s).1)
        };
        let hole = |at: BlockPos| {
            self.get(at.offset(0, -1, 0)).is_some_and(|s| self.floods(tables, s, kind) || self.fluid_kind(s) == kind)
        };
        let mut best = (i32::MAX, Vec::with_capacity(4));
        for face in 2..6 {
            let first = step(pos, face);
            if !open(first) {
                continue;
            }
            let mut distance = 1000;
            let mut seen = vec![pos, first];
            let mut front = vec![first];
            'search: for depth in 0..reach {
                let mut next = Vec::new();
                for at in front {
                    if hole(at) {
                        distance = depth;
                        break 'search;
                    }
                    for side in 2..6 {
                        let beside = step(at, side);
                        if !seen.contains(&beside) && open(beside) {
                            seen.push(beside);
                            next.push(beside);
                        }
                    }
                }
                front = next;
            }
            if distance < best.0 {
                best = (distance, Vec::with_capacity(4));
            }
            if distance == best.0 {
                best.1.push(face);
            }
        }
        best.1
    }

    // ---- Random ticks -------------------------------------------------------------

    /// Picks `picks` cells per section of the given chunks and lets them grow.
    pub fn random_ticks(&mut self, tables: &Tables, chunks: &[ChunkPos], picks: u32, rng: &mut Rng) {
        let mut hits = Vec::new();
        for pos in chunks {
            let Some(live) = self.live(*pos) else { continue };
            for (i, section) in live.chunk.sections.iter().enumerate() {
                if section.ticking == 0 {
                    continue;
                }
                for _ in 0..picks {
                    let index = rng.below(4096) as usize;
                    let state = section.blocks.get(index);
                    if self.data.has(state, state_flags::RANDOM_TICK) {
                        hits.push(live.chunk.entity_pos((i as u32) << 12 | index as u32));
                    }
                }
            }
        }
        for pos in hits {
            self.random_tick(tables, pos, rng);
        }
    }

    fn light_above(&self, pos: BlockPos) -> u8 {
        let above = pos.offset(0, 1, 0);
        self.live(ChunkPos::of(pos)).map_or(0, |live| {
            let chunk: &Chunk = &live.chunk;
            chunk.sky_light(above.x, above.y, above.z).max(chunk.block_light(above.x, above.y, above.z))
        })
    }

    fn random_tick(&mut self, tables: &Tables, pos: BlockPos, rng: &mut Rng) {
        let data = self.data;
        let state = self.block(pos);
        let number = |name: &str| data.prop(state, name).and_then(|v| v.parse::<i32>().ok());
        match tables.of(data, state).growth {
            Growth::None => {}
            Growth::Leaves => {
                if number("distance") == Some(7) && data.prop(state, "persistent") == Some("false") {
                    self.break_block(pos, true, rng);
                }
            }
            Growth::Crop => {
                let Some(age) = number("age") else { return };
                let grown = data.with(state, "age", &(age + 1).to_string());
                if grown == state || self.light_above(pos.offset(0, -1, 0)) < 9 {
                    return;
                }
                // Watered farmland and space all around speed up growth.
                let mut speed = 1.0f32;
                for i in 0..9 {
                    let soil = self.block(pos.offset(i % 3 - 1, -1, i / 3 - 1));
                    if let Some(moisture) = data.prop(soil, "moisture") {
                        let value = if moisture == "0" { 1.0 } else { 3.0 };
                        speed += if i == 4 { value } else { value / 4.0 };
                    }
                }
                if rng.below((25.0 / speed) as u32 + 1) == 0 {
                    self.place(pos, grown);
                }
            }
            Growth::Sapling => {
                if self.light_above(pos) >= 9 && rng.below(7) == 0 {
                    match data.prop(state, "stage") {
                        Some("0") => {
                            self.place(pos, data.with(state, "stage", "1"));
                        }
                        _ => {
                            self.grow_tree(tables, pos, rng);
                        }
                    }
                }
            }
            Growth::Tall { max } => {
                if self.block(pos.offset(0, 1, 0)) != 0 {
                    return;
                }
                let own = data.block(state).name.clone();
                let height = (1..max).take_while(|d| data.block(self.block(pos.offset(0, -d, 0))).name == own).count();
                if height as i32 + 1 >= max {
                    return;
                }
                let age = number("age").unwrap_or(0);
                if age >= 15 {
                    self.place(pos.offset(0, 1, 0), data.with(state, "age", "0"));
                    self.place(pos, data.with(state, "age", "0"));
                } else {
                    self.set(pos, data.with(state, "age", &(age + 1).to_string()));
                }
            }
            Growth::Spreading => {
                let above = self.block(pos.offset(0, 1, 0));
                if data.dampening[usize::from(above)] >= 15 || data.fluid[usize::from(above)] != 0 {
                    self.place(pos, data.known.dirt);
                    return;
                }
                if self.light_above(pos) < 9 {
                    return;
                }
                let base = data.block(state).default_state;
                for _ in 0..4 {
                    let at = pos.offset(rng.below(3) as i32 - 1, rng.below(5) as i32 - 3, rng.below(3) as i32 - 1);
                    if self.get(at) != Some(data.known.dirt) {
                        continue;
                    }
                    let cover = self.block(at.offset(0, 1, 0));
                    if data.dampening[usize::from(cover)] < 15 && data.fluid[usize::from(cover)] == 0 {
                        let next = self.connected(tables, at, base);
                        self.place(at, next);
                    }
                }
            }
            Growth::Farmland => {
                let wet = (0..162).any(|i| {
                    let at = pos.offset(i % 9 - 4, i / 81, i / 9 % 9 - 4);
                    self.fluid_kind(self.block(at)) == WATER
                });
                let moisture = number("moisture").unwrap_or(0);
                if wet {
                    if moisture < 7 {
                        self.set(pos, data.with(state, "moisture", "7"));
                    }
                } else if moisture > 0 {
                    self.set(pos, data.with(state, "moisture", &(moisture - 1).to_string()));
                } else if tables.of(data, self.block(pos.offset(0, 1, 0))).support == Support::None {
                    self.place(pos, data.known.dirt);
                }
            }
            Growth::Ice | Growth::SnowLayer => {
                let lit =
                    self.live(ChunkPos::of(pos)).map_or(0, |live| live.chunk.block_light(pos.x, pos.y + 1, pos.z));
                if lit > 11 {
                    let ice = tables.of(data, state).growth == Growth::Ice;
                    self.place(pos, if ice { data.known.water } else { 0 });
                }
            }
        }
    }

    /// Lets saplings become a tree. It displaces nothing more than leaves and air.
    pub fn grow_tree(&mut self, tables: &Tables, pos: BlockPos, rng: &mut Rng) -> bool {
        let data = self.data;
        let sapling = self.block(pos);
        let name = data.block(sapling).short_name().to_owned();
        let Some(wood) = name.strip_suffix("_sapling") else { return false };
        let (Some(log), Some(leaf)) =
            (data.parse_state(&format!("{wood}_log")), data.parse_state(&format!("{wood}_leaves")))
        else {
            return false;
        };
        let same = |at: BlockPos| data.block(self.block(at)).name == data.block(sapling).name;
        // Dark oak and its relatives need four saplings in a square.
        let corner = [(0, 0), (-1, 0), (0, -1), (-1, -1)]
            .map(|(x, z)| pos.offset(x, 0, z))
            .into_iter()
            .find(|c| [(0, 0), (1, 0), (0, 1), (1, 1)].iter().all(|(x, z)| same(c.offset(*x, 0, *z))));
        let wide = matches!(wood, "dark_oak" | "pale_oak" | "spruce" | "jungle") && corner.is_some();
        if matches!(wood, "dark_oak" | "pale_oak") && !wide {
            return false;
        }
        let base = corner.filter(|_| wide).unwrap_or(pos);
        let trunk: &[(i32, i32)] = if wide { &[(0, 0), (1, 0), (0, 1), (1, 1)] } else { &[(0, 0)] };
        let (height, crown): (i32, Vec<(i32, i32)>) = match wood {
            "spruce" => {
                let height = 7 + rng.below(4) as i32 + if wide { 8 } else { 0 };
                let layers = (2..height).map(|y| (y - height, 1 + (height - y) % 2 + i32::from(wide)));
                (height, layers.chain([(0, 0)]).collect())
            }
            "jungle" => (7 + rng.below(6) as i32 + if wide { 9 } else { 0 }, vec![(-2, 3), (-1, 3), (0, 2), (1, 1)]),
            "acacia" => (5 + rng.below(2) as i32, vec![(-1, 3), (0, 2)]),
            "dark_oak" | "pale_oak" => (6 + rng.below(3) as i32, vec![(-2, 2), (-1, 3), (0, 2)]),
            "cherry" => (5 + rng.below(3) as i32, vec![(-2, 3), (-1, 3), (0, 3), (1, 2)]),
            "birch" => (5 + rng.below(3) as i32, vec![(-3, 2), (-2, 2), (-1, 1), (0, 1)]),
            _ => (4 + rng.below(3) as i32, vec![(-3, 2), (-2, 2), (-1, 1), (0, 1)]),
        };
        let passable = |world: &Self, at: BlockPos| {
            world.get(at).is_some_and(|s| {
                data.has(s, state_flags::AIR | state_flags::REPLACEABLE)
                    || tables.of(data, s).leaves
                    || same_name(data, s, sapling)
            })
        };
        let clear = trunk.iter().all(|(x, z)| (1..=height + 1).all(|y| passable(self, base.offset(*x, y, *z))));
        if !clear {
            return false;
        }
        let extra = i32::from(wide);
        for (offset, radius) in crown {
            for dx in -radius..=radius + extra {
                for dz in -radius..=radius + extra {
                    let (ax, az) = ((dx - extra.min(dx.max(0))).abs(), (dz - extra.min(dz.max(0))).abs());
                    if radius > 0 && ax == radius && az == radius && (radius != 2 || rng.below(2) == 0) {
                        continue;
                    }
                    let at = base.offset(dx, height + offset, dz);
                    if self.get(at).is_some_and(|s| {
                        data.has(s, state_flags::AIR | state_flags::REPLACEABLE) && data.fluid[usize::from(s)] == 0
                    }) {
                        self.place(at, data.with(leaf, "distance", &(ax + az).clamp(1, 6).to_string()));
                    }
                }
            }
        }
        for (x, z) in trunk {
            (0..height).for_each(|y| {
                self.place(base.offset(*x, y, *z), log);
            });
            let soil = base.offset(*x, -1, *z);
            if data.block(self.block(soil)).short_name() == "grass_block" {
                self.place(soil, data.known.dirt);
            }
        }
        true
    }

    /// Effect of bone meal. `false` if it does nothing here.
    pub fn fertilize(&mut self, tables: &Tables, pos: BlockPos, rng: &mut Rng) -> bool {
        let data = self.data;
        let state = self.block(pos);
        match tables.of(data, state).growth {
            Growth::Crop if data.block(state).short_name() != "nether_wart" => {
                let Some(age) = data.prop(state, "age").and_then(|a| a.parse::<i32>().ok()) else { return false };
                let next = (0..2 + rng.below(4) as i32).fold(state, |s, i| {
                    let older = data.with(state, "age", &(age + i + 1).to_string());
                    if older == state { s } else { older }
                });
                next != state && self.place(pos, next).is_some()
            }
            Growth::Sapling => {
                // A failed attempt uses up the meal too.
                if rng.below(100) < 45 {
                    self.grow_tree(tables, pos, rng);
                }
                true
            }
            Growth::Spreading if self.block(pos.offset(0, 1, 0)) == 0 => {
                for _ in 0..48 {
                    let at = pos.offset(rng.below(7) as i32 - 3, rng.below(3) as i32, rng.below(7) as i32 - 3);
                    let plant = match rng.below(12) {
                        0 => data.known.dandelion,
                        1 => data.known.poppy,
                        _ => data.known.short_grass,
                    };
                    if self.get(at) == Some(0) && self.supported(tables, at, plant) {
                        self.place(at, plant);
                    }
                }
                true
            }
            _ => false,
        }
    }
}

fn same_name(data: &rc_data::GameData, a: u16, b: u16) -> bool {
    data.block_of[usize::from(a)] == data.block_of[usize::from(b)]
}
