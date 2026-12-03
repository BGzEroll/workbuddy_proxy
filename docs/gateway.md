# WorkBuddy Proxy 使用说明

## 部署

执行 `docker compose up -d --build`，访问 `http://服务器IP:8080`。默认时区为 `Asia/Shanghai`。修改访问端口时只改 Compose 的宿主机端口，例如 `"18081:8080"`。容器固定使用 8080，以非 root 用户运行，`GET /health` 用于健康检查。

代理、WebUI 和维护任务都在一个容器内运行，无需预先准备配置文件、API Key、Docker 网络或外部数据库。容器通过宿主环境提供的常规网络路径访问 WorkBuddy。

数据保存在 `gateway_data` 卷的 `/app/data/.wb-switch/`。升级时保留原 Compose 项目名或继续挂载原卷。旧部署通过 `WB_GATEWAY_KEY` 和 `WB_READ_TIMEOUT` 提供的值可在首次升级时随原配置一起迁移，随后可在 WebUI 修改并从部署配置移除旧变量。备份整个数据卷可以保留凭据和运行设置。WebUI 适用于可信局域网。

## 账号与模型

- 国内版支持 OAuth 扫码、自动及手动签到。国际版使用网页授权，也支持积分和 Token 刷新。签到默认开启且全天可签，可在自动化页设置时间窗口或排除账号。
- 新登录后启动签到和积分维护。自动、手动或一键签到成功后更新签到状态并唤醒该账号的积分刷新。若查询失败，仍展示最后一次成功的余额和最近错误。
- 在「模型与请求」选择账号可浏览最后一次成功的目录及更新时间，可以手动刷新、批量添加、手工填写上游模型 ID 或调整对外别名。开启后台预取后，登录后的目录也会保存在数据卷中。候选目录和实际调用权限分别记录。常规 API 调用或 WebUI 测试成功后，按账号、上游模型和当前登录身份记录验证结果。
- 模型编辑页按优先级选择同档位授权账号。候选账号停用后不再接收新请求，已开始的推理使用原账号。发送前可在连接建立失败时尝试下一账号。收到上游响应后，拒绝、额度、限流及生成期间的错误按原请求返回。

## 运行配置

- 「模型与请求」的 API 接入区显示协议、Base URL、模型 ID 和 curl 示例。可设置、修改、清空或复制固定 Key，保存后立即生效。
- 「自动化」管理自动签到、时间窗口、账号排除、Token 保活、积分刷新周期、模型目录预取、日志条数和 SSE 读取空闲超时。默认每 30 分钟查询积分，最多保留 200 条请求日志。
- 推理连接超时为 10 秒，读取空闲超时默认 900 秒，没有固定请求总时限。新请求使用保存后的超时设置。代理每 15 秒发送 SSE 保活，断开客户端连接会取消该次上游推理。
- 请求日志只保留元数据，后台每 5 秒批量保存变更，正常关闭时补写。

## 调用标准 API

模型请求使用 `GET /v1/models` 和 `POST /v1/chat/completions`。Base URL 为 WebUI 访问地址加 `/v1`。API Key 留空时可直接访问，设置后使用 `Authorization: Bearer <key>`。

```bash
curl http://服务器IP:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"deepseek-v4-flash","messages":[{"role":"user","content":"你好"}],"stream":true,"stream_options":{"include_usage":true}}'
```

代理使用 WorkBuddy 的原生 Chat Completions 流，保留消息、工具定义、并行工具片段、Tool Call ID、推理字段和用量。非流式调用返回普通 JSON。上游用空字符串占位的 `message.refusal` 会规范为 `null`，避免把普通译文误判为拒绝。流在收到所请求 choice 的结束状态和 `[DONE]` 后完成。即使最后一个 choice 已结束，后续用量事件仍会转发。WorkBuddy 国内版实测 `n: 2` 只返回一个 choice，代理会报告数量不符。

国内版 `deepseek-v4-flash` 已实测支持 `user`、`system`、助手历史、单工具、并行工具及工具结果回传，并分别接受 `none`、`low`、`medium`、`high`、`xhigh`、`max` 推理档位。实际推理内容和缓存用量以模型返回为准。加入 `developer` 消息时，上游返回 `11128` 渠道校验失败。代理保留原始消息角色及顺序，并转发上游错误码和请求 ID。

## 客户端兼容性

| 客户端 | 直连方式与实测边界 |
| --- | --- |
| Hermes Agent | 自定义 Provider 选 Chat Completions，填写 WebUI 显示的地址和模型。[Hermes Provider 文档](https://hermes-agent.nousresearch.com/docs/developer-guide/adding-providers) |
| OpenCode | 自定义 OpenAI 兼容 Provider 选 Chat Completions。[OpenCode Provider 文档](https://opencode.ai/docs/providers/#custom) |
| DeepSeek Harness | 自定义 Provider 可选 OpenAI Chat Completions。完整 Agent 任务对真实 WorkBuddy 的实测仍有 `11128` 渠道限制。[DeepSeek Harness Provider 文档](https://github.com/deepseek-ai/deepseek-harness/blob/master/docs/user/guide/providers.md) |
| Codex | 自定义模型 Provider 使用 Responses。当前 Chat Completions 不能直接作为其原生模型 Provider。[Codex 配置参考](https://developers.openai.com/codex/config-reference) |
| Claude Code | 网关模型调用使用 Anthropic Messages 等受支持的协议。当前 Chat Completions 不能直接作为其原生网关。[Claude Code 网关文档](https://code.claude.com/docs/en/llm-gateway-protocol#api-formats) |

本轮保留 Chat Completions 原生路径。Responses 和 Messages 还需要定义跨协议的消息、推理及工具事件转换，并分别验证真实客户端的多轮行为。现有 Chat Completions 入口覆盖已支持该协议的客户端。

## 验证

```bash
npm ci
npm run build
npm test
cargo fmt -p wb-switch-core -p wb-switch-server -- --check
cargo clippy --locked -p wb-switch-core -p wb-switch-server --all-targets -- -D warnings
cargo test --locked -p wb-switch-core -p wb-switch-server
docker compose up -d --build
```

Rust 测试直接访问标准 HTTP API 和本地 Mock WorkBuddy，覆盖账号与登录身份隔离、目录恢复、模型验证、请求取消、SSE 分片、长流、工具调用及错误。运行测试无需下游网关账号。
