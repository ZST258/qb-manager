# 配置参考

简体中文 · [English](configuration.md)

请生成当前配置结构，不要直接沿用旧配置：

```bash
sudo install -d -m 0750 -o qb-manager -g qb-manager /var/lib/qb-manager
sudo qb-manager init --output /etc/qb-manager/config.yaml \
  --catalog-output /var/lib/qb-manager/libraries.yaml --language zh-cn
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

`init` 会同时创建两个文件，并在任一文件已存在时拒绝覆盖。不指定 `--catalog-output` 时，
本地配置会在旁边创建 `libraries.yaml`；`/etc/qb-manager/config.yaml` 默认使用上面显示的
持久化路径。

当前 `config_version` 为 `2`。主配置和媒体库目录中的未知字段都会报错，避免拼写错误
悄悄绕过安全控制。每次修改后都应运行 `doctor`。

## 从 config_version 1 迁移

v1 只使用一个 `paths.dest_dir`。旧服务仍运行时可以先预览，实际迁移前必须停止它：

```bash
sudo qb --config /etc/qb-manager/config.yaml lib migrate --dry-run
sudo systemctl stop qb-manager
sudo qb --config /etc/qb-manager/config.yaml lib migrate
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

迁移会根据 `paths.dest_dir` 创建 `local-main` 目录项，把媒体库目录写到
`libraries.catalog_file`，将原主配置备份为 `config.yaml.v1.bak`，移除 `dest_dir`，再原子
替换为 v2 主配置。它不会移动媒体、修改 qB 路径或启用归档。已有持久化归档任务仍使用
其固定的旧目标。其它 `qb lib` 修改命令都要求 v2。显式所有权命令让主配置继续由 root
管理并允许组读取，同时让独立 catalog 可由服务 CLI 写入。

`migrate --dry-run` 只打印版本/路径摘要和生成的 catalog，并刻意省略主配置正文，避免旧
配置中的内联 API key、密码或 Telegram token 泄露到终端回滚区或采集日志。它不会写入
主配置、catalog 或备份。

比 v1 更早的配置应另行生成当前文件，再逐项复制值。临时别名 `daemon` → `runtime`、
`notify` → `notifications` 只用于安全地以 observe 模式启动，并不等于完整启用迁移。

- 把所有内联 qB/Telegram 秘密移入凭据文件；曾提交过的值必须轮换。
- 明确添加 `config_version`、`instance`、`safety`、`archive`、`hooks`、`organizer`。
- 旧的 `daemon.dry_run: false` **不会**启用 v2；`safety.mode` 仍默认 `observe`。
- 归档不再沿用隐式旧行为；只在 dry-run 审核后设置 `archive.enabled`。
- 激活前先给目标任务添加必需标签。
- 用原子 inbox 的 `on-finished.sh` 替换旧队列脚本。

对比 `doctor` 和 `run --once --dry-run` 输出期间，保持旧服务停止。

## 凭据

不要把秘密写进 YAML 或命令行，使用权限私有的文件：

```yaml
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key

notifications:
  enabled: true
  telegram:
    bot_token_file: /etc/qb-manager/credentials/telegram-token
    chat_id: "-1001234567890"
```

文件应由服务用户拥有，权限为 `0600`。qBittorrent 4.x 可使用 `auth.username` 和
`auth.password_file`。秘密管理器还可使用环境变量：

- `QB_MANAGER_QB_API_KEY`
- `QB_MANAGER_QB_PASSWORD`
- `QB_MANAGER_TELEGRAM_BOT_TOKEN`

0.1 迁移期仍兼容内联 `api_key`、`username`、`password` 和 Telegram `bot_token`，但不
建议使用。程序不会打印秘密值。

## 路径与 Docker 映射

`paths.download_dir` 是管理器看到的下载根目录；媒体目标位于独立媒体库目录。qB 可能
返回容器内不同路径，可用最长前缀 `path_map` 转换：

```yaml
paths:
  download_dir: /srv/qbittorrent/downloads
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads

libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml
```

如果管理器本身也在容器内，`to` 应写管理器容器内的路径。破坏性路径规范化后必须是
`download_dir` 的严格子路径；根目录本身、相似前缀目录和符号链接逃逸都会被拒绝。

## 媒体库目录与路由

媒体库目录与 `config.yaml` 分离，因此 CLI 可以原子更新路由，而主配置继续保持只读。
完整双后端参考见 [libraries.example.yaml](../libraries.example.yaml)：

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
    rclone_config: /etc/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
    enabled: false
    archive_enabled: false
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

媒体库 ID 是稳定的小写 slug。根路径必须是非根的绝对路径，不能与 `download_dir` 或
其它媒体库重叠。`enabled` 控制是否参与管理，`archive_enabled` 控制能否接受新归档；
活动库必须同时启用两项。CLI 更新时会递增 revision；守护进程或另一个 CLI 正在写入时，
不要手工降低 revision 或编辑文件。

参考云库默认禁用，因此新的纯本地安装不会依赖占位挂载。检查成功后再明确启用两项：

```bash
qb lib check cloud-main
qb lib edit cloud-main --archive-enabled true
qb lib enable cloud-main
```

也支持手工管理 catalog：先停止守护进程并确认没有 `qb lib` 写入者，编辑文件并递增
`revision`，重启前运行 `qb lib check`。日常修改建议使用 CLI，因为它会获取 catalog
锁并执行原子替换。

完整 CLI 如下：

```bash
qb lib list [--json]
qb lib show <id> [--json]
qb lib add local <id> --path <绝对路径> [--name <名称>] [--use]
qb lib add rclone <id> --mount <绝对路径> --remote <remote:path> \
  --rclone-config <rclone.conf> [--binary /usr/bin/rclone] [--name <名称>] [--use]
qb lib edit <id> [--name <名称>] [--path <路径>] [--remote <remote:path>] \
  [--rclone-config <文件>] [--binary <路径>] [--transfers <数量>] \
  [--checkers <数量>] [--multi-thread-streams <数量>] [--index-interval-secs <秒>] \
  [--archive-enabled true|false]
qb lib enable <id>
qb lib disable <id>
qb lib delete <id>                 # `remove` 是别名
qb lib use <id> [--all]
qb lib assign <id> <哈希或唯一前缀>...
qb lib unassign <哈希或唯一前缀>...
qb lib assignments [--json]
qb lib check [<id>] [--write-test] [--json]
qb lib refresh [<id>]
qb lib migrate [--dry-run]
```

`qb library` 是 `qb lib` 的别名。`use <id>` 修改当前和未来所有未单独指定任务的最终归档
目标，并保留单任务指定。`use <id> --all` 修改全局目标，同时原子失效全部已有指定。
`assign` 可用完整哈希或无歧义哈希前缀一次处理一个或多个实时任务。`unassign` 使用同样
的选择器，也可以在任务离开 qB 后解析其持久化指定。

这些命令不会移动任务当前的下载/做种数据。归档计划建立时才解析路由；任务从 qB 脱离
后，其媒体库、catalog revision、后端参数和目标路径都会固定，以便崩溃恢复。选定媒体库
离线、只读或禁用时，任务会保留源文件并等待；qb-manager 绝不会悄悄回退到其它媒体库。

`disable` 和 `delete` 会拒绝活动库，以及被单任务指定或未结束归档引用的库。`delete`
只移除目录项和缓存元数据，绝不删除媒体。仍有未结束任务时也不能修改库路径或 remote。

### rclone 挂载媒体库

`rclone_mount` 有意区分两个位置：

- `mount_path` 是已挂载的文件系统，供媒体消费者和存活检查使用；
- `remote_root` 是归档写入时交给 rclone CLI 的 `remote:path`。

搜索与重复索引也会在确认挂载存活后，对 `remote_root` 使用 `rclone lsjson`。这样既避免
遍历缓慢的 FUSE 目录树，也不会把已断开的挂载误判为健康媒体库。

`remote_root` 必须引用已配置的命名 remote（例如 `cloud:Media`）。程序会拒绝 inline
rclone backend，因为其 URL 类值可能包含凭据，不能进入 catalog、SQLite、日志或
Telegram。

qb-manager 不负责挂载或卸载 FUSE。请用 systemd、Docker 或其它监督服务维护挂载；容器
部署还要用 bind propagation 传入挂载/卸载事件。服务需要读取 rclone 配置，但应让该
文件保持只读且权限私有。

`mount_path` 必须展示 `remote_root`（或其配置的父路径）；进程可以验证 FUSE 类型与
remote 连通性，但无法证明两个独立配置的路径确实指向同一账号。

云归档使用保守的 rclone worker：先上传到任务唯一的隐藏暂存路径并校验路径/长度，在
空的最终路径写入绑定任务的隐藏认领标记，再以 remote-to-remote 复制载荷并排除两个保留
标记。最终载荷校验成功后，最后才写入完成标记。部分最终目标只有在认领标记与同一个固定
任务匹配时才会续传；没有认领或认领不同会被视为冲突并保留本地源。提交已经验证后，清理
暂存会先重新验证绑定任务的暂存标记，其余属于 best-effort：瞬时 purge 失败可能留下安全
的隐藏副本，并输出路径供操作员清理，但不会让有效最终归档失效。

HDD 默认有意使用 `rclone check --size-only`：标记中的载荷清单 SHA-256 哈希规范化相对
路径/长度，而不是媒体字节；另一个清理 SHA-256 会绑定捕获的源根和路径身份，但同样不是
媒体内容哈希。独立最终证明由该布局、文件数和总字节组成；这样避免第二次完整读取媒体，
但无法发现已有对象中“长度相同、内容不同”的损坏。云归档也不会保留空目录和文件系统
元数据。针对低 IO 双核主机，`transfers`、`checkers`、`multi_thread_streams` 默认分别为
`1`、`2`、`1`。

远端 CLI 是提交结果的权威来源。归档成功后，内容可能要等 rclone 目录缓存周期结束才会在
`mount_path` 出现；该宿主机挂载的缓存调优或刷新需要独立处理。

## 范围与启用

```yaml
safety:
  mode: observe       # observe | active
  required_tags: [qb-manager]
```

实时 qB 任务必须包含所有必需标签。active 模式下空标签列表属于无效配置。
`runtime.dry_run: true` 是兼容/紧急只读开关，也会强制 observe；日常使用请配置
`safety.mode`。

建议启用顺序：

1. 保持 `observe`，所有功能的 `enabled` 为 false。
2. 配好路径、凭据和 Docker 钩子。
3. 运行 `doctor`，再运行 `run --once --dry-run`。
4. 只给目标任务添加 `qb-manager` 标签。
5. 每次只开启一个功能，再审查 dry-run，最后才设置 `mode: active`。

## 运行与低 IO 调优

```yaml
runtime:
  sync_interval_secs: 15
  poll_interval_secs: 300
  state_db: /var/lib/qb-manager/state.db
  job_dir: /var/lib/qb-manager/legacy-jobs
  storage_profile: hdd       # hdd | ssd
  disk_io_concurrency: 1
  probe_concurrency: 1
  remux_concurrency: 1
```

- `sync_interval_secs`：qB 增量刷新和钩子兜底周期。
- `poll_interval_secs`：完整维护周期。
- `storage_profile`：控制兼容/默认对账周期和探测批次；v2 每个媒体库可单独设置
  `index_interval_secs`（本地默认 30 分钟，rclone 默认 60 分钟）。
- `disk_io_concurrency`：索引、探测、归档共享的全局磁盘重任务许可数。
- `probe_concurrency`：在磁盘限制内并发运行的 ffprobe 数。
- `remux_concurrency`：一次 faststart 目录内的文件并发数。机械盘保持 `1`。

状态数据库有单实例锁。`job_dir` 仅用于导入 0.1 之前的 JSON 队列和日志；所有新任务都
使用 SQLite。旧版平面队列最多导入 1 MiB、4,096 个非空哈希；单个旧版事件文件上限为
16 KiB。

当前单归档 worker 会被守护进程主轮询循环等待，因此较长的 rclone 或跨盘事务可能推迟
后续 qB 刷新、钩子导入和维护；Telegram 轮询与 outbox 发送独立运行。每条 rclone
子命令的超时为 24 小时，但一个事务可能使用多条命令并多次重试，所以这不是整个归档
任务的 24 小时总上限。持久化阶段可在崩溃后恢复。

## 下载完成钩子

```yaml
hooks:
  finished:
    enabled: true
    inbox_dir: /srv/qbittorrent/downloads/.qb-manager/inbox
    max_attempts: 12
```

`inbox_dir` 必须与 qB 容器钩子指向同一个共享目录。相对路径会在 `download_dir` 下解析。
每轮导入最多查看 1,024 个目录项、处理 256 个 `.job` 文件，并且只接受不超过 16 KiB 的
UTF-8 普通文件。这些是单轮限制，不是积压总上限；其余有效事件会在后续轮次处理。

无效事件会移入 `quarantine`；超过重试次数后可通过 `qb jobs list` 查看 `dead_letter`。
二者都不会被盲目重放或视为正常成功：请检查并删除隔离文件，只在修复原因后显式重试
死信任务。

## 内部 HTTP 响应上限

qBittorrent 登录、版本、修改操作和错误响应体上限为 64 KiB；成功的任务列表、增量同步、
单哈希任务和文件列表响应体上限为 64 MiB。Telegram 普通 API 响应体上限为 256 KiB，
`getUpdates` 上限为 4 MiB。超限会让该请求失败，而不是继续缓冲。这些只是特定 HTTP/导入
工作量边界，并不表示所有运行时或持久化集合都有固定硬上限。

## 归档与整理

```yaml
archive:
  enabled: false
  conflict_policy: fail      # fail | suffix

organizer:
  strategy: original_name    # original_name | media_code
```

`original_name` 适用于通用场景；`media_code` 使用内置编号提取器。`suffix` 会选择新的带
编号目录，两种策略都不会合并已有内容。

`rules.min_file_size_mb` 同时控制可选的 qB 优先级过滤和归档时基于准确清单的清理。
`rules.video_exts` 控制媒体发现。`rules.code_strip_patterns` 是编号提取前额外清除的正则。

## 媒体预设与检查

```yaml
media:
  preset: none               # none | jellyfin_edge | custom
```

`jellyfin_edge` 会应用项目测试过的 H.264/HEVC、常见音频、MP4/MKV Direct Play 配置和
faststart 扩展名，但不会自动启用功能。需要手工修改列表时选择 `custom`。

```yaml
codec_check:
  enabled: false
  allowed_video_codecs: [h264, hevc]
  allowed_audio_codecs: [aac, mp3, ac3, eac3, opus, flac]
  allowed_containers: [mp4, m4v, mov, mkv]
  require_audio: true
  ffprobe_path: ffprobe
  timeout_secs: 120
  state_file: /var/lib/qb-manager/codec-alerts.json
  scan_completed_in_daemon: true
```

守护进程只探测下载完成且有管理标签的任务。兼容字段名 `scan_completed_in_daemon` 表示
“下载完成”，其中可以包括仍属于 `seeding` 的任务；它不会让任务成为 `archive_ready`。
检查键包含任务和媒体配置，内容未变化时不会重复探测。

```yaml
faststart:
  enabled: false
  on_archive: true
  only_if_needed: true
  map_primary_av_only: true
  fix_timestamps_if_needed: true
  ffmpeg_path: ffmpeg
  probe_timeout_secs: 120
  remux_timeout_secs: 21600
  probe_bytes: 2097152
  exts: [.mp4, .m4v, .mov]
  fail_archive_on_error: false
```

faststart 只复制流、不重新编码，并且只在任务脱离 qB 后运行。替换前会验证临时输出。
当 `fail_archive_on_error: false` 时，原媒体会保留，归档仍可继续。

## 重复与小文件

```yaml
dup_check:
  enabled: false
  scan_new_in_daemon: true
  new_torrent_scan_secs: 300
  check_library: true
  check_qb: true
  state_file: /var/lib/qb-manager/dup-alerts.json

skip_small_files:
  enabled: false
```

后台路径都只处理有管理标签的任务。每个启用媒体库分别维护包含顶层条目的重复/搜索
索引。媒体库离线时保留最后一次完整快照并标记为 `stale`，不完整刷新绝不会被解释成
“没有重复”。可用 `qb lib refresh [<id>]`、`qb find ... --source library` 以及
`qb status [--json]` 的媒体库部分查看新鲜度；`qb lib check` 执行实时健康检查。任务统计
互斥分为 `downloading`、`seeding` 和 `archive_ready`：下载 100% 后只要仍在上传就属于
`seeding`，只有进入 `stoppedUP`/`pausedUP` 才属于 `archive_ready`。小文件
功能只通过 qB 把优先级设为 0，不直接删除路径。

## 死种

```yaml
dead_torrent:
  enabled: false
  action: telegram_confirm   # report | telegram_confirm | auto_delete
  download_dead_after_days: 3
  meta_dead_after_hours: 12
  delete_files: true
  audit_log: /var/log/qb-manager/dead-torrents.jsonl
```

首次观察到异常时开始计时；进度、剩余量或状态恢复会重置。观察间隔超过
`max(2 * poll_interval_secs, 60)` 时也会重新开始一轮，因为此时无法证明信号连续。建议
使用 `telegram_confirm`。`auto_delete` 仍要求 active、管理标签、规范路径检查、最后一次
实时规则/标签/哈希复核和成功审计。

JSONL 审计会记录 magnet URI、tracker URL、任务名和路径；magnet/tracker 值可能包含私有
站点 passkey。Unix 上新建审计文件权限为 `0600`，但仍须限制备份和保留范围，并配置日志
轮转；参见部署文档。

## Telegram 通知

```yaml
notifications:
  enabled: false
  telegram:
    bot_token_file: /etc/qb-manager/credentials/telegram-token
    chat_id: ""
    language: zh-CN          # en | zh-CN
    allowed_user_ids: []
    message_thread_id: 123   # 可选 forum topic
    notify_startup: false
  events:
    dead_torrent: true
    archive_error: true
    poll_error: true
    archive_success: false
    codec_incompatible: true
    duplicate: true
    library_health: true
  batch_dead_per_poll: true
  poll_error_threshold: 3
```

active 模式下，只要可能显示破坏性按钮，空 `allowed_user_ids` 就会被拒绝。这里必须填写
Telegram 数字用户 ID，而不是用户名。所有消息都明确使用 Telegram HTML parse mode，
并转义每个动态值。媒体库等待/恢复、远端校验失败和归档完成沿用同一套本地化 HTML 卡片。
