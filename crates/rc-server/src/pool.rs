//! Background threads for everything that would hold up the game loop.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, select_biased, unbounded};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Clone, Copy)]
pub enum Priority {
    /// A player is already waiting for this: light and encoding.
    High,
    /// Loading and generating
    Normal,
    /// Saving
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

    /// Placeholder without threads that accepts no jobs.
    pub fn idle() -> Self {
        Self { queues: None, threads: Vec::new(), open: Arc::default() }
    }

    pub fn spawn(&self, priority: Priority, job: impl FnOnce() + Send + 'static) {
        if let Some(queues) = &self.queues {
            self.open.fetch_add(1, Ordering::Relaxed);
            let _ = queues[priority as usize].send(Box::new(job));
        }
    }

    /// Waiting and running jobs.
    pub fn open(&self) -> usize {
        self.open.load(Ordering::Relaxed)
    }

    pub fn threads(&self) -> usize {
        self.threads.len()
    }

    /// Finishes everything pending and ends the threads.
    pub fn finish(&mut self) {
        self.queues = None;
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// After this time without work, a thread gives back its working memory.
const REST: Duration = Duration::from_secs(3);

fn run(queues: &[Receiver<Job>; 3], open: &AtomicUsize) {
    let mut alive = [true; 3];
    let never = crossbeam_channel::never::<Job>();
    let mut rested = true;
    while alive.contains(&true) {
        let pick = |i: usize| if alive[i] { &queues[i] } else { &never };
        let (index, job) = select_biased! {
            recv(pick(0)) -> job => (0, job),
            recv(pick(1)) -> job => (1, job),
            recv(pick(2)) -> job => (2, job),
            default(if rested { Duration::from_secs(3600) } else { REST }) => {
                rc_world::light::rest();
                rc_protocol::frame::rest();
                rested = true;
                continue;
            }
        };
        rested = false;
        match job {
            Ok(job) => {
                // An error in a job must not take the thread down with it.
                if catch_unwind(AssertUnwindSafe(job)).is_err() {
                    crate::error!("A background job crashed");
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
