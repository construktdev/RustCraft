//! Commands from players, console, RCON and extensions, as well as the chat.

use std::net::IpAddr;
use std::sync::Arc;

use rc_data::state_flags;
use rc_protocol::text::Color;
use rc_protocol::{BlockPos, Text, Uuid, Write};
use rc_world::{ChunkPos, Dim, ItemStack};
use tokio::sync::mpsc::UnboundedSender;

use crate::bars;
use crate::config::Config;
use crate::content::slot_names;
use crate::datum;
use crate::effects::{ENDLESS, Effect};
use crate::entity::{Entity, Kind};
use crate::execute::{self, Hint, Scene, Who};
use crate::functions;
use crate::inventory::OFFHAND;
use crate::level::{self, DAY, Rules};
use crate::net;
use crate::orders::{self, Post};
use crate::packets::{self, Buf};
use crate::player::GameMode;
use crate::pool::Priority;
use crate::props::Prop;
use crate::scores;
use crate::selectors::{self, Found};
use crate::server::Server;
use crate::species;
use crate::stats::Criterion;
use crate::teams;
use crate::world::Pid;
use crate::{Event, access};

/// `/fill` may change this many blocks at once.
const MAX_FILL: i64 = 32_768;
const MAX_SUGGESTIONS: usize = 100;

/// Who issues a command and receives the answer.
#[derive(Clone)]
pub enum Source {
    Console,
    /// RCON. The answer is complete once the channel is closed.
    Remote(UnboundedSender<String>),
    Player(Pid),
    Plugin,
    /// A command block or a cart with one
    Block(Box<Post>),
    /// Someone or some place that `/execute` has chosen
    Scene(Box<Scene>),
}

/// Words after the command name.
pub struct Args<'a> {
    pub words: Vec<&'a str>,
    text: &'a str,
}

impl<'a> Args<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { words: words(text), text }
    }

    pub fn get(&self, index: usize) -> Option<&'a str> {
        self.words.get(index).copied()
    }

    /// Unchanged text starting at the given word.
    pub fn rest(&self, index: usize) -> &'a str {
        let Some(word) = self.words.get(index) else { return "" };
        // Words are slices of the text, their distance to the start is their position.
        let start = word.as_ptr() as usize - self.text.as_ptr() as usize;
        self.text[start..].trim_end()
    }
}

/// Separates the words. What is in brackets or quotation marks stays together, as in `@e[name="a b"]`.
fn words(text: &str) -> Vec<&str> {
    let (mut out, open) = group(text);
    // What is never closed is nothing but text.
    out.extend(open.into_iter().flat_map(|start| text[start..].split_whitespace()));
    out
}

/// All complete words, and where one begins whose brackets or quotation marks are still open
fn group(text: &str) -> (Vec<&str>, Option<usize>) {
    let (mut out, mut start) = (Vec::new(), None);
    let (mut depth, mut quote, mut escaped, mut last) = (0_usize, None, false, ' ');
    for (at, c) in text.char_indices() {
        if let Some(mark) = quote {
            if c == mark && !escaped {
                quote = None;
            }
            escaped = c == '\\' && !escaped;
        } else if depth == 0 && c.is_whitespace() {
            out.extend(start.take().map(|start| &text[start..at]));
        } else {
            match c {
                // Elsewhere it is an apostrophe.
                '"' | '\'' if depth > 0 || start.is_none() || last == '.' => quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            start.get_or_insert(at);
        }
        last = c;
    }
    let open = depth > 0 || quote.is_some();
    out.extend(start.filter(|_| !open).map(|start| &text[start..]));
    (out, start.filter(|_| open))
}

type Outcome = Result<(), String>;
type Destination = (Dim, [f64; 3], Option<(f32, f32)>);

/// What is expected at a position, for suggestions while typing.
#[derive(Clone, Copy)]
pub enum Arg {
    Player,
    /// Players and other entities
    Target,
    Biome,
    /// Name of a command
    Command,
    Objective,
    Criterion,
    Team,
    Item,
    Block,
    Rule,
    Enchantment,
    Effect,
    Creature,
    Structure,
    Function,
    Predicate,
    Stopwatch,
    /// Name of something that commands have stored
    Storage,
    /// Bar at the top of the screen
    Bar,
    Slots,
    Position,
    Choice(&'static [&'static str]),
    Any,
}

struct Command {
    name: &'static str,
    aliases: &'static [&'static str],
    level: u8,
    usage: &'static str,
    about: &'static str,
    args: &'static [Arg],
    run: fn(&mut Server, &mut Source, &Args<'_>) -> Outcome,
}

impl Command {
    fn describe(&self) -> Text {
        let gap = if self.usage.is_empty() { "" } else { " " };
        Text::legacy(&format!("&e/{}{gap}{}&7 - {}", self.name, self.usage, self.about))
    }
}

const MODES: Arg = Arg::Choice(&GameMode::NAMES);

macro_rules! commands {
    ($($name:literal $([$($alias:literal),*])? $level:literal $usage:literal $about:literal [$($arg:expr),*] => $run:ident;)*) => {
        &[$(Command {
            name: $name,
            aliases: &[$($($alias),*)?],
            level: $level,
            usage: $usage,
            about: $about,
            args: &[$($arg),*],
            run: |server, from, args| server.$run(from, args),
        }),*]
    };
}

const COMMANDS: &[Command] = commands! {
    "help" ["?"] 0 "[command]" "Shows the available commands" [Arg::Any] => cmd_help;
    "list" 0 "" "Shows who is online" [] => cmd_list;
    "tps" 0 "" "Shows the tick rate" [] => cmd_tps;
    "mspt" ["perf"] 2 "" "Shows computing time and load" [] => cmd_mspt;
    "version" ["ver", "about"] 0 "" "Shows the server version" [] => cmd_version;
    "plugins" ["pl"] 0 "" "Shows loaded extensions" [] => cmd_plugins;
    "spawn" 0 "" "Takes you to the spawn point" [] => cmd_spawn;
    "me" 0 "<text>" "Describes an action" [Arg::Any] => cmd_me;
    "msg" ["tell", "w"] 0 "<player> <text>" "Sends a private message" [Arg::Player, Arg::Any] => cmd_msg;
    "say" 2 "<text>" "Message to everyone" [Arg::Any] => cmd_say;
    "gamemode" ["gm"] 2 "<mode> [player]" "Changes the game mode" [MODES, Arg::Player] => cmd_gamemode;
    "tp" ["teleport"] 2 "[who] <target | x y z> [yaw pitch]" "Teleports players and creatures"
        [Arg::Target, Arg::Target, Arg::Position, Arg::Position] => cmd_tp;
    "give" 2 "<player> <item[potion_contents=potion]> [count]" "Gives items" [Arg::Player, Arg::Item, Arg::Any] => cmd_give;
    "clear" 2 "[player] [item] [most]" "Clears an inventory, or only counts with 0" [Arg::Player, Arg::Item, Arg::Any] => cmd_clear;
    "enchant" 2 "<player> <enchantment> [level]" "Enchants the held item"
        [Arg::Player, Arg::Enchantment, Arg::Any] => cmd_enchant;
    "effect" 2 "<give|clear> <player> [effect] [seconds|infinite] [level]" "Gives or removes status effects"
        [Arg::Choice(&["give", "clear"]), Arg::Player, Arg::Effect, Arg::Choice(&["infinite"]), Arg::Any] => cmd_effect;
    "xp" ["experience"] 2 "<add|set|query> <player> <amount> [levels|points]" "Changes or shows experience"
        [Arg::Choice(&["add", "query", "set"]), Arg::Player, Arg::Any, Arg::Choice(&["levels", "points"])] => cmd_xp;
    "kill" 2 "[player | @e | creature]" "Kills players or all creatures of a kind" [Arg::Target] => cmd_kill;
    "execute" 2 "<parts> run <command>" "Runs a command as others, elsewhere or under a condition" [Arg::Any] => cmd_execute;
    "function" 2 "<name> [<values> | with <block|entity|storage> <source> [path]]" "Runs a function of a data pack"
        [Arg::Function, Arg::Choice(&["with"]), Arg::Choice(&["block", "entity", "storage"]), Arg::Any] => cmd_function;
    "return" 2 "<value> | fail | run <command>" "Ends a function with a result" [Arg::Choice(&["fail", "run"])] => cmd_return;
    "stopwatch" 2 "<create|query|restart|remove> <name> [scale]" "Measures real time"
        [Arg::Choice(&["create", "query", "remove", "restart"]), Arg::Stopwatch, Arg::Any] => cmd_stopwatch;
    "data" 2 "<get|merge|modify|remove> <block|entity|storage> ..." "Shows or changes data" [Arg::Any] => cmd_data;
    "bossbar" 2 "<add|get|list|remove|set> ..." "Manages bars at the top of the screen" [Arg::Any] => cmd_bossbar;
    "scoreboard" 2 "<objectives|players> ..." "Manages objectives and scores" [Arg::Any] => cmd_scoreboard;
    "team" 2 "<add|join|leave|modify|...> ..." "Manages teams" [Arg::Any] => cmd_team;
    "teammsg" ["tm"] 0 "<text>" "Sends a message to your team" [Arg::Any] => cmd_teammsg;
    "tag" 2 "<who> <add|remove|list> [tag]" "Marks players and entities"
        [Arg::Target, Arg::Choice(&["add", "list", "remove"]), Arg::Any] => cmd_tag;
    "trigger" 0 "<objective> [add|set <value>]" "Changes a score that was enabled for you"
        [Arg::Objective, Arg::Choice(&["add", "set"]), Arg::Any] => cmd_trigger;
    "summon" 2 "<creature> [x y z]" "Summons an animal or monster"
        [Arg::Creature, Arg::Position, Arg::Position, Arg::Position] => cmd_summon;
    "event" 2 "<raid|patrol|trader|trap|stop> [player] [level]" "Sends raiders, a wandering trader or a skeleton horse, or ends all raids"
        [Arg::Choice(&["raid", "patrol", "trader", "trap", "stop"]), Arg::Player, Arg::Any] => cmd_event;
    "locate" 2 "<structure>" "Looks for the nearest structure" [Arg::Structure] => cmd_locate;
    "title" 2 "<player> <text> [| subtitle]" "Shows a title" [Arg::Player, Arg::Any] => cmd_title;
    "time" 2 "<set|add|query> [value]" "Sets the time of day"
        [Arg::Choice(&["set", "add", "query"]), Arg::Choice(&["day", "daytime", "gametime", "midnight", "night", "noon"])] => cmd_time;
    "weather" 2 "<clear|rain|thunder> [seconds]" "Changes the weather"
        [Arg::Choice(&["clear", "rain", "thunder"]), Arg::Any] => cmd_weather;
    "difficulty" 2 "[level]" "Shows or changes the difficulty" [Arg::Choice(&level::DIFFICULTIES)] => cmd_difficulty;
    "gamerule" 2 "[rule] [value]" "Shows or changes game rules"
        [Arg::Rule, Arg::Choice(&["true", "false"])] => cmd_gamerule;
    "seed" 2 "" "Shows the seed of the world" [] => cmd_seed;
    "setblock" 2 "<x y z> <block>" "Places a block"
        [Arg::Position, Arg::Position, Arg::Position, Arg::Block] => cmd_setblock;
    "fill" 2 "<x y z> <x y z> <block>" "Fills an area"
        [Arg::Position, Arg::Position, Arg::Position, Arg::Position, Arg::Position, Arg::Position, Arg::Block] => cmd_fill;
    "setworldspawn" 2 "[x y z]" "Sets the spawn point"
        [Arg::Position, Arg::Position, Arg::Position] => cmd_setworldspawn;
    "spawnpoint" 2 "[player] [x y z]" "Sets a player's own respawn point"
        [Arg::Player, Arg::Position, Arg::Position, Arg::Position] => cmd_spawnpoint;
    "kick" 3 "<player> [reason]" "Disconnects a player" [Arg::Player, Arg::Any] => cmd_kick;
    "ban" 3 "<player> [reason]" "Bans a player" [Arg::Player, Arg::Any] => cmd_ban;
    "ban-ip" 3 "<address|player> [reason]" "Bans an address" [Arg::Player, Arg::Any] => cmd_ban_ip;
    "pardon" ["unban"] 3 "<player>" "Lifts a ban" [Arg::Any] => cmd_pardon;
    "pardon-ip" ["unban-ip"] 3 "<address>" "Lifts an address ban" [Arg::Any] => cmd_pardon_ip;
    "banlist" 3 "" "Shows all bans" [] => cmd_banlist;
    "whitelist" 3 "<on|off|list|add|remove> [player]" "Manages the whitelist"
        [Arg::Choice(&["on", "off", "list", "add", "remove"]), Arg::Player] => cmd_whitelist;
    "op" 3 "<player>" "Makes someone an operator" [Arg::Player] => cmd_op;
    "deop" 3 "<player>" "Revokes operator rights" [Arg::Player] => cmd_deop;
    "reload" ["rl"] 3 "" "Reloads chat and game settings, lists, data packs and scripts" [] => cmd_reload;
    "save-all" 4 "" "Saves the world and players" [] => cmd_save;
    "stop" 4 "" "Stops the server" [] => cmd_stop;
};

/// Structures by name, such as `village_plains`
fn structures(data: &rc_data::GameData) -> impl Iterator<Item = &str> {
    data.worldgen.entries.get("structure").into_iter().flatten().map(|(name, _)| &**name)
}

fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name || c.aliases.contains(&name))
}

/// What is expected after these words, the first of which is the name of a command
fn hint(level: u8, words: &[&str]) -> Arg {
    let Some((name, words)) = words.split_first() else { return Arg::Command };
    match find(rc_data::short(name)).filter(|command| command.level <= level) {
        Some(command) if command.name == "execute" => match execute::expected(words) {
            Hint::Arg(arg) => arg,
            Hint::Command(words) => hint(level, words),
        },
        Some(command) if command.name == "return" && words.first() == Some(&"run") => hint(level, &words[1..]),
        Some(command) if command.name == "scoreboard" => scores::expected(words),
        Some(command) if command.name == "data" => datum::expected(words),
        Some(command) if command.name == "bossbar" => bars::expected(words),
        Some(command) if command.name == "team" => teams::expected(words),
        Some(command) => command.args.get(words.len()).or(command.args.last()).copied().unwrap_or(Arg::Player),
        None => Arg::Player,
    }
}

/// Where the word begins that is being typed. Spaces in open brackets belong to it.
fn typed_from(text: &str) -> usize {
    let (words, open) = group(text);
    let last = words.last().filter(|_| !text.ends_with(char::is_whitespace));
    open.or(last.map(|word| word.as_ptr() as usize - text.as_ptr() as usize)).unwrap_or(text.len())
}

/// Replaces a marker in already formatted text. Color codes in `value` remain text.
fn fill(text: &mut Text, marker: char, value: &str) {
    if text.text.contains(marker) {
        text.text = text.text.replace(marker, value);
    }
    text.extra.iter_mut().for_each(|child| fill(child, marker, value));
}

pub fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

pub fn number<T: std::str::FromStr>(text: &str) -> Result<T, String> {
    text.parse().map_err(|_| format!("`{text}` is not a valid number"))
}

/// Position relative to a view direction: to the left, up and forward
fn local(origin: [f64; 3], yaw: f32, pitch: f32, [left, up, forward]: [f64; 3]) -> [f64; 3] {
    let (yaw, pitch) = (f64::from(yaw).to_radians(), f64::from(pitch).to_radians());
    let ahead = [-yaw.sin() * pitch.cos(), -pitch.sin(), yaw.cos() * pitch.cos()];
    let above = [-yaw.sin() * pitch.sin(), pitch.cos(), yaw.cos() * pitch.sin()];
    let beside = [yaw.cos(), 0.0, yaw.sin()];
    std::array::from_fn(|i| origin[i] + ahead[i] * forward + above[i] * up + beside[i] * left)
}

impl Server {
    // ---- Execution -----------------------------------------------------------------------

    fn level_of(&self, source: &Source) -> u8 {
        let most = if self.flow.depth > 0 { functions::LEVEL } else { u8::MAX };
        let level = match source {
            Source::Player(pid) => self.players.get(*pid).map_or(0, |p| p.level),
            Source::Block(_) => orders::LEVEL,
            Source::Scene(scene) => self.level_of(&scene.base),
            _ => 4,
        };
        level.min(most)
    }

    fn name_of(&self, source: &Source) -> String {
        match source {
            Source::Player(pid) => self.players.get(*pid).map_or_else(String::new, |p| p.name().to_owned()),
            Source::Console => "Console".into(),
            Source::Remote(_) => "RCON".into(),
            Source::Plugin => "Extension".into(),
            Source::Block(post) => post.name.clone(),
            Source::Scene(scene) => match self.actor(source) {
                Some(found) => self.described(&[found]),
                None => self.name_of(&scene.base),
            },
        }
    }

    pub fn reply(&mut self, source: &Source, text: impl Into<Text>) {
        // Functions work in silence.
        if self.flow.depth > 0 {
            return;
        }
        let text = text.into();
        match source {
            Source::Player(pid) => {
                if let Some(player) = self.players.get_mut(*pid) {
                    player.message(text);
                }
            }
            Source::Remote(reply) => {
                let _ = reply.send(text.plain());
            }
            Source::Console | Source::Plugin => info!("{}", text.ansi()),
            Source::Block(post) => self.answer_block(post, &text, true),
            Source::Scene(scene) => self.reply(&scene.base, text),
        }
    }

    pub fn run_player_command(&mut self, pid: Pid, line: &str) {
        info!("{} uses /{}", self.players[pid].name(), crate::log::clean(line));
        self.execute(&mut Source::Player(pid), line);
    }

    /// Executes a command line, with or without a leading slash, and reports errors. The result is the number of
    /// commands that were successful, with `/execute` this can be several.
    pub fn execute(&mut self, source: &mut Source, line: &str) -> u32 {
        let message = match self.dispatch(source, line) {
            Ok(count) => return count,
            Err(message) => Text::new(message).color(Color::Red),
        };
        match source {
            Source::Block(post) => self.answer_block(post, &message, false),
            _ => self.reply(source, message),
        }
        0
    }

    /// Like [`Self::execute`], but leaves errors to the caller.
    pub fn dispatch(&mut self, source: &mut Source, line: &str) -> Result<u32, String> {
        self.flow.enter(self.level.rules.max_command_sequence_length)?;
        let dim = match source {
            Source::Player(pid) => self.players.get(*pid).map_or(Dim::Overworld, |player| player.dim),
            Source::Scene(scene) => scene.dim,
            Source::Block(_) => self.world.dim,
            _ => Dim::Overworld,
        };
        let result = self.visit(dim, |server| server.dispatch_here(source, line));
        self.flow.leave();
        result
    }

    fn dispatch_here(&mut self, source: &mut Source, line: &str) -> Result<u32, String> {
        // Only meant for this command, not for those that it runs
        let (single, last) = (std::mem::take(&mut self.flow.single), std::mem::take(&mut self.flow.last));
        self.flow.void = false;
        let line = line.trim().trim_start_matches('/');
        let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if name.is_empty() {
            return Ok(0);
        }
        let name = rc_data::short(name).to_ascii_lowercase();
        let args = Args::new(rest);
        let level = self.level_of(source);
        // Commands that have more to tell overwrite this.
        self.outcome = 1;
        let result = if let Some(extra) = self.plugins.commands().iter().find(|c| c.name == name).map(|c| c.level) {
            // Extensions may replace built-in commands.
            if level < extra {
                Err("You do not have permission to do that".into())
            } else {
                let mut done = false;
                self.with_plugins(|plugin, server| {
                    done = done || plugin.on_command(server, source, &name, &args.words)
                });
                if done { Ok(1) } else { Err(format!("/{name} did not respond")) }
            }
        } else {
            match find(&name) {
                Some(command) if level < command.level => Err("You do not have permission to do that".into()),
                Some(command) if command.name == "execute" => self.run_execute(source, &args, single, last),
                Some(command) if command.name == "function" => self.run_function(source, &args, last),
                Some(command) if command.name == "return" => self.run_return(source, &args),
                Some(command) => (command.run)(self, source, &args).map(|()| 1),
                None => Err(format!("Unknown command /{name}. /help shows an overview")),
            }
        };
        self.world.calm(&self.tables, &mut self.rng);
        result
    }

    /// Names of all commands usable with this permission level.
    fn command_names(&self, level: u8) -> Vec<&str> {
        let mut names: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| c.level <= level)
            .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
            .collect();
        names.extend(self.plugins.commands().iter().filter(|c| c.level <= level).map(|c| c.name.as_str()));
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Tree of all commands usable with this permission level.
    pub fn command_tree(&self, level: u8) -> Buf {
        let names = self.command_names(level);
        let mut out = Vec::with_capacity(names.len() * 16);
        out.varint(self.data.packets.play_out.commands);
        out.varint(names.len() as i32 + 2);
        // Node 0: root with all commands as children
        out.push(0);
        out.varint(names.len() as i32);
        (0..names.len()).for_each(|i| out.varint(i as i32 + 2));
        // Node 1: shared parameter whose suggestions the server provides
        out.push(2 | 4 | 0x10);
        out.varint(0);
        out.string("args");
        let parser = self.data.registry_id("minecraft:command_argument_type", "brigadier:string");
        out.varint(parser.unwrap_or(0));
        out.varint(2);
        out.string("minecraft:ask_server");
        for name in names {
            out.push(1 | 4);
            out.varint(1);
            out.varint(1);
            out.string(name);
        }
        out.varint(0);
        out
    }

    /// Refreshes the command list, for example after loading extensions.
    pub fn refresh_commands(&mut self) {
        self.tree = (0..=4).map(|level| self.command_tree(level)).collect();
        for (_, player) in self.players.iter_mut() {
            player.out.send(self.tree[usize::from(player.level.min(4))].clone());
        }
    }

    /// Suggestions for the word currently being typed.
    pub fn complete(&mut self, pid: Pid, id: i32, text: &str) {
        let start = typed_from(text);
        let (before, word) = text.split_at(start);
        let words: Vec<&str> = words(before.trim_start_matches('/'));
        if words.is_empty() {
            return;
        }
        let level = self.players[pid].level;
        let kind = hint(level, &words);
        let data = self.data;
        let typed = word.to_ascii_lowercase();
        let full = typed.contains(':');
        let resources = |names: &mut dyn Iterator<Item = &str>| -> Vec<String> {
            let shown = names.map(|n| if full { n } else { rc_data::short(n) });
            let (mut first, mut inner) = (Vec::new(), Vec::new());
            for name in shown {
                if name.starts_with(&typed) {
                    first.push(name.to_owned());
                } else if typed.len() > 1 && name.contains(&typed) {
                    inner.push(name.to_owned());
                }
            }
            first.append(&mut inner);
            first
        };
        let matching = |options: &[&str]| -> Vec<String> {
            options.iter().filter(|o| o.to_ascii_lowercase().starts_with(&typed)).map(|o| (*o).to_owned()).collect()
        };
        let mut found = match kind {
            Arg::Objective => matching(&self.board.names().collect::<Vec<_>>()),
            Arg::Criterion => Criterion::suggestions(&typed, MAX_SUGGESTIONS),
            Arg::Team => matching(&self.board.teams.names().collect::<Vec<_>>()),
            Arg::Command => matching(&self.command_names(level)),
            Arg::Player | Arg::Target => {
                let names = self.players.iter().map(|(_, p)| p.name());
                let all = ["@a", "@p", "@r", "@s", "@e", "@n"];
                let selectors = all.into_iter().take(if matches!(kind, Arg::Target) { 6 } else { 4 });
                let selectors = selectors.filter(|_| typed.starts_with('@'));
                let fits = |n: &&str| n.to_ascii_lowercase().starts_with(&typed);
                names.chain(selectors).filter(fits).map(str::to_owned).collect()
            }
            Arg::Item => resources(&mut data.items.iter().skip(1).map(|i| &*i.name)),
            Arg::Block => resources(&mut data.blocks.iter().map(|b| &*b.name)),
            Arg::Enchantment => resources(&mut data.registry("minecraft:enchantment").iter().map(String::as_str)),
            Arg::Effect => resources(&mut data.effects.iter().map(|e| e.name.as_str())),
            Arg::Creature => resources(&mut species::names()),
            Arg::Structure => resources(&mut structures(data)),
            Arg::Biome => resources(&mut data.registry("minecraft:worldgen/biome").iter().map(String::as_str)),
            Arg::Function => resources(&mut self.packs.function_names().iter().map(String::as_str)),
            Arg::Predicate => resources(&mut self.packs.predicate_names().iter().map(String::as_str)),
            Arg::Stopwatch => resources(&mut self.watches.names()),
            Arg::Storage => resources(&mut self.stash.names()),
            Arg::Bar => resources(&mut self.bars.names()),
            Arg::Slots => slot_names(&typed, MAX_SUGGESTIONS),
            Arg::Rule => matching(Rules::NAMES),
            Arg::Choice(options) => matching(options),
            Arg::Position => matching(&["~"]),
            Arg::Any => Vec::new(),
        };
        found.truncate(MAX_SUGGESTIONS);
        // The client counts in UTF-16 units.
        let units = |text: &str| text.encode_utf16().count();
        let packet = packets::suggestions(id, units(before), units(word), &found);
        self.players[pid].out.send(packet);
    }

    // ---- Chat ----------------------------------------------------------------------------

    pub fn chat(&mut self, pid: Pid, text: &str) {
        let text: String = text.trim().chars().filter(|c| !c.is_control() && *c != '§').collect();
        if text.is_empty() {
            return;
        }
        let player = &mut self.players[pid];
        if player.level == 0 {
            if player.chat_credit < 1.0 {
                player.message(Text::from("Please type a little slower.").color(Color::Red));
                return;
            }
            player.chat_credit -= 1.0;
        }
        let mut message = Some(text);
        self.with_plugins(|plugin, server| {
            if let Some(text) = message.take() {
                message = plugin.on_chat(server, pid, text);
            }
        });
        let (Some(message), Some(player)) = (message, self.players.get(pid)) else { return };
        let name = player.name().to_owned();
        let format = self.config.settings.chat.format.replace("{name}", "\u{E000}").replace("{message}", "\u{E001}");
        let mut line = Text::legacy(&format);
        fill(&mut line, '\u{E000}', &name);
        if player.level >= 2 && message.contains('&') {
            // Operators may use color codes.
            line = Text::legacy(&format.replace('\u{E000}', &name).replace('\u{E001}', &message));
        } else {
            fill(&mut line, '\u{E001}', &message);
        }
        self.announce(&line);
    }

    // ---- Helpers for commands --------------------------------------------------------------

    /// Players for a name or a selector such as `@a`.
    pub fn targets(&mut self, source: &Source, text: &str) -> Result<Vec<Pid>, String> {
        let found: Vec<Pid> = if text.starts_with('@') {
            let player = |found| if let Found::Player(pid) = found { Some(pid) } else { None };
            self.select(source, text)?.into_iter().filter_map(player).collect()
        } else {
            self.players.by_name(text).into_iter().collect()
        };
        if found.is_empty() { Err(format!("No player found: {text}")) } else { Ok(found) }
    }

    fn targets_or_self(&mut self, source: &Source, text: Option<&str>) -> Result<Vec<Pid>, String> {
        match text {
            Some(text) => self.targets(source, text),
            None => Ok(vec![self.caller(source).ok_or("Please name a player")?]),
        }
    }

    /// Name of a single one, otherwise how many there are
    pub fn described(&self, found: &[Found]) -> String {
        match found {
            [Found::Player(pid)] => self.listed(&[*pid]),
            [Found::Entity(index)] => self.entities.get(*index).map_or_else(String::new, |entity| {
                selectors::given_name(entity).unwrap_or_else(|| self.kind_name(entity).replace('_', " "))
            }),
            many if many.iter().all(|found| matches!(found, Found::Player(_))) => {
                count(many.len(), "player", "players")
            }
            many => count(many.len(), "entity", "entities"),
        }
    }

    fn listed(&self, pids: &[Pid]) -> String {
        match pids {
            [pid] => self.players.get(*pid).map_or_else(String::new, |p| p.name().to_owned()),
            many => count(many.len(), "player", "players"),
        }
    }

    /// Where a command starts. Without a place of its own that is the spawn point.
    pub fn origin(&self, source: &Source) -> [f64; 3] {
        match source {
            Source::Player(pid) => self.players[*pid].pos,
            Source::Block(post) => post.pos,
            Source::Scene(scene) => scene.pos,
            _ => [self.level.spawn.x, self.level.spawn.y, self.level.spawn.z].map(f64::from),
        }
    }

    /// Reads three coordinates, `~` means one's own position and `^` one's own view direction.
    pub fn coordinates(&self, source: &Source, words: &[&str]) -> Result<[f64; 3], String> {
        let origin = match source {
            Source::Player(_) | Source::Block(_) | Source::Scene(_) => Some(self.origin(source)),
            _ => None,
        };
        if words.first().is_some_and(|word| word.starts_with('^')) {
            let (yaw, pitch) = self.rotation(source);
            origin.ok_or("^ is only available to players and command blocks")?;
            let mut steps = [0.0; 3];
            for (axis, value) in steps.iter_mut().enumerate() {
                let step = words.get(axis).and_then(|word| word.strip_prefix('^'));
                let step = step.ok_or("^ has to be used for all three coordinates")?;
                *value = if step.is_empty() { 0.0 } else { number::<f64>(step)? };
            }
            let pos = local(self.anchor(source), yaw, pitch, steps);
            return if pos.iter().all(|v| v.abs() <= 3.0e7) { Ok(pos) } else { Err("Outside the world".into()) };
        }
        let mut out = [0.0; 3];
        for (axis, value) in out.iter_mut().enumerate() {
            let word = words.get(axis).ok_or("Coordinates missing: x y z")?;
            *value = match word.strip_prefix('~') {
                Some(offset) => {
                    let origin = origin.ok_or("~ is only available to players and command blocks")?[axis];
                    origin + if offset.is_empty() { 0.0 } else { number::<f64>(offset)? }
                }
                // Integers mean the center of the block.
                None if axis != 1 && !word.contains('.') => number::<f64>(word)? + 0.5,
                None => number(word)?,
            };
            if !value.is_finite() || value.abs() > 3.0e7 {
                return Err(format!("{word} is outside the world"));
            }
        }
        Ok(out)
    }

    pub fn block_coordinates(&self, source: &Source, words: &[&str]) -> Result<BlockPos, String> {
        let [x, y, z] = self.coordinates(source, words)?.map(|v| v.floor() as i32);
        Ok(BlockPos::new(x, y, z))
    }

    /// Finds the ID for a name, asking the login service if necessary, and then continues.
    fn resolve(
        &mut self,
        source: &mut Source,
        name: &str,
        then: impl FnOnce(&mut Self, &mut Source, Uuid, &str) -> Outcome + Send + 'static,
    ) -> Outcome {
        if !net::valid_name(name) {
            return Err(format!("`{name}` is not a valid player name"));
        }
        let online =
            self.players.iter().find(|(_, p)| p.name().eq_ignore_ascii_case(name)).map(|(_, p)| p.profile.clone());
        if let Some(profile) = online {
            return then(self, source, profile.id, &profile.name);
        }
        if !self.config.online_mode && !self.config.settings.proxy.velocity {
            return then(self, source, Uuid::offline(name), name);
        }
        // The request takes time, so send it in the background and deliver the result later.
        let (name, events) = (name.to_owned(), self.net.events.clone());
        let mut source = std::mem::replace(source, Source::Plugin);
        self.world.pool.spawn(Priority::Normal, move || {
            let found = net::lookup_profile(&name);
            let _ = events.send(Event::Task(Box::new(move |server: &mut Self| {
                let result = match found {
                    Ok(Some((id, name))) => then(server, &mut source, id, &name),
                    Ok(None) => Err(format!("There is no player named {name}")),
                    Err(e) => Err(format!("The login service is not responding: {e}")),
                };
                if let Err(message) = result {
                    server.reply(&source, Text::new(message).color(Color::Red));
                }
            })));
        });
        Ok(())
    }

    fn set_level(&mut self, id: Uuid, level: u8) {
        let Some(pid) = self.players.iter().find(|(_, p)| p.profile.id == id).map(|(pid, _)| pid) else { return };
        let tree = self.tree[usize::from(level.min(4))].clone();
        let player = &mut self.players[pid];
        player.level = level;
        player.out.send(packets::entity_event(player.entity, 24 + level.min(4)));
        player.out.send(tree);
    }

    // ---- Information ----------------------------------------------------------------------

    fn cmd_help(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        if let Some(name) = args.get(0) {
            let command = find(name.trim_start_matches('/')).ok_or_else(|| format!("Unknown command /{name}"))?;
            self.reply(from, command.describe());
            return Ok(());
        }
        let level = self.level_of(from);
        self.reply(from, Text::from("Commands:").color(Color::Gold));
        for command in COMMANDS.iter().filter(|c| c.level <= level) {
            self.reply(from, command.describe().suggest(format!("/{} ", command.name)));
        }
        let extra: Vec<String> = self
            .plugins
            .commands()
            .iter()
            .filter(|c| c.level <= level)
            .map(|c| format!("&b/{}&7 - {}", c.name, c.about))
            .collect();
        extra.into_iter().for_each(|line| self.reply(from, Text::legacy(&line)));
        Ok(())
    }

    fn cmd_list(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let names: Vec<&str> = self.players.iter().map(|(_, p)| p.name()).collect();
        self.outcome = names.len() as i32;
        let text = format!("{} of {} online: {}", names.len(), self.config.max_players, names.join(", "));
        self.reply(from, text);
        Ok(())
    }

    fn cmd_tps(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let rate = |seconds: usize| {
            let tps = self.stats.tps(seconds);
            let color = if tps > 19.0 {
                'a'
            } else if tps > 15.0 {
                'e'
            } else {
                'c'
            };
            format!("&{color}{tps:.2}")
        };
        let (mean, high, max) = self.stats.mspt(200);
        let line = format!(
            "&6TPS &7(5 s, 1 min, 5 min, 15 min)&6: {}&7, {}&7, {}&7, {}  &6Tickdauer &7(Mittel/95 %/max)&6: &f{mean:.2}/{high:.2}/{max:.2} ms",
            rate(5),
            rate(60),
            rate(300),
            rate(900)
        );
        self.reply(from, Text::legacy(&line));
        Ok(())
    }

    fn cmd_mspt(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        self.cmd_tps(from, args)?;
        let world = self.world.stats();
        let (maps, images) = self.maps.stats();
        let up = self.stats.started.elapsed().as_secs();
        let lines = [
            format!(
                "&6Uptime&7: {} h {:02} min  &6Players&7: {}  &6Entities&7: {}",
                up / 3600,
                up / 60 % 60,
                self.players.len(),
                self.entities.len()
            ),
            format!(
                "&6Chunks&7: {} loaded ({} MiB), {} in progress, {} MiB finished packets, {} generated",
                world.full,
                world.memory >> 20,
                world.pending,
                world.cached >> 20,
                self.world.generated
            ),
            format!("&6Maps&7: {maps} loaded ({} KiB)", images >> 10),
            format!(
                "&6Jobs&7: {} pending on {} threads, {} scheduled block ticks, {} furnaces",
                self.world.pool.open(),
                self.world.pool.threads(),
                self.world.scheduled(),
                self.furnaces.len()
            ),
        ];
        lines.iter().for_each(|line| self.reply(from, Text::legacy(line)));
        for (name, mean) in self.stats.phases() {
            if mean >= 0.01 {
                self.reply(from, Text::legacy(&format!("&8  {name}&7: {mean:.2} ms")));
            }
        }
        Ok(())
    }

    fn cmd_version(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let text = format!(
            "RustCraft {} for Minecraft {} (protocol {})",
            env!("CARGO_PKG_VERSION"),
            self.data.version,
            self.data.protocol
        );
        self.reply(from, text);
        Ok(())
    }

    fn cmd_plugins(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let names = self.plugins.names();
        self.reply(from, format!("Extensions ({}): {}", names.len(), names.join(", ")));
        Ok(())
    }

    fn cmd_seed(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let seed = self.level.seed;
        self.outcome = seed as i32;
        self.reply(from, Text::from("Seed: ").push(Text::new(seed.to_string()).color(Color::Green)));
        Ok(())
    }

    // ---- Messages -------------------------------------------------------------------------

    fn cmd_me(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let text = Text::new(format!("* {} {}", self.name_of(from), args.rest(0)));
        self.announce(&text);
        Ok(())
    }

    fn cmd_say(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let text = Text::legacy(&format!("&d[{}] {}", self.name_of(from), args.rest(0)));
        self.announce(&text);
        Ok(())
    }

    fn cmd_msg(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Who do you want to write to?")?)?;
        let text = args.rest(1);
        if text.is_empty() {
            return Err("The message is missing".into());
        }
        let line = |head: String| Text::new(head).color(Color::Gray).push(Text::new(text).color(Color::White));
        let sender = self.name_of(from);
        for pid in &targets {
            self.players[*pid].message(line(format!("{sender} to you: ")));
        }
        let names = self.listed(&targets);
        self.reply(from, line(format!("You to {names}: ")));
        Ok(())
    }

    fn cmd_title(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("For whom?")?)?;
        let (title, subtitle) = args.rest(1).split_once('|').unwrap_or((args.rest(1), ""));
        let parts = packets::title(&Text::legacy(title.trim()), &Text::legacy(subtitle.trim()), [10, 70, 20]);
        for pid in targets {
            parts.iter().for_each(|part| self.players[pid].out.send(part.clone()));
        }
        Ok(())
    }

    // ---- Players --------------------------------------------------------------------------

    fn cmd_gamemode(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let mode =
            args.get(0).and_then(GameMode::parse).ok_or("Possible modes: survival, creative, adventure, spectator")?;
        let targets = self.targets_or_self(from, args.get(1))?;
        targets.iter().for_each(|pid| self.beside(*pid, |server| server.set_mode(*pid, mode)));
        let names = self.listed(&targets);
        self.reply(from, format!("Game mode of {names}: {}", mode.name()));
        Ok(())
    }

    fn cmd_tp(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let words = &args.words;
        // Whoever left this dimension or was called into another one still counts.
        let caller = match from {
            Source::Scene(scene) => scene.who,
            _ => None,
        };
        if let (Some(Who::Entity(id)), 1 | 3, None) = (caller, words.len(), self.actor(from)) {
            return self.fetch_entity(from, id, words);
        }
        let (who, place) = match words.len() {
            0 => return Err("Usage: /tp [who] <target | x y z> [yaw pitch]".into()),
            1 | 3 => (vec![self.actor(from).ok_or("Please name a player")?], 0),
            _ => (self.find_all(from, words[0])?, 1),
        };
        if who.is_empty() {
            return Err(format!("No player found: {}", words[0]));
        }
        let words = &words[place..];
        let (dim, pos, look) = self.destination(from, words)?;
        for found in &who {
            let Some((_, yaw, pitch)) = self.stance(*found) else { continue };
            let (yaw, pitch) = look.unwrap_or((yaw, pitch));
            match *found {
                Found::Player(pid) => {
                    self.beside(pid, |server| {
                        server.wake(pid);
                        server.close_window(pid, true);
                    });
                    self.journey(pid, dim, pos, yaw, pitch);
                }
                Found::Entity(index) if dim == self.world.dim => self.move_entity(index, pos, yaw, pitch)?,
                Found::Entity(index) => {
                    self.send_entity(index, dim, pos, yaw).ok_or("That cannot be moved there")?;
                }
            }
        }
        let names = self.described(&who);
        self.outcome = who.len() as i32;
        self.reply(from, format!("Teleported {names} to {:.1} {:.1} {:.1}", pos[0], pos[1], pos[2]));
        Ok(())
    }

    /// Where `/tp` leads: dimension, position and perhaps a view direction
    fn destination(&mut self, from: &Source, words: &[&str]) -> Result<Destination, String> {
        let here = self.world.dim;
        Ok(match words {
            [name] => {
                let found = self.find_all(from, name)?.first().copied();
                let target = found.and_then(|found| Some((self.dim_of(found), self.stance(found)?)));
                let (dim, (pos, yaw, pitch)) = target.ok_or_else(|| format!("No player found: {name}"))?;
                (dim, pos, Some((yaw, pitch)))
            }
            [_, _, _, yaw, pitch] => {
                (here, self.coordinates(from, words)?, Some(self.parse_rotation(from, [yaw, pitch])?))
            }
            [_, _, _] => (here, self.coordinates(from, words)?, None),
            _ => return Err("Usage: /tp [who] <target | x y z> [yaw pitch]".into()),
        })
    }

    /// Moves an entity from wherever it is, for example after `/execute as @e in the_nether`.
    fn fetch_entity(&mut self, from: &Source, id: i32, words: &[&str]) -> Outcome {
        let (dim, pos, look) = self.destination(from, words)?;
        let mut moved = false;
        self.everywhere(|server| {
            if let Some(index) = server.entities.by_id(id).filter(|_| !moved && server.world.dim != dim) {
                let yaw = look.map_or_else(|| server.entities.get(index).map_or(0.0, |e| e.yaw), |look| look.0);
                moved = server.send_entity(index, dim, pos, yaw).is_some();
            }
        });
        if !moved {
            return Err("That cannot be moved there".into());
        }
        self.reply(from, format!("Teleported to {:.1} {:.1} {:.1}", pos[0], pos[1], pos[2]));
        Ok(())
    }

    fn cmd_spawn(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let pid = self.caller(from).ok_or("Only players can do that")?;
        if !self.is_alive(pid) {
            return Err("You must be alive to do that".into());
        }
        let pos = self.visit(Dim::Overworld, |server| server.spawn_position(None));
        self.journey(pid, Dim::Overworld, pos, self.level.spawn_yaw, 0.0);
        Ok(())
    }

    fn cmd_give(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("To whom?")?)?;
        let name = args.get(1).ok_or("What?")?;
        let sample = self.parse_item(name)?;
        let item = sample.id;
        let amount: i32 = args.get(2).map_or(Ok(1), number)?;
        if !(1..=6400).contains(&amount) {
            return Err("The count must be between 1 and 6400".into());
        }
        for pid in &targets {
            let mut left = amount;
            while left > 0 {
                let mut stack = sample.with_count(left.min(i32::from(self.data.item(item).max_stack)));
                left -= stack.count;
                self.players[*pid].collect(&mut stack);
                self.beside(*pid, |server| server.throw(*pid, stack));
            }
        }
        let names = self.listed(&targets);
        self.outcome = targets.len() as i32;
        self.reply(from, format!("Gave {amount}x {} to {names}", self.data.item(item).short_name()));
        Ok(())
    }

    /// Reads `stone` or `splash_potion[potion_contents=swiftness]`.
    fn parse_item(&self, text: &str) -> Result<ItemStack, String> {
        let text = text.to_ascii_lowercase();
        let (name, extra) = text.split_once('[').map_or((text.as_str(), None), |(name, extra)| (name, Some(extra)));
        let id = self.data.item_id(name).filter(|id| *id > 0);
        let mut stack = ItemStack::new(id.ok_or_else(|| format!("Unknown item: {name}"))?, 1);
        if let Some(extra) = extra {
            let value = extra.strip_suffix(']').and_then(|e| rc_data::short(e).strip_prefix("potion_contents="));
            let value = value.ok_or("Only potion_contents=<potion> is allowed in square brackets")?;
            let kind = value.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            let kind = self.data.registry_id("minecraft:potion", &format!("minecraft:{}", rc_data::short(kind)));
            stack.set_potion(kind.ok_or_else(|| format!("Unknown potion: {value}"))?);
        }
        Ok(stack)
    }

    fn cmd_effect(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let give = match args.get(0) {
            Some("give") => true,
            Some("clear") => false,
            _ => return Err("Usage: /effect <give|clear> <player> [effect] [seconds|infinite] [level]".into()),
        };
        let targets = self.targets_or_self(from, args.get(1))?;
        let names = self.listed(&targets);
        let kind = match args.get(2) {
            Some(name) => Some(self.data.effect_id(name).ok_or_else(|| format!("Unknown effect: {name}"))?),
            None => None,
        };
        if !give {
            for pid in targets {
                self.beside(pid, |server| match kind {
                    Some(kind) => _ = server.remove_effect(pid, kind),
                    None => _ = server.clear_effects(pid),
                });
            }
            self.reply(from, format!("Removed effects from {names}"));
            return Ok(());
        }
        let kind = kind.ok_or("Which effect?")?;
        let ticks = match args.get(3) {
            Some("infinite") => ENDLESS,
            Some(text) => number::<i32>(text)?.clamp(1, 1_000_000) * 20,
            None => 600,
        };
        // As in the original, the command counts the level from 0.
        let level: u8 = args.get(4).map_or(Ok(0), number)?;
        for pid in targets {
            self.beside(pid, |server| server.add_effect(pid, Effect::new((kind, ticks, level)), 1.0, None));
        }
        self.reply(from, format!("Gave {} to {names}", self.data.effects[kind as usize].name));
        Ok(())
    }

    fn cmd_clear(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets_or_self(from, args.get(0))?;
        let item = match args.get(1) {
            Some(name) => Some(self.data.item_id(name).ok_or_else(|| format!("Unknown item: {name}"))?),
            None => None,
        };
        let most: Option<i32> = args.get(2).map(number).transpose()?;
        let mut removed = 0;
        for pid in &targets {
            let mut left = most.filter(|most| *most > 0).unwrap_or(i32::MAX);
            let player = &mut self.players[*pid];
            for slot in player.items[1..=OFFHAND].iter_mut().chain(std::iter::once(&mut player.cursor)) {
                if !slot.is_empty() && item.is_none_or(|id| slot.id == id) {
                    let part = slot.count.min(left);
                    removed += part;
                    if most != Some(0) {
                        left -= part;
                        slot.split(part);
                    }
                }
            }
        }
        self.outcome = removed;
        if removed == 0 {
            return Err("There is nothing to remove".into());
        }
        if most == Some(0) {
            self.reply(from, format!("Found {removed} items"));
            return Ok(());
        }
        self.reply(from, format!("Removed {removed} items"));
        Ok(())
    }

    fn cmd_enchant(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Whom?")?)?;
        let name = args.get(1).ok_or("Which enchantment?")?;
        let full = if name.contains(':') { name.to_owned() } else { format!("minecraft:{name}") };
        let id = self.data.registry_id("minecraft:enchantment", &full);
        let id = id.ok_or_else(|| format!("Unknown enchantment: {name}"))?;
        let level: i32 = args.get(2).map_or(Ok(1), number)?;
        if !(0..=255).contains(&level) {
            return Err("The level must be between 0 and 255".into());
        }
        for pid in &targets {
            let hand = self.players[*pid].hand_mut(false);
            if hand.is_empty() {
                return Err("The hand is empty".into());
            }
            hand.enchant(id, level);
            self.beside(*pid, |server| server.update_attributes(*pid));
        }
        self.reply(from, format!("Applied {} {level}", rc_data::short(&full)));
        Ok(())
    }

    fn cmd_xp(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let (Some(action), Some(who), Some(amount)) = (args.get(0), args.get(1), args.get(2)) else {
            return Err("Usage: /xp <add|set> <player> <amount> [levels|points]".into());
        };
        if action == "query" {
            let pid = self.targets(from, who)?[0];
            let player = &self.players[pid];
            self.outcome = match amount {
                "levels" => player.xp_level,
                "points" => (player.xp_progress * crate::combat::level_cost(player.xp_level) as f32) as i32,
                _ => return Err("Usage: /xp query <player> <levels|points>".into()),
            };
            self.reply(from, format!("{} has {} {amount}", player.name().to_owned(), self.outcome));
            return Ok(());
        }
        let (targets, amount) = (self.targets(from, who)?, number::<i32>(amount)?.clamp(-1_000_000, 1_000_000));
        let levels = args.get(3) == Some("levels");
        for pid in &targets {
            let player = &mut self.players[*pid];
            match (action, levels) {
                ("set", true) => (player.xp_level, player.xp_progress) = (amount.max(0), 0.0),
                ("add", true) => player.xp_level = (player.xp_level + amount).max(0),
                ("set", false) => (player.xp_level, player.xp_progress, player.xp_total) = (0, 0.0, 0),
                ("add", false) => {}
                _ => return Err("Usage: /xp <add|set> <player> <amount> [levels|points]".into()),
            }
            player.out.send(packets::experience(player.xp_progress, player.xp_level, player.xp_total));
            if !levels {
                self.beside(*pid, |server| server.add_experience(*pid, amount));
            }
        }
        let names = self.listed(&targets);
        self.reply(from, format!("Changed the experience of {names}"));
        Ok(())
    }

    fn cmd_summon(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Usage: /summon <creature> [x y z]")?;
        let words: Vec<&str> = (1..4).filter_map(|i| args.get(i)).collect();
        let words = if words.is_empty() { vec!["~", "~", "~"] } else { words };
        let pos = self.coordinates(from, &words)?;
        self.summon(name, pos)?;
        self.reply(from, format!("Summoned {}", rc_data::short(name)));
        Ok(())
    }

    /// Creates a creature or an object. Lightning leaves nothing behind.
    pub fn summon(&mut self, name: &str, pos: [f64; 3]) -> Result<Option<usize>, String> {
        let unloaded = "The world is not loaded there";
        if let Some(prop) = Prop::by_name(name) {
            if matches!(prop, Prop::Lightning) {
                if !self.world.is_loaded(ChunkPos::at(pos[0], pos[2])) {
                    return Err(unloaded.into());
                }
                self.lightning(pos);
                return Ok(None);
            }
            return Ok(Some(self.spawn_prop(prop, pos, 0.0).ok_or(unloaded)?));
        }
        let species = species::by_name(name).ok_or_else(|| format!("The creature `{name}` does not exist here"))?;
        if self.level.difficulty == 0 && species.menacing() {
            return Err("There are no monsters on peaceful difficulty".into());
        }
        Ok(Some(self.spawn_mob(species, pos, |_| {}).ok_or(unloaded)?))
    }

    fn cmd_event(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let kind = args.get(0).ok_or("Usage: /event <raid|patrol|trader|trap|stop> [player] [level]")?;
        if kind == "stop" {
            let ended = self.stop_raids();
            self.reply(from, format!("Ended {ended} raids"));
            return Ok(());
        }
        let level = args.get(2).map(number::<i32>).transpose()?.unwrap_or(1).clamp(1, 5);
        for pid in self.targets_or_self(from, args.get(1))? {
            if self.players[pid].dim != Dim::Overworld {
                return Err("That only happens in the Overworld".into());
            }
            let (done, problem) = match kind {
                "raid" => (self.start_raid(pid, level), "There is no village here or raids are turned off"),
                "patrol" => (self.send_patrol(Some(pid)), "There is no room for a patrol"),
                "trader" => (self.send_trader(Some(pid)), "There is no room for a trader"),
                "trap" => (self.send_trap(pid), "There is no room for a skeleton horse"),
                _ => return Err(format!("Unknown event `{kind}`")),
            };
            if !done {
                return Err(problem.into());
            }
        }
        self.reply(from, format!("Sent: {kind}"));
        Ok(())
    }

    fn cmd_locate(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = rc_data::short(args.get(0).ok_or("Usage: /locate <structure>")?).to_owned();
        if !structures(self.data).any(|known| known == name) {
            return Err(format!("Unknown structure `{name}`"));
        }
        let start = self.block_coordinates(from, &["~", "~", "~"]).unwrap_or(self.level.spawn);
        let source = std::mem::replace(from, Source::Plugin);
        self.seek((vec![name.clone()], start, 0), None, move |server, found| {
            let answer = match found.map(|found| found.pos) {
                Some(at) => {
                    let far = f64::from(at.x - start.x).hypot(f64::from(at.z - start.z));
                    Text::new(format!("The nearest {name} is at {} ~ {} ({far:.0} blocks away)", at.x, at.z))
                }
                None => Text::new(format!("There is no {name} nearby")).color(Color::Red),
            };
            server.reply(&source, answer);
        });
        Ok(())
    }

    fn cmd_kill(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let found: Vec<Found> = match args.get(0) {
            None => vec![self.actor(from).ok_or("Please name a player")?],
            Some("@e") => {
                let alive = |e: &Entity| !matches!(&e.kind, Kind::Mob(mob) if !mob.alive());
                self.entities.iter().filter(|(_, e)| alive(e)).map(|(index, _)| Found::Entity(index)).collect()
            }
            Some(text) if text.starts_with('@') => self.select(from, text)?,
            Some(name) => match (self.players.by_name(name), species::by_name(name)) {
                (Some(pid), _) => vec![Found::Player(pid)],
                (None, Some(kind)) => {
                    let fits =
                        |e: &Entity| matches!(&e.kind, Kind::Mob(mob) if mob.alive() && mob.species.kind == kind.kind);
                    self.entities.iter().filter(|(_, e)| fits(e)).map(|(index, _)| Found::Entity(index)).collect()
                }
                (None, None) => return Err(format!("No player found: {name}")),
            },
        };
        if found.is_empty() {
            return Err("Nothing was found".into());
        }
        let (names, total) = (self.described(&found), found.len());
        for found in found {
            match found {
                Found::Player(pid) => {
                    self.beside(pid, |server| _ = server.hurt(pid, "generic_kill", f32::MAX, None));
                }
                Found::Entity(index) => {
                    if !self.hurt_mob(index, "generic_kill", f32::MAX, None) {
                        self.remove_entity(index);
                    }
                }
            }
        }
        self.outcome = total as i32;
        self.reply(from, format!("Killed {names}"));
        Ok(())
    }

    fn cmd_execute(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        self.run_execute(from, args, false, false).map(drop)
    }

    fn cmd_function(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        self.run_function(from, args, false).map(drop)
    }

    fn cmd_return(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        self.run_return(from, args).map(drop)
    }

    // ---- World ----------------------------------------------------------------------------

    fn cmd_time(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let today = self.level.clock.div_euclid(DAY) * DAY;
        match (args.get(0), args.get(1)) {
            (Some("set"), Some(value)) => {
                self.level.clock = match value {
                    "day" => today + 1000,
                    "noon" => today + 6000,
                    "night" => today + 13_000,
                    "midnight" => today + 18_000,
                    value => number::<i64>(value)?.clamp(0, i64::from(i32::MAX)),
                }
            }
            (Some("add"), Some(value)) => {
                self.level.clock = (self.level.clock + number::<i64>(value)?).clamp(0, i64::from(i32::MAX));
            }
            (Some("query"), Some("gametime")) => {
                let age = self.level.age;
                self.outcome = age as i32;
                self.reply(from, format!("The world is {age} ticks old"));
                return Ok(());
            }
            (Some("query") | None, _) => {}
            _ => return Err("Usage: /time <set|add|query> [value]".into()),
        }
        self.broadcast(&self.time_packet());
        let clock = self.level.clock;
        let day = args.get(0) == Some("query") && args.get(1) == Some("day");
        self.outcome = if day { clock.div_euclid(DAY) } else { clock.rem_euclid(DAY) } as i32;
        let minutes = (clock.rem_euclid(DAY) + 6000) % DAY * 60 / 1000;
        let text = format!(
            "Day {}, {:02}:{:02} ({})",
            clock.div_euclid(DAY),
            minutes / 60,
            minutes % 60,
            clock.rem_euclid(DAY)
        );
        self.reply(from, text);
        Ok(())
    }

    fn cmd_weather(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let kind = args.get(0).ok_or("Possible values are clear, rain and thunder")?;
        (self.level.raining, self.level.thundering) = match kind {
            "clear" => (false, false),
            "rain" => (true, false),
            "thunder" => (true, true),
            _ => return Err("Possible values are clear, rain and thunder".into()),
        };
        let seconds: i32 = args.get(1).map_or(Ok(600), number)?;
        self.level.weather_timer = seconds.clamp(1, 1_000_000) * 20;
        self.reply(from, format!("Weather: {kind}"));
        Ok(())
    }

    fn cmd_difficulty(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        if let Some(text) = args.get(0) {
            self.level.difficulty =
                level::parse_difficulty(text).ok_or("Possible values are peaceful, easy, normal and hard")?;
            self.broadcast(&packets::difficulty(self.level.difficulty));
        }
        let name = level::DIFFICULTIES[self.level.difficulty as usize];
        self.outcome = self.level.difficulty;
        self.reply(from, format!("Difficulty: {name}"));
        Ok(())
    }

    fn cmd_gamerule(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let Some(name) = args.get(0) else {
            for rule in Rules::NAMES {
                let value = self.level.rules.get(rule).unwrap_or_default();
                self.reply(from, Text::legacy(&format!("&e{rule}&7 = {value}")));
            }
            return Ok(());
        };
        let name = Rules::canonical(name);
        if let Some(value) = args.get(1) {
            self.level.rules.set(&name, value)?;
            self.apply_rule(&name);
        }
        let value = self.level.rules.get(&name).ok_or_else(|| format!("Unknown game rule `{name}`"))?;
        self.outcome = value.parse().unwrap_or_else(|_| i32::from(value == "true"));
        self.reply(from, format!("{name} = {value}"));
        Ok(())
    }

    /// Reports rules to clients whose effect they compute themselves.
    fn apply_rule(&mut self, name: &str) {
        match name {
            "immediate_respawn" => {
                let on = f32::from(u8::from(self.level.rules.immediate_respawn));
                self.broadcast(&packets::game_event(packets::game::INSTANT_RESPAWN, on));
            }
            "advance_time" => self.broadcast(&self.time_packet()),
            _ => {}
        }
    }

    fn parse_block(&self, text: &str) -> Result<u16, String> {
        self.data.parse_state(&text.to_ascii_lowercase()).ok_or_else(|| format!("Unknown block: {text}"))
    }

    fn cmd_setblock(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let pos = self.block_coordinates(from, &args.words)?;
        let state = self.parse_block(args.get(3).ok_or("Which block?")?)?;
        if self.world.get(pos).is_none() {
            return Err("This area is not loaded".into());
        }
        if self.world.block(pos) == state {
            return Err("That block is already there".into());
        }
        self.world.place(pos, state).ok_or("Outside the build height")?;
        self.reply(from, format!("Placed block at {pos}"));
        Ok(())
    }

    fn cmd_fill(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let a = self.block_coordinates(from, &args.words)?;
        let b = self.block_coordinates(from, args.words.get(3..).unwrap_or_default())?;
        let state = self.parse_block(args.get(6).ok_or("Which block?")?)?;
        let (low, high) = (
            BlockPos::new(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z)),
            BlockPos::new(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z)),
        );
        let volume =
            [high.x - low.x, high.y - low.y, high.z - low.z].iter().map(|d| i64::from(*d) + 1).product::<i64>();
        if volume > MAX_FILL {
            return Err(format!("{volume} blocks are too many, {MAX_FILL} are allowed"));
        }
        let corners = [ChunkPos::of(low), ChunkPos::of(high)];
        let mut loaded =
            (corners[0].z..=corners[1].z).flat_map(|z| (corners[0].x..=corners[1].x).map(move |x| ChunkPos::new(x, z)));
        if !loaded.all(|pos| self.world.is_loaded(pos)) {
            return Err("The area is not fully loaded".into());
        }
        let mut changed = 0;
        for y in low.y..=high.y {
            for z in low.z..=high.z {
                for x in low.x..=high.x {
                    changed +=
                        usize::from(self.world.place(BlockPos::new(x, y, z), state).is_some_and(|old| old != state));
                }
            }
        }
        if changed == 0 {
            return Err("No blocks were changed".into());
        }
        self.outcome = changed as i32;
        self.reply(from, count(changed, "block changed", "blocks changed"));
        Ok(())
    }

    fn cmd_setworldspawn(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let words: &[&str] = if args.words.is_empty() { &["~", "~", "~"] } else { &args.words };
        if self.world.dim != Dim::Overworld {
            return Err("The world spawn has to be in the Overworld".into());
        }
        let pos = self.block_coordinates(from, words)?;
        if self.data.has(self.world.block(pos), state_flags::FULL_OPAQUE) {
            return Err("There is a block in the way".into());
        }
        // The new surroundings stay loaded, the old ones may be unloaded.
        let radius = self.config.settings.performance.pregenerate_spawn_radius.clamp(0, 32);
        crate::view::square(ChunkPos::of(pos), radius).for_each(|p| self.world.retain(p));
        crate::view::square(ChunkPos::of(self.level.spawn), radius).for_each(|p| self.world.release(p));
        self.level.spawn = pos;
        self.broadcast(&packets::spawn_point(crate::server::OVERWORLD, pos, self.level.spawn_yaw));
        self.save_level();
        self.reply(from, format!("Spawn point: {pos}"));
        Ok(())
    }

    fn cmd_spawnpoint(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets_or_self(from, args.get(0))?;
        let words = args.words.get(1..).filter(|w| !w.is_empty()).unwrap_or(&["~", "~", "~"]);
        let pos = self.block_coordinates(from, words)?;
        let dim = self.world.dim;
        for pid in &targets {
            let player = &mut self.players[*pid];
            (player.respawn, player.respawn_dim) = (Some(pos), dim);
        }
        self.reply(from, format!("Respawn at {pos} (only at a bed)"));
        Ok(())
    }

    // ---- Administration -------------------------------------------------------------------

    fn cmd_kick(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Whom?")?)?;
        let names = self.listed(&targets);
        let reason = if args.rest(1).is_empty() { "You were disconnected by the server" } else { args.rest(1) };
        targets.into_iter().for_each(|pid| self.kick(pid, &Text::legacy(reason)));
        self.reply(from, format!("Disconnected {names}: {reason}"));
        Ok(())
    }

    fn cmd_ban(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Whom?")?;
        let (by, reason) = (self.name_of(from), args.rest(1).to_owned());
        self.resolve(from, name, move |server, from, id, name| {
            server.access.write().ban(id, name, &by, &reason)?;
            let online = server.players.iter().find(|(_, p)| p.profile.id == id).map(|(pid, _)| pid);
            if let Some(pid) = online {
                let reason = if reason.is_empty() { "Banned by the server" } else { &reason };
                server.kick(pid, &Text::new(format!("You are banned from this server.\nReason: {reason}")));
            }
            server.reply(from, format!("{name} is banned"));
            Ok(())
        })
    }

    fn cmd_ban_ip(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let text = args.get(0).ok_or("Which address?")?;
        let ip: IpAddr = match text.parse() {
            Ok(ip) => ip,
            Err(_) => {
                let pid = self.players.by_name(text).ok_or("Neither an address nor a player")?;
                self.players[pid].link.addr.ip()
            }
        };
        let by = self.name_of(from);
        self.access.write().ban_ip(ip, &by, args.rest(1))?;
        let same = |p: &crate::player::Player| p.link.addr.ip().to_canonical() == ip.to_canonical();
        let affected: Vec<Pid> = self.players.iter().filter(|(_, p)| same(p)).map(|(pid, _)| pid).collect();
        for pid in affected {
            self.kick(pid, &Text::new("Your address is banned from this server."));
        }
        self.reply(from, format!("{ip} is banned"));
        Ok(())
    }

    fn cmd_pardon(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Whom?")?;
        let found = self.access.write().pardon(name)?;
        if !found {
            return Err(format!("{name} is not banned"));
        }
        self.reply(from, format!("{name} is no longer banned"));
        Ok(())
    }

    fn cmd_pardon_ip(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let ip = args.get(0).ok_or("Which address?")?;
        let found = self.access.write().pardon_ip(ip)?;
        if !found {
            return Err(format!("{ip} is not banned"));
        }
        self.reply(from, format!("{ip} is no longer banned"));
        Ok(())
    }

    fn cmd_banlist(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let lines: Vec<String> = {
            let access = self.access.read();
            let players = access.players.iter().map(|b| format!("{} by {}: {}", b.name, b.source, b.reason));
            players.chain(access.ips.iter().map(|b| format!("{} by {}: {}", b.ip, b.source, b.reason))).collect()
        };
        self.reply(from, count(lines.len(), "ban", "bans"));
        lines.into_iter().for_each(|line| self.reply(from, line));
        Ok(())
    }

    fn cmd_whitelist(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        match (args.get(0), args.get(1)) {
            (Some(state @ ("on" | "off")), _) => {
                let on = state == "on";
                self.access.write().enforce_whitelist = on;
                Config::set_property(&self.dir, "white-list", if on { "true" } else { "false" })?;
                self.reply(from, format!("Whitelist {}", if on { "on" } else { "off" }));
            }
            (Some("list"), _) => {
                let names: Vec<String> = self.access.read().whitelist.iter().map(|w| w.name.clone()).collect();
                self.reply(from, format!("Whitelist ({}): {}", names.len(), names.join(", ")));
            }
            (Some("add"), Some(name)) => {
                return self.resolve(from, name, |server, from, id, name| {
                    let new = server.access.write().whitelist_add(id, name)?;
                    server.reply(from, format!("{name} is {} on the whitelist", if new { "now" } else { "already" }));
                    Ok(())
                });
            }
            (Some("remove"), Some(name)) => {
                let found = self.access.write().whitelist_remove(name)?;
                if !found {
                    return Err(format!("{name} is not on the whitelist"));
                }
                self.reply(from, format!("Removed {name} from the whitelist"));
            }
            _ => return Err("Usage: /whitelist <on|off|list|add|remove> [player]".into()),
        }
        Ok(())
    }

    fn cmd_op(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let level = self.config.op_level;
        self.resolve(from, args.get(0).ok_or("Whom?")?, move |server, from, id, name| {
            let new = server.access.write().op(id, name, level)?;
            server.set_level(id, level);
            server.reply(from, format!("{name} is {} an operator", if new { "now" } else { "already" }));
            Ok(())
        })
    }

    fn cmd_deop(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Whom?")?;
        let id = self.access.read().ops.iter().find(|op| op.name.eq_ignore_ascii_case(name)).map(|op| op.uuid.clone());
        let found = self.access.write().deop(name)?;
        if !found {
            return Err(format!("{name} is not an operator"));
        }
        if let Some(id) = id.and_then(|id| Uuid::parse(&id)) {
            self.set_level(id, 0);
        }
        self.reply(from, format!("{name} is no longer an operator"));
        Ok(())
    }

    fn cmd_reload(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let fresh = Config::load(&self.dir)?;
        let enforce = self.access.read().enforce_whitelist;
        let lists = access::Access::open(&self.dir, enforce)?;
        let mut config = (*self.config).clone();
        config.settings.chat = fresh.settings.chat;
        config.settings.game = fresh.settings.game;
        self.config = Arc::new(config);
        *self.access.write() = lists;
        let levels: Vec<(Uuid, u8)> = {
            let access = self.access.read();
            self.players.iter().map(|(_, p)| (p.profile.id, access.level(p.profile.id))).collect()
        };
        levels.into_iter().for_each(|(id, level)| self.set_level(id, level));
        self.load_packs();
        if self.plugins_busy {
            // Scripts cannot replace themselves while they are running.
            self.reload_plugins = true;
            self.reply(from, "Reloaded settings and lists, scripts follow in the next tick");
        } else {
            self.reload_scripts();
            self.reply(from, "Reloaded settings, lists and scripts");
        }
        Ok(())
    }

    fn cmd_save(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let chunks = self.save_all();
        self.reply(
            from,
            format!(
                "Saving {} and {}",
                count(chunks, "chunk", "chunks"),
                count(self.players.len(), "player", "players")
            ),
        );
        Ok(())
    }

    fn cmd_stop(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        if matches!(from, Source::Remote(_)) {
            self.reply(from, "Stopping the server");
        }
        self.stop = Some("Stopping the server".into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_keep_words_together() {
        assert_eq!(
            words("as @e[name=\"a ] b\", tag=x] run say {a: 1} it's ok"),
            ["as", "@e[name=\"a ] b\", tag=x]", "run", "say", "{a: 1}", "it's", "ok",]
        );
        assert_eq!(words("a.\"b c\".d  'e f'"), ["a.\"b c\".d", "'e f'"]);
        assert_eq!(words("say [hi there :("), ["say", "[hi", "there", ":("]);
        assert_eq!((typed_from("/a b"), typed_from("/a @e[x, y"), typed_from("/a b ")), (3, 3, 5));
    }

    #[test]
    fn rest_keeps_the_original_spacing() {
        let args = Args::new("Anna  hello   you  ");
        assert_eq!((args.get(0), args.rest(1), args.rest(9)), (Some("Anna"), "hello   you", ""));
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<&str> =
            COMMANDS.iter().flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied())).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total);
    }

    #[test]
    fn chat_placeholders_do_not_parse_foreign_codes() {
        let mut line = Text::legacy("&7<\u{E000}> &f\u{E001}");
        fill(&mut line, '\u{E000}', "Anna");
        fill(&mut line, '\u{E001}', "&chello {name}");
        assert_eq!(line.plain(), "<Anna> &chello {name}");
    }
}
