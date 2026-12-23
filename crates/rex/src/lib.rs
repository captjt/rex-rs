#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]

#[rustfmt::skip]
pub mod api;
pub mod blocks;
mod client;
pub mod data;
pub mod dnd;
pub mod endpoint;
pub mod error;
pub mod files;
pub mod layout;
pub mod method;
pub mod open;
mod terminal;
#[cfg(all(feature = "testing", unix))]
#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing;
mod transport;
pub mod tunnel;
pub mod wire;

pub use client::{
    BlockRef, CONTROL_SUBPROTOCOL, Carrier, Client, ClientBuilder, ClientInfo, Event, Events, Limits, RawResponse,
    Secret, Welcome, WelcomeClient,
};
pub use endpoint::Endpoint;
pub use error::{ApiError, CloseInfo, Error, ErrorCode, Result};
pub use method::{BlockMethod, Method};
pub use terminal::{InputPart, Terminal};
