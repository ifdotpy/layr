//! Unified Layr v2 CLI integration & scenario test binary.
//!
//! Run a slice with nextest:
//!   cargo nextest run -p layr-cli --test it caches::

pub(crate) mod support;
mod costs;
mod meta;
mod scenarios;
