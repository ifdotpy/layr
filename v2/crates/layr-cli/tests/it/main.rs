//! Unified Layr v2 CLI integration & scenario test binary.
//!
//! Run a slice with nextest:
//!   cargo nextest run --manifest-path v2/Cargo.toml -p layr-cli --test it caches::

pub(crate) mod support;
mod meta;
mod scenarios;
