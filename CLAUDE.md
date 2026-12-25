# farhand

- Contract: `docs/protocol.md`. A change to the wire or to job states changes it in the same commit.
- farhand knows machines, actions, grants and jobs. Nothing about models, prompts, boards or sessions goes in.
- Before push: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`. `tests/e2e.rs` kills real processes; a new way to lose a job gets a test there first.
- `accepted -> running` is written before the action starts (`src/runner.rs`). Moving it breaks "never twice".
