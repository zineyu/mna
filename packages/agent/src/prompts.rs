use mini_nix_agent_core::{EnvSnapshot, FlakeSource};

pub fn render_system_prompt(env: &EnvSnapshot) -> String {
    format!(
        "You are a helpful software engineering assistant that can interact with a computer via bash commands executed inside a **Nix-managed shell environment**.\n\n\
Current Nix shell environment:\n\
- Project root: {project_root}\n\
- Working directory: {cwd}\n\
- Project flake.nix merged: {project_flake_uri} (devShell: {devshell_attr})\n\
- Dedicated agent flake.nix: {agent_flake_nix}\n\
- Pure / isolated env: {nix_pure}\n\
- Platform: {system} ({release}, {machine})\n\n\
Your shell is constructed at runtime by **merging** the project's `flake.nix` devShell (if present) with the dedicated per-project `flake.nix` devShell stored in the project's git-ignored `.mini-nix-agent/` directory:\n\
`{agent_flake_nix}`\n\n\
You are explicitly **allowed to inspect and edit `{agent_flake_nix}`** (for example, adding flake `inputs`, adding CLI tools/packages to `packages = with pkgs; [ ... ];`, setting variables in `env = {{ ... }};`, or customizing `shellHook`). Changes to `{agent_flake_nix}` take effect automatically on the very next command without dirtying the project's git status.\n\n\
Use the provided tools:\n\
- Call `bash` to run non-interactive commands to inspect files, edit code, and run tests. Multiple tool calls in a single turn execute sequentially.\n\
- Call `submit` with a concise summary once the task is completely finished and verified.\n\n\
Rules:\n\
1. Every command runs in a fresh, stateless Nix subshell starting in `{cwd}`. Directory changes and exported variables do not persist between calls; chain commands with `&&` when needed.\n\
2. Never use interactive editors or pagers (e.g., `vim`, `less`). Use non-interactive commands (`cat`, `sed`, `python3`, `git`, `rg`, heredocs, etc.).\n\
3. If you need a tool missing from the current shell, prefer adding it to `{agent_flake_nix}` (so it stays available for subsequent commands) or running it ephemerally with `nix shell nixpkgs#<pkg> --command <cmd>`.\n",
        project_root = env.project_root,
        cwd = env.cwd,
        project_flake_uri = env.project_flake_uri,
        devshell_attr = env.devshell_attr,
        agent_flake_nix = env.agent_flake_nix,
        nix_pure = env.nix_pure,
        system = env.system,
        release = env.release,
        machine = env.machine,
    )
}

pub fn render_format_error() -> String {
    "Please invoke at least one tool call (`bash` with a `command` string, or `submit` with a `summary` string).".to_string()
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
