//! Eine einkompilierte Erweiterung: Schleimbloecke als Sprungfelder und eine Rangliste
//! der abgebauten Bloecke.
//!
//! Start: `cargo run --release --example native_plugin -- --dir run`

use std::collections::HashMap;
use std::process::ExitCode;

use rc_protocol::BlockPos;
use rc_server::commands::Source;
use rc_server::world::Pid;
use rc_server::{Plugin, PluginCommand, Server};

#[derive(Default)]
struct Playground {
    broken: HashMap<String, u32>,
}

impl Plugin for Playground {
    fn name(&self) -> &str {
        "Spielplatz"
    }

    fn commands(&self) -> Vec<PluginCommand> {
        vec![PluginCommand { name: "rangliste".into(), about: "Wer hat am meisten abgebaut?".into(), level: 0 }]
    }

    fn on_tick(&mut self, server: &mut Server) {
        let slime = server.data.parse_state("slime_block");
        for (_, player) in server.players.iter_mut() {
            let feet = player.block();
            let below = server.world.block(BlockPos::new(feet.x, feet.y - 1, feet.z));
            if player.ground && Some(below) == slime {
                let [x, _, z] = player.direction();
                player.impulse = Some([x * 0.8, 1.2, z * 0.8]);
            }
        }
    }

    fn on_break(&mut self, server: &mut Server, player: Pid, _: BlockPos, _: u16) -> bool {
        *self.broken.entry(server.players[player].name().to_owned()).or_default() += 1;
        true
    }

    fn on_command(&mut self, server: &mut Server, source: &mut Source, name: &str, _: &[&str]) -> bool {
        if name != "rangliste" {
            return false;
        }
        let mut list: Vec<_> = self.broken.iter().collect();
        list.sort_by(|a, b| b.1.cmp(a.1));
        for (place, (name, count)) in list.into_iter().take(10).enumerate() {
            server.reply(source, format!("{}. {name}: {count}", place + 1));
        }
        true
    }
}

fn main() -> ExitCode {
    rc_server::launch(vec![Box::new(Playground::default())])
}
