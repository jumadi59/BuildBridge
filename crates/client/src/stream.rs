//! Live log streaming over WebSocket with automatic fallback to polling.

use crate::{ApiClient, ClientError, Result};
use futures_util::StreamExt;
use jbb_core::JobId;
use jbb_protocol::{API_PREFIX, EventView, JobView, StreamMessage};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{Connector, connect_async_tls_with_config};

/// The server pings every 25 s; silence for longer than this means a dead connection.
const IDLE_TIMEOUT: Duration = Duration::from_secs(70);

fn ws_err(e: impl std::fmt::Display) -> ClientError {
    ClientError::Transport(format!("websocket: {e}"))
}

/// A TLS connector that trusts only the pinned CA (none: the library default).
fn connector(ca_pem: Option<&str>) -> Result<Option<Connector>> {
    let Some(pem) = ca_pem else {
        return Ok(None);
    };
    let mut roots = rustls::RootCertStore::empty();
    for der in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        let der = der.map_err(|e| ClientError::InvalidInput(format!("invalid CA certificate: {e}")))?;
        roots
            .add(der)
            .map_err(|e| ClientError::InvalidInput(format!("invalid CA certificate: {e}")))?;
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(ws_err)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Connector::Rustls(Arc::new(config))))
}

impl ApiClient {
    fn stream_url(&self, id: JobId, after: u64) -> String {
        let base = if let Some(rest) = self.base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            format!("ws://{}", self.base.trim_start_matches("http://"))
        };
        format!("{base}{API_PREFIX}/jobs/{id}/stream?after={after}")
    }

    /// Streams events once. `Ok(true)` means the server sent `end` (job terminal).
    async fn stream_once(&self, id: JobId, after: &mut u64, on_event: &mut impl FnMut(&EventView)) -> Result<bool> {
        let mut request = self.stream_url(id, *after).into_client_request().map_err(ws_err)?;
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.token)).map_err(ws_err)?;
        request.headers_mut().insert("authorization", auth);
        let connector = connector(self.ca_pem.as_deref())?;
        let (mut socket, _) = tokio::time::timeout(
            Duration::from_secs(10),
            connect_async_tls_with_config(request, None, false, connector),
        )
        .await
        .map_err(|_| ws_err("connect timed out"))?
        .map_err(ws_err)?;

        loop {
            let next = tokio::time::timeout(IDLE_TIMEOUT, socket.next())
                .await
                .map_err(|_| ws_err("connection went silent"))?;
            match next {
                None | Some(Ok(Message::Close(_))) => return Ok(false),
                Some(Err(e)) => return Err(ws_err(e)),
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<StreamMessage>(&text) {
                    Ok(StreamMessage::Event(e)) => {
                        if e.seq > *after {
                            *after = e.seq;
                            on_event(&e);
                        }
                    }
                    Ok(StreamMessage::End { .. }) => return Ok(true),
                    Err(e) => return Err(ClientError::Unexpected(format!("bad stream message: {e}"))),
                },
                Some(Ok(_)) => {}
            }
        }
    }

    /// Follows a job's events live over WebSocket and returns the final job.
    /// If the WebSocket cannot be used or drops, it continues seamlessly by
    /// polling from the last event received.
    pub async fn follow_stream(
        &self,
        id: JobId,
        mut after: u64,
        poll: Duration,
        mut on_event: impl FnMut(&EventView),
    ) -> Result<JobView> {
        match self.stream_once(id, &mut after, &mut on_event).await {
            Ok(true) => return self.job(id).await,
            Err(e) if e.is_auth() => return Err(e),
            // Closed early or unavailable: continue by polling from `after`.
            Ok(false) | Err(_) => {}
        }
        self.follow_events(id, after, poll, &mut on_event).await
    }
}
