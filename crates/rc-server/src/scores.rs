//! Scoreboards: objectives, the scores of players and entities, and where they are displayed. Plus tags.

use std::collections::BTreeMap;
use std::sync::Arc;

use rc_data::short;
use rc_protocol::{Compound, Nbt, Text, Uuid, snbt};
use rc_world::item::plain_text;
use rustc_hash::FxHashMap;

use crate::commands::{Arg, Args, Source, count, number};
use crate::entity::Kind;
use crate::packets;
use crate::selectors::{Found, Target};
use crate::server::Server;
use crate::stats::Criterion;
use crate::teams::{TeamNote, Teams};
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

/// An entity can carry this many tags.
const MAX_TAGS: usize = 1024;

/// How a number is displayed
#[derive(Clone, Debug, PartialEq)]
pub enum Format {
    Blank,
    Styled(Compound),
    /// Always this text
    Fixed(Nbt),
}

impl Format {
    fn load(tag: &Compound) -> Option<Self> {
        Some(match short(tag.string("type")?) {
            "blank" => Self::Blank,
            "styled" => {
                let mut style = tag.clone();
                style.take("type");
                Self::Styled(style)
            }
            "fixed" => Self::Fixed(tag.get("value")?.clone()),
            _ => return None,
        })
    }

    fn save(&self) -> Compound {
        match self {
            Self::Blank => Compound::new().with("type", "minecraft:blank"),
            Self::Styled(style) => style.clone().with("type", "minecraft:styled"),
            Self::Fixed(text) => Compound::new().with("type", "minecraft:fixed").with("value", text.clone()),
        }
    }

    /// Reads the words of a command. Nothing at all means the usual display.
    fn read(words: &[&str]) -> Result<Option<Self>, String> {
        Ok(Some(match *words {
            [] => return Ok(None),
            ["blank"] => Self::Blank,
            ["fixed", text] => Self::Fixed(read_title(text)?),
            ["styled", style] => match snbt::parse(style)? {
                Nbt::Compound(style) => Self::Styled(style),
                _ => return Err("A style is written in braces, such as {color:red}".into()),
            },
            _ => return Err("A number format is blank, fixed <text> or styled <style>".into()),
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Objective {
    pub criterion: Criterion,
    pub title: Nbt,
    /// Shown as hearts in the player list instead of as a number
    pub hearts: bool,
    pub format: Option<Format>,
    /// Every new score takes over the name its holder is displayed with.
    named: bool,
    /// Displayed at this many places
    shown: u8,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Extra {
    /// Shown instead of the holder
    label: Option<Nbt>,
    format: Option<Format>,
}

/// There can be very many of these, so they stay small.
#[derive(Clone, Debug, PartialEq)]
pub struct Score {
    objective: Arc<str>,
    pub value: i32,
    /// `/trigger` is not allowed at the moment.
    pub locked: bool,
    /// Where the note about the last change is, counted from 1
    note: u32,
    extra: Option<Box<Extra>>,
}

impl Score {
    fn new(objective: Arc<str>) -> Self {
        Self { objective, value: 0, locked: true, note: 0, extra: None }
    }

    fn change_extra(&mut self, change: impl FnOnce(&mut Extra)) {
        let mut extra = self.extra.take().unwrap_or_default();
        change(&mut extra);
        self.extra = Some(extra).filter(|extra| **extra != Extra::default());
    }
}

/// What clients have to be told
#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    Added(Arc<str>, Objective),
    Changed(Arc<str>, Objective),
    Removed(Arc<str>),
    Shown(usize, Option<Arc<str>>),
    Score { holder: Box<str>, objective: Arc<str>, value: i32, label: Option<Nbt>, format: Option<Format> },
    Reset(Box<str>, Arc<str>),
    Team(Arc<str>, TeamNote),
}

fn note(holder: &str, score: &Score) -> Note {
    let extra = score.extra.as_deref();
    Note::Score {
        holder: holder.into(),
        objective: score.objective.clone(),
        value: score.value,
        label: extra.and_then(|extra| extra.label.clone()),
        format: extra.and_then(|extra| extra.format.clone()),
    }
}

#[derive(Default)]
pub struct Board {
    objectives: BTreeMap<Arc<str>, Objective>,
    /// By holder. These are names of players, IDs of entities or made up.
    scores: FxHashMap<Box<str>, Vec<Score>>,
    shown: [Option<Arc<str>>; SLOTS.len()],
    pub teams: Teams,
    /// Objectives something in the game counts for
    watched: Vec<(Criterion, Arc<str>)>,
    /// Some of them belong to a statistic.
    pub counting: bool,
    /// Changes when values that follow the players have to be entered again
    pub era: u32,
    /// Clients only know the objectives that are displayed somewhere.
    notes: Vec<Note>,
    /// Notes before this one must not change any more, because something else has happened since.
    settled: usize,
    /// Scores whose holder still has to be looked up for a name
    unnamed: Vec<(Box<str>, Arc<str>)>,
}

impl Board {
    pub fn load(tag: &Compound) -> Self {
        let mut out = Self::default();
        let list = |key: &str| tag.list(key).unwrap_or_default().iter().filter_map(Nbt::as_compound);
        for entry in list("Objectives") {
            let Some(name) = entry.string("Name") else { continue };
            let objective = Objective {
                criterion: Criterion::parse(entry.string("CriteriaName").unwrap_or("dummy")),
                title: entry.get("DisplayName").cloned().unwrap_or_else(|| name.into()),
                hearts: entry.string("RenderType") == Some("hearts"),
                format: entry.compound("format").and_then(Format::load),
                named: entry.int("display_auto_update").unwrap_or(0) != 0,
                shown: 0,
            };
            out.objectives.insert(name.into(), objective);
        }
        for entry in list("PlayerScores") {
            let (Some(holder), Some(name)) = (entry.string("Name"), entry.string("Objective")) else { continue };
            let Some((name, _)) = out.objectives.get_key_value(name) else { continue };
            let mut score = Score::new(name.clone());
            score.value = entry.int("Score").unwrap_or(0) as i32;
            score.locked = entry.int("Locked").unwrap_or(0) != 0;
            score.change_extra(|extra| {
                extra.label = entry.get("display").cloned();
                extra.format = entry.compound("format").and_then(Format::load);
            });
            out.scores.entry(holder.into()).or_default().push(score);
        }
        for (slot, name) in tag.compound("DisplaySlots").into_iter().flat_map(|slots| &slots.0) {
            if let Some(index) = SLOTS.iter().position(|known| known == slot)
                && let Nbt::String(name) = name
                && let Some((name, _)) = out.objectives.get_key_value(name.as_str())
            {
                out.shown[index] = Some(name.clone());
            }
        }
        for name in out.shown.iter().flatten() {
            out.objectives.get_mut(name).into_iter().for_each(|objective| objective.shown += 1);
        }
        out.teams = Teams::load(tag.list("Teams").unwrap_or_default());
        out.watch();
        out
    }

    pub fn save(&self) -> Compound {
        let objectives = self.objectives.iter().map(|(name, objective)| {
            let mut tag = Compound::new()
                .with("Name", &**name)
                .with("CriteriaName", objective.criterion.name().as_str())
                .with("DisplayName", objective.title.clone())
                .with("RenderType", if objective.hearts { "hearts" } else { "integer" })
                .with("display_auto_update", objective.named);
            if let Some(format) = &objective.format {
                tag.put("format", format.save());
            }
            Nbt::from(tag)
        });
        let scores = self.holders().into_iter().flat_map(|holder| {
            self.scores[holder].iter().map(move |score| {
                let mut tag = Compound::new()
                    .with("Name", holder)
                    .with("Objective", &*score.objective)
                    .with("Score", score.value)
                    .with("Locked", score.locked);
                let extra = score.extra.as_deref();
                if let Some(label) = extra.and_then(|extra| extra.label.as_ref()) {
                    tag.put("display", label.clone());
                }
                if let Some(format) = extra.and_then(|extra| extra.format.as_ref()) {
                    tag.put("format", format.save());
                }
                Nbt::from(tag)
            })
        });
        let mut shown = Compound::new();
        for (slot, name) in SLOTS.iter().zip(&self.shown) {
            if let Some(name) = name {
                shown.put(slot, &**name);
            }
        }
        Compound::new()
            .with("Objectives", objectives.collect::<Vec<_>>())
            .with("PlayerScores", scores.collect::<Vec<_>>())
            .with("DisplaySlots", shown)
            .with("Teams", self.teams.save())
    }

    /// Notes which objectives wait for something to happen.
    fn watch(&mut self) {
        let active = self.objectives.iter().filter(|(_, objective)| objective.criterion.happens());
        self.watched = active.map(|(name, objective)| (objective.criterion, name.clone())).collect();
        self.counting = self.watched.iter().any(|(criterion, _)| criterion.is_statistic());
        self.era += 1;
    }

    #[inline]
    pub fn watches(&self, criterion: Criterion) -> bool {
        self.watched.iter().any(|(known, _)| *known == criterion)
    }

    /// Nobody has scores or is in a team.
    pub fn is_blank(&self) -> bool {
        self.scores.is_empty() && self.teams.is_blank()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.objectives.keys().map(|name| &**name)
    }

    pub fn objective(&self, name: &str) -> Result<&Objective, String> {
        self.objectives.get(name).ok_or_else(|| format!("Unknown objective: {name}"))
    }

    /// Like [`Self::objective`], but only if its scores can be changed.
    pub fn writable(&self, name: &str) -> Result<&Objective, String> {
        let objective = self.objective(name)?;
        if objective.criterion.follows().is_some() {
            return Err(format!("The scores of {name} cannot be changed"));
        }
        Ok(objective)
    }

    /// Notes something after which earlier notes have to stay as they are.
    pub fn tell(&mut self, note: Note) {
        self.notes.push(note);
        self.settled = self.notes.len();
    }

    pub fn add(&mut self, name: &str, criterion: Criterion, title: Nbt) -> Result<(), String> {
        if self.objectives.contains_key(name) {
            return Err(format!("There already is an objective {name}"));
        }
        let hearts = criterion == Criterion::Health;
        let objective = Objective { criterion, title, hearts, format: None, named: false, shown: 0 };
        self.objectives.insert(name.into(), objective);
        self.watch();
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        self.objective(name)?;
        if let Some((name, objective)) = self.objectives.remove_entry(name)
            && objective.shown > 0
        {
            self.tell(Note::Removed(name));
        }
        self.shown.iter_mut().filter(|shown| shown.as_deref() == Some(name)).for_each(|shown| *shown = None);
        self.scores.retain(|_, scores| {
            scores.retain(|score| *score.objective != *name);
            !scores.is_empty()
        });
        self.watch();
        Ok(())
    }

    pub fn change(&mut self, name: &str, change: impl FnOnce(&mut Objective)) -> Result<(), String> {
        self.objective(name)?;
        if let Some(objective) = self.objectives.get_mut(name) {
            change(objective);
            if objective.shown > 0 {
                let note = Note::Changed(name.into(), objective.clone());
                self.tell(note);
            }
        }
        Ok(())
    }

    /// Displays an objective at a place, or nothing.
    pub fn show(&mut self, slot: usize, name: Option<&str>) -> Result<(), String> {
        if self.shown[slot].as_deref() == name {
            return Err("Nothing changes, that is already displayed there".into());
        }
        let mut next = None;
        if let Some(name) = name {
            if self.objective(name)?.shown == 0 {
                let notes = self.introduction(name);
                self.notes.extend(notes);
            }
            next = self.objectives.get_key_value(name).map(|(name, _)| name.clone());
            self.objectives.get_mut(name).into_iter().for_each(|objective| objective.shown += 1);
        }
        let old = std::mem::replace(&mut self.shown[slot], next.clone());
        self.tell(Note::Shown(slot, next));
        if let Some(name) = old
            && let Some(objective) = self.objectives.get_mut(&name)
        {
            objective.shown -= 1;
            if objective.shown == 0 {
                self.tell(Note::Removed(name));
            }
        }
        Ok(())
    }

    /// An objective with all its scores
    fn introduction(&self, name: &str) -> Vec<Note> {
        let Some((name, objective)) = self.objectives.get_key_value(name) else { return Vec::new() };
        let scores = self.scores.iter().flat_map(|(holder, scores)| {
            scores.iter().filter(|score| score.objective == *name).map(move |score| note(holder, score))
        });
        std::iter::once(Note::Added(name.clone(), objective.clone())).chain(scores).collect()
    }

    /// Everything a new client has to know
    pub fn overview(&self) -> Vec<Note> {
        let mut out = self.teams.overview();
        let visible = self.objectives.iter().filter(|(_, objective)| objective.shown > 0);
        out.extend(visible.flat_map(|(name, _)| self.introduction(name)));
        let shown = self.shown.iter().enumerate().filter(|(_, name)| name.is_some());
        out.extend(shown.map(|(slot, name)| Note::Shown(slot, name.clone())));
        out
    }

    pub fn take_notes(&mut self) -> Vec<Note> {
        self.settled = 0;
        std::mem::take(&mut self.notes)
    }

    pub fn score(&self, holder: &str, name: &str) -> Option<&Score> {
        // Without this, every lookup on an empty board would still hash the name.
        if self.scores.is_empty() {
            return None;
        }
        self.scores.get(holder)?.iter().find(|score| *score.objective == *name)
    }

    pub fn value(&self, holder: &str, name: &str) -> Option<i32> {
        self.score(holder, name).map(|score| score.value)
    }

    /// Everyone who has any score, in alphabetical order
    pub fn holders(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.scores.keys().map(|holder| &**holder).collect();
        out.sort_unstable();
        out
    }

    /// Changes a score and creates it if necessary. Tells the clients if something they see is different then.
    fn edit(&mut self, holder: &str, name: &str, change: impl FnOnce(&mut Score) -> bool) {
        let Some((key, objective)) = self.objectives.get_key_value(name) else { return };
        if !self.scores.contains_key(holder) {
            self.scores.insert(holder.into(), Vec::new());
        }
        let Some(scores) = self.scores.get_mut(holder) else { return };
        let place = scores.iter().position(|score| score.objective == *key);
        let place = place.unwrap_or_else(|| {
            scores.reserve_exact(1);
            scores.push(Score::new(key.clone()));
            scores.len() - 1
        });
        let score = &mut scores[place];
        // A new one is news in any case.
        let fresh = score.note == 0 && score.value == 0 && score.extra.is_none();
        if !change(score) && !fresh || objective.shown == 0 {
            return;
        }
        // If it changes several times in a tick, only the last state matters.
        let known = (score.note as usize).checked_sub(1).filter(|at| *at >= self.settled);
        let known = known
            .and_then(|at| self.notes.get_mut(at))
            .filter(|known| matches!(known, Note::Score { holder: h, objective: o, .. } if **h == *holder && o == key));
        match known {
            Some(known) => *known = note(holder, score),
            None => {
                self.notes.push(note(holder, score));
                score.note = self.notes.len() as u32;
            }
        }
    }

    /// Sets a score. The objective has to exist.
    pub fn set(&mut self, holder: &str, name: &str, value: i32) {
        if let Some((key, objective)) = self.objectives.get_key_value(name)
            && objective.named
        {
            self.unnamed.push((holder.into(), key.clone()));
        }
        if self.value(holder, name) != Some(value) {
            self.edit(holder, name, |score| std::mem::replace(&mut score.value, value) != value);
        }
    }

    /// Allows or forbids `/trigger`.
    pub fn lock(&mut self, holder: &str, name: &str, locked: bool) {
        self.edit(holder, name, |score| {
            score.locked = locked;
            false
        });
    }

    /// Changes the name or the number format of a single score. It is created if it does not exist.
    fn decorate(&mut self, holder: &str, name: &str, change: impl FnOnce(&mut Extra)) {
        self.edit(holder, name, |score| {
            let before = score.extra.clone();
            score.change_extra(change);
            score.extra != before
        });
    }

    /// Deletes a score, or all of them.
    pub fn reset(&mut self, holder: &str, name: Option<&str>) {
        let Some(scores) = self.scores.get_mut(holder) else { return };
        let gone: Vec<Score> = match name {
            Some(name) => scores.extract_if(.., |score| *score.objective == *name).collect(),
            None => std::mem::take(scores),
        };
        if scores.is_empty() {
            self.scores.remove(holder);
        }
        for score in gone {
            if self.objectives.get(&score.objective).is_some_and(|objective| objective.shown > 0) {
                self.tell(Note::Reset(holder.into(), score.objective));
            }
        }
    }

    /// Counts an event such as a death.
    pub fn tally(&mut self, holder: &str, criterion: Criterion, amount: i32) {
        for index in 0..self.watched.len() {
            if self.watched[index].0 == criterion {
                let name = self.watched[index].1.clone();
                let value = self.value(holder, &name).unwrap_or(0);
                self.set(holder, &name, value.wrapping_add(amount));
            }
        }
    }

    /// Starts counting again from zero.
    pub fn restart(&mut self, holder: &str, criterion: Criterion) {
        for index in 0..self.watched.len() {
            if self.watched[index].0 == criterion {
                let name = self.watched[index].1.clone();
                self.set(holder, &name, 0);
            }
        }
    }
}

/// Reads a text with color codes, or a formatted one as the game writes it in commands.
pub fn read_title(text: &str) -> Result<Nbt, String> {
    fn usable(tag: &Nbt) -> bool {
        const KINDS: [&str; 7] = ["text", "translate", "keybind", "selector", "score", "nbt", "object"];
        match tag {
            Nbt::String(_) => true,
            Nbt::Compound(tag) => KINDS.iter().any(|kind| tag.get(kind).is_some()),
            Nbt::List(list) => !list.is_empty() && list.iter().all(usable),
            _ => false,
        }
    }
    if !text.starts_with(['{', '[', '"', '\'']) {
        return Ok(Text::legacy(text).to_nbt());
    }
    let tag = snbt::parse(text)?;
    if usable(&tag) { Ok(tag) } else { Err("That is not a formatted text".into()) }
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

const FORMATS: Arg = Arg::Choice(&["blank", "fixed", "styled"]);

/// What `/scoreboard` expects after these words
pub fn expected(words: &[&str]) -> Arg {
    const SWITCH: Arg = Arg::Choice(&["true", "false"]);
    let args: &[Arg] = match words {
        [] => return Arg::Choice(&["objectives", "players"]),
        ["objectives"] => return Arg::Choice(&["add", "list", "modify", "remove", "setdisplay"]),
        ["players"] => {
            return Arg::Choice(&["add", "display", "enable", "get", "list", "operation", "remove", "reset", "set"]);
        }
        ["objectives", "add", ..] => &[Arg::Any, Arg::Criterion],
        ["objectives", "remove", ..] => &[Arg::Objective],
        ["objectives", "setdisplay", ..] => &[Arg::Choice(SLOTS), Arg::Objective],
        ["objectives", "modify", _, "rendertype", ..] => {
            &[Arg::Objective, Arg::Any, Arg::Choice(&["hearts", "integer"])]
        }
        ["objectives", "modify", _, "numberformat", ..] => &[Arg::Objective, Arg::Any, FORMATS],
        ["objectives", "modify", _, "displayautoupdate", ..] => &[Arg::Objective, Arg::Any, SWITCH],
        ["objectives", "modify", ..] => {
            &[Arg::Objective, Arg::Choice(&["displayautoupdate", "displayname", "numberformat", "rendertype"])]
        }
        ["players", "operation", ..] => &[Arg::Target, Arg::Objective, OPERATIONS, Arg::Target, Arg::Objective],
        ["players", "display", "numberformat", ..] => &[Arg::Any, Arg::Target, Arg::Objective, FORMATS],
        ["players", "display", ..] => &[Arg::Choice(&["name", "numberformat"]), Arg::Target, Arg::Objective],
        ["players", ..] => &[Arg::Target, Arg::Objective],
        _ => &[],
    };
    args.get(words.len().wrapping_sub(2)).copied().unwrap_or(Arg::Any)
}

const USAGE: &str = "Usage: /scoreboard objectives <list|add|remove|setdisplay|modify> … or \
                     players <list|get|set|add|remove|reset|enable|operation|display> …";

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
        for (holder, name) in std::mem::take(&mut self.board.unnamed) {
            let label = self.label(&holder);
            if label.is_some() && self.board.score(&holder, &name).is_some() {
                self.board.decorate(&holder, &name, |extra| extra.label = label);
            }
        }
        if self.board.notes.is_empty() {
            return;
        }
        let notes = self.board.take_notes();
        self.send_notes(&notes, |_, informed| informed);
    }

    /// Name a holder of scores is displayed with. Made-up ones have none.
    fn label(&mut self, holder: &str) -> Option<Nbt> {
        if self.players.by_name(holder).is_some() {
            return Some(self.styled_name(holder).to_nbt());
        }
        let id = Uuid::parse(holder)?;
        let mut label = None;
        self.everywhere(|server| {
            if let Some((_, entity)) = server.entities.iter().find(|(_, entity)| entity.uuid == id) {
                let kind = || Text::translate(&format!("entity.minecraft.{}", server.kind_name(entity)), Vec::new());
                let given = if let Kind::Mob(mob) = &entity.kind { mob.name.clone() } else { None };
                label = Some(given.unwrap_or_else(|| kind().to_nbt()));
            }
        });
        label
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
        let wanted = self.board.watched.iter().filter_map(|(criterion, name)| Some((criterion.follows()?, name)));
        let wanted: Vec<(usize, Arc<str>)> = wanted.map(|(index, name)| (index, name.clone())).collect();
        if wanted.is_empty() {
            return;
        }
        let era = self.board.era;
        for (_, player) in self.players.iter_mut() {
            let now = [
                (player.health + player.absorption).ceil() as i32,
                player.food,
                player.air,
                // Only this one takes some effort.
                if wanted.iter().any(|(index, _)| *index == 3) {
                    player.armor_points(self.data).0.floor() as i32
                } else {
                    0
                },
                player.xp_total,
                player.xp_level,
            ];
            let known = std::mem::replace(&mut player.tracked, (era, now));
            if known == (era, now) {
                continue;
            }
            for (index, name) in &wanted {
                if known.0 != era || known.1[*index] != now[*index] {
                    self.board.set(player.name(), name, now[*index]);
                }
            }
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
        self.holders_of(source, &Target::parse(text)?)
    }

    pub fn holders_of(&mut self, source: &Source, target: &Target<'_>) -> Result<Vec<String>, String> {
        let found = match target {
            Target::Name("*") => self.board.holders().into_iter().map(str::to_owned).collect(),
            Target::Name(name) => vec![(*name).to_owned()],
            Target::Pick(wanted) => self.pick(source, wanted).into_iter().map(|found| self.holder(found)).collect(),
        };
        if found.is_empty() { Err("Nothing was found".into()) } else { Ok(found) }
    }

    /// Exactly one holder
    pub fn single_holder(&mut self, source: &Source, text: &str) -> Result<String, String> {
        self.holder_of(source, &Target::parse(text)?)
    }

    pub fn holder_of(&mut self, source: &Source, target: &Target<'_>) -> Result<String, String> {
        let mut found = self.holders_of(source, target)?;
        match found.pop() {
            Some(one) if found.is_empty() && *target != Target::Name("*") => Ok(one),
            _ => Err("Only a single holder is allowed here".into()),
        }
    }

    // ---- Commands -----------------------------------------------------------------------

    pub fn cmd_scoreboard(&mut self, from: &mut Source, args: &Args<'_>) -> Result<(), String> {
        match args.words[..] {
            ["objectives", ref rest @ ..] => self.edit_objectives(from, rest, args),
            ["players", ref rest @ ..] => self.edit_scores(from, rest, args),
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
                let criterion = Criterion::known(criterion)
                    .ok_or_else(|| format!("The criterion `{criterion}` does not exist here"))?;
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
            ["modify", name, "numberformat", ref format @ ..] => {
                let format = Format::read(format)?;
                self.outcome = 0;
                let cleared = format.is_none();
                self.board.change(name, |objective| objective.format = format)?;
                format!("{} the number format of {name}", if cleared { "Cleared" } else { "Changed" })
            }
            ["modify", name, "displayautoupdate", on @ ("true" | "false")] => {
                self.outcome = 0;
                let on = on == "true";
                self.board.change(name, |objective| objective.named = on)?;
                format!("Names in {name} are {} updated automatically", if on { "now" } else { "no longer" })
            }
            _ => return Err(USAGE.into()),
        };
        self.reply(from, answer);
        Ok(())
    }

    fn edit_scores(&mut self, from: &Source, words: &[&str], args: &Args<'_>) -> Result<(), String> {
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
                if self.board.objective(name)?.criterion != Criterion::Trigger {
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
            ["display", "name", who, name, ref label @ ..] => {
                self.board.objective(name)?;
                let label = if label.is_empty() { None } else { Some(read_title(args.rest(5))?) };
                let holders = self.holders(from, who)?;
                for holder in &holders {
                    self.board.decorate(holder, name, |extra| extra.label.clone_from(&label));
                }
                self.outcome = holders.len() as i32;
                let action = if label.is_some() { "Changed" } else { "Cleared" };
                format!("{action} the display name of {} in {name}", listed(&holders))
            }
            ["display", "numberformat", who, name, ref format @ ..] => {
                self.board.objective(name)?;
                let format = Format::read(format)?;
                let holders = self.holders(from, who)?;
                for holder in &holders {
                    self.board.decorate(holder, name, |extra| extra.format.clone_from(&format));
                }
                self.outcome = holders.len() as i32;
                let action = if format.is_some() { "Changed" } else { "Cleared" };
                format!("{action} the number format of {} in {name}", listed(&holders))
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
        if self.board.objective(name)?.criterion != Criterion::Trigger {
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
        board.add("kills", Criterion::PlayerKills, "Kills".into()).unwrap();
        board.add("coins", Criterion::Dummy, "Coins".into()).unwrap();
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
        assert!(
            matches!(&notes[..], [Note::Added(..), Note::Score { value: 2, .. }, Note::Shown(1, Some(_))]),
            "{notes:?}"
        );
        assert_eq!(format!("{:?}", board.overview()), format!("{notes:?}").replace("shown: 0", "shown: 1"));
        board.tally("Anna", Criterion::PlayerKills, 1);
        board.set("Anna", "kills", 3);
        board.set("Anna", "coins", 5);
        assert_eq!(
            board.take_notes(),
            [Note::Score { holder: "Anna".into(), objective: "kills".into(), value: 3, label: None, format: None }]
        );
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
        // Missing values of a team are added.
        let saved = Board::load(&board.save().with("Teams", team)).save();
        assert_eq!(saved.list("Teams").map(<[Nbt]>::len), Some(1));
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
