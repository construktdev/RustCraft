//! Rotating and mirroring positions and block states.

use rc_data::{GameData, Property};
use rc_protocol::{BlockPos, Compound, Nbt};

use super::shape::{FACES, HORIZONTAL, axis, clockwise, face_of, opposite};

/// Clockwise rotation by multiples of 90 degrees.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Turn(u8);

impl Turn {
    pub const NONE: Self = Self(0);
    pub const RIGHT: Self = Self(1);
    pub const HALF: Self = Self(2);
    pub const LEFT: Self = Self(3);
    pub const ALL: [Self; 4] = [Self::NONE, Self::RIGHT, Self::HALF, Self::LEFT];

    pub const fn quarters(self) -> usize {
        self.0 as usize
    }

    pub const fn then(self, other: Self) -> Self {
        Self((self.0 + other.0) % 4)
    }

    pub fn face(self, face: usize) -> usize {
        if axis(face) == 0 { face } else { (0..self.0).fold(face, |face, _| clockwise(face)) }
    }

    /// Extent after the rotation.
    pub const fn size(self, [x, y, z]: [i32; 3]) -> [i32; 3] {
        if self.0.is_multiple_of(2) { [x, y, z] } else { [z, y, x] }
    }

    /// Corner from which a rotated cuboid begins at `p` again.
    pub const fn anchor(self, p: BlockPos, [x, _, z]: [i32; 3]) -> BlockPos {
        let (dx, dz) = match self.0 {
            0 => (0, 0),
            1 => (z - 1, 0),
            2 => (x - 1, z - 1),
            _ => (0, x - 1),
        };
        BlockPos::new(p.x + dx, p.y, p.z + dz)
    }
}

/// Mirroring at a vertical plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Flip {
    #[default]
    None,
    /// Swaps north and south.
    Sides,
    /// Swaps east and west.
    Front,
}

impl Flip {
    pub fn face(self, face: usize) -> usize {
        match (self, axis(face)) {
            (Self::Sides, 1) | (Self::Front, 2) => opposite(face),
            _ => face,
        }
    }
}

impl Pose {
    /// Turns the gaze of a creature or a picture frame with the piece it belongs to.
    pub fn turned(&self, guest: &Compound, pos: [f64; 3]) -> Compound {
        let mut out = guest.clone();
        if let Some([yaw, pitch]) = guest.list("Rotation").map(|r| [0, 1].map(|i| r.get(i).and_then(Nbt::as_f64))) {
            let yaw = yaw.unwrap_or(0.0);
            let yaw = match self.flip {
                Flip::None => yaw,
                Flip::Sides => 180.0 - yaw,
                Flip::Front => -yaw,
            };
            let yaw = (yaw + 90.0 * self.turn.quarters() as f64).rem_euclid(360.0) as f32;
            out.put("Rotation", Nbt::List(vec![Nbt::Float(yaw), Nbt::Float(pitch.unwrap_or(0.0) as f32)]));
        }
        if let Some(face) = guest.int("Facing").and_then(|f| usize::try_from(f).ok()).filter(|f| *f < 6) {
            out.put("Facing", self.turn.face(self.flip.face(face)) as i8);
        }
        if guest.get("block_pos").is_some() {
            out.put("block_pos", Nbt::IntArray(pos.map(|v| v.floor() as i32).to_vec()));
        }
        out
    }
}

/// Orientation of a piece: first mirrored, then rotated around an axis.
#[derive(Clone, Copy, Debug)]
pub struct Pose {
    pub flip: Flip,
    pub turn: Turn,
    pub pivot: [i32; 2],
}

impl Default for Pose {
    fn default() -> Self {
        Self::from(Turn::NONE)
    }
}

impl From<Turn> for Pose {
    fn from(turn: Turn) -> Self {
        Self { flip: Flip::None, turn, pivot: [0, 0] }
    }
}

impl Pose {
    pub const fn apply(&self, p: BlockPos) -> BlockPos {
        let (x, z) = match self.flip {
            Flip::None => (p.x, p.z),
            Flip::Sides => (p.x, -p.z),
            Flip::Front => (-p.x, p.z),
        };
        let [px, pz] = self.pivot;
        match self.turn.0 {
            0 => BlockPos::new(x, p.y, z),
            1 => BlockPos::new(px + pz - z, p.y, pz - px + x),
            2 => BlockPos::new(2 * px - x, p.y, 2 * pz - z),
            _ => BlockPos::new(px - pz + z, p.y, px + pz - x),
        }
    }

    /// Like [`Self::apply`] for points within a block.
    pub fn apply_point(&self, [x, y, z]: [f64; 3]) -> [f64; 3] {
        let (x, z) = match self.flip {
            Flip::None => (x, z),
            Flip::Sides => (x, 1.0 - z),
            Flip::Front => (1.0 - x, z),
        };
        let [px, pz] = self.pivot.map(f64::from);
        match self.turn.0 {
            0 => [x, y, z],
            1 => [px + pz + 1.0 - z, y, pz - px + x],
            2 => [2.0 * px + 1.0 - x, y, 2.0 * pz + 1.0 - z],
            _ => [px - pz + z, y, px + pz + 1.0 - x],
        }
    }
}

/// Rotated and mirrored versions of all block states.
pub struct Turns {
    /// Per state and quarter turn
    turned: Vec<[u16; 4]>,
    /// Per state for `Sides` and `Front`
    flipped: Vec<[u16; 2]>,
}

impl Turns {
    pub fn new(data: &GameData) -> Self {
        let states = 0..data.block_of.len() as u16;
        Self {
            turned: states.clone().map(|state| Turn::ALL.map(|turn| turned(data, state, turn))).collect(),
            flipped: states.map(|state| [Flip::Sides, Flip::Front].map(|flip| flipped(data, state, flip))).collect(),
        }
    }

    #[inline]
    pub fn turned(&self, state: u16, turn: Turn) -> u16 {
        self.turned[usize::from(state)][turn.quarters()]
    }

    #[inline]
    pub fn flipped(&self, state: u16, flip: Flip) -> u16 {
        match flip {
            Flip::None => state,
            Flip::Sides => self.flipped[usize::from(state)][0],
            Flip::Front => self.flipped[usize::from(state)][1],
        }
    }
}

/// If all side specifications of the block have received other sides, what becomes of the state?
fn mapped(data: &GameData, state: u16, face: impl Fn(usize) -> usize) -> u16 {
    let block = data.block(state);
    let mut out = state;
    // The game leaves these two alone, although they have sides.
    if matches!(&*block.kind, "FireBlock" | "ChorusPlantBlock") {
        return out;
    }
    for prop in &block.props {
        let Some(value) = data.prop(state, &prop.name) else { continue };
        match &*prop.name {
            "facing" => {
                if let Some(old) = face_of(value) {
                    out = data.with(out, "facing", FACES[face(old)]);
                }
            }
            "north" | "east" | "south" | "west" => {
                if let Some(old) = face_of(&prop.name) {
                    out = data.with(out, FACES[face(old)], value);
                }
            }
            "axis" | "shape" | "orientation" => {
                if let Some(new) = renamed(prop, value, &face) {
                    out = data.with(out, &prop.name, new);
                }
            }
            _ => {}
        }
    }
    out
}

/// Translates compound names such as `ascending_north`, `south_east` or `down_west`.
fn renamed<'a>(prop: &'a Property, value: &str, face: &impl Fn(usize) -> usize) -> Option<&'a str> {
    let parts: Vec<&str> = match value {
        // An axis points in both directions.
        "x" | "z" => {
            let turned = face(if value == "x" { HORIZONTAL[1] } else { HORIZONTAL[0] });
            return Some(if axis(turned) == 2 { "x" } else { "z" });
        }
        _ => value.split('_').map(|part| face_of(part).map_or(part, |old| FACES[face(old)])).collect(),
    };
    let matches = |name: &&Box<str>| {
        let other: Vec<&str> = name.split('_').collect();
        // Rails name their two ends in a fixed order.
        other == parts || &*prop.name == "shape" && other.iter().rev().eq(parts.iter())
    };
    prop.values.iter().find(matches).map(|name| &**name)
}

fn turned(data: &GameData, state: u16, turn: Turn) -> u16 {
    let out = mapped(data, state, |face| turn.face(face));
    match data.prop(state, "rotation").and_then(|r| r.parse::<usize>().ok()) {
        Some(rotation) => data.with(out, "rotation", &((rotation + turn.quarters() * 4) % 16).to_string()),
        None => out,
    }
}

fn flipped(data: &GameData, state: u16, flip: Flip) -> u16 {
    let shape = data.prop(state, "shape").unwrap_or_default();
    let facing = data.prop(state, "facing").and_then(face_of);
    let turns = facing.is_some_and(|face| flip.face(face) != face);
    let out = mapped(data, state, |face| flip.face(face));
    match &*data.block(state).kind {
        // When mirroring, the corners of a stair also swap sides, though not all of them in the
        // game.
        "StairBlock" | "WeatheringCopperStairBlock" if turns => {
            let swapped = match (shape, flip) {
                ("inner_left", Flip::Sides) => "inner_right",
                ("inner_right", Flip::Sides) => "inner_left",
                ("outer_left", _) => "outer_right",
                ("outer_right", _) => "outer_left",
                _ => shape,
            };
            data.with(out, "shape", swapped)
        }
        "AnvilBlock" => state,
        "DoorBlock" | "WeatheringCopperDoorBlock" => {
            data.with(out, "hinge", if data.prop(state, "hinge") == Some("left") { "right" } else { "left" })
        }
        _ => match data.prop(state, "rotation").and_then(|r| r.parse::<usize>().ok()) {
            Some(rotation) => {
                let from = if flip == Flip::Sides { 24 } else { 16 };
                data.with(out, "rotation", &((from - rotation) % 16).to_string())
            }
            None => out,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::reference::{Reference, game_data};
    use super::*;

    #[test]
    fn four_quarters_lead_back() {
        let pose = |turn| Pose { flip: Flip::None, turn, pivot: [3, -2] };
        let p = BlockPos::new(7, 5, 11);
        assert_eq!((0..4).fold(p, |p, _| pose(Turn::RIGHT).apply(p)), p);
        assert_eq!(pose(Turn::LEFT).apply(pose(Turn::RIGHT).apply(p)), p);
        assert_eq!(pose(Turn::HALF).apply(p), pose(Turn::RIGHT).apply(pose(Turn::RIGHT).apply(p)));
    }

    /// Compares all states with the game.
    #[test]
    #[ignore = "needs reference values from the game"]
    fn reference_turns() {
        let reference = Reference::load("RUSTCRAFT_REFERENCE");
        let data = game_data();
        let turns = Turns::new(data);
        let (mut wrong, mut seen) = (0, Vec::new());
        let names = ["turn/NONE", "turn/CLOCKWISE_90", "turn/CLOCKWISE_180", "turn/COUNTERCLOCKWISE_90"];
        let flips = [(Flip::None, "flip/NONE"), (Flip::Sides, "flip/LEFT_RIGHT"), (Flip::Front, "flip/FRONT_BACK")];
        let mut check = |name: &str, own: &dyn Fn(u16) -> u16| {
            for (state, expected) in reference.ints(name).iter().enumerate() {
                let (state, expected) = (state as u16, *expected as u16);
                if own(state) != expected {
                    wrong += 1;
                    if !seen.contains(&(name.to_owned(), data.block(state).kind.clone())) {
                        seen.push((name.to_owned(), data.block(state).kind.clone()));
                        let [from, own, expected] = [state, own(state), expected].map(|s| data.describe(s));
                        println!("{name}: {from} -> {own} instead of {expected}");
                    }
                }
            }
        };
        for (turn, name) in Turn::ALL.into_iter().zip(names) {
            check(name, &|state| turns.turned(state, turn));
        }
        for (flip, name) in flips {
            check(name, &|state| turns.flipped(state, flip));
        }
        assert_eq!(wrong, 0);
    }
}
