//! Fernsteuerung ueber das verbreitete RCON-Protokoll.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::unbounded_channel;

use crate::Event;
use crate::net::home;

const LOGIN: i32 = 3;
const COMMAND: i32 = 2;
const RESPONSE: i32 = 0;
const MAX_REQUEST: i32 = 4096;
const MAX_RESPONSE: usize = 4096;
/// Nach so vielen falschen Passwoertern ist eine Adresse fuer einige Minuten gesperrt.
const MAX_FAILURES: u32 = 5;
const LOCKED: Duration = Duration::from_secs(300);

type Failures = Arc<Mutex<HashMap<IpAddr, (u32, Instant)>>>;

pub async fn listen(listener: TcpListener, password: Arc<str>, events: Sender<Event>) {
    let failures: Failures = Arc::default();
    loop {
        let Ok((stream, addr)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let (password, events, failures) = (password.clone(), events.clone(), failures.clone());
        tokio::spawn(async move {
            let ip = addr.ip();
            let locked = {
                let mut failures = failures.lock();
                failures.retain(|_, (_, at)| at.elapsed() < LOCKED);
                failures.get(&home(ip)).is_some_and(|(count, _)| *count >= MAX_FAILURES)
            };
            if !locked {
                let _ = serve(stream, ip, &password, &events, &failures).await;
            }
        });
    }
}

/// Vergleicht in gleichbleibender Zeit, damit die Dauer nichts ueber das Passwort verraet.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

async fn send(stream: &mut TcpStream, id: i32, kind: i32, body: &[u8]) -> io::Result<()> {
    let mut out = Vec::with_capacity(body.len() + 14);
    out.extend_from_slice(&(body.len() as i32 + 10).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&[0, 0]);
    stream.write_all(&out).await
}

async fn serve(
    mut stream: TcpStream,
    ip: IpAddr,
    password: &str,
    events: &Sender<Event>,
    failures: &Failures,
) -> io::Result<()> {
    let mut trusted = false;
    loop {
        let patience = Duration::from_secs(if trusted { 3600 } else { 20 });
        let size = tokio::time::timeout(patience, stream.read_i32_le()).await??;
        if !(10..=MAX_REQUEST + 10).contains(&size) {
            return Ok(());
        }
        let mut packet = vec![0; size as usize];
        stream.read_exact(&mut packet).await?;
        let int = |at: usize| i32::from_le_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]]);
        let (id, kind) = (int(0), int(4));
        let body = &packet[8..];
        let body = &body[..body.iter().position(|b| *b == 0).unwrap_or(body.len())];
        match kind {
            LOGIN => {
                trusted = same(body, password.as_bytes());
                if trusted {
                    info!("RCON-Anmeldung von {ip}");
                    failures.lock().remove(&home(ip));
                } else {
                    warning!("Falsches RCON-Passwort von {ip}");
                    let count = {
                        let mut failures = failures.lock();
                        let entry = failures.entry(home(ip)).or_insert((0, Instant::now()));
                        *entry = (entry.0 + 1, Instant::now());
                        entry.0
                    };
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if count >= MAX_FAILURES {
                        return Ok(());
                    }
                }
                send(&mut stream, if trusted { id } else { -1 }, COMMAND, b"").await?;
            }
            COMMAND if trusted => {
                let command = String::from_utf8_lossy(body).into_owned();
                info!("RCON {ip}: {}", crate::log::clean(&command));
                let (reply, mut lines) = unbounded_channel();
                if events.send(Event::Remote { command, reply }).is_err() {
                    return Ok(());
                }
                // Mit dem Ende des Befehls schliesst sich der Kanal.
                let mut answer = String::new();
                let collect = async {
                    while let Some(line) = lines.recv().await {
                        if !answer.is_empty() {
                            answer.push('\n');
                        }
                        answer.push_str(&line);
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(15), collect).await;
                let mut rest = answer.as_str();
                loop {
                    let mut end = rest.len().min(MAX_RESPONSE);
                    while !rest.is_char_boundary(end) {
                        end -= 1;
                    }
                    let (part, next) = rest.split_at(end);
                    send(&mut stream, id, RESPONSE, part.as_bytes()).await?;
                    rest = next;
                    if rest.is_empty() {
                        break;
                    }
                }
            }
            COMMAND => send(&mut stream, -1, COMMAND, b"").await?,
            _ => send(&mut stream, id, RESPONSE, format!("Unknown request {kind:x}").as_bytes()).await?,
        }
    }
}
