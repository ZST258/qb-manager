# 架构说明

简体中文 · [English](architecture.md)

## 运行模型

`qb-manager` 使用单进程和一个持久化 SQLite 数据库。网络轮询与 Telegram callback
异步执行；阻塞文件操作和媒体任务会进行限流，并在适当位置移出异步执行器。

```mermaid
flowchart LR
    QB[qBittorrent Web API] --> SNAP[增量快照]
    HOOK[qB Docker 完成钩子] --> INBOX[原子 inbox]
    INBOX --> HOOKS[钩子导入]
    HOOKS --> DB[(SQLite WAL)]
    SNAP --> CORE[维护流水线]
    DB --> CORE
    CORE --> ARCH[归档事务]
    CORE --> MEDIA[编码 / 重复 / 小文件]
    CORE --> OUTBOX[通知 outbox]
    OUTBOX --> TG[Telegram HTML]
    TG --> ACTIONS[Telegram 操作]
    ACTIONS --> DB
    ACTIONS --> QB
```

qB 快照默认每 15 秒增量刷新，完整维护每五分钟运行一次。完成钩子可立即唤醒轻量路径。
Telegram 长轮询使用独立任务和通道，因此慢盘操作不会阻塞 callback 的即时确认。

## 模块边界

| 模块 | 职责 |
| --- | --- |
| `config` | 严格的带版本配置、凭据、路径映射和安全开关 |
| `qb` | qBittorrent Web API v2，以及 qB 4.x/5.x 兼容 |
| `snapshot` | 原子应用 qB 增量同步差异 |
| `hooks` | 原子 inbox 监听、校验、导入和隔离 |
| `state` | SQLite 迁移、实例锁、重试、outbox、观察、确认和归档任务 |
| `archive` | 清单捕获、脱离 qB、清理、传输、提交和恢复 |
| `notify` | 本地化、已转义的 HTML 卡片和 Telegram 传输 |
| `telegram_actions` | 授权、二次确认状态机和删除前实时复核 |
| `codec` / `faststart` | 有界媒体探测和可选无转码封装优化 |
| `dup` / `search` / `code` | 缓存索引、编号规范化、重复检测和 CLI 搜索 |
| `dead` | 连续异常信号判断和审计记录 |
| `skip_small` | 对受管任务执行 qB 文件优先级过滤 |

二进制 crate 负责 CLI 和维护流水线编排，可复用行为位于库模块中。Rust 库只是实现边界，
当前不承诺稳定公共 API。

## 归档事务

只有下载完成且 qB 已停止做种的任务才能归档。实时任务必须具有所有管理标签，规范化
后的内容路径必须严格位于 `download_dir` 内部。

1. 从 qB 获取准确文件清单。
2. 选择全新目标；冲突时失败或添加后缀，绝不合并。
3. 把源、目标、暂存路径、清单和 `planned` 状态持久化。
4. 用 `deleteFiles=false` 从 qB 脱离，写入 `detached`。
5. 只根据清单删除配置的小文件；可选执行 faststart；写入 `optimized`。
6. 同文件系统把源重命名为暂存；跨文件系统先检查空间，再复制并同步到目标侧暂存。
7. 把暂存原子重命名为目标、同步父目录，只在提交成功后清除剩余源，最后写入
   `completed`。

启动恢复会检查固定路径；如果源与目标同时存在但大小不同，会拒绝处理，绝不猜测合并。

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
哪些副作用已完成，因此必须由运维人员重新检查实时状态。

## 低 IO 性能策略

- HDD 重任务默认并发为 1。
- qB 增量同步避免每次获取完整列表；增量失败时才回退完整刷新。
- 五分钟完整维护与 15 秒轻量同步分离。
- 媒体库顶层索引缓存 30 分钟，归档成功后立即标脏。
- codec 候选只包含管理标签；在 32 项批次限制前先跳过缓存，并同时受磁盘和探测信号量
  限制。
- `ffprobe` 默认硬超时 120 秒；copy-remux 针对 HDD 的默认上限为六小时。
- 同文件系统归档使用重命名；跨文件系统使用 1 MiB 缓冲、目标侧暂存、长度检查和
  `fsync`。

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
- 任何破坏性 callback 都不会直接调用 `remove_dir_all`。
