---
luchta: minor
---

# Shard shared-cache objects by hash prefix

The shared build cache now stores `blobs/`, `cache-files/` and `entries/` objects under two levels of hash-prefix directories, taken from the first four hex digits of the object's hash: `blobs/ab/cd/<hash>.tar.zst`, `cache-files/ab/cd/<hash>.tar.zst` and `entries/ab/cd/<input_key>.postcard`. The same keys are used in the local cache directory and on rclone remotes, so no single directory or object-store prefix listing has to hold every object. Snapshots, per-task `.luchta/cache/` records and lock files keep their existing layout.

This is a one-time shared-cache reset. The snapshot schema goes from 5 to 6 and the entry metadata schema from 2 to 3, so older and newer Luchta versions ignore each other's shared-cache data. The first build after upgrading misses every prior shared entry and re-warms the cache under the new keys. Nothing needs deleting by hand: flat objects from the old layout are never read, local GC expires them by age, and remote lifecycle rules on the `blobs/`, `cache-files/` and `entries/` prefixes still cover them.
