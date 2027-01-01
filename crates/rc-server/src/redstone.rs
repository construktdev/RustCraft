//! Redstone: which signals blocks emit, how wire carries them and what they set in motion.
//!
//! Everything here runs inside the update loop of [`World`]. What needs players, creatures or items is
//! handed on as an [`Act`] and handled in `machines.rs`.

use rc_data::{GameData, state_flags};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::chunk::BlockEntity;

use crate::blocks::{FACES, clockwise, face_of, opposite, step};
use crate::rails;
use crate::world::{Act, Effect, TickKind, Update, World, around};

/// Role of a block in redstone circuits
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    None,
    Wire,
    Torch,
    Repeater,
    Comparator,
    Lever,
    Button,
    Plate,
    /// Pressure plate that counts what lies on it
    Scale,
    Hook,
    Tripwire,
    Observer,
    Target,
    Daylight,
    /// Block of redstone
    Battery,
    Rod,
    TrappedChest,
    Lectern,
    Sensor,
    Shrieker,
    Lamp,
    Bulb,
    Door,
    Trapdoor,
    Gate,
    Bell,
    Note,
    Tnt,
    Piston,
    PistonHead,
    Command,
    MovingPiston,
    Dispenser,
    Hopper,
    Crafter,
    Rail,
    /// Powered rail and activator rail
    PoweredRail,
    DetectorRail,
    Jukebox,
    Shelf,
    Skull,
    /// Redstone ore, it glows when touched
    Ore,
}

/// Role of every block by ID
pub fn parts(data: &GameData) -> Vec<Part> {
    let part = |block: &rc_data::Block| match &*block.kind {
        "RedstoneWireBlock" => Part::Wire,
        "RedstoneTorchBlock" | "RedstoneWallTorchBlock" => Part::Torch,
        "RepeaterBlock" => Part::Repeater,
        "ComparatorBlock" => Part::Comparator,
        "LeverBlock" => Part::Lever,
        "ButtonBlock" => Part::Button,
        "PressurePlateBlock" => Part::Plate,
        "WeightedPressurePlateBlock" => Part::Scale,
        "TripWireHookBlock" => Part::Hook,
        "TripWireBlock" => Part::Tripwire,
        "ObserverBlock" => Part::Observer,
        "TargetBlock" => Part::Target,
        "DaylightDetectorBlock" => Part::Daylight,
        "PoweredBlock" => Part::Battery,
        "LightningRodBlock" | "WeatheringLightningRodBlock" => Part::Rod,
        "TrappedChestBlock" => Part::TrappedChest,
        "LecternBlock" => Part::Lectern,
        "SculkSensorBlock" | "CalibratedSculkSensorBlock" => Part::Sensor,
        "SculkShriekerBlock" => Part::Shrieker,
        "RedstoneLampBlock" => Part::Lamp,
        "CopperBulbBlock" | "WeatheringCopperBulbBlock" => Part::Bulb,
        "DoorBlock" | "WeatheringCopperDoorBlock" => Part::Door,
        "TrapDoorBlock" | "WeatheringCopperTrapDoorBlock" => Part::Trapdoor,
        "FenceGateBlock" => Part::Gate,
        "BellBlock" => Part::Bell,
        "NoteBlock" => Part::Note,
        "TntBlock" => Part::Tnt,
        "PistonBaseBlock" => Part::Piston,
        "PistonHeadBlock" => Part::PistonHead,
        "MovingPistonBlock" => Part::MovingPiston,
        "DispenserBlock" | "DropperBlock" => Part::Dispenser,
        "HopperBlock" => Part::Hopper,
        "CrafterBlock" => Part::Crafter,
        "RailBlock" => Part::Rail,
        "PoweredRailBlock" => Part::PoweredRail,
        "DetectorRailBlock" => Part::DetectorRail,
        "JukeboxBlock" => Part::Jukebox,
        "ShelfBlock" => Part::Shelf,
        "CommandBlock" => Part::Command,
        "RedStoneOreBlock" => Part::Ore,
        kind if kind.contains("Skull") || kind.contains("Head") => Part::Skull,
        _ => Part::None,
    };
    data.blocks.iter().map(part).collect()
}

/// Longest tripwire including the second hook
const STRING: i32 = 42;
/// This many times within this many ticks and a torch burns out for a while.
const BURNOUT: (usize, u64, u64) = (8, 60, 160);
/// Most shelves in a row
const CHAIN: usize = 3;
/// How far powered rails pass on their power
const RAIL_REACH: u32 = 8;
const HORIZONTAL: [usize; 4] = [2, 3, 4, 5];
/// Fizzing of a torch that burned out
const FIZZ: i32 = 1502;

impl World {
    // ---- Reading block states -----------------------------------------------------

    #[inline]
    pub fn part(&self, state: u16) -> Part {
        self.parts[usize::from(self.data.block_of[usize::from(state)])]
    }

    pub fn part_at(&self, pos: BlockPos) -> Part {
        self.part(self.block(pos))
    }

    pub fn flag(&self, state: u16, name: &str) -> bool {
        self.data.prop(state, name) == Some("true")
    }

    pub fn flagged(&self, state: u16, name: &str, on: bool) -> u16 {
        self.data.with(state, name, if on { "true" } else { "false" })
    }

    pub fn number(&self, state: u16, name: &str) -> u8 {
        self.data.prop(state, name).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    pub fn numbered(&self, state: u16, name: &str, value: u8) -> u16 {
        self.data.with(state, name, &value.to_string())
    }

    pub fn facing(&self, state: u16) -> usize {
        face_of(self.data.prop(state, "facing").unwrap_or("north"))
    }

    fn conducts(&self, state: u16) -> bool {
        self.data.has(state, state_flags::CONDUCTOR)
    }

    fn same_block(&self, a: u16, b: u16) -> bool {
        self.data.block_of[usize::from(a)] == self.data.block_of[usize::from(b)]
    }

    /// Side on which a lever or button sticks out of its wall
    fn sticks_out(&self, state: u16) -> usize {
        match self.data.prop(state, "face") {
            Some("floor") => 1,
            Some("ceiling") => 0,
            _ => self.facing(state),
        }
    }

    // ---- Signals ------------------------------------------------------------------

    /// Signal the block itself gives to a neighbor. `way` leads from the neighbor to this block. Wire keeps
    /// silent without `wires`, otherwise it would feed itself.
    fn weak(&self, pos: BlockPos, state: u16, way: usize, wires: bool) -> u8 {
        let when = |on: bool| if on { 15 } else { 0 };
        let powered = || when(self.flag(state, "powered"));
        match self.part(state) {
            Part::Wire if wires && way != 0 => {
                let linked = way == 1 || self.data.prop(state, FACES[opposite(way)]) != Some("none");
                if linked { self.number(state, "power") } else { 0 }
            }
            Part::Torch => {
                let foot = if self.data.block(state).has("facing") { self.facing(state) } else { 1 };
                when(self.flag(state, "lit") && way != foot)
            }
            Part::Repeater | Part::Observer if self.facing(state) == way => powered(),
            Part::Comparator if self.facing(state) == way && self.flag(state, "powered") => self.output(pos),
            Part::Lever | Part::Button | Part::Plate | Part::Hook | Part::Rod | Part::Lectern | Part::DetectorRail => {
                powered()
            }
            Part::Scale | Part::Target | Part::Daylight => self.number(state, "power"),
            // The side of a calibrated sensor that listens gives nothing.
            Part::Sensor if !self.data.block(state).has("facing") || self.facing(state) != way => {
                self.number(state, "power")
            }
            Part::Battery => 15,
            Part::TrappedChest => self.watched.get(&pos).map_or(0, |count| (*count).min(15)),
            Part::Jukebox => when(self.songs.get(&pos).is_some_and(|end| *end > self.tick)),
            _ => 0,
        }
    }

    /// Signal that also passes through a solid neighbor.
    fn strong(&self, pos: BlockPos, state: u16, way: usize, wires: bool) -> u8 {
        let through = match self.part(state) {
            Part::Wire | Part::Repeater | Part::Comparator | Part::Observer => true,
            Part::Torch => way == 0,
            Part::Lever | Part::Button => self.sticks_out(state) == way,
            Part::Hook | Part::Rod => self.facing(state) == way,
            Part::Plate | Part::Scale | Part::DetectorRail | Part::Lectern | Part::Sensor | Part::TrappedChest => {
                way == 1
            }
            _ => false,
        };
        if through { self.weak(pos, state, way, wires) } else { 0 }
    }

    /// Strongest signal that charges a solid block here.
    fn charge(&self, pos: BlockPos, wires: bool) -> u8 {
        let mut best = 0;
        for way in 0..6 {
            let side = step(pos, way);
            best = best.max(self.strong(side, self.block(side), way, wires));
            if best >= 15 {
                break;
            }
        }
        best
    }

    fn signal_with(&self, pos: BlockPos, way: usize, wires: bool) -> u8 {
        let state = self.block(pos);
        let own = self.weak(pos, state, way, wires);
        if own < 15 && self.conducts(state) { own.max(self.charge(pos, wires)) } else { own }
    }

    /// Signal the cell `pos` gives to the neighbor from which `way` leads here.
    pub fn signal(&self, pos: BlockPos, way: usize) -> u8 {
        self.signal_with(pos, way, true)
    }

    /// Strongest signal arriving at this cell
    pub fn power_at(&self, pos: BlockPos) -> u8 {
        (0..6).map(|way| self.signal(step(pos, way), way)).max().unwrap_or(0)
    }

    pub fn powered(&self, pos: BlockPos) -> bool {
        (0..6).any(|way| self.signal(step(pos, way), way) > 0)
    }

    // ---- Updates ------------------------------------------------------------------

    pub fn poke_around(&mut self, pos: BlockPos) {
        self.fresh.extend(around(pos).map(Update::Poke));
    }

    /// Reports a change to everything around the blocks next to this one.
    fn poke_far(&mut self, pos: BlockPos) {
        for face in 0..6 {
            self.poke_around(step(pos, face));
        }
    }

    /// Reports the output of a repeater, comparator or observer.
    fn poke_front(&mut self, pos: BlockPos, state: u16) {
        let facing = self.facing(state);
        let front = step(pos, opposite(facing));
        self.fresh.push(Update::Poke(front));
        self.fresh.extend(around(front).into_iter().filter(|side| *side != pos).map(Update::Poke));
    }

    /// Comparators next to this cell, directly or behind a solid block
    pub fn show_measure(&mut self, pos: BlockPos) {
        for face in HORIZONTAL {
            let near = step(pos, face);
            let state = self.block(near);
            if self.part(state) == Part::Comparator {
                self.poke(near);
            } else if self.conducts(state) && self.part_at(step(near, face)) == Part::Comparator {
                self.poke(step(near, face));
            }
        }
    }

    /// Takes note of every change of a block state. Observers see it at once, the rest follows with the
    /// other updates.
    pub fn react(&mut self, pos: BlockPos, old: u16, new: u16) {
        for face in 0..6 {
            let beside = step(pos, face);
            let state = self.block(beside);
            if self.part(state) == Part::Observer && self.facing(state) == opposite(face) {
                self.notice(beside, state);
            }
        }
        if self.part(old) != Part::None || self.part(new) != Part::None {
            self.fresh.push(Update::Changed(pos, old, new));
        }
        if self.data.block(old).measurable || self.data.block(new).measurable {
            self.fresh.push(Update::Measure(pos));
        }
    }

    /// An observer sees a change.
    pub fn notice(&mut self, pos: BlockPos, state: u16) {
        if !self.flag(state, "powered") && !self.awaits_tick(pos) {
            self.schedule(pos, 2, TickKind::Block);
        }
    }

    /// Consequences of a changed component for its surroundings
    pub fn changed(&mut self, pos: BlockPos, old: u16, new: u16) {
        let replaced = !self.same_block(old, new);
        if replaced {
            self.vanished(pos, old, new);
            if self.block(pos) == new {
                self.appeared(pos, new);
            }
            return;
        }
        let toggled = |name: &str| self.data.prop(old, name) != self.data.prop(new, name);
        match self.part(new) {
            Part::Wire if toggled("power") => {
                self.poke_around(pos);
                self.poke_far(pos);
            }
            Part::Torch => self.poke_far(pos),
            Part::Repeater | Part::Comparator => self.poke_front(pos, new),
            Part::Observer if toggled("powered") => self.poke_front(pos, new),
            Part::Lever | Part::Button | Part::Plate | Part::Lectern | Part::DetectorRail | Part::Hook | Part::Rod
                if toggled("powered") =>
            {
                self.poke_both(pos, new);
            }
            Part::Scale | Part::Sensor if toggled("power") => self.poke_both(pos, new),
            Part::PoweredRail if toggled("powered") => {
                self.poke_around(step(pos, 0));
                if rails::shape(self.data, new).is_some_and(|shape| shape.is_slope()) {
                    self.poke_around(step(pos, 1));
                }
            }
            _ => {}
        }
    }

    /// Reports a signal around the component and around the block it is attached to.
    pub fn poke_both(&mut self, pos: BlockPos, state: u16) {
        self.poke_around(pos);
        let base = match self.part(state) {
            Part::Lever | Part::Button => opposite(self.sticks_out(state)),
            Part::Hook | Part::Rod => opposite(self.facing(state)),
            _ => 0,
        };
        self.poke_around(step(pos, base));
    }

    fn vanished(&mut self, pos: BlockPos, old: u16, new: u16) {
        match self.part(old) {
            Part::Wire => {
                self.poke_far(pos);
                self.wake_corners(pos);
            }
            Part::Torch => self.poke_far(pos),
            Part::Repeater | Part::Comparator => self.poke_front(pos, old),
            Part::Observer if self.flag(old, "powered") => self.poke_front(pos, old),
            Part::Lever | Part::Button | Part::Plate | Part::Lectern | Part::DetectorRail | Part::Rod
                if self.flag(old, "powered") =>
            {
                self.poke_both(pos, old);
            }
            Part::Hook => {
                if self.flag(old, "attached") || self.flag(old, "powered") {
                    self.stretch(pos, old, true, None);
                }
                if self.flag(old, "powered") {
                    self.poke_both(pos, old);
                }
            }
            Part::Tripwire => {
                // Cutting the string without shears sets off the hooks.
                let torn = self.flagged(old, "powered", true);
                self.tell_hooks(pos, torn);
            }
            Part::Scale | Part::Sensor if self.number(old, "power") > 0 => self.poke_both(pos, old),
            Part::TrappedChest => {
                if self.watched.remove(&pos).is_some() {
                    self.poke_both(pos, old);
                }
            }
            Part::Jukebox => {
                if self.songs.remove(&pos).is_some() {
                    self.effects.push(Effect::Level(1011, pos, 0));
                    self.poke_around(pos);
                }
            }
            Part::PoweredRail | Part::Rail => {
                if rails::shape(self.data, old).is_some_and(|shape| shape.is_slope()) {
                    self.poke_around(step(pos, 1));
                }
                self.poke_around(step(pos, 0));
            }
            Part::Piston => self.lose_base(pos, old, new),
            Part::PistonHead => self.lose_head(pos, old, new),
            Part::Shelf => self.unchain(pos, old),
            _ => {}
        }
    }

    /// Notes a component that works on its own, without being set off by anything.
    pub fn enlist(&mut self, pos: BlockPos, state: u16) {
        match self.entity(pos) {
            Some(BlockEntity::Hearth(_)) => _ = self.hearths.insert(pos),
            Some(BlockEntity::Hive(_)) => _ = self.hives.insert(pos),
            _ => {}
        }
        match self.part(state) {
            Part::Hopper => _ = self.hoppers.entry(pos).or_insert(self.tick),
            Part::Daylight => _ = self.daylight.insert(pos),
            Part::Sensor | Part::Shrieker => _ = self.sensors.entry(pos).or_insert(None),
            Part::Crafter if self.flag(state, "crafting") => self.chewing.push((pos, self.tick + 6)),
            _ => {}
        }
    }

    fn appeared(&mut self, pos: BlockPos, state: u16) {
        self.enlist(pos, state);
        let powered = |world: &Self| world.powered(pos);
        match self.part(state) {
            Part::Wire => {
                self.adapt_part(pos, state);
                self.carry_power(pos);
                self.poke_far(pos);
                self.wake_corners(pos);
            }
            Part::Torch => self.poke_far(pos),
            Part::Repeater | Part::Comparator => {
                self.poke_front(pos, state);
                if self.wants_on(pos, state) {
                    self.schedule(pos, 1, TickKind::Block);
                }
            }
            Part::Observer if self.flag(state, "powered") && !self.awaits_tick(pos) => {
                self.set(pos, self.flagged(state, "powered", false));
            }
            Part::Lamp => _ = self.set(pos, self.flagged(state, "lit", powered(self))),
            Part::Bulb | Part::Tnt | Part::Hopper | Part::PoweredRail | Part::Rail | Part::Piston | Part::Skull => {
                self.poke(pos);
            }
            Part::Shelf | Part::Command => self.poke(pos),
            Part::Door | Part::Trapdoor | Part::Gate => {
                let on = powered(self) || self.other_half(pos, state).is_some_and(|other| self.powered(other));
                if on {
                    let open = self.flagged(self.flagged(state, "open", true), "powered", true);
                    self.set(pos, open);
                }
            }
            Part::Button | Part::Plate | Part::DetectorRail if self.flag(state, "powered") => {
                self.poke_both(pos, state);
                self.schedule(pos, 20, TickKind::Block);
            }
            Part::Target if self.number(state, "power") > 0 && !self.awaits_tick(pos) => {
                self.set(pos, self.numbered(state, "power", 0));
            }
            Part::Hook => self.stretch(pos, state, false, None),
            Part::Tripwire => self.tell_hooks(pos, state),
            Part::Note => self.tune(pos, state),
            _ => {}
        }
    }

    /// Keeps connections and other parts of the appearance up to date.
    pub fn adapt_part(&mut self, pos: BlockPos, state: u16) {
        let next = match self.part(state) {
            Part::Wire => self.wire_shape(pos, state),
            Part::Repeater => self.flagged(state, "locked", self.side_input(pos, state, true) > 0),
            Part::Tripwire => HORIZONTAL.into_iter().fold(state, |state, face| {
                let beside = self.block(step(pos, face));
                let linked = match self.part(beside) {
                    Part::Tripwire => true,
                    Part::Hook => self.facing(beside) == opposite(face),
                    _ => false,
                };
                self.flagged(state, FACES[face], linked)
            }),
            Part::Gate => {
                let across = clockwise(self.facing(state));
                let wall = |face: usize| self.data.block(self.block(step(pos, face))).short_name().ends_with("_wall");
                self.flagged(state, "in_wall", wall(across) || wall(opposite(across)))
            }
            Part::Note => {
                self.tune(pos, state);
                return;
            }
            Part::PistonHead => {
                let base = self.block(step(pos, opposite(self.facing(state))));
                let held = matches!(self.part(base), Part::Piston | Part::MovingPiston)
                    && self.facing(base) == self.facing(state);
                if held { state } else { 0 }
            }
            _ => state,
        };
        if next != state {
            self.set(pos, next);
        }
    }

    /// The signal around this block may have changed.
    pub fn poke(&mut self, pos: BlockPos) {
        let state = self.block(pos);
        let part = self.part(state);
        if part == Part::None {
            return;
        }
        match part {
            Part::Wire => self.carry_power(pos),
            Part::Torch => {
                if self.flag(state, "lit") == self.torch_doused(pos, state) && !self.ticks_now(pos) {
                    self.schedule(pos, 2, TickKind::Block);
                }
            }
            Part::Repeater => self.poke_repeater(pos, state),
            Part::Comparator => {
                if !self.ticks_now(pos) {
                    let (now, before) = (self.compute(pos, state), self.output(pos));
                    if now != before || self.flag(state, "powered") != self.wants_on(pos, state) {
                        let urgency = if self.feeds_diode(pos, state) { -1 } else { 0 };
                        self.schedule_first(pos, 2, TickKind::Block, urgency);
                    }
                }
            }
            Part::Lamp => match (self.flag(state, "lit"), self.powered(pos)) {
                (true, false) => self.schedule(pos, 4, TickKind::Block),
                (false, true) => _ = self.set(pos, self.flagged(state, "lit", true)),
                _ => {}
            },
            Part::Bulb => {
                let on = self.powered(pos);
                if on != self.flag(state, "powered") {
                    let mut next = self.flagged(state, "powered", on);
                    if on {
                        let lit = !self.flag(state, "lit");
                        next = self.flagged(next, "lit", lit);
                        let sound = if lit { "block.copper_bulb.turn_on" } else { "block.copper_bulb.turn_off" };
                        self.effects.push(Effect::Sound(pos, sound, 1.0, 1.0));
                    }
                    self.place(pos, next);
                }
            }
            Part::Door | Part::Trapdoor | Part::Gate => self.swing(pos, state),
            Part::Bell | Part::Note => {
                let on = self.powered(pos);
                if on != self.flag(state, "powered") {
                    self.place(pos, self.flagged(state, "powered", on));
                    if on {
                        self.effects.push(Effect::Act(pos, if part == Part::Bell { Act::Ring } else { Act::Note }));
                    }
                }
            }
            Part::Tnt if self.powered(pos) => self.effects.push(Effect::Act(pos, Act::Prime)),
            Part::Piston => self.check_piston(pos, state),
            Part::Dispenser => {
                let on = self.powered(pos) || self.powered(step(pos, 1));
                let ready = self.flag(state, "triggered");
                if on != ready {
                    if on {
                        self.schedule(pos, 4, TickKind::Block);
                    }
                    self.set(pos, self.flagged(state, "triggered", on));
                }
            }
            Part::Crafter => {
                let on = self.powered(pos);
                if on != self.flag(state, "triggered") {
                    if on {
                        self.schedule(pos, 4, TickKind::Block);
                    }
                    let next = self.flagged(state, "triggered", on);
                    self.set(pos, if on { next } else { self.flagged(next, "crafting", false) });
                }
            }
            Part::Hopper => {
                let enabled = !self.powered(pos);
                if enabled != self.flag(state, "enabled") {
                    self.set(pos, self.flagged(state, "enabled", enabled));
                }
            }
            Part::Command => self.poke_order(pos, state),
            Part::Rail => self.switch_rail(pos, state),
            Part::PoweredRail => {
                let on =
                    self.powered(pos) || self.rail_power(pos, state, true, 0) || self.rail_power(pos, state, false, 0);
                if on != self.flag(state, "powered") {
                    self.place(pos, self.flagged(state, "powered", on));
                }
            }
            Part::Shelf => {
                let on = self.powered(pos);
                if on != self.flag(state, "powered") {
                    self.power_shelf(pos, state, on);
                }
            }
            Part::Skull => {
                let on = self.powered(pos);
                if on != self.flag(state, "powered") {
                    self.set(pos, self.flagged(state, "powered", on));
                }
            }
            _ => {}
        }
    }

    /// A scheduled tick of a component
    pub fn tick_part(&mut self, pos: BlockPos, state: u16) {
        match self.part(state) {
            Part::Torch => self.tick_torch(pos, state),
            Part::Repeater => {
                if self.side_input(pos, state, true) > 0 {
                    return;
                }
                let (on, wanted) = (self.flag(state, "powered"), self.wants_on(pos, state));
                if on && !wanted {
                    self.set(pos, self.flagged(state, "powered", false));
                } else if !on {
                    // Even a pulse that is already over comes out at full length.
                    self.set(pos, self.flagged(state, "powered", true));
                    if !wanted {
                        self.schedule_first(pos, self.delay(state), TickKind::Block, -2);
                    }
                }
            }
            Part::Comparator => self.refresh_comparator(pos, state),
            Part::Observer => {
                let on = self.flag(state, "powered");
                self.set(pos, self.flagged(state, "powered", !on));
                if !on {
                    self.schedule(pos, 2, TickKind::Block);
                }
            }
            Part::Lamp if self.flag(state, "lit") && !self.powered(pos) => {
                self.set(pos, self.flagged(state, "lit", false));
            }
            Part::Target if self.number(state, "power") > 0 => {
                self.place(pos, self.numbered(state, "power", 0));
            }
            Part::Rod | Part::Lectern if self.flag(state, "powered") => {
                self.place(pos, self.flagged(state, "powered", false));
            }
            Part::Hook => self.stretch(pos, state, false, None),
            Part::Button | Part::Plate | Part::Scale | Part::Tripwire | Part::DetectorRail => {
                self.effects.push(Effect::Act(pos, Act::Press));
            }
            Part::Dispenser => self.effects.push(Effect::Act(pos, Act::Dispense)),
            Part::Command => self.effects.push(Effect::Act(pos, Act::Order)),
            Part::Crafter => self.effects.push(Effect::Act(pos, Act::Craft)),
            Part::Sensor | Part::Shrieker => self.tick_sensor(pos, state),
            _ => {}
        }
    }

    // ---- Wire ---------------------------------------------------------------------

    fn carry_power(&mut self, pos: BlockPos) {
        let state = self.block(pos);
        let power = self.wire_target(pos);
        if self.part(state) == Part::Wire && self.number(state, "power") != power {
            self.set(pos, self.numbered(state, "power", power));
        }
    }

    /// Power a wire here receives from components and other wires
    fn wire_target(&self, pos: BlockPos) -> u8 {
        let mut best = 0;
        for way in 0..6 {
            best = best.max(self.signal_with(step(pos, way), way, false));
        }
        if best >= 15 {
            return 15;
        }
        let wire = |at: BlockPos| {
            let state = self.block(at);
            if self.part(state) == Part::Wire { self.number(state, "power") } else { 0 }
        };
        let covered = self.conducts(self.block(step(pos, 1)));
        for face in HORIZONTAL {
            let side = step(pos, face);
            best = best.max(wire(side).saturating_sub(1));
            if self.conducts(self.block(side)) {
                if !covered {
                    best = best.max(wire(step(side, 1)).saturating_sub(1));
                }
            } else {
                best = best.max(wire(step(side, 0)).saturating_sub(1));
            }
        }
        best
    }

    /// Does wire turn towards this block? `way` leads from the wire to it, without `way` it runs up or down
    /// a step.
    fn wire_joins(&self, state: u16, way: Option<usize>) -> bool {
        match self.part(state) {
            Part::Wire => true,
            Part::Repeater => way.is_some_and(|way| self.facing(state) / 2 == way / 2),
            Part::Observer => way == Some(self.facing(state)),
            _ => way.is_some() && self.data.has(state, state_flags::SIGNAL),
        }
    }

    fn wire_side(&self, pos: BlockPos, face: usize, open: bool) -> &'static str {
        let side = step(pos, face);
        let state = self.block(side);
        if open {
            let climbs =
                self.part(state) == Part::Trapdoor || self.data.is_sturdy(state, 1) || self.part(state) == Part::Hopper;
            if climbs && self.wire_joins(self.block(step(side, 1)), None) {
                return if self.data.is_sturdy(state, opposite(face)) { "up" } else { "side" };
            }
        }
        let below = || !self.conducts(state) && self.wire_joins(self.block(step(side, 0)), None);
        if self.wire_joins(state, Some(face)) || below() { "side" } else { "none" }
    }

    /// Course of the wire. A lonely one is a cross or, after a click, a dot.
    pub fn wire_shape(&self, pos: BlockPos, state: u16) -> u16 {
        let data = self.data;
        let linked = |state: u16, face: usize| data.prop(state, FACES[face]) != Some("none");
        let was_dot = HORIZONTAL.into_iter().all(|face| !linked(state, face));
        let open = !self.conducts(self.block(step(pos, 1)));
        let next = HORIZONTAL
            .into_iter()
            .fold(state, |state, face| data.with(state, FACES[face], self.wire_side(pos, face, open)));
        let [north, south, west, east] = HORIZONTAL.map(|face| linked(next, face));
        if was_dot && ![north, south, west, east].contains(&true) {
            return next;
        }
        // A single connection runs on straight to the other side.
        let (upright, across) = (!north && !south, !west && !east);
        let ends = [(2, !north && across), (3, !south && across), (4, !west && upright), (5, !east && upright)];
        ends.into_iter()
            .filter(|(_, extend)| *extend)
            .fold(next, |state, (face, _)| data.with(state, FACES[face], "side"))
    }

    /// Wires one step up or down notice that this wire appeared or disappeared.
    fn wake_corners(&mut self, pos: BlockPos) {
        for face in HORIZONTAL {
            let side = step(pos, face);
            let corner = step(side, usize::from(self.conducts(self.block(side))));
            for at in [side, step(side, 0), step(side, 1)] {
                if self.part_at(at) == Part::Wire {
                    self.fresh.push(Update::Shape(at));
                }
            }
            for at in [side, corner] {
                if self.part_at(at) == Part::Wire {
                    self.fresh.push(Update::Poke(at));
                    self.poke_around(at);
                    self.poke_far(at);
                }
            }
        }
    }

    /// A click turns a lonely wire from a cross into a dot and back. `false` if it is connected.
    pub fn turn_wire(&mut self, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let count = HORIZONTAL.into_iter().filter(|face| data.prop(state, FACES[*face]) == Some("side")).count();
        let bare = HORIZONTAL.into_iter().all(|face| data.prop(state, FACES[face]) == Some("none"));
        if count != 4 && !bare {
            return false;
        }
        let form = if bare { "side" } else { "none" };
        let turned = HORIZONTAL.into_iter().fold(state, |state, face| data.with(state, FACES[face], form));
        let next = self.wire_shape(pos, turned);
        if next == state {
            return false;
        }
        self.place(pos, next);
        for face in HORIZONTAL {
            let side = step(pos, face);
            if self.conducts(self.block(side)) {
                self.poke_around(side);
            }
        }
        true
    }

    // ---- Torches ------------------------------------------------------------------

    /// Does the block carrying the torch receive a signal?
    fn torch_doused(&self, pos: BlockPos, state: u16) -> bool {
        let base = if self.data.block(state).has("facing") { opposite(self.facing(state)) } else { 0 };
        self.signal(step(pos, base), base) > 0
    }

    fn tick_torch(&mut self, pos: BlockPos, state: u16) {
        let doused = self.torch_doused(pos, state);
        let (count, window, pause) = BURNOUT;
        while self.burnouts.front().is_some_and(|(_, at)| self.tick - at > window) {
            self.burnouts.pop_front();
        }
        let toggles = |world: &Self| world.burnouts.iter().filter(|(at, _)| *at == pos).count();
        if self.flag(state, "lit") {
            if doused {
                self.place(pos, self.flagged(state, "lit", false));
                self.burnouts.push_back((pos, self.tick));
                if toggles(self) >= count {
                    self.effects.push(Effect::Level(FIZZ, pos, 0));
                    self.schedule(pos, pause, TickKind::Block);
                }
            }
        } else if !doused && toggles(self) < count {
            self.place(pos, self.flagged(state, "lit", true));
        }
    }

    // ---- Repeaters and comparators --------------------------------------------------

    fn is_diode(&self, state: u16) -> bool {
        matches!(self.part(state), Part::Repeater | Part::Comparator)
    }

    fn delay(&self, state: u16) -> u64 {
        u64::from(self.number(state, "delay").max(1)) * 2
    }

    /// Signal from behind
    fn back_input(&self, pos: BlockPos, state: u16) -> u8 {
        let facing = self.facing(state);
        let behind = step(pos, facing);
        let signal = self.signal(behind, facing);
        let there = self.block(behind);
        if signal < 15 && self.part(there) == Part::Wire { signal.max(self.number(there, "power")) } else { signal }
    }

    /// Stronger signal from the two sides. Repeaters only accept other repeaters and comparators there.
    fn side_input(&self, pos: BlockPos, state: u16, diodes: bool) -> u8 {
        let across = clockwise(self.facing(state));
        let from = |way: usize| {
            let side = step(pos, way);
            let beside = self.block(side);
            match self.part(beside) {
                Part::Repeater | Part::Comparator => self.strong(side, beside, way, true),
                _ if diodes => 0,
                Part::Battery => 15,
                Part::Wire => self.number(beside, "power"),
                _ => self.strong(side, beside, way, true),
            }
        };
        from(across).max(from(opposite(across)))
    }

    /// Does the output lead into another repeater or comparator that is not turned the same way? Such ones
    /// go first.
    fn feeds_diode(&self, pos: BlockPos, state: u16) -> bool {
        let ahead = opposite(self.facing(state));
        let next = self.block(step(pos, ahead));
        self.is_diode(next) && self.facing(next) != ahead
    }

    fn poke_repeater(&mut self, pos: BlockPos, state: u16) {
        let locked = self.side_input(pos, state, true) > 0;
        let mut state = state;
        if locked != self.flag(state, "locked") {
            state = self.flagged(state, "locked", locked);
            self.set(pos, state);
        }
        let on = self.flag(state, "powered");
        if locked || on == self.wants_on(pos, state) || self.ticks_now(pos) {
            return;
        }
        let urgency = match () {
            () if self.feeds_diode(pos, state) => -3,
            () if on => -2,
            () => -1,
        };
        self.schedule_first(pos, self.delay(state), TickKind::Block, urgency);
    }

    fn wants_on(&self, pos: BlockPos, state: u16) -> bool {
        if self.part(state) == Part::Repeater {
            return self.back_input(pos, state) > 0;
        }
        let (back, side) = (self.measured_input(pos, state), self.side_input(pos, state, false));
        back > 0 && (back > side || back == side && self.data.prop(state, "mode") == Some("compare"))
    }

    /// Signal a comparator gives at the moment
    pub fn output(&self, pos: BlockPos) -> u8 {
        match self.entity(pos) {
            Some(BlockEntity::Other(tag)) => tag.int("OutputSignal").unwrap_or(0).clamp(0, 15) as u8,
            _ => 0,
        }
    }

    /// Signal from behind including what a comparator reads from blocks and item frames
    fn measured_input(&self, pos: BlockPos, state: u16) -> u8 {
        let signal = self.back_input(pos, state);
        let facing = self.facing(state);
        let behind = step(pos, facing);
        if let Some(value) = self.reading(behind, facing) {
            return value;
        }
        if signal < 15 && self.conducts(self.block(behind)) {
            let far = step(behind, facing);
            let frame = self.frames.get(&(far, facing)).copied();
            return frame.max(self.reading(far, facing)).unwrap_or(signal);
        }
        signal
    }

    fn compute(&self, pos: BlockPos, state: u16) -> u8 {
        let (back, side) = (self.measured_input(pos, state), self.side_input(pos, state, false));
        match self.data.prop(state, "mode") {
            _ if side > back => 0,
            Some("subtract") => back - side,
            _ => back,
        }
    }

    pub fn refresh_comparator(&mut self, pos: BlockPos, state: u16) {
        let (now, before) = (self.compute(pos, state), self.output(pos));
        self.set_entity(pos, BlockEntity::Other(Compound::new().with("OutputSignal", i32::from(now))));
        if now == before && self.data.prop(state, "mode") != Some("compare") {
            return;
        }
        let wanted = self.wants_on(pos, state);
        if wanted != self.flag(state, "powered") {
            self.set(pos, self.flagged(state, "powered", wanted));
        } else if now != before {
            self.poke_front(pos, state);
        }
    }

    // ---- What comparators read ----------------------------------------------------

    /// Fill level a comparator facing `facing` reads here, `None` if there is nothing to read.
    pub fn reading(&self, pos: BlockPos, facing: usize) -> Option<u8> {
        let data = self.data;
        let state = self.block(pos);
        let block = data.block(state);
        if !block.measurable {
            return None;
        }
        let entity = self.entity(pos);
        let int = |key: &str| match entity {
            Some(BlockEntity::Other(tag)) => tag.int(key).unwrap_or(0) as i32,
            _ => 0,
        };
        let name = block.short_name();
        let value = match name {
            "cake" => (7 - self.number(state, "bites")) * 2,
            _ if name.ends_with("candle_cake") => 14,
            "composter" => self.number(state, "level"),
            "cauldron" => 0,
            "lava_cauldron" => 3,
            _ if name.ends_with("cauldron") => self.number(state, "level"),
            "end_portal_frame" => u8::from(self.flag(state, "eye")) * 15,
            "respawn_anchor" => self.number(state, "charges") * 15 / 4,
            "bee_nest" | "beehive" => self.number(state, "honey_level"),
            _ if name.ends_with("copper_bulb") => u8::from(self.flag(state, "lit")) * 15,
            _ if name.ends_with("copper_golem_statue") => {
                let poses = block.props.iter().find(|p| &*p.name == "copper_golem_pose");
                let pose = data.prop(state, "copper_golem_pose").unwrap_or_default();
                poses.and_then(|p| p.values.iter().position(|v| &**v == pose)).map_or(0, |i| i as u8 + 1)
            }
            "chiseled_bookshelf" => match entity {
                Some(BlockEntity::Books(books)) => (books.last + 1).clamp(0, 6) as u8,
                _ => 0,
            },
            _ if self.part(state) == Part::Command => {
                self.order(pos).map_or(0, |order| order.result.clamp(0, 15) as u8)
            }
            "detector_rail" => self.loads.get(&pos).copied().unwrap_or(0),
            _ if self.part(state) == Part::Sensor => {
                let active = data.prop(state, "sculk_sensor_phase") == Some("active");
                if active { int("last_vibration_frequency").clamp(0, 15) as u8 } else { 0 }
            }
            "jukebox" => {
                let Some(BlockEntity::Other(tag)) = entity else { return Some(0) };
                let disc = tag.compound("RecordItem").map(rc_world::ItemStack::from_nbt).unwrap_or_default();
                let song = data.items.get(disc.id as usize).and_then(|item| item.song);
                song.and_then(|id| data.songs.get(id as usize)).map_or(0, |song| song.signal)
            }
            "lectern" => {
                let Some(BlockEntity::Other(tag)) = entity else { return Some(0) };
                let Some(book) = tag.compound("Book").map(rc_world::ItemStack::from_nbt) else { return Some(0) };
                let (page, pages) = (int("Page"), book.pages() as i32);
                let share = if pages > 1 { page as f32 / (pages - 1) as f32 } else { 1.0 };
                (share * 14.0) as u8 + 1
            }
            "decorated_pot" => {
                let Some(BlockEntity::Other(tag)) = entity else { return Some(0) };
                let item = tag.compound("item").map(rc_world::ItemStack::from_nbt).unwrap_or_default();
                fill_level(std::iter::once(&item), 1)
            }
            "crafter" => match entity {
                Some(BlockEntity::Crafter(crafter)) => (0..9)
                    .filter(|slot| crafter.locked >> slot & 1 != 0 || !crafter.items[*slot].is_empty())
                    .count() as u8,
                _ => 0,
            },
            _ if self.part(state) == Part::Shelf => {
                let slots = entity.map_or(&[][..], BlockEntity::slots);
                let bits = slots.iter().zip(0..).map(|(item, i)| u8::from(!item.is_empty()) << i).sum();
                if self.facing(state) == facing { bits } else { 0 }
            }
            _ => {
                let own = entity.map_or(&[][..], BlockEntity::slots);
                let partner = self.chest_partner(pos).and_then(|other| self.entity(other));
                let other = partner.map_or(&[][..], BlockEntity::slots);
                fill_level(own.iter().chain(other), own.len() + other.len())
            }
        };
        Some(value)
    }

    /// Notes what a comparator reads from an item frame hanging in this cell.
    pub fn show_frame(&mut self, pos: BlockPos, face: usize, value: Option<u8>) {
        let before = match value {
            Some(value) => self.frames.insert((pos, face), value),
            None => self.frames.remove(&(pos, face)),
        };
        if before != value {
            self.fresh.push(Update::Measure(pos));
        }
    }

    // ---- Doors, note blocks ---------------------------------------------------------

    /// The second half of a door
    pub fn other_half(&self, pos: BlockPos, state: u16) -> Option<BlockPos> {
        if self.part(state) != Part::Door {
            return None;
        }
        let other = step(pos, usize::from(self.data.prop(state, "half") == Some("lower")));
        self.same_block(self.block(other), state).then_some(other)
    }

    /// Doors, trapdoors and gates follow the signal, not its strength.
    fn swing(&mut self, pos: BlockPos, state: u16) {
        let other = self.other_half(pos, state);
        let on = self.powered(pos) || other.is_some_and(|other| self.powered(other));
        if on == self.flag(state, "powered") {
            return;
        }
        if on != self.flag(state, "open") {
            self.effects.push(Effect::Swing(pos, self.flagged(state, "open", on)));
        }
        for at in std::iter::once(pos).chain(other) {
            let state = self.block(at);
            self.set(at, self.flagged(self.flagged(state, "powered", on), "open", on));
        }
    }

    /// A note block sounds like what is below it or like the head on top of it.
    fn tune(&mut self, pos: BlockPos, state: u16) {
        let heads = ["zombie", "skeleton", "creeper", "dragon", "wither_skeleton", "piglin", "custom_head"];
        let voice = |at: BlockPos| &*self.data.block(self.block(at)).instrument;
        let (above, below) = (voice(step(pos, 1)), voice(step(pos, 0)));
        let instrument = match () {
            () if heads.contains(&above) => above,
            () if heads.contains(&below) => "harp",
            () => below,
        };
        let next = self.data.with(state, "instrument", instrument);
        if next != state {
            self.set(pos, next);
        }
    }

    // ---- Tripwire -----------------------------------------------------------------

    /// Checks the string between this hook and its counterpart. `state` is what the hook was, `gone` whether it
    /// is no longer there. `cut` replaces the string in one cell that is just disappearing.
    pub fn stretch(&mut self, pos: BlockPos, state: u16, gone: bool, cut: Option<(BlockPos, u16)>) {
        let way = self.facing(state);
        let (was_attached, was_powered) = (self.flag(state, "attached"), self.flag(state, "powered"));
        let (mut intact, mut pressed, mut length) = (!gone, false, 0);
        let mut strings = Vec::new();
        for far in 1..STRING {
            let at = pos.offset_by(way, far);
            let there = self.block(at);
            if self.part(there) == Part::Hook {
                if self.facing(there) == opposite(way) {
                    length = far;
                }
                break;
            }
            let there = cut.filter(|(cell, _)| *cell == at).map_or(there, |(_, state)| state);
            if self.part(there) == Part::Tripwire {
                let armed = !self.flag(there, "disarmed");
                pressed |= armed && self.flag(there, "powered");
                if cut.is_some_and(|(cell, _)| cell == at) {
                    // Look again once the string is really gone.
                    self.schedule(pos, 10, TickKind::Block);
                    intact &= armed;
                }
                strings.push(at);
            } else {
                intact = false;
            }
        }
        let attached = intact && length > 1;
        let powered = pressed && attached;
        let marked =
            |world: &Self, state: u16| world.flagged(world.flagged(state, "attached", attached), "powered", powered);
        if length > 0 {
            let far = pos.offset_by(way, length);
            let other = marked(self, self.block(far));
            self.place(far, other);
            self.poke_both(far, other);
        }
        let sound = match () {
            () if powered && !was_powered => Some(("block.tripwire.click_on", 0.6)),
            () if !powered && was_powered => Some(("block.tripwire.click_off", 0.5)),
            () if attached && !was_attached => Some(("block.tripwire.attach", 0.7)),
            () if !attached && was_attached => Some(("block.tripwire.detach", 1.2)),
            () => None,
        };
        if let Some((name, pitch)) = sound {
            self.effects.push(Effect::Sound(pos, name, 0.4, pitch));
        }
        if !gone && self.part_at(pos) == Part::Hook {
            let own = marked(self, self.block(pos));
            self.place(pos, own);
        }
        if was_attached != attached {
            for at in strings.into_iter().take(length.max(0) as usize) {
                let there = self.block(at);
                if self.part(there) == Part::Tripwire {
                    self.set(at, self.flagged(there, "attached", attached));
                }
            }
        }
    }

    /// Lets the hooks at both ends of a string know about a change.
    pub fn tell_hooks(&mut self, pos: BlockPos, state: u16) {
        for way in [3, 4] {
            for far in 1..STRING {
                let at = pos.offset_by(way, far);
                let there = self.block(at);
                if self.part(there) == Part::Hook {
                    if self.facing(there) == opposite(way) {
                        self.stretch(at, there, false, Some((pos, state)));
                    }
                    break;
                }
                if self.part(there) != Part::Tripwire {
                    break;
                }
            }
        }
    }

    // ---- Shelves ------------------------------------------------------------------

    /// Powered shelves joined with this one, from left to right as seen by whoever stands before them
    pub fn shelves(&self, pos: BlockPos) -> Vec<BlockPos> {
        let state = self.block(pos);
        if self.part(state) != Part::Shelf || !self.flag(state, "powered") {
            return Vec::new();
        }
        let left = clockwise(self.facing(state));
        let chain = |pos: BlockPos| self.data.prop(self.block(pos), "side_chain").unwrap_or("unconnected");
        let mut first = pos;
        while matches!(chain(first), "center" | "right") && self.pairs(state, step(first, left)) {
            first = step(first, left);
        }
        let mut all = vec![first];
        while matches!(chain(all[all.len() - 1]), "center" | "left") && all.len() < CHAIN {
            let next = step(all[all.len() - 1], opposite(left));
            if !self.pairs(state, next) {
                break;
            }
            all.push(next);
        }
        all
    }

    /// Can the shelf in this state join the one at `other`?
    fn pairs(&self, state: u16, other: BlockPos) -> bool {
        let there = self.block(other);
        self.part(there) == Part::Shelf && self.flag(there, "powered") && self.facing(there) == self.facing(state)
    }

    /// Marks these shelves as one row.
    fn chain(&mut self, row: &[BlockPos]) {
        for (i, pos) in row.iter().enumerate() {
            let place = match i {
                _ if row.len() == 1 => "unconnected",
                0 => "left",
                _ if i + 1 == row.len() => "right",
                _ => "center",
            };
            self.set(*pos, self.data.with(self.block(*pos), "side_chain", place));
        }
    }

    /// Switches a shelf on, it joins up to two neighbors then, or off.
    fn power_shelf(&mut self, pos: BlockPos, state: u16, on: bool) {
        let left = clockwise(self.facing(state));
        if !on {
            let row = self.shelves(pos);
            let next = self.data.with(self.flagged(state, "powered", false), "side_chain", "unconnected");
            self.set(pos, next);
            self.effects.push(Effect::Sound(pos, "block.shelf.deactivate", 1.0, 1.0));
            row.split(|at| *at == pos).for_each(|part| self.chain(part));
            return;
        }
        self.set(pos, self.flagged(state, "powered", true));
        self.effects.push(Effect::Sound(pos, "block.shelf.activate", 1.0, 1.0));
        let mut row = vec![pos];
        let before = self.shelves(step(pos, left));
        if self.pairs(state, step(pos, left)) && before.len() < CHAIN {
            row.splice(0..0, before);
        }
        let after = self.shelves(step(pos, opposite(left)));
        if self.pairs(state, step(pos, opposite(left))) && row.len() + after.len() <= CHAIN {
            row.extend(after);
        }
        self.chain(&row);
    }

    /// A shelf in a row disappeared.
    fn unchain(&mut self, pos: BlockPos, old: u16) {
        let left = clockwise(self.facing(old));
        let place = self.data.prop(old, "side_chain").unwrap_or("unconnected");
        for (joined, way) in [("right", left), ("left", opposite(left))] {
            if place != "center" && place != joined {
                continue;
            }
            let mut row = Vec::new();
            let mut at = step(pos, way);
            while row.len() < CHAIN && self.pairs(old, at) {
                row.push(at);
                let further = self.data.prop(self.block(at), "side_chain");
                if further != Some("center") {
                    break;
                }
                at = step(at, way);
            }
            if way == left {
                row.reverse();
            }
            self.chain(&row);
        }
    }

    // ---- Rails --------------------------------------------------------------------

    /// Does a powered rail of the same kind further along the track have a signal?
    fn rail_power(&self, pos: BlockPos, state: u16, forward: bool, depth: u32) -> bool {
        if depth >= RAIL_REACH {
            return false;
        }
        let shape = self.data.prop(state, "shape").unwrap_or("north_south");
        let along_x = shape.contains("east") || shape.contains("west");
        let (face, up) = match (along_x, forward) {
            (true, true) => (4, shape == "ascending_west"),
            (true, false) => (5, shape == "ascending_east"),
            (false, true) => (3, shape == "ascending_south"),
            (false, false) => (2, shape == "ascending_north"),
        };
        let next = step(pos, face);
        let next = if up { step(next, 1) } else { next };
        let passes = |at: BlockPos| {
            let there = self.block(at);
            let course = self.data.prop(there, "shape").unwrap_or_default();
            self.same_block(there, state)
                && (course.contains("east") || course.contains("west")) == along_x
                && self.flag(there, "powered")
                && (self.powered(at) || self.rail_power(at, there, forward, depth + 1))
        };
        passes(next) || !up && passes(step(next, 0))
    }
}

/// How full slots are, as comparators show it: 0 only if empty, 15 only if full.
pub fn fill_level<'a>(items: impl Iterator<Item = &'a rc_world::ItemStack>, slots: usize) -> u8 {
    let share: f32 = items.filter(|i| !i.is_empty()).map(|i| i.count as f32 / i.max_stack() as f32).sum();
    if share <= 0.0 || slots == 0 { 0 } else { (share / slots as f32 * 14.0) as u8 + 1 }
}

/// Saved form of a block state in block entities
pub fn state_nbt(data: &GameData, state: u16) -> Nbt {
    rc_world::storage::state_to_nbt(data, state)
}
