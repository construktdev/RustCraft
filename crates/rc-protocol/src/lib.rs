//! Protocol layer of RustCraft: data types, frames, encryption, NBT and text.
//!
//! This crate knows no fixed packet IDs. They are resolved by name at runtime (see `rc-data`), so
//! that a new game version does not end up here.

pub mod buf;
pub mod crypto;
pub mod frame;
pub mod nbt;
pub mod snbt;
pub mod text;

pub use buf::{BlockPos, DecodeError, Reader, Uuid, Write};
pub use nbt::{Compound, Nbt};
pub use text::{Color, Text};
