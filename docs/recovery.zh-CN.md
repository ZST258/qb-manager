# 恢复与持久化任务

简体中文 · [English](recovery.md)

SQLite 默认位于 `/var/lib/qb-manager/state.db`。数据库及其 WAL/SHM 文件应放在持久化
本地存储；备份时先停止服务，并一起复制这些文件。

## 查看状态

```bash
qb status
qb jobs list
qb jobs list --json
```

三个任务计数分别表示未解决的完成钩子、未完成归档事务和未送达 Telegram 通知。

## 钩子任务

钩子状态依次为 `pending`、`retry_wait`、`completed`、`dead_letter`。qB 元数据尚未就绪
或 bind mount 暂时不可用时，会使用有界指数退避重试。

```bash
qb jobs retry <钩子或通知-id>
```

重试只会重置未解决钩子或通知的次数。请先修复输出中的最后一个错误。

无效 inbox 文件会移动到 inbox 下的 `quarantine` 目录。请人工检查并清除；校验失败后
它们不会再被解释为任务哈希。

## 归档任务

正常状态为 `planned`、`detached`、`optimized`、`committed`、`completed`。
`needs_attention` 表示恢复发现歧义或失败。

人工操作前先停止服务，并记录 `qb jobs list` 显示的三个路径：

- `source`：原始受管下载路径；
- `staging`：位于目标侧的私有暂存路径；
- `destination`：该事务已经固定的最终目标。

常见安全情况：

- 只有 destination 存在：重启后会标记完成；
- 只有 staging 存在：重启后会提交暂存；
- 只有 source 存在：重启后会继续传输；
- source 与 destination 都存在，且相对文件布局和逐文件长度完全一致：恢复会同步目标并
  移除源；
- source 与 destination 大小不同，或三个路径全部丢失：保留数据库和现有路径，人工调查。

若要停止自动恢复，但不改变 qB 或任何路径：

```bash
qb jobs cancel <完整任务哈希>
```

命令会打印所有固定路径，不会删除暂存或源数据。

## Telegram 任务

通知最多重试 12 次，然后进入 `dead_letter`。确认请求五分钟后过期。启动时发现
`executing` 操作会标记为 `interrupted`，绝不自动重放；请检查 qB 实时状态后重新发起
审核。

## 数据库损坏

存在进行中的归档路径时，不要删除损坏数据库。停止服务，复制数据库及 `-wal`、`-shm`
文件，再对副本使用 SQLite 恢复工具。新数据库没有事务固定路径，无法安全推断旧归档意图。
