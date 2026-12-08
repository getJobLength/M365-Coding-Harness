//! Experimental, unofficial backend: talks to the same Substrate ChatHub
//! WebSocket the Microsoft 365 Copilot web app uses, with a session token
//! captured from your own signed-in browser.
//!
//! This is not a supported Microsoft API. The wire format is undocumented and
//! can change with any web app deploy; see the README before using it.

pub mod backend;
pub mod browser;
pub mod creds;
pub mod jwt;
pub mod listener;
pub mod models;
pub mod signalr;
pub mod store;

pub use backend::{SubstrateBackend, SubstrateOptions, flatten_request};
pub use creds::{CredError, Credentials};
pub use listener::{ListenerConfig, ListenerHooks, serve_token_listener};
pub use models::{DEFAULT_MODEL, ManualModel, ModelChoice, ModelStore};
pub use store::{SecretBackend, SecretStore};
