# 新手入门

简体中文 · [English](getting-started.md)

这份指南帮助第一次接触 qb-manager 的用户完成安全安装和首次只读检查。开始时不要启用
`active`，也不要手工移动下载目录中的文件。

## 先理解三个目录

- 下载目录由 qBittorrent 管理，做种期间原文件留在这里。
- workspace 是 qb-manager 的私有工作区，用于归档整理和 Faststart，不能放在媒体库里面。
- 媒体库是最终发布位置，可以是本地目录或现有的 rclone mount。

本地库的 workspace 与媒体库必须在同一文件系统，以便最终使用原子 rename。下载目录和
workspace 在同一文件系统时，新任务可以使用 hardlink COW，避免先复制整部影片。

## 准备环境

需要 Linux、qBittorrent Web API v2，以及一个独立的 `qb-manager` 服务账号。可选功能需要：

- `ffprobe`：媒体编码检查。
- `ffmpeg`：MP4/MOV Faststart 流复制。
- `rclone`：云端索引与归档。

发布包安装后同时提供 `qb-manager` 和简短命令 `qb`。普通 `sudo qb` 命令会自动降权到服务
账号，只有卸载操作保持 root 权限。

## 创建安全配置

先在普通目录生成模板；命令不会覆盖已有文件：

```bash
qb-manager init --output ./config.yaml --language zh-cn
```

至少检查以下内容：

1. qBittorrent endpoint、用户名与 API key 文件。
2. `paths.download_dir` 是否对应宿主机真实下载目录。
3. `safety.required_tags` 是否只匹配准备交给 qb-manager 管理的任务。
4. 本地媒体库和外部 workspace 是否为不同用途的目录。
5. `safety.mode` 保持 `observe`。

凭据应放在单独文件中，不要直接写进 YAML 或命令行。配置文件推荐 `root:qb-manager 0640`，
凭据文件不得允许其他用户读取。

## 运行首次检查

下面三条命令都不会归档或删除数据：

```bash
qb-manager --config ./config.yaml doctor
qb-manager --config ./config.yaml run --once --dry-run
qb-manager --config ./config.yaml status --once
```

`doctor` 中的失败项必须先解决。严格 dry-run 会显示系统准备做什么，但不会写 qB、SQLite、
文件系统、Telegram 或 hook inbox。

在交互终端运行 `qb status` 会打开只读 TUI：

```bash
qb-manager --config ./config.yaml status
```

使用 `Tab` 或 `1`–`4` 切换 Overview、Archive、Libraries 和 Issues；方向键选择条目，`q`
或 `Ctrl+C` 退出。Xshell 会自动在真彩色、256 色、16 色和单色主题之间降级。

## 接入 qBittorrent 完成钩子

完成钩子只提交一个小型 JSON 事件，不移动内容，也不会让任务立即进入归档：

```text
/scripts/on-finished.sh "%I"
```

容器内 inbox 与宿主机 `hooks.finished.inbox_dir` 必须映射到同一目录。跨用户共享时使用文档化
的 `shared_group` 模式，不要通过 `chmod 777` 解决权限问题。

## 启用 Telegram

先使用 polling，确认机器人只在预期私聊中响应。配置 token 文件、chat ID、语言和唯一 Admin，
然后重新运行 `doctor`。Telegram 控制舱中的查询是只读的；删除操作始终需要授权、独立确认卡
和执行前实时复核。

只有具备 HTTPS 反向代理和私有 listener 时才启用 webhook。不要把 listener 直接暴露到公网。

## 切换 active 前

确认以下全部成立：

- `doctor` 全部通过，媒体库健康且 workspace 可写。
- TUI 的 Issues 页面为空，数据库 READY，Telegram transport 正常或明确禁用。
- dry-run 中只出现预期的受管标签任务和目标媒体库。
- 已备份 config、libraries catalog 和 SQLite state。
- 清楚小文件阈值与 Faststart 会保留哪些流。

使用运行时设置切换安全模式后，先观察一个自然完成的任务。不要手工删除 workspace、
`.incomplete`、`.ignore` 或归档 marker；异常时先查看[恢复文档](recovery.zh-CN.md)。

## 下一步

- [界面使用指南](interface-guide.zh-CN.md)
- [配置参考](configuration.zh-CN.md)
- [部署与权限](deployment.zh-CN.md)
- [恢复与故障处理](recovery.zh-CN.md)
- [架构与低 IO 模型](architecture.zh-CN.md)
