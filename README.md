# WorkBuddy Proxy

个人局域网用的 WorkBuddy API 代理，基于 [WorkBuddy Switch](https://github.com/changexbc/workbuddy-switch)。在一个 Docker 容器中管理国内版和国际版账号，自动刷新登录凭据、签到和查询积分，并提供标准 OpenAI Chat Completions 接口。

## 启动

```bash
git clone https://github.com/BGzEroll/workbuddy_proxy.git
cd workbuddy_proxy
docker compose up -d --build
```

浏览器访问 `http://服务器IP:8080`，在「账号管理」登录 WorkBuddy。登录后就能在客户端填写上游模型 ID 调用。模型目录会自动刷新，账号启用状态和全局优先级可在「账号管理」修改。「模型与请求」可复制接入参数、测试调用和设置可选别名。国内版自动签到默认开启。修改宿主机端口只需编辑 Compose 的端口映射。

| 配置 | 值 |
| --- | --- |
| Base URL | `http://服务器IP:8080/v1` |
| API Key | 新部署默认 `sk-WorkBuddyProxyLocalDefault1234567890WorkBuddyPro`，可在 WebUI 修改或清空 |
| Model | 直接填写上游模型 ID，例如 `deepseek-v4.1-flash`，也可以填写已有别名 |

WebUI 可由局域网直接访问。账号、模型配置、签到记录和最近请求保存在 Compose 数据卷，重启或重建容器后会重新读取。

[配置、账号调度和测试说明](docs/gateway.md)
