---
name: wabot-maintenance
description: Use when the owner privately asks Ardon to change Hermes Wabot itself, commit a feature or fix, deploy a revision, or check deployment status.
---

# Maintain Hermes Wabot

Use the existing Hermes terminal and file tools on the Wabot host. Start from the installed checkout with `cd __WABOT_REPO__`. Read the repository instructions and README. For a status question, run `mise run deploy-status` and report the active commit, pending request, and WhatsApp readiness.

For an owner-requested change:

1. Read the active commit from `mise run deploy-status`. If a deploy is pending, check its outcome before selecting a base. Inspect `git status` and create a separate worktree and named branch from the active commit. Keep that branch available for recovery.
2. Work in the new checkout. Use existing Hermes features when they satisfy the request. Run `mise trust` for the worktree, then `mise run check`, `mise run test`, and `mise run build`. Use the lockfiles and example configurations for development. The installed checkout owns the private roster, credentials, pairing and work databases.
3. Inspect the diff, stage the intended files explicitly, and commit them. Run `mise run deploy <full-commit-sha>` **from the installed checkout**. The host builds the exact commit independently and waits for idle calls. When the request comes during a call, report that the deployment is queued and let the caller finish.
4. Use `mise run deploy-status` to verify the requested SHA is active and WhatsApp is ready before reporting completion. On failure, report the phase and the release actually serving. The host logs are in `~/Library/Application Support/hermes-wabot/`. Summarize errors without including private log contents or credentials.
5. When the owner requests a push, check the remote and its history, then push the intended commit to the agreed branch. Preserve unrelated changes and remote commits.
