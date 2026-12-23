//! Daemon singleton wrapper around the shared `corral_core::live_stream::LiveStreamBroker`.

use std::sync::{Arc, OnceLock};

pub use corral_core::live_stream::*;

static GLOBAL_BROKER: OnceLock<Arc<LiveStreamBroker>> = OnceLock::new();

pub fn global_live_stream_broker() -> &'static Arc<LiveStreamBroker> {
    GLOBAL_BROKER.get_or_init(|| {
        LiveStreamBroker::new(LiveStreamBrokerConfig {
            emit_event: Arc::new(|canonical_key, payload| {
                crate::push::broadcast_global_stream_event(canonical_key, payload);
            }),
            on_turn_activity: Some(Arc::new(|canonical_key| {
                crate::push::notify_global_session_activity(canonical_key);
            })),
            after_seq_provider: Some(Arc::new(|canonical_key| {
                crate::push::latest_watched_seq_for_canonical(canonical_key)
            })),
            opencode_resolver: None,
            socket_path: None,
            enable_socket: true,
            enable_opencode_sse: true,
            flush_interval: FLUSH_INTERVAL,
            complete_grace: COMPLETE_GRACE,
            idle_draft: IDLE_DRAFT_TIMEOUT,
            max_draft_bytes: MAX_DRAFT_BYTES,
        })
    })
}

/// Starts the global daemon live-stream socket (`live-stream.sock`) and lazy flush lifecycle.
pub fn start_global_live_stream_service() {
    global_live_stream_broker().start();
}

/// Stops the global daemon live-stream socket, flush loop, and OpenCode SSE observer cleanly.
pub fn stop_global_live_stream_service() {
    if let Some(broker) = GLOBAL_BROKER.get() {
        broker.stop();
    }
}
