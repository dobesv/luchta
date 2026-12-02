//! Shared cache path resolution.
//!
//! The shared cache is distinct from the local project cache. It stores
//! build artifacts that can be shared across multiple projects and users.
//!
//! # Location
//! - Default: `$XDG_CACHE_HOME/luchta` (typically `~/.cache/luchta` on Linux/macOS)
//! - Override: `LUCHTA_SHARED_CACHE_DIR` environment variable
//!
//! Note: The shared cache uses a different env var than the local cache
//! (`LUCHTA_CACHE_DIR`) to allow independent configuration.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Environment variable for overriding the shared cache directory.
pub const SHARED_CACHE_DIR_ENV: &str = "LUCHTA_SHARED_CACHE_DIR";

/// Subdirectory name for blob storage.
pub const BLOBS_DIR_NAME: &str = "blobs";

/// Subdirectory name for advisory cache-file state blobs.
pub const CACHE_FILES_DIR_NAME: &str = "cache-files";

/// Subdirectory name for snapshot storage.
pub const SNAPSHOTS_DIR_NAME: &str = "snapshots";

/// Subdirectory name for per-entry meta objects.
pub const ENTRIES_DIR_NAME: &str = "entries";

/// Default application directory name within the cache.
const APP_DIR_NAME: &str = "luchta";

/// File extension of the `blobs/` and `cache-files/` archives.
pub(crate) const ARCHIVE_FILE_EXTENSION: &str = "tar.zst";

/// Number of hex digits each shard directory level takes from the hash.
const SHARD_DIGITS: usize = 2;

/// Key of a content-addressed object relative to its family directory
/// (`blobs/`, `cache-files/` or `entries/`).
///
/// The first four hex digits of the hash become two directory levels, so a
/// key looks like `ab/cd/abcd…<64 hex digits>.tar.zst`. That keeps any one
/// directory (or S3 prefix listing) down to a 1/65536 slice of the cache
/// (#1196). The same `/`-separated key names the object locally and on the
/// remote; [`sharded_path`] turns it into a local path.
pub(crate) fn sharded_key(hash: &[u8; 32], extension: &str) -> String {
    let hex = blake3::Hash::from(*hash).to_hex();
    let (first, rest) = hex.split_at(SHARD_DIGITS);
    let second = &rest[..SHARD_DIGITS];
    format!("{first}/{second}/{hex}.{extension}")
}

/// Local path of a content-addressed object under `family_dir`, built from
/// [`sharded_key`] one component at a time so Windows gets native separators.
pub(crate) fn sharded_path(family_dir: &Path, hash: &[u8; 32], extension: &str) -> PathBuf {
    sharded_key(hash, extension)
        .split('/')
        .fold(family_dir.to_path_buf(), |path, component| {
            path.join(component)
        })
}

/// True if `name` could be a shard directory made by [`sharded_key`].
pub(crate) fn is_shard_dir_name(name: &str) -> bool {
    name.len() == SHARD_DIGITS
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Paths for the shared cache directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedCachePaths {
    /// Root directory of the shared cache.
    pub root: PathBuf,
    /// Directory for storing blobs (content-addressed).
    pub blobs_dir: PathBuf,
    /// Directory for content-addressed advisory cache-file state blobs.
    pub cache_files_dir: PathBuf,
    /// Directory for storing snapshots.
    pub snapshots_dir: PathBuf,
    /// Directory for storing per-entry meta objects (keyed by input_key).
    pub entries_dir: PathBuf,
}

/// Resolve the shared cache root directory from explicit inputs.
///
/// This is a pure helper for testing; production code should use
/// [`resolve_shared_cache_dir`] which reads from the environment.
///
/// # Arguments
/// * `env_override` - Value of `LUCHTA_SHARED_CACHE_DIR` env var, if set.
///   Empty string is treated as `None`.
/// * `platform_cache_dir` - Result of `dirs::cache_dir()`, if available.
///
/// # Resolution order
/// 1. `env_override` if `Some(non_empty)`
/// 2. `platform_cache_dir` joined with `luchta` if `Some`
/// 3. Fallback: `/tmp/luchta-cache`
pub(crate) fn resolve_shared_cache_dir_from(
    env_override: Option<String>,
    platform_cache_dir: Option<PathBuf>,
) -> PathBuf {
    // Check for environment override (empty string treated as None)
    if let Some(path) = env_override {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }

    // Use standard cache directory
    if let Some(cache_dir) = platform_cache_dir {
        return cache_dir.join(APP_DIR_NAME);
    }

    // Fallback: use /tmp/luchta-cache if system cache dir unavailable.
    // This is a stable path that works on Unix systems.
    // For Windows this path may not be ideal, but dirs::cache_dir() should
    // always succeed on Windows.
    PathBuf::from("/tmp/luchta-cache")
}

/// Resolve the shared cache root directory.
///
/// Resolution order:
/// 1. `LUCHTA_SHARED_CACHE_DIR` environment variable (if set and non-empty)
/// 2. `dirs::cache_dir()` joined with `luchta`
/// 3. Fallback: `/tmp/luchta-cache` (used when system cache dir unavailable)
///
/// This function never panics. If no cache directory can be determined,
/// it falls back to a sensible temp directory.
pub fn resolve_shared_cache_dir() -> PathBuf {
    let env_override = env::var(SHARED_CACHE_DIR_ENV).ok();
    // Treat empty string as None
    let env_override = env_override.filter(|s| !s.is_empty());
    resolve_shared_cache_dir_from(env_override, dirs::cache_dir())
}

/// Open and initialize the shared cache paths.
///
/// Creates the cache directory structure if it doesn't exist:
/// - `root/` - main cache directory
/// - `root/blobs/` - output archives, sharded as `ab/cd/<hash>.tar.zst`
/// - `root/cache-files/` - cache-file archives, sharded like `blobs/`
/// - `root/snapshots/` - snapshot storage
/// - `root/entries/` - per-entry meta, sharded as `ab/cd/<key>.postcard`
///
/// Shard directories below the family roots are created on demand by the
/// writers.
///
/// # Errors
///
/// Returns an error if directory creation fails due to permissions or
/// filesystem issues.
pub fn open_shared_paths(root: &Path) -> io::Result<SharedCachePaths> {
    let blobs_dir = root.join(BLOBS_DIR_NAME);
    let cache_files_dir = root.join(CACHE_FILES_DIR_NAME);
    let snapshots_dir = root.join(SNAPSHOTS_DIR_NAME);
    let entries_dir = root.join(ENTRIES_DIR_NAME);

    // Create all directories (mkdir -p)
    fs::create_dir_all(root)?;
    fs::create_dir_all(&blobs_dir)?;
    fs::create_dir_all(&cache_files_dir)?;
    fs::create_dir_all(&snapshots_dir)?;
    fs::create_dir_all(&entries_dir)?;

    Ok(SharedCachePaths {
        root: root.to_path_buf(),
        blobs_dir,
        cache_files_dir,
        snapshots_dir,
        entries_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    // Tests for the pure helper function - no env mutation needed

    #[test]
    fn resolve_from_env_override_non_empty_used() {
        let expected = PathBuf::from("/custom/cache/path");
        let actual = resolve_shared_cache_dir_from(Some(expected.to_string_lossy().into()), None);
        assert_eq!(actual, expected);
    }

    #[test]
    fn resolve_from_env_override_empty_string_ignored() {
        // Empty string treated as None -> fall back to platform_cache_dir
        let cache_dir = PathBuf::from("/home/user/.cache");
        let actual = resolve_shared_cache_dir_from(Some(String::new()), Some(cache_dir.clone()));
        assert_eq!(actual, cache_dir.join("luchta"));
    }

    #[test]
    fn resolve_from_env_override_none_uses_cache_dir() {
        let cache_dir = PathBuf::from("/home/user/.cache");
        let actual = resolve_shared_cache_dir_from(None, Some(cache_dir.clone()));
        assert_eq!(actual, cache_dir.join("luchta"));
    }

    #[test]
    fn resolve_from_no_env_no_cache_dir_falls_back() {
        let actual = resolve_shared_cache_dir_from(None, None);
        assert_eq!(actual, PathBuf::from("/tmp/luchta-cache"));
    }

    #[test]
    fn open_shared_paths_creates_directories() {
        let temp_dir = tempdir().expect("failed to create temp dir");
        let root = temp_dir.path().join("test-cache");

        // Directories should not exist yet
        assert!(!root.exists());

        let paths = open_shared_paths(&root).expect("failed to open paths");

        // Verify paths
        assert_eq!(paths.root, root);
        assert_eq!(paths.blobs_dir, root.join(BLOBS_DIR_NAME));
        assert_eq!(paths.cache_files_dir, root.join(CACHE_FILES_DIR_NAME));
        assert_eq!(paths.snapshots_dir, root.join(SNAPSHOTS_DIR_NAME));
        assert_eq!(paths.entries_dir, root.join(ENTRIES_DIR_NAME));

        // Verify directories were created
        assert!(root.exists());
        assert!(paths.blobs_dir.exists());
        assert!(paths.cache_files_dir.exists());
        assert!(paths.snapshots_dir.exists());
        assert!(paths.entries_dir.exists());
    }

    #[test]
    fn open_shared_paths_idempotent() {
        let temp_dir = tempdir().expect("failed to create temp dir");
        let root = temp_dir.path().join("test-cache-idempotent");

        // Create twice
        let paths1 = open_shared_paths(&root).expect("first open failed");
        let paths2 = open_shared_paths(&root).expect("second open failed");

        // Should be equivalent
        assert_eq!(paths1.root, paths2.root);
        assert_eq!(paths1.blobs_dir, paths2.blobs_dir);
        assert_eq!(paths1.cache_files_dir, paths2.cache_files_dir);
        assert_eq!(paths1.snapshots_dir, paths2.snapshots_dir);
    }

    #[test]
    fn sharded_key_nests_hash_under_two_prefix_levels() {
        let hash = [0xab; 32];
        let hex = blake3::Hash::from(hash).to_hex();

        assert_eq!(
            sharded_key(&hash, ARCHIVE_FILE_EXTENSION),
            format!("ab/ab/{hex}.tar.zst")
        );

        let mut mixed = [0; 32];
        mixed[0] = 0x01;
        mixed[1] = 0xf2;
        let mixed_hex = blake3::Hash::from(mixed).to_hex();
        assert_eq!(
            sharded_key(&mixed, "postcard"),
            format!("01/f2/{mixed_hex}.postcard")
        );
    }

    #[test]
    fn sharded_path_matches_sharded_key_under_family_dir() {
        let family = PathBuf::from("cache").join(BLOBS_DIR_NAME);
        let mut hash = [0; 32];
        hash[0] = 0x12;
        hash[1] = 0x34;
        let hex = blake3::Hash::from(hash).to_hex();

        assert_eq!(
            sharded_path(&family, &hash, ARCHIVE_FILE_EXTENSION),
            family.join("12").join("34").join(format!("{hex}.tar.zst"))
        );
    }

    #[test]
    fn shard_dir_names_are_two_lowercase_hex_digits() {
        assert!(is_shard_dir_name("0a"));
        assert!(is_shard_dir_name("ff"));
        assert!(!is_shard_dir_name("FF"));
        assert!(!is_shard_dir_name(""));
        assert!(!is_shard_dir_name("a"));
        assert!(!is_shard_dir_name("0"));
        assert!(!is_shard_dir_name("abc"));
        assert!(!is_shard_dir_name("g0"));
        assert!(!is_shard_dir_name("remote-pull-x"));
    }
}
