use std::ffi::OsString;
use std::io::{self, Write};

use mna_tools::{dispatch_argv0, print_unknown_tool_error, CliToolRegistry};

fn print_usage() {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "mna-tool — multicall dispatcher for mna shell CLIs");
    let _ = writeln!(out);
    let _ = writeln!(out, "Usage: mna-tool <tool-name> [args...]");
    let _ = writeln!(out, "   or: <tool-name> [args...]  (via symlink)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Available tools (all support JSON I/O, pipes, and --help):"
    );
    for spec in CliToolRegistry::with_builtins().specs() {
        let _ = writeln!(out, "  {:<14} {}", spec.name, spec.description);
    }
    let _ = out.flush();
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = dispatch_argv0(&args) {
        std::process::exit(code);
    }

    let Some(sub) = args.get(1) else {
        print_usage();
        std::process::exit(0);
    };
    let Some(name) = sub.to_str() else {
        print_unknown_tool_error(&sub.to_string_lossy());
        std::process::exit(2);
    };
    if matches!(name, "--help" | "-h" | "help") {
        print_usage();
        std::process::exit(0);
    }

    let mut tool_args = Vec::with_capacity(args.len().saturating_sub(1));
    tool_args.push(OsString::from(name));
    tool_args.extend(args.iter().skip(2).cloned());
    if let Some(code) = CliToolRegistry::with_builtins().dispatch(name, &tool_args) {
        std::process::exit(code);
    }
    print_unknown_tool_error(name);
    std::process::exit(2);
}
