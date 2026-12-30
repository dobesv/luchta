//! The root manifest fields `resolutions` reads, and which Yarn reads them.

use std::path::Path;

use luchta_lockfiles::LockfileFormat;
use serde::Deserialize;

use crate::ManifestSource;

#[derive(Debug, Default, Deserialize)]
pub(super) struct RootManifest {
    #[serde(default)]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) resolutions: OrderedEntries,
    #[serde(default, rename = "packageManager")]
    pub(super) package_manager: Option<String>,
}

/// How much of `yarn.lock` to read looking for Berry's `__metadata` block,
/// which follows at most a short comment header.
const LOCKFILE_SNIFF_BYTES: u64 = 4096;

/// The key that opens a Berry lockfile's metadata block.
const LOCKFILE_MARKER: &[u8] = b"__metadata:";

/// Which Yarn reads the `resolutions`. They disagree on `**/name`: Yarn 1
/// applies it at any depth, Yarn Berry ignores it (YN0057), so a later
/// plain `name` entry wins there.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    /// Also the answer when nothing says which Yarn is in use.
    #[default]
    Classic,
    Berry,
}

impl Dialect {
    /// Reads the major version from `packageManager`, falling back to the
    /// lockfile format: Berry lockfiles open with a `__metadata` block. With
    /// neither, assumes Yarn 1: an installed Berry project always has that
    /// block, and without `packageManager` a global or Corepack `yarn` runs
    /// 1.x. Don't merge the dialects instead: entries are first-match-wins
    /// and an outside match removes edges, so accepting patterns one Yarn
    /// ignores is not the safe side.
    ///
    /// A lockfile the caller supplied stands in for the one in `source`.
    /// [`Dialect::without_sniffing`] makes the same choice from known facts.
    pub(super) fn detect(
        root: &Path,
        package_manager: Option<&str>,
        lockfile: Option<LockfileFormat>,
        source: &dyn ManifestSource,
    ) -> Self {
        Self::without_sniffing(package_manager, lockfile)
            .unwrap_or_else(|| Self::sniff(root, source))
    }

    /// The dialect the start of `<root>/yarn.lock` shows.
    fn sniff(root: &Path, source: &dyn ManifestSource) -> Self {
        // Bytes, not a string: the prefix can end inside a multibyte
        // character.
        source
            .read_prefix(&root.join("yarn.lock"), LOCKFILE_SNIFF_BYTES)
            .map_or(Self::Classic, |head| Self::sniff_text(&head))
    }

    /// The dialect the start of a `yarn.lock` shows, given its content or
    /// any prefix at least [`LOCKFILE_SNIFF_BYTES`] long.
    pub(super) fn sniff_text(lockfile: &[u8]) -> Self {
        let limit = usize::try_from(LOCKFILE_SNIFF_BYTES).unwrap_or(usize::MAX);
        lockfile[..lockfile.len().min(limit)]
            .windows(LOCKFILE_MARKER.len())
            .find(|window| *window == LOCKFILE_MARKER)
            .map_or(Self::Classic, |_| Self::Berry)
    }

    /// The dialect `packageManager` names, else the one that writes
    /// `lockfile`'s format, or `None` when neither says.
    pub(super) fn without_sniffing(
        package_manager: Option<&str>,
        lockfile: Option<LockfileFormat>,
    ) -> Option<Self> {
        if let Some(version) = package_manager.and_then(|pm| pm.strip_prefix("yarn@")) {
            return Some(if version.starts_with("1.") {
                Self::Classic
            } else {
                Self::Berry
            });
        }
        lockfile.map(|format| match format {
            LockfileFormat::Yarn1 => Self::Classic,
            LockfileFormat::YarnBerry => Self::Berry,
        })
    }
}

/// A JSON object's string-valued entries in document order. `HashMap` would
/// lose the order Yarn uses to pick between overlapping `resolutions`. A
/// repeated key keeps its first position and its last value, as
/// `JSON.parse` does (checked with Yarn 1.22.22).
#[derive(Debug, Default)]
pub(super) struct OrderedEntries(pub(super) Vec<(String, String)>);

impl<'de> Deserialize<'de> for OrderedEntries {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(OrderedEntriesVisitor)
    }
}

struct OrderedEntriesVisitor;

impl<'de> serde::de::Visitor<'de> for OrderedEntriesVisitor {
    type Value = OrderedEntries;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries: Vec<(String, Option<String>)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, serde_json::Value>()? {
            // A later non-string value still replaces an earlier string one.
            let value = match value {
                serde_json::Value::String(value) => Some(value),
                _ => None,
            };
            match entries.iter_mut().find(|(existing, _)| *existing == key) {
                Some(entry) => entry.1 = value,
                None => entries.push((key, value)),
            }
        }
        Ok(OrderedEntries(
            entries
                .into_iter()
                .filter_map(|(key, value)| Some((key, value?)))
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use luchta_lockfiles::LockfileFormat;

    use super::Dialect;
    use crate::FileSystemManifests;

    #[test]
    fn dialect_follows_package_manager_then_lockfile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_eq!(
            Dialect::detect(root, Some("yarn@4.14.1"), None, &FileSystemManifests),
            Dialect::Berry
        );
        assert_eq!(
            Dialect::detect(root, Some("yarn@1.22.22"), None, &FileSystemManifests),
            Dialect::Classic
        );
        assert_eq!(
            Dialect::detect(root, None, None, &FileSystemManifests),
            Dialect::Classic
        );
        std::fs::write(
            root.join("yarn.lock"),
            "# generated\n\n__metadata:\n  version: 8\n",
        )
        .expect("write lockfile");
        assert_eq!(
            Dialect::detect(root, None, None, &FileSystemManifests),
            Dialect::Berry
        );
        // `packageManager` wins over the lockfile format.
        assert_eq!(
            Dialect::detect(root, Some("yarn@1.22.22"), None, &FileSystemManifests),
            Dialect::Classic
        );
        // A non-Yarn `packageManager` says nothing; the lockfile decides.
        assert_eq!(
            Dialect::detect(root, Some("pnpm@9"), None, &FileSystemManifests),
            Dialect::Berry
        );
        assert_eq!(
            Dialect::detect(
                Path::new("/nonexistent"),
                Some("pnpm@9"),
                None,
                &FileSystemManifests
            ),
            Dialect::Classic
        );
    }

    /// A supplied lockfile picks the dialect when `packageManager` doesn't,
    /// and the on-disk sniff reads bytes, so a 4096-byte prefix that ends
    /// inside a multibyte character still finds the marker.
    #[test]
    fn dialect_reads_supplied_lockfile_and_raw_lockfile_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_eq!(
            Dialect::detect(
                root,
                None,
                Some(LockfileFormat::YarnBerry),
                &FileSystemManifests
            ),
            Dialect::Berry
        );
        assert_eq!(
            Dialect::detect(
                root,
                None,
                Some(LockfileFormat::Yarn1),
                &FileSystemManifests
            ),
            Dialect::Classic
        );
        assert_eq!(
            Dialect::detect(
                root,
                Some("yarn@1.22.22"),
                Some(LockfileFormat::YarnBerry),
                &FileSystemManifests
            ),
            Dialect::Classic
        );

        let mut lockfile = "# generated\n\n__metadata:\n  version: 8\n\n#".to_string();
        // A three-byte character starting at byte 4095 straddles the cut.
        lockfile.push_str(&" ".repeat(4095 - lockfile.len()));
        lockfile.push_str("\u{2603}\n");
        assert!(!lockfile.is_char_boundary(4096));
        std::fs::write(root.join("yarn.lock"), lockfile).expect("write lockfile");
        assert_eq!(
            Dialect::detect(root, None, None, &FileSystemManifests),
            Dialect::Berry
        );
    }
}
