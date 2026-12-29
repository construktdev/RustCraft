//! Command blocks: on impulse, repeating or in a chain, and the carts that carry one.

use std::sync::Arc;

use parking_lot::Mutex;
use rc_protocol::text::Color;
use rc_protocol::{BlockPos, Text};
use rc_world::chunk::{BlockEntity, Order};
use rc_world::item::plain_text;

use crate::blocks::{opposite, step};
use crate::commands::Source;
use crate::entity::Kind;
use crate::packets;
use crate::player::GameMode;
use crate::props::Prop;
use crate::redstone::Part;
use crate::server::Server;
use crate::world::{Pid, TickKind, World};

/// Permission level of command blocks, and the one players need to edit them
pub const LEVEL: u8 = 2;
/// A cart on an activator rail repeats its command after this many ticks.
const PAUSE: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Follows the command block pointing at it
    Chain,
    Repeat,
    Impulse,
}

impl Mode {
    /// In the order of the network
    pub fn by_id(id: i32) -> Option<Self> {
        [Self::Chain, Self::Repeat, Self::Impulse].get(usize::try_from(id).ok()?).copied()
    }

    fn block(self) -> &'static str {
        match self {
            Self::Chain => "chain_command_block",
            Self::Repeat => "repeating_command_block",
            Self::Impulse => "command_block",
        }
    }
}

/// Where a command of a command block starts, and what comes back
#[derive(Clone)]
pub struct Post {
    pub name: String,
    pub pos: [f64; 3],
    pub yaw: f32,
    /// Shared by all branches of the command
    pub heard: Arc<Mutex<Option<Text>>>,
}

fn post(order: &Order, pos: [f64; 3], yaw: f32) -> Post {
    let name = order.name.as_ref().and_then(plain_text).unwrap_or_else(|| "@".into());
    Post { name, pos, yaw, heard: Arc::default() }
}

impl World {
    pub fn order(&self, pos: BlockPos) -> Option<&Order> {
        match self.entity(pos)? {
            BlockEntity::Order(order) => Some(order),
            _ => None,
        }
    }

    fn order_mut(&mut self, pos: BlockPos) -> Option<&mut Order> {
        self.order(pos)?;
        match self.entity_mut(pos)? {
            BlockEntity::Order(order) => Some(order),
            _ => None,
        }
    }

    fn order_mode(&self, state: u16) -> Mode {
        match self.data.block(state).short_name() {
            "chain_command_block" => Mode::Chain,
            "repeating_command_block" => Mode::Repeat,
            _ => Mode::Impulse,
        }
    }

    /// Checks and notes whether the block behind a conditional one was successful.
    fn meets_condition(&mut self, pos: BlockPos, state: u16) -> bool {
        let behind = step(pos, opposite(self.facing(state)));
        let met = !self.flag(state, "conditional") || self.order(behind).is_some_and(|order| order.result > 0);
        if self.order(pos).is_some_and(|order| order.met != met)
            && let Some(order) = self.order_mut(pos)
        {
            order.met = met;
        }
        met
    }

    fn set_off(&mut self, pos: BlockPos, state: u16) {
        self.meets_condition(pos, state);
        self.schedule(pos, 1, TickKind::Block);
    }

    /// The signal at a command block may have changed.
    pub fn poke_order(&mut self, pos: BlockPos, state: u16) {
        let on = self.powered(pos);
        if self.order(pos).is_none_or(|order| order.powered == on) {
            return;
        }
        let Some(order) = self.order_mut(pos) else { return };
        order.powered = on;
        if on && !order.auto && self.order_mode(state) != Mode::Chain {
            self.set_off(pos, state);
        }
    }

    fn reset_order(&mut self, pos: BlockPos) {
        if self.order(pos).is_some_and(|order| order.result != 0)
            && let Some(order) = self.order_mut(pos)
        {
            order.result = 0;
        }
    }
}

impl Server {
    /// Both the server settings and the game rule have to allow it.
    fn takes_orders(&self) -> bool {
        self.config.command_blocks && self.level.rules.command_blocks_work
    }

    /// May this player place, edit and remove command blocks?
    pub fn commands_blocks(&self, pid: Pid) -> bool {
        let player = &self.players[pid];
        player.mode == GameMode::Creative && player.level >= LEVEL
    }

    /// Is this one of the blocks that only operators may touch?
    pub fn is_reserved(&self, state: u16) -> bool {
        let kind = &*self.data.block(state).kind;
        matches!(kind, "CommandBlock" | "StructureBlock" | "JigsawBlock" | "TestBlock" | "TestInstanceBlock")
    }

    /// Shows a player what a command block contains.
    pub fn open_order(&mut self, pid: Pid, pos: BlockPos, state: u16) {
        if let Some(order) = self.world.order(pos) {
            let packet = packets::block_entity(pos, self.data.block(state).block_entity, order.to_nbt());
            self.players[pid].out.send(packet);
        }
    }

    /// A player has filled in a command block. The flags are: note the answer, conditional, always active.
    pub fn write_order(&mut self, pid: Pid, pos: BlockPos, command: String, mode: Mode, flags: u8) {
        if !self.commands_blocks(pid) {
            self.players[pid].message(Text::translate("advMode.notAllowed", Vec::new()));
            return;
        }
        let old = self.world.block(pos);
        if self.world.order(pos).is_none() {
            return;
        }
        let Some(block) = self.data.block_id(mode.block()) else { return };
        let before = self.world.order_mode(old);
        let state = self.data.blocks[usize::from(block)].default_state;
        let facing = self.data.prop(old, "facing").unwrap_or("north");
        let state = self.world.flagged(self.data.with(state, "facing", facing), "conditional", flags & 2 != 0);
        if state != old {
            self.world.set(pos, state);
        }
        let Some(order) = self.world.order_mut(pos) else { return };
        let (auto, was) = (flags & 4 != 0, order.auto);
        order.command.clone_from(&command);
        order.track = flags & 1 != 0;
        if !order.track {
            order.output = None;
        }
        order.auto = auto;
        let powered = order.powered;
        let started = auto && !was && !powered && mode != Mode::Chain;
        let switched = mode != before && mode == Mode::Repeat && (powered || auto);
        if started || switched {
            self.world.set_off(pos, state);
        }
        self.open_order(pid, pos, state);
        self.confirm_order(pid, &command);
    }

    /// The same for a cart
    pub fn write_cart_order(&mut self, pid: Pid, entity: i32, command: String, track: bool) {
        if !self.commands_blocks(pid) {
            self.players[pid].message(Text::translate("advMode.notAllowed", Vec::new()));
            return;
        }
        if self.change_cart_order(entity, |order| {
            order.command.clone_from(&command);
            order.track = track;
            if !track {
                order.output = None;
            }
        }) {
            self.confirm_order(pid, &command);
        }
    }

    fn confirm_order(&mut self, pid: Pid, command: &str) {
        if !command.is_empty() {
            let key = if self.takes_orders() { "advMode.setCommand.success" } else { "advMode.setCommand.disabled" };
            self.players[pid].message(Text::translate(key, vec![Text::new(command)]));
        }
    }

    /// Changes the command of a cart and shows it to everyone nearby. `false` if there is no such cart.
    fn change_cart_order(&mut self, id: i32, change: impl FnOnce(&mut Order)) -> bool {
        let Some(index) = self.entities.by_id(id) else { return false };
        let Some(entity) = self.entities.get_mut(index) else { return false };
        let Kind::Prop(prop) = &mut entity.kind else { return false };
        let Prop::Cart(cart) = &mut **prop else { return false };
        let Some(order) = &mut cart.order else { return false };
        change(order);
        let (cell, meta) = (entity.cell, entity.metadata());
        self.tracker.emit(cell, &meta);
        self.world.touch(cell);
        true
    }

    /// A scheduled tick of a command block
    pub fn run_order(&mut self, pos: BlockPos, state: u16) {
        let Some(order) = self.world.order(pos) else { return };
        let conditional = self.world.flag(state, "conditional");
        let met = match self.world.order_mode(state) {
            Mode::Chain => return,
            Mode::Impulse => order.met,
            Mode::Repeat => {
                let met = order.met;
                self.world.meets_condition(pos, state);
                met
            }
        };
        if met {
            self.obey(pos, state);
            self.follow_chain(pos, state);
        } else if conditional {
            self.world.reset_order(pos);
        }
        // The command may have changed its own block.
        let again = self.world.order_mode(state) == Mode::Repeat
            && self.world.block(pos) == state
            && self.world.order(pos).is_some_and(|order| order.powered || order.auto);
        if again {
            self.world.schedule(pos, 1, TickKind::Block);
        }
    }

    /// Runs all blocks of the chain that begins behind this one.
    fn follow_chain(&mut self, start: BlockPos, state: u16) {
        let most = self.level.rules.max_command_sequence_length;
        let (mut pos, mut facing) = (start, self.world.facing(state));
        for _ in 0..most {
            pos = step(pos, facing);
            let state = self.world.block(pos);
            if self.world.part(state) != Part::Command || self.world.order_mode(state) != Mode::Chain {
                return;
            }
            let Some(order) = self.world.order(pos) else { return };
            if order.powered || order.auto {
                if self.world.meets_condition(pos, state) {
                    // Whoever already had their turn in this tick ends the chain, otherwise a ring would never end.
                    if !self.obey(pos, state) {
                        return;
                    }
                } else {
                    self.world.reset_order(pos);
                }
            }
            facing = self.world.facing(state);
        }
        warning!("The chain of command blocks at {start} is longer than {most} blocks");
    }

    /// Runs the command of a block. `false` if it already ran in this tick.
    fn obey(&mut self, pos: BlockPos, state: u16) -> bool {
        let Some(order) = self.world.order(pos).cloned() else { return false };
        let center = [pos.x, pos.y, pos.z].map(|v| f64::from(v) + 0.5);
        let yaw = [270.0, 270.0, 180.0, 0.0, 90.0, 270.0][self.world.facing(state)];
        let Some(done) = self.perform(&order, center, yaw) else { return false };
        if let Some(order) = self.world.order_mut(pos) {
            done.note(order);
        }
        true
    }

    /// Carts on activator rails whose turn has come
    pub fn tick_order_carts(&mut self) {
        for id in std::mem::take(&mut self.callers) {
            let Some(entity) = self.entities.by_id(id).and_then(|index| self.entities.get(index)) else { continue };
            let Kind::Prop(prop) = &entity.kind else { continue };
            let Prop::Cart(cart) = &**prop else { continue };
            let Some(order) = cart.order.clone() else { continue };
            let (pos, yaw) = (entity.pos, entity.yaw);
            if let Some(done) = self.perform(&order, pos, yaw) {
                self.change_cart_order(id, |order| done.note(order));
            }
        }
    }

    /// Notes that a cart stands on a powered activator rail.
    pub fn call_cart(&mut self, id: i32, ready: &mut u64) {
        if self.world.tick >= *ready {
            *ready = self.world.tick + PAUSE;
            self.callers.push(id);
        }
    }

    fn perform(&mut self, order: &Order, pos: [f64; 3], yaw: f32) -> Option<Done> {
        let now = self.world.tick as i64;
        if order.last == Some(now) {
            return None;
        }
        let mut done = Done { result: 0, output: order.output.clone().map(Some), last: Some(now) };
        if order.command.eq_ignore_ascii_case("Searge") {
            // A small joke of the game
            done = Done { result: 1, output: Some(Some("#itzlipofutzli".into())), last: order.last };
        } else if self.takes_orders() && !order.command.is_empty() {
            let post = post(order, pos, yaw);
            let heard = post.heard.clone();
            let count = self.execute(&mut Source::Block(Box::new(post)), &order.command);
            done.result = i32::try_from(count).unwrap_or(i32::MAX);
            let heard = heard.lock().take();
            done.output = Some(heard.map(|text| text.to_nbt()));
        }
        Some(done)
    }

    /// Answer to a command block: it notes the last one, and operators read along.
    pub fn answer_block(&mut self, post: &Post, text: &Text, success: bool) {
        let time = chrono::Local::now().format("[%H:%M:%S] ").to_string();
        *post.heard.lock() = Some(Text::new(time).push(text.clone()));
        if success && self.level.rules.command_block_output {
            let line = Text::translate("chat.type.admin", vec![Text::new(post.name.as_str()), text.clone()]);
            let packet = packets::system_chat(&line.color(Color::Gray).italic(true), false);
            for (_, player) in self.players.iter_mut().filter(|(_, player)| player.level >= LEVEL) {
                player.out.send(packet.clone());
            }
            info!("[{}: {}]", post.name, text.ansi());
        }
    }
}

/// What a command left behind in its block
struct Done {
    result: i32,
    output: Option<Option<rc_protocol::Nbt>>,
    last: Option<i64>,
}

impl Done {
    fn note(self, order: &mut Order) {
        order.result = self.result;
        order.output = self.output.flatten().filter(|_| order.track);
        order.last = self.last.filter(|_| !order.untimed);
    }
}
