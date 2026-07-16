# 部署

简体中文 · [English](deployment.md)

推荐以下两种布局：

- 宿主机运行 `qb-manager`，qBittorrent 在 Docker：最容易复用已有挂载和 systemd；
- 两者都在 Compose：必须使用相同底层 bind mount，并加入同一 Docker 网络。

无论哪种布局，首次部署的全部检查期间都应保持 observe 模式。

## 准备凭据

公开部署前创建或轮换凭据。任何曾出现在 Git 历史或日志中的 token 都不要继续使用。

```bash
sudo install -d -m 0750 -o root -g qb-manager /etc/qb-manager/credentials
sudo sh -c 'umask 077; printf "%s\n" "NEW_QB_API_KEY" > /etc/qb-manager/credentials/qb-api-key'
sudo sh -c 'umask 077; printf "%s\n" "NEW_TELEGRAM_TOKEN" > /etc/qb-manager/credentials/telegram-token'
sudo chown root:qb-manager /etc/qb-manager/credentials/*
sudo chmod 600 /etc/qb-manager/credentials/*
```

Telegram bot token 必须通过 BotFather 重新生成，本程序无法代为轮换。

## systemd 管理器 + Docker qBittorrent

构建或解压发布包后运行：

```bash
cargo build --release
sudo ./scripts/install.sh ./target/release/qb-manager
```

安装器会创建受限服务用户，安装 `qb-manager` 和 `qb` 软链接，仅在配置不存在时复制
模板，并安装 unit。它不会自动启动服务。

只授予服务用户对下载、归档、状态和审计路径所需的遍历及读写权限。对 qB 共享目录，
通常使用组权限或 ACL 比修改所有权更合适：

```bash
sudo usermod -aG media qb-manager
# 也可针对实际目录使用 setfacl。
```

编辑 `/etc/qb-manager/config.yaml`。如果 qB 容器返回 `/downloads/...`：

```yaml
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key
paths:
  download_dir: /srv/qbittorrent/downloads
  dest_dir: /srv/media/library
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads
```

把钩子挂载进 qB 容器，例如：

```yaml
volumes:
  - /path/to/qb-manager/scripts/on-finished.sh:/scripts/on-finished.sh:ro
  - /srv/qbittorrent/downloads:/downloads
```

qBittorrent 中配置：

```text
/scripts/on-finished.sh "%I"
```

qB 进程必须能创建 `/downloads/.qb-manager/inbox`；`qb-manager` 服务用户必须能读取、
重命名和删除 inbox 内文件。

## Compose 管理器

复制 [deploy/compose.yaml](../deploy/compose.yaml)，创建目录并修改卷路径：

```bash
mkdir -p deploy/state deploy/credentials
chmod 700 deploy/state deploy/credentials
cp config.example.yaml deploy/config.yaml
```

管理器容器内使用与挂载一致的路径：

```yaml
qbittorrent:
  endpoint: http://qbittorrent:8080
  auth:
    api_key_file: /run/credentials/qb-api-key
paths:
  download_dir: /downloads
  dest_dir: /library
  path_map:
    - from: /downloads
      to: /downloads
runtime:
  state_db: /var/lib/qb-manager/state.db
hooks:
  finished:
    inbox_dir: /downloads/.qb-manager/inbox
```

如果 qB 栈尚未创建外部网络：

```bash
docker network create qbittorrent
```

两个容器都加入该网络。把 `QB_MANAGER_UID`、`QB_MANAGER_GID` 设为能够访问两处 bind
mount 的身份。Compose 不覆盖时，镜像默认 UID/GID 为 `10001`。

## 上线前检查

不要先启动常驻服务。用实际服务/容器身份运行：

```bash
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml doctor
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml run --once --dry-run
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml status
```

Compose：

```bash
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml doctor
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml run --once --dry-run
```

确认以下内容：

- qB 版本和两个路径通过 `doctor`；
- 凭据文件权限私有；
- 容器路径映射指向预期宿主机内容；
- 只有目标任务具备全部管理标签；
- dry-run 输出 `side_effects none`；
- Telegram `allowed_user_ids` 只有管理员。

之后再启用所需功能并设置 `safety.mode: active`，重新检查，然后：

```bash
sudo systemctl enable --now qb-manager
sudo journalctl -u qb-manager -f
```

## 升级与回滚

1. 阅读 changelog；停止服务后备份配置和 SQLite 数据库/WAL/SHM。
2. 用新二进制对现有配置运行 `doctor` 和纯 dry-run。
3. 替换二进制或镜像，至少观察一个完整维护周期的状态与日志。
4. 回滚前先停止服务，绝不能让两个版本同时使用同一状态数据库。

处理进行中的暂存路径前，请先阅读[恢复文档](recovery.zh-CN.md)。
