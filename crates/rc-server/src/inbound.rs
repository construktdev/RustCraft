//! Parses incoming play packets. Runs in the network thread of the connection, the game loop only
//! receives values that have already been checked.

use std::time::Instant;

use crate::orders::Mode;
use rc_data::GameData;
use rc_data::ids::PlayIn;
use rc_protocol::buf::{DecodeError, Result};
use rc_protocol::{BlockPos, Reader};
use rc_world::ItemStack;

#[derive(Clone, Debug, Default)]
pub struct ClientSettings {
    pub view_distance: i32,
    pub skin_parts: u8,
    pub left_handed: bool,
    pub allow_listing: bool,
}

#[derive(Debug)]
pub struct Click {
    pub window: i32,
    pub state: i32,
    pub slot: i16,
    pub button: i8,
    pub mode: i32,
    /// Slots whose new content the client has predicted itself
    pub changed: Vec<i16>,
}

/// What the client does with the attack key, the drop key or an item, in the order of the numbers
/// on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    StartDigging,
    /// The same block, but from a different side
    ChangeFace,
    AbortDigging,
    FinishDigging,
    DropStack,
    DropOne,
    ReleaseItem,
    SwapHands,
    Stab,
}

impl Act {
    const ALL: [Self; 9] = [
        Self::StartDigging,
        Self::ChangeFace,
        Self::AbortDigging,
        Self::FinishDigging,
        Self::DropStack,
        Self::DropOne,
        Self::ReleaseItem,
        Self::SwapHands,
        Self::Stab,
    ];
}

#[derive(Debug)]
pub enum Inbound {
    Teleported(i32),
    Attack(i32),
    Chat(String),
    Command(String),
    Complete {
        id: i32,
        text: String,
    },
    ChunkRate(f32),
    Respawn,
    Settings(ClientSettings),
    Click(Click),
    CloseWindow,
    Interact {
        target: i32,
        offhand: bool,
        /// Height of the clicked point above the feet
        height: f32,
    },
    /// `at` is the time of arrival. Up to one tick passes before the game loop looks.
    KeepAlive {
        id: i64,
        at: Instant,
    },
    Move {
        pos: Option<[f64; 3]>,
        look: Option<[f32; 2]>,
        ground: bool,
    },
    PickBlock(BlockPos),
    Ping(i64),
    Flying(bool),
    GameMode(i32),
    Action {
        act: Act,
        pos: BlockPos,
        sequence: i32,
    },
    Sprint(bool),
    LeaveBed,
    /// Lets the mount jump, with this much force up to 100
    Leap(i32),
    /// Opens the window of the mount
    MountWindow,
    /// Opens the elytra
    Glide,
    /// Which oars of a boat move
    Paddle([bool; 2]),
    Input(u8),
    MoveVehicle {
        pos: [f64; 3],
        yaw: f32,
        pitch: f32,
        ground: bool,
    },
    SelectTrade(i32),
    /// A slot of a crafter is locked or opened.
    /// Entries of a command block. The flags are: note the answer, conditional, always active.
    Order {
        pos: BlockPos,
        command: String,
        mode: Mode,
        flags: u8,
    },
    CartOrder {
        entity: i32,
        command: String,
        track: bool,
    },
    SlotState {
        slot: i32,
        window: i32,
        open: bool,
    },
    /// Button in a window: recipe, enchantment, page
    Button {
        window: i32,
        button: i32,
    },
    Rename(String),
    Beacon {
        primary: Option<i32>,
        secondary: Option<i32>,
    },
    Book {
        slot: i32,
        pages: Vec<String>,
        title: Option<String>,
    },
    Swing,
    Hotbar(i16),
    Creative {
        slot: i16,
        item: ItemStack,
    },
    Sign {
        pos: BlockPos,
        back: bool,
        lines: [String; 4],
    },
    UseOn {
        offhand: bool,
        pos: BlockPos,
        face: u8,
        cursor: [f32; 3],
        sequence: i32,
    },
    Use {
        offhand: bool,
        sequence: i32,
        look: [f32; 2],
    },
}

impl ClientSettings {
    pub fn read(r: &mut Reader<'_>) -> Result<Self> {
        r.string(16)?;
        let view_distance = i32::from(r.i8()?);
        r.varint()?;
        r.bool()?;
        let skin_parts = r.u8()?;
        let left_handed = r.varint()? == 0;
        r.bool()?;
        let allow_listing = r.bool()?;
        r.varint()?;
        Ok(Self { view_distance, skin_parts, left_handed, allow_listing })
    }
}

/// `Ok(None)` for packets the server does not evaluate.
pub fn parse(data: &GameData, raw: &[u8]) -> Result<Option<Inbound>> {
    let mut reader = Reader::new(raw);
    let r = &mut reader;
    let id = r.varint()?;
    if id < 0 || id as usize >= data.packets.play_in_count() + 64 {
        return Err(DecodeError::Invalid("packet ID"));
    }
    let Some(kind) = data.packets.play_in(id) else { return Ok(None) };
    let face = |value: i32| u8::try_from(value).ok().filter(|f| *f < 6).ok_or(DecodeError::Invalid("block face"));
    Ok(Some(match kind {
        PlayIn::AcceptTeleportation => Inbound::Teleported(r.varint()?),
        PlayIn::Attack => Inbound::Attack(r.varint()?),
        PlayIn::ChangeGameMode => Inbound::GameMode(r.varint()?),
        PlayIn::Chat => Inbound::Chat(r.string(256)?.to_owned()),
        PlayIn::ChatCommand | PlayIn::ChatCommandSigned => Inbound::Command(r.string(32767)?.to_owned()),
        PlayIn::ChunkBatchReceived => {
            let rate = r.f32()?;
            Inbound::ChunkRate(if rate.is_nan() { 1.0 } else { rate })
        }
        PlayIn::ClientCommand => match r.varint()? {
            0 => Inbound::Respawn,
            _ => return Ok(None),
        },
        PlayIn::ClientInformation => Inbound::Settings(ClientSettings::read(r)?),
        PlayIn::CommandSuggestion => Inbound::Complete { id: r.varint()?, text: r.string(32500)?.to_owned() },
        PlayIn::ContainerClick => {
            let mut click = Click {
                window: r.varint()?,
                state: r.varint()?,
                slot: r.i16()?,
                button: r.i8()?,
                mode: r.varint()?,
                changed: Vec::new(),
            };
            // The server does not need the predicted content itself, it recalculates.
            for _ in 0..r.len(128)? {
                click.changed.push(r.i16()?);
                ItemStack::read_hashed(r)?;
            }
            Inbound::Click(click)
        }
        PlayIn::ContainerClose => Inbound::CloseWindow,
        PlayIn::Interact => {
            let (target, offhand) = (r.varint()?, r.varint()? == 1);
            Inbound::Interact { target, offhand, height: r.low_precision_vec()?[1] as f32 }
        }
        PlayIn::KeepAlive => Inbound::KeepAlive { id: r.i64()?, at: Instant::now() },
        PlayIn::MovePlayerPos | PlayIn::MovePlayerPosRot | PlayIn::MovePlayerRot | PlayIn::MovePlayerStatusOnly => {
            let pos = match kind {
                PlayIn::MovePlayerPos | PlayIn::MovePlayerPosRot => {
                    Some([r.finite_f64()?, r.finite_f64()?, r.finite_f64()?])
                }
                _ => None,
            };
            let look = match kind {
                PlayIn::MovePlayerPosRot | PlayIn::MovePlayerRot => Some([r.finite_f32()?, r.finite_f32()?]),
                _ => None,
            };
            Inbound::Move { pos, look, ground: r.u8()? & 1 != 0 }
        }
        PlayIn::PickItemFromBlock => Inbound::PickBlock(r.position()?),
        PlayIn::PingRequest => Inbound::Ping(r.i64()?),
        PlayIn::PlayerAbilities => Inbound::Flying(r.u8()? & 2 != 0),
        PlayIn::PlayerAction => {
            let act = *usize::try_from(r.varint()?)
                .ok()
                .and_then(|i| Act::ALL.get(i))
                .ok_or(DecodeError::Invalid("action"))?;
            let pos = r.position()?;
            r.u8()?;
            Inbound::Action { act, pos, sequence: r.varint()? }
        }
        PlayIn::PlayerCommand => {
            r.varint()?;
            match r.varint()? {
                0 => Inbound::LeaveBed,
                1 => Inbound::Sprint(true),
                2 => Inbound::Sprint(false),
                3 => Inbound::Leap(r.varint()?.clamp(0, 100)),
                5 => Inbound::MountWindow,
                6 => Inbound::Glide,
                _ => return Ok(None),
            }
        }
        PlayIn::PlayerInput => Inbound::Input(r.u8()?),
        PlayIn::PaddleBoat => Inbound::Paddle([r.bool()?, r.bool()?]),
        PlayIn::MoveVehicle => Inbound::MoveVehicle {
            pos: [r.finite_f64()?, r.finite_f64()?, r.finite_f64()?],
            yaw: r.finite_f32()?,
            pitch: r.finite_f32()?,
            ground: r.bool()?,
        },
        PlayIn::SelectTrade => Inbound::SelectTrade(r.varint()?),
        PlayIn::ContainerSlotStateChanged => {
            Inbound::SlotState { slot: r.varint()?, window: r.varint()?, open: r.bool()? }
        }
        PlayIn::ContainerButtonClick => Inbound::Button { window: r.varint()?, button: r.varint()? },
        PlayIn::RenameItem => Inbound::Rename(r.string(32767)?.to_owned()),
        PlayIn::SetBeacon => {
            let mut power = || if r.bool()? { r.varint().map(Some) } else { Ok(None) };
            Inbound::Beacon { primary: power()?, secondary: power()? }
        }
        PlayIn::EditBook => {
            let slot = r.varint()?;
            let count = r.len(100)?;
            let pages = (0..count).map(|_| Ok(r.string(1024)?.to_owned())).collect::<Result<_>>()?;
            let title = if r.bool()? { Some(r.string(32)?.to_owned()) } else { None };
            Inbound::Book { slot, pages, title }
        }
        PlayIn::Punch => Inbound::Swing,
        PlayIn::SetCarriedItem => Inbound::Hotbar(r.i16()?),
        PlayIn::SetCommandBlock => {
            let (pos, command) = (r.position()?, r.string(32767)?.to_owned());
            let mode = Mode::by_id(r.varint()?).ok_or(DecodeError::Invalid("Command block mode"))?;
            Inbound::Order { pos, command, mode, flags: r.u8()? }
        }
        PlayIn::SetCommandMinecart => {
            Inbound::CartOrder { entity: r.varint()?, command: r.string(32767)?.to_owned(), track: r.bool()? }
        }
        PlayIn::SetCreativeModeSlot => Inbound::Creative { slot: r.i16()?, item: ItemStack::read_delimited(r)? },
        PlayIn::SignUpdate => {
            let pos = r.position()?;
            let mut lines: [String; 4] = Default::default();
            for line in &mut lines {
                *line = r.string(384)?.to_owned();
            }
            // 0 is the back, 1 the front.
            Inbound::Sign { pos, back: r.varint()? == 0, lines }
        }
        PlayIn::UseItemOn => {
            let offhand = r.varint()? == 1;
            let pos = r.position()?;
            let face = face(r.varint()?)?;
            let cursor = [r.finite_f32()?, r.finite_f32()?, r.finite_f32()?];
            r.bool()?;
            r.bool()?;
            Inbound::UseOn { offhand, pos, face, cursor, sequence: r.varint()? }
        }
        PlayIn::UseItem => {
            Inbound::Use { offhand: r.varint()? == 1, sequence: r.varint()?, look: [r.finite_f32()?, r.finite_f32()?] }
        }
        PlayIn::CustomPayload | PlayIn::PlayerLoaded => return Ok(None),
    }))
}
