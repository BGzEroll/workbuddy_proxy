# WorkBuddy Proxy

个人局域网用的 WorkBuddy API 代理，基于 [WorkBuddy Switch](https://github.com/changexbc/workbuddy-switch)。在一个 Docker 容器中管理国内版和国际版账号，自动刷新登录凭据、签到和查询积分，并提供标准 OpenAI Chat Completions 接口。

## 启动

```bash
docker compose up -d --build
```

浏览器访问 `http://服务器IP:8080`。在「账号管理」登录 WorkBuddy，在「模型与请求」登记真实模型 ID，按优先级添加有权使用该模型的账号。国内版可在「自动化」中启用自动签到并设置时间段。可从 `.env.example` 复制 `.env` 修改端口、时区或填写可选的 `WB_GATEWAY_KEY`。

| 配置 | 值 |
| --- | --- |
| Base URL | `http://服务器IP:8080/v1` |
| API Key | 留空，或填写 `WB_GATEWAY_KEY` 的值 |
| Model | 「模型与请求」中的对外模型 ID |

WebUI 可由局域网直接访问。账号、模型配置、签到记录和最近请求保存在 Compose 数据卷，重启或重建容器后会重新读取。

[配置、账号调度和测试说明](docs/gateway.md)
