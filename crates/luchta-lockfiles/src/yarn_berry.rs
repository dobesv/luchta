use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{Lockfile, LockfileError, LockfileFormat, Package};

#[derive(Debug, Clone, PartialEq, Eq)]
struct YarnBerryEntry {
    version: String,
    lock_identity: String,
    resolution: Option<String>,
    dependencies: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct YarnBerryMetadata {
    version: u64,
    #[serde(rename = "cacheKey")]
    cache_key: serde_norway::Value,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct YarnBerryRawEntry {
    version: String,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    checksum: Option<String>,
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct YarnBerryLockfile {
    entries_by_descriptor: BTreeMap<String, YarnBerryEntry>,
}

impl YarnBerryLockfile {
    pub fn parse(content: &str) -> Result<Self, LockfileError> {
        let document = serde_norway::from_str::<serde_norway::Mapping>(content)
            .map_err(|error| LockfileError::Parse(error.to_string()))?;

        let metadata_value = document
            .get(serde_norway::Value::String("__metadata".to_string()))
            .ok_or_else(|| LockfileError::Parse("missing __metadata block".to_string()))?
            .clone();
        let _: YarnBerryMetadata = serde_norway::from_value(metadata_value)
            .map_err(|error| LockfileError::Parse(error.to_string()))?;

        let mut entries_by_descriptor = BTreeMap::new();

        for (key, value) in document {
            let serde_norway::Value::String(key) = key else {
                return Err(LockfileError::Parse(
                    "unexpected non-string key in Yarn Berry lockfile".to_string(),
                ));
            };

            if key == "__metadata" {
                continue;
            }

            let entry: YarnBerryRawEntry = serde_norway::from_value(value)
                .map_err(|error| LockfileError::Parse(error.to_string()))?;
            let mut lock_identity = entry.version.clone();
            if let Some(resolution) = &entry.resolution {
                lock_identity.push_str(&format!(" resolution={resolution}"));
            }
            if let Some(checksum) = entry.checksum {
                lock_identity.push_str(&format!(" checksum={checksum}"));
            }
            let normalized_entry = YarnBerryEntry {
                version: entry.version,
                lock_identity,
                resolution: entry.resolution,
                dependencies: entry.dependencies,
            };

            for descriptor in key.split(", ") {
                entries_by_descriptor.insert(descriptor.to_string(), normalized_entry.clone());
            }
        }

        Ok(Self {
            entries_by_descriptor,
        })
    }

    /// Finds the key of a path dependency (`file:`, `portal:`, `link:`),
    /// which Berry binds to the locator of the package that declared it:
    /// `left-pad@file:./vendor/left-pad.tgz::locator=root%40workspace%3A.`.
    /// Berry lists a package's own path dependencies in that bound form, so
    /// an unbound one reaching here is normally a root `resolutions`
    /// replacement, and those are bound to the root workspace. Prefer the
    /// root's locator (`<name>@workspace:.`, whatever the root is called,
    /// including Berry's `root-workspace-<hash>` for an unnamed root). Without
    /// one, accept a single bound key and give up when several workspaces
    /// declare the same path, so the caller falls back to the declared range.
    fn bound_descriptor(&self, name: &str, version: &str) -> Option<String> {
        let prefix = bound_prefix(name, version)?;
        pick_bound_key(&prefix, self.keys_with_prefix(&prefix))
    }

    fn keys_with_prefix(&self, prefix: &str) -> Vec<&String> {
        self.entries_by_descriptor
            .range(prefix.to_string()..)
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(prefix))
            .collect()
    }

    fn candidate_keys(name: &str, version: &str) -> Vec<String> {
        let mut candidates = Vec::with_capacity(2);

        if version.contains(':') {
            candidates.push(format!("{name}@{version}"));
        } else {
            candidates.push(format!("{name}@npm:{version}"));
            candidates.push(format!("{name}@{version}"));
        }

        candidates
    }
}

/// `name@version::`, the start of the keys Berry binds an unbound path
/// dependency to; `None` for other protocols or an already-bound range.
fn bound_prefix(name: &str, version: &str) -> Option<String> {
    let is_path = ["file:", "portal:", "link:"]
        .iter()
        .any(|protocol| version.starts_with(protocol));
    (is_path && !version.contains("::")).then(|| format!("{name}@{version}::"))
}

/// The root-bound key among `keys`, else the only one.
fn pick_bound_key(prefix: &str, keys: Vec<&String>) -> Option<String> {
    let bound_to_root = |key: &&&String| {
        key[prefix.len()..]
            .split('&')
            .any(|param| param.starts_with("locator=") && param.ends_with("%40workspace%3A."))
    };
    match keys.iter().find(bound_to_root) {
        Some(root) => Some((**root).clone()),
        None if keys.len() == 1 => Some(keys[0].clone()),
        None => None,
    }
}

impl Lockfile for YarnBerryLockfile {
    fn format(&self) -> LockfileFormat {
        LockfileFormat::YarnBerry
    }

    fn resolve_package(
        &self,
        _workspace_path: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<Package>, LockfileError> {
        let key = Self::candidate_keys(name, version)
            .into_iter()
            .find(|key| self.entries_by_descriptor.contains_key(key))
            .or_else(|| self.bound_descriptor(name, version));
        Ok(key.and_then(|key| {
            self.entries_by_descriptor.get(&key).map(|entry| Package {
                version: entry.version.clone(),
                lock_identity: entry.lock_identity.clone(),
                key,
            })
        }))
    }

    /// Returns dependency map with raw Berry range strings intact, including
    /// protocol prefixes such as `npm:`. That preserves round-tripping because
    /// each returned value can be passed back into `resolve_package` directly.
    fn all_dependencies(&self, key: &str) -> Result<BTreeMap<String, String>, LockfileError> {
        self.entries_by_descriptor
            .get(key)
            .map(|entry| entry.dependencies.clone())
            .ok_or_else(|| LockfileError::InvalidPackageReference(key.to_string()))
    }

    /// Reads the workspace path out of a `name@workspace:<path>` resolution.
    fn workspace_path(&self, key: &str) -> Result<Option<String>, LockfileError> {
        Ok(self
            .resolution(key)?
            .as_deref()
            .and_then(workspace_path_from_resolution)
            .map(str::to_string))
    }

    fn resolution(&self, key: &str) -> Result<Option<String>, LockfileError> {
        self.entries_by_descriptor
            .get(key)
            .map(|entry| entry.resolution.clone())
            .ok_or_else(|| LockfileError::InvalidPackageReference(key.to_string()))
    }
}

/// Returns `<path>` from a `name@workspace:<path>` locator. The name ends at
/// the first `@` after its first byte (a scoped name's leading `@` isn't the
/// separator), and only a reference that starts with `workspace:` counts: a
/// tarball URL can contain `@workspace:` further in.
fn workspace_path_from_resolution(resolution: &str) -> Option<&str> {
    let separator = resolution.get(1..)?.find('@')? + 1;
    resolution[separator + 1..].strip_prefix("workspace:")
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::{parse_lockfile, EdgeOverride};

    const FIXTURE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"chalk@npm:^4.1.2":
  version: 4.1.2
  resolution: "chalk@npm:4.1.2"
  dependencies:
    ansi-styles: "npm:^4.1.0"
    supports-color: "npm:^7.1.0"
  checksum: 10/abc123
  languageName: node
  linkType: hard

"@babel/core@npm:^7.0.0, @babel/core@npm:^7.22.0":
  version: 7.23.0
  resolution: "@babel/core@npm:7.23.0"
  dependencies:
    "@babel/types": "npm:^7.23.0"
  languageName: node
  linkType: hard

"my-app@workspace:.":
  version: 0.0.0-use.local
  resolution: "my-app@workspace:."
  dependencies:
    chalk: "npm:^4.1.2"
  languageName: node
  linkType: soft
"#;

    const YARN1_FIXTURE: &str = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

chalk@^4.1.2:
  version "4.1.2"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-4.1.2.tgz#aac4e2b7734a740867aeb16bf02aad556a1e7a01"
  integrity sha512-oKnbhFyRIXAVdJ5D5dQvDFi1Cdm42Hcps225y7sY9qsK0kGugHgdGXN53BJ38qRAjPR9U1FVLtZL1NVr7Di5LA==
"#;

    #[test]
    fn parses_realistic_yarn_berry_fixture() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        assert!(lockfile
            .entries_by_descriptor
            .contains_key("chalk@npm:^4.1.2"));
        assert!(lockfile
            .entries_by_descriptor
            .contains_key("@babel/core@npm:^7.0.0"));
        assert!(lockfile
            .entries_by_descriptor
            .contains_key("@babel/core@npm:^7.22.0"));
    }

    #[test]
    fn resolves_known_package() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        let package = lockfile
            .resolve_package("packages/app", "chalk", "^4.1.2")
            .expect("resolution should succeed")
            .expect("package should exist");

        assert_eq!(package.key, "chalk@npm:^4.1.2");
        assert_eq!(package.version, "4.1.2");
        assert_eq!(
            package.lock_identity,
            "4.1.2 resolution=chalk@npm:4.1.2 checksum=10/abc123"
        );
    }

    #[test]
    fn resolves_scoped_package() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        let package = lockfile
            .resolve_package("packages/app", "@babel/core", "^7.0.0")
            .expect("resolution should succeed")
            .expect("package should exist");

        assert_eq!(package.key, "@babel/core@npm:^7.0.0");
        assert_eq!(package.version, "7.23.0");
    }

    #[test]
    fn resolves_descriptor_from_joined_key() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        let package = lockfile
            .resolve_package("packages/app", "@babel/core", "^7.22.0")
            .expect("resolution should succeed")
            .expect("package should exist");

        assert_eq!(package.key, "@babel/core@npm:^7.22.0");
        assert_eq!(package.version, "7.23.0");
    }

    #[test]
    fn returns_direct_dependencies_for_entry() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        let dependencies = lockfile
            .all_dependencies("chalk@npm:^4.1.2")
            .expect("dependency lookup should succeed");

        assert_eq!(
            dependencies,
            BTreeMap::from([
                ("ansi-styles".to_string(), "npm:^4.1.0".to_string()),
                ("supports-color".to_string(), "npm:^7.1.0".to_string()),
            ])
        );
    }

    /// Lockfile Yarn 4.14.1 wrote for `hf: npm:has-flag@^4` and
    /// `hf1: npm:has-flag@^1` next to a local `has-flag@1.0.0` workspace:
    /// only the range the workspace satisfies links it.
    #[test]
    fn resolves_outside_workspaces_follows_alias_resolution() {
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 9
  cacheKey: 10c0

"has-flag@workspace:packages/fork, hf1@npm:has-flag@^1":
  version: 0.0.0-use.local
  resolution: "has-flag@workspace:packages/fork"

"hf@npm:has-flag@^4":
  version: 4.0.0
  resolution: "has-flag@npm:4.0.0"
"#,
        )
        .expect("fixture should parse");

        assert!(lockfile.resolves_outside_workspaces("", "hf", "npm:has-flag@^4"));
        assert!(!lockfile.resolves_outside_workspaces("", "hf1", "npm:has-flag@^1"));
        assert!(!lockfile.resolves_outside_workspaces("", "hf2", "npm:has-flag@^2"));
    }

    #[test]
    fn workspace_path_reads_workspace_resolutions() {
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 10
  cacheKey: 10c0

"@example/fork@workspace:packages/fork, upstream@npm:@example/fork@1.0.0":
  version: 0.0.0-use.local
  resolution: "@example/fork@workspace:packages/fork"
  languageName: unknown
  linkType: soft

"chalk@npm:^4.1.2":
  version: 4.1.2
  resolution: "chalk@npm:4.1.2"
"#,
        )
        .expect("fixture should parse");

        let workspace_path = |key: &str| lockfile.workspace_path(key).expect("known key");
        assert_eq!(
            workspace_path("upstream@npm:@example/fork@1.0.0").as_deref(),
            Some("packages/fork")
        );
        assert_eq!(workspace_path("chalk@npm:^4.1.2"), None);
        assert!(matches!(
            lockfile.workspace_path("missing@npm:^1.0.0"),
            Err(LockfileError::InvalidPackageReference(_))
        ));
        assert_eq!(
            lockfile
                .resolution("upstream@npm:@example/fork@1.0.0")
                .expect("known key")
                .as_deref(),
            Some("@example/fork@workspace:packages/fork")
        );
        assert_eq!(
            lockfile
                .resolution("chalk@npm:^4.1.2")
                .expect("known key")
                .as_deref(),
            Some("chalk@npm:4.1.2")
        );
    }

    #[test]
    fn workspace_path_handles_root_workspace_and_missing_resolution() {
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 10
  cacheKey: 10c0

"repo@workspace:.":
  version: 0.0.0-use.local
  resolution: "repo@workspace:."
  languageName: unknown
  linkType: soft

"bare@npm:^1.0.0":
  version: 1.0.0
"#,
        )
        .expect("fixture should parse");

        assert_eq!(
            lockfile
                .workspace_path("repo@workspace:.")
                .expect("known key")
                .as_deref(),
            Some(".")
        );
        assert_eq!(
            lockfile
                .workspace_path("bare@npm:^1.0.0")
                .expect("known key"),
            None
        );
    }

    #[test]
    fn resolves_bound_file_descriptor_without_its_locator() {
        // Shaped like Yarn 4.14.1's entry for root
        // `resolutions: { "left-pad": "file:./vendor/left-pad.tgz" }`.
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 9
  cacheKey: 10c0

"left-pad@file:./vendor/left-pad.tgz::locator=root%40workspace%3A.":
  version: 1.3.0
  resolution: "left-pad@file:./vendor/left-pad.tgz#./vendor/left-pad.tgz::hash=1a80ad&locator=root%40workspace%3A."
  checksum: 10c0/leftpad

"left-pad@file:./vendor/left-pad.tgz-old::locator=root%40workspace%3A.":
  version: 1.0.0
  resolution: "left-pad@file:./vendor/left-pad.tgz-old#./vendor/left-pad.tgz-old::hash=000000&locator=root%40workspace%3A."
"#,
        )
        .expect("parse");
        let package = lockfile
            .resolve_package("", "left-pad", "file:./vendor/left-pad.tgz")
            .expect("resolve")
            .expect("bound entry found");
        assert_eq!(package.version, "1.3.0");
        assert!(package.lock_identity.contains("checksum=10c0/leftpad"));
        assert!(lockfile
            .resolve_package("", "left-pad", "file:./vendor/left")
            .expect("resolve")
            .is_none());
        assert!(lockfile
            .resolve_package("", "left-pad", "^1.0.0")
            .expect("resolve")
            .is_none());
    }

    fn version_of(lockfile: &YarnBerryLockfile, range: &str) -> Option<String> {
        lockfile
            .resolve_package("", "left-pad", range)
            .expect("resolve")
            .map(|package| package.version)
    }

    #[test]
    fn bound_descriptor_prefers_the_root_locator() {
        // `@scope/app` sorts before the root's locator, so first-match would
        // pick the workspace's copy.
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 9
  cacheKey: 10c0

"left-pad@file:./vendor/left-pad.tgz::locator=%40scope%2Fapp%40workspace%3Apackages%2Fapp":
  version: 1.0.0
  resolution: "left-pad@file:./vendor/left-pad.tgz#./vendor/left-pad.tgz::hash=000000&locator=%40scope%2Fapp%40workspace%3Apackages%2Fapp"

"left-pad@file:./vendor/left-pad.tgz::locator=root-workspace-0b6124%40workspace%3A.":
  version: 1.3.0
  resolution: "left-pad@file:./vendor/left-pad.tgz#./vendor/left-pad.tgz::hash=1a80ad&locator=root-workspace-0b6124%40workspace%3A."

"left-pad@file:./vendor/shared.tgz::locator=a%40workspace%3Apackages%2Fa":
  version: 2.0.0
  resolution: "left-pad@file:./vendor/shared.tgz#./vendor/shared.tgz::hash=aaaaaa&locator=a%40workspace%3Apackages%2Fa"

"left-pad@file:./vendor/shared.tgz::locator=b%40workspace%3Apackages%2Fb":
  version: 2.1.0
  resolution: "left-pad@file:./vendor/shared.tgz#./vendor/shared.tgz::hash=bbbbbb&locator=b%40workspace%3Apackages%2Fb"

"left-pad@file:./vendor/single.tgz::locator=a%40workspace%3Apackages%2Fa":
  version: 3.0.0
  resolution: "left-pad@file:./vendor/single.tgz#./vendor/single.tgz::hash=cccccc&locator=a%40workspace%3Apackages%2Fa"

"left-pad@link:./vendor/linked::locator=root%40workspace%3A.":
  version: 0.0.0-use.local
  resolution: "left-pad@link:./vendor/linked::locator=root%40workspace%3A."

"left-pad@portal:./vendor/portal::locator=root%40workspace%3A.":
  version: 0.0.0-use.local
  resolution: "left-pad@portal:./vendor/portal::locator=root%40workspace%3A."

"left-pad@file:./vendor/twice.tgz::hash=1::locator=root%40workspace%3A.":
  version: 4.0.0
  resolution: "left-pad@file:./vendor/twice.tgz"

"left-pad@npm:1.3.0::locator=root%40workspace%3A.":
  version: 9.9.9
  resolution: "left-pad@npm:1.3.0"

"left-pad@patch:left-pad@npm:1.3.0::locator=root%40workspace%3A.":
  version: 9.9.8
  resolution: "left-pad@patch:left-pad@npm:1.3.0"
"#,
        )
        .expect("parse");

        // Root preferred over a workspace that sorts first; unnamed root ok.
        assert_eq!(
            version_of(&lockfile, "file:./vendor/left-pad.tgz").as_deref(),
            Some("1.3.0")
        );
        // Two workspaces, no root: ambiguous, so no pick.
        assert_eq!(version_of(&lockfile, "file:./vendor/shared.tgz"), None);
        // A single non-root binding is still accepted.
        assert_eq!(
            version_of(&lockfile, "file:./vendor/single.tgz").as_deref(),
            Some("3.0.0")
        );
        // `link:` and `portal:` are path protocols too.
        assert_eq!(
            version_of(&lockfile, "link:./vendor/linked").as_deref(),
            Some("0.0.0-use.local")
        );
        assert_eq!(
            version_of(&lockfile, "portal:./vendor/portal").as_deref(),
            Some("0.0.0-use.local")
        );
        // Other protocols are never matched by prefix.
        assert_eq!(version_of(&lockfile, "npm:1.3.0"), None);
        assert_eq!(version_of(&lockfile, "patch:left-pad@npm:1.3.0"), None);
        // An already-bound range must match a key exactly, never by prefix.
        assert_eq!(
            version_of(&lockfile, "file:./vendor/twice.tgz::hash=1"),
            None
        );
        assert_eq!(
            version_of(
                &lockfile,
                "file:./vendor/shared.tgz::locator=c%40workspace%3Apackages%2Fc"
            ),
            None
        );
        // Missing path: keys after the prefix belong to other paths
        // (`single.tgz` and the root-bound `link:`/`npm:` keys sort later).
        assert_eq!(version_of(&lockfile, "file:./vendor/missing.tgz"), None);
    }

    #[test]
    fn workspace_path_from_resolution_parses_locators() {
        assert_eq!(
            workspace_path_from_resolution("@example/fork@workspace:packages/fork"),
            Some("packages/fork")
        );
        assert_eq!(
            workspace_path_from_resolution("repo@workspace:."),
            Some(".")
        );
        assert_eq!(workspace_path_from_resolution("chalk@npm:4.1.2"), None);
        // Only the reference's protocol counts, not text further in.
        assert_eq!(
            workspace_path_from_resolution("ext@https://example.com/archive@workspace:ext.tgz"),
            None
        );
        assert_eq!(
            workspace_path_from_resolution("@s/ext@https://example.com/a@workspace:ext.tgz"),
            None
        );
        // The leading `@` of a scope is never the separator.
        assert_eq!(workspace_path_from_resolution("@workspace:x"), None);
        assert_eq!(workspace_path_from_resolution(""), None);
        // `.get(1..)` refuses to split inside a multi-byte first character.
        assert_eq!(workspace_path_from_resolution("é@workspace:x"), None);
    }

    #[test]
    fn missing_package_returns_none() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        let package = lockfile
            .resolve_package("packages/app", "react", "^18.2.0")
            .expect("resolution should succeed");

        assert!(package.is_none());
    }

    #[test]
    fn parse_errors_when_metadata_block_is_missing() {
        let err = YarnBerryLockfile::parse(
            r#""chalk@npm:^4.1.2":
  version: 4.1.2
  resolution: "chalk@npm:4.1.2"
"#,
        )
        .expect_err("parse should fail");

        assert!(matches!(err, LockfileError::Parse(_)));
    }

    #[test]
    fn parse_errors_when_metadata_is_malformed() {
        let err = YarnBerryLockfile::parse(
            r#"__metadata:
  version: nope

"chalk@npm:^4.1.2":
  version: 4.1.2
"#,
        )
        .expect_err("parse should fail");

        assert!(matches!(err, LockfileError::Parse(_)));
    }

    #[test]
    fn parse_errors_when_entry_schema_is_invalid() {
        let err = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 8
  cacheKey: 10

"chalk@npm:^4.1.2":
  resolution: "chalk@npm:4.1.2"
"#,
        )
        .expect_err("parse should fail");

        assert!(matches!(err, LockfileError::Parse(_)));
    }

    #[test]
    fn parse_errors_when_content_is_not_yaml() {
        let err = YarnBerryLockfile::parse(YARN1_FIXTURE).expect_err("parse should fail");

        assert!(matches!(err, LockfileError::Parse(_)));
    }

    #[test]
    fn all_dependencies_errors_for_unknown_key() {
        let lockfile = YarnBerryLockfile::parse(FIXTURE).expect("fixture should parse");

        let err = lockfile
            .all_dependencies("does-not-exist@npm:^1.0.0")
            .expect_err("lookup should fail");

        assert!(matches!(err, LockfileError::InvalidPackageReference(_)));
    }

    #[test]
    fn parse_lockfile_auto_detects_berry_fixture() {
        let lockfile = parse_lockfile(FIXTURE).expect("fixture should parse");

        let package = lockfile
            .resolve_package("packages/app", "chalk", "^4.1.2")
            .expect("resolution should succeed")
            .expect("package should exist");

        assert_eq!(package.version, "4.1.2");
    }

    #[test]
    fn parse_lockfile_auto_detects_yarn_v1_fixture() {
        let lockfile = parse_lockfile(YARN1_FIXTURE).expect("fixture should parse");

        let package = lockfile
            .resolve_package("packages/app", "chalk", "^4.1.2")
            .expect("resolution should succeed")
            .expect("package should exist");

        assert_eq!(package.version, "4.1.2");
        assert_eq!(package.key, "chalk@^4.1.2");
    }

    // Fixture for transitive dependency chain: A -> B -> C (using npm: protocol)
    const TRANSITIVE_FIXTURE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"package-a@npm:^1.0.0":
  version: 1.0.0
  resolution: "package-a@npm:1.0.0"
  dependencies:
    package-b: "npm:^2.0.0"
  languageName: node
  linkType: hard

"package-b@npm:^2.0.0":
  version: 2.0.0
  resolution: "package-b@npm:2.0.0"
  dependencies:
    package-c: "npm:^3.0.0"
  languageName: node
  linkType: hard

"package-c@npm:^3.0.0":
  version: 3.0.0
  resolution: "package-c@npm:3.0.0"
  languageName: node
  linkType: hard
"#;

    #[test]
    fn transitive_dependencies_returns_full_closure() {
        let lockfile = YarnBerryLockfile::parse(TRANSITIVE_FIXTURE).expect("fixture should parse");

        let deps = lockfile
            .transitive_dependencies("package-a@npm:^1.0.0")
            .expect("transitive lookup should succeed");

        assert_eq!(
            deps,
            BTreeSet::from([
                (
                    "package-b".to_string(),
                    "2.0.0 resolution=package-b@npm:2.0.0".to_string()
                ),
                (
                    "package-c".to_string(),
                    "3.0.0 resolution=package-c@npm:3.0.0".to_string()
                ),
            ])
        );
    }

    // Fixture for cycle detection: A -> B -> A (using npm: protocol)
    const CYCLE_FIXTURE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"package-a@npm:^1.0.0":
  version: 1.0.0
  resolution: "package-a@npm:1.0.0"
  dependencies:
    package-b: "npm:^2.0.0"
  languageName: node
  linkType: hard

"package-b@npm:^2.0.0":
  version: 2.0.0
  resolution: "package-b@npm:2.0.0"
  dependencies:
    package-a: "npm:^1.0.0"
  languageName: node
  linkType: hard
"#;

    #[test]
    fn transitive_dependencies_handles_cycle() {
        let lockfile = YarnBerryLockfile::parse(CYCLE_FIXTURE).expect("fixture should parse");

        let deps = lockfile
            .transitive_dependencies("package-a@npm:^1.0.0")
            .expect("transitive lookup should succeed");

        assert_eq!(
            deps,
            BTreeSet::from([
                (
                    "package-a".to_string(),
                    "1.0.0 resolution=package-a@npm:1.0.0".to_string()
                ),
                (
                    "package-b".to_string(),
                    "2.0.0 resolution=package-b@npm:2.0.0".to_string()
                ),
            ])
        );
    }

    #[test]
    fn transitive_dependencies_deterministic() {
        let lockfile = YarnBerryLockfile::parse(TRANSITIVE_FIXTURE).expect("fixture should parse");

        let deps1 = lockfile
            .transitive_dependencies("package-a@npm:^1.0.0")
            .expect("transitive lookup should succeed");
        let deps2 = lockfile
            .transitive_dependencies("package-a@npm:^1.0.0")
            .expect("transitive lookup should succeed");

        assert_eq!(deps1, deps2);
    }

    const PATCH_FIXTURE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"my-app@workspace:.":
  version: 0.0.0-use.local
  resolution: "my-app@workspace:."
  dependencies:
    left-pad: "patch:left-pad@npm%3A1.3.0#./.yarn/patches/left-pad.patch"

"left-pad@patch:left-pad@npm%3A1.3.0#./.yarn/patches/left-pad.patch":
  version: 1.3.0
  resolution: "left-pad@patch:left-pad@npm%3A1.3.0#./.yarn/patches/left-pad.patch::version=1.3.0&hash=abc123"
  checksum: 10/abc123
"#;

    fn assert_patch_identity_change(changed: &str, expected_identity: &str) {
        let base = YarnBerryLockfile::parse(PATCH_FIXTURE).expect("fixture should parse");
        let head = YarnBerryLockfile::parse(changed).expect("fixture should parse");
        let base_deps = base
            .transitive_dependencies("my-app@workspace:.")
            .expect("transitive lookup should succeed");
        let head_deps = head
            .transitive_dependencies("my-app@workspace:.")
            .expect("transitive lookup should succeed");

        assert_eq!(base_deps.len(), 1);
        assert_ne!(base_deps, head_deps);
        assert_eq!(
            head_deps,
            BTreeSet::from([("left-pad".to_string(), expected_identity.to_string())])
        );
    }

    #[test]
    fn transitive_dependencies_detects_checksum_only_change() {
        let changed = PATCH_FIXTURE.replace("checksum: 10/abc123", "checksum: 10/def456");
        assert_patch_identity_change(
            &changed,
            "1.3.0 resolution=left-pad@patch:left-pad@npm%3A1.3.0#./.yarn/patches/left-pad.patch::version=1.3.0&hash=abc123 checksum=10/def456",
        );
    }

    #[test]
    fn transitive_dependencies_detects_patch_resolution_only_change() {
        let changed = PATCH_FIXTURE.replace("hash=abc123", "hash=def456");
        assert_patch_identity_change(
            &changed,
            "1.3.0 resolution=left-pad@patch:left-pad@npm%3A1.3.0#./.yarn/patches/left-pad.patch::version=1.3.0&hash=def456 checksum=10/abc123",
        );
    }

    #[test]
    fn lock_identity_defaults_to_version_without_extra_fields() {
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.3.0":
  version: 1.3.0
"#,
        )
        .expect("fixture should parse");
        let package = lockfile
            .resolve_package("", "left-pad", "^1.3.0")
            .expect("resolution should succeed")
            .expect("package should exist");

        assert_eq!(package.version, "1.3.0");
        assert_eq!(package.lock_identity, package.version);
    }

    #[test]
    fn resolves_outside_workspaces_is_false_for_entry_without_resolution() {
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 9
  cacheKey: 10c0

"hf@npm:has-flag@^4":
  version: 4.0.0
"#,
        )
        .expect("parse");

        assert_eq!(
            lockfile
                .resolution("hf@npm:has-flag@^4")
                .expect("resolution"),
            None
        );
        assert!(!lockfile.resolves_outside_workspaces("", "hf", "npm:has-flag@^4"));
    }

    #[test]
    fn reports_berry_format() {
        let lockfile =
            YarnBerryLockfile::parse("__metadata:\n  version: 8\n  cacheKey: 10\n").expect("parse");
        assert_eq!(lockfile.format(), LockfileFormat::YarnBerry);
    }

    /// Berry keys a replaced dependency by the replacement, so that entry
    /// wins over a leftover one for the declared range. The parent is
    /// identified by its resolution locator.
    #[test]
    fn replaced_child_tries_replacement_first() {
        let lockfile = YarnBerryLockfile::parse(
            r#"__metadata:
  version: 8
  cacheKey: 10

"parent@npm:^1.0.0":
  version: 1.0.0
  resolution: "parent@npm:1.0.0"
  dependencies:
    leaf: "npm:^1.0.0"

"leaf@npm:^1.0.0":
  version: 1.5.0
  resolution: "leaf@npm:1.5.0"
  checksum: 10/declared

"leaf@npm:2.0.0":
  version: 2.0.0
  resolution: "leaf@npm:2.0.0"
  checksum: 10/replacement
"#,
        )
        .expect("parse");
        let parent = lockfile
            .resolve_package("", "parent", "npm:^1.0.0")
            .expect("resolve")
            .expect("parent entry");
        let closure = lockfile
            .transitive_dependencies_with("parent", &parent, &|parent, name, _| {
                (parent == "parent@npm:1.0.0" && name == "leaf")
                    .then(|| EdgeOverride::Replacement("npm:2.0.0".to_string()))
            })
            .expect("closure");
        assert_eq!(
            closure,
            BTreeSet::from([(
                "leaf".to_string(),
                "2.0.0 resolution=leaf@npm:2.0.0 checksum=10/replacement".to_string()
            )])
        );
    }
}
