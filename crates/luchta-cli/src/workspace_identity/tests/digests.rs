//! What changes the digest of a package, and what doesn't.

use super::{berry, bindings::root_with, digest, npm, Pairs, Project, WorkspaceIdentities, ROOT};

const LIB: [(&str, &str, &str); 1] = [("packages/app", "lib", "workspace:*")];

/// `app` depends on `lib`, which has the manifest `lib` and can use `util`.
fn project(lib: &str, lockfile: &str) -> Project {
    Project::new(
        &[
            (".", ROOT),
            ("packages/app", r#"{"name":"app"}"#),
            ("packages/lib", lib),
            ("packages/util", r#"{"name":"util","version":"1.5.0"}"#),
        ],
        lockfile,
    )
}

fn lib_digest(lib: &str, lockfile: &str) -> String {
    let pairs = project(lib, lockfile).pairs(&LIB);
    digest(&pairs, "packages/lib").to_owned()
}

fn lib_with(dependencies: &str) -> String {
    format!(r#"{{"name":"lib",{dependencies}}}"#)
}

#[test]
fn entry_points_count_but_scripts_do_not() {
    let base = lib_digest(r#"{"name":"lib","exports":"./a.js"}"#, "");
    assert_ne!(base, lib_digest(r#"{"name":"lib","exports":"./b.js"}"#, ""));
    assert_eq!(
        base,
        lib_digest(
            r#"{"name":"lib","exports":"./a.js","scripts":{"build":"tsc"}}"#,
            ""
        )
    );
}

/// A release bumps versions and internal ranges across the repository, which
/// shouldn't miss every cache entry.
#[test]
fn bumping_an_internal_range_changes_no_pair() {
    let pairs = |range: &str| -> Pairs {
        let lib = lib_with(&format!(r#""dependencies":{{"util":"{range}"}}"#));
        project(&lib, "").pairs(&LIB)
    };
    assert_eq!(pairs("^1.0.0"), pairs("^1.5.0"));
    assert_eq!(pairs("^1.0.0"), pairs("workspace:*"));
}

#[test]
fn a_package_depending_on_itself_has_the_digest_it_has_without() {
    assert_eq!(
        lib_digest(&lib_with(r#""dependencies":{"lib":"workspace:*"}"#), ""),
        lib_digest(&lib_with(r#""dependencies":{}"#), "")
    );
}

#[test]
fn an_external_dependency_counts_by_what_is_installed() {
    let lib = lib_with(r#""dependencies":{"x":"^1"}"#);
    let base = lib_digest(&lib, &berry(&[npm("x", "^1", "1.0.0")]));
    assert_ne!(base, lib_digest(&lib, &berry(&[npm("x", "^1", "1.1.0")])));

    // Another range that installs the same version is the same dependency.
    let same = lib_with(r#""dependencies":{"x":"~1"}"#);
    assert_eq!(base, lib_digest(&same, &berry(&[npm("x", "~1", "1.0.0")])));
}

/// The two maps install the same two versions, so only which map each is
/// recorded under tells the manifests apart.
#[test]
fn swapping_ranges_between_two_maps_changes_the_digest() {
    let lockfile = berry(&[npm("x", "^1", "1.0.0"), npm("x", "^2", "2.0.0")]);
    let lib = |prod: &str, dev: &str| {
        lib_with(&format!(
            r#""dependencies":{{"x":"{prod}"}},"devDependencies":{{"x":"{dev}"}}"#
        ))
    };
    assert_ne!(
        lib_digest(&lib("^1", "^2"), &lockfile),
        lib_digest(&lib("^2", "^1"), &lockfile)
    );
}

#[test]
fn moving_a_dependency_to_another_map_changes_the_digest() {
    let digests: std::collections::BTreeSet<String> =
        ["dependencies", "devDependencies", "optionalDependencies"]
            .iter()
            .map(|field| lib_digest(&lib_with(&format!(r#""{field}":{{"util":"^1.0.0"}}"#)), ""))
            .collect();
    assert_eq!(digests.len(), 3);
}

/// A map that a selected dependency would shadow still counts below it.
#[test]
fn both_versions_of_one_name_count() {
    let lib = lib_with(r#""dependencies":{"x":"^1"},"devDependencies":{"x":"^2"}"#);
    let with = |one: &str, two: &str| {
        lib_digest(&lib, &berry(&[npm("x", "^1", one), npm("x", "^2", two)]))
    };
    assert_ne!(with("1.0.0", "2.0.0"), with("1.1.0", "2.0.0"));
    assert_ne!(with("1.0.0", "2.0.0"), with("1.0.0", "2.1.0"));
}

/// Without an installed version the declared range is all there is to go by.
#[test]
fn an_unresolved_dependency_counts_by_its_range() {
    let lib = |range: &str| lib_with(&format!(r#""dependencies":{{"x":"{range}"}}"#));
    let unrelated = berry(&[npm("y", "^1", "1.0.0")]);
    for lockfile in ["", &unrelated] {
        assert_ne!(
            lib_digest(&lib("^1"), lockfile),
            lib_digest(&lib("^2"), lockfile)
        );
        assert_ne!(
            lib_digest(&lib("^1"), lockfile),
            lib_digest(&lib("^1"), &berry(&[npm("x", "^1", "1.0.0")])),
            "installing it is a change"
        );
    }
}

/// The consumer provides an external peer, so the lockfile entry its range
/// happens to match isn't what `lib` gets.
#[test]
fn an_external_peer_counts_by_its_range_alone() {
    let lib = |range: &str| lib_with(&format!(r#""peerDependencies":{{"x":"{range}"}}"#));
    let lockfile = |version: &str| berry(&[npm("x", "^1", version)]);
    let base = lib_digest(&lib("^1"), &lockfile("1.0.0"));
    assert_eq!(base, lib_digest(&lib("^1"), &lockfile("1.1.0")));
    assert_ne!(base, lib_digest(&lib("^2"), &lockfile("1.0.0")));
}

/// Root `resolutions` can change without the lockfile showing it: there may be
/// no entry for the new value, or a leftover one for the declared range, and
/// none is looked up for a peer.
#[test]
fn a_replacement_counts_by_what_the_root_says() {
    let lib = |dependencies: &str, replacement: &str, lockfile: &str| {
        let project = Project::new(
            &[
                (".", &root_with(&format!(r#"{{"x":"{replacement}"}}"#))),
                ("packages/app", r#"{"name":"app"}"#),
                ("packages/lib", &lib_with(dependencies)),
                ("packages/c", r#"{"name":"c"}"#),
            ],
            lockfile,
        );
        digest(&project.pairs(&LIB), "packages/lib").to_owned()
    };
    let declared = r#""dependencies":{"x":"^1"}"#;
    let leftover = berry(&[npm("x", "^1", "1.0.0")]);
    for (dependencies, [one, other], lockfile) in [
        (declared, ["2.0.0", "3.0.0"], ""),
        (declared, ["2.0.0", "3.0.0"], &leftover),
        (r#""peerDependencies":{"x":"^1"}"#, ["2.0.0", "3.0.0"], ""),
        (declared, ["portal:./packages/c", "portal:packages/c"], ""),
    ] {
        assert_ne!(
            lib(dependencies, one, lockfile),
            lib(dependencies, other, lockfile),
            "{dependencies} {one} {lockfile}"
        );
    }
}

/// Some of these would read the same if joined without quoting.
#[test]
fn names_and_ranges_cannot_run_into_each_other() {
    let digests: std::collections::BTreeSet<String> = [
        r#"{"ab":"c"}"#,
        r#"{"a":"bc"}"#,
        r#"{"a":"b","c":"d"}"#,
        r#"{"a":"b\",\"c\":\"d"}"#,
        r#"{"a":"b,c:d"}"#,
        r#"{"a":"b\nc:d"}"#,
    ]
    .iter()
    .map(|dependencies| lib_digest(&lib_with(&format!(r#""dependencies":{dependencies}"#)), ""))
    .collect();
    assert_eq!(digests.len(), 6);
}

/// Graph construction ignores a malformed optional or peer map. A digest
/// can't, because it would silently leave out what the map declares.
#[test]
fn a_malformed_map_is_an_error_that_names_the_package() {
    for field in ["optionalDependencies", "peerDependencies"] {
        let project = project(&lib_with(&format!(r#""{field}":{{"x":1}}"#)), "");
        let error = project
            .pairs_with(&super::identities(), &project.graph(), &LIB)
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("`packages/lib`"), "{message}");
        assert!(message.contains(&format!("`{field}`")), "{message}");
    }
}

/// Only the named fields count, and the list belongs to the memo.
#[test]
fn extra_fields_count_when_they_are_asked_for() {
    let pairs = |fields: &[&str], value: &str| {
        let lib = format!(r#"{{"name":"lib","custom":"{value}"}}"#);
        let project = project(&lib, "");
        let fields = fields.iter().map(|field| (*field).to_owned()).collect();
        project
            .pairs_with(&WorkspaceIdentities::new(fields), &project.graph(), &LIB)
            .unwrap()
    };
    assert_eq!(pairs(&[], "a"), pairs(&[], "b"));
    assert_ne!(pairs(&["custom"], "a"), pairs(&["custom"], "b"));
}
