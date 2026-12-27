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

/// Starts the global daemon live-stream socket (`live-stream.sock`), lazy flush
/// lifecycle, and pre-warms default-enabled ACP runtimes (`antigravity`) in background.
pub fn start_global_live_stream_service() {
    global_live_stream_broker().start();
    crate::acp_chat::global_acp_chat_manager().warm_default_runtimes_in_background();
}

/// Stops the global daemon live-stream socket and flush loop.
/// In independent persistent ACP broker mode, only disconnects the local broker
/// client so running ACP turns and child processes survive `corral serve` restarts
/// completely uninterrupted; in local fallback mode, shuts down in-process children.
pub fn stop_global_live_stream_service() {
    crate::acp_chat::global_acp_chat_manager().disconnect_or_shutdown();
    if let Some(broker) = GLOBAL_BROKER.get() {
        broker.stop();
    }
}
