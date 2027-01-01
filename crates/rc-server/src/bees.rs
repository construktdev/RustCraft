//! Bees and their hives: nectar, honey, stings and smoke.

use rc_data::data;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::chunk::{BlockEntity, ChunkPos, Hive, Lodger};
use rc_world::{Dim, ItemStack};

use crate::blocks::{face_of, step};
use crate::entity::{Entity, Kind};
use crate::mobs::{Mob, block_at, distance};
use crate::motion::Aabb;
use crate::packets::{self, Meta, sound};
use crate::server::Server;
use crate::species;
use crate::world::{Pid, World};

const FULL: u8 = 5;
/// Ticks a bee stays in the hive, with nectar and without
const VISIT: [i32; 2] = [2400, 600];
/// Ticks between two looks into the hives
const ROUND: i32 = 20;
/// Ticks above a flower until the bee has enough
const PRAISE: i32 = 400;
/// It gives up on a flower after this long.
const PATIENCE: i32 = 600;
/// Without nectar for this long, it goes home tired.
const WEARY: i32 = 3600;
/// Pause after leaving the hive and after losing a flower
const PAUSE: i32 = 400;
const PLANTS: i32 = 10;
/// Distances to flowers and hives a bee knows of
const SCENT: i32 = 5;
const HOMING: i32 = 20;
/// Ticks a bee lives at most after its sting
const FAREWELL: i32 = 1200;
/// Bees leaving in alarm go for players this close.
const ALARM: f64 = 4.0;

/// State of a bee. Everyone else never uses it.
#[derive(Clone, Debug, Default)]
pub struct Forager {
    pub nectar: bool,
    pub stung: bool,
    pub home: Option<BlockPos>,
    pub flower: Option<BlockPos>,
    /// Ticks since the sting
    fading: i32,
    /// Ticks until it may enter a hive again
    pub barred: i32,
    /// Ticks since it last had nectar
    hungry: i32,
    /// Plants fertilized with the current nectar
    plants: i32,
    /// Ticks at the current flower, and how many of them were of use
    visit: i32,
    praised: i32,
    /// Ticks until it looks around for a flower or a hive again
    search: [i32; 2],
    /// Something is in the way, it flies around it for this long.
    detour: i32,
    /// Tick of the world until which it is visibly angry
    pub fury: i64,
}

fn place(tag: &Compound, key: &str) -> Option<BlockPos> {
    let Some(Nbt::IntArray(at)) = tag.get(key) else { return None };
    let [x, y, z] = at.as_slice().try_into().ok()?;
    Some(BlockPos::new(x, y, z))
}

fn center(pos: BlockPos) -> [f64; 3] {
    [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5)
}

impl Forager {
    pub fn store(&self, tag: &mut Compound) {
        tag.put("HasNectar", self.nectar).put("HasStung", self.stung);
        tag.put("CannotEnterHiveTicks", self.barred).put("TicksSincePollination", self.hungry);
        tag.put("CropsGrownSincePollination", self.plants);
        for (key, at) in [("hive_pos", self.home), ("flower_pos", self.flower)] {
            if let Some(at) = at {
                tag.put(key, Nbt::IntArray(vec![at.x, at.y, at.z]));
            }
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        let int = |key: &str| tag.int(key).unwrap_or(0).clamp(0, 1 << 20) as i32;
        (self.nectar, self.stung) = (int("HasNectar") != 0, int("HasStung") != 0);
        self.barred = int("CannotEnterHiveTicks");
        self.hungry = int("TicksSincePollination");
        self.plants = int("CropsGrownSincePollination");
        (self.home, self.flower) = (place(tag, "hive_pos"), place(tag, "flower_pos"));
    }
}

impl Mob {
    pub fn bee_fields(&self, mut meta: Meta) -> Meta {
        if self.species.name != "bee" {
            return meta;
        }
        let place = |name: &str, form: i32| data().field(name).filter(|(_, f)| *f == form).map(|(index, _)| index);
        if let Some(index) = place("Bee.DATA_FLAGS_ID", 0) {
            meta = meta.byte(index, u8::from(self.forager.stung) << 2 | u8::from(self.forager.nectar) << 3);
        }
        if let Some(index) = place("Bee.DATA_ANGER_END_TIME", 2) {
            meta = meta.raw(index, 2, self.forager.fury.clamp(0, i64::from(i32::MAX)) as i32);
        }
        meta
    }
}

impl World {
    /// Does the smoke of a campfire rise up to this cell?
    pub fn smoky(&self, pos: BlockPos) -> bool {
        let lit = |at: BlockPos| {
            let state = self.block(at);
            self.data.block(state).short_name().ends_with("campfire") && self.data.prop(state, "lit") == Some("true")
        };
        for depth in 1..=5 {
            let at = pos.offset(0, -depth, 0);
            if lit(at) {
                return true;
            }
            // What stands in the middle holds the smoke back, only right behind it is there still some.
            let blocks = |b: &[f32; 6]| b[0] < 0.625 && b[3] > 0.375 && b[2] < 0.625 && b[5] > 0.375;
            if self.data.collision(self.block(at)).iter().any(blocks) {
                return lit(at.offset(0, -1, 0));
            }
        }
        false
    }

    /// Is there still room in this hive?
    fn hive_open(&self, pos: BlockPos) -> bool {
        matches!(self.entity(pos), Some(BlockEntity::Hive(hive)) if hive.bees.len() < Hive::ROOM)
    }

    fn ablaze(&self, pos: BlockPos) -> bool {
        let fire = self.data.block_of[usize::from(self.data.known.fire)];
        (0..27).any(|i| self.block_id_at(pos.offset(i % 3 - 1, i / 9 - 1, i / 3 % 3 - 1)) == fire)
    }

    fn honey(&self, pos: BlockPos) -> Option<(u16, u8)> {
        let state = self.block(pos);
        Some((state, self.data.prop(state, "honey_level")?.parse().ok()?))
    }
}

impl Server {
    // ---- Hives -----------------------------------------------------------------------

    /// Bees stay at home at night and in the rain.
    fn curfew(&self) -> bool {
        self.world.dim == Dim::Overworld && (self.pours() || !self.level.is_day())
    }

    /// Looks into the hives every second: who is rested flies out and leaves the honey behind.
    pub fn tick_hives(&mut self) {
        if !self.world.tick.is_multiple_of(ROUND as u64) || self.world.hives.is_empty() {
            return;
        }
        for pos in self.world.hives.iter().copied().collect::<Vec<_>>() {
            let chunk = ChunkPos::of(pos);
            if !self.world.is_simulated(chunk) {
                if !self.world.is_loaded(chunk) {
                    self.world.hives.remove(&pos);
                }
                continue;
            }
            match self.world.entity(pos) {
                Some(BlockEntity::Hive(hive)) if hive.bees.is_empty() => continue,
                Some(BlockEntity::Hive(_)) => {}
                _ => {
                    self.world.hives.remove(&pos);
                    continue;
                }
            }
            let Some(BlockEntity::Hive(hive)) = self.world.entity_mut(pos) else { continue };
            hive.bees.iter_mut().for_each(|lodger| lodger.ticks += ROUND);
            let rested = hive.bees.iter().any(|lodger| lodger.ticks > lodger.stay);
            if rested && !self.curfew() {
                self.let_out(pos, false);
            }
            if self.rng.below(10) == 0 {
                self.sound("block.beehive.work", sound::BLOCKS, center(pos), 1.0, 1.0);
            }
        }
    }

    /// Lets the bees out of a hive, all at once or only the rested ones. Without room in front of it they stay.
    fn let_out(&mut self, pos: BlockPos, all: bool) -> Vec<usize> {
        let state = self.world.block(pos);
        let ahead = step(pos, face_of(self.data.prop(state, "facing").unwrap_or("north")));
        if !self.data.collision(self.world.block(ahead)).is_empty() {
            return Vec::new();
        }
        let Some(BlockEntity::Hive(hive)) = self.world.entity_mut(pos) else { return Vec::new() };
        let flower = hive.flower;
        let (leaving, staying) = std::mem::take(&mut hive.bees).into_iter().partition(|l| all || l.ticks > l.stay);
        hive.bees = staying;
        let leaving: Vec<Lodger> = leaving;
        let mut out = Vec::new();
        for lodger in leaving {
            let nectar = lodger.bee.int("HasNectar").unwrap_or(0) != 0;
            let Some(index) = self.fly_out(pos, state, &lodger) else { continue };
            if nectar
                && let Some((state, honey)) = self.world.honey(pos)
                && honey < FULL
            {
                let more = if self.rng.below(100) == 0 { 2 } else { 1 };
                self.world.place(pos, self.world.numbered(state, "honey_level", (honey + more).min(FULL)));
            }
            let told = flower.filter(|_| self.rng.below(10) > 0).map(|[x, y, z]| BlockPos::new(x, y, z));
            if let Some(Kind::Mob(bee)) = self.entities.get_mut(index).map(|e| &mut e.kind) {
                if nectar {
                    (bee.forager.nectar, bee.forager.plants, bee.forager.hungry) = (false, 0, 0);
                }
                bee.forager.flower = bee.forager.flower.or(told);
            }
            out.push(index);
        }
        out
    }

    /// Puts a bee in front of its hive.
    fn fly_out(&mut self, pos: BlockPos, state: u16, lodger: &Lodger) -> Option<usize> {
        let species = species::by_name(lodger.bee.string("id").unwrap_or("bee"))?;
        let mut bee = Mob::restore(species, &lodger.bee, &mut self.rng);
        let slept = lodger.ticks;
        // Time passed for it in there as well.
        bee.growth = if bee.growth < 0 { (bee.growth + slept).min(0) } else { (bee.growth - slept).max(0) };
        bee.love = (bee.love - slept).max(0);
        (bee.forager.home, bee.forager.barred) = (Some(pos), PAUSE);
        let facing = face_of(self.data.prop(state, "facing").unwrap_or("north"));
        let (width, height) = bee.dimensions();
        let ahead = step(BlockPos::new(0, 0, 0), facing);
        let away = 0.55 + width / 2.0;
        let [x, y, z] = center(pos);
        let at = [x + f64::from(ahead.x) * away, y - height / 2.0, z + f64::from(ahead.z) * away];
        let yaw = [0.0, 0.0, 180.0, 0.0, 90.0, 270.0][facing];
        bee.head = yaw;
        self.sound("block.beehive.exit", sound::BLOCKS, center(pos), 1.0, 1.0);
        self.release_mob(bee, at, [0.0; 3], yaw)
    }

    /// The hive is gone, its bees are outside all of a sudden.
    pub fn swarm(&mut self, pos: BlockPos, state: u16, bees: &[Lodger]) {
        for lodger in bees {
            if let Some(index) = self.fly_out(pos, state, lodger)
                && let Some(Kind::Mob(bee)) = self.entities.get_mut(index).map(|e| &mut e.kind)
            {
                bee.forager.home = None;
            }
        }
    }

    /// Someone broke into a hive: everyone comes out and goes for the culprit, unless smoke calms them.
    pub fn raid_hive(&mut self, pid: Pid, pos: BlockPos) {
        let calm = self.world.smoky(pos);
        let culprit = &self.players[pid];
        let (id, near) = (culprit.entity, distance(culprit.pos, center(pos)) <= ALARM);
        let mortal = culprit.mode.mortal();
        let mut angry = self.let_out(pos, true);
        if calm || !near || !mortal {
            angry.clear();
        }
        if !calm && mortal {
            let [x, y, z] = [pos.x, pos.y, pos.z].map(f64::from);
            let area = Aabb { min: [x - 8.0, y - 6.0, z - 8.0], max: [x + 9.0, y + 7.0, z + 9.0] };
            angry.extend(self.mobs_near(area));
        }
        for index in angry {
            let anger = 400 + self.rng.below(381) as i32;
            if let Some(Kind::Mob(bee)) = self.entities.get_mut(index).map(|e| &mut e.kind)
                && bee.species.name == "bee"
                && bee.target.is_none()
                && !bee.forager.stung
            {
                (bee.target, bee.anger, bee.dirty) = (Some(id), anger, true);
            }
        }
    }

    /// In creative mode a hive drops only if something is in it, together with all of that.
    pub fn keep_hive(&mut self, pos: BlockPos, state: u16) {
        let honey = self.world.honey(pos).is_some_and(|(_, honey)| honey > 0);
        let Some(BlockEntity::Hive(hive)) = self.world.entity_mut(pos) else { return };
        let hive = std::mem::take(&mut **hive);
        if honey || !hive.bees.is_empty() {
            let mut item = ItemStack::new(self.data.block(state).item, 1);
            self.world.stock(&mut item, state, &hive);
            self.drop_at(pos, item);
        }
    }

    /// Shears or a bottle at a hive. `false` if they get nothing.
    pub fn harvest_hive(&mut self, pid: Pid, pos: BlockPos) -> bool {
        let Some((state, FULL)) = self.world.honey(pos) else { return false };
        let item = self.data.item(self.players[pid].hand(false).id).short_name();
        if !matches!(item, "shears" | "glass_bottle") {
            return false;
        }
        if !self.may_edit(pid, pos) {
            return true;
        }
        if item == "shears" {
            self.sound("block.beehive.shear", sound::BLOCKS, center(pos), 1.0, 1.0);
            self.drop_at(pos, ItemStack::new(self.data.item_id("honeycomb").unwrap_or(0), 3));
            self.wear_hand(pid, false, 1);
        } else {
            self.sound("item.bottle.fill", sound::BLOCKS, center(pos), 1.0, 1.0);
            let honey = ItemStack::new(self.data.item_id("honey_bottle").unwrap_or(0), 1);
            self.exchange(pid, false, honey);
        }
        if !self.world.smoky(pos) {
            self.raid_hive(pid, pos);
        }
        self.world.place(pos, self.world.numbered(state, "honey_level", 0));
        true
    }

    /// A dispenser empties a hive. The bees take it calmly.
    pub fn drain_hive(&mut self, pos: BlockPos) -> bool {
        let Some((state, FULL)) = self.world.honey(pos) else { return false };
        if !self.curfew() {
            self.let_out(pos, true);
        }
        self.world.place(pos, self.world.numbered(state, "honey_level", 0));
        true
    }

    // ---- Bees ------------------------------------------------------------------------

    /// What time does to a bee: nectar trickles onto plants, a sting costs its life.
    pub fn buzz(&mut self, entity: &mut Entity, mob: &mut Mob) {
        let forager = &mut mob.forager;
        forager.barred = (forager.barred - 1).max(0);
        forager.search = forager.search.map(|left| (left - 1).max(0));
        forager.detour = (forager.detour - 1).max(0);
        forager.hungry = if forager.nectar { 0 } else { forager.hungry + 1 };
        if forager.stung {
            (mob.target, mob.anger) = (None, 0);
            forager.fading += 1;
            let left = (FAREWELL - forager.fading).clamp(1, FAREWELL) as u32;
            if forager.fading % 5 == 0 && self.rng.below(left) == 0 {
                self.wound(entity, mob, "generic", f32::MAX, None);
                return;
            }
        }
        let forager = &mut mob.forager;
        if mob.target.is_none() {
            mob.dirty |= std::mem::take(&mut forager.fury) != 0;
        } else if forager.fury <= self.level.age {
            forager.fury = self.level.age + i64::from(mob.anger.max(40));
            mob.dirty = true;
        }
        if mob.forager.nectar && mob.forager.plants < PLANTS && mob.forager.home.is_some() && self.rng.below(30) == 0 {
            self.pollinate(entity, mob);
        }
    }

    /// Lets a plant below the bee grow by one stage.
    fn pollinate(&mut self, entity: &Entity, mob: &mut Mob) {
        let data = self.data;
        let below = block_at(entity.pos);
        for pos in [below.offset(0, -1, 0), below.offset(0, -2, 0)] {
            let state = self.world.block(pos);
            if !self.tables.nectar.contains(data.block_of[usize::from(state)]) {
                continue;
            }
            let next = match data.prop(state, "age").and_then(|age| age.parse::<i32>().ok()) {
                Some(age) if !data.block(state).has("berries") => data.with(state, "age", &(age + 1).to_string()),
                _ => data.with(state, "berries", "true"),
            };
            if next != state {
                self.world.place(pos, next);
                self.tracker.emit(ChunkPos::of(pos), &packets::level_event(2011, pos, 15));
                mob.forager.plants += 1;
            }
        }
    }

    /// The daily work of a bee: to the flower, back into the hive. `None` if it has nothing to do right now, and
    /// `false` if it disappears into the hive.
    pub fn forage(&mut self, entity: &mut Entity, mob: &mut Mob) -> Option<bool> {
        if mob.forager.detour > 0 {
            return Some(true);
        }
        let homesick = mob.forager.nectar || mob.forager.hungry > WEARY || self.curfew();
        if homesick && !mob.forager.stung && mob.forager.barred == 0 {
            mob.forager.visit = 0;
            return self.head_home(entity, mob);
        }
        if mob.forager.nectar || self.curfew() {
            return None;
        }
        self.visit_flower(entity, mob).then_some(true)
    }

    fn head_home(&mut self, entity: &mut Entity, mob: &mut Mob) -> Option<bool> {
        if let Some(home) = mob.forager.home
            && self.world.is_loaded(ChunkPos::of(home))
            && (!self.world.hive_open(home) || distance(center(home), entity.pos) > 48.0)
        {
            mob.forager.home = None;
        }
        if mob.forager.home.is_none() && mob.forager.search[1] == 0 {
            mob.forager.search[1] = 200;
            let here = entity.pos;
            let away = |pos: &BlockPos| distance(center(*pos), here);
            let known = self.world.hives.iter().copied();
            let open = known.filter(|pos| away(pos) <= f64::from(HOMING) && self.world.hive_open(*pos));
            mob.forager.home = open.min_by(|a, b| away(a).total_cmp(&away(b)));
        }
        let home = mob.forager.home?;
        if distance(center(home), entity.pos) < 2.0 {
            if self.world.ablaze(home) {
                return None;
            }
            return Some(!self.move_in(entity, mob, home));
        }
        self.hum_along(entity, mob, center(home));
        Some(true)
    }

    /// Flies there, and around whatever is in the way.
    fn hum_along(&mut self, entity: &Entity, mob: &mut Mob, to: [f64; 3]) {
        if mob.blocked && self.rng.below(10) == 0 {
            mob.forager.detour = 20 + self.rng.below(20) as i32;
            let around = self.stroll_goal(entity.pos, 4, None);
            self.go(entity, mob, around, mob.species.stroll);
            return;
        }
        self.go(entity, mob, to, mob.species.stroll);
    }

    /// The bee slips into the hive. `false` if there is no room.
    fn move_in(&mut self, entity: &Entity, mob: &mut Mob, home: BlockPos) -> bool {
        if !self.world.hive_open(home) {
            mob.forager.home = None;
            return false;
        }
        self.unleash(entity, &mut mob.rope, true);
        let bee = mob.store(Compound::new().with("id", "minecraft:bee"));
        let stay = VISIT[usize::from(!mob.forager.nectar)];
        let Some(BlockEntity::Hive(hive)) = self.world.entity_mut(home) else { return false };
        hive.bees.push(Lodger { bee, ticks: 0, stay });
        if let Some(flower) = mob.forager.flower
            && (hive.flower.is_none() || self.rng.below(2) == 0)
        {
            hive.flower = Some([flower.x, flower.y, flower.z]);
        }
        self.sound("block.beehive.enter", sound::BLOCKS, center(home), 1.0, 1.0);
        true
    }

    fn blooms(&self, pos: BlockPos) -> bool {
        let state = self.world.block(pos);
        self.tables.blossoms.contains(self.data.block_of[usize::from(state)])
            && !self.world.waterlogged(state)
            && !(self.data.block(state).short_name() == "sunflower" && self.data.prop(state, "half") == Some("lower"))
    }

    /// Hovers over a flower until it has collected enough. `false` if there is none.
    fn visit_flower(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if mob.forager.visit == 0 {
            if mob.forager.search[0] > 0 {
                return false;
            }
            mob.forager.search[0] = 20 + self.rng.below(40) as i32;
            let here = block_at(entity.pos);
            let away = |pos: &BlockPos| (pos.x - here.x).pow(2) + (pos.y - here.y).pow(2) + (pos.z - here.z).pow(2);
            let known = mob.forager.flower.filter(|pos| away(pos) <= HOMING * HOMING * 2 && self.blooms(*pos));
            let near = (-SCENT..=SCENT).flat_map(|y| {
                let cells = (-SCENT..=SCENT).flat_map(|x| (-SCENT..=SCENT).map(move |z| (x, z)));
                cells.map(move |(x, z)| here.offset(x, y, z))
            });
            let near = near.filter(|pos| away(pos) <= SCENT * SCENT && self.blooms(*pos)).min_by_key(away);
            mob.forager.flower = near.or(known);
        }
        let Some(flower) = mob.forager.flower.filter(|pos| self.blooms(*pos)) else {
            mob.forager.flower = None;
            (mob.forager.visit, mob.forager.praised) = (0, 0);
            return false;
        };
        mob.forager.visit += 1;
        let [x, y, z] = center(flower);
        let above = [x, y + 0.1, z];
        if distance(above, entity.pos) > 1.1 {
            self.hum_along(entity, mob, above);
        } else {
            mob.forager.praised += 1;
            mob.gaze = Some((center(flower), 5));
            if mob.resting() || self.rng.below(25) == 0 {
                let mut sway = || (self.rng.f64() * 2.0 - 1.0) / 3.0;
                mob.goal = Some([x + sway(), y + 0.1, z + sway()]);
            }
            if mob.forager.praised % 60 == 0 {
                self.mob_sound("entity.bee.pollinate", mob, entity.pos);
            }
        }
        if mob.forager.praised > PRAISE {
            (mob.forager.nectar, mob.dirty) = (true, true);
        }
        if mob.forager.nectar || mob.forager.visit > PATIENCE {
            (mob.forager.visit, mob.forager.praised, mob.forager.search[0]) = (0, 0, 200);
        }
        true
    }
}
