//! RustCraft: ein eigenstaendiger, Minecraft-kompatibler Server.
//!
//! Als Programm startet er ueber `main.rs`. Wer eigene Erweiterungen in Rust schreibt,
//! bindet diese Bibliothek ein und uebergibt sie an [`launch`].

#[macro_use]
pub mod log;
pub mod access;
pub mod blocks;
pub mod combat;
pub mod commands;
pub mod config;
pub mod effects;
pub mod entity;
pub mod inbound;
pub mod inventory;
pub mod level;
pub mod life;
pub mod link;
pub mod missiles;
pub mod mobs;
pub mod motion;
pub mod net;
pub mod packets;
pub mod paths;
pub mod physics;
pub mod play;
pub mod player;
pub mod plugins;
pub mod pool;
mod rcon;
pub mod recipes;
mod script;
pub mod server;
pub mod spawning;
pub mod species;
mod start;
pub mod tracker;
pub mod view;
pub mod windows;
pub mod world;

pub use plugins::{Plugin, PluginCommand};
pub use server::Server;
pub use start::launch;

type Task = Box<dyn FnOnce(&mut Server) + Send>;

/// Alles, was den Spieltakt von aussen erreicht.
pub enum Event {
    Join(Box<net::Join>),
    World(world::Done),
    /// Eingabe an der Konsole
    Console(String),
    /// Befehl ueber RCON. Der Kanal schliesst sich nach der letzten Antwortzeile.
    Remote {
        command: String,
        reply: tokio::sync::mpsc::UnboundedSender<String>,
    },
    /// Im Hintergrund Vorbereitetes, das im Spieltakt abgeschlossen wird
    Task(Task),
    Stop,
}
