#![cfg(unix)]
#![allow(clippy::disallowed_methods)]
//! Unified Layr v2 CLI integration, scenario, and closed-vector cost contract test binary.
//!
//! Run a slice with nextest:
//!   cargo nextest run -p layr-cli --test it contracts::
//!   cargo nextest run -p layr-cli --test it caches::

mod contracts;
mod meta;
mod scenarios;
pub(crate) mod support;
