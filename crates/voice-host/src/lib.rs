//! Headless bidirectional full-duplex voice host daemon (`rfa-voice-host`) implementing
//! `aura-voice-rpc/v1` over Unix Domain Sockets.
//!
//! Serves both [`rfa_protocol::voice_rpc::SessionMode::AgentWork`] (for `ramflux-agent-host`
//! E2EE PRX agent calls) and [`rfa_protocol::voice_rpc::SessionMode::CallTranslation`] (for
//! bidirectional simultaneous 1:1 call translation), plus [`rfa_protocol::voice_rpc::SessionMode::HybridCallAndAgent`],
//! over one shared single-instance model weight pool with strict fail-closed semantics.

pub mod runtime;
pub mod server;
pub mod session_agent;
pub mod session_call;

pub use runtime::{
    AgentWorkProviders, CallLaneProviders, LiveProviderFactory, VoiceBackendFactory,
    parse_lang_tag, problem_to_report,
};
pub use server::{VoiceHostConfig, VoiceHostHandle, VoiceHostServer};
