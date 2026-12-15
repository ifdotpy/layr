<!-- GENERATED from v2/crates/layr-cache/src/adapters/*/adapter.toml — do not edit by hand. -->
<!-- Update with: UPDATE_EXPECT=1 cargo test --manifest-path v2/Cargo.toml -p layr-cache adapters::registry -->

# Supported Layr v2 Build-Cache Adapters

Directory hierarchy under `v2/crates/layr-cache/src/adapters/<id>/` is the single source of truth.
Version bounds: `from` is inclusive (`>=`), `until` is exclusive (`<`), `except` lists exact denied versions.

| Adapter | Aliases | Operation | Program | From | Until | Except | L0 Format Corpus |
|---|---|---|---|---|---|---|---|
| `cargo` (Cargo / rustc) | `cargo`, `rust` | `relocate` | `cargo` | `1.85.0` | — | — | `1.100-build-dir`, `1.85-classic`, `future-unknown` |
| `cargo` (Cargo / rustc) | `cargo`, `rust` | `sweep` | `cargo` | `1.100.0` | — | — | `1.100-build-dir`, `1.85-classic`, `future-unknown` |
| `exec` (Executable-hashed tools (clang, rustc, python, tsc)) | `clang`, `clang++`, `cc`, `c++`, `gcc`, `g++`, `python`, `python3`, `vpython3`, `rustc`, `tsc`, `autoninja`, `gclient` | `identity` | `apple-clang` | `16.0.0` | — | — | `basic` |
| `exec` (Executable-hashed tools (clang, rustc, python, tsc)) | `clang`, `clang++`, `cc`, `c++`, `gcc`, `g++`, `python`, `python3`, `vpython3`, `rustc`, `tsc`, `autoninja`, `gclient` | `identity` | `clang` | `18.0.0` | — | — | `basic` |
| `ninja` (Ninja / GN / Siso) | `ninja`, `gn`, `siso` | `relocate` | `ninja` | `1.11.0` | — | — | `future-unknown`, `v3`, `v4` |
| `node` (Node / pnpm / npm / yarn / bun) | `npm`, `pnpm`, `yarn`, `bun`, `node` | `relocate` | `pnpm` | `12.15.0` | — | — | `future-unknown`, `npm-10`, `pnpm-12` |
| `node` (Node / pnpm / npm / yarn / bun) | `npm`, `pnpm`, `yarn`, `bun`, `node` | `relocate` | `npm` | `10.5.1` | — | — | `future-unknown`, `npm-10`, `pnpm-12` |
