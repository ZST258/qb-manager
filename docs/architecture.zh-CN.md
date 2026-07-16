# 架构说明

简体中文 · [English](architecture.md)

## 运行模型

`qb-manager` 使用单进程和一个持久化 SQLite 数据库。网络轮询与 Telegram callback
异步执行；阻塞文件操作和媒体任务会进行限流，并在适当位置移出异步执行器。

```mermaid
flowchart LR
    QB[qBittorrent Web API] --> SNAP[增量快照]
    HOOK[qB Docker 下载完成钩子] --> INBOX[原子 inbox]
    INBOX --> HOOKS[钩子导入]
    HOOKS --> DB[(SQLite WAL)]
    SNAP --> CORE[维护流水线]
    DB --> CORE
    CAT[libraries.yaml] --> ROUTE[媒体库注册表 / 路由]
    ROUTE --> CORE
    CORE --> ARCH[归档事务]
    ARCH --> LOCAL[本地文件系统]
    ARCH --> RCLONE[rclone CLI / remote]
    CORE --> MEDIA[编码 / 重复 / 小文件]
    CORE --> OUTBOX[通知 outbox]
    OUTBOX --> TG[Telegram HTML]
    TG --> ACTIONS[Telegram 操作]
    ACTIONS --> DB
    ACTIONS --> QB
```

qB 快照默认每 15 秒增量刷新，完整维护每五分钟运行一次。下载完成钩子可立即唤醒轻量路径。
Telegram 长轮询使用独立任务和通道，因此慢盘操作不会阻塞 callback 的即时确认。

## 模块边界

| 模块 | 职责 |
| --- | --- |
| `config` | 严格的带版本配置、凭据、路径映射和安全开关 |
| `library` | 严格 catalog、加锁原子更新，以及本地/rclone 后端定义 |
| `qb` | qBittorrent Web API v2，以及 qB 4.x/5.x 兼容 |
| `snapshot` | 原子应用 qB 增量同步差异 |
| `hooks` | 原子 inbox 监听、校验、导入和隔离 |
| `state` | SQLite 迁移、实例锁、重试、outbox、观察、确认和归档任务 |
| `archive` | 路由快照、清单捕获、脱离 qB、后端传输、提交和恢复 |
| `notify` | 本地化、已转义的 HTML 卡片和 Telegram 传输 |
| `telegram_actions` | 授权、二次确认状态机和删除前实时复核 |
| `codec` / `faststart` | 有界媒体探测和可选无转码封装优化 |
| `dup` / `search` / `code` | 逐媒体库缓存索引、编号规范化、重复检测和 CLI 搜索 |
| `dead` | 连续异常信号判断和审计记录 |
| `skip_small` | 对受管任务执行 qB 文件优先级过滤 |

二进制 crate 负责 CLI 和维护流水线编排，可复用行为位于库模块中。Rust 库只是实现边界，
当前不承诺稳定公共 API。

## 媒体库路由

v2 主配置指向独立维护的 `libraries.yaml`。CLI 写入会获取排它锁，并用
`write + fsync + rename` 替换通过校验的 catalog，读取方不会看到半份更新。每个目录项有
稳定 ID，以及 `local` 或 `rclone_mount` 后端。手工替换无效时，运行时重载会继续使用上次
通过校验的快照。

路由首先检查当前单任务指定，否则使用 `active_library`。`qb lib use` 会修改全部未单独
指定的下载/做种任务最终归档位置，但不移动其实时 qB 数据。普通切换保留指定；
`use --all` 递增 assignment epoch，让旧指定原子失效。脱离 qB 一旦开始，任务会固定保存
媒体库 ID、catalog revision/digest、后端、路由来源和目标；后续目录修改不能重定向正在
进行的事务。

健康检查关闭失败。选定库离线、只读、禁用，或 rclone 挂载不再是真实挂载时，任务会
留在 qB 并等待归档，不会自动回退到其它媒体库。

## 归档事务

只有下载完成且 qB 已停止做种的任务才能归档。下载完成不等于 `archive_ready`：仍在上传
的任务属于 `seeding`。实时任务必须具有所有管理标签，规范化后的内容路径必须严格位于
`download_dir` 内部。

1. 解析并检查媒体库健康状态，再从 qB 获取准确文件清单。
2. 选择全新目标；冲突时失败或添加后缀，绝不合并。
3. 持久化固定路由/后端快照、源、目标、暂存、清单和 `planned` 状态。
4. preflight 前重新读取并校验准确实时哈希、标签、可归档状态和源路径；真正脱离前立即
   再做一次相同的实时校验。然后以 CAS 将 `planned` 改为 `detaching`，用
   `deleteFiles=false` 从 qB 脱离并写入 `detached`。
5. 只有当前长度仍与 qB 清单一致时才删除配置的小文件；可选执行 faststart；写入
   `optimized`。传输前持久化优化后源的类型、canonical 根、路径/长度布局，以及 Unix
   上根、文件、目录各自的 device+inode。
6. 本地后端先确认现存 canonical 媒体库根仍与固定快照中的 device/inode 一致；绑定任务的
   隐藏 claim 会记录完整“相对路径+长度”布局（包括目录）。同文件系统使用重命名；跨文件
   系统先检查空间，再复制、校验并同步到目标侧暂存。
7. rclone 后端以保守并发上传到任务唯一的远端暂存并校验文件树/长度；随后用绑定任务的
   隐藏标记认领最终目录，以 remote-to-remote 复制载荷（不复制任何标记），校验已认领的
   最终载荷，最后才写入最终完成标记。复制中断后，只有最终认领属于同一个固定任务时才
   会续传；无认领或认领不匹配的部分目标会关闭失败。
8. 选定后端证明最终 marker/布局后，以 CAS 将 `optimized` 改为 `committed`；再次确认源
   完整后 CAS 到 `cleaning`，只删除清单拥有的条目，最后 CAS 到 `completed`。

启动恢复会检查持久化的本地/远端快照并拒绝歧义状态。本地暂存只有随机 claim 属于同一
任务时才能安全重建；源缺失时绝不提交未完整验证的暂存。`cleaning` 恢复只会继续删除持久
化清单内路径、长度和固定身份仍匹配的条目；源条目被替换，或出现新增文件/目录时都会停止。
中断的 rclone 上传复用持久化暂存 key。无法证明后端完成时保留源，绝不猜测合并。

脱离后，v2 的优化、提交和清理边界都要求准确哈希仍不存在于 qB。若同一哈希被重新加入
做种，恢复会保留源文件并等待；已经进入 `cleaning` 的任务会在重试前退回 `committed`。
这样旧归档日志就不能修改已由新 qB 会话接管的数据。

低 IO 云端证明核对相对路径和长度（`rclone check --size-only`），并独立核对文件数与总
字节。标记中的载荷清单 SHA-256 是规范化“路径+长度”布局哈希，另一个清理 SHA-256 会绑定
捕获的源身份；二者都不是媒体内容哈希，因此 size-only 校验无法发现长度相同的内容损坏。
空目录和文件系统元数据不在云端载荷清单中，云归档后端不会保留它们。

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

`interrupted` 不会自动重放。虽然 qB 删除 API 具有一定幂等性，但进程无法证明崩溃前
哪些副作用已经生效，因此必须由运维人员重新检查实时状态。

## 低 IO 性能策略

- HDD 重任务默认并发为 1。
- qB 增量同步避免每次获取完整列表；增量失败时才回退完整刷新。
- 五分钟完整维护与 15 秒轻量同步分离。
- 每个媒体库有独立缓存索引和刷新周期（本地默认 30 分钟，rclone 默认 60 分钟）；离线
  库保留最后完整快照并标记为 `stale`。
- codec 候选只包含管理标签；在 32 项批次限制前先跳过缓存，并同时受磁盘和探测信号量
  限制。
- `ffprobe` 默认硬超时 120 秒；copy-remux 针对 HDD 的默认上限为六小时。
- 同文件系统归档使用重命名；跨文件系统使用 1 MiB 缓冲、目标侧暂存、长度检查和
  `fsync`。

当前守护进程只有一个归档 worker，主轮询循环会等待它返回。因此较长的 rclone 或跨盘
事务会推迟该守护进程后续的 qB 快照刷新、钩子处理和维护；Telegram 轮询和 outbox 发送
仍独立运行。每条 rclone 子命令的超时为 24 小时，但一个事务可能包含多条命令和多次
重试，所以 24 小时不是整个任务的总上限。归档阶段会持久化并可在崩溃后恢复；这是已知
可用性限制，不代表事务状态会丢失。

对于 2 vCPU、6 GiB 内存、机械盘服务器，建议先保持 `disk_io_concurrency`、
`probe_concurrency`、`remux_concurrency` 均为 `1`，有测量数据后再调整。

## 可靠性不变量

- 即使单项功能已启用，observe 模式仍禁止修改。
- active 模式不能使用空管理标签列表。
- 未知配置字段会直接报错。
- 每个状态数据库只能由一个运行实例持锁。
- hook 文件只有在导入 SQLite 后才删除。
- Telegram 成功返回后才标记通知已送达。
- 死种信号必须持续整个阈值；进度、剩余量或状态恢复会开启新一轮计时。
- Telegram 动态值进入 HTML 前必须转义。
- Telegram 传输为本地化媒体库/归档卡片明确选择 HTML parse mode。
- 删除媒体库只清除 catalog/缓存元数据，绝不删除媒体路径或远端对象。
- 选定媒体库不可用时绝不隐式回退或删除源文件。
- 任何破坏性 callback 都不会直接调用 `remove_dir_all`。
- 归档清理假设 qB 脱离后没有对抗性进程竞速替换源路径。正常并发变更会通过类型、长度和
  device/inode 检查阻断，但最后一次元数据检查到 unlink 的系统调用窗口不是抵御恶意 rename
  的安全边界。
