//! Annahme von Verbindungen: Handshake, Serverliste, Anmeldung und Konfiguration.
//!
//! Jede Verbindung laeuft als eigene Aufgabe auf den Netzwerkfaeden. Erst wenn ein
//! Spieler vollstaendig angemeldet ist, erfaehrt der Spieltakt von ihm.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use crossbeam_channel::Sender;
use parking_lot::{Mutex, RwLock};
use rc_data::GameData;
use rc_data::ids::{ConfigIn, LoginIn};
use rc_protocol::crypto::{Decryptor, Encryptor, ServerKey, session_hash, verify_forwarding};
use rc_protocol::frame::{FrameDecoder, FrameEncoder, FrameError};
use rc_protocol::{Compound, DecodeError, Reader, Text, Uuid, Write};
use rc_world::storage::Storage;
use socket2::{Domain, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::access::Access;
use crate::config::Config;
use crate::inbound::{self, ClientSettings};
use crate::link::{Link, Out};
use crate::{Event, log};

const MAX_INBOUND: usize = 2 << 20;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(60);
const PACKET_BURST_SECONDS: f64 = 4.0;
const VELOCITY_CHANNEL: &str = "velocity:player_info";
const VELOCITY_VERSION: u8 = 1;

#[derive(Clone, Debug)]
pub struct Property {
    pub name: String,
    pub value: String,
    pub signature: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Profile {
    pub id: Uuid,
    pub name: String,
    pub properties: Vec<Property>,
}

/// Fertig angemeldeter Spieler auf dem Weg in die Welt.
pub struct Join {
    pub profile: Profile,
    pub settings: ClientSettings,
    pub link: Arc<Link>,
    pub saved: Option<Compound>,
}

/// Angaben fuer die Serverliste, vom Spieltakt aktuell gehalten.
#[derive(Default)]
pub struct Status {
    pub online: usize,
    pub sample: Vec<(String, Uuid)>,
}

pub struct Shared {
    pub data: &'static GameData,
    pub config: Arc<Config>,
    pub access: Arc<RwLock<Access>>,
    pub storage: Arc<Storage>,
    pub events: Sender<Event>,
    pub status: Mutex<Status>,
    /// Fehlt, solange er noch erzeugt wird.
    pub key: OnceLock<ServerKey>,
    /// Registries und Tags, fertig gerahmt fuer jede Anmeldung
    registries: Bytes,
    gate: Gate,
}

/// Begrenzt, wie viele Verbindungen von einem Anschluss kommen. Der eigene Rechner darf alles.
struct Gate {
    most: usize,
    pause: Duration,
    visitors: Mutex<HashMap<IpAddr, Visitor>>,
}

#[derive(Default)]
struct Visitor {
    open: usize,
    login: Option<Instant>,
}

/// Eine offene Verbindung. Sie zaehlt, bis sie verworfen wird.
struct Visit<'a> {
    gate: &'a Gate,
    home: IpAddr,
}

/// Wofuer eine Adresse steht. Ein IPv6-Anschluss bekommt gleich ein ganzes Netz.
pub fn home(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) if !ip.is_loopback() => Ipv6Addr::from_bits(ip.to_bits() & u128::MAX << 64).into(),
        ip => ip,
    }
}

impl Gate {
    fn new(config: &Config) -> Self {
        let network = &config.settings.network;
        // Hinter einem Proxy kommen alle Spieler von derselben Adresse.
        let proxy = config.settings.proxy.velocity;
        let most = network.max_connections_per_ip;
        Self {
            most: if proxy || most == 0 { usize::MAX } else { most },
            pause: Duration::from_millis(if proxy { 0 } else { network.connection_throttle_ms }),
            visitors: Mutex::default(),
        }
    }

    /// `None`, wenn von dort schon zu viele Verbindungen offen sind.
    fn enter(&self, ip: IpAddr) -> Option<Visit<'_>> {
        let home = home(ip);
        let mut visitors = self.visitors.lock();
        if visitors.len() > 4096 {
            visitors.retain(|_, visitor| visitor.open > 0 || !self.rested(visitor));
        }
        let visitor = visitors.entry(home).or_default();
        if visitor.open >= self.most && !home.is_loopback() {
            return None;
        }
        visitor.open += 1;
        Some(Visit { gate: self, home })
    }

    fn rested(&self, visitor: &Visitor) -> bool {
        visitor.login.is_none_or(|at| at.elapsed() >= self.pause)
    }
}

impl Visit<'_> {
    /// Bremst Anmeldungen, aber keine Abfragen der Serverliste. Sonst scheitert, wer
    /// die Liste aktualisiert und gleich danach beitritt.
    fn may_log_in(&self) -> bool {
        let mut visitors = self.gate.visitors.lock();
        let visitor = visitors.entry(self.home).or_default();
        let allowed = self.home.is_loopback() || self.gate.rested(visitor);
        if allowed {
            visitor.login = Some(Instant::now());
        }
        allowed
    }
}

impl Drop for Visit<'_> {
    fn drop(&mut self) {
        let mut visitors = self.gate.visitors.lock();
        if let Some(visitor) = visitors.get_mut(&self.home) {
            visitor.open -= 1;
            if visitor.open == 0 && self.gate.rested(visitor) {
                visitors.remove(&self.home);
            }
        }
    }
}

#[derive(Debug)]
enum Failure {
    Io(io::Error),
    Frame(FrameError),
    Decode(DecodeError),
    /// Dem Spieler wurde ein Grund genannt.
    Refused(String),
    /// Normales Ende ohne Meldung
    Closed,
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<FrameError> for Failure {
    fn from(e: FrameError) -> Self {
        Self::Frame(e)
    }
}

impl From<DecodeError> for Failure {
    fn from(e: DecodeError) -> Self {
        Self::Decode(e)
    }
}

type Outcome<T> = Result<T, Failure>;

impl Shared {
    pub fn new(
        data: &'static GameData,
        config: Arc<Config>,
        access: Arc<RwLock<Access>>,
        storage: Arc<Storage>,
        events: Sender<Event>,
    ) -> Result<Self, String> {
        Ok(Self {
            registries: registry_packets(data, &config)?,
            gate: Gate::new(&config),
            data,
            config,
            access,
            storage,
            events,
            status: Mutex::default(),
            key: OnceLock::new(),
        })
    }

    fn encoder(&self, compress: bool) -> FrameEncoder {
        let threshold = self.config.compression_threshold.filter(|_| compress);
        FrameEncoder::new(threshold, self.config.settings.network.compression_level)
    }
}

/// Alle Registries und Tags. Der Client kennt die Inhalte aus seinen eigenen Dateien,
/// der Server nennt nur Reihenfolge und Zugehoerigkeit.
fn registry_packets(data: &GameData, config: &Config) -> Result<Bytes, String> {
    let ids = &data.packets.config_out;
    let encoder = FrameEncoder::new(config.compression_threshold, 6);
    let mut out = BytesMut::new();
    let mut packet = Vec::new();
    for (name, entries) in &data.synced {
        packet.clear();
        packet.varint(ids.registry_data);
        packet.string(name);
        packet.varint(entries.len() as i32);
        for entry in entries {
            packet.string(entry);
            packet.boolean(false);
        }
        encoder.encode(&packet, &mut out).map_err(|e| format!("{name}: {e:?}"))?;
    }
    packet.clear();
    packet.varint(ids.update_tags);
    packet.varint(data.tags.len() as i32);
    for (registry, tags) in &data.tags {
        packet.string(registry);
        packet.varint(tags.len() as i32);
        for (tag, members) in tags {
            packet.string(tag);
            packet.varint(members.len() as i32);
            members.iter().for_each(|id| packet.varint(*id));
        }
    }
    encoder.encode(&packet, &mut out).map_err(|e| format!("Tags: {e:?}"))?;
    Ok(out.freeze())
}

/// Belegt den Port auf allen genannten Adressen, die durch Komma getrennt sind.
/// Ohne Angabe auf allen des Rechners, ueber IPv4 und IPv6.
pub async fn bind(hosts: &str, port: u16) -> Result<Vec<TcpListener>, String> {
    let everywhere = hosts.is_empty();
    let mut listeners = Vec::new();
    for host in if everywhere { "0.0.0.0,::" } else { hosts }.split(',').map(str::trim) {
        let failed = |e: io::Error| format!("Port {port} auf {host} ist nicht nutzbar: {e}");
        for address in tokio::net::lookup_host((host, port)).await.map_err(failed)? {
            match open(address) {
                Ok(listener) => listeners.push(listener),
                // Auf manchen Rechnern ist IPv6 abgeschaltet.
                Err(e) if everywhere && address.is_ipv6() && e.kind() != io::ErrorKind::AddrInUse => {}
                Err(e) => return Err(failed(e)),
            }
        }
    }
    Ok(listeners)
}

fn open(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    if address.is_ipv6() {
        // IPv4 hat einen eigenen Eintrag. Ohne diese Angabe entscheidet jedes System anders.
        socket.set_only_v6(true)?;
    }
    // Erlaubt den sofortigen Neustart. Unter Windows geht das ohnehin.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

pub async fn listen(shared: Arc<Shared>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let Some(visit) = shared.gate.enter(addr.ip()) else { return };
                    let _ = stream.set_nodelay(true);
                    handle(&shared, stream, addr, &visit).await;
                });
            }
            Err(e) => {
                // Etwa zu viele offene Dateien. Kurz warten statt im Kreis zu laufen.
                warning!("Verbindung nicht angenommen: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

struct Conn {
    stream: TcpStream,
    input: BytesMut,
    decoder: FrameDecoder,
    encoder: FrameEncoder,
    cipher: Option<(Encryptor, Decryptor)>,
    packet: Vec<u8>,
}

impl Conn {
    /// Liest das naechste Paket nach `self.packet`.
    async fn read(&mut self) -> Outcome<()> {
        loop {
            if self.decoder.next(&mut self.input, &mut self.packet)? {
                return Ok(());
            }
            let before = self.input.len();
            if self.stream.read_buf(&mut self.input).await? == 0 {
                return Err(Failure::Closed);
            }
            if let Some((_, decryptor)) = &mut self.cipher {
                decryptor.apply(&mut self.input[before..]);
            }
        }
    }

    async fn send(&mut self, payload: &[u8]) -> Outcome<()> {
        let mut out = BytesMut::new();
        self.encoder.encode(payload, &mut out)?;
        self.send_framed(&mut out).await
    }

    async fn send_framed(&mut self, out: &mut BytesMut) -> Outcome<()> {
        if let Some((encryptor, _)) = &mut self.cipher {
            encryptor.apply(out);
        }
        self.stream.write_all(out).await?;
        Ok(())
    }
}

async fn handle(shared: &Arc<Shared>, stream: TcpStream, addr: SocketAddr, visit: &Visit<'_>) {
    let mut conn = Conn {
        stream,
        input: BytesMut::with_capacity(1024),
        decoder: FrameDecoder::new(MAX_INBOUND),
        encoder: shared.encoder(false),
        cipher: None,
        packet: Vec::new(),
    };
    let name = if shared.config.log_ips { addr.to_string() } else { "<IP verborgen>".into() };
    let start = tokio::time::timeout(LOGIN_TIMEOUT, begin(shared, &mut conn, addr, visit)).await;
    let (profile, addr) = match start {
        Ok(Ok(Some(found))) => found,
        Ok(Ok(None) | Err(Failure::Closed)) => return,
        // Portscanner und abgebrochene Verbindungen sind im Internet Alltag.
        Ok(Err(Failure::Io(_) | Failure::Frame(_) | Failure::Decode(_))) | Err(_) => return,
        Ok(Err(Failure::Refused(reason))) => {
            info!("Anmeldung von {name} abgelehnt: {}", log::clean(&reason));
            return;
        }
    };
    let settings = match tokio::time::timeout(CONFIG_TIMEOUT, configure(shared, &mut conn)).await {
        Ok(Ok(settings)) => settings,
        Ok(Err(Failure::Refused(reason))) => {
            info!("{} wurde abgelehnt: {}", profile.name, log::clean(&reason));
            return;
        }
        Ok(Err(e)) => {
            info!("{} hat die Verbindung waehrend der Konfiguration verloren ({e:?})", profile.name);
            return;
        }
        Err(_) => {
            info!("{} hat die Konfiguration nicht rechtzeitig abgeschlossen", profile.name);
            return;
        }
    };
    let id = profile.id;
    let storage = shared.storage.clone();
    let saved = match tokio::task::spawn_blocking(move || storage.load_player(id)).await {
        Ok(Ok(saved)) => saved,
        result => {
            // Lieber abweisen als mit leerem Inventar einsteigen und den Stand ueberschreiben.
            let detail = match result {
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
                Ok(Ok(_)) => return,
            };
            crate::error!("Spielstand von {} nicht lesbar: {detail}", profile.name);
            let ids = &shared.data.packets.play_out;
            let mut packet = Vec::new();
            packet.varint(ids.disconnect);
            Text::new("Dein Spielstand ist beschaedigt. Bitte melde dich beim Betreiber.").write(&mut packet);
            let _ = conn.send(&packet).await;
            return;
        }
    };
    play(shared, conn, addr, profile, settings, saved).await;
}

/// Handshake und alles bis zur bestaetigten Anmeldung. `None` nach einer Statusabfrage.
async fn begin(
    shared: &Arc<Shared>,
    conn: &mut Conn,
    addr: SocketAddr,
    visit: &Visit<'_>,
) -> Outcome<Option<(Profile, SocketAddr)>> {
    conn.read().await?;
    let mut r = Reader::new(&conn.packet);
    if r.varint()? != 0 {
        return Err(Failure::Closed);
    }
    let protocol = r.varint()?;
    r.string(255)?;
    r.u16()?;
    match r.varint()? {
        1 => status(shared, conn).await.map(|()| None),
        2 | 3 if protocol != shared.data.protocol => {
            let hint = if protocol < shared.data.protocol { "Dein Spiel ist zu alt" } else { "Dein Spiel ist zu neu" };
            refuse(shared, conn, &format!("{hint}. Dieser Server laeuft mit Version {}.", shared.data.version)).await
        }
        2 | 3 if !visit.may_log_in() => {
            let _ = refuse::<()>(shared, conn, "Bitte warte einen Moment und verbinde dich dann erneut.").await;
            // Eine Flut soll nicht auch noch das Protokoll fuellen.
            Err(Failure::Closed)
        }
        2 | 3 => login(shared, conn, addr).await.map(Some),
        _ => Err(Failure::Closed),
    }
}

async fn status(shared: &Shared, conn: &mut Conn) -> Outcome<()> {
    if !shared.config.enable_status {
        return Ok(());
    }
    // Hoechstens eine Statusabfrage und ein Ping je Verbindung.
    for _ in 0..2 {
        conn.read().await?;
        let mut r = Reader::new(&conn.packet);
        let mut out = Vec::new();
        match r.varint()? {
            0 => {
                let status = shared.status.lock();
                let sample: Vec<_> = status
                    .sample
                    .iter()
                    .map(|(name, id)| serde_json::json!({ "name": name, "id": id.to_string() }))
                    .collect();
                let mut body = serde_json::json!({
                    "version": { "name": format!("RustCraft {}", shared.data.version), "protocol": shared.data.protocol },
                    "players": { "max": shared.config.max_players, "online": status.online, "sample": sample },
                    "description": Text::legacy(&shared.config.motd).to_json(),
                    "enforcesSecureChat": false,
                });
                drop(status);
                if let Some(icon) = &shared.config.icon {
                    body["favicon"] = icon.as_str().into();
                }
                out.varint(0);
                out.string(&body.to_string());
            }
            1 => {
                out.varint(1);
                out.put_i64(r.i64()?);
            }
            _ => return Err(Failure::Closed),
        }
        conn.send(&out).await?;
    }
    Ok(())
}

async fn refuse<T>(shared: &Shared, conn: &mut Conn, reason: &str) -> Outcome<T> {
    let mut packet = Vec::new();
    packet.varint(shared.data.packets.login_out.login_disconnect);
    packet.string(&Text::new(reason).to_json().to_string());
    conn.send(&packet).await?;
    // Dem Client Zeit geben, die Meldung zu lesen, bevor die Verbindung endet.
    let _ = conn.stream.shutdown().await;
    Err(Failure::Refused(reason.replace('\n', " ")))
}

pub fn valid_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

async fn login(shared: &Arc<Shared>, conn: &mut Conn, mut addr: SocketAddr) -> Outcome<(Profile, SocketAddr)> {
    let ids = &shared.data.packets.login_out;
    conn.read().await?;
    let mut r = Reader::new(&conn.packet);
    if shared.data.packets.login_in(r.varint()?) != Some(LoginIn::Hello) {
        return Err(Failure::Closed);
    }
    let name = r.string(16)?.to_owned();
    if !valid_name(&name) {
        return refuse(shared, conn, "Ungueltiger Spielername").await;
    }

    let profile = if shared.config.settings.proxy.velocity {
        let mut ask = Vec::new();
        ask.varint(ids.custom_query);
        ask.varint(1);
        ask.string(VELOCITY_CHANNEL);
        ask.put_u8(VELOCITY_VERSION);
        conn.send(&ask).await?;
        conn.read().await?;
        match read_forwarding(shared, &conn.packet) {
            Some((profile, ip)) => {
                addr.set_ip(ip);
                profile
            }
            None => return refuse(shared, conn, "Dieser Server ist nur ueber den Proxy erreichbar.").await,
        }
    } else if shared.config.online_mode {
        authenticate(shared, conn, &name, addr).await?
    } else {
        Profile { id: Uuid::offline(&name), name, properties: Vec::new() }
    };

    let refusal = {
        let access = shared.access.read();
        access.refusal(profile.id, addr.ip()).or_else(|| {
            let bypass = access.ops.iter().any(|o| o.bypasses_player_limit && o.uuid == profile.id.to_string());
            (shared.status.lock().online >= shared.config.max_players && !bypass).then(|| "Der Server ist voll.".into())
        })
    };
    if let Some(reason) = refusal {
        return refuse(shared, conn, &reason).await;
    }

    if let Some(threshold) = shared.config.compression_threshold {
        let mut packet = Vec::new();
        packet.varint(ids.login_compression);
        packet.varint(threshold as i32);
        conn.send(&packet).await?;
        conn.encoder = shared.encoder(true);
        conn.decoder.set_threshold(Some(threshold));
    }
    let mut packet = Vec::new();
    packet.varint(ids.login_finished);
    write_profile(&profile, &mut packet);
    packet.uuid(Uuid::random());
    conn.send(&packet).await?;
    loop {
        conn.read().await?;
        match shared.data.packets.login_in(Reader::new(&conn.packet).varint()?) {
            Some(LoginIn::LoginAcknowledged) => return Ok((profile, addr)),
            Some(LoginIn::CookieResponse | LoginIn::CustomQueryAnswer) => {}
            _ => return Err(Failure::Closed),
        }
    }
}

pub fn write_profile(profile: &Profile, out: &mut Vec<u8>) {
    out.uuid(profile.id);
    out.string(&profile.name);
    write_properties(&profile.properties, out);
}

pub fn write_properties(properties: &[Property], out: &mut Vec<u8>) {
    out.varint(properties.len() as i32);
    for property in properties {
        out.string(&property.name);
        out.string(&property.value);
        out.boolean(property.signature.is_some());
        if let Some(signature) = &property.signature {
            out.string(signature);
        }
    }
}

/// Verschluesselt die Verbindung und laesst Mojang die Identitaet bestaetigen.
async fn authenticate(shared: &Arc<Shared>, conn: &mut Conn, name: &str, addr: SocketAddr) -> Outcome<Profile> {
    let Some(key) = shared.key.get() else {
        return refuse(shared, conn, "Der Server startet noch, bitte gleich erneut versuchen.").await;
    };
    let token: [u8; 4] = rand::random();
    let mut packet = Vec::new();
    packet.varint(shared.data.packets.login_out.hello);
    packet.string("");
    packet.byte_array(&key.public_der);
    packet.byte_array(&token);
    packet.boolean(true);
    conn.send(&packet).await?;

    conn.read().await?;
    let mut r = Reader::new(&conn.packet);
    if shared.data.packets.login_in(r.varint()?) != Some(LoginIn::Key) {
        return Err(Failure::Closed);
    }
    let len = r.len(1024)?;
    let secret = r.take(len)?.to_vec();
    let len = r.len(1024)?;
    let answer = r.take(len)?.to_vec();
    // Die Entschluesselung rechnet spuerbar lange und gehoert nicht auf den Netzwerkfaden.
    let worker = shared.clone();
    let opened = tokio::task::spawn_blocking(move || {
        let key = worker.key.get()?;
        Some((key.decrypt(&secret)?, key.decrypt(&answer)?))
    })
    .await;
    let secret: Option<[u8; 16]> = match opened {
        Ok(Some((secret, answer))) if answer == token => secret.try_into().ok(),
        _ => None,
    };
    let Some(secret) = secret else {
        return refuse(shared, conn, "Die Verschluesselung konnte nicht eingerichtet werden.").await;
    };
    conn.cipher = Some((Encryptor::new(&secret), Decryptor::new(&secret)));

    let hash = session_hash(&secret, &key.public_der);
    let service = shared.config.settings.network.session_server.trim_end_matches('/');
    let url = format!("{service}/session/minecraft/hasJoined?username={name}&serverId={hash}");
    match tokio::task::spawn_blocking(move || fetch_profile(&url)).await {
        Ok(Ok(Some(profile))) => Ok(profile),
        Ok(Ok(None)) => refuse(shared, conn, "Deine Anmeldung ist ungueltig. Bitte starte das Spiel neu.").await,
        Ok(Err(e)) => {
            warning!("Anmeldedienst nicht erreichbar (Verbindung von {}): {e}", addr.port());
            refuse(shared, conn, "Der Anmeldedienst ist nicht erreichbar. Bitte versuche es spaeter.").await
        }
        Err(_) => Err(Failure::Closed),
    }
}

/// Sucht Kennung und genaue Schreibweise eines Spielernamens.
pub fn lookup_profile(name: &str) -> Result<Option<(Uuid, String)>, String> {
    let url = format!("https://api.mojang.com/users/profiles/minecraft/{name}");
    Ok(fetch_profile(&url)?.map(|profile| (profile.id, profile.name)))
}

/// Haelt Verbindungen offen, damit nicht jede Anmeldung eine neue aushandelt.
static WEB: LazyLock<ureq::Agent> = LazyLock::new(|| {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // Vertraut den Zertifikaten des Betriebssystems.
    let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier);
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .tls_config(tls.build());
    config.build().into()
});

/// `Ok(None)`, wenn der Dienst die Sitzung oder den Namen nicht kennt.
fn fetch_profile(url: &str) -> Result<Option<Profile>, String> {
    let mut response = WEB.get(url).call().map_err(|e| e.to_string())?;
    match response.status().as_u16() {
        200 => {}
        204 | 403 | 404 => return Ok(None),
        other => return Err(format!("Antwort {other}")),
    }
    let body = response.body_mut().with_config().limit(256 * 1024).read_to_string().map_err(|e| e.to_string())?;
    let json: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let text = |value: &serde_json::Value, key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    let id = text(&json, "id").and_then(|id| Uuid::parse(&id)).ok_or("Antwort ohne Kennung")?;
    let properties = json.get("properties").and_then(|p| p.as_array()).into_iter().flatten();
    Ok(Some(Profile {
        id,
        name: text(&json, "name").ok_or("Antwort ohne Namen")?,
        properties: properties
            .filter_map(|p| {
                Some(Property { name: text(p, "name")?, value: text(p, "value")?, signature: text(p, "signature") })
            })
            .collect(),
    }))
}

/// Prueft die signierten Spielerangaben eines Velocity-Proxys.
fn read_forwarding(shared: &Shared, packet: &[u8]) -> Option<(Profile, IpAddr)> {
    let mut r = Reader::new(packet);
    if shared.data.packets.login_in(r.varint().ok()?) != Some(LoginIn::CustomQueryAnswer) {
        return None;
    }
    if r.varint().ok()? != 1 || !r.bool().ok()? {
        return None;
    }
    let signature = r.take(32).ok()?;
    let body = r.rest();
    if !verify_forwarding(shared.config.settings.proxy.velocity_secret.as_bytes(), signature, body) {
        return None;
    }
    let mut r = Reader::new(body);
    if r.varint().ok()? != i32::from(VELOCITY_VERSION) {
        return None;
    }
    let ip = r.string(64).ok()?.parse().ok()?;
    let id = r.uuid().ok()?;
    let name = r.string(16).ok()?.to_owned();
    let mut properties = Vec::new();
    for _ in 0..r.len(64).ok()? {
        properties.push(Property {
            name: r.string(64).ok()?.to_owned(),
            value: r.string(32767).ok()?.to_owned(),
            signature: if r.bool().ok()? { Some(r.string(4096).ok()?.to_owned()) } else { None },
        });
    }
    valid_name(&name).then_some((Profile { id, name, properties }, ip))
}

async fn configure(shared: &Shared, conn: &mut Conn) -> Outcome<ClientSettings> {
    let data = shared.data;
    let ids = &data.packets.config_out;
    let mut packet = Vec::new();
    packet.varint(ids.custom_payload);
    packet.string("minecraft:brand");
    packet.string("RustCraft");
    conn.send(&packet).await?;

    packet.clear();
    packet.varint(ids.update_enabled_features);
    packet.varint(1);
    packet.string("minecraft:vanilla");
    conn.send(&packet).await?;

    packet.clear();
    packet.varint(ids.select_known_packs);
    packet.varint(1);
    packet.string("minecraft");
    packet.string("core");
    packet.string(&data.version);
    conn.send(&packet).await?;

    let mut settings = None;
    let mut finishing = false;
    loop {
        conn.read().await?;
        let mut r = Reader::new(&conn.packet);
        match data.packets.config_in(r.varint()?) {
            Some(ConfigIn::ClientInformation) => settings = Some(ClientSettings::read(&mut r)?),
            Some(ConfigIn::SelectKnownPacks) if !finishing => {
                let mut known = false;
                for _ in 0..r.len(64)? {
                    let pack = (r.string(255)?, r.string(255)?, r.string(255)?);
                    known |= pack == ("minecraft", "core", data.version.as_str());
                }
                if !known {
                    let reason =
                        format!("Dieser Server braucht einen unveraenderten Client der Version {}.", data.version);
                    packet.clear();
                    packet.varint(ids.disconnect);
                    Text::new(reason.as_str()).write(&mut packet);
                    conn.send(&packet).await?;
                    return Err(Failure::Refused(reason));
                }
                conn.send_framed(&mut BytesMut::from(&shared.registries[..])).await?;
                packet.clear();
                packet.varint(ids.finish_configuration);
                conn.send(&packet).await?;
                finishing = true;
            }
            Some(ConfigIn::FinishConfiguration) if finishing => return Ok(settings.unwrap_or_default()),
            Some(ConfigIn::CustomPayload | ConfigIn::KeepAlive | ConfigIn::Pong) => {}
            None => {}
            _ => return Err(Failure::Closed),
        }
    }
}

async fn play(
    shared: &Arc<Shared>,
    conn: Conn,
    addr: SocketAddr,
    profile: Profile,
    settings: ClientSettings,
    saved: Option<Compound>,
) {
    let Conn { stream, input, decoder, encoder, cipher, .. } = conn;
    let (reader, writer) = stream.into_split();
    let (tx, rx) = unbounded_channel();
    let link = Arc::new(Link::new(addr, tx));
    let (encryptor, decryptor) = cipher.unzip();
    let writer = tokio::spawn(write_loop(link.clone(), writer, rx, encoder, encryptor));
    if shared.events.send(Event::Join(Box::new(Join { profile, settings, link: link.clone(), saved }))).is_err() {
        writer.abort();
        return;
    }
    tokio::select! {
        result = read_loop(shared, &link, reader, input, decoder, decryptor) => {
            let reason = match result {
                Err(Failure::Refused(reason)) => reason,
                Err(Failure::Io(e)) => format!("Verbindung verloren: {e}"),
                Err(Failure::Frame(e)) => format!("Ungueltiger Datenstrom: {e:?}"),
                Err(Failure::Decode(e)) => format!("Ungueltiges Paket: {e:?}"),
                _ => "Verbindung getrennt".into(),
            };
            link.fail(&reason);
        }
        () = link.stop.notified() => {}
    }
    // Der Schreibfaden darf noch eine Abschiedsmeldung zustellen.
    let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
}

async fn read_loop(
    shared: &Shared,
    link: &Link,
    mut reader: OwnedReadHalf,
    mut input: BytesMut,
    mut decoder: FrameDecoder,
    mut decryptor: Option<Decryptor>,
) -> Outcome<()> {
    // Ein Guthaben, das gleichmaessig nachlaeuft. Nach einer Stockung treffen Pakete
    // gebuendelt ein, deshalb darf es einige Sekunden weit anwachsen.
    let rate = f64::from(shared.config.settings.network.max_packets_per_second);
    let (mut credit, mut last) = (rate * PACKET_BURST_SECONDS, Instant::now());
    let mut packet = Vec::new();
    loop {
        while decoder.next(&mut input, &mut packet)? {
            credit -= 1.0;
            if credit < 0.0 {
                return Err(Failure::Refused("Zu viele Pakete".into()));
            }
            if let Some(parsed) = inbound::parse(shared.data, &packet)? {
                let mut pending = link.push(parsed);
                // Kommt der Spieltakt nicht hinterher, wird nicht weiter gelesen.
                while pending > 4096 && !link.is_closed() {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    pending = link.pending();
                }
            }
        }
        let before = input.len();
        if reader.read_buf(&mut input).await? == 0 {
            return Err(Failure::Closed);
        }
        if let Some(decryptor) = &mut decryptor {
            decryptor.apply(&mut input[before..]);
        }
        let now = Instant::now();
        credit = (credit + (now - last).as_secs_f64() * rate).min(rate * PACKET_BURST_SECONDS);
        last = now;
    }
}

async fn write_loop(
    link: Arc<Link>,
    mut writer: OwnedWriteHalf,
    mut rx: UnboundedReceiver<Vec<Out>>,
    encoder: FrameEncoder,
    mut encryptor: Option<Encryptor>,
) {
    let mut buffer = BytesMut::with_capacity(16 * 1024);
    'batches: while let Some(mut batch) = rx.recv().await {
        let mut done = false;
        loop {
            done |= batch.is_empty();
            for out in batch.drain(..) {
                match out {
                    Out::Framed(bytes) => {
                        link.written(bytes.len());
                        buffer.extend_from_slice(&bytes);
                    }
                    Out::Raw(payload) => {
                        link.written(payload.len());
                        if let Err(e) = encoder.encode(&payload, &mut buffer) {
                            link.fail(&format!("Paket nicht kodierbar: {e:?}"));
                            break 'batches;
                        }
                    }
                }
                if buffer.len() > 256 * 1024 && !transmit(&link, &mut writer, &mut buffer, &mut encryptor).await {
                    break 'batches;
                }
            }
            // Was inzwischen dazukam, geht im selben Schreibvorgang mit.
            match rx.try_recv() {
                Ok(next) if !done => batch = next,
                _ => break,
            }
        }
        if !transmit(&link, &mut writer, &mut buffer, &mut encryptor).await || done {
            break;
        }
    }
    let _ = writer.shutdown().await;
    link.stop.notify_one();
}

async fn transmit(
    link: &Link,
    writer: &mut OwnedWriteHalf,
    buffer: &mut BytesMut,
    encryptor: &mut Option<Encryptor>,
) -> bool {
    if buffer.is_empty() {
        return true;
    }
    if let Some(encryptor) = encryptor {
        encryptor.apply(buffer);
    }
    let result = tokio::time::timeout(Duration::from_secs(30), writer.write_all(buffer)).await;
    buffer.clear();
    if buffer.capacity() > 1 << 20 {
        // Nach der grossen Anfangsladung wieder klein werden.
        *buffer = BytesMut::with_capacity(16 * 1024);
    }
    match result {
        Ok(Ok(())) => true,
        Ok(Err(_)) => {
            link.fail("Verbindung getrennt");
            false
        }
        Err(_) => {
            link.fail("Zeitueberschreitung beim Senden");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flood_from_one_place_is_limited() {
        let gate = Gate { most: 2, pause: Duration::from_secs(60), visitors: Mutex::default() };
        let enter = |ip: &str| gate.enter(ip.parse().unwrap());
        // Erst die Serverliste, gleich danach der Beitritt
        drop(enter("198.51.100.7").unwrap());
        let first = enter("198.51.100.7").unwrap();
        assert!(first.may_log_in());
        let second = enter("::ffff:198.51.100.7").unwrap();
        assert!(!second.may_log_in() && enter("198.51.100.7").is_none());
        assert!(enter("198.51.100.8").unwrap().may_log_in());
        drop(second);
        assert!(enter("198.51.100.7").is_some_and(|again| !again.may_log_in()));

        let _here = [enter("2001:db8:1:2::1").unwrap(), enter("2001:db8:1:2:ffff::9").unwrap()];
        assert!(enter("2001:db8:1:2::3").is_none() && enter("2001:db8:1:3::1").is_some());
        for own in ["127.0.0.1", "::1"] {
            let all: Vec<_> = (0..50).map_while(|_| enter(own)).collect();
            assert!(all.len() == 50 && all.iter().all(Visit::may_log_in), "{own}");
        }
        drop(first);
        assert!(gate.visitors.lock().values().filter(|v| v.open > 0).count() == 1);
    }

    /// Eine Attrappe kann nicht zeigen, ob die Verschluesselung zu Mojang zustande kommt.
    #[test]
    #[ignore = "braucht das Internet: cargo test -p rc-server --lib -- --ignored"]
    fn the_real_services_answer() {
        let known = lookup_profile("Notch").unwrap();
        assert!(known.is_some_and(|(id, name)| name == "Notch" && id != Uuid::offline("Notch")));
        assert!(lookup_profile("Gibt_Es_Nicht_1x").unwrap().is_none());
        let made_up = "https://sessionserver.mojang.com/session/minecraft/hasJoined?username=Notch&serverId=0";
        assert!(fetch_profile(made_up).unwrap().is_none());
    }
}
