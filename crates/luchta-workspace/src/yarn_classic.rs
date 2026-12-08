//! Which `resolutions` values Yarn 1 accepts.
//!
//! Yarn 1.22.22 keeps an entry only when its value is a semver range or a
//! specifier one of its exotic resolvers handles
//! (`ResolutionMap.parsePatternInfo`: `semver.validRange(range) ||
//! getExoticResolver(range)`). Anything else, such as a dist-tag (`latest`) or
//! a Berry protocol (`workspace:`, `portal:`), is dropped with an
//! `invalidResolutionVersion` warning and the dependency installs as declared.

/// Returns whether Yarn 1 keeps a `resolutions` entry with this value.
pub(crate) fn accepts_resolution_value(value: &str) -> bool {
    [is_valid_range(value), is_exotic(value)]
        .into_iter()
        .any(|accepted| accepted)
}

/// Mirrors `getExoticResolver` from `src/resolvers/index.js`: git, tarball,
/// GitHub, file, link, GitLab, Gist, Bitbucket and the registry protocols.
fn is_exotic(value: &str) -> bool {
    [
        has_exotic_prefix(value),
        is_git_plus_url(value),
        is_git_over_http(value),
        is_git_host_url(value),
        is_local_tarball(value),
        is_github_shorthand(value),
    ]
    .into_iter()
    .any(|handled| handled)
}

fn has_exotic_prefix(value: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "git:",
        "ssh:",
        "http://",
        "https://",
        "github:",
        "file:",
        "link:",
        "gitlab:",
        "gist:",
        "bitbucket:",
        "npm:",
        "yarn:",
        "./",
        "../",
        "/",
    ];
    PREFIXES.iter().any(|prefix| value.starts_with(prefix))
}

/// `/^git\+.+:/`
fn is_git_plus_url(value: &str) -> bool {
    value
        .strip_prefix("git+")
        .and_then(|rest| rest.get(1..))
        .is_some_and(|rest| rest.contains(':'))
}

/// `/^https?:.+\.git$/` and `/^https?:.+\.git#.+/`, which also match
/// `https:host/repo.git` without slashes.
fn is_git_over_http(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("http:")
        .or_else(|| value.strip_prefix("https:"))
    else {
        return false;
    };
    rest.match_indices(".git").any(|(index, _)| {
        let tail = &rest[index + ".git".len()..];
        index > 0 && (tail.is_empty() || tail.len() > 1 && tail.starts_with('#'))
    })
}

/// A `<protocol>://<git host>/<owner>/<repo>` URL, as `GitResolver.isVersion`
/// checks with `url.parse`.
fn is_git_host_url(value: &str) -> bool {
    const GIT_HOSTS: &[&str] = &["github.com", "gitlab.com", "bitbucket.com", "bitbucket.org"];
    let Some((protocol, rest)) = value.split_once("://") else {
        return false;
    };
    if protocol.is_empty()
        || !protocol
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return false;
    }
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    GIT_HOSTS.contains(&host.to_ascii_lowercase().as_str())
        && path.split('/').filter(|part| !part.is_empty()).count() == 2
}

/// `TarballResolver.isVersion` for a local path: no `@`, ending in `.tgz` or
/// `.tar.gz`.
fn is_local_tarball(value: &str) -> bool {
    !value.contains('@') && (value.ends_with(".tgz") || value.ends_with(".tar.gz"))
}

/// `/^[^:@%/\s.-][^:@%/\s]*[/][^:@\s/%]+(?:#.*)?$/` from
/// `GitHubResolver.isVersion`.
// qual:allow(iosp) — leaf string matcher; its only "calls" are std `str`
// methods (`is_empty`, `len`) that rustqual resolves by name.
fn is_github_shorthand(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    let owner_ok = owner.chars().enumerate().all(|(index, c)| {
        !(c.is_whitespace() || ":@%/".contains(c) || index == 0 && ".-".contains(c))
    });
    if owner.is_empty() || !owner_ok {
        return false;
    }
    let plain = repo
        .find(|c: char| c.is_whitespace() || ":@/%".contains(c))
        .unwrap_or(repo.len());
    !repo.is_empty()
        && (plain == repo.len()
            || repo
                .char_indices()
                .any(|(index, c)| c == '#' && (1..=plain).contains(&index)))
}

/// `semver.validRange` from node-semver 5 in strict mode: `||`-separated
/// sets of hyphen ranges or whitespace-separated comparators, each an
/// optional operator before an x-range such as `1`, `1.x` or `1.2.3-beta`.
fn is_valid_range(value: &str) -> bool {
    value.split("||").all(|set| {
        let set = set.trim();
        if let Some((low, high)) = set.split_once(" - ") {
            return is_partial_version(low.trim()) && is_partial_version(high.trim());
        }
        let mut tokens = Vec::new();
        let mut pending_operator = String::new();
        for word in set.split_whitespace() {
            // node-semver joins an operator to the version after it.
            let operator_only = word.trim_end_matches(['<', '>', '=', '~', '^']).is_empty();
            if operator_only {
                pending_operator.push_str(word);
                continue;
            }
            tokens.push(format!("{pending_operator}{word}"));
            pending_operator.clear();
        }
        pending_operator.is_empty() && tokens.iter().all(|token| is_comparator(token))
    })
}

fn is_comparator(token: &str) -> bool {
    let version = ["~>", "~", "^", ">=", "<=", ">", "<", "="]
        .iter()
        .find_map(|operator| token.strip_prefix(operator))
        .unwrap_or(token);
    is_partial_version(version)
}

/// `XRANGEPLAIN`: `[v=\s]*` then `xr(.xr(.xr pre? build?)?)?`, where `xr`
/// is a number without leading zeros, `x`, `X` or `*`.
// qual:allow(iosp) — leaf string parser; its only "calls" are std methods
// (`len`) and a predicate inside an iterator chain.
fn is_partial_version(text: &str) -> bool {
    let text = text.trim_start_matches(['v', '=']);
    let (head, build) = match text.split_once('+') {
        Some((head, build)) => (head, Some(build)),
        None => (text, None),
    };
    let (core, prerelease) = match head.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (head, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let suffixed = prerelease.is_some() || build.is_some();
    if parts.len() > VERSION_PARTS || suffixed && parts.len() != VERSION_PARTS {
        return false;
    }
    let identifiers_ok = |text: &str| {
        text.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
    };
    parts.iter().all(|part| is_x_range_identifier(part))
        && prerelease.is_none_or(identifiers_ok)
        && build.is_none_or(identifiers_ok)
}

/// `major.minor.patch`.
const VERSION_PARTS: usize = 3;

fn is_x_range_identifier(part: &str) -> bool {
    matches!(part, "x" | "X" | "*")
        || !part.is_empty()
            && part.chars().all(|c| c.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
}

#[cfg(test)]
mod tests {
    use super::accepts_resolution_value;

    /// Values Yarn 1.22.22 keeps; `latest`, `workspace:` and `portal:` were
    /// checked against a real install, the rest follow its resolvers.
    #[test]
    fn accepts_ranges_and_exotic_specifiers() {
        for value in [
            "",
            "*",
            "x",
            "1",
            "1.x",
            "4.0.0",
            "v4.0.0",
            "=4.0.0",
            "^4",
            "~4.0",
            "~> 4.0",
            ">= 1.2 <2",
            "1.0.0 - 2.0.0",
            "^1 || ^2",
            "1.0.0-beta.1+build.5",
            "1.0.0+b-1",
            "npm:has-flag@4.0.0",
            "yarn:has-flag@4",
            "file:./packages/hf",
            "link:./packages/hf",
            "./vendor/left-pad",
            "../left-pad",
            "/abs/left-pad",
            "vendor/left-pad.tgz",
            "https://example.com/left-pad.tgz",
            "git+ssh://git@github.com/user/repo.git",
            "git://github.com/user/repo",
            "ssh://git@host/repo",
            "https:host/repo.git#v1",
            "github:user/repo",
            "user/repo",
            "user/repo#semver:^1",
            "gitlab:user/repo",
            "bitbucket:user/repo",
            "gist:abc123",
            "foo://github.com/user/repo",
        ] {
            assert!(accepts_resolution_value(value), "{value}");
        }
    }

    #[test]
    fn rejects_tags_berry_protocols_and_malformed_ranges() {
        for value in [
            "latest",
            "next",
            "workspace:packages/hf",
            "workspace:*",
            "portal:./packages/hf",
            "patch:has-flag@npm:4.0.0#./fix.patch",
            "exec:./gen.js",
            "01.0.0",
            "1.2.3.4",
            "1.2-beta",
            "^",
            ">=",
            "1.0.0 -",
            ".hidden/repo",
            "-dash/repo",
            "user/repo:x",
            "user@scope/repo",
            "user/",
        ] {
            assert!(!accepts_resolution_value(value), "{value}");
        }
    }
}
