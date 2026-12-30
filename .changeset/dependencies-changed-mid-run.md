---
luchta: patch
---
Don't cache a task's result when its package dependencies changed while it ran. luchta now rereads `yarn.lock` before each cache lookup, collects the dependencies again after the task succeeds, and skips the lookup or the write when a `package.json` or `yarn.lock` no longer matches the workspace it loaded. The task itself still runs, and this doesn't fail it. An input pattern that leaves the repository now fails the task even when its dependencies can't be resolved, as it already did otherwise. Watch mode also picks up `package.json` and `yarn.lock` edits made while it was starting, and `luchta await` picks up those made while it waits.
