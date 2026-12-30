use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Map, Value};

use crate::process::{run_process_group, ExecError, ExecOutput};
use crate::project_shell::{
    canonicalize_lossy, default_agent_dir, detect_project_root, ensure_project_flake_file,
    project_flake_path,
};
use crate::Environment;

pub fn default_keep_env() -> Vec<String> {
    [
        "HOME",
        "USER",
        "TERM",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "SSL_CERT_FILE",
        "NIX_SSL_CERT_FILE",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect()
}

pub fn default_scrub_patterns() -> Vec<String> {
    ["*_API_KEY", "*_SECRET*", "*_TOKEN", "AWS_SECRET_ACCESS_KEY"]
        .into_iter()
        .map(ToString::to_string)
        .collect()
}

#[derive(Debug, Clone)]
pub struct NixEnvironmentConfig {
    pub cwd: String,
    pub agent_dir: Option<PathBuf>,
    pub agent_flake_file: Option<PathBuf>,
    pub flake: Option<String>,
    pub devshell: Option<String>,
    pub disable_flake: bool,
    pub nixpkgs_flake: String,
    pub pure: bool,
    pub keep_env: Vec<String>,
    pub scrub_env_patterns: Vec<String>,
    pub shell_binary: String,
    pub nix_bin: String,
    pub extra_nix_flags: Vec<String>,
    pub quiet: bool,
    pub timeout: u64,
}

impl Default for NixEnvironmentConfig {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            agent_dir: None,
            agent_flake_file: None,
            flake: None,
            devshell: None,
            disable_flake: false,
            nixpkgs_flake: "nixpkgs".to_string(),
            pure: false,
            keep_env: default_keep_env(),
            scrub_env_patterns: default_scrub_patterns(),
            shell_binary: "bash".to_string(),
            nix_bin: "nix".to_string(),
            extra_nix_flags: Vec::new(),
            quiet: true,
            timeout: 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNixShell {
    pub exec_cwd: PathBuf,
    pub project_root: PathBuf,
    pub is_git_project: bool,
    pub agent_flake_nix: PathBuf,
    pub agent_flake_uri: String,
    pub project_flake_uri: Option<String>,
    pub devshell_attr: Option<String>,
}

/// Simple wildcard matcher supporting `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn platform_info() -> (String, String, String) {
    let mut uname = std::mem::MaybeUninit::<libc::utsname>::zeroed();
    let rc = unsafe { libc::uname(uname.as_mut_ptr()) };
    if rc != 0 {
        return (
            std::env::consts::OS.to_string(),
            "unknown".to_string(),
            std::env::consts::ARCH.to_string(),
        );
    }
    let uname = unsafe { uname.assume_init() };
    let to_string = |buf: &[libc::c_char]| -> String {
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    (
        to_string(&uname.sysname),
        to_string(&uname.release),
        to_string(&uname.machine),
    )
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

/// Build a runtime Nix expression that merges the project's `flake.nix` devShell
/// (if present) with the dedicated per-project `flake.nix` devShell.
pub fn build_merge_expr(resolved: &ResolvedNixShell, nixpkgs_flake: &str) -> String {
    let nixpkgs_lit = nix_string_literal(nixpkgs_flake);
    let agent_flake_uri_lit = nix_string_literal(&resolved.agent_flake_uri);
    let project_flake_uri_expr = match resolved.project_flake_uri.as_deref() {
        Some(uri) => nix_string_literal(uri),
        None => "null".to_string(),
    };
    let devshell_expr = match resolved.devshell_attr.as_deref() {
        Some(attr) if !attr.is_empty() => nix_string_literal(attr),
        _ => "null".to_string(),
    };

    format!(
        r#"let
  system = builtins.currentSystem;
  pkgs = (builtins.getFlake {nixpkgs_lit}).legacyPackages.${{system}};
  lib = pkgs.lib;
  pickDevShell = fl: attr:
    let
      ds = fl.devShells.${{system}} or {{}};
    in
      if attr != null && builtins.hasAttr attr ds then ds.${{attr}}
      else if builtins.hasAttr "default" ds then ds.default
      else if fl ? devShell && builtins.hasAttr system fl.devShell then fl.devShell.${{system}}
      else null;
  agentFlake = builtins.getFlake {agent_flake_uri_lit};
  agentShell = pickDevShell agentFlake null;
  projectFlakeUri = {project_flake_uri_expr};
  projectDevshellAttr = {devshell_expr};
  projectShell =
    if projectFlakeUri == null then null
    else pickDevShell (builtins.getFlake projectFlakeUri) projectDevshellAttr;
  baseKeys = (builtins.attrNames (pkgs.mkShell {{}}).drvAttrs) ++ [
    "name" "pname" "version" "src" "phases"
    "unpackPhase" "patchPhase" "configurePhase" "buildPhase" "checkPhase" "installPhase" "fixupPhase"
    "dontUnpack" "dontBuild" "dontInstall" "dontFixup"
    "preferLocalBuild" "allowSubstitutes" "strictDeps"
    "meta" "passthru" "outputs" "shellHook" "inputsFrom" "packages"
  ];
  extractEnv = drv:
    let
      attrs = drv.drvAttrs or {{}};
      filtered = lib.filterAttrs (k: v:
        !(builtins.elem k baseKeys)
        && !(lib.hasPrefix "__" k)
        && (builtins.isString v || builtins.isInt v || builtins.isPath v)
      ) attrs;
    in builtins.mapAttrs (_: v: toString v) filtered;
in
  if agentShell == null then
    throw "Dedicated agent flake.nix does not define devShells.${{system}}.default"
  else if projectShell == null then
    agentShell
  else
    pkgs.mkShell {{
      inputsFrom = [ projectShell agentShell ];
      env = (extractEnv projectShell) // (extractEnv agentShell);
    }}"#
    )
}

#[derive(Debug, Clone)]
pub struct PreparedCommand {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub resolved: ResolvedNixShell,
    pub merge_expr: String,
}

#[derive(Debug, Clone)]
pub struct NixEnvironment {
    pub config: NixEnvironmentConfig,
}

impl NixEnvironment {
    pub fn new(config: NixEnvironmentConfig) -> Self {
        Self { config }
    }

    pub fn resolve_cwd(&self, cwd: Option<&str>) -> PathBuf {
        let base = cwd
            .filter(|s| !s.is_empty())
            .or_else(|| (!self.config.cwd.is_empty()).then_some(self.config.cwd.as_str()));
        match base {
            Some(dir) => canonicalize_lossy(Path::new(dir)),
            None => std::env::current_dir()
                .map(|p| canonicalize_lossy(&p))
                .unwrap_or_else(|_| PathBuf::from(".")),
        }
    }

    fn is_git_tracked(dir: &Path, filename: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "--error-unmatch", filename])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn resolve_local_flake_uri(dir: &Path) -> String {
        let resolved = canonicalize_lossy(dir);
        if Self::is_git_tracked(&resolved, "flake.nix") {
            format!("git+file://{}", resolved.display())
        } else {
            format!("path:{}", resolved.display())
        }
    }

    fn resolve_project_flake_target(
        &self,
        exec_cwd: &Path,
        project_root: &Path,
    ) -> (Option<String>, Option<String>) {
        if self.config.disable_flake {
            return (None, None);
        }

        if let Some(raw) = self.config.flake.as_deref().filter(|s| !s.is_empty()) {
            let (base, attr) = match raw.split_once('#') {
                Some((b, a)) => (b, Some(a.to_string())),
                None => (raw, self.config.devshell.clone()),
            };
            let uri = if base.contains(':') || base == self.config.nixpkgs_flake {
                base.to_string()
            } else {
                let candidate = Path::new(base);
                let joined = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    exec_cwd.join(candidate)
                };
                Self::resolve_local_flake_uri(&joined)
            };
            return (Some(uri), attr);
        }

        if project_root.join("flake.nix").is_file() {
            let uri = Self::resolve_local_flake_uri(project_root);
            return (Some(uri), self.config.devshell.clone());
        }

        (None, None)
    }

    fn flake_dir_uri(flake_nix: &Path) -> String {
        let dir = flake_nix.parent().unwrap_or_else(|| Path::new("."));
        format!("path:{}", canonicalize_lossy(dir).display())
    }

    /// Resolve paths without writing to disk.
    pub fn resolve_shell(&self, cwd: Option<&str>) -> ResolvedNixShell {
        let exec_cwd = self.resolve_cwd(cwd);
        let (project_root, is_git_project) = detect_project_root(&exec_cwd);
        let agent_flake_nix = match &self.config.agent_flake_file {
            Some(path) => {
                let full = if path.is_absolute() {
                    path.clone()
                } else {
                    exec_cwd.join(path)
                };
                if full.is_dir() {
                    full.join("flake.nix")
                } else {
                    full
                }
            }
            None => {
                let agent_dir = self
                    .config
                    .agent_dir
                    .clone()
                    .unwrap_or_else(default_agent_dir);
                project_flake_path(&agent_dir, &project_root)
            }
        };
        let agent_flake_uri = Self::flake_dir_uri(&agent_flake_nix);
        let (project_flake_uri, devshell_attr) =
            self.resolve_project_flake_target(&exec_cwd, &project_root);

        ResolvedNixShell {
            exec_cwd,
            project_root,
            is_git_project,
            agent_flake_nix,
            agent_flake_uri,
            project_flake_uri,
            devshell_attr,
        }
    }

    /// Resolve paths and ensure the dedicated per-project `flake.nix` exists.
    pub fn ensure_and_resolve(&self, cwd: Option<&str>) -> std::io::Result<ResolvedNixShell> {
        let mut resolved = self.resolve_shell(cwd);
        ensure_project_flake_file(&resolved.agent_flake_nix, &resolved.project_root, false)?;
        resolved.agent_flake_nix = canonicalize_lossy(&resolved.agent_flake_nix);
        resolved.agent_flake_uri = Self::flake_dir_uri(&resolved.agent_flake_nix);
        Ok(resolved)
    }

    pub fn build_command_with_host_env(
        &self,
        command: &str,
        cwd: Option<&str>,
        host_env: &BTreeMap<String, String>,
    ) -> Result<PreparedCommand, ExecError> {
        let resolved = self.ensure_and_resolve(cwd)?;
        let merge_expr = build_merge_expr(&resolved, &self.config.nixpkgs_flake);

        let protected: BTreeSet<&str> = self.config.keep_env.iter().map(String::as_str).collect();
        let mut sub_env = BTreeMap::new();
        for (key, value) in host_env {
            let scrubbed = !protected.contains(key.as_str())
                && self
                    .config
                    .scrub_env_patterns
                    .iter()
                    .any(|pattern| glob_match(pattern, key));
            if !scrubbed {
                sub_env.insert(key.clone(), value.clone());
            }
        }

        let mut seen = BTreeSet::new();
        let mut effective_keep = Vec::new();
        for key in &self.config.keep_env {
            if seen.insert(key.as_str()) && sub_env.contains_key(key) {
                effective_keep.push(key.clone());
            }
        }

        let mut argv = vec![
            self.config.nix_bin.clone(),
            "develop".to_string(),
            "--impure".to_string(),
        ];
        if self.config.quiet {
            argv.push("--quiet".to_string());
            argv.push("--no-warn-dirty".to_string());
        }
        argv.extend(self.config.extra_nix_flags.iter().cloned());
        if self.config.pure {
            argv.push("--ignore-environment".to_string());
            for key in &effective_keep {
                argv.push("--keep".to_string());
                argv.push(key.clone());
            }
        }
        argv.push("--expr".to_string());
        argv.push(merge_expr.clone());
        argv.push("--command".to_string());
        argv.push(self.config.shell_binary.clone());
        argv.push("-c".to_string());
        argv.push(command.to_string());

        Ok(PreparedCommand {
            argv,
            env: sub_env,
            resolved,
            merge_expr,
        })
    }

    pub fn build_command(
        &self,
        command: &str,
        cwd: Option<&str>,
    ) -> Result<PreparedCommand, ExecError> {
        let host_env: BTreeMap<String, String> = std::env::vars().collect();
        self.build_command_with_host_env(command, cwd, &host_env)
    }
}

impl Environment for NixEnvironment {
    fn execute(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<u64>,
    ) -> Result<ExecOutput, ExecError> {
        let prepared = self.build_command(command, cwd)?;
        run_process_group(
            &prepared.argv,
            command,
            &prepared.resolved.exec_cwd,
            &prepared.env,
            timeout.unwrap_or(self.config.timeout),
        )
    }

    fn template_vars(&self) -> Map<String, Value> {
        let resolved = self
            .ensure_and_resolve(None)
            .unwrap_or_else(|_| self.resolve_shell(None));
        let (system, release, machine) = platform_info();

        let mut vars = Map::new();
        vars.insert(
            "cwd".into(),
            Value::String(resolved.exec_cwd.display().to_string()),
        );
        vars.insert(
            "project_root".into(),
            Value::String(resolved.project_root.display().to_string()),
        );
        vars.insert(
            "is_git_project".into(),
            Value::Bool(resolved.is_git_project),
        );
        vars.insert(
            "agent_flake_nix".into(),
            Value::String(resolved.agent_flake_nix.display().to_string()),
        );
        vars.insert(
            "project_flake_uri".into(),
            Value::String(
                resolved
                    .project_flake_uri
                    .unwrap_or_else(|| "none".to_string()),
            ),
        );
        vars.insert(
            "devshell_attr".into(),
            Value::String(
                resolved
                    .devshell_attr
                    .unwrap_or_else(|| "default".to_string()),
            ),
        );
        vars.insert("nix_pure".into(), Value::Bool(self.config.pure));
        vars.insert("env_type".into(), Value::String("nix".into()));
        vars.insert("system".into(), Value::String(system));
        vars.insert("release".into(), Value::String(release));
        vars.insert("machine".into(), Value::String(machine));
        vars
    }
}
