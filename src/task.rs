//! Background task layer: bounded thread pool + event channel.
//!
//! Port of `task_manager.py` (QThreadPool + Qt signals). The GUI
//! thread only touches widgets; all blocking work runs on a pool of
//! 4 workers and reports back through [`TaskEvent`]s drained each
//! frame. Tasks receive `(progress, cancel, log)` callbacks — the
//! same convention the service layer uses.
//!
//! * Cancellation is cooperative: `cancel(id)` / `cancel_all()` set
//!   the task's [`CancelToken`], which downloads/checks poll; a
//!   cancelled task finishes with `ok=false, error="cancelled"`.
//! * `Finished` carries the job's return value, so e.g. an
//!   update-check task hands the GUI both the "needs update" flag
//!   and the already-fetched modlist — the GUI never does network I/O.

use crate::config::{new_cancel_token, CancelToken, LogCb, ProgressCb};
use crate::error::Result;
use crate::upd::{AutoupdateOutcome, Modlist};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub enum JobResult {
    Check { need_update: bool, modlist: Modlist },
    Autoupdate(AutoupdateOutcome),
    FirstLaunch(AutoupdateOutcome),
    Install { mod_name: String, restart: bool },
    Remove { mod_name: String },
    None,
}

#[derive(Debug, Clone)]
pub enum TaskEvent {
    Started {
        id: String,
        label: String,
    },
    Progress {
        id: String,
        /// 0..=100, or -1 for indeterminate.
        percent: i32,
    },
    Log(String),
    Finished {
        id: String,
        ok: bool,
        error: String,
        result: Option<JobResult>,
    },
}

type JobFn = Box<dyn FnOnce(&ProgressCb, &CancelToken, &LogCb) -> Result<JobResult> + Send>;

struct Job {
    id: String,
    label: String,
    cancel: CancelToken,
    func: JobFn,
}

struct Shared {
    tasks: Mutex<HashMap<String, (String, CancelToken)>>,
    running: Mutex<usize>,
    drained: Condvar,
}

pub struct TaskManager {
    job_tx: Sender<Job>,
    events_rx: Mutex<Receiver<TaskEvent>>,
    shared: Arc<Shared>,
    counter: AtomicU64,
    // Worker handles are kept so threads are joined on drop when the
    // channel closes; dropping the manager never blocks indefinitely
    // because workers exit once the sender side is gone and the
    // queue is empty... except a running job blocks its worker until
    // it finishes or observes cancellation. The GUI calls
    // `wait_for_done` explicitly on close (like the Python version).
    _workers: Vec<std::thread::JoinHandle<()>>,
}

impl TaskManager {
    pub fn new(max_threads: usize) -> TaskManager {
        let (job_tx, job_rx) = channel::<Job>();
        let (event_tx, events_rx) = channel::<TaskEvent>();
        let shared = Arc::new(Shared {
            tasks: Mutex::new(HashMap::new()),
            running: Mutex::new(0),
            drained: Condvar::new(),
        });
        let job_rx = Arc::new(Mutex::new(job_rx));
        let mut workers = Vec::new();
        for _ in 0..max_threads.max(1) {
            let job_rx = job_rx.clone();
            let event_tx = event_tx.clone();
            let shared = shared.clone();
            workers.push(std::thread::spawn(move || loop {
                let job = {
                    let rx = job_rx.lock().unwrap();
                    rx.recv()
                };
                let Ok(job) = job else { break };
                {
                    let mut running = shared.running.lock().unwrap();
                    *running += 1;
                }
                let job_id = job.id.clone();
                run_job(job, &event_tx);
                shared.tasks.lock().unwrap().remove(&job_id);
                {
                    let mut running = shared.running.lock().unwrap();
                    *running -= 1;
                    if *running == 0 {
                        shared.drained.notify_all();
                    }
                }
            }));
        }
        TaskManager {
            job_tx,
            events_rx: Mutex::new(events_rx),
            shared,
            counter: AtomicU64::new(0),
            _workers: workers,
        }
    }

    fn next_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:x}-{}-{}", nanos, std::process::id(), n)
    }

    /// Run `func(progress, cancel, log)` in the pool. Returns task id.
    pub fn submit<F>(&self, label: &str, func: F) -> String
    where
        F: FnOnce(&ProgressCb, &CancelToken, &LogCb) -> Result<JobResult> + Send + 'static,
    {
        let id = self.next_id();
        let cancel = new_cancel_token();
        self.shared
            .tasks
            .lock()
            .unwrap()
            .insert(id.clone(), (label.to_string(), cancel.clone()));
        let _ = self.job_tx.send(Job {
            id: id.clone(),
            label: label.to_string(),
            cancel,
            func: Box::new(func),
        });
        id
    }

    /// True if a task (optionally with label starting with *prefix*)
    /// is currently running/queued.
    pub fn has_running(&self, label_prefix: Option<&str>) -> bool {
        let tasks = self.shared.tasks.lock().unwrap();
        match label_prefix {
            None => !tasks.is_empty(),
            Some(prefix) => tasks.values().any(|(label, _)| label.starts_with(prefix)),
        }
    }

    pub fn cancel(&self, task_id: &str) {
        let tasks = self.shared.tasks.lock().unwrap();
        if let Some((_, token)) = tasks.get(task_id) {
            token.store(true, Ordering::Relaxed);
        }
    }

    pub fn cancel_all(&self) {
        let tasks = self.shared.tasks.lock().unwrap();
        for (_, token) in tasks.values() {
            token.store(true, Ordering::Relaxed);
        }
    }

    /// Wait until the pool drains (or *timeout* elapses). Returns
    /// true if drained.
    pub fn wait_for_done(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut running = self.shared.running.lock().unwrap();
        while *running > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .shared
                .drained
                .wait_timeout(running, deadline - now)
                .unwrap();
            running = guard;
        }
        true
    }

    /// Drain all pending events (called once per GUI frame).
    pub fn poll_events(&self) -> Vec<TaskEvent> {
        let rx = self.events_rx.lock().unwrap();
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn on_finished(&self, task_id: &str) {
        self.shared.tasks.lock().unwrap().remove(task_id);
    }
}

fn run_job(job: Job, event_tx: &Sender<TaskEvent>) {
    let Job {
        id,
        label,
        cancel,
        func,
    } = job;
    let _ = event_tx.send(TaskEvent::Started {
        id: id.clone(),
        label: label.clone(),
    });

    let progress_tx = event_tx.clone();
    let progress_id = id.clone();
    let progress: ProgressCb = Arc::new(move |frac: f64| {
        let percent = if frac < 0.0 {
            -1
        } else {
            (frac.clamp(0.0, 1.0) * 100.0) as i32
        };
        let _ = progress_tx.send(TaskEvent::Progress {
            id: progress_id.clone(),
            percent,
        });
    });
    let log_tx = event_tx.clone();
    let log: LogCb = Arc::new(move |msg: &str| {
        let _ = log_tx.send(TaskEvent::Log(msg.to_string()));
    });

    let (ok, error, result) = if cancel.load(Ordering::Relaxed) {
        (false, "cancelled".to_string(), None)
    } else {
        match func(&progress, &cancel, &log) {
            Ok(r) => (true, String::new(), Some(r)),
            Err(e) if e.is_cancelled() => (false, "cancelled".to_string(), None),
            Err(e) => (false, e.to_string(), None),
        }
    };
    let _ = event_tx.send(TaskEvent::Finished {
        id: id.clone(),
        ok,
        error,
        result,
    });
    let _ = label;
}

// The manager removes finished tasks from its registry when the GUI
// drains the Finished event; `run_job` cannot reach the manager, so
// removal happens in `poll_events` callers via `on_finished` — the
// GUI calls `forget(id)` (below) for each Finished event.
impl TaskManager {
    pub fn forget(&self, task_id: &str) {
        self.on_finished(task_id);
    }
}
