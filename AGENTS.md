# Notes for coding agents

- Rust workspace, edition 2024. Run `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings` and `cargo test --all` before finishing.
- `harness-core` must stay backend-agnostic: no networking, no Substrate types.
- Every tool output must respect `Limits`; every write or command must go through `ToolContext::approve`.
- Never log or write access tokens or the chathub URL. `Credentials` has a redacting `Debug`.
- The Substrate wire format is unverified; keep tenant-specific values configurable in `SubstrateOptions`.
