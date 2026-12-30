//! Features: everything that is added to the bare terrain, from ores to trees.

use std::sync::Arc;

use rc_data::GameData;
use rc_data::raw::Rules;
use rc_protocol::BlockPos;
use rustc_hash::FxHashMap;
use serde_json::Value;

use super::climate::BiomeSet;
use super::jigsaw::Pools;
use super::placement::Placed;
use super::predicate::Provider;
use super::random::Random;
use super::region::Region;
use super::template::Template;
use super::values::{Weighted, field, float, kind, list};
use super::{Tables, dripstone, end, ice, multiface, nether, plant, stone, tree};

type Result<T> = std::result::Result<T, String>;

pub trait Feature: Send + Sync {
    /// Places the feature starting at `p`. Returns whether anything was created.
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool;
}

/// Compiles the descriptions in the game data and keeps what has already been compiled.
pub struct Library<'a> {
    pub data: &'static GameData,
    pub rules: &'a Rules,
    pub tables: &'a Tables,
    pub seed: i64,
    features: FxHashMap<String, Arc<dyn Feature>>,
    placed: FxHashMap<String, Arc<Placed>>,
    templates: FxHashMap<String, Arc<Template>>,
    pools: Option<Pools>,
}

impl<'a> Library<'a> {
    pub fn new(tables: &'a Tables, rules: &'a Rules, seed: i64) -> Self {
        Self {
            data: tables.data,
            rules,
            tables,
            seed,
            features: FxHashMap::default(),
            placed: FxHashMap::default(),
            templates: FxHashMap::default(),
            pools: None,
        }
    }

    pub fn entry(&self, section: &str, name: &str) -> Result<&'a Value> {
        let entries = self.rules.get(section);
        entries.and_then(|e| e.get(rc_data::short(name))).ok_or_else(|| format!("worldgen/{section}/{name} is missing"))
    }

    /// Names from an entry, a list or a tag with `#`.
    pub fn names(&self, section: &str, json: &'a Value) -> Result<Vec<&'a str>> {
        let single = std::slice::from_ref(json);
        let mut out = Vec::new();
        for entry in json.as_array().map_or(single, Vec::as_slice) {
            let name = entry.as_str().or_else(|| entry["id"].as_str());
            let name = name.ok_or_else(|| format!("Name expected: {entry}"))?;
            match name.strip_prefix('#') {
                Some(tag) => {
                    let tag = self.entry("tags", &format!("{section}/{}", rc_data::short(tag)))?;
                    out.extend(self.names(section, field(tag, "values")?)?);
                }
                None => out.push(rc_data::short(name)),
            }
        }
        Ok(out)
    }

    pub fn provider(&self, json: &Value, key: &str) -> Result<Provider> {
        Provider::parse(self.data, field(json, key)?)
    }

    pub fn template(&mut self, name: &str) -> Result<Arc<Template>> {
        let name = rc_data::short(name);
        if let Some(template) = self.templates.get(name) {
            return Ok(template.clone());
        }
        let template = Arc::new(Template::load(self.data, name)?);
        self.templates.insert(name.to_owned(), template.clone());
        Ok(template)
    }

    /// Pools of pieces from which jigsaw structures choose.
    pub fn pools(&mut self) -> Result<Pools> {
        if let Some(pools) = &self.pools {
            return Ok(pools.clone());
        }
        let pools = super::jigsaw::load_pools(self)?;
        self.pools = Some(pools.clone());
        Ok(pools)
    }

    /// Feature including its placement: a name or the description itself.
    pub fn placed(&mut self, json: &Value) -> Result<Arc<Placed>> {
        let Some(name) = json.as_str().map(rc_data::short) else {
            return Placed::parse(self, "", json, BiomeSet::default()).map(Arc::new);
        };
        if let Some(placed) = self.placed.get(name) {
            return Ok(placed.clone());
        }
        let json = self.entry("placed_feature", name)?;
        let placed = Arc::new(Placed::parse(self, name, json, BiomeSet::default())?);
        self.placed.insert(name.to_owned(), placed.clone());
        Ok(placed)
    }

    fn placed_list(&mut self, json: &Value) -> Result<Vec<Arc<Placed>>> {
        let single = std::slice::from_ref(json);
        json.as_array().map_or(single, Vec::as_slice).iter().map(|entry| self.placed(entry)).collect()
    }

    pub fn feature(&mut self, json: &Value) -> Result<Arc<dyn Feature>> {
        let Some(name) = json.as_str().map(rc_data::short) else { return self.build(json) };
        if let Some(feature) = self.features.get(name) {
            return Ok(feature.clone());
        }
        let feature = self.build(self.entry("feature", name)?).map_err(|e| format!("{name}: {e}"))?;
        self.features.insert(name.to_owned(), feature.clone());
        Ok(feature)
    }

    fn build(&mut self, json: &Value) -> Result<Arc<dyn Feature>> {
        macro_rules! make {
            ($($kind:ident)::+) => {
                Arc::new($($kind)::+::parse(self, json)?)
            };
        }
        Ok(match kind(json)? {
            "ore" => make!(stone::Ore),
            "disk" => make!(stone::Disk),
            "lake" => make!(stone::Lake),
            "geode" => make!(stone::Geode),
            "monster_room" => make!(stone::Dungeon),
            "fossil" => make!(stone::Fossil),
            "spring_feature" => make!(stone::Spring),
            "block_blob" => make!(stone::Blob),
            "underwater_magma" => make!(stone::Magma),
            "freeze_top_layer" => make!(ice::Freeze),
            "blue_ice" => make!(ice::BlueIce),
            "iceberg" => make!(ice::Iceberg),
            "spike" => make!(ice::Spike),
            "speleothem" => make!(dripstone::Speleothem),
            "speleothem_cluster" => make!(dripstone::Cluster),
            "large_dripstone" => make!(dripstone::Pillar),
            "multiface_growth" => make!(multiface::Growth),
            "sculk_patch" => make!(multiface::SculkPatch),
            "simple_block" => make!(plant::Single),
            "block_column" => make!(plant::Column),
            "block_pile" => make!(plant::Pile),
            "vegetation_patch" | "waterlogged_vegetation_patch" => make!(plant::Patch),
            "root_system" => make!(plant::Roots),
            "vines" => make!(plant::Vines),
            "bamboo" => make!(plant::Bamboo),
            "huge_red_mushroom" | "huge_brown_mushroom" => make!(plant::Mushroom),
            "coral_tree" => make!(plant::CoralTree),
            "coral_claw" => make!(plant::CoralClaw),
            "tree" => make!(tree::Tree),
            "fallen_tree" => make!(tree::Fallen),
            "delta_feature" => make!(nether::Delta),
            "huge_fungus" => make!(nether::Fungus),
            "netherrack_replace_blobs" => make!(nether::Lump),
            "random_neighbor_spread" => make!(nether::Cluster),
            "scattered_ore" => make!(stone::Scattered),
            "single_block_pillar" => make!(nether::Post),
            "projected_random_patchy_square" => make!(nether::Patchwork),
            "stepped_column_cluster" => make!(nether::Steps),
            "chorus_plant" => Arc::new(end::Chorus),
            "end_gateway" => make!(end::Gateway),
            "end_island" => Arc::new(end::Island),
            "end_platform" => Arc::new(end::Platform),
            "end_spike" => make!(end::Pillars),
            "template" => make!(super::template::Placement),
            "random_selector" => {
                let options = list(json, "features")?
                    .iter()
                    .map(|option| Ok((float(option, "chance")?, self.placed(field(option, "feature")?)?)));
                let options = options.collect::<Result<_>>()?;
                Arc::new(Choice::Chances(options, self.placed(field(json, "default")?)?))
            }
            "weighted_random_selector" => {
                Arc::new(Choice::Weighted(Weighted::parse(list(json, "features")?, |entry| self.placed(entry))?))
            }
            "random_boolean_selector" => {
                let [yes, no] = ["feature_true", "feature_false"].map(|key| self.placed(field(json, key)?));
                Arc::new(Choice::Coin(yes?, no?))
            }
            "simple_random_selector" => Arc::new(Choice::Any(self.placed_list(field(json, "features")?)?)),
            "sequence" => Arc::new(Choice::Sequence(self.placed_list(field(json, "features")?)?)),
            "overlay" => Arc::new(Choice::All(self.placed_list(field(json, "features")?)?)),
            "no_op" => Arc::new(Choice::All(Vec::new())),
            other => return Err(format!("Unknown feature {other}")),
        })
    }
}

/// Selection from other features.
enum Choice {
    Chances(Vec<(f32, Arc<Placed>)>, Arc<Placed>),
    Weighted(Weighted<Arc<Placed>>),
    Coin(Arc<Placed>, Arc<Placed>),
    Any(Vec<Arc<Placed>>),
    /// Until the first failure
    Sequence(Vec<Arc<Placed>>),
    All(Vec<Arc<Placed>>),
}

impl Feature for Choice {
    fn place(&self, region: &mut Region<'_>, random: &mut Random, p: BlockPos) -> bool {
        let chosen = match self {
            Self::Chances(options, default) => {
                options.iter().find(|(chance, _)| random.f32() < *chance).map_or(default, |(_, option)| option)
            }
            Self::Weighted(options) => match options.pick(random) {
                Some(option) => option,
                None => return false,
            },
            Self::Coin(yes, no) => {
                if random.coin() {
                    yes
                } else {
                    no
                }
            }
            Self::Any(options) => random.pick(options),
            Self::Sequence(parts) => return parts.iter().all(|part| part.place(region, random, p)),
            Self::All(parts) => {
                return parts.is_empty() | parts.iter().fold(false, |any, part| part.place(region, random, p) | any);
            }
        };
        chosen.place(region, random, p)
    }
}
