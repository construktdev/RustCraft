//! Teams: who belongs together, how their names look and what they spare each other.

use std::collections::BTreeMap;
use std::sync::Arc;

use rc_protocol::{Compound, Nbt, Text};
use rustc_hash::FxHashMap;

use crate::commands::{Arg, Args, Source, count};
use crate::packets;
use crate::scores::{Note, read_title};
use crate::server::Server;
use crate::stats::Criterion;
use crate::world::Pid;

/// In the order of the network
pub const COLORS: [&str; 16] = [
    "black",
    "dark_blue",
    "dark_green",
    "dark_aqua",
    "dark_red",
    "dark_purple",
    "gold",
    "gray",
    "dark_gray",
    "blue",
    "green",
    "aqua",
    "red",
    "light_purple",
    "yellow",
    "white",
];
/// Who sees names and death messages, in the order of the network
const SIGHT: [&str; 4] = ["always", "never", "hideForOtherTeams", "hideForOwnTeam"];
const PUSHES: [&str; 4] = ["always", "never", "pushOtherTeams", "pushOwnTeam"];

pub fn color(name: &str) -> Option<u8> {
    COLORS.iter().position(|known| *known == name).map(|index| index as u8)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Team {
    pub title: Nbt,
    pub prefix: Nbt,
    pub suffix: Nbt,
    pub color: Option<u8>,
    /// Members can hurt each other.
    pub fights: bool,
    /// Members see each other even when invisible.
    pub sees: bool,
    /// Places in [`SIGHT`] and [`PUSHES`]
    pub names: u8,
    pub deaths: u8,
    pub pushes: u8,
}

impl Team {
    fn new(title: Nbt) -> Self {
        Self {
            title,
            prefix: "".into(),
            suffix: "".into(),
            color: None,
            fights: true,
            sees: true,
            names: 0,
            deaths: 0,
            pushes: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TeamNote {
    /// With all members
    Added(Box<Team>, Vec<Box<str>>),
    Changed(Box<Team>),
    Removed,
    Joined(Vec<Box<str>>),
    Left(Vec<Box<str>>),
}

#[derive(Default)]
pub struct Teams {
    all: BTreeMap<Arc<str>, Team>,
    /// Team of each member
    members: FxHashMap<Box<str>, Arc<str>>,
}

impl Teams {
    pub fn load(list: &[Nbt]) -> Self {
        let mut out = Self::default();
        for entry in list.iter().filter_map(Nbt::as_compound) {
            let Some(name) = entry.string("Name") else { continue };
            let name: Arc<str> = name.into();
            let text = |key: &str| entry.get(key).cloned().unwrap_or_else(|| "".into());
            let on = |key: &str| entry.int(key).unwrap_or(1) != 0;
            let rule = |key: &str, known: [&str; 4]| {
                entry.string(key).and_then(|rule| known.iter().position(|k| *k == rule)).unwrap_or(0) as u8
            };
            let team = Team {
                title: entry.get("DisplayName").cloned().unwrap_or_else(|| (&*name).into()),
                prefix: text("MemberNamePrefix"),
                suffix: text("MemberNameSuffix"),
                color: entry.string("TeamColor").and_then(color),
                fights: on("AllowFriendlyFire"),
                sees: on("SeeFriendlyInvisibles"),
                names: rule("NameTagVisibility", SIGHT),
                deaths: rule("DeathMessageVisibility", SIGHT),
                pushes: rule("CollisionRule", PUSHES),
            };
            for member in entry.list("Players").unwrap_or_default().iter().filter_map(Nbt::as_str) {
                out.members.insert(member.into(), name.clone());
            }
            out.all.insert(name, team);
        }
        out
    }

    pub fn save(&self) -> Vec<Nbt> {
        let store = |(name, team): (&Arc<str>, &Team)| {
            let members: Vec<Nbt> = self.members_of(name).iter().map(|member| Nbt::from(&**member)).collect();
            let mut tag = Compound::new()
                .with("Name", &**name)
                .with("DisplayName", team.title.clone())
                .with("AllowFriendlyFire", team.fights)
                .with("SeeFriendlyInvisibles", team.sees)
                .with("MemberNamePrefix", team.prefix.clone())
                .with("MemberNameSuffix", team.suffix.clone())
                .with("NameTagVisibility", SIGHT[usize::from(team.names)])
                .with("DeathMessageVisibility", SIGHT[usize::from(team.deaths)])
                .with("CollisionRule", PUSHES[usize::from(team.pushes)])
                .with("Players", members);
            if let Some(color) = team.color {
                tag.put("TeamColor", COLORS[usize::from(color)]);
            }
            Nbt::from(tag)
        };
        self.all.iter().map(store).collect()
    }

    pub fn overview(&self) -> Vec<Note> {
        let note = |(name, team): (&Arc<str>, &Team)| {
            Note::Team(name.clone(), TeamNote::Added(Box::new(team.clone()), self.members_of(name)))
        };
        self.all.iter().map(note).collect()
    }

    pub fn is_blank(&self) -> bool {
        self.members.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.keys().map(|name| &**name)
    }

    fn members_of(&self, name: &str) -> Vec<Box<str>> {
        let mut out: Vec<Box<str>> =
            self.members.iter().filter(|(_, team)| ***team == *name).map(|(member, _)| member.clone()).collect();
        out.sort_unstable();
        out
    }

    /// Name of the team someone belongs to
    pub fn name_of(&self, member: &str) -> Option<&str> {
        if self.members.is_empty() {
            return None;
        }
        self.members.get(member).map(|name| &**name)
    }

    pub fn of(&self, member: &str) -> Option<&Team> {
        self.all.get(self.name_of(member)?)
    }

    pub fn allied(&self, one: &str, other: &str) -> bool {
        self.name_of(one).is_some_and(|team| self.name_of(other) == Some(team))
    }

    /// Takes someone out of their team. The result is a note about it.
    pub fn leave(&mut self, member: &str) -> Option<Note> {
        if self.members.is_empty() {
            return None;
        }
        let (member, team) = self.members.remove_entry(member)?;
        Some(Note::Team(team, TeamNote::Left(vec![member])))
    }
}

/// What `/team` expects after these words
pub fn expected(words: &[&str]) -> Arg {
    const SWITCH: Arg = Arg::Choice(&["true", "false"]);
    const COLOR: Arg = Arg::Choice(&{
        let mut all = ["reset"; 17];
        let mut index = 0;
        while index < 16 {
            all[index + 1] = COLORS[index];
            index += 1;
        }
        all
    });
    let args: &[Arg] = match words {
        [] => return Arg::Choice(&["add", "empty", "join", "leave", "list", "modify", "remove"]),
        ["join", ..] => &[Arg::Team, Arg::Target],
        ["leave", ..] => &[Arg::Target],
        ["empty" | "list" | "remove", ..] => &[Arg::Team],
        ["modify", _, "collisionRule", ..] => &[Arg::Team, Arg::Any, Arg::Choice(&PUSHES)],
        ["modify", _, "color", ..] => &[Arg::Team, Arg::Any, COLOR],
        ["modify", _, "deathMessageVisibility" | "nametagVisibility", ..] => {
            &[Arg::Team, Arg::Any, Arg::Choice(&SIGHT)]
        }
        ["modify", _, "friendlyFire" | "seeFriendlyInvisibles", ..] => &[Arg::Team, Arg::Any, SWITCH],
        ["modify", ..] => &[
            Arg::Team,
            Arg::Choice(&[
                "collisionRule",
                "color",
                "deathMessageVisibility",
                "displayName",
                "friendlyFire",
                "nametagVisibility",
                "prefix",
                "seeFriendlyInvisibles",
                "suffix",
            ]),
        ],
        _ => &[],
    };
    args.get(words.len() - 1).copied().unwrap_or(Arg::Any)
}

const USAGE: &str = "Usage: /team <list|add|remove|empty|join|leave|modify> …";

impl Server {
    pub fn cmd_team(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        let teams = &mut self.board.teams;
        let key = |teams: &Teams, name: &str| {
            let found = teams.all.get_key_value(name).map(|(key, _)| key.clone());
            found.ok_or_else(|| format!("Unknown team: {name}"))
        };
        let size = |members: usize| count(members, "member", "members");
        let answer = match args.words[..] {
            ["list"] => {
                let names: Vec<&str> = teams.names().collect();
                self.outcome = names.len() as i32;
                format!("{}: {}", count(names.len(), "team", "teams"), names.join(", "))
            }
            ["list", name] => {
                let members = teams.members_of(&key(teams, name)?);
                self.outcome = members.len() as i32;
                format!("{name} has {}: {}", size(members.len()), members.join(", "))
            }
            ["add", name, ..] => {
                if teams.all.contains_key(name) {
                    return Err(format!("There already is a team {name}"));
                }
                let title = args.rest(2);
                let title = if title.is_empty() { Nbt::from(name) } else { read_title(title)? };
                let team = Team::new(title);
                teams.all.insert(name.into(), team.clone());
                self.outcome = teams.all.len() as i32;
                self.board.tell(Note::Team(name.into(), TeamNote::Added(Box::new(team), Vec::new())));
                format!("Created the team {name}")
            }
            ["remove", name] => {
                let key = key(teams, name)?;
                teams.all.remove(&key);
                teams.members.retain(|_, team| *team != key);
                self.outcome = teams.all.len() as i32;
                self.board.tell(Note::Team(key, TeamNote::Removed));
                format!("Removed the team {name}")
            }
            ["empty", name] => {
                let key = key(teams, name)?;
                let members = teams.members_of(&key);
                if members.is_empty() {
                    return Err(format!("Nothing changes, {name} has no members"));
                }
                teams.members.retain(|_, team| *team != key);
                self.outcome = members.len() as i32;
                let answer = format!("Removed {} from {name}", size(members.len()));
                self.board.tell(Note::Team(key, TeamNote::Left(members)));
                answer
            }
            ["join", name, ref who @ ..] if who.len() < 2 => {
                let key = key(teams, name)?;
                let members = self.holders(from, who.first().unwrap_or(&"@s"))?;
                for member in &members {
                    // Whoever joins again is told so as well, as the game does.
                    if let Some(note) = self.board.teams.leave(member) {
                        self.board.tell(note);
                    }
                    self.board.teams.members.insert(member.as_str().into(), key.clone());
                }
                self.outcome = members.len() as i32;
                let answer = match &members[..] {
                    [one] => format!("{one} joined the team {name}"),
                    many => format!("{} joined the team {name}", size(many.len())),
                };
                let members = members.into_iter().map(String::into_boxed_str).collect();
                self.board.tell(Note::Team(key, TeamNote::Joined(members)));
                answer
            }
            ["leave", who] => {
                let members = self.holders(from, who)?;
                for member in &members {
                    if let Some(note) = self.board.teams.leave(member) {
                        self.board.tell(note);
                    }
                }
                self.outcome = members.len() as i32;
                match &members[..] {
                    [one] => format!("{one} is not in any team any more"),
                    many => format!("{} are not in any team any more", size(many.len())),
                }
            }
            ["modify", name, option, value, ..] => {
                let key = key(teams, name)?;
                let Some(team) = teams.all.get_mut(&key) else { return Err(USAGE.into()) };
                let before = team.clone();
                let bad = || format!("`{value}` is not a valid value for {option}");
                let switch = || value.parse::<bool>().map_err(|_| bad());
                let rule =
                    |known: [&str; 4]| known.iter().position(|k| *k == value).map(|index| index as u8).ok_or_else(bad);
                self.outcome = 0;
                match option {
                    "displayName" => team.title = read_title(args.rest(3))?,
                    "prefix" => team.prefix = read_title(args.rest(3))?,
                    "suffix" => team.suffix = read_title(args.rest(3))?,
                    "color" if value == "reset" => team.color = None,
                    "color" => team.color = Some(color(value).ok_or_else(bad)?),
                    "friendlyFire" => team.fights = switch()?,
                    "seeFriendlyInvisibles" => team.sees = switch()?,
                    "nametagVisibility" => team.names = rule(SIGHT)?,
                    "deathMessageVisibility" => team.deaths = rule(SIGHT)?,
                    "collisionRule" => team.pushes = rule(PUSHES)?,
                    _ => return Err(USAGE.into()),
                }
                if matches!(option, "prefix" | "suffix") {
                    self.outcome = 1;
                } else if *team == before {
                    return Err(format!("Nothing changes, {option} already is {value}"));
                }
                let note = Note::Team(key, TeamNote::Changed(Box::new(team.clone())));
                self.board.tell(note);
                format!("Changed {option} of the team {name}")
            }
            _ => return Err(USAGE.into()),
        };
        self.reply(from, answer);
        Ok(())
    }

    /// A message only the own team sees
    pub fn cmd_teammsg(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        let text = args.rest(0);
        if text.is_empty() {
            return Err("Usage: /teammsg <text>".into());
        }
        let me = self.actor(from).ok_or("Only players and entities can do that")?;
        let (holder, name) = (self.holder(me), self.described(&[me]));
        let teams = &self.board.teams;
        let team = teams.of(&holder).ok_or("You are not in a team")?;
        let title = Text::raw(team.title.clone());
        let own = self.caller(from);
        let members: Vec<Pid> =
            self.players.iter().filter(|(_, p)| teams.allied(&holder, p.name())).map(|(pid, _)| pid).collect();
        for pid in members {
            let key = if own == Some(pid) { "chat.type.team.sent" } else { "chat.type.team.text" };
            let parts = vec![title.clone(), Text::new(name.as_str()), Text::new(text)];
            self.players[pid].message(Text::translate(key, parts));
        }
        Ok(())
    }

    /// Do teams allow one player to hurt another?
    pub fn may_harm(&self, one: Pid, other: Pid) -> bool {
        if self.board.teams.is_blank() || one == other {
            return true;
        }
        let (Some(one), Some(other)) = (self.players.get(one), self.players.get(other)) else { return true };
        let teams = &self.board.teams;
        !teams.allied(one.name(), other.name()) || teams.of(one.name()).is_none_or(|team| team.fights)
    }

    /// Name with everything a team adds to it
    pub fn styled_name(&self, name: &str) -> Text {
        let Some(team) = self.board.teams.of(name) else { return Text::new(name) };
        let own = Nbt::from(Compound::new().with("text", name));
        let extra: Vec<Nbt> = vec![team.prefix.clone(), own, team.suffix.clone()];
        let mut tag = Compound::new().with("text", "").with("extra", extra);
        if let Some(color) = team.color {
            tag.put("color", COLORS[usize::from(color)]);
        }
        Text::raw(tag.into())
    }

    /// Sends a death message to everyone the team of the victim lets read it.
    pub fn announce_death(&mut self, pid: Pid, message: &Text) {
        let packet = packets::system_chat(message, false);
        let name = self.players[pid].name();
        let rule = self.board.teams.of(name).map_or(0, |team| team.deaths);
        if rule == 0 {
            return self.broadcast(&packet);
        }
        let teams = &self.board.teams;
        let wanted = |other: &str| match rule {
            1 => false,
            2 => teams.allied(name, other),
            _ => !teams.allied(name, other),
        };
        let fits = self.players.iter().filter(|(other, p)| *other != pid && wanted(p.name()));
        let readers: Vec<Pid> = fits.map(|(other, _)| other).collect();
        readers.into_iter().for_each(|other| self.players[other].out.send(packet.clone()));
    }

    /// Counts a kill for both sides if their teams have colors.
    pub fn count_team_kill(&mut self, killer: &str, victim: &str) {
        let (theirs, own) = (self.board.teams.of(victim), self.board.teams.of(killer));
        let (theirs, own) = (theirs.and_then(|team| team.color), own.and_then(|team| team.color));
        if let Some(color) = theirs {
            self.board.tally(killer, Criterion::TeamKill(color), 1);
        }
        if let Some(color) = own {
            self.board.tally(victim, Criterion::KilledByTeam(color), 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teams_are_saved() {
        let team = Team { color: Some(12), fights: false, names: 2, deaths: 3, pushes: 1, ..Team::new("Red".into()) };
        let mut teams = Teams::default();
        teams.all.insert("red".into(), team);
        teams.all.insert("blue".into(), Team::new("Blue".into()));
        for name in ["Ben", "Anna"] {
            teams.members.insert(name.into(), "red".into());
        }
        let saved = teams.save();
        let mut back = Teams::load(&saved);
        assert_eq!(back.save(), saved);
        assert_eq!(saved[1].as_compound().and_then(|tag| tag.string("DeathMessageVisibility")), Some("hideForOwnTeam"));
        assert!(back.allied("Anna", "Ben") && !back.allied("Anna", "Carl") && !back.allied("Carl", "Carl"));
        assert!(matches!(back.leave("Ben"), Some(Note::Team(team, TeamNote::Left(_))) if *team == *"red"));
        assert!(!back.allied("Anna", "Ben") && back.leave("Ben").is_none());
    }
}
