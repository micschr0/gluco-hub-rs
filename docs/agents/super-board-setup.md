# Super Board setup

This guide applies to work routed through Super Board. Board configuration,
run state, and host integrations live in the local installation and stay out
of this repository.

## Before a run

1. Select the local configuration for `gluco-hub-rs`. Verify the repository,
   board, target branch, and active merge policy before launching workers.
2. Verify that the active GitHub identity has write access to the project's
   board. An inherited `GH_TOKEN` can take precedence over a stored login.
   If it lacks board access, use the verified stored login for the orchestrator
   and workers. Keep token values out of logs and configuration.
3. Use the installed Super Board skill to lint the board. Onboarding alone
   does not verify pre-flight readiness or move tickets onto the board.

## Delivery

Use a separate worktree and branch per card. The `qa` label routes a card
straight to QA; bugs and features go through Building first. The orchestrator
dispatches work; the assigned roles build, test, and review it. Record passing
QA evidence before moving a card to Review.

Board feature PRs target `main`. Merge through the board's gate after QA
and review. Route money, authentication, destructive schema changes, and PRs
above the configured size threshold to the human gate. Live database
migrations also require a human. For a blocked card, record what is needed and
end the comment with `blocked-by:`.

See [the release guide](releases.md) for branch and release policy and
[the issue format](issue-tracker.md) for ticket intake.

## Recovery

Preserve unfinished edits and generated evidence when repairing worktrees or
test infrastructure. Keep the execution clone connected to the existing board
state and host installation; verify that role skills and helper gates are
available before dispatch. Run repository checks with the toolchain selected
by [rust-toolchain.toml](../../rust-toolchain.toml), clearing a conflicting
`RUSTUP_TOOLCHAIN` override if necessary.

The private framework source and upgrade receipts belong to the local
installation. Reconcile local adaptations before reinstalling, and preserve
any saved halt until a separately requested run authorizes restart.
