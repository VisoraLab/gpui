//! Runs GPUI's tasks: on worker threads, after a delay, or on the `android_main` thread, whose
//! event loop is woken through its looper.

use android_activity::AndroidAppWaker;
use gpui::{
    PlatformDispatcher, Priority, PriorityQueueReceiver, PriorityQueueSender, RunnableVariant,
    ThreadPriority, profiler,
};
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

const MIN_THREADS: usize = 2;

pub(crate) struct AndroidDispatcher {
    main_sender: PriorityQueueSender<RunnableVariant>,
    waker: AndroidAppWaker,
    background_sender: PriorityQueueSender<RunnableVariant>,
    timer_sender: mpsc::Sender<Timer>,
    main_thread: thread::ThreadId,
}

/// A task to run once `due` has passed. Timers that fall due together run in the order they
/// were scheduled.
struct Timer {
    due: Instant,
    sequence: u64,
    runnable: RunnableVariant,
}

impl AndroidDispatcher {
    /// Returns the dispatcher, and the queue of tasks that the `android_main` thread must run
    /// whenever `waker` wakes it. Call it on that thread.
    pub(crate) fn new(waker: AndroidAppWaker) -> (Self, PriorityQueueReceiver<RunnableVariant>) {
        let (main_sender, main_receiver) = PriorityQueueReceiver::new();
        let (background_sender, background_receiver) = PriorityQueueReceiver::new();
        let thread_count = thread::available_parallelism()
            .map_or(MIN_THREADS, |count| count.get().max(MIN_THREADS));
        for index in 0..thread_count {
            let receiver: PriorityQueueReceiver<RunnableVariant> = background_receiver.clone();
            thread::Builder::new()
                .name(format!("Worker-{index}"))
                .spawn(move || {
                    for runnable in receiver.iter() {
                        run(runnable);
                    }
                })
                .expect("cannot start a worker thread");
        }

        let (timer_sender, timer_receiver) = mpsc::channel();
        thread::Builder::new()
            .name("Timer".to_owned())
            .spawn(move || run_timers(timer_receiver))
            .expect("cannot start the timer thread");

        let dispatcher = Self {
            main_sender,
            waker,
            background_sender,
            timer_sender,
            main_thread: thread::current().id(),
        };
        (dispatcher, main_receiver)
    }
}

impl PlatformDispatcher for AndroidDispatcher {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main_thread
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        self.background_sender
            .send(priority, runnable)
            .unwrap_or_else(|_| panic!("the worker threads have stopped"));
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, priority: Priority) {
        match self.main_sender.send(priority, runnable) {
            Ok(()) => self.waker.wake(),
            // The main loop is gone, so the app is shutting down and this is another thread.
            // The runnable may wrap a future that is not `Send`: dropping it here would be
            // unsound, so leak it.
            Err(error) => std::mem::forget(error),
        }
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        let timer = Timer {
            due: Instant::now() + duration,
            sequence: 0,
            runnable,
        };
        if let Err(error) = self.timer_sender.send(timer) {
            // The timer thread has stopped: leaving the task pending is acceptable while
            // shutting down, whereas dropping it would make its awaiter panic.
            std::mem::forget(error);
        }
    }

    fn spawn_dedicated_thread(
        &self,
        name: String,
        _priority: ThreadPriority,
        body: Box<dyn FnOnce() + Send>,
    ) -> anyhow::Result<()> {
        // Android applications cannot raise a thread to a realtime priority.
        thread::Builder::new().name(name).spawn(body)?;
        Ok(())
    }
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Timer {}

impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.due, self.sequence).cmp(&(other.due, other.sequence))
    }
}

/// Runs a task, recording its timing for GPUI's profiler.
pub(crate) fn run(runnable: RunnableVariant) {
    let location = runnable.metadata().location;
    let spawned = runnable.metadata().spawned;
    profiler::update_running_task(spawned, location);
    runnable.run();
    profiler::save_task_timing();
}

/// Runs each timer that `receiver` gets once it falls due, until the dispatcher is dropped.
fn run_timers(receiver: mpsc::Receiver<Timer>) {
    let mut pending = BinaryHeap::new();
    let mut sequence = 0;
    loop {
        let now = Instant::now();
        while pending
            .peek()
            .is_some_and(|Reverse(timer): &Reverse<Timer>| timer.due <= now)
        {
            if let Some(Reverse(timer)) = pending.pop() {
                run(timer.runnable);
            }
        }
        let received = match pending.peek() {
            Some(Reverse(next)) => receiver.recv_timeout(next.due.saturating_duration_since(now)),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match received {
            Ok(mut timer) => {
                timer.sequence = sequence;
                sequence += 1;
                pending.push(Reverse(timer));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // Dropping a scheduled task would make its awaiter panic, as above.
                std::mem::forget(pending);
                return;
            }
        }
    }
}
