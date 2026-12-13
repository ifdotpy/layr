//! Tool-specific command selection and observations. Adapters only see
//! completed output and pinned inputs. They never execute a command.
mod rustc;
mod syntax;

pub use rustc::{Diagnostics, compare};
use std::path::Path;

pub struct Output {
    pub id: String,
    pub code: i32,
    pub log: String,
}

/// Request structured output on direct invocations. Keep explicit formats,
/// opaque check definitions and shell programs intact.
pub fn command(args: &[String]) -> Vec<String> {
    let mut args = args.to_vec();
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let head = &args[..end];
    let Some(name) = head.first().and_then(|a| Path::new(a).file_name()?.to_str()) else { return args };
    #[cfg(windows)]
    let name = name.to_ascii_lowercase();
    #[cfg(windows)]
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let has = |k: &str| head.iter().any(|a| a.split('=').next() == Some(k));
    // rustup consumes a leading +toolchain before dispatching to the tool.
    let first = 1 + usize::from(head.get(1).is_some_and(|s| s.starts_with('+')));
    let option = match name {
        "cargo"
            if head.get(first).is_some_and(|s| matches!(s.as_str(), "check" | "build" | "clippy"))
                && !has("--message-format") =>
        {
            Some((first + 1, "--message-format=json".into()))
        }
        "rustc" if !has("--error-format") && !has("--json") && !has("--color") => Some((first, "--error-format=json".into())),
        _ => None,
    };
    if let Some((at, value)) = option {
        args.insert(at, value);
    }
    args
}

#[cfg(test)]
mod tests {
    #[test]
    fn prefer_structured_formats_without_rewriting_shell_or_explicit_options() {
        let adapt = |cmd: &str| super::command(&cmd.split_whitespace().map(str::to_owned).collect::<Vec<_>>()).join(" ");
        assert_eq!(adapt("cargo check -q"), "cargo check --message-format=json -q");
        assert_eq!(adapt("cargo check --message-format short"), "cargo check --message-format short");
        assert_eq!(adapt("rustc file.rs"), "rustc --error-format=json file.rs");
        assert_eq!(adapt("rustc +stable file.rs"), "rustc +stable --error-format=json file.rs");
        assert_eq!(adapt("cargo +stable check"), "cargo +stable check --message-format=json");
        assert_eq!(adapt("cargo +stable check --message-format=json"), "cargo +stable check --message-format=json");
        #[cfg(windows)]
        assert_eq!(adapt("bin/CARGO.EXE check"), "bin/CARGO.EXE check --message-format=json");
        assert_eq!(adapt("sh -c cargo"), "sh -c cargo");
    }
}
