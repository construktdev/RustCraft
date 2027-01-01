//! Building blocks for outgoing play packets. Every function returns ID and content, framing only
//! happens in the outbox.

use bytes::BufMut;
use rc_data::ids::PlayOut;
use rc_data::{GameData, data};
use rc_protocol::{BlockPos, Compound, Nbt, Text, Uuid, Write};
use rc_world::{ChunkPos, ItemStack};

use crate::effects::{Effect, Modifier};
use crate::folk::Offer;
use crate::maps::Marker;
use crate::scores::{Format, Note, Objective};
use crate::teams::TeamNote;

pub type Buf = Vec<u8>;

fn ids() -> &'static PlayOut {
    &data().packets.play_out
}

fn begin(id: i32) -> Buf {
    let mut out = Vec::with_capacity(48);
    out.varint(id);
    out
}

/// Events of the `game_event` packet
pub mod game {
    pub const RAIN_START: u8 = 1;
    pub const RAIN_STOP: u8 = 2;
    pub const MODE: u8 = 3;
    /// The credits roll.
    pub const WIN: u8 = 4;
    /// Sound for the shooter after a hit
    pub const ARROW_HIT: u8 = 6;
    pub const RAIN_LEVEL: u8 = 7;
    pub const THUNDER_LEVEL: u8 = 8;
    pub const INSTANT_RESPAWN: u8 = 11;
    /// Without this signal the client stays in the loading screen.
    pub const AWAIT_CHUNKS: u8 = 13;
}

pub mod sound {
    pub const WEATHER: i32 = 3;
    pub const BLOCKS: i32 = 4;
    pub const HOSTILE: i32 = 5;
    pub const NEUTRAL: i32 = 6;
    pub const PLAYERS: i32 = 7;
    pub const AMBIENT: i32 = 8;
}

pub fn game_event(kind: u8, value: f32) -> Buf {
    let mut out = begin(ids().game_event);
    out.put_u8(kind);
    out.put_f32(value);
    out
}

pub fn system_chat(text: &Text, overlay: bool) -> Buf {
    let mut out = begin(ids().system_chat);
    text.write(&mut out);
    out.boolean(overlay);
    out
}

pub fn disconnect(reason: &Text) -> Buf {
    let mut out = begin(ids().disconnect);
    reason.write(&mut out);
    out
}

pub fn keep_alive(id: i64) -> Buf {
    let mut out = begin(ids().keep_alive);
    out.put_i64(id);
    out
}

pub fn pong(id: i64) -> Buf {
    let mut out = begin(ids().pong_response);
    out.put_i64(id);
    out
}

pub fn difficulty(level: i32) -> Buf {
    let mut out = begin(ids().change_difficulty);
    out.varint(level);
    out.boolean(false);
    out
}

pub fn abilities(flags: u8, fly_speed: f32, walk_speed: f32) -> Buf {
    let mut out = begin(ids().player_abilities);
    out.put_u8(flags);
    out.put_f32(fly_speed);
    out.put_f32(walk_speed);
    out
}

pub fn held_slot(slot: usize) -> Buf {
    let mut out = begin(ids().set_held_slot);
    out.varint(slot as i32);
    out
}

pub fn position(teleport: i32, pos: [f64; 3], yaw: f32, pitch: f32) -> Buf {
    let mut out = begin(ids().player_position);
    out.varint(teleport);
    pos.iter().for_each(|v| out.put_f64(*v));
    (0..3).for_each(|_| out.put_f64(0.0));
    out.put_f32(yaw);
    out.put_f32(pitch);
    out.put_i32(0);
    out
}

pub fn health(health: f32, food: i32, saturation: f32) -> Buf {
    let mut out = begin(ids().set_health);
    out.put_f32(health);
    out.varint(food);
    out.put_f32(saturation);
    out
}

pub fn experience(progress: f32, level: i32, total: i32) -> Buf {
    let mut out = begin(ids().set_experience);
    out.put_f32(progress);
    out.varint(level);
    out.varint(total);
    out
}

pub fn spawn_point(dimension: &str, pos: BlockPos, yaw: f32) -> Buf {
    let mut out = begin(ids().set_default_spawn_position);
    out.string(dimension);
    out.position(pos);
    out.put_f32(yaw);
    out.put_f32(0.0);
    out
}

pub fn chunk_center(pos: ChunkPos) -> Buf {
    let mut out = begin(ids().set_chunk_cache_center);
    out.varint(pos.x);
    out.varint(pos.z);
    out
}

pub fn chunk_radius(radius: i32) -> Buf {
    let mut out = begin(ids().set_chunk_cache_radius);
    out.varint(radius);
    out
}

pub fn simulation_distance(distance: i32) -> Buf {
    let mut out = begin(ids().set_simulation_distance);
    out.varint(distance);
    out
}

pub fn forget_chunk(pos: ChunkPos) -> Buf {
    let mut out = begin(ids().forget_level_chunk);
    // The client reads both values as one number, hence z first.
    out.put_i32(pos.z);
    out.put_i32(pos.x);
    out
}

pub fn batch_start() -> Buf {
    begin(ids().chunk_batch_start)
}

pub fn batch_finished(count: i32) -> Buf {
    let mut out = begin(ids().chunk_batch_finished);
    out.varint(count);
    out
}

pub fn block_update(pos: BlockPos, state: u16) -> Buf {
    let mut out = begin(ids().block_update);
    out.position(pos);
    out.varint(i32::from(state));
    out
}

/// Number format of an objective or a score, if it has one
fn number_format(out: &mut Buf, format: Option<&Format>) {
    out.boolean(format.is_some());
    let (id, content) = match format {
        None => return,
        Some(Format::Blank) => (0, None),
        Some(Format::Styled(style)) => (1, Some(Nbt::Compound(style.clone()))),
        Some(Format::Fixed(text)) => (2, Some(text.clone())),
    };
    out.varint(id);
    content.into_iter().for_each(|tag| tag.write_network(out));
}

/// Change of a scoreboard
pub fn board(note: &Note) -> Buf {
    let ids = ids();
    let objective = |name: &str, action: u8, objective: Option<&Objective>| {
        let mut out = begin(ids.set_objective);
        out.string(name);
        out.push(action);
        if let Some(objective) = objective {
            objective.title.write_network(&mut out);
            out.varint(i32::from(objective.hearts));
            number_format(&mut out, objective.format.as_ref());
        }
        out
    };
    match note {
        Note::Added(name, entry) => objective(name, 0, Some(entry)),
        Note::Removed(name) => objective(name, 1, None),
        Note::Changed(name, entry) => objective(name, 2, Some(entry)),
        Note::Shown(slot, name) => {
            let mut out = begin(ids.set_display_objective);
            out.varint(*slot as i32);
            out.string(name.as_deref().unwrap_or_default());
            out
        }
        Note::Score { holder, objective, value, label, format } => {
            let mut out = begin(ids.set_score);
            out.string(holder);
            out.string(objective);
            out.varint(*value);
            out.boolean(label.is_some());
            label.iter().for_each(|label| label.write_network(&mut out));
            number_format(&mut out, format.as_ref());
            out
        }
        Note::Reset(holder, name) => {
            let mut out = begin(ids.reset_score);
            out.string(holder);
            out.boolean(true);
            out.string(name);
            out
        }
        Note::Team(name, change) => team(name, change),
    }
}

fn team(name: &str, change: &TeamNote) -> Buf {
    let mut out = begin(ids().set_player_team);
    out.string(name);
    let (action, team, members) = match change {
        TeamNote::Added(team, members) => (0, Some(team), Some(members)),
        TeamNote::Removed => (1, None, None),
        TeamNote::Changed(team) => (2, Some(team), None),
        TeamNote::Joined(members) => (3, None, Some(members)),
        TeamNote::Left(members) => (4, None, Some(members)),
    };
    out.put_u8(action);
    if let Some(team) = team {
        [&team.title, &team.prefix, &team.suffix].into_iter().for_each(|text| text.write_network(&mut out));
        out.varint(i32::from(team.names));
        out.varint(i32::from(team.pushes));
        out.boolean(team.color.is_some());
        team.color.into_iter().for_each(|color| out.varint(i32::from(color)));
        out.put_u8(u8::from(team.fights) | u8::from(team.sees) << 1);
    }
    if let Some(members) = members {
        out.varint(members.len() as i32);
        members.iter().for_each(|member| out.string(member));
    }
    out
}

/// Content of a block for a single player
pub fn block_entity(pos: BlockPos, kind: i32, content: Compound) -> Buf {
    let mut out = begin(ids().block_entity_data);
    out.position(pos);
    out.varint(kind);
    Nbt::Compound(content).write_network(&mut out);
    out
}

pub fn block_ack(sequence: i32) -> Buf {
    let mut out = begin(ids().block_changed_ack);
    out.varint(sequence);
    out
}

/// Mining progress, `None` removes the cracks.
pub fn block_destruction(entity: i32, pos: BlockPos, stage: Option<u8>) -> Buf {
    let mut out = begin(ids().block_destruction);
    out.varint(entity);
    out.position(pos);
    out.put_u8(stage.unwrap_or(255));
    out
}

pub fn block_event(pos: BlockPos, action: u8, param: u8, block: u16) -> Buf {
    let mut out = begin(ids().block_event);
    out.position(pos);
    out.put_u8(action);
    out.put_u8(param);
    out.varint(i32::from(block));
    out
}

/// Simple particles without data of their own
pub fn particles(kind: i32, at: [f64; 3], count: i32, spread: [f32; 3], speed: f32) -> Buf {
    let mut out = begin(ids().level_particles);
    out.varint(kind);
    // Neither beyond the limit of the client nor at any distance
    out.extend_from_slice(&[0, 0]);
    at.iter().for_each(|v| out.put_f64(*v));
    spread.iter().chain(&[speed; 3]).for_each(|v| out.put_f32(*v));
    out.varint(count);
    out.varint(0);
    out
}

/// A vibration flying to a sensor
pub fn ripple(kind: i32, from: [f64; 3], pos: BlockPos, ticks: i32) -> Buf {
    let mut out = begin(ids().level_particles);
    out.varint(kind);
    // The target is a block, not an entity.
    out.varint(0);
    out.position(pos);
    out.varint(ticks);
    out.extend_from_slice(&[0, 0]);
    from.iter().for_each(|v| out.put_f64(*v));
    [0f32; 6].iter().for_each(|v| out.put_f32(*v));
    out.varint(1);
    out.varint(0);
    out
}

pub fn level_event(kind: i32, pos: BlockPos, value: i32) -> Buf {
    let mut out = begin(ids().level_event);
    out.put_i32(kind);
    out.position(pos);
    out.put_i32(value);
    out.boolean(false);
    out
}

/// Like [`level_event`], but clients notice it from any distance.
pub fn world_event(kind: i32, pos: BlockPos, value: i32) -> Buf {
    let mut out = level_event(kind, pos, value);
    if let Some(everywhere) = out.last_mut() {
        *everywhere = 1;
    }
    out
}

pub fn sound(id: i32, category: i32, pos: [f64; 3], volume: f32, pitch: f32, seed: i64) -> Buf {
    let mut out = begin(ids().sound);
    out.varint(id + 1);
    out.varint(category);
    pos.iter().for_each(|v| out.put_i32((v * 8.0) as i32));
    out.put_f32(volume);
    out.put_f32(pitch);
    out.put_i64(seed);
    out
}

pub struct Spawn {
    pub id: i32,
    pub uuid: Uuid,
    pub kind: i32,
    pub pos: [f64; 3],
    pub velocity: [f64; 3],
    pub yaw: f32,
    pub pitch: f32,
    pub head: f32,
    pub data: i32,
}

pub fn add_entity(spawn: &Spawn) -> Buf {
    let mut out = begin(ids().add_entity);
    out.varint(spawn.id);
    out.uuid(spawn.uuid);
    out.varint(spawn.kind);
    spawn.pos.iter().for_each(|v| out.put_f64(*v));
    let [x, y, z] = spawn.velocity;
    out.low_precision_vec(x, y, z);
    out.angle(spawn.pitch);
    out.angle(spawn.yaw);
    out.angle(spawn.head);
    out.varint(spawn.data);
    out
}

pub fn remove_entities(entities: &[i32]) -> Buf {
    let mut out = begin(ids().remove_entities);
    out.varint(entities.len() as i32);
    entities.iter().for_each(|id| out.varint(*id));
    out
}

pub fn entity_event(entity: i32, event: u8) -> Buf {
    let mut out = begin(ids().entity_event);
    out.put_i32(entity);
    out.put_u8(event);
    out
}

pub fn motion(entity: i32, velocity: [f64; 3]) -> Buf {
    let mut out = begin(ids().set_entity_motion);
    out.varint(entity);
    out.low_precision_vec(velocity[0], velocity[1], velocity[2]);
    out
}

/// Who sits on this entity.
pub fn passengers(vehicle: i32, riders: &[i32]) -> Buf {
    let mut out = begin(ids().set_passengers);
    out.varint(vehicle);
    out.varint(riders.len() as i32);
    riders.iter().for_each(|rider| out.varint(*rider));
    out
}

/// Ties a creature to its holder, 0 = nobody.
pub fn link(leashed: i32, holder: i32) -> Buf {
    let mut out = begin(ids().set_entity_link);
    out.put_i32(leashed);
    out.put_i32(holder);
    out
}

/// Puts the vehicle a client steers itself back in its place.
pub fn move_vehicle(pos: [f64; 3], yaw: f32, pitch: f32) -> Buf {
    let mut out = begin(ids().move_vehicle);
    pos.iter().for_each(|v| out.put_f64(*v));
    out.put_f32(yaw);
    out.put_f32(pitch);
    out
}

/// Window of a rideable animal, `columns` of three slots each for its luggage
pub fn mount_screen(window: i32, columns: i32, entity: i32) -> Buf {
    let mut out = begin(ids().mount_screen_open);
    out.varint(window);
    out.varint(columns);
    out.put_i32(entity);
    out
}

/// `stab` is the duration of a thrust, otherwise the hand just swings.
pub fn swing(entity: i32, offhand: bool, stab: Option<i32>) -> Buf {
    let mut out = begin(ids().swing_animation);
    out.varint(entity);
    out.varint(i32::from(offhand));
    out.varint(if stab.is_some() { 2 } else { 1 });
    out.varint(stab.unwrap_or(6));
    out
}

/// Shock wave including sound and particles, `knock` pushes the recipient away.
pub fn explosion(center: [f64; 3], power: f32, knock: Option<[f64; 3]>, wind: bool) -> Buf {
    let mut out = begin(ids().explode);
    center.iter().for_each(|v| out.put_f64(*v));
    out.put_f32(power);
    out.put_i32(0);
    out.boolean(knock.is_some());
    knock.iter().flatten().for_each(|v| out.put_f64(*v));
    let id = |registry: &str, name: &str| data().registry_id(registry, name).unwrap_or(0);
    let (cloud, bang) = if wind {
        ("minecraft:gust_emitter_small", "minecraft:entity.wind_charge.wind_burst")
    } else {
        ("minecraft:explosion_emitter", "minecraft:entity.generic.explode")
    };
    out.varint(id("minecraft:particle_type", cloud));
    out.varint(id("minecraft:sound_event", bang) + 1);
    // No particles for individual blocks, but with a bang
    out.varint(0);
    out.boolean(true);
    out
}

/// 0 = waking up, 1 = critical hit, 2 = magical hit
pub fn animate(entity: i32, kind: u8) -> Buf {
    let mut out = begin(ids().animate);
    out.varint(entity);
    out.put_u8(kind);
    out
}

pub fn damage(entity: i32, kind: i32, cause: Option<i32>) -> Buf {
    let mut out = begin(ids().damage_event);
    out.varint(entity);
    out.varint(kind);
    let cause = cause.map_or(0, |id| id + 1);
    out.varint(cause);
    out.varint(cause);
    out.boolean(false);
    out
}

pub fn hurt_animation(entity: i32, yaw: f32) -> Buf {
    let mut out = begin(ids().hurt_animation);
    out.varint(entity);
    out.put_f32(yaw);
    out
}

pub fn take_item(item: i32, collector: i32, count: i32) -> Buf {
    let mut out = begin(ids().take_item_entity);
    out.varint(item);
    out.varint(collector);
    out.varint(count);
    out
}

pub fn combat_kill(entity: i32, message: &Text) -> Buf {
    let mut out = begin(ids().player_combat_kill);
    out.varint(entity);
    message.write(&mut out);
    out
}

/// Visible equipment: main hand, off hand, feet, legs, chest, head
pub fn equipment(entity: i32, items: &[(u8, &ItemStack)]) -> Buf {
    let mut out = begin(ids().set_equipment);
    out.varint(entity);
    for (i, (slot, item)) in items.iter().enumerate() {
        let more = if i + 1 < items.len() { 0x80 } else { 0 };
        out.put_u8(slot | more);
        item.write(&mut out);
    }
    out
}

/// Attributes as ID, base value and modifiers. The modifiers stay separate because the client uses
/// the base value for item descriptions.
pub fn attributes(entity: i32, values: &[(i32, f64, Vec<Modifier>)]) -> Buf {
    let mut out = begin(ids().update_attributes);
    out.varint(entity);
    out.varint(values.len() as i32);
    for (attribute, base, modifiers) in values {
        out.varint(*attribute);
        out.put_f64(*base);
        out.varint(modifiers.len() as i32);
        for (name, amount, operation) in modifiers {
            out.string(name);
            out.put_f64(*amount);
            out.varint(i32::from(*operation));
        }
    }
    out
}

pub fn effect(entity: i32, effect: &Effect) -> Buf {
    let mut out = begin(ids().update_mob_effect);
    out.varint(entity);
    out.varint(effect.id);
    out.varint(i32::from(effect.level));
    out.varint(effect.ticks);
    out.put_u8(effect.flags());
    out
}

pub fn remove_effect(entity: i32, id: i32) -> Buf {
    let mut out = begin(ids().remove_mob_effect);
    out.varint(entity);
    out.varint(id);
    out
}

/// Puts an item on cooldown at the client for a few ticks.
pub fn cooldown(item: &str, ticks: u32) -> Buf {
    let mut out = begin(ids().cooldown);
    out.string(item);
    out.varint(ticks as i32);
    out
}

pub fn container_content(window: i32, state: i32, slots: &[ItemStack], cursor: &ItemStack) -> Buf {
    let mut out = begin(ids().container_set_content);
    out.varint(window);
    out.varint(state);
    out.varint(slots.len() as i32);
    slots.iter().for_each(|slot| slot.write(&mut out));
    cursor.write(&mut out);
    out
}

pub fn container_slot(window: i32, state: i32, slot: usize, item: &ItemStack) -> Buf {
    let mut out = begin(ids().container_set_slot);
    out.varint(window);
    out.varint(state);
    out.put_i16(slot as i16);
    item.write(&mut out);
    out
}

pub fn cursor_item(item: &ItemStack) -> Buf {
    let mut out = begin(ids().set_cursor_item);
    item.write(&mut out);
    out
}

pub fn container_data(window: i32, property: i16, value: i16) -> Buf {
    let mut out = begin(ids().container_set_data);
    out.varint(window);
    out.put_i16(property);
    out.put_i16(value);
    out
}

pub fn container_close(window: i32) -> Buf {
    let mut out = begin(ids().container_close);
    out.varint(window);
    out
}

pub fn open_screen(window: i32, menu: i32, title: &Text) -> Buf {
    let mut out = begin(ids().open_screen);
    out.varint(window);
    out.varint(menu);
    title.write(&mut out);
    out
}

/// What a merchant has to offer
pub fn merchant_offers(window: i32, offers: &[Offer], level: i32, experience: i32, settled: bool) -> Buf {
    let mut out = begin(ids().merchant_offers);
    out.varint(window);
    out.varint(offers.len() as i32);
    for offer in offers {
        out.varint(offer.wants.0);
        out.varint(offer.wants.1);
        match (offer.potion, data().registry_id("minecraft:data_component_type", "minecraft:potion_contents")) {
            (Some(kind), Some(component)) => {
                out.varint(1);
                out.varint(component);
                out.boolean(true);
                out.varint(kind);
                out.extend_from_slice(&[0; 3]);
            }
            _ => out.varint(0),
        }
        offer.gives.write(&mut out);
        out.boolean(offer.also.is_some());
        if let Some((id, count)) = offer.also {
            out.varint(id);
            out.varint(count);
            out.varint(0);
        }
        out.boolean(offer.sold_out());
        for number in [offer.uses, offer.limit, offer.experience, offer.special] {
            out.put_i32(number);
        }
        out.put_f32(offer.sway);
        out.put_i32(offer.demand);
    }
    out.varint(level);
    out.varint(experience);
    // Progress bar and restocking only concern settled villagers.
    out.boolean(settled);
    out.boolean(settled);
    out
}

/// Recipes clients have to know themselves: what fits into which cell, and the stonecutter's list
pub fn recipes(data: &GameData) -> Buf {
    let mut out = begin(ids().update_recipes);
    let smelting = |kind: &str| data.smelting.iter().filter(|r| r.kind == kind).flat_map(|r| &r.input).collect();
    let sets: [(&str, Vec<&i32>); 9] = [
        ("smithing_template", data.smithing.iter().flat_map(|r| &r.template).collect()),
        ("smithing_base", data.smithing.iter().flat_map(|r| &r.base).collect()),
        ("smithing_addition", data.smithing.iter().flat_map(|r| &r.addition).collect()),
        ("furnace_input", smelting("smelting")),
        ("blast_furnace_input", smelting("blasting")),
        ("smoker_input", smelting("smoking")),
        // A campfire roasts whatever a smoker does.
        ("campfire_input", smelting("smoking")),
        ("brewing_input", data.brewing.iter().map(|r| &r.input.0).collect()),
        ("brewing_reagent", data.brewing.iter().flat_map(|r| &r.reagent).collect()),
    ];
    out.varint(sets.len() as i32);
    for (name, mut items) in sets {
        items.sort_unstable();
        items.dedup();
        out.string(&format!("minecraft:{name}"));
        out.varint(items.len() as i32);
        items.into_iter().for_each(|id| out.varint(*id));
    }
    let shown = data.registry_id("minecraft:slot_display", "minecraft:item_stack").unwrap_or(0);
    out.varint(data.cutting.len() as i32);
    for recipe in &data.cutting {
        out.varint(recipe.input.len() as i32 + 1);
        recipe.input.iter().for_each(|id| out.varint(*id));
        out.varint(shown);
        out.varint(recipe.result);
        out.varint(i32::from(recipe.count).max(1));
        out.varint(0);
        out.varint(0);
    }
    out
}

/// Part of a map: corner, width and height, then the colors row by row
pub type Patch<I> = ([u8; 2], [u8; 2], I);

pub fn map_item_data(
    id: i32,
    scale: u8,
    locked: bool,
    markers: Option<&[Marker]>,
    patch: Option<Patch<impl Iterator<Item = u8>>>,
) -> Buf {
    let mut out = begin(ids().map_item_data);
    out.varint(id);
    out.put_u8(scale);
    out.boolean(locked);
    out.boolean(markers.is_some());
    if let Some(markers) = markers {
        out.varint(markers.len() as i32);
        for Marker { kind, at, turn } in markers {
            out.varint(i32::from(*kind));
            out.extend_from_slice(&[at[0] as u8, at[1] as u8, *turn]);
            out.boolean(false);
        }
    }
    let Some((from, size, colors)) = patch else {
        out.put_u8(0);
        return out;
    };
    out.extend_from_slice(&size);
    out.extend_from_slice(&from);
    let count = usize::from(size[0]) * usize::from(size[1]);
    out.varint(count as i32);
    out.reserve(count);
    out.extend(colors);
    out
}

pub fn open_book(offhand: bool) -> Buf {
    let mut out = begin(ids().open_book);
    out.varint(i32::from(offhand));
    out
}

pub fn sign_editor(pos: BlockPos, back: bool) -> Buf {
    let mut out = begin(ids().open_sign_editor);
    out.position(pos);
    out.varint(i32::from(!back));
    out
}

/// `clock` is the ID of the world clock, `rate` its speed (0 = stopped).
pub fn time(age: i64, clock: i32, day_time: i64, rate: f32) -> Buf {
    let mut out = begin(ids().set_time);
    out.put_i64(age);
    out.varint(1);
    out.varint(clock);
    out.varlong(day_time);
    out.put_f32(0.0);
    out.put_f32(rate);
    out
}

pub mod boss_bar {
    pub const GREEN: i32 = 3;
    pub const YELLOW: i32 = 4;
    pub const RED: i32 = 2;
    pub const PINK: i32 = 0;
    pub const PURPLE: i32 = 5;
}

fn boss_event(id: Uuid, action: i32) -> Buf {
    let mut out = begin(ids().boss_event);
    out.uuid(id);
    out.varint(action);
    out
}

/// Shows a continuous bar at the top of the screen, `progress` from 0 to 1.
/// `dread` brings the music of the fight against the dragon and fog.
pub fn boss_bar_show(id: Uuid, title: &Text, progress: f32, color: i32, dread: bool) -> Buf {
    let mut out = boss_event(id, 0);
    title.write(&mut out);
    out.put_f32(progress);
    out.varint(color);
    out.varint(0);
    out.put_u8(if dread { 0b110 } else { 0 });
    out
}

/// A bar with a look of its own: color and notches, and what it does to the sky, the music and the fog
pub fn boss_bar_custom(id: Uuid, title: &Nbt, progress: f32, look: [u8; 2], flags: u8) -> Buf {
    let mut out = boss_event(id, 0);
    title.write_network(&mut out);
    out.put_f32(progress);
    look.into_iter().for_each(|part| out.varint(part.into()));
    out.put_u8(flags);
    out
}

pub fn boss_bar_fill(id: Uuid, progress: f32) -> Buf {
    let mut out = boss_event(id, 2);
    out.put_f32(progress);
    out
}

pub fn boss_bar_name(id: Uuid, title: &Nbt) -> Buf {
    let mut out = boss_event(id, 3);
    title.write_network(&mut out);
    out
}

pub fn boss_bar_look(id: Uuid, look: [u8; 2]) -> Buf {
    let mut out = boss_event(id, 4);
    look.into_iter().for_each(|part| out.varint(part.into()));
    out
}

pub fn boss_bar_hide(id: Uuid) -> Buf {
    boss_event(id, 1)
}

/// Changes the fill, text and color of a bar the client already knows.
pub fn boss_bar_update(id: Uuid, title: &Text, progress: f32, color: i32) -> [Buf; 3] {
    let mut fill = boss_event(id, 2);
    fill.put_f32(progress);
    let mut name = boss_event(id, 3);
    title.write(&mut name);
    let mut style = boss_event(id, 4);
    style.varint(color);
    style.varint(0);
    [fill, name, style]
}

pub fn tab_list(header: &Text, footer: &Text) -> Buf {
    let mut out = begin(ids().tab_list);
    header.write(&mut out);
    footer.write(&mut out);
    out
}

pub fn title(title: &Text, subtitle: &Text, times: [i32; 3]) -> [Buf; 3] {
    let mut animation = begin(ids().set_titles_animation);
    times.iter().for_each(|t| animation.put_i32(*t));
    let mut sub = begin(ids().set_subtitle_text);
    subtitle.write(&mut sub);
    let mut main = begin(ids().set_title_text);
    title.write(&mut main);
    [animation, sub, main]
}

pub fn info_remove(players: &[Uuid]) -> Buf {
    let mut out = begin(ids().player_info_remove);
    out.varint(players.len() as i32);
    players.iter().for_each(|id| out.uuid(*id));
    out
}

/// Head of a `player_info_update`. UUID and fields follow for each player.
pub fn info_update(mask: u8, count: usize) -> Buf {
    let mut out = begin(ids().player_info_update);
    out.put_u8(mask);
    out.varint(count as i32);
    out
}

pub fn suggestions(id: i32, start: usize, length: usize, entries: &[String]) -> Buf {
    let mut out = begin(ids().command_suggestions);
    out.varint(id);
    out.varint(start as i32);
    out.varint(length as i32);
    out.varint(entries.len() as i32);
    for entry in entries {
        out.string(entry);
        out.boolean(false);
    }
    out
}

/// Writes metadata of an entity. For type numbers see `EntityDataSerializers`.
pub struct Meta(Buf);

impl Meta {
    pub fn new(entity: i32) -> Self {
        let mut out = begin(ids().set_entity_data);
        out.varint(entity);
        Self(out)
    }

    fn entry(mut self, index: u8, kind: i32) -> Self {
        self.0.put_u8(index);
        self.0.varint(kind);
        self
    }

    pub fn byte(self, index: u8, value: u8) -> Self {
        let mut out = self.entry(index, 0);
        out.0.put_u8(value);
        out
    }

    pub fn varint(self, index: u8, value: i32) -> Self {
        let mut out = self.entry(index, 1);
        out.0.varint(value);
        out
    }

    /// Particles of the dragon's breath at normal strength
    pub fn breath(self, index: u8) -> Self {
        let Some(kind) = data().registry_id("minecraft:particle_type", "minecraft:dragon_breath") else { return self };
        let mut out = self.entry(index, 16);
        out.0.varint(kind);
        out.0.put_f32(1.0);
        out
    }

    /// Particles of a potion in its color
    pub fn vapor(self, index: u8, color: i32) -> Self {
        let Some(kind) = data().registry_id("minecraft:particle_type", "minecraft:entity_effect") else { return self };
        let mut out = self.entry(index, 16);
        out.0.varint(kind);
        out.0.put_i32(color | 0xFF << 24);
        out
    }

    /// Number with a serializer of its own, such as an entry of a registry
    pub fn raw(self, index: u8, form: i32, value: i32) -> Self {
        let mut out = self.entry(index, form);
        out.0.varint(value);
        out
    }

    /// Origin, profession and experience of a villager
    pub fn villager(self, index: u8, form: i32, own: [i32; 3]) -> Self {
        let mut out = self.entry(index, form);
        own.into_iter().for_each(|value| out.0.varint(value));
        out
    }

    pub fn float(self, index: u8, value: f32) -> Self {
        let mut out = self.entry(index, 3);
        out.0.put_f32(value);
        out
    }

    pub fn item(self, index: u8, value: &ItemStack) -> Self {
        let mut out = self.entry(index, 7);
        value.write(&mut out.0);
        out
    }

    pub fn string(self, index: u8, value: &str) -> Self {
        let mut out = self.entry(index, 4);
        out.0.string(value);
        out
    }

    /// Formatted text
    pub fn text(self, index: u8, value: &Nbt) -> Self {
        let mut out = self.entry(index, 5);
        value.write_network(&mut out.0);
        out
    }

    pub fn position(self, index: u8, value: BlockPos) -> Self {
        let mut out = self.entry(index, 10);
        out.0.position(value);
        out
    }

    pub fn optional_position(self, index: u8, value: Option<BlockPos>) -> Self {
        let mut out = self.entry(index, 11);
        out.0.boolean(value.is_some());
        if let Some(pos) = value {
            out.0.position(pos);
        }
        out
    }

    pub fn boolean(self, index: u8, value: bool) -> Self {
        let mut out = self.entry(index, 8);
        out.0.boolean(value);
        out
    }

    /// Three angles in degrees
    pub fn angles(self, index: u8, value: [f32; 3]) -> Self {
        let mut out = self.entry(index, 9);
        value.iter().for_each(|v| out.0.put_f32(*v));
        out
    }

    /// Reference to a living entity
    pub fn reference(self, index: u8, value: Option<Uuid>) -> Self {
        let mut out = self.entry(index, 13);
        out.0.boolean(value.is_some());
        if let Some(id) = value {
            out.0.uuid(id);
        }
        out
    }

    /// Displayed name in its network form
    pub fn name(self, value: &Nbt) -> Self {
        let mut out = self.entry(2, 6);
        out.0.boolean(true);
        value.write_network(&mut out.0);
        out
    }

    /// Colored particles around a living entity.
    pub fn swirl(self, colors: &[i32]) -> Self {
        let kind = data().registry_id("minecraft:particle_type", "minecraft:entity_effect").unwrap_or(0);
        let mut out = self.entry(10, 17);
        out.0.varint(colors.len() as i32);
        for color in colors {
            out.0.varint(kind);
            out.0.put_i32(*color);
        }
        out
    }

    pub fn pose(self, value: i32) -> Self {
        let mut out = self.entry(6, 20);
        out.0.varint(value);
        out
    }

    pub fn main_hand(self, left: bool) -> Self {
        let mut out = self.entry(15, 42);
        out.0.varint(i32::from(!left));
        out
    }

    pub fn finish(mut self) -> Buf {
        self.0.put_u8(0xFF);
        self.0
    }
}
