---
luchta: patch
---
# Rerun type checking when a package's `package.json` changes

`luchta-tsc-worker` and `luchta-tsrs-worker` didn't count the package's own `package.json` as an input, so editing its `imports`, `exports` or `type` could still hit the cache and leave stale output. Both now add it to the task's inputs.

Tasks that use these workers miss the cache once after upgrading, unless they already list `package.json` in `inputs`. Any later edit to a package's `package.json` reruns its type checking, including edits to `version` or `scripts`.
