//! `/bossbar`: bars at the top of the screen that commands make.

use std::collections::BTreeMap;

use rc_protocol::{Compound, Nbt, Text, Uuid};

use crate::commands::{Arg, Args, Source, count, number};
use crate::content::full;
use crate::packets::{self, Buf};
use crate::player::Player;
use crate::scores::read_title;
use crate::selectors::Found;
use crate::server::Server;
use crate::tame::{uuid_from, uuid_nbt};
use crate::world::Pid;

/// In the order of their numbers
const COLORS: [&str; 7] = ["pink", "blue", "red", "green", "yellow", "purple", "white"];
const STYLES: [&str; 5] = ["progress", "notched_6", "notched_10", "notched_12", "notched_20"];
/// What a bar can do apart from being there. Only files know about it, but it is kept.
const FLAGS: [&str; 3] = ["DarkenScreen", "PlayBossMusic", "CreateWorldFog"];

#[derive(Clone, Debug, PartialEq)]
struct Bar {
    id: Uuid,
    title: Nbt,
    value: i32,
    max: i32,
    /// Color and style
    look: [u8; 2],
    flags: u8,
    visible: bool,
    /// Everyone it belongs to, even if they are not online
    players: Vec<Uuid>,
}

impl Bar {
    fn new(title: Nbt) -> Self {
        let (look, players) = ([6, 0], Vec::new());
        Self { id: Uuid::random(), title, value: 0, max: 100, look, flags: 0, visible: true, players }
    }

    fn load(tag: &Compound) -> Self {
        let mut bar = Self::new(tag.get("Name").cloned().unwrap_or_else(|| "".into()));
        let flag = |key: &str, other: bool| tag.int(key).map_or(other, |v| v != 0);
        let place = |key: &str, names: &[&str]| names.iter().position(|name| tag.string(key) == Some(name));
        bar.value = tag.int("Value").unwrap_or(0) as i32;
        bar.max = tag.int("Max").unwrap_or(100) as i32;
        bar.look = [place("Color", &COLORS).unwrap_or(6) as u8, place("Overlay", &STYLES).unwrap_or(0) as u8];
        bar.flags = FLAGS.iter().enumerate().map(|(i, key)| u8::from(flag(key, false)) << i).sum();
        bar.visible = flag("Visible", true);
        bar.players = tag.list("Players").unwrap_or_default().iter().filter_map(|id| uuid_from(Some(id))).collect();
        bar
    }

    fn save(&self) -> Compound {
        let mut tag = Compound::new()
            .with("Name", self.title.clone())
            .with("Visible", self.visible)
            .with("Value", self.value)
            .with("Max", self.max)
            .with("Color", COLORS[usize::from(self.look[0])])
            .with("Overlay", STYLES[usize::from(self.look[1])])
            .with("Players", self.players.iter().map(|id| uuid_nbt(*id)).collect::<Vec<_>>());
        for (i, key) in FLAGS.iter().enumerate() {
            tag.put(key, self.flags & 1 << i != 0);
        }
        tag
    }

    fn progress(&self) -> f32 {
        // Through `/execute store` the maximum can be anything.
        let share = self.value as f32 / self.max as f32;
        if share.is_nan() { 0.0 } else { share.clamp(0.0, 1.0) }
    }

    fn show(&self) -> Buf {
        packets::boss_bar_custom(self.id, &self.title, self.progress(), self.look, self.flags)
    }

    fn has(&self, player: &Player) -> bool {
        self.players.contains(&player.profile.id)
    }
}

/// All bars by their name
#[derive(Default)]
pub struct Bars {
    all: BTreeMap<String, Bar>,
    changed: bool,
}

impl Bars {
    pub fn load(tag: &Compound) -> Self {
        let read = |(name, bar): &(String, Nbt)| Some((full(name), Bar::load(bar.as_compound()?)));
        Self { all: tag.0.iter().filter_map(read).collect(), changed: false }
    }

    /// What has to be saved, if something has changed
    pub fn save(&mut self) -> Option<Compound> {
        let save = |(name, bar): (&String, &Bar)| (name.clone(), Nbt::Compound(bar.save()));
        std::mem::take(&mut self.changed).then(|| Compound(self.all.iter().map(save).collect()))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.keys().map(String::as_str)
    }

    /// Full name of a bar that exists
    pub fn named(&self, name: &str) -> Result<String, String> {
        let name = full(name);
        if self.all.contains_key(&name) { Ok(name) } else { Err(format!("No bossbar exists with the ID {name}")) }
    }
}

/// What is expected after these words
pub fn expected(words: &[&str]) -> Arg {
    const SWITCH: Arg = Arg::Choice(&["true", "false"]);
    let args: &[Arg] = match words {
        [] => return Arg::Choice(&["add", "get", "list", "remove", "set"]),
        ["get", ..] => &[Arg::Bar, Arg::Choice(&["max", "players", "value", "visible"])],
        ["remove", ..] => &[Arg::Bar],
        ["set", _, "color", ..] => &[Arg::Bar, Arg::Any, Arg::Choice(&COLORS)],
        ["set", _, "players", ..] => &[Arg::Bar, Arg::Any, Arg::Player],
        ["set", _, "style", ..] => &[Arg::Bar, Arg::Any, Arg::Choice(&STYLES)],
        ["set", _, "visible", ..] => &[Arg::Bar, Arg::Any, SWITCH],
        ["set", ..] => {
            &[Arg::Bar, Arg::Choice(&["color", "max", "name", "players", "style", "value", "visible"]), Arg::Any]
        }
        _ => &[],
    };
    args.get(words.len() - 1).copied().unwrap_or(Arg::Any)
}

impl Server {
    /// Sends something to everyone who sees this bar. Without anyone, it is not even written.
    fn tell_watchers(&mut self, name: &str, packet: impl FnOnce(&Bar) -> Buf) {
        let Some(bar) = self.bars.all.get(name).filter(|bar| !bar.players.is_empty()) else { return };
        let mut watchers = self.players.iter_mut().filter(|(_, player)| bar.has(player)).peekable();
        if watchers.peek().is_some() {
            let packet = packet(bar);
            watchers.for_each(|(_, player)| player.out.send(packet.clone()));
        }
    }

    /// A new player gets the bars that are theirs.
    pub fn send_bars(&mut self, pid: Pid) {
        let player = &mut self.players[pid];
        for bar in self.bars.all.values().filter(|bar| bar.visible) {
            if bar.has(player) {
                player.out.send(bar.show());
            }
        }
    }

    /// Sets the value or the maximum. Did that change something?
    pub fn store_bar(&mut self, name: &str, max: bool, new: i32) -> bool {
        let Some(bar) = self.bars.all.get_mut(name) else { return false };
        let before = bar.progress();
        let old = std::mem::replace(if max { &mut bar.max } else { &mut bar.value }, new);
        if old == new {
            return false;
        }
        let seen = bar.visible && bar.progress() != before;
        self.bars.changed = true;
        if seen {
            self.tell_watchers(name, |bar| packets::boss_bar_fill(bar.id, bar.progress()));
        }
        true
    }

    /// Decides who a bar belongs to. Did that change something?
    fn share_bar(&mut self, name: &str, players: Vec<Uuid>) -> bool {
        let Some(bar) = self.bars.all.get_mut(name) else { return false };
        let same = players.len() == bar.players.len() && players.iter().all(|id| bar.players.contains(id));
        if same {
            return false;
        }
        let before = std::mem::replace(&mut bar.players, players);
        self.bars.changed = true;
        if bar.visible {
            let (show, hide) = (bar.show(), packets::boss_bar_hide(bar.id));
            for (_, player) in self.players.iter_mut() {
                match (before.contains(&player.profile.id), bar.has(player)) {
                    (false, true) => player.out.send(show.clone()),
                    (true, false) => player.out.send(hide.clone()),
                    _ => {}
                }
            }
        }
        true
    }

    /// `/bossbar add|get|list|remove|set …`
    pub fn cmd_bossbar(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        const USAGE: &str = "Usage: /bossbar <add|get|list|remove|set> …";
        let answer = match args.words[..] {
            ["list"] => {
                let all = self.bars.names().collect::<Vec<_>>().join(", ");
                let many = self.bars.all.len();
                self.outcome = many as i32;
                if many == 0 { "There are no bars".into() } else { format!("{}: {all}", count(many, "bar", "bars")) }
            }
            ["add", name, _, ..] => {
                let name = full(name);
                if !is_id(&name) {
                    return Err(format!("`{name}` is not a valid ID"));
                }
                if self.bars.all.contains_key(&name) {
                    return Err(format!("A bar with the ID {name} already exists"));
                }
                let bar = Bar::new(read_title(args.rest(2))?);
                let answer = format!("Created the bar {}", label(&bar));
                self.bars.all.insert(name, bar);
                self.bars.changed = true;
                self.outcome = self.bars.all.len() as i32;
                answer
            }
            ["remove", name] => {
                let name = self.bars.named(name)?;
                self.share_bar(&name, Vec::new());
                let bar = self.bars.all.remove(&name);
                self.bars.changed = true;
                self.outcome = self.bars.all.len() as i32;
                format!("Removed the bar {}", bar.as_ref().map(label).unwrap_or_default())
            }
            ["get", name, what] => self.look_at_bar(&self.bars.named(name)?, what)?,
            ["set", name, what, ..] => {
                let name = self.bars.named(name)?;
                self.change_bar(from, &name, what, args)?
            }
            _ => return Err(USAGE.into()),
        };
        self.reply(from, answer);
        Ok(())
    }

    fn look_at_bar(&mut self, name: &str, what: &str) -> Result<String, String> {
        let bar = &self.bars.all[name];
        let label = label(bar);
        let (outcome, answer) = match what {
            "max" => (bar.max, format!("{label} has a maximum of {}", bar.max)),
            "value" => (bar.value, format!("{label} has a value of {}", bar.value)),
            "visible" => (bar.visible.into(), format!("{label} is {}", if bar.visible { "visible" } else { "hidden" })),
            "players" => {
                let names: Vec<&str> = self
                    .players
                    .iter()
                    .filter(|(_, player)| bar.has(player))
                    .map(|(_, player)| player.name())
                    .collect();
                let many = count(names.len(), "player", "players");
                (names.len() as i32, format!("{label} has {many} online: {}", names.join(", ")))
            }
            _ => return Err("Only max, players, value and visible can be asked for".into()),
        };
        self.outcome = outcome;
        Ok(answer)
    }

    fn change_bar(&mut self, from: &Source, name: &str, what: &str, args: &Args<'_>) -> Result<String, String> {
        const USAGE: &str = "Usage: /bossbar set <id> <color|max|name|players|style|value|visible> …";
        let word = args.get(3);
        // Only names may consist of several words, and only `players` does without any.
        if (word.is_none() && what != "players") || (args.words.len() > 4 && what != "name") {
            return Err(USAGE.into());
        }
        let word = word.unwrap_or_default();
        let pick = |names: &[&str]| {
            let place = names.iter().position(|name| *name == word);
            place.map(|place| place as u8).ok_or_else(|| format!("Possible are {}", names.join(", ")))
        };
        let mut outcome = 0;
        let changed = match what {
            "max" | "value" => {
                outcome = number(word)?;
                let least = i32::from(what == "max");
                if outcome < least {
                    return Err(format!("The number has to be at least {least}"));
                }
                self.store_bar(name, what == "max", outcome)
            }
            "players" => {
                let found = if word.is_empty() {
                    Vec::new()
                } else if word.starts_with('@') {
                    // Nobody is fine here.
                    let player = |found| if let Found::Player(pid) = found { Some(pid) } else { None };
                    self.select(from, word)?.into_iter().filter_map(player).collect()
                } else {
                    self.targets(from, word)?
                };
                outcome = found.len() as i32;
                let ids = found.into_iter().map(|pid| self.players[pid].profile.id).collect();
                self.share_bar(name, ids)
            }
            "color" | "style" => {
                let (part, new) = if what == "color" { (0, pick(&COLORS)?) } else { (1, pick(&STYLES)?) };
                self.edit_bar(
                    name,
                    |bar| std::mem::replace(&mut bar.look[part], new) != new,
                    |bar| packets::boss_bar_look(bar.id, bar.look),
                )
            }
            "name" => {
                let title = read_title(args.rest(3))?;
                let swap = |bar: &mut Bar| {
                    let new = bar.title != title;
                    bar.title = title;
                    new
                };
                self.edit_bar(name, swap, |bar| packets::boss_bar_name(bar.id, &bar.title))
            }
            "visible" => {
                let new = word.parse().map_err(|_| "Possible are true and false")?;
                // Those who do not see it are not told about changes, so it is always sent anew.
                let swap = |bar: &mut Bar| std::mem::replace(&mut bar.visible, new) != new;
                let changed = self.edit_bar(name, swap, Bar::show);
                if changed && !new {
                    self.tell_watchers(name, |bar| packets::boss_bar_hide(bar.id));
                }
                changed
            }
            _ => return Err(USAGE.into()),
        };
        if !changed {
            return Err("Nothing changed, the bar already is like that".into());
        }
        self.outcome = outcome;
        let label = label(&self.bars.all[name]);
        Ok(match what {
            "players" => format!("{label} now has {}", count(outcome as usize, "player", "players")),
            "name" => format!("The bar is now called {label}"),
            _ => format!("Set {what} of {label} to {word}"),
        })
    }

    /// Changes a bar, and tells those who see it if it is different now.
    fn edit_bar(&mut self, name: &str, edit: impl FnOnce(&mut Bar) -> bool, packet: impl FnOnce(&Bar) -> Buf) -> bool {
        let Some(bar) = self.bars.all.get_mut(name) else { return false };
        let changed = edit(bar);
        let seen = changed && bar.visible;
        self.bars.changed |= changed;
        if seen {
            self.tell_watchers(name, packet);
        }
        changed
    }
}

fn label(bar: &Bar) -> String {
    format!("[{}]", Text::raw(bar.title.clone()).plain())
}

/// Could the game read this name again? One it does not know would cost it all bars of the file.
fn is_id(name: &str) -> bool {
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.".contains(c);
    name.split_once(':').is_some_and(|(space, path)| {
        space.chars().all(fits) && !path.is_empty() && path.chars().all(|c| fits(c) || c == '/')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_survive_saving() {
        let mut bars = Bars::default();
        assert!(bars.save().is_none());
        let mut bar = Bar::new("Boss".into());
        (bar.value, bar.max, bar.look, bar.flags, bar.visible) = (3, 12, [2, 4], 0b101, false);
        bar.players = vec![Uuid(5), Uuid(u128::MAX)];
        bars.all.insert("t:a".into(), bar.clone());
        bars.changed = true;
        let again = Bars::load(&bars.save().unwrap());
        assert!(bars.save().is_none());
        // Clients only know the number until they leave.
        assert_eq!(again.all["t:a"], Bar { id: again.all["t:a"].id, ..bar });
        assert!(again.named("t:a").is_ok() && again.named("a").is_err());
    }

    #[test]
    fn the_fill_stays_within_the_bar() {
        let mut bar = Bar::new("".into());
        let mut fill = |value, max| {
            (bar.value, bar.max) = (value, max);
            bar.progress()
        };
        assert_eq!([fill(0, 100), fill(25, 100), fill(200, 100), fill(-5, 10)], [0.0, 0.25, 1.0, 0.0]);
        assert_eq!([fill(0, 0), fill(5, 0)], [0.0, 1.0]);
        assert!(is_id("a:b/c_d-1.e") && !is_id("a:B") && !is_id("a:") && !is_id("a:b c"));
    }
}
