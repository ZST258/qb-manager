# 恢复与持久化任务

简体中文 · [English](recovery.md)

SQLite 默认位于 `/var/lib/qb-manager/state.db`。数据库及其 WAL/SHM 文件应放在持久化
本地存储；备份时先停止服务，并一起复制这些文件。

## 查看状态

```bash
qb status
qb jobs list
qb jobs list --json
qb lib list
qb lib assignments
qb lib check
```

三个 job 计数分别表示未解决的下载完成钩子、未结束归档事务和未送达 Telegram 通知。
任务生命周期统计与此分开，并互斥分为 `downloading`、`seeding`、`archive_ready`；下载
完成但仍在做种不等于可归档。
下文出现的字面量 `completed` 是持久化 job 状态名，不是任务生命周期分类。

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

正常状态为 `planned`、`detaching`、`detached`、`optimized`、`committed`、`cleaning`、
`completed`。重试会保留当前阶段，并另外记录错误与退避时间。媒体库等待通知/健康状态
表示选定目标在任务脱离 qB 前不可用。`needs_attention` 仅用于隔离早期预发布版本中已经
丢失执行阶段的兼容任务，系统绝不会自动恢复它。记录还会包含媒体库 ID/类型、路由来源和 catalog revision；请用
`qb jobs list --json` 查看。

归档事务脱离前，`qb lib use` 或 `qb lib assign` 可以修改下载/做种任务最终使用的目标，
但不会移动当前 qB 数据。一旦脱离，任务的后端快照和目标不可修改；此时应修复已选媒体
库，而不是修改 catalog 试图重定向。系统不会自动回退到其它库。

v2 恢复会在优化和提交前、提交后，以及最终清理授权的前后重新查询 qB。若准确哈希已被
重新加入（常见用途是做种），任务会保留源文件并等待人工复核；在 `cleaning` 中发现重新
加入时，会先退回 `committed` 再重试。请先明确实时 qB 任务的数据所有权，不要通过编辑
SQLite 或删除 marker 绕过此门禁。

人工操作前先停止服务，并记录 `qb jobs list --json` 中的三个路径：

- `source`：原始受管下载路径；
- `staging`：位于目标侧的私有暂存路径；
- `destination`：该事务已经固定的最终目标。

本地媒体库任务的常见安全情况：

- 只有 destination 存在：仅当隐藏 marker 属于该任务且完整路径/长度布局通过校验时，
  重启才会继续；
- 只有 staging 存在：必须有匹配的任务 claim/marker；源仍存在时可以安全清理并重建任务
  自己的不完整暂存；
- 只有 source 存在：重启后会继续传输；
- source 与 destination 都存在：只有 destination marker 匹配且双方完整布局一致时才会
  开始清理；
- staging 与 destination 同时存在、marker/claim 缺失或不匹配、源缺失且暂存不完整，或
  三个路径全部丢失：保留数据库和现有路径，人工调查。

固定的本地快照包含 canonical 媒体库根身份。qb-manager 不会重建丢失的根目录；挂载或根
目录被替换后会拒绝恢复。优化完成后还会持久化源类型，并在 Unix 上记录源根及每个文件、
目录的 device/inode。进入 `cleaning` 后，只允许删除路径、长度和身份仍匹配的条目；被替换、
新增或变更的源条目会被保留并停止恢复。

rclone 任务在 SQLite 中的 `staging` 与 `destination` 是配置挂载命名空间内的记账路径，
并不是权威 rclone 远端暂存名。JSON 中的 `target_snapshot_json` 固定记录
`remote_root`，后端会确定性派生私有远端暂存 key。服务运行时不要删除部分远端暂存树、
认领标记或完成标记。挂载/remote 恢复后正常重启：任务会修复并重新校验暂存树；只有隐藏
认领属于完全相同的任务时才会续传部分最终目标。最终路径没有匹配认领时属于刻意保留的
歧义，必须人工检查；qb-manager 不会接管或清除它。

只有最终认领与完成标记都匹配、远端路径/长度校验成功，并独立确认文件数/总字节后才允许
清理源文件；源仍存在时，rclone 还会将其路径和长度与最终目标核对。载荷 SHA-256 标识
规范化路径/长度布局，另一个清理 SHA-256 绑定捕获的源身份；二者都不是媒体内容哈希，低 IO
默认无法发现长度相同的内容损坏。空目录和文件系统元数据不在云端载荷清单范围内。remote
延迟、离线或与清单不符时，保留本地源文件
正是预期的安全结果。逻辑提交后，best-effort 暂存 purge 失败只会留下隐藏副本并记录其
确定性路径。停止服务、确认最终标记后可人工删除该暂存路径；有效最终归档不依赖这次清理。

若要停止自动恢复，但不改变 qB 或任何路径：

```bash
qb jobs cancel <完整任务哈希>
```

命令会打印所有固定路径，不会删除暂存或源数据。

## 媒体库目录故障

catalog 默认为 `/var/lib/qb-manager/libraries.yaml`，锁文件位于旁边。catalog 与 SQLite
状态都应位于持久化本地存储，并把 `libraries.yaml` 纳入备份。无效手工编辑会整体拒绝，
不会载入半份内容。恢复 catalog 备份前先停止守护进程，运行 `qb lib check`，再对照未结束
任务中记录的媒体库快照。系统会主动拒绝删除/禁用被引用库，并且绝不删除媒体。

## Telegram 任务

通知最多重试 12 次，然后进入 `dead_letter`。确认请求五分钟后过期。启动时发现
`executing` 操作会标记为 `interrupted`，绝不自动重放；请检查 qB 实时状态后重新发起
审核。

## 数据库损坏

存在进行中的归档路径时，不要删除损坏数据库。停止服务，复制数据库及 `-wal`、`-shm`
文件，再对副本使用 SQLite 恢复工具。新数据库会丢失事务固定路径、媒体库指定、远端
暂存 key 和校验记录，因此无法安全推断旧归档意图。
