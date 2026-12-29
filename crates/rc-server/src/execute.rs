//! `/execute`: runs commands as someone else, somewhere else or only under a condition.

use std::cmp::Ordering;

use rc_data::GameData;
use rc_protocol::BlockPos;
use rc_world::chunk::MIN_Y;
use rc_world::{ChunkPos, Dim};

use crate::commands::{Arg, Args, Source, number};
use crate::entity::Kind;
use crate::props::Prop;
use crate::selectors::{self, Found, Range};
use crate::server::Server;
use crate::species;
use crate::world::Pid;

/// `if blocks` compares at most this many blocks.
const MAX_COMPARED: i64 = 32_768;

/// Someone who stays the same even if others disappear in the meantime
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Player(Pid),
    /// Network ID
    Entity(i32),
}

/// Whole result or just the success, holders and objective
type Store = (bool, Vec<String>, String);

/// Circumstances under which a part of `/execute` runs a command
#[derive(Clone)]
pub struct Scene {
    /// Gave the command, receives the answers and determines the rights
    pub base: Source,
    pub who: Option<Who>,
    pub dim: Dim,
    pub pos: [f64; 3],
    pub yaw: f32,
    pub pitch: f32,
    /// `^` and `facing` start at the eyes instead of the feet.
    pub eyes: bool,
    /// Who gets the result, or only whether it worked, as a score
    stores: Vec<Store>,
    /// What the last condition has counted
    count: usize,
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
const TESTS: Arg = Arg::Choice(&["biome", "block", "blocks", "dimension", "entity", "loaded", "score"]);
const COMPARISONS: Arg = Arg::Choice(&["<", "<=", "=", ">=", ">", "matches"]);
const ANCHORS: Arg = Arg::Choice(&["eyes", "feet"]);
const RELATIONS: &[&str] = &["controller", "leasher", "origin", "owner", "passengers", "target", "vehicle"];
const GROUNDS: &[&str] = &["motion_blocking", "motion_blocking_no_leaves", "ocean_floor", "world_surface"];
const AXES: Arg = Arg::Choice(&["xyz", "xz", "y", "x", "z"]);
const DIMENSIONS: Arg = Arg::Choice(&["overworld", "the_nether"]);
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
        ("if" | "unless", _) => &[TESTS],
        ("store", _) => &[Arg::Choice(&["result", "success"]), Arg::Choice(&["score"]), Arg::Target, Arg::Objective],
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

/// Blocks of a kind or a tag. Only the named properties have to match.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pattern {
    blocks: Vec<u16>,
    props: Vec<(String, String)>,
}

impl Pattern {
    fn parse(data: &GameData, text: &str) -> Result<Self, String> {
        let text = text.to_ascii_lowercase();
        if text.contains('{') {
            return Err("Data in braces is not supported".into());
        }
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
        let mut out = Self { blocks, props: Vec::new() };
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

    fn fits(&self, data: &GameData, state: u16) -> bool {
        self.blocks.contains(&data.block_of[usize::from(state)])
            && self.props.iter().all(|(key, value)| data.prop(state, key) == Some(value))
    }
}

#[derive(Clone, Debug, PartialEq)]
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
    Entity(&'a str),
    /// `None` stands for one that never exists here
    Dimension(Option<Dim>),
    /// Holder and objective, twice
    Score([&'a str; 2], Ordering, bool, [&'a str; 2]),
    Matches([&'a str; 2], Range),
}

#[derive(Clone, Debug, PartialEq)]
enum Step<'a> {
    As(&'a str),
    At(&'a str),
    Align([bool; 3]),
    In(Dim),
    Anchored(bool),
    Place(Triple<'a>),
    PlaceAs(&'a str),
    PlaceOver(Ground),
    Turn([&'a str; 2]),
    TurnAs(&'a str),
    Face(Triple<'a>),
    FaceEntity(&'a str, bool),
    On(Relation),
    Summon(&'a str),
    If(bool, Test<'a>),
    /// Whole result or just the success, holders, objective
    Store(bool, &'a str, &'a str),
}

fn full(name: &str) -> String {
    if name.contains(':') { name.to_owned() } else { format!("minecraft:{name}") }
}

fn triple<'a>(words: &[&'a str]) -> Triple<'a> {
    std::array::from_fn(|i| words[i])
}

fn target(word: &str) -> Result<&str, String> {
    if word.starts_with('@') {
        selectors::check(word)?;
    }
    Ok(word)
}

fn dimension(word: &str) -> Result<Option<Dim>, String> {
    match (Dim::by_name(word), rc_data::short(word)) {
        (None, "the_end") => Ok(None),
        (None, _) => Err(format!("Unknown dimension: {word}")),
        (known, _) => Ok(known),
    }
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
        ("as", who) => Step::As(target(who)?),
        ("at", who) => Step::At(target(who)?),
        ("align", axes) => {
            let picked = ['x', 'y', 'z'].map(|axis| axes.contains(axis));
            if picked.iter().filter(|on| **on).count() != axes.len() {
                return Err(bad(axes));
            }
            Step::Align(picked)
        }
        ("anchored", word) => Step::Anchored(eyes(word)?),
        ("positioned", "as") => Step::PlaceAs(target(words[1])?),
        ("positioned", "over") => Step::PlaceOver(match words[1] {
            "motion_blocking" => Ground::Motion,
            "motion_blocking_no_leaves" => Ground::MotionNoLeaves,
            "ocean_floor" => Ground::OceanFloor,
            "world_surface" => Ground::Surface,
            word => return Err(bad(word)),
        }),
        ("positioned", _) => Step::Place(triple(words)),
        ("rotated", "as") => Step::TurnAs(target(words[1])?),
        ("rotated", yaw) => Step::Turn([yaw, words[1]]),
        ("facing", "entity") => Step::FaceEntity(target(words[1])?, eyes(words[2])?),
        ("facing", _) => Step::Face(triple(words)),
        ("in", word) => Step::In(dimension(word)?.ok_or_else(|| missing(word))?),
        ("on", word) => Step::On(match word {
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
            if words[1] != "score" {
                return Err(format!("`store {kind} {}` is not supported", words[1]));
            }
            Step::Store(kind == "result", target(words[2])?, words[3])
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
                "entity" => Test::Entity(target(words[1])?),
                "score" if words[3] == "matches" => {
                    let limits = selectors::range(words[4]).ok_or_else(|| bad(words[4]))?;
                    Test::Matches([target(words[1])?, words[2]], limits)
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
                    Test::Score([target(words[1])?, words[2]], order, equal, [target(words[4])?, words[5]])
                }
                "dimension" => Test::Dimension(dimension(words[1])?),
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

    fn lasting(&self, found: Found) -> Option<Who> {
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
        if text.starts_with('@') {
            return self.select(source, text);
        }
        Ok(self.players.by_name(text).map(Found::Player).into_iter().collect())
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

    /// Runs a whole line. The result is the number of successful commands.
    pub fn run_execute(&mut self, source: &Source, args: &Args<'_>) -> Result<u32, String> {
        let (steps, line) = parse(self.data, args)?;
        let first = match source {
            Source::Scene(scene) => (**scene).clone(),
            _ => {
                let who = self.actor(source).and_then(|found| self.lasting(found));
                let ((yaw, pitch), pos) = (self.rotation(source), self.origin(source));
                let dim = self.world.dim;
                Scene { base: source.clone(), who, dim, pos, yaw, pitch, eyes: false, stores: Vec::new(), count: 0 }
            }
        };
        let most = self.level.rules.max_command_forks as usize;
        let (mut scenes, mut trouble, mut total) = (vec![first], None, 0);
        // For conditions at the end, which store a failure as well
        let mut missed: Vec<Vec<Store>> = Vec::new();
        for step in &steps {
            let mut next = Vec::new();
            total = 0;
            missed.clear();
            for scene in scenes {
                let (waiting, before) = (scene.stores.clone(), next.len());
                match self.visit(scene.dim, |server| server.branch(scene, step, &mut next)) {
                    Ok(count) => total += count,
                    // Whoever fails drops out, the others continue.
                    Err(message) => _ = trouble.get_or_insert(message),
                }
                if next.len() == before {
                    missed.push(waiting);
                }
                if next.len() > most {
                    return Err(format!("More than {most} branches are not allowed"));
                }
            }
            scenes = next;
        }
        let Some(line) = line else {
            for scene in &scenes {
                self.keep_result(&scene.stores, Some(scene.count.max(1) as i32));
            }
            missed.iter().for_each(|stores| self.keep_result(stores, None));
            if scenes.is_empty() {
                return Err(trouble.unwrap_or_else(|| "Test failed".into()));
            }
            let text = if total > 0 { format!("Test passed, count: {total}") } else { "Test passed".into() };
            self.reply(source, text);
            return Ok(scenes.len() as u32);
        };
        let mut done = 0;
        for scene in scenes {
            let result = self.dispatch(&mut Source::Scene(Box::new(scene.clone())), line);
            let value = if matches!(result, Ok(1..)) { Some(self.outcome) } else { None };
            self.keep_result(&scene.stores, value);
            match result {
                Ok(count) => done += count,
                Err(message) => _ = trouble.get_or_insert(message),
            }
        }
        match trouble {
            Some(message) if done == 0 => Err(message),
            _ => Ok(done),
        }
    }

    /// Writes down what came out for everyone waiting for it. `None` stands for a failure.
    fn keep_result(&mut self, stores: &[Store], value: Option<i32>) {
        for (whole, holders, name) in stores {
            let value = if *whole { value.unwrap_or(0) } else { i32::from(value.is_some()) };
            holders.iter().for_each(|holder| self.board.set(holder, name, value));
        }
    }

    /// Continues one branch, which may end or split up. The result is what a condition has counted.
    fn branch(&mut self, scene: Scene, step: &Step<'_>, next: &mut Vec<Scene>) -> Result<usize, String> {
        let here = Source::Scene(Box::new(scene.clone()));
        let mut scene = scene;
        match step {
            Step::As(text) => {
                for found in self.find_all(&here, text)? {
                    next.push(Scene { who: self.lasting(found), ..scene.clone() });
                }
                return Ok(0);
            }
            Step::At(text) | Step::PlaceAs(text) | Step::TurnAs(text) => {
                for found in self.find_all(&here, text)? {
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
            Step::FaceEntity(text, eyes) => {
                let from = self.anchor(&here);
                for found in self.find_all(&here, text)? {
                    let Some(([x, y, z], ..)) = self.stance(found) else { continue };
                    let height = if *eyes { self.eye_height(found) } else { 0.0 };
                    let (yaw, pitch) = toward(from, [x, y + height, z]);
                    next.push(Scene { yaw, pitch, ..scene.clone() });
                }
                return Ok(0);
            }
            Step::On(relation) => {
                for who in self.related(&here, *relation) {
                    next.push(Scene { who: Some(who), ..scene.clone() });
                }
                return Ok(0);
            }
            Step::If(wanted, test) => {
                let count = self.probe(&here, test)?;
                if count.is_some() != *wanted {
                    return Ok(0);
                }
                scene.count = count.unwrap_or(0);
                let count = scene.count;
                next.push(scene);
                return Ok(count);
            }
            Step::Store(whole, text, name) => {
                self.board.writable(name)?;
                let holders = self.holders(&here, text)?;
                scene.stores.push((*whole, holders, (*name).to_owned()));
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
            Step::Place(words) => (scene.pos, scene.eyes) = (self.coordinates(&here, words)?, false),
            Step::PlaceOver(ground) => scene.pos[1] = f64::from(self.ground(scene.pos, *ground)?),
            Step::Turn(words) => (scene.yaw, scene.pitch) = self.parse_rotation(&here, *words)?,
            Step::Face(words) => {
                (scene.yaw, scene.pitch) = toward(self.anchor(&here), self.coordinates(&here, words)?);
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
        let entity = match self.actor(source) {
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
                pattern.fits(self.data, self.world.get(pos).ok_or("This area is not loaded")?)
            }
            Test::Biome(words, ids) => {
                let pos = self.block_coordinates(source, words)?;
                let live = self.world.live(ChunkPos::of(pos)).ok_or("This area is not loaded")?;
                ids.contains(&i32::from(live.chunk.biome(pos.x, pos.y, pos.z)))
            }
            Test::Matches([who, name], limits) => {
                let who = self.single_holder(source, who)?;
                self.board.objective(name)?;
                self.board.value(&who, name).is_some_and(|value| selectors::within(f64::from(value), *limits))
            }
            Test::Score([who, name], order, equal, [whose, other]) => {
                let (who, whose) = (self.single_holder(source, who)?, self.single_holder(source, whose)?);
                self.board.objective(name)?;
                self.board.objective(other)?;
                let values = self.board.value(&who, name).zip(self.board.value(&whose, other));
                values.map(|(a, b)| a.cmp(&b)).is_some_and(|found| found == *order || *equal && found.is_eq())
            }
            Test::Entity(text) => {
                let count = self.find_all(source, text)?.len();
                return Ok(Some(count).filter(|count| *count > 0));
            }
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
            "in the_end run kill",
            "in nowhere run kill",
            "store result block ~ ~ ~ x int 1 run kill",
            "summon nobody run kill",
            "anchored nose run kill",
        ] {
            assert!(read(broken).is_err(), "{broken}");
        }
    }
}
