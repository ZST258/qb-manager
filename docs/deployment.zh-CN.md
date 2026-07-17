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

[![qb-manager 部署拓扑](diagrams/deployment-topology.zh-CN.svg)](diagrams/deployment-topology.drawio)

[可编辑的 Draw.io 源文件](diagrams/deployment-topology.drawio)同时包含英文和简体中文页面。
在该拓扑中，rclone CLI 直接写入 `remote:path`；FUSE 挂载是独立的读取侧路径，用于
健康检查和媒体消费。媒体库索引也通过 rclone CLI 读取 `remote:path`；qb-manager 不负责
维护该挂载的生命周期。

## systemd 管理器 + Docker qBittorrent

从源码目录构建并安装：

```bash
cargo build --release
sudo ./scripts/install.sh ./target/release/qb-manager
```

使用解压后的发布包时，二进制已经位于发布包根目录：

```bash
sudo ./scripts/install.sh
```

使用 rclone 挂载归档库时，再单独安装 rclone：

```bash
sudo apt-get install rclone
```

安装器会创建受限服务用户，安装 `qb-manager` 和 `qb` 软链接，在主配置不存在时创建模板，
仅在状态目录也是本次新建时创建初始 catalog，并安装 unit。它不会自动启动服务。升级时
会保留现有状态目录/catalog 的所有权与权限；如果安装目标是符号链接或非普通文件，则会
拒绝以 root 身份跟随或覆盖。

### 准备凭据

安装器现在已经创建 `qb-manager` 服务账号。请在公开部署前创建或轮换凭据。任何曾出现在
Git 历史或日志中的 token 都不要继续使用。

```bash
sudo install -d -m 0750 -o root -g qb-manager /etc/qb-manager/credentials
sudo install -m 0640 -o root -g qb-manager /dev/null /etc/qb-manager/credentials/qb-api-key
sudo install -m 0640 -o root -g qb-manager /dev/null /etc/qb-manager/credentials/telegram-token
sudoedit /etc/qb-manager/credentials/qb-api-key
sudoedit /etc/qb-manager/credentials/telegram-token
sudo install -m 0640 -o root -g qb-manager /path/to/rclone.conf \
  /etc/qb-manager/credentials/rclone.conf
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 0640 /etc/qb-manager/config.yaml
```

Telegram bot token 必须通过 BotFather 重新生成，本程序无法代为轮换。

只授予服务用户对下载、归档、状态和审计路径所需的遍历及读写权限。对 qB 共享目录，
通常使用组权限或 ACL 比修改所有权更合适：

```bash
sudo setfacl -m u:qb-manager:rwx,d:u:qb-manager:rwx /srv/qbittorrent/downloads
sudo setfacl -m u:qb-manager:rwx,d:u:qb-manager:rwx /srv/media/local
```

ACL 只应用于配置根及必要父目录，不能修改 qB/Jellyfin 所有权。只读源应把 access ACL
缩减为 `r-X`，并省略写入 default ACL。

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
    # 下文检查全部通过前，不让新云库参与路由和索引。
    enabled: false
    archive_enabled: false
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

启用 `cloud-main` 前确认 `/srv/rclone/cloud` 是真实且健康的 rclone FUSE 挂载。rclone
mount unit 应独立配置；如果开机时必须有云库，可用本地 systemd drop-in 让
`qb-manager.service` 排在它之后。挂载消失会被视为不可用，qb-manager 不得把归档数据
写入暴露出来的底层空目录。

rclone 与 qb-manager 使用不同 UID 时，应在宿主机挂载中启用 `--allow-other`，并在
`/etc/fuse.conf` 启用 `user_allow_other`，否则管理器/容器无法读取挂载。同时只向预期
媒体身份开放挂载点和 remote 凭据。

新云库应在禁用状态下完成验证。第一次检查不会写 remote，但会在本地记录健康状态；然后
在媒体库仍禁用时允许归档写入，显式执行远端创建/删除探针，最后才允许它参与索引和路由：

```bash
findmnt -o TARGET,FSTYPE,PROPAGATION /srv/rclone/cloud
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib check cloud-main
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib edit cloud-main --archive-enabled true
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib check cloud-main --write-test
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib enable cloud-main
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib refresh cloud-main
```

`lib check <id>` 可以检查指定的禁用条目。只有 `archive_enabled` 为 true 时，
`--write-test` 才会创建并删除探针；在探针成功前保持 `enabled: false`，可防止守护进程
选中该媒体库。启用媒体库不会自动把它设成全局目标。在考虑 `qb lib use cloud-main` 或
`qb lib use cloud-main --all` 前，先用一个小任务做单独 canary 归档。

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

非 root 管理器应一次性准备共享钩子，不能让任一进程在每个事件中反复修权限：

```bash
sudo install -d -m 2770 -o root -g qb-manager \
  /srv/qbittorrent/downloads/.qb-manager/inbox
```

管理器配置使用 `hooks.finished.access: shared_group`，qB 容器设置
`QB_MANAGER_HOOK_ACCESS=shared_group`。qB 身份必须加入同一宿主机服务组（或设置等价的精确
default ACL）；提交 job 为 `0660`，目录不允许 other。不要递归 chown 下载树。

## 运维资源边界

示例配置有意针对大容量 HDD 和双核小型主机采用保守参数：

- `storage_profile: hdd` 与 `disk_io_concurrency: 1` 每次只放行一个高层重 IO 操作；
- `probe_concurrency: 1` 和 `remux_concurrency: 1` 每次只运行一个 ffprobe/ffmpeg worker；
- `transfers: 1`、`checkers: 2`、`multi_thread_streams: 1` 表示 rclone 每次上传一个文件、
  允许两个元数据检查器，且不为单个大文件启用多流传输。

主循环负责刷新 qB、规划候选并持久入队。单归档 worker 每次推进一个 SQLite phase；
codec/index worker 共享同一磁盘许可，Telegram executor 使用独立有界队列。长时间跨盘或
rclone phase 会延迟后续磁盘工作，但不会阻塞 qB 同步、hook 导入或 callback ACK。停机时
worker 会完成当前 phase，且不再开始下一 phase。提高信号量不会创建跨 torrent 并行归档。

rclone 事务会先把完整载荷上传到 `remote_root/.qb-manager-staging/`，再复制到已认领的
最终路径。最终化期间应预留接近两倍载荷大小的远端空间，此外本地源仍会保留。只有最终
claim、载荷校验和 completion marker 全部成功后才会清除暂存，而且该清除是 best-effort；
失败时隐藏的重复副本会一直存在，直到运维人员验证并删除。该临时双份空间要求不包含
rclone 服务商自身的计费方式和版本历史开销。

每轮钩子导入最多查看 1,024 个目录项、处理 256 个 `.job` 文件；每个钩子必须是不超过
16 KiB 的 UTF-8 普通文件。qBittorrent 小型/错误响应体上限为 64 KiB，成功的任务/增量
同步/文件列表响应体上限为 64 MiB；Telegram 普通 API 响应体上限为 256 KiB，
`getUpdates` 上限为 4 MiB。超限会让该操作失败；超过单轮数量的有效钩子会留待后续处理。
这些只是特定输入/工作量边界，并不保证守护进程所有数据结构都有固定硬上限。

请监控 inbox 的 `quarantine` 目录和在线 `qb status` 的 job 计数。详细检查
`qb jobs list`/`dead_letter` 或执行重试前，必须先停止服务，因为所有 `qb jobs` 子命令都要
获取守护进程的实例排它锁；完成后再启动。隔离文件应在检查后删除，死信 job 只能在修复
原因后显式重试。

单条 rclone 命令会在 24 小时后超时；持久化事务可跨越多条命令和多次重试，因此没有
24 小时的整任务上限。崩溃后会保留已记录阶段用于恢复。

## 死种审计保留

`dead_torrent.audit_log` 包含任务名、路径、magnet 和 tracker URL，其中可能带私有站点
passkey。即使 Unix 上新建文件权限为 `0600`，也要按含敏感信息的文件限制备份并配置
轮转。例如创建 `/etc/logrotate.d/qb-manager`：

```text
/var/log/qb-manager/dead-torrents.jsonl {
    weekly
    rotate 12
    compress
    delaycompress
    missingok
    notifempty
    create 0600 qb-manager qb-manager
}
```

程序每次追加都会重新打开审计文件，因此该轮转不需要 `copytruncate` 或重启服务。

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

Compose 文件中的 RC tag 只是复核默认值。生产必须先验证 Release manifest，再在
`deploy/.env` 固定不可变镜像引用；不得部署浮动 tag：

```dotenv
QB_MANAGER_IMAGE=ghcr.io/OWNER/qb-manager:1.0.0@sha256:VERIFIED_MANIFEST_DIGEST
```

管理器容器内使用与挂载一致的路径：

```yaml
config_version: 2
qbittorrent:
  endpoint: http://qbittorrent:8080
  # 明确接受该私有 Compose 网络中的明文控制流量。
  allow_insecure_remote_http: true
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
# 挂载、配置和写入检查通过前，保持 cloud-main enabled/archive_enabled 为 false。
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

启动常驻守护进程前，通过一次性容器执行相同的分阶段云库启用流程：

```bash
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib check cloud-main
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib edit cloud-main --archive-enabled true
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib check cloud-main --write-test
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib enable cloud-main
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib refresh cloud-main
```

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

生产升级由受信工作站手工执行；GitHub Actions 不保存生产 SSH 凭据。整个流程只允许停止或
启动 `qb-manager.service`。不得重启 Docker、qBittorrent、Jellyfin 或 rclone，不得卸载
FUSE，也不得执行 Docker prune。

修改前记录依赖基线，并要求 `quiescent: true`：

```bash
sudo -u qb-manager qb status --json
systemctl show qb-manager.service -p MainPID -p NRestarts -p ActiveEnterTimestamp
docker inspect --format '{{.Id}} {{.State.StartedAt}} {{.RestartCount}}' "$QB_CONTAINER" "$MEDIA_CONTAINER"
ps -o pid,lstart,cmd -p "$RCLONE_PID"
findmnt -o TARGET,SOURCE,FSTYPE,MAJ:MIN /srv/rclone/cloud
```

把 Release 压缩包和 checksum 复制到主机后，核对 SHA、provenance、标准版本首行、内嵌
commit 与 ELF target；可用 `gh` 验证证明：

```bash
sha256sum -c qb-manager-1.0.0-rc.2-x86_64-unknown-linux-gnu.tar.gz.sha256
gh attestation verify qb-manager-1.0.0-rc.2-x86_64-unknown-linux-gnu.tar.gz \
  --repo OWNER/qb-manager
```

首次非 root 迁移应先切 observe，再只停止 qb-manager：checkpoint 并备份 SQLite；state、
log、runtime 路径使用 `qb-manager:qb-manager` `0700`；配置/凭据使用 `root:qb-manager`
`0640`；共享 hook 使用 `2770`；把专用只读 rclone 配置复制到 `/root` 外并原子更新 catalog；
删除 root 用户 unit override。发布 unit 保持原存储挂载以支持原子 rename，并启用
`ProtectHome`、`PrivateDevices`、`ProtectProc` 和 `ProcSubset` 加固。

通用原子脚本会验证、暂存并 fsync 制品，切换 observe、要求 quiescent，只停止
qb-manager，检查/备份 SQLite、配置、catalog、unit 和链接元数据，原子切换
`/opt/qb-manager/current`，以服务账号启动，并在失败时切回旧链接：

```bash
sudo QB_MANAGER_ATTEST_REPOSITORY=OWNER/qb-manager \
  ./scripts/deploy-atomic.sh 1.0.0-rc.2 COMMIT_SHA_12 \
  qb-manager-1.0.0-rc.2-x86_64-unknown-linux-gnu.tar.gz EXPECTED_SHA256
```

脚本默认等待两个 300 秒 observe 维护周期。通过后切 active，开始连续 24 小时 RC soak；
任何代码/配置变化或 qb-manager 异常重启都重新计时。验收要求：空闲五分钟平均 CPU `<1%`
（目标 `<0.5%`）、空闲 RSS `<32 MiB`、24 小时峰值 `<128 MiB`、callback ACK `<1s`、无
未解决 job，且依赖基线不变。observe 失败时可在启动旧链接前恢复保存的 config/hook/unit
及 SQLite；active 已创建新归档 job 后禁止盲目恢复数据库，必须按[恢复文档](recovery.zh-CN.md)
检查 durable phase。

成功后只删除 deployment manifest 记录的上传、临时和失败 release。正式版、RC 和一份
root-only 备份保留七天；七天无异常后再删除旧 pre-1.0、RC、旧备份和临时 ACL 清单。
绝不清理 Docker、媒体、rclone staging、凭据、挂载或无关日志。

处理进行中的暂存路径前，请先阅读[恢复文档](recovery.zh-CN.md)。
