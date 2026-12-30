use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

pub const DEFAULT_FLAKE_NIX: &str = include_str!("../../../nix/default-flake.nix");
pub const AGENT_FLAKE_DIR_NAME: &str = ".mini-nix-agent";
pub const NO_DEVSHELL_SENTINEL: &str = "__MNA_NO_DEVSHELL__";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNixShell {
    pub exec_cwd: PathBuf,
    pub project_root: PathBuf,
    pub is_git_project: bool,
    pub agent_flake_nix: PathBuf,
    pub agent_flake_uri: String,
    pub project_flake_uri: Option<String>,
    pub project_flake_dir: Option<PathBuf>,
    pub devshell_attr: Option<String>,
}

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

pub async fn detect_project_root_async(cwd: &Path) -> (PathBuf, bool) {
    let resolved_cwd = canonicalize_lossy(cwd);
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(&resolved_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .await;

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

pub fn is_git_tracked(dir: &Path, filename: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "--error-unmatch", filename])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub async fn is_git_tracked_async(dir: &Path, filename: &str) -> bool {
    tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "--error-unmatch", filename])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

pub fn resolve_local_flake_uri(dir: &Path) -> String {
    let resolved = canonicalize_lossy(dir);
    let encoded = percent_encode_uri_path(&resolved);
    if is_git_tracked(&resolved, "flake.nix") {
        format!("git+file://{encoded}")
    } else {
        format!("path:{encoded}")
    }
}

pub async fn resolve_local_flake_uri_async(dir: &Path) -> String {
    let resolved = canonicalize_lossy(dir);
    let encoded = percent_encode_uri_path(&resolved);
    if is_git_tracked_async(&resolved, "flake.nix").await {
        format!("git+file://{encoded}")
    } else {
        format!("path:{encoded}")
    }
}

pub fn flake_dir_uri(flake_nix: &Path) -> String {
    let dir = flake_nix.parent().unwrap_or_else(|| Path::new("."));
    let resolved = canonicalize_lossy(dir);
    format!("path:{}", percent_encode_uri_path(&resolved))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn fingerprint_128_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(*part);
    }
    let digest = hasher.finalize();
    hex_encode(&digest[..16])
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

    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hash_hex = hex_encode(&digest[..4]);
    format!("{slug}-{hash_hex}")
}

pub fn project_flake_dir(project_root: &Path) -> PathBuf {
    canonicalize_lossy(project_root).join(AGENT_FLAKE_DIR_NAME)
}

pub fn project_flake_path(project_root: &Path) -> PathBuf {
    project_flake_dir(project_root).join("flake.nix")
}

/// Resolve the cache directory for materialized `dev-env` scripts.
/// Keeps cache files outside `.mini-nix-agent/` so `path:` flake evaluation stays clean.
pub fn project_cache_dir(agent_dir: &Path, project_root: &Path) -> PathBuf {
    agent_dir
        .join("cache")
        .join(project_slug_and_hash(project_root))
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
        if parent.file_name().and_then(|n| n.to_str()) == Some(AGENT_FLAKE_DIR_NAME) {
            let gitignore = parent.join(".gitignore");
            if !gitignore.exists() {
                std::fs::write(gitignore, "*\n")?;
            }
        }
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

/// Percent-encode a filesystem path for safe use in `path:` and `git+file://` URIs.
pub fn percent_encode_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/');
        if safe {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Format a Rust string as a safe Nix double-quoted string literal.
pub fn nix_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' if chars.peek() == Some(&'{') => {
                out.push_str("\\${");
                chars.next();
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Build a Nix expression that selects a single flake's devShell without pulling in
/// an extra `nixpkgs` evaluation.
pub fn build_flake_shell_expr(
    flake_uri: &str,
    devshell_attr: Option<&str>,
    missing_sentinel: Option<&str>,
) -> String {
    let uri_lit = nix_string_literal(flake_uri);
    let attr_expr = match devshell_attr.filter(|a| !a.is_empty()) {
        Some(attr) => nix_string_literal(attr),
        None => "null".to_string(),
    };
    let missing_lit = nix_string_literal(
        missing_sentinel.unwrap_or("Flake does not define devShells.${system}.default"),
    );

    format!(
        r#"let
  system = builtins.currentSystem;
  fl = builtins.getFlake {uri_lit};
  ds = fl.devShells.${{system}} or {{}};
  attr = {attr_expr};
  shell =
    if attr != null && builtins.hasAttr attr ds then ds.${{attr}}
    else if builtins.hasAttr "default" ds then ds.default
    else if fl ? devShell && builtins.hasAttr system fl.devShell then fl.devShell.${{system}}
    else null;
in
  if shell == null then throw {missing_lit} else shell"#
    )
}

pub fn describe_merge_strategy(resolved: &ResolvedNixShell) -> String {
    let agent_expr = build_flake_shell_expr(&resolved.agent_flake_uri, None, None);
    match resolved.project_flake_uri.as_deref() {
        Some(proj_uri) => {
            let proj_expr = build_flake_shell_expr(
                proj_uri,
                resolved.devshell_attr.as_deref(),
                Some(NO_DEVSHELL_SENTINEL),
            );
            format!(
                "# Merge strategy: nix print-dev-env --json (per-flake cached)\n\
                 # Project flake:\n{proj_expr}\n\n\
                 # Agent flake:\n{agent_expr}"
            )
        }
        None => format!(
            "# Merge strategy: nix print-dev-env --json (standalone agent flake)\n{agent_expr}"
        ),
    }
}
