# qb-manager

简体中文 · [English](README.md)

`qb-manager` 是一个以安全为先的 qBittorrent 4.x/5.x 归档编排器。它面向大容量机械盘和
低 IO 服务器，可以跨本地与 rclone 后端媒体库执行可恢复的归档流程，同时避免干扰正在
进行的做种。

新安装默认仅观察。任何修改都要求 `safety.mode: active`，并且任务具备
`safety.required_tags` 中的全部标签（默认为 `qb-manager`）。

当前源码版本为 `2.0.1`。2.0 明确了归档 workspace 的安全边界；旧安装必须先把
catalog v1 离线迁移到 v2，才能用此二进制启动服务。

第一次使用？请从[新手入门](docs/getting-started.zh-CN.md)开始。它按“创建 observe 配置 →
doctor → 严格 dry-run → 只读 TUI”的顺序说明每一步预期结果，不要求预先理解状态机。

## 系统总览

![qb-manager 系统架构](docs/diagrams/system-architecture.zh-CN.svg)

[打开可编辑的 Draw.io 源文件](docs/diagrams/system-architecture.drawio)

- 通过 Web API v2 增量同步 qBittorrent，并在边界统一 qB 4.x 和 5.x 的状态名称。
- 守护进程协调媒体库路由、归档恢复、媒体分析、重复检查、死种观察和 Telegram 通知。
- SQLite WAL 持久化钩子、归档任务、阶段/文件 telemetry、重试、Telegram update、
  操作以及通知投递状态。
- 本地库使用文件系统事务；`rclone_mount` 库使用挂载点提供媒体访问和健康检查，但通过
  rclone CLI 建立索引并写入归档。

默认 HDD 配置一次只允许一个重型磁盘操作。同步循环只规划持久化工作；单归档 worker 与
有界后台 probe/index 共享该磁盘许可。每个归档阶段都可以在进程重启后恢复。

## 安全与归档语义

任务只有同时满足以下全部条件才可以归档：

1. 下载完整（`progress >= 1.0` 且 `amount_left <= 0`）。
2. qBittorrent 已停止做种：qB 5.x 为 `stoppedUP`，qB 4.x 为 `pausedUP`。
3. 实时任务具备全部管理标签。
4. 规范化并映射后的内容路径严格位于 `paths.download_dir` 内。
5. 选中的媒体库已启用、允许归档、健康并且可写。
6. qB 文件清单中至少有一个优先级不为 `0`、且大小不低于 `rules.min_file_size_mb` 的文件。

`uploading`、`stalledUP`、`forcedUP`、`queuedUP` 和 `checkingUP` 都是做种状态，不是归档
完成状态。Docker 下载完成钩子不会改变这条规则。

detach 前，qb-manager 会冻结源身份并校验选定的外部 workspace。detach 后，workspace 物化、
小文件清理、探测与 Faststart 都只在 `<workspace_root>/<job-id>/payload` 下执行；
直到最终发布前，媒体库不会被写入：

```text
校验/冻结源 → 从 qB 脱离（deleteFiles=false）→ hardlink/复制到外部 workspace
  → 验证 → 按清单清理小文件 → 条件式 Faststart → 验证
  → 发布到媒体库 → 验证 → 按身份清理原源/workspace
```

本地发布使用 Linux 原子、不覆盖的 rename，所以 workspace 与媒体库根必须在同一
文件系统。rclone 将已验证的本地 payload 直接上传到同级的
`<番号>.incomplete` 目录；`.ignore` 会在校验期间阻止媒体扫描，随后通过同一 remote
且带明确成功证明的服务端目录改名发布完整目录。qb-manager 会先持久化原生发布证明，
再删除 guard 完成激活。恢复同时绑定 job claim、完成 marker 与发布证明；无法确定结果的
改名会进入人工复核，自动重试绝不会激活它。新事务不会读取或写入远端 workspace；
`remote_workspace_root` 仅作为旧 catalog 与 job 快照的兼容元数据保留。

需要特别留意的破坏性配置：

- `rules.min_file_size_mb` 始终控制归档阶段按精确清单删除文件。独立的
  `skip_small_files.enabled` 只控制下载期间的 qB 优先级过滤。把
  `rules.min_file_size_mb` 设为 `0` 才会在归档时保留所有文件。如果捕获的清单中没有任何
  大小达到阈值且优先级不为 `0` 的文件，系统会在 detach 前拒绝归档，并把 torrent 留在 qB。
- 只有 `faststart.enabled`、`faststart.on_archive` 和编码门禁都通过时，Faststart 才会在
  脱离后运行；如果启用了编码检查，兼容性结果必须为 `ok`。
- Faststart 默认只处理 MP4/M4V/MOV，使用流复制而不是转码。启用
  `map_primary_av_only: true` 时，重封装只保留主视频和主音频；额外音轨、字幕、封面和
  附件可能被丢弃。
- 目标冲突默认失败，绝不合并目录。detach 前选中的媒体库不可用时，torrent 会继续留在
  qB；从 `detaching` 开始，job 会保留当前仍属于它的载荷与证据，并重试已捕获的后端。
  qb-manager 绝不会静默回退到其它媒体库。

事务不变量和并发模型见[架构说明](docs/architecture.zh-CN.md)。

## 快速开始

要求：Linux、qBittorrent Web API v2；媒体功能可选依赖 `ffprobe`/`ffmpeg`。云归档还需要
rclone 和由宿主机维护的现有挂载。发布包支持 Linux x86_64 与 aarch64；容器镜像已包含
rclone。

```bash
# 创建权限私有、仅观察的配置和 catalog；不会覆盖已有文件。
qb-manager init --output ./config.yaml --language zh-cn

# 先修改 endpoint、宿主机路径、path_map、凭据和初始媒体库。
qb-manager --config ./config.yaml doctor

# 严格只读：不写入 qB、SQLite、钩子、Telegram 或文件系统。
qb-manager --config ./config.yaml run --once --dry-run

qb-manager --config ./config.yaml status       # TTY 中持续刷新；q/Ctrl+C 退出
qb-manager --config ./config.yaml status --once
qb-manager --config ./config.yaml status --json
qb-manager --config ./config.yaml run
```

发布安装脚本还会创建简短命令 `qb`。root 调用 `qb` 时，包装层会用 `qb-manager` 服务账号
执行普通命令，使凭据和状态文件遵循与 daemon 相同的访问规则；只有仅限 root 的
`qb uninstall` 保持特权，非 root 调用则直接执行二进制。

```bash
qb find SSIS-522
qb check <torrent-hash>
qb optimize /srv/media/incoming --dry-run
qb jobs list
qb lib list
qb set ls
sudo qb uninstall --dry-run
```

运行时安全开关可以在不重启 daemon 的情况下修改：

```console
qb set safety.auto_tag_new_torrents true
qb set safety.clear_force_start_on_download_complete true
```

自动标签会先安全建立当前任务基线，之后只接管新添加的 torrent；下载完成后清除强制启动，
让 qB 的普通分享率/做种时间策略最终停止做种。`qb set ls` 会显示取值和生效模式；凭据不会
显示，也不能通过命令行参数传入。

所有 `qb jobs` 子命令都是离线管理操作：它们会获取与守护进程相同的状态排它锁，因此必须
先停止服务，执行后再启动。`qb status` 可以在线运行，但其中互斥的 `downloading`、`seeding`
和 `archive_ready` 是全部 qB torrent 的生命周期计数；`archive_ready` 只检查下载完整和上传
停止状态，不检查归档开关、必需标签、路径安全或媒体库健康。在 `doctor` 与严格 dry-run
显示的范围完全符合预期前，不要切换到 `active`。

`qb torrent list|show` 是可在线执行的只读命令。所有 `qb torrent` 修改都会获取 daemon
实例锁，因此服务运行时明确拒绝；只停止 qb-manager，执行命令后再启动。observe 模式和
`runtime.dry_run` 会在任何网络或本地状态写入前拒绝全部 qB 修改。

## 媒体库路由

catalog-v2 `libraries.yaml` 独立于主配置维护，可以通过 CLI 安全管理：

```bash
qb lib add local local-backup --path /srv/media/backup \
  --workspace /srv/media/.qb-manager-archive/local-backup --name "本地备用库"
qb lib add rclone cloud-backup --mount /srv/rclone/backup \
  --remote 'backup:Media' --workspace /var/lib/qb-manager/archive/cloud-backup \
  --rclone-config /etc/qb-manager/rclone/rclone.conf --name "云端备用库"
qb lib list

# 切换默认归档库；保留已有的单任务指定。
qb lib use cloud-backup

# 为一个或多个实时任务设置独立目标。
qb lib assign local-main <full-hash-or-unique-prefix> [<another-torrent>...]
qb lib assignments
qb lib unassign <full-hash-or-unique-prefix> [<another-torrent>...]

# 切换默认归档库，并原子地让所有已有单任务指定失效。
qb lib use local-main --all
```

`use`、`use --all` 和 `assign` 只改变最终归档路由，绝不会移动任务当前的下载或做种数据。
原子的 `planned -> detaching` 认领一旦成功，任务目标就会冻结以供恢复使用。该目标不可用
时，job 会保留当前仍属于它的载荷与证据并重试，不会自动回退。

detach 前，qBittorrent 中大小写敏感且精确匹配的 `qbm-<媒体库ID>` 标签会覆盖单任务指定和
默认归档库。例如 `qbm-local-main` 只选择 ID 为 `local-main` 的 catalog 条目。未知标签会被
忽略并发送去重 Telegram 告警；多个标签命中不同媒体库时会阻止归档；标签命中停用或禁止
归档的媒体库时，任务会保持 attached，绝不回退。移除标签后会恢复原 SQLite 指定或默认路由；
进入 detaching 及之后阶段的任务继续使用已冻结目标。

完整的 `qb lib` 接口和 rclone 完整性边界见[配置参考](docs/configuration.zh-CN.md#媒体库-catalog-与路由)。

## qBittorrent Docker 钩子

把 [scripts/on-finished.sh](scripts/on-finished.sh) 挂载进 qBittorrent 容器，并与 qb-manager
共享 inbox：

```text
qBittorrent → 选项 → 下载 → Torrent 完成时运行外部程序
/scripts/on-finished.sh "%I"
```

脚本只校验哈希并原子写入带版本号的 JSON 事件；既不需要 qb-manager 二进制文件，也不
需要网络。事件只触发编码、重复检测等只读完成分析，不会停止做种、脱离任务、移动内容或
赋予归档资格。归档仍然只能由正常维护流程在停止做种后执行。

默认容器 inbox 为 `/downloads/.qb-manager/inbox`；请把它映射到
`hooks.finished.inbox_dir`。systemd 和 Compose 示例见[部署文档](docs/deployment.zh-CN.md)。
钩子默认使用 private 权限。qB 容器和非 root 管理器也可使用
`hooks.finished.access: shared_group`、服务组 `2770` inbox 与 `0660` 已提交 job。

## Telegram 与运维

2.0 为默认关闭的 HTML 控制舱增加 `/find [--source all|library|qb]`、
`/libraries`、`/library <id>` 和分页的 `/library <id> contents`。系统只允许一个私人
Admin。机器人在群组中会先用
`getChatMember` 确认 Admin 仍在群里；查询失败或 Admin 不在时完全静默。Admin 在私聊中逐个
授予群员 Reader 或建议者角色；建议者的每项修改都会成为持久化的一小时提案，只有 Admin
批准后才会接触 qB。所有任务视图和操作始终要求具备全部 `safety.required_tags`。

本机可使用 `qb torrent list|show|add|start|stop|recheck|reannounce|manage|unmanage|delete` 管理任务。

Telegram 使用经过转义的 `parse_mode: HTML` 运维卡片。破坏性 callback 要求用户位于
白名单中、进入独立确认卡，并在执行前通过最终实时复核。callback 状态、offset 和通知
outbox 都能跨重启保存；中断的删除会标记为需要复核，不会盲目重放。

Telegram update 默认使用只需出站网络的长轮询。webhook 模式会先持久化规范化 update
再返回 HTTP 200，只允许绑定私有 IP listener，校验 Telegram secret header，并必须置于
HTTPS 反向代理之后。没有公网 TLS 时应继续使用 polling。

其它运维能力包括连续死种观察、带 stale 状态的逐库重复索引、有界 Direct Play 检查、
幂等通知，以及把归档操作、逐文件进度、重试/错误队列、媒体库健康和 Telegram
传输/队列整合起来的实时 `status` 仪表盘。现有 `status --json` 字段（包括
`archive_ready` 与 `quiescent`）的含义不变，telemetry 字段只做追加。

## 文档

- [新手入门](docs/getting-started.zh-CN.md)
- [TUI、CLI 与 Telegram 界面指南](docs/interface-guide.zh-CN.md)
- [配置参考](docs/configuration.zh-CN.md)
- [媒体库 catalog 示例](libraries.example.yaml)
- [systemd 与 Docker Compose 部署](docs/deployment.zh-CN.md)
- [架构与低 IO 性能模型](docs/architecture.zh-CN.md)
- [恢复与持久化任务](docs/recovery.zh-CN.md)
- [安全卸载与 purge 边界](docs/uninstall.zh-CN.md)
- [2.0 发布清单](docs/release-checklist.zh-CN.md)
- [安全策略](SECURITY.md)
- [参与贡献](CONTRIBUTING.zh-CN.md)

每份核心文档顶部都可以切换到英文版本。

## 构建与项目状态

最低支持 Rust 1.88：

```bash
cargo build --release
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

针对部署服务器进行本机构建时，运行 `./scripts/build-native.sh`。

2.x 兼容面覆盖文档化 CLI、`config_version: 2`、catalog v2 和现有
`status --json` 字段的含义；新状态字段只追加。1.x 升级必须先 quiescent 检查与备份，
离线执行 `qb lib migrate-catalog`，再打开 SQLite schema v4。请使用原子部署脚本或遵循
[部署文档](docs/deployment.zh-CN.md)的步骤。Rust crate API 仍是内部接口。

## 许可证

MIT，见 [LICENSE](LICENSE)。
