# herdr-codebuddy-native · V1.0

本仓库在 [Herdr](https://github.com/herdrdev/herdr) 中加入 CodeBuddy Code 原生集成。开发基线为 **Herdr 0.9.5 的 master 开发快照**。移植时请以表中的完整提交号为准，直接从上游 `v0.9.5` 标签计算差异会混入其他上游改动。

| 项目 | V1.0 基线 |
| --- | --- |
| 上游仓库 | [herdrdev/herdr](https://github.com/herdrdev/herdr) |
| 上游提交 | [`fc0f99a5c54e40e60270c4f91c20ebaef03bb924`](https://github.com/herdrdev/herdr/commit/fc0f99a5c54e40e60270c4f91c20ebaef03bb924) |
| 提交日期和标题 | 2026-12-05 · `docs: publish preview documentation` |
| 本仓库版本 | Git 标签 `V1.0`，默认分支 `main` |
| 程序版本 | 保留上游 Cargo 版本 `0.9.5`，可用 `git describe --tags --exact-match` 核对检出的定制版本 |
| 实机验证 | Windows x86_64、PowerShell、CodeBuddy Code 2.191.3 和 2.191.5 |

## 原生集成

Herdr 通过前台进程和终端画面识别 CodeBuddy 的工作、空闲及等待审批状态。未安装 Hook 时也能识别状态。安装后，SessionStart Hook 上报主会话 ID，支持在 Herdr 重启后通过 `codebuddy --resume <id>` 继续对话。恢复后请核对当前模型，启动时的模型参数不会自动重放。

Settings 和首次引导支持安装与修复。客户端和服务端同时支持 `integration.list_v2` 和 `integration.install_v2` 时，界面才显示 CodeBuddy。旧版连接继续使用 v1。

## 从源码构建和安装

使用仓库的 Rust 工具链、Zig 0.16.0、Python 3 和 just。Windows 需要 MSVC 与 Windows SDK。以下命令适用于新克隆的本仓库。

```powershell
git switch --detach V1.0
just build
& .\target\release\herdr.exe integration status
```

Windows 部署时将 `herdr.exe`、`conpty` 和 `THIRD-PARTY-NOTICES` 一起复制到独立目录。点击 Windows 通知跳转依赖配套的 `OpenConsole.exe`。下方上游 README 中的安装与更新命令面向官方版本，可能替换本地定制版。

**从旧 Bridge 迁移时先备份 CodeBuddy 配置和 Herdr 会话。** 退出 CodeBuddy，检查旧 Hook 分组，保留同组的第三方命令和部署目录中的自定义文件。使用旧插件的 Remove CodeBuddy hooks 操作移除注册及报告脚本，再禁用插件。仅禁用插件仍会留下 Hook。确认冲突已清除后执行以下命令。

```powershell
& .\target\release\herdr.exe integration install codebuddy
& .\target\release\herdr.exe integration status
```

预期状态为 `codebuddy: current`。保存工作后，使用定制版启动服务并新开 CodeBuddy 窗格。旧快照可能仍优先使用 Bridge 留下的恢复命令。回退时先用定制版执行 `integration uninstall codebuddy`，再恢复旧插件及其注册。详见[集成说明](docs/next/website/src/content/docs/integrations.mdx)。

## 后续移植和升级

从私有仓库全新克隆后，`origin` 指向本仓库。首次添加上游远端后，可以直接查看本版的完整改动。

```bash
git remote add upstream https://github.com/herdrdev/herdr.git
git fetch upstream master --no-tags
git diff --stat fc0f99a5c54e40e60270c4f91c20ebaef03bb924 V1.0
git log --oneline fc0f99a5c54e40e60270c4f91c20ebaef03bb924..V1.0
```

V1.0 的定制改动集中在一个提交中。先选定并记录新的上游提交，再从新基线创建移植分支。以下示例采用刚获取的 `upstream/master`，后续版本请使用对应的定制提交范围。

```bash
git switch -c port/codebuddy-next --no-track upstream/master
git rev-parse HEAD
git cherry-pick V1.0
just check
python scripts/agent_detection_manifest_check.py
```

遇到冲突时先解决并执行 `git cherry-pick --continue`，再运行检查。重点复核以下位置。

| 范围 | 主要文件 |
| --- | --- |
| 进程和画面检测 | `src/detect/`、`scripts/agent_detection_manifest_check.py` |
| Hook 注册、修复及卸载 | `src/integration/codebuddy.rs`、`src/integration/assets/codebuddy/` |
| 会话身份及恢复 | `src/terminal/state.rs`、`src/agent_resume.rs`、`src/persist/restore.rs` |
| CLI、API 与设置页 | `src/cli/integration.rs`、`src/api/schema/`、`src/app/api/integrations.rs`、`src/client/shell/` |

升级时保留旧接口兼容性，重新检查上游是否已包含 CodeBuddy 或发布检测清单。更新本表中的基线、日期和版本，复测审批、后台通知、双击 Esc 中断、冷重启恢复及卸载回退。V1.0 尚未完成原生 Unix 和混合版本 SSH 实机验证。

上游许可证见 [Apache-2.0](LICENSE)。以下保留上游项目说明。

---

# herdr


<p align="center">
  <img src="assets/logo.png" alt="herdr" width="100" />
</p>

<p align="center">
  <a href="https://herdr.dev">herdr.dev</a> · <a href="#install">install</a> · <a href="https://herdr.dev/docs/quick-start/">quick start</a> · <a href="https://herdr.dev/docs/">docs</a>
</p>

<p align="center">
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-666666?labelColor=333333" alt="Apache 2.0 license" /></a>
  <a href="https://github.com/herdrdev/herdr/releases"><img src="https://img.shields.io/github/downloads/herdrdev/herdr/total?labelColor=333333&color=666666" alt="total GitHub release downloads" /></a>
  <a href="https://github.com/herdrdev/herdr/stargazers"><img src="https://img.shields.io/github/stars/herdrdev/herdr?labelColor=333333&color=666666&logo=github" alt="GitHub stars" /></a>
  <a href="https://github.com/herdrdev/herdr/releases/latest"><img src="https://img.shields.io/github/v/release/herdrdev/herdr?label=release&labelColor=333333&color=666666" alt="latest stable release" /></a>
  <a href="https://formulae.brew.sh/formula/herdr"><img src="https://img.shields.io/homebrew/v/herdr?label=homebrew&labelColor=333333&color=666666" alt="Homebrew version" /></a>
  <a href="https://x.com/herdrdev"><img src="https://img.shields.io/badge/follow-%40herdrdev-000000?logo=x&logoColor=white" alt="follow @herdrdev on X" /></a>
</p>

---

https://github.com/user-attachments/assets/043ec09f-4bdd-41d5-aee0-8fda6b83e267

**the runtime your coding agents live on.**

- **detach without stopping work** — herdr keeps terminals running in a background server when you close the client or lose your SSH connection. after a server or machine restart, herdr restores the saved layout and can resume supported agent sessions; the original processes do not survive. [session state →](https://herdr.dev/docs/session-state/)
- **several machines, one window** — keep local work and saved ssh machines together, with a combined agent list and independent reconnects. [remote machines →](https://herdr.dev/docs/connecting-machines/)
- **never hunt for the stuck one** — every pane is marked working, blocked, or idle. when an agent stops and needs an answer, herdr says so.
- **agent-native** — agents drive herdr through the cli and socket api: they can spawn panes, prompt each other, and wait until another agent is genuinely blocked. [agent skill →](https://herdr.dev/docs/agent-skill/)
- **runs what you already run** — claude code, codex, cursor, opencode, grok and the rest. herdr doesn't wrap or replace them; it owns their terminals. building an agent? [add herdr support →](https://herdr.dev/docs/add-herdr-support/)
- **keyboard and mouse, both first-class** — tmux-style prefix keys *and* click, drag, split. pick per moment, not per tool.
- **plugins** — extend panes and workflows. [browse the marketplace →](https://herdr.dev/plugins/)
- **one rust binary, no electron** — runs in whatever terminal you already use.

---

## install

```bash
curl -fsSL https://herdr.dev/install.sh | sh
```

or `brew install herdr` · `mise use -g herdr` · windows: `powershell -ExecutionPolicy Bypass -c "irm https://herdr.dev/install.ps1 | iex"` · [endpoint-protected Windows](https://herdr.dev/docs/windows-beta/) · [binaries](https://github.com/herdrdev/herdr/releases)

then start it where the work lives:

```bash
herdr
```

run your agents, split panes, walk away. `ctrl+b q` detaches, `herdr` reattaches. [quick start →](https://herdr.dev/docs/quick-start/)

## docs

everything lives at [herdr.dev/docs](https://herdr.dev/docs/): [quick start](https://herdr.dev/docs/quick-start/) · [concepts](https://herdr.dev/docs/concepts/) · [supported agents](https://herdr.dev/docs/agents/) · [keyboard](https://herdr.dev/docs/keyboard/) · [configuration](https://herdr.dev/docs/configuration/) · [session state](https://herdr.dev/docs/session-state/) · [connecting machines](https://herdr.dev/docs/connecting-machines/) · [remote](https://herdr.dev/docs/persistence-remote/) · [integrations](https://herdr.dev/docs/integrations/) · [add herdr support to your agent](https://herdr.dev/docs/add-herdr-support/) · [plugins](https://herdr.dev/docs/plugins/) · [socket api](https://herdr.dev/docs/socket-api/)

## thanks

every past sponsor and backer is listed in [SPONSORS.md](./SPONSORS.md) — thank you 🐑

enterprise / partnership: hey@herdr.dev

## agent instructions

if you are an ai agent helping with this repository, read [`AGENTS.md`](./AGENTS.md) before making changes and read [`CONTRIBUTING.md`](./CONTRIBUTING.md) before opening issues or PRs.

## development

```bash
git clone https://github.com/herdrdev/herdr
cd herdr
cargo build --release

just test        # unit tests
just check       # formatting, tests, and maintenance checks
```

## license

Herdr is licensed under the [Apache License 2.0](LICENSE).
