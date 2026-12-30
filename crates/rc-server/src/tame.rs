//! Trust between players and animals: taming, sitting, following, protecting, gear and leashes.

use rc_data::loot::{self, LootContext};
use rc_data::{Rng, data};
use rc_protocol::{BlockPos, Compound, Nbt, Uuid};
use rc_world::item::{items_from_nbt, items_to_nbt};
use rc_world::{ChunkPos, ItemStack};

use crate::entity::{Entity, Kind};
use crate::mobs::{Mob, distance};
use crate::motion::Aabb;
use crate::packets::{self, Buf, Meta, sound};
use crate::player::GameMode;
use crate::props::{Prop, color_of, field};
use crate::server::Server;
use crate::species::{MONSTER, Species};
use crate::world::Pid;

/// A leash pulls from this distance on and snaps at the other.
const LEASH: (f64, f64) = (6.0, 12.0);
/// How hard a tight leash pulls a boat for every block it is too long
const PULL: f64 = 0.11;
/// Ticks an animal remembers whom it defends its owner against
const LOYALTY: i32 = 600;

/// Relationship of an animal to its owner and what it carries
#[derive(Clone)]
pub struct Bond {
    pub owner: Option<Uuid>,
    pub tame: bool,
    pub sits: bool,
    /// How far a horse has got used to riders
    pub temper: i32,
    pub collar: i32,
    pub saddle: ItemStack,
    pub armor: ItemStack,
    /// Saddlebags, empty without a chest
    pub bags: Vec<ItemStack>,
    /// Columns in the chest of a llama
    pub strength: i32,
    /// Inherited health, speed and jumping power, 0 = as usual for the species
    pub vigor: f32,
    pub pace: f64,
    pub spring: f64,
    /// Ticks for which it rears up or dashes
    pub leaping: i32,
    /// Remaining and total ticks of the sprint after the carrot on a stick
    pub boost: i32,
}

fn equine(name: &str) -> bool {
    matches!(name, "horse" | "donkey" | "mule" | "llama" | "trader_llama")
}

pub fn uuid_nbt(id: Uuid) -> Nbt {
    Nbt::IntArray([96, 64, 32, 0].map(|shift| (id.0 >> shift) as u32 as i32).to_vec())
}

pub fn uuid_from(tag: Option<&Nbt>) -> Option<Uuid> {
    let Nbt::IntArray(parts) = tag? else { return None };
    (parts.len() == 4).then(|| Uuid(parts.iter().fold(0, |id, part| id << 32 | u128::from(*part as u32))))
}

impl Bond {
    pub fn new(species: &Species, rng: &mut Rng) -> Self {
        let name = species.name;
        let health = 15.0 + (rng.below(8) + rng.below(9)) as f32;
        let mut sum = |base: f64, part: f64| base + (0..3).map(|_| rng.f64() * part).sum::<f64>();
        let (pace, spring) = if name == "horse" { (sum(0.45, 0.3) * 0.25, sum(0.4, 0.2)) } else { (0.0, 0.0) };
        Self {
            owner: None,
            tame: false,
            sits: false,
            temper: 0,
            collar: 14,
            saddle: ItemStack::EMPTY,
            armor: ItemStack::EMPTY,
            bags: Vec::new(),
            strength: 1 + if rng.f32() < 0.04 { rng.below(5) } else { rng.below(3) } as i32,
            vigor: if equine(name) { health } else { 0.0 },
            pace,
            spring,
            leaping: 0,
            boost: 0,
        }
    }

    pub fn store(&self, tag: &mut Compound) {
        if let Some(owner) = self.owner {
            tag.put("Owner", uuid_nbt(owner));
        }
        tag.put("Tame", self.tame).put("Sitting", self.sits).put("Temper", self.temper);
        tag.put("CollarColor", self.collar as i8).put("Strength", self.strength);
        tag.put("Vigor", self.vigor).put("Pace", self.pace).put("Spring", self.spring);
        for (key, item) in [("Saddle", &self.saddle), ("BodyArmor", &self.armor)] {
            if !item.is_empty() {
                tag.put(key, item.to_nbt());
            }
        }
        if !self.bags.is_empty() {
            tag.put("ChestedHorse", true).put("Slots", self.bags.len() as i32).put("Items", items_to_nbt(&self.bags));
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        let int = |key: &str| tag.int(key).map(|v| v as i32);
        let on = |key: &str| int(key).unwrap_or(0) != 0;
        self.owner = uuid_from(tag.get("Owner"));
        self.tame = on("Tame") || self.owner.is_some();
        self.sits = on("Sitting");
        self.temper = int("Temper").unwrap_or(0);
        self.collar = int("CollarColor").unwrap_or(14) & 15;
        self.strength = int("Strength").unwrap_or(self.strength).clamp(1, 5);
        self.vigor = tag.double("Vigor").map_or(self.vigor, |v| v as f32);
        self.pace = tag.double("Pace").unwrap_or(self.pace);
        self.spring = tag.double("Spring").unwrap_or(self.spring);
        // Structures state what their animals wear like the game itself.
        let worn = tag.compound("equipment");
        let gear = |own: &str, usual: &str| {
            let item = tag.compound(own).or_else(|| worn?.compound(usual));
            item.map_or(ItemStack::EMPTY, ItemStack::from_nbt)
        };
        (self.saddle, self.armor) = (gear("Saddle", "saddle"), gear("BodyArmor", "body"));
        if on("ChestedHorse") {
            let slots = int("Slots").unwrap_or(15).clamp(3, 15) as usize;
            self.bags = items_from_nbt(tag.list("Items").unwrap_or_default(), slots);
        }
    }

    /// Child of two animals: the mean of both and a random third.
    pub fn inherit(&mut self, one: &Self, other: &Self) {
        self.vigor = (one.vigor + other.vigor + self.vigor) / 3.0;
        if one.pace > 0.0 && other.pace > 0.0 && self.pace > 0.0 {
            self.pace = (one.pace + other.pace + self.pace) / 3.0;
            self.spring = (one.spring + other.spring + self.spring) / 3.0;
        }
        self.strength = one.strength.max(other.strength).min(self.strength.max(1) + 1).clamp(1, 5);
        if let Some(owner) = one.owner.or(other.owner).filter(|_| self.vigor == 0.0) {
            (self.owner, self.tame, self.collar) = (Some(owner), true, one.collar);
        }
    }
}

impl Mob {
    /// Can it be tamed so that it follows and sits?
    pub fn pet(&self) -> bool {
        matches!(self.species.name, "wolf" | "cat" | "parrot")
    }

    /// Fields that only animals with owners or riders have.
    pub fn bond_fields(&self, mut meta: Meta) -> Meta {
        let (name, bond) = (self.species.name, &self.bond);
        if self.pet() || matches!(name, "nautilus" | "zombie_nautilus") {
            if let Some(index) = field("TamableAnimal.DATA_FLAGS_ID", 0) {
                meta = meta.byte(index, u8::from(bond.sits) | u8::from(bond.tame) << 2);
            }
            if let Some(index) = field("TamableAnimal.DATA_OWNERUUID_ID", 13) {
                meta = meta.reference(index, bond.owner);
            }
        }
        let steed = equine(name) || matches!(name, "skeleton_horse" | "zombie_horse" | "camel" | "camel_husk");
        if steed && let Some(index) = field("AbstractHorse.DATA_ID_FLAGS", 0) {
            let rears = bond.leaping > 0 && !name.starts_with("camel");
            meta = meta.byte(index, u8::from(bond.tame) << 1 | u8::from(rears) << 5);
        }
        match name {
            "wolf" => {
                if let Some(index) = field("Wolf.DATA_COLLAR_COLOR", 1) {
                    meta = meta.varint(index, bond.collar);
                }
            }
            "cat" => {
                if let Some(index) = field("Cat.DATA_COLLAR_COLOR", 1) {
                    meta = meta.varint(index, bond.collar);
                }
            }
            "ocelot" => {
                if let Some(index) = field("Ocelot.DATA_TRUSTING", 8) {
                    meta = meta.boolean(index, bond.tame);
                }
            }
            "donkey" | "mule" | "llama" | "trader_llama" => {
                if let Some(index) = field("AbstractChestedHorse.DATA_ID_CHEST", 8) {
                    meta = meta.boolean(index, !bond.bags.is_empty());
                }
                if name.ends_with("llama")
                    && let Some(index) = field("Llama.DATA_STRENGTH_ID", 1)
                {
                    meta = meta.varint(index, bond.strength);
                }
            }
            "camel" | "camel_husk" => {
                if let Some(index) = field("Camel.DASH", 8) {
                    meta = meta.boolean(index, bond.leaping > 0);
                }
            }
            "nautilus" | "zombie_nautilus" => {
                if let Some(index) = field("AbstractNautilus.DASH", 8) {
                    meta = meta.boolean(index, bond.leaping > 0);
                }
            }
            "pig" | "strider" => {
                let owner = if name == "pig" { "Pig" } else { "Strider" };
                if let Some(index) = field(&format!("{owner}.DATA_BOOST_TIME"), 1) {
                    meta = meta.varint(index, bond.boost);
                }
            }
            _ => {}
        }
        meta
    }

    /// Packets besides the appearance: equipment, inherited abilities and the leash.
    pub fn extras(&self, id: i32) -> Vec<Buf> {
        let mut out = Vec::new();
        let banner = self.band.as_ref().filter(|band| band.captain).map(|_| crate::raid::ominous_banner());
        let head = banner.unwrap_or_default();
        let [helmet, chest, legs, feet] = &self.hoard.plates;
        let head = if head.is_empty() { helmet } else { &head };
        let worn = [(0, &self.held), (1, &self.hoard.prize), (2, feet), (3, legs), (4, chest), (5, head)];
        let worn = worn.into_iter().chain([(6, &self.bond.armor), (7, &self.bond.saddle)]);
        let worn: Vec<_> = worn.filter(|(_, item)| !item.is_empty()).collect();
        if !worn.is_empty() {
            out.push(packets::equipment(id, &worn));
        }
        out.extend(self.abilities(id));
        if let Some(holder) = self.rope.holder {
            out.push(packets::link(id, holder));
        }
        out
    }

    /// Attributes that differ from those of the species. The client of a rider moves with them.
    pub fn abilities(&self, id: i32) -> Option<Buf> {
        let attribute = |name: &str| data().registry_id("minecraft:attribute", &format!("minecraft:{name}"));
        let mut list = Vec::new();
        let health = f64::from(self.max_health());
        if (health - f64::from(self.species.health)).abs() > 1e-3 {
            list.push((attribute("max_health")?, health, Vec::new()));
        }
        if self.bond.pace > 0.0 {
            list.push((attribute("movement_speed")?, self.bond.pace, Vec::new()));
            list.push((attribute("jump_strength")?, self.bond.spring, Vec::new()));
        }
        if self.treads_lava() {
            list.push((attribute("movement_speed")?, self.species.speed * self.chill(), Vec::new()));
        }
        (!list.is_empty()).then(|| packets::attributes(id, &list))
    }

    /// Protection of what it wears
    pub fn plating(&self) -> f32 {
        let armor = |item: &ItemStack| if item.is_empty() { 0.0 } else { data().item(item.id).armor };
        let skin = if self.species.name == "magma_cube" { 3.0 * self.size as f32 } else { 0.0 };
        armor(&self.bond.armor)
            + self.hoard.plates.iter().map(armor).sum::<f32>()
            + skin
            + if self.sealed() { 20.0 } else { 0.0 }
    }

    pub fn gear_sound(&self, slot: usize) -> &'static str {
        match (self.species.name, slot) {
            ("pig", 0) => "entity.pig.saddle",
            ("strider", 0) => "entity.strider.saddle",
            ("camel", 0) => "entity.camel.saddle",
            ("camel_husk", 0) => "entity.camel_husk.saddle",
            ("nautilus" | "zombie_nautilus", 0) => "item.nautilus_saddle_equip",
            (_, 0) => "entity.horse.saddle",
            ("llama" | "trader_llama", _) => "entity.llama.swag",
            ("wolf", _) => "item.armor.equip_wolf",
            ("nautilus" | "zombie_nautilus", _) => "item.armor.equip_nautilus",
            ("happy_ghast", _) => "entity.happy_ghast.equip",
            _ => "entity.horse.armor",
        }
    }

    /// Where on this animal an item belongs: 0 saddle, 1 body
    pub fn wears(&self, item: &str) -> Option<usize> {
        let slot = match self.species.name {
            "horse" | "zombie_horse" if item.ends_with("_horse_armor") => 1,
            "llama" | "trader_llama" if item.ends_with("_carpet") => 1,
            "nautilus" | "zombie_nautilus" if item.ends_with("_nautilus_armor") => 1,
            "happy_ghast" if item.ends_with("_harness") => 1,
            "wolf" if item == "wolf_armor" => 1,
            "horse" | "donkey" | "mule" | "skeleton_horse" | "zombie_horse" | "camel" | "camel_husk" | "pig"
            | "strider" | "nautilus" | "zombie_nautilus"
                if item == "saddle" =>
            {
                0
            }
            _ => return None,
        };
        Some(slot)
    }

    /// Can it be led on a leash?
    fn leashable(&self) -> bool {
        let folk = matches!(self.species.name, "villager" | "wandering_trader" | "wither" | "ender_dragon");
        !folk && (self.species.group != MONSTER || matches!(self.species.name, "hoglin" | "zoglin"))
    }

    /// Food from the hand: health, faster growth in ticks and familiarity
    fn nourished(&self, item: &str) -> Option<(f32, i32, i32)> {
        let name = self.species.name;
        Some(match (name, item) {
            ("llama" | "trader_llama", "wheat") => (2.0, 200, 3),
            ("llama" | "trader_llama", "hay_block") => (10.0, 1800, 6),
            ("horse" | "donkey" | "mule", _) => match item {
                "wheat" => (2.0, 400, 3),
                "sugar" => (1.0, 600, 3),
                "hay_block" => (20.0, 3600, 0),
                "apple" | "carrot" => (3.0, 1200, 3),
                "golden_carrot" => (4.0, 1200, 5),
                "golden_apple" | "enchanted_golden_apple" => (10.0, 4800, 10),
                _ => return None,
            },
            ("camel", "cactus") => (2.0, 200, 0),
            ("camel_husk", "rabbit_foot") => (2.0, 200, 0),
            _ => return None,
        })
    }
}

/// The leash of an animal or a boat
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rope {
    /// Entity that holds it
    pub holder: Option<i32>,
    /// Fence it is tied to
    pub fence: Option<BlockPos>,
}

impl Rope {
    /// Only knots on fences outlive unloading.
    pub fn store(&self, tag: &mut Compound) {
        if let Some(fence) = self.fence {
            tag.put("leash", Nbt::IntArray(vec![fence.x, fence.y, fence.z]));
        }
    }

    pub fn restore(tag: &Compound) -> Self {
        let fence = match tag.get("leash") {
            Some(Nbt::IntArray(at)) => <[i32; 3]>::try_from(&at[..]).ok().map(|[x, y, z]| BlockPos::new(x, y, z)),
            _ => None,
        };
        Self { holder: None, fence }
    }
}

impl Entity {
    /// The leash, if something like this can have one
    pub fn rope(&self) -> Option<&Rope> {
        match &self.kind {
            Kind::Mob(mob) => Some(&mob.rope),
            Kind::Prop(prop) => prop.rope(),
            _ => None,
        }
    }

    pub fn rope_mut(&mut self) -> Option<&mut Rope> {
        match &mut self.kind {
            Kind::Mob(mob) => Some(&mut mob.rope),
            Kind::Prop(prop) => prop.rope_mut(),
            _ => None,
        }
    }
}

impl Server {
    pub fn owned_by(&self, mob: &Mob, pid: Pid) -> bool {
        mob.bond.owner == Some(self.players[pid].profile.id)
    }

    /// Entity of the owner if they are here.
    pub fn owner_of(&self, mob: &Mob) -> Option<Pid> {
        let owner = mob.bond.owner?;
        self.players.locals().find(|(_, p)| p.profile.id == owner && p.present()).map(|(pid, _)| pid)
    }

    /// An animal accepts this player.
    pub fn win_over(&mut self, entity: &Entity, mob: &mut Mob, pid: Pid) {
        mob.bond.owner = Some(self.players[pid].profile.id);
        (mob.bond.tame, mob.kept, mob.dirty) = (true, true, true);
        (mob.target, mob.panic, mob.anger) = (None, 0, 0);
        mob.halt();
        if mob.pet() {
            mob.bond.sits = true;
        }
        if mob.species.name == "wolf" {
            mob.health = mob.max_health();
        }
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 7));
        if let Some(packet) = mob.abilities(entity.id) {
            self.tracker.emit(entity.cell, &packet);
        }
        self.world.touch(entity.cell);
    }

    // ---- Right-click -----------------------------------------------------------------

    /// Everything about gear, taming, food and riding. `false` if none of it fits.
    pub fn tend(&mut self, pid: Pid, index: usize, offhand: bool) -> bool {
        let item = self.players[pid].hand(offhand).clone();
        if !matches!(self.entities.get(index).map(|e| &e.kind), Some(Kind::Mob(_))) {
            return false;
        }
        let Some(mut entity) = self.entities.take(index) else { return false };
        let nothing = Kind::Item { stack: ItemStack::EMPTY, delay: 0 };
        let Kind::Mob(mut mob) = std::mem::replace(&mut entity.kind, nothing) else { return false };
        let done = self.tend_to(pid, &mut entity, &mut mob, offhand, &item);
        if std::mem::take(&mut mob.dirty) {
            self.tracker.emit(entity.cell, &mob.metadata(entity.id));
            self.world.touch(entity.cell);
        }
        let id = entity.id;
        entity.kind = Kind::Mob(mob);
        self.entities.put(index, entity);
        match done {
            Deed::Done => true,
            Deed::Open => {
                self.open_entity(pid, id);
                true
            }
            Deed::Ride => !offhand && self.climb_on(pid, index),
            Deed::Nothing => false,
        }
    }

    fn tend_to(&mut self, pid: Pid, entity: &mut Entity, mob: &mut Mob, offhand: bool, item: &ItemStack) -> Deed {
        let name = if item.is_empty() { "" } else { self.data.item(item.id).short_name() };
        let species = mob.species.name;
        let sneaking = self.players[pid].sneaking;
        let mine = self.owned_by(mob, pid);
        let id = entity.id;

        if let Some(holder) = mob.rope.holder
            && (name == "shears" || holder == self.players[pid].entity && !offhand)
        {
            self.unleash(entity, &mut mob.rope, self.players[pid].mode != GameMode::Creative);
            if name == "shears" {
                self.wear_hand(pid, offhand, 1);
            }
            return Deed::Done;
        }
        if name == "lead" && mob.rope.holder.is_none() && mob.leashable() {
            mob.kept = true;
            self.tie(entity, &mut mob.rope, self.players[pid].entity);
            self.consume(pid, offhand);
            return Deed::Done;
        }
        if name == "name_tag" {
            let Some(given) = item.custom_name() else { return Deed::Nothing };
            (mob.name, mob.kept, mob.dirty) = (Some(given), true, true);
            self.consume(pid, offhand);
            return Deed::Done;
        }
        if name == "shears" && mine && species == "wolf" && !mob.bond.armor.is_empty() {
            let armor = std::mem::take(&mut mob.bond.armor);
            self.tracker.emit(entity.cell, &packets::equipment(id, &[(6, &ItemStack::EMPTY)]));
            self.sound("item.armor.unequip_wolf", sound::NEUTRAL, entity.pos, 1.0, 1.0);
            self.scatter(entity.pos, armor);
            self.wear_hand(pid, offhand, 1);
            self.world.touch(entity.cell);
            return Deed::Done;
        }
        // Gear
        if let Some(slot) = mob.wears(name) {
            let broken_in =
                mob.bond.tame || matches!(species, "pig" | "strider" | "camel" | "camel_husk" | "happy_ghast");
            let place = if slot == 0 { &mut mob.bond.saddle } else { &mut mob.bond.armor };
            let allowed = species != "wolf" || mine;
            if place.is_empty() && broken_in && allowed && mob.growth >= 0 {
                *place = item.with_count(1);
                let worn = place.clone();
                self.tracker.emit(entity.cell, &packets::equipment(id, &[(7 - slot as u8, &worn)]));
                self.sound(mob.gear_sound(slot), sound::NEUTRAL, entity.pos, 0.5, 1.0);
                (mob.kept, mob.dirty) = (true, true);
                self.consume(pid, offhand);
                return Deed::Done;
            }
        }
        if name == "shears" && species == "happy_ghast" && !mob.bond.armor.is_empty() && entity.riders.is_empty() {
            let harness = std::mem::take(&mut mob.bond.armor);
            self.tracker.emit(entity.cell, &packets::equipment(id, &[(6, &ItemStack::EMPTY)]));
            self.sound("entity.happy_ghast.unequip", sound::NEUTRAL, entity.pos, 1.0, 1.0);
            self.scatter(entity.pos, harness);
            self.wear_hand(pid, offhand, 1);
            return Deed::Done;
        }
        if name == "chest"
            && matches!(species, "donkey" | "mule" | "llama" | "trader_llama")
            && mob.bond.tame
            && !mob.baby()
            && mob.bond.bags.is_empty()
        {
            let columns = if species.ends_with("llama") { mob.bond.strength } else { 5 };
            mob.bond.bags = vec![ItemStack::EMPTY; columns as usize * 3];
            mob.dirty = true;
            let kind = if species.ends_with("llama") { "llama" } else { species };
            self.mob_sound(&format!("entity.{kind}.chest"), mob, entity.pos);
            self.consume(pid, offhand);
            return Deed::Done;
        }
        if let Some(color) = name.strip_suffix("_dye").and_then(color_of).filter(|_| mine)
            && matches!(species, "wolf" | "cat")
            && mob.bond.collar != color
        {
            (mob.bond.collar, mob.dirty) = (color, true);
            self.consume(pid, offhand);
            return Deed::Done;
        }
        // Boost for pigs and striders happens through the item itself.
        if let Some((health, growth, temper)) = mob.nourished(name) {
            let hurt = mob.health < mob.max_health();
            let golden = name.starts_with("golden") || name == "enchanted_golden_apple";
            let ready = mob.bond.tame && mob.growth == 0 && mob.love == 0;
            let courts = ready
                && match species {
                    "horse" | "donkey" => golden,
                    "llama" | "trader_llama" => name == "hay_block",
                    _ => false,
                };
            let trains = !mob.bond.tame && temper > 0 && mob.bond.temper < 100 && species != "camel";
            if !(hurt || mob.baby() || courts || trains) {
                // Camels are paired with the general rule.
                return if species == "camel" { Deed::Nothing } else { Deed::Ride };
            }
            mob.health = (mob.health + health).min(mob.max_health());
            if mob.baby() {
                mob.growth = (mob.growth + growth).min(-1);
            }
            if trains {
                mob.bond.temper += temper;
            }
            if courts {
                (mob.love, mob.kept) = (600, true);
                self.tracker.emit(entity.cell, &packets::entity_event(id, 18));
            }
            mob.dirty = true;
            let kind = match species {
                "mule" => "mule",
                "trader_llama" => "llama",
                other => other,
            };
            self.mob_sound(&format!("entity.{kind}.eat"), mob, entity.pos);
            self.consume(pid, offhand);
            return Deed::Done;
        }
        // Taming with a treat
        let treat = match species {
            "wolf" => (name == "bone").then_some(3),
            "cat" | "ocelot" => matches!(name, "cod" | "salmon").then_some(3),
            "parrot" => name.ends_with("_seeds").then_some(10).or((name == "torchflower_seeds").then_some(10)),
            "nautilus" => name.starts_with("pufferfish").then_some(3),
            _ => None,
        };
        if let Some(chance) = treat.filter(|_| !mob.bond.tame && !mob.baby() && mob.anger == 0) {
            self.consume(pid, offhand);
            if name == "pufferfish_bucket" && self.players[pid].mode != GameMode::Creative {
                let bucket = ItemStack::new(self.data.item_id("water_bucket").unwrap_or(0), 1);
                self.hand_over(pid, offhand, bucket);
            }
            if self.rng.below(chance) == 0 {
                self.win_over(entity, mob, pid);
                if species == "ocelot" {
                    // An ocelot trusts everyone and belongs to nobody.
                    mob.bond.owner = None;
                }
            } else {
                self.tracker.emit(entity.cell, &packets::entity_event(id, 6));
            }
            return Deed::Done;
        }
        if species == "parrot" && name == "cookie" {
            self.consume(pid, offhand);
            self.wound(entity, mob, "player_attack", f32::MAX, Some(self.players[pid].entity));
            return Deed::Done;
        }
        if mob.bond.tame
            && mob.species.food.contains(&item.id)
            && !item.is_empty()
            && matches!(species, "wolf" | "cat" | "nautilus")
            && mob.health < mob.max_health()
        {
            let food = self.data.item(item.id).food.as_ref().map_or(1.0, |food| food.nutrition as f32);
            mob.health = (mob.health + if species == "wolf" { food * 2.0 } else { food }).min(mob.max_health());
            mob.dirty = true;
            self.consume(pid, offhand);
            return Deed::Done;
        }
        if offhand {
            return Deed::Nothing;
        }
        let feeds = !item.is_empty() && mob.species.food.contains(&item.id);
        if mob.pet() && mine && !feeds {
            mob.bond.sits = !mob.bond.sits;
            (mob.target, mob.dirty) = (None, true);
            mob.halt();
            return Deed::Done;
        }
        let packed = equine(species) && mob.bond.tame && !mob.baby();
        if sneaking && (packed || matches!(species, "camel" | "camel_husk") || species == "nautilus" && mine) {
            return Deed::Open;
        }
        if feeds { Deed::Nothing } else { Deed::Ride }
    }

    /// The rider waves the stick with the treat: a short sprint.
    pub fn spur(&mut self, pid: Pid, offhand: bool, name: &str) -> bool {
        let (steed, wear) = match name {
            "carrot_on_a_stick" => ("pig", 7),
            "warped_fungus_on_a_stick" => ("strider", 1),
            _ => return false,
        };
        let Some(index) = self.players[pid].vehicle.and_then(|id| self.entities.by_id(id)) else { return false };
        let Some(entity) = self.entities.get_mut(index) else { return false };
        let (id, cell) = (entity.id, entity.cell);
        let Kind::Mob(mob) = &mut entity.kind else { return false };
        if mob.species.name != steed || mob.bond.leaping > 0 {
            return false;
        }
        let ticks = self.rng.below(841) as i32 + 140;
        (mob.bond.boost, mob.bond.leaping) = (ticks, ticks);
        let meta = mob.metadata(id);
        self.tracker.emit(cell, &meta);
        self.wear_hand(pid, offhand, wear);
        true
    }

    // ---- Life with the owner ---------------------------------------------------------

    /// Sitting, following, coming along. `true` if this decides what the animal does.
    pub fn attend(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if mob.bond.sits {
            mob.halt();
            return true;
        }
        if !mob.pet() || !mob.bond.tame || mob.rope.holder.is_some() || entity.vehicle.is_some() {
            return false;
        }
        let Some(owner) = self.owner_of(mob) else { return false };
        let (to, eyes, ground) = {
            let player = &self.players[owner];
            (player.pos, player.eyes(), !player.flying)
        };
        let away = distance(to, entity.pos);
        if away >= 12.0 && ground && entity.age.is_multiple_of(10) {
            for _ in 0..10 {
                let mut step = || f64::from(self.rng.below(7) as i32 - 3);
                let (dx, dy, dz) = (step(), (step() / 3.0).round(), step());
                let at = [to[0].floor() + dx + 0.5, to[1].floor() + dy, to[2].floor() + dz + 0.5];
                let below = self.world.block(crate::mobs::block_at([at[0], at[1] - 0.5, at[2]]));
                let firm = !self.data.collision(below).is_empty() && !self.tables.of(self.data, below).leaves;
                if dx.abs().max(dz.abs()) >= 2.0 && firm && !self.world.collides(mob.body(at)) {
                    entity.pos = at;
                    entity.velocity = [0.0; 3];
                    mob.fall = 0.0;
                    mob.halt();
                    return true;
                }
            }
        }
        if away > 10.0 || away > 3.0 && !mob.resting() && mob.trailing {
            mob.trailing = true;
            mob.gaze = Some((eyes, 10));
            self.go(entity, mob, to, 1.2);
            return true;
        }
        mob.trailing = false;
        false
    }

    /// The dogs of a player go for someone.
    pub fn rally(&mut self, pid: Pid, foe: i32) {
        let Some(player) = self.players.get(pid) else { return };
        let (owner, pos) = (player.profile.id, player.pos);
        if self.entities.by_id(foe).is_none() && self.players.by_entity(foe).is_none() || foe == player.entity {
            return;
        }
        // Nobody sets their dogs on their own animals, and creepers are off limits.
        if let Some(Kind::Mob(mob)) = self.entities.by_id(foe).and_then(|i| self.entities.get(i)).map(|e| &e.kind)
            && (mob.bond.owner == Some(owner) || matches!(mob.species.name, "creeper" | "ghast"))
        {
            return;
        }
        let area = Aabb::standing(pos, 0.0, 0.0).grown([16.0, 8.0, 16.0]);
        for index in self.mobs_near(area) {
            if let Some(entity) = self.entities.get_mut(index)
                && let Kind::Mob(mob) = &mut entity.kind
                && mob.species.name == "wolf"
                && mob.bond.owner == Some(owner)
                && !mob.bond.sits
                && !mob.baby()
                && entity.id != foe
            {
                (mob.target, mob.anger, mob.repath, mob.dirty) = (Some(foe), LOYALTY, 0, true);
            }
        }
    }

    /// Cats lay a present at the bed in the morning.
    pub fn cat_gifts(&mut self, pid: Pid) {
        let (pos, owner) = (self.players[pid].pos, self.players[pid].profile.id);
        let area = Aabb::standing(pos, 0.0, 0.0).grown([10.0, 6.0, 10.0]);
        let table = self.data.named_loot("gameplay/cat_morning_gift");
        for index in self.mobs_near(area) {
            let Some(entity) = self.entities.get(index) else { continue };
            let Kind::Mob(mob) = &entity.kind else { continue };
            let mine = mob.species.name == "cat" && mob.bond.owner == Some(owner) && !mob.bond.sits;
            let at = entity.pos;
            if let Some(table) = table.filter(|_| mine && self.rng.f32() < 0.7) {
                for drop in loot::draw(self.data, table, &LootContext::default(), &mut self.rng) {
                    self.scatter(at, ItemStack::from_drop(&drop));
                }
            }
        }
    }

    // ---- Leashes ---------------------------------------------------------------------

    pub fn tie(&mut self, entity: &Entity, rope: &mut Rope, holder: i32) {
        *rope = Rope { holder: Some(holder), fence: None };
        self.tracker.emit(entity.cell, &packets::link(entity.id, holder));
        self.sound("item.lead.tied", sound::NEUTRAL, entity.pos, 1.0, 1.0);
        self.world.touch(entity.cell);
    }

    pub fn unleash(&mut self, entity: &Entity, rope: &mut Rope, drop: bool) {
        if std::mem::take(rope).holder.is_none() {
            return;
        }
        self.tracker.emit(entity.cell, &packets::link(entity.id, 0));
        self.sound("item.lead.untied", sound::NEUTRAL, entity.pos, 1.0, 1.0);
        self.world.touch(entity.cell);
        if drop {
            self.scatter(entity.pos, ItemStack::new(self.data.item_id("lead").unwrap_or(0), 1));
        }
    }

    /// Animals and boats whose leash this entity holds
    pub fn leashed_to(&self, holder: i32) -> impl Iterator<Item = usize> {
        self.entities
            .iter()
            .filter(move |(_, e)| e.rope().is_some_and(|rope| rope.holder == Some(holder)))
            .map(|(index, _)| index)
    }

    /// A player ties everything they lead to a fence. `false` if they lead nothing.
    pub fn tie_to_fence(&mut self, pid: Pid, pos: BlockPos) -> bool {
        let name = self.data.block(self.world.block(pos)).short_name();
        if !name.ends_with("_fence") {
            return false;
        }
        let led: Vec<usize> = self.leashed_to(self.players[pid].entity).collect();
        let near = |i: &usize| self.entities.get(*i).is_some_and(|e| distance(e.pos, self.players[pid].pos) < LEASH.1);
        let led: Vec<usize> = led.into_iter().filter(near).collect();
        if led.is_empty() {
            return false;
        }
        let Some(knot) = self.knot_at(pos) else { return false };
        self.pass_leashes(&led, knot);
        true
    }

    /// Hands the leashes of these animals and boats to someone else.
    fn pass_leashes(&mut self, led: &[usize], holder: i32) {
        let post = self.entities.by_id(holder).and_then(|i| self.entities.get(i));
        let post = post.filter(|e| matches!(&e.kind, Kind::Prop(prop) if matches!(**prop, Prop::Knot)));
        let fence = post.map(|e| crate::mobs::block_at(e.pos));
        for index in led {
            let Some(entity) = self.entities.get_mut(*index) else { continue };
            let (id, cell) = (entity.id, entity.cell);
            entity.set_resting(false);
            if let Some(rope) = entity.rope_mut() {
                *rope = Rope { holder: Some(holder), fence };
                self.tracker.emit(cell, &packets::link(id, holder));
                self.world.touch(cell);
            }
        }
    }

    /// Right-click on a knot: tie up what one leads, otherwise take over what hangs there.
    pub fn use_knot(&mut self, pid: Pid, knot: i32) {
        let me = self.players[pid].entity;
        let led: Vec<usize> = self.leashed_to(me).collect();
        if !led.is_empty() {
            self.pass_leashes(&led, knot);
            return;
        }
        let tied: Vec<usize> = self.leashed_to(knot).collect();
        self.pass_leashes(&tied, me);
        if let Some(index) = self.entities.by_id(knot) {
            self.remove_entity(index);
        }
    }

    /// Holds a leash together: ties it to its fence again after loading and lets it snap when it gets
    /// too long. Returns the place of the holder and how far away it is.
    pub fn taut(&mut self, entity: &Entity, rope: &mut Rope) -> Option<([f64; 3], f64)> {
        if let Some(fence) = rope.fence
            && rope.holder.is_none()
        {
            // Back from the disk: tie the knot again as soon as the fence is there.
            if !self.world.is_loaded(ChunkPos::of(fence)) {
                return None;
            }
            let stands = self.data.block(self.world.block(fence)).short_name().ends_with("_fence");
            match self.knot_at(fence).filter(|_| stands) {
                Some(knot) => {
                    rope.holder = Some(knot);
                    self.tracker.emit(entity.cell, &packets::link(entity.id, knot));
                }
                None => {
                    rope.fence = None;
                    self.scatter(entity.pos, ItemStack::new(self.data.item_id("lead").unwrap_or(0), 1));
                }
            }
        }
        let holder = rope.holder?;
        let place = match self.players.by_entity(holder) {
            Some(pid) => self.players.get(pid).filter(|p| p.present()).map(|p| p.pos),
            None => self.entities.by_id(holder).and_then(|i| self.entities.get(i)).map(|e| e.pos),
        };
        let Some(place) = place else {
            // Whoever has their turn right now is not in their place, but still exists.
            if self.entities.by_id(holder).is_none() {
                if rope.fence.is_some() {
                    rope.holder = None;
                } else {
                    self.unleash(entity, rope, true);
                }
            }
            return None;
        };
        let away = distance(place, entity.pos);
        if away > LEASH.1 {
            self.sound("item.lead.break", sound::NEUTRAL, place, 1.0, 1.0);
            self.unleash(entity, rope, true);
            return None;
        }
        Some((place, away))
    }

    /// Pulls a leashed animal after its holder.
    pub fn tug(&mut self, entity: &mut Entity, mob: &mut Mob) {
        let Some((place, away)) = self.taut(entity, &mut mob.rope) else { return };
        if away > LEASH.0 {
            for axis in 0..3 {
                let part = (place[axis] - entity.pos[axis]) / away;
                entity.velocity[axis] += (part * part * 0.4).copysign(part);
            }
            mob.fall = 0.0;
        } else if away > 3.0 && mob.rope.fence.is_none() && !mob.bond.sits {
            self.go(entity, mob, place, 1.0);
        }
    }

    /// Pulls a leashed boat after its holder. Unlike an animal it only follows when the leash is tight.
    pub fn tow(&mut self, entity: &mut Entity, rope: &mut Rope) {
        let Some((place, away)) = self.taut(entity, rope) else { return };
        if away > LEASH.0 {
            let pull = PULL * (away - LEASH.0) / away;
            for axis in 0..3 {
                entity.velocity[axis] += (place[axis] - entity.pos[axis]) * pull;
            }
        }
    }
}

/// What came of a right-click
enum Deed {
    Nothing,
    Done,
    Open,
    Ride,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::species;

    fn known() -> bool {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        path.exists() && rc_data::init(&path).is_ok()
    }

    #[test]
    fn owners_survive_storage() {
        let id = Uuid(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        assert_eq!(uuid_from(Some(&uuid_nbt(id))), Some(id));
        assert_eq!(uuid_from(Some(&Nbt::IntArray(vec![1, 2]))), None);
        if !known() {
            return;
        }
        let mut rng = Rng::new(3);
        let mut mule = Mob::new(species::by_name("mule").unwrap(), &mut rng);
        mule.bond.owner = Some(id);
        (mule.bond.tame, mule.bond.temper) = (true, 40);
        mule.bond.bags = vec![ItemStack::EMPTY; 15];
        mule.bond.bags[14] = ItemStack::new(data().item_id("apple").unwrap(), 9);
        mule.bond.saddle = ItemStack::new(data().item_id("saddle").unwrap(), 1);
        let copy = Mob::restore(mule.species, &mule.store(Compound::new()), &mut rng);
        assert_eq!((copy.bond.owner, copy.bond.tame, copy.bond.temper), (Some(id), true, 40));
        assert_eq!((copy.bond.bags.len(), copy.bond.bags[14].count), (15, 9));
        assert!(!copy.bond.saddle.is_empty() && copy.bond.vigor == mule.bond.vigor);
    }

    #[test]
    fn horses_differ_within_the_limits_of_the_game() {
        if !known() {
            return;
        }
        let mut rng = Rng::new(11);
        let horse = species::by_name("horse").unwrap();
        for _ in 0..200 {
            let mob = Mob::new(horse, &mut rng);
            assert!((15.0..=30.0).contains(&mob.max_health()) && mob.health == mob.max_health());
            assert!((0.1125..=0.3375).contains(&mob.bond.pace) && (0.4..=1.0).contains(&mob.bond.spring));
        }
        let mut wolf = Mob::new(species::by_name("wolf").unwrap(), &mut rng);
        assert_eq!(wolf.max_health(), 8.0);
        wolf.bond.tame = true;
        assert_eq!(wolf.max_health(), 40.0);
    }

    #[test]
    fn leashes_hold_animals_but_no_monsters() {
        if !known() {
            return;
        }
        let mut rng = Rng::new(5);
        let mut holds = |name: &str| Mob::new(species::by_name(name).unwrap(), &mut rng).leashable();
        assert!(holds("cow") && holds("horse") && holds("iron_golem") && holds("hoglin"));
        assert!(!holds("zombie") && !holds("villager") && !holds("wandering_trader"));
    }
}
