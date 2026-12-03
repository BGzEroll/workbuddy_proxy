# WorkBuddy Proxy

个人局域网用的 WorkBuddy API 代理，基于 [WorkBuddy Switch](https://github.com/changexbc/workbuddy-switch)。在一个 Docker 容器中管理国内版和国际版账号，自动刷新登录凭据、签到和查询积分，并提供标准 OpenAI Chat Completions 接口。

## 启动

```bash
git clone https://github.com/BGzEroll/workbuddy_proxy.git
cd workbuddy_proxy
docker compose up -d --build
```

浏览器访问 `http://服务器IP:8080`。在「账号管理」登录 WorkBuddy，在「模型与请求」按账号发现候选模型、批量添加并设置对外别名，也可以手动填写真实模型 ID。按优先级添加拥有调用权限的账号。国内版自动签到默认开启，可在「自动化」中设置时间段或排除账号。API 接入参数和可选 Key 在 WebUI 管理。修改宿主机端口只需编辑 Compose 的端口映射。

| 配置 | 值 |
| --- | --- |
| Base URL | `http://服务器IP:8080/v1` |
| API Key | 留空，或填写 WebUI 设置的固定 Key |
| Model | 「模型与请求」中的对外模型 ID |

WebUI 可由局域网直接访问。账号、模型配置、签到记录和最近请求保存在 Compose 数据卷，重启或重建容器后会重新读取。

[配置、账号调度和测试说明](docs/gateway.md)
