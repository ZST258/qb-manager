## Outcome

<!-- What changes for an operator? -->

## Safety and recovery

<!-- Tag scope, paths, retries, crash windows, rollback. -->

## HDD / CPU impact

<!-- Effect on the default 2-vCPU, one-HDD profile. -->

## Verification

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test --all-targets`
- [ ] English and Chinese docs updated when user-facing behavior changed
- [ ] No credentials, private paths, hashes, torrent names, or production data included
