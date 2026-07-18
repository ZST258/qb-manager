# 界面使用指南

简体中文 · [English](interface-guide.md)

qb-manager 提供三个面向人的界面和一个机器接口。TUI、普通 CLI 与 Telegram 可以改变展示，
但自动化应始终使用稳定的 JSON 输出。

## TUI

在交互终端执行 `qb status`。界面只读取 daemon 已收集的快照，切换页面不会发起额外的 qB、
SQLite、目录扫描或 rclone 请求。

- Overview：连接、传输、任务、队列和当前健康摘要。
- Archive：从 source 到 verify 的归档轨道与当前活动。
- Libraries：目标路由、类型、健康、索引、条目数和容量。
- Issues：失败、等待和下一次重试时间。

快捷键：`Tab`/`Shift+Tab` 或左右键切换页面，`1`–`4` 直接打开页面，上下键选择，
`PgUp`/`PgDn` 翻页，`Home`/`End` 跳转，`q`/`Ctrl+C` 退出。

颜色不是唯一状态线索。单色终端仍会显示 `●`、`!`、`×`、标题和选中反色。超宽 Xshell
窗口会把内容限制在可读宽度并居中，而不是把卡片拉满整个屏幕。

## CLI

普通 CLI 输出使用一致的标题、徽章、表格和下一步提示：

```bash
qb doctor
qb status --once
qb lib list
qb torrent list
```

`--color auto` 只在可用终端启用颜色；`--color never` 和 `NO_COLOR=1` 关闭颜色。
重定向到文件或脚本时不会泄漏 ANSI 控制码。

脚本必须使用对应的 `--json`，不要解析彩色表格或帮助文本。2.0 保持既有 JSON 字段含义，
新增字段只能追加。

## Telegram

Telegram 使用统一的运维卡片：标题、实例、状态、摘要、字段、详细信息、注意事项和按钮各自
只承担一个职责。查询按钮不会绕过 required-tags 边界。

Reader 只能查看；Proposer 的修改会成为持久化提案；Admin 批准后仍要进行实时复核。
危险操作使用独立按钮行和最终确认卡。收到模糊、过期或中断结果时，机器人会要求复核，
不会自动重放删除。

## 常见显示问题

- 只有红绿两色：确认终端类型；新版会对普通 `xterm` 使用安全 16 色，而不直接发送 RGB。
- 中英文边框错位：在 Xshell 使用等宽字体，并避免把 CJK 字符设置为非标准宽度。
- TUI 未启动：stdin/stdout 必须都是 TTY，且 `TERM` 不能是 `dumb`。
- 管道中出现颜色：使用 `--color never`，并确认调用的是 2.0.0 二进制。
- Telegram 卡片不更新：查看 TUI Issues、Telegram transport 与 durable update queue。
