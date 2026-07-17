## Outcome

<!-- What changes for an operator? -->

## Safety and recovery

<!-- Tag scope, paths, retries, crash windows, rollback. -->

## HDD / CPU impact

<!-- Effect on the default 2-vCPU, one-HDD profile. -->

## Verification

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --all-targets --all-features --locked -- -D warnings`
- [ ] `cargo test --all-targets --all-features --locked`
- [ ] `cargo test --doc --all-features --locked`
- [ ] `scripts/check-docs.sh` and `scripts/check-release.sh`
- [ ] New mutation/path/credential/callback behavior has a fail-closed test
- [ ] English and Chinese docs updated when user-facing behavior changed
- [ ] No credentials, private paths, hashes, torrent names, or production data included
