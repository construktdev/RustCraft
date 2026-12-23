//! Kleiner Client ohne Darstellung. Er spricht Anmeldung, Konfiguration und die
//! Pakete, die ein Server von jedem Spieler erwartet, mehr nicht.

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

/// Der Text samt Anhaengen. Uebersetzungen erscheinen als Schluessel mit Angaben.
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

/// Eine Verbindung. Nach [`Client::join`] ist sie im Spiel.
pub struct Client {
    pub data: &'static GameData,
    pub name: String,
    stream: TcpStream,
    input: BytesMut,
    output: BytesMut,
    decoder: FrameDecoder,
    encoder: FrameEncoder,
    /// Das zuletzt gelesene Paket samt Kennung
    pub packet: Vec<u8>,
    /// Empfangene Bytes, wie sie ueber die Leitung gingen
    pub received: u64,
    pub entity: i32,
    /// Bestaetigter Ort, `None` bis zum ersten Ortspaket
    pub pos: Option<[f64; 3]>,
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
            sequence: 0,
        };
        let (host, port) = addr.rsplit_once(':').ok_or("Adresse ohne Anschluss")?;
        let port: u16 = port.parse().map_err(|_| "ungueltiger Anschluss")?;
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

    /// Fragt den Eintrag der Serverliste ab und liefert das JSON.
    pub async fn status(data: &'static GameData, addr: &str) -> Result<String, String> {
        let mut client = Self::open(data, addr, "", 1).await?;
        client.raw(0, |_| {}).await?;
        client.expect().await?;
        let mut r = Reader::new(&client.packet);
        r.varint().and_then(|_| r.string(1 << 18).map(str::to_owned)).map_err(|e| e.to_string())
    }

    /// Meldet sich ohne Konto an und geht bis ins Spiel.
    pub async fn join(data: &'static GameData, addr: &str, name: &str, view: i8) -> Result<Self, String> {
        Self::enter(data, addr, name, view, None).await
    }

    /// Wie [`Self::join`], tritt dabei aber als Velocity-Proxy auf. `ip` ist die Adresse,
    /// die er fuer den Spieler nennt, `secret` das gemeinsame Geheimnis.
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
        let mut answer = sign_forwarding(secret.as_bytes(), &body).ok_or("leeres Geheimnis")?.to_vec();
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
                return Err(format!("abgelehnt: {}", r.string(1 << 16).unwrap_or_default()));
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
                return Err("Der Server verlangt ein Konto (online-mode=true)".into());
            } else {
                return Err(format!("unerwartetes Paket {id} bei der Anmeldung"));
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

    /// Inhalt des letzten Pakets hinter der Kennung.
    pub fn body(&self) -> &[u8] {
        let mut r = Reader::new(&self.packet);
        let _ = r.varint();
        r.rest()
    }

    /// Text eines Trennungspakets.
    pub fn reason(&self) -> String {
        self.text().unwrap_or_else(|| "ohne Begruendung".into())
    }

    /// Liest einen Text am Anfang des letzten Pakets, ohne Farben.
    pub fn text(&self) -> Option<String> {
        let tag = Nbt::read_network(&mut Reader::new(self.body())).ok()??;
        let mut out = String::new();
        flatten(&tag, &mut out);
        Some(out)
    }

    async fn expect(&mut self) -> Result<i32, String> {
        tokio::time::timeout(PATIENCE, self.next()).await.map_err(|_| "keine Antwort vom Server".to_owned())?
    }

    /// Liest das naechste Paket nach [`Self::packet`] und liefert seine Kennung.
    /// Ein abgebrochener Aufruf verliert nichts.
    pub async fn next(&mut self) -> Result<i32, String> {
        loop {
            if self.decoder.next(&mut self.input, &mut self.packet).map_err(|e| format!("{e:?}"))? {
                return Reader::new(&self.packet).varint().map_err(|e| e.to_string());
            }
            match self.stream.read_buf(&mut self.input).await {
                Ok(0) => return Err("Verbindung geschlossen".into()),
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

    /// Merkt ein Spielpaket vor. Es geht mit dem naechsten [`Self::flush`] hinaus.
    pub fn queue(&mut self, kind: PlayIn, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), String> {
        self.push(self.data.packets.play_id(kind), body)
    }

    pub async fn send(&mut self, kind: PlayIn, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), String> {
        self.queue(kind, body)?;
        self.flush().await
    }

    /// Erledigt, was jeder Client beantworten muss. `Err` bei Trennung.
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
            let first = self.pos.replace(pos).is_none();
            self.queue(PlayIn::AcceptTeleportation, |out| {
                out.varint(teleport);
                pos.iter().for_each(|v| out.put_f64(*v));
                out.put_f32(0.0);
                out.put_f32(0.0);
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

    /// Liest und beantwortet Pakete, bis `wanted` zutrifft. Nur fuer Tests.
    pub async fn until(&mut self, what: &str, mut wanted: impl FnMut(&Self, i32) -> bool) -> Result<(), String> {
        let limit = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let id = match tokio::time::timeout_at(limit, self.next()).await {
                Ok(id) => id?,
                Err(_) => return Err(format!("{}: vergeblich gewartet auf: {what}", self.name)),
            };
            self.answer(id).await?;
            if wanted(self, id) {
                return Ok(());
            }
        }
    }

    // ---- Handlungen --------------------------------------------------------------------------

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

    /// Legt im Kreativmodus einen Gegenstand in einen Platz des Inventars.
    pub fn creative_slot(&mut self, slot: i16, item: i32, count: i32) -> Result<(), String> {
        self.queue(PlayIn::SetCreativeModeSlot, |out| {
            out.put_i16(slot);
            out.varint(count);
            out.varint(item);
            out.varint(0);
            out.varint(0);
        })
    }

    /// Benutzt den gehaltenen Gegenstand auf der Oberseite eines Blocks.
    pub fn use_on(&mut self, pos: BlockPos) -> Result<(), String> {
        self.sequence += 1;
        let sequence = self.sequence;
        self.queue(PlayIn::UseItemOn, |out| {
            out.varint(0);
            out.position(pos);
            out.varint(1);
            [0.5, 1.0, 0.5].iter().for_each(|v| out.put_f32(*v));
            out.boolean(false);
            out.boolean(false);
            out.varint(sequence);
        })
    }

    /// Beginnt einen Block abzubauen. Im Kreativmodus ist er damit weg.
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
