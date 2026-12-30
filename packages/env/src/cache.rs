use std::io::Write;
use std::path::{Path, PathBuf};

use crate::dev_env::{validate_dev_env_json_store_paths, DevEnvJson};
use crate::flake::{fingerprint_128_hex, ResolvedNixShell, AGENT_FLAKE_DIR_NAME};
use crate::process::{BoundedByteBuffer, FlakeSource};

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".jj",
    AGENT_FLAKE_DIR_NAME,
    ".devenv",
    ".direnv",
    "target",
    "node_modules",
    "result",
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

#[derive(Debug, Default)]
pub(crate) struct EnvCacheState {
    pub(crate) project_cache: Option<(String, Option<DevEnvJson>)>,
    pub(crate) agent_cache: Option<(String, DevEnvJson)>,
    pub(crate) lkg: Option<MaterializedShell>,
    pub(crate) bootstrap_lkg: Option<MaterializedShell>,
    pub(crate) last_failed_fingerprint: Option<String>,
    pub(crate) last_failed_source: Option<FlakeSource>,
    pub(crate) last_failed_path: Option<String>,
    pub(crate) last_failed_error: Option<String>,
    pub(crate) materialize_count: usize,
    pub(crate) project_materialize_count: usize,
    pub(crate) agent_materialize_count: usize,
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

fn push_dir_flake_contents(dir: &Path, skip_dirs: &[&str], out: &mut Vec<Vec<u8>>) {
    for path in collect_flake_files(dir, skip_dirs) {
        let rel = path.strip_prefix(dir).unwrap_or(&path);
        out.push(rel.to_string_lossy().as_bytes().to_vec());
        if let Ok(bytes) = std::fs::read(&path) {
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
    owned_parts.push(b"agent:v3".to_vec());
    owned_parts.push(
        resolved
            .agent_flake_nix
            .to_string_lossy()
            .as_bytes()
            .to_vec(),
    );
    if let Some(agent_dir) = resolved.agent_flake_nix.parent() {
        push_dir_flake_contents(agent_dir, &[".git", ".jj", "result"], &mut owned_parts);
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
) -> String {
    let mut owned_parts: Vec<Vec<u8>> = Vec::new();
    owned_parts.push(b"project:v3".to_vec());
    owned_parts.push(
        resolved
            .project_flake_uri
            .as_deref()
            .unwrap_or("none")
            .as_bytes()
            .to_vec(),
    );
    if let Some(proj_dir) = resolved.project_flake_dir.as_deref() {
        owned_parts.push(proj_dir.to_string_lossy().as_bytes().to_vec());
        push_dir_flake_contents(proj_dir, SKIP_DIRS, &mut owned_parts);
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
    fingerprint_128_hex(&[b"merged:v3", project_fp.as_bytes(), agent_fp.as_bytes()])
}
