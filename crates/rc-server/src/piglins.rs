//! Piglins: their love of gold, bartering and what makes them angry.

use rc_data::loot::{self, LootContext};
use rc_protocol::Compound;
use rc_world::item::{items_from_nbt, items_to_nbt};
use rc_world::{ChunkPos, ItemStack};

use crate::entity::{Entity, Kind};
use crate::mobs::{Mob, distance};
use crate::packets;
use crate::player::Player;
use crate::server::Server;
use crate::world::Pid;

/// Ticks for which a piglin admires a piece of gold
const AWE: i32 = 119;
/// After a blow by a player it wants no gold for this long.
const SULK: u32 = 400;
/// It notices thefts from this far away.
const WATCH: f64 = 16.0;
/// Gold on the ground attracts it from this far away.
const GREED: f64 = 9.0;
/// After this many ticks it gives up on gold it cannot reach, for just as long.
const PATIENCE: u32 = 200;
/// After a meal it is full for this long.
const FULL: u32 = 200;
/// Different things it can carry
const POCKETS: usize = 8;

/// Belongings of a piglin. Everyone else at most wears armor.
#[derive(Clone, Debug, Default)]
pub struct Hoard {
    /// What it admires in its other hand, and for how much longer
    pub prize: ItemStack,
    pub awe: i32,
    /// Helmet, chestplate, leggings and boots
    pub plates: [ItemStack; 4],
    pub bag: Vec<ItemStack>,
    /// Ages from which it takes gold again and from which it hunts
    sulk: u32,
    pub hunt: u32,
    /// Age from which it eats again
    full: u32,
    /// It is on its way to some gold since this age. In the future: it has given up until then.
    keen: Option<u32>,
    /// Parts of its equipment it has picked up and will certainly drop: four plates and the weapon
    pub gifts: u8,
}

impl Hoard {
    /// Everything it has collected, except for the armor
    pub fn empty(&mut self) -> Vec<ItemStack> {
        self.awe = 0;
        let mut out = std::mem::take(&mut self.bag);
        out.push(std::mem::take(&mut self.prize));
        out.retain(|item| !item.is_empty());
        out
    }

    pub fn store(&self, tag: &mut Compound) {
        if !self.prize.is_empty() {
            tag.put("OffHandItem", self.prize.to_nbt());
            tag.put("Admiring", self.awe);
        }
        if self.plates.iter().any(|item| !item.is_empty()) {
            tag.put("ArmorItems", items_to_nbt(&self.plates));
        }
        if !self.bag.is_empty() {
            tag.put("Inventory", items_to_nbt(&self.bag));
        }
        if self.gifts != 0 {
            tag.put("Gifts", i32::from(self.gifts));
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        self.prize = tag.compound("OffHandItem").map_or(ItemStack::EMPTY, ItemStack::from_nbt);
        self.awe = if self.prize.is_empty() { 0 } else { tag.int("Admiring").map_or(1, |v| v.clamp(1, 119) as i32) };
        let mut plates = items_from_nbt(tag.list("ArmorItems").unwrap_or_default(), 4).into_iter();
        self.plates = std::array::from_fn(|_| plates.next().unwrap_or_default());
        self.bag = items_from_nbt(tag.list("Inventory").unwrap_or_default(), POCKETS);
        self.bag.retain(|item| !item.is_empty());
        self.gifts = tag.int("Gifts").unwrap_or(0) as u8;
    }

    fn has_room(&self, item: &ItemStack) -> bool {
        self.bag.len() < POCKETS || self.bag.iter().any(|known| known.matches(item) && known.count < known.max_stack())
    }
}

impl Server {
    pub fn item_tagged(&self, item: &ItemStack, tag: &str) -> bool {
        !item.is_empty() && self.data.tag("minecraft:item", &format!("minecraft:{tag}")).contains(&item.id)
    }

    /// Whoever wears gold is left alone.
    pub fn gilded(&self, player: &Player) -> bool {
        let armor = crate::inventory::ARMOR;
        player.items[armor..armor + 4].iter().any(|item| self.item_tagged(item, "piglin_safe_armor"))
    }

    /// Someone touches the gold or the chests of piglins.
    pub fn enrage_piglins(&mut self, pid: Pid, seen: bool) {
        let Some(player) = self.players.get(pid).filter(|p| p.present() && p.mode.mortal()) else { return };
        let (id, eyes) = (player.entity, player.eyes());
        for index in self.mobs_near(player.body().grown([WATCH; 3])) {
            let Some(entity) = self.entities.get(index) else { continue };
            let Kind::Mob(mob) = &entity.kind else { continue };
            let idle = mob.target.is_none()
                && mob.tribe.dread.is_none()
                && mob.tribe.feast.is_none()
                && mob.hoard.prize.is_empty();
            if mob.species.name != "piglin" || !idle || seen && !self.sees(mob.eyes(entity.pos), eyes) {
                continue;
            }
            if let Some(Kind::Mob(mob)) = self.entities.get_mut(index).map(|e| &mut e.kind) {
                Self::resent(mob, id);
                if mob.baby() {
                    mob.target = None;
                }
            }
        }
    }

    /// Is this a block piglins guard?
    pub fn guarded(&self, state: u16) -> bool {
        let block = i32::from(self.data.block_of[usize::from(state)]);
        self.data.tag("minecraft:block", "minecraft:guarded_by_piglins").contains(&block)
    }

    /// Hands a gold ingot to a piglin. `false` if it does not want it.
    pub fn barter(&mut self, pid: Pid, index: usize, offhand: bool) -> bool {
        let item = self.players[pid].hand(offhand).clone();
        if item.is_empty() || self.data.item(item.id).short_name() != "gold_ingot" {
            return false;
        }
        let Some(mut entity) = self.entities.take(index) else { return false };
        let mut taken = false;
        if let Kind::Mob(mob) = &mut entity.kind
            && mob.species.name == "piglin"
            && !mob.baby()
            && mob.hoard.prize.is_empty()
            && entity.age >= mob.hoard.sulk
        {
            taken = true;
            let (id, cell) = (entity.id, entity.cell);
            let mut one = item;
            one.count = 1;
            self.admire(id, cell, mob, one);
        }
        self.entities.put(index, entity);
        if taken {
            self.consume(pid, offhand);
        }
        taken
    }

    fn admire(&mut self, id: i32, cell: ChunkPos, mob: &mut Mob, item: ItemStack) {
        mob.halt();
        mob.kept |= self.data.item(item.id).short_name() != "gold_ingot";
        mob.hoard.keen = None;
        self.tracker.emit(cell, &packets::equipment(id, &[(1, &item)]));
        (mob.hoard.prize, mob.hoard.awe) = (item, AWE);
        self.world.touch(cell);
    }

    /// Admires its treasure, then makes up its mind. `true` as long as it is busy with that.
    pub fn marvel(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        if mob.hoard.awe == 0 {
            return false;
        }
        mob.halt();
        mob.hoard.awe -= 1;
        if mob.hoard.awe > 0 {
            return true;
        }
        let prize = self.let_go(entity, mob);
        if mob.baby() || self.data.item(prize.id).short_name() != "gold_ingot" {
            self.keep(entity, mob, prize);
            return true;
        }
        let Some(table) = self.data.named_loot("gameplay/piglin_bartering") else { return true };
        let goods = loot::draw(self.data, table, &LootContext::default(), &mut self.rng);
        let eyes = mob.eyes(entity.pos);
        let from = [eyes[0], eyes[1] - 0.3, eyes[2]];
        let to = self.nearest_player(entity.pos, WATCH, |_| true).map(|(pid, _)| self.players[pid].pos);
        let to = to.map_or_else(|| self.stroll_goal(entity.pos, 4, None), |to| [to[0], to[1] + 1.0, to[2]]);
        let away = distance(from, to).max(1e-6);
        self.tracker.emit(entity.cell, &packets::swing(entity.id, true, None));
        for drop in goods {
            let velocity = std::array::from_fn(|i| (to[i] - from[i]) / away * 0.3);
            self.spawn(Kind::Item { stack: ItemStack::from_drop(&drop), delay: 10 }, from, velocity);
        }
        true
    }

    fn let_go(&mut self, entity: &Entity, mob: &mut Mob) -> ItemStack {
        self.tracker.emit(entity.cell, &packets::equipment(entity.id, &[(1, &ItemStack::EMPTY)]));
        mob.hoard.awe = 0;
        std::mem::take(&mut mob.hoard.prize)
    }

    /// Where it would wear or hold this, if that is an improvement: plates 0 to 3, 4 is the hand
    fn upgrade(&self, mob: &Mob, item: &ItemStack) -> Option<usize> {
        let info = self.data.item(item.id);
        let name = info.short_name();
        let worn = ["_helmet", "_chestplate", "_leggings", "_boots"].iter().position(|end| name.ends_with(end));
        let slot = worn.unwrap_or(4);
        let old = if slot < 4 { &mob.hoard.plates[slot] } else { &mob.held };
        if old.is_empty() {
            return Some(slot);
        }
        let dear = |item: &ItemStack| {
            self.item_tagged(item, "piglin_loved") || !mob.baby() && self.item_tagged(item, "piglin_preferred_weapons")
        };
        let bound = old.enchantments().iter().any(|(name, _)| rc_data::short(name) == "binding_curse");
        if bound || dear(old) && !dear(item) {
            return None;
        }
        let known = self.data.item(old.id);
        let value =
            |info: &rc_data::Item| if slot < 4 { (info.armor, info.toughness) } else { (info.attack_damage, 0.0) };
        let better = value(info) > value(known) || value(info) == value(known) && item.damage() < old.damage();
        (better || dear(item) && !dear(old)).then_some(slot)
    }

    /// Puts on or takes into its hand what suits it and keeps everything else.
    fn keep(&mut self, entity: &Entity, mob: &mut Mob, item: ItemStack) {
        if item.is_empty() {
            return;
        }
        if let Some(slot) = self.upgrade(mob, &item) {
            self.equip_self(entity, mob, slot, item);
        } else if mob.baby() {
            // Children always want to hold the latest thing.
            let old = mob.held.clone();
            if self.item_tagged(&old, "piglin_loved") {
                self.pocket(entity, mob, old);
            } else if !old.is_empty() {
                self.scatter(entity.pos, old);
            }
            mob.held = ItemStack::EMPTY;
            self.equip_self(entity, mob, 4, item);
        } else {
            self.pocket(entity, mob, item);
        }
    }

    fn equip_self(&mut self, entity: &Entity, mob: &mut Mob, slot: usize, item: ItemStack) {
        self.tracker.emit(entity.cell, &packets::equipment(entity.id, &[([5, 4, 3, 2, 0][slot], &item)]));
        let place = if slot < 4 { &mut mob.hoard.plates[slot] } else { &mut mob.held };
        let old = std::mem::replace(place, item);
        let given = mob.hoard.gifts & 1 << slot != 0;
        if !old.is_empty() && (given || self.rng.f32() < 0.185) {
            self.scatter(entity.pos, old);
        }
        mob.hoard.gifts |= 1 << slot;
        mob.kept = true;
    }

    fn pocket(&mut self, entity: &Entity, mob: &mut Mob, mut item: ItemStack) {
        for known in &mut mob.hoard.bag {
            let most = known.max_stack();
            known.absorb(&mut item, most);
        }
        if item.is_empty() {
            return;
        }
        if mob.hoard.bag.len() < POCKETS {
            mob.hoard.bag.push(item);
        } else {
            self.scatter(entity.pos, item);
        }
    }

    /// A blow makes it forget its treasure. A gold ingot is lost that way.
    pub fn startle(&mut self, entity: &Entity, mob: &mut Mob, player: bool) {
        if player {
            mob.hoard.sulk = entity.age + SULK;
        }
        if !mob.hoard.prize.is_empty() {
            let prize = self.let_go(entity, mob);
            if mob.baby() || self.data.item(prize.id).short_name() != "gold_ingot" {
                self.keep(entity, mob, prize);
            }
        }
    }

    /// Would it pick this up?
    fn craves(&self, entity: &Entity, mob: &Mob, item: &ItemStack) -> bool {
        let tagged = |tag: &str| self.item_tagged(item, tag);
        if mob.baby() && tagged("ignored_by_piglin_babies")
            || tagged("piglin_repellents")
            || entity.age < mob.hoard.sulk && mob.target.is_some()
        {
            return false;
        }
        let (free, room) = (mob.hoard.prize.is_empty(), mob.hoard.has_room(item));
        match self.data.item(item.id).short_name() {
            "gold_ingot" => free,
            "gold_nugget" => room,
            _ if tagged("piglin_food") => entity.age >= mob.hoard.full && room,
            _ if tagged("piglin_loved") => free && room,
            _ => self.upgrade(mob, item).is_some(),
        }
    }

    /// Items on the ground, from the nearest to the farthest
    fn litter(&self, entity: &Entity, range: f64, fits: impl Fn(&ItemStack) -> bool) -> Vec<(f64, usize)> {
        let mut found = Vec::new();
        for (x, z) in (-1..=1).flat_map(|x| (-1..=1).map(move |z| (x, z))) {
            for index in self.tracker.entities(ChunkPos::new(entity.cell.x + x, entity.cell.z + z)) {
                let Some(other) = self.entities.get(*index) else { continue };
                let Kind::Item { stack, delay: 0 } = &other.kind else { continue };
                let away = distance(other.pos, entity.pos);
                if away <= range && fits(stack) {
                    found.push((away, *index));
                }
            }
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        found
    }

    /// Picks up what lies at its feet and runs after gold, even in the middle of a fight. `true` as long as
    /// it wants some.
    pub fn covet(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        if mob.species.name != "piglin" || !self.level.rules.mob_griefing {
            return false;
        }
        let clock = entity.age.wrapping_add(entity.id as u32);
        if clock.is_multiple_of(4) {
            let near = self.litter(entity, 1.9, |stack| self.craves(entity, mob, stack));
            if let Some((_, index)) = near.first() {
                self.seize(entity, mob, *index);
                return !mob.hoard.prize.is_empty();
            }
        }
        if entity.age < mob.hoard.sulk || mob.hoard.keen.is_some_and(|since| since > entity.age) {
            return false;
        }
        if !clock.is_multiple_of(10) {
            return mob.hoard.keen.is_some();
        }
        let eyes = mob.eyes(entity.pos);
        let near =
            self.litter(entity, GREED, |item| self.item_tagged(item, "piglin_loved") && self.craves(entity, mob, item));
        let near = near.into_iter().find_map(|(_, index)| {
            let pos = self.entities.get(index)?.pos;
            self.sees(eyes, [pos[0], pos[1] + 0.2, pos[2]]).then_some(pos)
        });
        let Some(to) = near else {
            mob.hoard.keen = None;
            return false;
        };
        let since = *mob.hoard.keen.get_or_insert(entity.age);
        if entity.age - since > PATIENCE {
            mob.hoard.keen = Some(entity.age + PATIENCE);
            return false;
        }
        self.go(entity, mob, to, 1.0);
        true
    }

    fn seize(&mut self, entity: &Entity, mob: &mut Mob, index: usize) {
        let Some(other) = self.entities.get_mut(index) else { return };
        let (id, cell) = (other.id, other.cell);
        let Kind::Item { stack, .. } = &mut other.kind else { return };
        let nugget = self.data.item(stack.id).short_name() == "gold_nugget";
        let taken = stack.split(if nugget { stack.count } else { 1 });
        let left = stack.count;
        let meta = other.metadata();
        self.tracker.emit(cell, &packets::take_item(id, entity.id, taken.count));
        if left > 0 {
            self.tracker.emit(cell, &meta);
            self.world.touch(cell);
        } else {
            self.remove_entity(index);
        }
        mob.halt();
        if self.item_tagged(&taken, "piglin_loved") {
            self.admire(entity.id, entity.cell, mob, taken);
        } else if self.item_tagged(&taken, "piglin_food") && entity.age >= mob.hoard.full {
            mob.hoard.full = entity.age + FULL;
        } else if let Some(slot) = self.upgrade(mob, &taken).filter(|_| !nugget) {
            self.equip_self(entity, mob, slot, taken);
        } else {
            self.pocket(entity, mob, taken);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_data::Rng;

    #[test]
    fn the_nether_gives_what_survival_needs() {
        let Some(data) = crate::circuits::game_data() else { return };
        let mut rng = Rng::new(11);
        let context = LootContext { by_player: true, ..LootContext::default() };
        for (source, goods) in [
            ("gameplay/piglin_bartering", &["ender_pearl", "string", "obsidian", "fire_charge"][..]),
            ("entities/blaze", &["blaze_rod"]),
            ("entities/ghast", &["ghast_tear", "gunpowder"]),
            ("entities/magma_cube", &["magma_cream"]),
            ("entities/wither_skeleton", &["wither_skeleton_skull", "coal", "bone"]),
            ("entities/hoglin", &["porkchop", "leather"]),
            ("entities/strider", &["string"]),
            ("chests/bastion_treasure", &["netherite_upgrade_smithing_template", "ancient_debris"]),
            ("chests/nether_bridge", &["saddle", "nether_wart"]),
        ] {
            let table = data.named_loot(source).unwrap_or_else(|| panic!("{source} is missing"));
            let context = LootContext { size: 2, ..context };
            let drawn: Vec<i32> =
                (0..2000).flat_map(|_| loot::draw(data, table, &context, &mut rng)).map(|drop| drop.item).collect();
            for item in goods {
                assert!(data.item_id(item).is_some_and(|id| drawn.contains(&id)), "{item} from {source}");
            }
        }
    }
}
