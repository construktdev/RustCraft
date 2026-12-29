//! Scoreboards: objectives, the scores of players and entities, and where they are displayed. Plus tags.

use std::collections::BTreeMap;

use rc_protocol::{Compound, Nbt, Text};
use rc_world::item::plain_text;

use crate::commands::{Arg, Args, Source, count, number};
use crate::packets;
use crate::selectors::Found;
use crate::server::Server;
use crate::world::Pid;

/// Places for a display in the order of the network
pub const SLOTS: &[&str] = &[
    "list",
    "sidebar",
    "below_name",
    "sidebar.team.black",
    "sidebar.team.dark_blue",
    "sidebar.team.dark_green",
    "sidebar.team.dark_aqua",
    "sidebar.team.dark_red",
    "sidebar.team.dark_purple",
    "sidebar.team.gold",
    "sidebar.team.gray",
    "sidebar.team.dark_gray",
    "sidebar.team.blue",
    "sidebar.team.green",
    "sidebar.team.aqua",
    "sidebar.team.red",
    "sidebar.team.light_purple",
    "sidebar.team.yellow",
    "sidebar.team.white",
];

/// Values that follow the players on their own and cannot be set
const LIVE: [&str; 6] = ["health", "food", "air", "armor", "xp", "level"];
pub const CRITERIA: &[&str] = &[
    "dummy",
    "trigger",
    "deathCount",
    "playerKillCount",
    "totalKillCount",
    "health",
    "food",
    "air",
    "armor",
    "xp",
    "level",
];
/// An entity can carry this many tags.
const MAX_TAGS: usize = 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Objective {
    pub criterion: String,
    pub title: Nbt,
    /// Shown as hearts in the player list instead of as a number
    pub hearts: bool,
    /// What was saved along with it but has no meaning here
    rest: Compound,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Score {
    pub value: i32,
    /// `/trigger` is not allowed at the moment.
    pub locked: bool,
    rest: Compound,
}

/// What clients have to be told
#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    Added(String, Objective),
    Changed(String, Objective),
    Removed(String),
    Shown(usize, Option<String>),
    Score(String, String, i32),
    Reset(String, String),
}

#[derive(Default)]
pub struct Board {
    objectives: BTreeMap<String, Objective>,
    /// By holder and then by objective. Holders are names of players, IDs of entities or made up.
    scores: BTreeMap<String, BTreeMap<String, Score>>,
    shown: [Option<String>; SLOTS.len()],
    /// Teams have no meaning here yet, but must not be lost.
    teams: Option<Nbt>,
    /// Clients only know the objectives that are displayed somewhere.
    notes: Vec<Note>,
}

fn without(tag: &Compound, known: &[&str]) -> Compound {
    let mut out = tag.clone();
    out.0.retain(|(key, _)| !known.contains(&key.as_str()));
    out
}

impl Board {
    pub fn load(tag: &Compound) -> Self {
        let mut out = Self { teams: tag.get("Teams").cloned(), ..Self::default() };
        let list = |key: &str| tag.list(key).unwrap_or_default().iter().filter_map(Nbt::as_compound);
        for entry in list("Objectives") {
            let Some(name) = entry.string("Name") else { continue };
            let objective = Objective {
                criterion: entry.string("CriteriaName").unwrap_or("dummy").to_owned(),
                title: entry.get("DisplayName").cloned().unwrap_or_else(|| name.into()),
                hearts: entry.string("RenderType") == Some("hearts"),
                rest: without(entry, &["Name", "CriteriaName", "DisplayName", "RenderType"]),
            };
            out.objectives.insert(name.to_owned(), objective);
        }
        for entry in list("PlayerScores") {
            let (Some(holder), Some(name)) = (entry.string("Name"), entry.string("Objective")) else { continue };
            if !out.objectives.contains_key(name) {
                continue;
            }
            let score = Score {
                value: entry.int("Score").unwrap_or(0) as i32,
                locked: entry.int("Locked").unwrap_or(0) != 0,
                rest: without(entry, &["Name", "Objective", "Score", "Locked"]),
            };
            out.scores.entry(holder.to_owned()).or_default().insert(name.to_owned(), score);
        }
        for (slot, name) in tag.compound("DisplaySlots").into_iter().flat_map(|slots| &slots.0) {
            if let Some(index) = SLOTS.iter().position(|known| known == slot)
                && let Nbt::String(name) = name
                && out.objectives.contains_key(name.as_str())
            {
                out.shown[index] = Some(name.to_string());
            }
        }
        out
    }

    pub fn save(&self) -> Compound {
        let objectives = self.objectives.iter().map(|(name, objective)| {
            let render = if objective.hearts { "hearts" } else { "integer" };
            let tag = objective.rest.clone().with("Name", name.as_str());
            let tag = tag.with("CriteriaName", objective.criterion.as_str()).with("RenderType", render);
            Nbt::from(tag.with("DisplayName", objective.title.clone()))
        });
        let scores = self.scores.iter().flat_map(|(holder, scores)| {
            scores.iter().map(move |(name, score)| {
                let tag = score.rest.clone().with("Name", holder.as_str()).with("Objective", name.as_str());
                Nbt::from(tag.with("Score", score.value).with("Locked", score.locked))
            })
        });
        let mut shown = Compound::new();
        for (slot, name) in SLOTS.iter().zip(&self.shown) {
            if let Some(name) = name {
                shown.put(slot, name.as_str());
            }
        }
        let mut out = Compound::new()
            .with("Objectives", objectives.collect::<Vec<_>>())
            .with("PlayerScores", scores.collect::<Vec<_>>())
            .with("DisplaySlots", shown);
        if let Some(teams) = &self.teams {
            out.put("Teams", teams.clone());
        }
        out
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.objectives.keys().map(String::as_str)
    }

    pub fn objective(&self, name: &str) -> Result<&Objective, String> {
        self.objectives.get(name).ok_or_else(|| format!("Unknown objective: {name}"))
    }

    /// Like [`Self::objective`], but only if its scores can be changed.
    pub fn writable(&self, name: &str) -> Result<&Objective, String> {
        let objective = self.objective(name)?;
        if LIVE.contains(&objective.criterion.as_str()) {
            return Err(format!("The scores of {name} cannot be changed"));
        }
        Ok(objective)
    }

    fn visible(&self, name: &str) -> bool {
        self.shown.iter().flatten().any(|shown| shown == name)
    }

    pub fn add(&mut self, name: &str, criterion: &str, title: Nbt) -> Result<(), String> {
        if self.objectives.contains_key(name) {
            return Err(format!("There already is an objective {name}"));
        }
        let hearts = criterion == "health";
        let objective = Objective { criterion: criterion.to_owned(), title, hearts, rest: Compound::new() };
        self.objectives.insert(name.to_owned(), objective);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        self.objective(name)?;
        if self.visible(name) {
            self.notes.push(Note::Removed(name.to_owned()));
        }
        self.objectives.remove(name);
        self.shown.iter_mut().filter(|shown| shown.as_deref() == Some(name)).for_each(|shown| *shown = None);
        self.scores.values_mut().for_each(|scores| _ = scores.remove(name));
        self.scores.retain(|_, scores| !scores.is_empty());
        Ok(())
    }

    pub fn change(&mut self, name: &str, change: impl FnOnce(&mut Objective)) -> Result<(), String> {
        self.objective(name)?;
        let visible = self.visible(name);
        if let Some(objective) = self.objectives.get_mut(name) {
            change(objective);
            if visible {
                self.notes.push(Note::Changed(name.to_owned(), objective.clone()));
            }
        }
        Ok(())
    }

    /// Displays an objective at a place, or nothing.
    pub fn show(&mut self, slot: usize, name: Option<&str>) -> Result<(), String> {
        if self.shown[slot].as_deref() == name {
            return Err("Nothing changes, that is already displayed there".into());
        }
        if let Some(name) = name {
            self.objective(name)?;
            if !self.visible(name) {
                self.notes.extend(self.introduction(name));
            }
        }
        let old = std::mem::replace(&mut self.shown[slot], name.map(str::to_owned));
        self.notes.push(Note::Shown(slot, name.map(str::to_owned)));
        if let Some(old) = old.filter(|old| !self.visible(old)) {
            self.notes.push(Note::Removed(old));
        }
        Ok(())
    }

    /// An objective with all its scores
    fn introduction(&self, name: &str) -> Vec<Note> {
        let Some(objective) = self.objectives.get(name) else { return Vec::new() };
        let scores = self.scores.iter().filter_map(|(holder, scores)| Some((holder, scores.get(name)?)));
        let scores = scores.map(|(holder, score)| Note::Score(holder.clone(), name.to_owned(), score.value));
        std::iter::once(Note::Added(name.to_owned(), objective.clone())).chain(scores).collect()
    }

    /// Everything a new client has to know
    pub fn overview(&self) -> Vec<Note> {
        let visible = self.names().filter(|name| self.visible(name));
        let mut out: Vec<Note> = visible.flat_map(|name| self.introduction(name)).collect();
        let shown = self.shown.iter().enumerate().filter(|(_, name)| name.is_some());
        out.extend(shown.map(|(slot, name)| Note::Shown(slot, name.clone())));
        out
    }

    pub fn take_notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes)
    }

    pub fn score(&self, holder: &str, name: &str) -> Option<&Score> {
        self.scores.get(holder)?.get(name)
    }

    pub fn value(&self, holder: &str, name: &str) -> Option<i32> {
        self.score(holder, name).map(|score| score.value)
    }

    /// Everyone who has any score
    pub fn holders(&self) -> Vec<String> {
        self.scores.keys().cloned().collect()
    }

    fn entry(&mut self, holder: &str, name: &str) -> (bool, &mut Score) {
        let scores = self.scores.entry(holder.to_owned()).or_default();
        let fresh = !scores.contains_key(name);
        let new = || Score { value: 0, locked: true, rest: Compound::new() };
        (fresh, scores.entry(name.to_owned()).or_insert_with(new))
    }

    /// Sets a score. The objective has to exist.
    pub fn set(&mut self, holder: &str, name: &str, value: i32) {
        if self.value(holder, name) == Some(value) || !self.objectives.contains_key(name) {
            return;
        }
        self.entry(holder, name).1.value = value;
        if self.visible(name) {
            self.notes.push(Note::Score(holder.to_owned(), name.to_owned(), value));
        }
    }

    /// Allows or forbids `/trigger`.
    pub fn lock(&mut self, holder: &str, name: &str, locked: bool) {
        let (fresh, score) = self.entry(holder, name);
        score.locked = locked;
        let value = score.value;
        if fresh && self.visible(name) {
            self.notes.push(Note::Score(holder.to_owned(), name.to_owned(), value));
        }
    }

    /// Deletes a score, or all of them.
    pub fn reset(&mut self, holder: &str, name: Option<&str>) {
        let Some(scores) = self.scores.get_mut(holder) else { return };
        let gone: Vec<String> = match name {
            Some(name) => scores.remove(name).map(|_| name.to_owned()).into_iter().collect(),
            None => std::mem::take(scores).into_keys().collect(),
        };
        if scores.is_empty() {
            self.scores.remove(holder);
        }
        for name in gone {
            if self.visible(&name) {
                self.notes.push(Note::Reset(holder.to_owned(), name));
            }
        }
    }

    fn following(&self, criterion: &str) -> Vec<String> {
        let fits = self.objectives.iter().filter(|(_, objective)| objective.criterion == criterion);
        fits.map(|(name, _)| name.clone()).collect()
    }

    /// Counts an event such as a death.
    pub fn tally(&mut self, holder: &str, criterion: &str) {
        for name in self.following(criterion) {
            let value = self.value(holder, &name).unwrap_or(0);
            self.set(holder, &name, value.wrapping_add(1));
        }
    }

    fn is_idle(&self) -> bool {
        self.objectives.is_empty()
    }
}

/// Reads a text with color codes, or a formatted one as JSON.
fn read_title(text: &str) -> Result<Nbt, String> {
    if !text.starts_with(['{', '[', '"']) {
        return Ok(Text::legacy(text).to_nbt());
    }
    fn convert(value: serde_json::Value) -> Nbt {
        match value {
            serde_json::Value::Null => Nbt::from(""),
            serde_json::Value::Bool(on) => Nbt::from(on),
            serde_json::Value::Number(number) => match number.as_i64().and_then(|n| i32::try_from(n).ok()) {
                Some(number) => Nbt::from(number),
                None => Nbt::Double(number.as_f64().unwrap_or(0.0)),
            },
            serde_json::Value::String(text) => Nbt::from(text.as_str()),
            serde_json::Value::Array(list) => Nbt::from(list.into_iter().map(convert).collect::<Vec<_>>()),
            serde_json::Value::Object(map) => {
                Nbt::from(map.into_iter().fold(Compound::new(), |tag, (key, value)| tag.with(&key, convert(value))))
            }
        }
    }
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("That is not valid JSON: {e}"))?;
    let usable = match &value {
        serde_json::Value::Object(map) => {
            ["text", "translate", "keybind", "selector"].iter().any(|k| map.contains_key(*k))
        }
        serde_json::Value::Array(list) => !list.is_empty(),
        value => value.is_string(),
    };
    if usable { Ok(convert(value)) } else { Err("That is not a formatted text".into()) }
}

/// Computes `a <operation> b`. The second value is the new one of `b`.
fn operate(operation: &str, a: i32, b: i32) -> Result<(i32, i32), String> {
    let zero = || "Division by zero".to_owned();
    // Rounds down, also for negative numbers
    let floor = |a: i32, b: i32| {
        let (part, rest) = (a.wrapping_div(b), a.wrapping_rem(b));
        if rest != 0 && (rest < 0) != (b < 0) { (part - 1, rest + b) } else { (part, rest) }
    };
    Ok(match operation {
        "=" => (b, b),
        "+=" => (a.wrapping_add(b), b),
        "-=" => (a.wrapping_sub(b), b),
        "*=" => (a.wrapping_mul(b), b),
        "/=" | "%=" if b == 0 => return Err(zero()),
        "/=" => (floor(a, b).0, b),
        "%=" => (floor(a, b).1, b),
        "<" => (a.min(b), b),
        ">" => (a.max(b), b),
        "><" => (b, a),
        _ => return Err(format!("Unknown operation: {operation}")),
    })
}

const OPERATIONS: Arg = Arg::Choice(&["=", "+=", "-=", "*=", "/=", "%=", "<", ">", "><"]);

/// What `/scoreboard` expects after these words
pub fn expected(words: &[&str]) -> Arg {
    let args: &[Arg] = match words {
        [] => return Arg::Choice(&["objectives", "players"]),
        ["objectives"] => return Arg::Choice(&["add", "list", "modify", "remove", "setdisplay"]),
        ["players"] => {
            return Arg::Choice(&["add", "enable", "get", "list", "operation", "remove", "reset", "set"]);
        }
        ["objectives", "add", ..] => &[Arg::Any, Arg::Choice(CRITERIA)],
        ["objectives", "remove", ..] => &[Arg::Objective],
        ["objectives", "setdisplay", ..] => &[Arg::Choice(SLOTS), Arg::Objective],
        ["objectives", "modify", _, "rendertype", ..] => {
            &[Arg::Objective, Arg::Any, Arg::Choice(&["hearts", "integer"])]
        }
        ["objectives", "modify", ..] => &[Arg::Objective, Arg::Choice(&["displayname", "rendertype"])],
        ["players", "operation", ..] => &[Arg::Target, Arg::Objective, OPERATIONS, Arg::Target, Arg::Objective],
        ["players", ..] => &[Arg::Target, Arg::Objective],
        _ => &[],
    };
    args.get(words.len().wrapping_sub(2)).copied().unwrap_or(Arg::Any)
}

const USAGE: &str = "Usage: /scoreboard objectives <list|add|remove|setdisplay|modify> … or \
                     players <list|get|set|add|remove|reset|enable|operation> …";

impl Server {
    // ---- Upkeep -------------------------------------------------------------------------

    fn send_notes(&mut self, notes: &[Note], fits: impl Fn(Pid, bool) -> bool) {
        for packet in notes.iter().map(packets::board) {
            for (pid, player) in self.players.iter_mut() {
                if fits(pid, player.board) {
                    player.out.send(packet.clone());
                }
            }
        }
    }

    /// Tells everyone what has changed.
    pub fn publish_board(&mut self) {
        let notes = self.board.take_notes();
        self.send_notes(&notes, |_, informed| informed);
    }

    /// A new player gets everything that is displayed.
    pub fn send_board(&mut self, pid: Pid) {
        self.publish_board();
        let notes = self.board.overview();
        self.send_notes(&notes, |other, _| other == pid);
        self.players[pid].board = true;
    }

    /// Keeps the scores up to date that follow the players on their own.
    pub fn follow_players(&mut self) {
        if self.board.is_idle() {
            return;
        }
        for (index, criterion) in LIVE.iter().enumerate() {
            let names = self.board.following(criterion);
            if names.is_empty() {
                continue;
            }
            for (_, player) in self.players.iter() {
                let value = match index {
                    0 => (player.health + player.absorption).ceil() as i32,
                    1 => player.food,
                    2 => player.air,
                    3 => player.armor_points(self.data).0.floor() as i32,
                    4 => player.xp_total,
                    _ => player.xp_level,
                };
                names.iter().for_each(|name| self.board.set(player.name(), name, value));
            }
        }
    }

    /// Someone was killed by a player.
    pub fn count_kill(&mut self, killer: Pid, of_player: bool) {
        let Some(killer) = self.players.get(killer) else { return };
        self.board.tally(killer.name(), "totalKillCount");
        if of_player {
            self.board.tally(killer.name(), "playerKillCount");
        }
    }

    // ---- Holders ------------------------------------------------------------------------

    /// Name under which scores are kept
    pub fn holder(&self, found: Found) -> String {
        match found {
            Found::Player(pid) => self.players.get(pid).map_or_else(String::new, |player| player.name().to_owned()),
            Found::Entity(index) => self.entities.get(index).map_or_else(String::new, |entity| entity.uuid.to_string()),
        }
    }

    /// Holders of scores for a selector, `*` or any name
    pub fn holders(&mut self, source: &Source, text: &str) -> Result<Vec<String>, String> {
        let found = match text {
            "*" => self.board.holders(),
            _ if text.starts_with('@') => {
                self.select(source, text)?.into_iter().map(|found| self.holder(found)).collect()
            }
            _ => vec![text.to_owned()],
        };
        if found.is_empty() { Err("Nothing was found".into()) } else { Ok(found) }
    }

    /// Exactly one holder
    pub fn single_holder(&mut self, source: &Source, text: &str) -> Result<String, String> {
        match &self.holders(source, text)?[..] {
            [one] if text != "*" => Ok(one.clone()),
            _ => Err(format!("{text} may only stand for a single one here")),
        }
    }

    // ---- Commands -----------------------------------------------------------------------

    pub fn cmd_scoreboard(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        match args.words[..] {
            ["objectives", ref rest @ ..] => self.edit_objectives(from, rest, args),
            ["players", ref rest @ ..] => self.edit_scores(from, rest),
            _ => Err(USAGE.into()),
        }
    }

    fn edit_objectives(&mut self, from: &Source, words: &[&str], args: &Args<'_>) -> Result<(), String> {
        let answer = match *words {
            ["list"] => {
                let names: Vec<&str> = self.board.names().collect();
                self.outcome = names.len() as i32;
                format!("{}: {}", count(names.len(), "objective", "objectives"), names.join(", "))
            }
            ["add", name, criterion, ..] => {
                if !CRITERIA.contains(&criterion) {
                    return Err(format!("The criterion `{criterion}` does not exist here"));
                }
                let title = args.rest(4);
                let title = if title.is_empty() { Nbt::from(name) } else { read_title(title)? };
                self.board.add(name, criterion, title)?;
                self.outcome = self.board.names().count() as i32;
                format!("Created the objective {name}")
            }
            ["remove", name] => {
                self.board.remove(name)?;
                self.outcome = self.board.names().count() as i32;
                format!("Removed the objective {name}")
            }
            ["setdisplay", slot, ref name @ ..] if name.len() < 2 => {
                let index = SLOTS.iter().position(|known| *known == slot);
                let index = index.ok_or_else(|| format!("Unknown place for a display: {slot}"))?;
                self.board.show(index, name.first().copied())?;
                self.outcome = 0;
                match name.first() {
                    Some(name) => format!("{name} is now displayed in {slot}"),
                    None => format!("Nothing is displayed in {slot} any more"),
                }
            }
            ["modify", name, "displayname", _, ..] => {
                let title = read_title(args.rest(4))?;
                self.outcome = 0;
                self.board.change(name, |objective| objective.title = title)?;
                format!("Changed the title of {name}")
            }
            ["modify", name, "rendertype", kind @ ("hearts" | "integer")] => {
                self.outcome = 0;
                self.board.change(name, |objective| objective.hearts = kind == "hearts")?;
                format!("{name} is now displayed as {kind}")
            }
            _ => return Err(USAGE.into()),
        };
        self.reply(from, answer);
        Ok(())
    }

    fn edit_scores(&mut self, from: &Source, words: &[&str]) -> Result<(), String> {
        let listed = |holders: &[String]| match holders {
            [one] => one.clone(),
            many => count(many.len(), "holder", "holders"),
        };
        let answer = match *words {
            ["list"] => {
                let holders = self.board.holders();
                self.outcome = holders.len() as i32;
                format!("{} with scores: {}", count(holders.len(), "holder", "holders"), holders.join(", "))
            }
            ["list", who] => {
                let who = self.single_holder(from, who)?;
                let names = self.board.names().filter_map(|name| Some((name, self.board.value(&who, name)?)));
                let scores: Vec<String> = names.map(|(name, value)| format!("{name} = {value}")).collect();
                self.outcome = scores.len() as i32;
                format!("{who} has {}: {}", count(scores.len(), "score", "scores"), scores.join(", "))
            }
            ["get", who, name] => {
                let who = self.single_holder(from, who)?;
                self.board.objective(name)?;
                let value = self.board.value(&who, name).ok_or_else(|| format!("{who} has no score for {name}"))?;
                self.outcome = value;
                format!("{who} has {value} [{name}]")
            }
            [action @ ("set" | "add" | "remove"), who, name, amount] => {
                let amount: i32 = number(amount)?;
                self.board.writable(name)?;
                if action != "set" && amount < 0 {
                    return Err("The amount must not be negative".into());
                }
                let holders = self.holders(from, who)?;
                let mut sum = 0_i32;
                for holder in &holders {
                    let old = self.board.value(holder, name).unwrap_or(0);
                    let value = match action {
                        "set" => amount,
                        "add" => old.wrapping_add(amount),
                        _ => old.wrapping_sub(amount),
                    };
                    self.board.set(holder, name, value);
                    sum = sum.wrapping_add(value);
                }
                self.outcome = sum;
                match (&holders[..], action) {
                    ([one], _) => format!("{one} now has {sum} [{name}]"),
                    (_, "set") => format!("{} now have {amount} [{name}]", listed(&holders)),
                    _ => format!("Changed {name} for {}", listed(&holders)),
                }
            }
            ["reset", who, ref name @ ..] if name.len() < 2 => {
                if let Some(name) = name.first() {
                    self.board.objective(name)?;
                }
                let holders = self.holders(from, who)?;
                holders.iter().for_each(|holder| self.board.reset(holder, name.first().copied()));
                self.outcome = holders.len() as i32;
                format!("Reset {} for {}", name.first().unwrap_or(&"all scores"), listed(&holders))
            }
            ["enable", who, name] => {
                if self.board.objective(name)?.criterion != "trigger" {
                    return Err("Only objectives with the criterion trigger can be enabled".into());
                }
                let mut holders = self.holders(from, who)?;
                holders.retain(|holder| self.board.score(holder, name).is_none_or(|score| score.locked));
                if holders.is_empty() {
                    return Err("Nothing changes, the trigger is already enabled".into());
                }
                holders.iter().for_each(|holder| self.board.lock(holder, name, false));
                self.outcome = holders.len() as i32;
                format!("Enabled the trigger {name} for {}", listed(&holders))
            }
            ["operation", who, name, operation, whose, other] => {
                self.board.writable(name)?;
                self.board.objective(other)?;
                if operation == "><" {
                    self.board.writable(other)?;
                }
                let (holders, sources) = (self.holders(from, who)?, self.holders(from, whose)?);
                let mut sum = 0_i32;
                for holder in &holders {
                    for source in &sources {
                        let a = self.board.value(holder, name).unwrap_or(0);
                        let b = self.board.value(source, other).unwrap_or(0);
                        let (new, back) = operate(operation, a, b)?;
                        // Both exist afterwards, whether they did before or not.
                        self.board.set(source, other, back);
                        self.board.set(holder, name, new);
                    }
                    sum = sum.wrapping_add(self.board.value(holder, name).unwrap_or(0));
                }
                self.outcome = sum;
                match &holders[..] {
                    [one] => format!("{one} now has {sum} [{name}]"),
                    _ => format!("Changed {name} for {}", listed(&holders)),
                }
            }
            _ => return Err(USAGE.into()),
        };
        self.reply(from, answer);
        Ok(())
    }

    pub fn cmd_trigger(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        let pid = self.caller(from).ok_or("Only players can do that")?;
        let name = args.get(0).ok_or("Usage: /trigger <objective> [add|set <value>]")?;
        if self.board.objective(name)?.criterion != "trigger" {
            return Err(format!("{name} is not a trigger"));
        }
        let holder = self.players[pid].name().to_owned();
        let score = self.board.score(&holder, name).filter(|score| !score.locked);
        let old = score.ok_or("You cannot use this trigger at the moment")?.value;
        let value = match args.words[1..] {
            [] => old.wrapping_add(1),
            ["add", amount] => old.wrapping_add(number(amount)?),
            ["set", amount] => number(amount)?,
            _ => return Err("Usage: /trigger <objective> [add|set <value>]".into()),
        };
        self.board.lock(&holder, name, true);
        self.board.set(&holder, name, value);
        self.outcome = value;
        let title = self.board.objective(name).ok().and_then(|objective| plain_text(&objective.title));
        self.reply(from, format!("Triggered {}: {value}", title.unwrap_or_default()));
        Ok(())
    }

    /// Tags of a player or an entity
    pub fn tags(&self, found: Found) -> &[String] {
        match found {
            Found::Player(pid) => self.players.get(pid).map_or(&[], |player| &player.tags),
            Found::Entity(index) => self.entities.get(index).map_or(&[], |entity| &entity.tags),
        }
    }

    fn tags_mut(&mut self, found: Found) -> Option<&mut Vec<String>> {
        match found {
            Found::Player(pid) => self.players.get_mut(pid).map(|player| &mut player.tags),
            Found::Entity(index) => {
                let entity = self.entities.get_mut(index)?;
                self.world.touch(entity.cell);
                Some(&mut entity.tags)
            }
        }
    }

    pub fn cmd_tag(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        const USAGE: &str = "Usage: /tag <who> <add|remove> <tag> or /tag <who> list";
        let who = self.find_all(from, args.get(0).ok_or(USAGE)?)?;
        if who.is_empty() {
            return Err("Nothing was found".into());
        }
        let names = self.described(&who);
        let answer = match args.words[1..] {
            ["list"] => {
                let mut all: Vec<&str> = who.iter().flat_map(|found| self.tags(*found)).map(String::as_str).collect();
                all.sort_unstable();
                all.dedup();
                let answer = format!("{names}: {} {}", count(all.len(), "tag", "tags"), all.join(", "));
                self.outcome = all.len() as i32;
                answer
            }
            [action @ ("add" | "remove"), tag] => {
                let mut changed = 0;
                for found in who {
                    let Some(tags) = self.tags_mut(found) else { continue };
                    let place = tags.iter().position(|known| known == tag);
                    match (action, place) {
                        ("add", None) if tags.len() < MAX_TAGS => tags.push(tag.to_owned()),
                        ("remove", Some(place)) => _ = tags.remove(place),
                        _ => continue,
                    }
                    changed += 1;
                }
                if changed == 0 {
                    let state = if action == "add" { "already there or there are too many" } else { "not there" };
                    return Err(format!("Nothing changes, the tag is {state}"));
                }
                self.outcome = changed;
                if action == "add" {
                    format!("Added the tag {tag} to {names}")
                } else {
                    format!("Removed the tag {tag} from {names}")
                }
            }
            _ => return Err(USAGE.into()),
        };
        self.reply(from, answer);
        Ok(())
    }
}

/// Tags in saved form
pub fn tags_to_nbt(tags: &[String]) -> Vec<Nbt> {
    tags.iter().map(|tag| Nbt::from(tag.as_str())).collect()
}

pub fn tags_from_nbt(tag: &Compound) -> Vec<String> {
    let text = |tag: &Nbt| if let Nbt::String(text) = tag { Some(text.to_string()) } else { None };
    tag.list("Tags").unwrap_or_default().iter().filter_map(text).take(MAX_TAGS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        let mut board = Board::default();
        board.add("kills", "playerKillCount", "Kills".into()).unwrap();
        board.add("coins", "dummy", "Coins".into()).unwrap();
        board
    }

    #[test]
    fn operations_round_down_and_overflow_quietly() {
        let new = |operation, a, b| operate(operation, a, b).map(|(a, _)| a);
        assert_eq!((new("/=", -7, 2), new("%=", -7, 2)), (Ok(-4), Ok(1)));
        assert_eq!((new("/=", 7, -2), new("%=", 7, -2)), (Ok(-4), Ok(-1)));
        assert_eq!((new("/=", i32::MIN, -1), new("%=", i32::MIN, -1)), (Ok(i32::MIN), Ok(0)));
        assert_eq!((new("+=", i32::MAX, 1), new("<", 3, 2), new(">", 3, 2)), (Ok(i32::MIN), Ok(2), Ok(3)));
        assert_eq!(operate("><", 1, 2), Ok((2, 1)));
        assert!(operate("/=", 1, 0).is_err() && operate("%=", 1, 0).is_err() && operate("^", 1, 1).is_err());
    }

    #[test]
    fn clients_only_hear_of_what_is_displayed() {
        let mut board = board();
        board.set("Anna", "kills", 2);
        assert!(board.take_notes().is_empty() && board.overview().is_empty());
        board.show(1, Some("kills")).unwrap();
        let notes = board.take_notes();
        assert!(matches!(&notes[..], [Note::Added(..), Note::Score(_, _, 2), Note::Shown(1, Some(_))]), "{notes:?}");
        assert_eq!(board.overview(), notes);
        board.tally("Anna", "playerKillCount");
        board.set("Anna", "kills", 3);
        board.set("Anna", "coins", 5);
        assert_eq!(board.take_notes(), [Note::Score("Anna".into(), "kills".into(), 3)]);
        // In two places at once, it stays known until it is gone from both.
        board.show(0, Some("kills")).unwrap();
        board.show(1, Some("coins")).unwrap();
        let notes = board.take_notes();
        assert!(!notes.contains(&Note::Removed("kills".into())), "{notes:?}");
        board.show(0, None).unwrap();
        assert_eq!(board.take_notes(), [Note::Shown(0, None), Note::Removed("kills".into())]);
        board.reset("Anna", None);
        assert_eq!(board.take_notes(), [Note::Reset("Anna".into(), "coins".into())]);
        board.remove("coins").unwrap();
        assert_eq!(board.take_notes(), [Note::Removed("coins".into())]);
        assert!(board.overview().is_empty() && board.show(1, Some("coins")).is_err());
    }

    #[test]
    fn everything_is_saved() {
        let mut board = board();
        board.set("Anna", "coins", -5);
        board.lock("Ben", "kills", false);
        board.show(2, Some("coins")).unwrap();
        let team = Nbt::from(vec![Nbt::from(Compound::new().with("Name", "red"))]);
        let saved = board.save().with("Teams", team);
        let back = Board::load(&saved);
        assert_eq!(back.save(), saved);
        assert_eq!(
            (back.value("Anna", "coins"), back.score("Ben", "kills").map(|s| s.locked)),
            (Some(-5), Some(false))
        );
        assert_eq!(back.shown[2].as_deref(), Some("coins"));
    }

    #[test]
    fn titles_may_be_formatted() {
        assert_eq!(plain_text(&read_title("&6Many coins").unwrap()).as_deref(), Some("Many coins"));
        assert_eq!(plain_text(&read_title(r#"{"text":"Coins","color":"gold"}"#).unwrap()).as_deref(), Some("Coins"));
        assert!(read_title("{text}").is_err() && read_title(r#"{"color":"gold"}"#).is_err());
    }
}
