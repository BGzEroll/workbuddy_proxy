# WorkBuddy Proxy

面向可信局域网的个人 WorkBuddy 代理。扫码登录后自动维护账号、签到、积分和模型目录，并提供 OpenAI Chat Completions API。

## 部署

```bash
git clone https://github.com/BGzEroll/workbuddy_proxy.git
cd workbuddy_proxy
docker compose up -d --build
```

打开 `http://服务器IP:8080`，在「账号管理」添加账号。在「API 接入」复制 Base URL 和 API Key，然后在客户端填写 WorkBuddy 的真实模型 ID。

首次启动会生成随机 API Key，账号和运行数据保存在 Compose 的 `workbuddy_data` 卷。重启或重建容器时沿用这个卷。本版使用独立数据卷，升级后请重新扫码登录并复制新 Key。

```bash
BASE_URL=http://服务器IP:8080/v1
API_KEY=粘贴WebUI中显示的密钥

curl "$BASE_URL/models" -H "Authorization: Bearer $API_KEY"

curl "$BASE_URL/chat/completions" \
  -H "Authorization: Bearer $API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"你好"}],"stream":true}'
```

账号顺序决定请求优先级。暂停推理的账号仍会接受自动维护。模型列表由上游目录与真实调用记录生成，也可以直接请求未列出的真实模型 ID。

[运行机制与协议边界](docs/gateway.md)
