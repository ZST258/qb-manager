# 恢复与持久化任务

简体中文 · [English](recovery.md)

SQLite 默认位于 `/var/lib/qb-manager/state.db`。数据库及其 WAL/SHM 文件应放在持久化
本地存储；备份时先停止服务，并一起复制这些文件。

[![归档恢复决策流程](diagrams/recovery-decision.zh-CN.svg)](diagrams/recovery-decision.drawio)

[可编辑的 Draw.io 源文件](diagrams/recovery-decision.drawio)同时包含英文和简体中文页面。
请把决策流程与数据库中持久化的 job 状态一起使用；目录看起来完整并不能单独构成恢复证据。

## 查看状态

以下在线检查不需要守护进程的实例排它锁：

```bash
qb status                  # 终端中实时刷新；q/Ctrl+C 退出
qb status --once           # 单次人类可读快照
qb status --json           # 单次机器快照
qb lib list
qb lib assignments
qb lib check
```

dashboard 还会整合归档阶段、当前操作/文件/进度、最近事件、候选等待原因、重试/错误、
媒体库健康和 Telegram 传输/update 队列。刷新失败会保留上一快照并标记 stale。
`qb status` 三个旧 job 计数仍分别表示未解决的下载完成钩子、未结束归档事务和未送达
Telegram 通知。任务生命周期统计与此分开，并互斥分为 `downloading`、`seeding`、
`archive_ready`。其中 `archive_ready` 只根据全部 qB torrent 的下载完整和上传停止状态计算，
不检查必需标签、归档门禁、路径安全或媒体库健康，也不等于实际会归档的数量。下载完成但仍
在做种不属于 archive-ready。下文出现的字面量 `completed` 是持久化 job 状态名，不是任务
生命周期分类。

每个 `qb jobs` 子命令都会获取与守护进程相同的实例排它锁。列出、重试或取消 job 前必须
停止服务，并在检查路径期间保持停止：

```bash
sudo systemctl stop qb-manager
qb jobs list
qb jobs list --json
```

## 下载完成钩子任务

钩子状态依次为 `pending`、`retry_wait`、`completed`、`dead_letter`。qB 元数据尚未就绪
或 bind mount 暂时不可用时，会使用有界指数退避重试。

```bash
qb jobs retry <钩子或通知-id>
```

重试只会重置未解决钩子或通知的次数。请先修复输出中的最后一个错误。

无效 inbox 文件会移动到 inbox 下的 `quarantine` 目录。请人工检查并清除；校验失败后
它们不会再被解释为任务哈希。

钩子隔离区和 `dead_letter` 都是运维队列，不是自动垃圾回收。请监控二者：检查后删除
隔离文件，只在修复记录原因后用 `qb jobs retry` 重试死信。当前钩子事件上限为 16 KiB；
每轮最多查看 1,024 个目录项并处理 256 个 job。0.1 之前的平面队列导入上限为
1 MiB/4,096 个哈希，单个旧版事件文件上限为 16 KiB。

## 归档任务

持久化状态机为：

```text
planned -> detaching -> detached -> optimized -> committed -> cleaning -> completed
```

- `planned`：qB 仍拥有任务。job ID、源、最初 qB 文件清单和已捕获的 `codec_ok` 已固定；
  tag 覆盖、默认归档库或单任务指定变化时，只能重新规划媒体库、路由/catalog 字段、后端快照、暂存和
  目标。
- `detaching`：这些目标路由字段已被原子认领并冻结；随后才请求 qB 使用
  `deleteFiles=false` 移除任务。
- `detached`：已确认 qB 移除任务，但冻结源可能尚未复制并验证到外部 job workspace。
- `optimized`：workspace payload 已复制、验证、小文件过滤并按条件 Faststart；原下载树仍保留。
- `committed`：最终目标已经验证，但尚未授权删除源文件。
- `cleaning`：目标校验和 qB 实时门禁通过后，只允许删除已捕获的源条目。
- `completed`：提交和授权清理均已持久化完成。`cancelled` 是独立的终态，由运维人员触发。

中断的 `detaching` job 会通过准确哈希查询 qB：哈希仍存在则退回 `planned`，且只有路由字段
可以重新规划；哈希不存在则带着冻结目标进入 `detached`。qB 查询失败时会留在
`detaching` 等待重试，绝不猜测结果。`qb lib use` 和 `qb lib assign` 都不会移动当前 qB 数据。
只要 `detaching` 已成功认领路由，修改 catalog 就无法重定向该事务，也不会自动回退到其它
媒体库；此时应修复记录中的目标。job 会记录媒体库 ID/类型、路由来源、catalog revision、
不可变后端快照和三个路径，可在离线状态用 `qb jobs list --json` 查看。

归档失败会保留当前安全阶段，并持久化 `last_error`、`attempts` 和 `next_attempt`。30、60、
120、240、480、960、1,800 秒延迟设置的是**最早**重试资格，之后以 1,800 秒资格间隔无限
继续。真正恢复只在启动或维护轮次执行，因此默认 300 秒轮询和退避还会继续推迟；单 worker
每次只推进一个 ready phase。归档任务不会进入 `dead_letter`。`needs_attention` 用于隔离
无法安全恢复的兼容记录，包括尚未提交的旧 `copy_marker_v1` rclone 发布；系统绝不会自动
恢复它。detach 前出现媒体库等待健康事件时，torrent 会留在 qB，并在后续维护轮次再次检查。

2.x 绝不会自动执行 `runtime.job_dir` 下的旧 JSON archive journal，无论 qB 是否存在或
安全模式为何。它们只计入 `legacy_needs_attention`，并让 `status --json` 的 `quiescent`
保持 false，直到运维人员检查。SQLite schema v4 是唯一自动归档事务来源。

只要存在仍处于优化前的 `planned`、`detaching` 或 `detached` job，就不要修改归档小文件或
Faststart 策略。之后恢复它的进程会读取当前 `rules.min_file_size_mb` 和 `faststart.*`，但
最初 qB 清单与创建时的 `codec_ok` 已持久化，路由重规划也不会刷新。归档清理不受
`skip_small_files.enabled` 控制。layout-v2 的删除/remux 只在外部 workspace 副本中进行。规划后
提高阈值可能绕过初次非空载荷预检，产生空 workspace payload 并卡住 job。先让这些 job 全部进入
`optimized`，或者在可取消阶段终态取消并
永久人工接管，再修改设置。

首次处理会在认领 `detaching` 前读取最后一次新鲜 broker 快照；qB 对 delete 返回 2xx 后，
还必须由下一次自然增量 generation 证明哈希消失，才能进入 `detached`。哈希仍存在、快照
陈旧/错误或超时都会让 job 保持 `detaching` 并保留全部源文件。`detached` 及之后阶段也必须
在下一次受保护的修改、提交或清理前通过新鲜快照证明准确哈希不存在。哈希被重新加入，或
broker 快照无法证明不存在时，都会
阻止推进，并在当前持久化阶段保留 job 自有载荷/证据；受阻的 `cleaning` job 会先退回
`committed`。请先恢复 qB 可用性或明确实时任务的数据所有权，不要通过编辑 SQLite 或删除
marker 绕过门禁。仅处于 `planned` 且 qB 条目缺失的 job 绝不会被推断为已经 detach。

`archive.enabled: false` 只阻止新 job 和正常 `planned` 扫描，不会停止目标路由认领后的恢复。
只要安全模式仍为 active，`detaching` 到 `cleaning` 都会使用冻结快照自动继续；修改媒体库
`archive_enabled` 也只有相同的新任务/脱离前边界。如需确保进行中事务不再推进，应停止服务。

保持服务停止，并记录 `qb jobs list --json` 中的三个路径、`layout_version` 与不可变目标快照：

- `source`：原始受管下载路径；
- `staging`：layout v2 中为所有媒体/下载根之外的 `<workspace_root>/<job-id>/payload`；
- `destination`：该事务已经固定的最终目标。

layout-v2 本地 job 目录为 `<workspace_root>/<job-id>`，payload 是其 `payload` 子项，同级 claim
为 `.qb-manager-claim.json`。payload/最终目录内包含 `.qb-manager-archive.json`。claim/marker
绑定 job ID、torrent 哈希、媒体库/revision、相对目标、精确路径/长度/目录布局和清理身份；
它们是所有权/布局证据，不是媒体内容校验和。本地发布是原子不覆盖 rename，所以 workspace payload
与最终目标同时存在属于歧义，会停止恢复。layout-v1 媒体库暂存只用于迁移前 job 恢复。

持久化阶段才是权威依据，不能只凭路径布局跳过阶段。应按顺序应用以下本地媒体库规则：

- Layout-v2 `detached` 必须仍有冻结源。重启只能丢弃可证明属于该 job 的不完整
  workspace payload，然后重新复制/验证未变源，并在副本中清理/Faststart。destination 不能替代缺失源。
- Layout-v2 `optimized` 要求完整匹配的 workspace payload，或已验证最终 destination。它使用
  原子不覆盖 rename 发布，此阶段不会从原源重建或修改原源。
- `committed` 与 `cleaning` 必须有验证通过的最终 destination；只有 source 或只有 staging
  都不能恢复这些阶段。source 仍存在时，只有其持久化身份与布局通过门禁才允许受控清理；
  source 已缺失时，也必须先由最终 destination 证明归档已经完成。
- `completed` 会重新校验最终 marker/布局；只要仍有 job workspace 就拒绝继续。
- 任意阶段中，只要 workspace 与 destination 同时存在、claim/marker 缺失或不匹配、source
  缺失且 staging 不完整，或阶段要求的证据全部缺失，都会保留数据库和所有路径并等待人工
  调查。

固定的本地快照同时包含 canonical 媒体库根和 workspace 根身份。qb-manager 不会重建丢失的根；
任一挂载/根变化都会拒绝恢复，本地 workspace 必须仍与媒体库在同一文件系统。Unix 上冻结的源/根条目
绑定 device、inode、纳秒 mtime/ctime、mode、路径和长度；复制完成后会再次校验，发布的 mode 会清除
特殊位。`cleaning` 只能删除全身份仍匹配的条目；被替换、新增或变更条目会停止恢复。

新任务还会冻结 `sampled_sha256_100x1m_v1` 内容身份。文件不超过 100 MiB 时完整读取；更大的
文件平均划分为 100 个区间，并在每个区间中心读取 1 MiB，因此每个文件在每个检查点最多读取
100 MiB。只有创建任务、workspace 复制完成且优化开始前、删除源文件前会读取内容；其他状态边界
只复核冻结的路径、布局、大小、device/inode、时间戳和 mode。摘要方案字段缺失的旧快照会被识别为
已退役的 `full_sha256_v1` 身份，但不再执行完整文件哈希。非终态旧任务会安全失败，只有符合下述条件、
在 detach 前取消的任务才能离线重建。

对于新的 layout-v2 rclone 任务，SQLite 中的 `staging` 始终是外部**本地** workspace
payload；`destination` 是 FUSE 挂载命名空间内的最终记账路径。目标快照会冻结
`publish_protocol: incomplete_rename_v2` 与 `remote_root`。旧 catalog 或快照中可以继续保留
`remote_workspace_root`，但该协议不会读取或写入对应远端路径。

远端叶目录固定按以下顺序发布：

1. 最终 `<番号>` 叶目录必须不存在。qb-manager 创建同级 `<番号>.incomplete`，写入绑定 job
   的 `.qb-manager-claim.json`，并在上传任何媒体前放置 `.ignore`。
2. rclone 把已经在本地优化完成的 payload 上传到自有 incomplete 目录。qb-manager 进行
   size-only 路径校验，核对聚合文件数/字节；全部通过后才写入匹配的
   `.qb-manager-complete.json`。
3. 再次核验 claim、completion marker、`.ignore`、最终目标不存在、名称唯一和后端目录移动
   能力后，rclone 通过 JSON 日志尝试一次同 remote 目录改名。只有进程成功退出、日志明确
   报告原生服务端目录移动成功、没有逐文件 fallback，且远端只留下 final 时才接受；随后写入
   并回读 `.qb-manager-publish.json`，持久证明该 job 观察到了原生发布。任何复制或合并
   fallback 都不会被接受。
4. 改名后的 final 树仍带 `.ignore`。qb-manager 再次校验 claim、completion、发布证明、
   聚合值以及仍可用的本地 payload，随后删除 `.ignore`。只有该 activation 才允许归档状态
   进入 committed 并清理原源；三个 qb-manager 标记都会留在 final 中作为持久恢复证据。

媒体库索引、搜索、重复检测和 Telegram 媒体列表都会忽略大小写不敏感、位于名称末尾的
`.incomplete`。该可见性过滤与 `.ignore` 都只是隔离层，不代表可以接受有歧义的事务。服务
运行时不要人工删除本地 workspace、incomplete/final 目录、`.ignore`、claim、completion
marker 或发布证明。

保持服务停止，对照持久化 job 与 remote 状态，按以下矩阵恢复：

- **只有 incomplete：**claim 必须精确匹配该 job。本地 workspace 仍在时，重启可幂等续传
  并重新校验；workspace 已不存在时，必须有匹配 completion marker 和聚合值，才可继续发布。
  claim 缺失，或 incomplete 尚未封存而本地 workspace 已缺失时停止恢复。
- **只有 final（当前协议）：**必须有匹配的 claim/completion/publish-proof marker 与聚合值；
  仍在的本地 workspace 会与 final 对照。经证明的原生改名后 `.ignore` 仍存在时，重启会
  重复最终校验和 activation；它已不存在时则幂等视为 activation 完成。发布证明缺失既可能
  表示进程在改名后崩溃，也可能表示 rclone 使用了逐文件 fallback，因此任务会进入
  `needs_attention`，自动重试绝不会激活它。
- **final 与 incomplete 同时存在、remote 出现同名重复目录或所有权冲突：**停止恢复，不合并、
  不覆盖，也不删除任何一棵树。没有精确匹配标记的 final 绝不会被接管。
- **持久化阶段要求远端路径，但两者都不存在：**停止恢复，并保留数据库和全部本地证据等待
  人工检查。

验证强度仍取决于可用证据。本地优化 workspace 仍存在时，会把其相对路径/大小依次与
incomplete、final 比较，并独立核对文件数/总字节。它一旦缺失，紧凑的 claim/completion
marker 与聚合值仍可绑定已封存的 incomplete；final 还必须有原生发布证明，但仍无法从这些
marker 还原原始路径列表。
载荷 SHA-256 是规划器记录的规范化路径/长度 digest，不会根据远端媒体重新计算；另一个清理
SHA-256 绑定捕获的原源身份，二者都不哈希媒体字节。低 IO 默认无法发现同长度内容损坏；
空目录和文件系统元数据也不在云端载荷清单范围内。remote 延迟、离线、不一致或不支持服务端
目录改名时，必须保留全部证据并 fail closed。

快照没有 `publish_protocol` 时会按旧 `copy_marker_v1` 解释。仍附着在 qB 的 `planned` job
可以安全重规划为 `incomplete_rename_v2`；已跨过 detach 且尚未提交的旧 job 会在任何旧式
copy-into-final 继续前进入 `needs_attention`，需人工检查记录的本地 workspace、旧远端
workspace 与 final 路径。已经 committed 的旧 final 仍可重新验证，但残留的旧远端 staging
不会被新发布流程使用；核验其所有权与最终标记前不得删除。旧 `copy_marker_v1` final 早于
`.qb-manager-publish.json`；只有不可变快照明确记录该旧协议的 job 才可使用旧式只读验证规则。
远端 marker schema 首次进入已发布代码时就是版本 `3`；没有 qb-manager release 写过版本 `2`
的远端 marker。未知版本或结构不同的 marker 绝不会被隐式升级或接管。

若要终止自动恢复并永久人工接管，但不改变 qB 或任何路径：

```bash
qb jobs cancel <完整任务哈希>
```

取消只允许用于 `planned`、`detached` 和 `optimized`。这是原子状态变更；如果 worker 已进入
`detaching`、`committed` 或 `cleaning`，取消会安全失败。`detaching` 的结果必须先与 qB
实时状态协调；`committed` 和 `cleaning` 已跨过目标提交边界，必须继续承担校验/清理职责。
其它终态或兼容状态也不能取消。命令会打印所有固定路径，不修改 qB，也不删除任何文件。
取消 `detached` 或 `optimized` 后，任何已经部分清理/重封装的源、本地 workspace 和远端
incomplete 路径都由运维人员接管，qb-manager 不再自动协调它们。`cancelled` 是终态，不是
暂停，正常扫描不会重启该记录。唯一例外是显式离线迁移从未 detach 的旧完整哈希任务：

```bash
qb jobs rebuild-planned \
  --hash <完整任务哈希> \
  --fingerprint sampled_sha256_100x1m_v1 --yes
```

执行前必须停止 daemon，并设置 `archive.enabled=false`。命令要求精确 torrent 仍附着且符合归档
资格，验证冻结元数据未变、workspace/claim/destination 均不存在，然后原子分配新 job ID 和 sampled
基线。它不能恢复已取消的 `detached` 或 `optimized` 工作。

## 媒体库 catalog 故障

catalog 默认为 `/var/lib/qb-manager/libraries.yaml`，锁文件位于旁边。catalog 与 SQLite
状态都应位于持久化本地存储，并把 `libraries.yaml` 纳入备份。无效手工编辑会整体拒绝，
不会载入半份内容。恢复 catalog 备份前先停止守护进程，运行 `qb lib check`，再对照未结束
任务中记录的媒体库快照。系统会主动拒绝删除/禁用被引用库，并且绝不删除媒体。

## Telegram 任务

Polling 和 webhook update 会先进入有界 SQLite `telegram_updates` 队列，重复 `update_id` 会被忽略。
Polling 原子存储 batch 与新 offset；webhook 只在插入后返回 HTTP 200，无法持久化时返回 503。
重启后会重放中断的只读命令，中断的修改则变为 `needs_review`。完成 receipt 保留 7 天，失败/
复核 receipt 保留 30 天。`qb status` 会显示队列和传输健康。

从 webhook 降级到 polling 时，先在 webhook 服务健康期间调用 Telegram `deleteWebhook`，设置
`drop_pending_updates=false`，并确认 `getWebhookInfo.url` 为空；之后才能修改配置并重启
qb-manager。在这个明确 handoff 前启动 polling，会造成 update 所有权不明确。

原子脚本用两道持久、root 所有的 gate 保护跨 major 离线迁移：systemd
`99-qb-manager-deployment-inhibit.conf` 在 allow 文件不存在时阻止任何激活；ingress marker 则把
运行中的候选进程锁定为只读 gated 模式。掉电后不要删除任一文件，也不要尝试启动服务；先检查
inhibitor/allow 的精确内容、current link、ingress marker、catalog version、SQLite
schema/integrity 和最新备份。之后只能执行一个经复核的完整序列：继续候选部署；或先关闭 allow
条件并保持服务停止，按“先数据、后旧 links”恢复，再删除已核验的 ingress marker/inhibitor，
启动 observe 模式旧服务。未知或不匹配的 gate 文件必须保留作为证据，不能绕过。

通知最多重试 12 次，然后进入 `dead_letter`。群组提案一小时后过期，删除数据的最终确认
为 60 秒；每个群组和请求人最多各有 10 个待处理提案。只有 `approved -> executing` SQLite
CAS 返回 true 后才会执行。启动时发现执行中提案会标记为 `stale`，旧删除 action 标记为
`interrupted`，两者都不自动重放；提案/action 终态历史在 30 天后清理。请检查 qB 实时
状态后重新发起审核。

## 数据库损坏

存在进行中的归档路径时，不要删除损坏数据库。停止服务，复制数据库及 `-wal`、`-shm`
文件，再对副本使用 SQLite 恢复工具。新数据库会丢失事务固定路径、媒体库指定、发布协议、
incomplete/final 所有权证据、旧远端暂存 key 和校验记录，因此无法安全推断旧归档意图。
