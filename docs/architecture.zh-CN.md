# 架构说明

简体中文 · [English](architecture.md)

`qb-manager` 是一个围绕持久化 SQLite 日志构建的单进程 Rust 服务。下列图表描述当前 v2
格式的实现边界与失败语义；Rust library crate 属于内部边界，并不承诺稳定公共 API。

![qb-manager 四层系统架构](diagrams/system-architecture.zh-CN.svg)

[可编辑 Draw.io 源文件](diagrams/system-architecture.drawio)

Draw.io 可直接打开该源文件；两个页面都是使用内置形状与 Helvetica 的可编辑 mxGraph XML。
建议图题/引用：“qb-manager 2.0 四层系统架构”，来源为本仓库
`docs/diagrams/system-architecture.drawio`。

## 运行模型

系统分为交互、适配、业务 worker、持久化/外部系统四层。qBittorrent 状态
通过 Web API 增量同步或可选的 Docker 完成钩子 inbox 进入系统；媒体库定义来自
`libraries.yaml`；任务、重试、操作、观察、归档 activity/event、规范化 Telegram update 和通知
outbox 保存在 SQLite WAL 中。所有归档变换都在外部本地 workspace 中进行；本地库只接收
一次最终文件系统发布，云库则通过 rclone CLI 而非 FUSE 发布。

唯一 daemon broker 只以 `sync/maindata?rid=0` 初始化 qB 状态，随后在固定的一秒节拍上应用增量
diff 并发布不可变共享快照。CLI、Telegram、归档和自动化读取只消费该快照，不能唤醒 broker，
也不能自行发起实时列表请求。`maindata` 不包含的数据、认证和写操作统一进入同一 broker 的
有界、限流、串行输出队列；可安全重放的读取错误进入冷却区，冷却完成后优先于普通等待项，
而结果不确定的写操作绝不自动重放。完整维护通常每五分钟执行一次。完成钩子可唤醒轻量处理，
但它只是分析提示，不是归档授权。主循环只校验候选并持久化入队，单归档 worker 在共享磁盘
permit 下负责 detach 到 cleanup。Telegram polling 或私有 webhook receiver 只负责规范化并持久化
update，单 executor 消费该队列，outbox 另为独立任务；归档 IO 不会阻塞 update 接收。

媒体库 tag 路由也遵守相同所有权：维护阶段从 daemon 快照读取 `tags`，detach 前安全复核通过
`control` 读取 daemon 当前/下一代已发布快照。`archive` 与 `library` 模块只解释传入值，绝不另开
qB 列表读取流。直接 client 回退仅用于没有 daemon 模型的单进程 `run --once` 恢复路径和隔离测试。

## 模块边界

| 模块 | 职责 |
| --- | --- |
| `config` | 严格的带版本 schema、凭据文件、Docker 路径映射和安全门禁 |
| `library` | 已校验 catalog、加锁原子更新和本地/rclone 后端定义 |
| `qb` | 唯一、有界且限流的 qB 请求 broker，以及 Web API 4.x/5.x 兼容 |
| `snapshot` | 以全有或全无方式应用并以不可变形式发布 qB 增量同步差异 |
| `automation` | 失败关闭的新任务标签与按完整哈希复核的强制启动归一化 |
| `runtime_settings` | 类型化热更新白名单、加锁原子覆盖与脱敏查询 |
| `hooks` | 原子 inbox 监听、校验、SQLite 导入、重试和隔离 |
| `state` | SQLite 迁移、实例锁、归档 telemetry、Telegram update 队列、重试、outbox、操作、指定和 job |
| `archive` | 资格、源/workspace 身份冻结、脱离、workspace 变换、发布和清理 |
| `archive_backend` | 本地不覆盖发布、rclone incomplete 目录发布、claim/完成/原生发布标记、校验和有界子进程 |
| `notify` / `telegram_actions` | 本地化转义 HTML、传输、授权、确认和破坏性操作实时复核 |
| `telegram_management` / `torrent_control` | 单 Admin 群组审批、现代控制卡片、必需标签任务命令和最终实时复核 |
| `codec` / `faststart` | 有界媒体探测和可选的无转码重封装 |
| `dup` / `search` / `code` | 逐媒体库索引、编号规范化、重复检测和 CLI 搜索 |
| `dead` / `skip_small` | 连续死种信号判断和下载期间的 qB 优先级过滤 |

二进制 crate 负责 CLI 与守护进程编排。各模块将策略、外部适配器和持久化状态分离，使每个
边界都能独立编写文档和测试。

## 媒体库路由

![媒体库路由与不可变脱离边界](diagrams/library-routing.zh-CN.svg)

[可编辑 Draw.io 源文件](diagrams/library-routing.drawio)

v2 主配置指向独立维护的 catalog-v2 `libraries.yaml`。CLI 写入方获取 catalog 排它锁，校验完整替换内容，
再以 `write + fsync + rename` 发布；手工替换无效时，运行时重载会继续使用上次有效快照。
每个条目有稳定 ID，以及 `local` 或 `rclone_mount` 后端。

detach 前，路由首先使用精确的 `qbm-<媒体库ID>` 标签，其次使用当前 epoch 的单任务指定，
否则使用 `active_library`（默认归档库）：

- `qb lib use <id>` 修改默认归档库，并保留当前单任务指定。
- `qb lib use <id> --all` 修改默认、递增 `assignment_epoch`，使旧指定失效。
- `qb lib assign <id> <torrent...>` 在当前 epoch 写入单任务覆盖。

这些命令不会移动 qB 实时数据，也不会迁移已经归档的媒体。已持久化的 `planned` job 仍可
重新选择路由，但不会整体重建：tag 覆盖、单任务指定、默认归档库、路由来源或 catalog digest 变化时，
只更新媒体库、路由/catalog 字段、后端快照、暂存和目标。job ID、源、最初 qB 文件清单和已
捕获的 `codec_ok` 不会刷新；实时 content path 变化会阻止 detach。因此原子的
`planned → detaching` 认领是**目标路由**冻结点。在 catalog 锁内，SQLite immediate 事务会
确认路由与 job 仍一致，再写入 `detaching`；从这个 CAS 起所有目标字段不可变，其它 job 字段
则从创建时就已经固定。

可用性行为取决于这个边界：

- 脱离前，禁用、只读、不健康、不可写或无效的 rclone 目标都会被安全拒绝。torrent 继续留在
  qB 中，并且不会自动选择其它媒体库。
- 从 `detaching` 开始，任务不会再跟随后续路由变化，也不会回退。它只重试已捕获的后端，
  并保留仍能证明属于该任务的源、暂存、目标和标记证据。

## 持久化归档事务

![持久化归档事务与安全门禁](diagrams/archive-transaction.zh-CN.svg)

[可编辑 Draw.io 源文件](diagrams/archive-transaction.drawio)

torrent 只有在下载完整、具备所有必需标签、规范化映射后的内容路径严格位于
`download_dir` 内、qB 报告 `stoppedUP`（qB 5.x）或 `pausedUP`（qB 4.x），且文件清单中
至少有一个优先级不为 `0`、大小不低于小文件阈值的文件时，才有归档资格。`uploading`、
`stalledUP`、`forcedUP`、`queuedUP` 和 `checkingUP` 都属于做种状态，不是归档完成。

持久化状态路径为：

```text
planned → detaching → detached → optimized → committed → cleaning → completed
```

事务按以下步骤执行：

1. 解析选定媒体库，检查启用状态/健康和目标冲突，捕获准确 qB 文件清单，要求至少存在一个
   会保留且优先级不为 `0` 的文件，再持久化 `planned`。冲突策略可以失败或选择后缀，但绝不
   合并目录树。下载根单文件、嵌套文件和目录任务统一使用纯番号/源名称回退包装目录，不追加
   hash，并保留媒体 basename；媒体库已有内容不会被重命名。
2. 预检前校验并冻结实时源身份、外部 workspace/root 身份、管理标签、停止做种状态和
   源路径。预检可创建并移除精确 workspace probe，但不创建 job payload，也不探测媒体库根。再在最后安全点
   复核当前新鲜 broker 快照。原子认领 `planned → detaching`，以 `deleteFiles=false` 调用 qB；
   只有下一次自然增量 generation 证明哈希消失后才记录 `detached`。
3. 按任务持久化的 `hardlink_cow_v1` 或 `copy_v1` 协议把未变更的冻结源物化到
   `<workspace_root>/<job-id>/payload`，验证完整布局。只从该 workspace
   删除清单中低于 `rules.min_file_size_mb` 的文件，移除空目录，再只在其中执行条件式
   Faststart，验证并记录 `optimized`。
4. 持久化优化后布局，发布前要求 qB 中不存在准确哈希，再执行固定的本地或 rclone
   后端。在此步之前媒体库从未被写入。
5. 目标得到持久化证明后记录 `committed`，再次校验目标、重复准确 qB 不存在检查，认领
   `cleaning`，只删除授权的源条目，最后记录 `completed`。

归档时的小文件删除独立于 `skip_small_files.enabled`。该开关只控制下载期间把 qB 文件优先级
设为零。detach 前，如果清单中没有任何大小不低于 `rules.min_file_size_mb` 且优先级不为 `0`
的文件，系统会拒绝归档并把 torrent 留在 qB；如需归档清理保留所有文件，应把阈值设为 `0`。
删除和 Faststart 变换只在外部 workspace 中运行，不会在下载或媒体库树中运行。Faststart 仅在
`enabled`、`on_archive` 和持久化 `codec_ok` 门禁均为真，且配置扩展名需要 moov 位置、轨道
映射或时间戳处理时运行（`only_if_needed: false` 也会强制处理）。启用编码检查时，只有 `ok`
结果会打开该任务门禁；禁用编码检查则会让它为真。Faststart 使用 stream copy，不会转码。默认
`map_primary_av_only: true` 时，任何重封装都只映射第一条视频和可选的第一条音频，因此字幕、
额外音视频轨、封面和附件都可能被丢弃。单文件失败时保留原文件；除非
`fail_archive_on_error` 为真，否则任务继续归档。

### broker 快照检查与恢复

正常首次处理会在 detach 认领前读取最后一次新鲜快照。delete 返回 2xx 并不能证明任务
已消失；必须由下一次自然 broker generation 证明没有匹配哈希，才能进入 `detached` 或创建外部 job workspace。
哈希仍存在、查询错误或超时都会让 job 保持 `detaching`，保留源并且不触碰媒体库根。恢复使用相同的失败关闭
规则：

- 中断于 `detaching` 的任务会读取新鲜快照：哈希仍存在则退回 `planned`，不存在才进入
  `detached`。仅处于 `planned` 且 qB 条目缺失的任务绝不会被推断为已经脱离。
- 被恢复流程选中的持久化 `detached` job 必须先证明准确哈希不存在，才能恢复优化；
  `optimized`、`committed` 和 `cleaning` 边界也必须在提交或源清理前通过新鲜快照证明
  哈希不存在。哈希存在或快照陈旧/错误都会阻止下一阶段。
- 如果同一哈希被重新加入，系统会保留当前仍属于该 job 的载荷与证据。恢复的 `cleaning`
  job 无法证明哈希不存在时，会先退回 `committed` 再重试。

脱离后的失败会保留准确阶段，并在最高 30 分钟的指数延迟后获得下一次重试资格，次数没有
上限；单项后台 worker 会在重试期限后尝试。任务不会重新选路。
运维取消仅限 `planned`、`detached` 和 `optimized`，这些阶段可以安全停止，不会假装部分
提交已经完成。

### 本地后端

任务会绑定规范化媒体库与 workspace 根、其挂载身份、冻结源和优化后的“路径+长度”布局。
Unix 上的源/根身份包含 device、inode、纳秒 mtime/ctime、mode、路径和长度。workspace 必须位于所有下载/媒体库根之外，并与选定
本地媒体库在同一文件系统。

变换前总是先把原源物化到 job 专属 workspace。同设备新任务使用 hardlink；需要 remux 时，
Faststart 通过临时文件和原子替换只让 workspace 文件变成独立 inode。物化、清理、Faststart
和验证完成后，Linux
`renameat2(RENAME_NOREPLACE)` 把 workspace payload 直接移到最终目标。这是唯一一次媒体库根写入；
已有目标绝不覆盖或合并。只有通过 committed/实时 qB 门禁后，才按身份删除仍存在的原源
并清理空 workspace job 目录。

本地标记包含完整的相对路径/长度和目录布局，并把它绑定到捕获的清理身份；它不会计算媒体
字节哈希，因此无法证明同长度内容未损坏。

### rclone 后端

云端数据通过 rclone CLI 直接写入捕获的 remote。配置的挂载点只用于挂载健康检查和媒体
访问；搜索与重复索引同样通过 rclone CLI 读取媒体库当前配置的 `remote_root`。后端先在
同级 `<番号>.incomplete` 目录中写 `.ignore` 与任务 claim，再上传优化后的本地 workspace，
通过 `rclone check --size-only` 与聚合文件数/字节校验后写 completion marker。只有 rclone
结构化日志明确证明原生 `DirMove` 成功且没有逐文件 fallback 时，同一 remote 的目录改名
才会被接受；随后在 final 内写入绑定 job 的 `.qb-manager-publish.json` 证明。再次校验 final
及三个标记后才删除 `.ignore`。新事务不会把部分 payload 复制进最终媒体名称；结果不确定时
会持久进入 `needs_attention`。新事务不会读取或写入远端 workspace；
`remote_workspace_root` 仅作为旧 catalog 与快照的兼容元数据保留。

恢复证据消失时，校验强度会变化：

- 本地源仍存在时，源到 incomplete、源到最终位置的 size-only 检查会比较原始相对路径和长度，并
  独立核对聚合文件数/字节数。
- 本地源一旦缺失，针对原始清单的证明只剩匹配的 job 标记与远端聚合文件数/字节数。剩余
  incomplete 可在重新校验后继续发布，但紧凑标记只保存规划器清单 digest，不包含原始路径
  列表，因此这不属于针对原始清单的逐路径校验。

任何云端证明都不计算媒体内容哈希。同长度内容变化可能通过 size-only 校验；空目录和文件
系统元数据不会保留；单条 rclone 命令超时也不是整个事务的总时限。

## 低 IO 串行边界

![低 IO 串行边界](diagrams/low-io-serialization.zh-CN.svg)

[可编辑 Draw.io 源文件](diagrams/low-io-serialization.drawio)

一秒 broker 流独立刷新权威快照；主维护循环校验候选、捕获 manifest，并提交 planned SQLite job。后台单归档
worker 按 durable job 处理；系统刻意不建立 torrent worker 池。`LIMIT 1` 与
`disk_io_concurrency=1` 保证任一时刻只有一个归档占用 HDD 重型通道。

单个 torrent 内，`remux_concurrency` 控制 Faststart 文件 worker，HDD 默认值为一。单个
rclone 事务内，媒体库的 `transfers`、`checkers` 和 `multi_thread_streams` 控制 rclone，
默认分别为 `1`、`2`、`1`。因此默认策略优先保证机械盘负载可预测，而不是最大吞吐量。

长时间 rclone 或 workspace 复制会延迟后续归档及其它需要共享磁盘 permit 的工作，但 qB
快照刷新、过滤后的 Hook 导入、死种检查、Telegram update 接收/执行和 outbox 仍继续。
停机时先停止 receiver，worker 在 durable phase 边界退出。

其它低 IO 边界包括：不在线回退全量列表的严格 qB 增量同步、SQLite 每批 128 个 code 的定向媒体库
查询、每轮一次状态文件保存、只保留 64 条诊断的后台 codec probe、磁盘/探测信号量、
ffprobe/remux 截止时间、有界 rclone stdout/stderr 捕获，
以及使用 1 MiB 缓冲和 `fsync` 的冻结源到外部 workspace 复制。

对于 2 vCPU、6 GiB 内存、机械盘服务器，建议先保持 `disk_io_concurrency`、
`probe_concurrency` 和 `remux_concurrency` 都为 `1`，有测量数据后再修改。

## Telegram 破坏性操作状态机

```mermaid
stateDiagram-v2
    [*] --> pending_confirmation: 审核删除
    pending_confirmation --> cancelled: 取消
    pending_confirmation --> expired: 五分钟
    pending_confirmation --> executing: 同一授权用户确认
    executing --> completed: 实时校验与 qB 删除成功
    executing --> cancelled: 死种已恢复
    executing --> failed: 标签、路径、审计或 API 失败
    executing --> interrupted: 进程重启
```

`interrupted` 不会自动重放。虽然 qB 删除 API 具有幂等性，但进程无法证明崩溃前哪些副作用
已经生效，因此必须由运维人员重新检查实时状态。

群组提案使用另一条持久状态机：
`pending_admin → approved → executing → completed|failed`，拒绝、过期和 stale 均为终态。
只有 `approved → executing` CAS 返回 true 才开始执行；双击、SQLite 错误和崩溃恢复后的
stale 提案都不会产生重复 qB 写入。目标提案会保存完整哈希、`added_on`、路径和名称，批准
时重新核验请求人角色、必需标签、路径身份和未完成归档所有权。

## 可靠性不变量

- 即使单项功能已启用，observe 模式仍保持最高约束；active 模式不能加载空的必需标签列表。
- 未知配置字段会报错，凭据文件/环境变量解析集中处理，每个状态数据库只能由一个实例持锁。
- Hook 文件只有在导入 SQLite 后才删除；Telegram 成功返回后才标记通知已送达。
- 死种信号必须持续完整阈值；进度、剩余量或状态恢复会开启新的异常周期。
- Telegram 动态值进入 HTML 前必须转义；破坏性 callback 要求配置用户，并实时复核 qB、
  标签、路径和审计状态。
- 删除媒体库条目只清除 catalog/缓存元数据，绝不会删除本地媒体或远端对象。
- 脱离前，选定媒体库不可用不会导致回退或源变更；脱离后，只重试不可变的选定后端，失败
  不能授权删除源。
- 本地与远端提交都要求匹配的任务所有权证据；有歧义或归属不同的部分目标会被安全拒绝，
  绝不合并。
- 任何破坏性 callback 都不会直接调用 `remove_dir_all`。
- 源清理假设最后检查后没有对抗性进程竞速替换路径。正常并发变更会通过类型、长度、路径和
  可用时的 device/inode、纳秒 mtime/ctime 与 mode 检查阻断；复制/发布 mode 会清除特殊位。但最后一次元数据检查到 unlink 的窗口不是抵御恶意 rename
  的安全边界。
