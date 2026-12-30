# mini-nix-agent

一个使用 **Rust** 编写的极简 `agent` 实现

## 核心特性

- **纯 Flake 管理默认 Shell**：内置模板 [nix/default-flake.nix](nix/default-flake.nix)（基于 `pkgs.mkShellNoCC`，含 `bash`、`coreutils`、`findutils`、`gnugrep`、`gnused`、`diffutils`、`patch`、`git`、`ripgrep`、`fd`、`jq`、`python3` 及 `PAGER=cat` 等非交互环境变量）。
- **项目内隐藏目录保存专有 `flake.nix`**：
  - 自动通过 `git rev-parse --show-toplevel` 检测项目根目录。
  - 默认存放在 `<project_root>/.mini-nix-agent/flake.nix`（自动写入 `.mini-nix-agent/.gitignore` 为 `*`，避免污染 git status；可通过 `--agent-flake` 覆盖）。
  - 同一仓库的不同子目录共享同一份专有 `flake.nix`；缓存文件与 SQLite 会话数据库存放在 `~/.config/mini-nix-agent/`（可通过 `MINI_NIX_AGENT_DIR` / `--agent-dir` 覆盖）。
- **运行时合并两个 `flake.nix`**：
  - 自动检测 `<project_root>/flake.nix`（git 跟踪使用 `git+file://`，未跟踪使用 `path:`；可用 `--flake` 显式指定或 `--no-flake` 禁用）。
  - 分别通过 `nix print-dev-env --json --impure --expr ...` 求值并独立缓存两份 devShell，在 Rust 侧合并 `packages`（`PATH` 等路径变量）、`env`、`bashFunctions` 与 `shellHook`，在同一个 bash 会话中执行命令以保留非导出变量、数组与函数。
  - 若项目没有 `flake.nix`（或 flake 没有 `devShells`），自动回退为单独使用专有 `flake.nix`。
- **允许 Agent 编辑自身环境**：系统提示词直接给出 `{{ agent_flake_nix }}` 的绝对路径，并明确说明 Agent 可以编辑该 `flake.nix` 来添加 `inputs`、`packages`、`env` 或 `shellHook`，修改在下一条命令立即生效。
- **环境变量过滤与进程控制**：默认清理 `*_API_KEY`、`*_SECRET*`、`*_TOKEN`、`*_PASSWORD`、`*_CREDENTIAL*`、`*_AUTH*`、`*_PRIVATE_KEY*`、`AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY`、`DATABASE_URL`、`REDIS_URL`、`GITHUB_PAT`、`SSH_AUTH_SOCK` 等变量；`--pure` 仅保留白名单环境变量并设置 `IN_NIX_SHELL=pure`（不隔离文件系统或网络）。每次命令在独立进程组运行，超时或收到 `SIGINT`/`SIGTERM` 时自动 `killpg`。

## 快速开始

### 1. 构建与运行

```bash
# 通过 flake 构建（同时运行单元测试）
nix build .
./result/bin/mini-nix-agent --help
./result/bin/mna shell-init --print

# 进入开发环境
nix develop

# 运行 flake check
nix flake check
```

> 本地快速验证可使用 `--no-write-lock-file --override-input nixpkgs nixpkgs` 复用系统 flake registry 中的 `nixpkgs`。

### 2. 初始化与检查项目专有 `flake.nix`

```bash
# 初始化（若不存在则从 nix/default-flake.nix 生成）并打印路径与内容
mini-nix-agent shell-init --print

# 重置为默认模板
mini-nix-agent shell-init --reset

# 检查最终合并环境（项目 flake.nix + 专有 flake.nix）并执行探测命令
mini-nix-agent shell-check --show-expr --cmd 'echo ok && jq -n "{flake_merged:true}"'

# 开启 pure 隔离模式探测
mini-nix-agent shell-check --pure --cmd 'echo "PAGER=$PAGER"'
```

### 3. 运行 Agent

模型请求通过 `genai` 统一发送，`--provider` 接受任意 `genai` adapter 名（`openai`、`anthropic`、`gemini`、`deepseek`、`ollama` 等），省略时按模型名推断。

```bash
# OpenAI-compatible（默认读取 OPENAI_API_KEY / OPENAI_BASE_URL）
export OPENAI_API_KEY="sk-..."
mini-nix-agent run -t "Inspect the repo and fix failing tests" --model gpt-4o

# Anthropic（自动根据 claude* 推断，读取 ANTHROPIC_API_KEY / ANTHROPIC_BASE_URL）
export ANTHROPIC_API_KEY="sk-ant-..."
mini-nix-agent run -t "Refactor cli.rs" --model claude-sonnet-4-20250514

# 无头自动执行 + pure 隔离 + 自定义 agent 存储目录 + 保存 trajectory
mini-nix-agent run \
  -t "Add needed tools to your flake.nix and run tests" \
  --pure \
  --agent-dir ~/.config/mini-nix-agent \
  -o run.traj.json

# 启动基础交互式 TUI（支持多轮追问、实时流式输出、滚动与折叠、斜杠命令 /help）
mini-nix-agent tui
mini-nix-agent tui -t "Inspect the repo" --model gpt-4o
mini-nix-agent run --tui -t "Inspect the repo"
```

## 测试与检查

```bash
# 格式检查与 Clippy
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# 运行单元测试
cargo test

# 运行全部测试（含真实 flake.nix + 专有 flake.nix 合并与自编辑 E2E 测试）
cargo test -- --include-ignored --nocapture
```
