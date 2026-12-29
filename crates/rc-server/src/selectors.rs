//! Target selectors such as `@a[distance=..5]`.

use crate::commands::Source;
use crate::entity::{Entity, Kind};
use crate::player::GameMode;
use crate::server::Server;
use crate::world::Pid;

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

#[derive(Clone, Debug, PartialEq)]
struct Selector {
    /// Only the one who gives the command
    own: bool,
    players: bool,
    alive: bool,
    limit: usize,
    sort: Sort,
    distance: Range,
    level: Range,
    /// Replace the position of the one who gives the command
    origin: [Option<f64>; 3],
    /// Extent of a box, starting at the origin
    size: [Option<f64>; 3],
    /// Name and whether it has to fit
    kinds: Vec<(String, bool)>,
    names: Vec<(String, bool)>,
    modes: Vec<(GameMode, bool)>,
    /// An empty one stands for having none at all.
    tags: Vec<(String, bool)>,
    scores: Vec<(String, Range)>,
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

/// Separates the options. Commas in braces belong to the value.
fn split(options: &str) -> Vec<&str> {
    let mut depth = 0;
    let inner = |c: char| {
        depth += i32::from(c == '{') - i32::from(c == '}');
        c == ',' && depth == 0
    };
    options.split(inner).collect()
}

pub fn within(value: f64, (low, high): Range) -> bool {
    low.is_none_or(|low| value >= low) && high.is_none_or(|high| value <= high)
}

/// Every entry that is to fit has to, none of the excluded ones may.
fn fits<T>(wanted: &[(T, bool)], same: impl Fn(&T) -> bool) -> bool {
    wanted.iter().all(|(value, fit)| same(value) == *fit)
}

impl Selector {
    fn parse(text: &str) -> Result<Self, String> {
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
            distance: (None, None),
            level: (None, None),
            origin: [None; 3],
            size: [None; 3],
            kinds: Vec::new(),
            names: Vec::new(),
            modes: Vec::new(),
            tags: Vec::new(),
            scores: Vec::new(),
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
            let (fit, bare) = value.strip_prefix('!').map_or((true, value), |rest| (false, rest));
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
                "type" => {
                    // Tags keep their mark.
                    let kind = bare.strip_prefix('#').map(|tag| format!("#{}", rc_data::short(tag)));
                    out.kinds.push((kind.unwrap_or_else(|| rc_data::short(bare).to_owned()), fit));
                }
                "tag" => out.tags.push((bare.to_owned(), fit)),
                "scores" => {
                    let inner = value.strip_prefix('{').and_then(|value| value.strip_suffix('}')).ok_or_else(bad)?;
                    for entry in inner.split(',').filter(|entry| !entry.trim().is_empty()) {
                        let (name, limits) = entry.split_once('=').ok_or_else(bad)?;
                        out.scores.push((name.trim().to_owned(), range(limits.trim()).ok_or_else(bad)?));
                    }
                }
                "name" => out.names.push((bare.trim_matches('"').to_owned(), fit)),
                "gamemode" => out.modes.push((GameMode::parse(bare).ok_or_else(bad)?, fit)),
                _ => return Err(format!("The selector option `{key}` does not exist here")),
            }
        }
        Ok(out)
    }

    fn reaches(&self, from: [f64; 3], pos: [f64; 3], [width, height]: [f64; 2]) -> bool {
        if !within(square(from, pos).sqrt(), self.distance) {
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
}

/// Is this a selector that can be understood?
pub fn check(text: &str) -> Result<(), String> {
    Selector::parse(text).map(drop)
}

fn square(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum()
}

impl Server {
    /// Everyone a selector applies to, in its order
    pub fn select(&mut self, source: &Source, text: &str) -> Result<Vec<Found>, String> {
        let wanted = Selector::parse(text)?;
        let (own, me) = (self.origin(source), self.actor(source));
        let is_kind = |name: &str, wanted: &str| match wanted.strip_prefix('#') {
            Some(tag) => {
                let registry = "minecraft:entity_type";
                let id = self.data.registry_id(registry, &format!("minecraft:{name}"));
                id.is_some_and(|id| self.data.tag(registry, &format!("minecraft:{tag}")).contains(&id))
            }
            None => name == wanted,
        };
        let from = std::array::from_fn(|i| wanted.origin[i].unwrap_or(own[i]));
        let marked = |tags: &[String]| {
            fits(&wanted.tags, |tag| if tag.is_empty() { tags.is_empty() } else { tags.contains(tag) })
        };
        let scored = |found: Found| {
            wanted.scores.is_empty() || {
                let holder = self.holder(found);
                let value = |name: &str| self.board.value(&holder, name).map(f64::from);
                wanted.scores.iter().all(|(name, limits)| value(name).is_some_and(|value| within(value, *limits)))
            }
        };
        let mut found: Vec<(f64, Found)> = Vec::new();
        // Only those who are asked for by place have to be in the same dimension.
        let local = wanted.distance != (None, None) || wanted.origin != [None; 3] || wanted.size != [None; 3];
        for (pid, player) in self.players.iter().filter(|(_, player)| !local || player.dim == self.world.dim) {
            let fit = (!wanted.own || me == Some(Found::Player(pid)))
                && (player.alive() || !wanted.alive)
                && within(f64::from(player.xp_level), wanted.level)
                && fits(&wanted.kinds, |kind| is_kind("player", kind))
                && fits(&wanted.names, |name| name == player.name())
                && fits(&wanted.modes, |mode| *mode == player.mode)
                && marked(&player.tags)
                && wanted.reaches(from, player.pos, [0.6, 1.8])
                && scored(Found::Player(pid));
            if fit {
                found.push((square(from, player.pos), Found::Player(pid)));
            }
        }
        // Only players have levels and game modes.
        if !wanted.players && wanted.level == (None, None) && wanted.modes.is_empty() {
            for (index, entity) in self.entities.iter() {
                let body = entity.body();
                let fit = (!wanted.own || me == Some(Found::Entity(index)))
                    && !matches!(&entity.kind, Kind::Mob(mob) if !mob.alive())
                    && fits(&wanted.kinds, |kind| is_kind(self.kind_name(entity), kind))
                    && fits(&wanted.names, |name| given_name(entity).as_ref() == Some(name))
                    && wanted.reaches(from, entity.pos, [body.max[0] - body.min[0], body.max[1] - body.min[1]])
                    && marked(&entity.tags)
                    && scored(Found::Entity(index));
                if fit {
                    found.push((square(from, entity.pos), Found::Entity(index)));
                }
            }
        }
        match wanted.sort {
            Sort::Any => {}
            Sort::Nearest => found.sort_by(|a, b| a.0.total_cmp(&b.0)),
            Sort::Furthest => found.sort_by(|a, b| b.0.total_cmp(&a.0)),
            Sort::Random => {
                for i in (1..found.len()).rev() {
                    found.swap(i, self.rng.below(i as u32 + 1) as usize);
                }
            }
        }
        found.truncate(wanted.limit);
        Ok(found.into_iter().map(|(_, found)| found).collect())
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
        let near = Selector::parse("@a[distance=..5.5,gamemode=!creative,limit=2,sort=furthest,x=10,dy=3]").unwrap();
        assert_eq!((near.distance, near.limit, near.sort), ((None, Some(5.5)), 2, Sort::Furthest));
        assert_eq!((near.modes[0].1, near.origin[0], near.size), (false, Some(10.0), [None, Some(3.0), None]));
        let cows = Selector::parse("@e[type=minecraft:cow,type=!pig]").unwrap();
        assert_eq!(cows.kinds, [("cow".to_owned(), true), ("pig".to_owned(), false)]);
        let rich = Selector::parse("@a[scores={a=1..,b=..5},tag=!x,tag=]").unwrap();
        assert_eq!(rich.scores, [("a".to_owned(), (Some(1.0), None)), ("b".to_owned(), (None, Some(5.0)))]);
        assert_eq!(rich.tags, [("x".to_owned(), false), (String::new(), true)]);
        for broken in [
            "@x",
            "@a[distance=5",
            "@a[distance=..]",
            "@a[limit=0]",
            "@a[team=x]",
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
}
