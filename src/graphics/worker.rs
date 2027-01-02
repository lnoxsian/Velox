//! Background thread for decoding and scaling large images.
//!
//! The thread starts with the first task. Until [`enable`] provides a way to wake the event loop
//! nothing runs in the background, and callers do the work themselves.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

/// Work on at least this many pixels (a few milliseconds) is worth moving off the main thread.
pub const MIN_BACKGROUND_PIXELS: u64 = 512 * 1024;
/// Maximum bytes of results that may be queued, running or waiting to be collected.
const MAX_OUTSTANDING_BYTES: usize = 64 * 1024 * 1024;

struct Settings {
    min_pixels: u64,
    waker: Box<dyn Fn() + Send + Sync>,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);
static OUTSTANDING: AtomicUsize = AtomicUsize::new(0);

/// Turns on background work for images of at least `min_pixels`. `waker` is called from the worker
/// whenever a task has finished.
pub fn enable(min_pixels: u64, waker: impl Fn() + Send + Sync + 'static) {
    let _ = SETTINGS.set(Settings { min_pixels, waker: Box::new(waker) });
}

/// Whether work on this many pixels should be done in the background.
pub fn is_worthwhile(pixels: u64) -> bool {
    SETTINGS.get().is_some_and(|s| pixels >= s.min_pixels)
}

/// True if a task has finished since the last [`take_ready`].
pub fn has_ready() -> bool {
    READY.load(Ordering::Acquire)
}

pub fn take_ready() -> bool {
    has_ready() && READY.swap(false, Ordering::AcqRel)
}

type Job<T> = Box<dyn FnOnce() -> T + Send>;

enum State<T> {
    Queued(Job<T>),
    Running,
    Done(std::thread::Result<T>),
    Taken,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    finished: Condvar,
    /// Bytes counted in `OUTSTANDING`.
    reserved: AtomicUsize,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        OUTSTANDING.fetch_sub(*self.reserved.get_mut(), Ordering::Relaxed);
    }
}

trait Run: Send + Sync {
    fn run(&self);
}

impl<T: Send> Run for Shared<T> {
    fn run(&self) {
        let mut state = self.lock();
        if !matches!(*state, State::Queued(_)) {
            return; // Cancelled, or already done by `wait`.
        }
        let State::Queued(job) = std::mem::replace(&mut *state, State::Running) else {
            return;
        };
        drop(state);
        let result = catch_unwind(AssertUnwindSafe(job));
        *self.lock() = State::Done(result);
        self.finished.notify_all();
        READY.store(true, Ordering::Release);
        if let Some(settings) = SETTINGS.get() {
            (settings.waker)();
        }
    }
}

/// A piece of work and, later, its result. Dropping it cancels work that has not started.
pub struct Task<T> {
    shared: Arc<Shared<T>>,
    bytes: usize,
    queued: bool,
}

impl<T: Send + 'static> Task<T> {
    /// A task holding up to `bytes` bytes, counting both what it keeps and its result.
    pub fn new(bytes: usize, job: impl FnOnce() -> T + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Queued(Box::new(job))),
            finished: Condvar::new(),
            reserved: AtomicUsize::new(0),
        });
        Self { shared, bytes, queued: false }
    }

    /// Hands the task to the worker, unless that was done already. Returns false if too much work
    /// is outstanding; the caller then has to try again later or use [`Self::wait`].
    pub fn enqueue(&mut self) -> bool {
        static QUEUE: OnceLock<Option<Sender<Arc<dyn Run>>>> = OnceLock::new();
        if self.queued {
            return true;
        }
        if SETTINGS.get().is_none() {
            return false;
        }
        let reserve = |outstanding: usize| {
            let total = outstanding.saturating_add(self.bytes);
            (outstanding == 0 || total <= MAX_OUTSTANDING_BYTES).then_some(total)
        };
        if OUTSTANDING.try_update(Ordering::Relaxed, Ordering::Relaxed, reserve).is_err() {
            return false;
        }
        self.shared.reserved.store(self.bytes, Ordering::Relaxed);
        let task = Arc::clone(&self.shared) as Arc<dyn Run>;
        self.queued =
            QUEUE.get_or_init(start_worker).as_ref().is_some_and(|queue| queue.send(task).is_ok());
        self.queued
    }

    /// The result, if the worker has finished.
    pub fn try_take(&self) -> Option<T> {
        let mut state = self.shared.lock();
        if !matches!(*state, State::Done(_)) {
            return None;
        }
        match std::mem::replace(&mut *state, State::Taken) {
            State::Done(result) => Some(result.unwrap_or_else(|e| resume_unwind(e))),
            _ => None,
        }
    }

    /// Returns the result, doing the work on this thread if the worker has not started it.
    pub fn wait(self) -> T {
        let mut state = self.shared.lock();
        loop {
            match std::mem::replace(&mut *state, State::Taken) {
                State::Queued(job) => {
                    drop(state);
                    return job();
                }
                State::Done(result) => return result.unwrap_or_else(|e| resume_unwind(e)),
                State::Running => {
                    *state = State::Running;
                    state = self.shared.finished.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                State::Taken => unreachable!("a task result is only taken once"),
            }
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if matches!(*state, State::Queued(_)) {
            *state = State::Taken;
        }
    }
}

fn start_worker() -> Option<Sender<Arc<dyn Run>>> {
    let (sender, receiver) = channel::<Arc<dyn Run>>();
    std::thread::Builder::new()
        .name("velox-images".to_string())
        .spawn(move || {
            while let Ok(task) = receiver.recv() {
                task.run();
            }
        })
        .map_err(|e| log::warn!("Cannot start the image thread: {e}"))
        .ok()?;
    Some(sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_run_inline_without_a_waker() {
        let mut task = Task::new(1, || 42);
        assert!(!task.enqueue());
        assert!(task.try_take().is_none());
        assert_eq!(task.wait(), 42);
        drop(Task::new(1, || unreachable!("cancelled tasks never run")));
    }
}
