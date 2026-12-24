//! Crafting, furnaces and fuels.

use rc_data::GameData;
use rc_data::raw::RawRecipe;
use rc_world::ItemStack;
use rustc_hash::FxHashMap;

#[derive(Clone, Copy, Debug)]
pub struct Smelting {
    pub result: i32,
    pub count: i32,
    /// Duration in an ordinary furnace
    pub ticks: i32,
    pub experience: f32,
}

pub struct Recipes {
    data: &'static GameData,
    /// Item in the first occupied cell -> possible recipes
    index: FxHashMap<i32, Vec<u32>>,
    smelting: FxHashMap<(u8, i32), Smelting>,
}

/// Number of the furnace type of a block.
pub fn furnace_kind(name: &str) -> u8 {
    match name {
        "blast_furnace" => 1,
        "smoker" => 2,
        _ => 0,
    }
}

impl Recipes {
    pub fn new(data: &'static GameData) -> Self {
        let mut index: FxHashMap<i32, Vec<u32>> = FxHashMap::default();
        for (recipe, id) in data.recipes.iter().zip(0u32..) {
            let mut first: Vec<i32> = if recipe.width == 0 {
                recipe.cells.iter().flatten().copied().collect()
            } else {
                // Patterns laid out mirrored also begin with the matching item.
                let width = usize::from(recipe.width);
                let mirrored = (0..recipe.cells.len()).map(|i| i / width * width + width - 1 - i % width);
                let start = |mut order: Box<dyn Iterator<Item = usize>>| order.find(|i| !recipe.cells[*i].is_empty());
                let starts = [start(Box::new(0..recipe.cells.len())), start(Box::new(mirrored))];
                starts.into_iter().flatten().flat_map(|i| recipe.cells[i].iter().copied()).collect()
            };
            first.sort_unstable();
            first.dedup();
            for item in first {
                index.entry(item).or_default().push(id);
            }
        }
        let mut smelting = FxHashMap::default();
        for entry in &data.smelting {
            let kind = match entry.kind.as_str() {
                "smelting" => 0,
                "blasting" => 1,
                "smoking" => 2,
                _ => continue,
            };
            for input in &entry.input {
                let value = Smelting {
                    result: entry.result,
                    count: i32::from(entry.count).max(1),
                    ticks: entry.ticks as i32,
                    experience: entry.experience,
                };
                smelting.insert((kind, *input), value);
            }
        }
        Self { data, index, smelting }
    }

    /// Result of a crafting grid of this width, including the recipes with rules of their own.
    pub fn make(&self, grid: &[ItemStack], width: usize) -> ItemStack {
        let plain = self.find(grid, width);
        if plain.is_empty() { crate::crafts::special(self.data, grid, width) } else { plain }
    }

    /// Result of an ordinary recipe
    pub fn find(&self, grid: &[ItemStack], width: usize) -> ItemStack {
        let Some(first) = grid.iter().find(|i| !i.is_empty()) else { return ItemStack::EMPTY };
        let candidates = self.index.get(&first.id).map_or(&[][..], Vec::as_slice);
        let height = grid.len() / width;
        // Occupied area of the grid
        let used = |i: &usize| !grid[*i].is_empty();
        let cells: Vec<usize> = (0..grid.len()).filter(used).collect();
        let (x0, x1) = (cells.iter().map(|i| i % width).min(), cells.iter().map(|i| i % width).max());
        let (y0, y1) = (cells.iter().map(|i| i / width).min(), cells.iter().map(|i| i / width).max());
        let (Some(x0), Some(x1), Some(y0), Some(y1)) = (x0, x1, y0, y1) else { return ItemStack::EMPTY };
        debug_assert!(y1 < height);
        let (w, h) = (x1 - x0 + 1, y1 - y0 + 1);
        for id in candidates {
            let recipe = &self.data.recipes[*id as usize];
            let fits = if recipe.width == 0 {
                recipe.cells.len() == cells.len() && {
                    let items: Vec<i32> = cells.iter().map(|i| grid[*i].id).collect();
                    assign(recipe, &items, 0, 0)
                }
            } else {
                (usize::from(recipe.width), usize::from(recipe.height)) == (w, h)
                    && [false, true].into_iter().any(|mirror| {
                        (0..w * h).all(|i| {
                            let (x, y) = (i % w, i / w);
                            let cell = &recipe.cells[y * w + if mirror { w - 1 - x } else { x }];
                            let item = &grid[(y0 + y) * width + x0 + x];
                            if item.is_empty() { cell.is_empty() } else { cell.contains(&item.id) }
                        })
                    })
            };
            if fits {
                return ItemStack::new(recipe.result, i32::from(recipe.count).max(1));
            }
        }
        ItemStack::EMPTY
    }

    pub fn smelt(&self, kind: u8, input: i32) -> Option<Smelting> {
        self.smelting.get(&(kind, input)).copied()
    }

    /// Experience per piece for a finished result.
    pub fn experience(&self, kind: u8, result: i32) -> f32 {
        let same = |((k, _), s): &(&(u8, i32), &Smelting)| *k == kind && s.result == result;
        self.smelting.iter().filter(same).map(|(_, s)| s.experience / s.count as f32).fold(0.0, f32::max)
    }

    /// Burn time in ticks, 0 = does not burn.
    pub fn fuel(&self, item: i32) -> i32 {
        self.data.item(item).fuel
    }
}

/// Assigns a different cell to each shapeless ingredient.
fn assign(recipe: &RawRecipe, items: &[i32], next: usize, used: u16) -> bool {
    let Some(item) = items.get(next) else { return true };
    (0..recipe.cells.len())
        .any(|i| used >> i & 1 == 0 && recipe.cells[i].contains(item) && assign(recipe, items, next + 1, used | 1 << i))
}
