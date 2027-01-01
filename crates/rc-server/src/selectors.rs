//! Target selectors such as `@a[distance=..5]`.

use std::sync::Arc;

use rc_protocol::{Compound, Nbt, Uuid, snbt};
use rc_world::ChunkPos;

use crate::commands::Source;
use crate::content::full;
use crate::entity::{Entity, Kind};
use crate::player::GameMode;
use crate::predicates::Predicate;
use crate::server::Server;
use crate::world::Pid;

/// Bodies may reach this far beyond the position of an entity.
const REACH: f64 = 8.0;

/// Whom a selector found
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    Player(Pid),
    /// Index of an entity
    Entity(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sort {
    Any,
    Nearest,
    Furthest,
    Random,
}

/// Limits that may be missing on either side
pub type Range = (Option<f64>, Option<f64>);

const FREE: Range = (None, None);

#[derive(Clone, Debug, PartialEq)]
pub struct Selector {
    /// Only the one who gives the command
    own: bool,
    players: bool,
    alive: bool,
    limit: usize,
    sort: Sort,
    distance: Range,
    level: Range,
    /// Limits of pitch and yaw
    pitch: Range,
    yaw: Range,
    /// Replace the position of the one who gives the command
    origin: [Option<f64>; 3],
    /// Extent of a box, starting at the origin
    size: [Option<f64>; 3],
    /// Names of the kinds, and whether it has to be one of them
    kinds: Vec<(Vec<&'static str>, bool)>,
    names: Vec<(String, bool)>,
    modes: Vec<(GameMode, bool)>,
    /// An empty one stands for having none at all.
    tags: Vec<(String, bool)>,
    /// An empty one stands for having none.
    teams: Vec<(String, bool)>,
    scores: Vec<(String, Range)>,
    data: Vec<(Compound, bool)>,
    predicates: Vec<(Arc<Predicate>, bool)>,
}

/// Someone named in a command
#[derive(Clone, Debug, PartialEq)]
pub enum Target<'a> {
    Name(&'a str),
    Pick(Box<Selector>),
}

impl<'a> Target<'a> {
    pub fn parse(text: &'a str) -> Result<Self, String> {
        if text.starts_with('@') {
            Selector::parse(text).map(|one| Self::Pick(Box::new(one)))
        } else {
            Ok(Self::Name(text))
        }
    }
}

/// Reads `5`, `..5`, `5..` or `1..5`.
pub fn range(text: &str) -> Option<Range> {
    let end = |text: &str| if text.is_empty() { Some(None) } else { text.parse().ok().map(Some) };
    match text.split_once("..") {
        Some(("", "")) | None if text.is_empty() || text == ".." => None,
        Some((low, high)) => Some((end(low)?, end(high)?)),
        None => text.parse().ok().map(|value| (Some(value), Some(value))),
    }
}

/// Separates the options. Commas in brackets and quotation marks belong to the value.
fn split(options: &str) -> Vec<&str> {
    let (mut depth, mut quote, mut escaped) = (0, None, false);
    let inner = |c: char| {
        if let Some(mark) = quote {
            if c == mark && !escaped {
                quote = None;
            }
            escaped = c == '\\' && !escaped;
            return false;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            _ => {}
        }
        c == ',' && depth == 0
    };
    options.split(inner).collect()
}

pub fn within(value: f64, (low, high): Range) -> bool {
    low.is_none_or(|low| value >= low) && high.is_none_or(|high| value <= high)
}

/// Is the angle between these? The range may lead across the back, as in `170..-170`.
fn turned(angle: f32, (low, high): Range) -> bool {
    let wrap = |angle: f64| (angle + 180.0).rem_euclid(360.0) - 180.0;
    let (low, high, angle) = (wrap(low.unwrap_or(0.0)), wrap(high.unwrap_or(359.0)), wrap(f64::from(angle)));
    if low > high { angle >= low || angle <= high } else { angle >= low && angle <= high }
}

/// Every entry that is to fit has to, none of the excluded ones may.
fn fits<T>(wanted: &[(T, bool)], same: impl Fn(&T) -> bool) -> bool {
    wanted.iter().all(|(value, fit)| same(value) == *fit)
}

/// Names of the kinds of entities that a name or a `#tag` stands for
fn kinds(text: &str) -> Result<Vec<&'static str>, String> {
    const REGISTRY: &str = "minecraft:entity_type";
    let data = rc_data::data();
    let ids = match text.strip_prefix('#') {
        Some(tag) => data.tag(REGISTRY, &full(tag)).to_vec(),
        None => data.registry_id(REGISTRY, &full(text)).into_iter().collect(),
    };
    if ids.is_empty() {
        return Err(format!("Unknown kind of entity: {text}"));
    }
    Ok(ids.into_iter().filter_map(|id| data.registry_name(REGISTRY, id)).map(rc_data::short).collect())
}

impl Selector {
    pub fn parse(text: &str) -> Result<Self, String> {
        let (head, options) = match text.split_once('[') {
            Some((head, rest)) => (head, rest.strip_suffix(']').ok_or("The bracket of the selector is not closed")?),
            None => (text, ""),
        };
        let mut out = Self {
            own: false,
            players: true,
            alive: true,
            limit: usize::MAX,
            sort: Sort::Any,
            distance: FREE,
            level: FREE,
            pitch: FREE,
            yaw: FREE,
            origin: [None; 3],
            size: [None; 3],
            kinds: Vec::new(),
            names: Vec::new(),
            modes: Vec::new(),
            tags: Vec::new(),
            teams: Vec::new(),
            scores: Vec::new(),
            data: Vec::new(),
            predicates: Vec::new(),
        };
        match head {
            "@a" => out.alive = false,
            "@p" => (out.limit, out.sort) = (1, Sort::Nearest),
            "@r" => (out.limit, out.sort) = (1, Sort::Random),
            "@e" => out.players = false,
            "@n" => (out.players, out.limit, out.sort) = (false, 1, Sort::Nearest),
            "@s" => (out.own, out.players, out.alive) = (true, false, false),
            _ => return Err(format!("Unknown selector: {head}")),
        }
        for option in split(options).into_iter().filter(|option| !option.trim().is_empty()) {
            let (key, value) = option.split_once('=').ok_or_else(|| format!("A value is missing: {option}"))?;
            let (key, value) = (key.trim(), value.trim());
            let (fit, bare) = value.strip_prefix('!').map_or((true, value), |rest| (false, rest.trim_start()));
            let bad = || format!("`{value}` is not a valid value for {key}");
            let number = || value.parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(bad);
            match key {
                "distance" => out.distance = range(value).ok_or_else(bad)?,
                "level" => out.level = range(value).ok_or_else(bad)?,
                "x" | "y" | "z" => out.origin[usize::from(key.as_bytes()[0] - b'x')] = Some(number()?),
                "dx" | "dy" | "dz" => out.size[usize::from(key.as_bytes()[1] - b'x')] = Some(number()?),
                "limit" => out.limit = value.parse().ok().filter(|limit| *limit > 0).ok_or_else(bad)?,
                "sort" => {
                    out.sort = match value {
                        "arbitrary" => Sort::Any,
                        "nearest" => Sort::Nearest,
                        "furthest" => Sort::Furthest,
                        "random" => Sort::Random,
                        _ => return Err(bad()),
                    }
                }
                "type" => out.kinds.push((kinds(bare)?, fit)),
                "team" => out.teams.push((bare.to_owned(), fit)),
                "x_rotation" => out.pitch = range(value).ok_or_else(bad)?,
                "y_rotation" => out.yaw = range(value).ok_or_else(bad)?,
                "nbt" => match snbt::parse(bare)? {
                    Nbt::Compound(tag) => out.data.push((tag, fit)),
                    _ => return Err(bad()),
                },
                "predicate" => {
                    let inline = bare.starts_with(['{', '[']);
                    let one = if inline { Predicate::read(&snbt::parse(bare)?)? } else { Predicate::Named(full(bare)) };
                    out.predicates.push((Arc::new(one), fit));
                }
                "tag" => out.tags.push((bare.to_owned(), fit)),
                "scores" => {
                    let inner = value.strip_prefix('{').and_then(|value| value.strip_suffix('}')).ok_or_else(bad)?;
                    for entry in inner.split(',').filter(|entry| !entry.trim().is_empty()) {
                        let (name, limits) = entry.split_once('=').ok_or_else(bad)?;
                        out.scores.push((name.trim().to_owned(), range(limits.trim()).ok_or_else(bad)?));
                    }
                }
                "name" => out.names.push((bare.trim_matches(['"', '\'']).to_owned(), fit)),
                "gamemode" => out.modes.push((GameMode::parse(bare).ok_or_else(bad)?, fit)),
                _ => return Err(format!("The selector option `{key}` does not exist here")),
            }
        }
        Ok(out)
    }

    fn reaches(&self, from: [f64; 3], pos: [f64; 3], [width, height]: [f64; 2]) -> bool {
        if self.distance != FREE && !within(square(from, pos).sqrt(), self.distance) {
            return false;
        }
        if self.size == [None; 3] {
            return true;
        }
        // The box covers at least one block, and it is enough to touch it.
        let body = [(pos[0] - width / 2.0, width), (pos[1], height), (pos[2] - width / 2.0, width)];
        (0..3).all(|axis| {
            let size = self.size[axis].unwrap_or(0.0);
            let (low, high) = (from[axis] + size.min(0.0), from[axis] + size.max(0.0) + 1.0);
            body[axis].0 < high && body[axis].0 + body[axis].1 > low
        })
    }

    /// Does the place matter? Then only those in the same dimension count.
    fn is_local(&self) -> bool {
        self.distance != FREE || self.origin != [None; 3] || self.size != [None; 3]
    }

    /// Chunks in which everyone is who can be meant, as two opposite corners
    fn area(&self, from: [f64; 3]) -> Option<(ChunkPos, ChunkPos)> {
        let (mut low, mut high) = ([f64::NEG_INFINITY; 2], [f64::INFINITY; 2]);
        for (i, axis) in [0, 2].into_iter().enumerate() {
            if let Some(far) = self.distance.1 {
                (low[i], high[i]) = (from[axis] - far - 1.0, from[axis] + far + 1.0);
            }
            if self.size != [None; 3] {
                let size = self.size[axis].unwrap_or(0.0);
                low[i] = low[i].max(from[axis] + size.min(0.0) - REACH);
                high[i] = high[i].min(from[axis] + size.max(0.0) + 1.0 + REACH);
            }
        }
        let sane = low.iter().chain(&high).all(|v| v.abs() < 1.0e8);
        sane.then(|| (ChunkPos::at(low[0], low[1]), ChunkPos::at(high[0], high[1])))
    }
}

fn square(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum()
}

impl Server {
    /// Everyone a selector applies to, in its order
    pub fn select(&mut self, source: &Source, text: &str) -> Result<Vec<Found>, String> {
        let wanted = Selector::parse(text)?;
        Ok(self.pick(source, &wanted))
    }

    /// Like [`Self::select`], with a selector that has already been read
    pub fn pick(&mut self, source: &Source, wanted: &Selector) -> Vec<Found> {
        let own = self.origin(source);
        let from: [f64; 3] = std::array::from_fn(|i| wanted.origin[i].unwrap_or(own[i]));
        let mut found: Vec<(f64, Found)> = Vec::new();
        if wanted.own {
            let me = self.actor(source).filter(|me| self.chosen(wanted, from, *me));
            found.extend(me.map(|me| (0.0, me)));
        } else {
            // If any will do, nobody else has to be looked at after enough of them.
            let enough =
                if wanted.sort == Sort::Any && wanted.predicates.is_empty() { wanted.limit } else { usize::MAX };
            self.gather(wanted, from, enough, &mut found);
        }
        if !wanted.predicates.is_empty() {
            found.retain(|(_, found)| self.passes(source, wanted, *found));
        }
        let nearer = |a: &(f64, Found), b: &(f64, Found)| a.0.total_cmp(&b.0);
        match wanted.sort {
            Sort::Any => {}
            // There is no need to put all of them in order for a single one.
            Sort::Nearest if wanted.limit == 1 => {
                return found.into_iter().min_by(nearer).map(|(_, found)| found).into_iter().collect();
            }
            Sort::Nearest => found.sort_by(nearer),
            Sort::Furthest => found.sort_by(|a, b| nearer(b, a)),
            Sort::Random => {
                for i in 0..found.len().saturating_sub(1).min(wanted.limit) {
                    let other = i + self.rng.below((found.len() - i) as u32) as usize;
                    found.swap(i, other);
                }
            }
        }
        found.truncate(wanted.limit);
        found.into_iter().map(|(_, found)| found).collect()
    }

    fn gather(&self, wanted: &Selector, from: [f64; 3], enough: usize, out: &mut Vec<(f64, Found)>) {
        let local = wanted.is_local();
        for (pid, player) in self.players.iter().filter(|(_, player)| !local || player.dim == self.world.dim) {
            if out.len() >= enough {
                return;
            }
            if self.chosen(wanted, from, Found::Player(pid)) {
                out.push((square(from, player.pos), Found::Player(pid)));
            }
        }
        // Only players have levels and game modes.
        if wanted.players || wanted.level != FREE || !wanted.modes.is_empty() {
            return;
        }
        let mut check = |index: usize| {
            if let Some(entity) = self.entities.get(index)
                && self.chosen(wanted, from, Found::Entity(index))
            {
                out.push((square(from, entity.pos), Found::Entity(index)));
            }
            out.len() < enough
        };
        if let Some((low, high)) = wanted.area(from) {
            let (width, depth) = (i64::from(high.x) - i64::from(low.x) + 1, i64::from(high.z) - i64::from(low.z) + 1);
            if width <= 0 || depth <= 0 {
                return;
            }
            // In a small area it is quicker to ask the chunks than all entities.
            if width * depth <= self.entities.len() as i64 {
                let chunks = (low.x..=high.x).flat_map(|x| (low.z..=high.z).map(move |z| ChunkPos::new(x, z)));
                _ = chunks.flat_map(|chunk| self.tracker.entities(chunk)).all(|index| check(*index));
                return;
            }
        }
        _ = self.entities.iter().all(|(index, _)| check(index));
    }

    /// Does everything apply except for the predicates? What is quick to check comes first.
    fn chosen(&self, wanted: &Selector, from: [f64; 3], found: Found) -> bool {
        let Some((pos, yaw, pitch)) = self.stance(found) else { return false };
        let size = match found {
            Found::Player(pid) => {
                let player = &self.players[pid];
                let fit = (player.alive() || !wanted.alive)
                    && within(f64::from(player.xp_level), wanted.level)
                    && fits(&wanted.kinds, |kinds| kinds.contains(&"player"))
                    && fits(&wanted.modes, |mode| *mode == player.mode)
                    && fits(&wanted.names, |name| name == player.name());
                if !fit {
                    return false;
                }
                [0.6, 1.8]
            }
            Found::Entity(index) => {
                let Some(entity) = self.entities.get(index) else { return false };
                let fit = !(wanted.alive && matches!(&entity.kind, Kind::Mob(mob) if !mob.alive()))
                    && (wanted.kinds.is_empty() || {
                        let kind = self.kind_name(entity);
                        fits(&wanted.kinds, |kinds| kinds.contains(&kind))
                    })
                    && (wanted.names.is_empty() || {
                        let given = given_name(entity);
                        fits(&wanted.names, |name| given.as_ref() == Some(name))
                    });
                if !fit {
                    return false;
                }
                if wanted.size == [None; 3] {
                    [0.0; 2]
                } else {
                    let body = entity.body();
                    [body.max[0] - body.min[0], body.max[1] - body.min[1]]
                }
            }
        };
        if !wanted.reaches(from, pos, size)
            || wanted.pitch != FREE && !turned(pitch, wanted.pitch)
            || wanted.yaw != FREE && !turned(yaw, wanted.yaw)
        {
            return false;
        }
        if !wanted.tags.is_empty() {
            let tags = self.tags(found);
            if !fits(&wanted.tags, |tag| if tag.is_empty() { tags.is_empty() } else { tags.contains(tag) }) {
                return false;
            }
        }
        if !wanted.teams.is_empty() || !wanted.scores.is_empty() {
            // Without an allocation, as this may concern every entity
            let letters;
            let holder = match found {
                Found::Player(pid) => self.players[pid].name(),
                Found::Entity(index) => {
                    letters = self.entities.get(index).map_or([0; 36], |entity| entity.uuid.letters());
                    std::str::from_utf8(&letters).unwrap_or_default()
                }
            };
            let team = self.board.teams.name_of(holder).unwrap_or_default();
            let value = |name: &str| self.board.value(holder, name).map(f64::from);
            let scored = |(name, limits): &(String, Range)| value(name).is_some_and(|value| within(value, *limits));
            if !fits(&wanted.teams, |name| name == team) || !wanted.scores.iter().all(scored) {
                return false;
            }
        }
        fits(&wanted.data, |data| self.entity_covers(found, data))
    }

    /// Checks the predicates of a selector where the one in question stands.
    fn passes(&mut self, source: &Source, wanted: &Selector, found: Found) -> bool {
        let here = self.scene(source).of(self, found);
        let (dim, here) = (here.dim, Source::Scene(Box::new(here)));
        self.visit(dim, |server| wanted.predicates.iter().all(|(one, fit)| server.satisfies(&here, one) == *fit))
    }

    /// Everyone who is meant, possibly nobody
    pub fn find(&mut self, source: &Source, target: &Target<'_>) -> Vec<Found> {
        match target {
            Target::Pick(wanted) => self.pick(source, wanted),
            Target::Name(name) => {
                let player = self.players.by_name(name).map(Found::Player);
                // Entities are only ever named by their ID.
                let entity = || {
                    let id = Uuid::parse(name)?;
                    let player = self.players.iter().find(|(_, player)| player.profile.id == id);
                    let entity = || self.entities.iter().find(|(_, entity)| entity.uuid == id);
                    player
                        .map(|(pid, _)| Found::Player(pid))
                        .or_else(|| entity().map(|(index, _)| Found::Entity(index)))
                };
                player.or_else(entity).into_iter().collect()
            }
        }
    }
}

pub fn given_name(entity: &Entity) -> Option<String> {
    match &entity.kind {
        Kind::Mob(mob) => mob.name.as_ref().and_then(rc_world::item::plain_text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_read() {
        if crate::circuits::game_data().is_none() {
            return;
        }
        let near = Selector::parse("@a[distance=..5.5,gamemode=!creative,limit=2,sort=furthest,x=10,dy=3]").unwrap();
        assert_eq!((near.distance, near.limit, near.sort), ((None, Some(5.5)), 2, Sort::Furthest));
        assert_eq!((near.modes[0].1, near.origin[0], near.size), (false, Some(10.0), [None, Some(3.0), None]));
        let cows = Selector::parse("@e[type=minecraft:cow,type=!pig]").unwrap();
        assert_eq!(cows.kinds, [(vec!["cow"], true), (vec!["pig"], false)]);
        let rich = Selector::parse("@a[scores={a=1..,b=..5},tag=!x,tag=]").unwrap();
        assert_eq!(rich.scores, [("a".to_owned(), (Some(1.0), None)), ("b".to_owned(), (None, Some(5.0)))]);
        assert_eq!(rich.tags, [("x".to_owned(), false), (String::new(), true)]);
        let odd = Selector::parse("@e[name=\"a, b]\",nbt=!{a:[1,2],b:\"}\"},team=!,limit=3]").unwrap();
        assert_eq!((&odd.names[0].0[..], odd.limit, odd.data[0].1), ("a, b]", 3, false));
        assert_eq!(odd.teams, [(String::new(), false)]);
        for broken in [
            "@x",
            "@a[distance=5",
            "@a[distance=..]",
            "@a[limit=0]",
            "@a[taem=x]",
            "@e[type=nobody]",
            "@e[nbt=5]",
            "@a[scores=5]",
            "@a[scores={a}]",
            "@p[level]",
        ] {
            assert!(Selector::parse(broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn boxes_cover_at_least_a_block() {
        let spot = Selector::parse("@a[dx=0]").unwrap();
        let reaches = |pos| spot.reaches([5.0, 60.0, 5.0], pos, [0.6, 1.8]);
        assert!(reaches([5.5, 60.0, 5.5]) && reaches([6.2, 59.0, 5.5]));
        assert!(!reaches([6.4, 60.0, 5.5]) && !reaches([5.5, 61.1, 5.5]));
    }

    #[test]
    fn angles_may_lead_across_the_back() {
        assert!(turned(175.0, (Some(170.0), Some(-170.0))) && turned(-175.0, (Some(170.0), Some(190.0))));
        assert!(!turned(0.0, (Some(170.0), Some(-170.0))) && turned(-90.0, (None, Some(-45.0))));
    }

    #[test]
    fn small_areas_are_known() {
        let area = |text: &str| Selector::parse(text).unwrap().area([0.0, 60.0, 0.0]);
        assert_eq!(area("@e[distance=..10]"), Some((ChunkPos::new(-1, -1), ChunkPos::new(0, 0))));
        assert_eq!(area("@e[dx=40]"), Some((ChunkPos::new(-1, -1), ChunkPos::new(3, 0))));
        assert!(area("@e[distance=10..]").is_none() && area("@e").is_none());
    }
}
