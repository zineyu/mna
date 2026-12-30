use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::process::ExecError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    #[default]
    None,
    Auto,
    Bwrap,
    SandboxExec,
}

impl SandboxMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Auto => "auto",
            Self::Bwrap => "bwrap",
            Self::SandboxExec => "sandbox-exec",
        }
    }
}

impl fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SandboxMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Ok(Self::None),
            "auto" => Ok(Self::Auto),
            "bwrap" | "bubblewrap" => Ok(Self::Bwrap),
            "sandbox-exec" | "seatbelt" => Ok(Self::SandboxExec),
            other => Err(format!("unsupported sandbox mode: {other}")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub project_root: PathBuf,
    pub exec_cwd: PathBuf,
    pub rw_paths: Vec<PathBuf>,
    pub ro_paths: Vec<PathBuf>,
    pub allow_network: bool,
}

pub trait ProcessSandbox: Send + Sync {
    fn name(&self) -> &'static str;
    fn wrap_command(&self, argv: &[String], spec: &SandboxSpec) -> Result<Vec<String>, ExecError>;
}

#[derive(Debug, Default)]
pub struct NoopSandbox;

impl ProcessSandbox for NoopSandbox {
    fn name(&self) -> &'static str {
        "none"
    }

    fn wrap_command(&self, argv: &[String], _spec: &SandboxSpec) -> Result<Vec<String>, ExecError> {
        Ok(argv.to_vec())
    }
}

#[derive(Debug, Clone)]
pub struct BwrapSandbox {
    pub bwrap_bin: PathBuf,
}

impl BwrapSandbox {
    pub fn new(bwrap_bin: PathBuf) -> Self {
        Self { bwrap_bin }
    }
}

impl ProcessSandbox for BwrapSandbox {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn wrap_command(&self, argv: &[String], spec: &SandboxSpec) -> Result<Vec<String>, ExecError> {
        let mut out = vec![
            self.bwrap_bin.to_string_lossy().into_owned(),
            "--die-with-parent".to_string(),
            "--unshare-pid".to_string(),
            "--unshare-ipc".to_string(),
            "--unshare-uts".to_string(),
        ];
        if !spec.allow_network {
            out.push("--unshare-net".to_string());
        }
        out.extend([
            "--proc".to_string(),
            "/proc".to_string(),
            "--dev".to_string(),
            "/dev".to_string(),
            "--tmpfs".to_string(),
            "/tmp".to_string(),
        ]);

        let mut bound = BTreeSet::new();
        for sys_dir in [
            "/nix",
            "/etc",
            "/usr",
            "/bin",
            "/lib",
            "/lib64",
            "/run/current-system",
        ] {
            let p = Path::new(sys_dir);
            if p.exists() && bound.insert(p.to_path_buf()) {
                let s = sys_dir.to_string();
                out.push("--ro-bind".to_string());
                out.push(s.clone());
                out.push(s);
            }
        }
        for ro in &spec.ro_paths {
            if ro.exists() && bound.insert(ro.clone()) {
                let s = ro.to_string_lossy().into_owned();
                out.push("--ro-bind".to_string());
                out.push(s.clone());
                out.push(s);
            }
        }
        // Intentionally do NOT bind $HOME outside explicit rw_paths.
        if spec.project_root.exists() && bound.insert(spec.project_root.clone()) {
            let s = spec.project_root.to_string_lossy().into_owned();
            out.push("--bind".to_string());
            out.push(s.clone());
            out.push(s);
        }
        for rw in &spec.rw_paths {
            if rw.exists() && bound.insert(rw.clone()) {
                let s = rw.to_string_lossy().into_owned();
                out.push("--bind".to_string());
                out.push(s.clone());
                out.push(s);
            }
        }

        out.push("--chdir".to_string());
        out.push(spec.exec_cwd.to_string_lossy().into_owned());
        out.push("--".to_string());
        out.extend(argv.iter().cloned());
        Ok(out)
    }
}

fn seatbelt_escape(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn generate_seatbelt_profile(spec: &SandboxSpec) -> String {
    let mut lines = vec![
        "(version 1)".to_string(),
        "(deny default)".to_string(),
        "(allow process*)".to_string(),
        "(allow signal (target self))".to_string(),
        "(allow sysctl-read)".to_string(),
        "(allow mach-lookup)".to_string(),
        "(allow file-read-metadata)".to_string(),
    ];

    for sys_dir in [
        "/nix",
        "/usr",
        "/bin",
        "/sbin",
        "/System",
        "/Library",
        "/private/etc",
        "/etc",
        "/dev",
    ] {
        lines.push(format!("(allow file-read* (subpath \"{sys_dir}\"))"));
    }
    for ro in &spec.ro_paths {
        lines.push(format!(
            "(allow file-read* (subpath \"{}\"))",
            seatbelt_escape(ro)
        ));
    }

    lines.push(format!(
        "(allow file-read* file-write* (subpath \"{}\"))",
        seatbelt_escape(&spec.project_root)
    ));
    for rw in &spec.rw_paths {
        lines.push(format!(
            "(allow file-read* file-write* (subpath \"{}\"))",
            seatbelt_escape(rw)
        ));
    }
    for tmp_dir in [
        "/private/tmp",
        "/tmp",
        "/var/folders",
        "/private/var/folders",
    ] {
        lines.push(format!(
            "(allow file-read* file-write* (subpath \"{tmp_dir}\"))"
        ));
    }
    lines.push("(allow file-write* (literal \"/dev/null\"))".to_string());

    if spec.allow_network {
        lines.push("(allow network*)".to_string());
    }

    lines.join("\n")
}

#[derive(Debug, Clone)]
pub struct SandboxExecSandbox {
    pub sandbox_exec_bin: PathBuf,
}

impl SandboxExecSandbox {
    pub fn new(sandbox_exec_bin: PathBuf) -> Self {
        Self { sandbox_exec_bin }
    }
}

impl ProcessSandbox for SandboxExecSandbox {
    fn name(&self) -> &'static str {
        "sandbox-exec"
    }

    fn wrap_command(&self, argv: &[String], spec: &SandboxSpec) -> Result<Vec<String>, ExecError> {
        let profile = generate_seatbelt_profile(spec);
        let mut out = vec![
            self.sandbox_exec_bin.to_string_lossy().into_owned(),
            "-p".to_string(),
            profile,
            "--".to_string(),
        ];
        out.extend(argv.iter().cloned());
        Ok(out)
    }
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn resolve_sandbox(mode: SandboxMode) -> Result<Arc<dyn ProcessSandbox>, ExecError> {
    match mode {
        SandboxMode::None => Ok(Arc::new(NoopSandbox)),
        SandboxMode::Bwrap => {
            let bin = find_in_path("bwrap").ok_or_else(|| {
                ExecError::Spawn(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "sandbox mode 'bwrap' requested, but 'bwrap' binary was not found in PATH",
                ))
            })?;
            Ok(Arc::new(BwrapSandbox::new(bin)))
        }
        SandboxMode::SandboxExec => {
            let bin = find_in_path("sandbox-exec")
                .or_else(|| {
                    let p = PathBuf::from("/usr/bin/sandbox-exec");
                    p.is_file().then_some(p)
                })
                .ok_or_else(|| {
                    ExecError::Spawn(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "sandbox mode 'sandbox-exec' requested, but 'sandbox-exec' was not found",
                    ))
                })?;
            Ok(Arc::new(SandboxExecSandbox::new(bin)))
        }
        SandboxMode::Auto => {
            if cfg!(target_os = "linux") {
                if let Some(bin) = find_in_path("bwrap") {
                    return Ok(Arc::new(BwrapSandbox::new(bin)));
                }
            } else if cfg!(target_os = "macos") {
                if let Some(bin) = find_in_path("sandbox-exec").or_else(|| {
                    let p = PathBuf::from("/usr/bin/sandbox-exec");
                    p.is_file().then_some(p)
                }) {
                    return Ok(Arc::new(SandboxExecSandbox::new(bin)));
                }
            }
            Ok(Arc::new(NoopSandbox))
        }
    }
}
