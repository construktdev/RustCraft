//! Wandelt die Ausgabe des offiziellen Datengenerators und des eigenen
//! Extraktors in die kompakte Datendatei um.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::raw::*;
use crate::state_flags;

type Result<T> = std::result::Result<T, String>;

struct Context<'a> {
    /// `data/minecraft` in der Generatorausgabe
    data: &'a Path,
    registries: BTreeMap<String, HashMap<String, i32>>,
    item_tags: BTreeMap<String, Vec<i32>>,
    enchantment_tags: BTreeMap<String, Vec<i32>>,
    /// Gerade geht es um die Beute von Bloecken.
    blocks: Cell<bool>,
}

impl Context<'_> {
    /// Wertet eine Zahl aus, die von den Umstaenden abhaengen kann, und nimmt dabei die
    /// ueblichen an: ein gewoehnlicher Ofen, ein schon angefangener Komposter. Bei
    /// Zufallswerten ist es der Durchschnitt. Fehlt die Angabe, ist es 0.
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
            other => Err(format!("Unbekannte Rechenart {other} in {kind}")),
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
            *names.get_mut(id).ok_or_else(|| format!("Luecke in Registry {name}"))? = entry.clone();
        }
        out.registries.insert(name.clone(), names);
    }

    // Datengetriebene Registries: Reihenfolge alphabetisch, sie bestimmt unsere IDs.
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
        blocks: Cell::new(false),
    };

    import_blocks(&mut out, &read_json(&reports.join("blocks.json"))?, &extract)?;
    import_items(&mut out, &context, &reports.join("minecraft").join("components").join("item"))?;
    import_effects(&mut out, &context, &extract)?;
    import_recipes(&mut out, &context)?;
    import_loot(&mut out, &context)?;
    import_worldgen(&mut out, &context, &reports, &extract)?;
    import_enchantments(&mut out, &context)?;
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
                values.try_into().map_err(|_| "Kollisionsbox ohne sechs Werte".to_owned())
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
                // Abstand aus den Zustaenden ableiten statt eine Reihenfolge anzunehmen.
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
                        .ok_or_else(|| format!("{name}: Eigenschaft {property} unvollstaendig"))
                        .and_then(|s| Ok(int(&s["id"])? - first))
                })?;
                props.push((property.clone(), values, stride as u16));
            }
        }
        // Groesster Abstand zuerst, das macht das Zerlegen einer ID eindeutig.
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
                return Err(format!("{name}: Zustands-IDs folgen nicht dem erwarteten Muster"));
            }
        }
        out.blocks.push(RawBlock {
            name: name.to_owned(),
            kind: info["kind"].as_str().ok_or_else(|| format!("{name}: Bauart fehlt"))?.to_owned(),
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
        ));
    }

    // Die Hoehenkarten-Eigenschaft haengt an Tags, die der Extraktor nicht kennt.
    let empty = Vec::new();
    let tags = &out.tags["minecraft:block"];
    let motion = tags.get("minecraft:blocks_motion_in_heightmap").unwrap_or(&empty);
    let no_leaves = tags.get("minecraft:blocks_motion_in_heightmap_no_leaves").unwrap_or(&empty);
    if motion.is_empty() || no_leaves.is_empty() {
        return Err("Tags fuer Hoehenkarten fehlen".to_owned());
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

/// Was ein Gegenstand beim Verzehr bewirkt. Unbekannte Folgen bleiben aus.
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

fn import_items(out: &mut RawData, context: &Context<'_>, dir: &Path) -> Result<()> {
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
        // Ergebnisse mit eigenen Komponenten (etwa Traenke) werden nicht nachgebildet.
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
    // Nur was der Server auch auswertet
    const FOLDERS: [&str; 6] = ["blocks/", "entities/", "chests/", "shearing/", "gameplay/fishing", "archaeology/"];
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
            items: context.ingredient(&info["supported_items"]),
            excludes: context.enchantments(&info["exclusive_set"]),
        });
    }
    Ok(())
}

/// Uebernimmt die Vorschriften der Weltgenerierung. Ausgewertet werden sie erst beim Start.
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
        // Tags der Generierung kennt der Client nicht, deshalb fehlen sie in `tags`.
        let dir = if kind == "tags" { context.data.join("tags").join("worldgen") } else { folder.join(kind) };
        let entries: BTreeMap<String, Value> =
            json_files(&dir).into_iter().map(|(name, path)| Ok((name, read_json(&path)?))).collect::<Result<_>>()?;
        if entries.is_empty() {
            return Err(format!("Der Datengenerator lieferte nichts zu worldgen/{kind}"));
        }
        out.worldgen.entries.insert(kind.to_owned(), entries);
    }

    let report = read_json(&reports.join("biome_parameters").join("minecraft").join("overworld.json"))?;
    let scaled = |v: &Value| v.as_f64().map(|v| (v * 10_000.0).round() as i32).ok_or("Klimawert erwartet");
    for entry in array(&report["biomes"])? {
        let name = string(&entry["biome"])?;
        let id = context.id("minecraft:worldgen/biome", name).ok_or_else(|| format!("Unbekanntes Biom {name}"))?;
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
        out.worldgen.climate.push((id as u16, limits));
    }

    for (name, part) in object(&extract["templates"])? {
        out.worldgen.templates.insert(name.clone(), string(part)?.to_owned());
    }
    if out.worldgen.templates.is_empty() {
        return Err("Die Bauteile der Bauwerke fehlen".to_owned());
    }
    Ok(())
}

impl Context<'_> {
    fn id(&self, registry: &str, name: &str) -> Option<i32> {
        self.registries.get(registry)?.get(name).copied()
    }

    /// Item-Name, `#tag` oder Liste davon.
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

    /// Verzauberungen als Name, `#tag` oder Liste davon
    fn enchantments(&self, value: &Value) -> Vec<i32> {
        let mut out = Vec::new();
        for name in strings(value) {
            match name.strip_prefix('#') {
                Some(tag) => out.extend(self.enchantment_tags.get(tag).into_iter().flatten()),
                None => out.extend(self.id("minecraft:enchantment", &name)),
            }
        }
        out
    }

    /// Bedingungen an das erlegte Wesen. Was der Server nicht nachbildet, trifft nie zu.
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
            // Verweis auf ein benanntes Praedikat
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
            // Explosionen verringern Beute an anderer Stelle.
            Some("survives_explosion") => Condition::Always,
            // Bedingungen an Entitaeten oder Nachbarbloecke: im Zweifel zutreffend,
            // damit ein von Hand abgebauter Block seine Beute behaelt.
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
                Some(item) => Entry::Item { item, weight, when, modifiers: self.modifiers(&value["modifier"]) },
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
        return Err(format!("Tag {tag} verweist im Kreis"));
    }
    let Some(definition) = raw.get(tag) else { return Ok(()) };
    for value in array(&definition["values"])? {
        let name = value.as_str().or_else(|| value["id"].as_str()).ok_or("Tag-Eintrag ohne Namen")?;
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

/// Alle JSON-Dateien unter `dir` mit ihrem Pfad als Kennung (`a/b/name`).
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
    v.as_object().ok_or_else(|| "Objekt erwartet".to_owned())
}

fn array(v: &Value) -> Result<&Vec<Value>> {
    v.as_array().ok_or_else(|| "Liste erwartet".to_owned())
}

fn string(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| "Zeichenkette erwartet".to_owned())
}

fn int(v: &Value) -> Result<i32> {
    v.as_i64().map(|v| v as i32).ok_or_else(|| "Ganzzahl erwartet".to_owned())
}

fn float(v: &Value) -> Result<f32> {
    v.as_f64().map(|v| v as f32).ok_or_else(|| "Zahl erwartet".to_owned())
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
