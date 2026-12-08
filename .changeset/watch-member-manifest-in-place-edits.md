---
luchta: patch
---
Watch mode now rebuilds the package graph when a workspace member's `package.json` is edited in place, not only when an editor saves it by renaming a temp file. Adding or removing a workspace dependency this way updates task order and which packages rerun on later changes, without restarting watch.
