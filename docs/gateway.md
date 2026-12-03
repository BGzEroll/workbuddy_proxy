# WorkBuddy Proxy 使用说明

## 部署

`docker compose up -d --build` 在同一个容器内启动代理和 WebUI，默认监听 `0.0.0.0:8080`。健康检查访问 `GET /health`。Docker 以非 root 用户运行，并把 `gateway_data` 数据卷挂载到 `/app/data`。目录名沿用已有部署的数据卷定义，升级时保留原 Compose 项目名或挂载原卷。

| 环境变量 | 用途 |
| --- | --- |
| `WB_PORT` | 默认 8080，Compose 用于容器监听和宿主机端口 |
| `WB_GATEWAY_KEY` | 可选固定值，只有标准模型 API 使用。设置后通过 `Authorization: Bearer <key>` 发送 |
| `TZ` | 本地时区，自动签到时间按此计算 |
| `HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY` | 可选出站代理 |
| `WB_SWITCH_HOME` | 二进制直跑时可指定存储根，Compose 中使用 `/app/data` |

账号和配置位于存储根下的 `.wb-switch/`。备份整个卷即可保留登录状态、模型与账号顺序、自动化设置、积分和签到状态及请求日志。导出的账号备份含登录凭据。WebUI 无需管理员登录，适用于自己的可信局域网。

## 账号与自动化

- 国内版支持 OAuth 扫码、积分、签到。国际版使用网页授权，支持积分和 Token 刷新。国际版当前无签到接口。
- 逐个完成 OAuth 即可保存多个账号。模型编辑页中选择同档位、确实有模型授权的账号，用「上移」调整优先级。旧版本的单账号模型配置会读成只有一个账号的优先列表。
- 模型按顺序选中已登记、启用且凭据可用的首个账号。只有确认连接建立失败时才尝试后续账号。收到上游响应后，无论是 401、402、403、429 还是生成期间的网络异常，都返回对应错误。收到 `Retry-After` 时会将其转发给调用端。
- 账号管理页的「禁用推理」用于暂停该账号的模型请求。签到偏好在自动化页单独设置。自动签到按原有时间窗口调度，容器启动时核验，之后后台继续执行。可以按账号手动签到，也可以在自动化页一键签到。
- 后台每 30 分钟检查 Token 保活和积分。访问或查询时也会按设置惰性刷新已近到期的 Token；同账号的刷新操作串行执行。自动保活、签到和积分刷新在浏览器关闭后继续工作。

## 调用标准 API

`GET /v1/models` 返回已启用且有可选账号的模型 ID。下面调用其中一个实际已配置的 ID。

```bash
curl http://服务器IP:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"deepseek-v4-flash","messages":[{"role":"user","content":"你好"}],"stream":true}'
```

如果配置了固定 Key，再加上 `-H "Authorization: Bearer $WB_GATEWAY_KEY"`。省略 `stream` 或传 `false` 会返回普通 JSON。

代理向 WorkBuddy 的 `/v2/chat/completions` 请求上游 SSE。保留消息、工具定义、并行工具片段、思考字段和用量；非流式请求组装成同协议的 JSON。配置模型别名时根据映射替换出站模型 ID。上下文和系统提示词按原请求传递。缓存或用量字段在上游返回时保留，支持程度由实际模型决定。客户端断开会结束对应的推理 HTTP 请求。 [国内推理参考](https://github.com/Zhengyuuuui/workbuddy2api/blob/2f0b20a/server/codebuddy_client_demo.py) · [国际推理参考](https://github.com/Zhengyuuuui/workbuddy2api/blob/2f0b20a/server/workbuddy_ai_client_demo.py)

## 测试

```bash
npm ci
npm run build
npm test
cargo fmt -p wb-switch-core -p wb-switch-server -- --check
cargo clippy -p wb-switch-core -p wb-switch-server --all-targets
cargo test -p wb-switch-core -p wb-switch-server
```

Rust 测试使用临时账号数据和本地 Mock 推理服务，直接通过标准 HTTP 接口检查多账号选择、上游错误、请求取消、长上下文、SSE、工具调用、思考字段和用量。原有 core 测试覆盖了账号格式、并发刷新与签到窗口调度。
