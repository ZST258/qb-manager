# 部署

简体中文 · [English](deployment.md)

推荐以下两种布局：

- 宿主机运行 `qb-manager`，qBittorrent 在 Docker：最容易复用已有宿主机/rclone 挂载和
  systemd；
- 两者都在 Compose：使用相同下载 bind、带传播的宿主机 rclone 挂载，并加入同一
  Docker 网络。

无论哪种布局，首次部署的全部检查期间都应保持 observe 模式。
qb-manager 会调用 rclone CLI 写入云归档，但绝不启动、停止、挂载或卸载 remote。挂载
生命周期应由 systemd、Docker 或现有 rclone 监督服务负责。

## 准备凭据

先让下文安装器创建 `qb-manager` 服务账号，再在公开部署前创建或轮换凭据。任何曾
出现在 Git 历史或日志中的 token 都不要继续使用。

```bash
sudo install -d -m 0750 -o root -g qb-manager /etc/qb-manager/credentials
sudo sh -c 'umask 077; printf "%s\n" "NEW_QB_API_KEY" > /etc/qb-manager/credentials/qb-api-key'
sudo sh -c 'umask 077; printf "%s\n" "NEW_TELEGRAM_TOKEN" > /etc/qb-manager/credentials/telegram-token'
sudo install -m 0600 -o qb-manager -g qb-manager /path/to/rclone.conf \
  /etc/qb-manager/credentials/rclone.conf
sudo chown qb-manager:qb-manager /etc/qb-manager/credentials/*
sudo chmod 600 /etc/qb-manager/credentials/*
```

Telegram bot token 必须通过 BotFather 重新生成，本程序无法代为轮换。

## systemd 管理器 + Docker qBittorrent

构建或解压发布包后运行：

```bash
cargo build --release
sudo ./scripts/install.sh ./target/release/qb-manager
sudo apt-get install rclone   # 仅 rclone 挂载归档库需要
```

安装器会创建受限服务用户，安装 `qb-manager` 和 `qb` 软链接，仅在配置不存在时复制
主配置和媒体库 catalog 模板，并安装 unit。它不会自动启动服务。

只授予服务用户对下载、归档、状态和审计路径所需的遍历及读写权限。对 qB 共享目录，
通常使用组权限或 ACL 比修改所有权更合适：

```bash
sudo usermod -aG media qb-manager
# 也可针对实际目录使用 setfacl。
```

编辑 `/etc/qb-manager/config.yaml`。如果 qB 容器返回 `/downloads/...`：

```yaml
config_version: 2
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key
paths:
  download_dir: /srv/qbittorrent/downloads
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads
libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml
```

编辑安装器创建、归服务用户所有的 `/var/lib/qb-manager/libraries.yaml`。本地库是初始
全局目标；云挂载由宿主机维护，写入使用 rclone CLI 凭据：

```yaml
catalog_version: 1
revision: 1
assignment_epoch: 0
active_library: local-main
libraries:
  - id: local-main
    name: 本地媒体库
    kind: local
    root: /srv/media/local
    enabled: true
    archive_enabled: true
    index_interval_secs: 1800
  - id: cloud-main
    name: 云媒体库
    kind: rclone_mount
    mount_path: /srv/rclone/cloud
    remote_root: "cloud:Media"
    rclone_config: /etc/qb-manager/credentials/rclone.conf
    rclone_binary: /usr/bin/rclone
    enabled: true
    archive_enabled: true
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

启动 qb-manager 前确认 `/srv/rclone/cloud` 是真实且健康的 rclone FUSE 挂载。rclone mount
unit 应独立配置；如果开机时必须有云库，可用本地 systemd drop-in 让
`qb-manager.service` 排在它之后。挂载消失会被视为不可用，qb-manager 不得写入暴露出来
的底层空目录。

rclone 与 qb-manager 使用不同 UID 时，应在宿主机挂载中启用 `--allow-other`，并在
`/etc/fuse.conf` 启用 `user_allow_other`，否则管理器/容器无法读取挂载。同时只向预期
媒体身份开放挂载点和 remote 凭据。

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
cp libraries.example.yaml deploy/state/libraries.yaml
# 把 rclone.conf 和其它凭据复制进 deploy/credentials，权限设为 0600。
```

在 `deploy/.env` 中把 `QB_MANAGER_UID`/`QB_MANAGER_GID` 设为宿主机上
`deploy/state`、`deploy/credentials`、下载 bind 和本地媒体 bind 的所有者；也可以把
这些路径全部 chown 给 Compose 默认的 `10001:10001`。由其它 UID 拥有的 `0700` 目录会
直接阻止启动。

管理器容器内使用与挂载一致的路径：

```yaml
config_version: 2
qbittorrent:
  endpoint: http://qbittorrent:8080
  auth:
    api_key_file: /run/credentials/qb-api-key
paths:
  download_dir: /downloads
  path_map:
    - from: /downloads
      to: /downloads
libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml
runtime:
  state_db: /var/lib/qb-manager/state.db
hooks:
  finished:
    inbox_dir: /downloads/.qb-manager/inbox
```

根据 [deploy/compose.yaml](../deploy/compose.yaml) 中的容器路径修改
`deploy/state/libraries.yaml`：

```yaml
active_library: local-main
# 保留示例中的 catalog_version、revision、assignment_epoch 和 `libraries:`。
# local-main root: /media/local
# cloud-main mount_path: /media/cloud
# cloud-main remote_root: cloud:Media
# cloud-main rclone_config: /run/credentials/rclone.conf
# 挂载/配置检查通过后：cloud-main enabled/archive_enabled: true
```

Compose 示例将 `/srv/media/local` 读写挂载；将宿主机 `/srv/rclone/cloud` 以只读和
`rslave` 传播导入；凭据目录也只读。它不会授予 `/dev/fuse`、`CAP_SYS_ADMIN` 或 mount
权限。先启动并验证宿主机 rclone mount；使用 `findmnt -o TARGET,FSTYPE,PROPAGATION
/srv/rclone/cloud` 确认它是 `fuse.rclone`，重新挂载后仍对容器可见。如果宿主机父挂载是
private，请在启动 Compose 前为父挂载正确配置传播。

如果 qB 栈尚未创建外部网络：

```bash
docker network create qbittorrent
```

两个容器都加入该网络。把 `QB_MANAGER_UID`、`QB_MANAGER_GID` 设为能够访问两处 bind
和读取 `rclone.conf` 的身份。Compose 不覆盖时，镜像默认 UID/GID 为 `10001`。镜像已
包含 rclone CLI；FUSE 挂载仍由宿主机负责。

## 上线前检查

不要先启动常驻服务。用实际服务/容器身份运行：

```bash
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml doctor
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib check
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml run --once --dry-run
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml status
```

Compose：

```bash
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml doctor
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib check
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml run --once --dry-run
```

确认以下内容：

- qB 版本、下载路径、catalog 和每个媒体库都通过 `doctor`/`lib check`；
- 凭据文件权限私有；
- 容器路径映射指向预期宿主机内容；
- rclone 挂载是真实、已传播的 FUSE 挂载，CLI 能读取 remote/config；
- 只有目标任务具备全部管理标签；
- dry-run 输出 `side_effects none`；
- Telegram `allowed_user_ids` 只有管理员。

之后再启用所需功能并设置 `safety.mode: active`，重新检查，然后：

```bash
sudo systemctl enable --now qb-manager
sudo journalctl -u qb-manager -f
```

只有明确需要远端写入/删除探测时，才运行 `qb lib check cloud-main --write-test`。第一次
云归档建议先单独指定一个小任务作为 canary，不要直接切换全局目标：

```bash
qb lib assign cloud-main <完整哈希或唯一前缀>
```

## 升级与回滚

1. 阅读 changelog；停止服务后备份配置、`libraries.yaml` 和 SQLite 数据库/WAL/SHM。
2. v1 单库安装应在停止状态下按[版本 1 迁移](configuration.zh-CN.md#从-config_version-1-迁移)
   操作，包括所有权检查。
3. 用新二进制对结果运行 `doctor`、`lib check` 和纯 dry-run。
4. 替换二进制或镜像，至少观察一个完整维护周期的状态与日志。
5. 回滚前先停止服务，绝不能让两个版本同时使用同一状态数据库或 catalog。

处理进行中的暂存路径前，请先阅读[恢复文档](recovery.zh-CN.md)。
