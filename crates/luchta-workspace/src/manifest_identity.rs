//! What a workspace package's `package.json` says to the packages that depend
//! on it, for cache keys, and whether it still says what the package graph
//! was built from.
//!
//! [`canonical_manifest_bytes`] and [`manifest_declarations`] take manifest
//! text, so the caller decides which [`crate::ManifestSource`] it comes from.

use std::{collections::BTreeMap, fmt, io};

use serde::{
    de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor},
    Deserializer,
};
use serde_json::Value;

use crate::WorkspaceError;

/// Fields common tools read from a *dependency's* manifest. The dependency
/// maps are missing on purpose: callers add what each declaration resolves
/// to, which a range alone doesn't say.
const IDENTITY_FIELDS: [&str; 16] = [
    "name",
    "type",
    "main",
    "module",
    "browser",
    "react-native",
    "exports",
    "imports",
    "types",
    "typings",
    "typesVersions",
    "sideEffects",
    "bin",
    "browserslist",
    "peerDependenciesMeta",
    // Yarn reads its `optional` flag, which lockfile entries don't show.
    "dependenciesMeta",
];

/// Fields that decide which workspace a declaration resolves to.
const RESOLUTION_FIELDS: [&str; 8] = [
    "name",
    "workspaces",
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
    "packageManager",
    "resolutions",
];

/// The [`RESOLUTION_FIELDS`] of the root manifest that discovery goes by.
const DISCOVERY_FIELDS: [&str; 2] = ["name", "workspaces"];

/// Returns the parts of a manifest that matter to packages depending on it,
/// encoded so that equal bytes mean equal content.
///
/// Covers a built-in list of fields (`name`, `exports`, `types`, `bin` and so
/// on) plus `extra_fields`, which are literal top-level names. Everything
/// else, such as `version` and `scripts`, is left out, and so are the
/// dependency maps; see [`manifest_declarations`]. The encoding is a JSON
/// object of the fields present, with top-level keys sorted. Nested keys keep
/// their order, because the order of `exports` conditions picks the winner.
///
/// Fails when `manifest` isn't a JSON object or a covered field can't be read.
// qual:api
pub fn canonical_manifest_bytes(
    manifest: &str,
    extra_fields: &[String],
) -> Result<Vec<u8>, WorkspaceError> {
    let fields = read_fields(manifest, &|field| {
        IDENTITY_FIELDS.contains(&field) || extra_fields.iter().any(|extra| extra == field)
    })?;
    serde_json::to_vec(&fields).map_err(invalid_manifest)
}

/// Which dependency map of a manifest holds a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyKind {
    /// `dependencies`
    Regular,
    /// `devDependencies`
    Dev,
    /// `optionalDependencies`
    Optional,
    /// `peerDependencies`
    Peer,
}

impl DependencyKind {
    const ALL: [Self; 4] = [Self::Regular, Self::Dev, Self::Optional, Self::Peer];

    /// The manifest field this kind is declared in.
    pub fn field(self) -> &'static str {
        match self {
            Self::Regular => "dependencies",
            Self::Dev => "devDependencies",
            Self::Optional => "optionalDependencies",
            Self::Peer => "peerDependencies",
        }
    }
}

/// One entry of a manifest's dependency maps.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManifestDeclaration {
    /// The map that holds the entry.
    pub kind: DependencyKind,
    /// The declared name, which an alias can make differ from the package it
    /// installs.
    pub name: String,
    /// The declared range or specifier.
    pub range: String,
}

/// Returns every entry of a manifest's four dependency maps, sorted.
///
/// A name declared in two maps comes back twice: no map takes precedence
/// here, unlike in [`crate::effective_dependencies`]. A map that isn't an
/// object of strings is an error, including the optional and peer maps, whose
/// values graph construction doesn't check.
// qual:api
pub fn manifest_declarations(manifest: &str) -> Result<Vec<ManifestDeclaration>, WorkspaceError> {
    let mut fields = read_fields(manifest, &|field| {
        DependencyKind::ALL.iter().any(|kind| kind.field() == field)
    })?;
    let mut declarations = Vec::new();
    for kind in DependencyKind::ALL {
        let Some(value) = fields.remove(kind.field()) else {
            continue;
        };
        let entries: BTreeMap<String, String> = serde_json::from_value(value).map_err(|error| {
            WorkspaceError::Manifest(format!("`{}` is malformed: {error}", kind.field()))
        })?;
        declarations.extend(
            entries
                .into_iter()
                .map(|(name, range)| ManifestDeclaration { kind, name, range }),
        );
    }
    Ok(declarations)
}

/// What a manifest said about dependency resolution at one moment.
#[derive(Debug)]
pub(crate) enum RecordedManifest {
    /// There was no such file.
    Missing,
    /// It couldn't be read, or not well enough to compare. Graph construction
    /// accepts some of these, such as an out-of-range number among
    /// `peerDependencies`.
    Unreadable(String),
    /// A field discovery had gone by was different when the graph read it
    /// again, so the graph mixes two versions of it. Differs from anything it's compared with.
    Inconsistent(String),
    Read(ResolutionFields),
}

/// The fields a manifest has out of those compared.
#[derive(Debug)]
pub(crate) struct ResolutionFields {
    /// [`RESOLUTION_FIELDS`] or a subset of them.
    compared: &'static [&'static str],
    fields: BTreeMap<String, Value>,
    /// The keys of `resolutions` as written: the first match wins, and
    /// comparing two JSON objects ignores their order.
    resolution_order: Vec<String>,
}

impl RecordedManifest {
    pub(crate) fn from_text(manifest: &str) -> Self {
        Self::with_fields(manifest, &RESOLUTION_FIELDS)
    }

    /// Records only what discovery goes by in the root manifest.
    pub(crate) fn for_discovery(manifest: &str) -> Self {
        Self::with_fields(manifest, &DISCOVERY_FIELDS)
    }

    fn with_fields(manifest: &str, compared: &'static [&'static str]) -> Self {
        match read_fields(manifest, &|field| compared.contains(&field)) {
            Ok(fields) => Self::Read(ResolutionFields::new(compared, fields)),
            Err(error) => Self::Unreadable(error.to_string()),
        }
    }

    pub(crate) fn from_read(read: &io::Result<String>) -> Self {
        read.as_deref()
            .map_or_else(Self::from_read_error, Self::from_text)
    }

    fn from_read_error(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            _ => Self::Unreadable(error.to_string()),
        }
    }

    /// This record of a package's manifest, unless its `name` isn't the one
    /// discovery read earlier.
    pub(crate) fn expect_name(self, discovered: &str) -> Self {
        match &self {
            Self::Read(manifest) if manifest.name() != Some(discovered) => {
                Self::Inconsistent("`name` changed while the workspace was being loaded".into())
            }
            _ => self,
        }
    }

    /// This record of the root manifest, unless it differs from `discovered`,
    /// a [`RecordedManifest::for_discovery`] record of an earlier read.
    pub(crate) fn expect_discovered(self, discovered: &Self) -> Self {
        discovered.difference(&self).map_or(self, |difference| {
            Self::Inconsistent(format!(
                "changed while the workspace was being loaded: {difference}"
            ))
        })
    }

    /// Describes how `current` differs from this record in the fields this
    /// one compares, or `None` when it doesn't. An unreadable side counts as
    /// different, since nothing shows that it isn't.
    pub(crate) fn difference(&self, current: &Self) -> Option<String> {
        match (self, current) {
            (Self::Missing, Self::Missing) => None,
            (Self::Read(recorded), Self::Read(current)) => recorded
                .changed_field(current)
                .map(|field| format!("`{field}` is different")),
            (Self::Inconsistent(reason), _) | (_, Self::Inconsistent(reason)) => {
                Some(reason.clone())
            }
            (Self::Unreadable(error), _) | (_, Self::Unreadable(error)) => {
                Some(format!("can't compare it: {error}"))
            }
            (Self::Missing, Self::Read(_)) => Some("the file was added".into()),
            (Self::Read(_), Self::Missing) => Some("the file is gone".into()),
        }
    }
}

impl ResolutionFields {
    fn new(compared: &'static [&'static str], fields: BTreeMap<String, Value>) -> Self {
        let resolution_order = fields
            .get("resolutions")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|entries| entries.keys().cloned())
            .collect();
        Self {
            compared,
            fields,
            resolution_order,
        }
    }

    fn name(&self) -> Option<&str> {
        self.fields.get("name").and_then(Value::as_str)
    }

    fn changed_field(&self, current: &Self) -> Option<&'static str> {
        self.compared.iter().copied().find(|field| {
            self.fields.get(*field) != current.fields.get(*field)
                || (*field == "resolutions" && self.resolution_order != current.resolution_order)
        })
    }
}

/// Reads the top-level fields of `manifest` that `wanted` accepts. The rest
/// are skipped without being interpreted, so odd content in a field nobody
/// asked for isn't an error. A repeated key keeps its last value, as
/// `JSON.parse` does.
fn read_fields(
    manifest: &str,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<BTreeMap<String, Value>, WorkspaceError> {
    let mut deserializer = serde_json::Deserializer::from_str(manifest);
    let fields = FieldReader { wanted }
        .deserialize(&mut deserializer)
        .map_err(invalid_manifest)?;
    deserializer.end().map_err(invalid_manifest)?;
    Ok(fields)
}

fn invalid_manifest(error: serde_json::Error) -> WorkspaceError {
    WorkspaceError::Manifest(error.to_string())
}

struct FieldReader<'a> {
    wanted: &'a dyn Fn(&str) -> bool,
}

impl<'de> DeserializeSeed<'de> for FieldReader<'_> {
    type Value = BTreeMap<String, Value>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for FieldReader<'_> {
    type Value = BTreeMap<String, Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = BTreeMap::new();
        while let Some(field) = map.next_key::<String>()? {
            if (self.wanted)(&field) {
                fields.insert(field, map.next_value()?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(fields)
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{
        canonical_manifest_bytes, manifest_declarations, DependencyKind, RecordedManifest,
        IDENTITY_FIELDS, RESOLUTION_FIELDS,
    };

    fn canonical(manifest: &str) -> Vec<u8> {
        canonical_manifest_bytes(manifest, &[]).expect("manifest is valid")
    }

    fn canonical_with(manifest: &str, extra: &[&str]) -> Vec<u8> {
        let extra: Vec<String> = extra.iter().map(ToString::to_string).collect();
        canonical_manifest_bytes(manifest, &extra).expect("manifest is valid")
    }

    fn difference(before: &str, after: &str) -> Option<String> {
        RecordedManifest::from_text(before).difference(&RecordedManifest::from_text(after))
    }

    #[test]
    fn ignored_fields_and_top_level_order_leave_bytes_equal() {
        let base = canonical(r#"{"name":"lib","exports":{".":"./a.js"}}"#);
        for same in [
            r#"{"name":"lib","version":"2.0.0","exports":{".":"./a.js"}}"#,
            r#"{"name":"lib","scripts":{"build":"x"},"exports":{".":"./a.js"}}"#,
            r#"{"name":"lib","stylelint":{"rules":{}},"exports":{".":"./a.js"}}"#,
            r#"{"exports":{".":"./a.js"},"name":"lib"}"#,
            "{\n  \"name\": \"lib\",\n  \"exports\": { \".\": \"./a.js\" }\n}\n",
            r#"{"name":"lib","exports":{".":"./a.js"},"dependencies":{"a":"1"}}"#,
        ] {
            assert_eq!(canonical(same), base, "{same}");
        }
    }

    #[test]
    fn every_identity_field_changes_bytes() {
        let bytes = |field: &str, value: &str| canonical(&format!(r#"{{"{field}":{value}}}"#));
        for field in IDENTITY_FIELDS {
            let base = bytes(field, r#""a""#);
            assert_ne!(base, bytes(field, r#""b""#), "{field}");
            assert_ne!(base, bytes(field, r#"["a"]"#), "{field}");
            assert_ne!(base, canonical("{}"), "{field}");
            assert_ne!(bytes(field, "null"), canonical("{}"), "{field}");
        }
    }

    #[test]
    fn nested_order_changes_bytes() {
        assert_ne!(
            canonical(r#"{"exports":{".":{"import":"./a.mjs","default":"./a.js"}}}"#),
            canonical(r#"{"exports":{".":{"default":"./a.js","import":"./a.mjs"}}}"#)
        );
    }

    /// Text that would look the same if values were concatenated or left
    /// unescaped.
    #[test]
    fn encoding_is_unambiguous() {
        assert_ne!(
            canonical(r#"{"main":"a","module":"b"}"#),
            canonical(r#"{"main":"a\",\"module\":\"b"}"#)
        );
        assert_ne!(
            canonical(r#"{"main":"ab"}"#),
            canonical(r#"{"main":"a","module":"b"}"#)
        );
    }

    #[test]
    fn extra_fields_count_only_where_present() {
        let without = r#"{"name":"lib"}"#;
        let with = r#"{"name":"lib","stylelint":{"a":1},"version":"1.0.0"}"#;
        assert_eq!(canonical_with(without, &["stylelint"]), canonical(without));
        assert_ne!(canonical_with(with, &["stylelint"]), canonical(with));
        assert_ne!(canonical_with(with, &["version"]), canonical(with));
        assert_eq!(canonical_with(with, &["name", "sass"]), canonical(with));
        assert_eq!(
            canonical_with(with, &["version", "stylelint"]),
            canonical_with(with, &["stylelint", "version", "version"])
        );
    }

    #[test]
    fn repeated_key_keeps_its_last_value() {
        assert_eq!(
            canonical(r#"{"main":"a","main":"b"}"#),
            canonical(r#"{"main":"b"}"#)
        );
    }

    #[test]
    fn unreadable_manifests_are_errors() {
        for manifest in ["", "[]", "null", "{", r#"{"name":"lib"} x"#] {
            canonical_manifest_bytes(manifest, &[]).expect_err(manifest);
            manifest_declarations(manifest).expect_err(manifest);
        }
        // A number JSON allows but `f64` can't hold matters only where read.
        assert_eq!(canonical(r#"{"config":1e999}"#), canonical("{}"));
        canonical_manifest_bytes(r#"{"exports":1e999}"#, &[]).expect_err("covered field");
    }

    #[test]
    fn declarations_cover_all_four_maps_without_precedence() {
        let declarations = manifest_declarations(
            r#"{
                "peerDependencies": {"a": "4"},
                "optionalDependencies": {"a": "3"},
                "devDependencies": {"b": "2", "a": "2"},
                "dependencies": {"a": "1"}
            }"#,
        )
        .expect("declarations");
        let found: Vec<_> = declarations
            .iter()
            .map(|found| (found.kind, found.name.as_str(), found.range.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (DependencyKind::Regular, "a", "1"),
                (DependencyKind::Dev, "a", "2"),
                (DependencyKind::Dev, "b", "2"),
                (DependencyKind::Optional, "a", "3"),
                (DependencyKind::Peer, "a", "4"),
            ]
        );
        assert_eq!(manifest_declarations("{}").expect("no maps"), []);
    }

    #[test]
    fn malformed_dependency_maps_are_errors() {
        for kind in DependencyKind::ALL {
            let field = kind.field();
            for value in [r#"{"a":1}"#, r#"["a"]"#, "null"] {
                let error = manifest_declarations(&format!(r#"{{"{field}":{value}}}"#))
                    .expect_err("malformed map");
                assert!(error.to_string().contains(field), "{error}");
            }
        }
    }

    #[test]
    fn difference_names_the_changed_resolution_field() {
        for field in RESOLUTION_FIELDS {
            let before = format!(r#"{{"{field}":{{"a":"1"}}}}"#);
            let after = format!(r#"{{"{field}":{{"a":"2"}}}}"#);
            assert_eq!(difference(&before, &before), None, "{field}");
            for changed in [after.as_str(), "{}"] {
                let found = difference(&before, changed).expect("a difference");
                assert!(found.contains(field), "{found}");
            }
        }
    }

    #[test]
    fn difference_ignores_other_fields_and_map_order() {
        let before = r#"{"name":"lib","version":"1.0.0","dependencies":{"a":"1","b":"2"}}"#;
        for same in [
            r#"{"name":"lib","version":"2.0.0","dependencies":{"a":"1","b":"2"}}"#,
            r#"{"dependencies":{"b":"2","a":"1"},"name":"lib","exports":"./x.js"}"#,
        ] {
            assert_eq!(difference(before, same), None, "{same}");
        }
    }

    #[test]
    fn difference_sees_resolutions_order() {
        assert!(difference(
            r#"{"resolutions":{"a":"1","b/a":"2"}}"#,
            r#"{"resolutions":{"b/a":"2","a":"1"}}"#
        )
        .is_some());
    }

    #[test]
    fn unreadable_manifest_never_compares_equal() {
        let broken = r#"{"peerDependencies":{"a":1e999}}"#;
        assert!(difference(broken, broken).is_some());
        assert!(difference("{}", "{").is_some());
        let denied = RecordedManifest::from_read(&Err(io::ErrorKind::PermissionDenied.into()));
        let missing = RecordedManifest::from_read(&Err(io::ErrorKind::NotFound.into()));
        assert!(denied.difference(&denied).is_some());
        assert!(denied.difference(&missing).is_some());
        assert!(missing.difference(&denied).is_some());
        assert!(missing.difference(&RecordedManifest::Missing).is_none());
        assert!(RecordedManifest::Missing
            .difference(&RecordedManifest::from_text("{}"))
            .is_some());
    }
}
