#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

# Finding 3: the proc macro emits its expansion cwd into a binary of the generating package.
cargo_fixture
printf '[dependencies]\nstamp = { path = "stamp" }\n' >> Cargo.toml
mkdir -p stamp/src src/bin
cat > stamp/Cargo.toml <<'TOML'
[package]
name = "stamp"
version = "0.1.0"
edition = "2021"

[lib]
proc-macro = true
TOML
cat > stamp/src/lib.rs <<'RS'
use proc_macro::{Literal, TokenStream, TokenTree};

#[proc_macro]
pub fn cwd(_: TokenStream) -> TokenStream {
    let dir = std::env::current_dir().unwrap();
    TokenTree::Literal(Literal::string(dir.to_str().unwrap())).into()
}
RS
echo 'fn main() { println!("{}", stamp::cwd!()); }' > src/main.rs
cat > build.rs <<'RS'
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("tag"), "tag").unwrap();
}
RS
echo 'fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/tag"))); }' > src/bin/generated.rs
start_project
build_bins
eq "donor executable prints the donor cwd" "$PWD" "$(target/debug/demo)"
l save --overlays -q
l line new topic main >/dev/null
cd "$P/topic"
build_bins
eq "proc-macro expansion uses the destination cwd" "$PWD" "$(target/debug/demo)"
finish
