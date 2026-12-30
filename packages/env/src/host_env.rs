use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostEnv(BTreeMap<String, String>);

impl HostEnv {
    pub fn from_process() -> Self {
        Self(std::env::vars().collect())
    }

    pub fn from_map(map: BTreeMap<String, String>) -> Self {
        Self(map)
    }

    pub fn as_map(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    pub fn filter(
        &self,
        keep_env: &[String],
        scrub_patterns: &[String],
        apply_pure: bool,
    ) -> BTreeMap<String, String> {
        filter_host_env(&self.0, keep_env, scrub_patterns, apply_pure)
    }
}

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
    [
        "*_API_KEY",
        "*_SECRET*",
        "*_TOKEN",
        "*_PASSWORD",
        "*_PASSWD",
        "*_CREDENTIAL*",
        "*_AUTH*",
        "*_PRIVATE_KEY*",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "DATABASE_URL",
        "REDIS_URL",
        "GITHUB_PAT",
        "SSH_AUTH_SOCK",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect()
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

/// Filter host environment variables.
/// Always scrubs keys matching `scrub_patterns` unless protected by `keep_env`.
/// When `apply_pure` is true, keeps ONLY keys listed in `keep_env`.
pub fn filter_host_env(
    host_env: &BTreeMap<String, String>,
    keep_env: &[String],
    scrub_patterns: &[String],
    apply_pure: bool,
) -> BTreeMap<String, String> {
    let protected: BTreeSet<&str> = keep_env.iter().map(String::as_str).collect();
    let mut out = BTreeMap::new();
    for (key, value) in host_env {
        let is_protected = protected.contains(key.as_str());
        let scrubbed = !is_protected && scrub_patterns.iter().any(|pat| glob_match(pat, key));
        if scrubbed {
            continue;
        }
        if apply_pure && !is_protected {
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    out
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
