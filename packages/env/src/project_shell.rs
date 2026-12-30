use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_FLAKE_NIX: &str = include_str!("../../../nix/default-flake.nix");

pub fn canonicalize_lossy(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn default_agent_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("MINI_NIX_AGENT_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("mini-nix-agent");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".config").join("mini-nix-agent");
        }
    }
    PathBuf::from(".mini-nix-agent")
}

/// Detect the git repository root containing `cwd`.
/// Returns `(project_root, is_git_project)`.
pub fn detect_project_root(cwd: &Path) -> (PathBuf, bool) {
    let resolved_cwd = canonicalize_lossy(cwd);
    let output = Command::new("git")
        .arg("-C")
        .arg(&resolved_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output();

    if let Ok(out) = output {
        if out.status.success() {
            let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !root.is_empty() {
                return (canonicalize_lossy(Path::new(&root)), true);
            }
        }
    }

    (resolved_cwd, false)
}

fn fnv1a_64(input: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET_BASIS;
    for &byte in input {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

pub fn project_slug_and_hash(project_root: &Path) -> String {
    let canonical = canonicalize_lossy(project_root);
    let raw_name = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project");

    let mut slug = String::new();
    for ch in raw_name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '-' || lower == '_' {
            slug.push(lower);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "project" } else { slug };

    let hash = fnv1a_64(canonical.to_string_lossy().as_bytes()) & 0xffff_ffff;
    format!("{slug}-{hash:08x}")
}

pub fn project_flake_dir(agent_dir: &Path, project_root: &Path) -> PathBuf {
    agent_dir
        .join("projects")
        .join(project_slug_and_hash(project_root))
}

pub fn project_flake_path(agent_dir: &Path, project_root: &Path) -> PathBuf {
    project_flake_dir(agent_dir, project_root).join("flake.nix")
}

/// Ensure the dedicated per-project `flake.nix` exists.
/// Returns `Ok(true)` if the file was created or reset, `Ok(false)` if preserved.
pub fn ensure_project_flake_file(
    flake_path: &Path,
    project_root: &Path,
    reset: bool,
) -> std::io::Result<bool> {
    if flake_path.exists() && !reset {
        return Ok(false);
    }
    if let Some(parent) = flake_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let content = format!(
        "# Dedicated Nix flake for mini-nix-agent\n\
         # Project root: {}\n\
         # You may edit this flake.nix to add inputs, packages, env vars, or shellHook commands.\n\
         # Changes take effect automatically on the next shell command.\n\n\
         {}",
        project_root.display(),
        DEFAULT_FLAKE_NIX
    );
    std::fs::write(flake_path, content)?;
    Ok(true)
}
