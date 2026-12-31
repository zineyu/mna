use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::control::ENV_TOOL_BIN_OVERRIDE;
use crate::protocol::{write_json_error, CliToolSpec};
use crate::tools::{EnvInfoCli, ListToolsCli, SubmitCli};

pub trait CliTool: Send + Sync {
    fn name(&self) -> &'static str;
    fn spec(&self) -> CliToolSpec;
    fn run(
        &self,
        args: &[OsString],
        stdin: &mut dyn Read,
        stdin_is_tty: bool,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> i32;
}

#[derive(Clone, Default)]
pub struct CliToolRegistry {
    tools: Vec<Arc<dyn CliTool>>,
}

impl CliToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(SubmitCli));
        reg.register(Arc::new(ListToolsCli));
        reg.register(Arc::new(EnvInfoCli));
        reg
    }

    pub fn register(&mut self, tool: Arc<dyn CliTool>) {
        let name = tool.name();
        if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == name) {
            *slot = tool;
        } else {
            self.tools.push(tool);
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn CliTool>> {
        self.tools.iter().find(|t| t.name() == name)
    }

    pub fn specs(&self) -> Vec<CliToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    pub fn dispatch(&self, tool_name: &str, args: &[OsString]) -> Option<i32> {
        let tool = self.get(tool_name)?;
        let stdin_is_tty = io::stdin().is_terminal();
        let mut stdin = io::stdin().lock();
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        Some(tool.run(args, &mut stdin, stdin_is_tty, &mut stdout, &mut stderr))
    }

    pub fn dispatch_argv0(&self, argv: &[OsString]) -> Option<i32> {
        let argv0 = argv.first()?;
        let base = Path::new(argv0).file_name()?.to_str()?;
        let tool_name = self.get(base)?.name();
        let mut tool_args = Vec::with_capacity(argv.len());
        tool_args.push(OsString::from(tool_name));
        tool_args.extend(argv.iter().skip(1).cloned());
        self.dispatch(tool_name, &tool_args)
    }
}

pub fn dispatch_argv0(argv: &[OsString]) -> Option<i32> {
    CliToolRegistry::with_builtins().dispatch_argv0(argv)
}

pub fn print_unknown_tool_error(name: &str) {
    let available = CliToolRegistry::with_builtins().names().join(", ");
    let mut stderr = io::stderr().lock();
    write_json_error(
        &mut stderr,
        name,
        &format!("unknown CLI tool `{name}`; available tools: {available}"),
    );
}

pub fn materialize_tool_bin_dir(
    dir: &Path,
    dispatcher_exe: &Path,
    tool_names: &[&str],
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for name in tool_names {
        let target = dir.join(name);
        if target.exists() || target.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&target);
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dispatcher_exe, &target)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::copy(dispatcher_exe, &target)?;
        }
    }
    Ok(())
}

pub fn resolve_tool_dispatcher() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(ENV_TOOL_BIN_OVERRIDE).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(override_path);
        if path.is_file() {
            return Some(path);
        }
    }

    let current = std::env::current_exe().ok()?;
    if let Some(name) = current.file_name().and_then(|n| n.to_str()) {
        if name == "mna" || name == "mna-tool" {
            return Some(current);
        }
    }

    let mut search_dirs = Vec::new();
    if let Some(parent) = current.parent() {
        search_dirs.push(parent);
        if let Some(grandparent) = parent.parent() {
            search_dirs.push(grandparent);
        }
    }

    for dir in search_dirs {
        for candidate_name in ["mna-tool", "mna"] {
            let candidate = dir.join(candidate_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}
