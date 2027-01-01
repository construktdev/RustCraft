//! `/data`: shows and changes what blocks, entities and the command storage consist of.

use std::borrow::Cow;

use rc_protocol::snbt::{self, Path, Reached};
use rc_protocol::{BlockPos, Compound, Nbt};

use crate::commands::{Arg, Args, Source, number};
use crate::content::{Holder, full};
use crate::selectors::Found;
use crate::server::Server;

const KINDS: Arg = Arg::Choice(&["block", "entity", "storage"]);
const SAME: &str = "Nothing changed, it already is like that or cannot be different";
/// Longer answers are cut off, no chat could show them.
const MAX_ANSWER: usize = 16_000;

/// Something that has data
pub enum Place {
    Block(BlockPos),
    Entity(Found),
    Storage(String),
}

/// What happens to the place a path leads to
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    Set,
    Merge,
    Insert(i32),
}

impl Change {
    /// Applies it to everything the path leads to.
    fn apply(self, root: &mut Compound, path: &Path, name: &str, values: &[Nbt]) -> Result<usize, String> {
        if !values.iter().all(|value| path.fits(value)) {
            return Err("The data would be nested too deeply".into());
        }
        let Reached { places, changed } = match self {
            Self::Set => {
                let Some(value) = values.last() else { return Ok(0) };
                path.edit_value(root, value)
            }
            Self::Merge => {
                let mut all = Compound::new();
                for value in values {
                    let value = value.as_compound().ok_or_else(|| format!("{} is not in braces", cut(value)))?;
                    all.merge(value);
                }
                let merge = &mut |tag: &mut Nbt, _| match tag {
                    Nbt::Compound(own) => Ok(own.merge(&all)),
                    other => Err(format!("{} is not in braces", cut(other))),
                };
                path.edit(root, &Nbt::Compound(Compound::new()), merge)?
            }
            Self::Insert(index) => {
                let insert = &mut |tag: &mut Nbt, _| {
                    let len = tag.length().ok_or_else(|| format!("{} is not a list", cut(tag)))?;
                    let start = if index < 0 { len as i64 + i64::from(index) + 1 } else { i64::from(index) };
                    let wrong = || format!("There is no place {index} in the list");
                    let mut at = usize::try_from(start).ok().filter(|at| *at <= len).ok_or_else(wrong)?;
                    let before = at;
                    for value in values {
                        at += usize::from(tag.insert(at, value.clone()).unwrap_or(false));
                    }
                    Ok(at > before)
                };
                path.edit(root, &Nbt::List(Vec::new()), insert)?
            }
        };
        if places == 0 { Err(format!("There is nothing under {name}")) } else { Ok(changed) }
    }
}

/// Short text form for messages
fn cut(tag: &Nbt) -> String {
    shorten(tag.to_snbt(), 100)
}

fn shorten(mut text: String, most: usize) -> String {
    if text.len() > most {
        let end = (0..=most).rev().find(|at| text.is_char_boundary(*at));
        text.truncate(end.unwrap_or(0));
        text.push('…');
    }
    text
}

/// Part of a text, counted like the game does. Negative positions count from the end.
fn part(text: &str, start: i32, end: Option<i32>) -> Result<String, String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let len = units.len() as i64;
    let place = |at: i32| if at < 0 { len + i64::from(at) } else { i64::from(at) };
    let (from, to) = (place(start), end.map_or(len, place));
    if from < 0 || to > len || from > to {
        return Err(format!("The text has no part from {from} to {to}"));
    }
    Ok(String::from_utf16_lossy(&units[from as usize..to as usize]))
}

/// What is expected after these words
pub fn expected(words: &[&str]) -> Arg {
    const P: Arg = Arg::Position;
    /// Describes the place. Without an answer, that many words belong to it.
    fn place(words: &[&str]) -> Result<usize, Arg> {
        let (len, arg) = match words.first() {
            None => return Err(KINDS),
            Some(&"block") => (4, P),
            Some(&"entity") => (2, Arg::Target),
            Some(&"storage") => (2, Arg::Storage),
            Some(_) => return Err(Arg::Any),
        };
        if words.len() < len { Err(arg) } else { Ok(len) }
    }
    let inner = || {
        let Some((name, words)) = words.split_first() else {
            return Err(Arg::Choice(&["get", "merge", "modify", "remove"]));
        };
        let words = &words[place(words)?..];
        // After the path comes what to do, and then with what.
        let words = match (*name, words) {
            ("modify", [_]) => return Err(Arg::Choice(&["append", "insert", "merge", "prepend", "set"])),
            ("modify", [_, "insert", _, words @ ..]) => words,
            ("modify", [_, "append" | "merge" | "prepend" | "set", words @ ..]) => words,
            _ => return Err(Arg::Any),
        };
        match words {
            [] => Err(Arg::Choice(&["compute", "from", "string", "value"])),
            ["from" | "string", words @ ..] => place(words).map(|_| Arg::Any),
            ["compute"] => Err(Arg::Choice(&["block", "default", "entity"])),
            ["compute", "entity"] => Err(Arg::Target),
            ["compute", "block"] | ["compute", "block", _] | ["compute", "block", _, _] => Err(P),
            ["compute", "default"] | ["compute", "entity", _] | ["compute", "block", _, _, _] => {
                Err(Arg::Choice(&["float", "integer"]))
            }
            _ => Err(Arg::Any),
        }
    };
    inner().unwrap_or_else(|arg| arg)
}

impl Server {
    /// Reads `block <x y z>`, `entity <who>` or `storage <name>`, and how many words that are.
    pub fn data_place(&mut self, from: &Source, words: &[&str], usage: &str) -> Result<(Place, usize), String> {
        Ok(match words {
            ["block", x, y, z, ..] => {
                let pos = self.block_coordinates(from, &[x, y, z])?;
                self.block_tag(pos)?;
                (Place::Block(pos), 4)
            }
            ["entity", who, ..] => match self.find_all(from, who)?[..] {
                [] => return Err("Nothing was found".into()),
                [one] => (Place::Entity(one), 2),
                _ => return Err("Only a single entity is allowed here".into()),
            },
            ["storage", name, ..] => (Place::Storage(full(name)), 2),
            _ => return Err(usage.into()),
        })
    }

    /// The data of a place, at least what lies under `key`. That of the storage is not copied.
    pub fn data_at(&self, place: &Place, key: Option<&str>) -> Result<Cow<'_, Compound>, String> {
        Ok(match place {
            Place::Block(pos) => Cow::Owned(self.data_of(Holder::Block(*pos), key)?),
            Place::Entity(found) => Cow::Owned(self.data_of(Holder::Found(*found), key)?),
            Place::Storage(name) => self.stash.get(name).map_or_else(Cow::default, Cow::Borrowed),
        })
    }

    /// Everything a path leads to
    pub fn data_under(&self, place: &Place, path: &str) -> Result<Vec<Nbt>, String> {
        let path = Path::parse(path)?;
        Ok(path.find(&*self.data_at(place, path.first())?))
    }

    fn place_name(&self, place: &Place) -> String {
        match place {
            Place::Block(pos) => format!("the block at {} {} {}", pos.x, pos.y, pos.z),
            Place::Storage(name) => format!("the storage {name}"),
            Place::Entity(Found::Player(pid)) => self.players[*pid].name().to_owned(),
            Place::Entity(Found::Entity(index)) => {
                self.entities.get(*index).map_or("the entity", |entity| self.kind_name(entity)).to_owned()
            }
        }
    }

    /// Changes the data of a place. What is not under `key` may stay out of it.
    fn alter<F>(&mut self, place: &Place, key: Option<&str>, change: F) -> Result<(), String>
    where
        F: FnOnce(&mut Compound) -> Result<usize, String>,
    {
        let holder = match place {
            Place::Storage(name) => {
                return if self.stash.edit(name, change)? > 0 { Ok(()) } else { Err(SAME.into()) };
            }
            Place::Entity(Found::Player(_)) => return Err("The data of players cannot be changed".into()),
            Place::Entity(found) => Holder::Found(*found),
            Place::Block(pos) => Holder::Block(*pos),
        };
        let before = self.data_of(holder, key)?;
        let mut tag = before.clone();
        if change(&mut tag)? == 0 {
            return Err(SAME.into());
        }
        match holder {
            Holder::Block(pos) => self.write_block(pos, tag),
            Holder::Found(Found::Entity(index)) => {
                let other = |key: &&str| before.get(key) != tag.get(key);
                let gone = before.0.iter().filter(|(key, _)| tag.get(key).is_none());
                let keys = tag.0.iter().chain(gone).map(|(key, _)| key.as_str()).filter(other);
                self.write_entity(index, &tag, &keys.collect::<Vec<_>>());
            }
            Holder::Found(Found::Player(_)) => {}
        }
        // Not everything that can be written here means something to the server.
        match self.data_of(holder, key) {
            Ok(after) if after == before => Err(SAME.into()),
            _ => Ok(()),
        }
    }

    /// `/data get|merge|modify|remove <place> …`
    pub fn cmd_data(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        const USAGE: &str = "Usage: /data <get|merge|modify|remove> <block|entity|storage> <which> …";
        let name = args.get(0).ok_or(USAGE)?;
        let (place, used) = self.data_place(from, &args.words[1..], USAGE)?;
        let next = 1 + used;
        let most = args.words.len() - next;
        match name {
            "get" if most <= 2 => return self.show_data(from, &place, args.get(next), args.get(next + 1)),
            "merge" if most > 0 => {
                let Nbt::Compound(new) = snbt::parse(args.rest(next))? else {
                    return Err("The data has to be in braces".into());
                };
                let root = Path::parse("{}")?;
                let new = Nbt::Compound(new);
                self.alter(&place, None, |tag| Change::Merge.apply(tag, &root, "{}", &[new]))?;
            }
            "remove" if most == 1 => {
                let path = Path::parse(args.words[next])?;
                self.alter(&place, path.first(), |tag| Ok(path.remove(tag)))?;
            }
            "modify" if most > 2 => {
                let text = args.words[next];
                let path = Path::parse(text)?;
                let (change, next) = match args.words[next + 1] {
                    "append" => (Change::Insert(-1), next + 2),
                    "prepend" => (Change::Insert(0), next + 2),
                    "insert" => (Change::Insert(number(args.words[next + 2])?), next + 3),
                    "merge" => (Change::Merge, next + 2),
                    "set" => (Change::Set, next + 2),
                    other => return Err(format!("`{other}` is not append, insert, merge, prepend or set")),
                };
                let values = self.new_values(from, args, next)?;
                self.alter(&place, path.first(), |tag| change.apply(tag, &path, text, &values))?;
            }
            _ => return Err(USAGE.into()),
        }
        self.outcome = 1;
        let answer = format!("Changed the data of {}", self.place_name(&place));
        self.reply(from, answer);
        Ok(())
    }

    fn show_data(
        &mut self,
        from: &Source,
        place: &Place,
        path: Option<&str>,
        scale: Option<&str>,
    ) -> Result<(), String> {
        let silent = self.flow.depth > 0;
        let scale = scale.map(number::<f64>).transpose()?;
        let (outcome, answer) = {
            let way = path.map(Path::parse).transpose()?;
            let tag = self.data_at(place, way.as_ref().and_then(Path::first))?;
            // Nobody reads it in a function, and it may be long.
            let show = |tag: &Nbt| if silent { String::new() } else { shorten(tag.to_snbt(), MAX_ANSWER) };
            if let Some(way) = way {
                let (mut many, mut outcome, mut text) = (0, Ok(0), String::new());
                way.visit(&tag, &mut |tag| {
                    many += 1;
                    if many == 1 {
                        (outcome, text) = (measure(tag, scale), show(tag));
                    }
                });
                let path = path.unwrap_or_default();
                match many {
                    0 => return Err(format!("There is nothing under {path}")),
                    1 => {}
                    _ => return Err(format!("There are several values under {path}")),
                }
                let outcome = outcome?;
                let text = if scale.is_some() { outcome.to_string() } else { text };
                (outcome, format!("{path} of {}: {text}", self.place_name(place)))
            } else {
                let text = if silent { String::new() } else { show(&Nbt::Compound(tag.into_owned())) };
                (1, format!("Data of {}: {text}", self.place_name(place)))
            }
        };
        self.outcome = outcome;
        self.reply(from, answer);
        Ok(())
    }

    /// Reads where new values come from: `value …`, `from …`, `string …` or `compute …`
    fn new_values(&mut self, from: &Source, args: &Args<'_>, at: usize) -> Result<Vec<Nbt>, String> {
        const USAGE: &str = "Usage: … <value <data> | from <place> [path] | string <place> [path] [start] [end] \
            | compute <block|default|entity> … <float|integer> <number>>";
        let words = args.words.get(at + 1..).filter(|words| !words.is_empty()).ok_or(USAGE)?;
        match args.words[at] {
            "value" => Ok(vec![snbt::parse(args.rest(at + 1))?]),
            kind @ ("from" | "string") => {
                let (place, used) = self.data_place(from, words, USAGE)?;
                let words = &words[used..];
                if words.len() > if kind == "from" { 1 } else { 3 } {
                    return Err(USAGE.into());
                }
                let mut values = match words.first() {
                    Some(path) => self.data_under(&place, path)?,
                    None => vec![Nbt::Compound(self.data_at(&place, None)?.into_owned())],
                };
                if values.is_empty() {
                    return Err(format!("There is nothing under {}", words[0]));
                }
                if kind == "string" {
                    let start = words.get(1).map_or(Ok(0), |word| number(word))?;
                    let end = words.get(2).map(|word| number(word)).transpose()?;
                    for value in &mut values {
                        let text = match &mut *value {
                            Nbt::String(text) => std::mem::take(text),
                            other if other.as_f64().is_some() => other.to_snbt(),
                            other => return Err(format!("{} is neither a text nor a number", cut(other))),
                        };
                        *value = Nbt::String(if words.len() > 1 { part(&text, start, end)? } else { text });
                    }
                }
                Ok(values)
            }
            "compute" => {
                let mut scene = self.scene(from);
                let used = match words {
                    ["default", ..] => 1,
                    ["block", x, y, z, ..] => {
                        let pos = self.block_coordinates(from, &[x, y, z])?;
                        scene.pos = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
                        4
                    }
                    ["entity", ..] => {
                        let (Place::Entity(found), used) = self.data_place(from, words, USAGE)? else {
                            return Err(USAGE.into());
                        };
                        scene.who = self.lasting(found);
                        used
                    }
                    _ => return Err(USAGE.into()),
                };
                let whole = match words.get(used) {
                    Some(&"integer") => true,
                    Some(&"float") => false,
                    _ => return Err(USAGE.into()),
                };
                let number = snbt::parse(args.rest(at + 2 + used))?;
                let value = self.compute(&Source::Scene(Box::new(scene)), &number, whole)?;
                Ok(vec![if whole { Nbt::Int(value as i32) } else { Nbt::Float(value as f32) }])
            }
            _ => Err(USAGE.into()),
        }
    }
}

/// What a value counts as a result
fn measure(tag: &Nbt, scale: Option<f64>) -> Result<i32, String> {
    let size = |len: usize| Ok(len as i32);
    match (tag, scale) {
        (tag, scale) if let Some(value) = tag.as_f64() => Ok((value * scale.unwrap_or(1.0)).floor() as i32),
        (other, Some(_)) => Err(format!("{} is not a number", cut(other))),
        (Nbt::String(text), None) => size(text.encode_utf16().count()),
        (Nbt::Compound(all), None) => size(all.0.len()),
        (other, None) => size(other.length().unwrap_or(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(text: &str) -> Compound {
        match snbt::parse(text) {
            Ok(Nbt::Compound(tag)) => tag,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn values_go_where_they_belong() {
        let apply = |change: Change, before: &str, path: &str, values: &[&str]| {
            let mut all = tag(before);
            let values: Vec<Nbt> = values.iter().map(|value| snbt::parse(value).unwrap()).collect();
            change.apply(&mut all, &Path::parse(path).unwrap(), path, &values).map(|count| (count, all))
        };
        let insert = Change::Insert;
        assert_eq!(apply(insert(-1), "{}", "a", &["1", "x"]), Ok((1, tag("{a:[1,x]}"))));
        assert_eq!(apply(insert(0), "{a:[3]}", "a", &["1", "2"]), Ok((1, tag("{a:[1,2,3]}"))));
        assert_eq!(apply(insert(-2), "{a:[1,3]}", "a", &["2"]), Ok((1, tag("{a:[1,2,3]}"))));
        assert_eq!(apply(insert(0), "{a:[I;3]}", "a", &["x"]), Ok((0, tag("{a:[I;3]}"))));
        assert!(apply(insert(3), "{a:[1]}", "a", &["2"]).is_err() && apply(insert(0), "{a:1}", "a", &["2"]).is_err());
        assert_eq!(apply(Change::Merge, "{}", "a.b", &["{x:1}", "{x:2,y:3}"]), Ok((1, tag("{a:{b:{x:2,y:3}}}"))));
        assert_eq!(apply(Change::Merge, "{x:{y:1}}", "{}", &["{x:{z:2}}"]), Ok((1, tag("{x:{y:1,z:2}}"))));
        assert!(
            apply(Change::Merge, "{a:1}", "a", &["{}"]).is_err() && apply(Change::Merge, "{}", "a", &["1"]).is_err()
        );
        assert_eq!(apply(Change::Set, "{a:1}", "a", &["5", "1"]), Ok((0, tag("{a:1}"))));
        assert!(apply(Change::Set, "{a:[]}", "a[2]", &["1"]).is_err());
    }

    #[test]
    fn texts_are_cut_like_the_game_does() {
        assert_eq!(part("hello", 1, None).as_deref(), Ok("ello"));
        assert_eq!(part("hello", 1, Some(-1)).as_deref(), Ok("ell"));
        assert_eq!(part("hello", -2, None).as_deref(), Ok("lo"));
        assert_eq!(part("a😀b", 3, Some(4)).as_deref(), Ok("b"));
        assert!(part("hi", 0, Some(3)).is_err() && part("hi", 2, Some(1)).is_err() && part("hi", -3, None).is_err());
        assert_eq!(shorten("äöü".into(), 3), "ä…");
    }

    #[test]
    fn everything_has_a_size() {
        let measure = |text: &str, scale| measure(&snbt::parse(text).unwrap(), scale);
        assert_eq!(
            (measure("2.7d", None), measure("-2.5f", None), measure("2.7d", Some(10.0))),
            (Ok(2), Ok(-3), Ok(27))
        );
        assert_eq!((measure("[1,2]", None), measure("{a:1}", None), measure("abc", None)), (Ok(2), Ok(1), Ok(3)));
        assert!(measure("[1]", Some(1.0)).is_err());
    }

    #[test]
    fn suggestions_follow_the_words() {
        let choices = |line: &str| match expected(&line.split_whitespace().collect::<Vec<_>>()) {
            Arg::Choice(all) => all.len(),
            _ => 0,
        };
        assert_eq!([choices(""), choices("get"), choices("get block 1 2 3")], [4, 3, 0]);
        assert_eq!([choices("modify storage a b"), choices("modify storage a b set")], [5, 4]);
        assert_eq!([choices("modify entity @s b insert"), choices("modify entity @s b insert 1")], [0, 4]);
        assert_eq!([choices("modify storage a b set from"), choices("modify storage a b set compute")], [3, 3]);
        assert!(matches!(expected(&["modify", "storage", "a", "b", "set", "string", "entity"]), Arg::Target));
    }
}
