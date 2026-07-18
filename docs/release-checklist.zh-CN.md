# 发布检查清单

简体中文 · [English](release-checklist.md)

本清单是硬门禁。只要安全扫描失败、仍有 Critical/High 问题、生产依赖基线变化，或 soak
指标未达标，就不得推进稳定版 2.0.0。

## 仓库与源码门禁

- [ ] `Cargo.toml`、`Cargo.lock` 中 qb-manager 条目、tag、CLI 版本首行和 Changelog 标题
      完全一致。soak 候选运行 `scripts/check-release.sh v2.0.0-rc.2`，正式提升运行
      `scripts/check-release.sh v2.0.0`。
- [ ] tag 指向已复核的 `main` commit，并禁止移动和删除。
- [ ] fmt、Clippy `-D warnings`、全部 target/doc/integration tests、MSRV 1.88.0、stable
      前向兼容和 benchmark 全部通过。
- [ ] RustSec、cargo-deny、全历史及 PR diff gitleaks、ShellCheck、`sh -n`、actionlint、
      Markdown/图表/双语检查、systemd/Compose、制品 smoke 和双架构容器检查全部通过。
- [ ] 所有 Action 固定完整 commit SHA，checkout 均设置 `persist-credentials: false`。

## GitHub 安全门禁

- [ ] `main` ruleset 要求 PR、分支最新和全部 required checks，禁止强推/删除；单维护者
      仓库不强制第二人批准。
- [ ] `v*` tag ruleset 禁止更新和删除 tag。
- [ ] 开启 Actions SHA pinning、第三方 Action allowlist、Dependabot、secret scanning、
      push protection 和私密漏洞报告。
- [ ] 公开仓库或 GHCR 前，全历史 gitleaks 通过，并人工复核旧配置、示例、Issue、二进制
      和图表。
- [ ] GitHub Actions 不含生产 SSH 私钥、主机名或部署凭据。

## 制品门禁

- [ ] Release workflow 使用 Rust 1.88.0 从 tag 构建 x86_64/aarch64 Linux GNU 制品，
      统一时间戳、owner、mode，并保留顶层目录。
- [ ] 生成 `SHA256SUMS`、CycloneDX JSON、SPDX JSON、GitHub build provenance 和
      keyless OCI provenance；所有制品完成后才创建 draft Release。
- [ ] 发布前重新下载全部上传文件，复核 checksum 与 SBOM 字节。
- [ ] RC 镜像只推进不可变 RC tag；稳定 Release 成功后才推进 `2.0`、`2`、`latest`；
      生产记录固定的 `2.0.0@sha256:…` digest。

## 部署与 soak 门禁

- [ ] 记录 qb-manager 状态/资源，以及 qBittorrent/Jellyfin container ID、StartedAt、
      RestartCount、rclone PID/启动时间和 mount identity。仅在 `quiescent=true` 且依赖
      健康时继续。
- [ ] 切换 observe；校验下载文件的 checksum、attestation、版本、commit 和 x86_64 GNU
      ELF。
- [ ] 安全检查、规范权限并 fsync 完整 release stage。在旧服务停止且备份完成前，
      不允许 2.x staged binary 读取 catalog v1 或 schema v3。
- [ ] 只停止 `qb-manager.service`。执行 SQLite checkpoint/integrity check，并备份配置、
      catalog、state、runtime settings、unit/drop-in、hook、旧二进制和权限清单。
- [ ] 任何迁移写入前，确认持久 systemd start inhibitor 为 root 所有、allow 文件不存在，且
      test start 保持 inactive、`ConditionResult=no`。只有 `current` 已为 2.x 且该二进制报告
      匹配的持久 ingress marker 后才创建 allow；commit/rollback 都先关闭 allow，再严格保持
      数据 → links → marker → inhibitor 顺序。
- [ ] 备份后且仍在 inhibitor 保护下，把已验证包内 unit 原子安装到
      `/etc/systemd/system/qb-manager.service`；其唯一可写 `/etc` 例外必须是服务用户所有、权限
      `0700` 的 `/etc/qb-manager/rclone`。reload 后重复 inhibitor start 证明，并证明回滚恢复此前
      来自 `/etc` 或 `/usr/lib` 的精确 `FragmentPath`。
- [ ] 1.x → 2.x 时，以 `qb-manager` 用户 dry-run 后实际执行 `qb lib migrate-catalog`；
      为每个允许归档的库提供外部本地 workspace。rclone 库通过受 `.ignore` 保护的
      `.incomplete` 同级目录发布；旧远端 workspace 元数据仅用于兼容，当前事务不会访问对应
      远端路径。随后用受支持流程打开 SQLite，
      执行 v3 → v4。
- [ ] 在隔离的 remote 前缀中证明已安装 rclone 的原生改名会输出结构化
      `Server side directory move succeeded`；同时强制触发真实 fallback 文案，确认
      qb-manager 会保留 `.ignore` 和目标 reservation、不写发布证明、把任务置为人工复核，
      且重启后绝不会激活 final。
- [ ] 仍保持离线并以 `qb-manager` 用户运行 staged `jobs list --json`、doctor、library
      check、严格 dry-run 和单次 JSON status；要求 observe 且 `quiescent=true`。
- [ ] 服务以 `qb-manager` 用户运行；state/log 为 `0700`；配置/凭据为
      `root:qb-manager 0640`；hook inbox 为 `root:qb-manager 2770`；source/destination 只授予
      精确 ACL，不改变 qBittorrent 或媒体服务原有 owner。
- [ ] 仅原子替换 `/opt/qb-manager/current`，daemon-reload 后启动 qb-manager。不得重启
      Docker、qBittorrent、Jellyfin、rclone，不卸载 FUSE，不执行 Docker prune。
- [ ] 以服务用户运行 doctor、library check、status 和严格 dry-run；observe 两个完整的
      300 秒维护周期后才切 active。
- [ ] RC active soak 必须连续 24 小时；运行代码/配置变化或 qb-manager 异常重启都重新
      计时。正式提升只允许在 allow-list diff 复核后修改版本/发布元数据；稳定版部署再次
      执行两个 observe 周期。

## 验收与清理

- [ ] 空闲五分钟 CPU 平均值 `<1%`（目标 `<0.5%`）；空闲 RSS `<32 MiB`，24 小时峰值
      `<128 MiB`，warm-up 后增长 `<10%`。
- [ ] 60 秒内没有 metadata/chmod hook 风暴；callback ACK `<1s`，普通结果卡 p95 `<2s`；
      慢归档时 qB sync 最大延迟 `<30s`。
- [ ] 有效用户/组均为 `qb-manager`；无 restart loop、executing action、未解决 archive 或
      legacy journal。
- [ ] qBittorrent/Jellyfin 容器身份与重启计数、rclone PID、mount identity 均不变；媒体
      服务持续 healthy。
- [ ] 版本、commit、二进制 SHA、Release attestation、镜像 digest、deployment manifest
      完全一致。
- [ ] 成功后只删除 deployment manifest 指定的文件。正式版、RC 和一份 root-only 备份
      保留七天；健康满七天后再删除 0.x、RC、旧备份和临时 ACL 清单。绝不清理媒体、
      Docker、rclone staging、凭据、mount 或其它服务日志。

observe 阶段回滚时，只停止 qb-manager，原子恢复旧 symlink 和迁移前的 config、catalog、
runtime settings 与 SQLite，删除新 WAL/SHM 并验证数据库完整，才启动旧版。1.x 二进制绝不能
面对 catalog v2 或 schema v4 启动。
active 后若产生新 archive job，必须离线检查 durable phase，严禁盲目恢复旧数据库。
