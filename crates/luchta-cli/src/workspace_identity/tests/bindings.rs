//! Which package a declared dependency binds to, and what that adds.

use super::{berry, digest, entry, npm, without_digests, workspaces, Pairs, Project, ROOT};

pub(super) fn root_with(resolutions: &str) -> String {
    format!(
        r#"{{"name":"root","workspaces":["packages/*"],"packageManager":"yarn@4.18.1","resolutions":{resolutions}}}"#
    )
}

#[test]
fn an_alias_binds_to_the_package_it_names() {
    let project = Project::new(
        &[
            (".", ROOT),
            ("packages/app", r#"{"name":"app"}"#),
            ("packages/lib", r#"{"name":"lib","version":"1.2.0"}"#),
        ],
        "",
    );
    let pairs = project.pairs(&[("packages/app", "short", "npm:lib@^1")]);
    assert_eq!(
        without_digests(&pairs),
        [("workspace-root:packages/app:short", "packages/lib")]
    );
    assert_eq!(workspaces(&pairs), ["packages/lib"]);
}

/// The same packages are reached either way, so only the names show the swap.
#[test]
fn swapping_what_two_names_bind_to_changes_the_pairs() {
    let project = |x: &str, y: &str| {
        let middle = format!(
            r#"{{"name":"middle","dependencies":{{"x":"workspace:packages/{x}","y":"workspace:packages/{y}"}}}}"#
        );
        Project::new(
            &[
                (".", ROOT),
                ("packages/app", r#"{"name":"app"}"#),
                ("packages/middle", &middle),
                ("packages/a", r#"{"name":"a"}"#),
                ("packages/b", r#"{"name":"b"}"#),
            ],
            "",
        )
    };
    let base = project("a", "b");
    let swapped = project("b", "a");

    let roots = |x, y| [("packages/app", "x", x), ("packages/app", "y", y)];
    let direct = base.pairs(&roots("workspace:packages/a", "workspace:packages/b"));
    let direct_swapped = base.pairs(&roots("workspace:packages/b", "workspace:packages/a"));
    assert_eq!(workspaces(&direct), workspaces(&direct_swapped));
    assert_ne!(direct, direct_swapped);

    let nested = [("packages/app", "middle", "workspace:*")];
    let (base, swapped) = (base.pairs(&nested), swapped.pairs(&nested));
    assert_eq!(workspaces(&base), workspaces(&swapped));
    assert_ne!(
        digest(&base, "packages/middle"),
        digest(&swapped, "packages/middle")
    );
}

/// The root is `.`, with or without a `name`, and whether a declaration or a
/// `resolutions` entry leads to it.
#[test]
fn the_root_package_is_followed_with_or_without_a_name() {
    for name in ["", r#""name":"root","#] {
        for (resolutions, range) in [
            ("{}", "workspace:."),
            (r#"{"up":"workspace:."}"#, "^1"),
            (r#"{"up":"portal:."}"#, "^1"),
            ("{}", "portal:../.."),
        ] {
            let root = format!(
                r#"{{{name}"workspaces":["packages/*"],"packageManager":"yarn@4.18.1","resolutions":{resolutions},"dependencies":{{"lib":"workspace:*"}}}}"#
            );
            let project = Project::new(
                &[
                    (".", &root),
                    ("packages/app", r#"{"name":"app"}"#),
                    ("packages/lib", r#"{"name":"lib"}"#),
                ],
                "",
            );
            let pairs = project.pairs(&[("packages/app", "up", range)]);
            let case = format!("{root} {range}");
            assert_eq!(
                without_digests(&pairs),
                [("workspace-root:packages/app:up", ".")],
                "{case}"
            );
            assert_eq!(workspaces(&pairs), [".", "packages/lib"], "{case}");
        }
    }
}

/// A task of the root package has the root as its declaring path.
#[test]
fn the_root_package_can_select_dependencies() {
    let project = Project::new(&[(".", ROOT), ("packages/lib", r#"{"name":"lib"}"#)], "");
    let pairs = project.pairs(&[(".", "lib", "workspace:*")]);
    assert_eq!(
        without_digests(&pairs),
        [("workspace-root:.:lib", "packages/lib")]
    );
}

/// `resolutions` win over the declaration, in both directions.
#[test]
fn a_resolutions_entry_decides_the_binding() {
    let manifests = |resolutions: &str| {
        Project::new(
            &[
                (".", &root_with(resolutions)),
                ("packages/app", r#"{"name":"app"}"#),
                (
                    "packages/middle",
                    r#"{"name":"middle","dependencies":{"lib":"^1"}}"#,
                ),
                ("packages/lib", r#"{"name":"lib","version":"1.0.0"}"#),
                ("packages/fork", r#"{"name":"fork","version":"1.0.0"}"#),
            ],
            &berry(&[npm("lib", "1.5.0", "1.5.0")]),
        )
        .pairs(&[("packages/app", "middle", "workspace:*")])
    };
    let to_fork = manifests(r#"{"lib":"workspace:packages/fork"}"#);
    let to_registry = manifests(r#"{"lib":"npm:1.5.0"}"#);
    assert_eq!(
        workspaces(&manifests("{}")),
        ["packages/lib", "packages/middle"]
    );
    assert_eq!(workspaces(&to_fork), ["packages/fork", "packages/middle"]);
    assert_eq!(workspaces(&to_registry), ["packages/middle"]);
}

/// The lockfile knows that `lib` came from the registry, although a
/// workspace has the same name and a version that fits.
#[test]
fn a_registry_package_named_like_a_workspace_is_external() {
    let project = Project::new(
        &[
            (".", ROOT),
            ("packages/app", r#"{"name":"app"}"#),
            (
                "packages/middle",
                r#"{"name":"middle","dependencies":{"lib":"^1"}}"#,
            ),
            ("packages/lib", r#"{"name":"lib","version":"1.0.0"}"#),
        ],
        &berry(&[npm("lib", "^1", "1.0.0")]),
    );
    let pairs = project.pairs(&[
        ("packages/app", "lib", "^1"),
        ("packages/app", "middle", "workspace:*"),
    ]);
    assert_eq!(workspaces(&pairs), ["packages/middle"]);
    assert_eq!(
        without_digests(&pairs),
        [("workspace-root:packages/app:middle", "packages/middle")]
    );
}

/// Root `resolutions` put `packages/c` below `ext`. That is left out, as
/// `collect_dep_pairs_for_package` documents.
#[test]
fn a_workspace_reached_only_below_an_external_package_is_left_out() {
    let project = Project::new(
        &[
            (".", &root_with(r#"{"left-pad":"workspace:packages/c"}"#)),
            (
                "packages/lib",
                r#"{"name":"lib","dependencies":{"ext":"^1"}}"#,
            ),
            ("packages/c", r#"{"name":"c"}"#),
        ],
        &berry(&[entry(
            "ext@npm:^1",
            "1.0.0",
            "ext@npm:1.0.0",
            &[("left-pad", "npm:^1")],
        )]),
    );
    assert_eq!(project.pairs(&[(".", "ext", "^1")]), Pairs::new());
    let nested = project.pairs(&[(".", "lib", "workspace:*")]);
    assert_eq!(workspaces(&nested), ["packages/lib"]);
}

/// A name declared twice with different ranges can bind to two packages.
#[test]
fn one_name_with_two_ranges_adds_both_bindings() {
    let project = Project::new(
        &[
            (".", ROOT),
            ("packages/a", r#"{"name":"a"}"#),
            ("packages/b", r#"{"name":"b"}"#),
        ],
        "",
    );
    let pairs = project.pairs(&[
        (".", "x", "workspace:packages/a"),
        (".", "x", "workspace:packages/b"),
    ]);
    assert_eq!(
        without_digests(&pairs),
        [
            ("workspace-root:.:x", "packages/a"),
            ("workspace-root:.:x", "packages/b")
        ]
    );
    assert_eq!(workspaces(&pairs), ["packages/a", "packages/b"]);
}
