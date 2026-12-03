# WorkBuddy Gateway 部署与协议

## 服务器部署

Docker Compose 以 UID/GID `10001:10001` 运行网关。镜像内嵌原 React WebUI，不需要桌面客户端。数据卷挂载至 `/app/data`，其中 `.wb-switch/` 保存账号、网关模型配置、积分数据和最近 100 笔请求。备份和恢复时请保留整个数据目录。管理会话保存在运行进程中，八小时过期，重启后重新登录。

| 环境变量 | 用途 |
| --- | --- |
| `WB_ADMIN_PASSWORD` | WebUI 管理员密码 |
| `WB_GATEWAY_KEY` | Sub2API 上游的 Bearer Key |
| `WB_PUBLISH_HOST` / `WB_PUBLISH_PORT` | 宿主机监听地址和端口，默认 `127.0.0.1:8080` |
| `WB_REQUEST_TIMEOUT` | 上游推理 HTTP 请求总超时，默认 300 秒 |
| `WB_MAX_CONCURRENCY` / `WB_ACCOUNT_CONCURRENCY` | 全局及每个账号并发上限，默认 4 / 1 |
| `WB_SECURE_COOKIE` | HTTPS 反代环境设置为 `true` |
| `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` | 上游网络代理 |
| `TZ` | 容器时区 |

从源码运行时先执行 `npm ci && npm run build`。然后用 `WB_SERVER_MODE=true` 启用服务器模式，可通过 `WB_BIND_HOST`、`WB_PORT`、`WB_SWITCH_HOME` 指定监听地址、端口和存储根，再用 Cargo 运行 `wb-switch-server`。容器默认设置上述运行参数。桌面模式保留原入口和行为。

网关管理 API 需要管理员会话。导出备份包含登录凭据，文件应与账号数据一同保管。请求日志只有请求 ID、模型、Provider、状态、耗时和上游返回的用量字段。网关请求使用固定官方域名，模型配置和调用参数不接受 URL。TLS 由 reqwest 验证。

## Sub2API 配置

若 Sub2API 在另一套 Compose 中，在 Gateway 目录创建 `docker-compose.override.yml`。将 `name` 换成 Sub2API 的实际 Docker 网络名。

```yaml
services:
  workbuddy-gateway:
    networks: [sub2api]
networks:
  sub2api:
    external: true
    name: sub2api_sub2api-network
```

在 Sub2API 账号管理选择 OpenAI、API Key，填 `http://workbuddy-gateway:8080/v1` 和网关密钥。账号的 Responses 支持模式设为「强制 Chat Completions」(`openai_responses_mode=force_chat_completions`)。Sub2API 识别末尾的 `/v1`，会追加 `/chat/completions`。在账号的模型映射中设置 Gateway 页的对外模型 ID。Sub2API 的账号并发应与网关对应的单账号上限一致。

使用 HTTP Docker 内网地址时，Sub2API 的 URL 设置必须允许该地址。官方 Compose 0.2.27 在 URL allowlist 关闭时使用 `SECURITY_URL_ALLOWLIST_ALLOW_INSECURE_HTTP=true` 允许 HTTP，`SECURITY_URL_ALLOWLIST_ALLOW_PRIVATE_HOSTS` 控制私网地址访问。保留 HTTPS allowlist 的部署可使用带可信证书的网关域名，并将该域名纳入白名单。 [Sub2API Compose 0.2.27](https://github.com/Wei-Shaw/sub2api/blob/v0.2.27/deploy/docker-compose.yml)

Sub2API 的客户端协议适配由 Sub2API 自身完成。该账号的 Chat 请求走原始转发。客户端选择其他协议时的转换能力与限制取决于 Sub2API 版本和分组配置。 [Sub2API 原始 Chat 转发](https://github.com/Wei-Shaw/sub2api/blob/v0.2.27/backend/internal/service/openai_gateway_chat_completions_raw.go) · [Sub2API Responses 转 Chat](https://github.com/Wei-Shaw/sub2api/blob/v0.2.27/backend/internal/service/openai_gateway_responses_chat_fallback.go)

## 协议与模型

| 端点 | 功能 |
| --- | --- |
| `GET /health` | 进程健康检查 |
| `GET /v1/models` | 当前配置中已启用且绑定可用账号的对外模型 ID |
| `POST /v1/chat/completions` | Chat Completions，支持 SSE 和非流式响应 |

WorkBuddy 的上游 `POST /v2/chat/completions` 接收 Chat 形态的 messages，返回 `choices[].delta`、`tool_calls` 和用量事件。国内版推理用 `https://copilot.tencent.com`，国际版用 `https://www.workbuddy.ai`。授权与刷新沿用原项目分档位的 `/v2/plugin` 接口。鉴权使用真实账号凭据和账号身份字段。 [原项目 OAuth](https://github.com/changexbc/workbuddy-switch/blob/22b318c/crates/wb-switch-core/src/modules/oauth.rs) · [国内推理参考](https://github.com/Zhengyuuuui/workbuddy2api/blob/2f0b20a/server/codebuddy_client_demo.py) · [国际推理参考](https://github.com/Zhengyuuuui/workbuddy2api/blob/2f0b20a/server/workbuddy_ai_client_demo.py)

Chat Completions 的请求字段最接近上游，本项目直接传递 messages、tools、tool_choice、parallel_tool_calls、reasoning_effort 和 response_format。出站只按配置替换请求模型 ID，并统一使用上游 SSE。非流式调用聚合可见内容、Reasoning、工具片段和上游用量，流式调用保留 Chat JSON 事件和值。返回的模型身份和用量取自上游。上游缺失缓存用量、Token 总量或模型字段时，网关不会估填。上游将工具调用编码在普通文本中的模型会继续返回原始文本。多模态、长上下文、服务端工具、结构化输出和具体 Reasoning 档位由模型能力决定，需要按真实账号测试。

`/v3/config` 的模型候选列表包含当前账号可能无法调用的条目，参考客户端还描述了客户端标识校验。网关使用管理员登记的真实模型 ID 和来源，上游返回拒绝时直接反馈。账号和模型显式绑定，所有推理都经过同一账号的并发限制。上游返回 `Retry-After` 时保留该响应头，并在限定时间内暂停同账号的推理。调用无自动换号或生成重试。 [候选模型探测参考](https://github.com/Zhengyuuuui/workbuddy2api/blob/2f0b20a/server/probe_models.py)

调研对照了 Switch Plus 的原生 Chat 路径与 SSE 聚合、Manager 的自定义上游转发，以及 CLIProxyAPI 的 Chat 协议转换测试。Gateway 使用独立的 Rust 适配实现，Sub2API 独立部署。 [Switch Plus](https://github.com/Hyact/workbuddy-switch-plus/blob/5015ac5/reverse-proxy/core/converter.py) · [WorkBuddy Manager](https://github.com/ithtelab/workbuddy-manager/blob/3f47e8d/server/routers/gateway.py) · [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI/tree/2609fdf/internal/translator/openai)

## 测试

```bash
npm ci
npm run build
npm test
cargo fmt -p wb-switch-core -p wb-switch-server -- --check
cargo clippy -p wb-switch-core -p wb-switch-server --all-targets
cargo test -p wb-switch-core -p wb-switch-server
```

Rust 测试通过本地 Mock 验证协议字段、任意 SSE 分片、多个工具调用、Reasoning、用量、错误和断连。Docker 联调可用 `tests/mock_upstream.py` 模拟上游，将测试网关的 `WB_MOCK_UPSTREAM` 指向其服务地址。Mock 模式使用独立 Gateway 实例，在 WebUI 启用 Mock Provider；测试流量不携带 WorkBuddy 凭据。用 `tests/sub2api_smoke.py --help` 查看接入测试参数，脚本通过环境变量读取两个管理员密码和网关密钥。

真实上游验收由实际账号授权开始，分别核对国内版和国际版的账号入库、积分、Token 刷新、模型调用与工具往返。由真实响应进一步确认 Reasoning、Prompt Cache、Token Usage，以及具体模型的上下文限制。

### 当前联调结果

在 Debian 13 测试机通过 Sub2API 0.2.27 自定义 OpenAI API Key 账号，验证了后台连通性测试、模型列表、流式和非流式 Chat、两个并行工具调用、多轮工具结果回传、Reasoning、缓存用量及 HTTP 429 和 `Retry-After`。注入上游 401 时，Gateway 向 Sub2API 返回 401，Sub2API 向客户端返回 502 并暂停该测试账号的调度。该注入测试完成后已恢复 Mock 账号的调度。

已在测试机验证国内版和国际版 OAuth 都能生成验证链接，授权前的轮询返回等待状态。真实账号入库、积分、推理和模型能力仍需授权后验证。Mock 实例使用独立数据卷，重建及重启后账号备份、模型设置与请求记录均可读取。
