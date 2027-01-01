//! Moving things other than players: items, falling blocks, TNT and projectiles.

use rc_data::state_flags;
use rc_protocol::{BlockPos, Compound, Nbt, Uuid};
use rc_world::chunk::LOOSE;
use rc_world::{ChunkPos, ItemStack};
use rustc_hash::FxHashMap;

use crate::boss::Bolt;
use crate::dragon::PARTS;
use crate::missiles::{Missile, heading};
use crate::mobs::Mob;
use crate::motion::Aabb;
use crate::packets::{self, Buf, Meta, Spawn};
use crate::player::Relay;
use crate::portals::Passage;
use crate::props::Prop;
use crate::server::Server;
use crate::species;
use crate::stats::{Criterion, Deed};
use crate::tracker::{Body, Tracker};
use crate::vibrations::frequency;
use crate::world::Pid;

#[derive(Clone, Debug)]
pub enum Kind {
    Item {
        stack: ItemStack,
        /// Ticks until pickup
        delay: i32,
    },
    Falling {
        state: u16,
        start: BlockPos,
    },
    Tnt {
        fuse: i32,
        owner: Option<String>,
    },
    Missile(Box<Missile>),
    Mob(Box<Mob>),
    Prop(Box<Prop>),
}

#[derive(Clone, Debug)]
pub struct Entity {
    pub id: i32,
    pub uuid: Uuid,
    pub kind: Kind,
    pub pos: [f64; 3],
    pub velocity: [f64; 3],
    pub age: u32,
    /// View direction, only relevant for projectiles
    pub yaw: f32,
    pub pitch: f32,
    pub ground: bool,
    pub cell: ChunkPos,
    pub relay: Relay,
    /// Who sits on it, in the order of the seats
    pub riders: Vec<i32>,
    /// What it sits on itself
    pub vehicle: Option<i32>,
    /// Marks from `/tag`
    pub tags: Vec<String>,
    /// Way through a portal
    pub passage: Passage,
    /// Lies still and only needs checking occasionally.
    resting: bool,
}

#[derive(Default)]
pub struct Entities {
    slots: Vec<Option<Entity>>,
    free: Vec<usize>,
    /// Slot for each network ID
    ids: FxHashMap<i32, usize>,
}

impl Entities {
    fn insert(&mut self, entity: Entity) -> usize {
        let index = self.free.pop().unwrap_or(self.slots.len());
        if index == self.slots.len() {
            self.slots.push(None);
        }
        self.ids.insert(entity.id, index);
        self.slots[index] = Some(entity);
        index
    }

    pub fn by_id(&self, id: i32) -> Option<usize> {
        self.ids.get(&id).copied()
    }

    /// Takes an entity out briefly to work on it alongside the world. [`Self::put`] puts it back.
    pub fn take(&mut self, index: usize) -> Option<Entity> {
        self.slots.get_mut(index)?.take()
    }

    pub fn put(&mut self, index: usize, entity: Entity) {
        self.slots[index] = Some(entity);
    }

    pub fn get(&self, index: usize) -> Option<&Entity> {
        self.slots.get(index)?.as_ref()
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Entity> {
        self.slots.get_mut(index)?.as_mut()
    }

    pub fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (usize, &mut Entity)> {
        self.slots.iter_mut().enumerate().filter_map(|(i, e)| Some((i, e.as_mut()?)))
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, &Entity)> {
        self.slots.iter().enumerate().filter_map(|(i, e)| Some((i, e.as_ref()?)))
    }
}

impl Entity {
    pub fn size(&self) -> (f64, f64) {
        match self.kind {
            Kind::Missile(ref missile) if missile.arrow.is_some() => (0.5, 0.5),
            Kind::Missile(ref missile) if matches!(missile.bolt, Some(Bolt::Seeker(_))) => (0.3125, 0.3125),
            Kind::Item { .. } | Kind::Missile(_) => (0.25, 0.25),
            Kind::Falling { .. } | Kind::Tnt { .. } => (0.98, 0.98),
            Kind::Mob(ref mob) => mob.dimensions(),
            Kind::Prop(ref prop) => prop.size(),
        }
    }

    pub fn body(&self) -> Aabb {
        if let Kind::Prop(prop) = &self.kind {
            return prop.body(self.pos);
        }
        let (width, height) = self.size();
        Aabb::standing(self.pos, width, height)
    }

    /// Does it lie still, so that it only needs a look now and then?
    pub fn dozes(&self) -> bool {
        self.resting && !(self.age + self.id as u32).is_multiple_of(20)
    }

    pub fn set_resting(&mut self, resting: bool) {
        self.resting = resting;
    }

    pub fn metadata(&self) -> Buf {
        let meta = Meta::new(self.id);
        match &self.kind {
            Kind::Mob(mob) => return mob.metadata(self.id),
            Kind::Prop(prop) => return prop.metadata(self.id),
            Kind::Item { stack, .. } => meta.item(8, stack),
            Kind::Falling { start, .. } => meta.position(8, *start),
            Kind::Tnt { fuse, .. } => meta.varint(8, *fuse),
            Kind::Missile(missile) => match &missile.arrow {
                None => match missile.bolt {
                    None | Some(Bolt::Eye { .. }) => meta.item(8, &missile.item),
                    Some(Bolt::Skull { charged }) => meta.boolean(8, charged),
                    Some(Bolt::Breath | Bolt::Gust | Bolt::Ember | Bolt::Fireball | Bolt::Seeker(_)) => meta,
                    Some(Bolt::Float(float)) => {
                        meta.varint(8, float.hooked.map_or(0, |id| id + 1)).boolean(9, float.nibble > 0)
                    }
                    Some(Bolt::Rocket { rider, aimed, .. }) => {
                        meta.item(8, &missile.item).raw(9, 19, rider.map_or(0, |id| id + 1)).boolean(10, aimed)
                    }
                },
                Some(arrow) => {
                    let fire = u8::from(arrow.fire && arrow.stuck.is_none());
                    let meta = meta.byte(0, fire).byte(8, u8::from(arrow.critical)).byte(9, arrow.pierce);
                    let meta = meta.boolean(10, arrow.stuck.is_some());
                    match arrow.trident {
                        Some(trident) => {
                            meta.byte(11, trident.loyalty).boolean(12, !missile.item.enchantments().is_empty())
                        }
                        // Tipped arrows shimmer in the color of their potion.
                        None => match missile.item.potion() {
                            Some(potion) => meta.varint(11, crate::missiles::blend(&potion)),
                            None => meta,
                        },
                    }
                }
            },
        }
        .finish()
    }

    /// What commands can find out. In contrast to the file form this is never missing.
    pub fn describe(&self) -> Compound {
        let mut tag = match self.to_nbt() {
            Some(Nbt::Compound(tag)) => tag,
            _ => match &self.kind {
                Kind::Mob(mob) => mob.store(self.basics()),
                Kind::Missile(missile) => self.basics().with("Item", missile.item.to_nbt()),
                _ => self.basics(),
            },
        };
        for key in ["id", "Riding"] {
            tag.take(key);
        }
        tag.with("OnGround", self.ground)
    }

    /// What every entity has
    fn basics(&self) -> Compound {
        let doubles = |v: [f64; 3]| v.into_iter().map(Nbt::Double).collect::<Vec<_>>();
        Compound::new()
            .with("UUID", crate::tame::uuid_nbt(self.uuid))
            .with("Tags", crate::scores::tags_to_nbt(&self.tags))
            .with("Pos", doubles(self.pos))
            .with("Motion", doubles(self.velocity))
            .with("Rotation", vec![Nbt::Float(self.yaw), Nbt::Float(self.pitch)])
            .with("Riding", self.vehicle.is_some())
            .with("Age", self.age as i32)
            .with("PortalCooldown", self.passage.rest)
    }

    /// File form. Except for tridents, projectiles do not survive unloading.
    fn to_nbt(&self) -> Option<Nbt> {
        let tag = self.basics();
        let data = rc_data::data();
        let tag = match &self.kind {
            Kind::Item { stack, delay } => {
                tag.with("id", "minecraft:item").with("Item", stack.to_nbt()).with("PickupDelay", *delay)
            }
            Kind::Falling { state, .. } => {
                tag.with("id", "minecraft:falling_block").with("State", data.describe(*state).as_str())
            }
            Kind::Tnt { fuse, .. } => tag.with("id", "minecraft:tnt").with("fuse", *fuse),
            Kind::Mob(mob) if !mob.alive() => return None,
            Kind::Mob(mob) => mob.store(tag.with("id", format!("minecraft:{}", mob.species.name).as_str())),
            Kind::Prop(prop) => prop.store(tag, self.pos)?,
            // Nobody wants to lose their trident.
            Kind::Missile(missile) => {
                let arrow = missile.arrow.as_ref()?;
                let trident = arrow.trident?;
                tag.with("id", "minecraft:trident")
                    .with("item", missile.item.to_nbt())
                    .with("pickup", if arrow.keep { 1i8 } else { 2 })
                    .with("DealtDamage", trident.spent)
                    .with("Owner", crate::tame::uuid_nbt(trident.owner))
            }
        };
        Some(Nbt::Compound(tag))
    }
}

/// Entities of a chunk in file form.
pub fn loose(tracker: &Tracker, entities: &Entities, pos: ChunkPos) -> Vec<Nbt> {
    tracker.entities(pos).iter().filter_map(|i| entities.get(*i)?.to_nbt()).collect()
}

impl Server {
    /// Places an entity in the world. Nothing is created in chunks that are not loaded.
    pub fn spawn(&mut self, kind: Kind, pos: [f64; 3], velocity: [f64; 3]) -> Option<usize> {
        let yaw = if matches!(kind, Kind::Missile(_)) { heading(velocity).0 } else { 0.0 };
        self.spawn_turned(kind, pos, velocity, yaw)
    }

    pub fn spawn_turned(&mut self, kind: Kind, pos: [f64; 3], velocity: [f64; 3], yaw: f32) -> Option<usize> {
        let uuid = Uuid(u128::from(self.rng.next_u64()) << 64 | u128::from(self.rng.next_u64()));
        self.spawn_known(uuid, kind, pos, velocity, yaw)
    }

    /// Places an entity that already has an ID.
    fn spawn_known(&mut self, uuid: Uuid, kind: Kind, pos: [f64; 3], velocity: [f64; 3], yaw: f32) -> Option<usize> {
        let cell = ChunkPos::at(pos[0], pos[2]);
        if !self.world.is_loaded(cell) || pos.iter().any(|v| !v.is_finite()) {
            return None;
        }
        if matches!(kind, Kind::Item { .. }) {
            self.enforce_item_limit(cell);
        }
        let pitch = if matches!(kind, Kind::Missile(_)) { heading(velocity).1 } else { 0.0 };
        match &kind {
            Kind::Missile(missile)
                if self.players.by_entity(missile.owner).is_none_or(|p| !self.players[p].sneaking) =>
            {
                let player = self.players.by_entity(missile.owner).is_some();
                self.world.vibrate(pos, frequency::USE, player);
            }
            Kind::Tnt { owner, .. } => self.world.vibrate(pos, frequency::OPEN, owner.is_some()),
            _ => {}
        }
        let entity = Entity {
            id: self.next_entity_id(),
            uuid,
            kind,
            pos,
            velocity,
            age: 0,
            yaw,
            pitch,
            ground: false,
            cell,
            relay: Relay::new(pos, yaw, pitch, false),
            riders: Vec::new(),
            vehicle: None,
            tags: Vec::new(),
            passage: Passage::default(),
            resting: false,
        };
        let dragon = matches!(&entity.kind, Kind::Mob(mob) if mob.species.name == "ender_dragon");
        let id = entity.id;
        let index = self.entities.insert(entity);
        if dragon {
            // Clients number the parts of its body on their own and report hits on them.
            for _ in 0..PARTS {
                let part = self.next_entity_id();
                self.entities.ids.insert(part, index);
            }
        }
        debug_assert_eq!(self.entities.by_id(id), Some(index));
        self.tracker.add(cell, Body::Entity(index));
        for packet in self.appearance(Body::Entity(index)) {
            self.tracker.emit(cell, &packet);
        }
        self.world.touch(cell);
        Some(index)
    }

    /// Removes an entity for good.
    pub fn remove_entity(&mut self, index: usize) {
        // Writing out the ID would be wasted for the many who have neither scores nor a team.
        if !self.board.is_blank()
            && let Some(entity) = self.entities.get(index)
        {
            let holder = entity.uuid.to_string();
            self.board.reset(&holder, None);
            if let Some(note) = self.board.teams.leave(&holder) {
                self.board.tell(note);
            }
        }
        self.withdraw(index);
    }

    fn withdraw(&mut self, index: usize) {
        self.uproot(index);
    }

    /// Takes an entity out of the world.
    pub fn uproot(&mut self, index: usize) -> Option<Entity> {
        self.part(index);
        let entity = self.entities.slots.get_mut(index).and_then(Option::take)?;
        self.entities.free.push(index);
        if let Kind::Missile(missile) = &entity.kind
            && matches!(missile.bolt, Some(Bolt::Float(_)))
            && let Some(player) = self.players.by_entity(missile.owner).and_then(|pid| self.players.get_mut(pid))
        {
            player.hook = None;
        }
        if let Kind::Prop(prop) = &entity.kind
            && let Prop::Frame(frame) = &**prop
        {
            self.world.show_frame(crate::mobs::block_at(entity.pos), frame.face, None);
        }
        self.entities.ids.remove(&entity.id);
        if matches!(&entity.kind, Kind::Mob(mob) if mob.species.name == "ender_dragon") {
            (1..=PARTS).for_each(|part| _ = self.entities.ids.remove(&(entity.id + part)));
        }
        self.tracker.emit(entity.cell, &packets::remove_entities(&[entity.id]));
        self.tracker.remove(entity.cell, Body::Entity(index));
        self.world.touch(entity.cell);
        Some(entity)
    }

    /// Puts an entity from another dimension into this one. Marks, name and traits stay.
    pub fn replant(&mut self, mut old: Entity, pos: [f64; 3], yaw: f32) -> Option<usize> {
        if let Kind::Mob(mob) = &mut old.kind {
            (mob.head, mob.goal, mob.target) = (yaw, None, None);
            mob.path.clear();
        }
        let index = self.spawn_known(old.uuid, old.kind, pos, [0.0; 3], yaw)?;
        let entity = self.entities.get_mut(index)?;
        (entity.age, entity.tags, entity.pitch) = (old.age, old.tags, old.pitch);
        Some(index)
    }

    /// Too many loose items in a chunk: the oldest disappear.
    fn enforce_item_limit(&mut self, cell: ChunkPos) {
        let limit = self.config.settings.game.max_entity_items_per_chunk.max(1);
        if self.tracker.entities(cell).len() < limit {
            return;
        }
        let items = self.tracker.entities(cell).iter().filter_map(|i| Some((*i, self.entities.get(*i)?)));
        let oldest = items.filter(|(_, e)| matches!(e.kind, Kind::Item { .. })).max_by_key(|(_, e)| e.age);
        if let Some((index, _)) = oldest {
            self.remove_entity(index);
        }
    }

    /// Name of the entity type without a namespace
    pub fn kind_name(&self, entity: &Entity) -> &'static str {
        match &entity.kind {
            Kind::Item { .. } => "item",
            Kind::Falling { .. } => "falling_block",
            Kind::Tnt { .. } => "tnt",
            Kind::Missile(missile) => {
                self.data.registry_name("minecraft:entity_type", missile.kind).map_or("", rc_data::short)
            }
            Kind::Mob(mob) => rc_data::short(mob.species.name),
            Kind::Prop(prop) => prop.name(),
        }
    }

    /// Everything a new viewer needs to know about an entity.
    pub fn appearance(&self, body: Body) -> Vec<Buf> {
        match body {
            Body::Entity(index) => {
                let Some(entity) = self.entities.get(index) else { return Vec::new() };
                let (kind, data) = match entity.kind {
                    Kind::Item { .. } => (self.ids.item, 0),
                    Kind::Falling { state, .. } => (self.ids.falling_block, i32::from(state)),
                    Kind::Tnt { .. } => (self.ids.tnt, 0),
                    Kind::Missile(ref missile) => (missile.kind, missile.owner),
                    Kind::Mob(ref mob) => (mob.species.kind, 0),
                    Kind::Prop(ref prop) => {
                        let name = format!("minecraft:{}", prop.name());
                        (self.data.registry_id("minecraft:entity_type", &name).unwrap_or(0), prop.spawn_data())
                    }
                };
                let spawn = Spawn {
                    id: entity.id,
                    uuid: entity.uuid,
                    kind,
                    pos: entity.relay.position(),
                    velocity: entity.velocity,
                    yaw: entity.yaw,
                    pitch: entity.pitch,
                    head: if let Kind::Mob(mob) = &entity.kind { mob.head } else { entity.yaw },
                    data,
                };
                let mut out = vec![packets::add_entity(&spawn), entity.metadata()];
                match &entity.kind {
                    Kind::Mob(mob) => out.extend(mob.extras(entity.id)),
                    Kind::Prop(prop) => out.extend(prop.extras(entity.id)),
                    _ => {}
                }
                out.extend(self.seating(entity.id, &entity.riders, entity.vehicle));
                out
            }
            Body::Player(pid) => {
                let Some(player) = self.players.get(pid) else { return Vec::new() };
                let angle = |byte: u8| f32::from(byte) * 360.0 / 256.0;
                let spawn = Spawn {
                    id: player.entity,
                    uuid: player.profile.id,
                    kind: self.ids.player,
                    pos: player.relay.position(),
                    velocity: [0.0; 3],
                    yaw: angle(player.relay.yaw),
                    pitch: angle(player.relay.pitch),
                    head: angle(player.relay.head),
                    data: 0,
                };
                let mut out = vec![packets::add_entity(&spawn), player.metadata()];
                let worn: Vec<_> = (0u8..).zip(player.equipment()).filter(|(_, item)| !item.is_empty()).collect();
                if !worn.is_empty() {
                    out.push(packets::equipment(player.entity, &worn));
                }
                out.extend(self.seating(player.entity, &[], player.vehicle));
                out
            }
        }
    }

    /// Drops a stack out of a block with a little momentum.
    pub fn drop_at(&mut self, pos: BlockPos, stack: ItemStack) {
        if stack.is_empty() {
            return;
        }
        let spread = |rng: &mut rc_data::Rng, base: i32| f64::from(base) + 0.25 + rng.f64() * 0.5;
        let at = [
            spread(&mut self.rng, pos.x),
            f64::from(pos.y) + 0.25 + self.rng.f64() * 0.5,
            spread(&mut self.rng, pos.z),
        ];
        let velocity = [self.rng.f64() * 0.2 - 0.1, 0.2, self.rng.f64() * 0.2 - 0.1];
        self.spawn(Kind::Item { stack, delay: 10 }, at, velocity);
    }

    /// A player throws something in the view direction.
    pub fn throw(&mut self, pid: Pid, stack: ItemStack) {
        if stack.is_empty() {
            return;
        }
        let player = &self.players[pid];
        let [x, y, z] = player.eyes();
        let look = player.direction();
        let angle = self.rng.f64() * std::f64::consts::TAU;
        let sway = self.rng.f64() * 0.02;
        self.count(pid, Criterion::Deed(Deed::Dropped, stack.id), stack.count);
        self.count(pid, Criterion::Custom("drop"), 1);
        let velocity = [
            look[0] * 0.3 + angle.cos() * sway,
            look[1] * 0.3 + 0.1 + (self.rng.f64() - self.rng.f64()) * 0.1,
            look[2] * 0.3 + angle.sin() * sway,
        ];
        self.spawn(Kind::Item { stack, delay: 40 }, [x, y - 0.3, z], velocity);
    }

    pub fn tick_entities(&mut self) {
        for index in 0..self.entities.slots.len() {
            let Some(entity) = &mut self.entities.slots[index] else { continue };
            entity.age += 1;
            // Items lying around almost never need computing time.
            if entity.dozes() {
                if let Kind::Item { delay, .. } = &mut entity.kind {
                    *delay = (*delay - 1).max(0);
                }
                continue;
            }
            let cell = entity.cell;
            if !self.world.is_simulated(cell) {
                entity.age -= 1;
                continue;
            }
            let Some(mut entity) = self.entities.slots[index].take() else { continue };
            let keep = match entity.kind {
                Kind::Item { .. } => self.tick_item(index, &mut entity),
                Kind::Falling { state, .. } => self.tick_falling(&mut entity, state),
                Kind::Tnt { .. } => self.tick_tnt(&mut entity),
                Kind::Missile(_) => self.tick_missile(index, &mut entity),
                Kind::Mob(_) => self.tick_mob(index, &mut entity),
                Kind::Prop(_) => self.tick_prop(index, &mut entity),
            };
            let alive = matches!(entity.kind, Kind::Mob(_));
            // Bullets that follow someone curve all the time, clients would only fly straight on.
            let curves = matches!(&entity.kind, Kind::Missile(m) if matches!(m.bolt, Some(Bolt::Seeker(_))));
            let (id, age, cell) = (entity.id as u32, entity.age, entity.cell);
            self.entities.slots[index] = Some(entity);
            if keep {
                // Living creatures report their steps themselves.
                if !alive && (age == 1 || (age + id) % if curves { 2 } else { 20 } == 0) {
                    self.relay_entity(index);
                }
                self.send_through(index);
            } else {
                self.remove_entity(index);
            }
            debug_assert!(keep || !self.tracker.entities(cell).contains(&index));
        }
    }

    /// Moves an entity with gravity and friction.
    pub fn drift(&self, entity: &mut Entity, gravity: f64) {
        entity.velocity[1] -= gravity;
        let wanted = entity.velocity;
        let moved = self.world.sweep(entity.body(), wanted);
        entity.pos = std::array::from_fn(|i| entity.pos[i] + moved[i]);
        entity.ground = wanted[1] < 0.0 && moved[1] > wanted[1] + 1e-9;
        for axis in 0..3 {
            if (moved[axis] - wanted[axis]).abs() > 1e-9 {
                entity.velocity[axis] = 0.0;
            }
        }
    }

    fn block_under(&self, pos: [f64; 3]) -> BlockPos {
        BlockPos::new(pos[0].floor() as i32, (pos[1] - 0.01).floor() as i32, pos[2].floor() as i32)
    }

    fn tick_item(&mut self, index: usize, entity: &mut Entity) -> bool {
        if let Kind::Item { delay, .. } = &mut entity.kind {
            *delay = (*delay - 1).max(0);
        }
        if entity.age > self.config.settings.game.item_despawn_seconds * 20
            || entity.pos[1] < f64::from(self.world.dim.min_y() - 64)
        {
            return false;
        }
        let before = entity.pos;
        let inside =
            BlockPos::new(before[0].floor() as i32, (before[1] + 0.1).floor() as i32, before[2].floor() as i32);
        let fluid = self.data.fluid[usize::from(self.world.block(inside))];
        if fluid == 2 && !self.fireproof(entity) {
            self.sound("entity.generic.burn", packets::sound::BLOCKS, entity.pos, 0.4, 2.0);
            self.unpack_item(entity);
            return false;
        }
        let gravity = if fluid == 0 {
            0.04
        } else {
            let drag = if fluid == 1 { 0.99 } else { 0.95 };
            entity.velocity[0] *= drag;
            entity.velocity[2] *= drag;
            let flow = self.world.flow(inside);
            entity.velocity[0] += flow[0] * 0.014;
            entity.velocity[2] += flow[1] * 0.014;
            entity.velocity[1] = self.world.buoyed(&self.tables, entity.body(), entity.velocity[1]);
            if entity.velocity[1] < 0.06 { -5e-4 } else { 0.0 }
        };
        self.drift(entity, gravity);
        let slip = if entity.ground {
            f64::from(self.data.block(self.world.block(self.block_under(entity.pos))).friction) * 0.98
        } else {
            0.98
        };
        entity.velocity[0] *= slip;
        entity.velocity[1] *= 0.98;
        entity.velocity[2] *= slip;
        let still = (0..3).all(|i| (entity.pos[i] - before[i]).abs() < 1e-4);
        let settled = entity.ground && still && fluid == 0;
        if settled && !entity.resting {
            // Report the exact end point before it goes quiet.
            entity.velocity = [0.0; 3];
            self.announce_rest(entity);
        }
        entity.resting = settled;
        if self.data.block(self.world.block(self.block_under(entity.pos))).short_name() == "cactus" {
            self.unpack_item(entity);
            return false;
        }
        self.rehome(index, entity);
        !entity.age.is_multiple_of(10) || self.merge_items(index, entity)
    }

    /// When a shulker box is destroyed as an item, its content comes to light.
    pub fn unpack_item(&mut self, entity: &Entity) {
        let Kind::Item { stack, .. } = &entity.kind else { return };
        for stack in stack.contents().into_iter().filter(|stack| !stack.is_empty()) {
            self.spawn(Kind::Item { stack, delay: 0 }, entity.pos, [0.0, 0.1, 0.0]);
        }
    }

    fn fireproof(&self, entity: &Entity) -> bool {
        matches!(&entity.kind, Kind::Item { stack, .. } if {
            let name = self.data.item(stack.id).short_name();
            name.starts_with("netherite") || name == "ancient_debris"
        })
    }

    fn announce_rest(&mut self, entity: &mut Entity) {
        entity.relay = Relay::new(entity.pos, 0.0, 0.0, true);
        let packet = self.sync_packet(entity.id, entity.pos, 0.0, 0.0, true);
        self.tracker.emit(entity.cell, &packet);
        self.tracker.emit(entity.cell, &packets::motion(entity.id, [0.0; 3]));
    }

    /// Merges identical items. `false` if this one was absorbed by the other.
    fn merge_items(&mut self, index: usize, entity: &mut Entity) -> bool {
        let Kind::Item { stack, delay } = &mut entity.kind else { return true };
        let max = stack.max_stack();
        if stack.count >= max {
            return true;
        }
        let mut absorbed = None;
        for other in self.tracker.entities(entity.cell) {
            if *other == index {
                continue;
            }
            let Some(found) = self.entities.slots[*other].as_mut() else { continue };
            let near = (0..3).all(|i| (found.pos[i] - entity.pos[i]).abs() < [1.0, 0.5, 1.0][i]);
            if let Kind::Item { stack: theirs, delay: wait } = &mut found.kind
                && near
                && theirs.matches(stack)
                && theirs.count + stack.count <= max
            {
                stack.count += theirs.count;
                *delay = (*delay).max(*wait);
                entity.age = entity.age.min(found.age);
                absorbed = Some(*other);
                break;
            }
        }
        if let Some(other) = absorbed {
            self.remove_entity(other);
            let meta = entity.metadata();
            self.tracker.emit(entity.cell, &meta);
        }
        true
    }

    fn tick_falling(&mut self, entity: &mut Entity, state: u16) -> bool {
        self.drift(entity, 0.04);
        entity.velocity = entity.velocity.map(|v| v * 0.98);
        let at = BlockPos::new(
            entity.pos[0].floor() as i32,
            (entity.pos[1] + 0.01).floor() as i32,
            entity.pos[2].floor() as i32,
        );
        let powder = self.data.block(state).short_name().ends_with("concrete_powder");
        let wet = powder && self.data.fluid[usize::from(self.world.block(at))] == 1;
        if entity.pos[1] < f64::from(self.world.dim.min_y() - 64) {
            return false;
        }
        if !entity.ground && !wet {
            if entity.age > 600 {
                let item = self.data.block(state).item;
                self.drop_at(at, ItemStack::new(item, 1));
                return false;
            }
            return true;
        }
        let there = self.world.block(at);
        let free = self.data.has(there, state_flags::AIR | state_flags::REPLACEABLE);
        let landed = if wet || powder && self.touches_water(at) { self.harden_powder(state) } else { state };
        if free && self.world.place(at, landed).is_some() {
            let volume = self.data.block(landed);
            self.block_sound(at, volume.sound_place, volume.sound_volume, volume.sound_pitch);
        } else {
            self.drop_at(at, ItemStack::new(self.data.block(state).item, 1));
        }
        false
    }

    fn touches_water(&self, pos: BlockPos) -> bool {
        crate::world::around(pos).iter().any(|p| self.data.fluid[usize::from(self.world.block(*p))] == 1)
    }

    /// Concrete powder turns into concrete in water.
    pub fn harden_powder(&self, state: u16) -> u16 {
        let name = self.data.block(state).short_name().replace("_powder", "");
        self.data.parse_state(&name).unwrap_or(state)
    }

    fn tick_tnt(&mut self, entity: &mut Entity) -> bool {
        self.drift(entity, 0.04);
        let slip = if entity.ground { 0.7 } else { 0.98 };
        entity.velocity = [entity.velocity[0] * slip, entity.velocity[1] * 0.98, entity.velocity[2] * slip];
        let Kind::Tnt { fuse, owner } = &mut entity.kind else { return false };
        *fuse -= 1;
        if *fuse > 0 {
            return true;
        }
        let owner = owner.take();
        let [x, y, z] = entity.pos;
        self.explode([x, y + 0.061, z], 4.0, owner);
        false
    }

    /// Assigns an entity to its new chunk after a movement.
    pub fn rehome(&mut self, index: usize, entity: &mut Entity) {
        let cell = ChunkPos::at(entity.pos[0], entity.pos[2]);
        if cell == entity.cell {
            return;
        }
        if !self.world.is_loaded(cell) {
            // Stay at the edge of the loaded world, otherwise the item would be lost.
            let old = entity.relay.position();
            entity.pos = [old[0], entity.pos[1], old[2]];
            entity.velocity = [0.0, entity.velocity[1], 0.0];
            return;
        }
        self.tracker.remove(entity.cell, Body::Entity(index));
        self.tracker.add(cell, Body::Entity(index));
        self.moved(Body::Entity(index), entity.id, entity.cell, cell);
        self.world.touch(entity.cell);
        self.world.touch(cell);
        entity.cell = cell;
    }

    /// Synchronizes position and momentum with the clients. In between they compute on their own.
    pub fn relay_entity(&mut self, index: usize) {
        let Some(entity) = self.entities.get_mut(index) else { return };
        if matches!(entity.kind, Kind::Missile(_)) && !entity.resting {
            (entity.yaw, entity.pitch) = heading(entity.velocity);
        }
        let relay = Relay::new(entity.pos, entity.yaw, entity.pitch, entity.ground);
        if relay == entity.relay {
            return;
        }
        let Some(entity) = self.entities.get(index) else { return };
        let packet = self.sync_packet(entity.id, entity.pos, entity.yaw, entity.pitch, entity.ground);
        let motion = packets::motion(entity.id, entity.velocity);
        let (cell, rowed) = (entity.cell, self.rower(entity).is_some());
        self.tracker.emit(cell, &packet);
        // Whoever rows would be braked by it.
        if !rowed {
            self.tracker.emit(cell, &motion);
        }
        if let Some(entity) = self.entities.get_mut(index) {
            entity.relay = relay;
        }
    }

    /// Collects what is within reach of this player.
    pub fn pick_up(&mut self, pid: Pid) {
        let player = &self.players[pid];
        if !player.present() {
            return;
        }
        let reach = player.body().grown([1.0, 0.5, 1.0]);
        let (low, high) = (ChunkPos::at(reach.min[0], reach.min[2]), ChunkPos::at(reach.max[0], reach.max[2]));
        let mut found = Vec::new();
        for z in low.z..=high.z {
            for x in low.x..=high.x {
                for index in self.tracker.entities(ChunkPos::new(x, z)) {
                    let Some(entity) = self.entities.get(*index) else { continue };
                    if matches!(entity.kind, Kind::Item { delay: 0, .. } | Kind::Missile(_))
                        && entity.body().touches(&reach)
                    {
                        found.push(*index);
                    }
                }
            }
        }
        for index in found {
            if self.take_arrow(pid, index) {
                self.remove_entity(index);
                continue;
            }
            let Some(entity) = self.entities.get_mut(index) else { continue };
            let Kind::Item { stack, .. } = &mut entity.kind else { continue };
            let before = stack.count;
            if !self.players[pid].collect(stack) {
                continue;
            }
            let (id, left, cell) = (entity.id, stack.count, entity.cell);
            let kind = stack.id;
            let meta = entity.metadata();
            let collector = self.players[pid].entity;
            self.tracker.emit(cell, &packets::take_item(id, collector, before - left));
            self.count(pid, Criterion::Deed(Deed::PickedUp, kind), before - left);
            if left > 0 {
                self.tracker.emit(cell, &meta);
                self.world.touch(cell);
            } else {
                self.remove_entity(index);
            }
        }
    }

    /// Creates from saved data what an entity is.
    pub fn revive(&mut self, tag: &Compound, at: [f64; 3]) -> Option<Kind> {
        Some(match tag.string("id") {
            Some("minecraft:item") => {
                let stack = tag.compound("Item").map_or(ItemStack::EMPTY, ItemStack::from_nbt);
                if stack.is_empty() {
                    return None;
                }
                Kind::Item { stack, delay: tag.int("PickupDelay").unwrap_or(0) as i32 }
            }
            Some("minecraft:falling_block") => {
                let state = tag.string("State").and_then(|s| self.data.parse_state(s))?;
                let start = BlockPos::new(at[0].floor() as i32, at[1].floor() as i32, at[2].floor() as i32);
                Kind::Falling { state, start }
            }
            Some("minecraft:tnt") => Kind::Tnt { fuse: tag.int("fuse").unwrap_or(80).max(1) as i32, owner: None },
            Some("minecraft:trident") => match Missile::restore(tag) {
                Some(missile) => Kind::Missile(Box::new(missile)),
                None => return None,
            },
            Some(_) if let Some(prop) = Prop::restore(tag) => Kind::Prop(Box::new(prop)),
            Some(name) => {
                let Some(species) = species::by_name(name) else { return None };
                let mut mob = Mob::restore(species, tag, &mut self.rng);
                // Residents of new structures have no appearance yet.
                if tag.get("Look").is_none() {
                    mob.look = match tag.compound("VillagerData") {
                        Some(own) => species::villager_look(self.data, own),
                        None => self.natural_look(species, crate::mobs::block_at(at)),
                    };
                    mob.head = self.rng.f32() * 360.0;
                }
                Kind::Mob(Box::new(mob))
            }
            None => return None,
        })
    }

    /// Restores the saved entities of a loaded chunk.
    pub fn restore_entities(&mut self, pos: ChunkPos) {
        let extra = self.world.live(pos).and_then(|live| live.chunk.extra.clone());
        let Some(list) = extra.as_ref().and_then(|e| e.list(LOOSE)) else { return };
        let mut seated = Vec::new();
        for tag in list.iter().filter_map(Nbt::as_compound) {
            let vector = |key: &str| -> Option<[f64; 3]> {
                let values: Vec<f64> = tag.list(key)?.iter().filter_map(Nbt::as_f64).collect();
                values.try_into().ok()
            };
            let Some(at) = vector("Pos").filter(|p| ChunkPos::at(p[0], p[2]) == pos) else { continue };
            let Some(kind) = self.revive(tag, at) else { continue };
            let turned = tag.list("Rotation").and_then(|r| r.first()).and_then(Nbt::as_f64);
            let yaw = turned.map_or(0.0, |yaw| yaw as f32);
            let known = crate::tame::uuid_from(tag.get("UUID"));
            let uuid =
                known.unwrap_or_else(|| Uuid(u128::from(self.rng.next_u64()) << 64 | u128::from(self.rng.next_u64())));
            if let Some(index) = self.spawn_known(uuid, kind, at, vector("Motion").unwrap_or_default(), yaw)
                && let Some(entity) = self.entities.get_mut(index)
            {
                entity.tags = crate::scores::tags_from_nbt(tag);
                entity.passage.rest = tag.int("PortalCooldown").unwrap_or(0) as i32;
                // Creatures count their childhood under this name.
                if !matches!(entity.kind, Kind::Mob(_)) {
                    entity.age = tag.int("Age").unwrap_or(0).clamp(0, i64::from(i32::MAX)) as u32;
                }
                if tag.int("Riding").unwrap_or(0) != 0 {
                    seated.push(index);
                }
            }
        }
        for index in seated {
            self.resume_ride(index);
        }
    }

    /// Clears away entities of unloaded chunks. They are saved with the chunk.
    pub fn forget_entities(&mut self, pos: ChunkPos) {
        for index in self.tracker.entities(pos).to_vec() {
            self.withdraw(index);
        }
    }
}
