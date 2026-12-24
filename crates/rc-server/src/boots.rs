//! Enchantments on boots that work with the ground: frost walker and soul speed.

use rc_protocol::BlockPos;

use crate::inventory::ARMOR;
use crate::missiles::level_of;
use crate::player::GameMode;
use crate::server::Server;
use crate::world::{Pid, TickKind};

const BOOTS: usize = ARMOR + 3;

impl Server {
    /// Lets the boots work as soon as their wearer enters another block.
    pub fn tick_boots(&mut self, pid: Pid) {
        let player = &mut self.players[pid];
        let boots = &player.items[BOOTS];
        if boots.is_empty() && player.soul == 0 {
            player.trod = None;
            return;
        }
        let (frost, soul) = (level_of(boots, "frost_walker"), level_of(boots, "soul_speed"));
        let (block, ground) = (player.block(), player.ground);
        let bound = player.mode != GameMode::Spectator && !player.flying && player.vehicle.is_none();
        let entered = player.trod != Some(block);
        if entered && ground {
            player.trod = Some(block);
        }
        let old = player.soul;
        let under = [player.pos[0], player.pos[1] - 0.5, player.pos[2]].map(|v| v.floor() as i32);
        let under = self.world.block(BlockPos::new(under[0], under[1], under[2]));
        let souls = matches!(self.data.block(under).short_name(), "soul_sand" | "soul_soil");
        // In midair it lasts, so that jumping does not slow anyone down.
        let carried = bound && soul > 0 && if ground { souls } else { old > 0 };
        let new = if carried { soul } else { 0 };
        if new != old {
            self.players[pid].soul = new;
            self.update_abilities(pid);
            self.update_attributes(pid);
        }
        if !(bound && ground && entered) {
            return;
        }
        if carried && self.rng.f32() < 0.04 && self.players[pid].mode != GameMode::Creative {
            let player = &mut self.players[pid];
            let unbreaking = level_of(&player.items[BOOTS], "unbreaking").max(0) as f32;
            if self.rng.f32() < 0.6 + 0.4 / (unbreaking + 1.0) {
                player.items[BOOTS].wear(self.data, 1);
            }
        }
        if frost > 0 {
            self.freeze(pid, block, (2 + frost).min(16));
        }
    }

    /// Turns still water around the feet into ice that thaws again.
    fn freeze(&mut self, pid: Pid, feet: BlockPos, radius: i32) {
        let Some(ice) = self.data.parse_state("frosted_ice") else { return };
        let [x, _, z] = self.players[pid].pos;
        for i in 0..(2 * radius + 1).pow(2) {
            let (dx, dz) = (i % (2 * radius + 1) - radius, i / (2 * radius + 1) - radius);
            let pos = feet.offset(dx, -1, dz);
            let away = (f64::from(pos.x) + 0.5 - x).hypot(f64::from(pos.z) + 0.5 - z);
            let open = self.world.get(pos) == Some(self.data.known.water)
                && self.data.is_air(self.world.block(pos.offset(0, 1, 0)));
            if away < f64::from(radius) && open && !self.occupied(pos, ice) {
                self.world.place(pos, ice);
                self.world.schedule(pos, 60 + u64::from(self.rng.below(60)), TickKind::Block);
            }
        }
    }
}
