//! The dimensions a world consists of and what sets them apart.

use crate::chunk::{HEIGHT, MIN_Y};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dim {
    #[default]
    Overworld,
    Nether,
    End,
}

impl Dim {
    pub const ALL: [Self; 3] = [Self::Overworld, Self::Nether, Self::End];

    /// Full name as in the protocol and in saved data
    pub const fn name(self) -> &'static str {
        match self {
            Self::Overworld => "minecraft:overworld",
            Self::Nether => "minecraft:the_nether",
            Self::End => "minecraft:the_end",
        }
    }

    pub fn by_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|dim| rc_data::short(dim.name()) == rc_data::short(name))
    }

    /// Lowest height at which blocks can be. Chunks always cover the range of the Overworld in
    /// memory, what lies outside of the own range stays empty and is never sent or saved.
    pub const fn min_y(self) -> i32 {
        match self {
            Self::Overworld => MIN_Y,
            Self::Nether | Self::End => 0,
        }
    }

    /// First height above the build limit
    pub const fn max_y(self) -> i32 {
        match self {
            Self::Overworld => MIN_Y + HEIGHT,
            Self::Nether | Self::End => 256,
        }
    }

    /// First height above the generated terrain. In the Nether nothing grows above the bedrock.
    /// Cities in the End reach far beyond it.
    pub const fn roof(self) -> i32 {
        match self {
            Self::Overworld => MIN_Y + HEIGHT,
            Self::Nether | Self::End => 128,
        }
    }

    pub const fn holds(self, y: i32) -> bool {
        self.min_y() <= y && y < self.max_y()
    }

    /// The sections of a chunk that belong to this dimension
    pub const fn sections(self) -> std::ops::Range<usize> {
        ((self.min_y() - MIN_Y) >> 4) as usize..((self.max_y() - MIN_Y) >> 4) as usize
    }

    /// First height above the sea
    pub const fn sea_level(self) -> i32 {
        match self {
            Self::Overworld => 63,
            Self::Nether => 32,
            Self::End => 0,
        }
    }

    /// Does light fall from an open sky?
    pub const fn has_sky(self) -> bool {
        !matches!(self, Self::Nether)
    }

    /// Are there day and night, rain and snow?
    pub const fn has_weather(self) -> bool {
        matches!(self, Self::Overworld)
    }

    /// Bedrock closes the world at the top.
    pub const fn has_ceiling(self) -> bool {
        matches!(self, Self::Nether)
    }

    /// Water evaporates and lava flows like water elsewhere.
    pub const fn is_hot(self) -> bool {
        matches!(self, Self::Nether)
    }

    /// One block here is as far as this many in the Overworld.
    pub const fn scale(self) -> f64 {
        match self {
            Self::Overworld | Self::End => 1.0,
            Self::Nether => 8.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_the_sections() {
        assert_eq!(Dim::Overworld.sections(), 0..24);
        assert_eq!(Dim::Nether.sections(), 4..20);
        assert!(Dim::Nether.holds(0) && Dim::Nether.holds(255) && !Dim::Nether.holds(-1) && !Dim::Nether.holds(256));
        assert_eq!(Dim::by_name("the_nether"), Some(Dim::Nether));
        assert_eq!(Dim::by_name("minecraft:the_end"), Some(Dim::End));
        assert_eq!(Dim::End.sections(), Dim::Nether.sections());
        assert_eq!(Dim::by_name("minecraft:the_moon"), None);
    }
}
