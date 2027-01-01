//! What the world does on its own: neighbor updates, fluids, growth and decay.

use std::collections::VecDeque;

use rc_data::loot::{self, LootContext};
use rc_data::{Rng, state_flags};
use rc_protocol::BlockPos;
use rc_world::chunk::{BlockEntity, Chunk, ChunkPos, Hive, Parcel};
use rc_world::{Dim, ItemStack};
use rustc_hash::FxHashSet;

use crate::blocks::{Growth, Pair, Tables, Usage, face_of, opposite, step};
use crate::motion::Aabb;
use crate::redstone::Part;
use crate::support::Support;
use crate::world::{Act, Effect, TickKind, Update, World, around};

/// Upper limit per tick. The rest follows in the next one, the server stays responsive.
pub const MAX_UPDATES: usize = 400_000;
const MAX_TICKS: usize = 40_000;

/// Probability that a random tick makes copper look around, and how far it looks
const AGING: (f32, i32) = (0.056_888_89, 4);

/// Cells of water a sponge holds, and how far it draws them in
const THIRST: (u32, u32) = (64, 6);
/// Effects the clients know: a fire goes out, a sponge dries
const HISS: i32 = 1009;
const STEAM: i32 = 2009;

const WATER: u8 = 1;
const LAVA: u8 = 2;

impl World {
    /// Lets everything react that changed since the last time.
    pub fn calm(&mut self, tables: &Tables, rng: &mut Rng) {
        let mut left = MAX_UPDATES;
        self.digest(tables, rng, &mut left);
    }

    /// Gathers the block ticks due now.
    pub fn begin_ticks(&mut self) {
        self.collect_due(MAX_TICKS);
    }

    /// Runs due block ticks with everything they set off, until one of them has an effect outside the blocks.
    /// `false` if none is left.
    pub fn run_ticks(&mut self, tables: &Tables, rng: &mut Rng, left: &mut usize) -> bool {
        while let Some((pos, kind)) = self.next_due() {
            if self.get(pos).is_none() {
                continue;
            }
            match kind {
                // Wait at the edge of what is loaded until it becomes clear where it can flow.
                TickKind::Fluid if !self.surrounded(pos) => self.schedule(pos, 40, kind),
                TickKind::Fluid => self.tick_fluid(tables, pos, rng),
                TickKind::Block => self.tick_block(tables, pos, rng),
            }
            self.digest(tables, rng, left);
            if self.effects.iter().any(|effect| matches!(effect, Effect::Act(..))) {
                return true;
            }
        }
        false
    }

    /// Lets blocks react to changes around them until calm returns or `left` is used up. Whatever a reaction
    /// sets off runs before the next one, circuits depend on this order.
    pub fn digest(&mut self, tables: &Tables, rng: &mut Rng, left: &mut usize) {
        while *left > 0 {
            for (pos, state, entity) in std::mem::take(&mut self.shattered) {
                self.drop_loot_of(pos, state, entity.as_ref(), &ItemStack::EMPTY, rng);
                if let Some(mut entity) = entity.filter(|entity| !matches!(entity, BlockEntity::Parcel(_))) {
                    self.effects.extend(entity.take_items().into_iter().map(|item| Effect::Drop(pos, item)));
                }
                self.effects.push(Effect::Broken(pos, state));
            }
            self.updates.extend(self.fresh.drain(..).rev());
            let Some(update) = self.updates.pop() else { break };
            *left -= 1;
            match update {
                Update::Shape(pos) => self.refresh(tables, pos, rng),
                Update::Near(pos) => {
                    self.refresh(tables, pos, rng);
                    self.poke(pos);
                }
                Update::Poke(pos) => self.poke(pos),
                Update::Changed(pos, old, new) => self.changed(pos, old, new),
                Update::Measure(pos) => self.show_measure(pos),
            }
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
            let delay = if self.fluid_kind(state) == WATER { 5 } else { self.sluggishness() };
            self.schedule(pos, delay, TickKind::Fluid);
        }
        if data.is_air(state) {
            return;
        }
        let block = data.block_of[usize::from(state)];
        if block == self.portal {
            if !self.gate_holds(pos) {
                self.place(pos, 0);
            }
            return;
        }
        if block == tables.bubbles {
            self.schedule(pos, 5, TickKind::Block);
        } else if (tables.drags.contains(block) || tables.lifts.contains(block)) && self.bubbles(tables, step(pos, 1)) {
            self.schedule(pos, 20, TickKind::Block);
        }
        let traits = tables.of(data, state);
        if traits.support == Support::Fire {
            self.schedule(pos, 30 + u64::from(rng.below(10)), TickKind::Block);
        }
        if traits.usage == Usage::Campfire && self.waterlogged(state) && data.prop(state, "lit") == Some("true") {
            self.douse(pos, state);
            return;
        }
        if traits.usage == Usage::Hive && self.hive_burns(pos) {
            self.spill(pos);
        }
        if block == tables.sponges[0] && self.soak_up(pos, rng) {
            self.place(pos, data.blocks[usize::from(tables.sponges[1])].default_state);
            return;
        }
        if block == tables.sponges[1] && self.dim.is_hot() {
            self.effects.push(Effect::Level(STEAM, pos, 0));
            self.effects.push(Effect::Sound(pos, "block.wet_sponge.dries", 1.0, 0.7 + rng.f32() * 0.14));
            self.place(pos, data.blocks[usize::from(tables.sponges[0])].default_state);
            return;
        }
        if traits.falls && self.can_fall_into(pos.offset(0, -1, 0)) {
            self.schedule(pos, if traits.usage == Usage::Egg { 5 } else { 2 }, TickKind::Block);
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
        if self.part(state) != Part::None {
            self.adapt_part(pos, state);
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
        } else if self.part(state) != Part::None {
            self.tick_part(pos, state);
        } else if data.block(state).short_name() == "composter" && data.prop(state, "level") == Some("7") {
            self.place(pos, data.with(state, "level", "8"));
            self.effects.push(Effect::Sound(pos, "block.composter.ready", 1.0, 1.0));
        } else if data.block(state).short_name() == "frosted_ice" {
            self.thaw(pos, state, rng);
        } else if tables.of(data, state).support == Support::Fire {
            self.burn(tables, pos, state, rng);
        } else {
            let block = data.block_of[usize::from(state)];
            if block == tables.bubbles {
                self.raise_column(tables, pos);
            } else if tables.drags.contains(block) || tables.lifts.contains(block) {
                self.raise_column(tables, step(pos, 1));
            }
        }
    }

    // ---- Bubble columns -----------------------------------------------------------

    /// Can a bubble column fill this cell?
    fn bubbles(&self, tables: &Tables, pos: BlockPos) -> bool {
        self.get(pos).is_some_and(|state| {
            state == self.data.known.water || self.data.block_of[usize::from(state)] == tables.bubbles
        })
    }

    /// Adapts a bubble column to what is below it, from this cell up to the surface.
    fn raise_column(&mut self, tables: &Tables, mut pos: BlockPos) {
        let data = self.data;
        let below = self.block(step(pos, 0));
        let block = data.block_of[usize::from(below)];
        let column = |drag: bool| {
            let base = data.blocks[usize::from(tables.bubbles)].default_state;
            data.with(base, "drag", if drag { "true" } else { "false" })
        };
        let next = match () {
            () if block == tables.bubbles => below,
            () if tables.drags.contains(block) => column(true),
            () if tables.lifts.contains(block) => column(false),
            () => data.known.water,
        };
        while self.bubbles(tables, pos) && self.block(pos) != next {
            self.place(pos, next);
            pos = step(pos, 1);
        }
    }

    /// Lets the columns of a chunk rise that nothing has set in motion yet, such as those above the magma
    /// of a freshly generated sea floor.
    pub fn wake_columns(&mut self, tables: &Tables, pos: ChunkPos) {
        let data = self.data;
        let base = |state: u16| {
            let block = data.block_of[usize::from(state)];
            tables.drags.contains(block) || tables.lifts.contains(block)
        };
        let Some(live) = self.live(pos) else { return };
        let mut found = Vec::new();
        for (section, i) in live.chunk.sections.iter().zip(0u32..) {
            if section.blocks.may_contain(base) {
                found.extend(
                    (0..4096).filter(|cell| base(section.blocks.get(*cell as usize))).map(|cell| i << 12 | cell),
                );
            }
        }
        let found: Vec<BlockPos> = found.into_iter().map(|key| live.chunk.entity_pos(key)).collect();
        for pos in found {
            if self.block(step(pos, 1)) == data.known.water {
                self.schedule(pos, 20, TickKind::Block);
            }
        }
    }

    /// The bubble column a body touches: does it drag down, and does it end here?
    pub fn column(&self, tables: &Tables, body: Aabb) -> Option<(bool, bool)> {
        let data = self.data;
        let column = |pos: &BlockPos| data.block_of[usize::from(self.block(*pos))] == tables.bubbles;
        let pos = body.grown([-1e-3; 3]).blocks().filter(column).max_by_key(|pos| pos.y)?;
        let above = self.block(step(pos, 1));
        let open = data.collision(above).is_empty() && self.fluid_kind(above) == 0;
        Some((data.prop(self.block(pos), "drag") == Some("true"), open))
    }

    /// Vertical speed of something floating in the bubble column.
    pub fn buoyed(&self, tables: &Tables, body: Aabb, speed: f64) -> f64 {
        match self.column(tables, body) {
            None => speed,
            Some((true, false)) => (speed - 0.03).max(-0.3),
            Some((false, false)) => (speed + 0.06).min(0.7),
            Some((true, true)) => (speed - 0.03).max(-0.9),
            Some((false, true)) => (speed + 0.1).min(1.8),
        }
    }

    /// Fire right next to a hive smokes out its bees.
    fn hive_burns(&self, pos: BlockPos) -> bool {
        let fire = self.data.block_of[usize::from(self.data.known.fire)];
        matches!(self.entity(pos), Some(BlockEntity::Hive(hive)) if !hive.bees.is_empty())
            && around(pos).into_iter().any(|side| self.block_id_at(side) == fire)
    }

    /// Puts out a campfire. What lies on it stays there.
    pub fn douse(&mut self, pos: BlockPos, state: u16) {
        self.place(pos, self.data.with(state, "lit", "false"));
        self.effects.push(Effect::Level(HISS, pos, 0));
    }

    // ---- Sponge -------------------------------------------------------------------

    /// A sponge takes in the water around it, and what grows only in water perishes. `false` if it stays dry.
    fn soak_up(&mut self, pos: BlockPos, rng: &mut Rng) -> bool {
        let mut seen = FxHashSet::from_iter([pos]);
        let mut waiting = VecDeque::from([(pos, 0)]);
        let mut soaked = 0;
        while let Some((at, depth)) = waiting.pop_front() {
            if at != pos {
                let state = self.block(at);
                if self.fluid_kind(state) != WATER {
                    continue;
                }
                if self.waterlogged(state) {
                    self.place(at, self.data.with(state, "waterlogged", "false"));
                } else {
                    if self.submerged_plant(state) && self.data.collision(state).is_empty() {
                        self.drop_loot(at, state, &ItemStack::EMPTY, rng);
                    }
                    self.place(at, 0);
                }
                soaked += 1;
                if soaked == THIRST.0 {
                    break;
                }
            }
            if depth < THIRST.1 {
                waiting.extend(around(at).into_iter().filter(|side| seen.insert(*side)).map(|side| (side, depth + 1)));
            }
        }
        if soaked > 0 {
            self.effects.push(Effect::Sound(pos, "block.sponge.absorb", 1.0, 1.0));
        }
        soaked > 0
    }

    // ---- Ice ----------------------------------------------------------------------

    fn frosted(&self, pos: BlockPos) -> bool {
        self.data.block(self.block(pos)).short_name() == "frosted_ice"
    }

    /// Ice from frost walker breaks up, faster at the edge than in the middle.
    fn thaw(&mut self, pos: BlockPos, state: u16, rng: &mut Rng) {
        let age = |state: u16| self.data.prop(state, "age").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        let edge = around(pos).iter().filter(|p| self.frosted(**p)).count() < 4;
        let due = (edge || rng.below(3) == 0) && i32::from(self.light_above(pos)) > 11 - age(state);
        if due && age(state) >= 3 {
            self.place(pos, self.melted());
            return;
        }
        if due {
            self.place(pos, self.data.with(state, "age", &(age(state) + 1).to_string()));
        }
        self.schedule(pos, 20 + u64::from(rng.below(20)), TickKind::Block);
    }

    pub fn can_fall_into(&self, pos: BlockPos) -> bool {
        pos.y >= self.dim.min_y()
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

    /// Breaks a block as if someone had mined it.
    pub fn demolish(&mut self, pos: BlockPos, rng: &mut Rng) {
        let state = self.block(pos);
        if self.data.is_air(state) {
            return;
        }
        if self.data.fluid[usize::from(state)] == 0 {
            self.effects.push(Effect::Broken(pos, state));
        }
        self.drop_loot(pos, state, &ItemStack::EMPTY, rng);
        self.spill(pos);
        self.place(pos, 0);
    }

    /// Rolls the loot of a block and stores it as a consequence.
    pub fn drop_loot(&mut self, pos: BlockPos, state: u16, tool: &ItemStack, rng: &mut Rng) {
        let entity = self.entity(pos).cloned();
        self.drop_loot_of(pos, state, entity.as_ref(), tool, rng);
        // What is in the item now is no longer in the block.
        let packed = match entity {
            Some(BlockEntity::Parcel(_)) => true,
            Some(BlockEntity::Hive(_)) => self.gentle(tool),
            _ => false,
        };
        match self.entity_mut(pos).filter(|_| packed) {
            Some(BlockEntity::Hive(hive)) => hive.bees.clear(),
            Some(entity) => _ = entity.take_items(),
            None => {}
        }
    }

    fn drop_loot_of(
        &mut self,
        pos: BlockPos,
        state: u16,
        entity: Option<&BlockEntity>,
        tool: &ItemStack,
        rng: &mut Rng,
    ) {
        if let Some(BlockEntity::Parcel(parcel)) = entity {
            self.effects.push(Effect::Drop(pos, self.packed(state, parcel)));
            return;
        }
        let Some(table) = self.data.loot_table(state) else { return };
        let enchantments = tool.enchantments();
        let gentle = self.gentle(tool);
        let context = LootContext { state, tool: tool.id, enchantments: &enchantments, ..LootContext::default() };
        for (item, mut count) in loot::roll(self.data, table, &context, rng) {
            let max = i32::from(self.data.item(item).max_stack);
            let name = self.data.item(item).short_name();
            let keeps = name == "decorated_pot" || name.ends_with("_banner");
            while count > 0 {
                let mut stack = ItemStack::new(item, count.min(max));
                match entity {
                    Some(BlockEntity::Other(tag)) if keeps => stack.restore_imprint(tag),
                    Some(BlockEntity::Hive(hive)) if gentle => self.stock(&mut stack, state, hive),
                    _ => {}
                }
                self.effects.push(Effect::Drop(pos, stack));
                count -= max;
            }
        }
    }

    fn gentle(&self, tool: &ItemStack) -> bool {
        tool.enchantments().iter().any(|(name, level)| rc_data::short(name) == "silk_touch" && *level > 0)
    }

    /// Puts bees and honey of a hive into its item.
    pub fn stock(&self, item: &mut ItemStack, state: u16, hive: &Hive) {
        item.set_bees(&hive.bees);
        item.set_block_prop("honey_level", self.data.prop(state, "honey_level").unwrap_or("0"));
    }

    /// Shulker box as an item with everything in it
    fn packed(&self, state: u16, parcel: &Parcel) -> ItemStack {
        let mut item = ItemStack::new(self.data.block(state).item, 1);
        item.set_contents(&parcel.items);
        if let Some(name) = &parcel.name {
            item.set_name_tag(name);
        }
        item
    }

    /// Scatters the content of a container. A shulker box stays closed and drops as a whole.
    pub fn spill(&mut self, pos: BlockPos) {
        if let Some(BlockEntity::Parcel(parcel)) = self.entity(pos) {
            if parcel.items.iter().any(|item| !item.is_empty()) {
                let item = self.packed(self.block(pos), parcel);
                self.effects.push(Effect::Drop(pos, item));
                self.entity_mut(pos).map(BlockEntity::take_items);
            }
            return;
        }
        if let Some(BlockEntity::Hive(hive)) = self.entity_mut(pos) {
            let bees = std::mem::take(&mut hive.bees);
            if !bees.is_empty() {
                self.effects.push(Effect::Swarm(pos, self.block(pos), bees));
            }
            return;
        }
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
        let cold = |face: usize| self.block(step(pos, face)) == self.data.known.blue_ice;
        if self.block(step(pos, 0)) == self.data.known.soul_soil && (1..6).any(cold) {
            self.place(pos, self.data.known.basalt);
            self.effects.push(Effect::Sound(pos, "block.lava.extinguish", 0.5, 2.2));
            return true;
        }
        let wet = (1..6).any(|face| self.fluid_kind(self.block(step(pos, face))) == WATER);
        if wet {
            let k = &self.data.known;
            let result = if self.fluid_amount(state).1 { k.obsidian } else { k.cobblestone };
            self.place(pos, result);
            self.effects.push(Effect::Sound(pos, "block.lava.extinguish", 0.5, 2.2));
        }
        wet
    }

    /// Ticks lava needs from one cell to the next
    fn sluggishness(&self) -> u64 {
        if self.dim.is_hot() { 10 } else { 30 }
    }

    /// Pours water that someone brought along. In the heat of the Nether nothing is left of it.
    pub fn pour(&mut self, pos: BlockPos, wet: u16) {
        if self.dim.is_hot() {
            self.effects.push(Effect::Sound(pos, "block.fire.extinguish", 0.5, 2.6));
        } else {
            self.place(pos, wet);
        }
    }

    /// What ice leaves behind
    pub fn melted(&self) -> u16 {
        if self.dim.is_hot() { 0 } else { self.data.known.water }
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
        let drop = if kind == WATER || self.dim.is_hot() { 1 } else { 2 };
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
        let reach = if kind == WATER || self.dim.is_hot() { 4 } else { 2 };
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
        if data.block_of[usize::from(state)] == self.portal {
            if self.dim == Dim::Overworld && rng.below(2000) < 3 {
                self.effects.push(Effect::Act(pos, Act::Haunt));
            }
            return;
        }
        if self.part(state) == Part::Ore {
            self.place(pos, self.flagged(state, "lit", false));
            return;
        }
        let number = |name: &str| data.prop(state, name).and_then(|v| v.parse::<i32>().ok());
        match tables.of(data, state).growth {
            Growth::None => {}
            Growth::Chorus => self.climb_chorus(tables, pos, state, rng),
            Growth::Patina => self.corrode(tables, pos, state, rng),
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
            Growth::Wart => {
                let age = number("age").unwrap_or(0);
                if age < 3 && rng.below(10) == 0 {
                    self.place(pos, data.with(state, "age", &(age + 1).to_string()));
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
                    self.place(pos, if ice { self.melted() } else { 0 });
                }
            }
        }
    }

    /// Copper ages the slower, the more younger copper is around it. A single younger block nearby holds it
    /// back completely.
    fn corrode(&mut self, tables: &Tables, pos: BlockPos, state: u16, rng: &mut Rng) {
        let data = self.data;
        let block = usize::from(data.block_of[usize::from(state)]);
        let (Some(next), Some(own)) = (tables.older[block], tables.patina[block]) else { return };
        let follows = tables.of(data, state).pair == Pair::Door && data.prop(state, "half") == Some("upper")
            || data.prop(state, "type") == Some("right");
        if follows || rng.f32() >= AGING.0 {
            return;
        }
        let (mut same, mut older) = (0, 0);
        let range = -AGING.1..=AGING.1;
        for (dx, dy) in range.clone().flat_map(|x| range.clone().map(move |y| (x, y))) {
            let left = AGING.1 - dx.abs() - dy.abs();
            for dz in -left..=left {
                let at = pos.offset(dx, dy, dz);
                match tables.patina[usize::from(self.block_id_at(at))] {
                    Some(_) if at == pos => {}
                    Some(age) if age < own => return,
                    Some(age) if age > own => older += 1,
                    Some(_) => same += 1,
                    None => {}
                }
            }
        }
        if rng.f32() < aging_chance(own, same, older) {
            self.transform(pos, next);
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

    /// A chorus flower grows upwards, branches out or dies.
    fn climb_chorus(&mut self, tables: &Tables, pos: BlockPos, state: u16, rng: &mut Rng) {
        let data = self.data;
        let up = |n: i32| pos.offset(0, n, 0);
        let empty = |world: &Self, at: BlockPos| world.get(at).is_some_and(|state| data.is_air(state));
        let age = data.prop(state, "age").and_then(|age| age.parse::<i32>().ok()).unwrap_or(5);
        if age >= 5 || !self.dim.holds(pos.y + 1) || !empty(self, up(1)) {
            return;
        }
        let flower = data.block_of[usize::from(state)];
        let plant = data.block_id("chorus_plant").unwrap_or(0);
        let id = |world: &Self, at: BlockPos| data.block_of[usize::from(world.block(at))];
        let below = id(self, up(-1));
        let mut rooted = false;
        let rises = if tables.grounds.chorus_flower.contains(below) {
            true
        } else if below == plant {
            let height = 1 + (2..=5).take_while(|n| id(self, up(-n)) == plant).count() as i32;
            rooted = height < 5 && tables.grounds.chorus_flower.contains(id(self, up(-height - 1)));
            height < 2 || height <= rng.below(if rooted { 5 } else { 4 }) as i32
        } else {
            empty(self, up(-1))
        };
        // Apart from the side it comes from there has to be air all around.
        let lonely = |world: &Self, at: BlockPos, from: usize| {
            (2..6).filter(|side| *side != from).all(|side| empty(world, step(at, side)))
        };
        let aged = |age: i32| data.with(data.blocks[usize::from(flower)].default_state, "age", &age.to_string());
        let mut grown = Vec::new();
        if rises && lonely(self, up(1), 6) && empty(self, up(2)) {
            grown.push((up(1), age));
        } else if age < 4 {
            for _ in 0..rng.below(4) + u32::from(rooted) {
                let side = 2 + rng.below(4) as usize;
                let target = step(pos, side);
                if empty(self, target) && empty(self, target.offset(0, -1, 0)) && lonely(self, target, opposite(side)) {
                    grown.push((target, age + 1));
                    self.set(target, aged(age + 1));
                }
            }
        }
        if grown.is_empty() {
            self.place(pos, aged(5));
            self.effects.push(Effect::Level(1034, pos, 0));
            return;
        }
        // The stem comes first, or the new flowers would have nothing to hold on to.
        self.set(pos, data.blocks[usize::from(plant)].default_state);
        for (at, age) in grown {
            self.place(at, aged(age));
            self.effects.push(Effect::Level(1033, at, 0));
        }
        self.place(pos, self.connected(tables, pos, data.blocks[usize::from(plant)].default_state));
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

/// Probability that copper of this stage ages when it looks around and only finds copper of the same or a
/// later stage.
fn aging_chance(stage: u8, same: i32, older: i32) -> f32 {
    let share = (older + 1) as f32 / (older + same + 1) as f32;
    share * share * if stage == 0 { 0.75 } else { 1.0 }
}

fn same_name(data: &rc_data::GameData, a: u16, b: u16) -> bool {
    data.block_of[usize::from(a)] == data.block_of[usize::from(b)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copper_ages_in_company_of_its_own() {
        assert_eq!((aging_chance(0, 0, 0), aging_chance(1, 0, 0)), (0.75, 1.0));
        assert!(aging_chance(1, 8, 0) < 0.02, "copper of the same age slows it down");
        assert!(aging_chance(1, 8, 8) > 0.25, "older copper carries it along");
    }

    #[test]
    fn copper_knows_its_stages() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        let Some(data) = path.exists().then(|| rc_data::init(&path).ok()).flatten() else { return };
        let tables = Tables::new(data);
        for names in [
            ["copper_block", "exposed_copper", "weathered_copper", "oxidized_copper"],
            ["lightning_rod", "exposed_lightning_rod", "weathered_lightning_rod", "oxidized_lightning_rod"],
        ] {
            let ids = names.map(|name| data.block_id(name).unwrap());
            for (stage, id) in (0u8..).zip(ids) {
                assert_eq!(tables.patina[usize::from(id)], Some(stage));
                assert_eq!(tables.older[usize::from(id)], ids.get(usize::from(stage) + 1).copied());
            }
        }
        for name in ["waxed_copper_block", "stone", "oak_log"] {
            assert_eq!(tables.patina[usize::from(data.block_id(name).unwrap())], None, "{name}");
        }
    }
}
