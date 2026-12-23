//! Interface for extensions.
//!
//! Native extensions are Rust types with [`Plugin`] and are compiled in (see
//! `examples/native_plugin.rs`). Scripts from `plugins/*.rhai` use the same hooks.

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
    /// Required permission level, 0 = everyone
    pub level: u8,
}

/// Hooks of an extension. All of them run in the game loop, so they must not hold it up.
#[allow(unused_variables)]
pub trait Plugin {
    fn name(&self) -> &str;

    /// Its own commands, which arrive at [`Self::on_command`]
    fn commands(&self) -> Vec<PluginCommand> {
        Vec::new()
    }

    fn on_enable(&mut self, server: &mut Server) {}

    fn on_disable(&mut self, server: &mut Server) {}

    fn on_tick(&mut self, server: &mut Server) {}

    fn on_join(&mut self, server: &mut Server, player: Pid) {}

    fn on_quit(&mut self, server: &mut Server, player: Pid) {}

    /// Returns the message as it should appear, or `None` to suppress it.
    fn on_chat(&mut self, server: &mut Server, player: Pid, message: String) -> Option<String> {
        Some(message)
    }

    /// `false` prevents the mining.
    fn on_break(&mut self, server: &mut Server, player: Pid, pos: BlockPos, state: u16) -> bool {
        true
    }

    /// `false` prevents the placing.
    fn on_place(&mut self, server: &mut Server, player: Pid, pos: BlockPos, state: u16) -> bool {
        true
    }

    /// Right-click on a block. `false` prevents any effect.
    fn on_interact(&mut self, server: &mut Server, player: Pid, pos: BlockPos) -> bool {
        true
    }

    /// `false` prevents the attack.
    fn on_attack(&mut self, server: &mut Server, attacker: Pid, victim: Pid) -> bool {
        true
    }

    fn on_death(&mut self, server: &mut Server, player: Pid, killer: Option<Pid>) {}

    /// `true` if the command was handled.
    fn on_command(&mut self, server: &mut Server, source: &mut Source, name: &str, args: &[&str]) -> bool {
        false
    }

    /// Scripts are read again on `/reload`, compiled-in extensions are not.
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

/// Reads all scripts of a folder. Faulty ones are reported and left out.
fn read_scripts(dir: &Path) -> Vec<Box<dyn Plugin>> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<_> =
        entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "rhai")).collect();
    files.sort();
    let mut out: Vec<Box<dyn Plugin>> = Vec::new();
    for file in files {
        match Script::load(&file) {
            Ok(script) => out.push(Box::new(script)),
            Err(e) => error!("Script {}: {e}", file.display()),
        }
    }
    out
}

impl Server {
    /// Loads scripts and enables all extensions.
    pub fn enable_plugins(&mut self) {
        self.plugins.list.extend(read_scripts(&self.dir.join("plugins")));
        self.with_plugins(|plugin, server| plugin.on_enable(server));
        self.plugins.collect_commands();
        self.refresh_commands();
        if !self.plugins.is_empty() {
            info!("Extensions: {}", self.plugins.names().join(", "));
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
        info!("Reloaded scripts: {}", self.plugins.names().join(", "));
    }
}
