//! Lookup tables that do not depend on the seed.

use rc_data::{BlockSet, GameData, state_flags};

use super::climate::Temperatures;
use super::proto::Opaque;
use super::shape::{FACES, Shapes};
use super::turn::Turns;
use crate::dim::Dim;

macro_rules! blocks {
    ($($name:ident),* $(,)?) => {
        /// Default states of the blocks that features and structures refer to by name.
        #[derive(Clone, Copy, Debug)]
        pub struct Blocks { $(pub $name: u16,)* }

        impl Blocks {
            fn new(data: &GameData) -> Result<Self, String> {
                let state = |name: &str| data.parse_state(name).ok_or_else(|| format!("The block {name} is missing"));
                Ok(Self { $($name: state(stringify!($name))?,)* })
            }
        }
    };
}

blocks! {
    air, cave_air, void_air, water, lava, stone, dirt, grass_block, podzol, mycelium, snow, snow_block, ice, packed_ice,
    blue_ice, bamboo, hopper, hay_block, big_dripleaf, big_dripleaf_stem, vine, pale_moss_carpet, pale_hanging_moss,
    sculk, sculk_vein, sculk_sensor, sculk_shrieker, sculk_catalyst, moving_piston, cobblestone, mossy_cobblestone,
    chest, spawner, magma_block, dripstone_block, pointed_dripstone, cocoa, bee_nest, creaking_heart, shelf_mushroom,
    dirt_path, tube_coral_block, sea_pickle, jigsaw, structure_void, bedrock, weeping_vines, weeping_vines_plant,
    nether_wart_block, end_stone, obsidian, chorus_plant, chorus_flower, end_gateway,
}

pub struct Tables {
    pub data: &'static GameData,
    /// The dimension this world generates
    pub dim: Dim,
    pub blocks: Blocks,
    pub(super) opaque: Opaque,
    pub(super) temperatures: Temperatures,
    pub(super) shapes: Shapes,
    pub(super) vegetation_grounds: BlockSet,
    pub(super) base_stone: BlockSet,
    pub(super) fire: BlockSet,
    pub(super) logs: BlockSet,
    pub(super) leaves: BlockSet,
    /// Vegetation that gives way to a tree
    pub(super) tree_space: BlockSet,
    pub(super) turns: Turns,
    pub(super) ice: BlockSet,
    /// Blocks whose connections structures only have established at the end
    pub(super) rechecked: BlockSet,
    /// Vegetation that the pillars of structures pass through
    pub(super) overbuilt: BlockSet,
    /// Per state the distance of a leaf to the trunk, 0 for the trunk itself
    leaf_distances: Vec<u8>,
    /// Per state one bit for every side on which a lichen, vine or wire sits
    faces: Vec<u8>,
    /// Leaf and stem of the big dripleaf
    pub(super) dripleaf: [u16; 2],
}

impl Tables {
    pub fn new(data: &'static GameData, dim: Dim) -> Result<Self, String> {
        let blocks = Blocks::new(data)?;
        Ok(Self {
            data,
            dim,
            blocks,
            opaque: Opaque::new(data),
            temperatures: Temperatures::new(&data.worldgen)?,
            shapes: Shapes::new(data),
            vegetation_grounds: data.block_set("supports_vegetation"),
            base_stone: data.block_set("base_stone_overworld"),
            fire: data.block_set("fire"),
            logs: data.block_set("logs"),
            leaves: data.block_set("leaves"),
            tree_space: data.block_set("replaceable_by_trees"),
            turns: Turns::new(data),
            ice: data.block_set("ice"),
            rechecked: named(
                data,
                &[
                    "nether_brick_fence",
                    "torch",
                    "wall_torch",
                    "oak_fence",
                    "spruce_fence",
                    "dark_oak_fence",
                    "pale_oak_fence",
                    "acacia_fence",
                    "birch_fence",
                    "jungle_fence",
                    "ladder",
                    "iron_bars",
                ],
            ),
            overbuilt: named(data, &["glow_lichen", "seagrass", "tall_seagrass"]),
            leaf_distances: leaf_distances(data),
            faces: (0..data.block_of.len() as u16)
                .map(|state| (0..6).fold(0, |bits, i| bits | u8::from(data.prop(state, FACES[i]) == Some("true")) << i))
                .collect(),
            dripleaf: [blocks.big_dripleaf, blocks.big_dripleaf_stem].map(|state| data.block_of[usize::from(state)]),
        })
    }

    #[inline]
    pub fn block(&self, state: u16) -> u16 {
        self.data.block_of[usize::from(state)]
    }

    /// Is this the same block as `sample`, no matter with which properties?
    #[inline]
    pub fn is(&self, state: u16, sample: u16) -> bool {
        self.block(state) == self.block(sample)
    }

    /// Water or lava itself, not a waterlogged block.
    #[inline]
    pub fn is_liquid(&self, state: u16) -> bool {
        self.data.fluid[usize::from(state)] != 0
            && (self.is(state, self.blocks.water) || self.is(state, self.blocks.lava))
    }

    #[inline]
    pub fn is_water_source(&self, state: u16) -> bool {
        self.data.fluid[usize::from(state)] == 1 && self.data.has(state, state_flags::FLUID_SOURCE)
    }

    /// Sides on which a lichen or vine sits, one bit per side.
    #[inline]
    pub fn faces(&self, state: u16) -> u8 {
        self.faces[usize::from(state)]
    }

    #[inline]
    pub fn has_face(&self, state: u16, face: usize) -> bool {
        self.faces(state) >> face & 1 != 0
    }

    /// Distance to the nearest trunk if this is leaves or wood.
    #[inline]
    pub fn leaf_distance(&self, state: u16) -> Option<usize> {
        match self.leaf_distances[usize::from(state)] {
            u8::MAX => None,
            distance => Some(usize::from(distance)),
        }
    }

    /// Does the collision shape fill this face completely?
    pub fn full_face(&self, state: u16, face: usize) -> bool {
        if self.data.has(state, state_flags::FULL_COLLISION) {
            return true;
        }
        // Axis of the face in the boxes `[x0, y0, z0, x1, y1, z1]`
        let axis = [1, 2, 0][face / 2];
        let [u, v] = [[2, 0], [0, 1], [1, 2]][face / 2];
        let touches = |b: &&[f32; 6]| {
            if face & 1 == 0 { b[axis] <= 0.0 && b[axis + 3] > 0.0 } else { b[axis] < 1.0 && b[axis + 3] >= 1.0 }
        };
        let faces: Vec<[f32; 4]> =
            self.data.collision(state).iter().filter(touches).map(|b| [b[u], b[v], b[u + 3], b[v + 3]]).collect();
        covered(&faces, [0.0, 0.0, 1.0, 1.0])
    }

    /// Can lichen and vines attach to this face of the block?
    #[inline]
    pub fn attaches(&self, state: u16, face: usize) -> bool {
        self.data.is_sturdy(state, face) || self.full_face(state, face)
    }
}

fn named(data: &GameData, names: &[&str]) -> BlockSet {
    let mut set = BlockSet::default();
    names.iter().filter_map(|name| data.block_id(name)).for_each(|block| set.insert(block));
    set
}

fn leaf_distances(data: &GameData) -> Vec<u8> {
    let wood = data.block_set("prevents_nearby_leaf_decay");
    let distance = |state: u16| {
        if wood.contains(data.block_of[usize::from(state)]) {
            return 0;
        }
        let leaf = data.block(state).kind.contains("Leaves");
        let distance = data.prop(state, "distance").filter(|_| leaf);
        distance.and_then(|distance| distance.parse().ok()).unwrap_or(u8::MAX)
    };
    (0..data.block_of.len() as u16).map(distance).collect()
}

/// Do the rectangles `[u0, v0, u1, v1]` together cover the whole face?
pub fn covered(parts: &[[f32; 4]], area: [f32; 4]) -> bool {
    if parts.is_empty() {
        return false;
    }
    if parts.iter().any(|p| p[0] <= area[0] && p[1] <= area[1] && p[2] >= area[2] && p[3] >= area[3]) {
        return true;
    }
    let middles = |low: usize| {
        let edges = parts.iter().flat_map(|p| [p[low], p[low + 2]]).chain([area[low], area[low + 2]]);
        let mut edges: Vec<f32> = edges.filter(|e| (area[low]..=area[low + 2]).contains(e)).collect();
        edges.sort_by(f32::total_cmp);
        edges.windows(2).filter(|w| w[1] - w[0] > 1.0e-6).map(|w| f32::midpoint(w[0], w[1])).collect::<Vec<_>>()
    };
    let (us, vs) = (middles(0), middles(1));
    us.iter().all(|u| vs.iter().all(|v| parts.iter().any(|p| p[0] <= *u && *u <= p[2] && p[1] <= *v && *v <= p[3])))
}

#[cfg(test)]
mod tests {
    use super::covered;

    #[test]
    fn rectangles_cover_an_area_together() {
        let all = [0.0, 0.0, 1.0, 1.0];
        assert!(covered(&[all], all));
        assert!(covered(&[[0.0, 0.0, 0.5, 1.0], [0.5, 0.0, 1.0, 1.0]], all));
        assert!(!covered(&[[0.0, 0.0, 0.5, 1.0], [0.5, 0.0, 1.0, 0.9]], all));
        assert!(!covered(&[], all));
    }
}
