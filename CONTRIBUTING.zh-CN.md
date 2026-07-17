# 参与贡献

简体中文 · [English](CONTRIBUTING.md)

感谢你帮助 `qb-manager` 变得更安全、更易运维。

## 提交修改前

- 功能范围或行为变化请先使用 GitHub issue 讨论。
- 安全漏洞请按 [SECURITY.md](SECURITY.md) 的私密流程报告。
- 测试、提交、截图和日志中绝不能包含真实 qB API key、Telegram token、任务名、私有
  路径或生产 SQLite 文件。
- 必须保持默认 observe 和必需标签边界。

## 开发检查

最低 Rust 版本为 1.88：

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --all-features --locked
cargo test --doc --all-features --locked
scripts/check-docs.sh
scripts/check-release.sh
cargo run -- --help
```

测试使用临时目录和合成哈希。修改归档、删除、钩子、凭据、Telegram callback 或路径
映射时，成功和失败路径都要有测试。dry-run 必须保持零写副作用。

保持模块职责单一：qB 传输属于 `qb`，持久化转换属于 `state`，Telegram 渲染属于
`notify`，授权与删除流程属于 `telegram_actions`，文件事务属于 `archive`。

任何修改都不得削弱统一 mutation gate、权威快照要求、精确哈希不存在证明或 canonical
strict-descendant 路径边界。性能修改应补充其影响的 1k/10k 或定向 100k 索引 benchmark。

## 文档

用户可见行为应同时更新英文和简体中文核心文档。CLI 和配置键保持英文。Telegram 文案
必须提供双语，所有动态内容必须经过 HTML 卡片渲染器。

## Pull request

提交说明应包含：

- 用户可见结果；
- 安全与恢复影响；
- 对默认 HDD 配置的磁盘/CPU 影响；
- 已执行测试；
- 迁移或回滚步骤。

提交贡献即表示同意使用仓库 MIT 许可证，并遵守[行为准则](CODE_OF_CONDUCT.md)。
