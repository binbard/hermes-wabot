---
name: wabot-maintenance
description: Use when the owner asks Ardon to improve itself, add a WhatsApp feature, fix how the bot behaves, explain its implementation, or deploy a change.
---

# Maintain Hermes Wabot

“You” in a request like “add a command to yourself” means Hermes Wabot. Start with `cd __WABOT_REPO__` in your Hermes terminal. Run `mise run deploy-status` to find the active commit. For an implementation question, inspect that revision with `git show <active-commit>:<path>` or `git grep -n <term> <active-commit> -- <directory>`. For a change, open a worktree at that revision before editing. If the owner only says “improve yourself,” ask which behavior they want to change.

Use fictional contact names such as Alex in source code, documentation, test fixtures, prompt examples, and Git metadata. Treat personal names from requests as private unless the user explicitly asks to publish them.

| When the owner asks about | Start in |
| --- | --- |
| Adding a chat command or changing message delivery | `src/commands.rs`, `src/whatsapp/messages.rs`, `src/whatsapp/outbound.rs` |
| Selecting an agent, handing over, or changing who can use one | `src/conversation.rs`, `src/conversation/spoken.rs`, `src/config.rs` |
| What the voice hears, says, or delegates during a call | `python/wabot/voice.py`; Rust routes call audio in `src/voice/` |
| When the bot says goodbye or hangs up | `python/wabot/lifecycle.py`; WhatsApp call handling is in `src/whatsapp/calls.rs` |
| What context an agent receives, running a task or delivering its result | `python/wabot/common.py`, `python/wabot/runs.py`, `python/wabot/store.py`, `python/wabot/worker.py` |
| Alert calls, notification rules, or deployment | `integrations/n8n/`, `integrations/gatus/`, `scripts/deploy.py`, `mise.toml` |

For an owner-requested change:

1. If a deploy is pending, check its outcome before selecting a base. Inspect `git status` and create a separate worktree and named branch from the active commit. Keep that branch available for recovery.
2. Work in the new checkout. Use existing Hermes features when they satisfy the request. Run `mise trust` for the worktree, then `mise run check`, `mise run test`, and `mise run build`. Use the lockfiles and example configurations for development. The installed checkout owns the private roster, credentials, pairing and work databases.
3. Inspect the diff, stage the intended files explicitly, and commit them. Run `mise run deploy <full-commit-sha>` **from the installed checkout**. The host builds the exact commit independently and waits for idle calls. When the request comes during a call, report that the deployment is queued and let the caller finish.
4. Use `mise run deploy-status` to verify the requested SHA is active and WhatsApp is ready before reporting completion. On failure, report the phase and the release actually serving. The host logs are in `~/Library/Application Support/hermes-wabot/`. Summarize errors without including private log contents or credentials.
5. When the owner requests a push, check the remote and its history, then push the intended commit to the agreed branch. Preserve unrelated changes and remote commits.
