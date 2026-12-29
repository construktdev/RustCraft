//! Converts the output of the official data generator and of our own extractor into the compact
//! data file.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};

use crate::raw::*;
use crate::state_flags;

type Result<T> = std::result::Result<T, String>;

struct Context<'a> {
    /// `data/minecraft` in the generator output
    data: &'a Path,
    registries: BTreeMap<String, HashMap<String, i32>>,
    item_tags: BTreeMap<String, Vec<i32>>,
    enchantment_tags: BTreeMap<String, Vec<i32>>,
    potion_tags: BTreeMap<String, Vec<i32>>,
    /// Currently handling the loot of blocks.
    blocks: Cell<bool>,
    /// Explorer maps that have appeared as loot or goods so far
    charts: RefCell<BTreeMap<i32, Chart>>,
}

impl Context<'_> {
    /// Evaluates a number that may depend on circumstances and assumes the usual ones: an ordinary
    /// furnace, a composter already started. For random values it is the average. If the entry is
    /// missing, it is 0.
    fn provided(&self, kind: &str, value: &Value) -> Result<f64> {
        if let Some(name) = value.as_str() {
            return self.provided(kind, &read_json(&self.data.join(kind).join(format!("{}.json", short(name))))?);
        }
        if value.is_null() || value.is_number() {
            return Ok(value.as_f64().unwrap_or(0.0));
        }
        match short(string(&value["type"])?) {
            "div" => Ok(self.provided(kind, &value["left"])? / self.provided(kind, &value["right"])?.max(1.0)),
            "conditional" => self.provided(kind, &value["on_false"]),
            "number_dispatcher" => self.provided(kind, &value["default"]),
            "weighted_list" => {
                let (mut sum, mut total) = (0.0, 0.0);
                for entry in array(&value["distribution"])? {
                    let weight = entry["weight"].as_f64().unwrap_or(1.0);
                    sum += self.provided(kind, &entry["data"])? * weight;
                    total += weight;
                }
                Ok(if total > 0.0 { sum / total } else { 0.0 })
            }
            other => Err(format!("Unknown operation {other} in {kind}")),
        }
    }
}

pub fn import(generated: &Path, extracted: &Path, version: (&str, i32, i32)) -> Result<RawData> {
    let reports = generated.join("reports");
    let data = generated.join("data").join("minecraft");
    let extract = read_json(extracted)?;

    let mut out = RawData {
        format: FORMAT,
        version: version.0.to_owned(),
        protocol: version.1,
        data_version: version.2,
        ..RawData::default()
    };

    for (state, directions) in object(&read_json(&reports.join("packets.json"))?)? {
        for (direction, packets) in object(directions)? {
            let table = object(packets)?
                .iter()
                .map(|(name, p)| Ok((short(name).to_owned(), int(&p["protocol_id"])?)))
                .collect::<Result<_>>()?;
            out.packets.insert(format!("{state}/{direction}"), table);
        }
    }

    for (name, registry) in object(&read_json(&reports.join("registries.json"))?)? {
        let entries = object(&registry["entries"])?;
        let mut names = vec![String::new(); entries.len()];
        for (entry, info) in entries {
            let id = int(&info["protocol_id"])? as usize;
            *names.get_mut(id).ok_or_else(|| format!("Gap in registry {name}"))? = entry.clone();
        }
        out.registries.insert(name.clone(), names);
    }

    // Data-driven registries: alphabetical order, it determines our IDs.
    for registry in array(&extract["synchronized_registries"])? {
        let name = string(registry)?;
        let dir = data.join(short(name));
        let mut entries: Vec<String> = json_files(&dir).into_iter().map(|(id, _)| format!("minecraft:{id}")).collect();
        entries.sort();
        out.synced.push((name.to_owned(), entries));
    }

    let mut ids: BTreeMap<String, HashMap<String, i32>> = BTreeMap::new();
    for (name, entries) in out.registries.iter().chain(out.synced.iter().map(|(n, e)| (n, e))) {
        ids.insert(name.clone(), entries.iter().cloned().zip(0..).collect());
    }

    for (name, entries) in &ids {
        let dir = data.join("tags").join(short(name));
        let raw: HashMap<String, Value> = json_files(&dir)
            .into_iter()
            .map(|(id, path)| Ok((format!("minecraft:{id}"), read_json(&path)?)))
            .collect::<Result<_>>()?;
        let mut resolved = BTreeMap::new();
        for tag in raw.keys() {
            let mut values = Vec::new();
            resolve_tag(tag, &raw, entries, &mut values, 0)?;
            resolved.insert(tag.clone(), values);
        }
        if !resolved.is_empty() {
            out.tags.insert(name.clone(), resolved);
        }
    }

    let context = Context {
        data: &data,
        registries: ids,
        item_tags: out.tags.get("minecraft:item").cloned().unwrap_or_default(),
        enchantment_tags: out.tags.get("minecraft:enchantment").cloned().unwrap_or_default(),
        potion_tags: out.tags.get("minecraft:potion").cloned().unwrap_or_default(),
        blocks: Cell::new(false),
        charts: RefCell::default(),
    };

    import_blocks(&mut out, &read_json(&reports.join("blocks.json"))?, &extract)?;
    import_items(&mut out, &context, &reports.join("minecraft").join("components").join("item"))?;
    import_effects(&mut out, &context, &extract)?;
    import_recipes(&mut out, &context)?;
    import_loot(&mut out, &context)?;
    import_trades(&mut out, &context)?;
    out.charts = context.charts.take().into_values().collect();
    import_worldgen(&mut out, &context, &reports, &extract)?;
    import_enchantments(&mut out, &context)?;
    let paintings = out.synced.iter().find(|(name, _)| name == "minecraft:painting_variant");
    for name in paintings.map(|(_, names)| names.clone()).unwrap_or_default() {
        let info = read_json(&data.join("painting_variant").join(format!("{}.json", short(&name))))?;
        out.paintings.push((int(&info["width"])? as u8, int(&info["height"])? as u8));
    }
    let songs = out.synced.iter().find(|(name, _)| name == "minecraft:jukebox_song");
    for name in songs.map(|(_, names)| names.clone()).unwrap_or_default() {
        let info = read_json(&data.join("jukebox_song").join(format!("{}.json", short(&name))))?;
        out.songs.push(RawSong {
            seconds: float(&info["length_in_seconds"])?,
            signal: int(&info["comparator_output"])? as u8,
        });
    }
    for (name, field) in object(&extract["fields"])? {
        out.fields.insert(name.clone(), (int(&field[0])? as u8, int(&field[1])?));
    }

    for entity in array(&extract["entities"])? {
        let attributes = object(&entity["attributes"])?.iter();
        out.entities.push(RawEntity {
            name: string(&entity["name"])?.to_owned(),
            width: float(&entity["width"])?,
            height: float(&entity["height"])?,
            eyes: float(&entity["eyes"])?,
            category: string(&entity["category"])?.to_owned(),
            fireproof: entity["fireproof"].as_bool().unwrap_or(false),
            attributes: attributes.map(|(k, v)| (short(k).to_owned(), v.as_f64().unwrap_or(0.0))).collect(),
        });
    }
    Ok(out)
}

fn import_blocks(out: &mut RawData, blocks: &Value, extract: &Value) -> Result<()> {
    for shape in array(&extract["shapes"])? {
        let boxes = array(shape)?
            .iter()
            .map(|b| {
                let values = array(b)?.iter().map(float).collect::<Result<Vec<_>>>()?;
                values.try_into().map_err(|_| "Collision box without six values".to_owned())
            })
            .collect::<Result<_>>()?;
        out.shapes.push(boxes);
    }

    for info in array(&extract["blocks"])? {
        let name = string(&info["name"])?;
        let report = &blocks[name];
        let states = array(&report["states"])?;
        let first = int(&states[0]["id"])?;
        let mut props = Vec::new();
        if let Some(properties) = report["properties"].as_object() {
            for (property, values) in properties {
                let values: Vec<String> =
                    array(values)?.iter().map(|v| Ok(string(v)?.to_owned())).collect::<Result<_>>()?;
                // Derive the stride from the states instead of assuming an order.
                let stride = values.get(1).map_or(Ok(0), |second| {
                    let reference = &states[0]["properties"];
                    states
                        .iter()
                        .find(|s| {
                            object(&s["properties"]).is_ok_and(|p| {
                                p.iter().all(
                                    |(k, v)| {
                                        if k == property { v == second.as_str() } else { *v == reference[k] }
                                    },
                                )
                            })
                        })
                        .ok_or_else(|| format!("{name}: property {property} is incomplete"))
                        .and_then(|s| Ok(int(&s["id"])? - first))
                })?;
                props.push((property.clone(), values, stride as u16));
            }
        }
        // Largest stride first, that makes splitting an ID unambiguous.
        props.sort_by_key(|p| std::cmp::Reverse(p.2));
        for state in states {
            let expected: i32 = props
                .iter()
                .map(|(key, values, stride)| {
                    let value = state["properties"][key].as_str().unwrap_or("");
                    values.iter().position(|v| v == value).unwrap_or(usize::MAX) as i32 * i32::from(*stride)
                })
                .sum();
            if first + expected != int(&state["id"])? {
                return Err(format!("{name}: state IDs do not follow the expected pattern"));
            }
        }
        out.blocks.push(RawBlock {
            name: name.to_owned(),
            kind: info["kind"].as_str().ok_or_else(|| format!("{name}: block class missing"))?.to_owned(),
            first: first as u16,
            count: states.len() as u16,
            default: int(&info["default"])? as u16,
            props,
            item: int(&info["item"])?,
            resistance: float(&info["resistance"])?,
            friction: float(&info["friction"])?,
            sound_volume: float(&info["sound_volume"])?,
            sound_pitch: float(&info["sound_pitch"])?,
            sound_break: int(&info["sound_break"])?,
            sound_place: int(&info["sound_place"])?,
            block_entity: int(&info["block_entity"])?,
            instrument: string(&info["instrument"])?.to_owned(),
            measurable: info["measurable"].as_bool().unwrap_or(false),
        });
    }

    for state in array(&extract["states"])? {
        let v = array(state)?;
        out.states.push(RawState(
            int(&v[0])? as u16,
            int(&v[1])? as u8,
            int(&v[2])? as u8,
            int(&v[3])? as u8,
            int(&v[4])? as u8,
            float(&v[5])?,
            int(&v[6])? as u16,
            int(&v[7])? as u32,
            int(&v[8])? as u8,
            int(&v[9])? as u8,
        ));
    }

    // The height map properties depend on tags the extractor does not know.
    let empty = Vec::new();
    let tags = &out.tags["minecraft:block"];
    let motion = tags.get("minecraft:blocks_motion_in_heightmap").unwrap_or(&empty);
    let no_leaves = tags.get("minecraft:blocks_motion_in_heightmap_no_leaves").unwrap_or(&empty);
    if motion.is_empty() || no_leaves.is_empty() {
        return Err("Tags for height maps are missing".to_owned());
    }
    for (list, flag) in [(motion, state_flags::MOTION_BLOCKING), (no_leaves, state_flags::MOTION_BLOCKING_NO_LEAVES)] {
        for id in list {
            let block = &out.blocks[*id as usize];
            for state in block.first..block.first + block.count {
                out.states[state as usize].0 |= flag;
            }
        }
    }
    for state in out.states.iter_mut().filter(|s| s.3 != 0) {
        state.0 |= state_flags::MOTION_BLOCKING | state_flags::MOTION_BLOCKING_NO_LEAVES;
    }
    Ok(())
}

fn import_effects(out: &mut RawData, context: &Context<'_>, extract: &Value) -> Result<()> {
    for effect in array(&extract["effects"])? {
        let mut attributes = Vec::new();
        for modifier in array(&effect["attributes"])? {
            let name = short(string(&modifier[0])?).to_owned();
            attributes.push((name, modifier[1].as_f64().unwrap_or(0.0), int(&modifier[2])? as u8));
        }
        out.effects.push(RawEffect {
            name: short(string(&effect["name"])?).to_owned(),
            color: int(&effect["color"])?,
            instant: effect["instant"].as_bool().unwrap_or(false),
            attributes,
        });
    }
    for potion in array(&extract["potions"])? {
        let doses = array(&potion["effects"])?.iter().map(|e| Ok((int(&e[0])?, int(&e[1])?, int(&e[2])? as u8)));
        out.potions.push(doses.collect::<Result<_>>()?);
    }
    let kinds = out.synced.iter().find(|(name, _)| name == "minecraft:damage_type").map(|(_, e)| e.clone());
    for kind in kinds.unwrap_or_default() {
        let info = read_json(&context.data.join("damage_type").join(format!("{}.json", short(&kind))))?;
        out.damage.push((string(&info["message_id"])?.to_owned(), info["exhaustion"].as_f64().unwrap_or(0.0) as f32));
    }
    Ok(())
}

/// What an item does when consumed. Unknown consequences are left out.
fn consumed(context: &Context<'_>, value: &Value) -> Option<Consumed> {
    let effect = |name: &str| context.id("minecraft:mob_effect", name);
    Some(match short(value["type"].as_str()?) {
        "apply_effects" => {
            let dose = |e: &Value| {
                let (ticks, level) = (e["duration"].as_i64().unwrap_or(1), e["amplifier"].as_u64().unwrap_or(0));
                Some((effect(e["id"].as_str()?)?, ticks as i32, level as u8))
            };
            let doses = value["effects"].as_array()?.iter().filter_map(dose).collect();
            Consumed::Apply(doses, value["probability"].as_f64().unwrap_or(1.0) as f32)
        }
        "remove_effects" => Consumed::Remove(strings(&value["effects"]).iter().filter_map(|n| effect(n)).collect()),
        "clear_all_effects" => Consumed::RemoveAll,
        "teleport_randomly" => Consumed::Teleport,
        _ => return None,
    })
}

/// Everything that stabs and charges alike is a spear.
fn spear(components: &Value) -> Option<Spear> {
    let get = |key: &str| &components[format!("minecraft:{key}")];
    let (jab, charge, reach) = (get("piercing_weapon"), get("kinetic_weapon"), get("attack_range"));
    if !jab.is_object() || !charge.is_object() {
        return None;
    }
    let number = |value: &Value, default: f32| value.as_f64().map_or(default, |v| v as f32);
    let limit = |name: &str| {
        let limit = &charge[format!("{name}_conditions")];
        let speed = number(&limit["min_speed"], 0.0).max(number(&limit["min_relative_speed"], 0.0));
        (limit["max_duration_ticks"].as_u64().unwrap_or(0) as u32, speed)
    };
    let sound = |value: &Value| value.as_str().map(|name| short(name).to_owned()).unwrap_or_default();
    Some(Spear {
        reach: [
            number(&reach["min_reach"], 0.0),
            number(&reach["max_reach"], 3.0),
            number(&reach["max_creative_reach"], 5.0),
        ],
        margin: number(&reach["hitbox_margin"], 0.3),
        delay: charge["delay_ticks"].as_u64().unwrap_or(0) as u32,
        factor: number(&charge["damage_multiplier"], 1.0),
        harm: limit("damage"),
        push: limit("knockback"),
        unhorse: limit("dismount"),
        swing: get("attack_animation")["duration"].as_i64().unwrap_or(6) as i32,
        sounds: [sound(&jab["sound"]), sound(&charge["sound"]), sound(&jab["hit_sound"])],
    })
}

/// Dyes by ID
const COLORS: [&str; 16] = [
    "white",
    "orange",
    "magenta",
    "light_blue",
    "yellow",
    "lime",
    "pink",
    "gray",
    "light_gray",
    "cyan",
    "purple",
    "blue",
    "brown",
    "green",
    "red",
    "black",
];

fn import_items(out: &mut RawData, context: &Context<'_>, dir: &Path) -> Result<()> {
    let none = BTreeMap::new();
    let tags = out.tags.get("minecraft:banner_pattern").unwrap_or(&none);
    for name in &out.registries["minecraft:item"] {
        let path = dir.join(format!("{}.json", short(name)));
        let report = read_json(&path)?;
        let c = &report["components"];
        let get = |key: &str| &c[format!("minecraft:{key}")];
        let mut item = RawItem {
            name: name.clone(),
            max_stack: get("max_stack_size").as_u64().unwrap_or(64) as u8,
            max_damage: get("max_damage").as_i64().unwrap_or(0) as i32,
            equip: get("equippable")["slot"].as_str().map(str::to_owned),
            remainder: get("use_remainder")["id"].as_str().map(str::to_owned),
            cooldown: get("use_cooldown")["seconds"].as_f64().unwrap_or(0.0) as f32,
            fuel: context.provided("context_int_provider", &get("cooking_fuel")["burn_time"])? as i32,
            enchantable: get("enchantable")["value"].as_i64().unwrap_or(0) as i32,
            compost: context.provided("context_int_provider", &get("compostable")["layers"])? as f32,
            mended_by: context.ingredient(&get("repairable")["items"]),
            brew_fuel: context.provided("context_int_provider", &get("brewing_fuel")["uses"])? as i32,
            dye: get("dye").as_str().and_then(|n| COLORS.iter().position(|c| *c == n)).map(|i| i as i32),
            trim_material: get("provides_trim_material")
                .as_str()
                .and_then(|n| context.id("minecraft:trim_material", n)),
            patterns: context.tagged("minecraft:banner_pattern", tags, get("provides_banner_patterns")),
            spear: spear(c),
            song: get("jukebox_playable").as_str().and_then(|n| context.id("minecraft:jukebox_song", n)),
            ..RawItem::default()
        };
        if let Some(food) = get("food").as_object() {
            item.food = Some((
                food["nutrition"].as_i64().unwrap_or(0) as i32,
                food["saturation"].as_f64().unwrap_or(0.0) as f32,
                food.get("can_always_eat").and_then(Value::as_bool).unwrap_or(false),
            ));
        }
        if let Some(consumable) = get("consumable").as_object() {
            item.consume_seconds = consumable.get("consume_seconds").and_then(Value::as_f64).unwrap_or(1.6) as f32;
            item.consume_sound = consumable.get("sound").and_then(Value::as_str).map(str::to_owned);
            let effects = consumable.get("on_consume_effects").and_then(Value::as_array);
            item.consumed = effects.into_iter().flatten().filter_map(|e| consumed(context, e)).collect();
        }
        for modifier in get("attribute_modifiers").as_array().into_iter().flatten() {
            let amount = modifier["amount"].as_f64().unwrap_or(0.0) as f32;
            match modifier["type"].as_str().map(short) {
                Some("attack_damage") => item.attack_damage += amount,
                Some("attack_speed") => item.attack_speed += amount,
                Some("armor") => item.armor += amount,
                Some("armor_toughness") => item.toughness += amount,
                _ => {}
            }
        }
        if let Some(tool) = get("tool").as_object() {
            let mut rules = Vec::new();
            for rule in array(&tool["rules"])? {
                rules.push((
                    strings(&rule["blocks"]),
                    rule["speed"].as_f64().map(|v| v as f32),
                    rule["correct_for_drops"].as_bool(),
                ));
            }
            item.tool = Some(RawTool {
                default_speed: tool.get("default_mining_speed").and_then(Value::as_f64).unwrap_or(1.0) as f32,
                damage_per_block: tool.get("damage_per_block").and_then(Value::as_i64).unwrap_or(1) as i32,
                rules,
            });
        }
        out.items.push(item);
    }
    Ok(())
}

fn import_recipes(out: &mut RawData, context: &Context<'_>) -> Result<()> {
    for (_, path) in json_files(&context.data.join("recipe")) {
        let recipe = read_json(&path)?;
        let kind = short(string(&recipe["type"])?).to_owned();
        let result = &recipe["result"];
        let item = result["id"].as_str().and_then(|n| context.id("minecraft:item", n));
        let count = result["count"].as_u64().unwrap_or(1) as u8;
        match kind.as_str() {
            "smithing_transform" | "smithing_trim" => {
                let trim = kind == "smithing_trim";
                let pattern = || context.id("minecraft:trim_pattern", recipe["pattern"].as_str()?);
                out.smithing.push(RawSmithing {
                    template: context.ingredient(&recipe["template"]),
                    base: context.ingredient(&recipe["base"]),
                    addition: context.ingredient(&recipe["addition"]),
                    result: if trim { pattern() } else { item }.ok_or("Unknown result of a smithing recipe")?,
                    trim,
                });
                continue;
            }
            "brewing" => {
                let (input, output) = (&recipe["input"], &recipe["output"]);
                let id = |value: &Value| context.id("minecraft:item", value.as_str()?);
                let kinds =
                    context.tagged("minecraft:potion", &context.potion_tags, &input["potion_contents"]["potions"]);
                let after = output["components"]["minecraft:potion_contents"]["potion"].as_str();
                let after = after.and_then(|n| context.id("minecraft:potion", n));
                out.brewing.push(RawBrewing {
                    input: (id(&input["item"]).ok_or("Unknown bottle")?, kinds),
                    reagent: context.ingredient(&recipe["reagent"]["item"]),
                    output: (id(&output["id"]).ok_or("Unknown bottle")?, after.ok_or("Unknown potion")?),
                });
                continue;
            }
            _ => {}
        }
        let stew = &result["components"]["minecraft:suspicious_stew_effects"][0];
        if let Some(effect) = stew["id"].as_str().and_then(|name| context.id("minecraft:mob_effect", name))
            && let Some(flower) = array(&recipe["ingredients"])?.last()
        {
            let ticks = stew["duration"].as_i64().unwrap_or(160) as i32;
            out.stews.extend(context.ingredient(flower).into_iter().map(|flower| (flower, effect, ticks)));
        }
        // Results with components of their own are otherwise not reproduced.
        let (Some(item), true) = (item, result.get("components").is_none()) else { continue };
        match kind.as_str() {
            "crafting_shaped" => {
                let rows: Vec<Vec<char>> = array(&recipe["pattern"])?
                    .iter()
                    .map(|r| Ok(string(r)?.chars().collect()))
                    .collect::<Result<_>>()?;
                let width = rows.iter().map(Vec::len).max().unwrap_or(0);
                let mut cells = Vec::with_capacity(width * rows.len());
                for row in &rows {
                    for x in 0..width {
                        let symbol = row.get(x).copied().unwrap_or(' ');
                        cells.push(if symbol == ' ' {
                            Vec::new()
                        } else {
                            context.ingredient(&recipe["key"][symbol.to_string()])
                        });
                    }
                }
                out.recipes.push(RawRecipe {
                    width: width as u8,
                    height: rows.len() as u8,
                    cells,
                    result: item,
                    count,
                });
            }
            "crafting_shapeless" => {
                let cells = array(&recipe["ingredients"])?.iter().map(|i| context.ingredient(i)).collect();
                out.recipes.push(RawRecipe { width: 0, height: 0, cells, result: item, count });
            }
            "stonecutting" => {
                out.cutting.push(RawCutting { input: context.ingredient(&recipe["ingredient"]), result: item, count });
            }
            "smelting" | "blasting" | "smoking" => out.smelting.push(RawSmelting {
                kind,
                input: context.ingredient(&recipe["ingredient"]),
                result: item,
                count,
                ticks: recipe["cookingtime"].as_u64().unwrap_or(200) as u32,
                experience: recipe["experience"].as_f64().unwrap_or(0.0) as f32,
            }),
            _ => {}
        }
    }
    Ok(())
}

fn import_loot(out: &mut RawData, context: &Context<'_>) -> Result<()> {
    // Only what the server actually evaluates
    const FOLDERS: [&str; 9] = [
        "blocks/",
        "entities/",
        "chests/",
        "shearing/",
        "gameplay/fishing",
        "gameplay/hero_of_the_village/",
        "gameplay/cat_morning_gift",
        "gameplay/piglin_bartering",
        "archaeology/",
    ];
    for (name, path) in json_files(&context.data.join("loot_table")) {
        if !FOLDERS.iter().any(|folder| name.starts_with(folder)) {
            continue;
        }
        context.blocks.set(name.starts_with("blocks/"));
        let table = read_json(&path)?;
        let pools = table["pools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|pool| Pool {
                rolls: context.amount(&pool["rolls"]),
                when: context.condition(&pool["condition"]),
                entries: pool["entries"].as_array().into_iter().flatten().map(|e| context.entry(e)).collect(),
                modifiers: context.modifiers(&pool["modifier"]),
            })
            .collect();
        out.loot.insert(name, LootTable { pools, modifiers: context.modifiers(&table["modifier"]) });
    }
    Ok(())
}

/// Offers of villagers and wandering traders.
fn import_trades(out: &mut RawData, context: &Context<'_>) -> Result<()> {
    let folder = context.data.join("villager_trade");
    let known: BTreeMap<String, Value> =
        json_files(&folder).into_iter().map(|(name, path)| Ok((name, read_json(&path)?))).collect::<Result<_>>()?;
    let ids: HashMap<String, i32> = known.keys().zip(0..).map(|(name, i)| (format!("minecraft:{name}"), i)).collect();
    let trades: Vec<Option<Trade>> = known.values().map(|trade| context.trade(trade)).collect();
    let tags: HashMap<String, Value> = json_files(&context.data.join("tags").join("villager_trade"))
        .into_iter()
        .map(|(name, path)| Ok((format!("minecraft:{name}"), read_json(&path)?)))
        .collect::<Result<_>>()?;
    for (name, path) in json_files(&context.data.join("trade_set")) {
        let set = read_json(&path)?;
        let mut members = Vec::new();
        for entry in strings(&set["trades"]) {
            match entry.strip_prefix('#') {
                Some(tag) => resolve_tag(tag, &tags, &ids, &mut members, 0)?,
                None => members.extend(ids.get(&entry)),
            }
        }
        let trades = members.into_iter().filter_map(|i| trades[i as usize].clone()).collect();
        out.trades.insert(name, TradeSet { amount: set["amount"].as_i64().unwrap_or(2) as i32, trades });
    }
    if out.trades.is_empty() {
        return Err("The data generator returned no trades".to_owned());
    }
    Ok(())
}

fn import_enchantments(out: &mut RawData, context: &Context<'_>) -> Result<()> {
    let names = out.synced.iter().find(|(name, _)| name == "minecraft:enchantment").map(|(_, e)| e.clone());
    for name in names.unwrap_or_default() {
        let info = read_json(&context.data.join("enchantment").join(format!("{}.json", short(&name))))?;
        let number = |value: &Value| value.as_i64().unwrap_or(0) as i32;
        let cost = |key: &str| (number(&info[key]["base"]), number(&info[key]["per_level_above_first"]));
        out.enchantments.push(RawEnchantment {
            weight: number(&info["weight"]),
            max_level: number(&info["max_level"]),
            min_cost: cost("min_cost"),
            max_cost: cost("max_cost"),
            anvil_cost: number(&info["anvil_cost"]),
            items: context.ingredient(&info["supported_items"]),
            excludes: context.enchantments(&info["exclusive_set"]),
        });
    }
    Ok(())
}

/// Copies the rules of world generation. They are only evaluated at startup.
fn import_worldgen(out: &mut RawData, context: &Context<'_>, reports: &Path, extract: &Value) -> Result<()> {
    const KINDS: [&str; 15] = [
        "biome",
        "block_state_provider",
        "carver",
        "density_function",
        "feature",
        "material_condition",
        "material_rule",
        "noise",
        "noise_settings",
        "placed_feature",
        "processor_list",
        "structure",
        "structure_set",
        "template_pool",
        "tags",
    ];
    let folder = context.data.join("worldgen");
    for kind in KINDS {
        // The client does not know generation tags, so they are missing from `tags`.
        let dir = if kind == "tags" { context.data.join("tags").join("worldgen") } else { folder.join(kind) };
        let raw = |path: &Path| to_raw_value(&read_json(path)?).map_err(|e| format!("{}: {e}", path.display()));
        let entries: BTreeMap<String, Box<RawValue>> =
            json_files(&dir).into_iter().map(|(name, path)| Ok((name, raw(&path)?))).collect::<Result<_>>()?;
        if entries.is_empty() {
            return Err(format!("The data generator returned nothing for worldgen/{kind}"));
        }
        out.worldgen.entries.insert(kind.to_owned(), entries);
    }

    out.worldgen.climate = import_climate(context, reports, "overworld")?;
    out.worldgen.nether_climate = import_climate(context, reports, "nether")?;

    for (name, part) in object(&extract["templates"])? {
        let bytes = STANDARD.decode(string(part)?).map_err(|e| format!("Template {name}: {e}"))?;
        out.worldgen.templates.insert(name.clone(), Packed(bytes.into()));
    }
    if out.worldgen.templates.is_empty() {
        return Err("The structure templates are missing".to_owned());
    }
    Ok(())
}

/// Which biome belongs to which climate in a dimension.
fn import_climate(context: &Context<'_>, reports: &Path, dimension: &str) -> Result<Vec<(u16, [i32; 13])>> {
    let folder = reports.join("biome_parameters").join("minecraft");
    let report = read_json(&folder.join(format!("{dimension}.json")))?;
    let mut climate = Vec::new();
    let scaled = |v: &Value| v.as_f64().map(|v| (v * 10_000.0).round() as i32).ok_or("Climate value expected");
    for entry in array(&report["biomes"])? {
        let name = string(&entry["biome"])?;
        let id = context.id("minecraft:worldgen/biome", name).ok_or_else(|| format!("Unknown biome {name}"))?;
        let mut limits = [0; 13];
        let axes = ["temperature", "humidity", "continentalness", "erosion", "depth", "weirdness"];
        for (axis, pair) in axes.iter().zip(limits.chunks_exact_mut(2)) {
            let value = &entry["parameters"][axis];
            let (low, high) = match value.as_array() {
                Some(range) => (&range[0], &range[1]),
                None => (value, value),
            };
            pair.copy_from_slice(&[scaled(low)?, scaled(high)?]);
        }
        limits[12] = scaled(&entry["parameters"]["offset"])?;
        climate.push((id as u16, limits));
    }
    Ok(climate)
}

impl Context<'_> {
    fn id(&self, registry: &str, name: &str) -> Option<i32> {
        self.registries.get(registry)?.get(name).copied()
    }

    /// Item name, `#tag` or a list of them.
    fn ingredient(&self, value: &Value) -> Vec<i32> {
        let mut out = Vec::new();
        for name in strings(value) {
            match name.strip_prefix('#') {
                Some(tag) => out.extend(self.item_tags.get(tag).into_iter().flatten()),
                None => out.extend(self.id("minecraft:item", &name)),
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Enchantments as a name, `#tag` or a list of them
    fn enchantments(&self, value: &Value) -> Vec<i32> {
        self.tagged("minecraft:enchantment", &self.enchantment_tags, value)
    }

    /// Entries of a registry as a name, `#tag` or a list of them
    fn tagged(&self, registry: &str, tags: &BTreeMap<String, Vec<i32>>, value: &Value) -> Vec<i32> {
        let mut out = Vec::new();
        for name in strings(value) {
            match name.strip_prefix('#') {
                Some(tag) => out.extend(tags.get(tag).into_iter().flatten()),
                None => out.extend(self.id(registry, &name)),
            }
        }
        out
    }

    /// Conditions on the killed creature. What the server does not reproduce never matches.
    fn creature(&self, value: &Value) -> Condition {
        let predicate = &value["predicate"];
        let get = |key: &str| &predicate[format!("minecraft:{key}")];
        if value["entity"].as_str() != Some("this") || !get("vehicle").is_null() {
            return Condition::Never;
        }
        if get("flags")["is_on_fire"].as_bool() == Some(true) {
            return Condition::Burning;
        }
        if let Some(color) = get("components")["minecraft:sheep/color"].as_str() {
            return Condition::Look(color.to_owned());
        }
        if get("type_specific/raider")["is_captain"].as_bool() == Some(true) {
            return Condition::Captain;
        }
        if get("type_specific/fishing_hook")["in_open_water"].as_bool() == Some(true) {
            return Condition::OpenWater;
        }
        let size = &get("type_specific/cube_mob")["size"];
        if let Some(exact) = size.as_i64() {
            return Condition::Size(exact as i32, exact as i32);
        }
        if !size.is_null() {
            let bound = |key: &str, other: i64| size[key].as_i64().unwrap_or(other) as i32;
            return Condition::Size(bound("min", 0), bound("max", 1000));
        }
        Condition::Never
    }

    fn trade(&self, value: &Value) -> Option<Trade> {
        let item = |value: &Value| {
            let count = value["count"].as_i64().unwrap_or(1) as i32;
            Some((self.id("minecraft:item", value["id"].as_str()?)?, count))
        };
        let changes = &value["given_item_modifier"];
        let list: Vec<&Value> = changes.as_array().map_or_else(|| vec![changes], |list| list.iter().collect());
        let has = |kind: &str| list.iter().any(|m| m["type"].as_str().map(short) == Some(kind));
        let gives = item(&value["gives"])?;
        self.note_chart(gives.0, changes);
        let surcharge = list.iter().any(|m| m["include_additional_cost_component"].as_bool() == Some(true));
        let homes = &value["merchant_predicate"]["predicate"]["minecraft:predicates"]["minecraft:villager/variant"];
        let water = value["wants"]["components"]["minecraft:potion_contents"].clone();
        let water = water["potion"].as_str().or(water.as_str()).and_then(|name| self.id("minecraft:potion", name));
        Some(Trade {
            wants: item(&value["wants"])?,
            potion: water,
            also: item(&value["additional_wants"]),
            gives,
            modifiers: self.modifiers(changes),
            enchanted: has("filtered") && !has("exploration_map"),
            surcharge: surcharge.then(|| self.enchantments(&value["double_trade_price_enchantments"])),
            uses: value["max_uses"].as_i64().unwrap_or(4) as i32,
            experience: value["xp"].as_i64().unwrap_or(1) as i32,
            sway: value["reputation_discount"].as_f64().unwrap_or(0.0) as f32,
            homes: strings(homes).iter().map(|name| short(name).to_owned()).collect(),
        })
    }

    /// Remembers where an explorer map leads. If there are several destinations, any of them counts.
    fn note_chart(&self, item: i32, modifiers: &Value) {
        let list = modifiers.as_array().map_or_else(|| std::slice::from_ref(modifiers), Vec::as_slice);
        for m in list.iter().filter(|m| m["type"].as_str().map(short) == Some("exploration_map")) {
            let mark = m["decoration"].as_str().unwrap_or("minecraft:mansion");
            let mut charts = self.charts.borrow_mut();
            let chart = charts.entry(item).or_insert_with(|| Chart {
                item,
                goals: Vec::new(),
                mark: self.id("minecraft:map_decoration_type", mark).unwrap_or(0),
                zoom: m["zoom"].as_u64().unwrap_or(2) as u8,
            });
            for name in strings(&m["destination"]) {
                self.structures(&name, &mut chart.goals, 0);
            }
        }
    }

    /// Structures behind a name or `#tag`
    fn structures(&self, name: &str, out: &mut Vec<String>, depth: u32) {
        let Some(tag) = name.strip_prefix('#').filter(|_| depth < 8) else {
            if !out.iter().any(|known| known == short(name)) {
                out.push(short(name).to_owned());
            }
            return;
        };
        let path = self.data.join("tags/worldgen/structure").join(format!("{}.json", short(tag)));
        for name in read_json(&path).iter().flat_map(|tag| strings(&tag["values"])) {
            self.structures(&name, out, depth + 1);
        }
    }

    fn amount(&self, value: &Value) -> Amount {
        if let Some(constant) = value.as_f64() {
            return Amount::Constant(constant as f32);
        }
        let number = |key: &str| value[key].as_f64().unwrap_or(0.0) as f32;
        match value["type"].as_str().map(short) {
            Some("uniform") => Amount::Uniform(number("min"), number("max")),
            Some("binomial") => Amount::Binomial(number("n") as i32, number("p")),
            Some("constant") => Amount::Constant(number("value")),
            _ => Amount::Constant(1.0),
        }
    }

    fn condition(&self, value: &Value) -> Condition {
        let terms = |key: &str| value[key].as_array().into_iter().flatten().map(|t| self.condition(t)).collect();
        match value {
            Value::Null => return Condition::Always,
            Value::Array(list) => return Condition::All(list.iter().map(|c| self.condition(c)).collect()),
            // Reference to a named predicate
            Value::String(name) => {
                let path = self.data.join("predicate").join(format!("{}.json", short(name)));
                return read_json(&path).map_or(Condition::Never, |p| self.condition(&p));
            }
            _ => {}
        }
        match value["type"].as_str().map(short) {
            Some("all_of") => Condition::All(terms("terms")),
            Some("any_of") => Condition::Any(terms("terms")),
            Some("inverted") => Condition::Not(Box::new(self.condition(&value["term"]))),
            Some("random_chance") => Condition::Chance(value["chance"].as_f64().unwrap_or(0.0) as f32),
            Some("table_bonus") => Condition::TableBonus(
                value["enchantment"].as_str().unwrap_or_default().to_owned(),
                value["chances"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.as_f64().map(|c| c as f32))
                    .collect(),
            ),
            Some("match_block") => Condition::State(
                value["state"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| Some((k.clone(), scalar(v)?)))
                    .collect(),
            ),
            Some("match_tool") => {
                let predicate = &value["predicate"];
                if !predicate["items"].is_null() {
                    return Condition::ToolIs(self.ingredient(&predicate["items"]));
                }
                predicate["predicates"]["minecraft:enchantments"][0]["enchantments"]
                    .as_str()
                    .map_or(Condition::Never, |name| Condition::ToolEnchanted(name.to_owned()))
            }
            // Explosions reduce loot elsewhere.
            Some("survives_explosion") => Condition::Always,
            // Conditions on entities or neighboring blocks: assumed to hold when in doubt, so that
            // a block mined by hand keeps its loot.
            Some("entity_properties" | "location_check") if self.blocks.get() => Condition::Always,
            Some("entity_properties") => self.creature(value),
            Some("location_check") => Condition::Biome(strings(&value["predicate"]["biomes"])),
            Some("killed_by_player") => Condition::ByPlayer,
            Some("random_chance_with_enchanted_bonus") => {
                let number = |value: &Value| value.as_f64().unwrap_or(0.0) as f32;
                let enchanted = &value["enchanted_chance"];
                Condition::LootingChance(
                    number(&value["unenchanted_chance"]),
                    number(&enchanted["base"]),
                    number(&enchanted["per_level_above_first"]),
                )
            }
            _ => Condition::Never,
        }
    }

    fn modifiers(&self, value: &Value) -> Vec<Modifier> {
        let list: Vec<&Value> = match value {
            Value::Array(list) => list.iter().collect(),
            Value::Null => Vec::new(),
            single => vec![single],
        };
        let mut out = Vec::new();
        for m in list {
            let enchantment = m["enchantment"].as_str().unwrap_or_default().to_owned();
            let parameter = |key: &str| m["parameters"][key].as_f64().unwrap_or(0.0);
            match m["type"].as_str().map(short) {
                Some("set_count") => out.push(Modifier::SetCount(
                    self.amount(&m["count"]),
                    m["add"].as_bool().unwrap_or(false),
                    self.condition(&m["condition"]),
                )),
                Some("apply_bonus") => match m["formula"].as_str().map(short) {
                    Some("ore_drops") => out.push(Modifier::OreDrops(enchantment)),
                    Some("uniform_bonus_count") => {
                        out.push(Modifier::UniformBonus(enchantment, parameter("bonusMultiplier") as i32));
                    }
                    Some("binomial_with_bonus_count") => out.push(Modifier::BinomialBonus(
                        enchantment,
                        parameter("extra") as i32,
                        parameter("probability") as f32,
                    )),
                    _ => {}
                },
                Some("enchanted_count_increase") => {
                    out.push(Modifier::Looting(self.amount(&m["count"]), m["limit"].as_i64().unwrap_or(0) as i32));
                }
                Some("furnace_smelt") => out.push(Modifier::Smelt(self.condition(&m["condition"]))),
                Some("set_damage") => match self.amount(&m["damage"]) {
                    Amount::Uniform(min, max) => out.push(Modifier::Wear(min, max)),
                    Amount::Constant(share) => out.push(Modifier::Wear(share, share)),
                    Amount::Binomial(..) => {}
                },
                Some("set_potion") => {
                    out.extend(m["id"].as_str().and_then(|n| self.id("minecraft:potion", n)).map(Modifier::Potion));
                }
                Some("enchant_randomly") => out.push(Modifier::EnchantOne(self.enchantments(&m["options"]))),
                Some("enchant_with_levels") => {
                    out.push(Modifier::EnchantLevels(self.enchantments(&m["options"]), self.amount(&m["levels"])));
                }
                Some("set_enchantments") => {
                    let levels = m["enchantments"].as_object().into_iter().flatten();
                    let known = levels.filter_map(|(name, level)| {
                        Some((self.id("minecraft:enchantment", name)?, level.as_i64()? as i32))
                    });
                    out.push(Modifier::Enchant(known.collect()));
                }
                Some("set_random_potion") => {
                    let mut kinds = Vec::new();
                    for name in strings(&m["options"]) {
                        match name.strip_prefix('#') {
                            Some(tag) => kinds.extend(self.potion_tags.get(tag).into_iter().flatten()),
                            None => kinds.extend(self.id("minecraft:potion", &name)),
                        }
                    }
                    out.push(Modifier::PotionOne(kinds));
                }
                // One dye and up to two more
                Some("set_random_dyes") => out.push(Modifier::Dye(Amount::Uniform(1.0, 3.0))),
                Some("set_stew_effect") => {
                    let effects = m["effects"].as_array().into_iter().flatten().filter_map(|e| {
                        let seconds = match self.amount(&e["duration"]) {
                            Amount::Constant(seconds) => seconds,
                            Amount::Uniform(min, max) => (min + max) / 2.0,
                            Amount::Binomial(n, p) => n as f32 * p,
                        };
                        let id = self.id("minecraft:mob_effect", e["type"].as_str()?)?;
                        Some((id, (seconds * 20.0) as i32))
                    });
                    out.push(Modifier::Stew(effects.collect()));
                }
                Some("set_ominous_bottle_amplifier") => out.push(Modifier::Omen(self.amount(&m["amplifier"]))),
                Some("limit_count") => {
                    let bound = |key: &str| m["limit"][key].as_i64().map(|v| v as i32);
                    out.push(Modifier::Limit(bound("min"), bound("max")));
                }
                _ => {}
            }
        }
        out
    }

    fn entry(&self, value: &Value) -> Entry {
        let when = self.condition(&value["condition"]);
        let weight = value["weight"].as_i64().unwrap_or(1) as i32;
        let children = || value["children"].as_array().into_iter().flatten().map(|c| self.entry(c)).collect();
        match value["type"].as_str().map(short) {
            Some("alternatives") => Entry::First { children: children(), when },
            Some("group" | "sequence") => Entry::All { children: children(), when },
            Some("item") => match value["name"].as_str().and_then(|n| self.id("minecraft:item", n)) {
                Some(item) => {
                    self.note_chart(item, &value["modifier"]);
                    Entry::Item { item, weight, when, modifiers: self.modifiers(&value["modifier"]) }
                }
                None => Entry::Empty { weight, when },
            },
            Some("tag") => {
                let name = value["items"].as_str().unwrap_or_default().trim_start_matches('#');
                let items = Value::String(format!("#{name}"));
                let single = |item| Entry::Item { item, weight, when: Condition::Always, modifiers: Vec::new() };
                Entry::All { children: self.ingredient(&items).into_iter().map(single).collect(), when }
            }
            Some("loot_table") => Entry::Table {
                name: value["value"].as_str().map_or("", short).to_owned(),
                weight,
                quality: value["quality"].as_i64().unwrap_or(0) as i32,
                when,
                modifiers: self.modifiers(&value["modifier"]),
            },
            _ => Entry::Empty { weight, when },
        }
    }
}

fn resolve_tag(
    tag: &str,
    raw: &HashMap<String, Value>,
    entries: &HashMap<String, i32>,
    out: &mut Vec<i32>,
    depth: usize,
) -> Result<()> {
    if depth > 32 {
        return Err(format!("Tag {tag} refers to itself in a circle"));
    }
    let Some(definition) = raw.get(tag) else { return Ok(()) };
    for value in array(&definition["values"])? {
        let name = value.as_str().or_else(|| value["id"].as_str()).ok_or("Tag entry without a name")?;
        if let Some(inner) = name.strip_prefix('#') {
            resolve_tag(inner, raw, entries, out, depth + 1)?;
        } else if let Some(id) = entries.get(name)
            && !out.contains(id)
        {
            out.push(*id);
        }
    }
    Ok(())
}

/// All JSON files under `dir` with their path as the ID (`a/b/name`).
fn json_files(dir: &Path) -> Vec<(String, PathBuf)> {
    fn visit(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                visit(&path, &format!("{prefix}{name}/"), out);
            } else if let Some(stem) = name.strip_suffix(".json") {
                out.push((format!("{prefix}{stem}"), path));
            }
        }
    }
    let mut out = Vec::new();
    visit(dir, "", &mut out);
    out.sort();
    out
}

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn short(name: &str) -> &str {
    name.strip_prefix("minecraft:").unwrap_or(name)
}

fn object(v: &Value) -> Result<&serde_json::Map<String, Value>> {
    v.as_object().ok_or_else(|| "Object expected".to_owned())
}

fn array(v: &Value) -> Result<&Vec<Value>> {
    v.as_array().ok_or_else(|| "List expected".to_owned())
}

fn string(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| "String expected".to_owned())
}

fn int(v: &Value) -> Result<i32> {
    v.as_i64().map(|v| v as i32).ok_or_else(|| "Integer expected".to_owned())
}

fn float(v: &Value) -> Result<f32> {
    v.as_f64().map(|v| v as f32).ok_or_else(|| "Number expected".to_owned())
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(list) => list.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
