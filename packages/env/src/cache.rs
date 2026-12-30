use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use mini_nix_agent_core::{EnvHealth, FlakeSource};

use crate::dev_env::{validate_dev_env_json_store_paths, DevEnvJson};
use crate::flake::{fingerprint_128_hex, ResolvedNixShell, AGENT_FLAKE_DIR_NAME};
use crate::process::BoundedByteBuffer;

pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".jj",
    AGENT_FLAKE_DIR_NAME,
    ".devenv",
    ".direnv",
    "target",
    "node_modules",
    "result",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    "dist",
    "build",
    ".mypy_cache",
    ".pytest_cache",
];

#[derive(Debug, Clone)]
pub(crate) enum CachedProjectEnv {
    Absent,
    Present(DevEnvJson),
}

#[derive(Debug, Clone)]
pub struct MaterializedShell {
    pub fingerprint: String,
    pub dev_env_script: PathBuf,
    pub bash_bin: PathBuf,
    pub resolved: ResolvedNixShell,
    pub merge_expr: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) enum HealthState {
    #[default]
    Healthy,
    Degraded {
        failed_fp: String,
        source: FlakeSource,
        flake_path: String,
        error: String,
    },
}

#[derive(Debug, Default)]
pub(crate) struct EnvCacheState {
    pub(crate) project_cache: Option<(String, Option<DevEnvJson>)>,
    pub(crate) agent_cache: Option<(String, DevEnvJson)>,
    pub(crate) lkg: Option<MaterializedShell>,
    pub(crate) bootstrap_lkg: Option<MaterializedShell>,
    pub(crate) health: HealthState,
    pub(crate) materialize_count: usize,
    pub(crate) project_materialize_count: usize,
    pub(crate) agent_materialize_count: usize,
}

impl EnvCacheState {
    pub(crate) fn to_env_health(&self) -> EnvHealth {
        match &self.health {
            HealthState::Healthy => EnvHealth::Healthy,
            HealthState::Degraded {
                source,
                flake_path,
                error,
                ..
            } => EnvHealth::Degraded {
                source: *source,
                flake_path: flake_path.clone(),
                error: error.clone(),
            },
        }
    }
}

pub(crate) fn atomic_write_file(dest: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content)?;
    tmp.flush()?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

pub(crate) fn read_file_capped(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    if max_bytes == 0 || bytes.len() <= max_bytes {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        let mut buf = BoundedByteBuffer::new(max_bytes);
        buf.push(&bytes);
        buf.finish().0
    }
}

pub(crate) fn load_cached_json(path: &Path) -> Option<DevEnvJson> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: DevEnvJson = serde_json::from_str(&raw).ok()?;
    if !validate_dev_env_json_store_paths(&parsed) {
        return None;
    }
    Some(parsed)
}

pub(crate) fn load_cached_project_json(path: &Path) -> Option<CachedProjectEnv> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: Option<DevEnvJson> = serde_json::from_str(&raw).ok()?;
    match parsed {
        Some(env) => {
            if !validate_dev_env_json_store_paths(&env) {
                return None;
            }
            Some(CachedProjectEnv::Present(env))
        }
        None => Some(CachedProjectEnv::Absent),
    }
}

fn cache_entry_group(name: &str) -> Option<&'static str> {
    if name.starts_with("agent-") && Path::new(name).extension().is_some_and(|e| e == "json") {
        Some("agent")
    } else if name.starts_with("project-")
        && Path::new(name).extension().is_some_and(|e| e == "json")
    {
        Some("project")
    } else if name.starts_with("dev-env-") && Path::new(name).extension().is_some_and(|e| e == "sh")
    {
        Some("dev-env")
    } else {
        None
    }
}

pub(crate) fn prune_cache_dir(cache_dir: &Path, keep_recent: usize, preserve: &[&Path]) {
    if keep_recent == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let preserved: BTreeSet<PathBuf> = preserve.iter().map(|p| (*p).to_path_buf()).collect();
    let mut groups: std::collections::BTreeMap<&'static str, Vec<(SystemTime, PathBuf)>> =
        std::collections::BTreeMap::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(group) = cache_entry_group(&name_str) else {
            continue;
        };
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        groups.entry(group).or_default().push((modified, path));
    }

    for mut items in groups.into_values() {
        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, path) in items.into_iter().skip(keep_recent) {
            if !preserved.contains(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

pub fn clean_cache_dir(cache_dir: &Path) -> std::io::Result<usize> {
    if !cache_dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in std::fs::read_dir(cache_dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let file_type = entry.file_type()?;
        if file_type.is_file() && cache_entry_group(&name_str).is_some() {
            std::fs::remove_file(path)?;
            removed += 1;
        } else if file_type.is_dir() && name_str == "bootstrap" {
            std::fs::remove_dir_all(path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn collect_flake_files_inner(root: &Path, dir: &Path, skip_dirs: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if skip_dirs.contains(&name.as_ref()) {
                continue;
            }
            collect_flake_files_inner(root, &path, skip_dirs, out);
        } else if file_type.is_file()
            && (path.extension().and_then(|e| e.to_str()) == Some("nix") || name == "flake.lock")
        {
            out.push(path);
        }
    }
    if dir == root {
        out.sort_by(|a, b| a.strip_prefix(root).ok().cmp(&b.strip_prefix(root).ok()));
    }
}

pub fn collect_flake_files(dir: &Path, skip_dirs: &[&str]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_flake_files_inner(dir, dir, skip_dirs, &mut files);
    files
}

fn git_ls_flake_files(dir: &Path) -> Option<Vec<PathBuf>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "ls-files",
            "-z",
            "--",
            ":(glob)**/*.nix",
            ":(glob)**/flake.lock",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut out = Vec::new();
    for raw in output.stdout.split(|b| *b == 0) {
        if raw.is_empty() {
            continue;
        }
        let rel = String::from_utf8_lossy(raw);
        if rel
            .split('/')
            .any(|seg| seg == AGENT_FLAKE_DIR_NAME || seg == ".git")
        {
            continue;
        }
        let full = dir.join(rel.as_ref());
        if full.is_file() {
            out.push(full);
        }
    }
    Some(out)
}

pub fn collect_project_flake_files(
    dir: &Path,
    is_git_tracked_flake: bool,
    watch_files: &[String],
) -> Vec<PathBuf> {
    let mut set: BTreeSet<PathBuf> = if is_git_tracked_flake {
        git_ls_flake_files(dir)
            .unwrap_or_else(|| collect_flake_files(dir, SKIP_DIRS))
            .into_iter()
            .collect()
    } else {
        collect_flake_files(dir, SKIP_DIRS).into_iter().collect()
    };

    for rel in watch_files {
        let candidate = Path::new(rel);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            dir.join(candidate)
        };
        if full.is_file() {
            set.insert(full);
        }
    }

    let mut files: Vec<PathBuf> = set.into_iter().collect();
    files.sort_by(|a, b| a.strip_prefix(dir).ok().cmp(&b.strip_prefix(dir).ok()));
    files
}

fn push_file_contents(dir: &Path, files: &[PathBuf], out: &mut Vec<Vec<u8>>) {
    for path in files {
        let rel = path.strip_prefix(dir).unwrap_or(path);
        out.push(rel.to_string_lossy().as_bytes().to_vec());
        if let Ok(bytes) = std::fs::read(path) {
            out.push(bytes);
        }
    }
}

pub fn compute_agent_fingerprint(
    resolved: &ResolvedNixShell,
    nix_bin: &str,
    extra_nix_flags: &[String],
) -> String {
    let mut owned_parts: Vec<Vec<u8>> = Vec::new();
    owned_parts.push(b"agent:v4".to_vec());
    owned_parts.push(
        resolved
            .agent_flake_nix
            .to_string_lossy()
            .as_bytes()
            .to_vec(),
    );
    if let Some(agent_dir) = resolved.agent_flake_nix.parent() {
        let files = collect_flake_files(agent_dir, &[".git", ".jj", "result"]);
        push_file_contents(agent_dir, &files, &mut owned_parts);
    }
    owned_parts.push(nix_bin.as_bytes().to_vec());
    for flag in extra_nix_flags {
        owned_parts.push(flag.as_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = owned_parts.iter().map(Vec::as_slice).collect();
    fingerprint_128_hex(&refs)
}

pub fn compute_project_fingerprint(
    resolved: &ResolvedNixShell,
    nix_bin: &str,
    extra_nix_flags: &[String],
    watch_files: &[String],
) -> String {
    let mut owned_parts: Vec<Vec<u8>> = Vec::new();
    owned_parts.push(b"project:v4".to_vec());
    let uri = resolved.project_flake_uri.as_deref().unwrap_or("none");
    owned_parts.push(uri.as_bytes().to_vec());
    if let Some(proj_dir) = resolved.project_flake_dir.as_deref() {
        owned_parts.push(proj_dir.to_string_lossy().as_bytes().to_vec());
        let is_git_tracked_flake = uri.starts_with("git+file://");
        let files = collect_project_flake_files(proj_dir, is_git_tracked_flake, watch_files);
        push_file_contents(proj_dir, &files, &mut owned_parts);
    }
    owned_parts.push(
        resolved
            .devshell_attr
            .as_deref()
            .unwrap_or("")
            .as_bytes()
            .to_vec(),
    );
    owned_parts.push(nix_bin.as_bytes().to_vec());
    for flag in extra_nix_flags {
        owned_parts.push(flag.as_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = owned_parts.iter().map(Vec::as_slice).collect();
    fingerprint_128_hex(&refs)
}

pub fn compute_merged_fingerprint(project_fp: &str, agent_fp: &str) -> String {
    fingerprint_128_hex(&[b"merged:v4", project_fp.as_bytes(), agent_fp.as_bytes()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn prune_cache_dir_keeps_recent_and_preserved_and_clean_removes_all() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();

        let p1 = dir.join("dev-env-1.sh");
        let p2 = dir.join("dev-env-2.sh");
        let p3 = dir.join("dev-env-3.sh");
        let a1 = dir.join("agent-1.json");
        let keep = dir.join("dev-env-0.sh");
        let other = dir.join("unrelated.txt");

        std::fs::write(&keep, "0").unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(&p1, "1").unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(&p2, "2").unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(&p3, "3").unwrap();
        std::fs::write(&a1, "{}").unwrap();
        std::fs::write(&other, "stay").unwrap();

        prune_cache_dir(dir, 2, &[&keep]);

        assert!(keep.exists(), "preserved file must remain");
        assert!(p3.exists(), "newest must remain");
        assert!(p2.exists(), "second newest must remain");
        assert!(
            !p1.exists(),
            "older file beyond keep_recent should be pruned"
        );
        assert!(a1.exists(), "agent group has only 1 entry");
        assert!(other.exists(), "unrelated file must not be touched");

        let removed = clean_cache_dir(dir).unwrap();
        assert_eq!(removed, 4);
        assert!(other.exists());
    }
}
