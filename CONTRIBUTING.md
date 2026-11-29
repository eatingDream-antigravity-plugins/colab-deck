# Contributing

1. Preserve the strict lower-triangular module dependency order verified by `tests/mcp_integration.rs`.
2. Keep all tests deterministic and zero-billing—never spawn real `colab`, `ssh`, `git`, or `curl` processes inside tests.
3. Keep the packed panel (`panel/dist/panel.html`) zero-`innerHTML`, dark-first, and within the `10 MiB` (`10,485,760 B`) SEP-1865 limit.
4. Run all checks before opening a PR:
   ```sh
   cargo fmt --check
   cargo clippy --all-targets -- -D warnings
   cargo test --locked
   npm --prefix panel run typecheck && npm --prefix panel run build && npm --prefix panel test
   bash scripts/check_sanitized.sh
   ```
5. Use Conventional Commits (`feat:`, `fix:`, `perf:`, `docs:`, `refactor:`, `test:`, `chore:`).
