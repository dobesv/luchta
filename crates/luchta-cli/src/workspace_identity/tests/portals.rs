//! Workspaces installed as portals. Yarn resolves their dependencies a second
//! time, apart from the workspace's own.

use super::{
    berry, bindings::root_with, digest, entry, npm, without_digests, workspaces, Pairs, Project,
    Root, ROOT,
};

const HAS_FLAG: &str = r#"{"name":"c","dependencies":{"has-flag":"^4"}}"#;

fn has_flag(version: &str) -> (String, String) {
    (
        "has-flag".to_owned(),
        format!("{version} resolution=has-flag@npm:{version}"),
    )
}

/// The pair of a portal's own lockfile entry.
fn portal_itself(name: &str, key: &str) -> (String, String) {
    (name.to_owned(), format!("0.0.0-use.local resolution={key}"))
}

/// `lp` is `packages/c` as a portal below `packages/app`. Its `has-flag`
/// resolves to another version than the one `packages/c` has as a workspace.
fn portal(declared: &str, resolutions: &str, portal_key: &str, version: &str) -> Project {
    Project::new(
        &[
            (".", &root_with(resolutions)),
            (
                "packages/app",
                &format!(r#"{{"name":"app","dependencies":{{"lp":"{declared}"}}}}"#),
            ),
            ("packages/c", HAS_FLAG),
            ("packages/top", r#"{"name":"top"}"#),
        ],
        &berry(&[
            entry(
                portal_key,
                "0.0.0-use.local",
                portal_key,
                &[("has-flag", "npm:^4")],
            ),
            npm("has-flag", "^4", "4.0.0"),
            npm("has-flag", "~4", version),
        ]),
    )
}

/// A portal the package declares itself, and one from `resolutions`.
const PORTALS: [(&str, &str, &str); 2] = [
    (
        "portal:../c",
        r#"{"lp/has-flag":"~4"}"#,
        "lp@portal:../c::locator=app%40workspace%3Apackages%2Fapp",
    ),
    (
        "^1",
        r#"{"lp":"portal:./packages/c","lp/has-flag":"~4"}"#,
        "lp@portal:./packages/c::locator=root%40workspace%3A.",
    ),
];

#[test]
fn a_selected_portal_adds_what_was_installed_under_it() {
    for (declared, resolutions, key) in PORTALS {
        let pairs =
            portal(declared, resolutions, key, "4.0.1").pairs(&[("packages/app", "lp", declared)]);
        let external: Pairs = pairs
            .iter()
            .filter(|(name, _)| !name.starts_with("workspace"))
            .cloned()
            .collect();
        assert_eq!(
            external,
            Pairs::from([has_flag("4.0.1"), portal_itself("lp", key)]),
            "{declared}"
        );
        assert!(pairs.contains(&(
            "workspace-root:packages/app:lp".to_owned(),
            "packages/c".to_owned()
        )));
        assert_eq!(workspaces(&pairs), ["packages/c"], "{declared}");
    }
}

#[test]
fn a_nested_portal_keeps_what_was_installed_under_it_in_its_record() {
    let roots: [Root; 1] = [("packages/top", "app", "workspace:*")];
    for (declared, resolutions, key) in PORTALS {
        let base = portal(declared, resolutions, key, "4.0.1").pairs(&roots);
        let changed = portal(declared, resolutions, key, "4.0.2").pairs(&roots);
        assert_eq!(
            without_digests(&base),
            [("workspace-root:packages/top:app", "packages/app")]
        );
        assert_eq!(workspaces(&base), ["packages/app", "packages/c"]);
        assert_ne!(
            digest(&base, "packages/app"),
            digest(&changed, "packages/app"),
            "{declared}"
        );
        assert_eq!(
            digest(&base, "packages/c"),
            digest(&changed, "packages/c"),
            "the workspace itself has another has-flag"
        );
    }
}

/// Which workspace a portal leads to counts even when both install the same.
#[test]
fn a_nested_portal_counts_by_its_target() {
    let app = |target: &str| {
        let key = format!("lp@portal:../{target}::locator=app%40workspace%3Apackages%2Fapp");
        let manifest = format!(r#"{{"name":"app","dependencies":{{"lp":"portal:../{target}"}}}}"#);
        let entry = format!("\"{key}\":\n  version: 1.0.0\n");
        let pairs = Project::new(
            &[
                (".", ROOT),
                ("packages/app", &manifest),
                ("packages/c", r#"{"name":"c"}"#),
                ("packages/d", r#"{"name":"d"}"#),
            ],
            &berry(&[entry]),
        )
        .pairs(&[(".", "app", "workspace:*")]);
        digest(&pairs, "packages/app").to_owned()
    };
    assert_ne!(app("c"), app("d"));
}

/// The entries that are there belong to the root, to another package with the
/// same path, or to the range from before the portal.
#[test]
fn a_portal_without_its_own_entry_adds_nothing_installed() {
    let other = |package: &str| {
        format!("lp@portal:../c::locator={package}%40workspace%3Apackages%2F{package}")
    };
    for (declared, resolutions, key) in [
        ("portal:../c", "{}", other("top").as_str()),
        (
            "portal:../c",
            "{}",
            "lp@portal:../c::locator=root%40workspace%3A.",
        ),
        ("^1", r#"{"lp":"portal:./packages/c"}"#, "lp@npm:^1"),
        (
            "^1",
            r#"{"lp":"portal:./packages/c"}"#,
            "lp@portal:./packages/c::locator=top%40workspace%3Apackages%2Ftop",
        ),
    ] {
        let project = |version| portal(declared, resolutions, key, version);
        let selected = project("4.0.1").pairs(&[("packages/app", "lp", declared)]);
        assert_eq!(
            without_digests(&selected),
            [("workspace-root:packages/app:lp", "packages/c")],
            "{key}"
        );
        let nested = [("packages/top", "app", "workspace:*")];
        let base = project("4.0.1").pairs(&nested);
        let without = portal(declared, resolutions, "unrelated@npm:^1", "4.0.1").pairs(&nested);
        assert_eq!(base, without, "{key}");
    }
}

/// There's no other package to point at, but its dependencies are installed a
/// second time.
#[test]
fn a_portal_to_the_declaring_package_adds_only_its_installed_dependencies() {
    const KEY: &str = "me@portal:.::locator=app%40workspace%3Apackages%2Fapp";
    let project = Project::new(
        &[
            (".", &root_with(r#"{"me/has-flag":"~4"}"#)),
            (
                "packages/app",
                r#"{"name":"app","dependencies":{"me":"portal:.","has-flag":"^4"}}"#,
            ),
        ],
        &berry(&[
            entry(KEY, "0.0.0-use.local", KEY, &[("has-flag", "npm:^4")]),
            npm("has-flag", "^4", "4.0.0"),
            npm("has-flag", "~4", "4.0.1"),
        ]),
    );
    let pairs = project.pairs(&[("packages/app", "me", "portal:.")]);
    assert_eq!(
        pairs,
        Pairs::from([has_flag("4.0.1"), portal_itself("me", KEY)])
    );
}

#[test]
fn a_nested_portal_to_the_declaring_package_counts() {
    const KEY: &str = "me@portal:.::locator=app%40workspace%3Apackages%2Fapp";
    let app = |version: &str| {
        let pairs = Project::new(
            &[
                (".", ROOT),
                (
                    "packages/app",
                    r#"{"name":"app","dependencies":{"me":"portal:."}}"#,
                ),
            ],
            &berry(&[
                entry(KEY, "0.0.0-use.local", KEY, &[("has-flag", "npm:^4")]),
                npm("has-flag", "^4", version),
            ]),
        )
        .pairs(&[(".", "app", "workspace:*")]);
        digest(&pairs, "packages/app").to_owned()
    };
    assert_ne!(app("4.0.1"), app("4.0.2"));
}
