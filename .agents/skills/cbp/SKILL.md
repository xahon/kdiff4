---
name: cbp
description: >-
  Commit, Bump, and Publish (CBP) a Kdiff4 release to master. Use when the user
  invokes /cbp or asks to commit changes, merge to master, bump the workspace
  version, publish a tagged release with git push --follow-tags, and watch and
  fix all release CI issues reported by gh.
---

# Commit / Bump / Publish (`/cbp`)

Lands verified work on `master`, bumps the workspace version, tags the release, and pushes to `origin` to trigger the GitHub Actions release workflow.

## Procedure

1. **Verify and commit pending work**
   - Check `git status`. If there are uncommitted changes:
     - Verify `cargo build --workspace` produces no new warnings and `cargo test --workspace --locked` passes.
     - Commit the changes on the current feature branch (matching the repository commit style, e.g. `<Domain>: <Summary>`).

2. **Fast-forward merge into `master`**
   - Note the current branch name.
   - If already on a feature branch:
     - Run `git checkout master` and `git merge --ff-only <branch>`.
     - If fast-forward fails because `master` moved ahead, rebase the feature branch onto `master` first, re-run tests, then fast-forward merge into `master` so `master` stays strictly linear.
   - Keep merged feature branches unless the user asks to delete them.

3. **Choose the new version**
   - Read `[workspace.package].version` in `Cargo.toml`.
   - Use the version or bump level the user requested (`patch`, `minor`, `major`, or exact `X.Y.Z`).
   - If unspecified, use a **minor** bump (`X.(Y+1).0`) when landing new features or user-facing behavior changes, and a **patch** bump (`X.Y.(Z+1)`) when landing bug fixes or CI fixes only.

4. **Bump `Cargo.toml` and `Cargo.lock` and commit on `master`**
   - Update `[workspace.package].version` in `Cargo.toml` to `X.Y.Z`.
   - Sync `Cargo.lock` for the workspace crates (for example `cargo check --workspace` or updating the workspace package entries, then verify `cargo check --workspace --locked` succeeds without modifying `Cargo.lock`).
   - Confirm `core.hooksPath` is `.githooks` (`git config core.hooksPath`).
   - Commit `Cargo.toml` and `Cargo.lock` on `master` with commit message:
     ```text
     Version X.Y.Z
     ```
   - Verify `.githooks/post-commit` created annotated tag `vX.Y.Z` (`git tag -l vX.Y.Z` and `git show -s vX.Y.Z`). If the hook is not enabled and the tag is missing, create it with `git tag -a vX.Y.Z -m "Kdiff4 X.Y.Z"`.

5. **Push and publish**
   - Push `master` and the new annotated tag together:
     ```text
     git push --follow-tags origin master
     ```
   - Verify the tag reached `origin` (`git ls-remote --tags origin vX.Y.Z`).

6. **Watch release CI and fix all issues `gh` reports**
   - Always monitor the triggered `Release` workflow after pushing — never stop early or declare `/cbp` done while the run is still `queued`, `in_progress`, or `waiting`. Wait until the GitHub Actions release build is **fully landed** with zero compiler errors, test failures, or packaging errors across all three platform jobs (`Build kdiff4-windows-x86_64.exe`, `Build kdiff4-linux-x86_64`, `Build kdiff4-macos-aarch64`) and the final `Release` job completes with `conclusion: success`.
   - Locate the triggered run for `vX.Y.Z` with `gh run list --workflow release.yml --limit 5`. If the newly pushed tag's run has not appeared yet, wait briefly (for example with a short timer) and re-check until it appears.
   - Watch the run to completion with `gh run watch <run-id> --exit-status` (in the background when supported, waiting for completion rather than busy-polling or exiting while still running). Inspect the final job statuses with `gh run view <run-id>`.
   - If any job fails, inspect the full failure output with `gh run view <run-id> --log-failed` (or `gh run view --job <job-id> --log` for individual jobs).
   - If a job failed strictly due to transient GitHub runner acquisition or infrastructure issues (no build/test step failed), rerun only the failed jobs with `gh run rerun <run-id> --failed` and watch again to completion.
   - For any real compile, link, test, installer, or packaging issue reported by `gh` on any platform (Windows, Linux, or macOS):
     - Diagnose the failure from the `gh` logs and fix it on a feature branch.
     - Re-run `cargo build --workspace` (zero new warnings) and `cargo test --workspace --locked` locally (and in WSL when available for Unix issues).
     - Repeat `/cbp` from Step 1 with a patch bump (`X.Y.(Z+1)`) so the fix is committed, fast-forward merged to `master`, tagged, pushed, and verified by CI.
     - Repeat until **every** platform job and the `Release` job succeed cleanly.
   - Only finish after `gh release view vX.Y.Z` confirms the release exists and contains all 3 expected platform assets (`kdiff4-windows-x86_64.exe`, `kdiff4-linux-x86_64`, `kdiff4-macos-aarch64`).
