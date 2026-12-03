# WorkBuddy Proxy

面向可信局域网的个人 WorkBuddy 代理。扫码登录后自动维护账号、签到、积分和模型目录，并提供 OpenAI Chat Completions API。

## 正式部署

将 `docker-compose.yml` 放到服务器上的部署目录，把 `image` 中的 `replace-with-dockerhub-username` 替换为发布者的 Docker Hub 用户名。镜像发布后，在该目录执行以下命令。

```bash
docker compose pull
docker compose up -d
```

打开 `http://服务器IP:8080`，在「账号管理」添加账号。在「API 接入」复制 Base URL 和 API Key，然后在客户端填写 WorkBuddy 的真实模型 ID。

首次启动会生成随机 API Key，Key、账号和运行数据保存在 Compose 的 `workbuddy_data` 卷。在同一个部署目录更新或重建容器可继续使用该卷。

### 更新与回退

更新 `latest` 时，在原部署目录执行 `docker compose pull` 和 `docker compose up -d`。如需固定或回退到已发布的版本，把 `image` 改为对应标签（例如 `你的用户名/workbuddy-proxy:0.1.63`），再执行同样的命令。部署目录和数据卷保持一致即可沿用现有数据。[Docker Compose 拉取镜像](https://docs.docker.com/reference/cli/docker/compose/pull/)

### 备份数据卷

在部署目录执行以下命令。备份期间服务会短暂停止，归档包含账号凭据和 API Key。[Docker 数据卷备份](https://docs.docker.com/engine/storage/volumes/#back-up-restore-or-migrate-data-volumes)

```bash
umask 077
container_id="$(docker compose ps -q workbuddy-proxy)"
image_id="$(docker inspect --format '{{.Image}}' "$container_id")"
backup_file="workbuddy-data-$(date +%Y%m%d-%H%M%S).tar.gz"
docker compose stop workbuddy-proxy
docker run --rm --user 0:0 --volumes-from "${container_id}:ro" \
  --entrypoint tar "$image_id" -C /app/data -czf - . > "$backup_file"
docker compose start workbuddy-proxy
```

## 开发环境

在源码目录使用 Dockerfile 构建 `linux/amd64` 镜像，并用独立的数据卷启动开发容器。

```bash
git clone https://github.com/BGzEroll/workbuddy_proxy.git
cd workbuddy_proxy
docker build --platform linux/amd64 -t workbuddy-proxy:local .
docker run -d --name workbuddy-proxy-dev -p 8080:8080 \
  -v workbuddy-proxy-dev-data:/app/data workbuddy-proxy:local
```

## 手动发布到 Docker Hub

在源码目录执行。将用户名和示例版本号替换为本次发布使用的值。

```bash
DOCKERHUB_USER=replace-with-dockerhub-username
VERSION=0.1.63
IMAGE="${DOCKERHUB_USER}/workbuddy-proxy"

docker login --username "$DOCKERHUB_USER"
docker build --platform linux/amd64 -t workbuddy-proxy:local .
docker tag workbuddy-proxy:local "$IMAGE:$VERSION"
docker tag workbuddy-proxy:local "$IMAGE:latest"
docker push "$IMAGE:$VERSION"
docker push "$IMAGE:latest"
```

## API 调用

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
