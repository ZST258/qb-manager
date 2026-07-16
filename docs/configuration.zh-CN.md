# 配置参考

简体中文 · [English](configuration.md)

请生成当前配置结构，不要直接沿用旧配置：

```bash
qb-manager init --output /etc/qb-manager/config.yaml --language zh-cn
chmod 600 /etc/qb-manager/config.yaml
```

当前 `config_version` 为 `1`。未知字段会报错，避免拼写错误悄悄绕过安全控制。每次修改
后都应运行 `doctor`。

## 迁移预发布配置

请另行生成 v1 文件，再逐项复制值。临时别名 `daemon` → `runtime`、`notify` →
`notifications` 只用于让旧配置能以安全 observe 模式启动，并不等于完成启用迁移。

- 把所有内联 qB/Telegram 秘密移入凭据文件；曾提交过的值必须轮换。
- 明确添加 `config_version`、`instance`、`safety`、`archive`、`hooks`、`organizer`。
- 旧的 `daemon.dry_run: false` **不会**启用 v1；`safety.mode` 仍默认 `observe`。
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

`paths.download_dir` 和 `paths.dest_dir` 是管理器看到的路径。qB 可能返回容器内不同
路径，可用最长前缀 `path_map` 转换：

```yaml
paths:
  download_dir: /srv/qbittorrent/downloads
  dest_dir: /srv/media/library
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads
```

如果管理器本身也在容器内，`to` 应写管理器容器内的路径。破坏性路径规范化后必须是
`download_dir` 的严格子路径；根目录本身、相似前缀目录和符号链接逃逸都会被拒绝。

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
- `storage_profile`：HDD 每 30 分钟对账媒体库索引、每批 32 个探测；SSD 为五分钟、
  每批 128 个。
- `disk_io_concurrency`：索引、探测、归档共享的全局磁盘重任务许可数。
- `probe_concurrency`：在磁盘限制内并发运行的 ffprobe 数。
- `remux_concurrency`：一次 faststart 目录内的文件并发数。机械盘保持 `1`。

状态数据库有单实例锁。`job_dir` 仅用于导入 0.1 之前的 JSON 队列和日志；所有新任务都
使用 SQLite。

## 完成钩子

```yaml
hooks:
  finished:
    enabled: true
    inbox_dir: /srv/qbittorrent/downloads/.qb-manager/inbox
    max_attempts: 12
```

`inbox_dir` 必须与 qB 容器钩子指向同一个共享目录。相对路径会在 `download_dir` 下解析。
无效 JSON 会隔离；超过重试次数后可通过 `qb jobs list` 查看死信。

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

守护进程只探测已完成且有管理标签的任务。检查键包含任务和媒体配置，内容未变化时不会
重复探测。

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

后台路径都只处理有管理标签的任务。重复检测只索引媒体库顶层。小文件功能只通过 qB
把文件优先级设为 0，不直接删除本地路径。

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

首次观察到异常时开始计时；进度、剩余量或状态恢复会重置。建议使用
`telegram_confirm`。`auto_delete` 仍要求 active、管理标签、路径检查和成功审计。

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
  batch_dead_per_poll: true
  poll_error_threshold: 3
```

active 模式下，只要可能显示破坏性按钮，空 `allowed_user_ids` 就会被拒绝。这里必须填写
Telegram 数字用户 ID，而不是用户名。所有消息都使用经过转义的 HTML。
