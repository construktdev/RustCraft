//! Entities without a life of their own: minecarts, boats, armor stands, item frames, paintings,
//! cushions, leash knots, end crystals and the fangs of an evoker.

use rc_protocol::{BlockPos, Compound, Nbt};
use rc_world::chunk::Order;
use rc_world::item::{fill_container, items_from_nbt, items_to_nbt};
use rc_world::{Dim, ItemStack};

use crate::blocks::{Placing, step};
use crate::boats::Boat;
use crate::clouds::Cloud;
use crate::combat::Blame;
use crate::entity::{Entity, Kind};
use crate::mobs::{Foe, block_at};
use crate::motion::Aabb;
use crate::packets::{self, Buf, Meta, sound};
use crate::player::{GameMode, Relay};
use crate::rails;
use crate::server::Server;
use crate::tame::Rope;
use crate::world::Pid;

/// Names of the colors in the order of their numbers
pub use rc_world::item::DYE_NAMES as COLORS;

pub fn color_of(name: &str) -> Option<i32> {
    COLORS.iter().position(|color| *color == name).map(|color| color as i32)
}

/// Slots of an armor stand
const SLOTS: [&str; 6] = ["mainhand", "offhand", "feet", "legs", "chest", "head"];
/// Resting pose of an armor stand: head, body, arms, legs
const POSE: [[f32; 3]; 6] =
    [[0.0; 3], [0.0; 3], [-10.0, 0.0, -10.0], [-15.0, 0.0, 10.0], [-1.0, 0.0, -1.0], [1.0, 0.0, 1.0]];
const LIMBS: [&str; 6] = ["Head", "Body", "LeftArm", "RightArm", "LeftLeg", "RightLeg"];
/// Ticks until the fangs snap shut and until they disappear
const FANGS: (i32, i32) = (8, 22);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Load {
    None,
    Chest,
    Hopper,
    Furnace,
    Tnt,
    Command,
}

#[derive(Clone, Debug)]
pub struct Cart {
    pub load: Load,
    pub items: Vec<ItemStack>,
    /// Loot table and seed until someone looks inside for the first time
    pub loot: Option<(String, i64)>,
    pub damage: f32,
    pub hurt: i32,
    pub side: i32,
    /// Remaining ticks until the explosion, below 0 = not lit
    pub fuse: i32,
    pub fuel: i32,
    /// Direction in which the furnace pushes
    pub push: [f64; 2],
    /// An activator rail closed the hopper.
    pub locked: bool,
    /// What a cart with a command block does
    pub order: Option<Box<Order>>,
    /// Tick from which on it may do so again
    pub ready: u64,
}

#[derive(Clone, Debug)]
pub struct Stand {
    /// Hands, feet, legs, chest, head
    pub items: [ItemStack; 6],
    pub small: bool,
    pub arms: bool,
    pub bare: bool,
    pub marker: bool,
    pub invisible: bool,
    pub poses: [[f32; 3]; 6],
    hit_at: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub glow: bool,
    pub item: ItemStack,
    /// Eighth turns of the item
    pub turn: i32,
    /// Side of the wall it hangs on
    pub face: usize,
    pub invisible: bool,
    pub fixed: bool,
}

impl Frame {
    /// Signal a comparator behind the wall reads: one more with every turn
    pub fn reading(&self) -> u8 {
        if self.item.is_empty() { 0 } else { self.turn.rem_euclid(8) as u8 + 1 }
    }
}

/// Side of the wall a painting hangs on, and what it shows
#[derive(Clone, Copy, Debug)]
pub struct Painting {
    pub variant: i32,
    pub face: usize,
}

impl Painting {
    /// Width and height in blocks
    fn blocks(&self) -> (f64, f64) {
        let size = rc_data::data().paintings.get(self.variant as usize).copied().unwrap_or((1, 1));
        (f64::from(size.0), f64::from(size.1))
    }

    /// Position is the center of the block on the wall it was placed in. Paintings with an even number
    /// of blocks extend further to the left and up from there.
    fn body(&self, pos: [f64; 3]) -> Aabb {
        let (width, height) = self.blocks();
        let shift = |size: f64| if size % 2.0 == 0.0 { 0.5 } else { 0.0 };
        let left = [[0.0; 2], [0.0; 2], [-1.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.0, -1.0]][self.face];
        let middle = [pos[0] + left[0] * shift(width), pos[1] + shift(height), pos[2] + left[1] * shift(width)];
        let flat = 1.0 / 32.0;
        let half = if self.face < 4 { [width / 2.0, height / 2.0, flat] } else { [flat, height / 2.0, width / 2.0] };
        Aabb { min: std::array::from_fn(|i| middle[i] - half[i]), max: std::array::from_fn(|i| middle[i] + half[i]) }
    }
}

#[derive(Clone, Debug)]
pub enum Prop {
    Cart(Cart),
    Boat(Boat),
    Painting(Painting),
    /// The flash itself, what it does happens on impact.
    Lightning,
    Stand(Stand),
    Frame(Frame),
    /// Color of a cushion
    Cushion(i32),
    /// Knot on a fence that holds leashes
    Knot,
    Crystal(Shard),
    Cloud(Cloud),
    Fangs {
        warmup: i32,
        owner: i32,
    },
}

impl Cart {
    pub fn new(load: Load) -> Self {
        let size = match load {
            Load::Chest => 27,
            Load::Hopper => 5,
            _ => 0,
        };
        Self {
            load,
            items: vec![ItemStack::EMPTY; size],
            loot: None,
            damage: 0.0,
            hurt: 0,
            side: 1,
            fuse: -1,
            locked: false,
            order: (load == Load::Command).then(|| Box::new(Order::new())),
            ready: 0,
            fuel: 0,
            push: [0.0; 2],
        }
    }

    /// Contents or the loot table they come from
    fn cargo(&self, tag: Compound) -> Compound {
        if let Some((table, seed)) = &self.loot {
            tag.with("LootTable", table.as_str()).with("LootTableSeed", *seed)
        } else if !self.items.is_empty() {
            tag.with("Items", items_to_nbt(&self.items))
        } else {
            tag
        }
    }

    fn restore_cargo(&mut self, tag: &Compound) {
        if let Some(table) = tag.string("LootTable") {
            self.loot = Some((table.to_owned(), tag.int("LootTableSeed").unwrap_or(0)));
        } else if let Some(items) = tag.list("Items") {
            self.items = items_from_nbt(items, self.items.len());
        }
    }

    fn name(&self) -> &'static str {
        match self.load {
            Load::None => "minecart",
            Load::Chest => "chest_minecart",
            Load::Hopper => "hopper_minecart",
            Load::Furnace => "furnace_minecart",
            Load::Tnt => "tnt_minecart",
            Load::Command => "command_block_minecart",
        }
    }
}

impl Default for Stand {
    fn default() -> Self {
        Self {
            items: Default::default(),
            small: false,
            arms: false,
            bare: false,
            marker: false,
            invisible: false,
            poses: POSE,
            hit_at: None,
        }
    }
}

/// Index of a metadata field, provided it has the expected form.
pub fn field(name: &str, form: i32) -> Option<u8> {
    rc_data::data().field(name).filter(|(_, f)| *f == form).map(|(index, _)| index)
}

/// An end crystal
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shard {
    /// Target of its beam
    pub beam: Option<BlockPos>,
    /// Nothing can destroy it.
    pub hard: bool,
    /// Without the plate underneath
    pub bare: bool,
}

impl Prop {
    /// Damage and cargo of a vehicle
    pub fn hull(&self) -> Option<&Cart> {
        match self {
            Self::Cart(cart) => Some(cart),
            Self::Boat(boat) => Some(&boat.hull),
            _ => None,
        }
    }

    pub fn hull_mut(&mut self) -> Option<&mut Cart> {
        match self {
            Self::Cart(cart) => Some(cart),
            Self::Boat(boat) => Some(&mut boat.hull),
            _ => None,
        }
    }

    /// Does it stay where it is, even if something pushes?
    pub fn fixed(&self) -> bool {
        matches!(
            self,
            Self::Painting(_) | Self::Lightning | Self::Frame(_) | Self::Knot | Self::Cloud(_) | Self::Fangs { .. }
        )
    }

    pub fn rope(&self) -> Option<&Rope> {
        if let Self::Boat(boat) = self { Some(&boat.rope) } else { None }
    }

    pub fn rope_mut(&mut self) -> Option<&mut Rope> {
        if let Self::Boat(boat) = self { Some(&mut boat.rope) } else { None }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Cart(cart) => cart.name(),
            Self::Boat(boat) => boat.name(),
            Self::Painting(_) => "painting",
            Self::Lightning => "lightning_bolt",
            Self::Stand(_) => "armor_stand",
            Self::Frame(frame) if frame.glow => "glow_item_frame",
            Self::Frame(_) => "item_frame",
            Self::Cushion(_) => "cushion",
            Self::Knot => "leash_knot",
            Self::Crystal(_) => "end_crystal",
            Self::Cloud(_) => "area_effect_cloud",
            Self::Fangs { .. } => "evoker_fangs",
        }
    }

    pub fn by_name(name: &str) -> Option<Self> {
        let cart = |load| Some(Self::Cart(Cart::new(load)));
        match rc_data::short(name) {
            "minecart" => cart(Load::None),
            "chest_minecart" => cart(Load::Chest),
            "hopper_minecart" => cart(Load::Hopper),
            "furnace_minecart" => cart(Load::Furnace),
            "tnt_minecart" => cart(Load::Tnt),
            "command_block_minecart" => cart(Load::Command),
            "armor_stand" => Some(Self::Stand(Stand::default())),
            name @ ("item_frame" | "glow_item_frame") => Some(Self::Frame(Frame {
                glow: name.starts_with("glow"),
                item: ItemStack::EMPTY,
                turn: 0,
                face: 3,
                invisible: false,
                fixed: false,
            })),
            "cushion" => Some(Self::Cushion(0)),
            "end_crystal" => Some(Self::Crystal(Shard::default())),
            "area_effect_cloud" => Some(Self::Cloud(Cloud::default())),
            "painting" => Some(Self::Painting(Painting { variant: 0, face: 3 })),
            "lightning_bolt" => Some(Self::Lightning),
            name => Boat::by_name(name).map(Self::Boat),
        }
    }

    pub fn size(&self) -> (f64, f64) {
        match self {
            Self::Cart(_) => (0.98, 0.7),
            Self::Boat(_) => crate::boats::SIZE,
            Self::Painting(painting) => painting.blocks(),
            Self::Lightning => (0.0, 0.0),
            Self::Stand(stand) if stand.marker => (0.0, 0.0),
            Self::Stand(stand) if stand.small => (0.25, 0.9875),
            Self::Stand(_) => (0.5, 1.975),
            Self::Frame(_) => (0.75, 0.75),
            Self::Cushion(_) => (1.0, 0.25),
            Self::Knot => (0.375, 0.5),
            Self::Crystal(_) => (2.0, 2.0),
            Self::Cloud(cloud) => (f64::from(cloud.radius) * 2.0, 0.5),
            Self::Fangs { .. } => (0.5, 0.8),
        }
    }

    /// Frames are flat and their position is their center.
    pub fn body(&self, pos: [f64; 3]) -> Aabb {
        let (width, height) = self.size();
        match self {
            Self::Frame(frame) => {
                let mut half = [width / 2.0; 3];
                half[[1, 1, 2, 2, 0, 0][frame.face]] = 1.0 / 32.0;
                Aabb { min: std::array::from_fn(|i| pos[i] - half[i]), max: std::array::from_fn(|i| pos[i] + half[i]) }
            }
            Self::Painting(painting) => painting.body(pos),
            _ => Aabb::standing(pos, width, height),
        }
    }

    /// Number in the packet that lets the entity appear
    pub fn spawn_data(&self) -> i32 {
        match self {
            Self::Frame(frame) => frame.face as i32,
            Self::Painting(painting) => painting.face as i32,
            _ => 0,
        }
    }

    pub fn metadata(&self, id: i32) -> Buf {
        let mut meta = Meta::new(id);
        if let Some(hull) = self.hull() {
            if let Some(index) = field("VehicleEntity.DATA_ID_HURT", 1) {
                meta = meta.varint(index, hull.hurt);
            }
            if let Some(index) = field("VehicleEntity.DATA_ID_HURTDIR", 1) {
                meta = meta.varint(index, hull.side);
            }
            if let Some(index) = field("VehicleEntity.DATA_ID_DAMAGE", 3) {
                meta = meta.float(index, hull.damage);
            }
        }
        match self {
            Self::Boat(boat) => {
                for (side, moves) in ["LEFT", "RIGHT"].iter().zip(boat.oars) {
                    if let Some(index) = field(&format!("AbstractBoat.DATA_ID_PADDLE_{side}"), 8) {
                        meta = meta.boolean(index, moves);
                    }
                }
                if let Some(index) = field("AbstractBoat.DATA_ID_BUBBLE_TIME", 1) {
                    meta = meta.varint(index, boat.bubbles);
                }
            }
            Self::Painting(painting) => {
                if let Some(index) = field("HangingEntity.DATA_DIRECTION", 12) {
                    meta = meta.raw(index, 12, painting.face as i32);
                }
                if let Some(index) = field("Painting.DATA_PAINTING_VARIANT_ID", 34) {
                    meta = meta.raw(index, 34, painting.variant + 1);
                }
            }
            Self::Cart(cart) => {
                if let Some(index) = field("MinecartFurnace.DATA_ID_FUEL", 8)
                    && cart.load == Load::Furnace
                {
                    meta = meta.boolean(index, cart.fuel > 0);
                }
                if let Some(order) = &cart.order
                    && let Some(command) = field("MinecartCommandBlock.DATA_ID_COMMAND_NAME", 4)
                    && let Some(output) = field("MinecartCommandBlock.DATA_ID_LAST_OUTPUT", 5)
                {
                    let empty = Nbt::from("");
                    meta = meta.string(command, &order.command);
                    meta = meta.text(output, order.output.as_ref().unwrap_or(&empty));
                }
            }
            Self::Stand(stand) => {
                meta = meta.byte(0, u8::from(stand.invisible) << 5);
                if let Some(index) = field("ArmorStand.DATA_CLIENT_FLAGS", 0) {
                    let flags = u8::from(stand.small)
                        | u8::from(stand.arms) << 2
                        | u8::from(stand.bare) << 3
                        | u8::from(stand.marker) << 4;
                    meta = meta.byte(index, flags);
                }
                if let Some(first) = field("ArmorStand.DATA_HEAD_POSE", 9) {
                    for (index, pose) in (first..).zip(stand.poses) {
                        meta = meta.angles(index, pose);
                    }
                }
            }
            Self::Frame(frame) => {
                meta = meta.byte(0, u8::from(frame.invisible) << 5);
                if let Some(index) = field("HangingEntity.DATA_DIRECTION", 12) {
                    meta = meta.raw(index, 12, frame.face as i32);
                }
                if let Some(index) = field("ItemFrame.DATA_ITEM", 7) {
                    meta = meta.item(index, &frame.item);
                }
                if let Some(index) = field("ItemFrame.DATA_ROTATION", 1) {
                    meta = meta.varint(index, frame.turn);
                }
            }
            Self::Cushion(color) => {
                if let Some(index) = field("Cushion.DATA_COLOR", 43) {
                    meta = meta.raw(index, 43, *color);
                }
            }
            Self::Crystal(shard) => {
                if let Some(index) = field("EndCrystal.DATA_BEAM_TARGET", 11) {
                    meta = meta.optional_position(index, shard.beam);
                }
                if let Some(index) = field("EndCrystal.DATA_SHOW_BOTTOM", 8) {
                    meta = meta.boolean(index, !shard.bare);
                }
            }
            Self::Cloud(cloud) => {
                if let Some(index) = field("AreaEffectCloud.DATA_RADIUS", 3) {
                    meta = meta.float(index, cloud.radius);
                }
                if let Some(index) = field("AreaEffectCloud.DATA_WAITING", 8) {
                    meta = meta.boolean(index, cloud.waits);
                }
                if let Some(index) = field("AreaEffectCloud.DATA_PARTICLE", 16) {
                    meta = match &cloud.flask {
                        Some(flask) => meta.vapor(index, crate::missiles::blend(&flask.potion().unwrap_or_default())),
                        None => meta.breath(index),
                    };
                }
            }
            Self::Knot | Self::Fangs { .. } | Self::Lightning => {}
        }
        meta.finish()
    }

    /// Packets besides the appearance: what a stand wears, the leash of a boat.
    pub fn extras(&self, id: i32) -> Option<Buf> {
        if let Some(holder) = self.rope().and_then(|rope| rope.holder) {
            return Some(packets::link(id, holder));
        }
        let Self::Stand(stand) = self else { return None };
        let worn: Vec<_> = (0u8..).zip(&stand.items).filter(|(_, item)| !item.is_empty()).collect();
        (!worn.is_empty()).then(|| packets::equipment(id, &worn))
    }

    /// `None` for what does not outlive unloading.
    pub fn store(&self, tag: Compound, pos: [f64; 3]) -> Option<Compound> {
        let tag = tag.with("id", format!("minecraft:{}", self.name()));
        let own = block_at(pos);
        let hangs = |tag: Compound| tag.with("block_pos", Nbt::IntArray(vec![own.x, own.y, own.z]));
        Some(match self {
            Self::Knot | Self::Fangs { .. } | Self::Lightning => return None,
            Self::Cloud(cloud) => cloud.store(tag)?,
            Self::Boat(boat) => {
                let mut tag = boat.hull.cargo(tag);
                boat.rope.store(&mut tag);
                tag
            }
            Self::Painting(painting) => {
                let name = rc_data::data().registry_name("minecraft:painting_variant", painting.variant)?;
                hangs(tag).with("facing", FACING[painting.face]).with("variant", name)
            }
            Self::Cart(cart) => {
                let tag = cart.cargo(tag);
                match cart.load {
                    Load::Tnt => tag.with("fuse", cart.fuse),
                    Load::Hopper => tag.with("Enabled", !cart.locked),
                    Load::Command => {
                        let entries = cart.order.as_ref().map(|order| order.to_nbt().0).unwrap_or_default();
                        entries.into_iter().fold(tag, |tag, (key, value)| tag.with(&key, value))
                    }
                    Load::Furnace => {
                        tag.with("Fuel", cart.fuel as i16).with("PushX", cart.push[0]).with("PushZ", cart.push[1])
                    }
                    _ => tag,
                }
            }
            Self::Stand(stand) => {
                let mut worn = Compound::new();
                for (slot, item) in SLOTS.iter().zip(&stand.items).filter(|(_, item)| !item.is_empty()) {
                    worn.put(slot, item.to_nbt());
                }
                let mut pose = Compound::new();
                for (limb, angles) in LIMBS.iter().zip(stand.poses) {
                    pose.put(limb, angles.into_iter().map(Nbt::Float).collect::<Vec<_>>());
                }
                tag.with("equipment", worn)
                    .with("Pose", pose)
                    .with("Small", stand.small)
                    .with("ShowArms", stand.arms)
                    .with("NoBasePlate", stand.bare)
                    .with("Marker", stand.marker)
                    .with("Invisible", stand.invisible)
            }
            Self::Frame(frame) => {
                let mut tag = hangs(tag)
                    .with("Facing", frame.face as i8)
                    .with("ItemRotation", frame.turn as i8)
                    .with("Invisible", frame.invisible)
                    .with("Fixed", frame.fixed);
                if !frame.item.is_empty() {
                    tag.put("Item", frame.item.to_nbt());
                }
                tag
            }
            Self::Cushion(color) => hangs(tag).with("color", COLORS[*color as usize & 15]),
            Self::Crystal(shard) => {
                let mut tag = tag.with("ShowBottom", !shard.bare).with("Invulnerable", shard.hard);
                if let Some(at) = shard.beam {
                    tag.put("beam_target", Nbt::IntArray(vec![at.x, at.y, at.z]));
                }
                tag
            }
        })
    }

    pub fn restore(tag: &Compound) -> Option<Self> {
        let mut prop = Self::by_name(tag.string("id")?)?;
        let on = |key: &str| tag.int(key).unwrap_or(0) != 0;
        match &mut prop {
            Self::Lightning => return None,
            Self::Crystal(shard) => {
                (shard.bare, shard.hard) = (tag.int("ShowBottom") == Some(0), on("Invulnerable"));
                if let Some(Nbt::IntArray(at)) = tag.get("beam_target")
                    && let [x, y, z] = at[..]
                {
                    shard.beam = Some(BlockPos::new(x, y, z));
                }
            }
            Self::Boat(boat) => {
                boat.hull.restore_cargo(tag);
                boat.rope = Rope::restore(tag);
            }
            Self::Cloud(cloud) => *cloud = Cloud::restore(tag)?,
            Self::Painting(painting) => {
                let name = tag.string("variant").or_else(|| tag.string("Motive")).unwrap_or_default();
                let name = format!("minecraft:{}", rc_data::short(name));
                painting.variant = rc_data::data().registry_id("minecraft:painting_variant", &name)?;
                let facing = tag.int("facing").unwrap_or(0) as i8;
                painting.face = FACING.iter().position(|known| *known == facing).unwrap_or(3);
            }
            Self::Cart(cart) => {
                cart.restore_cargo(tag);
                cart.fuse = tag.int("fuse").unwrap_or(-1) as i32;
                cart.locked = tag.int("Enabled") == Some(0);
                if let Some(order) = &mut cart.order {
                    **order = Order::from_nbt(tag);
                }
                cart.fuel = tag.int("Fuel").unwrap_or(0) as i32;
                cart.push = ["PushX", "PushZ"].map(|key| tag.double(key).unwrap_or(0.0));
            }
            Self::Stand(stand) => {
                if let Some(worn) = tag.compound("equipment") {
                    stand.items = SLOTS.map(|slot| worn.compound(slot).map_or(ItemStack::EMPTY, ItemStack::from_nbt));
                }
                if let Some(pose) = tag.compound("Pose") {
                    for (limb, angles) in LIMBS.iter().zip(&mut stand.poses) {
                        let list = pose.list(limb).unwrap_or_default().iter().filter_map(Nbt::as_f64);
                        let list: Vec<f32> = list.map(|v| v as f32).collect();
                        *angles = list.try_into().unwrap_or(*angles);
                    }
                }
                stand.small = on("Small");
                stand.arms = on("ShowArms");
                stand.bare = on("NoBasePlate");
                stand.marker = on("Marker");
                stand.invisible = on("Invisible");
            }
            Self::Frame(frame) => {
                frame.face = tag.int("Facing").unwrap_or(3).clamp(0, 5) as usize;
                frame.turn = tag.int("ItemRotation").unwrap_or(0) as i32 & 7;
                frame.item = tag.compound("Item").map_or(ItemStack::EMPTY, ItemStack::from_nbt);
                frame.invisible = on("Invisible");
                frame.fixed = on("Fixed");
            }
            Self::Cushion(color) => *color = tag.string("color").and_then(color_of).unwrap_or(0),
            _ => {}
        }
        Some(prop)
    }
}

/// Numbers of the horizontal faces in files, others never occur.
const FACING: [i8; 6] = [-1, -1, 2, 0, 1, 3];

/// Center of a frame on this side of the block it hangs in.
pub fn hang_at(block: BlockPos, face: usize) -> [f64; 3] {
    let away = step(BlockPos::new(0, 0, 0), face);
    let away = [away.x, away.y, away.z].map(|v| f64::from(v) * -0.46875);
    let corner = [block.x, block.y, block.z].map(f64::from);
    std::array::from_fn(|i| corner[i] + 0.5 + away[i])
}

/// Where something that comes off a wall starts to fall: far enough in front not to get stuck in it.
fn off_wall(pos: [f64; 3], face: usize) -> [f64; 3] {
    let away = step(BlockPos::new(0, 0, 0), face);
    // Under a ceiling the whole height of an item has to fit.
    let away = [f64::from(away.x) * 0.16, f64::from(away.y.min(0)) * 0.26, f64::from(away.z) * 0.16];
    std::array::from_fn(|i| pos[i] + away[i])
}

/// View direction of something hanging on this face.
pub fn hang_yaw(face: usize) -> f32 {
    [0.0, 0.0, 180.0, 0.0, 90.0, 270.0][face]
}

impl Server {
    pub fn spawn_prop(&mut self, prop: Prop, pos: [f64; 3], yaw: f32) -> Option<usize> {
        self.spawn_turned(Kind::Prop(Box::new(prop)), pos, [0.0; 3], yaw)
    }

    /// `false` if it disappears.
    pub fn tick_prop(&mut self, index: usize, entity: &mut Entity) -> bool {
        if entity.pos[1] < f64::from(self.world.dim.min_y() - 64) {
            return false;
        }
        let Kind::Prop(prop) = &mut entity.kind else { return false };
        match &mut **prop {
            Prop::Cart(_) => self.tick_cart(index, entity),
            Prop::Boat(_) => self.tick_boat(index, entity),
            Prop::Lightning => entity.age < 10,
            Prop::Painting(painting) => {
                let painting = *painting;
                entity.set_resting(true);
                let holds = self.holds(&painting, entity.pos);
                if !holds {
                    self.drop_prop(entity, true);
                }
                holds
            }
            Prop::Stand(stand) => {
                if !stand.marker {
                    let before = entity.pos;
                    self.drift(entity, 0.08);
                    let slip = if entity.ground { 0.546 } else { 0.91 };
                    entity.velocity = [entity.velocity[0] * slip, entity.velocity[1] * 0.98, entity.velocity[2] * slip];
                    let still = (0..3).all(|i| (entity.pos[i] - before[i]).abs() < 1e-4);
                    entity.set_resting(entity.ground && still);
                    self.rehome(index, entity);
                }
                true
            }
            Prop::Frame(frame) => {
                let wall = step(block_at(entity.pos), frame.face ^ 1);
                let holds = frame.fixed || !self.data.collision(self.world.block(wall)).is_empty();
                if holds {
                    self.world.show_frame(block_at(entity.pos), frame.face, Some(frame.reading()));
                }
                let map = frame.item.map().is_some();
                if holds && map && entity.age.is_multiple_of(10) {
                    let item = frame.item.clone();
                    self.exhibit(entity.cell, &item, block_at(entity.pos), frame.face, entity.id);
                }
                entity.set_resting(!map);
                if !holds {
                    self.drop_prop(entity, true);
                }
                holds
            }
            Prop::Cushion(_) => {
                self.carry(entity);
                let ground = block_at([entity.pos[0], entity.pos[1] - 0.06, entity.pos[2]]);
                let holds = !self.data.collision(self.world.block(ground)).is_empty();
                entity.set_resting(entity.riders.is_empty());
                if !holds {
                    self.drop_prop(entity, true);
                }
                holds
            }
            Prop::Knot => {
                entity.set_resting(true);
                let name = self.data.block(self.world.block(block_at(entity.pos))).short_name();
                entity.age < 20 || name.ends_with("_fence") && self.leashed_to(entity.id).next().is_some()
            }
            Prop::Crystal(_) => {
                entity.set_resting(false);
                let pos = block_at(entity.pos);
                if self.world.dim == Dim::End && self.data.is_air(self.world.block(pos)) {
                    self.world.place(pos, self.data.parse_state("fire").unwrap_or(0));
                }
                true
            }
            Prop::Cloud(_) => self.smolder(entity),
            Prop::Fangs { warmup, owner } => {
                let owner = *owner;
                *warmup -= 1;
                if *warmup == 0 {
                    self.tracker.emit(entity.cell, &packets::entity_event(entity.id, 4));
                    self.sound("entity.evoker_fangs.attack", 5, entity.pos, 1.0, 1.0);
                }
                let at = *warmup;
                if at == -FANGS.0 {
                    self.snap(entity.pos, owner);
                }
                at > -FANGS.1
            }
        }
    }

    /// The fangs close around everyone who stands in them.
    fn snap(&mut self, pos: [f64; 3], owner: i32) {
        let area = Aabb::standing(pos, 0.9, 0.8);
        let foe = self.foe(owner).unwrap_or(Foe { id: owner, pos, name: "evoker" });
        for index in self.mobs_near(area) {
            let raider = matches!(self.entities.get(index).map(|e| &e.kind),
                Some(Kind::Mob(mob)) if mob.species.illager());
            if !raider {
                self.hurt_mob(index, "indirect_magic", 6.0, Some(owner));
            }
        }
        for pid in self.players_near(area) {
            self.hurt_by(pid, "indirect_magic", 6.0, None, Some(foe));
        }
    }

    /// Item a prop turns back into, plus everything it contains.
    fn drop_prop(&mut self, entity: &mut Entity, whole: bool) {
        self.unload(entity);
        let pos = entity.pos;
        let mut spot = [pos[0], pos[1] + 0.2, pos[2]];
        let mut out = Vec::new();
        let Kind::Prop(prop) = &mut entity.kind else { return };
        let mut name = prop.name().to_owned();
        if name == "command_block_minecart" {
            // Commands do not end up in anyone's pocket.
            name = "minecart".to_owned();
        }
        match &mut **prop {
            Prop::Cart(_) | Prop::Boat(_) => {
                self.unpack(entity);
                if let Some(mut rope) = entity.rope().copied() {
                    self.unleash(entity, &mut rope, true);
                }
                let Kind::Prop(prop) = &mut entity.kind else { return };
                if let Some(hull) = prop.hull_mut() {
                    out.append(&mut hull.items);
                }
            }
            Prop::Painting(painting) => spot = off_wall(pos, painting.face),
            Prop::Stand(stand) => out.extend(stand.items.iter_mut().map(std::mem::take)),
            Prop::Frame(frame) => {
                self.unhang(&frame.item, block_at(pos));
                out.push(std::mem::take(&mut frame.item));
                spot = off_wall(pos, frame.face);
                self.world.show_frame(block_at(pos), frame.face, Some(0));
            }
            Prop::Cushion(color) => name = format!("{}_cushion", COLORS[*color as usize & 15]),
            Prop::Knot => name = String::new(),
            Prop::Crystal(_) | Prop::Fangs { .. } | Prop::Cloud(_) | Prop::Lightning => return,
        }
        if whole && let Some(id) = self.data.item_id(&name) {
            out.push(ItemStack::new(id, 1));
        }
        for item in out {
            self.scatter(spot, item);
        }
        match name.as_str() {
            "armor_stand" => self.sound("entity.armor_stand.break", sound::BLOCKS, pos, 1.0, 1.0),
            "painting" => self.sound("entity.painting.break", sound::BLOCKS, pos, 1.0, 1.0),
            "item_frame" => self.sound("entity.item_frame.break", sound::BLOCKS, pos, 1.0, 1.0),
            "glow_item_frame" => self.sound("entity.glow_item_frame.break", sound::BLOCKS, pos, 1.0, 1.0),
            name if name.ends_with("cushion") => self.sound("entity.cushion.break", sound::BLOCKS, pos, 1.0, 1.0),
            _ => {}
        }
    }

    /// Does a painting still hang on a complete wall with nothing in front of it?
    fn holds(&self, painting: &Painting, pos: [f64; 3]) -> bool {
        let body = painting.body(pos);
        let wall = step(BlockPos::new(0, 0, 0), painting.face ^ 1);
        let wall = body.shifted([wall.x, wall.y, wall.z].map(|v| f64::from(v) * 0.5));
        !self.world.collides(body.grown([-1e-6; 3]))
            && wall.grown([-1e-6; 3]).blocks().all(|pos| !self.data.collision(self.world.block(pos)).is_empty())
    }

    /// Hangs up a painting. The largest that fits is chosen, unless the item already is a certain one.
    fn hang_painting(&mut self, pos: [f64; 3], face: usize, wanted: Option<i32>) -> Option<Painting> {
        let free = |painting: &Painting| {
            let body = painting.body(pos);
            let taken = self.props_near(body).any(|i| {
                let kind = self.entities.get(i).map(|e| &e.kind);
                matches!(kind, Some(Kind::Prop(prop)) if match &**prop {
                    Prop::Painting(_) => true,
                    Prop::Frame(frame) => frame.face == face,
                    _ => false,
                })
            });
            !taken && self.holds(painting, pos)
        };
        if let Some(variant) = wanted {
            return Some(Painting { variant, face }).filter(free);
        }
        let choices = self.data.tag("minecraft:painting_variant", "minecraft:placeable");
        let mut fitting: Vec<Painting> =
            choices.iter().map(|variant| Painting { variant: *variant, face }).filter(free).collect();
        let area = |painting: &Painting| painting.blocks().0 * painting.blocks().1;
        let most = fitting.iter().map(area).fold(0.0, f64::max);
        fitting.retain(|painting| area(painting) == most);
        (!fitting.is_empty()).then(|| fitting[self.rng.below(fitting.len() as u32) as usize])
    }

    /// Fills a minecart from a structure as soon as its content matters.
    pub fn unpack(&mut self, entity: &mut Entity) {
        let biome = self.biome_name(block_at(entity.pos));
        let Kind::Prop(prop) = &mut entity.kind else { return };
        if let Some(cart) = prop.hull_mut()
            && let Some((table, seed)) = cart.loot.take()
        {
            let seed = if seed == 0 { self.rng.next_u64() as i64 } else { seed };
            cart.items = fill_container(self.data, &table, seed, cart.items.len(), biome);
        }
    }

    /// A player or an explosion hits a prop.
    pub fn hit_prop(&mut self, index: usize, by: Option<Pid>, amount: f32, exploded: bool) {
        let Some(mut entity) = self.entities.take(index) else { return };
        let culprit = by;
        let by = by.filter(|_| !exploded);
        let creative = by.is_some_and(|pid| self.players[pid].mode == GameMode::Creative);
        let (id, pos, cell, age) = (entity.id, entity.pos, entity.cell, entity.age);
        let mut gone = false;
        let mut blast = None;
        if let Kind::Prop(prop) = &mut entity.kind {
            match &mut **prop {
                Prop::Cart(cart) => {
                    cart.hurt = 10;
                    cart.side = -cart.side;
                    cart.damage += amount * 10.0;
                    gone = creative || cart.damage > 40.0;
                    if by.is_none() && cart.load == Load::Tnt && cart.fuse < 0 {
                        cart.fuse = self.rng.below(20) as i32 + 10;
                        gone = false;
                    }
                }
                Prop::Stand(stand) if !stand.marker => {
                    gone = creative || by.is_none() || stand.hit_at.is_some_and(|at| age <= at + 5);
                    if !gone {
                        stand.hit_at = Some(age);
                        self.tracker.emit(cell, &packets::entity_event(id, 32));
                        self.sound("entity.armor_stand.hit", sound::BLOCKS, pos, 0.3, 1.0);
                    }
                }
                Prop::Frame(frame) if !frame.fixed || creative => {
                    if by.is_some() && !frame.item.is_empty() {
                        let item = std::mem::take(&mut frame.item);
                        self.unhang(&item, block_at(pos));
                        self.world.show_frame(block_at(pos), frame.face, Some(0));
                        let glow = if frame.glow { "glow_" } else { "" };
                        if !creative {
                            self.scatter(off_wall(pos, frame.face), item);
                        }
                        self.sound(&format!("entity.{glow}item_frame.remove_item"), sound::BLOCKS, pos, 1.0, 1.0);
                    } else {
                        gone = true;
                    }
                }
                Prop::Boat(boat) => {
                    boat.hull.hurt = 10;
                    boat.hull.side = -boat.hull.side;
                    boat.hull.damage += amount * 10.0;
                    gone = creative || boat.hull.damage > 40.0;
                }
                Prop::Cushion(_) | Prop::Knot | Prop::Painting(_) => gone = true,
                Prop::Crystal(shard) if !shard.hard => {
                    gone = true;
                    blast = Some(pos);
                }
                _ => {}
            }
        }
        let (meta, uuid) = (entity.metadata(), entity.uuid);
        if gone {
            self.drop_prop(&mut entity, !creative);
        }
        self.entities.put(index, entity);
        self.world.touch(cell);
        if gone {
            self.remove_entity(index);
        } else {
            self.tracker.emit(cell, &meta);
        }
        if let Some(pos) = blast {
            // A chain of crystals does not go off one after the other.
            if !exploded {
                let owner = by.map(|pid| self.players[pid].name().to_owned());
                self.blast(pos, 6.0, owner.map_or(Blame::Nobody, Blame::Player), true, false);
            }
            self.crystal_broken(id, uuid, pos, culprit);
        }
    }

    /// Ties a boat to the player or unties it.
    fn rope_boat(&mut self, pid: Pid, index: usize, offhand: bool, cut: bool, rope: &mut Rope) {
        let Some(mut entity) = self.entities.take(index) else { return };
        if rope.holder.is_some() {
            self.unleash(&entity, rope, self.players[pid].mode != GameMode::Creative);
            if cut {
                self.wear_hand(pid, offhand, 1);
            }
        } else {
            self.tie(&entity, rope, self.players[pid].entity);
            self.consume(pid, offhand);
        }
        entity.set_resting(false);
        if let Some(own) = entity.rope_mut() {
            *own = *rope;
        }
        self.entities.put(index, entity);
    }

    /// Right-click on a prop. `height` is the clicked point above its feet.
    pub fn use_prop(&mut self, pid: Pid, index: usize, offhand: bool, height: f32) {
        let item = self.players[pid].hand(offhand).clone();
        let name = self.data.item(item.id).short_name();
        let (sneaking, creative) = (self.players[pid].sneaking, self.players[pid].mode == GameMode::Creative);
        let Some(entity) = self.entities.get_mut(index) else { return };
        let (id, pos, cell, empty) = (entity.id, entity.pos, entity.cell, entity.riders.is_empty());
        let Kind::Prop(prop) = &mut entity.kind else { return };
        if let Prop::Boat(boat) = &**prop {
            let mut rope = boat.rope;
            let me = self.players[pid].entity;
            let done = match rope.holder {
                Some(holder) => name == "shears" || holder == me && !offhand,
                None => name == "lead",
            };
            if done {
                self.rope_boat(pid, index, offhand, name == "shears", &mut rope);
                return;
            }
        }
        match &mut **prop {
            Prop::Cart(cart) => match cart.load {
                Load::None if empty && !sneaking => _ = self.mount(self.players[pid].entity, id),
                Load::Chest | Load::Hopper => self.open_entity(pid, id),
                Load::Furnace => {
                    let away = [0, 2].map(|i| pos[i] - self.players[pid].pos[i]);
                    if matches!(name, "coal" | "charcoal") && cart.fuel + 3600 <= 32_000 {
                        cart.fuel += 3600;
                    }
                    if cart.fuel > 0 {
                        cart.push = away;
                    }
                    let meta = entity.metadata();
                    self.tracker.emit(cell, &meta);
                    if matches!(name, "coal" | "charcoal") {
                        self.consume(pid, offhand);
                    }
                }
                Load::Tnt if name == "flint_and_steel" && cart.fuse < 0 => {
                    cart.fuse = 80;
                    self.tracker.emit(cell, &packets::entity_event(id, 10));
                    self.sound("entity.tnt.primed", sound::BLOCKS, pos, 1.0, 1.0);
                    self.wear_hand(pid, offhand, 1);
                }
                _ => {}
            },
            Prop::Boat(boat) => {
                let chest = boat.hull.load == Load::Chest;
                let full = boat.sunk() || entity.riders.len() >= boat.seats();
                if !sneaking && !full {
                    self.mount(self.players[pid].entity, id);
                } else if chest {
                    self.open_entity(pid, id);
                }
            }
            Prop::Cushion(_) if empty && !sneaking => {
                if self.mount(self.players[pid].entity, id) {
                    self.sound("entity.cushion.sit", sound::BLOCKS, pos, 1.0, 1.0);
                }
            }
            Prop::Frame(frame) if !frame.fixed => {
                let glow = if frame.glow { "glow_" } else { "" };
                let action = if !frame.item.is_empty() {
                    frame.turn = (frame.turn + 1) % 8;
                    "rotate_item"
                } else if !item.is_empty() {
                    frame.item = item.with_count(1);
                    "add_item"
                } else {
                    return;
                };
                let (reading, face) = (frame.reading(), frame.face);
                self.world.show_frame(block_at(pos), face, Some(reading));
                let meta = entity.metadata();
                self.tracker.emit(cell, &meta);
                self.world.touch(cell);
                self.sound(&format!("entity.{glow}item_frame.{action}"), sound::BLOCKS, pos, 1.0, 1.0);
                if action == "add_item" {
                    self.consume(pid, offhand);
                }
            }
            Prop::Knot => self.use_knot(pid, id),
            Prop::Stand(stand) if !stand.marker => {
                let slot = if item.is_empty() {
                    clicked_slot(stand, height)
                } else {
                    let place = self.data.item(item.id).equip.as_deref().unwrap_or("mainhand");
                    SLOTS.iter().position(|slot| *slot == place).unwrap_or(0)
                };
                if slot < 2 && !stand.arms || item.is_empty() && stand.items[slot].is_empty() {
                    return;
                }
                let theirs = std::mem::take(&mut stand.items[slot]);
                stand.items[slot] = if item.is_empty() { ItemStack::EMPTY } else { item.with_count(1) };
                let worn = stand.items[slot].clone();
                self.tracker.emit(cell, &packets::equipment(id, &[(slot as u8, &worn)]));
                self.world.touch(cell);
                if !(creative && theirs.is_empty()) {
                    self.players[pid].hand_mut(offhand).split(1);
                }
                self.hand_over(pid, offhand, theirs);
                self.sound("item.armor.equip_generic", sound::PLAYERS, pos, 1.0, 1.0);
            }
            _ => {}
        }
    }

    /// Puts something into the hand of a player, or somewhere else if it is occupied.
    pub fn hand_over(&mut self, pid: Pid, offhand: bool, mut item: ItemStack) {
        let player = &mut self.players[pid];
        if item.is_empty() {
            return;
        }
        if player.hand(offhand).is_empty() {
            *player.hand_mut(offhand) = item;
        } else if !player.collect(&mut item) || !item.is_empty() {
            self.throw(pid, item);
        }
    }

    /// Items that become an entity instead of a block. `false` if this is none of them.
    pub fn place_prop(&mut self, pid: Pid, offhand: bool, item: &ItemStack, placing: &Placing) -> bool {
        let name = self.data.item(item.id).short_name();
        let clicked = self.world.block(placing.clicked);
        let next = step(placing.clicked, placing.face);
        let [x, y, z] = [placing.clicked.x, placing.clicked.y, placing.clicked.z].map(f64::from);
        let back = self.players[pid].yaw + 180.0;
        let (prop, pos, yaw, sound) = match name {
            _ if name.ends_with("minecart") => {
                let Some(shape) = rails::shape(self.data, clicked) else { return true };
                let rise = if shape.is_slope() { 0.5 } else { 0.0 };
                (Prop::by_name(name), [x + 0.5, y + 0.0625 + rise, z + 0.5], 0.0, None)
            }
            "armor_stand" => {
                if placing.face == 0 {
                    return true;
                }
                let open = self.data.has(clicked, rc_data::state_flags::REPLACEABLE);
                let block = if open { placing.clicked } else { next };
                let at = [f64::from(block.x) + 0.5, f64::from(block.y), f64::from(block.z) + 0.5];
                let body = Aabb::standing(at, 0.5, 1.975);
                if self.world.collides(body) || !self.mobs_near(body).is_empty() {
                    return true;
                }
                let yaw = ((back + 22.5) / 45.0).floor() * 45.0;
                (Prop::by_name(name), at, yaw, Some("entity.armor_stand.place"))
            }
            "item_frame" | "glow_item_frame" => {
                let at = hang_at(next, placing.face);
                let mut prop = Prop::by_name(name);
                if let Some(Prop::Frame(frame)) = &mut prop {
                    frame.face = placing.face;
                    let body = Prop::Frame(frame.clone()).body(at);
                    if self.data.collision(clicked).is_empty() || self.prop_at(body) {
                        return true;
                    }
                }
                let sound =
                    if name == "item_frame" { "entity.item_frame.place" } else { "entity.glow_item_frame.place" };
                (prop, at, hang_yaw(placing.face), Some(sound))
            }
            "painting" => {
                if placing.face < 2 {
                    return true;
                }
                let at = hang_at(next, placing.face);
                let Some(painting) = self.hang_painting(at, placing.face, item.painting()) else { return true };
                (Some(Prop::Painting(painting)), at, hang_yaw(placing.face), Some("entity.painting.place"))
            }
            _ if name.ends_with("_cushion") => {
                let color = color_of(name.trim_end_matches("_cushion")).unwrap_or(0);
                if placing.face != 1 {
                    return true;
                }
                let at = [x + 0.5, y + f64::from(placing.cursor[1]), z + 0.5];
                let body = Aabb::standing(at, 0.98, 0.25);
                if self.world.collides(body.shifted([0.0, 0.01, 0.0])) || self.prop_at(body) {
                    return true;
                }
                let yaw = (back / 90.0).round() * 90.0;
                (Some(Prop::Cushion(color)), at, yaw, Some("entity.cushion.place"))
            }
            "end_crystal" => {
                let base = self.data.block(clicked).short_name();
                let above = placing.clicked.offset(0, 1, 0);
                let at = [x + 0.5, y + 1.0, z + 0.5];
                let taken = Aabb::standing(at, 1.0, 2.0);
                if !matches!(base, "obsidian" | "bedrock")
                    || !self.data.is_air(self.world.block(above))
                    || self.prop_at(taken)
                    || !self.mobs_near(taken).is_empty()
                {
                    return true;
                }
                (Some(Prop::Crystal(Shard { bare: true, ..Shard::default() })), at, 0.0, None)
            }
            _ => return false,
        };
        let Some(prop) = prop.filter(|_| self.may_edit(pid, placing.clicked)) else { return true };
        if self.spawn_prop(prop, pos, yaw).is_some() {
            if let Some(sound) = sound {
                self.sound(sound, sound::BLOCKS, pos, 0.75, 0.8);
            }
            self.consume(pid, offhand);
            if name == "end_crystal" {
                self.call_dragon();
            }
        }
        true
    }

    /// Is another prop in the way here?
    fn prop_at(&self, body: Aabb) -> bool {
        self.props_near(body).next().is_some()
    }

    pub fn props_near(&self, area: Aabb) -> impl Iterator<Item = usize> {
        let cell = rc_world::ChunkPos::at(area.min[0], area.min[2]);
        crate::view::square(cell, 1).flat_map(|cell| self.tracker.entities(cell).iter().copied()).filter(move |i| {
            self.entities.get(*i).is_some_and(|e| matches!(e.kind, Kind::Prop(_)) && e.body().touches(&area))
        })
    }

    /// Reports the position of a moving prop to everyone nearby.
    pub fn relay_prop(&mut self, entity: &mut Entity, force: bool) {
        let next = Relay::new(entity.pos, entity.yaw, entity.pitch, entity.ground);
        if next == entity.relay || !(force || (entity.age + entity.id as u32).is_multiple_of(2)) {
            return;
        }
        let packet = self.sync_packet(entity.id, entity.pos, entity.yaw, entity.pitch, entity.ground);
        self.tracker.emit(entity.cell, &packet);
        // Whoever rows would be braked by it.
        if self.rower(entity).is_none() {
            self.tracker.emit(entity.cell, &packets::motion(entity.id, entity.velocity));
        }
        entity.relay = next;
    }
}

/// What hangs on an armor stand at this height?
fn clicked_slot(stand: &Stand, height: f32) -> usize {
    let (y, small) = (if stand.small { height * 2.0 } else { height }, stand.small);
    let worn = |slot: usize| !stand.items[slot].is_empty();
    let within = |low: f32, size: f32| (low..low + size).contains(&y);
    match () {
        () if within(0.1, if small { 0.8 } else { 0.45 }) && worn(2) => 2,
        () if within(if small { 1.2 } else { 0.9 }, if small { 1.0 } else { 0.7 }) && worn(4) => 4,
        () if within(0.4, if small { 1.0 } else { 0.8 }) && worn(3) => 3,
        () if y >= 1.6 && worn(5) => 5,
        () if !worn(0) && worn(1) => 1,
        () => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> bool {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/26.3.rcdata");
        path.exists() && rc_data::init(&path).is_ok()
    }

    #[test]
    fn props_survive_storage() {
        if !known() {
            return;
        }
        let item = |name: &str| ItemStack::new(rc_data::data().item_id(name).unwrap(), 1);
        let copy = |prop: &Prop| Prop::restore(&prop.store(Compound::new(), [0.5, 64.0, 0.5]).unwrap()).unwrap();

        let mut cart = Cart::new(Load::Chest);
        cart.items[4] = item("diamond");
        let Prop::Cart(back) = copy(&Prop::Cart(cart)) else { panic!("not a cart") };
        assert_eq!((back.items.len(), back.items[4].count, back.loot), (27, 1, None));

        // Untouched chests from mines keep their secret.
        let mut cart = Cart::new(Load::Chest);
        cart.loot = Some(("minecraft:chests/abandoned_mineshaft".into(), 77));
        let Prop::Cart(back) = copy(&Prop::Cart(cart)) else { panic!("not a cart") };
        assert_eq!(back.loot, Some(("minecraft:chests/abandoned_mineshaft".into(), 77)));

        let mut stand = Stand { small: true, arms: true, ..Stand::default() };
        stand.items[5] = item("iron_helmet");
        stand.poses[0] = [1.0, 2.0, 3.0];
        let Prop::Stand(back) = copy(&Prop::Stand(stand)) else { panic!("not a stand") };
        assert!(back.small && back.arms && !back.items[5].is_empty() && back.poses[0] == [1.0, 2.0, 3.0]);

        let Some(Prop::Frame(mut frame)) = Prop::by_name("glow_item_frame") else { panic!("not a frame") };
        (frame.item, frame.turn, frame.face) = (item("clock"), 5, 4);
        let Prop::Frame(back) = copy(&Prop::Frame(frame)) else { panic!("not a frame") };
        assert_eq!((back.glow, back.turn, back.face, back.item.count), (true, 5, 4, 1));
        assert!(matches!(copy(&Prop::Cushion(11)), Prop::Cushion(11)));

        let mut boat = Boat::by_name("cherry_chest_boat").unwrap();
        boat.hull.items[26] = item("emerald");
        let Prop::Boat(back) = copy(&Prop::Boat(boat)) else { panic!("not a boat") };
        assert_eq!((back.name(), back.hull.items[26].count), ("cherry_chest_boat", 1));
        for face in 2..6 {
            let Prop::Painting(back) = copy(&Prop::Painting(Painting { variant: 7, face })) else {
                panic!("not a painting")
            };
            assert_eq!((back.variant, back.face), (7, face));
        }
    }

    #[test]
    fn frames_hang_flat_on_their_wall() {
        let frame = Prop::by_name("item_frame").unwrap();
        let body = frame.body(hang_at(BlockPos::new(0, 0, 0), 3));
        assert!(body.min[2].abs() < 1e-9 && (body.max[2] - 0.0625).abs() < 1e-9, "{body:?}");
        assert_eq!((body.min[0], body.max[0]), (0.125, 0.875));
    }

    #[test]
    fn paintings_cover_whole_blocks() {
        if !known() {
            return;
        }
        let sizes = &rc_data::data().paintings;
        for (variant, (width, height)) in (0..).zip(sizes) {
            for face in 2..6 {
                let painting = Painting { variant, face };
                let body = painting.body(hang_at(BlockPos::new(10, 20, 30), face)).grown([-1e-6; 3]);
                assert_eq!(body.blocks().count(), usize::from(*width) * usize::from(*height));
            }
        }
    }

    #[test]
    fn stands_give_back_what_was_clicked() {
        if !known() {
            return;
        }
        let mut stand = Stand::default();
        let helmet = ItemStack::new(rc_data::data().item_id("iron_helmet").unwrap(), 1);
        (stand.items[5], stand.items[2]) = (helmet.clone(), helmet);
        assert_eq!([0.2, 1.8, 1.0].map(|y| clicked_slot(&stand, y)), [2, 5, 0]);
    }
}
