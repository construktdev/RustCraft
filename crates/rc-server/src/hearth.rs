//! Campfires that roast food, and flower pots.

use rc_protocol::BlockPos;
use rc_world::ItemStack;
use rc_world::chunk::{BlockEntity, ChunkPos, ROASTING};

use crate::server::Server;
use crate::vibrations::frequency;
use crate::world::Pid;

/// Number of the smoker's recipes. A campfire knows the same ones, it only takes longer.
const SMOKING: u8 = 2;

impl Server {
    /// Puts food onto a campfire. `false` if it is nothing to roast.
    pub fn use_campfire(&mut self, pid: Pid, pos: BlockPos) -> bool {
        let item = self.players[pid].hand(false).clone();
        if item.is_empty() || self.recipes.smelt(SMOKING, item.id).is_none() {
            return false;
        }
        if !self.may_edit(pid, pos) {
            return true;
        }
        let Some(BlockEntity::Hearth(hearth)) = self.world.entity_mut(pos) else { return false };
        if let Some(slot) = hearth.items.iter().position(ItemStack::is_empty) {
            hearth.items[slot] = item.with_count(1);
            hearth.spent[slot] = 0;
            self.world.hearths.insert(pos);
            self.world.touch_entity(pos);
            self.consume(pid, false);
            self.world.vibrate_block(pos, frequency::CHANGE, true);
        }
        true
    }

    /// Food above the flames gets done, without them it cools down again.
    pub fn tick_hearths(&mut self) {
        for pos in self.world.hearths.iter().copied().collect::<Vec<_>>() {
            let chunk = ChunkPos::of(pos);
            if !self.world.is_simulated(chunk) {
                if !self.world.is_loaded(chunk) {
                    self.world.hearths.remove(&pos);
                }
                continue;
            }
            let laden = |entity: &BlockEntity| entity.slots().iter().any(|item| !item.is_empty());
            if !self.world.entity(pos).is_some_and(laden) {
                self.world.hearths.remove(&pos);
                continue;
            }
            let lit = self.world.flag(self.world.block(pos), "lit");
            let Some(BlockEntity::Hearth(hearth)) = self.world.entity_mut(pos) else { continue };
            let mut done = Vec::new();
            for (item, spent) in hearth.items.iter_mut().zip(&mut hearth.spent).filter(|(item, _)| !item.is_empty()) {
                *spent = if lit { *spent + 1 } else { (*spent - 2).max(0) };
                if *spent >= ROASTING {
                    *spent = 0;
                    done.push(std::mem::take(item));
                }
            }
            for raw in &done {
                let roast =
                    self.recipes.smelt(SMOKING, raw.id).map(|recipe| ItemStack::new(recipe.result, recipe.count));
                self.drop_at(pos, roast.unwrap_or_else(|| raw.clone()));
            }
            if !done.is_empty() {
                self.world.touch_entity(pos);
            }
        }
    }

    /// Puts a plant into a flower pot or takes it out. `false` if the item is none.
    pub fn use_pot(&mut self, pid: Pid, pos: BlockPos, state: u16) -> bool {
        let data = self.data;
        let pot = data.block_of[usize::from(state)];
        let item = self.players[pid].hand(false).clone();
        let plant = data.item(item.id).block.filter(|_| !item.is_empty());
        let filled = plant.and_then(|plant| self.tables.potted.get(&plant)).copied();
        let next = match (self.tables.plant_in(pot), filled) {
            // There is only room for one.
            (Some(_), Some(_)) => return true,
            (None, None) => return false,
            _ if !self.may_edit(pid, pos) => return true,
            (None, Some(filled)) => {
                self.consume(pid, false);
                filled
            }
            (Some(plant), None) => {
                let mut plant = ItemStack::new(data.blocks[usize::from(plant)].item, 1);
                if !self.players[pid].collect(&mut plant) {
                    self.throw(pid, plant);
                }
                data.block_id("flower_pot").unwrap_or(pot)
            }
        };
        self.world.place(pos, data.blocks[usize::from(next)].default_state);
        self.world.vibrate_block(pos, frequency::CHANGE, true);
        true
    }
}
