//! Flaechige Bloecke, die ueber Oberflaechen kriechen: Leuchtflechte und Sculk.

use rc_data::{BlockSet, state_flags};
use rc_protocol::BlockPos;
use serde_json::Value;

use super::cells::block_box;
use super::feature::{Feature, Library};
use super::predicate::block_set;
use super::random::Random;
use super::region::Region;
use super::shape::{ALL, DOWN, EAST, FACES, NORTH, SOUTH, UP, WEST, axis, opposite};
use super::values::{field, flag, float_or, int, text};

type Result<T> = std::result::Result<T, String>;

/// Wie sich eine Flaeche zur naechsten ausbreitet.
#[derive(Clone, Copy)]
enum Way {
    /// Andere Seite desselben Blocks
    Corner,
    /// Gleiche Seite des Nachbarn
    Straight,
    /// Um die Kante herum
    Around,
}

const WAYS: [Way; 3] = [Way::Corner, Way::Straight, Way::Around];

/// Ein flaechiger Block und die Regeln seiner Ausbreitung.
#[derive(Clone, Copy)]
struct Creeper {
    state: u16,
    /// Sculk-Adern verdraengen mehr als Flechten und wachsen auch aus fremden Bloecken.
    vein: bool,
}

impl Creeper {
    /// Zustand, der `old` um die Seite `face` ergaenzt.
    fn placed(self, region: &Region<'_>, old: u16, p: BlockPos, face: usize) -> Option<u16> {
        let (tables, data) = (region.tables, region.tables.data);
        let own = tables.is(old, self.state);
        if own && tables.has_face(old, face) || !region.attaches(p, face) {
            return None;
        }
        let base = match (own, tables.is_water_source(old)) {
            (true, _) => old,
            (false, true) => data.with(self.state, "waterlogged", "true"),
            (false, false) => self.state,
        };
        Some(data.with(base, FACES[face], "true"))
    }

    fn replaces(self, region: &Region<'_>, from: BlockPos, to: BlockPos, face: usize, old: u16) -> bool {
        let (tables, blocks) = (region.tables, &region.tables.blocks);
        let source = tables.is_water_source(old);
        let usual = tables.data.is_air(old) || tables.is(old, self.state) || source && tables.is(old, blocks.water);
        if !self.vein {
            return usual;
        }
        let against = region.get(to.step(face));
        if [blocks.sculk, blocks.sculk_catalyst, blocks.moving_piston].iter().any(|s| tables.is(against, *s)) {
            return false;
        }
        let distance = (from.x - to.x).abs() + (from.y - to.y).abs() + (from.z - to.z).abs();
        if distance == 2 && region.is_sturdy(from.step(opposite(face)), face) {
            return false;
        }
        let dry = tables.data.fluid[usize::from(old)] == 0;
        (dry || source)
            && !tables.fire.contains(tables.block(old))
            && (tables.data.has(old, state_flags::REPLACEABLE) || usual)
    }

    /// Breitet eine Flaeche von `face` in Richtung `towards` aus.
    fn spread(
        self,
        region: &mut Region<'_>,
        state: u16,
        p: BlockPos,
        [face, towards]: [usize; 2],
        ways: &[Way],
    ) -> bool {
        let tables = region.tables;
        let foreign = self.vein && !tables.is(state, self.state);
        if axis(face) == axis(towards) || !foreign && (!tables.has_face(state, face) || tables.has_face(state, towards))
        {
            return false;
        }
        for way in ways {
            let (to, side) = match way {
                Way::Corner => (p, towards),
                Way::Straight => (p.step(towards), face),
                Way::Around => (p.step(towards).step(face), opposite(towards)),
            };
            let old = region.get(to);
            if self.replaces(region, p, to, side, old)
                && let Some(new) = self.placed(region, old, to, side)
            {
                region.mark(to);
                region.set(to, new);
                return true;
            }
        }
        false
    }

    /// Breitet alle Flaechen in alle Richtungen aus.
    fn spread_all(self, region: &mut Region<'_>, state: u16, p: BlockPos, ways: &[Way]) -> bool {
        let foreign = self.vein && !region.tables.is(state, self.state);
        let mut any = false;
        for face in ALL.into_iter().filter(|face| foreign || region.tables.has_face(state, *face)) {
            for towards in ALL {
                any |= self.spread(region, state, p, [face, towards], ways);
            }
        }
        any
    }
}

fn shuffled(random: &mut Random) -> [usize; 6] {
    let mut faces = ALL;
    random.shuffle(&mut faces);
    faces
}

pub struct Growth {
    creeper: Creeper,
    /// Seiten, an denen gesucht wird
    faces: Vec<usize>,
    chance: f32,
    grounds: BlockSet,
}

impl Growth {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let name = text(json, "block")?;
        let state = library.data.parse_state(name).ok_or_else(|| format!("Unbekannter Block {name}"))?;
        let mut faces = Vec::new();
        if flag(json, "can_place_on_ceiling") {
            faces.push(UP);
        }
        if flag(json, "can_place_on_floor") {
            faces.push(DOWN);
        }
        if flag(json, "can_place_on_wall") {
            faces.extend([NORTH, EAST, SOUTH, WEST]);
        }
        Ok(Self {
            creeper: Creeper { state, vein: library.tables.is(state, library.tables.blocks.sculk_vein) },
            faces,
            chance: float_or(json, "chance_of_spreading", 0.5),
            grounds: block_set(library.data, field(json, "can_be_placed_on")?)?,
        })
    }

    fn cling(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos, faces: &[usize]) -> bool {
        let old = region.get(p);
        let fits = |face: &&usize| self.grounds.contains(region.tables.block(region.get(p.step(**face))));
        let Some(face) = faces.iter().find(fits).copied() else { return false };
        let Some(state) = self.creeper.placed(region, old, p, face) else { return false };
        region.set(p, state);
        region.mark(p);
        if random.f32() < self.chance {
            for towards in shuffled(random) {
                if self.creeper.spread(region, state, p, [face, towards], &WAYS) {
                    break;
                }
            }
        }
        true
    }
}

impl Feature for Growth {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        if !region.is_empty_or_water(p) {
            return false;
        }
        let mut faces = self.faces.clone();
        random.shuffle(&mut faces);
        if self.cling(region, random, p, &faces) {
            return true;
        }
        for search in faces {
            let mut others: Vec<usize> = self.faces.iter().copied().filter(|face| *face != opposite(search)).collect();
            random.shuffle(&mut others);
            // Das Spiel prueft hier trotz seiner Suchweite immer nur den direkten Nachbarn.
            let near = p.step(search);
            let open = region.is_empty_or_water(near) || region.tables.is(region.get(near), self.creeper.state);
            if open && self.cling(region, random, near, &others) {
                return true;
            }
        }
        false
    }
}

/// Ein Funke, der Boden in Sculk verwandelt, solange seine Ladung reicht.
struct Spark {
    p: BlockPos,
    charge: i32,
    pause: i32,
    decay: i32,
    /// Flaechen des Blocks, auf dem er zuletzt war
    faces: Option<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ground {
    Sculk,
    Vein,
    Other,
}

pub struct SculkPatch {
    vein: Creeper,
    charges: i32,
    amount: i32,
    attempts: i32,
    growth_rounds: i32,
    spread_rounds: i32,
    replaceable: BlockSet,
    /// Woran eine Ader weiterwachsen kann
    substrate: BlockSet,
    inhibitors: BlockSet,
    neighbours: Vec<BlockPos>,
}

impl SculkPatch {
    pub fn parse(library: &mut Library<'_>, json: &Value) -> Result<Self> {
        let around = block_box(BlockPos::new(-1, -1, -1), BlockPos::new(1, 1, 1));
        Ok(Self {
            vein: Creeper { state: library.tables.blocks.sculk_vein, vein: true },
            charges: int(json, "charge_count")?,
            amount: int(json, "amount_per_charge")?,
            attempts: int(json, "spread_attempts")?,
            growth_rounds: int(json, "growth_rounds")?,
            spread_rounds: int(json, "spread_rounds")?,
            replaceable: library.data.block_set("sculk_replaceable_world_gen"),
            substrate: library.data.block_set("sculk_replaceable"),
            inhibitors: library.data.block_set("sculk_growth_inhibitors"),
            neighbours: around.filter(|p| (p.x == 0 || p.y == 0 || p.z == 0) && (p.x, p.y, p.z) != (0, 0, 0)).collect(),
        })
    }

    fn ground(region: &Region<'_>, state: u16) -> Ground {
        let blocks = &region.tables.blocks;
        if region.tables.is(state, blocks.sculk) {
            Ground::Sculk
        } else if region.tables.is(state, blocks.sculk_vein) {
            Ground::Vein
        } else {
            Ground::Other
        }
    }

    /// Laesst Adern wachsen, bevor der Funke weiterzieht.
    fn creep(&self, region: &mut Region<'_>, spark: &Spark, state: u16, ground: Ground) -> bool {
        match (ground, spark.faces) {
            (Ground::Other, None) => self.vein.spread_all(region, state, spark.p, &[Way::Corner]),
            (Ground::Other, Some(faces)) if faces != 0 => {
                let (data, tables) = (region.tables.data, region.tables);
                if !data.is_air(state) && !tables.is_water_source(state) {
                    return false;
                }
                let held = ALL.into_iter().filter(|face| faces >> face & 1 != 0 && region.attaches(spark.p, *face));
                let vein = held.fold(self.vein.state, |vein, face| data.with(vein, FACES[face], "true"));
                if vein == self.vein.state {
                    return false;
                }
                let wet = data.fluid[usize::from(state)] != 0;
                region.set(spark.p, if wet { data.with(vein, "waterlogged", "true") } else { vein });
                true
            }
            _ => self.vein.spread_all(region, state, spark.p, &WAYS),
        }
    }

    /// Verbraucht Ladung und liefert, was uebrig bleibt.
    fn burn(
        &self,
        region: &mut Region<'_>,
        random: &mut Random,
        spark: &Spark,
        ground: Ground,
        origin: BlockPos,
        veins: bool,
    ) -> i32 {
        let charge = spark.charge;
        match ground {
            Ground::Other => {
                if spark.decay > 0 {
                    charge
                } else {
                    0
                }
            }
            Ground::Vein => {
                if veins && self.convert(region, random, spark.p) {
                    charge - 1
                } else if random.below(5) == 0 {
                    (charge as f32 * 0.5).floor() as i32
                } else {
                    charge
                }
            }
            Ground::Sculk => {
                if charge == 0 || random.below(5) != 0 {
                    return charge;
                }
                let [dx, dy, dz] = [spark.p.x - origin.x, spark.p.y - origin.y, spark.p.z - origin.z].map(f64::from);
                let distance = dx * dx + dy * dy + dz * dz;
                let close = distance < 1.0;
                if !close && self.may_grow(region, spark.p) {
                    if random.below(50) < charge {
                        self.sprout(region, random, spark.p.step(UP));
                    }
                    return (charge - 50).max(0);
                }
                if random.below(10) != 0 {
                    return charge;
                }
                let outer = (distance.sqrt() as f32 - 1.0).powi(2);
                let factor = (outer / 529.0).min(1.0);
                charge - if close { 1 } else { ((charge as f32 * factor * 0.5) as i32).max(1) }
            }
        }
    }

    fn may_grow(&self, region: &Region<'_>, p: BlockPos) -> bool {
        let above = region.get(p.step(UP));
        let free = region.tables.data.is_air(above)
            || region.tables.is(above, region.tables.blocks.water) && region.tables.is_water_source(above);
        let inhibits = |p: &BlockPos| self.inhibitors.contains(region.tables.block(region.get(*p)));
        free && block_box(p.offset(-4, 0, -4), p.offset(4, 2, 4)).filter(inhibits).nth(2).is_none()
    }

    /// Setzt einen Sensor oder selten einen Kreischer.
    fn sprout(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) {
        let (data, blocks) = (region.tables.data, region.tables.blocks);
        let state = match random.below(11) {
            0 => data.with(blocks.sculk_shrieker, "can_summon", "true"),
            _ => blocks.sculk_sensor,
        };
        let wet = data.fluid[usize::from(region.get(p))] != 0;
        region.set(p, if wet { data.with(state, "waterlogged", "true") } else { state });
    }

    /// Verwandelt einen Block, an dem die Ader haengt, in Sculk.
    fn convert(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let state = region.get(p);
        for face in shuffled(random) {
            let held = p.step(face);
            if !region.tables.has_face(state, face) || !self.replaceable.contains(region.tables.block(region.get(held)))
            {
                continue;
            }
            let sculk = region.tables.blocks.sculk;
            region.set(held, sculk);
            self.vein.spread_all(region, sculk, held, &WAYS);
            for side in ALL.into_iter().filter(|side| *side != opposite(face)) {
                let near = held.step(side);
                let vein = region.get(near);
                if region.tables.is(vein, region.tables.blocks.sculk_vein) {
                    self.discharge(region, vein, near);
                }
            }
            return true;
        }
        false
    }

    /// Entfernt Flaechen, hinter denen inzwischen Sculk liegt.
    fn discharge(&self, region: &mut Region<'_>, vein: u16, p: BlockPos) {
        let (data, blocks) = (region.tables.data, region.tables.blocks);
        let mut state = vein;
        for face in ALL {
            if region.tables.has_face(state, face) && region.tables.is(region.get(p.step(face)), blocks.sculk) {
                state = data.with(state, FACES[face], "false");
            }
        }
        if region.tables.faces(state) == 0 {
            state = if data.fluid[usize::from(region.get(p))] == 0 { blocks.air } else { blocks.water };
        }
        region.set(p, state);
    }

    fn target(&self, region: &Region<'_>, random: &mut Random, p: BlockPos, origin: BlockPos) -> Option<BlockPos> {
        let mut around = self.neighbours.clone();
        random.shuffle(&mut around);
        let mut target = None;
        for by in around {
            let to = p.offset(by.x, by.y, by.z);
            let state = region.get(to);
            if (origin.x - to.x).pow(2) + (origin.z - to.z).pow(2) > 144
                || Self::ground(region, state) == Ground::Other
                || !Self::passes(region, p, by)
            {
                continue;
            }
            target = Some(to);
            let feeds = |face: &usize| {
                region.tables.has_face(state, *face)
                    && self.substrate.contains(region.tables.block(region.get(to.step(*face))))
            };
            if region.tables.is(state, self.vein.state) && ALL.iter().any(feeds) {
                break;
            }
        }
        target
    }

    /// Ist der Weg in eine schraege Richtung auf wenigstens einer Seite frei?
    fn passes(region: &Region<'_>, p: BlockPos, by: BlockPos) -> bool {
        if by.x.abs() + by.y.abs() + by.z.abs() == 1 {
            return true;
        }
        let x = if by.x < 0 { WEST } else { EAST };
        let y = if by.y < 0 { DOWN } else { UP };
        let z = if by.z < 0 { NORTH } else { SOUTH };
        let sides = match (by.x, by.y) {
            (0, _) => [y, z],
            (_, 0) => [x, z],
            _ => [x, y],
        };
        sides.iter().any(|face| !region.is_sturdy(p.step(*face), opposite(*face)))
    }

    fn update(&self, region: &mut Region<'_>, random: &mut Random, spark: &mut Spark, origin: BlockPos, veins: bool) {
        if spark.pause > 0 {
            spark.pause -= 1;
            return;
        }
        let mut state = region.get(spark.p);
        let mut ground = Self::ground(region, state);
        if veins && self.creep(region, spark, state, ground) && ground != Ground::Sculk {
            state = region.get(spark.p);
            ground = Self::ground(region, state);
        }
        spark.charge = self.burn(region, random, spark, ground, origin, veins);
        let target = if spark.charge > 0 { self.target(region, random, spark.p, origin) } else { None };
        if ground == Ground::Vein {
            self.discharge(region, state, spark.p);
        }
        let Some(target) = target else {
            spark.charge = 0;
            return;
        };
        spark.p = target;
        state = region.get(target);
        if Self::ground(region, state) != Ground::Other {
            spark.faces = Some(if region.tables.is(state, self.vein.state) { region.tables.faces(state) } else { 0 });
        }
        spark.decay = if ground == Ground::Other { (spark.decay - 1).max(0) } else { 1 };
        spark.pause = 1;
    }
}

impl Feature for SculkPatch {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let state = region.get(p);
        let tables = region.tables;
        let open = tables.data.is_air(state) || tables.is(state, tables.blocks.water) && tables.is_water_source(state);
        let firm = |face: &usize| region.has(p.step(*face), state_flags::FULL_COLLISION);
        if Self::ground(region, state) == Ground::Other && !(open && ALL.iter().any(firm)) {
            return false;
        }
        for round in 0..self.spread_rounds + self.growth_rounds {
            let mut sparks = Vec::new();
            for _ in 0..self.charges {
                let mut left = self.amount;
                while left > 0 {
                    if sparks.len() < 32 {
                        sparks.push(Spark { p, charge: left.min(1000), pause: 0, decay: 1, faces: None });
                    }
                    left -= 1000;
                }
            }
            for _ in 0..self.attempts {
                for spark in &mut sparks {
                    self.update(region, random, spark, p, round < self.spread_rounds);
                }
                sparks.retain(|spark| spark.charge > 0);
            }
        }
        true
    }
}
