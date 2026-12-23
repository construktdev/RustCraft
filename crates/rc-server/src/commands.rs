//! Befehle von Spielern, Konsole, RCON und Erweiterungen sowie der Chat.

use std::net::IpAddr;
use std::sync::Arc;

use rc_data::state_flags;
use rc_protocol::text::Color;
use rc_protocol::{BlockPos, Text, Uuid, Write};
use rc_world::{ChunkPos, ItemStack};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::Config;
use crate::effects::{ENDLESS, Effect};
use crate::entity::{Entity, Kind};
use crate::inventory::OFFHAND;
use crate::level::{self, DAY, Rules};
use crate::net;
use crate::packets::{self, Buf};
use crate::player::GameMode;
use crate::pool::Priority;
use crate::server::Server;
use crate::species;
use crate::world::Pid;
use crate::{Event, access};

/// So viele Bloecke darf `/fill` auf einmal aendern.
const MAX_FILL: i64 = 32_768;
const MAX_SUGGESTIONS: usize = 100;

/// Wer einen Befehl gibt und die Antwort bekommt.
pub enum Source {
    Console,
    /// RCON. Die Antwort ist vollstaendig, sobald der Kanal geschlossen wird.
    Remote(UnboundedSender<String>),
    Player(Pid),
    Plugin,
}

/// Woerter hinter dem Befehlsnamen.
pub struct Args<'a> {
    pub words: Vec<&'a str>,
    text: &'a str,
}

impl<'a> Args<'a> {
    fn new(text: &'a str) -> Self {
        Self { words: text.split_whitespace().collect(), text }
    }

    pub fn get(&self, index: usize) -> Option<&'a str> {
        self.words.get(index).copied()
    }

    /// Unveraenderter Text ab dem genannten Wort.
    pub fn rest(&self, index: usize) -> &'a str {
        let Some(word) = self.words.get(index) else { return "" };
        // Woerter sind Ausschnitte des Textes, ihr Abstand zum Anfang ist ihre Position.
        let start = word.as_ptr() as usize - self.text.as_ptr() as usize;
        self.text[start..].trim_end()
    }
}

type Outcome = Result<(), String>;

/// Was an einer Stelle erwartet wird, fuer Vorschlaege beim Tippen.
#[derive(Clone, Copy)]
enum Arg {
    Player,
    Item,
    Block,
    Rule,
    Enchantment,
    Effect,
    Creature,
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
    "help" ["?"] 0 "[Befehl]" "Zeigt verfuegbare Befehle" [Arg::Any] => cmd_help;
    "list" 0 "" "Zeigt, wer online ist" [] => cmd_list;
    "tps" 0 "" "Zeigt die Tickrate" [] => cmd_tps;
    "mspt" ["perf"] 2 "" "Zeigt Rechenzeit und Auslastung" [] => cmd_mspt;
    "version" ["ver", "about"] 0 "" "Zeigt die Serverversion" [] => cmd_version;
    "plugins" ["pl"] 0 "" "Zeigt geladene Erweiterungen" [] => cmd_plugins;
    "spawn" 0 "" "Bringt dich zum Einstiegspunkt" [] => cmd_spawn;
    "me" 0 "<Text>" "Beschreibt eine Handlung" [Arg::Any] => cmd_me;
    "msg" ["tell", "w"] 0 "<Spieler> <Text>" "Schickt eine private Nachricht" [Arg::Player, Arg::Any] => cmd_msg;
    "say" 2 "<Text>" "Nachricht an alle" [Arg::Any] => cmd_say;
    "gamemode" ["gm"] 2 "<Modus> [Spieler]" "Aendert den Spielmodus" [MODES, Arg::Player] => cmd_gamemode;
    "tp" ["teleport"] 2 "[Spieler] <Ziel | x y z>" "Versetzt Spieler"
        [Arg::Player, Arg::Player, Arg::Position, Arg::Position] => cmd_tp;
    "give" 2 "<Spieler> <Item[potion_contents=Trank]> [Anzahl]" "Gibt Gegenstaende" [Arg::Player, Arg::Item, Arg::Any] => cmd_give;
    "clear" 2 "[Spieler] [Item]" "Leert ein Inventar" [Arg::Player, Arg::Item] => cmd_clear;
    "enchant" 2 "<Spieler> <Verzauberung> [Stufe]" "Verzaubert den gehaltenen Gegenstand"
        [Arg::Player, Arg::Enchantment, Arg::Any] => cmd_enchant;
    "effect" 2 "<give|clear> <Spieler> [Wirkung] [Sekunden|infinite] [Stufe]" "Gibt oder nimmt Statuswirkungen"
        [Arg::Choice(&["give", "clear"]), Arg::Player, Arg::Effect, Arg::Choice(&["infinite"]), Arg::Any] => cmd_effect;
    "xp" ["experience"] 2 "<add|set> <Spieler> <Menge> [levels|points]" "Aendert Erfahrung"
        [Arg::Choice(&["add", "set"]), Arg::Player, Arg::Any, Arg::Choice(&["levels", "points"])] => cmd_xp;
    "kill" 2 "[Spieler | @e | Wesen]" "Toetet Spieler oder alle Wesen einer Art" [Arg::Player] => cmd_kill;
    "summon" 2 "<Wesen> [x y z]" "Ruft ein Tier oder Monster herbei"
        [Arg::Creature, Arg::Position, Arg::Position, Arg::Position] => cmd_summon;
    "title" 2 "<Spieler> <Text> [| Untertitel]" "Blendet einen Titel ein" [Arg::Player, Arg::Any] => cmd_title;
    "time" 2 "<set|add|query> [Wert]" "Stellt die Tageszeit"
        [Arg::Choice(&["set", "add", "query"]), Arg::Choice(&["day", "noon", "night", "midnight"])] => cmd_time;
    "weather" 2 "<clear|rain|thunder> [Sekunden]" "Aendert das Wetter"
        [Arg::Choice(&["clear", "rain", "thunder"]), Arg::Any] => cmd_weather;
    "difficulty" 2 "[Stufe]" "Zeigt oder aendert die Schwierigkeit" [Arg::Choice(&level::DIFFICULTIES)] => cmd_difficulty;
    "gamerule" 2 "[Regel] [Wert]" "Zeigt oder aendert Spielregeln"
        [Arg::Rule, Arg::Choice(&["true", "false"])] => cmd_gamerule;
    "seed" 2 "" "Zeigt den Startwert der Welt" [] => cmd_seed;
    "setblock" 2 "<x y z> <Block>" "Setzt einen Block"
        [Arg::Position, Arg::Position, Arg::Position, Arg::Block] => cmd_setblock;
    "fill" 2 "<x y z> <x y z> <Block>" "Fuellt einen Bereich"
        [Arg::Position, Arg::Position, Arg::Position, Arg::Position, Arg::Position, Arg::Position, Arg::Block] => cmd_fill;
    "setworldspawn" 2 "[x y z]" "Legt den Einstiegspunkt fest"
        [Arg::Position, Arg::Position, Arg::Position] => cmd_setworldspawn;
    "spawnpoint" 2 "[Spieler] [x y z]" "Legt den eigenen Wiedereinstieg fest"
        [Arg::Player, Arg::Position, Arg::Position, Arg::Position] => cmd_spawnpoint;
    "kick" 3 "<Spieler> [Grund]" "Trennt einen Spieler" [Arg::Player, Arg::Any] => cmd_kick;
    "ban" 3 "<Spieler> [Grund]" "Sperrt einen Spieler" [Arg::Player, Arg::Any] => cmd_ban;
    "ban-ip" 3 "<Adresse|Spieler> [Grund]" "Sperrt eine Adresse" [Arg::Player, Arg::Any] => cmd_ban_ip;
    "pardon" ["unban"] 3 "<Spieler>" "Hebt eine Sperre auf" [Arg::Any] => cmd_pardon;
    "pardon-ip" ["unban-ip"] 3 "<Adresse>" "Hebt eine Adresssperre auf" [Arg::Any] => cmd_pardon_ip;
    "banlist" 3 "" "Zeigt alle Sperren" [] => cmd_banlist;
    "whitelist" 3 "<on|off|list|add|remove> [Spieler]" "Verwaltet die Whitelist"
        [Arg::Choice(&["on", "off", "list", "add", "remove"]), Arg::Player] => cmd_whitelist;
    "op" 3 "<Spieler>" "Macht jemanden zum Operator" [Arg::Player] => cmd_op;
    "deop" 3 "<Spieler>" "Entzieht Operatorrechte" [Arg::Player] => cmd_deop;
    "reload" ["rl"] 3 "" "Laedt Chat- und Spieleinstellungen, Listen und Skripte neu" [] => cmd_reload;
    "save-all" 4 "" "Speichert Welt und Spieler" [] => cmd_save;
    "stop" 4 "" "Beendet den Server" [] => cmd_stop;
};

fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name || c.aliases.contains(&name))
}

/// Ersetzt eine Marke im bereits formatierten Text. Farbcodes in `value` bleiben Text.
fn fill(text: &mut Text, marker: char, value: &str) {
    if text.text.contains(marker) {
        text.text = text.text.replace(marker, value);
    }
    text.extra.iter_mut().for_each(|child| fill(child, marker, value));
}

pub fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

fn number<T: std::str::FromStr>(text: &str) -> Result<T, String> {
    text.parse().map_err(|_| format!("`{text}` ist keine gueltige Zahl"))
}

impl Server {
    // ---- Ausfuehrung ---------------------------------------------------------------------

    fn level_of(&self, source: &Source) -> u8 {
        match source {
            Source::Player(pid) => self.players.get(*pid).map_or(0, |p| p.level),
            _ => 4,
        }
    }

    fn name_of(&self, source: &Source) -> String {
        match source {
            Source::Player(pid) => self.players.get(*pid).map_or_else(String::new, |p| p.name().to_owned()),
            Source::Console => "Konsole".into(),
            Source::Remote(_) => "RCON".into(),
            Source::Plugin => "Erweiterung".into(),
        }
    }

    pub fn reply(&mut self, source: &Source, text: impl Into<Text>) {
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
        }
    }

    pub fn run_player_command(&mut self, pid: Pid, line: &str) {
        info!("{} nutzt /{}", self.players[pid].name(), crate::log::clean(line));
        self.execute(&mut Source::Player(pid), line);
    }

    /// Fuehrt eine Befehlszeile aus, mit oder ohne fuehrenden Schraegstrich.
    pub fn execute(&mut self, source: &mut Source, line: &str) {
        let line = line.trim().trim_start_matches('/');
        let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if name.is_empty() {
            return;
        }
        let name = rc_data::short(name).to_ascii_lowercase();
        let args = Args::new(rest);
        let level = self.level_of(source);
        let result = if let Some(extra) = self.plugins.commands().iter().find(|c| c.name == name).map(|c| c.level) {
            // Erweiterungen duerfen eingebaute Befehle ersetzen.
            if level < extra {
                Err("Dafuer fehlt dir die Berechtigung".into())
            } else {
                let mut done = false;
                self.with_plugins(|plugin, server| {
                    done = done || plugin.on_command(server, source, &name, &args.words)
                });
                if done { Ok(()) } else { Err(format!("/{name} hat nicht reagiert")) }
            }
        } else {
            match find(&name) {
                Some(command) if level >= command.level => (command.run)(self, source, &args),
                Some(_) => Err("Dafuer fehlt dir die Berechtigung".into()),
                None => Err(format!("Unbekannter Befehl /{name}. Eine Uebersicht zeigt /help")),
            }
        };
        if let Err(message) = result {
            self.reply(source, Text::new(message).color(Color::Red));
        }
    }

    /// Baum aller Befehle, die mit dieser Rechtestufe nutzbar sind.
    pub fn command_tree(&self, level: u8) -> Buf {
        let mut names: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| c.level <= level)
            .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
            .collect();
        names.extend(self.plugins.commands().iter().filter(|c| c.level <= level).map(|c| c.name.as_str()));
        names.sort_unstable();
        names.dedup();
        let mut out = Vec::with_capacity(names.len() * 16);
        out.varint(self.data.packets.play_out.commands);
        out.varint(names.len() as i32 + 2);
        // Knoten 0: Wurzel mit allen Befehlen als Kindern
        out.push(0);
        out.varint(names.len() as i32);
        (0..names.len()).for_each(|i| out.varint(i as i32 + 2));
        // Knoten 1: gemeinsamer Parameter, dessen Vorschlaege der Server liefert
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

    /// Erneuert die Befehlsliste, etwa nach dem Laden von Erweiterungen.
    pub fn refresh_commands(&mut self) {
        self.tree = (0..=4).map(|level| self.command_tree(level)).collect();
        for (_, player) in self.players.iter_mut() {
            player.out.send(self.tree[usize::from(player.level.min(4))].clone());
        }
    }

    /// Vorschlaege fuer das Wort, das gerade getippt wird.
    pub fn complete(&mut self, pid: Pid, id: i32, text: &str) {
        let start = text.rfind(' ').map_or(0, |i| i + 1);
        let (before, word) = text.split_at(start);
        let mut words = before.trim_start_matches('/').split_whitespace();
        let Some(name) = words.next() else { return };
        let index = words.count();
        let command = find(rc_data::short(name)).filter(|c| c.level <= self.players[pid].level);
        let kind = command.and_then(|c| c.args.get(index).or(c.args.last()).copied()).unwrap_or(Arg::Player);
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
            options.iter().filter(|o| o.starts_with(&typed)).map(|o| (*o).to_owned()).collect()
        };
        let mut found = match kind {
            Arg::Player => {
                let names = self.players.iter().map(|(_, p)| p.name());
                let selectors = ["@a", "@p", "@r", "@s"].into_iter().filter(|_| typed.starts_with('@'));
                let fits = |n: &&str| n.to_ascii_lowercase().starts_with(&typed);
                names.chain(selectors).filter(fits).map(str::to_owned).collect()
            }
            Arg::Item => resources(&mut data.items.iter().skip(1).map(|i| &*i.name)),
            Arg::Block => resources(&mut data.blocks.iter().map(|b| &*b.name)),
            Arg::Enchantment => resources(&mut data.registry("minecraft:enchantment").iter().map(String::as_str)),
            Arg::Effect => resources(&mut data.effects.iter().map(|e| e.name.as_str())),
            Arg::Creature => resources(&mut species::names()),
            Arg::Rule => matching(Rules::NAMES),
            Arg::Choice(options) => matching(options),
            Arg::Position => matching(&["~"]),
            Arg::Any => Vec::new(),
        };
        found.truncate(MAX_SUGGESTIONS);
        // Der Client zaehlt in UTF-16-Einheiten.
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
                player.message(Text::from("Bitte schreibe etwas langsamer.").color(Color::Red));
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
            // Operatoren duerfen Farbcodes benutzen.
            line = Text::legacy(&format.replace('\u{E000}', &name).replace('\u{E001}', &message));
        } else {
            fill(&mut line, '\u{E001}', &message);
        }
        self.announce(&line);
    }

    // ---- Hilfen fuer Befehle ---------------------------------------------------------------

    /// Spieler zu einem Namen oder einer Auswahl wie `@a`.
    pub fn targets(&mut self, source: &Source, text: &str) -> Result<Vec<Pid>, String> {
        let me = if let Source::Player(pid) = source { Some(*pid) } else { None };
        let found = match text {
            "@s" => vec![me.ok_or("@s gibt es nur fuer Spieler")?],
            "@a" | "@e" => self.players.ids(),
            "@p" => me.or_else(|| self.players.ids().first().copied()).into_iter().collect(),
            "@r" => {
                let all = self.players.ids();
                let pick = self.rng.below(all.len() as u32) as usize;
                all.get(pick).copied().into_iter().collect()
            }
            name => self.players.by_name(name).into_iter().collect(),
        };
        if found.is_empty() { Err(format!("Kein Spieler gefunden: {text}")) } else { Ok(found) }
    }

    fn targets_or_self(&mut self, source: &Source, text: Option<&str>) -> Result<Vec<Pid>, String> {
        match (text, source) {
            (Some(text), _) => self.targets(source, text),
            (None, Source::Player(pid)) => Ok(vec![*pid]),
            (None, _) => Err("Bitte einen Spieler nennen".into()),
        }
    }

    fn listed(&self, pids: &[Pid]) -> String {
        match pids {
            [pid] => self.players.get(*pid).map_or_else(String::new, |p| p.name().to_owned()),
            many => count(many.len(), "Spieler", "Spieler"),
        }
    }

    /// Liest drei Koordinaten, `~` meint den eigenen Ort.
    fn coordinates(&self, source: &Source, words: &[&str]) -> Result<[f64; 3], String> {
        let origin = match source {
            Source::Player(pid) => Some(self.players[*pid].pos),
            _ => None,
        };
        let mut out = [0.0; 3];
        for (axis, value) in out.iter_mut().enumerate() {
            let word = words.get(axis).ok_or("Es fehlen Koordinaten: x y z")?;
            *value = match word.strip_prefix('~') {
                Some(offset) => {
                    let origin = origin.ok_or("~ gibt es nur fuer Spieler")?[axis];
                    origin + if offset.is_empty() { 0.0 } else { number::<f64>(offset)? }
                }
                // Ganze Zahlen meinen die Mitte des Blocks.
                None if axis != 1 && !word.contains('.') => number::<f64>(word)? + 0.5,
                None => number(word)?,
            };
            if !value.is_finite() || value.abs() > 3.0e7 {
                return Err(format!("{word} liegt ausserhalb der Welt"));
            }
        }
        Ok(out)
    }

    fn block_coordinates(&self, source: &Source, words: &[&str]) -> Result<BlockPos, String> {
        let [x, y, z] = self.coordinates(source, words)?.map(|v| v.floor() as i32);
        Ok(BlockPos::new(x, y, z))
    }

    /// Findet die Kennung zu einem Namen, notfalls beim Anmeldedienst, und macht dann weiter.
    fn resolve(
        &mut self,
        source: &mut Source,
        name: &str,
        then: impl FnOnce(&mut Self, &mut Source, Uuid, &str) -> Outcome + Send + 'static,
    ) -> Outcome {
        if !net::valid_name(name) {
            return Err(format!("`{name}` ist kein gueltiger Spielername"));
        }
        let online =
            self.players.iter().find(|(_, p)| p.name().eq_ignore_ascii_case(name)).map(|(_, p)| p.profile.clone());
        if let Some(profile) = online {
            return then(self, source, profile.id, &profile.name);
        }
        if !self.config.online_mode && !self.config.settings.proxy.velocity {
            return then(self, source, Uuid::offline(name), name);
        }
        // Die Anfrage dauert, also im Hintergrund stellen und das Ergebnis nachreichen.
        let (name, events) = (name.to_owned(), self.net.events.clone());
        let mut source = std::mem::replace(source, Source::Plugin);
        self.world.pool.spawn(Priority::Normal, move || {
            let found = net::lookup_profile(&name);
            let _ = events.send(Event::Task(Box::new(move |server: &mut Self| {
                let result = match found {
                    Ok(Some((id, name))) => then(server, &mut source, id, &name),
                    Ok(None) => Err(format!("Es gibt keinen Spieler namens {name}")),
                    Err(e) => Err(format!("Der Anmeldedienst antwortet nicht: {e}")),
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

    // ---- Auskunft -------------------------------------------------------------------------

    fn cmd_help(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        if let Some(name) = args.get(0) {
            let command = find(name.trim_start_matches('/')).ok_or_else(|| format!("Unbekannter Befehl /{name}"))?;
            self.reply(from, command.describe());
            return Ok(());
        }
        let level = self.level_of(from);
        self.reply(from, Text::from("Befehle:").color(Color::Gold));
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
        let text = format!("Online sind {} von {}: {}", names.len(), self.config.max_players, names.join(", "));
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
        let up = self.stats.started.elapsed().as_secs();
        let lines = [
            format!(
                "&6Laufzeit&7: {} h {:02} min  &6Spieler&7: {}  &6Entitaeten&7: {}",
                up / 3600,
                up / 60 % 60,
                self.players.len(),
                self.entities.len()
            ),
            format!(
                "&6Chunks&7: {} geladen ({} MiB), {} in Arbeit, {} MiB fertige Pakete, {} erzeugt",
                world.full,
                world.memory >> 20,
                world.pending,
                world.cached >> 20,
                self.world.generated
            ),
            format!(
                "&6Aufgaben&7: {} offen auf {} Faeden, {} geplante Blockticks, {} Oefen",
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
            "RustCraft {} fuer Minecraft {} (Protokoll {})",
            env!("CARGO_PKG_VERSION"),
            self.data.version,
            self.data.protocol
        );
        self.reply(from, text);
        Ok(())
    }

    fn cmd_plugins(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let names = self.plugins.names();
        self.reply(from, format!("Erweiterungen ({}): {}", names.len(), names.join(", ")));
        Ok(())
    }

    fn cmd_seed(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let seed = self.level.seed;
        self.reply(from, Text::from("Startwert: ").push(Text::new(seed.to_string()).color(Color::Green)));
        Ok(())
    }

    // ---- Nachrichten ----------------------------------------------------------------------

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
        let targets = self.targets(from, args.get(0).ok_or("Wem moechtest du schreiben?")?)?;
        let text = args.rest(1);
        if text.is_empty() {
            return Err("Die Nachricht fehlt".into());
        }
        let line = |head: String| Text::new(head).color(Color::Gray).push(Text::new(text).color(Color::White));
        let sender = self.name_of(from);
        for pid in &targets {
            self.players[*pid].message(line(format!("{sender} an dich: ")));
        }
        let names = self.listed(&targets);
        self.reply(from, line(format!("Du an {names}: ")));
        Ok(())
    }

    fn cmd_title(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Fuer wen?")?)?;
        let (title, subtitle) = args.rest(1).split_once('|').unwrap_or((args.rest(1), ""));
        let parts = packets::title(&Text::legacy(title.trim()), &Text::legacy(subtitle.trim()), [10, 70, 20]);
        for pid in targets {
            parts.iter().for_each(|part| self.players[pid].out.send(part.clone()));
        }
        Ok(())
    }

    // ---- Spieler --------------------------------------------------------------------------

    fn cmd_gamemode(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let mode =
            args.get(0).and_then(GameMode::parse).ok_or("Moegliche Modi: survival, creative, adventure, spectator")?;
        let targets = self.targets_or_self(from, args.get(1))?;
        targets.iter().for_each(|pid| self.set_mode(*pid, mode));
        let names = self.listed(&targets);
        self.reply(from, format!("Spielmodus von {names}: {}", mode.name()));
        Ok(())
    }

    fn cmd_tp(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let (who, place) = match args.words.len() {
            0 => return Err("Nutzung: /tp [Spieler] <Ziel | x y z>".into()),
            1 | 3 => (self.targets_or_self(from, None)?, 0),
            _ => (self.targets(from, args.words[0])?, 1),
        };
        let words = &args.words[place..];
        let (pos, look) = if let [name] = words {
            let target = self.targets(from, name)?[0];
            (self.players[target].pos, Some((self.players[target].yaw, self.players[target].pitch)))
        } else {
            (self.coordinates(from, words)?, None)
        };
        for pid in &who {
            let (yaw, pitch) = look.unwrap_or((self.players[*pid].yaw, self.players[*pid].pitch));
            self.wake(*pid);
            self.close_window(*pid, true);
            self.teleport(*pid, pos, yaw, pitch);
        }
        let names = self.listed(&who);
        self.reply(from, format!("{names} nach {:.1} {:.1} {:.1} versetzt", pos[0], pos[1], pos[2]));
        Ok(())
    }

    fn cmd_spawn(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let Source::Player(pid) = *from else { return Err("Das geht nur als Spieler".into()) };
        if !self.is_alive(pid) {
            return Err("Dafuer musst du am Leben sein".into());
        }
        let (pos, yaw) = (self.spawn_position(None), self.level.spawn_yaw);
        self.teleport(pid, pos, yaw, 0.0);
        Ok(())
    }

    fn cmd_give(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Wem?")?)?;
        let name = args.get(1).ok_or("Was?")?;
        let sample = self.parse_item(name)?;
        let item = sample.id;
        let amount: i32 = args.get(2).map_or(Ok(1), number)?;
        if !(1..=6400).contains(&amount) {
            return Err("Die Anzahl muss zwischen 1 und 6400 liegen".into());
        }
        for pid in &targets {
            let mut left = amount;
            while left > 0 {
                let mut stack = sample.with_count(left.min(i32::from(self.data.item(item).max_stack)));
                left -= stack.count;
                self.players[*pid].collect(&mut stack);
                self.throw(*pid, stack);
            }
        }
        let names = self.listed(&targets);
        self.reply(from, format!("{amount}x {} an {names} gegeben", self.data.item(item).short_name()));
        Ok(())
    }

    /// Liest `stone` oder `splash_potion[potion_contents=swiftness]`.
    fn parse_item(&self, text: &str) -> Result<ItemStack, String> {
        let text = text.to_ascii_lowercase();
        let (name, extra) = text.split_once('[').map_or((text.as_str(), None), |(name, extra)| (name, Some(extra)));
        let id = self.data.item_id(name).filter(|id| *id > 0);
        let mut stack = ItemStack::new(id.ok_or_else(|| format!("Unbekannter Gegenstand: {name}"))?, 1);
        if let Some(extra) = extra {
            let value = extra.strip_suffix(']').and_then(|e| rc_data::short(e).strip_prefix("potion_contents="));
            let value = value.ok_or("In eckigen Klammern ist nur potion_contents=<Trank> moeglich")?;
            let kind = value.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            let kind = self.data.registry_id("minecraft:potion", &format!("minecraft:{}", rc_data::short(kind)));
            stack.set_potion(kind.ok_or_else(|| format!("Unbekannter Trank: {value}"))?);
        }
        Ok(stack)
    }

    fn cmd_effect(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let give = match args.get(0) {
            Some("give") => true,
            Some("clear") => false,
            _ => return Err("Nutzung: /effect <give|clear> <Spieler> [Wirkung] [Sekunden|infinite] [Stufe]".into()),
        };
        let targets = self.targets_or_self(from, args.get(1))?;
        let names = self.listed(&targets);
        let kind = match args.get(2) {
            Some(name) => Some(self.data.effect_id(name).ok_or_else(|| format!("Unbekannte Wirkung: {name}"))?),
            None => None,
        };
        if !give {
            for pid in targets {
                match kind {
                    Some(kind) => _ = self.remove_effect(pid, kind),
                    None => _ = self.clear_effects(pid),
                }
            }
            self.reply(from, format!("Wirkungen von {names} entfernt"));
            return Ok(());
        }
        let kind = kind.ok_or("Welche Wirkung?")?;
        let ticks = match args.get(3) {
            Some("infinite") => ENDLESS,
            Some(text) => number::<i32>(text)?.clamp(1, 1_000_000) * 20,
            None => 600,
        };
        // Wie im Original zaehlt der Befehl die Stufe ab 0.
        let level: u8 = args.get(4).map_or(Ok(0), number)?;
        for pid in targets {
            self.add_effect(pid, Effect::new((kind, ticks, level)), 1.0, None);
        }
        self.reply(from, format!("{} an {names} gegeben", self.data.effects[kind as usize].name));
        Ok(())
    }

    fn cmd_clear(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets_or_self(from, args.get(0))?;
        let item = match args.get(1) {
            Some(name) => Some(self.data.item_id(name).ok_or_else(|| format!("Unbekannter Gegenstand: {name}"))?),
            None => None,
        };
        let mut removed = 0;
        for pid in &targets {
            let player = &mut self.players[*pid];
            for slot in player.items[1..=OFFHAND].iter_mut().chain(std::iter::once(&mut player.cursor)) {
                if !slot.is_empty() && item.is_none_or(|id| slot.id == id) {
                    removed += slot.count;
                    *slot = ItemStack::EMPTY;
                }
            }
        }
        self.reply(from, format!("{removed} Gegenstaende entfernt"));
        Ok(())
    }

    fn cmd_enchant(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Wen?")?)?;
        let name = args.get(1).ok_or("Welche Verzauberung?")?;
        let full = if name.contains(':') { name.to_owned() } else { format!("minecraft:{name}") };
        let id = self.data.registry_id("minecraft:enchantment", &full);
        let id = id.ok_or_else(|| format!("Unbekannte Verzauberung: {name}"))?;
        let level: i32 = args.get(2).map_or(Ok(1), number)?;
        if !(0..=255).contains(&level) {
            return Err("Die Stufe muss zwischen 0 und 255 liegen".into());
        }
        for pid in &targets {
            let hand = self.players[*pid].hand_mut(false);
            if hand.is_empty() {
                return Err("Die Hand ist leer".into());
            }
            hand.enchant(id, level);
            self.update_attributes(*pid);
        }
        self.reply(from, format!("{} {level} vergeben", rc_data::short(&full)));
        Ok(())
    }

    fn cmd_xp(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let (Some(action), Some(who), Some(amount)) = (args.get(0), args.get(1), args.get(2)) else {
            return Err("Nutzung: /xp <add|set> <Spieler> <Menge> [levels|points]".into());
        };
        let (targets, amount) = (self.targets(from, who)?, number::<i32>(amount)?.clamp(-1_000_000, 1_000_000));
        let levels = args.get(3) == Some("levels");
        for pid in &targets {
            let player = &mut self.players[*pid];
            match (action, levels) {
                ("set", true) => (player.xp_level, player.xp_progress) = (amount.max(0), 0.0),
                ("add", true) => player.xp_level = (player.xp_level + amount).max(0),
                ("set", false) => (player.xp_level, player.xp_progress, player.xp_total) = (0, 0.0, 0),
                ("add", false) => {}
                _ => return Err("Nutzung: /xp <add|set> <Spieler> <Menge> [levels|points]".into()),
            }
            player.out.send(packets::experience(player.xp_progress, player.xp_level, player.xp_total));
            if !levels {
                self.give_experience(*pid, amount);
            }
        }
        let names = self.listed(&targets);
        self.reply(from, format!("Erfahrung von {names} geaendert"));
        Ok(())
    }

    fn cmd_summon(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Nutzung: /summon <Wesen> [x y z]")?;
        let species = species::by_name(name).ok_or_else(|| format!("Das Wesen `{name}` gibt es hier nicht"))?;
        let words: Vec<&str> = (1..4).filter_map(|i| args.get(i)).collect();
        let pos = self.coordinates(from, if words.is_empty() { &["~", "~", "~"] } else { &words })?;
        if self.level.difficulty == 0 && species.monster() {
            return Err("Auf friedlicher Schwierigkeit gibt es keine Monster".into());
        }
        self.spawn_mob(species, pos, |_| {}).ok_or("Dort ist die Welt nicht geladen")?;
        self.reply(from, format!("{} herbeigerufen", species.name));
        Ok(())
    }

    fn cmd_kill(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let kind = args.get(0).filter(|word| self.players.by_name(word).is_none()).and_then(species::by_name);
        if kind.is_some() || args.get(0) == Some("@e") {
            let of_kind = |e: &Entity| match &e.kind {
                Kind::Mob(mob) => mob.alive() && kind.is_none_or(|kind| kind.kind == mob.species.kind),
                _ => kind.is_none(),
            };
            let found: Vec<usize> = self.entities.iter().filter(|(_, e)| of_kind(e)).map(|(i, _)| i).collect();
            for index in &found {
                if !self.hurt_mob(*index, "generic_kill", f32::MAX, None) {
                    self.remove_entity(*index);
                }
            }
            self.reply(from, format!("{} Wesen und Gegenstaende entfernt", found.len()));
            return Ok(());
        }
        let targets = self.targets_or_self(from, args.get(0))?;
        let names = self.listed(&targets);
        for pid in targets {
            self.hurt(pid, "generic_kill", f32::MAX, None);
        }
        self.reply(from, format!("{names} getoetet"));
        Ok(())
    }

    // ---- Welt -----------------------------------------------------------------------------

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
            (Some("query") | None, _) => {}
            _ => return Err("Nutzung: /time <set|add|query> [Wert]".into()),
        }
        self.broadcast(&self.time_packet());
        let clock = self.level.clock;
        let minutes = (clock.rem_euclid(DAY) + 6000) % DAY * 60 / 1000;
        let text = format!(
            "Tag {}, {:02}:{:02} Uhr ({})",
            clock.div_euclid(DAY),
            minutes / 60,
            minutes % 60,
            clock.rem_euclid(DAY)
        );
        self.reply(from, text);
        Ok(())
    }

    fn cmd_weather(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let kind = args.get(0).ok_or("Moeglich sind clear, rain und thunder")?;
        (self.level.raining, self.level.thundering) = match kind {
            "clear" => (false, false),
            "rain" => (true, false),
            "thunder" => (true, true),
            _ => return Err("Moeglich sind clear, rain und thunder".into()),
        };
        let seconds: i32 = args.get(1).map_or(Ok(600), number)?;
        self.level.weather_timer = seconds.clamp(1, 1_000_000) * 20;
        self.reply(from, format!("Wetter: {kind}"));
        Ok(())
    }

    fn cmd_difficulty(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        if let Some(text) = args.get(0) {
            self.level.difficulty =
                level::parse_difficulty(text).ok_or("Moeglich sind peaceful, easy, normal und hard")?;
            self.broadcast(&packets::difficulty(self.level.difficulty));
        }
        let name = level::DIFFICULTIES[self.level.difficulty as usize];
        self.reply(from, format!("Schwierigkeit: {name}"));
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
        let value = self.level.rules.get(&name).ok_or_else(|| format!("Unbekannte Spielregel `{name}`"))?;
        self.reply(from, format!("{name} = {value}"));
        Ok(())
    }

    /// Meldet Clients Regeln, deren Wirkung sie selbst berechnen.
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
        self.data.parse_state(&text.to_ascii_lowercase()).ok_or_else(|| format!("Unbekannter Block: {text}"))
    }

    fn cmd_setblock(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let pos = self.block_coordinates(from, &args.words)?;
        let state = self.parse_block(args.get(3).ok_or("Welcher Block?")?)?;
        if self.world.get(pos).is_none() {
            return Err("Dieser Bereich ist nicht geladen".into());
        }
        if self.world.block(pos) == state {
            return Err("Dort steht dieser Block bereits".into());
        }
        self.world.place(pos, state).ok_or("Ausserhalb der Bauhoehe")?;
        self.reply(from, format!("Block bei {pos} gesetzt"));
        Ok(())
    }

    fn cmd_fill(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let a = self.block_coordinates(from, &args.words)?;
        let b = self.block_coordinates(from, args.words.get(3..).unwrap_or_default())?;
        let state = self.parse_block(args.get(6).ok_or("Welcher Block?")?)?;
        let (low, high) = (
            BlockPos::new(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z)),
            BlockPos::new(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z)),
        );
        let volume =
            [high.x - low.x, high.y - low.y, high.z - low.z].iter().map(|d| i64::from(*d) + 1).product::<i64>();
        if volume > MAX_FILL {
            return Err(format!("{volume} Bloecke sind zu viele, erlaubt sind {MAX_FILL}"));
        }
        let corners = [ChunkPos::of(low), ChunkPos::of(high)];
        let mut loaded =
            (corners[0].z..=corners[1].z).flat_map(|z| (corners[0].x..=corners[1].x).map(move |x| ChunkPos::new(x, z)));
        if !loaded.all(|pos| self.world.is_loaded(pos)) {
            return Err("Der Bereich ist nicht vollstaendig geladen".into());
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
        self.reply(from, count(changed, "Block geaendert", "Bloecke geaendert"));
        Ok(())
    }

    fn cmd_setworldspawn(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let words: &[&str] = if args.words.is_empty() { &["~", "~", "~"] } else { &args.words };
        let pos = self.block_coordinates(from, words)?;
        if self.data.has(self.world.block(pos), state_flags::FULL_OPAQUE) {
            return Err("Dort steht ein Block".into());
        }
        // Die neue Umgebung bleibt geladen, die alte darf entladen werden.
        let radius = self.config.settings.performance.pregenerate_spawn_radius.clamp(0, 32);
        crate::view::square(ChunkPos::of(pos), radius).for_each(|p| self.world.retain(p));
        crate::view::square(ChunkPos::of(self.level.spawn), radius).for_each(|p| self.world.release(p));
        self.level.spawn = pos;
        self.broadcast(&packets::spawn_point(crate::server::OVERWORLD, pos, self.level.spawn_yaw));
        self.save_level();
        self.reply(from, format!("Einstiegspunkt: {pos}"));
        Ok(())
    }

    fn cmd_spawnpoint(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets_or_self(from, args.get(0))?;
        let words = args.words.get(1..).filter(|w| !w.is_empty()).unwrap_or(&["~", "~", "~"]);
        let pos = self.block_coordinates(from, words)?;
        targets.iter().for_each(|pid| self.players[*pid].respawn = Some(pos));
        self.reply(from, format!("Wiedereinstieg bei {pos} (nur an einem Bett)"));
        Ok(())
    }

    // ---- Verwaltung -----------------------------------------------------------------------

    fn cmd_kick(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let targets = self.targets(from, args.get(0).ok_or("Wen?")?)?;
        let names = self.listed(&targets);
        let reason = if args.rest(1).is_empty() { "Du wurdest vom Server getrennt" } else { args.rest(1) };
        targets.into_iter().for_each(|pid| self.kick(pid, &Text::legacy(reason)));
        self.reply(from, format!("{names} getrennt: {reason}"));
        Ok(())
    }

    fn cmd_ban(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Wen?")?;
        let (by, reason) = (self.name_of(from), args.rest(1).to_owned());
        self.resolve(from, name, move |server, from, id, name| {
            server.access.write().ban(id, name, &by, &reason)?;
            let online = server.players.iter().find(|(_, p)| p.profile.id == id).map(|(pid, _)| pid);
            if let Some(pid) = online {
                let reason = if reason.is_empty() { "Vom Server gesperrt" } else { &reason };
                server.kick(pid, &Text::new(format!("Du bist auf diesem Server gesperrt.\nGrund: {reason}")));
            }
            server.reply(from, format!("{name} ist gesperrt"));
            Ok(())
        })
    }

    fn cmd_ban_ip(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let text = args.get(0).ok_or("Welche Adresse?")?;
        let ip: IpAddr = match text.parse() {
            Ok(ip) => ip,
            Err(_) => {
                let pid = self.players.by_name(text).ok_or("Weder eine Adresse noch ein Spieler")?;
                self.players[pid].link.addr.ip()
            }
        };
        let by = self.name_of(from);
        self.access.write().ban_ip(ip, &by, args.rest(1))?;
        let same = |p: &crate::player::Player| p.link.addr.ip().to_canonical() == ip.to_canonical();
        let affected: Vec<Pid> = self.players.iter().filter(|(_, p)| same(p)).map(|(pid, _)| pid).collect();
        for pid in affected {
            self.kick(pid, &Text::new("Deine Adresse ist auf diesem Server gesperrt."));
        }
        self.reply(from, format!("{ip} ist gesperrt"));
        Ok(())
    }

    fn cmd_pardon(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Wen?")?;
        let found = self.access.write().pardon(name)?;
        if !found {
            return Err(format!("{name} ist nicht gesperrt"));
        }
        self.reply(from, format!("{name} ist nicht mehr gesperrt"));
        Ok(())
    }

    fn cmd_pardon_ip(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let ip = args.get(0).ok_or("Welche Adresse?")?;
        let found = self.access.write().pardon_ip(ip)?;
        if !found {
            return Err(format!("{ip} ist nicht gesperrt"));
        }
        self.reply(from, format!("{ip} ist nicht mehr gesperrt"));
        Ok(())
    }

    fn cmd_banlist(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let lines: Vec<String> = {
            let access = self.access.read();
            let players = access.players.iter().map(|b| format!("{} von {}: {}", b.name, b.source, b.reason));
            players.chain(access.ips.iter().map(|b| format!("{} von {}: {}", b.ip, b.source, b.reason))).collect()
        };
        self.reply(from, count(lines.len(), "Sperre", "Sperren"));
        lines.into_iter().for_each(|line| self.reply(from, line));
        Ok(())
    }

    fn cmd_whitelist(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        match (args.get(0), args.get(1)) {
            (Some(state @ ("on" | "off")), _) => {
                let on = state == "on";
                self.access.write().enforce_whitelist = on;
                Config::set_property(&self.dir, "white-list", if on { "true" } else { "false" })?;
                self.reply(from, format!("Whitelist {}", if on { "eingeschaltet" } else { "ausgeschaltet" }));
            }
            (Some("list"), _) => {
                let names: Vec<String> = self.access.read().whitelist.iter().map(|w| w.name.clone()).collect();
                self.reply(from, format!("Whitelist ({}): {}", names.len(), names.join(", ")));
            }
            (Some("add"), Some(name)) => {
                return self.resolve(from, name, |server, from, id, name| {
                    let new = server.access.write().whitelist_add(id, name)?;
                    server
                        .reply(from, format!("{name} steht {} auf der Whitelist", if new { "nun" } else { "bereits" }));
                    Ok(())
                });
            }
            (Some("remove"), Some(name)) => {
                let found = self.access.write().whitelist_remove(name)?;
                if !found {
                    return Err(format!("{name} steht nicht auf der Whitelist"));
                }
                self.reply(from, format!("{name} von der Whitelist entfernt"));
            }
            _ => return Err("Nutzung: /whitelist <on|off|list|add|remove> [Spieler]".into()),
        }
        Ok(())
    }

    fn cmd_op(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let level = self.config.op_level;
        self.resolve(from, args.get(0).ok_or("Wen?")?, move |server, from, id, name| {
            let new = server.access.write().op(id, name, level)?;
            server.set_level(id, level);
            server.reply(from, format!("{name} ist {} Operator", if new { "nun" } else { "bereits" }));
            Ok(())
        })
    }

    fn cmd_deop(&mut self, from: &mut Source, args: &Args<'_>) -> Outcome {
        let name = args.get(0).ok_or("Wen?")?;
        let id = self.access.read().ops.iter().find(|op| op.name.eq_ignore_ascii_case(name)).map(|op| op.uuid.clone());
        let found = self.access.write().deop(name)?;
        if !found {
            return Err(format!("{name} ist kein Operator"));
        }
        if let Some(id) = id.and_then(|id| Uuid::parse(&id)) {
            self.set_level(id, 0);
        }
        self.reply(from, format!("{name} ist kein Operator mehr"));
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
        if self.plugins_busy {
            // Skripte koennen sich nicht selbst austauschen, waehrend sie laufen.
            self.reload_plugins = true;
            self.reply(from, "Einstellungen und Listen neu geladen, Skripte folgen im naechsten Tick");
        } else {
            self.reload_scripts();
            self.reply(from, "Einstellungen, Listen und Skripte neu geladen");
        }
        Ok(())
    }

    fn cmd_save(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        let chunks = self.save_all();
        self.reply(
            from,
            format!(
                "Speichere {} und {}",
                count(chunks, "Chunk", "Chunks"),
                count(self.players.len(), "Spieler", "Spieler")
            ),
        );
        Ok(())
    }

    fn cmd_stop(&mut self, from: &mut Source, _: &Args<'_>) -> Outcome {
        if matches!(from, Source::Remote(_)) {
            self.reply(from, "Server wird beendet");
        }
        self.stop = Some("Server wird beendet".into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_keeps_the_original_spacing() {
        let args = Args::new("Anna  hallo   du  ");
        assert_eq!((args.get(0), args.rest(1), args.rest(9)), (Some("Anna"), "hallo   du", ""));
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
        fill(&mut line, '\u{E001}', "&challo {name}");
        assert_eq!(line.plain(), "<Anna> &challo {name}");
    }
}
