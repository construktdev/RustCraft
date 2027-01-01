//! Resolves packet names into the IDs of the loaded game version.

use std::collections::BTreeMap;

type Table = BTreeMap<String, i32>;

fn lookup(table: &Table, group: &str, name: &str) -> Result<i32, String> {
    table.get(name).copied().ok_or_else(|| format!("Packet {group}/{name} is missing from the game data"))
}

macro_rules! outbound {
    ($(#[$meta:meta])* $name:ident = $group:literal { $($field:ident),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default)]
        pub struct $name { $(pub $field: i32,)* }

        impl $name {
            fn load(tables: &BTreeMap<String, Table>) -> Result<Self, String> {
                let table = tables.get($group).ok_or(concat!("Packet table missing: ", $group))?;
                Ok(Self { $($field: lookup(table, $group, stringify!($field))?,)* })
            }
        }
    };
}

macro_rules! inbound {
    ($(#[$meta:meta])* $name:ident = $group:literal { $($variant:ident = $text:literal),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($variant,)* }

        impl $name {
            pub const ALL: &[(Self, &str)] = &[$((Self::$variant, $text),)*];

            fn load(tables: &BTreeMap<String, Table>) -> Result<Vec<Option<Self>>, String> {
                let table = tables.get($group).ok_or(concat!("Packet table missing: ", $group))?;
                let size = table.values().copied().max().unwrap_or(0) as usize + 1;
                let mut out = vec![None; size];
                for (variant, name) in Self::ALL {
                    out[lookup(table, $group, name)? as usize] = Some(*variant);
                }
                Ok(out)
            }
        }
    };
}

outbound!(LoginOut = "login/clientbound" {
    login_disconnect, hello, login_finished, login_compression, custom_query,
});

outbound!(ConfigOut = "configuration/clientbound" {
    custom_payload, disconnect, finish_configuration, keep_alive, registry_data,
    update_enabled_features, update_tags, select_known_packs,
});

outbound!(PlayOut = "play/clientbound" {
    add_entity, animate, block_changed_ack, block_destruction, block_entity_data, block_event, boss_event,
    block_update, change_difficulty, chunk_batch_finished, chunk_batch_start,
    cooldown, remove_mob_effect, update_mob_effect,
    command_suggestions, commands, container_close, container_set_content, container_set_data,
    container_set_slot, custom_payload, damage_event, disconnect, entity_event,
    entity_position_sync, forget_level_chunk, game_event, hurt_animation, keep_alive,
    level_chunk_with_light, level_event, light_update, login, move_entity_pos,
    move_entity_pos_rot, move_entity_rot, open_screen, ping, player_abilities,
    player_combat_kill, player_info_remove, player_info_update, player_position,
    remove_entities, respawn, rotate_head, section_blocks_update, server_data,
    set_action_bar_text, set_chunk_cache_center, set_chunk_cache_radius, set_cursor_item,
    set_default_spawn_position, set_entity_data, set_entity_motion, set_equipment,
    set_experience, set_health, set_held_slot, set_player_inventory, set_simulation_distance,
    set_subtitle_text, set_time, set_title_text, set_titles_animation, sound,
    swing_animation, system_chat, tab_list, take_item_entity, update_attributes,
    pong_response, open_sign_editor, update_recipes, open_book, clear_titles, explode,
    set_passengers, set_entity_link, merchant_offers, mount_screen_open, move_vehicle,
    map_item_data, level_particles, set_objective, set_display_objective, set_score, reset_score,
    set_player_team,
});

inbound!(LoginIn = "login/serverbound" {
    Hello = "hello",
    Key = "key",
    CustomQueryAnswer = "custom_query_answer",
    LoginAcknowledged = "login_acknowledged",
    CookieResponse = "cookie_response",
});

inbound!(ConfigIn = "configuration/serverbound" {
    ClientInformation = "client_information",
    CustomPayload = "custom_payload",
    FinishConfiguration = "finish_configuration",
    KeepAlive = "keep_alive",
    Pong = "pong",
    SelectKnownPacks = "select_known_packs",
});

inbound!(PlayIn = "play/serverbound" {
    AcceptTeleportation = "accept_teleportation",
    Attack = "attack",
    ChangeGameMode = "change_game_mode",
    Chat = "chat",
    ChatCommand = "chat_command",
    ChatCommandSigned = "chat_command_signed",
    ChunkBatchReceived = "chunk_batch_received",
    ClientCommand = "client_command",
    ClientInformation = "client_information",
    CommandSuggestion = "command_suggestion",
    ContainerButtonClick = "container_button_click",
    ContainerClick = "container_click",
    ContainerClose = "container_close",
    ContainerSlotStateChanged = "container_slot_state_changed",
    CustomPayload = "custom_payload",
    EditBook = "edit_book",
    Interact = "interact",
    KeepAlive = "keep_alive",
    MovePlayerPos = "move_player_pos",
    MovePlayerPosRot = "move_player_pos_rot",
    MovePlayerRot = "move_player_rot",
    MovePlayerStatusOnly = "move_player_status_only",
    MoveVehicle = "move_vehicle",
    PaddleBoat = "paddle_boat",
    PickItemFromBlock = "pick_item_from_block",
    PingRequest = "ping_request",
    PlayerAbilities = "player_abilities",
    PlayerAction = "player_action",
    PlayerCommand = "player_command",
    PlayerInput = "player_input",
    PlayerLoaded = "player_loaded",
    Punch = "punch",
    RenameItem = "rename_item",
    SelectTrade = "select_trade",
    SetBeacon = "set_beacon",
    SetCarriedItem = "set_carried_item",
    SetCommandBlock = "set_command_block",
    SetCommandMinecart = "set_command_minecart",
    SetCreativeModeSlot = "set_creative_mode_slot",
    SignUpdate = "sign_update",
    UseItemOn = "use_item_on",
    UseItem = "use_item",
});

fn position<T: PartialEq + Copy>(table: &[Option<T>], kind: T) -> i32 {
    table.iter().position(|entry| *entry == Some(kind)).map_or(-1, |id| id as i32)
}

/// All packet tables of a game version.
#[derive(Debug)]
pub struct Packets {
    pub login_out: LoginOut,
    pub config_out: ConfigOut,
    pub play_out: PlayOut,
    login_in: Vec<Option<LoginIn>>,
    config_in: Vec<Option<ConfigIn>>,
    play_in: Vec<Option<PlayIn>>,
}

impl Packets {
    pub fn load(tables: &BTreeMap<String, Table>) -> Result<Self, String> {
        Ok(Self {
            login_out: LoginOut::load(tables)?,
            config_out: ConfigOut::load(tables)?,
            play_out: PlayOut::load(tables)?,
            login_in: LoginIn::load(tables)?,
            config_in: ConfigIn::load(tables)?,
            play_in: PlayIn::load(tables)?,
        })
    }

    pub fn login_in(&self, id: i32) -> Option<LoginIn> {
        self.login_in.get(id as usize).copied().flatten()
    }

    pub fn config_in(&self, id: i32) -> Option<ConfigIn> {
        self.config_in.get(id as usize).copied().flatten()
    }

    #[inline]
    pub fn play_in(&self, id: i32) -> Option<PlayIn> {
        self.play_in.get(id as usize).copied().flatten()
    }

    /// Opposite direction for test clients. All names are checked on loading.
    pub fn login_id(&self, kind: LoginIn) -> i32 {
        position(&self.login_in, kind)
    }

    pub fn config_id(&self, kind: ConfigIn) -> i32 {
        position(&self.config_in, kind)
    }

    pub fn play_id(&self, kind: PlayIn) -> i32 {
        position(&self.play_in, kind)
    }

    /// Number of known incoming play packets, to detect nonsensical IDs.
    pub fn play_in_count(&self) -> usize {
        self.play_in.len()
    }
}
