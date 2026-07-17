# 卸载 qb-manager

`qb uninstall` 是由二进制自身实现的 Linux/systemd 专用、仅 root 可执行的卸载器。它不加载
`config.yaml`、凭据、SQLite 或媒体库 catalog，因此即使 v1 安装损坏或不完整，也能直接用
staged v2 二进制卸载。

安装后的 `qb` 包装层通常会把 root 发起的命令切换为 `qb-manager` 服务身份。它只识别真实的
顶层 `uninstall` 子命令（不会把全局选项值或后续参数误判成该子命令），并让此命令保持 root；
非 root 调用直接进入二进制。

## 预演

```bash
sudo /path/to/staged/qb-manager uninstall --dry-run
sudo /path/to/staged/qb-manager uninstall --dry-run --json
```

卸载期间，全局 `--config` 只用于保留项报告。配置缺失、损坏或不可读都不会阻止卸载，也不会
扩大删除边界。

## 默认卸载

```bash
sudo qb uninstall
```

修改 service 或文件系统状态之前，命令会先确认存在可执行的 systemctl，并通过只读查询验证
systemd manager 可通信。命令缺失或不可执行、spawn/wait 错误、超时、manager 不可达都会让卸载
立即终止，不做任何修改。随后停止服务必须成功；唯一可继续的非零结果，是已经实际执行的
systemctl 明确报告 `qb-manager.service` 不存在。其他 stop 失败同样会在 disable 或删除任何文件
之前终止。调用失败绝不会被当作 unit 不存在。

通过这些安全门后，命令会继续尝试其余安全步骤，最后以非零状态退出，并为未解决项打印可复制
的人工命令。它会：

- 只停止并禁用 `qb-manager.service`；
- 删除 `/usr/local/bin` 中已验证属于 qb-manager 的命令链接、二进制和内容完全匹配的已安装
  `qb` 包装层；
- 删除已验证的 qb-manager unit 和普通 `.conf` drop-in；
- 删除 `/opt/qb-manager` 下已验证的 release 目录和 `current` 链接；
- 执行 `systemctl daemon-reload`。

只有文件类型、所有者、链接目标、内容标记和安装边界均能证明属于 qb-manager 时才自动删除。
陌生文件、指向 release 树外的符号链接、非普通条目、权限错误和占用路径都会被保留并记为失败。
历史路径 `/usr/local/libexec/qb-manager` 并非受支持安装器创建且没有归属清单，因此始终保留供
人工检查。

以下内容保持不变并会清晰列在报告中：

- `/etc/qb-manager`、`/var/lib/qb-manager`、`/var/log/qb-manager` 和
  `/var/backups/qb-manager`；
- `qb-manager` 用户和用户组；
- 所有媒体库、qBittorrent 下载、外部本地归档 workspace、旧远端 workspace/staging 路径、
  rclone 挂载/remote、qBittorrent 安装、Docker 服务和容器。

## 清除内部数据

```bash
sudo qb uninstall --purge --yes
```

`--purge` 缺少 `--yes` 时会在任何修改前拒绝执行。Purge 只额外删除上述四个固定内部数据根，
而且只有 manager 预检、服务停止/不存在检查、disable 和 daemon reload 都安全完成后才会进行。
任何 systemctl 调用失败都会保留全部内部数据根。每个根必须是真实目录且和父目录位于同一文件
系统；完整目录树只能包含由 root 或 qb-manager 服务 UID 拥有的普通文件/目录。符号链接、挂载
边界、设备、socket、FIFO 或未知所有者会阻止该目录的清除，但不影响其他安全步骤。

Purge 仍绝不会删除媒体、下载、外部 workspace、rclone 数据或 Docker 资源，也会保留服务身份，
避免外部 workspace 文件变成无用户名对应的数字 UID。只有确认没有残留文件和进程使用它之后，
才人工删除身份：

```bash
sudo userdel qb-manager
sudo groupdel qb-manager
```

执行任何打印出的人工清理命令前都要先检查。卸载结果非零表示至少有一项被故意保留或未能删除。
