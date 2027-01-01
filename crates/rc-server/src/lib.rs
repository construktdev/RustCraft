//! RustCraft: an independent, Minecraft-compatible server.
//!
//! As a program it starts through `main.rs`. Anyone writing their own extensions in Rust uses this
//! library and passes them to [`launch`].

#[macro_use]
pub mod log;
pub mod access;
pub mod bars;
pub mod bees;
pub mod benches;
pub mod blocks;
pub mod boats;
pub mod boots;
pub mod boss;
pub mod cargo;
#[cfg(test)]
mod circuits;
pub mod clouds;
pub mod combat;
pub mod commands;
pub mod config;
pub mod content;
pub mod crafts;
pub mod datum;
pub mod dragon;
pub mod effects;
pub mod ender;
pub mod entity;
pub mod execute;
pub mod fiends;
pub mod fire;
pub mod fishing;
pub mod flight;
pub mod folk;
pub mod functions;
pub mod hearth;
pub mod horsemen;
pub mod inbound;
pub mod inventory;
pub mod lair;
pub mod level;
pub mod life;
pub mod link;
pub mod machines;
pub mod maps;
pub mod missiles;
pub mod mobs;
pub mod motion;
pub mod net;
pub mod orders;
pub mod packets;
pub mod packs;
pub mod paths;
pub mod physics;
pub mod piglins;
pub mod pistons;
pub mod play;
pub mod player;
pub mod plugins;
pub mod pool;
pub mod portals;
pub mod predicates;
pub mod props;
pub mod raid;
pub mod rails;
pub mod ranged;
mod rcon;
pub mod realm;
pub mod recipes;
mod redstone;
pub mod ride;
pub mod scores;
mod script;
pub mod selectors;
pub mod server;
pub mod spawners;
pub mod spawning;
pub mod spears;
pub mod species;
mod start;
pub mod stats;
pub mod storms;
mod support;
pub mod tame;
pub mod teams;
pub mod tracker;
pub mod tribes;
pub mod vibrations;
pub mod view;
pub mod voyage;
pub mod windows;
pub mod workshop;
pub mod world;

pub use plugins::{Plugin, PluginCommand};
pub use server::Server;
pub use start::launch;

type Task = Box<dyn FnOnce(&mut Server) + Send>;

/// Everything that reaches the game loop from outside.
pub enum Event {
    Join(Box<net::Join>),
    World(rc_world::Dim, world::Done),
    /// Input at the console
    Console(String),
    /// Command over RCON. The channel closes after the last line of the answer.
    Remote {
        command: String,
        reply: tokio::sync::mpsc::UnboundedSender<String>,
    },
    /// Something prepared in the background that is completed in the game loop
    Task(Task),
    Stop,
}
