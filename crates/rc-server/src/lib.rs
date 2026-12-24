//! RustCraft: an independent, Minecraft-compatible server.
//!
//! As a program it starts through `main.rs`. Anyone writing their own extensions in Rust uses this
//! library and passes them to [`launch`].

#[macro_use]
pub mod log;
pub mod access;
pub mod benches;
pub mod blocks;
pub mod boats;
pub mod boots;
pub mod boss;
pub mod clouds;
pub mod combat;
pub mod commands;
pub mod config;
pub mod crafts;
pub mod effects;
pub mod entity;
pub mod fishing;
pub mod flight;
pub mod folk;
pub mod inbound;
pub mod inventory;
pub mod level;
pub mod life;
pub mod link;
pub mod maps;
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
pub mod props;
pub mod raid;
pub mod rails;
pub mod ranged;
mod rcon;
pub mod recipes;
pub mod ride;
mod script;
pub mod server;
pub mod spawning;
pub mod spears;
pub mod species;
mod start;
mod support;
pub mod tame;
pub mod tracker;
pub mod view;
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
    World(world::Done),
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
