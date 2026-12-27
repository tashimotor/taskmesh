## Linked issue

Closes #

## Summary

Describe the change and why it is needed.

## Verification

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace` (or `cargo test -p tasktwine-core -p tasktwine-provider-google` on Linux)
- [ ] Confirmed no OAuth tokens, client secrets, databases, or personal filesystem paths appear in the diff
