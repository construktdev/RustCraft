//! Verbindung zwischen Spieltakt und Netzwerk.
//!
//! Der Spieltakt sammelt je Spieler alles Ausgehende und uebergibt es einmal pro Tick
//! am Stueck. Was viele Spieler gleichzeitig bekommen, liegt fertig verpackt in einem
//! gemeinsamen Puffer und wird nur noch weitergereicht.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::Mutex;
use rc_protocol::Write;
use rc_protocol::frame::FrameEncoder;
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedSender;

use crate::inbound::Inbound;

/// Haengt ein Client so weit zurueck, ist er nicht mehr zu retten.
const MAX_QUEUED: usize = 64 << 20;

pub enum Out {
    /// Fertige Rahmen
    Framed(Bytes),
    /// Einzelnes grosses Paket, das der Netzwerkfaden noch komprimiert
    Raw(Vec<u8>),
}

impl Out {
    fn len(&self) -> usize {
        match self {
            Self::Framed(b) => b.len(),
            Self::Raw(b) => b.len(),
        }
    }
}

/// Schreibt ein Paket unterhalb der Kompressionsschwelle als Rahmen.
#[inline]
pub fn frame_small(compressing: bool, payload: &[u8], out: &mut BytesMut) {
    out.reserve(payload.len() + 4);
    out.varint(payload.len() as i32 + i32::from(compressing));
    if compressing {
        out.put_u8(0);
    }
    out.put_slice(payload);
}

/// Rahmt ein Paket beliebiger Groesse.
pub fn frame(threshold: Option<usize>, payload: &[u8], out: &mut BytesMut) {
    match threshold {
        Some(limit) if payload.len() >= limit => {
            if let Err(e) = FrameEncoder::new(threshold, 4).encode(payload, out) {
                crate::error!("Paket nicht kodierbar: {e:?}");
            }
        }
        _ => frame_small(threshold.is_some(), payload, out),
    }
}

/// Baut ein Paket, das unveraendert an viele Spieler geht.
pub fn shared(threshold: Option<usize>, payload: &[u8]) -> Bytes {
    let mut out = BytesMut::new();
    frame(threshold, payload, &mut out);
    out.freeze()
}

/// Ausgangskorb eines Spielers fuer den laufenden Tick.
pub struct Outbox {
    list: Vec<Out>,
    current: BytesMut,
    threshold: Option<usize>,
}

impl Outbox {
    pub fn new(threshold: Option<usize>) -> Self {
        Self { list: Vec::new(), current: BytesMut::new(), threshold }
    }

    pub fn send(&mut self, payload: Vec<u8>) {
        if self.threshold.is_some_and(|limit| payload.len() >= limit) {
            self.seal();
            self.list.push(Out::Raw(payload));
        } else {
            frame_small(self.threshold.is_some(), &payload, &mut self.current);
        }
    }

    pub fn shared(&mut self, frame: Bytes) {
        // Kleine Puffer umzukopieren ist billiger als ein eigener Listeneintrag.
        if frame.len() <= 256 {
            self.current.extend_from_slice(&frame);
        } else {
            self.seal();
            self.list.push(Out::Framed(frame));
        }
    }

    fn seal(&mut self) {
        if !self.current.is_empty() {
            self.list.push(Out::Framed(self.current.split().freeze()));
        }
    }

    fn take(&mut self) -> Vec<Out> {
        self.seal();
        std::mem::take(&mut self.list)
    }
}

pub struct Link {
    pub addr: SocketAddr,
    tx: UnboundedSender<Vec<Out>>,
    queued: AtomicUsize,
    closed: AtomicBool,
    inbox: Mutex<Vec<Inbound>>,
    /// Weckt den Lesefaden, damit er eine beendete Verbindung verlaesst.
    pub stop: Notify,
    pub reason: Mutex<Option<String>>,
}

impl Link {
    pub fn new(addr: SocketAddr, tx: UnboundedSender<Vec<Out>>) -> Self {
        Self {
            addr,
            tx,
            queued: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            inbox: Mutex::default(),
            stop: Notify::new(),
            reason: Mutex::default(),
        }
    }

    /// Uebergibt den Inhalt des Korbs an den Schreibfaden.
    pub fn flush(&self, outbox: &mut Outbox) {
        let batch = outbox.take();
        if batch.is_empty() || self.is_closed() {
            return;
        }
        let size: usize = batch.iter().map(Out::len).sum();
        if self.queued.fetch_add(size, Ordering::Relaxed) + size > MAX_QUEUED {
            self.fail("Die Verbindung ist zu langsam");
            return;
        }
        let _ = self.tx.send(batch);
    }

    /// Beendet die Verbindung, nachdem alles bereits Uebergebene gesendet wurde.
    pub fn finish(&self, outbox: &mut Outbox) {
        self.flush(outbox);
        self.closed.store(true, Ordering::Release);
        // Ein leerer Stapel ist das Schlusszeichen.
        let _ = self.tx.send(Vec::new());
    }

    pub fn written(&self, size: usize) {
        self.queued.fetch_sub(size, Ordering::Relaxed);
    }

    /// Bricht sofort ab, etwa bei Fehlern oder Regelverstoessen.
    pub fn fail(&self, reason: &str) {
        self.reason.lock().get_or_insert_with(|| reason.to_owned());
        self.closed.store(true, Ordering::Release);
        self.stop.notify_waiters();
        self.stop.notify_one();
        let _ = self.tx.send(Vec::new());
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn push(&self, packet: Inbound) -> usize {
        let mut inbox = self.inbox.lock();
        inbox.push(packet);
        inbox.len()
    }

    pub fn pending(&self) -> usize {
        self.inbox.lock().len()
    }

    /// Tauscht den Eingangskorb gegen einen leeren.
    pub fn drain(&self, into: &mut Vec<Inbound>) {
        into.clear();
        std::mem::swap(&mut *self.inbox.lock(), into);
    }
}
