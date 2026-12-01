---
luchta: patch
---

# Stop shared-cache upload checks from listing S3 prefixes

Before uploading a blob, cache-file archive or entry, the shared cache checks whether the object already exists. On a miss, rclone fell back to listing the parent prefix (`blobs/`, `cache-files/` or `entries/`) to see whether the key was a directory, which on S3 is a paginated LIST of every object under that prefix. The existence check now asks rclone for files only, so a miss no longer lists the prefix.
