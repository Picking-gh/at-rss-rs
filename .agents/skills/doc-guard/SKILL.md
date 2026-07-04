---
name: doc-guard
description: >
  After every git commit in this project, check whether the commit's diff
  requires updating ARCHITECTURE.md or README.md. If so, propose the update
  before the session ends.
---

# Doc Guard

After each `git commit` in this project, run this checklist. Do NOT block the
commit — check after it succeeds.

## Rules

1. Get the diff of the last commit:
   ```bash
   git diff HEAD~1 --name-only
   ```

2. Match changed files against documentation triggers:

   | Changed files | Check |
   |--------------|-------|
   | `src/*.rs` (new or renamed) | ARCHITECTURE.md module list |
   | `src/*.rs` (function/struct changes) | ARCHITECTURE.md data-flow |
   | `Cargo.toml` | ARCHITECTURE.md dependency section |
   | `src/api.rs` | README.md API table, ARCHITECTURE.md |
   | `src/main.rs` (Cli struct) | README.md CLI/usage section |
   | `src/config.rs` (TaskConfig/DownloaderConfig) | README.md config examples |

3. If `ARCHITECTURE.md` or `README.md` are in the commit themselves, skip that doc.

4. Present findings: list what sections need updating, propose a one-paragraph update
   for each. Ask whether to apply now or note it for later.

## Anti-rules

- Do NOT modify the docs without asking.
- Do NOT block the commit — this runs post-commit.
- Do NOT suggest updates for trivial changes (typos, formatting, comments only).
