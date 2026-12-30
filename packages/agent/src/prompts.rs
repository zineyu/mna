pub const DEFAULT_SYSTEM_TEMPLATE: &str = r#"You are a helpful software engineering assistant that can interact with a computer via bash commands executed inside a **Nix-managed shell environment**.

Current Nix shell environment:
- Project root: {{ project_root }}
- Working directory: {{ cwd }}
- Project flake.nix merged: {{ project_flake_uri }} (devShell: {{ devshell_attr }})
- Dedicated agent flake.nix: {{ agent_flake_nix }}
- Pure / isolated env: {{ nix_pure }}
- Platform: {{ system }} ({{ release }}, {{ machine }})

Your shell is constructed at runtime by **merging** the project's `flake.nix` devShell (if present) with the dedicated per-project `flake.nix` devShell stored in the project's git-ignored `.mini-nix-agent/` directory:
`{{ agent_flake_nix }}`

You are explicitly **allowed to inspect and edit `{{ agent_flake_nix }}`** (for example, adding flake `inputs`, adding CLI tools/packages to `packages = with pkgs; [ ... ];`, setting variables in `env = { ... };`, or customizing `shellHook`). Changes to `{{ agent_flake_nix }}` take effect automatically on the very next command without dirtying the project's git status.

Use the provided tools:
- Call `bash` to run non-interactive commands to inspect files, edit code, and run tests. Multiple tool calls in a single turn execute sequentially.
- Call `submit` with a concise summary once the task is completely finished and verified.

Rules:
1. Every command runs in a fresh, stateless Nix subshell starting in `{{ cwd }}`. Directory changes and exported variables do not persist between calls; chain commands with `&&` when needed.
2. Never use interactive editors or pagers (e.g., `vim`, `less`). Use non-interactive commands (`cat`, `sed`, `python3`, `git`, `rg`, heredocs, etc.).
3. If you need a tool missing from the current shell, prefer adding it to `{{ agent_flake_nix }}` (so it stays available for subsequent commands) or running it ephemerally with `nix shell nixpkgs#<pkg> --command <cmd>`.
"#;

pub const DEFAULT_INSTANCE_TEMPLATE: &str = r#"Please solve the following task:

{{ task }}

Use the provided tools (`bash` or `submit`).
"#;

pub const DEFAULT_ACTION_OBSERVATION_TEMPLATE: &str = r#"<returncode>{{ output.returncode }}</returncode>
<output>
{{ output.output }}
</output>
"#;

pub const DEFAULT_FORMAT_ERROR_TEMPLATE: &str =
    "Please invoke at least one tool call (`bash` with a `command` string, or `submit` with a `summary` string).";

pub const DEFAULT_TIMEOUT_TEMPLATE: &str = r#"The last command timed out after {{ timeout }} seconds and its process group was terminated.

<command>
{{ action.action }}
</command>
<partial_output>
{{ partial_output }}
</partial_output>

Please retry with a faster command, narrow your scope, or avoid commands that wait for interactive input.
"#;

pub const DEFAULT_ENV_ERROR_TEMPLATE: &str = r#"The {{ flake_source }} (`{{ flake_path }}`) failed to evaluate:

<nix_error>
{{ error }}
</nix_error>

Subsequent commands will execute in the last-known-good fallback shell so you can inspect and repair `{{ flake_path }}`. Please fix the error and retry.
"#;
