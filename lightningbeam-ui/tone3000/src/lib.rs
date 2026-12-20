//! Minimal client for the TONE3000 API (v1), covering what Lightningbeam needs:
//!
//! * OAuth 2.0 + PKCE sign-in with a loopback redirect (public client, no secret)
//! * the "Select tone" browse flow and the bounded list endpoints
//!   (trending, latest, favorited, downloaded)
//! * downloading a NAM model a user has asked for
//!
//! It deliberately has no UI and no knowledge of Lightningbeam's project format.
//! Blocking calls are meant to run on a worker thread.
//!
//! Terms reminder (https://www.tone3000.com/api/terms): never bulk-download or
//! pre-cache the catalog, never bundle or redistribute tones, keep creator and
//! license information attached to anything shown or stored.

pub mod branding;
mod client;
mod error;
mod oauth;
mod pkce;
mod store;
mod types;

pub use client::{Client, SignIn};
pub use error::{Error, Result};
pub use oauth::{authorize_url, parse_callback, Callback, Config, LoopbackServer, Prompt, SelectOptions};
pub use pkce::{code_challenge, new_pkce, random_state, Pkce};
pub use store::{default_token_path, TokenStore, Tokens};
pub use types::{CachedModelInfo, EmbeddedUser, Model, Page, Tone};
