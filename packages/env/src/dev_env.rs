use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const EPHEMERAL_OR_READONLY_VARS: &[&str] = &[
    "NIX_BUILD_TOP",
    "TMP",
    "TMPDIR",
    "TEMP",
    "TEMPDIR",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "LINENO",
    "PPID",
    "UID",
    "EUID",
    "SECONDS",
    "RANDOM",
    "BASH_SUBSHELL",
    "PIPESTATUS",
    "FUNCNAME",
    "BASH_SOURCE",
    "BASH_LINENO",
    "BASHPID",
    "BASHOPTS",
    "SHELLOPTS",
    "BASH_VERSINFO",
    "GROUPS",
    "HISTCMD",
    "IFS",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "SRANDOM",
    "BASH_ARGV0",
    "BASH_ARGV",
    "BASH_ARGC",
];

const COLON_PATH_VARS: &[&str] = &[
    "PATH",
    "XDG_DATA_DIRS",
    "PKG_CONFIG_PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "MANPATH",
    "INFOPATH",
    "PYTHONPATH",
    "ACLOCAL_PATH",
    "CMAKE_PREFIX_PATH",
    "HOST_PATH",
];

const SPACE_FLAG_VARS: &[&str] = &["NIX_CFLAGS_COMPILE", "NIX_LDFLAGS", "NIX_CFLAGS_LINK"];

const TOOLCHAIN_IDENTITY_VARS: &[&str] = &[
    "CC",
    "CXX",
    "AR",
    "AS",
    "LD",
    "NM",
    "RANLIB",
    "SIZE",
    "STRINGS",
    "STRIP",
    "OBJCOPY",
    "OBJDUMP",
    "NIX_CC",
    "NIX_BINTOOLS",
    "NIX_HARDENING_ENABLE",
    "NIX_ENFORCE_NO_NATIVE",
    "CONFIG_SHELL",
    "IN_NIX_SHELL",
    "SHELL",
    "stdenv",
    "name",
    "out",
    "outputs",
    "builder",
    "system",
    "phases",
    "nativeBuildInputs",
    "buildInputs",
    "propagatedBuildInputs",
    "propagatedNativeBuildInputs",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DevEnvVar {
    Exported {
        value: String,
    },
    Var {
        value: String,
    },
    Array {
        value: Vec<String>,
    },
    Associative {
        value: BTreeMap<String, String>,
    },
    #[serde(other)]
    Unknown,
}

impl DevEnvVar {
    pub fn as_str_value(&self) -> Option<&str> {
        match self {
            Self::Exported { value } | Self::Var { value } => Some(value.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevEnvJson {
    #[serde(rename = "bashFunctions", default)]
    pub bash_functions: BTreeMap<String, String>,
    #[serde(default)]
    pub variables: BTreeMap<String, DevEnvVar>,
}

fn is_valid_bash_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn merge_colon_paths(project: &str, agent: &str) -> String {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for src in [project, agent] {
        for entry in src.split(':') {
            if entry.is_empty() {
                continue;
            }
            if seen.insert(entry) {
                out.push(entry);
            }
        }
    }
    out.join(":")
}

fn merge_space_flags(project: &str, agent: &str) -> String {
    let p = project.trim();
    let a = agent.trim();
    match (p.is_empty(), a.is_empty()) {
        (true, true) => String::new(),
        (false, true) => p.to_string(),
        (true, false) => a.to_string(),
        (false, false) => format!("{p} {a}"),
    }
}

fn merge_shell_hooks(project: &str, agent: &str) -> String {
    let p = project.trim();
    let a = agent.trim();
    match (p.is_empty(), a.is_empty()) {
        (true, true) => String::new(),
        (false, true) => p.to_string(),
        (true, false) => a.to_string(),
        (false, false) => format!("{p}\n{a}"),
    }
}

pub fn merge_dev_envs(project: Option<&DevEnvJson>, agent: &DevEnvJson) -> DevEnvJson {
    let mut merged = DevEnvJson::default();

    // 1. Bash functions: project first, agent overrides on collision.
    if let Some(proj) = project {
        for (name, body) in &proj.bash_functions {
            merged.bash_functions.insert(name.clone(), body.clone());
        }
    }
    for (name, body) in &agent.bash_functions {
        merged.bash_functions.insert(name.clone(), body.clone());
    }

    // 2. Collect all candidate variable names excluding ephemeral/readonly internals.
    let mut keys = BTreeSet::new();
    if let Some(proj) = project {
        for k in proj.variables.keys() {
            if !EPHEMERAL_OR_READONLY_VARS.contains(&k.as_str()) {
                keys.insert(k.as_str());
            }
        }
    }
    for k in agent.variables.keys() {
        if !EPHEMERAL_OR_READONLY_VARS.contains(&k.as_str()) {
            keys.insert(k.as_str());
        }
    }

    for key in keys {
        let pv = project.and_then(|p| p.variables.get(key));
        let av = agent.variables.get(key);

        if matches!(pv, Some(DevEnvVar::Unknown)) && av.is_none() {
            continue;
        }
        if matches!(av, Some(DevEnvVar::Unknown)) && pv.is_none() {
            continue;
        }

        let resolved = if COLON_PATH_VARS.contains(&key) {
            match (
                pv.and_then(DevEnvVar::as_str_value),
                av.and_then(DevEnvVar::as_str_value),
            ) {
                (Some(p), Some(a)) => DevEnvVar::Exported {
                    value: merge_colon_paths(p, a),
                },
                (Some(p), None) => DevEnvVar::Exported {
                    value: merge_colon_paths(p, ""),
                },
                (None, Some(a)) => DevEnvVar::Exported {
                    value: merge_colon_paths(a, ""),
                },
                (None, None) => av.or(pv).cloned().unwrap_or(DevEnvVar::Unknown),
            }
        } else if SPACE_FLAG_VARS.contains(&key) {
            match (
                pv.and_then(DevEnvVar::as_str_value),
                av.and_then(DevEnvVar::as_str_value),
            ) {
                (Some(p), Some(a)) => DevEnvVar::Exported {
                    value: merge_space_flags(p, a),
                },
                (Some(_), None) => pv.cloned().unwrap_or(DevEnvVar::Unknown),
                (None, Some(_)) => av.cloned().unwrap_or(DevEnvVar::Unknown),
                (None, None) => av.or(pv).cloned().unwrap_or(DevEnvVar::Unknown),
            }
        } else if key == "shellHook" {
            let p = pv.and_then(DevEnvVar::as_str_value).unwrap_or("");
            let a = av.and_then(DevEnvVar::as_str_value).unwrap_or("");
            DevEnvVar::Exported {
                value: merge_shell_hooks(p, a),
            }
        } else if TOOLCHAIN_IDENTITY_VARS.contains(&key) {
            pv.or(av).cloned().unwrap_or(DevEnvVar::Unknown)
        } else {
            av.or(pv).cloned().unwrap_or(DevEnvVar::Unknown)
        };

        if !matches!(resolved, DevEnvVar::Unknown) {
            merged.variables.insert(key.to_string(), resolved);
        }
    }

    merged
}

pub fn render_dev_env_script(env: &DevEnvJson) -> String {
    let mut out = String::new();
    out.push_str("unset shellHook\n");
    out.push_str("PATH=${PATH:-}\n");
    out.push_str("nix_saved_PATH=\"$PATH\"\n");
    out.push_str("XDG_DATA_DIRS=${XDG_DATA_DIRS:-}\n");
    out.push_str("nix_saved_XDG_DATA_DIRS=\"$XDG_DATA_DIRS\"\n");

    for (name, var) in &env.variables {
        if EPHEMERAL_OR_READONLY_VARS.contains(&name.as_str()) || !is_valid_bash_ident(name) {
            continue;
        }
        match var {
            DevEnvVar::Exported { value } => {
                let _ = writeln!(out, "{name}={}", shell_single_quote(value));
                let _ = writeln!(out, "export {name}");
            }
            DevEnvVar::Var { value } => {
                let _ = writeln!(out, "{name}={}", shell_single_quote(value));
            }
            DevEnvVar::Array { value } => {
                let items: Vec<String> = value.iter().map(|s| shell_single_quote(s)).collect();
                let _ = writeln!(out, "declare -a {name}=({})", items.join(" "));
            }
            DevEnvVar::Associative { value } => {
                let items: Vec<String> = value
                    .iter()
                    .map(|(k, v)| format!("[{}]={}", shell_single_quote(k), shell_single_quote(v)))
                    .collect();
                let _ = writeln!(out, "declare -A {name}=({})", items.join(" "));
            }
            DevEnvVar::Unknown => {}
        }
    }

    for (name, body) in &env.bash_functions {
        if !is_valid_bash_ident(name) {
            continue;
        }
        let _ = writeln!(out, "{name} ()\n{{\n{body}\n}}");
    }

    out.push_str("PATH=\"$PATH${nix_saved_PATH:+:$nix_saved_PATH}\"\n");
    out.push_str(
        "XDG_DATA_DIRS=\"$XDG_DATA_DIRS${nix_saved_XDG_DATA_DIRS:+:$nix_saved_XDG_DATA_DIRS}\"\n",
    );
    out.push_str("export NIX_BUILD_TOP=\"$(mktemp -d -t nix-shell.XXXXXX)\"\n");
    out.push_str("export TMP=\"$NIX_BUILD_TOP\"\n");
    out.push_str("export TMPDIR=\"$NIX_BUILD_TOP\"\n");
    out.push_str("export TEMP=\"$NIX_BUILD_TOP\"\n");
    out.push_str("export TEMPDIR=\"$NIX_BUILD_TOP\"\n");
    out.push_str("if [ \"${__MNA_PURE:-0}\" = \"1\" ]; then\n");
    out.push_str("  export IN_NIX_SHELL=pure\n");
    out.push_str("fi\n");
    out.push_str("eval \"${shellHook:-}\"\n");
    out
}

pub fn extract_bash_bin(env: &DevEnvJson, host_env: &BTreeMap<String, String>) -> PathBuf {
    for key in ["BASH", "CONFIG_SHELL"] {
        if let Some(val) = env.variables.get(key).and_then(DevEnvVar::as_str_value) {
            let p = PathBuf::from(val);
            if p.is_file() {
                return p;
            }
        }
    }
    if let Some(path_var) = host_env.get("PATH") {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join("bash");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let fallback = PathBuf::from("/bin/bash");
    if fallback.is_file() {
        fallback
    } else {
        PathBuf::from("bash")
    }
}

pub fn validate_dev_env_json_store_paths(env: &DevEnvJson) -> bool {
    for key in COLON_PATH_VARS {
        if let Some(val) = env.variables.get(*key).and_then(DevEnvVar::as_str_value) {
            for entry in val.split(':') {
                if entry.starts_with("/nix/store/") && !Path::new(entry).exists() {
                    return false;
                }
            }
        }
    }
    for key in [
        "BASH",
        "CONFIG_SHELL",
        "CC",
        "CXX",
        "NIX_CC",
        "NIX_BINTOOLS",
        "stdenv",
    ] {
        if let Some(val) = env.variables.get(key).and_then(DevEnvVar::as_str_value) {
            if val.starts_with("/nix/store/") && !Path::new(val).exists() {
                return false;
            }
        }
    }
    true
}
