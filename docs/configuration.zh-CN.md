# 配置参考

简体中文 · [English](configuration.md)

qb-manager v2 有意把管理员配置、可变媒体库路由和运行状态分开：

| 来源 | 用途 | 常规写入者 |
|---|---|---|
| `config.yaml` | qB 连接、安全门、功能策略和运行限制 | 管理员 |
| `libraries.yaml` | 本地/rclone 媒体库和默认归档库 | `qb lib ...` |
| `state.db` | 单任务指定、归档阶段、索引、钩子和通知 outbox | qb-manager |

生成的当前结构使用 `config_version: 2`。主配置和媒体库 catalog 中的未知字段都会被拒绝，
因此拼错的安全选项不会被悄悄忽略。可复制参考以
[config.example.yaml](../config.example.yaml) 和
[libraries.example.yaml](../libraries.example.yaml) 为准；每次修改后都要运行 `doctor`。

## 创建或迁移配置

### 创建新的 v2 配置

请生成两个文件，不要直接复制旧版本配置：

```bash
sudo install -d -m 0750 -o qb-manager -g qb-manager /var/lib/qb-manager
sudo qb-manager init --output /etc/qb-manager/config.yaml \
  --catalog-output /var/lib/qb-manager/libraries.yaml --language zh-cn
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

`init` 会在任一输出已存在时拒绝覆盖。不指定 `--catalog-output` 时，非系统配置会在旁边
创建 `libraries.yaml`；`/etc/qb-manager/config.yaml` 默认使用
`/var/lib/qb-manager/libraries.yaml`。省略 `config_version` 并不是启用 v2 的捷径：兼容解析器
会把它视为 v1，因此要求存在 `paths.dest_dir`。

### 迁移 config_version 1

v1 只有一个 `paths.dest_dir`。旧服务运行时可以先预览，实际写入前必须停止服务：

```bash
sudo qb --config /etc/qb-manager/config.yaml lib migrate --dry-run
sudo systemctl stop qb-manager
sudo qb --config /etc/qb-manager/config.yaml lib migrate
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

迁移会根据 `paths.dest_dir` 创建已启用的 `local-main`，写入指定 catalog，保存
`config.yaml.v1.bak`，移除 `dest_dir`，再原子替换主配置。它不会移动媒体、修改 qB 路径或
启用归档。已有持久化任务继续使用已捕获的旧目标。`migrate --dry-run` 不写任何文件，并
刻意省略主 YAML 正文，避免旧内联凭据进入日志或终端历史。

比 v1 更早的配置应另行生成 v2 文件，再逐项复制值。临时别名 `daemon` -> `runtime`、
`notify` -> `notifications` 不会完成完整迁移。请把内联秘密移入文件，恢复必需标签，配置
原子完成钩子，并在启用前用 observe 模式验证。

## 凭据与 qBittorrent 端点

不要把秘密放入 YAML 或命令行参数：

```yaml
qbittorrent:
  endpoint: http://127.0.0.1:8080
  allow_insecure_remote_http: false
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key
    allow_unauthenticated_localhost: false

notifications:
  enabled: true
  telegram:
    bot_token_file: /etc/qb-manager/credentials/telegram-token
    chat_id: "-1001234567890"
```

凭据路径必须是已存在、非符号链接的普通文件。Unix 只接受服务用户所有的 `0600`，或
`root:<服务组>` 所有的 `0640`；权限更宽会阻止启动。qBittorrent 4.x 可以改用
`auth.username` 和 `auth.password_file`。通过环境变量接入秘密管理器时可设置：

- `QB_MANAGER_QB_API_KEY`
- `QB_MANAGER_QB_PASSWORD`
- `QB_MANAGER_TELEGRAM_BOT_TOKEN`

非空环境变量优先于对应凭据文件；空变量会明确回退到文件。兼容期仍可解析旧内联 `api_key`、`username`、
`password` 和 Telegram `bot_token`，但应移除；如果曾经提交，还应轮换。qb-manager 不会
打印解析后的秘密值。

`qbittorrent.endpoint` 必须是带主机的绝对 HTTP(S) URL。用户信息、query 和 fragment
都会被拒绝。非 loopback 主机的明文 HTTP 默认拒绝，只有显式设置
`allow_insecure_remote_http: true` 才表示接受明文控制流量。loopback 端点如果没有 API key
或用户名/密码，也必须显式设置 `auth.allow_unauthenticated_localhost: true`，表示信任 qB 的
localhost 免认证机制。

## 受管路径与安全边界

`paths.download_dir` 是 qb-manager 看到的下载根。如果 qB 在 Docker 内运行，用最长匹配
前缀转换容器路径：

```yaml
paths:
  download_dir: /srv/qbittorrent/downloads
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads

libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml

safety:
  mode: observe                 # observe | active
  required_tags: [qb-manager]
  auto_tag_new_torrents: false
  clear_force_start_on_download_complete: false
```

如果 qb-manager 也位于容器内，`to` 应填写它在自身容器中看到的路径。执行破坏性操作前，
映射后的内容路径必须规范化为 `download_dir` 的严格子路径；根目录本身、相似前缀的相邻
目录、不存在的路径和符号链接逃逸都会被拒绝。

实时任务必须具备 `required_tags` 中的每个值。active 模式拒绝空标签列表。
`safety.mode: observe` 是常规只读门；兼容/紧急开关 `runtime.dry_run: true` 即使在
`safety.mode: active` 下也会强制 observe 行为。

`auto_tag_new_torrents` 首次开启时会把当前可见 torrent 建立为基线，之后仅对映射保存路径
位于 `paths.download_dir` 下的新任务添加全部必需标签。它不会回填旧任务，也不会补回管理员
手工删除的标签。状态原子保存在 `runtime.job_dir/torrent-automation-state.json`。

`clear_force_start_on_download_complete` 仅在受管 torrent 同时满足 `progress >= 1.0` 和
`amount_left <= 0` 后清除强制启动。它不会立即停止任务，而是让 qB 恢复普通做种策略。只有
qB 分享限制动作是**停止**时才允许执行；只要 `force_start` 仍为 true，任务就不会进入归档。

### 运行时配置 CLI

```console
qb set ls
qb set ls --json
qb set safety.auto_tag_new_torrents true
qb set safety.clear_force_start_on_download_complete true
qb set reset safety.auto_tag_new_torrents
```

覆盖值原子保存在 `runtime.state_db` 同目录的 `runtime-settings.yaml`，daemon 会在安全边界
应用。`ls` 显示取值、来源、类型和生效模式；秘密始终脱敏，也不能通过该 CLI 传入。本版本
热更新白名单为 `safety.mode`、`safety.required_tags`、两个自动化开关、`archive.enabled`、
`skip_small_files.enabled` 和 `runtime.dry_run`；其它属性需修改主 YAML 并重启服务。

## 媒体库 catalog 与路由

### Catalog 结构与生命周期

独立 catalog 让 CLI 路由修改可以加锁并原子替换，而无需让主配置变为可写：

```yaml
catalog_version: 2
revision: 1
assignment_epoch: 0
active_library: local-main

libraries:
  - id: local-main
    name: 本地媒体库
    kind: local
    root: /srv/media/local
    workspace_root: /srv/media/.qb-manager-archive/local-main
    enabled: true
    archive_enabled: true
    index_interval_secs: 1800

  - id: cloud-main
    name: 云媒体库
    kind: rclone_mount
    mount_path: /srv/rclone/cloud
    remote_root: "cloud:Media"
    workspace_root: /var/lib/qb-manager/archive/cloud-main
    rclone_config: /etc/qb-manager/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
    enabled: false
    archive_enabled: false
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

媒体库 ID 是稳定的小写 slug。每个根必须是非根绝对路径；不能与 `download_dir` 或其它
媒体库重叠。每个允许归档的条目还必须配置已存在、canonical 的本地 `workspace_root`，
且它位于所有下载/媒体库根和其它 workspace 之外。本地库的 workspace 必须与 `root`
在同一文件系统，因为最终发布使用原子、不覆盖 rename。允许归档的 rclone 条目只在
本地处理完成后上传到 `remote_root` 下同级的 `<番号>.incomplete` 目录；旧的
`remote_workspace_root` 字段可作为 catalog/快照兼容元数据保留，但新事务不会读取或写入该
远端路径。
`enabled` 允许参与索引和路由，`archive_enabled` 允许接收新归档。只用于浏览/索引的
条目可以设为 `archive_enabled: false` 并省略 `workspace_root`。默认归档库必须同时启用两项。
每次 CLI 修改都会递增 `revision`；`use --all` 还会递增 `assignment_epoch`。

示例云库默认禁用。先让挂载和凭据可用，再明确启用两种角色：

```bash
qb lib check cloud-main
qb lib check cloud-main --write-test
qb lib edit cloud-main --archive-enabled true
qb lib enable cloud-main
```

只允许在守护进程和所有 `qb lib` 写入者停止后手工修改。递增 `revision`，使用
`qb lib check` 验证，再重启。日常操作应优先使用 CLI。

### 媒体库 CLI

`qb library` 是 `qb lib` 的别名。完整命令面如下：

```bash
qb lib list [--json]
qb lib show <id> [--json]
qb lib add local <id> --path <绝对路径> --workspace <绝对路径> [--name <名称>] [--use]
qb lib add rclone <id> --mount <绝对路径> --remote <remote:path> \
  --workspace <绝对路径> \
  --rclone-config <rclone.conf> [--binary /usr/bin/rclone] [--name <名称>] [--use]
qb lib edit <id> [--name <名称>] [--path <路径>] [--workspace <路径>] \
  [--remote <remote:path>] \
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
qb lib migrate-catalog [--dry-run] --workspace <id=/绝对路径>... \
  [--disable-archive <id>...]
```

`qb lib migrate` 仍用于把旧 `config_version: 1` 单文件配置转为 v2。独立的
`migrate-catalog` 是 1.x 升级到 2.x 的必需 catalog 迁移：每个允许归档的库都需一条
本地 workspace 映射。已弃用的 `--remote-workspace` parser 仅在 rclone add/edit 与 catalog
迁移中保留，用于导入或保存旧 `remote_workspace_root` 兼容元数据。当前协议的媒体库不要传入
该参数；新事务不会读取或写入对应远端路径。
需要只浏览时可用 `--disable-archive`。迁移要求 SQLite quiescent、
没有待复核旧 journal，真实写入时 daemon 必须停止。`--dry-run` 会输出完整 catalog v2
且无副作用；真实迁移会创建 `libraries.yaml.v1.bak` 并原子替换 catalog。

`disable` 和 `delete` 会拒绝默认归档库、有生效单任务指定的库，以及有未结束归档 job 的库。
未结束 job 指向某个库时，也不能修改本地根或 rclone `mount_path`（`--path`）、
`remote_root`（`--remote`）和 `rclone_config`。CLI 仍允许修改 rclone binary/并发值和
`archive_enabled`，但已经进入 `detaching` 或之后阶段的 job 会继续使用冻结快照，不采用
新值。`delete` 只删除 catalog 和缓存状态，绝不删除媒体。

### 路由优先级与 detaching 冻结点

[![媒体库路由与冻结边界](diagrams/library-routing.zh-CN.svg)](diagrams/library-routing.drawio)

可编辑源文件：[library-routing.drawio](diagrams/library-routing.drawio)

路由优先级为“精确的 `qbm-<媒体库ID>` 标签” -> “生效的单任务指定” ->
`active_library`（持久化的默认归档库）：

| 命令 | 影响的任务 | 已有单任务指定 | 现有数据 |
|---|---|---|---|
| `qb lib use <id>` | 当前及未来没有单独指定的任务 | 保留 | 不移动 |
| `qb lib use <id> --all` | 当前及未来所有仍可重新路由的任务 | 通过新 epoch 原子失效 | 不移动 |
| `qb lib assign <id> <hash...>` | 只影响选中的实时任务 | 在当前 epoch 创建/替换 | 不移动 |
| `qb lib unassign <hash...>` | 选中的实时或持久化指定 | 删除，改用默认归档库 | 不移动 |

qBittorrent 使用逗号分隔标签；`qbm-*` 后缀会大小写敏感地精确匹配媒体库 ID。未知、空后缀或
大小写错误的标签会被忽略，并通过 Telegram 去重告警。重复指向同一媒体库没有影响；指向不同
媒体库的多个有效标签会产生冲突。标签命中停用或禁止归档的媒体库时会选定该库但阻止 detach，
不会回退。标签不会删除 SQLite 单任务指定，移除标签后会恢复单任务指定或默认归档库。

切换路由绝不会迁移当前下载/做种文件，也不会搬迁已经完成的归档。`planned` job 仍附着在
qB 上；路由变化时，只会重新规划其媒体库、路由/catalog 字段、后端快照、暂存和目标。job
ID、源、最初 qB 文件清单和已捕获的 `codec_ok` 不会刷新；实时 content path 变化会阻止
detach。就在从 qB 删除之前，qb-manager 会锁定 catalog、重新解析路由，并原子认领 job 的
`detaching` 阶段。从该认领成功起，目标字段会被冻结以供崩溃恢复；越过此边界后的切换不能
改变目标。如果恢复确认中断的 detach 从未生效，并把 job 退回 `planned`，也只有这些路由
字段重新变得可规划。

选定媒体库不可用时绝不隐式回退。detach 之前，torrent 会继续留在 qB 等待；从
`detaching` 开始，冻结 job 会保留当前仍属于它的载荷与证据，并重试已选后端。

### rclone 挂载媒体库

`rclone_mount` 有意区分两个位置：

- `mount_path` 是由外部监督器维护的现有 FUSE 挂载，用于存活检查和媒体访问；
- `remote_root` 是索引和归档写入时由 rclone CLI 直接使用的命名 `remote:path`。

qb-manager 不负责挂载或卸载 FUSE。请使用 systemd、Docker 或其它监督器管理；容器部署
需要合适的 bind propagation。rclone 配置必须允许服务读取，并建议以只读方式挂载。
程序拒绝 inline rclone backend，因为其 URL 类值可能包含凭据。qb-manager 可以检查挂载
类型和 remote 连通性，但无法证明两个独立配置的路径确实指向同一个账号。

搜索和重复索引会先确认挂载存活，再对 `remote_root` 使用 `rclone lsjson`，避免递归遍历
缓慢的 FUSE。CLI 直接归档成功后，内容可能要等独立管理的挂载缓存刷新才会在
`mount_path` 中出现。

## 启用与归档资格

按以下顺序启用：

1. 保持 `safety.mode: observe`，并关闭破坏性功能的 `enabled`。
2. 配置凭据、路径、一个健康的默认归档库和 Docker 完成钩子。
3. 运行 `qb doctor`，再运行 `qb run --once --dry-run`。
4. 只给应由 qb-manager 管理的任务添加全部 `required_tags`。
5. 每次只开启一项功能，再审查一次 dry-run，最后切换到 `active`。

实时 detach 前检查必须同时满足以下归档条件：

- `archive.enabled: true`、active 模式和全部必需标签；
- `progress >= 1.0` 且 `amount_left <= 0`；
- qB 5.x 状态为 `stoppedUP`，或 qB 4.x 别名 `pausedUP`；
- 内容路径规范化后严格位于 `download_dir` 下；
- 选定媒体库已启用、允许归档、健康且可写；
- qB 清单中至少有一个优先级不为 `0`、大小不低于 `rules.min_file_size_mb` 的文件。

`uploading`、`stalledUP`、`forcedUP`、`queuedUP` 和检查状态都不具备归档资格。分享率/时间
做种策略由 qB 管理；只有 qB 停止做种后 qb-manager 才会归档。

`archive.enabled: false` 和媒体库的 `archive_enabled: false` 只限制新 job 及 detach 前的
`planned` 处理，并不是进行中事务的暂停开关。只要安全模式仍为 active，已经进入
`detaching`、`detached`、`optimized`、`committed` 或 `cleaning` 的 job 就会使用冻结后端
快照继续恢复。人工介入前必须停止服务；有限的终态取消操作见[恢复说明](recovery.zh-CN.md)。

## 运行与低 IO 执行模型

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

[![低 IO 串行与并发边界](diagrams/low-io-serialization.zh-CN.svg)](diagrams/low-io-serialization.drawio)

可编辑源文件：[low-io-serialization.drawio](diagrams/low-io-serialization.drawio)

- `sync_interval_secs` 控制 qB 增量同步和钩子兜底周期。
- `poll_interval_secs` 控制完整维护、恢复和归档扫描周期。
- `storage_profile` 选择 HDD/SSD 探测批次（32/128）和旧版索引缓存周期。v2 媒体库改用
  各自的 `index_interval_secs`（本地默认 1800，rclone 默认 3600）。
- `disk_io_concurrency` 是归档和编码探测路径（以及旧版媒体库扫描）共享的许可数；它不是
  归档 worker 数量。
- `probe_concurrency` 限制一个探测批次和磁盘许可内的并发 ffprobe 进程。
- `remux_concurrency` 限制当前这一个 Faststart 目录树内并行处理的文件数。

主循环只执行快照刷新、校验、manifest 捕获和 durable enqueue。后台单归档 worker 负责
detach、workspace 复制、Faststart、发布、验证和源清理，并在停机时停在 durable phase 边界。编码探测和
到期索引任务也不占用同步循环；失败 job 保留 durable phase 等待重试。提高
`disk_io_concurrency` **不会**创建跨 torrent worker；ready job 始终使用 `LIMIT 1`。

在当前这一个 torrent 内，`remux_concurrency > 1` 可以启动多个 ffmpeg 进程；一条 rclone
命令也可以使用对应媒体库的内部传输并发。机械盘和双核 CPU 建议三个 runtime 值都保持
`1`，rclone 使用下文的 `1/2/1`。

较长的跨文件系统或云事务会推迟后续归档及共享 permit 的 probe/index 工作，但不会阻塞 qB
同步或 Telegram update。Polling/私有 webhook 接收、持久化 update 队列与单 executor、通知 outbox
独立运行。每条 rclone 子进程有 24 小时
截止时间，但一个事务会调用多条命令并可重试，因此这不是整个任务的 24 小时上限。新
持久化工作使用 SQLite；`job_dir` 仅用于兼容导入。状态数据库会强制单运行实例。

## 归档变换与目标策略

### 整理与冲突行为

```yaml
archive:
  enabled: false
  conflict_policy: fail      # fail | suffix

organizer:
  strategy: original_name    # original_name | media_code

rules:
  min_file_size_mb: 128
  video_exts: [.mp4, .mkv, .avi, .wmv, .ts]
  code_strip_patterns: []
```

`original_name` 与 `media_code` 仍供旧 organizer 路径使用。新归档任务对下载根单文件、嵌套
文件和目录型 torrent 统一采用同一目标目录规则：应用可选的 `code_strip_patterns` 后，先从
源 basename、再从 torrent 名提取规范化番号，例如纯 `LULU-277`，且不追加 torrent hash。
无法提取时使用既有的确定性源名称回退；包装目录内的媒体文件名保持不变。此规则只作用于
新规划任务，不会重命名媒体库中已有内容。

`fail` 拒绝已有目标；`suffix` 选择新的带编号目录。两种模式都不会覆盖或合并已有媒体。
`rules.video_exts` 控制媒体发现；扩展名会规范化为带点的小写形式。

实际事务如下：

```text
捕获不可变 qB 文件清单
  -> 冻结源与 workspace 身份
  -> 认领 detaching 路由
  -> qB deleteFiles=false
  -> 把未变更的源复制到 <workspace_root>/<job-id>/payload
  -> 验证复制，并且只在其中按清单清理小文件
  -> 只在其中执行条件式 Faststart，持久化优化后布局
  -> 本地原子不覆盖发布，或 rclone 上传到同级 <番号>.incomplete
  -> 证明原生同 remote DirMove 到 final；验证并激活
  -> 确认同一哈希仍不在 qB 中
  -> 由清单/身份授权的原源与 workspace 清理
```

成功收到 delete 响应前，任何 qB 查询失败都会让 torrent 保持 attached。预检可创建并立即删除
精确 workspace probe，但不会创建 job workspace，也不写入媒体库。detach 后，清理和 Faststart
只对已验证的 workspace 副本执行；在目标提交前，原下载树保持字节不变。恢复的
`detached` 及之后阶段必须在下一受保护阶段前证明准确哈希不存在；哈希存在或查询失败都会
保留持久化阶段和当前 job 自有载荷/证据，受阻的 `cleaning` job 还会退回 `committed`。

失败会用 30 秒起、最高 30 分钟的指数延迟设置 `next_attempt` 最早重试时间。真正的重试只在
启动或之后的维护轮次执行，还会被默认 300 秒轮询或其它串行归档尝试推迟。只有目标证明
成功，并且最后一次实时 qB 查询确认同一哈希没有被重新加入后，才会授权删除源文件。

### 小文件行为

`rules.min_file_size_mb` 有两个独立效果，但只有一个效果带可选开关：

1. `skip_small_files.enabled: true` 时，符合条件的未完成下载会把小于阈值的清单文件设为
   qB priority `0`。这是下载期 qB 设置，不会删除文件系统路径。
2. 每次 active 归档都会在 qB detach 后从外部 workspace 副本中删除捕获清单中小于
   阈值的文件，无论 `skip_small_files.enabled` 是 true 还是 false。该变换不使用原下载树
   或媒体库树。这里**没有独立的归档清理开关**。

首次规划新 job 时，系统会在持久化前要求 qB 清单至少包含一个大小不低于阈值、且优先级不为
`0` 的文件；否则会拒绝归档，并把 torrent 留在 qB。

清理时，不安全的清单相对路径、负数 size 或缺失路径会跳过，不删除该条目。若现存目标是
符号链接/特殊文件、大小不符、逃出已验证根，或在两次检查之间身份发生变化，job 会中止并
停在持久化 `detached` 阶段。Unix 冻结身份包含 device/inode、纳秒 mtime/ctime、mode、路径和长度；
复制完成后会再次校验，复制/发布 mode 会清除特殊位。随后会移除空目录。这条规则通常会删除字幕、NFO、图片和
sample，不只是垃圾文件。如果归档时必须保留所有小文件，请设置
`rules.min_file_size_mb: 0`。

任何 job 仍处于优化前的 `planned`、`detaching` 或 `detached` 时，都不要修改
`rules.min_file_size_mb` 或 `faststart.*`。恢复 job 会读取当前进程的设置，但最初 qB 清单和
创建时捕获的 `codec_ok` 已持久化，路由重规划也不会刷新它们。规划后调高阈值可能绕过最初
的非空载荷预检，删空 workspace 副本，使 job 无法优化或发布；冻结原源仍保留供人工恢复。

### 编码门与 Faststart 行为

```yaml
media:
  preset: none               # none | jellyfin_edge | custom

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

归档 Faststart 仅在 `faststart.enabled && faststart.on_archive && codec_ok` 时运行。创建 job
时如果编码检查关闭，捕获的 `codec_ok` 为 true；如果开启，只有当时的 `ok` 报告会被捕获为
true。不兼容、无媒体或探测失败不会阻止归档本身，但会跳过 Faststart。路由重规划不会刷新
该持久化门禁。`jellyfin_edge` 会提供经过测试的 codec/container 和 Faststart 扩展名列表，
但不会自动开启任何功能。

Faststart 在 detach 和小文件清理后执行，且只在外部 workspace payload 中运行。它使用
流复制（`-c copy`），写入同目录临时文件，验证后原子替换 workspace 文件；绝不会修改
正在做种的文件或已在媒体库可见的文件。只有配置扩展名属于候选。

`only_if_needed: true` 只控制“`moov` 是否已经位于文件头”的判定；它**不代表**文件头
已有 `moov` 时一定完全跳过。轨道映射或非零时间戳仍可能触发 remux。
`map_primary_av_only: true` 时，只要触发 remux，就只映射第一个视频和可选的第一个音频。
额外音视频、字幕、封面、附件和数据流都可能丢失。如需保留所有流，请设为 `false`，并在
active 部署前用代表性媒体测试。

单文件失败会保留该文件原件，并删除其临时输出。`fail_archive_on_error: false` 时仍会
处理其它文件并继续归档；设为 `true` 时，目录树汇总发现失败后会在提交前停止归档。两种
设置都不会恢复已经删除的小文件，也不会回滚已经成功 remux 的媒体；Faststart 是按文件
部分提交的优化。每个并发 remux 还可能需要接近一份源文件大小的额外本地空间。

### Rclone 并发、验证与空间

对单条 rclone 归档命令：

- `transfers` 是 rclone 可同时传输的文件数；
- `checkers` 是元数据/检查并发数；
- `multi_thread_streams` 是单个符合条件的大文件传输内部的流数。

针对低 IO 双核主机，默认值分别为 `1`、`2`、`1`。它们只作用于当前运行的一个 torrent，
不会绕过 torrent 级串行。因此多文件云任务在 `transfers: 1` 下每次只上传一个文件，最多
两个元数据检查可以重叠，单个大文件只使用一个流。

云提交会在 `remote_root` 下创建任务绑定的 `<番号>.incomplete` 目录，先写 `.ignore`
与 claim，再上传已优化的本地 workspace payload。校验通过并写入 completion marker 后，
通过同一 remote 的服务端目录改名去掉后缀。qb-manager 只接受明确的原生 DirMove 成功事件、
没有 fallback 事件且远端只留下 final 的结果，随后持久化绑定 job 的
`.qb-manager-publish.json`。最终 payload 与发布证明再次通过验证后才删除 `.ignore` 并允许
清理源文件；结果不确定时进入人工复核。这消除了旧流程的 remote-to-remote 副本和远端双份
空间峰值。

上传与验证会有意使用 `--size-only`，但证明强度取决于剩余证据：

- 本地源仍存在时，源到 incomplete、源到最终位置的检查会比较原始相对路径/大小，并独立核对
  文件数/总字节；
- 源缺失但 incomplete 仍存在时，匹配标记与聚合文件数/字节会绑定该事务，但不能把其当前
  路径列表重新与原始清单对照；
- 源和 incomplete 都缺失时，恢复只剩 job 绑定的最终 claim/completion/publish-proof marker
  与最终聚合文件数/字节；当前协议缺少发布证明的 final 绝不会被自动激活。

marker 中的清单 SHA-256 是规划器记录的规范化路径/长度元数据摘要；qb-manager 不会根据
远端内容重新计算。云端检查都不哈希媒体字节，因此无法发现长度不变的内容损坏。空目录和
文件系统元数据不会保留。

## 完成钩子与有界输入

```yaml
hooks:
  finished:
    enabled: true
    inbox_dir: /srv/qbittorrent/downloads/.qb-manager/inbox
    max_attempts: 12
    access: private              # private | shared_group
```

`inbox_dir` 必须是管理器看到的、与 qB 容器钩子相同的共享目录；相对路径会在
`download_dir` 下解析。完成事件只会加速检查，不会绕过做种策略或归档资格。

`access: private` 使用 `0700` inbox 和 `0600` job。qB 容器与非 root 管理器通过同一服务组
共享时使用 `shared_group`：一次性把 inbox 建为 `root:<服务组>` `2770`，为钩子设置
`QB_MANAGER_HOOK_ACCESS=shared_group`，提交的 `.job` 必须是 `0660` 且 other 无权限。普通
轮询不会重复 chmod；只有 inbox 直接子项 `.job` 的创建/重命名提交才会唤醒导入器。

每轮导入最多检查 1,024 个目录项并处理 256 个 `.job` 文件。事件必须是不超过 16 KiB 的
UTF-8 普通文件。无效输入进入 `quarantine`；用尽重试的事件会在 `qb jobs list` 中显示为
`dead_letter`。请检查并删除隔离文件，只在修复原因后重试死信。所有 `qb jobs` 命令都需要
守护进程的实例排它锁，因此执行前必须停止服务。

兼容导入把旧平面队列限制为 1 MiB 和 4,096 个非空哈希，旧事件限制为 16 KiB。qB
登录/版本/修改/错误响应正文上限为 64 KiB；成功任务列表、同步响应、单任务响应和文件列表
为 64 MiB。Telegram 普通响应上限为 256 KiB，`getUpdates` 为 4 MiB。超限响应会失败，
不会被无限缓冲。

## 媒体检查、重复与索引

```yaml
codec_check:
  enabled: false
  allowed_video_codecs: [h264, avc, hevc, h265]
  allowed_audio_codecs: [aac, mp3, ac3, eac3, opus, flac]
  allowed_containers: [mp4, m4v, mov, mkv]
  require_audio: true
  ffprobe_path: ffprobe
  timeout_secs: 120
  state_file: /var/lib/qb-manager/codec-alerts.json
  scan_completed_in_daemon: true
  queue_file: /srv/qbittorrent/downloads/.codec-check-queue

dup_check:
  enabled: false
  state_file: /var/lib/qb-manager/dup-alerts.json
  queue_file: /srv/qbittorrent/downloads/.dup-check-queue
  scan_new_in_daemon: true
  new_torrent_scan_secs: 300
  check_library: true
  check_qb: true

skip_small_files:
  enabled: false
```

守护进程编码扫描要求下载完成且带管理标签；“下载完成”仍可能处于做种状态，不代表具备
归档资格。结果会绑定任务和媒体策略，因此内容未变化时不会重复探测。`queue_file` 字段仅
用于兼容导入；新的 Docker 部署应使用原子 hook inbox。

每个已启用媒体库都有顶层搜索/重复缓存索引。本地默认每 1,800 秒刷新，rclone 默认每
3,600 秒刷新。刷新失败会保留上一个完整快照并标记为 `stale`，绝不会被解释成空媒体库。
可用 `qb lib refresh [<id>]`、`qb find ... --source library` 和 `qb status [--json]` 检查；
`qb lib check` 执行实时健康检查。

交互终端中，`qb status` 是每秒刷新的只读多视图仪表盘。使用 `Tab` 或 `1`–`4` 切换
Overview、Archive、Libraries 与 Issues，按 `q`、`Q` 或 Ctrl+C 退出。颜色会按终端能力在
truecolor、256 色、16 色与单色之间自动降级。
可用 `--interval 1..60` 调整周期，或用 `--once` 只显示一次。JSON 和非 TTY 始终只执行一次；
全局 `--color auto|always|never` 遵循 TTY、`NO_COLOR` 和 `TERM=dumb`。刷新失败时保留上一份
快照并标记 stale。

`status --json` 保留所有已有字段与含义，包括 `archive_ready` 和 `quiescent`。2.0 只追加
`status_version`、`generated_at`、`archive_pipeline`、`issues` 与 Telegram 传输/队列详情。归档
pipeline 会把持久化阶段与当前操作、文件、字节/文件进度、最近事件、等待原因、重试和
最后错误整合。只有 hook/archive/executing action/legacy review 计数全部为零时 quiescent 才为
true；原子部署遇到 false 必须中止。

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

计时从第一次连续异常样本开始。进度、剩余字节或状态恢复会重置；采样间隔超过
`max(2 * poll_interval_secs, 60)` 也会重新开始计时。推荐 `telegram_confirm`。
`auto_delete` 仍然要求 active 模式、管理标签、规范路径检查、最后一次实时规则/标签/哈希
复核以及持久化审计写入成功。

JSONL 审计包含 magnet URI、tracker URL、名称和路径。magnet/tracker 可能包含私有站点
passkey。Unix 新文件权限为 `0600`，但备份、保留策略和日志轮转也必须限制访问。

## Telegram 通知

### Telegram 管理与群组审批

`notifications.telegram.management.enabled` 用于开启 2.x 控制舱。只配置一个正数
`admin_user_id`；未填写时可用正数私人 `chat_id` 兼容迁移。群组 update 必须先由 Telegram
确认 Admin 当前仍在群里，否则失败关闭并完全静默。Admin 在私聊中按 `(群组, 用户)` 授予
Reader 或建议者；Reader 只读，建议者的每项修改都是固定 3600 秒过期的持久提案。删除数据
还需要 Admin 在 60 秒内进行第二次确认。非 Admin 私聊和未授权/不安全群组不收到任何回复。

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
    update_mode: polling     # polling | webhook
    webhook:
      public_url: ""         # https://qb.example.net/telegram/webhook
      listen_addr: "127.0.0.1:8090"
      secret_token_file: "" # 经权限校验的 secret，不允许 inline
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

当 active 行为可能显示破坏性 Telegram 按钮时，空 `allowed_user_ids` 会被拒绝。必须使用
Telegram 数字用户 ID，而不是用户名。`telegram_confirm` 要求通知和 `dead_torrent` 事件
同时启用。所有外发消息都明确使用 Telegram HTML parse mode，并转义动态值；
`message_thread_id` 可指定 forum topic。

机器人支持 `/find [--source all|library|qb] <query>`、`/libraries`、`/library <id>` 和
`/library <id> contents`。媒体库内容和任务列表每页六项；缓存内容会显示 stale/offline，
不会把刷新失败伪装成空库。Telegram qB 搜索只返回受管 torrent。除了私聊 Admin，路径和
remote 名都会脱敏。分页 session 十分钟后过期，并绑定原 chat 和 user。

Polling 是默认模式，只需出站 HTTPS。启动时会删除旧 webhook，并在执行前把规范化 update
与新 offset 原子持久化。Webhook 模式要求带非根路径的 HTTPS `public_url`、私有 IP
`listen_addr` 和权限合格文件中 32-256 字节的字母/数字/`_`/`-` secret。必须把 listener
置于 TLS 反向代理之后，禁止直接暴露。接收端校验 `X-Telegram-Bot-Api-Secret-Token`，
先持久化 update 再返回 HTTP 200，队列/数据库失败时返回 503，并在 `qb status` 显示
注册/远端 pending 健康。没有公网 TLS 端点时保持 polling。

Callback data 不超过 64 字节。durable insertion 后，独立单 executor 再编辑原卡片显示结果。
崩溃中断的只读工作可重放；中断的修改会变为 `needs_review`，绝不盲目重放。

## 验证清单

配置或 catalog 变更后运行：

```bash
sudo qb --config /etc/qb-manager/config.yaml doctor
sudo qb --config /etc/qb-manager/config.yaml lib list
sudo qb --config /etc/qb-manager/config.yaml lib check
sudo qb --config /etc/qb-manager/config.yaml run --once --dry-run
sudo qb --config /etc/qb-manager/config.yaml status
```

对于云媒体库，在路由任务之前额外运行 `qb lib check <id> --write-test`。`qb status` 中的
`archive_ready` 只是全部 qB torrent 基于下载完整与上传停止状态得到的生命周期计数；它不
检查标签、功能开关、路径或媒体库健康，也不等于实际会归档的数量。把 `safety.mode` 改成
`active` 前，应把它与严格 dry-run、选定路由、assignment epoch、stale 索引、本地/远端
剩余空间、小文件阈值和 Faststart 流策略一起复核。
