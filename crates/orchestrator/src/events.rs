//! Bounded, batched event/log pipeline.
//!
//! Adapters and the subprocess runner write through an [`EventSink`] into a
//! fixed-capacity channel, so a slow database applies backpressure instead of
//! growing memory. A single writer task persists events in batches.

use jbb_core::{JobId, JobState, LogLevel};
use jbb_database::{Db, NewEvent};
use jbb_security::{Redactor, sanitize_line};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug)]
pub struct SinkLimits {
    /// Channel capacity (messages); bounds memory held between producer and DB.
    pub channel_capacity: usize,
    /// Max stored bytes per log line (longer lines are truncated).
    pub max_line_bytes: usize,
    /// Max log events stored per job; further lines are dropped (and counted).
    pub max_events: u64,
    /// Max events written per DB transaction.
    pub batch_size: usize,
}

impl Default for SinkLimits {
    fn default() -> Self {
        Self {
            channel_capacity: 256,
            max_line_bytes: 4096,
            max_events: 500_000,
            batch_size: 128,
        }
    }
}

enum Msg {
    Event(NewEvent),
    Flush(oneshot::Sender<()>),
    Close,
}

struct Shared {
    stored: AtomicU64,
    dropped: AtomicU64,
    limit_notice_sent: AtomicBool,
}

/// Cheap-to-clone producer handle bound to a job and a stage.
#[derive(Clone)]
pub struct EventSink {
    tx: mpsc::Sender<Msg>,
    stage: JobState,
    redactor: Arc<Redactor>,
    limits: SinkLimits,
    shared: Arc<Shared>,
}

/// Owns the writer task; call [`EventWriter::finish`] to drain and stop it.
pub struct EventWriter {
    tx: mpsc::Sender<Msg>,
    handle: JoinHandle<()>,
    shared: Arc<Shared>,
}

impl EventSink {
    pub fn spawn(db: Db, job_id: JobId, redactor: Arc<Redactor>, limits: SinkLimits) -> (EventSink, EventWriter) {
        let (tx, mut rx) = mpsc::channel::<Msg>(limits.channel_capacity.max(1));
        let shared = Arc::new(Shared {
            stored: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            limit_notice_sent: AtomicBool::new(false),
        });
        let batch_size = limits.batch_size.max(1);
        let handle = tokio::spawn(async move {
            let mut msgs: Vec<Msg> = Vec::with_capacity(batch_size);
            let mut close = false;
            while !close {
                if rx.recv_many(&mut msgs, batch_size).await == 0 {
                    break;
                }
                let mut events = Vec::with_capacity(msgs.len());
                let mut flushes = Vec::new();
                for m in msgs.drain(..) {
                    match m {
                        Msg::Event(e) => events.push(e),
                        Msg::Flush(ack) => flushes.push(ack),
                        Msg::Close => close = true,
                    }
                }
                if !events.is_empty()
                    && let Err(err) = db.append_events(job_id, &events).await
                {
                    tracing::error!(%job_id, error = %err, "failed to persist job events");
                }
                for ack in flushes {
                    let _ = ack.send(());
                }
            }
        });
        let sink = EventSink {
            tx: tx.clone(),
            stage: JobState::Created,
            redactor,
            limits,
            shared: Arc::clone(&shared),
        };
        (sink, EventWriter { tx, handle, shared })
    }

    /// A sink that tags events with `stage`.
    pub fn with_stage(&self, stage: JobState) -> EventSink {
        EventSink { stage, ..self.clone() }
    }

    pub fn max_line_bytes(&self) -> usize {
        self.limits.max_line_bytes
    }

    /// Extra bytes a line reader keeps beyond [`EventSink::max_line_bytes`]: the longest masked value. A line is
    /// redacted whole before it is cut to the limit, so a secret that straddles the limit is never half shown.
    pub fn redaction_holdback(&self) -> usize {
        self.redactor.max_secret_len()
    }

    /// The line with every known secret (and derived form) masked.
    pub fn redact(&self, line: &str) -> String {
        self.redactor.redact(line).into_owned()
    }

    /// Sanitizes, redacts and enqueues one log line. Awaits when the channel is
    /// full (backpressure). Never fails: events are best effort once a job is
    /// being torn down.
    pub async fn log(&self, level: LogLevel, message: &str) {
        let stored = self.shared.stored.fetch_add(1, Ordering::Relaxed);
        if stored >= self.limits.max_events {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            if !self.shared.limit_notice_sent.swap(true, Ordering::Relaxed) {
                let notice = format!(
                    "Log limit of {} events reached; further output is dropped",
                    self.limits.max_events
                );
                let _ = self
                    .tx
                    .send(Msg::Event(NewEvent::log(self.stage, LogLevel::Warn, notice)))
                    .await;
            }
            return;
        }
        let redacted = self.redactor.redact(message);
        let line = sanitize_line(&redacted, self.limits.max_line_bytes);
        let _ = self.tx.send(Msg::Event(NewEvent::log(self.stage, level, line))).await;
    }

    pub async fn info(&self, message: &str) {
        self.log(LogLevel::Info, message).await;
    }

    pub async fn warn(&self, message: &str) {
        self.log(LogLevel::Warn, message).await;
    }

    pub async fn error(&self, message: &str) {
        self.log(LogLevel::Error, message).await;
    }

    /// Waits until everything enqueued so far is persisted. Used to keep log
    /// lines ordered before the next stage transition event.
    pub async fn flush(&self) {
        let (ack, done) = oneshot::channel();
        if self.tx.send(Msg::Flush(ack)).await.is_ok() {
            let _ = done.await;
        }
    }
}

impl EventWriter {
    /// Number of log lines dropped because of the per-job limit.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Drains pending events and stops the writer task.
    pub async fn finish(self) {
        let _ = self.tx.send(Msg::Close).await;
        let _ = self.handle.await;
    }
}
