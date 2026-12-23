//! Zufallsgroessen aus den Spieldaten: ganze Zahlen, Kommazahlen, Hoehen und gewichtete Listen.

use serde_json::Value;

use super::random::Random;
use super::{MAX_Y, MIN_Y, SEA_LEVEL};

type Result<T> = std::result::Result<T, String>;

/// Liest einen Teil einer Beschreibung und nennt im Fehlerfall, was fehlt.
pub fn field<'a>(json: &'a Value, key: &str) -> Result<&'a Value> {
    json.get(key).ok_or_else(|| format!("{key} fehlt in {json}"))
}

pub fn int(json: &Value, key: &str) -> Result<i32> {
    field(json, key)?.as_i64().map(|v| v as i32).ok_or_else(|| format!("{key} ist keine ganze Zahl in {json}"))
}

pub fn int_or(json: &Value, key: &str, default: i32) -> i32 {
    json[key].as_i64().map_or(default, |v| v as i32)
}

pub fn float(json: &Value, key: &str) -> Result<f32> {
    field(json, key)?.as_f64().map(|v| v as f32).ok_or_else(|| format!("{key} ist keine Zahl in {json}"))
}

pub fn float_or(json: &Value, key: &str, default: f32) -> f32 {
    json[key].as_f64().map_or(default, |v| v as f32)
}

pub fn flag(json: &Value, key: &str) -> bool {
    json[key].as_bool().unwrap_or(false)
}

pub fn text<'a>(json: &'a Value, key: &str) -> Result<&'a str> {
    field(json, key)?.as_str().ok_or_else(|| format!("{key} ist kein Text in {json}"))
}

pub fn list<'a>(json: &'a Value, key: &str) -> Result<&'a [Value]> {
    field(json, key)?.as_array().map(Vec::as_slice).ok_or_else(|| format!("{key} ist keine Liste in {json}"))
}

/// Art eines Teils ohne `minecraft:`.
pub fn kind(json: &Value) -> Result<&str> {
    text(json, "type").map(rc_data::short)
}

/// Liste mit Gewichten.
#[derive(Clone, Debug)]
pub struct Weighted<T> {
    entries: Vec<(T, i32)>,
    total: i32,
}

impl<T> Weighted<T> {
    pub fn new(entries: Vec<(T, i32)>) -> Self {
        let total = entries.iter().map(|e| e.1).sum();
        Self { entries, total }
    }

    /// Liest `[{data, weight}, ...]`.
    pub fn parse(json: &[Value], mut read: impl FnMut(&Value) -> Result<T>) -> Result<Self> {
        json.iter()
            .map(|e| Ok((read(field(e, "data")?)?, int_or(e, "weight", 1))))
            .collect::<Result<_>>()
            .map(Self::new)
    }

    pub fn pick(&self, random: &mut Random) -> Option<&T> {
        if self.total <= 0 {
            return None;
        }
        let mut left = random.below(self.total);
        self.entries
            .iter()
            .find(|(_, weight)| {
                left -= weight;
                left < 0
            })
            .map(|(entry, _)| entry)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|e| &e.0)
    }
}

#[derive(Clone, Debug)]
pub enum Ints {
    Const(i32),
    Uniform(i32, i32),
    /// Kleine Werte haeufiger
    Low(i32, i32),
    VeryLow(i32, i32),
    Clamped(Box<Ints>, i32, i32),
    Normal {
        mean: f32,
        deviation: f32,
        min: i32,
        max: i32,
    },
    Trapezoid {
        min: i32,
        max: i32,
        plateau: i32,
    },
    Weighted(Weighted<Ints>),
}

impl Ints {
    pub fn parse(json: &Value) -> Result<Self> {
        if let Some(value) = json.as_i64() {
            return Ok(Self::Const(value as i32));
        }
        let (low, high) = ("min_inclusive", "max_inclusive");
        let bounds = || Ok::<_, String>((int(json, low)?, int(json, high)?));
        Ok(match kind(json)? {
            "constant" => Self::Const(int(json, "value")?),
            "uniform" => bounds().map(|(a, b)| Self::Uniform(a, b))?,
            "biased_to_bottom" => bounds().map(|(a, b)| Self::Low(a, b))?,
            "very_biased_to_bottom" => bounds().map(|(a, b)| Self::VeryLow(a, b))?,
            "clamped" => {
                let (min, max) = bounds()?;
                Self::Clamped(Box::new(Self::parse(field(json, "source")?)?), min, max)
            }
            "clamped_normal" => {
                let (min, max) = bounds()?;
                Self::Normal { mean: float(json, "mean")?, deviation: float(json, "deviation")?, min, max }
            }
            "trapezoid" => {
                let bound = |long: &str, short: &str| int(json, long).or_else(|_| int(json, short));
                Self::Trapezoid {
                    min: bound(low, "min")?,
                    max: bound(high, "max")?,
                    plateau: int_or(json, "plateau", 0),
                }
            }
            "weighted_list" => Self::Weighted(Weighted::parse(list(json, "distribution")?, Self::parse)?),
            other => return Err(format!("Unbekannte Zahlenart {other}")),
        })
    }

    pub fn get(&self, random: &mut Random) -> i32 {
        match self {
            Self::Const(value) => *value,
            Self::Uniform(min, max) => random.between(*min, *max),
            Self::Low(min, max) => {
                let limit = random.below(max - min + 1);
                min + random.below(limit + 1)
            }
            Self::VeryLow(min, max) => {
                let limit = random.below(max - min + 1);
                let limit = random.below(limit + 1);
                min + random.below(limit + 1)
            }
            Self::Clamped(source, min, max) => source.get(random).max(*min).min(*max),
            Self::Normal { mean, deviation, min, max } => {
                normal(random, *mean, *deviation).max(*min as f32).min(*max as f32) as i32
            }
            Self::Trapezoid { min, max, plateau } => {
                if *plateau == 0 && *max == -min {
                    let first = random.below(max + 1);
                    return first - random.below(max + 1);
                }
                trapezoid(random, *min, *max, *plateau)
            }
            Self::Weighted(list) => list.pick(random).map_or(0, |entry| entry.get(random)),
        }
    }

    /// Kleinster moeglicher Wert.
    pub fn min(&self) -> i32 {
        match self {
            Self::Const(v) => *v,
            Self::Uniform(min, _) | Self::Low(min, _) | Self::VeryLow(min, _) => *min,
            Self::Clamped(source, min, _) => source.min().max(*min),
            Self::Normal { min, .. } | Self::Trapezoid { min, .. } => *min,
            Self::Weighted(list) => list.iter().map(Self::min).min().unwrap_or(0),
        }
    }

    /// Groesster moeglicher Wert.
    pub fn max(&self) -> i32 {
        match self {
            Self::Const(v) => *v,
            Self::Uniform(_, max) | Self::Low(_, max) | Self::VeryLow(_, max) => *max,
            Self::Clamped(source, _, max) => source.max().min(*max),
            Self::Normal { max, .. } | Self::Trapezoid { max, .. } => *max,
            Self::Weighted(list) => list.iter().map(Self::max).max().unwrap_or(0),
        }
    }
}

fn trapezoid(random: &mut Random, min: i32, max: i32, plateau: i32) -> i32 {
    let range = max - min;
    if plateau >= range {
        return random.between(min, max);
    }
    let side = (range - plateau) / 2;
    let first = random.between(0, range - side);
    min + first + random.between(0, side)
}

pub fn normal(random: &mut Random, mean: f32, deviation: f32) -> f32 {
    mean + random.gaussian() as f32 * deviation
}

/// Gleichverteilt von `min` bis ausschliesslich `max`.
pub fn between(random: &mut Random, min: f32, max: f32) -> f32 {
    random.f32() * (max - min) + min
}

#[derive(Clone, Debug)]
pub enum Floats {
    Const(f32),
    Uniform(f32, f32),
    Normal { mean: f32, deviation: f32, min: f32, max: f32 },
    Trapezoid { min: f32, max: f32, plateau: f32 },
}

impl Floats {
    pub fn parse(json: &Value) -> Result<Self> {
        if let Some(value) = json.as_f64() {
            return Ok(Self::Const(value as f32));
        }
        Ok(match kind(json)? {
            "constant" => Self::Const(float(json, "value")?),
            "uniform" => Self::Uniform(float(json, "min_inclusive")?, float(json, "max_exclusive")?),
            "clamped_normal" => Self::Normal {
                mean: float(json, "mean")?,
                deviation: float(json, "deviation")?,
                min: float(json, "min")?,
                max: float(json, "max")?,
            },
            "trapezoid" => {
                Self::Trapezoid { min: float(json, "min")?, max: float(json, "max")?, plateau: float(json, "plateau")? }
            }
            other => return Err(format!("Unbekannte Zahlenart {other}")),
        })
    }

    pub fn get(&self, random: &mut Random) -> f32 {
        match self {
            Self::Const(value) => *value,
            Self::Uniform(min, max) => between(random, *min, *max),
            Self::Normal { mean, deviation, min, max } => normal(random, *mean, *deviation).max(*min).min(*max),
            Self::Trapezoid { min, max, plateau } => {
                let range = max - min;
                let side = (range - plateau) / 2.0;
                let first = min + random.f32() * (range - side);
                first + random.f32() * side
            }
        }
    }
}

/// Hoehenangabe, bezogen auf Null, den Boden, die Decke oder den Meeresspiegel.
pub fn anchor(json: &Value) -> Result<i32> {
    if let Some(value) = json.as_i64() {
        return Ok(value as i32);
    }
    let known: [(&str, fn(i32) -> i32); 4] = [
        ("absolute", |v| v),
        ("above_bottom", |v| MIN_Y + v),
        ("below_top", |v| MAX_Y - 1 - v),
        ("relative_to_sea_level", |v| SEA_LEVEL + v),
    ];
    known
        .iter()
        .find_map(|(key, resolve)| json[key].as_i64().map(|v| resolve(v as i32)))
        .ok_or_else(|| format!("Unbekannte Hoehenangabe {json}"))
}

#[derive(Clone, Debug)]
pub enum Heights {
    Const(i32),
    Uniform(i32, i32),
    Trapezoid { min: i32, max: i32, plateau: i32 },
    Low { min: i32, max: i32, inner: i32 },
    VeryLow { min: i32, max: i32, inner: i32 },
    Weighted(Weighted<Heights>),
}

impl Heights {
    pub fn parse(json: &Value) -> Result<Self> {
        if json.get("type").is_none() {
            return anchor(json).map(Self::Const);
        }
        let kind = kind(json)?;
        if kind == "constant" {
            return anchor(field(json, "value")?).map(Self::Const);
        }
        if kind == "weighted_list" {
            return Weighted::parse(list(json, "distribution")?, Self::parse).map(Self::Weighted);
        }
        let (min, max) = (anchor(field(json, "min_inclusive")?)?, anchor(field(json, "max_inclusive")?)?);
        let inner = int_or(json, "inner", 1);
        Ok(match kind {
            "uniform" => Self::Uniform(min, max),
            "trapezoid" => Self::Trapezoid { min, max, plateau: int_or(json, "plateau", 0) },
            "biased_to_bottom" => Self::Low { min, max, inner },
            "very_biased_to_bottom" => Self::VeryLow { min, max, inner },
            other => return Err(format!("Unbekannte Hoehenverteilung {other}")),
        })
    }

    pub fn get(&self, random: &mut Random) -> i32 {
        match *self {
            Self::Const(y) => y,
            Self::Uniform(min, max) | Self::Trapezoid { min, max, .. } if min > max => min,
            Self::Uniform(min, max) => random.between(min, max),
            Self::Trapezoid { min, max, plateau } => trapezoid(random, min, max, plateau),
            Self::Low { min, max, inner } | Self::VeryLow { min, max, inner } if max - min - inner < 0 => min,
            Self::Low { min, max, inner } => {
                let limit = random.below(max - min - inner + 1);
                random.below(limit + inner) + min
            }
            Self::VeryLow { min, max, inner } => {
                let upper = random.within(min + inner, max);
                let upper = random.within(min, upper - 1);
                random.within(min, upper - 1 + inner)
            }
            Self::Weighted(ref list) => list.pick(random).map_or(0, |entry| entry.get(random)),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn values_stay_in_range() {
        let mut random = Random::wide(3);
        for json in [
            json!({"type": "minecraft:uniform", "min_inclusive": -2, "max_inclusive": 5}),
            json!({"type": "biased_to_bottom", "min_inclusive": -2, "max_inclusive": 5}),
            json!({"type": "very_biased_to_bottom", "min_inclusive": -2, "max_inclusive": 5}),
            json!({"type": "clamped_normal", "mean": 1.0, "deviation": 9.0, "min_inclusive": -2, "max_inclusive": 5}),
        ] {
            let ints = Ints::parse(&json).unwrap();
            assert!((0..500).map(|_| ints.get(&mut random)).all(|v| (-2..=5).contains(&v)));
            assert_eq!(ints.max(), 5);
        }
    }

    #[test]
    fn anchors_refer_to_the_world_limits() {
        assert_eq!(anchor(&json!({"above_bottom": 8})), Ok(-56));
        assert_eq!(anchor(&json!({"below_top": 0})), Ok(319));
        assert!(anchor(&json!({"daneben": 1})).is_err());
    }
}
