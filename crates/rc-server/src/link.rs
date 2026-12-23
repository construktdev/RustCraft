//! Connection between the game loop and the network.
//!
//! The game loop collects everything outgoing per player and hands it over in one piece once per
//! tick. What many players receive at the same time sits fully packed in a shared buffer and is
//! merely passed on.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::Mutex;
use rc_protocol::Write;
use rc_protocol::frame::FrameEncoder;
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedSender;

use crate::inbound::Inbound;

/// If a client lags this far behind, it is beyond saving.
const MAX_QUEUED: usize = 64 << 20;

pub enum Out {
    /// Finished frames
    Framed(Bytes),
    /// A single large packet that the network thread still compresses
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

/// Writes a packet below the compression threshold as a frame.
#[inline]
pub fn frame_small(compressing: bool, payload: &[u8], out: &mut BytesMut) {
    out.reserve(payload.len() + 4);
    out.varint(payload.len() as i32 + i32::from(compressing));
    if compressing {
        out.put_u8(0);
    }
    out.put_slice(payload);
}

/// Frames a packet of any size.
pub fn frame(threshold: Option<usize>, payload: &[u8], out: &mut BytesMut) {
    match threshold {
        Some(limit) if payload.len() >= limit => {
            if let Err(e) = FrameEncoder::new(threshold, 4).encode(payload, out) {
                crate::error!("Packet cannot be encoded: {e:?}");
            }
        }
        _ => frame_small(threshold.is_some(), payload, out),
    }
}

/// Builds a packet that goes unchanged to many players.
pub fn shared(threshold: Option<usize>, payload: &[u8]) -> Bytes {
    let mut out = BytesMut::new();
    frame(threshold, payload, &mut out);
    out.freeze()
}

/// Outbox of a player for the current tick.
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
        // Copying small buffers is cheaper than a list entry of their own.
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
    /// Wakes the reading task so that it leaves a finished connection.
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

    /// Hands the content of the outbox to the writing task.
    pub fn flush(&self, outbox: &mut Outbox) {
        let batch = outbox.take();
        if batch.is_empty() || self.is_closed() {
            return;
        }
        let size: usize = batch.iter().map(Out::len).sum();
        if self.queued.fetch_add(size, Ordering::Relaxed) + size > MAX_QUEUED {
            self.fail("The connection is too slow");
            return;
        }
        let _ = self.tx.send(batch);
    }

    /// Ends the connection after everything already handed over has been sent.
    pub fn finish(&self, outbox: &mut Outbox) {
        self.flush(outbox);
        self.closed.store(true, Ordering::Release);
        // An empty batch is the end marker.
        let _ = self.tx.send(Vec::new());
    }

    pub fn written(&self, size: usize) {
        self.queued.fetch_sub(size, Ordering::Relaxed);
    }

    /// Aborts immediately, for example on errors or rule violations.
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

    /// Exchanges the inbox for an empty one.
    pub fn drain(&self, into: &mut Vec<Inbound>) {
        into.clear();
        std::mem::swap(&mut *self.inbox.lock(), into);
    }
}
