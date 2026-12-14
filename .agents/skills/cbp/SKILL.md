---
name: cbp
description: >-
  Commit, Bump, and Publish (CBP) a Kdiff4 release to master. Use when the user
  invokes /cbp or asks to commit changes, merge to master, bump the workspace
  version, and publish a tagged release with git push --follow-tags.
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

6. **Monitor release CI when requested**
   - Locate the triggered `Release` workflow run with `gh run list --workflow release.yml --limit 5`.
   - Poll or watch the run (`gh run view <run-id>` / `gh run watch <run-id>`) until all platform jobs (`kdiff4-windows-x86_64.exe`, `kdiff4-linux-x86_64`, `kdiff4-macos-aarch64`) and `Release` complete.
   - If a job fails only due to transient runner acquisition (no step executed), rerun with `gh run rerun <run-id> --failed`.
   - If a real build or test failure occurs, inspect logs via `gh run view <run-id> --log-failed`, fix on a feature branch, and repeat `/cbp` with a patch bump.
   - Confirm the published GitHub release and its 3 platform assets with `gh release view vX.Y.Z`.
