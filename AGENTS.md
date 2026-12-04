# AGENTS.md

Guidance for AI coding agents working in `colab-mcp` (**Colab Deck**; runtime workflows: [skills/colab-panel/SKILL.md](skills/colab-panel/SKILL.md) and [docs/ai-guide.md](docs/ai-guide.md); humans: [README.md](README.md)).

## Build, Test & Security Gates (run before every PR)

```sh
(cd panel && npm ci --ignore-scripts --no-audit --no-fund)
npm --prefix panel run typecheck && npm --prefix panel run build && npm --prefix panel test
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
python3 -m unittest discover -s tests -p 'test_vm_workers.py'
./scripts/check_sanitized.sh
```

CI also checks `git diff --exit-code -- panel/dist/panel.html`, and release runs `./scripts/check_sanitized.sh --stage <dir>`.

## Invariants

- Never invoke real `colab` binaries or spend Compute Units in tests; keep `--mock` and compile-time test guards active.
- Keep `panel/dist/panel.html` `<= 10 MiB` with `panel/kit/*` synced; keep `plugin/rules/AGENTS.md` plain markdown `<= 24,000 B` and separate from this root `AGENTS.md`.
- Bind SSH forwards to `127.0.0.1` without touching `~/.ssh/config`; never treat closing a tunnel or panel as stopping VM billing.
- Never commit personal paths, tokens, emails, or account/session IDs (`./scripts/check_sanitized.sh` must exit 0).
