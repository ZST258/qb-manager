# qb-manager

简体中文 · [English](README.md)

`qb-manager` 是一个以安全为先、面向大容量低速硬盘的 qBittorrent 归档管理器。它可以
监控 qBittorrent 4.x/5.x、接收 Docker 容器内的完成钩子，并以受限、可恢复的方式执行
归档、媒体检查、重复检测和死种处理。

默认配置只观察、不修改。只有服务处于 `active` 模式，并且实时任务包含
`safety.required_tags` 中的全部标签（默认是 `qb-manager`）时，才允许修改。

## 设计目标

- 保持机械盘和低 IO 存储流畅：增量 API 同步、默认只允许一个 HDD 重任务、缓存媒体库
  索引、限制探测批次和并发。
- 让归档可恢复：SQLite WAL 状态、准确的 qB 文件清单、同文件系统原子重命名、跨文件
  系统暂存复制，以及启动时对账恢复。
- 让删除可审核：转义后的 Telegram HTML 卡片、用户白名单、即时 callback ACK、五分钟
  二次确认，以及执行前重新读取实时任务。
- 可靠适配 Docker 钩子：qB 容器只向共享 inbox 原子写入一个事件文件；管理器先导入
  SQLite，成功后才删除事件文件。

## 安全模型

新安装默认不允许修改 qBittorrent 或文件：

1. `safety.mode` 默认为 `observe`。
2. 归档、死种、编码、重复、小文件过滤和 faststart 默认全部关闭。
3. 启用后，每次修改仍要求实时任务具备所有管理标签。
4. Telegram 不会直接递归删除本地目录。它会重新读取任务、校验标签和规范化路径，再
   调用 qBittorrent 删除 API。
5. 目标目录冲突默认失败，绝不合并目录。
6. 死种删除必须先成功写入审计记录。

完整不变量和故障模型见[架构说明](docs/architecture.zh-CN.md)。

## 快速开始

要求：Linux、支持 Web API v2 的 qBittorrent；媒体功能还需要 `ffprobe`/`ffmpeg`。
发布包支持 Linux x86_64 和 aarch64。

```bash
# 创建权限私有、仅观察的配置；不会覆盖已有文件。
qb-manager init --output ./config.yaml --language zh-cn

# 修改 endpoint、宿主机路径、path_map 和凭据文件路径。
qb-manager --config ./config.yaml doctor

# 纯只读计划：不创建 SQLite、不导入钩子、不发 Telegram，也不产生任何写操作。
qb-manager --config ./config.yaml run --once --dry-run

qb-manager --config ./config.yaml status
qb-manager --config ./config.yaml run
```

安装脚本还会创建简短命令 `qb`：

```bash
qb find SSIS-522
qb check <torrent-hash>
qb optimize /srv/media/incoming --dry-run
qb jobs list
```

在 `doctor` 和纯 dry-run 的范围完全符合预期前，不要把 `safety.mode` 改成 `active`。
只给确实需要交由本服务管理的任务添加管理标签。

## qBittorrent Docker 完成钩子

把 [scripts/on-finished.sh](scripts/on-finished.sh) 挂载进 qBittorrent 容器，并让 qB 与
`qb-manager` 共享配置的 inbox：

```text
qBittorrent → 选项 → 下载 → Torrent 完成时运行外部程序
/scripts/on-finished.sh "%I"
```

脚本只校验哈希并原子写入带版本号的 JSON 事件，不需要容器内安装 `qb-manager`，也不
需要网络。默认容器路径是 `/downloads/.qb-manager/inbox`；请把它映射到管理器侧的
`hooks.finished.inbox_dir`。

systemd 和 Compose 的完整步骤见[部署文档](docs/deployment.zh-CN.md)。

## Telegram HTML 界面

Telegram 回复统一使用 `parse_mode: HTML` 的运维卡片：

- 状态图标和本地化标题；
- 实例名、任务名、哈希、目标路径等结构化字段；
- 用 `<pre>` 展示已经转义的错误或探测详情；
- 简短风险说明和本地化按钮。

任务名、路径、qB 返回值和外部进程错误都会进行 HTML 转义。破坏性按钮只对
`allowed_user_ids` 生效，并先进入独立确认卡。Telegram offset 和确认状态持久化到
SQLite；如果进程在删除中崩溃，该操作会标记为需人工复核，不会盲目重放。

## 主要功能

- qB 停止做种后归档（qB 5.x 为 `stoppedUP`，4.x 为 `pausedUP`）。
- 完成钩子的持久化导入、重试、指数退避、隔离和死信处理。
- 连续死种计时；进度或状态恢复会重置计时。
- 使用缓存顶层媒体库索引，与 qB 任务共同进行重复检测。
- 可选：通过 qB API 在下载前把小文件优先级设为 0。
- 可选：Direct Play 编码检查和无转码 faststart，所有外部进程都有硬超时。
- Telegram 持久化 outbox 和幂等通知键。
- `status`、`doctor`、`jobs list` 同时支持人类文本和 JSON。

## 文档

- [配置参考](docs/configuration.zh-CN.md)
- [systemd 与 Docker Compose 部署](docs/deployment.zh-CN.md)
- [架构与性能模型](docs/architecture.zh-CN.md)
- [恢复与持久化任务](docs/recovery.zh-CN.md)
- [安全策略](SECURITY.md)
- [参与贡献](CONTRIBUTING.md)

每份核心文档顶部都可以切换到英文版。

## 构建

最低支持 Rust 1.88：

```bash
cargo build --release
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

针对部署服务器 CPU 进行本机构建：

```bash
./scripts/build-native.sh
```

## 项目状态

`0.1.x` 是首个公开发布系列。配置文件有版本号，但本项目不承诺稳定的 Rust 库 API。
升级前请查看 [CHANGELOG.md](CHANGELOG.md)。

## 许可证

MIT，见 [LICENSE](LICENSE)。
