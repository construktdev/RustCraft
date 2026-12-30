//! Small client without rendering. It speaks login, configuration and the packets a server expects
//! from every player, nothing more.

pub mod rcon;

use std::io;
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use rc_data::GameData;
use rc_data::ids::{ConfigIn, LoginIn, PlayIn};
use rc_protocol::crypto::sign_forwarding;
use rc_protocol::frame::{FrameDecoder, FrameEncoder};
use rc_protocol::{BlockPos, Nbt, Reader, Uuid, Write};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_PACKET: usize = 8 * 1024 * 1024;
const PATIENCE: Duration = Duration::from_secs(30);

/// The text including its children. Translations appear as their key with arguments.
fn flatten(tag: &Nbt, out: &mut String) {
    match tag {
        Nbt::String(text) => out.push_str(text),
        Nbt::Compound(parts) => {
            for key in ["text", "translate"] {
                out.push_str(parts.string(key).unwrap_or_default());
            }
            for arg in parts.list("with").unwrap_or_default() {
                out.push(' ');
                flatten(arg, out);
            }
            parts.list("extra").unwrap_or_default().iter().for_each(|part| flatten(part, out));
        }
        _ => {}
    }
}

/// A connection. After [`Client::join`] it is in the game.
pub struct Client {
    pub data: &'static GameData,
    pub name: String,
    stream: TcpStream,
    input: BytesMut,
    output: BytesMut,
    decoder: FrameDecoder,
    encoder: FrameEncoder,
    /// The packet read last, including its ID
    pub packet: Vec<u8>,
    /// Bytes received, as they went over the wire
    pub received: u64,
    pub entity: i32,
    /// Confirmed position, `None` until the first position packet
    pub pos: Option<[f64; 3]>,
    /// Yaw and pitch the server last put it in
    pub view: (f32, f32),
    pub sequence: i32,
}

impl Client {
    async fn open(data: &'static GameData, addr: &str, name: &str, intent: i32) -> Result<Self, String> {
        let stream = TcpStream::connect(addr).await.map_err(|e| format!("{addr}: {e}"))?;
        stream.set_nodelay(true).map_err(|e| e.to_string())?;
        let mut client = Self {
            data,
            name: name.to_owned(),
            stream,
            input: BytesMut::with_capacity(64 * 1024),
            output: BytesMut::new(),
            decoder: FrameDecoder::new(MAX_PACKET),
            encoder: FrameEncoder::new(None, 1),
            packet: Vec::new(),
            received: 0,
            entity: 0,
            pos: None,
            view: (0.0, 0.0),
            sequence: 0,
        };
        let (host, port) = addr.rsplit_once(':').ok_or("Address without a port")?;
        let port: u16 = port.parse().map_err(|_| "invalid port")?;
        client
            .raw(0, |out| {
                out.varint(data.protocol);
                out.string(host);
                out.put_u16(port);
                out.varint(intent);
            })
            .await?;
        Ok(client)
    }

    /// Queries the server list entry and returns the JSON.
    pub async fn status(data: &'static GameData, addr: &str) -> Result<String, String> {
        let mut client = Self::open(data, addr, "", 1).await?;
        client.raw(0, |_| {}).await?;
        client.expect().await?;
        let mut r = Reader::new(&client.packet);
        r.varint().and_then(|_| r.string(1 << 18).map(str::to_owned)).map_err(|e| e.to_string())
    }

    /// Logs in without an account and proceeds into the game.
    pub async fn join(data: &'static GameData, addr: &str, name: &str, view: i8) -> Result<Self, String> {
        Self::enter(data, addr, name, view, None).await
    }

    /// Like [`Self::join`], but poses as a Velocity proxy. `ip` is the address it reports for the
    /// player, `secret` the shared secret.
    pub async fn join_as_proxy(
        data: &'static GameData,
        addr: &str,
        name: &str,
        ip: &str,
        secret: &str,
    ) -> Result<Self, String> {
        let mut body = Vec::new();
        body.varint(1);
        body.string(ip);
        body.uuid(Uuid(0x0123_4567_89AB_CDEF_0123_4567_89AB_CDEF));
        body.string(name);
        body.varint(0);
        let mut answer = sign_forwarding(secret.as_bytes(), &body).ok_or("empty secret")?.to_vec();
        answer.extend_from_slice(&body);
        Self::enter(data, addr, name, 4, Some(answer)).await
    }

    async fn enter(
        data: &'static GameData,
        addr: &str,
        name: &str,
        view: i8,
        forwarding: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        let mut client = Self::open(data, addr, name, 2).await?;
        let packets = &data.packets;
        client
            .raw(packets.login_id(LoginIn::Hello), |out| {
                out.string(name);
                out.uuid(Uuid::offline(name));
            })
            .await?;
        loop {
            let id = client.expect().await?;
            let mut r = Reader::new(&client.packet);
            let _ = r.varint();
            let ids = &packets.login_out;
            if id == ids.login_compression {
                let threshold = r.varint().map_err(|e| e.to_string())?;
                let threshold = usize::try_from(threshold).ok();
                client.decoder.set_threshold(threshold);
                client.encoder.set_threshold(threshold);
            } else if id == ids.login_finished {
                break;
            } else if id == ids.login_disconnect {
                return Err(format!("rejected: {}", r.string(1 << 16).unwrap_or_default()));
            } else if id == ids.custom_query {
                let query = r.varint().map_err(|e| e.to_string())?;
                let answer = forwarding.as_deref();
                client
                    .raw(packets.login_id(LoginIn::CustomQueryAnswer), |out| {
                        out.varint(query);
                        out.boolean(answer.is_some());
                        out.extend_from_slice(answer.unwrap_or_default());
                    })
                    .await?;
            } else if id == ids.hello {
                return Err("The server requires an account (online-mode=true)".into());
            } else {
                return Err(format!("unexpected packet {id} during login"));
            }
        }
        client.raw(packets.login_id(LoginIn::LoginAcknowledged), |_| {}).await?;
        client
            .raw(packets.config_id(ConfigIn::ClientInformation), |out| {
                out.string("de_de");
                out.put_i8(view);
                out.varint(0);
                out.boolean(true);
                out.put_u8(127);
                out.varint(1);
                out.boolean(false);
                out.boolean(true);
                out.varint(0);
            })
            .await?;
        loop {
            let id = client.expect().await?;
            let ids = &packets.config_out;
            if id == ids.select_known_packs {
                let body = client.body().to_vec();
                client.raw(packets.config_id(ConfigIn::SelectKnownPacks), |out| out.extend_from_slice(&body)).await?;
            } else if id == ids.finish_configuration {
                client.raw(packets.config_id(ConfigIn::FinishConfiguration), |_| {}).await?;
                return Ok(client);
            } else if id == ids.disconnect {
                return Err(client.reason());
            }
        }
    }

    /// Content of the last packet after the ID.
    pub fn body(&self) -> &[u8] {
        let mut r = Reader::new(&self.packet);
        let _ = r.varint();
        r.rest()
    }

    /// Text of a disconnect packet.
    pub fn reason(&self) -> String {
        self.text().unwrap_or_else(|| "no reason given".into())
    }

    /// Reads a text at the start of the last packet, without colors.
    pub fn text(&self) -> Option<String> {
        let tag = Nbt::read_network(&mut Reader::new(self.body())).ok()??;
        let mut out = String::new();
        flatten(&tag, &mut out);
        Some(out)
    }

    async fn expect(&mut self) -> Result<i32, String> {
        tokio::time::timeout(PATIENCE, self.next()).await.map_err(|_| "no answer from the server".to_owned())?
    }

    /// Reads the next packet into [`Self::packet`] and returns its ID. A cancelled call loses
    /// nothing.
    pub async fn next(&mut self) -> Result<i32, String> {
        loop {
            if self.decoder.next(&mut self.input, &mut self.packet).map_err(|e| format!("{e:?}"))? {
                return Reader::new(&self.packet).varint().map_err(|e| e.to_string());
            }
            match self.stream.read_buf(&mut self.input).await {
                Ok(0) => return Err("Connection closed".into()),
                Ok(n) => self.received += n as u64,
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    async fn raw(&mut self, id: i32, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), String> {
        self.push(id, body)?;
        self.flush().await
    }

    fn push(&mut self, id: i32, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), String> {
        let mut out = Vec::with_capacity(64);
        out.varint(id);
        body(&mut out);
        self.encoder.encode(&out, &mut self.output).map_err(|e| format!("{e:?}"))
    }

    pub async fn flush(&mut self) -> Result<(), String> {
        let sent = self.stream.write_all_buf(&mut self.output).await;
        sent.map_err(|e: io::Error| e.to_string())
    }

    /// Queues a play packet. It goes out with the next [`Self::flush`].
    pub fn queue(&mut self, kind: PlayIn, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), String> {
        self.push(self.data.packets.play_id(kind), body)
    }

    pub async fn send(&mut self, kind: PlayIn, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), String> {
        self.queue(kind, body)?;
        self.flush().await
    }

    /// Handles what every client has to answer. `Err` on disconnect.
    pub async fn answer(&mut self, id: i32) -> Result<(), String> {
        let ids = &self.data.packets.play_out;
        let packet = std::mem::take(&mut self.packet);
        let mut r = Reader::new(&packet);
        let _ = r.varint();
        let bad = |e: rc_protocol::buf::DecodeError| e.to_string();
        if id == ids.keep_alive {
            let token = r.i64().map_err(bad)?;
            self.queue(PlayIn::KeepAlive, |out| out.put_i64(token))?;
        } else if id == ids.player_position {
            let teleport = r.varint().map_err(bad)?;
            let mut pos = [0.0; 3];
            for v in &mut pos {
                *v = r.f64().map_err(bad)?;
            }
            for _ in 0..3 {
                r.f64().map_err(bad)?;
            }
            let view = (r.f32().map_err(bad)?, r.f32().map_err(bad)?);
            self.view = view;
            let first = self.pos.replace(pos).is_none();
            self.queue(PlayIn::AcceptTeleportation, |out| {
                out.varint(teleport);
                pos.iter().for_each(|v| out.put_f64(*v));
                out.put_f32(view.0);
                out.put_f32(view.1);
            })?;
            if first {
                self.queue(PlayIn::PlayerLoaded, |_| {})?;
            }
        } else if id == ids.chunk_batch_finished {
            self.queue(PlayIn::ChunkBatchReceived, |out| out.put_f32(64.0))?;
        } else if id == ids.login {
            self.entity = r.i32().map_err(bad)?;
        } else if id == ids.disconnect {
            self.packet = packet;
            return Err(self.reason());
        }
        self.packet = packet;
        if self.output.is_empty() { Ok(()) } else { self.flush().await }
    }

    /// Reads and answers packets until `wanted` matches. Only for tests.
    pub async fn until(&mut self, what: &str, mut wanted: impl FnMut(&Self, i32) -> bool) -> Result<(), String> {
        let limit = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let id = match tokio::time::timeout_at(limit, self.next()).await {
                Ok(id) => id?,
                Err(_) => return Err(format!("{}: waited in vain for: {what}", self.name)),
            };
            self.answer(id).await?;
            if wanted(self, id) {
                return Ok(());
            }
        }
    }

    // ---- Actions -----------------------------------------------------------------------------

    pub fn walk_to(&mut self, pos: [f64; 3], yaw: f32, ground: bool) -> Result<(), String> {
        self.pos = Some(pos);
        self.queue(PlayIn::MovePlayerPosRot, |out| {
            pos.iter().for_each(|v| out.put_f64(*v));
            out.put_f32(yaw);
            out.put_f32(0.0);
            out.put_u8(u8::from(ground));
        })
    }

    pub async fn command(&mut self, text: &str) -> Result<(), String> {
        self.send(PlayIn::ChatCommand, |out| out.string(text)).await
    }

    pub async fn say(&mut self, text: &str) -> Result<(), String> {
        self.send(PlayIn::Chat, |out| {
            out.string(text);
            out.put_i64(0);
            out.put_i64(0);
            out.boolean(false);
            out.varint(0);
            out.extend_from_slice(&[0; 4]);
        })
        .await
    }

    /// Puts an item into an inventory slot in creative mode.
    pub fn creative_slot(&mut self, slot: i16, item: i32, count: i32) -> Result<(), String> {
        self.queue(PlayIn::SetCreativeModeSlot, |out| {
            out.put_i16(slot);
            out.varint(count);
            out.varint(item);
            out.varint(0);
            out.varint(0);
        })
    }

    /// Uses the held item on the top of a block.
    pub fn use_on(&mut self, pos: BlockPos) -> Result<(), String> {
        self.use_side(pos, 1)
    }

    /// Uses the held item in the middle of a face: 0 down, 1 up, 2 north, 3 south, 4 west, 5 east.
    pub fn use_side(&mut self, pos: BlockPos, face: usize) -> Result<(), String> {
        let mut cursor = [0.5; 3];
        cursor[[1, 1, 2, 2, 0, 0][face]] = (face % 2) as f32;
        self.sequence += 1;
        let sequence = self.sequence;
        self.queue(PlayIn::UseItemOn, |out| {
            out.varint(0);
            out.position(pos);
            out.varint(face as i32);
            cursor.iter().for_each(|v| out.put_f32(*v));
            out.boolean(false);
            out.boolean(false);
            out.varint(sequence);
        })
    }

    /// Starts mining a block. In creative mode that removes it.
    pub fn dig(&mut self, pos: BlockPos) -> Result<(), String> {
        self.sequence += 1;
        let sequence = self.sequence;
        self.queue(PlayIn::PlayerAction, |out| {
            out.varint(0);
            out.position(pos);
            out.put_u8(1);
            out.varint(sequence);
        })
    }
}
