//! `/execute`: runs commands as someone else, somewhere else or only under a condition.

use std::cmp::Ordering;
use std::sync::Arc;

use rc_data::GameData;
use rc_protocol::snbt::{self, Path};
use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::chunk::MIN_Y;
use rc_world::{ChunkPos, Dim};

use crate::commands::{Arg, Args, Source, number};
use crate::content::{Form, Holder, ItemTest, Slots, full};
use crate::entity::Kind;
use crate::predicates::Predicate;
use crate::props::Prop;
use crate::selectors::{self, Found, Range, Target};
use crate::server::Server;
use crate::species;
use crate::world::Pid;

/// `if blocks` compares at most this many blocks.
const MAX_COMPARED: i64 = 32_768;
/// Ticks for which someone is remembered as the attacker
const GRUDGE: u64 = 100;

/// Someone who stays the same even if others disappear in the meantime
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Player(Pid),
    /// Network ID
    Entity(i32),
}

/// A value in the data of something, its type and what the result is multiplied with
#[derive(Debug, PartialEq)]
struct Goal {
    path: Path,
    form: Form,
    scale: f64,
}

/// Where a result goes
enum Sink {
    /// Holders and objective
    Score(Vec<String>, String),
    Block(Dim, BlockPos, Arc<Goal>),
    Entity(Dim, Who, Arc<Goal>),
    Storage(String, Arc<Goal>),
    /// Bar, and whether its maximum is meant
    Bar(String, bool),
}

/// Someone who waits for the result of a command
struct Store {
    /// Whole result or just the success
    whole: bool,
    sink: Sink,
    before: Option<Arc<Store>>,
}

/// Circumstances under which a part of `/execute` runs a command
#[derive(Clone)]
pub struct Scene {
    /// Gave the command, receives the answers and determines the rights. Shared, so that branches are cheap.
    pub base: Arc<Source>,
    pub who: Option<Who>,
    pub dim: Dim,
    pub pos: [f64; 3],
    pub yaw: f32,
    pub pitch: f32,
    /// `^` and `facing` start at the eyes instead of the feet.
    pub eyes: bool,
    /// Who gets the result
    stores: Option<Arc<Store>>,
    /// What the last condition has counted
    count: usize,
}

impl Scene {
    /// The same circumstances, but for someone else and where they are
    pub fn of(self, server: &Server, found: Found) -> Self {
        let (pos, yaw, pitch) = server.stance(found).unwrap_or((self.pos, self.yaw, self.pitch));
        Self { who: server.lasting(found), dim: server.dim_of(found), pos, yaw, pitch, ..self }
    }
}

const STEPS: &[&str] = &[
    "align",
    "anchored",
    "as",
    "at",
    "facing",
    "if",
    "in",
    "on",
    "positioned",
    "rotated",
    "run",
    "store",
    "summon",
    "unless",
];
const TESTS: Arg = Arg::Choice(&[
    "biome",
    "block",
    "blocks",
    "data",
    "dimension",
    "entity",
    "function",
    "items",
    "loaded",
    "predicate",
    "score",
    "slots",
    "stopwatch",
]);
const OWNERS: Arg = Arg::Choice(&["block", "entity"]);
const SOURCES: Arg = Arg::Choice(&["block", "entity", "storage"]);
const SINKS: Arg = Arg::Choice(&["block", "bossbar", "entity", "score", "storage"]);
const FORMS: Arg = Arg::Choice(&Form::NAMES);
const KINDS: Arg = Arg::Choice(&["result", "success"]);
const COMPARISONS: Arg = Arg::Choice(&["<", "<=", "=", ">=", ">", "matches"]);
const ANCHORS: Arg = Arg::Choice(&["eyes", "feet"]);
const RELATIONS: &[&str] = &["attacker", "controller", "leasher", "origin", "owner", "passengers", "target", "vehicle"];
const GROUNDS: &[&str] = &["motion_blocking", "motion_blocking_no_leaves", "ocean_floor", "world_surface"];
const AXES: Arg = Arg::Choice(&["xyz", "xz", "y", "x", "z"]);
const DIMENSIONS: Arg = Arg::Choice(&["overworld", "the_end", "the_nether"]);
const P: Arg = Arg::Position;

/// What a part expects, depending on the words after it
fn shape(name: &str, next: &[&str]) -> Option<&'static [Arg]> {
    Some(match (name, next.first().copied().unwrap_or_default()) {
        ("as" | "at", _) => &[Arg::Target],
        ("align", _) => &[AXES],
        ("anchored", _) => &[ANCHORS],
        ("positioned", "as") => &[Arg::Any, Arg::Target],
        ("positioned", "over") => &[Arg::Any, Arg::Choice(GROUNDS)],
        ("positioned", _) => &[Arg::Choice(&["~", "^", "as", "over"]), P, P],
        ("rotated", "as") => &[Arg::Any, Arg::Target],
        ("rotated", _) => &[Arg::Choice(&["~", "as"]), P],
        ("facing", "entity") => &[Arg::Any, Arg::Target, ANCHORS],
        ("facing", _) => &[Arg::Choice(&["~", "^", "entity"]), P, P],
        ("in", _) => &[DIMENSIONS],
        ("on", _) => &[Arg::Choice(RELATIONS)],
        ("summon", _) => &[Arg::Creature],
        ("if" | "unless", "block") => &[TESTS, P, P, P, Arg::Block],
        ("if" | "unless", "blocks") => &[TESTS, P, P, P, P, P, P, P, P, P, Arg::Choice(&["all", "masked"])],
        ("if" | "unless", "biome") => &[TESTS, P, P, P, Arg::Biome],
        ("if" | "unless", "loaded") => &[TESTS, P, P, P],
        ("if" | "unless", "entity") => &[TESTS, Arg::Target],
        ("if" | "unless", "dimension") => &[TESTS, DIMENSIONS],
        ("if" | "unless", "score") if next.get(3) == Some(&"matches") => {
            &[TESTS, Arg::Target, Arg::Objective, COMPARISONS, Arg::Any]
        }
        ("if" | "unless", "score") => &[TESTS, Arg::Target, Arg::Objective, COMPARISONS, Arg::Target, Arg::Objective],
        ("if" | "unless", "data") => match next.get(1) {
            Some(&"block") => &[TESTS, SOURCES, P, P, P, Arg::Any],
            Some(&"entity") => &[TESTS, SOURCES, Arg::Target, Arg::Any],
            Some(&"storage") => &[TESTS, SOURCES, Arg::Storage, Arg::Any],
            _ => &[TESTS, SOURCES],
        },
        ("if" | "unless", "items") => match next.get(1) {
            Some(&"block") => &[TESTS, OWNERS, P, P, P, Arg::Slots, Arg::Item],
            Some(&"entity") => &[TESTS, OWNERS, Arg::Target, Arg::Slots, Arg::Item],
            _ => &[TESTS, OWNERS],
        },
        ("if" | "unless", "slots") => match next.get(1) {
            Some(&"block") => &[TESTS, OWNERS, P, P, P, Arg::Slots],
            Some(&"entity") => &[TESTS, OWNERS, Arg::Target, Arg::Slots],
            _ => &[TESTS, OWNERS],
        },
        ("if" | "unless", "function") => &[TESTS, Arg::Function],
        ("if" | "unless", "predicate") => &[TESTS, Arg::Predicate],
        ("if" | "unless", "stopwatch") => &[TESTS, Arg::Stopwatch, Arg::Any],
        ("if" | "unless", _) => &[TESTS],
        ("store", _) => match next.get(1) {
            Some(&"block") => &[KINDS, SINKS, P, P, P, Arg::Any, FORMS, Arg::Any],
            Some(&"bossbar") => &[KINDS, SINKS, Arg::Bar, Arg::Choice(&["max", "value"])],
            Some(&"entity") => &[KINDS, SINKS, Arg::Target, Arg::Any, FORMS, Arg::Any],
            Some(&"storage") => &[KINDS, SINKS, Arg::Storage, Arg::Any, FORMS, Arg::Any],
            Some(&"score") => &[KINDS, SINKS, Arg::Target, Arg::Objective],
            _ => &[KINDS, SINKS],
        },
        _ => return None,
    })
}

/// What may follow after these words
pub enum Hint<'a, 'b> {
    Arg(Arg),
    /// A command of its own, starting with its name
    Command(&'b [&'a str]),
}

pub fn expected<'a, 'b>(words: &'b [&'a str]) -> Hint<'a, 'b> {
    let mut at = 0;
    while let Some(name) = words.get(at) {
        let rest = &words[at + 1..];
        if *name == "run" {
            return Hint::Command(rest);
        }
        let Some(args) = shape(name, rest) else { return Hint::Arg(Arg::Any) };
        if let Some(arg) = args.get(rest.len()) {
            return Hint::Arg(*arg);
        }
        at += 1 + args.len();
    }
    Hint::Arg(Arg::Choice(STEPS))
}

type Triple<'a> = [&'a str; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relation {
    Attacker,
    Controller,
    Leasher,
    Origin,
    Owner,
    Passengers,
    Target,
    Vehicle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ground {
    Motion,
    MotionNoLeaves,
    OceanFloor,
    Surface,
}

/// Blocks of a kind or a tag. Only the named properties and data have to match.
#[derive(Clone, Debug, PartialEq)]
pub struct Pattern {
    /// Any block if empty
    pub blocks: Vec<u16>,
    pub props: Vec<(String, String)>,
    pub data: Option<Compound>,
}

impl Pattern {
    fn parse(data: &GameData, text: &str) -> Result<Self, String> {
        let (text, tag) = text.split_at(text.find('{').unwrap_or(text.len()));
        let wanted = match tag {
            "" => None,
            tag => match snbt::parse(tag)? {
                Nbt::Compound(tag) => Some(tag).filter(|tag| !tag.is_empty()),
                _ => None,
            },
        };
        let text = text.to_ascii_lowercase();
        let unknown = || format!("Unknown block: {text}");
        let (name, props) = match text.split_once('[') {
            Some((name, props)) => (name, props.strip_suffix(']').ok_or_else(unknown)?),
            None => (text.as_str(), ""),
        };
        let blocks: Vec<u16> = match name.strip_prefix('#') {
            Some(tag) => data.tag("minecraft:block", &full(tag)).iter().map(|id| *id as u16).collect(),
            None => data.block_id(name).into_iter().collect(),
        };
        if blocks.is_empty() {
            return Err(unknown());
        }
        let mut out = Self { blocks, props: Vec::new(), data: wanted };
        for pair in props.split(',').filter(|pair| !pair.trim().is_empty()) {
            let (key, value) = pair.split_once('=').ok_or_else(unknown)?;
            let (key, value) = (key.trim(), value.trim());
            let known = out.blocks.iter().any(|block| {
                let props = &data.blocks[usize::from(*block)].props;
                props.iter().any(|prop| &*prop.name == key && prop.values.iter().any(|known| &**known == value))
            });
            if !known {
                return Err(format!("{name} has no property {key}={value}"));
            }
            out.props.push((key.to_owned(), value.to_owned()));
        }
        Ok(out)
    }

    /// Compares everything but the data.
    pub fn fits(&self, data: &GameData, state: u16) -> bool {
        (self.blocks.is_empty() || self.blocks.contains(&data.block_of[usize::from(state)]))
            && self.props.iter().all(|(key, value)| data.prop(state, key) == Some(value))
    }
}

/// Who has the data or the slots
#[derive(Debug, PartialEq)]
enum Owner<'a> {
    Block(Triple<'a>),
    Entity(Target<'a>),
    Storage(String),
}

#[derive(Debug, PartialEq)]
enum Test<'a> {
    Block(Triple<'a>, Pattern),
    Blocks {
        from: Triple<'a>,
        to: Triple<'a>,
        other: Triple<'a>,
        masked: bool,
    },
    Biome(Triple<'a>, Vec<i32>),
    Loaded(Triple<'a>),
    Entity(Target<'a>),
    Data(Owner<'a>, Path),
    /// Counts items, or the slots themselves without a test.
    Slots(Owner<'a>, Slots, Option<ItemTest>),
    Function(&'a str),
    Predicate(Predicate),
    Stopwatch(&'a str, Range),
    /// `None` stands for one that never exists here
    Dimension(Option<Dim>),
    /// Holder and objective, twice
    Score(Target<'a>, &'a str, Ordering, bool, Target<'a>, &'a str),
    Matches(Target<'a>, &'a str, Range),
}

/// Where a result is to go, still without the ones who are meant
#[derive(Debug, PartialEq)]
enum Wish<'a> {
    Score(Target<'a>, &'a str),
    Data(Owner<'a>, Arc<Goal>),
    Bar(&'a str, bool),
}

#[derive(Debug, PartialEq)]
enum Step<'a> {
    As(Target<'a>),
    At(Target<'a>),
    Align([bool; 3]),
    In(Dim),
    Anchored(bool),
    Place(Triple<'a>),
    PlaceAs(Target<'a>),
    PlaceOver(Ground),
    Turn([&'a str; 2]),
    TurnAs(Target<'a>),
    Face(Triple<'a>),
    FaceEntity(Target<'a>, bool),
    On(Relation),
    Summon(&'a str),
    If(bool, Test<'a>),
    /// Whole result or just the success
    Store(bool, Wish<'a>),
}

fn triple<'a>(words: &[&'a str]) -> Triple<'a> {
    std::array::from_fn(|i| words[i])
}

/// Reads who has something and returns the remaining words.
fn owner<'a, 'b>(kind: &str, words: &'b [&'a str]) -> Result<(Owner<'a>, &'b [&'a str]), String> {
    Ok(match kind {
        "block" => (Owner::Block(triple(words)), &words[3..]),
        "entity" => (Owner::Entity(Target::parse(words[0])?), &words[1..]),
        "storage" => (Owner::Storage(full(words[0])), &words[1..]),
        _ => return Err(format!("`{kind}` does not fit here")),
    })
}

fn dimension(word: &str) -> Result<Option<Dim>, String> {
    Dim::by_name(word).map(Some).ok_or_else(|| format!("Unknown dimension: {word}"))
}

fn missing(name: &str) -> String {
    format!("The dimension {} does not exist here", rc_data::short(name))
}

/// Takes a line apart. The second value is the command after `run`.
fn parse<'a>(data: &GameData, args: &Args<'a>) -> Result<(Vec<Step<'a>>, Option<&'a str>), String> {
    let words = &args.words;
    let (mut steps, mut at) = (Vec::new(), 0);
    while let Some(name) = words.get(at) {
        if *name == "run" {
            let next = words.get(at + 1).ok_or("A command is missing after `run`")?;
            // Not nested, so that endless chains do no harm
            if rc_data::short(next.trim_start_matches('/')) == "execute" {
                at += 2;
                continue;
            }
            return Ok((steps, Some(args.rest(at + 1))));
        }
        let rest = &words[at + 1..];
        let known = shape(name, rest);
        let count = known.ok_or_else(|| format!("`{name}` is not a part of /execute"))?.len();
        let rest = rest.get(..count).ok_or_else(|| format!("Something is missing after `{name}`"))?;
        steps.push(parse_step(data, name, rest)?);
        at += 1 + count;
    }
    match steps.last() {
        Some(Step::If(_, Test::Function(_))) => Err("A command is missing after the function".into()),
        Some(Step::If(..)) => Ok((steps, None)),
        _ => Err("Usage: /execute <parts> run <command>".into()),
    }
}

fn parse_step<'a>(data: &GameData, name: &str, words: &[&'a str]) -> Result<Step<'a>, String> {
    let bad = |word: &str| format!("`{word}` does not fit after `{name}`");
    let eyes = |word: &str| match word {
        "eyes" => Ok(true),
        "feet" => Ok(false),
        _ => Err(bad(word)),
    };
    Ok(match (name, words[0]) {
        ("as", who) => Step::As(Target::parse(who)?),
        ("at", who) => Step::At(Target::parse(who)?),
        ("align", axes) => {
            let picked = ['x', 'y', 'z'].map(|axis| axes.contains(axis));
            if picked.iter().filter(|on| **on).count() != axes.len() {
                return Err(bad(axes));
            }
            Step::Align(picked)
        }
        ("anchored", word) => Step::Anchored(eyes(word)?),
        ("positioned", "as") => Step::PlaceAs(Target::parse(words[1])?),
        ("positioned", "over") => Step::PlaceOver(match words[1] {
            "motion_blocking" => Ground::Motion,
            "motion_blocking_no_leaves" => Ground::MotionNoLeaves,
            "ocean_floor" => Ground::OceanFloor,
            "world_surface" => Ground::Surface,
            word => return Err(bad(word)),
        }),
        ("positioned", _) => Step::Place(triple(words)),
        ("rotated", "as") => Step::TurnAs(Target::parse(words[1])?),
        ("rotated", yaw) => Step::Turn([yaw, words[1]]),
        ("facing", "entity") => Step::FaceEntity(Target::parse(words[1])?, eyes(words[2])?),
        ("facing", _) => Step::Face(triple(words)),
        ("in", word) => Step::In(dimension(word)?.ok_or_else(|| missing(word))?),
        ("on", word) => Step::On(match word {
            "attacker" => Relation::Attacker,
            "controller" => Relation::Controller,
            "leasher" => Relation::Leasher,
            "origin" => Relation::Origin,
            "owner" => Relation::Owner,
            "passengers" => Relation::Passengers,
            "target" => Relation::Target,
            "vehicle" => Relation::Vehicle,
            _ => return Err(bad(word)),
        }),
        ("summon", word) => {
            if Prop::by_name(word).is_none() && species::by_name(word).is_none() {
                return Err(format!("The creature `{word}` does not exist here"));
            }
            Step::Summon(word)
        }
        ("store", kind @ ("result" | "success")) => {
            let wish = match words[1] {
                "score" => Wish::Score(Target::parse(words[2])?, words[3]),
                "bossbar" if matches!(words[3], "max" | "value") => Wish::Bar(words[2], words[3] == "max"),
                place @ ("block" | "entity" | "storage") => {
                    let (owner, rest) = owner(place, &words[2..])?;
                    let form = Form::parse(rest[1]).ok_or_else(|| bad(rest[1]))?;
                    Wish::Data(owner, Arc::new(Goal { path: Path::parse(rest[0])?, form, scale: number(rest[2])? }))
                }
                word => return Err(bad(word)),
            };
            Step::Store(kind == "result", wish)
        }
        ("store", word) => return Err(bad(word)),
        (_, kind) => {
            let test = match kind {
                "block" => Test::Block(triple(&words[1..]), Pattern::parse(data, words[4])?),
                "blocks" => {
                    let masked = match words[10] {
                        "all" => false,
                        "masked" => true,
                        word => return Err(bad(word)),
                    };
                    let [from, to, other] = [1, 4, 7].map(|at| triple(&words[at..]));
                    Test::Blocks { from, to, other, masked }
                }
                "biome" => {
                    let registry = "minecraft:worldgen/biome";
                    let ids = match words[4].strip_prefix('#') {
                        Some(tag) => data.tag(registry, &full(tag)).to_vec(),
                        None => data.registry_id(registry, &full(words[4])).into_iter().collect(),
                    };
                    if ids.is_empty() {
                        return Err(format!("Unknown biome: {}", words[4]));
                    }
                    Test::Biome(triple(&words[1..]), ids)
                }
                "loaded" => Test::Loaded(triple(&words[1..])),
                "entity" => Test::Entity(Target::parse(words[1])?),
                "score" if words[3] == "matches" => {
                    let limits = selectors::range(words[4]).ok_or_else(|| bad(words[4]))?;
                    Test::Matches(Target::parse(words[1])?, words[2], limits)
                }
                "score" => {
                    // Order that is asked for, and whether equality counts too
                    let (order, equal) = match words[3] {
                        "<" => (Ordering::Less, false),
                        "<=" => (Ordering::Less, true),
                        "=" => (Ordering::Equal, true),
                        ">=" => (Ordering::Greater, true),
                        ">" => (Ordering::Greater, false),
                        word => return Err(bad(word)),
                    };
                    Test::Score(Target::parse(words[1])?, words[2], order, equal, Target::parse(words[4])?, words[5])
                }
                "dimension" => Test::Dimension(dimension(words[1])?),
                "data" if words.len() > 2 => {
                    let (owner, rest) = owner(words[1], &words[2..])?;
                    Test::Data(owner, Path::parse(rest[0])?)
                }
                "items" | "slots" if words.len() > 2 => {
                    let (owner, rest) = owner(words[1], &words[2..])?;
                    Test::Slots(
                        owner,
                        Slots::parse(rest[0])?,
                        rest.get(1).map(|text| ItemTest::parse(text)).transpose()?,
                    )
                }
                "data" | "items" | "slots" => return Err(bad(words[1])),
                "function" => Test::Function(words[1]),
                "predicate" if words[1].starts_with(['{', '[']) => {
                    Test::Predicate(Predicate::read(&snbt::parse(words[1])?)?)
                }
                "predicate" => Test::Predicate(Predicate::Named(full(words[1]))),
                "stopwatch" => Test::Stopwatch(words[1], selectors::range(words[2]).ok_or_else(|| bad(words[2]))?),
                _ => return Err(format!("`{name} {kind}` is not supported")),
            };
            Step::If(name == "if", test)
        }
    })
}

/// View direction from one point to another
fn toward(from: [f64; 3], to: [f64; 3]) -> (f32, f32) {
    let [x, y, z]: [f64; 3] = std::array::from_fn(|i| to[i] - from[i]);
    let turn = |degrees: f64| ((degrees + 180.0).rem_euclid(360.0) - 180.0) as f32;
    (turn(z.atan2(x).to_degrees() - 90.0), turn(-y.atan2(x.hypot(z)).to_degrees()))
}

/// Makes this the branch whose turn it is, without a new allocation if possible.
fn settle(here: &mut Source, scene: Scene) {
    match here {
        Source::Scene(own) => **own = scene,
        other => *other = Source::Scene(Box::new(scene)),
    }
}

impl Server {
    // ---- Who and where ------------------------------------------------------------------

    /// Whoever carries out a command, if they still exist
    pub fn actor(&self, source: &Source) -> Option<Found> {
        match source {
            Source::Player(pid) => self.still_there(Who::Player(*pid)),
            Source::Scene(scene) => self.still_there(scene.who?),
            _ => None,
        }
    }

    /// The player who carries out a command
    pub fn caller(&self, source: &Source) -> Option<Pid> {
        match self.actor(source)? {
            Found::Player(pid) => Some(pid),
            Found::Entity(_) => None,
        }
    }

    pub fn dim_of(&self, found: Found) -> Dim {
        match found {
            Found::Player(pid) => self.players.get(pid).map_or(self.world.dim, |player| player.dim),
            Found::Entity(_) => self.world.dim,
        }
    }

    fn still_there(&self, who: Who) -> Option<Found> {
        match who {
            Who::Player(pid) => self.players.get(pid).map(|_| Found::Player(pid)),
            Who::Entity(id) => {
                let index = self.entities.by_id(id)?;
                self.entities.get(index).map(|_| Found::Entity(index))
            }
        }
    }

    pub fn lasting(&self, found: Found) -> Option<Who> {
        match found {
            Found::Player(pid) => Some(Who::Player(pid)),
            Found::Entity(index) => self.entities.get(index).map(|entity| Who::Entity(entity.id)),
        }
    }

    fn by_network_id(&self, id: i32) -> Option<Who> {
        let player = self.players.by_entity(id).map(Who::Player);
        player.or_else(|| self.entities.by_id(id).map(|_| Who::Entity(id)))
    }

    /// Position and view direction
    pub fn stance(&self, found: Found) -> Option<([f64; 3], f32, f32)> {
        match found {
            Found::Player(pid) => self.players.get(pid).map(|player| (player.pos, player.yaw, player.pitch)),
            Found::Entity(index) => self.entities.get(index).map(|entity| (entity.pos, entity.yaw, entity.pitch)),
        }
    }

    /// Distance of the eyes from the feet
    fn eye_height(&self, found: Found) -> f64 {
        match found {
            Found::Player(pid) => self.players.get(pid).map_or(0.0, |player| player.eyes()[1] - player.pos[1]),
            Found::Entity(index) => self.entities.get(index).map_or(0.0, |entity| match &entity.kind {
                Kind::Mob(mob) => mob.eyes(entity.pos)[1] - entity.pos[1],
                _ => entity.size().1 * 0.85,
            }),
        }
    }

    /// Where `^` and `facing` start
    pub fn anchor(&self, source: &Source) -> [f64; 3] {
        let [x, y, z] = self.origin(source);
        let eyes = matches!(source, Source::Scene(scene) if scene.eyes);
        let height = self.actor(source).filter(|_| eyes).map_or(0.0, |found| self.eye_height(found));
        [x, y + height, z]
    }

    pub fn rotation(&self, source: &Source) -> (f32, f32) {
        match source {
            Source::Player(pid) => self.players.get(*pid).map_or((0.0, 0.0), |player| (player.yaw, player.pitch)),
            Source::Block(post) => (post.yaw, 0.0),
            Source::Scene(scene) => (scene.yaw, scene.pitch),
            _ => (0.0, 0.0),
        }
    }

    /// Reads yaw and pitch, `~` means one's own.
    pub fn parse_rotation(&self, source: &Source, words: [&str; 2]) -> Result<(f32, f32), String> {
        let (yaw, pitch) = self.rotation(source);
        let read = |word: &str, own: f32| match word.strip_prefix('~') {
            Some("") => Ok(own),
            Some(offset) => number::<f32>(offset).map(|offset| own + offset),
            None => number(word),
        };
        let (yaw, pitch) = (read(words[0], yaw)?, read(words[1], pitch)?);
        if yaw.is_finite() && pitch.is_finite() {
            Ok(((yaw + 180.0).rem_euclid(360.0) - 180.0, pitch.clamp(-90.0, 90.0)))
        } else {
            Err("That is not a valid direction".into())
        }
    }

    /// Players and creatures for a name or a selector, possibly none
    pub fn find_all(&mut self, source: &Source, text: &str) -> Result<Vec<Found>, String> {
        Ok(self.find(source, &Target::parse(text)?))
    }

    /// Puts an entity somewhere else, as a command does.
    pub fn move_entity(&mut self, index: usize, pos: [f64; 3], yaw: f32, pitch: f32) -> Result<(), String> {
        if !self.world.is_loaded(ChunkPos::at(pos[0], pos[2])) {
            return Err("The world is not loaded there".into());
        }
        let hung = |kind: &Kind| matches!(kind, Kind::Prop(prop) if prop.fixed());
        if self.entities.get(index).is_none_or(|entity| hung(&entity.kind)) {
            return Err("That cannot be moved".into());
        }
        self.part(index);
        let Some(mut entity) = self.entities.take(index) else { return Ok(()) };
        entity.set_resting(false);
        (entity.pos, entity.yaw, entity.pitch) = (pos, yaw, pitch);
        entity.velocity = [0.0; 3];
        if let Kind::Mob(mob) = &mut entity.kind {
            (mob.head, mob.goal) = (yaw, None);
            mob.path.clear();
        }
        self.rehome(index, &mut entity);
        self.world.touch(entity.cell);
        self.entities.put(index, entity);
        self.relay_entity(index);
        Ok(())
    }

    // ---- Execution ----------------------------------------------------------------------

    /// Circumstances under which a command of this source starts. Nobody waits for its result yet.
    pub fn scene(&self, source: &Source) -> Scene {
        if let Source::Scene(scene) = source {
            return Scene { stores: None, count: 0, ..(**scene).clone() };
        }
        let who = self.actor(source).and_then(|found| self.lasting(found));
        let ((yaw, pitch), pos, dim) = (self.rotation(source), self.origin(source), self.world.dim);
        let base = Arc::new(source.clone());
        Scene { base, who, dim, pos, yaw, pitch, eyes: false, stores: None, count: 0 }
    }

    /// Runs a whole line. The result is the number of successful commands. With `single` it is over after the first
    /// one, and with `last` a function may run once everything else is done.
    pub fn run_execute(&mut self, source: &Source, args: &Args<'_>, single: bool, last: bool) -> Result<u32, String> {
        let (steps, line) = parse(self.data, args)?;
        let first = self.scene(source);
        let most = self.level.rules.max_command_forks as usize;
        let (mut trouble, mut total) = (None, 0);
        // For a condition at the end, which stores a failure as well
        let mut missed: Vec<Arc<Store>> = Vec::new();
        // One place for the branch whose turn it is, and two lists that take turns
        let mut here = Source::Scene(Box::new(first.clone()));
        let (mut scenes, mut next) = (vec![first], Vec::new());
        for (index, step) in steps.iter().enumerate() {
            let end = line.is_none() && index + 1 == steps.len();
            total = 0;
            for scene in scenes.drain(..) {
                let (dim, before) = (scene.dim, next.len());
                let stores = scene.stores.clone().filter(|_| end);
                settle(&mut here, scene);
                match self.visit(dim, |server| server.branch(&here, step, &mut next)) {
                    Ok(count) => total += count,
                    // Whoever fails drops out, the others continue.
                    Err(message) => _ = trouble.get_or_insert(message),
                }
                if next.len() == before {
                    missed.extend(stores);
                }
                if next.len() > most {
                    return Err(format!("More than {most} branches are not allowed"));
                }
            }
            std::mem::swap(&mut scenes, &mut next);
        }
        let Some(line) = line else {
            for scene in &scenes {
                self.keep_result(scene.stores.as_ref(), Some(scene.count.max(1) as i32));
            }
            missed.iter().for_each(|stores| self.keep_result(Some(stores), None));
            let Some(scene) = scenes.last() else {
                return Err(trouble.unwrap_or_else(|| "Test failed".into()));
            };
            self.outcome = scene.count.max(1) as i32;
            self.flow.void = false;
            let text = if total > 0 { format!("Test passed, count: {total}") } else { "Test passed".into() };
            self.reply(source, text);
            return Ok(scenes.len() as u32);
        };
        let (mut done, mut void) = (0, false);
        let count = scenes.len();
        for (index, scene) in scenes.into_iter().enumerate() {
            let stores = scene.stores.clone();
            settle(&mut here, scene);
            self.flow.last = last && stores.is_none() && index + 1 == count;
            let result = self.dispatch(&mut here, line);
            void = std::mem::take(&mut self.flow.void);
            if !void {
                let value = if matches!(result, Ok(1..)) { Some(self.outcome) } else { None };
                self.keep_result(stores.as_ref(), value);
            }
            match result {
                Ok(count) => done += count,
                Err(message) => _ = trouble.get_or_insert(message),
            }
            if single || self.flow.returned.is_some() || self.flow.budget <= 0 {
                break;
            }
        }
        self.flow.void = void;
        match trouble {
            Some(message) if done == 0 => Err(message),
            _ => Ok(done),
        }
    }

    /// Writes down what came out for everyone waiting for it. `None` stands for a failure.
    fn keep_result(&mut self, stores: Option<&Arc<Store>>, value: Option<i32>) {
        let mut all: Vec<&Store> =
            std::iter::successors(stores.map(|one| &**one), |one| one.before.as_deref()).collect();
        while let Some(Store { whole, sink, .. }) = all.pop() {
            let value = if *whole { value.unwrap_or(0) } else { i32::from(value.is_some()) };
            let tag = |goal: &Goal| goal.form.of(f64::from(value) * goal.scale);
            match sink {
                Sink::Score(holders, name) => holders.iter().for_each(|holder| self.board.set(holder, name, value)),
                Sink::Storage(name, goal) => self.stash.change(name, &goal.path, &tag(goal)),
                Sink::Bar(name, max) => _ = self.store_bar(name, *max, value),
                Sink::Block(dim, pos, goal) => {
                    self.visit(*dim, |server| server.change_block(*pos, &goal.path, &tag(goal)));
                }
                Sink::Entity(dim, who, goal) => self.visit(*dim, |server| {
                    if let Some(found) = server.still_there(*who) {
                        server.change_entity(found, &goal.path, &tag(goal));
                    }
                }),
            }
        }
    }

    /// Finds out where a result is to go.
    fn sink(&mut self, here: &Source, wish: &Wish<'_>) -> Result<Sink, String> {
        Ok(match wish {
            Wish::Score(target, name) => {
                self.board.writable(name)?;
                Sink::Score(self.holders_of(here, target)?, (*name).to_owned())
            }
            Wish::Data(Owner::Storage(name), goal) => Sink::Storage(name.clone(), goal.clone()),
            Wish::Data(Owner::Block(words), goal) => {
                let pos = self.block_coordinates(here, words)?;
                self.block_tag(pos)?;
                Sink::Block(self.world.dim, pos, goal.clone())
            }
            Wish::Data(Owner::Entity(target), goal) => {
                let found = self.single(here, target)?;
                let who = self.lasting(found).ok_or("Nothing was found")?;
                Sink::Entity(self.dim_of(found), who, goal.clone())
            }
            Wish::Bar(name, max) => Sink::Bar(self.bars.named(name)?, *max),
        })
    }

    /// Exactly one player or entity
    fn single(&mut self, source: &Source, target: &Target<'_>) -> Result<Found, String> {
        match self.find(source, target)[..] {
            [one] => Ok(one),
            [] => Err("Nothing was found".into()),
            _ => Err("Only a single entity is allowed here".into()),
        }
    }

    /// Continues one branch, which may end or split up. The result is what a condition has counted.
    fn branch(&mut self, here: &Source, step: &Step<'_>, next: &mut Vec<Scene>) -> Result<usize, String> {
        let Source::Scene(scene) = here else { return Ok(0) };
        let mut scene = Scene::clone(scene);
        match step {
            Step::As(target) => {
                for found in self.find(here, target) {
                    next.push(Scene { who: self.lasting(found), ..scene.clone() });
                }
                return Ok(0);
            }
            Step::At(target) | Step::PlaceAs(target) | Step::TurnAs(target) => {
                for found in self.find(here, target) {
                    let Some((pos, yaw, pitch)) = self.stance(found) else { continue };
                    let mut other = scene.clone();
                    if !matches!(step, Step::TurnAs(_)) {
                        other.pos = pos;
                    }
                    if matches!(step, Step::At(_)) {
                        other.dim = self.dim_of(found);
                    }
                    if !matches!(step, Step::PlaceAs(_)) {
                        (other.yaw, other.pitch) = (yaw, pitch);
                    }
                    next.push(other);
                }
                return Ok(0);
            }
            Step::FaceEntity(target, eyes) => {
                let from = self.anchor(here);
                for found in self.find(here, target) {
                    let Some(([x, y, z], ..)) = self.stance(found) else { continue };
                    let height = if *eyes { self.eye_height(found) } else { 0.0 };
                    let (yaw, pitch) = toward(from, [x, y + height, z]);
                    next.push(Scene { yaw, pitch, ..scene.clone() });
                }
                return Ok(0);
            }
            Step::On(relation) => {
                for who in self.related(here, *relation) {
                    next.push(Scene { who: Some(who), ..scene.clone() });
                }
                return Ok(0);
            }
            Step::If(wanted, Test::Function(name)) => {
                let functions = self.packs.functions(name)?;
                // Without any functions it is over, whatever was asked for.
                if !functions.is_empty() && self.function_says(&functions, here)? == *wanted {
                    next.push(scene);
                }
                return Ok(0);
            }
            Step::If(wanted, test) => {
                let count = self.probe(here, test)?;
                if count.is_some() != *wanted {
                    return Ok(0);
                }
                scene.count = count.unwrap_or(0);
                let count = scene.count;
                next.push(scene);
                return Ok(count);
            }
            Step::Store(whole, wish) => {
                let (sink, before) = (self.sink(here, wish)?, scene.stores.take());
                scene.stores = Some(Arc::new(Store { whole: *whole, sink, before }));
            }
            Step::Align(axes) => {
                for (value, _) in scene.pos.iter_mut().zip(axes).filter(|(_, on)| **on) {
                    *value = value.floor();
                }
            }
            Step::In(dim) if !self.has_dim(*dim) => return Err(missing(dim.name())),
            Step::In(dim) => {
                // As with a portal, places are eight times closer together in the Nether.
                let factor = scene.dim.scale() / dim.scale();
                (scene.pos[0], scene.pos[2]) = (scene.pos[0] * factor, scene.pos[2] * factor);
                scene.dim = *dim;
            }
            Step::Anchored(eyes) => scene.eyes = *eyes,
            Step::Place(words) => (scene.pos, scene.eyes) = (self.coordinates(here, words)?, false),
            Step::PlaceOver(ground) => scene.pos[1] = f64::from(self.ground(scene.pos, *ground)?),
            Step::Turn(words) => (scene.yaw, scene.pitch) = self.parse_rotation(here, *words)?,
            Step::Face(words) => {
                (scene.yaw, scene.pitch) = toward(self.anchor(here), self.coordinates(here, words)?);
            }
            Step::Summon(name) => {
                let index = self.summon(name, scene.pos)?;
                scene.who = index.and_then(|index| self.lasting(Found::Entity(index)));
            }
        }
        next.push(scene);
        Ok(0)
    }

    /// The space above the topmost block that counts
    fn ground(&self, pos: [f64; 3], ground: Ground) -> Result<i32, String> {
        let [x, _, z] = pos.map(|v| v.floor() as i32);
        let live = self.world.live(ChunkPos::at(pos[0], pos[2])).ok_or("This area is not loaded")?;
        let (heights, column) = (&live.chunk.heights, ((z & 15) << 4 | x & 15) as usize);
        let map = match ground {
            Ground::Surface => &heights.surface,
            Ground::Motion | Ground::OceanFloor => &heights.motion,
            Ground::MotionNoLeaves => &heights.motion_no_leaves,
        };
        let mut y = i32::from(map[column]) + MIN_Y;
        if ground == Ground::OceanFloor {
            while y > MIN_Y && self.data.collision(live.chunk.get(x, y - 1, z)).is_empty() {
                y -= 1;
            }
        }
        Ok(y)
    }

    fn related(&self, source: &Source, relation: Relation) -> Vec<Who> {
        let known = |id: Option<i32>| id.and_then(|id| self.by_network_id(id)).into_iter().collect();
        let recent = |attacker: Option<(i32, u64)>| {
            attacker.filter(|(_, tick)| self.world.tick <= tick + GRUDGE).map(|(id, _)| id)
        };
        let entity = match self.actor(source) {
            Some(Found::Player(pid)) if relation == Relation::Attacker => {
                return known(recent(self.players[pid].attacker));
            }
            Some(Found::Player(pid)) if relation == Relation::Vehicle => return known(self.players[pid].vehicle),
            Some(Found::Entity(index)) => self.entities.get(index),
            _ => None,
        };
        let Some(entity) = entity else { return Vec::new() };
        match (relation, &entity.kind) {
            (Relation::Vehicle, _) => known(entity.vehicle),
            (Relation::Passengers, _) => entity.riders.iter().filter_map(|id| self.by_network_id(*id)).collect(),
            (Relation::Controller, _) => known(entity.riders.first().copied()),
            (Relation::Leasher, _) => known(entity.rope().and_then(|rope| rope.holder)),
            (Relation::Attacker, Kind::Mob(mob)) => known(recent(mob.attacker)),
            (Relation::Target, Kind::Mob(mob)) => known(mob.target),
            (Relation::Owner, Kind::Mob(mob)) => {
                let owner = |id| self.players.locals().find(|(_, player)| player.profile.id == id);
                mob.bond.owner.and_then(owner).map(|(pid, _)| Who::Player(pid)).into_iter().collect()
            }
            (Relation::Origin, Kind::Missile(missile)) => known(Some(missile.owner)),
            _ => Vec::new(),
        }
    }

    /// Checks a condition. `None` means it is not met, a number is what was counted.
    fn probe(&mut self, source: &Source, test: &Test<'_>) -> Result<Option<usize>, String> {
        let met = match test {
            Test::Dimension(dim) => *dim == Some(self.world.dim),
            Test::Loaded(words) => {
                let pos = self.block_coordinates(source, words)?;
                self.world.is_loaded(ChunkPos::of(pos))
            }
            Test::Block(words, pattern) => {
                let pos = self.block_coordinates(source, words)?;
                self.world.get(pos).ok_or("This area is not loaded")?;
                self.fits_block(pos, pattern)
            }
            Test::Biome(words, ids) => {
                let pos = self.block_coordinates(source, words)?;
                let live = self.world.live(ChunkPos::of(pos)).ok_or("This area is not loaded")?;
                ids.contains(&i32::from(live.chunk.biome(pos.x, pos.y, pos.z)))
            }
            Test::Matches(who, name, limits) => {
                let who = self.holder_of(source, who)?;
                self.board.objective(name)?;
                self.board.value(&who, name).is_some_and(|value| selectors::within(f64::from(value), *limits))
            }
            Test::Score(who, name, order, equal, whose, other) => {
                let (who, whose) = (self.holder_of(source, who)?, self.holder_of(source, whose)?);
                self.board.objective(name)?;
                self.board.objective(other)?;
                let values = self.board.value(&who, name).zip(self.board.value(&whose, other));
                values.map(|(a, b)| a.cmp(&b)).is_some_and(|found| found == *order || *equal && found.is_eq())
            }
            Test::Entity(target) => {
                let count = self.find(source, target).len();
                return Ok(Some(count).filter(|count| *count > 0));
            }
            Test::Data(Owner::Storage(name), path) => {
                let count = self.stash.get(name).map_or(0, |tag| path.count(tag));
                return Ok(Some(count).filter(|count| *count > 0));
            }
            Test::Data(owner, path) => {
                let holder = match owner {
                    Owner::Entity(target) => Holder::Found(self.single(source, target)?),
                    Owner::Block(words) => Holder::Block(self.block_coordinates(source, words)?),
                    Owner::Storage(_) => return Ok(None),
                };
                let count = path.count(&self.data_of(holder, path.first())?);
                return Ok(Some(count).filter(|count| *count > 0));
            }
            Test::Slots(owner, slots, test) => {
                let holders = match owner {
                    Owner::Entity(target) => self.find(source, target).into_iter().map(Holder::Found).collect(),
                    Owner::Block(words) => vec![Holder::Block(self.block_coordinates(source, words)?)],
                    Owner::Storage(_) => Vec::new(),
                };
                if holders.is_empty() {
                    return Err("Nothing was found".into());
                }
                let tally = |holder| {
                    let (items, places) = self.tally_items(holder, slots, test.as_ref());
                    if test.is_some() { items } else { places }
                };
                let count: usize = holders.into_iter().map(tally).sum();
                return Ok(Some(count).filter(|count| *count > 0));
            }
            // Comes earlier, as it may end the branch without an answer.
            Test::Function(_) => false,
            Test::Predicate(Predicate::Named(name)) if self.packs.predicate(name).is_none() => {
                return Err(format!("Unknown predicate: {name}"));
            }
            Test::Predicate(predicate) => self.satisfies(source, predicate),
            Test::Stopwatch(name, limits) => selectors::within(self.watches.seconds(name)?, *limits),
            Test::Blocks { from, to, other, masked } => {
                let [from, to, other] = [from, to, other].map(|words| self.block_coordinates(source, words));
                return self.compare(from?, to?, other?, *masked);
            }
        };
        Ok(met.then_some(0))
    }

    /// Number of blocks if both areas look the same. When masked, air in the first one counts as anything.
    fn compare(&self, a: BlockPos, b: BlockPos, other: BlockPos, masked: bool) -> Result<Option<usize>, String> {
        let low = BlockPos::new(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z));
        let size = [a.x.abs_diff(b.x), a.y.abs_diff(b.y), a.z.abs_diff(b.z)].map(|d| i64::from(d) + 1);
        let volume = size.iter().try_fold(1_i64, |all, side| all.checked_mul(*side)).unwrap_or(i64::MAX);
        if volume > MAX_COMPARED {
            return Err(format!("{volume} blocks are too many, {MAX_COMPARED} are allowed"));
        }
        let [width, height, depth] = size.map(|side| side as i32);
        let mut count = 0;
        for (y, z, x) in (0..height).flat_map(|y| (0..depth).flat_map(move |z| (0..width).map(move |x| (y, z, x)))) {
            let (one, two) = (low.offset(x, y, z), other.offset(x, y, z));
            let states = self.world.get(one).zip(self.world.get(two));
            let (state, copy) = states.ok_or("This area is not loaded")?;
            if masked && self.data.block(state).short_name().ends_with("air") {
                continue;
            }
            let content = |pos| self.world.entity(pos).map(rc_world::chunk::BlockEntity::to_nbt);
            if state != copy || content(one) != content(two) {
                return Ok(None);
            }
            count += 1;
        }
        Ok(Some(count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directions_point_at_the_target() {
        let near = |(yaw, pitch): (f32, f32), wanted: (f32, f32)| {
            assert!((yaw - wanted.0).abs() < 1e-3 && (pitch - wanted.1).abs() < 1e-3, "{yaw} {pitch}");
        };
        near(toward([0.0; 3], [0.0, 0.0, 5.0]), (0.0, 0.0));
        near(toward([0.0; 3], [5.0, 0.0, 0.0]), (-90.0, 0.0));
        near(toward([0.0; 3], [-5.0, 5.0, 0.0]), (90.0, -45.0));
    }

    #[test]
    fn suggestions_know_where_they_are() {
        let expects = |line: &str| {
            let words: Vec<&str> = line.split_whitespace().collect();
            match expected(&words) {
                Hint::Arg(Arg::Target) => "target".to_owned(),
                Hint::Arg(Arg::Block) => "block".to_owned(),
                Hint::Arg(Arg::Position) => "position".to_owned(),
                Hint::Arg(Arg::Choice(choices)) => choices[0].to_owned(),
                Hint::Arg(_) => "any".to_owned(),
                Hint::Command(rest) => format!("command {}", rest.join(" ")),
            }
        };
        assert_eq!(expects(""), "align");
        assert_eq!(expects("as"), "target");
        assert_eq!(expects("as @a"), "align");
        assert_eq!(expects("as @a if"), "biome");
        assert_eq!(expects("as @a if block ~ ~"), "position");
        assert_eq!(expects("as @a if block ~ ~ ~"), "block");
        assert_eq!(expects("if score a b"), "<");
        assert_eq!(expects("if score a b matches 1"), "align");
        assert_eq!(expects("if score a b = c"), "any");
        assert_eq!(expects("if data"), "block");
        assert_eq!(expects("if data entity"), "target");
        assert_eq!(expects("if items entity @s hotbar.* stick"), "align");
        assert_eq!(expects("store result entity @s a"), "byte");
        assert_eq!(expects("positioned as"), "target");
        assert_eq!(expects("positioned over"), "motion_blocking");
        assert_eq!(expects("positioned ~ ~ ~"), "align");
        assert_eq!(expects("at @s run give @s"), "command give @s");
    }

    #[test]
    fn lines_are_checked_before_anything_happens() {
        let Some(data) = crate::circuits::game_data() else { return };
        let read = |line: &str| parse(data, &Args::new(line)).map(|(steps, run)| (steps.len(), run.map(str::to_owned)));
        assert_eq!(read("as @a at @s run say  hi  there"), Ok((2, Some("say  hi  there".into()))));
        assert_eq!(read("as @a run execute at @s run minecraft:execute if entity @s"), Ok((3, None)));
        assert_eq!(read("if block ~ ~-1 ~ #minecraft:logs[axis=y] run kill"), Ok((1, Some("kill".into()))));
        assert_eq!(read("store result score a b if score a b matches 1..5"), Ok((2, None)));
        for line in [
            "if block ~ ~ ~ chest[facing=north]{Items:[{id: \"minecraft:stick\"}]}",
            "if data block ~ ~ ~ Items[0].id",
            "if data entity @s Inventory[{Slot:0b}]",
            "if data storage a:b c.\"d e\"",
            "if items entity @s hotbar.* #logs[count~{min:2}]",
            "if items block ~ ~ ~ container.0 *",
            "if slots entity @s armor.*",
            "if predicate a:b",
            "if predicate {type: weather_check, raining: true}",
            "if stopwatch a:b 1.5..",
        ] {
            assert_eq!(read(line), Ok((1, None)), "{line}");
            assert_eq!(read(&format!("{line} run kill @s")), Ok((1, Some("kill @s".into()))), "{line}");
        }
        assert_eq!(read("store result block ~ ~ ~ x int 1 run kill"), Ok((1, Some("kill".into()))));
        assert_eq!(read("store success storage a:b c byte 2 if function a:b run kill").map(|(n, _)| n), Ok(2));
        assert_eq!(read("unless score a b >= @s d run kill"), Ok((1, Some("kill".into()))));
        for broken in [
            "",
            "as @a",
            "as @x run kill",
            "as",
            "run",
            "align xx run kill",
            "if block ~ ~ ~ nothing",
            "if block ~ ~ ~ stone[axis=y]",
            "if score a b ~ c d",
            "if score a b matches ..",
            "in nowhere run kill",
            "store result block ~ ~ ~ x number 1 run kill",
            "store result nowhere a b run kill",
            "if function a:b",
            "if items entity @s nowhere.* stick",
            "if data storage a",
            "summon nobody run kill",
            "anchored nose run kill",
        ] {
            assert!(read(broken).is_err(), "{broken}");
        }
    }
}
