//! Pure-Rust high-availability remote service for Corral (zero Python / PyO3).
//!
//! Combines the Tokio WebSocket/UDS gateway (`gateway`), X25519 4-DH + ChaCha20-Poly1305
//! end-to-end encryption (`crypto`), `corral.v2` binary framing + `CR` raw-DEFLATE wire
//! protocol (`protocol`), persistent host/device state (`config`), live status tracking
//! (`status`), real-time terminal streaming (`terminal`), Server Push subscriptions (`push`),
//! RPC helpers (`rpc_helpers`), outbound relay client (`relay_client`), and direct
//! `corral-core` RPC worker (`worker`).

#[cfg(unix)]
pub mod acp_broker;
pub mod acp_chat;
pub mod command_receipts;
pub use corral_core::composer_completions;
pub mod config;
pub mod crypto;
pub mod gateway;
pub mod http_push;
pub mod live_stream;
pub mod media;
pub mod message_cache;
pub use corral_core::model_switch;
pub mod p2p;
pub mod plugin_rpc;
pub mod pq_crypto;
pub mod protocol;
pub mod push;
pub mod questions;
pub mod ratelimit;
pub mod relay_client;
pub mod rpc;
pub mod rpc_helpers;
pub mod status;
pub mod terminal;
pub mod worker;
