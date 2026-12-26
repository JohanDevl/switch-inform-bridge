//! Hardware-independent core of `switch-inform-bridge`.
//!
//! * [`codec`]: UniFi inform framing and crypto.
//! * [`backend`]: the [`backend::SwitchBackend`] trait drivers implement.
//! * [`models`]: impersonable UniFi models and the data-driven selection rule.
//! * [`poller`]: single read task + snapshot cache (reads never follow informs).
//! * [`control`]: port enable/disable orders from the controller (opt-in).
//! * [`payload`], [`response`], [`state`], [`agent`]: the inform side.

// The inform status object is a large `json!` literal.
#![recursion_limit = "256"]

pub mod agent;
pub mod backend;
pub mod codec;
pub mod control;
pub mod mac;
pub mod models;
pub mod payload;
pub mod poller;
pub mod response;
pub mod secret;
pub mod state;

#[cfg(test)]
mod test_vectors;

pub use backend::{
    BackendError, HardwareInfo, PortMedia, PortSpec, PortState, SwitchBackend, SwitchSnapshot,
    WriteCapabilities, WriteOutcome, WriteReport,
};
pub use mac::Mac;
pub use secret::{AuthKey, SecretString};
