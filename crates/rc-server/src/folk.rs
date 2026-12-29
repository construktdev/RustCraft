//! Villagers and traders: professions, daily routine, reputation and trading.

use std::sync::OnceLock;

use rc_data::loot::{self, Drop, LootContext};
use rc_data::raw::{Amount, Modifier, Trade};
use rc_data::{GameData, Rng, data};
use rc_protocol::{BlockPos, Compound, Nbt, Uuid};
use rc_world::{ChunkPos, ItemStack};

use crate::entity::{Entity, Kind};
use crate::inventory::{self, Deal};
use crate::level::DAY;
use crate::mobs::{Mob, block_at, distance, facing};
use crate::motion::Aabb;
use crate::packets::{self, Meta, sound};
use crate::props::field;
use crate::server::Server;
use crate::species::{self, Species};
use crate::tame::{uuid_from, uuid_nbt};
use crate::world::Pid;

/// Workplaces in the order of the professions, `none` and `nitwit` have none.
const WORKPLACES: [&str; 15] = [
    "",
    "blast_furnace",
    "smoker",
    "cartography_table",
    "brewing_stand",
    "composter",
    "barrel",
    "fletching_table",
    "cauldron",
    "lectern",
    "stonecutter",
    "",
    "loom",
    "smithing_table",
    "grindstone",
];
const FARMER: i32 = 5;
const NITWIT: i32 = 11;
/// Marks of beds and bells next to the professions
const BED: u8 = 100;
const BELL: u8 = 101;
/// Experience a villager needs for each level
const STEPS: [i32; 5] = [0, 10, 70, 150, 250];
/// Villagers do not wander further than this from home.
const HOMELY: f64 = 40.0;
/// Portions of food a villager needs to have children
const PLENTY: i32 = 12;
const CHILDHOOD: i32 = 24_000;
/// Reputation: great and small misdeeds, great and small favors, trade
const WEIGHT: [i32; 5] = [-5, -1, 5, 1, 1];
const LIMIT: [i32; 5] = [100, 200, 20, 25, 25];
const DECAY: [i32; 5] = [10, 20, 0, 1, 2];
pub const MURDER: usize = 0;
pub const HARM: usize = 1;
const CURE: usize = 2;
const FAVOR: usize = 3;
const TRADING: usize = 4;

/// One line in the list of a merchant
#[derive(Clone, Debug)]
pub struct Offer {
    /// Item and basic price
    pub wants: (i32, i32),
    /// Potion the first item has to contain
    pub potion: Option<i32>,
    pub also: Option<(i32, i32)>,
    pub gives: ItemStack,
    pub uses: i32,
    pub limit: i32,
    pub experience: i32,
    /// How strongly demand and reputation change the price
    pub sway: f32,
    pub demand: i32,
    /// Discount or surcharge for whoever is trading right now
    pub special: i32,
}

impl Offer {
    /// What the first item costs at the moment
    pub fn price(&self) -> i32 {
        let base = self.wants.1;
        let demand = ((base * self.demand) as f32 * self.sway).floor().max(0.0) as i32;
        (base + demand + self.special).clamp(1, data().item(self.wants.0).max_stack.max(1).into())
    }

    pub fn takes(&self, item: &ItemStack) -> bool {
        let filled = self.potion.is_none_or(|kind| item.potion_kind() == Some(kind));
        !item.is_empty() && item.id == self.wants.0 && filled
    }

    pub fn pays(&self, one: &ItemStack, two: &ItemStack) -> bool {
        let second = match self.also {
            Some((id, count)) => two.id == id && two.count >= count,
            None => two.is_empty(),
        };
        self.takes(one) && one.count >= self.price() && second
    }

    /// Nobody is served an explorer map whose destination is still being looked for.
    pub fn sold_out(&self) -> bool {
        self.uses >= self.limit || self.vague()
    }

    /// An explorer map without a destination
    pub fn vague(&self) -> bool {
        self.gives.map().is_none() && data().chart(self.gives.id).is_some()
    }

    /// Rolls an offer. `None` if nothing came of it, such as an enchantment.
    pub fn roll(data: &GameData, trade: &Trade, rng: &mut Rng) -> Option<Self> {
        let mut levels = 0;
        let modifiers = trade.modifiers.iter().cloned().map(|modifier| match modifier {
            Modifier::EnchantLevels(kinds, Amount::Uniform(low, high)) => {
                levels = low as i32 + rng.below((high - low) as u32 + 1) as i32;
                Modifier::EnchantLevels(kinds, Amount::Constant(levels as f32))
            }
            other => other,
        });
        let modifiers: Vec<Modifier> = modifiers.collect();
        let mut drop = Drop { item: trade.gives.0, count: trade.gives.1, ..Drop::default() };
        loot::refine(data, &modifiers, rng, &mut drop);
        if trade.enchanted && drop.enchantments.is_empty() && drop.color.is_none() {
            return None;
        }
        let mut price = trade.wants.1;
        if let Some(costly) = &trade.surcharge {
            price += levels;
            for (kind, level) in drop.enchantments.iter().filter(|_| levels == 0) {
                let cost = 2 + rng.below(5 + *level as u32 * 10) as i32 + 3 * level;
                price += if costly.contains(kind) { cost * 2 } else { cost };
            }
        }
        Some(Self {
            wants: (trade.wants.0, price.clamp(1, 64)),
            potion: trade.potion,
            also: trade.also,
            gives: ItemStack::from_drop(&drop),
            uses: 0,
            limit: trade.uses,
            experience: trade.experience,
            sway: trade.sway,
            demand: 0,
            special: 0,
        })
    }

    fn store(&self) -> Nbt {
        let stack = |(id, count): (i32, i32)| ItemStack::new(id, count).to_nbt();
        let mut tag = Compound::new()
            .with("buy", stack(self.wants))
            .with("sell", self.gives.to_nbt())
            .with("uses", self.uses)
            .with("maxUses", self.limit)
            .with("xp", self.experience)
            .with("priceMultiplier", self.sway)
            .with("demand", self.demand);
        if let Some(also) = self.also {
            tag.put("buyB", stack(also));
        }
        if let Some(potion) = self.potion {
            tag.put("Potion", potion);
        }
        Nbt::Compound(tag)
    }

    fn restore(tag: &Nbt) -> Option<Self> {
        let tag = tag.as_compound()?;
        let stack = |key: &str| {
            let item = ItemStack::from_nbt(tag.compound(key)?);
            (!item.is_empty()).then_some(item)
        };
        let int = |key: &str, other: i32| tag.int(key).map_or(other, |v| v as i32);
        let wants = stack("buy")?;
        Some(Self {
            wants: (wants.id, wants.count),
            potion: tag.int("Potion").map(|v| v as i32),
            also: stack("buyB").map(|item| (item.id, item.count)),
            gives: stack("sell")?,
            uses: int("uses", 0),
            limit: int("maxUses", 4),
            experience: int("xp", 1),
            sway: tag.double("priceMultiplier").unwrap_or(0.05) as f32,
            demand: int("demand", 0),
            special: 0,
        })
    }
}

/// Everything that makes a villager or a trader a person
#[derive(Clone, Default)]
pub struct Folk {
    pub level: i32,
    pub experience: i32,
    pub offers: Vec<Offer>,
    /// Workplace, bed and meeting point
    pub job: Option<BlockPos>,
    pub bed: Option<BlockPos>,
    pub bell: Option<BlockPos>,
    /// What it thinks of players
    renown: Vec<(Uuid, [i32; 5])>,
    /// Restocks today, the time of the last one and the current day
    restocks: i32,
    restocked: i64,
    day: i64,
    pub food: i32,
    pub asleep: bool,
    /// Ticks until it goes up a level after trading
    promotion: i32,
    /// Ticks for which it shakes its head
    unhappy: i32,
    /// Ticks until the next present for a hero
    gift: i32,
    /// Ticks until a zombie villager is cured, and by whom
    cure: i32,
    healer: Option<Uuid>,
    /// Ticks left to stay, only for wandering traders
    pub stay: i32,
    pub hidden: bool,
}

/// What villagers do at this time
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Work,
    Meet,
    Rest,
}

fn phase(clock: i64, child: bool) -> Phase {
    match clock.rem_euclid(DAY) {
        12_000.. => Phase::Rest,
        2000..9000 if !child => Phase::Work,
        9000..11_000 if !child => Phase::Meet,
        _ => Phase::Idle,
    }
}

/// Profession for which each block state is a workplace, or [`BED`] and [`BELL`]
fn places() -> &'static [u8] {
    static PLACES: OnceLock<Vec<u8>> = OnceLock::new();
    PLACES.get_or_init(|| {
        let data = data();
        let kind = |state: u16| {
            let name = data.block(state).short_name();
            if name.ends_with("_bed") && data.prop(state, "part") == Some("head") {
                return BED;
            }
            if name == "bell" {
                return BELL;
            }
            let name = if name.ends_with("cauldron") { "cauldron" } else { name };
            WORKPLACES.iter().position(|place| *place == name).unwrap_or(0) as u8
        };
        (0..data.block_of.len()).map(|state| kind(state as u16)).collect()
    })
}

fn center(pos: BlockPos) -> [f64; 3] {
    [f64::from(pos.x) + 0.5, f64::from(pos.y), f64::from(pos.z) + 0.5]
}

fn portions(item: &str) -> i32 {
    match item {
        "bread" => 4,
        "potato" | "carrot" | "beetroot" => 1,
        _ => 0,
    }
}

impl Folk {
    pub fn new(species: &Species) -> Option<Box<Self>> {
        let known = matches!(species.name, "villager" | "zombie_villager" | "wandering_trader");
        known.then(|| Box::new(Self { level: 1, ..Self::default() }))
    }

    pub fn store(&self, tag: &mut Compound) {
        let place = |pos: BlockPos| Nbt::IntArray(vec![pos.x, pos.y, pos.z]);
        tag.put("FolkLevel", self.level).put("Xp", self.experience).put("FoodLevel", self.food);
        tag.put("Offers", Nbt::List(self.offers.iter().map(Offer::store).collect()));
        tag.put("RestocksToday", self.restocks).put("LastRestock", self.restocked).put("Day", self.day);
        for (key, pos) in [("Job", self.job), ("Bed", self.bed), ("Bell", self.bell)] {
            if let Some(pos) = pos {
                tag.put(key, place(pos));
            }
        }
        let renown = self.renown.iter().map(|(who, values)| {
            let known = Compound::new().with("Target", uuid_nbt(*who)).with("Values", Nbt::IntArray(values.to_vec()));
            Nbt::Compound(known)
        });
        tag.put("Gossips", Nbt::List(renown.collect()));
        tag.put("DespawnDelay", self.stay).put("ConversionTime", self.cure);
        if let Some(healer) = self.healer {
            tag.put("ConversionPlayer", uuid_nbt(healer));
        }
    }

    pub fn restore(&mut self, tag: &Compound) {
        let int = |key: &str| tag.int(key).map(|v| v as i32);
        let place = |key: &str| match tag.get(key) {
            Some(Nbt::IntArray(at)) if at.len() == 3 => Some(BlockPos::new(at[0], at[1], at[2])),
            _ => None,
        };
        let foreign = tag.compound("VillagerData").and_then(|own| own.int("level"));
        self.level = int("FolkLevel").or(foreign.map(|v| v as i32)).unwrap_or(1).clamp(1, 5);
        self.experience = int("Xp").unwrap_or(0);
        self.food = int("FoodLevel").unwrap_or(0);
        self.offers = tag.list("Offers").unwrap_or_default().iter().filter_map(Offer::restore).collect();
        self.restocks = int("RestocksToday").unwrap_or(0);
        self.restocked = tag.int("LastRestock").unwrap_or(0);
        self.day = tag.int("Day").unwrap_or(0);
        (self.job, self.bed, self.bell) = (place("Job"), place("Bed"), place("Bell"));
        self.stay = int("DespawnDelay").unwrap_or(0);
        self.cure = int("ConversionTime").unwrap_or(0).max(0);
        self.healer = uuid_from(tag.get("ConversionPlayer"));
        for known in tag.list("Gossips").unwrap_or_default().iter().filter_map(Nbt::as_compound) {
            if let (Some(who), Some(Nbt::IntArray(values))) = (uuid_from(known.get("Target")), known.get("Values"))
                && let Ok(values) = <[i32; 5]>::try_from(&values[..])
            {
                self.renown.push((who, values));
            }
        }
    }

    pub fn remember(&mut self, who: Uuid, kind: usize, amount: i32) {
        let known = match self.renown.iter().position(|(id, _)| *id == who) {
            Some(index) => index,
            None => {
                self.renown.push((who, [0; 5]));
                self.renown.len() - 1
            }
        };
        let value = &mut self.renown[known].1[kind];
        *value = (*value + amount).min(LIMIT[kind]);
    }

    /// Reputation of a player with this villager
    pub fn opinion(&self, who: Uuid) -> i32 {
        let known = self.renown.iter().find(|(id, _)| *id == who);
        known.map_or(0, |(_, values)| values.iter().zip(WEIGHT).map(|(value, weight)| value * weight).sum())
    }

    fn forget(&mut self) {
        for (_, values) in &mut self.renown {
            for (value, decay) in values.iter_mut().zip(DECAY) {
                *value = (*value - decay).max(0);
            }
        }
        self.renown.retain(|(_, values)| values.iter().any(|v| *v > 0));
    }

    /// Fills the shelves. What sold well becomes more expensive.
    fn restock(&mut self) {
        for offer in &mut self.offers {
            offer.demand += 2 * offer.uses - offer.limit;
            offer.uses = 0;
        }
        self.restocks += 1;
    }
}

impl Mob {
    fn profession(&self) -> i32 {
        self.look >> 8 & 0xFF
    }

    fn employ(&mut self, profession: i32) {
        self.look = self.look & 0xFF | profession << 8;
        self.dirty = true;
    }

    pub fn asleep(&self) -> bool {
        self.folk.as_ref().is_some_and(|folk| folk.asleep)
    }

    pub fn folk_fields(&self, mut meta: Meta) -> Meta {
        let Some(folk) = &self.folk else { return meta };
        if self.species.name == "zombie_villager" {
            if let Some(index) = field("ZombieVillager.DATA_CONVERTING_ID", 8) {
                meta = meta.boolean(index, folk.cure > 0);
            }
            return meta;
        }
        if let Some(index) = field("AbstractVillager.DATA_UNHAPPY_COUNTER", 1) {
            meta = meta.varint(index, folk.unhappy);
        }
        if let Some(index) = field("LivingEntity.SLEEPING_POS_ID", 11) {
            meta = meta.optional_position(index, folk.bed.filter(|_| folk.asleep));
        }
        meta.pose(if folk.asleep { 2 } else { 0 })
    }
}

impl Server {
    // ---- Offers ----------------------------------------------------------------------

    /// Adds offers from this collection.
    fn stock_up(&mut self, mob: &mut Mob, set: &str) {
        let Some(set) = self.data.trades.get(set) else { return };
        let home = self.data.registry_name("minecraft:villager_type", mob.look & 0xFF).map_or("", rc_data::short);
        let mut trades: Vec<&Trade> = set.trades.iter().filter(|trade| trade.lives_in(home)).collect();
        let Some(folk) = &mut mob.folk else { return };
        let mut missing = set.amount;
        while missing > 0 && !trades.is_empty() {
            let trade = trades.swap_remove(self.rng.below(trades.len() as u32) as usize);
            if let Some(offer) = Offer::roll(self.data, trade, &mut self.rng) {
                folk.offers.push(offer);
                missing -= 1;
            }
        }
    }

    /// The search for the destination of an explorer map is over. Without one, the cartographer
    /// offers something else from the same level.
    pub fn stock_map(&mut self, id: i32, map: i32, found: Option<ItemStack>) {
        let Some(index) = self.entities.by_id(id) else { return };
        let Some(entity) = self.entities.get_mut(index) else { return };
        let Kind::Mob(mob) = &mut entity.kind else { return };
        let look = mob.look & 0xFF;
        let Some(folk) = &mut mob.folk else { return };
        let vague = |offer: &Offer| offer.gives.id == map && offer.vague();
        let Some(place) = folk.offers.iter().position(vague) else { return };
        if let Some(item) = found {
            folk.offers[place].gives = item;
        } else {
            let home = self.data.registry_name("minecraft:villager_type", look).map_or("", rc_data::short);
            let set = self.data.trades.values().find(|set| set.trades.iter().any(|trade| trade.gives.0 == map));
            let fresh = |trade: &&Trade| {
                let same = |offer: &Offer| (offer.gives.id, offer.wants.0) == (trade.gives.0, trade.wants.0);
                trade.lives_in(home) && trade.gives.0 != map && !folk.offers.iter().any(same)
            };
            let trades: Vec<&Trade> = set.into_iter().flat_map(|set| &set.trades).filter(fresh).collect();
            let pick = (!trades.is_empty()).then(|| trades[self.rng.below(trades.len() as u32) as usize]);
            match pick.and_then(|trade| Offer::roll(self.data, trade, &mut self.rng)) {
                Some(offer) => folk.offers[place] = offer,
                None => _ = folk.offers.remove(place),
            }
        }
        let cell = entity.cell;
        self.world.touch(cell);
        if let Some(pid) = self.customer(id) {
            self.show_offers(pid);
        }
    }

    /// Makes sure that whoever has something to sell also knows what.
    pub fn take_stock(&mut self, mob: &mut Mob) {
        let (kind, level) = (mob.profession(), mob.folk.as_ref().map_or(1, |folk| folk.level));
        if mob.folk.as_ref().is_none_or(|folk| !folk.offers.is_empty()) {
            return;
        }
        if mob.species.name == "wandering_trader" {
            for set in ["buying", "common", "uncommon"] {
                self.stock_up(mob, &format!("wandering_trader/{set}"));
            }
        } else if let Some(name) = self.data.registry_name("minecraft:villager_profession", kind) {
            for level in 1..=level {
                self.stock_up(mob, &format!("{}/level_{level}", rc_data::short(name)));
            }
        }
    }

    /// Player whose trading window shows this entity
    fn customer(&self, id: i32) -> Option<Pid> {
        let trades = |w: &inventory::Window| w.kind == inventory::Kind::Trade && w.host == Some(id);
        self.players.locals().find(|(_, p)| p.window.as_ref().is_some_and(trades)).map(|(pid, _)| pid)
    }

    /// A player talks to a villager or uses something on a zombie villager.
    pub fn greet(&mut self, pid: Pid, index: usize, offhand: bool) -> bool {
        let item = self.data.item(self.players[pid].hand(offhand).id).short_name();
        let known = matches!(self.entities.get(index).map(|e| &e.kind), Some(Kind::Mob(mob)) if mob.folk.is_some());
        let Some(mut entity) = known.then(|| self.entities.take(index)).flatten() else { return false };
        let Kind::Mob(mob) = &mut entity.kind else { return false };
        let undead = mob.species.name == "zombie_villager";
        let mut opens = false;
        if undead {
            let healer = self.players[pid].profile.id;
            let ticks = 3600 + self.rng.below(2401) as i32;
            let heals = item == "golden_apple" && mob.weak > 0;
            if let Some(folk) = mob.folk.as_mut().filter(|folk| heals && folk.cure == 0) {
                (folk.cure, folk.healer) = (ticks, Some(healer));
                (mob.kept, mob.dirty) = (true, true);
                self.consume(pid, offhand);
                self.sound("entity.zombie_villager.cure", sound::HOSTILE, entity.pos, 1.0, 1.0);
            }
        } else if !offhand && item != "villager_spawn_egg" && !self.players[pid].sneaking {
            self.take_stock(mob);
            let idle = mob.baby() || mob.asleep() || mob.folk.as_ref().is_none_or(|folk| folk.offers.is_empty());
            let busy = self.customer(entity.id).is_some_and(|other| other != pid);
            if idle {
                if let Some(folk) = &mut mob.folk {
                    folk.unhappy = 40;
                }
                mob.dirty = true;
                self.talk("no", mob, entity.pos);
            }
            opens = !idle && !busy;
        }
        if std::mem::take(&mut mob.dirty) {
            let meta = mob.metadata(entity.id);
            self.tracker.emit(entity.cell, &meta);
            self.world.touch(entity.cell);
        }
        let (id, trader) = (entity.id, mob.species.name == "wandering_trader");
        let title = if trader || mob.profession() == 0 {
            format!("entity.minecraft.{}", mob.species.name)
        } else {
            let name = self.data.registry_name("minecraft:villager_profession", mob.profession());
            format!("entity.minecraft.villager.{}", name.map_or("none", rc_data::short))
        };
        self.entities.put(index, entity);
        if opens {
            let table = vec![ItemStack::EMPTY; 3];
            self.show_window(pid, inventory::Kind::Trade, &title, Some(id), table);
            self.show_offers(pid);
        }
        !undead || item == "golden_apple"
    }

    fn talk(&mut self, word: &str, mob: &Mob, pos: [f64; 3]) {
        let who = if mob.species.name == "wandering_trader" { "wandering_trader" } else { "villager" };
        self.mob_sound(&format!("entity.{who}.{word}"), mob, pos);
    }

    /// What the merchant in the open window offers this player
    pub fn deal(&self, pid: Pid) -> Deal {
        let player = &self.players[pid];
        let Some(window) = player.window.as_ref().filter(|w| w.kind == inventory::Kind::Trade) else {
            return Deal::default();
        };
        let entity = window.host.and_then(|id| self.entities.get(self.entities.by_id(id)?));
        let Some(Kind::Mob(mob)) = entity.map(|e| &e.kind) else { return Deal::default() };
        let Some(folk) = &mob.folk else { return Deal::default() };
        let opinion = folk.opinion(player.profile.id);
        let hero = player.effects.level("hero_of_the_village");
        let settled = mob.species.name == "villager";
        let mut offers = folk.offers.clone();
        for offer in offers.iter_mut().filter(|_| settled) {
            offer.special = -(opinion as f32 * offer.sway).floor() as i32;
            if hero > 0 {
                let share = 0.3 + 0.0625 * f64::from(hero - 1);
                offer.special -= ((share * f64::from(offer.wants.1)).floor() as i32).max(1);
            }
        }
        Deal { offers, choice: window.choice, ..Deal::default() }
    }

    fn show_offers(&mut self, pid: Pid) {
        let deal = self.deal(pid);
        let Some(window) = &self.players[pid].window else { return };
        let entity = window.host.and_then(|id| self.entities.get(self.entities.by_id(id)?));
        let Some(Kind::Mob(mob)) = entity.map(|e| &e.kind) else { return };
        let Some(folk) = &mob.folk else { return };
        let settled = mob.species.name == "villager";
        let packet = packets::merchant_offers(window.id, &deal.offers, folk.level, folk.experience, settled);
        self.players[pid].out.send(packet);
    }

    /// A trade went through.
    pub fn conclude(&mut self, pid: Pid, offer: usize) {
        let Some(id) = self.players[pid].window.as_ref().and_then(|w| w.host) else { return };
        let Some(index) = self.entities.by_id(id) else { return };
        let who = self.players[pid].profile.id;
        let Some(entity) = self.entities.get_mut(index) else { return };
        let (pos, cell) = (entity.pos, entity.cell);
        let Kind::Mob(mob) = &mut entity.kind else { return };
        let settled = mob.species.name == "villager";
        let Some(folk) = &mut mob.folk else { return };
        let Some(sold) = folk.offers.get_mut(offer) else { return };
        sold.uses += 1;
        let earned = sold.experience;
        folk.remember(who, TRADING, 2);
        let mut reward = 3 + self.rng.below(4) as i32;
        if settled {
            folk.experience += earned;
            if folk.level < 5 && folk.experience >= STEPS[folk.level as usize] && folk.promotion == 0 {
                folk.promotion = 40;
                reward += 5;
            }
        }
        let voice = if settled { "entity.villager.yes" } else { "entity.wandering_trader.yes" };
        mob.kept = true;
        self.sound(voice, sound::NEUTRAL, pos, 1.0, 1.0);
        self.world.touch(cell);
        self.give_experience(pid, reward);
        self.show_offers(pid);
    }

    // ---- Everyday life ---------------------------------------------------------------

    /// What happens regardless of time and place. `false` if it is gone afterwards.
    pub fn grow_old(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        let trader = mob.species.name == "wandering_trader";
        let settled = mob.species.name == "villager";
        let customer = self.customer(entity.id);
        let (clock, baby) = (self.level.clock, mob.baby());
        let Some(folk) = &mut mob.folk else { return true };
        if folk.unhappy > 0 {
            folk.unhappy -= 1;
            mob.dirty |= folk.unhappy == 0;
        }
        if trader {
            if folk.stay > 0 && customer.is_none() {
                folk.stay -= 1;
                if folk.stay == 0 {
                    self.take_leave(entity.id);
                    return false;
                }
            }
            // At night they drink themselves invisible, in the morning milk brings them back.
            let night = !self.level.is_day();
            if folk.hidden != night {
                folk.hidden = night;
                mob.dirty = true;
                let word = if night { "drink_potion" } else { "drink_milk" };
                self.talk(word, mob, entity.pos);
            }
            return true;
        }
        if !settled {
            if folk.cure > 0 {
                folk.cure -= 1;
                if folk.cure == 0 {
                    self.heal(entity, mob);
                    return false;
                }
            }
            return true;
        }
        if entity.age.is_multiple_of(20) {
            self.draft_wares(entity.id, crate::mobs::block_at(entity.pos), &folk.offers);
        }
        let day = clock.div_euclid(DAY);
        if folk.day != day {
            (folk.day, folk.restocks) = (day, 0);
            folk.forget();
        }
        if folk.promotion > 0 && customer.is_none() {
            folk.promotion -= 1;
            if folk.promotion == 0 {
                folk.level += 1;
                let level = folk.level;
                mob.dirty = true;
                mob.health = mob.max_health();
                if let Some(name) = self.data.registry_name("minecraft:villager_profession", mob.profession()) {
                    self.stock_up(mob, &format!("{}/level_{level}", rc_data::short(name)));
                }
                self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 14));
            }
        }
        let clock = entity.age.wrapping_add(entity.id as u32);
        if clock.is_multiple_of(20) {
            self.reward_heroes(entity, mob);
        }
        if clock.is_multiple_of(10) && !baby {
            self.gather_food(entity, mob);
        }
        if clock.is_multiple_of(600) && !baby {
            self.call_golem(entity, mob);
        }
        true
    }

    /// Turns a creature into another one that keeps its memories.
    pub fn reshape(&mut self, pos: [f64; 3], mob: &Mob, name: &str) -> Option<usize> {
        let mut other = Mob::new(species::by_name(name)?, &mut self.rng);
        (other.look, other.growth, other.head) = (mob.look, mob.growth, mob.head);
        (other.name, other.folk, other.kept) = (mob.name.clone(), other.folk.and(mob.folk.clone()), true);
        if let Some(folk) = &mut other.folk {
            (folk.asleep, folk.cure) = (false, 0);
        }
        self.release_mob(other, pos, [0.0; 3], mob.head)
    }

    fn heal(&mut self, entity: &Entity, mob: &Mob) {
        let healer = mob.folk.as_ref().and_then(|folk| folk.healer);
        let Some(index) = self.reshape(entity.pos, mob, "villager") else { return };
        if let Some(Kind::Mob(cured)) = self.entities.get_mut(index).map(|e| &mut e.kind)
            && let Some(folk) = &mut cured.folk
            && let Some(healer) = healer
        {
            folk.remember(healer, CURE, 20);
            folk.remember(healer, FAVOR, 25);
            folk.healer = None;
        }
        self.sound("entity.zombie_villager.converted", sound::HOSTILE, entity.pos, 1.0, 1.0);
    }

    /// Zombies turn some of their victims into their own kind.
    pub fn infect(&mut self, index: usize) {
        let chance = match self.level.difficulty {
            0 | 1 => 0,
            2 => 50,
            _ => 100,
        };
        let fresh = |e: &Entity| matches!(&e.kind, Kind::Mob(m) if m.dying == 1 && m.species.name == "villager");
        if !self.entities.get(index).is_some_and(fresh) || self.rng.below(100) >= chance {
            return;
        }
        let Some(mut entity) = self.entities.take(index) else { return };
        if let Kind::Mob(mob) = &mut entity.kind {
            mob.dying = crate::mobs::DYING;
            self.reshape(entity.pos, mob, "zombie_villager");
        }
        let pos = entity.pos;
        self.entities.put(index, entity);
        self.sound("entity.zombie.infect", sound::HOSTILE, pos, 2.0, 1.0);
    }

    /// Witnesses remember who hurt or killed one of them.
    pub fn accuse(&mut self, entity: &Entity, mob: &mut Mob, pid: Pid, dead: bool) {
        if mob.species.name != "villager" {
            return;
        }
        let who = self.players[pid].profile.id;
        if let Some(folk) = &mut mob.folk {
            folk.remember(who, HARM, 25);
        }
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 13));
        if !dead {
            return;
        }
        for index in self.mobs_near(mob.body(entity.pos).grown([16.0, 8.0, 16.0])) {
            if let Some(Kind::Mob(other)) = self.entities.get_mut(index).map(|e| &mut e.kind)
                && let Some(folk) = &mut other.folk
            {
                folk.remember(who, MURDER, 25);
            }
        }
    }

    fn reward_heroes(&mut self, entity: &Entity, mob: &mut Mob) {
        let hero = |p: &crate::player::Player| p.effects.level("hero_of_the_village") > 0 && p.present();
        let Some((pid, _)) = self.nearest_player(entity.pos, 5.0, hero) else { return };
        let (profession, baby) = (mob.profession(), mob.baby());
        let Some(folk) = &mut mob.folk else { return };
        folk.gift -= 20;
        if folk.gift > 0 || folk.asleep {
            return;
        }
        folk.gift = 600 + self.rng.below(6001) as i32;
        let name = self.data.registry_name("minecraft:villager_profession", profession).map_or("none", rc_data::short);
        let name = match name {
            _ if baby => "baby",
            "none" | "nitwit" => "unemployed",
            name => name,
        };
        let Some(table) = self.data.named_loot(&format!("gameplay/hero_of_the_village/{name}_gift")) else { return };
        let to = self.players[pid].pos;
        mob.gaze = Some((self.players[pid].eyes(), 40));
        let away = distance(to, entity.pos).max(0.1);
        let toss = [(to[0] - entity.pos[0]) / away * 0.3, 0.2, (to[2] - entity.pos[2]) / away * 0.3];
        for drop in loot::draw(self.data, table, &LootContext::default(), &mut self.rng) {
            let item = Kind::Item { stack: ItemStack::from_drop(&drop), delay: 10 };
            self.spawn(item, mob.eyes(entity.pos), toss);
        }
    }

    /// Picks up food that lies around.
    fn gather_food(&mut self, entity: &Entity, mob: &mut Mob) {
        let body = mob.body(entity.pos).grown([1.0, 0.5, 1.0]);
        if !self.level.rules.mob_griefing || mob.folk.as_ref().is_none_or(|folk| folk.food >= 4 * PLENTY) {
            return;
        }
        for index in self.tracker.entities(entity.cell).to_vec() {
            let Some(other) = self.entities.get(index) else { continue };
            let Kind::Item { stack, .. } = &other.kind else { continue };
            let worth = portions(self.data.item(stack.id).short_name()) * stack.count;
            if worth == 0 || !body.touches(&other.body()) || other.age < 10 {
                continue;
            }
            let (id, count) = (other.id, stack.count);
            if let Some(folk) = &mut mob.folk {
                folk.food += worth;
            }
            self.tracker.emit(entity.cell, &packets::take_item(id, entity.id, count));
            self.remove_entity(index);
        }
    }

    /// Enough villagers together call for a protector.
    fn call_golem(&mut self, entity: &Entity, mob: &Mob) {
        let rested = |other: &Mob| other.species.name == "villager" && !other.baby();
        let near = self.mobs_near(mob.body(entity.pos).grown([16.0, 8.0, 16.0]));
        let mut neighbors = 1;
        for index in near {
            let Some(Kind::Mob(other)) = self.entities.get(index).map(|e| &e.kind) else { continue };
            if other.species.name == "iron_golem" {
                return;
            }
            neighbors += i32::from(rested(other));
        }
        let homely = mob.folk.as_ref().is_some_and(|folk| folk.bed.is_some());
        if neighbors < 5 || !homely || self.rng.below(5) != 0 {
            return;
        }
        if let Some(golem) = species::by_name("iron_golem")
            && let Some(spot) = self.spot_near(entity.pos, (2, 8), (golem.width, golem.height))
        {
            self.spawn_mob(golem, spot, |golem| golem.kept = true);
        }
    }

    /// Firm, free ground within this distance
    pub fn spot_near(&mut self, pos: [f64; 3], (near, far): (i32, i32), size: (f64, f64)) -> Option<[f64; 3]> {
        for _ in 0..10 {
            let (sin, cos) = (self.rng.f64() * std::f64::consts::TAU).sin_cos();
            let reach = f64::from(near) + self.rng.f64() * f64::from(far - near);
            let (x, z) = ((pos[0] + sin * reach).floor() + 0.5, (pos[2] + cos * reach).floor() + 0.5);
            if !self.world.is_loaded(ChunkPos::at(x, z)) {
                continue;
            }
            for rise in [0, 1, -1, 2, -2, 3, -3, 4, -4, 5, -5, 6, -6] {
                let block = block_at([x, pos[1] + 0.1, z]).offset(0, rise, 0);
                let under = self.world.block(block.offset(0, -1, 0));
                let firm =
                    self.data.collision(under).iter().any(|b| b[4] >= 1.0) && !self.tables.of(self.data, under).leaves;
                let dry = self.data.fluid[usize::from(self.world.block(block))] == 0;
                let spot = [x, f64::from(block.y), z];
                if firm && dry && !self.world.collides(Aabb::standing([x, spot[1] + 1e-3, z], size.0, size.1)) {
                    return Some(spot);
                }
            }
        }
        None
    }

    /// Is this place already taken by someone else?
    fn claimed(&self, pos: BlockPos, own: i32, bed: bool) -> bool {
        let near = Aabb::standing(center(pos), 0.0, 0.0).grown([48.0, 24.0, 48.0]);
        self.mobs_near(near).into_iter().filter_map(|i| self.entities.get(i)).any(|e| {
            let Kind::Mob(mob) = &e.kind else { return false };
            let theirs = mob.folk.as_ref().and_then(|folk| if bed { folk.bed } else { folk.job });
            e.id != own && theirs == Some(pos)
        })
    }

    /// Free workplaces, beds and bells in the area
    fn survey(&self, from: BlockPos, own: i32, wants: impl Fn(u8) -> bool) -> Vec<(u8, BlockPos)> {
        let places = places();
        let mut out = Vec::new();
        for x in -20..=20 {
            for z in -20..=20 {
                if !self.world.is_loaded(ChunkPos::of(from.offset(x, 0, z))) {
                    continue;
                }
                for y in -5..=5 {
                    let pos = from.offset(x, y, z);
                    let kind = places[usize::from(self.world.block(pos))];
                    if kind != 0 && wants(kind) && (kind == BELL || !self.claimed(pos, own, kind == BED)) {
                        out.push((kind, pos));
                    }
                }
            }
        }
        out
    }

    /// Looks after home and work now and then.
    fn settle_in(&mut self, entity: &Entity, mob: &mut Mob) {
        let places = places();
        let here = block_at(entity.pos);
        let profession = mob.profession();
        let (baby, loaded) = (mob.baby(), |pos: BlockPos| self.world.is_loaded(ChunkPos::of(pos)));
        let kind = |pos: BlockPos| places[usize::from(self.world.block(pos))];
        let Some(folk) = &mut mob.folk else { return };
        for (place, fits) in [(&mut folk.bed, BED), (&mut folk.bell, BELL)] {
            place.take_if(|pos| loaded(*pos) && kind(*pos) != fits);
        }
        let works = |found: u8| found < BED && (profession == 0 || i32::from(found) == profession);
        folk.job.take_if(|pos| loaded(*pos) && !(kind(*pos) != 0 && works(kind(*pos))));
        let green = folk.experience == 0 && folk.level == 1;
        let (jobless, homeless, lost) = (folk.job.is_none(), folk.bed.is_none(), folk.bell.is_none());
        if jobless && green && profession != 0 && profession != NITWIT {
            // Without a workplace and experience it starts over.
            folk.offers.clear();
            mob.employ(0);
            return;
        }
        let seeks = jobless && !baby && profession != NITWIT;
        if !(seeks || homeless || lost) {
            return;
        }
        let found = self.survey(here, entity.id, |kind| match kind {
            BED => homeless,
            BELL => lost,
            kind => seeks && works(kind),
        });
        let mut pick = |fits: &dyn Fn(u8) -> bool| {
            let fitting: Vec<BlockPos> = found.iter().filter(|(kind, _)| fits(*kind)).map(|(_, pos)| *pos).collect();
            (!fitting.is_empty()).then(|| fitting[self.rng.below(fitting.len() as u32) as usize])
        };
        let (bed, bell, job) = (pick(&|kind| kind == BED), pick(&|kind| kind == BELL), pick(&|kind| kind < BED));
        let Some(folk) = &mut mob.folk else { return };
        folk.bed = folk.bed.or(bed);
        folk.bell = folk.bell.or(bell);
        folk.job = folk.job.or(job.filter(|_| seeks));
        self.world.touch(entity.cell);
    }

    /// Lies in bed until morning.
    pub fn slumber(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        let rest = phase(self.level.clock, mob.baby()) == Phase::Rest;
        let Some(folk) = mob.folk.as_mut().filter(|folk| folk.asleep) else { return false };
        let bed = folk.bed.filter(|pos| places()[usize::from(self.world.block(*pos))] == BED);
        if let Some(bed) = bed.filter(|_| rest && mob.panic == 0 && mob.target.is_none()) {
            let [x, y, z] = center(bed);
            entity.pos = [x, y + 0.5625, z];
            mob.halt();
            return true;
        }
        folk.asleep = false;
        mob.dirty = true;
        if let Some(bed) = bed {
            self.occupy(bed, false);
            if let Some(spot) = self.spot_near(entity.pos, (1, 2), (0.6, 1.95)) {
                entity.pos = spot;
            }
        }
        false
    }

    fn occupy(&mut self, bed: BlockPos, taken: bool) {
        let state = self.world.block(bed);
        let new = self.data.with(state, "occupied", if taken { "true" } else { "false" });
        if new != state {
            self.world.set(bed, new);
        }
    }

    /// The routine of the day. `true` if it knows what to do.
    pub fn dwell(&mut self, entity: &mut Entity, mob: &mut Mob) -> bool {
        if let Some(pid) = self.customer(entity.id) {
            mob.halt();
            mob.gaze = Some((self.players[pid].eyes(), 10));
            return true;
        }
        if mob.species.name != "villager" {
            return false;
        }
        let clock = entity.age.wrapping_add(entity.id as u32);
        let settled = mob.folk.as_ref().is_some_and(|folk| folk.job.is_some() && folk.bed.is_some());
        if clock.is_multiple_of(if settled { 200 } else { 60 }) {
            self.settle_in(entity, mob);
        }
        let profession = mob.profession();
        let Some(folk) = &mob.folk else { return false };
        let (job, bed, bell, food) = (folk.job, folk.bed, folk.bell, folk.food);
        let away = |pos: BlockPos| distance(center(pos), entity.pos);
        // Whoever has no profession yet walks to their new workplace first.
        if let Some(job) = job.filter(|_| profession == 0 && !mob.baby()) {
            if away(job) < 2.5 {
                mob.employ(i32::from(places()[usize::from(self.world.block(job))]));
                self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 14));
                self.take_stock(mob);
                self.world.touch(entity.cell);
            } else if mob.resting() {
                if clock.is_multiple_of(40) && self.rng.below(12) == 0 {
                    // No way there, leave it to someone else.
                    if let Some(folk) = &mut mob.folk {
                        folk.job = None;
                    }
                }
                self.go(entity, mob, center(job), 0.8);
            }
            return true;
        }
        match phase(self.level.clock, mob.baby()) {
            Phase::Rest => {
                let Some(bed) = bed else { return false };
                if away(bed) < 2.0 {
                    if let Some(folk) = &mut mob.folk {
                        folk.asleep = true;
                    }
                    mob.halt();
                    mob.dirty = true;
                    entity.yaw = 0.0;
                    self.occupy(bed, true);
                } else if mob.resting() {
                    self.go(entity, mob, center(bed), 0.8);
                }
                true
            }
            Phase::Work => {
                let Some(job) = job else { return self.stay_close(entity, mob) };
                if profession == FARMER && self.farm(entity, mob, clock) {
                    return true;
                }
                if away(job) > 2.5 {
                    if mob.resting() {
                        self.go(entity, mob, center(job), 0.8);
                    }
                    return true;
                }
                if clock.is_multiple_of(100) && self.rng.below(3) == 0 {
                    mob.gaze = Some((center(job), 40));
                    entity.yaw = facing(entity.pos, center(job));
                    let name = self.data.registry_name("minecraft:villager_profession", profession);
                    if let Some(name) = name.filter(|_| profession != NITWIT) {
                        let name = format!("entity.villager.work_{}", rc_data::short(name));
                        self.sound(&name, sound::NEUTRAL, entity.pos, 1.0, 1.0);
                    }
                    let now = self.world.tick as i64;
                    if let Some(folk) = &mut mob.folk
                        && folk.offers.iter().any(|offer| offer.uses > 0)
                        && (folk.restocks == 0 || folk.restocks < 2 && now > folk.restocked + 2400)
                    {
                        folk.restocked = now;
                        folk.restock();
                        self.world.touch(entity.cell);
                    }
                }
                // Some variety during work
                false
            }
            Phase::Meet => {
                if clock.is_multiple_of(40) {
                    self.gossip(entity, mob);
                }
                match bell {
                    Some(bell) if away(bell) > 6.0 => {
                        if mob.resting() {
                            self.go(entity, mob, center(bell), 0.6);
                        }
                        true
                    }
                    _ => false,
                }
            }
            Phase::Idle => {
                if food >= PLENTY && mob.growth == 0 && self.start_family(entity, mob) {
                    return true;
                }
                self.stay_close(entity, mob)
            }
        }
    }

    fn stay_close(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let home = mob.folk.as_ref().and_then(|folk| folk.bed.or(folk.bell).or(folk.job));
        let Some(home) = home.filter(|pos| distance(center(*pos), entity.pos) > HOMELY) else { return false };
        if mob.resting() {
            self.go(entity, mob, center(home), 0.6);
        }
        true
    }

    /// Exchanges news and food with a neighbor.
    fn gossip(&mut self, entity: &Entity, mob: &mut Mob) {
        let Some(other) = self.nearest_mob(entity.pos, 5.0, |m| m.species.name == "villager") else { return };
        mob.gaze = Some((other.eyes, 40));
        let generous = mob.profession() == FARMER;
        let Some(Kind::Mob(friend)) = other.index.and_then(|i| self.entities.get_mut(i)).map(|e| &mut e.kind) else {
            return;
        };
        let (Some(mine), Some(theirs)) = (&mut mob.folk, &mut friend.folk) else { return };
        if mine.food > PLENTY && (generous || mine.food >= 2 * PLENTY) && theirs.food < PLENTY {
            let share = mine.food / 2;
            mine.food -= share;
            theirs.food += share;
        }
        // Hearsay counts a little less than personal experience, trade is not passed on.
        for (who, values) in mine.renown.clone() {
            for kind in [MURDER, HARM, FAVOR] {
                let heard = values[kind] - DECAY[kind].max(10);
                let known = theirs.renown.iter().find(|(id, _)| *id == who).map_or(0, |(_, v)| v[kind]);
                if heard > known {
                    theirs.remember(who, kind, heard - known);
                }
            }
        }
    }

    /// Two well-fed villagers with a free bed in the village have a child.
    fn start_family(&mut self, entity: &Entity, mob: &mut Mob) -> bool {
        let willing = |m: &Mob| {
            m.species.name == "villager"
                && m.growth == 0
                && m.folk.as_ref().is_some_and(|f| f.food >= PLENTY && !f.asleep)
        };
        let Some(partner) = self.nearest_mob(entity.pos, 8.0, willing) else {
            mob.mating = 0;
            return false;
        };
        mob.gaze = Some((partner.eyes, 10));
        if distance(partner.pos, entity.pos) > 2.25 {
            self.go(entity, mob, partner.pos, 0.6);
            return true;
        }
        mob.halt();
        mob.mating += 1;
        if mob.mating % 20 == 1 {
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 12));
        }
        if mob.mating < 140 {
            return true;
        }
        mob.mating = 0;
        let beds = self.survey(block_at(entity.pos), 0, |kind| kind == BED);
        let index = partner.index;
        let Some(Kind::Mob(other)) = index.and_then(|i| self.entities.get_mut(i)).map(|e| &mut e.kind) else {
            return true;
        };
        // Their own beds are taken, but a survey does not know who is asking.
        let own = mob.folk.as_ref().and_then(|folk| folk.bed);
        let Some((_, bed)) = beds.into_iter().find(|(_, pos)| Some(*pos) != own) else {
            (mob.growth, other.growth) = (1200, 1200);
            self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 13));
            return true;
        };
        let home = if self.rng.below(2) == 0 { mob.look & 0xFF } else { other.look & 0xFF };
        for parent in [&mut *mob, &mut **other] {
            parent.growth = 6000;
            if let Some(folk) = &mut parent.folk {
                folk.food -= PLENTY;
            }
        }
        self.spawn_mob(mob.species, entity.pos, |child| {
            (child.growth, child.look, child.kept) = (-CHILDHOOD, home, true);
            if let Some(folk) = &mut child.folk {
                folk.bed = Some(bed);
            }
        });
        self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 12));
        self.world.touch(entity.cell);
        true
    }

    /// Farmers harvest and sow. `true` if there is something to do.
    fn farm(&mut self, entity: &Entity, mob: &mut Mob, clock: u32) -> bool {
        if !self.level.rules.mob_griefing || !clock.is_multiple_of(10) {
            return false;
        }
        let here = block_at([entity.pos[0], entity.pos[1] + 0.2, entity.pos[2]]);
        let ripe = |pos: BlockPos| {
            let state = self.world.block(pos);
            match self.data.block(state).short_name() {
                "wheat" | "carrots" | "potatoes" => self.data.prop(state, "age") == Some("7"),
                "beetroots" => self.data.prop(state, "age") == Some("3"),
                "air" => self.data.block(self.world.block(pos.offset(0, -1, 0))).short_name() == "farmland",
                _ => false,
            }
        };
        let around = (-1..=1).flat_map(|y| (-6..=6).flat_map(move |x| (-6..=6).map(move |z| here.offset(x, y, z))));
        let away = |pos: &BlockPos| distance(center(*pos), entity.pos);
        let Some(crop) = around.filter(|pos| ripe(*pos)).min_by(|a, b| away(a).total_cmp(&away(b))) else {
            return false;
        };
        if away(&crop) > 2.0 {
            if mob.resting() {
                self.go(entity, mob, center(crop), 0.6);
            }
            return !mob.resting();
        }
        let state = self.world.block(crop);
        let name = self.data.block(state).short_name();
        let (new, yields) = match name {
            "air" => (self.data.parse_state("minecraft:wheat[age=0]").unwrap_or(0), 0),
            "wheat" => (self.data.with(state, "age", "0"), 1),
            _ => (self.data.with(state, "age", "0"), 2),
        };
        self.world.place(crop, new);
        if yields > 0 {
            self.tracker.emit(entity.cell, &packets::level_event(2001, crop, i32::from(state)));
        }
        if let Some(folk) = &mut mob.folk {
            folk.food = (folk.food + yields).min(8 * PLENTY);
        }
        mob.gaze = Some((center(crop), 20));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> bool {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        path.exists() && rc_data::init(&path).is_ok()
    }

    #[test]
    fn days_have_an_order() {
        assert_eq!(
            [1000, 3000, 10_000, 11_500, 13_000].map(|t| phase(t, false)),
            [Phase::Idle, Phase::Work, Phase::Meet, Phase::Idle, Phase::Rest]
        );
        assert_eq!(phase(3000 + DAY * 7, true), Phase::Idle);
    }

    #[test]
    fn every_profession_has_goods_at_every_level() {
        if !known() {
            return;
        }
        let (data, mut rng) = (data(), Rng::new(9));
        for (name, set) in &data.trades {
            assert!(set.amount > 0 && !set.trades.is_empty(), "{name}");
            for trade in &set.trades {
                for _ in 0..20 {
                    let Some(offer) = Offer::roll(data, trade, &mut rng) else { continue };
                    assert!(!offer.gives.is_empty() && (1..=64).contains(&offer.price()), "{name} {offer:?}");
                    let copy = Offer::restore(&offer.store()).expect("offer");
                    assert_eq!((copy.wants, copy.also, &copy.gives), (offer.wants, offer.also, &offer.gives));
                }
            }
        }
    }

    #[test]
    fn reputation_and_demand_change_prices() {
        if !known() {
            return;
        }
        let emerald = data().item_id("emerald").unwrap();
        let mut offer = Offer {
            wants: (emerald, 20),
            potion: None,
            also: None,
            gives: ItemStack::new(data().item_id("bread").unwrap(), 1),
            uses: 0,
            limit: 4,
            experience: 1,
            sway: 0.05,
            demand: 4,
            special: 0,
        };
        assert_eq!(offer.price(), 24);
        offer.special = -30;
        assert_eq!(offer.price(), 1);
        let mut folk = Folk::default();
        let who = Uuid(7);
        folk.remember(who, CURE, 20);
        folk.remember(who, FAVOR, 25);
        assert_eq!(folk.opinion(who), 125);
        folk.remember(who, HARM, 25);
        assert_eq!(folk.opinion(who), 100);
        folk.forget();
        assert_eq!(folk.opinion(who), 100 + 24 - 5);
    }

    #[test]
    fn workplaces_belong_to_their_professions() {
        if !known() {
            return;
        }
        let kind = |state: &str| i32::from(places()[usize::from(data().parse_state(state).unwrap())]);
        let id = |name: &str| data().registry_id("minecraft:villager_profession", name).unwrap();
        assert_eq!(kind("minecraft:lectern"), id("minecraft:librarian"));
        assert_eq!(kind("minecraft:composter"), id("minecraft:farmer"));
        assert_eq!(kind("minecraft:grindstone"), id("minecraft:weaponsmith"));
        assert_eq!(kind("minecraft:red_bed[part=head]"), i32::from(BED));
        assert_eq!(kind("minecraft:red_bed[part=foot]") + kind("minecraft:stone"), 0);
        assert_eq!((id("minecraft:farmer"), id("minecraft:nitwit")), (FARMER, NITWIT));
    }
}
