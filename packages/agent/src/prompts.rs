use std::fmt::Write as _;

use mna_core::{EnvSnapshot, FlakeSource};
use mna_tools::CliToolRegistry;

pub fn render_system_prompt(env: &EnvSnapshot) -> String {
    let mut cli_section = String::new();
    for spec in CliToolRegistry::with_builtins().specs() {
        let _ = writeln!(cli_section, "- `{}`: {}", spec.name, spec.description);
    }

    format!(
        "You are a helpful software engineering assistant that interacts with a computer through a single `shell` tool executed inside a **Nix-managed shell environment**.\n\n\
Current Nix shell environment:\n\
- Project root: {project_root}\n\
- Working directory: {cwd}\n\
- Project flake.nix merged: {project_flake_uri} (devShell: {devshell_attr})\n\
- Dedicated agent flake.nix: {agent_flake_nix}\n\
- Pure / isolated env: {nix_pure}\n\
- Platform: {system} ({release}, {machine})\n\n\
Your shell is constructed at runtime by **merging** the project's `flake.nix` devShell (if present) with the dedicated per-project `flake.nix` devShell stored in the project's git-ignored `.mna/` directory:\n\
`{agent_flake_nix}`\n\n\
You are explicitly **allowed to inspect and edit `{agent_flake_nix}`** (for example, adding flake `inputs`, adding CLI tools/packages to `packages = with pkgs; [ ... ];`, setting variables in `env = {{ ... }};`, or customizing `shellHook`). Changes to `{agent_flake_nix}` take effect automatically on the very next command without dirtying the project's git status.\n\n\
Only one tool is exposed to you:\n\
- `shell`: run non-interactive commands and pipelines to inspect files, edit code, run tests, and invoke the built-in agent CLIs. Multiple `shell` calls in a single turn execute sequentially.\n\n\
Built-in Unix-style CLI tools available on `PATH` inside `shell`:\n\
{cli_section}\n\
CLI convention (applies to every built-in CLI tool):\n\
- Supports **JSON input** via piped `stdin` or `--json <JSON>` (composable with flags).\n\
- Emits **JSON output** on `stdout` (`--pretty` for indented output) and structured JSON errors on `stderr` with non-zero exit code.\n\
- Supports **Unix piping** (`|`) so tools compose cleanly with each other and with `jq`, `python3`, etc.\n\
- Supports **`--help`** for usage, schemas, and examples.\n\n\
Examples:\n\
- Inspect available CLIs: `mna-tools | jq -r '.tools[].name'`\n\
- Inspect environment info: `echo '{{\"fields\":[\"project_root\",\"agent_flake_nix\"]}}' | mna-env`\n\
- Finish the task: `mna-submit --summary \"<concise summary>\"` or `echo '{{\"summary\":\"<concise summary>\"}}' | mna-submit`\n\n\
Rules:\n\
1. Every command runs in a fresh, stateless Nix subshell starting in `{cwd}`. Directory changes and exported variables do not persist between calls; chain commands with `&&` or `|` when needed.\n\
2. Never use interactive editors or pagers (e.g., `vim`, `less`). Use non-interactive commands (`cat`, `sed`, `python3`, `git`, `rg`, heredocs, etc.).\n\
3. If you need a tool missing from the current shell, prefer adding it to `{agent_flake_nix}` (so it stays available for subsequent commands) or running it ephemerally with `nix shell nixpkgs#<pkg> --command <cmd>`.\n\
4. Once all changes are complete and verified, run `mna-submit` inside `shell` with a concise summary.\n",
        project_root = env.project_root,
        cwd = env.cwd,
        project_flake_uri = env.project_flake_uri,
        devshell_attr = env.devshell_attr,
        agent_flake_nix = env.agent_flake_nix,
        nix_pure = env.nix_pure,
        system = env.system,
        release = env.release,
        machine = env.machine,
        cli_section = cli_section,
    )
}

pub fn render_format_error() -> String {
    "Please invoke the `shell` tool with a non-empty `command` string. When the task is finished and verified, run `mna-submit --summary \"...\"` (or pipe JSON to `mna-submit`) inside `shell`.".to_string()
}

pub fn render_timeout_error(command: &str, timeout_secs: u64, partial_output: &str) -> String {
    format!(
        "The last command timed out after {timeout_secs} seconds and its process group was terminated.\n\n\
<command>\n{command}\n</command>\n\
<partial_output>\n{partial_output}\n</partial_output>\n\n\
Please retry with a faster command, narrow your scope, or avoid commands that wait for interactive input.\n"
    )
}

pub fn render_env_build_error(source: FlakeSource, flake_path: &str, error: &str) -> String {
    format!(
        "The {flake_source} (`{flake_path}`) failed to evaluate:\n\n\
<nix_error>\n{error}\n</nix_error>\n\n\
Subsequent commands will execute in the last-known-good fallback shell so you can inspect and repair `{flake_path}`. Please fix the error and retry.\n",
        flake_source = source.as_str(),
    )
}
