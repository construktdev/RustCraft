//! Data and items of blocks, entities and the command storage, as conditions and `/execute store` see them.

use std::borrow::Cow;

use rc_protocol::snbt::{self, Path};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::ItemStack;
use rc_world::chunk::BlockEntity;

use crate::entity::{Entity, Kind};
use crate::inventory::{ARMOR, HOTBAR, MAIN, OFFHAND};
use crate::mobs::Mob;
use crate::packets;
use crate::props::Prop;
use crate::selectors::{Found, Range, range, within};
use crate::server::Server;
use crate::tame::uuid_nbt;

const COMPONENTS: &str = "minecraft:data_component_type";
/// Nested as deep as this, lists of slots are refused.
const MAX_DEPTH: usize = 16;

/// Type of a number that a result is turned into
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Byte,
    Short,
    Int,
    Long,
    Float,
    Double,
}

impl Form {
    pub const NAMES: [&str; 6] = ["byte", "double", "float", "int", "long", "short"];

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "byte" => Self::Byte,
            "short" => Self::Short,
            "int" => Self::Int,
            "long" => Self::Long,
            "float" => Self::Float,
            "double" => Self::Double,
            _ => return None,
        })
    }

    /// Smaller types keep the lower bits, as the game does it.
    pub fn of(self, value: f64) -> Nbt {
        match self {
            Self::Byte => Nbt::Byte(value as i32 as i8),
            Self::Short => Nbt::Short(value as i32 as i16),
            Self::Int => Nbt::Int(value as i32),
            Self::Long => Nbt::Long(value as i64),
            Self::Float => Nbt::Float(value as f32),
            Self::Double => Nbt::Double(value),
        }
    }
}

/// A number, or `{min:…,max:…}` with at least one of them
pub fn bounds(tag: &Nbt) -> Option<Range> {
    match tag {
        Nbt::Compound(tag) => {
            let end = |key: &str| tag.get(key).map(|end| end.as_f64().ok_or(())).transpose();
            Some((end("min").ok()?, end("max").ok()?))
        }
        tag => tag.as_f64().map(|value| (Some(value), Some(value))),
    }
}

/// IDs for a name, a `#tag` or a list of names
pub fn entries(registry: &str, tag: &Nbt) -> Result<Vec<i32>, String> {
    let data = rc_data::data();
    let one = |name: &str| -> Result<Vec<i32>, String> {
        let ids = match name.strip_prefix('#') {
            Some(tag) => data.tag(registry, &full(tag)).to_vec(),
            None => data.registry_id(registry, &full(name)).into_iter().collect(),
        };
        if ids.is_empty() { Err(format!("`{name}` is unknown")) } else { Ok(ids) }
    };
    match tag {
        Nbt::String(name) => one(name),
        Nbt::List(names) => {
            let mut out = Vec::new();
            for name in names {
                out.extend(one(name.as_str().ok_or("A name is missing")?)?);
            }
            Ok(out)
        }
        _ => Err("A name is missing".into()),
    }
}

pub fn full(name: &str) -> String {
    if name.contains(':') { name.to_owned() } else { format!("minecraft:{name}") }
}

// ---- Slots -----------------------------------------------------------------------------------

/// Where items lie, as commands write it
#[derive(Clone, Debug, PartialEq)]
pub enum Slots {
    /// Numbers of slots
    These(Vec<i32>),
    All(Vec<Slots>),
    Fitting(Box<Slots>, Box<ItemTest>),
    /// At most this many
    First(Box<Slots>, usize),
    /// What lies inside the items there, and under which component
    Inside(Box<Slots>, String),
}

/// Name, first number and size of all ranges
const RANGES: &[(&str, i32, i32)] = &[
    ("container", 0, 54),
    ("hotbar", 0, 9),
    ("inventory", 9, 27),
    ("enderchest", 200, 27),
    ("mob.inventory", 300, 8),
    ("horse", 500, 15),
    ("player.crafting", 500, 4),
];
const SINGLES: &[(&str, &[i32])] = &[
    ("contents", &[0]),
    ("weapon", &[98]),
    ("weapon.mainhand", &[98]),
    ("weapon.offhand", &[99]),
    ("weapon.*", &[98, 99]),
    ("armor.feet", &[100]),
    ("armor.legs", &[101]),
    ("armor.chest", &[102]),
    ("armor.head", &[103]),
    ("armor.body", &[105]),
    ("armor.*", &[100, 101, 102, 103, 105]),
    ("saddle", &[106]),
    ("horse.chest", &[499]),
    ("player.cursor", &[499]),
];

fn numbered(name: &str) -> Option<Vec<i32>> {
    if let Some((_, slots)) = SINGLES.iter().find(|(known, _)| *known == name) {
        return Some(slots.to_vec());
    }
    let (range, index) = name.rsplit_once('.')?;
    let (_, first, size) = RANGES.iter().find(|(known, ..)| *known == range)?;
    if index == "*" {
        return Some((*first..first + size).collect());
    }
    let index = index.parse::<i32>().ok().filter(|index| (0..*size).contains(index))?;
    Some(vec![first + index])
}

/// Names of slots for suggestions
pub fn slot_names(beginning: &str, most: usize) -> Vec<String> {
    let whole = RANGES.iter().map(|(name, ..)| format!("{name}.*"));
    let single = RANGES.iter().flat_map(|(name, _, size)| (0..*size).map(move |i| format!("{name}.{i}")));
    let named = SINGLES.iter().map(|(name, _)| (*name).to_owned());
    named.chain(whole).chain(single).filter(|name| name.starts_with(beginning)).take(most).collect()
}

impl Slots {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.starts_with(['{', '[']) { Self::read(&snbt::parse(text)?, 0) } else { Self::named(text) }
    }

    fn named(name: &str) -> Result<Self, String> {
        numbered(name).map(Self::These).ok_or_else(|| format!("Unknown slot: {name}"))
    }

    pub fn read(tag: &Nbt, depth: usize) -> Result<Self, String> {
        if depth > MAX_DEPTH {
            return Err("The slots are nested too deeply".into());
        }
        let own = match tag {
            Nbt::String(name) => return Self::named(name),
            Nbt::List(all) => {
                return all.iter().map(|one| Self::read(one, depth + 1)).collect::<Result<_, _>>().map(Self::All);
            }
            Nbt::Compound(own) => own,
            _ => return Err("That does not describe any slots".into()),
        };
        let part = |key: &str| own.get(key).ok_or_else(|| format!("`{key}` is missing for the slots"));
        let inner = || Self::read(part("slot_source")?, depth + 1).map(Box::new);
        let kind = own.string("type").ok_or("`type` is missing for the slots")?;
        Ok(match rc_data::short(kind) {
            "empty" => Self::These(Vec::new()),
            "group" => Self::read(part("terms")?, depth + 1)?,
            "slot_range" => Self::read(part("slots")?, depth + 1)?,
            "filtered" => Self::Fitting(inner()?, Box::new(ItemTest::read(part("item_filter")?)?)),
            "limit_slots" => {
                let limit = part("limit")?.as_i64().and_then(|limit| usize::try_from(limit).ok());
                Self::First(inner()?, limit.ok_or("The limit of the slots is not a number")?)
            }
            "contents" => {
                let name = rc_data::short(part("component")?.as_str().unwrap_or_default()).to_owned();
                if !matches!(&*name, "container" | "bundle_contents" | "charged_projectiles") {
                    return Err(format!("The component {name} does not hold any items"));
                }
                Self::Inside(inner()?, name)
            }
            _ => return Err(format!("Unknown kind of slots: {kind}")),
        })
    }

    /// Shows every slot that exists there.
    fn visit<'a>(&self, at: &dyn Fn(i32) -> Option<Cow<'a, ItemStack>>, each: &mut dyn FnMut(Cow<'a, ItemStack>)) {
        match self {
            Self::These(slots) => slots.iter().filter_map(|slot| at(*slot)).for_each(each),
            Self::All(parts) => parts.iter().for_each(|part| part.visit(at, each)),
            Self::Fitting(inner, test) => inner.visit(at, &mut |item| {
                if test.fits(&item) {
                    each(item);
                }
            }),
            Self::First(inner, limit) => {
                let mut left = *limit;
                inner.visit(at, &mut |item| {
                    if left > 0 {
                        left -= 1;
                        each(item);
                    }
                });
            }
            Self::Inside(inner, name) => inner.visit(at, &mut |item| {
                let items = match &**name {
                    "container" => item.contents(),
                    "charged_projectiles" => item.charged(),
                    _ => item.bundled(),
                };
                items.into_iter().for_each(|item| each(Cow::Owned(item)));
            }),
        }
    }
}

// ---- Conditions for items ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Trait {
    Carries(i32),
    Equals(i32, Nbt),
    Count(Range),
    /// Remaining durability and damage
    Damage(Range, Range),
    /// Enchantments of which one has to have a level in the range. `true` for those in a book
    Magic(bool, Vec<(Option<Vec<i32>>, Range)>),
    Potion(Vec<i32>),
    Data(Compound),
    Holds(i32, Box<Holds>),
}

/// Conditions for what an item contains
#[derive(Clone, Debug, Default, PartialEq)]
struct Holds {
    /// Each needs at least one that fits.
    contains: Vec<ItemTest>,
    /// How many fit
    count: Vec<(ItemTest, Range)>,
    size: Option<Range>,
}

/// What an item has to be like
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ItemTest {
    /// Any kind if missing
    kinds: Option<Vec<i32>>,
    /// Of every group one has to apply, those marked with `true` must not.
    traits: Vec<Vec<(bool, Trait)>>,
}

/// End of a word in a condition, outside of brackets and quotation marks
fn cut(text: &str, ends: &[char]) -> usize {
    let (mut depth, mut quote, mut escaped) = (0_i32, None, false);
    for (at, c) in text.char_indices() {
        if let Some(mark) = quote {
            (quote, escaped) = (if c == mark && !escaped { None } else { quote }, c == '\\' && !escaped);
            continue;
        }
        if depth == 0 && ends.contains(&c) {
            return at;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '[' | '{' => depth += 1,
            ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    text.len()
}

fn component(name: &str) -> Result<i32, String> {
    let id = rc_data::data().registry_id(COMPONENTS, &full(name));
    id.ok_or_else(|| format!("Unknown component: {name}"))
}

impl Trait {
    fn equals(name: &str, value: Nbt) -> Result<Self, String> {
        Ok(Self::Equals(component(name)?, value))
    }

    fn tested(name: &str, value: &Nbt) -> Result<Self, String> {
        let bad = || format!("That does not fit for `{name}`");
        let free = (None, None);
        Ok(match rc_data::short(name) {
            "count" => Self::Count(bounds(value).ok_or_else(bad)?),
            "damage" => {
                let tag = value.as_compound().ok_or_else(bad)?;
                let part = |key: &str| tag.get(key).map_or(Some(free), bounds).ok_or_else(bad);
                Self::Damage(part("durability")?, part("damage")?)
            }
            short @ ("enchantments" | "stored_enchantments") => {
                let Nbt::List(all) = value else { return Err(bad()) };
                let read = |one: &Nbt| {
                    let one = one.as_compound().ok_or_else(bad)?;
                    let which = one.get("enchantments").map(|tag| entries("minecraft:enchantment", tag)).transpose()?;
                    let levels = one.get("levels").map_or(Some(free), bounds).ok_or_else(bad)?;
                    Ok::<_, String>((which, levels))
                };
                Self::Magic(short.starts_with("stored"), all.iter().map(read).collect::<Result<_, _>>()?)
            }
            "potion_contents" => Self::Potion(entries("minecraft:potion", value)?),
            "custom_data" => Self::Data(match value {
                Nbt::String(text) => snbt::parse(text)?.as_compound().cloned().ok_or_else(bad)?,
                value => value.as_compound().cloned().ok_or_else(bad)?,
            }),
            short @ ("container" | "bundle_contents") => {
                let mut out = Holds::default();
                let items = value.as_compound().ok_or_else(bad)?.compound("items").ok_or_else(bad)?;
                for test in items.list("contains").unwrap_or_default() {
                    out.contains.push(ItemTest::read(test)?);
                }
                for entry in items.list("count").unwrap_or_default().iter().filter_map(Nbt::as_compound) {
                    let test = ItemTest::read(entry.get("test").ok_or_else(bad)?)?;
                    out.count.push((test, entry.get("count").and_then(bounds).ok_or_else(bad)?));
                }
                out.size = items.get("size").map(|size| bounds(size).ok_or_else(bad)).transpose()?;
                Self::Holds(component(short)?, Box::new(out))
            }
            _ => {
                component(name)?;
                return Err(format!("Conditions for `{name}` are not supported"));
            }
        })
    }

    fn fits(&self, item: &ItemStack) -> bool {
        match self {
            Self::Carries(id) => item.carries(*id),
            Self::Equals(id, wanted) => item.trait_value(*id).is_some_and(|own| same(&own, wanted)),
            Self::Count(limits) => within(f64::from(item.count), *limits),
            Self::Damage(durability, damage) => {
                let most = rc_data::data().item(item.id).max_damage;
                let worn = item.damage();
                most > 0 && within(f64::from(most - worn), *durability) && within(f64::from(worn), *damage)
            }
            Self::Magic(stored, wanted) => {
                let own = if *stored { item.stored() } else { item.magic_on() };
                wanted.iter().all(|(which, levels)| {
                    own.iter().any(|(id, level)| {
                        which.as_ref().is_none_or(|which| which.contains(id)) && within(f64::from(*level), *levels)
                    })
                })
            }
            Self::Potion(kinds) => item.potion_kind().is_some_and(|kind| kinds.contains(&kind)),
            Self::Data(wanted) => {
                let id = component("custom_data").unwrap_or(-1);
                match item.trait_value(id) {
                    Some(Nbt::Compound(own)) => own.covers(wanted),
                    _ => wanted.is_empty(),
                }
            }
            Self::Holds(id, holds) => {
                if !item.carries(*id) {
                    return false;
                }
                let mut items = if component("container") == Ok(*id) { item.contents() } else { item.bundled() };
                items.retain(|item| !item.is_empty());
                let fitting = |test: &ItemTest| items.iter().filter(|item| test.fits(item)).count();
                holds.contains.iter().all(|test| fitting(test) > 0)
                    && holds.count.iter().all(|(test, limits)| within(fitting(test) as f64, *limits))
                    && holds.size.is_none_or(|limits| within(items.len() as f64, limits))
            }
        }
    }
}

/// Like `==`, but numbers may be written in another type and keys in another order.
fn same(own: &Nbt, wanted: &Nbt) -> bool {
    match (own, wanted) {
        (Nbt::Compound(own), Nbt::Compound(wanted)) => {
            own.0.len() == wanted.0.len()
                && wanted.0.iter().all(|(key, value)| {
                    let own = own.get(key).or_else(|| own.get(&full(key)));
                    own.is_some_and(|own| same(own, value))
                })
        }
        (Nbt::List(own), Nbt::List(wanted)) => {
            own.len() == wanted.len() && own.iter().zip(wanted).all(|(own, wanted)| same(own, wanted))
        }
        _ => match (own.as_f64(), wanted.as_f64()) {
            (Some(own), Some(wanted)) => own == wanted,
            _ => own == wanted,
        },
    }
}

impl ItemTest {
    /// Reads `stone`, `#logs` or `*`, followed by conditions such as `[damage=3|!enchantments]`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (name, rest) = text.split_at(text.find('[').unwrap_or(text.len()));
        let kinds = if name == "*" { None } else { Some(entries("minecraft:item", &Nbt::from(name))?) };
        let mut out = Self { kinds, traits: Vec::new() };
        if rest.is_empty() {
            return Ok(out);
        }
        let mut rest = rest[1..].strip_suffix(']').ok_or("The bracket of the item is not closed")?;
        while !rest.trim().is_empty() {
            let (group, after) = rest.split_at(cut(rest, &[',']));
            rest = after.strip_prefix(',').unwrap_or(after);
            let (mut group, mut options) = (group, Vec::new());
            loop {
                let (option, after) = group.split_at(cut(group, &['|']));
                let option = option.trim();
                let (not, option) = option.strip_prefix('!').map_or((false, option), |option| (true, option.trim()));
                let (name, value) = option.split_at(option.find(['=', '~']).unwrap_or(option.len()));
                let name = name.trim();
                let wanted = match value.split_at_checked(1) {
                    None => Trait::Carries(component(name)?),
                    Some(("=", value)) if rc_data::short(name) == "count" => {
                        Trait::Count(range(value.trim()).ok_or_else(|| format!("`{value}` is not a number"))?)
                    }
                    Some(("=", value)) => Trait::equals(name, snbt::parse(value)?)?,
                    Some((_, value)) => Trait::tested(name, &snbt::parse(value)?)?,
                };
                options.push((not, wanted));
                match after.strip_prefix('|') {
                    Some(after) => group = after,
                    None => break,
                }
            }
            out.traits.push(options);
        }
        Ok(out)
    }

    /// Reads the form in files, with `items`, `count`, `components` and `predicates`.
    pub fn read(tag: &Nbt) -> Result<Self, String> {
        let tag = tag.as_compound().ok_or("That does not describe an item")?;
        let kinds = tag.get("items").map(|items| entries("minecraft:item", items)).transpose()?;
        let mut out = Self { kinds, traits: Vec::new() };
        if let Some(count) = tag.get("count") {
            out.traits.push(vec![(false, Trait::tested("count", count)?)]);
        }
        for (name, value) in tag.compound("components").into_iter().flat_map(|all| &all.0) {
            out.traits.push(vec![(false, Trait::equals(name, value.clone())?)]);
        }
        for (name, value) in tag.compound("predicates").into_iter().flat_map(|all| &all.0) {
            out.traits.push(vec![(false, Trait::tested(name, value)?)]);
        }
        Ok(out)
    }

    /// Empty slots never fit.
    pub fn fits(&self, item: &ItemStack) -> bool {
        !item.is_empty()
            && self.kinds.as_ref().is_none_or(|kinds| kinds.contains(&item.id))
            && self.traits.iter().all(|group| group.iter().any(|(not, one)| one.fits(item) != *not))
    }
}

// ---- Blocks and entities ---------------------------------------------------------------------

/// Something that holds items or data
#[derive(Clone, Copy, Debug)]
pub enum Holder {
    Block(BlockPos),
    Found(Found),
}

fn doubles(all: [f64; 3]) -> Nbt {
    Nbt::List(all.map(Nbt::Double).to_vec())
}

fn vector<const N: usize>(tag: Option<&Nbt>) -> Option<[f64; N]> {
    let Some(Nbt::List(all)) = tag else { return None };
    all.iter().filter_map(Nbt::as_f64).collect::<Vec<_>>().try_into().ok()
}

/// Values that are at hand without writing down the whole entity
fn glance(entity: &Entity, key: &str) -> Option<Nbt> {
    Some(match (key, &entity.kind) {
        ("Pos", _) => doubles(entity.pos),
        ("Motion", _) => doubles(entity.velocity),
        ("Rotation", _) => Nbt::List(vec![Nbt::Float(entity.yaw), Nbt::Float(entity.pitch)]),
        ("UUID", _) => uuid_nbt(entity.uuid),
        ("OnGround", _) => Nbt::Byte(entity.ground.into()),
        ("Tags", _) => Nbt::List(crate::scores::tags_to_nbt(&entity.tags)),
        ("Health", Kind::Mob(mob)) => Nbt::Float(mob.health),
        ("Age", Kind::Mob(mob)) => Nbt::Int(mob.growth),
        ("Item", Kind::Item { stack, .. }) => stack.to_nbt().into(),
        ("PickupDelay", Kind::Item { delay, .. }) => Nbt::Short(*delay as i16),
        _ => return None,
    })
}

fn worn(mob: &Mob, slot: i32) -> Option<&ItemStack> {
    Some(match slot {
        98 => &mob.held,
        99 => &mob.hoard.prize,
        100..=103 => &mob.hoard.plates[103 - slot as usize],
        105 => &mob.bond.armor,
        106 => &mob.bond.saddle,
        300..=307 => mob.hoard.bag.get(slot as usize - 300)?,
        500.. => mob.bond.bags.get(slot as usize - 500)?,
        _ => return None,
    })
}

fn worn_mut(mob: &mut Mob, slot: i32) -> Option<&mut ItemStack> {
    Some(match slot {
        98 => &mut mob.held,
        99 => &mut mob.hoard.prize,
        100..=103 => &mut mob.hoard.plates[103 - slot as usize],
        105 => &mut mob.bond.armor,
        106 => &mut mob.bond.saddle,
        _ => return None,
    })
}

const GEAR: [(&str, i32); 8] = [
    ("mainhand", 98),
    ("offhand", 99),
    ("feet", 100),
    ("legs", 101),
    ("chest", 102),
    ("head", 103),
    ("body", 105),
    ("saddle", 106),
];

/// Number of the slot for a part of the equipment
pub fn gear(name: &str) -> Option<i32> {
    GEAR.iter().find(|(known, _)| *known == name).map(|(_, slot)| *slot)
}

impl Server {
    /// Everything a command can find out about an entity. Whoever only needs what lies under `key` gets it faster.
    pub fn entity_tag(&self, found: Found, key: Option<&str>) -> Option<Compound> {
        match found {
            Found::Player(pid) => {
                let player = self.players.get(pid)?;
                let before = player.trail[1];
                let motion = || doubles(std::array::from_fn(|i| player.trail[0][i] - before[i]));
                let short = match key {
                    Some("Pos") => Some(doubles(player.pos)),
                    Some("Motion") => Some(motion()),
                    Some("Rotation") => Some(Nbt::List(vec![Nbt::Float(player.yaw), Nbt::Float(player.pitch)])),
                    Some("UUID") => Some(uuid_nbt(player.profile.id)),
                    Some("OnGround") => Some(Nbt::Byte(player.ground.into())),
                    Some("Health") => Some(Nbt::Float(player.health)),
                    Some("foodLevel") => Some(Nbt::Int(player.food)),
                    Some("XpLevel") => Some(Nbt::Int(player.xp_level)),
                    Some("SelectedItemSlot") => Some(Nbt::Int(player.held as i32)),
                    Some("Tags") => Some(Nbt::List(crate::scores::tags_to_nbt(&player.tags))),
                    _ => None,
                };
                if let (Some(key), Some(value)) = (key, short) {
                    return Some(Compound::new().with(key, value));
                }
                let hand = player.hand(false);
                if key == Some("SelectedItem") {
                    let item = (!hand.is_empty()).then(|| Compound::new().with("SelectedItem", hand.to_nbt()));
                    return Some(item.unwrap_or_default());
                }
                let mut tag =
                    player.to_nbt(self.data).with("UUID", uuid_nbt(player.profile.id)).with("Motion", motion());
                if !hand.is_empty() {
                    tag.put("SelectedItem", hand.to_nbt());
                }
                Some(tag)
            }
            Found::Entity(index) => {
                let entity = self.entities.get(index)?;
                if let Some(key) = key
                    && let Some(value) = glance(entity, key)
                {
                    return Some(Compound::new().with(key, value));
                }
                let mut tag = entity.describe();
                if matches!(entity.kind, Kind::Mob(_)) {
                    let mut all = Compound::new();
                    for (name, slot) in GEAR {
                        if let Some(item) = self.item_at(Holder::Found(found), slot).filter(|item| !item.is_empty()) {
                            all.put(name, item.to_nbt());
                        }
                    }
                    if !all.is_empty() {
                        tag.put("equipment", all);
                    }
                }
                Some(tag)
            }
        }
    }

    /// Does this entity have all this data?
    pub fn entity_covers(&self, found: Found, wanted: &Compound) -> bool {
        // What is at hand is looked at first, most entities already fail there.
        let mut left = false;
        for (key, value) in &wanted.0 {
            let own = match found {
                Found::Entity(index) => self.entities.get(index).and_then(|entity| glance(entity, key)),
                Found::Player(_) => None,
            };
            match own {
                Some(own) if !own.covers(value) => return false,
                Some(_) => {}
                None => left = true,
            }
        }
        !left || self.entity_tag(found, None).is_some_and(|own| own.covers(wanted))
    }

    /// Data of a block with its position, as commands see it
    pub fn block_tag(&self, pos: BlockPos) -> Result<Compound, String> {
        let state = self.world.get(pos).ok_or("This area is not loaded")?;
        let known = self.data.registry_name("minecraft:block_entity_type", self.data.block(state).block_entity);
        let entity = self.world.entity(pos);
        if entity.is_none() && known.is_none() {
            return Err("This block has no data".into());
        }
        let tag = entity.map(BlockEntity::to_nbt).unwrap_or_default();
        Ok(tag.with("id", known.unwrap_or_default()).with("x", pos.x).with("y", pos.y).with("z", pos.z))
    }

    /// Data of a holder, at least what lies under `key`
    pub fn data_of(&self, holder: Holder, key: Option<&str>) -> Result<Compound, String> {
        match holder {
            Holder::Block(pos) => self.block_tag(pos),
            Holder::Found(found) => self.entity_tag(found, key).ok_or_else(|| "Nothing was found".into()),
        }
    }

    /// Writes a value into the data of a block. Without data there, nothing happens.
    pub fn change_block(&mut self, pos: BlockPos, path: &Path, value: &Nbt) {
        if let Ok(mut tag) = self.block_tag(pos)
            && path.set(&mut tag, value) > 0
        {
            self.write_block(pos, tag);
        }
    }

    /// Replaces the data of a block.
    pub fn write_block(&mut self, pos: BlockPos, mut tag: Compound) {
        let last = tag.int("last_interacted_slot").and_then(|slot| usize::try_from(slot).ok());
        for key in ["id", "x", "y", "z"] {
            tag.take(key);
        }
        let name = self.data.block(self.world.block(pos)).short_name();
        self.world.set_entity(pos, BlockEntity::from_nbt(name, tag));
        self.stocked(pos, last.unwrap_or(0));
        self.world.touch_entity(pos);
    }

    /// Writes a value into the data of an entity. Players stay as they are.
    pub fn change_entity(&mut self, found: Found, path: &Path, value: &Nbt) {
        if let (Found::Entity(index), Some(mut tag)) = (found, self.entity_tag(found, path.first()))
            && path.set(&mut tag, value) > 0
        {
            self.write_entity(index, &tag, &[path.first().unwrap_or_default()]);
        }
    }

    /// Takes over what lies under these keys. Apart from the quick ones of [`Server::entity_tag`], all the other data
    /// has to be there too.
    pub fn write_entity(&mut self, index: usize, tag: &Compound, keys: &[&str]) {
        let Some(mut entity) = self.entities.take(index) else { return };
        let fixed = matches!(&entity.kind, Kind::Prop(prop) if prop.fixed());
        let number = |key: &str| tag.double(key).unwrap_or(0.0);
        let mut gone = false;
        let name = self.kind_name(&entity);
        let (mut revived, mut dressed) = (false, false);
        for key in keys {
            match (*key, &mut entity.kind) {
                ("Pos", _) => {
                    let pos =
                        vector::<3>(tag.get("Pos")).filter(|pos| pos.iter().all(|v| v.is_finite() && v.abs() < 3.0e7));
                    if let Some(pos) = pos.filter(|_| !fixed && entity.vehicle.is_none()) {
                        entity.pos = pos;
                        self.rehome(index, &mut entity);
                    }
                }
                ("Motion", _) => {
                    // The game refuses anything faster.
                    let sane = |v: f64| if v.abs() <= 10.0 { v } else { 0.0 };
                    if let Some(motion) = vector::<3>(tag.get("Motion")) {
                        entity.velocity = motion.map(sane);
                        self.tracker.emit(entity.cell, &packets::motion(entity.id, entity.velocity));
                    }
                }
                ("Rotation", kind) => {
                    if let Some([yaw, pitch]) = vector::<2>(tag.get("Rotation")).filter(|_| !fixed) {
                        if let Kind::Mob(mob) = kind {
                            mob.head = yaw as f32;
                        }
                        (entity.yaw, entity.pitch) = ((yaw % 360.0) as f32, (pitch % 360.0).clamp(-90.0, 90.0) as f32);
                    }
                }
                ("UUID" | "OnGround", _) => {}
                ("Tags", _) => entity.tags = crate::scores::tags_from_nbt(tag),
                ("equipment", Kind::Mob(mob)) => {
                    let all = tag.compound("equipment");
                    for (name, slot) in GEAR {
                        let item = all.and_then(|all| all.compound(name)).map_or(ItemStack::EMPTY, ItemStack::from_nbt);
                        if let Some(own) = worn_mut(mob, slot) {
                            *own = item;
                        }
                    }
                    dressed = true;
                }
                ("PortalCooldown", _) => entity.passage.rest = number("PortalCooldown") as i32,
                ("Health", Kind::Mob(mob)) => {
                    mob.health = (number("Health") as f32).clamp(0.0, mob.max_health());
                    gone = mob.health <= 0.0;
                    mob.dirty = true;
                }
                ("Fire", Kind::Mob(mob)) => (mob.fire, mob.dirty) = (number("Fire") as i32, true),
                ("Air", Kind::Mob(mob)) => (mob.air, mob.dirty) = (number("Air") as i32, true),
                ("Age", Kind::Mob(mob)) => (mob.growth, mob.dirty) = (number("Age") as i32, true),
                ("InLove", Kind::Mob(mob)) => mob.love = number("InLove") as i32,
                ("Age", _) => entity.age = number("Age").max(0.0) as u32,
                ("fuse", Kind::Tnt { fuse, .. }) => *fuse = number("fuse") as i32,
                ("PickupDelay", Kind::Item { delay, .. }) => *delay = number("PickupDelay") as i32,
                ("Item", Kind::Item { stack, .. }) => {
                    *stack = tag.compound("Item").map_or(ItemStack::EMPTY, ItemStack::from_nbt);
                    gone = stack.is_empty();
                }
                (_, Kind::Missile(_)) => {}
                (_, _) if revived => {}
                (_, kind) => {
                    revived = true;
                    let tag = tag.clone().with("id", format!("minecraft:{name}"));
                    if let Some(mut fresh) = self.revive(&tag, entity.pos) {
                        if let (Kind::Mob(old), Kind::Mob(new)) = (&*kind, &mut fresh) {
                            // It neither forgets its surroundings nor its foe.
                            (new.head, new.target, new.anger) = (old.head, old.target, old.anger);
                            (new.rope, new.credit, new.dirty) = (old.rope, old.credit.clone(), true);
                        }
                        entity.kind = fresh;
                    }
                }
            }
        }
        entity.set_resting(false);
        let (cell, meta) = (entity.cell, entity.metadata());
        self.world.touch(cell);
        self.entities.put(index, entity);
        if gone {
            if !self.hurt_mob(index, "generic_kill", f32::MAX, None) {
                self.remove_entity(index);
            }
            return;
        }
        self.tracker.emit(cell, &meta);
        if dressed && let Some(Entity { id, kind: Kind::Mob(mob), .. }) = self.entities.get(index) {
            let worn = GEAR.iter().enumerate().filter_map(|(i, (_, slot))| Some((i as u8, worn(mob, *slot)?)));
            let packet = packets::equipment(*id, &worn.collect::<Vec<_>>());
            self.tracker.emit(cell, &packet);
        }
        self.relay_entity(index);
    }

    // ---- Items ------------------------------------------------------------------------------

    /// What lies in a slot. `None` if there is no such slot.
    pub fn item_at(&self, holder: Holder, slot: i32) -> Option<Cow<'_, ItemStack>> {
        let place = usize::try_from(slot).ok()?;
        // Everyone who lives could wear something here, even if they never do.
        let empty = || Cow::Owned(ItemStack::EMPTY);
        let living = (98..=103).contains(&slot) || slot == 105 || slot == 106;
        match holder {
            Holder::Block(pos) => match self.world.entity(pos)? {
                BlockEntity::Other(tag) => {
                    let kind = ["Book", "RecordItem", "item"].into_iter().find_map(|key| tag.compound(key));
                    let block = self.data.block(self.world.block(pos)).short_name();
                    let holds = matches!(block, "lectern" | "jukebox" | "decorated_pot");
                    (holds && slot == 0).then(|| Cow::Owned(kind.map_or(ItemStack::EMPTY, ItemStack::from_nbt)))
                }
                entity => entity.slots().get(place).map(Cow::Borrowed),
            },
            Holder::Found(Found::Player(pid)) => {
                let player = self.players.get(pid)?;
                Some(Cow::Borrowed(match slot {
                    0..=8 => &player.items[HOTBAR + place],
                    9..=35 => &player.items[MAIN + place - 9],
                    98 => player.hand(false),
                    99 => &player.items[OFFHAND],
                    100..=103 => &player.items[ARMOR + 103 - place],
                    200..=226 => player.ender.get(place - 200)?,
                    499 => &player.cursor,
                    500..=503 => &player.items[1 + place - 500],
                    _ if living => return Some(empty()),
                    _ => return None,
                }))
            }
            Holder::Found(Found::Entity(index)) => match &self.entities.get(index)?.kind {
                Kind::Item { stack, .. } => (slot == 0).then_some(Cow::Borrowed(stack)),
                Kind::Mob(mob) => match worn(mob, slot) {
                    Some(item) => Some(Cow::Borrowed(item)),
                    None => living.then(empty),
                },
                Kind::Prop(prop) => match &**prop {
                    Prop::Stand(stand) => match slot {
                        98..=103 => Some(Cow::Borrowed(&stand.items[place - 98])),
                        _ => living.then(empty),
                    },
                    Prop::Frame(frame) => (slot == 0).then_some(Cow::Borrowed(&frame.item)),
                    prop => prop.hull()?.items.get(place).map(Cow::Borrowed),
                },
                _ => None,
            },
        }
    }

    /// Number of all items that fit in these slots, and how many such slots there are
    pub fn tally_items(&self, holder: Holder, slots: &Slots, test: Option<&ItemTest>) -> (usize, usize) {
        let (mut items, mut places) = (0, 0);
        slots.visit(&|slot| self.item_at(holder, slot), &mut |item| {
            places += 1;
            if test.is_none_or(|test| test.fits(&item)) {
                items += item.count.max(0) as usize;
            }
        });
        (items, places)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_have_their_usual_numbers() {
        let numbers = |text| match Slots::parse(text) {
            Ok(Slots::These(slots)) => slots,
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!((numbers("hotbar.3"), numbers("inventory.0")), (vec![3], vec![9]));
        assert_eq!((numbers("weapon"), numbers("weapon.*")), (vec![98], vec![98, 99]));
        assert_eq!((numbers("container.*").len(), numbers("horse.14")), (54, vec![514]));
        for broken in ["", "hotbar", "hotbar.9", "inventory.-1", "weapon.head", "{type:nothing}"] {
            assert!(Slots::parse(broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn items_are_told_apart() {
        let Some(data) = crate::circuits::game_data() else { return };
        let mut sword = ItemStack::new(data.item_id("diamond_sword").unwrap(), 1);
        sword.set_damage(10);
        sword.enchant(data.registry_id("minecraft:enchantment", "minecraft:sharpness").unwrap(), 3);
        let apples = ItemStack::new(data.item_id("apple").unwrap(), 12);
        let fits =
            |text: &str, item: &ItemStack| ItemTest::parse(text).unwrap_or_else(|e| panic!("{text}: {e}")).fits(item);
        for text in [
            "*",
            "diamond_sword",
            "#swords",
            "*[damage=10]",
            "*[damage~{durability:{min:1000}},max_stack_size=1]",
            "*[enchantments~[{enchantments:sharpness,levels:{min:3}}]]",
            "*[enchantments={sharpness:3}]",
            "*[food|damage,!food]",
            "minecraft:diamond_sword[count=1]",
        ] {
            assert!(fits(text, &sword), "{text}");
        }
        for text in ["apple", "*[!damage]", "*[damage=9]", "*[food]", "*[count~{min:2}]", "*[custom_data~{a:1}]"] {
            assert!(!fits(text, &sword), "{text}");
        }
        assert!(fits("apple[food,count~{min:10,max:12}]", &apples) && !fits("*", &ItemStack::EMPTY));
        for broken in ["nothing", "#nothing", "*[", "*[nothing]", "*[damage~5]", "*[food~{}]", ""] {
            assert!(ItemTest::parse(broken).is_err(), "{broken}");
        }
    }
}
