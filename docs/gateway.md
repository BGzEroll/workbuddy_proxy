# WorkBuddy Proxy 运行说明

## 服务和数据

Docker Compose 启动一个 Linux 容器，服务监听 `0.0.0.0:8080`，默认使用 `/app/data` 和 `Asia/Shanghai`（本机运行时可用 `WB_SWITCH_HOME` 指定数据目录）。WebUI 可在可信局域网直接打开，标准模型 API 使用 Bearer 鉴权。第一次启动取 32 字节系统随机数，经无填充 Base64URL 编码并加上 `sk-`，原子写入 `api-key`。WebUI 可查看并复制。

数据卷保存 `accounts.json`、`api-key`、`account-observations.json`、`checkin-history.json` 和 `requests.json`。保留旧部署的数据卷可继续使用旧容器。新部署使用 `workbuddy_data`。

## 自动维护

- 登录及重新授权会唤醒维护任务。国内版在启动时与每个签到日检查状态，只有上游确认待签到才提交。临时错误约每五分钟重试，成功后立即触发对应账号的积分更新。国际版跳过签到。
- 每五分钟检查 Token。接近过期时自动刷新，并为有有效 Refresh Token 的账号每日保活。每个账号串行刷新，旧登录的异步结果无法覆盖新登录。
- 登录后及每三十分钟获取积分和模型目录。「刷新余额」可以立即查询单个账号，并与正在进行的同账号查询合并。失败时保留最近成功的数据。普通推理成功后记录模型验证结果。账号删除后清理状态快照。
- 最近两百条请求日志每五秒批量写盘，正常关闭会再刷新一次。日志页可按模型筛选，展示上游报告的输入、输出、缓存命中、未命中、写入 Token 及本次消耗的积分。缺失字段和升级前未采集的字段显示为「—」，上游明确返回零时显示为 0。输入 Token 命中率以同时报告输入与命中数的请求为样本，按 Token 数加权。

## 模型接口

| 路径 | 方法 |
| --- | --- |
| `/v1/models` | GET |
| `/v1/chat/completions` | POST |
| `/health` | GET |

模型列表汇总启用推理且凭据可用的账号的目录和成功调用记录，并忽略旧登录状态。模型创建时间未提供时，列表中的 `created` 为 `0`。WebUI 区分目录候选和真实验证结果。[OpenAI 模型列表格式](https://developers.openai.com/api/reference/resources/models/methods/list)

推理按账号列表顺序选择当前可用账号，国内版和国际版使用各自的上游地址。模型 ID 和消息原样送到上游，目录只用于展示。一旦上游收到请求，状态码、上游错误码、请求 ID 和适用的 `Retry-After` 随结果返回。只有明确的连接建立失败可尝试下一账号。

上游生成使用 SSE。流式响应保留各选择、工具调用、推理和最终用量，发送正确的结束标记。非流式响应由同一组上游事件汇总为 Chat Completion。空的上游 `refusal` 转为 `null`。连接超时为十秒，读取空闲超时为九百秒，流式保活为十五秒，正常生成没有总时限。

工具、推理、结构化输出、多模态、上下文长度和缓存命中取决于模型和账号的实际权限及上游返回。若上游对 `developer` 消息返回渠道校验错误 `11128`，代理保留该错误。

对 `hy4flash`、`hy4flash-free`、`hy4std`，代理在 WorkBuddy 上游请求中设置稳定的 `X-Conversation-ID`。优先取客户端的 `X-Conversation-ID`，其次为 `X-Session-ID`，再其次为请求体的 `prompt_cache_key`，按账号和模型派生 UUID。普通 Chat Completions 客户端无需配置；代理用截至首条用户消息的开场内容派生同一个标识，后续追加消息可复用。相同开场的独立对话会共享此标识；需要区分会话或在压缩历史后维持标识时，请为每个会话提供独立且固定的 ID。实际命中以响应 `usage` 为准。[WorkBuddy 国内渠道缓存对照实验](https://github.com/dsh-plugin-lab/dsh-workbuddy-bridge/issues/47)
