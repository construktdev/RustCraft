//! Hintergrundfaeden fuer alles, was den Spieltakt aufhalten wuerde.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender, select_biased, unbounded};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Clone, Copy)]
pub enum Priority {
    /// Darauf wartet bereits ein Spieler: Licht und Kodierung.
    High,
    /// Laden und Erzeugen
    Normal,
    /// Speichern
    Low,
}

pub struct Pool {
    queues: Option<[Sender<Job>; 3]>,
    threads: Vec<JoinHandle<()>>,
    open: Arc<AtomicUsize>,
}

impl Pool {
    pub fn new(threads: usize) -> std::io::Result<Self> {
        let (high, high_rx) = unbounded::<Job>();
        let (normal, normal_rx) = unbounded::<Job>();
        let (low, low_rx) = unbounded::<Job>();
        let open = Arc::new(AtomicUsize::new(0));
        let threads = (0..threads)
            .map(|i| {
                let queues = [high_rx.clone(), normal_rx.clone(), low_rx.clone()];
                let open = open.clone();
                std::thread::Builder::new().name(format!("Worker {i}")).spawn(move || run(&queues, &open))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { queues: Some([high, normal, low]), threads, open })
    }

    /// Platzhalter ohne Faeden, der keine Aufgaben annimmt.
    pub fn idle() -> Self {
        Self { queues: None, threads: Vec::new(), open: Arc::default() }
    }

    pub fn spawn(&self, priority: Priority, job: impl FnOnce() + Send + 'static) {
        if let Some(queues) = &self.queues {
            self.open.fetch_add(1, Ordering::Relaxed);
            let _ = queues[priority as usize].send(Box::new(job));
        }
    }

    /// Wartende und laufende Aufgaben.
    pub fn open(&self) -> usize {
        self.open.load(Ordering::Relaxed)
    }

    pub fn threads(&self) -> usize {
        self.threads.len()
    }

    /// Arbeitet alles Offene ab und beendet die Faeden.
    pub fn finish(&mut self) {
        self.queues = None;
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn run(queues: &[Receiver<Job>; 3], open: &AtomicUsize) {
    let mut alive = [true; 3];
    let never = crossbeam_channel::never::<Job>();
    while alive.contains(&true) {
        let pick = |i: usize| if alive[i] { &queues[i] } else { &never };
        let (index, job) = select_biased! {
            recv(pick(0)) -> job => (0, job),
            recv(pick(1)) -> job => (1, job),
            recv(pick(2)) -> job => (2, job),
        };
        match job {
            Ok(job) => {
                // Ein Fehler in einer Aufgabe darf den Faden nicht mitreissen.
                if catch_unwind(AssertUnwindSafe(job)).is_err() {
                    crate::error!("Eine Hintergrundaufgabe ist abgestuerzt");
                }
                open.fetch_sub(1, Ordering::Relaxed);
            }
            Err(_) => alive[index] = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_survive_panics_and_finish_drains() {
        let mut pool = Pool::new(3).unwrap();
        let done = Arc::new(AtomicUsize::new(0));
        for i in 0..200 {
            let done = done.clone();
            pool.spawn([Priority::High, Priority::Normal, Priority::Low][i % 3], move || {
                if i == 50 {
                    std::panic::resume_unwind(Box::new(()));
                }
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
        pool.finish();
        assert_eq!((done.load(Ordering::Relaxed), pool.open()), (199, 0));
    }
}
