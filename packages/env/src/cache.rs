use std::path::{Path, PathBuf};

use crate::dev_env::{validate_dev_env_json_store_paths, DevEnvJson};
use crate::flake::{fingerprint_128_hex, ResolvedNixShell};
use crate::process::BoundedByteBuffer;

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
    pub(crate) last_failed_error: Option<String>,
    pub(crate) materialize_count: usize,
    pub(crate) project_materialize_count: usize,
    pub(crate) agent_materialize_count: usize,
}

pub(crate) fn atomic_write_file(dest: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write;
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

pub fn compute_agent_fingerprint(
    resolved: &ResolvedNixShell,
    nix_bin: &str,
    extra_nix_flags: &[String],
) -> String {
    let mut owned_parts: Vec<Vec<u8>> = Vec::new();
    owned_parts.push(b"agent:v2".to_vec());
    owned_parts.push(
        resolved
            .agent_flake_nix
            .to_string_lossy()
            .as_bytes()
            .to_vec(),
    );
    if let Some(agent_dir) = resolved.agent_flake_nix.parent() {
        if let Ok(entries) = std::fs::read_dir(agent_dir) {
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .filter(|p| {
                    p.is_file()
                        && (p.extension().and_then(|e| e.to_str()) == Some("nix")
                            || p.file_name().and_then(|n| n.to_str()) == Some("flake.lock"))
                })
                .collect();
            files.sort();
            for path in files {
                if let Some(name) = path.file_name() {
                    owned_parts.push(name.to_string_lossy().as_bytes().to_vec());
                }
                if let Ok(bytes) = std::fs::read(&path) {
                    owned_parts.push(bytes);
                }
            }
        }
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
    owned_parts.push(b"project:v2".to_vec());
    owned_parts.push(
        resolved
            .project_flake_uri
            .as_deref()
            .unwrap_or("none")
            .as_bytes()
            .to_vec(),
    );
    if resolved.project_flake_uri.is_some() {
        let proj_flake = resolved.project_root.join("flake.nix");
        if proj_flake.is_file() {
            owned_parts.push(b"project:flake.nix".to_vec());
            if let Ok(bytes) = std::fs::read(&proj_flake) {
                owned_parts.push(bytes);
            }
        }
        let proj_lock = resolved.project_root.join("flake.lock");
        if proj_lock.is_file() {
            owned_parts.push(b"project:flake.lock".to_vec());
            if let Ok(bytes) = std::fs::read(&proj_lock) {
                owned_parts.push(bytes);
            }
        }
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
    fingerprint_128_hex(&[b"merged:v2", project_fp.as_bytes(), agent_fp.as_bytes()])
}
