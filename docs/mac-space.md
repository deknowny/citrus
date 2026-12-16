# Mac Home disk cleanup

Run `citrus do space-reclaim` to preview cleanup and `citrus do test-space-reclaim` to exercise the guards using throwaway Git repositories. The default preview uses local origin refs. The installed job checks the remote's symbolic HEAD and fetches that branch before considering removal. A failed fetch skips worktree removal for that repository.

## Installation on Mac Home

Run `python3 -I scripts/install-space-reclaim.py` from the Citrus checkout. This requires Homebrew Python and the installed Citrus lane binary. The installer copies scripts into `~/.local/lib/citrus/space-reclaim` so they survive branch removal. It adds a source line to .zshenv and .zprofile, installs the user LaunchAgent `local.machome.citrus-space-reclaim`, and disables the earlier merged-worktree-cleanup and worktree-gc jobs. Reinstall after updating the scripts. The merge queue also requests a sweep after landing a branch from one of the managed repositories on Mac Home. Worktrees still in use or within the idle window are reconsidered by the hourly sweep.

The job runs hourly, with one job at a time in the space-reclaim lane at owner-build priority and nice 15. It logs JSON lines to `~/Library/Logs/citrus-space-reclaim.log`. Below 100 GiB free it records a low-space event and requests a macOS notification at most once per hour. This threshold never relaxes deletion rules.

## Scope

- Only direct registered checkouts under ~/Code/{garvis,telenok,telenok-fork,citrus}-wt are eligible. Locked worktrees, docs-main, rel-main, claude-rel-kycok and mthell-ref stay untouched.
- Whole worktrees require a named branch whose tip is an ancestor of the fetched default branch, over two hours of inactivity, clean status including untracked files and submodules, and no unknown ignored files. Removal uses Git without force and retains the branch. Closed tasks with unmerged tips require a separate check of task links and current branch identity.
- Within an idle worktree older than six hours, only recognized ignored, untracked Cargo targets, Node dependencies, Next builds, Xcode DerivedData and Bazel output links are candidates. Source changes stay in place. The job checks modification times including build outputs, open files with lsof +D, process arguments, Git locks and HEAD. A recent build delays cleanup.
- Bazel output bases are preserved in scheduled cleanup. An explicit `--reclaim-bazel-orphans` run requires an absent workspace, a matching output-base digest and marker, and an idle, lockable base. Retired Citrus slots also require the slot lock. Shared caches, live output bases, Docker, simulators and archives are outside scheduled cleanup.

## Host caches

New zsh sessions resolve cargo and pnpm through host adapters after agent lane admission. Existing shells can source `~/.local/lib/citrus/space-reclaim/host-cache.zsh`. Explicit Cargo targets, pool jobs, protected trees, nested repositories and commands outside the four roots retain their settings. Cargo build and test commands use `citrus cache run cargo` with the primary checkout as cache identity and the caller's directory for the command. This serializes access to a shared target per origin URL. Use `cargo metadata --format-version 1 --no-deps` to locate binaries, or supply an explicit target directory if a script expects its own target. The Mac's Cargo configuration supplies sccache. pnpm installs reuse ~/Library/pnpm/store with hardlinked imports and respect explicit store options.

To stop the job, unload its plist with launchctl bootout and move it out of ~/Library/LaunchAgents. Remove the host-cache.zsh source lines to stop routing new shells. The old jobs remain disabled until explicitly enabled.
