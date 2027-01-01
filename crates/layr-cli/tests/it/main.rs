#![cfg(unix)]
#![allow(clippy::disallowed_methods)]
//! Unified Layr v2 CLI integration & scenario test binary.
//!
//! Run a slice with nextest:
//!   cargo nextest run -p layr-cli --test it caches::

mod costs;
mod costs_net;
mod meta;
mod scenarios;
pub(crate) mod support;
