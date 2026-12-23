//! Schnittstelle fuer Erweiterungen.
//!
//! Native Erweiterungen sind Rust-Typen mit [`Plugin`] und werden einkompiliert (siehe
//! `examples/native_plugin.rs`). Skripte aus `plugins/*.rhai` nutzen dieselben Haken.

use std::path::Path;

use crate::commands::Source;
use crate::script::Script;
use crate::server::Server;
use crate::world::Pid;
use rc_protocol::BlockPos;

#[derive(Clone, Debug)]
pub struct PluginCommand {
    pub name: String,
    pub about: String,
    /// Noetige Rechtestufe, 0 = alle
    pub level: u8,
}

/// Haken einer Erweiterung. Alle laufen im Spieltakt, duerfen ihn also nicht aufhalten.
#[allow(unused_variables)]
pub trait Plugin {
    fn name(&self) -> &str;

    /// Eigene Befehle, die bei [`Self::on_command`] ankommen
    fn commands(&self) -> Vec<PluginCommand> {
        Vec::new()
    }

    fn on_enable(&mut self, server: &mut Server) {}

    fn on_disable(&mut self, server: &mut Server) {}

    fn on_tick(&mut self, server: &mut Server) {}

    fn on_join(&mut self, server: &mut Server, player: Pid) {}

    fn on_quit(&mut self, server: &mut Server, player: Pid) {}

    /// Liefert die Nachricht, wie sie erscheinen soll, oder `None` zum Unterdruecken.
    fn on_chat(&mut self, server: &mut Server, player: Pid, message: String) -> Option<String> {
        Some(message)
    }

    /// `false` verhindert das Abbauen.
    fn on_break(&mut self, server: &mut Server, player: Pid, pos: BlockPos, state: u16) -> bool {
        true
    }

    /// `false` verhindert das Setzen.
    fn on_place(&mut self, server: &mut Server, player: Pid, pos: BlockPos, state: u16) -> bool {
        true
    }

    /// Rechtsklick auf einen Block. `false` verhindert jede Wirkung.
    fn on_interact(&mut self, server: &mut Server, player: Pid, pos: BlockPos) -> bool {
        true
    }

    /// `false` verhindert den Angriff.
    fn on_attack(&mut self, server: &mut Server, attacker: Pid, victim: Pid) -> bool {
        true
    }

    fn on_death(&mut self, server: &mut Server, player: Pid, killer: Option<Pid>) {}

    /// `true`, wenn der Befehl bearbeitet wurde.
    fn on_command(&mut self, server: &mut Server, source: &mut Source, name: &str, args: &[&str]) -> bool {
        false
    }

    /// Skripte werden bei `/reload` neu gelesen, einkompilierte Erweiterungen nicht.
    fn is_script(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct Plugins {
    list: Vec<Box<dyn Plugin>>,
    commands: Vec<PluginCommand>,
}

impl Plugins {
    pub fn new(list: Vec<Box<dyn Plugin>>) -> Self {
        Self { list, commands: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut dyn Plugin> {
        self.list.iter_mut().map(|p| &mut **p as &mut dyn Plugin)
    }

    pub fn names(&self) -> Vec<String> {
        self.list.iter().map(|p| p.name().to_owned()).collect()
    }

    pub fn commands(&self) -> &[PluginCommand] {
        &self.commands
    }

    fn collect_commands(&mut self) {
        self.commands = self.list.iter().flat_map(|p| p.commands()).collect();
    }
}

/// Liest alle Skripte eines Ordners. Fehlerhafte werden gemeldet und ausgelassen.
fn read_scripts(dir: &Path) -> Vec<Box<dyn Plugin>> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<_> =
        entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "rhai")).collect();
    files.sort();
    let mut out: Vec<Box<dyn Plugin>> = Vec::new();
    for file in files {
        match Script::load(&file) {
            Ok(script) => out.push(Box::new(script)),
            Err(e) => error!("Skript {}: {e}", file.display()),
        }
    }
    out
}

impl Server {
    /// Laedt Skripte und schaltet alle Erweiterungen ein.
    pub fn enable_plugins(&mut self) {
        self.plugins.list.extend(read_scripts(&self.dir.join("plugins")));
        self.with_plugins(|plugin, server| plugin.on_enable(server));
        self.plugins.collect_commands();
        self.refresh_commands();
        if !self.plugins.is_empty() {
            info!("Erweiterungen: {}", self.plugins.names().join(", "));
        }
    }

    pub fn reload_scripts(&mut self) {
        self.with_plugins(|plugin, server| {
            if plugin.is_script() {
                plugin.on_disable(server);
            }
        });
        self.plugins.list.retain(|p| !p.is_script());
        let mut native = std::mem::take(&mut self.plugins.list);
        self.plugins.list = read_scripts(&self.dir.join("plugins"));
        self.with_plugins(|plugin, server| plugin.on_enable(server));
        native.append(&mut self.plugins.list);
        self.plugins.list = native;
        self.plugins.collect_commands();
        self.refresh_commands();
        info!("Skripte neu geladen: {}", self.plugins.names().join(", "));
    }
}
