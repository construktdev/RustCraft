//! Predicates: conditions that data packs describe in files, and that commands may also write directly.

use rc_protocol::snbt::Path;
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::{ChunkPos, Dim};

use crate::commands::Source;
use crate::content::{Holder, ItemTest, Slots, bounds, entries, full, gear};
use crate::entity::Kind;
use crate::execute::Pattern;
use crate::mobs::block_at;
use crate::player::{GameMode, Pose};
use crate::selectors::{Found, Range, within};
use crate::server::Server;

const FREE: Range = (None, None);
/// Nested as deep as this, predicates are refused. The same goes for those that refer to each other.
const MAX_DEPTH: usize = 32;

/// A number that is only known once it is needed
#[derive(Clone, Debug, PartialEq)]
pub enum Amount {
    Fixed(f64),
    Uniform(Box<[Amount; 2]>),
    /// Attempts and probability
    Binomial(Box<[Amount; 2]>),
    /// Name of the holder, or whoever it is about, with the objective and a replacement
    Score(Option<String>, String, Box<Amount>),
    Storage(String, Path, Box<Amount>),
    Math(Math, Vec<Amount>),
    If(Box<Predicate>, Box<[Amount; 2]>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Math {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Min,
    Max,
    Avg,
    Abs,
    Negate,
    Floor,
    Ceil,
    Round,
    Truncate,
    Root,
    Same,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flag {
    Ground,
    Fire,
    Sneaking,
    Sprinting,
    Swimming,
    Flying,
    Gliding,
    Baby,
    Water,
}

const FLAGS: [(&str, Flag); 9] = [
    ("is_on_ground", Flag::Ground),
    ("is_on_fire", Flag::Fire),
    ("is_sneaking", Flag::Sneaking),
    ("is_sprinting", Flag::Sprinting),
    ("is_swimming", Flag::Swimming),
    ("is_flying", Flag::Flying),
    ("is_fall_flying", Flag::Gliding),
    ("is_baby", Flag::Baby),
    ("is_in_water", Flag::Water),
];

/// What a place has to be like
#[derive(Clone, Debug, PartialEq)]
pub enum Spot {
    At([Range; 3]),
    Biome(Vec<i32>),
    /// `None` for one that does not exist here
    Dimension(Option<Dim>),
    Smoky(bool),
    Light(Range),
    Block(Pattern),
    Fluid(Vec<i32>, Vec<(String, String)>),
    Sky(bool),
}

/// One condition for an entity
#[derive(Clone, Debug, PartialEq)]
pub enum Look {
    Kind(Vec<i32>),
    /// From the place it is about: x, y, z, horizontal and absolute
    Distance([Range; 5]),
    Place(Vec<Spot>),
    /// The block it stands on
    Ground(Vec<Spot>),
    /// The block that determines how it moves
    Below(Vec<Spot>),
    /// x, y, z, speed, horizontal and vertical speed, and depth of the fall
    Movement([Range; 7]),
    /// Effect, level, duration and whether it is ambient or visible
    Effects(Vec<(i32, Range, Range, Option<bool>, Option<bool>)>),
    Data(Compound),
    Flags(Vec<(Flag, bool)>),
    Slots(Vec<(Slots, ItemTest)>),
    Every(i64),
    Vehicle(Box<Being>),
    Passenger(Box<Being>),
    Target(Box<Being>),
    Team(String),
    /// Any, all and none of these
    Tags([Option<Vec<String>>; 3]),
    Player {
        level: Range,
        food: [Range; 2],
        modes: Option<Vec<GameMode>>,
    },
    Size(Range),
    Sheared(bool),
    Raider {
        raid: Option<bool>,
        captain: Option<bool>,
    },
    OpenWater(bool),
    Lightning,
}

pub type Being = Vec<Look>;

#[derive(Clone, Debug, PartialEq)]
pub enum Predicate {
    All(Vec<Predicate>),
    Any(Vec<Predicate>),
    Not(Box<Predicate>),
    /// Something that is never or always so when a command asks
    Always(bool),
    Chance(Amount),
    /// Name of another one
    Named(String),
    Being(Being),
    Scores(Vec<(String, [Option<Amount>; 2])>),
    Place([i32; 3], Vec<Spot>),
    /// Raining and thundering
    Weather(Option<bool>, Option<bool>),
    Time(Option<i64>, [Option<Amount>; 2]),
    /// The value, whether it is whole, and its limits
    Value(Amount, bool, [Option<Amount>; 2]),
}

type Result<T> = std::result::Result<T, String>;

fn compound(tag: &Nbt) -> Result<&Compound> {
    tag.as_compound().ok_or_else(|| "Values in braces are missing".into())
}

fn limits(tag: &Compound, key: &str) -> Result<Range> {
    tag.get(key).map_or(Some(FREE), bounds).ok_or_else(|| format!("`{key}` is not a range"))
}

fn flag(tag: &Compound, key: &str) -> Option<bool> {
    tag.int(key).map(|value| value != 0)
}

fn names(tag: Option<&Nbt>) -> Result<Option<Vec<String>>> {
    match tag {
        None => Ok(None),
        Some(Nbt::String(name)) => Ok(Some(vec![name.clone()])),
        Some(Nbt::List(all)) => {
            let name = |tag: &Nbt| tag.as_str().map(str::to_owned).ok_or_else(|| "A name is missing".to_owned());
            all.iter().map(name).collect::<Result<_>>().map(Some)
        }
        _ => Err("A name is missing".into()),
    }
}

/// Properties in the form `{lit:"true"}`. Ranges of numbers are not known here.
fn props(tag: Option<&Nbt>) -> Result<Vec<(String, String)>> {
    let Some(tag) = tag else { return Ok(Vec::new()) };
    let one = |(key, value): &(String, Nbt)| match value {
        Nbt::String(value) => Ok((key.clone(), value.clone())),
        Nbt::Byte(value) => Ok((key.clone(), (*value != 0).to_string())),
        value => {
            value.as_i64().map(|v| (key.clone(), v.to_string())).ok_or_else(|| format!("`{key}` is not supported"))
        }
    };
    compound(tag)?.0.iter().map(one).collect()
}

fn read_block(tag: &Nbt) -> Result<Pattern> {
    let tag = compound(tag)?;
    if let Some(other) = tag.0.iter().map(|(key, _)| key).find(|key| !matches!(&***key, "blocks" | "state" | "nbt")) {
        return Err(format!("`{other}` is not supported for blocks"));
    }
    let blocks = match tag.get("blocks") {
        Some(blocks) => entries("minecraft:block", blocks)?.into_iter().map(|id| id as u16).collect(),
        None => Vec::new(),
    };
    let data = match tag.get("nbt") {
        Some(Nbt::String(text)) => compound(&rc_protocol::snbt::parse(text)?)?.clone(),
        Some(tag) => compound(tag)?.clone(),
        None => Compound::new(),
    };
    Ok(Pattern { blocks, props: props(tag.get("state"))?, data: Some(data).filter(|data| !data.is_empty()) })
}

fn read_place(tag: &Nbt) -> Result<Vec<Spot>> {
    let mut out = Vec::new();
    for (key, value) in &compound(tag)?.0 {
        out.push(match &**key {
            "position" => {
                let at = compound(value)?;
                Spot::At([limits(at, "x")?, limits(at, "y")?, limits(at, "z")?])
            }
            "biomes" => Spot::Biome(entries("minecraft:worldgen/biome", value)?),
            "dimension" => Spot::Dimension(Dim::by_name(value.as_str().ok_or("The dimension is missing")?)),
            "smokey" => Spot::Smoky(value.as_i64() != Some(0)),
            "light" => Spot::Light(limits(compound(value)?, "light")?),
            "block" => Spot::Block(read_block(value)?),
            "fluid" => {
                let value = compound(value)?;
                let fluids = value.get("fluids").map(|fluids| entries("minecraft:fluid", fluids)).transpose()?;
                Spot::Fluid(fluids.unwrap_or_default(), props(value.get("state"))?)
            }
            "can_see_sky" => Spot::Sky(value.as_i64() != Some(0)),
            _ => return Err(format!("`{key}` is not supported for places")),
        });
    }
    Ok(out)
}

fn read_being(tag: &Nbt, depth: usize) -> Result<Being> {
    if depth > MAX_DEPTH {
        return Err("The predicate is nested too deeply".into());
    }
    let inner = |value: &Nbt| read_being(value, depth + 1).map(Box::new);
    let mut out = Vec::new();
    for (key, value) in &compound(tag)?.0 {
        out.push(match rc_data::short(key) {
            "entity_type" => Look::Kind(entries("minecraft:entity_type", value)?),
            "distance" => {
                let value = compound(value)?;
                let [x, y, z, across, whole] = ["x", "y", "z", "horizontal", "absolute"].map(|key| limits(value, key));
                Look::Distance([x?, y?, z?, across?, whole?])
            }
            "location" => Look::Place(read_place(value)?),
            "stepping_on" => Look::Ground(read_place(value)?),
            "movement_affected_by" => Look::Below(read_place(value)?),
            "movement" => {
                let value = compound(value)?;
                let keys = ["x", "y", "z", "speed", "horizontal_speed", "vertical_speed", "fall_distance"];
                let [x, y, z, speed, across, up, fall] = keys.map(|key| limits(value, key));
                Look::Movement([x?, y?, z?, speed?, across?, up?, fall?])
            }
            "effects" => {
                let mut all = Vec::new();
                for (name, wanted) in &compound(value)?.0 {
                    let id = rc_data::data().effect_id(rc_data::short(name));
                    let (id, wanted) = (id.ok_or_else(|| format!("Unknown effect: {name}"))?, compound(wanted)?);
                    let (level, time) = (limits(wanted, "amplifier")?, limits(wanted, "duration")?);
                    all.push((id, level, time, flag(wanted, "ambient"), flag(wanted, "visible")));
                }
                Look::Effects(all)
            }
            "nbt" => Look::Data(match value {
                Nbt::String(text) => compound(&rc_protocol::snbt::parse(text)?)?.clone(),
                value => compound(value)?.clone(),
            }),
            "flags" => {
                let mut all = Vec::new();
                for (name, value) in &compound(value)?.0 {
                    let known = FLAGS.iter().find(|(known, _)| known == name);
                    let (_, flag) = known.ok_or_else(|| format!("Unknown flag: {name}"))?;
                    all.push((*flag, value.as_i64() != Some(0)));
                }
                Look::Flags(all)
            }
            "equipment" => {
                let mut all = Vec::new();
                for (name, test) in &compound(value)?.0 {
                    let slot = gear(name).ok_or_else(|| format!("Unknown part of the equipment: {name}"))?;
                    all.push((Slots::These(vec![slot]), ItemTest::read(test)?));
                }
                Look::Slots(all)
            }
            "slots" => {
                let all = compound(value)?.0.iter();
                Look::Slots(
                    all.map(|(name, test)| Ok((Slots::parse(name)?, ItemTest::read(test)?))).collect::<Result<_>>()?,
                )
            }
            "periodic_tick" => {
                Look::Every(value.as_i64().filter(|v| *v > 0).ok_or("`periodic_tick` has to be positive")?)
            }
            "vehicle" => Look::Vehicle(inner(value)?),
            "passenger" => Look::Passenger(inner(value)?),
            "targeted_entity" => Look::Target(inner(value)?),
            "team" => Look::Team(value.as_str().ok_or("The name of the team is missing")?.to_owned()),
            "entity_tags" => {
                let value = compound(value)?;
                let [any, all, none] = ["any_of", "all_of", "none_of"].map(|key| names(value.get(key)));
                Look::Tags([any?, all?, none?])
            }
            "type_specific/player" => {
                let value = compound(value)?;
                let known = ["level", "food", "gamemode"];
                if let Some((other, _)) = value.0.iter().find(|(key, _)| !known.contains(&&**key)) {
                    return Err(format!("`{other}` is not supported for players"));
                }
                let none = Compound::new();
                let food = value.compound("food").unwrap_or(&none);
                let mode = |name: String| GameMode::parse(&name).ok_or_else(|| format!("Unknown game mode: {name}"));
                let modes = names(value.get("gamemode"))?;
                Look::Player {
                    level: limits(value, "level")?,
                    food: [limits(food, "level")?, limits(food, "saturation")?],
                    modes: modes.map(|all| all.into_iter().map(mode).collect::<Result<_>>()).transpose()?,
                }
            }
            "type_specific/cube_mob" => Look::Size(limits(compound(value)?, "size")?),
            "type_specific/sheep" => Look::Sheared(flag(compound(value)?, "sheared").unwrap_or(false)),
            "type_specific/raider" => {
                let value = compound(value)?;
                Look::Raider { raid: flag(value, "has_raid"), captain: flag(value, "is_captain") }
            }
            "type_specific/fishing_hook" => Look::OpenWater(flag(compound(value)?, "in_open_water").unwrap_or(true)),
            "type_specific/lightning" if compound(value)?.is_empty() => Look::Lightning,
            _ => return Err(format!("`{key}` is not supported for entities")),
        });
    }
    // Nothing that takes long is looked at before what is quick to check.
    out.sort_by_key(|look| matches!(look, Look::Data(_) | Look::Vehicle(_) | Look::Passenger(_) | Look::Target(_)));
    Ok(out)
}

impl Amount {
    fn read(tag: &Nbt, depth: usize) -> Result<Self> {
        if depth > MAX_DEPTH {
            return Err("The predicate is nested too deeply".into());
        }
        if let Some(value) = tag.as_f64() {
            return Ok(Self::Fixed(value));
        }
        let tag = compound(tag)?;
        let part = |key: &str| {
            let part = tag.get(key).ok_or_else(|| format!("`{key}` is missing"))?;
            Self::read(part, depth + 1)
        };
        let fallback =
            || tag.get("fallback").map_or(Ok(Self::Fixed(0.0)), |tag| Self::read(tag, depth + 1)).map(Box::new);
        let text = |key: &str| tag.string(key).ok_or_else(|| format!("`{key}` is missing")).map(str::to_owned);
        // Without a type, two limits stand for any number between them.
        let kind = tag.string("type").unwrap_or("uniform");
        let math = match rc_data::short(kind) {
            "constant" => return part("value"),
            "uniform" => return Ok(Self::Uniform(Box::new([part("min")?, part("max")?]))),
            "binomial" => return Ok(Self::Binomial(Box::new([part("n")?, part("p")?]))),
            "score" => {
                let holder = match tag.get("target") {
                    Some(Nbt::Compound(target)) if target.string("type").map(rc_data::short) == Some("fixed") => {
                        Some(target.string("name").ok_or("The name of the holder is missing")?.to_owned())
                    }
                    Some(Nbt::String(name)) if name == "this" => None,
                    Some(Nbt::Compound(target)) if target.string("target") == Some("this") => None,
                    _ => return Err("Only `this` and fixed names have a score here".into()),
                };
                return Ok(Self::Score(holder, text("score")?, fallback()?));
            }
            "storage" => return Ok(Self::Storage(full(&text("storage")?), Path::parse(&text("path")?)?, fallback()?)),
            "conditional" => {
                let condition = Predicate::read_at(tag.get("condition").ok_or("The condition is missing")?, depth + 1)?;
                let other = if tag.get("on_false").is_some() { part("on_false")? } else { Self::Fixed(0.0) };
                return Ok(Self::If(Box::new(condition), Box::new([part("on_true")?, other])));
            }
            "add" => Math::Add,
            "sub" => Math::Sub,
            "mul" => Math::Mul,
            "div" => Math::Div,
            "mod" => Math::Mod,
            "min" => Math::Min,
            "max" => Math::Max,
            "avg" => Math::Avg,
            "abs" => Math::Abs,
            "negate" => Math::Negate,
            "floor" => Math::Floor,
            "ceil" => Math::Ceil,
            "round" => Math::Round,
            "truncate" => Math::Truncate,
            "sqrt" => Math::Root,
            "from_int" | "from_float" => Math::Same,
            _ => return Err(format!("Numbers of the kind `{kind}` are not supported")),
        };
        let parts = if let Some(all) = tag.list("inputs") {
            all.iter().map(|one| Self::read(one, depth + 1)).collect::<Result<Vec<_>>>()?
        } else if tag.get("input").is_some() {
            vec![part("input")?]
        } else {
            vec![part("left")?, part("right")?]
        };
        if parts.is_empty() { Err("There is nothing to calculate with".into()) } else { Ok(Self::Math(math, parts)) }
    }

    fn range(tag: &Nbt, depth: usize) -> Result<[Option<Self>; 2]> {
        match tag {
            Nbt::Compound(own) if own.get("type").is_none() => {
                let end = |key: &str| own.get(key).map(|end| Self::read(end, depth + 1)).transpose();
                Ok([end("min")?, end("max")?])
            }
            tag => Self::read(tag, depth).map(|value| [Some(value.clone()), Some(value)]),
        }
    }
}

impl Predicate {
    pub fn read(tag: &Nbt) -> Result<Self> {
        Self::read_at(tag, 0)
    }

    fn read_at(tag: &Nbt, depth: usize) -> Result<Self> {
        if depth > MAX_DEPTH {
            return Err("The predicate is nested too deeply".into());
        }
        let all = |tag: &Nbt| match tag {
            Nbt::List(all) => all.iter().map(|one| Self::read_at(one, depth + 1)).collect::<Result<Vec<_>>>(),
            one => Self::read_at(one, depth + 1).map(|one| vec![one]),
        };
        let own = match tag {
            Nbt::List(_) => return all(tag).map(Self::All),
            Nbt::String(name) => return Ok(Self::Named(full(name))),
            tag => compound(tag)?,
        };
        let part = |key: &str| own.get(key).ok_or_else(|| format!("`{key}` is missing"));
        let kind =
            own.string("type").or_else(|| own.string("condition")).ok_or("The kind of the predicate is missing")?;
        let this = || match own.string("entity") {
            Some("this") => Ok(()),
            _ => Err("With commands there is only `this` entity".to_owned()),
        };
        Ok(match rc_data::short(kind) {
            "all_of" => Self::All(all(part("terms")?)?),
            "any_of" => Self::Any(all(part("terms")?)?),
            "inverted" => Self::Not(Box::new(Self::read_at(part("term")?, depth + 1)?)),
            "random_chance" => Self::Chance(Amount::read(part("chance")?, depth)?),
            "random_chance_with_enchanted_bonus" => Self::Chance(Amount::read(part("unenchanted_chance")?, depth)?),
            "survives_explosion" => Self::Always(true),
            // Commands provide neither damage nor a tool or a block.
            "killed_by_player" | "damage_source_properties" | "match_tool" | "match_block" => Self::Always(false),
            "table_bonus" => {
                let chances = own.list("chances").unwrap_or_default();
                Self::Chance(Amount::Fixed(chances.first().and_then(Nbt::as_f64).ok_or("The chances are missing")?))
            }
            "entity_properties" => {
                this()?;
                Self::Being(own.get("predicate").map_or(Ok(Vec::new()), |tag| read_being(tag, depth))?)
            }
            "entity_scores" => {
                this()?;
                let read = |(name, tag): &(String, Nbt)| Ok((name.clone(), Amount::range(tag, depth)?));
                Self::Scores(compound(part("scores")?)?.0.iter().map(read).collect::<Result<_>>()?)
            }
            "location_check" => {
                let offset = ["offsetX", "offsetY", "offsetZ"].map(|key| own.int(key).unwrap_or(0) as i32);
                Self::Place(offset, own.get("predicate").map_or(Ok(Vec::new()), read_place)?)
            }
            "weather_check" => Self::Weather(flag(own, "raining"), flag(own, "thundering")),
            "time_check" => {
                let period = own.int("period").filter(|period| *period > 0);
                Self::Time(period, Amount::range(part("value")?, depth)?)
            }
            kind @ ("int_value_check" | "float_value_check") => {
                let value = Amount::read(part("value")?, depth)?;
                let test = part("test").or_else(|_| part("range"))?;
                Self::Value(value, kind.starts_with("int"), Amount::range(test, depth)?)
            }
            _ => return Err(format!("Predicates of the kind `{kind}` are not supported")),
        })
    }
}

impl Server {
    /// Does a predicate apply where a command is being run, and to whoever runs it?
    pub fn satisfies(&mut self, source: &Source, predicate: &Predicate) -> bool {
        self.holds_at(source, predicate, 0)
    }

    fn holds_at(&mut self, source: &Source, predicate: &Predicate, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        match predicate {
            Predicate::All(all) => all.iter().all(|one| self.holds_at(source, one, depth + 1)),
            Predicate::Any(all) => all.iter().any(|one| self.holds_at(source, one, depth + 1)),
            Predicate::Not(one) => !self.holds_at(source, one, depth + 1),
            Predicate::Always(value) => *value,
            Predicate::Chance(chance) => {
                let chance = self.reckon(source, chance, false, depth);
                self.rng.f64() < chance
            }
            Predicate::Named(name) => {
                let other = self.packs.predicate(name);
                other.is_some_and(|other| self.holds_at(source, &other, depth + 1))
            }
            Predicate::Being(looks) => {
                let found = self.actor(source);
                found.map_or(looks.is_empty(), |found| self.looks_like(self.origin(source), found, looks, 0))
            }
            Predicate::Scores(scores) => {
                let Some(found) = self.actor(source) else { return false };
                let holder = self.holder(found);
                scores.iter().all(|(name, range)| {
                    let value = self.board.value(&holder, name);
                    value.is_some_and(|value| self.in_range(source, f64::from(value), true, range, depth))
                })
            }
            Predicate::Place(offset, spots) => {
                let at = self.origin(source);
                self.fits_spots(std::array::from_fn(|i| at[i] + f64::from(offset[i])), spots)
            }
            Predicate::Weather(rain, thunder) => {
                let weather = self.world.dim.has_weather();
                let (rains, thunders) = (self.level.rain > 0.2, self.level.thunder * self.level.rain > 0.9);
                rain.is_none_or(|rain| rain == (weather && rains))
                    && thunder.is_none_or(|thunder| thunder == (weather && thunders))
            }
            Predicate::Time(period, range) => {
                let time = period.map_or(self.level.clock, |period| self.level.clock % period);
                self.in_range(source, time as f64, true, range, depth)
            }
            Predicate::Value(value, whole, range) => {
                let value = self.reckon(source, value, *whole, depth);
                self.in_range(source, value, *whole, range, depth)
            }
        }
    }

    fn in_range(&mut self, source: &Source, value: f64, whole: bool, ends: &[Option<Amount>; 2], depth: usize) -> bool {
        let [low, high] = ends.each_ref().map(|end| end.as_ref().map(|end| self.reckon(source, end, whole, depth)));
        within(value, (low, high))
    }

    /// Computes a number that is described the way predicates do it.
    pub fn compute(&mut self, source: &Source, tag: &Nbt, whole: bool) -> Result<f64> {
        let amount = Amount::read(tag, 0)?;
        Ok(self.reckon(source, &amount, whole, 0))
    }

    fn reckon(&mut self, source: &Source, amount: &Amount, whole: bool, depth: usize) -> f64 {
        if depth > MAX_DEPTH {
            return 0.0;
        }
        let depth = depth + 1;
        let value = match amount {
            Amount::Fixed(value) => *value,
            Amount::Uniform(ends) => {
                let [low, high] = ends.each_ref().map(|end| self.reckon(source, end, whole, depth));
                // Whole numbers include the upper limit.
                let spread = high - low + if whole { 1.0 } else { 0.0 };
                if high <= low { low } else { low + self.rng.f64() * spread }
            }
            Amount::Binomial(parts) => {
                let count = self.reckon(source, &parts[0], true, depth).clamp(0.0, 65_536.0) as u32;
                let chance = self.reckon(source, &parts[1], false, depth);
                (0..count).filter(|_| self.rng.f64() < chance).count() as f64
            }
            Amount::Score(holder, name, other) => {
                let holder = holder.clone().or_else(|| self.actor(source).map(|found| self.holder(found)));
                match holder.and_then(|holder| self.board.value(&holder, name)) {
                    Some(value) => f64::from(value),
                    None => self.reckon(source, other, whole, depth),
                }
            }
            Amount::Storage(name, path, other) => {
                let found = self.stash.get(name).map(|tag| path.find(tag)).unwrap_or_default();
                match found.first().and_then(Nbt::as_f64) {
                    Some(value) => value,
                    None => self.reckon(source, other, whole, depth),
                }
            }
            Amount::If(condition, values) => {
                let index = usize::from(!self.holds_at(source, condition, depth));
                self.reckon(source, &values[index], whole, depth)
            }
            Amount::Math(math, parts) => {
                let all: Vec<f64> = parts.iter().map(|part| self.reckon(source, part, whole, depth)).collect();
                let fold = |step: fn(f64, f64) -> f64| all.iter().copied().reduce(step).unwrap_or(0.0);
                match math {
                    Math::Add => fold(|a, b| a + b),
                    Math::Sub => fold(|a, b| a - b),
                    Math::Mul => fold(|a, b| a * b),
                    Math::Div => fold(|a, b| if b == 0.0 { 0.0 } else { a / b }),
                    Math::Mod => fold(|a, b| if b == 0.0 { 0.0 } else { a % b }),
                    Math::Min => fold(f64::min),
                    Math::Max => fold(f64::max),
                    Math::Avg => fold(|a, b| a + b) / all.len() as f64,
                    Math::Abs => all[0].abs(),
                    Math::Negate => -all[0],
                    Math::Floor => all[0].floor(),
                    Math::Ceil => all[0].ceil(),
                    Math::Round => all[0].round(),
                    Math::Truncate => all[0].trunc(),
                    Math::Root => all[0].max(0.0).sqrt(),
                    Math::Same => all[0],
                }
            }
        };
        if !whole {
            value
        } else if matches!(amount, Amount::Uniform(_)) {
            value.floor()
        } else {
            value.trunc()
        }
    }

    fn fits_spots(&self, pos: [f64; 3], spots: &[Spot]) -> bool {
        let block = block_at(pos);
        spots.iter().all(|spot| match spot {
            Spot::At(ranges) => (0..3).all(|i| within(pos[i], ranges[i])),
            Spot::Dimension(dim) => *dim == Some(self.world.dim),
            // Nothing else is known about places that are not loaded.
            _ if !self.world.is_loaded(ChunkPos::of(block)) => false,
            Spot::Biome(ids) => {
                let live = self.world.live(ChunkPos::of(block));
                live.is_some_and(|live| ids.contains(&i32::from(live.chunk.biome(block.x, block.y, block.z))))
            }
            Spot::Smoky(wanted) => self.smoky(block) == *wanted,
            Spot::Light(range) => {
                let (sky, lamp) = self.brightness(block);
                within(f64::from(lamp.max(sky - self.darkness())), *range)
            }
            Spot::Block(pattern) => self.fits_block(block, pattern),
            Spot::Fluid(fluids, props) => {
                let state = self.world.block(block);
                let kind = match self.data.fluid[usize::from(state)] {
                    0 if self.world.waterlogged(state) => 1,
                    kind => kind,
                };
                let source = self.data.has(state, rc_data::state_flags::FLUID_SOURCE) || self.world.waterlogged(state);
                let name = match (kind, source) {
                    (0, _) => "empty",
                    (1, true) => "water",
                    (1, false) => "flowing_water",
                    (_, true) => "lava",
                    (_, false) => "flowing_lava",
                };
                let id = self.data.registry_id("minecraft:fluid", &full(name));
                (fluids.is_empty() || id.is_some_and(|id| fluids.contains(&id)))
                    && props.iter().all(|(key, value)| self.data.prop(state, key) == Some(value))
            }
            Spot::Sky(wanted) => (self.world.dim.has_sky() && self.brightness(block).0 == 15) == *wanted,
        })
    }

    /// Does a campfire burn below, close enough for its smoke?
    fn smoky(&self, pos: BlockPos) -> bool {
        for down in 1..=5 {
            let below = pos.offset(0, -down, 0);
            let state = self.world.block(below);
            let name = self.data.block(state).short_name();
            if matches!(name, "campfire" | "soul_campfire") {
                return self.data.prop(state, "lit") == Some("true");
            }
            if self.data.is_full_cube(state) {
                return false;
            }
        }
        false
    }

    /// Does the block there look like this, and does it contain the data?
    pub fn fits_block(&self, pos: BlockPos, pattern: &Pattern) -> bool {
        self.world.get(pos).is_some_and(|state| {
            pattern.fits(self.data, state)
                && pattern.data.as_ref().is_none_or(|wanted| self.block_tag(pos).is_ok_and(|own| own.covers(wanted)))
        })
    }

    fn looks_like(&self, origin: [f64; 3], found: Found, looks: &[Look], depth: usize) -> bool {
        if looks.is_empty() {
            return true;
        }
        let Some((pos, ..)) = self.stance(found).filter(|_| depth <= MAX_DEPTH) else { return false };
        let player = match found {
            Found::Player(pid) => self.players.get(pid),
            Found::Entity(_) => None,
        };
        let entity = match found {
            Found::Entity(index) => self.entities.get(index),
            Found::Player(_) => None,
        };
        let mob = entity.and_then(|entity| match &entity.kind {
            Kind::Mob(mob) => Some(&**mob),
            _ => None,
        });
        let other = |id: i32, looks: &[Look]| {
            let other = self.players.by_entity(id).map(Found::Player);
            let other = other.or_else(|| self.entities.by_id(id).map(Found::Entity));
            other.is_some_and(|other| self.looks_like(origin, other, looks, depth + 1))
        };
        looks.iter().all(|look| match look {
            Look::Kind(kinds) => {
                let kind = match (entity, mob) {
                    (_, Some(mob)) => Some(mob.species.kind),
                    (Some(entity), _) => self.data.registry_id("minecraft:entity_type", &full(self.kind_name(entity))),
                    _ => Some(self.ids.player),
                };
                kind.is_some_and(|kind| kinds.contains(&kind))
            }
            Look::Distance(ranges) => {
                let [x, y, z] = std::array::from_fn(|i| (pos[i] - origin[i]).abs());
                let values = [x, y, z, x.hypot(z), x.hypot(y).hypot(z)];
                values.iter().zip(ranges).all(|(value, range)| within(*value, *range))
            }
            Look::Place(spots) => self.fits_spots(pos, spots),
            Look::Ground(spots) => {
                let ground = player.map_or_else(|| entity.is_some_and(|e| e.ground), |player| player.ground);
                ground && self.fits_spots([pos[0], pos[1] - 0.2, pos[2]], spots)
            }
            Look::Below(spots) => self.fits_spots([pos[0], pos[1] - 0.5, pos[2]], spots),
            Look::Movement(ranges) => {
                let (motion, fall) = match (player, entity) {
                    (Some(player), _) => {
                        (std::array::from_fn(|i| player.trail[0][i] - player.trail[1][i]), player.fall)
                    }
                    (_, Some(entity)) => (entity.velocity, 0.0),
                    _ => ([0.0; 3], 0.0),
                };
                // The game counts in blocks per second.
                let [x, y, z] = motion.map(|v: f64| v * 20.0);
                let values = [x, y, z, x.hypot(y).hypot(z), x.hypot(z), y.abs(), fall];
                values.iter().zip(ranges).all(|(value, range)| within(*value, *range))
            }
            Look::Effects(wanted) => wanted.iter().all(|(id, level, time, ambient, visible)| {
                player.is_some_and(|player| {
                    player.effects.active().filter(|effect| effect.id == *id).any(|effect| {
                        let ticks = if effect.ticks < 0 { f64::from(i32::MAX) } else { f64::from(effect.ticks) };
                        within(f64::from(effect.level), *level)
                            && within(ticks, *time)
                            && ambient.is_none_or(|ambient| ambient == (effect.ambient))
                            && visible.is_none_or(|visible| visible == (effect.particles))
                    })
                })
            }),
            Look::Data(wanted) => self.entity_covers(found, wanted),
            Look::Flags(flags) => flags.iter().all(|(flag, wanted)| {
                let has = match (flag, player) {
                    (Flag::Ground, Some(player)) => player.ground,
                    (Flag::Ground, None) => entity.is_some_and(|entity| entity.ground),
                    (Flag::Fire, Some(player)) => player.fire > 0,
                    (Flag::Fire, None) => mob.is_some_and(|mob| mob.fire > 0),
                    (Flag::Water, _) => {
                        let state = self.world.block(block_at(pos));
                        self.data.fluid[usize::from(state)] == 1 || self.world.waterlogged(state)
                    }
                    (Flag::Baby, _) => mob.is_some_and(crate::mobs::Mob::baby),
                    (_, None) => false,
                    (Flag::Sneaking, Some(player)) => player.sneaking,
                    (Flag::Sprinting, Some(player)) => player.sprinting,
                    (Flag::Swimming, Some(player)) => player.pose == Pose::Swimming,
                    (Flag::Flying, Some(player)) => player.flying || player.soar.gliding > 0,
                    (Flag::Gliding, Some(player)) => player.soar.gliding > 0,
                };
                has == *wanted
            }),
            Look::Slots(all) => {
                all.iter().all(|(slots, test)| self.tally_items(Holder::Found(found), slots, Some(test)).0 > 0)
            }
            Look::Every(ticks) => {
                // Players count the ticks of the world, they have no age of their own.
                let age = entity.map_or(self.world.tick as i64, |entity| i64::from(entity.age));
                age % ticks == 0
            }
            Look::Vehicle(looks) => {
                let vehicle = player.map_or_else(|| entity.and_then(|e| e.vehicle), |player| player.vehicle);
                vehicle.is_some_and(|id| other(id, looks))
            }
            Look::Passenger(looks) => entity.is_some_and(|entity| entity.riders.iter().any(|id| other(*id, looks))),
            Look::Target(looks) => mob.and_then(|mob| mob.target).is_some_and(|id| other(id, looks)),
            Look::Team(name) => self.board.teams.name_of(&self.holder(found)) == Some(name),
            Look::Tags([any, all, none]) => {
                let tags = self.tags(found);
                any.as_ref().is_none_or(|any| any.iter().any(|tag| tags.contains(tag)))
                    && all.as_ref().is_none_or(|all| all.iter().all(|tag| tags.contains(tag)))
                    && !none.as_ref().is_some_and(|none| none.iter().any(|tag| tags.contains(tag)))
            }
            Look::Player { level, food, modes } => player.is_some_and(|player| {
                within(f64::from(player.xp_level), *level)
                    && within(f64::from(player.food), food[0])
                    && within(f64::from(player.saturation), food[1])
                    && modes.as_ref().is_none_or(|modes| modes.contains(&player.mode))
            }),
            Look::Size(range) => {
                let cube = mob.filter(|mob| matches!(mob.species.name, "slime" | "magma_cube" | "sulfur_cube"));
                cube.is_some_and(|mob| within(f64::from(mob.size), *range))
            }
            Look::Sheared(wanted) => mob.is_some_and(|mob| mob.species.name == "sheep" && mob.sheared == *wanted),
            Look::Raider { raid, captain } => mob.is_some_and(|mob| {
                let band = mob.band.as_ref();
                crate::species::RAIDERS.contains(&mob.species.name)
                    && raid.is_none_or(|raid| raid == band.is_some_and(|band| band.raid.is_some()))
                    && captain.is_none_or(|captain| captain == band.is_some_and(|band| band.captain))
            }),
            Look::OpenWater(wanted) => entity.is_some_and(|entity| match &entity.kind {
                Kind::Missile(missile) => {
                    matches!(missile.bolt, Some(crate::boss::Bolt::Float(float)) if float.open == *wanted)
                }
                _ => false,
            }),
            Look::Lightning => entity.is_some_and(|entity| self.kind_name(entity) == "lightning_bolt"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Predicate> {
        Predicate::read(&rc_protocol::snbt::parse(text)?)
    }

    #[test]
    fn predicates_are_read() {
        if crate::circuits::game_data().is_none() {
            return;
        }
        assert_eq!(read("\"a:b\""), Ok(Predicate::Named("a:b".into())));
        assert!(matches!(read("[]"), Ok(Predicate::All(all)) if all.is_empty()));
        for text in [
            r#"{type:"minecraft:inverted",term:{type:"random_chance",chance:0.5}}"#,
            r##"{type:entity_properties,entity:this,predicate:{"minecraft:flags":{is_baby:true},"minecraft:entity_type":"#undead"}}"##,
            r##"{type:entity_properties,entity:this,predicate:{location:{block:{blocks:"#logs",state:{axis:y}}}}}"##,
            r#"{type:entity_properties,entity:this,predicate:{equipment:{mainhand:{items:stick,count:{min:2}}}}}"#,
            r#"{type:location_check,offsetY:-1,predicate:{biomes:plains,light:{light:{max:7}}}}"#,
            r#"{type:time_check,clock:overworld,period:24000,value:{min:0,max:12000}}"#,
            r#"{type:int_value_check,value:{type:score,target:this,score:a},test:{min:1}}"#,
        ] {
            read(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        }
        for text in [
            "5",
            "{}",
            "{type:nothing}",
            "{type:inverted}",
            "{type:entity_properties,entity:attacker,predicate:{}}",
            "{type:entity_properties,entity:this,predicate:{shoe_size:5}}",
            "{type:location_check,predicate:{biomes:nowhere}}",
        ] {
            assert!(read(text).is_err(), "{text}");
        }
        assert!(read(&format!("{}{}", "[".repeat(60), "]".repeat(60))).is_err());
    }
}
