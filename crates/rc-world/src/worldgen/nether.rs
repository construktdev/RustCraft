//! Features that only grow in the Nether: fungi, glowstone, basalt columns and lava pools.

use rc_data::BlockSet;
use rc_protocol::BlockPos;
use serde_json::Value;

use super::block_state;
use super::cells::block_box;
use super::feature::{Feature, Library};
use super::placement::Placed;
use super::predicate::{Provider, Test, block_set};
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, DOWN, UP, face_of, opposite};
use super::values::{Ints, field, float_or, int, text};
use std::sync::Arc;

type Result<T> = std::result::Result<T, String>;

const fn far(a: BlockPos, b: BlockPos) -> i32 {
    (a.x - b.x).abs() + (a.y - b.y).abs() + (a.z - b.z).abs()
}

/// Positions of a cuboid around `p`, sorted by their distance along the axes and no farther away
/// than its longest side.
fn by_distance(p: BlockPos, [rx, ry, rz]: [i32; 3]) -> impl Iterator<Item = BlockPos> {
    (0..=rx.max(ry).max(rz)).flat_map(move |depth| {
        let wide = rx.min(depth);
        (-wide..=wide).flat_map(move |x| {
            let tall = ry.min(depth - x.abs());
            (-tall..=tall).flat_map(move |y| {
                let z = depth - x.abs() - y.abs();
                let there = (z <= rz).then(|| p.offset(x, y, z));
                there.into_iter().chain((z != 0 && z <= rz).then(|| p.offset(x, y, -z)))
            })
        })
    })
}

/// Shallow pools of lava with a rim.
pub struct Delta {
    contents: u16,
    rim: u16,
    size: Ints,
    rim_size: Ints,
    /// Remains of fortresses are left alone.
    kept: BlockSet,
}

impl Delta {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let kept = [
            "bedrock",
            "nether_bricks",
            "nether_brick_fence",
            "nether_brick_stairs",
            "nether_wart",
            "chest",
            "spawner",
        ];
        Ok(Self {
            contents: block_state(library.data, field(json, "contents")?)?,
            rim: block_state(library.data, field(json, "rim")?)?,
            size: Ints::parse(field(json, "size")?)?,
            rim_size: Ints::parse(field(json, "rim_size")?)?,
            kept: block_set(library.data, &Value::from(kept.to_vec()))?,
        })
    }

    /// Open towards the top and closed on all other sides
    fn fits(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let state = region.get(p);
        !region.tables.is(state, self.contents)
            && !self.kept.contains(region.tables.block(state))
            && ALL.iter().all(|face| region.is_air(p.step(*face)) == (*face == UP))
    }
}

impl Feature for Delta {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let rimmed = random.f64() < 0.9;
        let mut side = || if rimmed { self.rim_size.get(random) } else { 0 };
        let (rim_x, rim_z) = (side(), side());
        let rimmed = rim_x != 0 && rim_z != 0;
        let (rx, rz) = (self.size.get(random), self.size.get(random));
        let mut any = false;
        for near in by_distance(p, [rx, 0, rz]) {
            if self.fits(region, near) {
                if rimmed {
                    any = true;
                    region.set(near, self.rim);
                }
                let inner = near.offset(rim_x, 0, rim_z);
                if self.fits(region, inner) {
                    any = true;
                    region.set(inner, self.contents);
                }
            }
        }
        any
    }
}

/// Rounded lump of another rock.
pub struct Lump {
    from: u16,
    to: u16,
    radius: Ints,
}

impl Lump {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            from: block_state(library.data, field(json, "target")?)?,
            to: block_state(library.data, field(json, "state")?)?,
            radius: Ints::parse(field(json, "radius")?)?,
        })
    }
}

impl Feature for Lump {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos) -> bool {
        let dim = region.dim();
        p.y = p.y.clamp(dim.min_y() + 1, dim.max_y() - 1);
        while p.y > dim.min_y() + 1 && !region.tables.is(region.get(p), self.from) {
            p.y -= 1;
        }
        if p.y <= dim.min_y() + 1 {
            return false;
        }
        let radius = [0; 3].map(|_: i32| self.radius.get(random));
        let mut any = false;
        for near in by_distance(p, radius) {
            if region.tables.is(region.get(near), self.from) {
                region.set(near, self.to);
                any = true;
            }
        }
        any
    }
}

/// Grows from the origin wherever exactly one neighbor is already there, such as glowstone.
pub struct Cluster {
    block: Provider,
    neighbors: BlockSet,
    replaceable: Test,
    attempts: Ints,
    wide: Ints,
    tall: Ints,
}

impl Cluster {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            block: library.provider(json, "block")?,
            neighbors: block_set(library.data, field(json, "accepted_neighbors")?)?,
            replaceable: Test::parse(library.data, field(json, "can_replace")?)?,
            attempts: Ints::parse(field(json, "attempts")?)?,
            wide: Ints::parse(field(json, "xz_offset")?)?,
            tall: Ints::parse(field(json, "y_offset")?)?,
        })
    }
}

impl Feature for Cluster {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, origin: BlockPos) -> bool {
        let state = self.block.state(region, random, origin);
        region.set(origin, state);
        for _ in 0..self.attempts.get(random) {
            let (x, y, z) = (self.wide.get(random), self.tall.get(random), self.wide.get(random));
            let p = origin.offset(x, y, z);
            if !self.replaceable.holds(region, p) {
                continue;
            }
            let near = ALL.iter().filter(|face| {
                let state = region.get(p.step(**face));
                self.neighbors.contains(region.tables.block(state))
            });
            if near.take(2).count() == 1 {
                let state = self.block.state(region, random, p);
                region.set(p, state);
            }
        }
        true
    }
}

/// Column of single blocks up to the next obstacle, optionally with something at its end.
pub struct Post {
    block: Provider,
    replaceable: Test,
    face: usize,
    chance: f32,
    cap: Option<Arc<Placed>>,
}

impl Post {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            block: library.provider(json, "block")?,
            replaceable: Test::parse(library.data, field(json, "can_replace")?)?,
            face: face_of(text(json, "direction")?).ok_or("Unknown direction")?,
            chance: float_or(json, "chance_to_continue", 1.0),
            cap: json.get("cap_feature").map(|cap| library.placed(cap)).transpose()?,
        })
    }
}

impl Feature for Post {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, mut p: BlockPos) -> bool {
        while self.replaceable.holds(region, p) && random.f32() < self.chance && region.dim().holds(p.y) {
            let state = self.block.state(region, random, p);
            region.set(p, state);
            p = p.step(self.face);
        }
        if let Some(cap) = &self.cap {
            cap.place(region, random, p.step(opposite(self.face)));
        }
        true
    }
}

/// Square with gaps that sinks down to the ground.
pub struct Patchwork {
    block: Provider,
    size: Ints,
    through: Test,
    deepest: i32,
}

impl Patchwork {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        Ok(Self {
            block: library.provider(json, "block")?,
            size: Ints::parse(field(json, "size")?)?,
            through: Test::parse(library.data, field(json, "project_through")?)?,
            deepest: int(json, "max_projection_height")?,
        })
    }
}

impl Feature for Patchwork {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let size = self.size.get(random);
        let bound = size * size + 1;
        for (dx, dz) in (-size..=size).flat_map(|dx| (-size..=size).map(move |dz| (dx, dz))) {
            if random.below(bound) >= bound - dx.abs() * dz.abs() {
                continue;
            }
            let mut p = p.offset(dx, 0, dz);
            let mut left = self.deepest;
            while self.through.holds(region, p.step(DOWN)) {
                p = p.step(DOWN);
                left -= 1;
                if left <= 0 {
                    break;
                }
            }
            if let Some(state) = self.block.choice(region, random, p) {
                region.set(p, state);
            }
        }
        true
    }
}

/// Group of columns that become lower towards the edge.
pub struct Steps {
    block: Provider,
    replaceable: Test,
    through: Test,
    /// Blocks on which no column stands
    shunned: BlockSet,
    group: Ints,
    count: Ints,
    reach: Ints,
    height: Ints,
}

impl Steps {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let ints = |key: &str| Ints::parse(field(json, key)?);
        Ok(Self {
            block: library.provider(json, "block")?,
            replaceable: Test::parse(library.data, field(json, "can_replace")?)?,
            through: Test::parse(library.data, field(json, "continue_through")?)?,
            shunned: block_set(library.data, field(json, "cannot_place_on")?)?,
            group: ints("cluster_reach")?,
            count: ints("column_count")?,
            reach: ints("column_reach")?,
            height: ints("height")?,
        })
    }

    fn stands(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let below = region.get(p.step(DOWN));
        self.replaceable.holds(region, p)
            && !region.tables.data.is_air(below)
            && !self.shunned.contains(region.tables.block(below))
    }

    /// Foot of a column near `p`, at most `limit` blocks lower or higher.
    fn foot(&self, region: &Region<'_>, mut p: BlockPos, limit: i32) -> Option<BlockPos> {
        let dim = region.dim();
        let sinks = self.replaceable.holds(region, p);
        for _ in 0..limit {
            if sinks {
                if p.y <= dim.min_y() + 1 {
                    return None;
                }
                if self.stands(region, p) {
                    return Some(p);
                }
                p.y -= 1;
            } else {
                let state = region.get(p);
                if p.y >= dim.max_y() || self.shunned.contains(region.tables.block(state)) {
                    return None;
                }
                if region.tables.data.is_air(state) {
                    return Some(p);
                }
                p.y += 1;
            }
        }
        None
    }

    fn column(&self, region: &mut Region<'_>, random: &mut Random, origin: BlockPos, height: i32, reach: i32) -> bool {
        let mut any = false;
        for p in block_box(origin.offset(-reach, 0, -reach), origin.offset(reach, 0, reach)) {
            let step = far(p, origin);
            let Some(mut p) = self.foot(region, p, step) else { continue };
            for _ in 0..=height - step / 2 {
                if self.replaceable.holds(region, p) {
                    let state = self.block.state(region, random, p);
                    region.set(p, state);
                    any = true;
                } else if !self.through.holds(region, p) {
                    break;
                }
                p.y += 1;
            }
        }
        any
    }
}

impl Feature for Steps {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, origin: BlockPos) -> bool {
        if !self.stands(region, origin) {
            return false;
        }
        let height = self.height.get(random);
        let group = height.min(self.group.get(random));
        let mut any = false;
        for _ in 0..self.count.get(random) {
            let x = random.below(2 * group + 1) - group;
            random.below(1);
            let p = origin.offset(x, 0, random.below(2 * group + 1) - group);
            let height = height - far(p, origin);
            if height >= 0 {
                let reach = self.reach.get(random);
                any |= self.column(region, random, p, height, reach);
            }
        }
        any
    }
}

/// The trees of the Nether.
pub struct Fungus {
    ground: u16,
    stem: u16,
    hat: u16,
    decor: u16,
    replaceable: Test,
    planted: bool,
}

impl Fungus {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let state = |key: &str| block_state(library.data, field(json, key)?);
        Ok(Self {
            ground: state("valid_base_block")?,
            stem: state("stem_state")?,
            hat: state("hat_state")?,
            decor: state("decor_state")?,
            replaceable: Test::parse(library.data, field(json, "replaceable_blocks")?)?,
            planted: json["planted"].as_bool().unwrap_or(false),
        })
    }

    fn grow_stem(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, height: i32, thick: bool) {
        let reach = i32::from(thick);
        for (x, z) in (-reach..=reach).flat_map(|x| (-reach..=reach).map(move |z| (x, z))) {
            let corner = thick && x != 0 && z != 0;
            for y in 0..height {
                let p = p.offset(x, y, z);
                let gives = region.has(p, rc_data::state_flags::REPLACEABLE) || self.replaceable.holds(region, p);
                if gives && (!corner || random.f32() < 0.1) {
                    region.set(p, self.stem);
                }
            }
        }
    }

    fn grow_hat(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, height: i32, thick: bool) {
        let vines = region.tables.is(self.hat, region.tables.blocks.nether_wart_block);
        let tall = (random.below(1 + height / 3) + 5).min(height);
        let start = height - tall;
        for y in start..=height {
            let mut reach = if y < height - random.below(3) { 2 } else { 1 };
            if tall > 8 && y < start + 4 {
                reach = 3;
            }
            reach += i32::from(thick);
            for (x, z) in (-reach..=reach).flat_map(|x| (-reach..=reach).map(move |z| (x, z))) {
                let (edge_x, edge_z) = (x.abs() == reach, z.abs() == reach);
                let inside = !edge_x && !edge_z && y != height;
                let p = p.offset(x, y, z);
                if !region.has(p, rc_data::state_flags::REPLACEABLE) {
                    continue;
                }
                if y < start + 3 {
                    if !inside {
                        self.hang(region, random, p, vines);
                    }
                } else {
                    let [decor, hat, vine] = match (inside, edge_x && edge_z) {
                        (true, _) => [0.1, 0.2, 0.1],
                        (_, true) => [0.01, 0.7, 0.083],
                        _ => [5.0e-4, 0.98, 0.07],
                    };
                    if random.f32() < decor {
                        region.set(p, self.decor);
                    } else if random.f32() < hat {
                        region.set(p, self.hat);
                        if random.f32() < if vines { vine } else { 0.0 } {
                            weep(region, random, p);
                        }
                    }
                }
            }
        }
    }

    /// The lower edge of the hat frays.
    fn hang(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, vines: bool) {
        if region.tables.is(region.get(p.step(DOWN)), self.hat) {
            region.set(p, self.hat);
        } else if f64::from(random.f32()) < 0.15 {
            region.set(p, self.hat);
            if vines && random.below(11) == 0 {
                weep(region, random, p);
            }
        }
    }
}

/// Weeping vines below a block.
fn weep(region: &mut Region<'_>, random: &mut Random, p: BlockPos) {
    let mut p = p.step(DOWN);
    if !region.is_air(p) {
        return;
    }
    let mut length = random.between(1, 5);
    if random.below(7) == 0 {
        length *= 2;
    }
    let blocks = region.tables.blocks;
    for i in 0..=length {
        if region.is_air(p) {
            if i == length || !region.is_air(p.step(DOWN)) {
                let age = random.between(23, 25).to_string();
                let tip = region.tables.data.with(blocks.weeping_vines, "age", &age);
                region.set(p, tip);
                break;
            }
            region.set(p, blocks.weeping_vines_plant);
        }
        p = p.step(DOWN);
    }
}

impl Feature for Fungus {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !region.tables.is(region.get(p.step(DOWN)), self.ground) {
            return false;
        }
        let mut height = random.between(4, 13);
        if random.below(12) == 0 {
            height *= 2;
        }
        let dim = region.dim();
        if !self.planted && p.y + height + 1 >= dim.roof() - dim.min_y() {
            return false;
        }
        let thick = !self.planted && random.f32() < 0.06;
        region.set(p, region.tables.blocks.air);
        self.grow_stem(region, random, p, height, thick);
        self.grow_hat(region, random, p, height, thick);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_sorted_by_distance() {
        let origin = BlockPos::new(1, 2, 3);
        let all: Vec<_> = by_distance(origin, [2, 0, 1]).collect();
        assert_eq!(all[0], origin);
        assert!(all.is_sorted_by_key(|p| far(*p, origin)));
        assert_eq!(
            all[1..5].iter().map(|p| (p.x - 1, p.z - 3)).collect::<Vec<_>>(),
            [(-1, 0), (0, 1), (0, -1), (1, 0)]
        );
        assert_eq!(all.len(), 1 + 4 + 6);
    }
}
