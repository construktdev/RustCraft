//! What objectives can count: values of players, deaths and everything the game keeps statistics about.

use rc_data::short;

use crate::server::Server;
use crate::teams::{COLORS, color};
use crate::world::Pid;

/// Criteria that stand for themselves
pub const CRITERIA: &[&str] = &[
    "dummy",
    "trigger",
    "deathCount",
    "playerKillCount",
    "totalKillCount",
    "health",
    "food",
    "air",
    "armor",
    "xp",
    "level",
];

/// Statistics about blocks, items or creatures
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deed {
    Mined,
    Crafted,
    Used,
    Broken,
    PickedUp,
    Dropped,
    Killed,
    KilledBy,
}

impl Deed {
    const ALL: [(Self, &'static str, &'static str); 8] = [
        (Self::Mined, "mined", "minecraft:block"),
        (Self::Crafted, "crafted", "minecraft:item"),
        (Self::Used, "used", "minecraft:item"),
        (Self::Broken, "broken", "minecraft:item"),
        (Self::PickedUp, "picked_up", "minecraft:item"),
        (Self::Dropped, "dropped", "minecraft:item"),
        (Self::Killed, "killed", "minecraft:entity_type"),
        (Self::KilledBy, "killed_by", "minecraft:entity_type"),
    ];
}

/// What raises the scores of an objective
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Criterion {
    Dummy,
    Trigger,
    Deaths,
    PlayerKills,
    Kills,
    Health,
    Food,
    Air,
    Armor,
    Experience,
    Level,
    /// Killed someone of the team with this color
    TeamKill(u8),
    /// Was killed by someone of the team with this color
    KilledByTeam(u8),
    /// ID of a block, an item or a creature
    Deed(Deed, i32),
    /// Name of a general statistic without a namespace
    Custom(&'static str),
}

const PLAIN: [Criterion; 11] = [
    Criterion::Dummy,
    Criterion::Trigger,
    Criterion::Deaths,
    Criterion::PlayerKills,
    Criterion::Kills,
    Criterion::Health,
    Criterion::Food,
    Criterion::Air,
    Criterion::Armor,
    Criterion::Experience,
    Criterion::Level,
];

fn entries(registry: &str) -> Box<dyn Iterator<Item = &'static str>> {
    let data = rc_data::data();
    match registry {
        "minecraft:block" => Box::new(data.blocks.iter().map(|block| &*block.name)),
        "minecraft:item" => Box::new(data.items.iter().map(|item| &*item.name)),
        _ => Box::new(data.registry(registry).iter().map(String::as_str)),
    }
}

impl Criterion {
    /// Criteria from worlds that are unknown here count nothing.
    pub fn parse(name: &str) -> Self {
        Self::known(name).unwrap_or(Self::Dummy)
    }

    pub fn known(name: &str) -> Option<Self> {
        if let Some(index) = CRITERIA.iter().position(|known| *known == name) {
            return Some(PLAIN[index]);
        }
        if let Some(team) = name.strip_prefix("teamkill.") {
            return color(team).map(Self::TeamKill);
        }
        if let Some(team) = name.strip_prefix("killedByTeam.") {
            return color(team).map(Self::KilledByTeam);
        }
        // `minecraft.mined:minecraft.stone`, the namespace may be missing
        let (kind, entry) = name.split_once(':')?;
        let plain = |part: &str| match part.split_once('.') {
            Some(("minecraft", name)) => Some(name.to_owned()),
            Some(_) => None,
            None => Some(part.to_owned()),
        };
        let (kind, entry) = (plain(kind)?, plain(entry)?);
        if kind == "custom" {
            return entries("minecraft:custom_stat").map(short).find(|known| *known == entry).map(Self::Custom);
        }
        let (deed, _, registry) = Deed::ALL.into_iter().find(|(_, name, _)| *name == kind)?;
        let id = entries(registry).position(|known| short(known) == entry)?;
        Some(Self::Deed(deed, id as i32))
    }

    pub fn name(self) -> String {
        if let Some(index) = PLAIN.iter().position(|known| *known == self) {
            return CRITERIA[index].to_owned();
        }
        match self {
            Self::TeamKill(color) => format!("teamkill.{}", COLORS[usize::from(color)]),
            Self::KilledByTeam(color) => format!("killedByTeam.{}", COLORS[usize::from(color)]),
            Self::Custom(name) => format!("minecraft.custom:minecraft.{name}"),
            Self::Deed(deed, id) => {
                let (_, kind, registry) = Deed::ALL[deed as usize];
                let entry = entries(registry).nth(id as usize).map_or("air", short);
                format!("minecraft.{kind}:minecraft.{entry}")
            }
            _ => String::new(),
        }
    }

    /// Everything that can be typed after `beginning`, up to a limit
    pub fn suggestions(beginning: &str, most: usize) -> Vec<String> {
        let beginning = beginning.to_ascii_lowercase();
        let fits = |name: &String| name.to_ascii_lowercase().starts_with(&beginning);
        let plain = CRITERIA.iter().map(|name| (*name).to_owned());
        let teams = ["teamkill", "killedByTeam"];
        let teams = teams.iter().flat_map(|kind| COLORS.iter().map(move |color| format!("{kind}.{color}")));
        let custom = entries("minecraft:custom_stat");
        let custom = custom.map(|name| format!("minecraft.custom:minecraft.{}", short(name)));
        let deeds = Deed::ALL.iter().filter(|(_, kind, _)| {
            let start = format!("minecraft.{kind}:");
            start.starts_with(&beginning) || beginning.starts_with(&start)
        });
        let deeds = deeds.flat_map(|(_, kind, registry)| {
            entries(registry).map(move |name| format!("minecraft.{kind}:minecraft.{}", short(name)))
        });
        plain.chain(teams).chain(custom).chain(deeds).filter(fits).take(most).collect()
    }

    pub fn is_statistic(self) -> bool {
        matches!(self, Self::Deed(..) | Self::Custom(_))
    }

    /// Place among the values that follow the players on their own and cannot be set
    pub fn follows(self) -> Option<usize> {
        [Self::Health, Self::Food, Self::Air, Self::Armor, Self::Experience, Self::Level]
            .iter()
            .position(|live| *live == self)
    }

    /// Does the game change the scores, or only commands?
    pub fn happens(self) -> bool {
        !matches!(self, Self::Dummy | Self::Trigger)
    }
}

/// General statistics about blocks someone uses
const USES: &[(&str, &str)] = &[
    ("chest", "open_chest"),
    ("trapped_chest", "trigger_trapped_chest"),
    ("ender_chest", "open_enderchest"),
    ("barrel", "open_barrel"),
    ("hopper", "inspect_hopper"),
    ("dispenser", "inspect_dispenser"),
    ("dropper", "inspect_dropper"),
    ("crafting_table", "interact_with_crafting_table"),
    ("furnace", "interact_with_furnace"),
    ("blast_furnace", "interact_with_blast_furnace"),
    ("smoker", "interact_with_smoker"),
    ("campfire", "interact_with_campfire"),
    ("soul_campfire", "interact_with_campfire"),
    ("lectern", "interact_with_lectern"),
    ("loom", "interact_with_loom"),
    ("cartography_table", "interact_with_cartography_table"),
    ("stonecutter", "interact_with_stonecutter"),
    ("smithing_table", "interact_with_smithing_table"),
    ("grindstone", "interact_with_grindstone"),
    ("anvil", "interact_with_anvil"),
    ("chipped_anvil", "interact_with_anvil"),
    ("damaged_anvil", "interact_with_anvil"),
    ("beacon", "interact_with_beacon"),
    ("brewing_stand", "interact_with_brewingstand"),
    ("cake", "eat_cake_slice"),
    ("bell", "bell_ring"),
    ("note_block", "tune_noteblock"),
    ("flower_pot", "pot_flower"),
];

fn centimeters(distance: f64) -> i32 {
    (distance * 100.0).round() as i32
}

impl Server {
    /// Counts something a player has done. Without an objective for it this costs next to nothing.
    #[inline]
    pub fn count(&mut self, pid: Pid, criterion: Criterion, amount: i32) {
        if amount != 0 && self.board.watches(criterion) {
            self.enter_count(pid, criterion, amount);
        }
    }

    #[cold]
    fn enter_count(&mut self, pid: Pid, criterion: Criterion, amount: i32) {
        if let Some(player) = self.players.get(pid) {
            self.board.tally(player.name(), criterion, amount);
        }
    }

    /// Someone was killed by a player. `kind` is the type of the victim.
    pub fn count_kill(&mut self, killer: Pid, victim: &str, of_player: bool, kind: i32) {
        let Some(name) = self.players.get(killer).map(|player| player.name().to_owned()) else { return };
        self.count(killer, Criterion::Kills, 1);
        if of_player {
            self.count(killer, Criterion::PlayerKills, 1);
        }
        self.count(killer, Criterion::Custom(if of_player { "player_kills" } else { "mob_kills" }), 1);
        self.count(killer, Criterion::Deed(Deed::Killed, kind), 1);
        if !self.board.teams.is_blank() {
            self.count_team_kill(&name, victim);
        }
    }

    /// A player has died. `cause` is the type of whoever is to blame.
    pub fn count_death(&mut self, pid: Pid, cause: Option<i32>) {
        self.count(pid, Criterion::Deaths, 1);
        self.count(pid, Criterion::Custom("deaths"), 1);
        if let Some(cause) = cause {
            self.count(pid, Criterion::Deed(Deed::KilledBy, cause), 1);
        }
        let Some(player) = self.players.get(pid) else { return };
        for clock in ["time_since_death", "time_since_rest"] {
            self.board.restart(player.name(), Criterion::Custom(clock));
        }
    }

    /// A player has used a block.
    pub fn count_use(&mut self, pid: Pid, block: u16) {
        if !self.board.counting {
            return;
        }
        let name = self.data.block(block).short_name();
        let known = USES.iter().find(|(known, _)| *known == name).map(|(_, statistic)| *statistic);
        let statistic = match name {
            _ if known.is_some() => known,
            _ if name.ends_with("shulker_box") => Some("open_shulker_box"),
            _ if name.ends_with("copper_chest") => Some("open_chest"),
            _ if name.starts_with("potted_") => Some("pot_flower"),
            _ => None,
        };
        if let Some(statistic) = statistic {
            self.count(pid, Criterion::Custom(statistic), 1);
        }
    }

    /// Counts the way a player has covered on their own.
    pub fn count_steps(&mut self, pid: Pid, delta: [f64; 3]) {
        if !self.board.counting {
            return;
        }
        let Some(player) = self.players.get(pid) else { return };
        let across = centimeters(delta[0].hypot(delta[2]));
        let whole = centimeters(delta[0].hypot(delta[1]).hypot(delta[2]));
        let block = self.world.block(player.block());
        let (statistic, way) = match () {
            () if player.pose == crate::player::Pose::Swimming => ("swim_one_cm", whole),
            () if self.eyes_in_water(pid) => ("walk_under_water_one_cm", whole),
            () if self.data.fluid[usize::from(block)] == 1 => ("walk_on_water_one_cm", across),
            () if self.tables.of(self.data, block).climbable => ("climb_one_cm", centimeters(delta[1].max(0.0))),
            () if player.ground && player.sprinting => ("sprint_one_cm", across),
            () if player.ground && player.sneaking => ("crouch_one_cm", across),
            () if player.ground => ("walk_one_cm", across),
            () if player.soar.gliding > 0 => ("aviate_one_cm", whole),
            () => ("fly_one_cm", if across > 25 { across } else { 0 }),
        };
        self.count(pid, Criterion::Custom(statistic), way);
    }

    /// Everything that grows with time, and the ways on a mount or in a vehicle
    pub fn tick_statistics(&mut self) {
        if !self.board.counting {
            return;
        }
        for pid in self.players.ids() {
            let Some(player) = self.players.get(pid) else { continue };
            let (alive, resting, sneaking) = (player.alive(), player.sleeping.is_some(), player.sneaking);
            let (vehicle, dim) = (player.vehicle, player.dim);
            let way = centimeters((0..3).map(|i| (player.pos[i] - player.trail[1][i]).powi(2)).sum::<f64>().sqrt());
            for (statistic, running) in [
                ("play_time", true),
                ("total_world_time", true),
                ("time_since_death", alive),
                ("sneak_time", sneaking),
                ("time_since_rest", !resting),
            ] {
                self.count(pid, Criterion::Custom(statistic), i32::from(running));
            }
            let Some(vehicle) = vehicle else { continue };
            let kind = self.visit(dim, |server| {
                let entity = server.entities.get(server.entities.by_id(vehicle)?)?;
                Some(server.kind_name(entity))
            });
            let statistic = match kind {
                Some("pig") => "pig_one_cm",
                Some("strider") => "strider_one_cm",
                Some("happy_ghast") => "happy_ghast_one_cm",
                Some(name) if name.ends_with("minecart") => "minecart_one_cm",
                Some(name) if name.ends_with("boat") || name.ends_with("raft") => "boat_one_cm",
                Some(name) if name.ends_with("nautilus") => "nautilus_one_cm",
                Some(name) if name.ends_with("horse") || matches!(name, "donkey" | "mule" | "camel" | "llama") => {
                    "horse_one_cm"
                }
                _ => continue,
            };
            self.count(pid, Criterion::Custom(statistic), way);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn criteria_keep_their_names() {
        if crate::circuits::game_data().is_none() {
            return;
        }
        for name in [
            "dummy",
            "level",
            "teamkill.dark_red",
            "killedByTeam.gold",
            "minecraft.mined:minecraft.stone",
            "minecraft.picked_up:minecraft.diamond",
            "minecraft.killed_by:minecraft.zombie",
            "minecraft.custom:minecraft.jump",
        ] {
            assert_eq!(Criterion::known(name).map(Criterion::name).as_deref(), Some(name));
        }
        assert_eq!(Criterion::known("mined:stone"), Criterion::known("minecraft.mined:minecraft.stone"));
        for broken in ["", "minecraft.mined:minecraft.nothing", "minecraft.eaten:minecraft.stone", "teamkill.pink"] {
            assert_eq!(Criterion::known(broken), None, "{broken}");
        }
        assert!(Criterion::suggestions("", 20).len() == 20);
        let ores = Criterion::suggestions("minecraft.mined:minecraft.diam", 20);
        assert_eq!(ores, ["minecraft.mined:minecraft.diamond_ore", "minecraft.mined:minecraft.diamond_block"]);
        // Everything in the tables really exists.
        for (block, statistic) in USES {
            assert!(rc_data::data().block_id(block).is_some(), "{block}");
            assert!(Criterion::known(&format!("minecraft.custom:minecraft.{statistic}")).is_some(), "{statistic}");
        }
        let source = include_str!("stats.rs");
        for name in source.split('"').filter(|part| part.ends_with("_one_cm") && !part.starts_with('_')) {
            assert!(Criterion::known(&format!("minecraft.custom:minecraft.{name}")).is_some(), "{name}");
        }
    }
}
