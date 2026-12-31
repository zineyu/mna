# mna

一个使用 **Rust** 编写的极简 Nix-native Agent。

## 架构概览

工作区采用 7-crate 单向依赖分层：

```text
app (CLI / Headless / JSONL / Async TUI / TOML Config / Multicall CLI)
 ├── mna-agent   (AgentEngine, Single `shell` Tool, ContextPolicy, SessionController)
 ├── mna-tools   (Shell-internal Unix CLIs: mna-submit, mna-tools, mna-env; JSON I/O + Pipe + --help)
 ├── mna-store   (Async SQLite Actor + JSON Codec)
 ├── mna-env     (ProjectLocator, Git-aware FlakeCache, DevEnvMerger, NixEnvironment)
 ├── mna-model   (Stateless Streaming genai Client + DeterministicModel)
 └── mna-core    (Tagged Message, ToolResult, SessionStatus, RuntimeEvent, SessionStore)
```

- **强类型领域协议 (`core`)**：tagged enum `Message`、结构化 `ToolResult`（`ToolMetadata::Shell { exit_code, env_warning, submitted, .. }`，兼容反序列化旧版 `bash`）、统一 `SessionStatus`、`RuntimeEvent`（支持 `serde` JSONL 输出）与 `CancellationToken`。
- **单工具 + Shell 内 Unix CLI (`tools`)**：向模型**只暴露唯一一个 `shell` 工具**，其余工具均作为 Shell 内 `PATH` 上的 Unix 风格 CLI（通过 multicall 二进制软链自动注入），统一约定：
  - 支持 **JSON 输入**（管道 `stdin` 或 `--json <JSON>`，可与命令行参数组合覆盖）。
  - 输出 **JSON**（`stdout` 默认紧凑 JSON，`--pretty` 美化；错误为 `stderr` JSON 并返回非零退出码）。
  - 支持 **Unix 管道**（`|` 串联传递数据，空/非 TTY `stdin` 不阻塞）。
  - 全部提供 **`--help`**（含输入输出 schema 与管道示例）。
  - 内置工具：`mna-submit`（完成任务并提交摘要）、`mna-tools`（列出/查询可用 CLI 与 schema）、`mna-env`（读取当前 Nix 环境快照）。也可通过 `mna tool <name> [args...]` 直接调用。
- **无状态流式模型层 (`model`)**：`Model::generate(&self, ...)` 无内部可变统计状态，原生支持 `genai` SSE 流式文本/思考增量与重试通知；仅在 Anthropic adapter 上启用 `CacheControl::Ephemeral`。
- **自治 Nix 环境层 (`env`)**：
  - 自动检测 `<project_root>/flake.nix`（git 跟踪使用 `git+file://`，未跟踪使用 `path:`）与 `<project_root>/.mna/flake.nix`（自动写入 `.gitignore` 为 `*`）。
  - 双 flake 独立求值 + `SHA-256` 指纹缓存（git-aware `git ls-files`），支持磁盘缓存 LRU 清理与 `mna env clean`。
  - Rust 侧合并 `PATH`、`env`、`bashFunctions`、`shellHook`，在单个 bash 会话中保留非导出变量、数组与函数。
  - LKG（Last-Known-Good）降级与自愈状态机完全内聚在 `NixEnvironment` 内部。
- **异步单写者 SQLite 存储 (`store`)**：独立 OS 线程承载 `rusqlite::Connection`，消息与指标单事务原子提交，列表查询直读标量列。
- **统一会话编排 (`agent`)**：`ToolRegistry` 可插拔工具系统、`ContextPolicy` 上下文压缩、独立 `TurnBudget` 与 `SessionBudget`、`SessionController` 统一驱动 CLI 与 TUI。

## 快速开始

### 构建与安装

```bash
# 通过 flake 构建（生成 mna 二进制及 mna-submit/mna-tools/mna-env 符号链接）
nix build .
./result/bin/mna --help
./result/bin/mna env init --print
./result/bin/mna tool mna-tools --help
```

### 配置 (`config.toml`)

配置按优先级合并：`内置默认 < <agent_dir>/config.toml < <project_root>/.mna/config.toml < 环境变量 < CLI 参数`。

```toml
[model]
provider = "openai"
model_name = "gpt-4o"
streaming = true
prompt_caching = true
# input_cost_per_million = 2.5
# output_cost_per_million = 10.0

[agent]
step_limit = 30
cost_limit = 3.0
wall_time_limit_secs = 600
max_context_tokens = 128000
keep_recent_tool_results = 6

[nix]
pure = false
keep_env = ["HOME", "USER", "TERM", "LANG", "LC_ALL", "TMPDIR"]
watch_files = []
timeout = 60
cache_max_entries = 8
```

### 常用命令

```bash
# TTY 下无参数启动默认进入交互式 TUI
mna
mna tui "Inspect the repo"

# 单次运行（支持 --format pretty|plain|jsonl）
mna run "Inspect the repo and fix failing tests" --model gpt-4o
mna run "Check status" --format jsonl --no-db

# 恢复会话（支持 session ID、latest 或 JSON 文件路径）
mna run --resume latest "Please continue and verify"

# 管理 Nix 环境与缓存
mna env init --print
mna env check --show-expr --cmd 'echo ok && jq -n "{flake_merged:true}"'
mna env clean

# 管理会话记录（list 默认只显示当前项目）
mna sessions list
mna sessions list --all
mna sessions show <id>
mna sessions export <id> -o session.json
mna sessions delete <id>
```

### TUI 快捷键

- `Enter` 发送 / `Shift+Enter` 或 `Alt+Enter` 换行
- `Ctrl+O` 折叠/展开工具输出
- `Ctrl+R` 显示/隐藏模型思考过程（reasoning）
- `Ctrl+L` / `End` 回到底部自动跟随
- `PgUp` / `PgDn` / 鼠标滚轮滚动
- `Esc` / `Ctrl+C` 取消当前轮次（再次 `Ctrl+C` 退出）
- 斜杠命令：`/help`、`/status`、`/clear`、`/continue`、`/quit`

## 测试与检查

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 包含真实 Nix daemon 的集成与 E2E 测试
cargo test --workspace -- --include-ignored --nocapture
```
