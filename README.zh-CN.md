# Loom

[English](./README.md) | 简体中文

**本机专用的 Rust 模型统一网关与回环可观测管控台。**

Loom 通过单一本机回环守护进程（`127.0.0.1:4319`）统一代理 OpenAI、Anthropic 及多模态/工具能力请求；上游供应商 API Key 仅保存在本机私有目录（`0700` 目录下的 `0600` 文件），各客户端只持有本机入口密钥（`hub.key`）。Loom 基于纯 Rust（`edition = "2024"`，Rust `1.89+`）构建与运行，运行时不依赖 Python 或 Node.js。

---

## 概览与边界

- **仅限本机回环**：推理网关监听 `127.0.0.1:4319`，管理管控台监听 `127.0.0.1:4320`。
- **严格计费隔离**：不同计费套餐分开配置，绝不自动重试生成，也不跨供应商隐式回退。
- **明确非目标**：**不包含**厂商额度面板、账号用量抓取脚本、浏览器扩展或自动放行/审批跳过启动器。
- **兼容命名**：主命令与仓库为 `loom`（`xdlkc/loom`），同时保留 `modelhub` 命令别名、`hub/` 客户端前缀、`4319` 端口与 `ModelHub` 数据目录。

---

## 快速开始

需要 [Rust 工具链](https://rustup.rs/) 与 C 编译器（macOS Xcode Command Line Tools 或 Linux `cc`）。

```sh
./setup.sh        # 检查工具链、编译 release 二进制、配置自启动并构建 macOS Loom.app
loom              # 打开终端交互控制中心
```

也可手动构建并通过 CLI 管理：

```sh
cargo build --release --locked
./target/release/loom init
./target/release/loom add             # 隐藏输入添加供应商或轮换 Key（--custom 配置自定义 HTTPS）
./target/release/loom serve           # 前台启动网关（127.0.0.1:4319）
loom console                          # 打开网页工作台 http://loom.localhost:4320/
loom app                              # 构建并打开 macOS 原生应用 ~/Applications/Loom.app
loom doctor --ping                    # 检查权限、客户端同步状态与单 Token 连通性
loom models                           # 离线列出已配置的供应商和网关模型
loom update                           # 拉取 main 编译并平滑重启，原配置与密钥不变
loom --version                        # 包版本、Git 提交和 UTC 构建时间
```

控制台页脚显示运行中服务的构建。如果和命令行不一致，请核对安装的服务，更新后刷新已打开的网页。无 Git 元数据的源码归档会显示「提交未知」。提交号标识源码 checkout 的 HEAD，不包含未提交的改动。

`loom models [PROVIDER] [--json]` 直接读取本机供应商配置，无需启动网关。命令列出全部已配置的供应商、启用状态和 Key 保存状态，模型清单与 `GET /v1/models` 一致，包含内置模型。已停用的供应商显示空模型清单。可按路由前缀或配置 ID 筛选（例如 `loom models deepseek`）。`--json` 输出 `providers` 数组，包含模型 ID、上下文窗口和最大输出 Token 数。未知的数值在文本中显示为 `-`，在 JSON 中为 `null`。命令不会输出 Key 内容。

---

## 支持的供应商

| 编号 | 预设 ID | 供应商 | 所需凭据 | 默认模型 / 目录 |
| --- | --- | --- | --- | --- |
| 1 | `zenmux` | ZenMux | 推理 API Key | Claude 5.5 系列 + 内置公共目录 |
| 2 | `glm` | GLM 国内 Coding Plan | 套餐 API Key | `glm-5.3`、`glm-5.3-flash`、`glm-5.3-flashx`、`glm-5.4` + 公共目录 |
| 3 | `minimax` | MiniMax 国内订阅 | 订阅 Key | `MiniMax-M3.1-Flash`、`MiniMax-M4` |
| 4 | `deepseek` | DeepSeek API 钱包 | 开放平台 API Key | `deepseek-flash`、`deepseek-v4-pro` |
| 5 | `kimi` | Kimi Code 国内订阅 | Kimi Code API Key | `k3.1-pro`、`k3.1-pro-highspeed`、`k3.2-flash` + 公共目录 |
| 6 | `longcat` | LongCat 美团开放平台 | LongCat API Key | `LongCat-2.5` |
| 7 | `openai` | OpenAI 官方 API | 平台 API Key（`sk-...`） | `gpt-5.4-mini`、`gpt-5.4`、`gpt-6.2-sol` + 公共目录 |

目前共有 25 个厂商预设。新增阿里云百炼（国内按量 / Coding Plan）、火山方舟 Coding Plan、Moonshot 开放平台、Z.ai 国际 Coding Plan、硅基流动国内、小米 MiMo、Gemini API、xAI、OpenRouter、Groq、Mistral、Cerebras、Together、Fireworks、OpenCode Go 和 Ollama Cloud。完整清单见[按端点划分的模型目录](catalog/compatible.json)。可运行 `loom add qwen-coding mimo openrouter` 或在网页控制台选配，`loom models --json` 只列出已经配置的通道。

百炼 Token Plan 用 `loom add qwen-token`，只需输入套餐专用的 `sk-sp-` Key。内置[离线文本及图像理解模型清单](catalog/qwen-token.json)，支持 OpenAI Chat Completions 和 Anthropic Messages，用于交互式工具，不适用于脚本、批量任务或应用后端。与按量 `qwen`、Coding Plan `qwen-coding` 分开。

新增预设以 OpenAI 兼容聊天为主，不接管厂商 OAuth、网页订阅登录，也不代表账号一定有模型权限。原有厂商专用能力保持不变。自定义 HTTPS 端点仍使用 `loom add --custom`。Hermes 可把 Loom 配成自定义 OpenAI 兼容后端；Loom 不会自动修改 Hermes 配置。

多机公共模型目录（`catalog/*.json`）、`providers.json` 配置示例及 `loom proxy` / 自启动服务详情见 [docs/gateway-api.md](docs/gateway-api.md)。

---

## 网关与统一能力接口

Loom 同时提供**字节级原样透传**与**跨供应商统一能力协议**：

- **OpenAI 与厂商原生透传**：`http://127.0.0.1:4319/v1`（通过 `<prefix>/<model>` 或 `x-loom-provider` 路由）与 `http://127.0.0.1:4319/p/<prefix>/v1`（原生模型名）——覆盖对话、Responses、FIM（`/beta/completions`）、Embedding、生图、语音合成/识别/Realtime WS、文件、批处理，以及 DeepSeek Tools、GLM PaaS v4 工具、MiniMax HTTP/`wss` TTS/视频/音乐与 Moonshot tokenizer/caching。
- **Anthropic 原生接口**：`http://127.0.0.1:4319`（`POST /v1/messages`、`POST /v1/messages/count_tokens`）。
- **Loom 统一能力协议**：`http://127.0.0.1:4319/u/v1`——为 OpenAI、DeepSeek、GLM、MiniMax、Moonshot 提供统一请求与响应规范，涵盖 `capabilities`、`speech`、`voices`、`transcriptions`、`images`、`embeddings`、`videos`、自路由异步 `tasks/{task_id}`、`music`、`search`、`fetch`、`ocr` 与 `tokens`。

完整端点清单、厂商支持矩阵与错误码见 [docs/gateway-api.md](docs/gateway-api.md) 与 [docs/unified-protocol.md](docs/unified-protocol.md)。

---

## 可观测性与客户端同步

- **本机工作台（`loom console` / `Loom.app`）**：提供新手引导、供应商/模型管理、出站代理设置、延迟/TTFT/缓存统计、脱敏请求详情与本机原生会话回放（SQLite 仅存本机 `0600` 文件）。详见 [docs/observability.md](docs/observability.md)。
- **客户端同步（`loom sync`）**：自动备份并同步 `pi`、`OpenCode V2` 与 `Claude Code` 配置（含 `tests/pi-thinking.mjs` 验证的各厂商思考档位适配），上游密钥永不写入客户端文件。详见 [docs/gateway-api.md](docs/gateway-api.md) 与 [prototypes/session-workspace/README.md](prototypes/session-workspace/README.md)。

---

## 技术文档索引

- [docs/gateway-api.md](docs/gateway-api.md) — 透传网关端点、供应商非对话接口、配置结构、客户端同步与安全模型
- [docs/unified-protocol.md](docs/unified-protocol.md) — Loom 统一能力协议（`/u/v1/*`）完整规范与厂商矩阵
- [docs/observability.md](docs/observability.md) — 本机可观测规范、计量口径与会话关联规则

---

## 验证与生态集成

```sh
cargo test --locked
cargo fmt --check
cargo clippy --locked -- -D warnings
```

在周边工具生态中，Loom 作为统一的本机模型网关，为 [`verba`](https://github.com/xdlkc/verba)、[`gloss`](https://github.com/xdlkc/gloss) 与 [`llm-texas-holdem`](https://github.com/xdlkc/llm-texas-holdem) 等应用提供本机推理入口。
