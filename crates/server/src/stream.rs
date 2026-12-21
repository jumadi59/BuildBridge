//! Live job log stream over WebSocket (`GET /jobs/{id}/stream?after=N`).
//!
//! Replays stored events after `after`, then pushes new ones as they are
//! committed (woken by the database change notifier, with a polling fallback),
//! and finishes with an `end` message once the job is terminal. Slow clients
//! cannot make the server buffer: events are read from SQLite in small pages and
//! sent one at a time.

use crate::AppState;
use crate::auth::AuthedClient;
use crate::error::{ApiError, ApiResult};
use axum::Extension;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use jbb_core::{ClientId, ErrorCode, JobId};
use jbb_protocol::{EventView, StreamMessage};
use serde::Deserialize;
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

const PAGE: u32 = 200;
const FALLBACK_POLL: Duration = Duration::from_secs(2);
const PING_EVERY: Duration = Duration::from_secs(25);

#[derive(Deserialize)]
pub struct StreamQuery {
    after: Option<u64>,
}

pub async fn stream(
    State(st): State<AppState>,
    Extension(AuthedClient(client)): Extension<AuthedClient>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let id: JobId = id.parse().map_err(|_| ApiError::invalid("invalid job id"))?;
    let permit = st.stream_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Conflict,
            "too many open log streams; use polling or retry shortly",
        )
    })?;
    let after = q.after.unwrap_or(0);
    Ok(ws.on_upgrade(move |socket| run(st, client.id, id, after, socket, permit)))
}

async fn send(socket: &mut WebSocket, msg: &StreamMessage) -> bool {
    match serde_json::to_string(msg) {
        Ok(text) => socket.send(Message::text(text)).await.is_ok(),
        Err(_) => false,
    }
}

async fn run(
    st: AppState,
    client: ClientId,
    id: JobId,
    mut after: u64,
    mut socket: WebSocket,
    _permit: OwnedSemaphorePermit,
) {
    let db = st.orchestrator.db().clone();
    let mut changes = db.subscribe_changes();
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        // Mark everything up to now as seen *before* reading, so a commit that
        // lands between the read and the wait still wakes us.
        changes.borrow_and_update();
        // Sampled before the reads below: if no deployment task runs now, every
        // event it wrote has already been flushed.
        let idle = !st.orchestrator.is_deploying(id);
        // Read the job first: if it is terminal here, all its events are stored.
        let Ok(job) = db.get_job(id).await else { break };
        // Access can be revoked while the stream is open.
        if !matches!(db.has_access(client, &job.project_id).await, Ok(true)) {
            break;
        }
        let Ok(rows) = db.list_events(id, after, PAGE).await else {
            break;
        };
        let full_page = rows.len() == PAGE as usize;
        for e in rows {
            after = e.seq;
            let msg = StreamMessage::Event(EventView {
                job_id: e.job_id,
                seq: e.seq,
                time: e.time,
                kind: e.kind,
                stage: e.stage,
                level: e.level,
                message: e.message,
            });
            if !send(&mut socket, &msg).await {
                return;
            }
        }
        if full_page {
            continue;
        }
        if job.state.is_terminal() || (idle && job.state.is_deployment_phase()) {
            let _ = send(
                &mut socket,
                &StreamMessage::End {
                    state: job.state,
                    last_seq: after,
                },
            )
            .await;
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 1000,
                    reason: "done".into(),
                })))
                .await;
            return;
        }
        tokio::select! {
            _ = changes.changed() => {}
            () = tokio::time::sleep(FALLBACK_POLL) => {}
            _ = ping.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return;
                }
            }
            () = st.shutdown.cancelled() => {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame { code: 1001, reason: "server shutting down".into() })))
                    .await;
                return;
            }
            incoming = socket.recv() => match incoming {
                // The client only listens; any close or error ends the stream.
                None | Some(Err(_) | Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    }
}
