//! Build failures worth retrying, or explaining

use std::collections::HashSet;

use anyhow::{Error, anyhow};

/// Extract system packages that apt-satisfy wasn't able to install
#[must_use]
pub(super) fn broken_packages<'a>(it: impl Iterator<Item = &'a str>) -> HashSet<&'a str> {
    it.filter_map(|line| line.split_once(" Depends: "))
        .map(|(_, rhs)| rhs)
        .filter_map(|line| line.split_once(" but it is not installable"))
        .map(|(lhs, _)| lhs)
        .collect()
}

/// Somehow, GitHub Actions won't hide this secret
pub(super) fn hide_credentials_on_rate_limit(msg: &mut String) {
    const LHS: &str = "toomanyrequests: You have reached your pull rate limit as '";
    const SEP: &str = "': ";
    const RHS: &str =
        ". You may increase the limit by upgrading. https://www.docker.com/increase-rate-limit";
    if let Some(("", rest)) = msg.split_once(LHS)
        && let Some((userpart, rest)) = rest.split_once(SEP)
        && let Some((secret, "")) = rest.split_once(RHS)
    {
        *msg = format!("{LHS}{userpart}{SEP}{}{RHS}", "*".repeat(secret.len()));
    }
}

#[must_use]
pub(crate) fn transient<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Error> {
    for line in lines {
        if registry_hiccup(line) {
            return Some(anyhow!("A registry is having a moment, trying again"));
        }
        if failed_downloading(line) {
            return Some(anyhow!(
                "Failed while downloading a crate's source code, please check your connection and try again"
            ));
        }
        if buildkit_interrupted(line) {
            return Some(anyhow!("Runner daemon was possibly restarted, please try again"));
        }
    }
    None
}

#[must_use]
#[expect(clippy::nonminimal_bool)]
fn failed_downloading(line: &str) -> bool {
    false
        || line.contains(" http2: server sent GOAWAY and closed the connection;")
        || line.contains(" http2: client connection force closed via ")
        || line.contains(" read: connection reset by peer")
        || line.contains(" failed to fetch remote ")
        || line.contains(" digest mismatch sha256:")
}

/// A registry answering 5xx (e.g. `502 Bad Gateway`) or `429 Too Many Requests`: worth retrying
#[must_use]
fn registry_hiccup(line: &str) -> bool {
    let Some((_, rest)) = line.split_once("unexpected status from ") else { return false };
    let Some((_, status)) = rest.rsplit_once(": ") else { return false };
    let code = status.split(' ').next().unwrap_or_default();
    code.len() == 3 && (code.starts_with('5') || code == "429") && code.parse::<u16>().is_ok()
}

#[must_use]
#[expect(clippy::nonminimal_bool)]
fn buildkit_interrupted(line: &str) -> bool {
    false
        || line.contains(" received prior goaway:")
        || line.contains("error reading from server: EOF")
}

#[cfg(test)]
mod third_times_the_charm {
    use super::{buildkit_interrupted, failed_downloading, transient};

    #[test]
    fn which_runner_errors_are_worth_retrying() {
        // As read from the first `ERROR: ` line of the runner's
        for e in [
            "Runner failed to build: failed to solve: failed to fetch remote https://codeberg.org/willempx/qair.git: git stderr:",
            "Runner digest mismatch sha256:08bed0bc69739d1f: sha256:0ceb97b7225c713c",
            "Runner failed to build: failed to receive status: rpc error: code = Unavailable desc = error reading from server: EOF",
        ] {
            assert!(transient(e.lines()).is_some(), "{e}");
        }
        let e = "Runner failed to build: failed to solve: ResourceExhausted: trying to send message larger than max (16939723 vs. 16777216)";
        assert!(transient(e.lines()).is_none());
    }

    #[test]
    fn download_failed() {
        let stderrs = vec![
            r#"
            I 26/04/28 16:27:29.393 N str-buf 3.0.3 c0a72a922652c7f1 ✖ #14 ERROR: digest mismatch sha256:08bed0bc69739d1f4e553a9cb1a4db848332274df4257efc036db17ad02b9f15: sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34
            I 26/04/28 16:27:29.436 N str-buf 3.0.3 c0a72a922652c7f1 ✖ ------
            I 26/04/28 16:27:29.436 N str-buf 3.0.3 c0a72a922652c7f1 ✖  > [cratesio-str-buf-3.0.3 1/1] ADD --unpack --checksum=sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34   https://static.crates.io/crates/str-buf/str-buf-3.0.3.crate /:
            I 26/04/28 16:27:29.436 N str-buf 3.0.3 c0a72a922652c7f1 ✖ ------
            I 26/04/28 16:27:29.437 N str-buf 3.0.3 c0a72a922652c7f1 ✖ ERROR: failed to build: failed to solve: digest mismatch sha256:08bed0bc69739d1f4e553a9cb1a4db848332274df4257efc036db17ad02b9f15: sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34
            "#,
            r#"
            E 26/04/28 16:27:29.442 N str-buf 3.0.3 c0a72a922652c7f1 Error: Runner failed to build: failed to solve: digest mismatch sha256:08bed0bc69739d1f4e553a9cb1a4db848332274df4257efc036db17ad02b9f15: sha256:0ceb97b7225c713c2fd4db0153cb6b3cab244eb37900c3f634ed4d43310d8c34
            "#,
            r#"
            E 26/05/22 13:59:46.807 N zerovec 0.11.4 77b613567de82307 Error: Runner failed to build: failed to solve: Get "https://static.crates.io/crates/zerovec/zerovec-0.11.4.crate": http2: server sent GOAWAY and closed the connection; LastStreamID=289, ErrCode=NO_ERROR, debug="graceful shutdown"
            "#,
            r#"
            E 26/06/02 00:03:45.481 X semver 1.0.26 9fbca58694034ec8 Error: Runner failed to build: failed to solve: Get "https://static.crates.io/crates/semver/semver-1.0.26.crate": http2: server sent GOAWAY and closed the connection; LastStreamID=257, ErrCode=NO_ERROR, debug="graceful shutdown"
            "#,
            r#"
            Error: Runner failed to build: failed to solve: failed to fetch remote https://codeberg.org/willempx/qair.git: git stderr:
            "#,
            r#"
            ERROR: failed to build: failed to solve: Get "https://static.crates.io/crates/windows_x86_64_gnullvm/windows_x86_64_gnullvm-0.52.6.crate": http2: client connection force closed via ClientConn.Close
            "#,
            r#"
            ERROR: failed to build: failed to solve: Get "https://static.crates.io/crates/yoke-derive/yoke-derive-0.8.1.crate": read tcp 172.17.0.2:43654->151.101.162.137:443: read: connection reset by peer
            "#,
        ];
        for stderr in stderrs {
            assert!(stderr.lines().any(failed_downloading), "In: {stderr}");
        }
    }

    #[test]
    fn interrupted_runner() {
        let stderrs = vec![
            r#"
        > resolve image config for docker-image://docker.io/docker/dockerfile:1@sha256:2780b5c3bab67f1f76c781860de469442999ed1a0d7992a5efdf2cffc0e3d769:
        ------
        ERROR: failed to build: failed to receive status: rpc error: code = Unavailable desc = closing transport due to: connection error: desc = "error reading from server: EOF", received prior goaway: code: NO_ERROR, debug data: "graceful_stop"
        "#,
            r#"
        Error: Runner failed to build: failed to receive status: rpc error: code = Unavailable desc = error reading from server: EOF
        "#,
        ];
        for stderr in stderrs {
            assert!(stderr.lines().any(buildkit_interrupted), "In: {stderr}");
        }
    }
}

#[cfg(test)]
mod whodunit {
    use super::{broken_packages, hide_credentials_on_rate_limit};

    #[test]
    fn list_broken_packages() {
        let stderr = r#"
            #379 3.697 Building dependency tree...
            #379 3.807 Reading state information...
            #379 3.826 11 packages can be upgraded. Run 'apt list --upgradable' to see them.
            #379 3.827 + DEBIAN_FRONTEND=noninteractive xx-apt satisfy --no-install-recommends -y ca-certificates gcc libc6-dev libsqlite3-dev libssl-dev=3.5.5-1~deb13u2 pkg-config zlib1g-dev
            #379 3.837
            #379 3.837 WARNING: apt does not have a stable CLI interface. Use with caution in scripts.
            #379 3.837
            #379 3.840 Reading package lists...
            #379 4.169 Building dependency tree...
            #379 4.271 Reading state information...
            #379 4.323 Some packages could not be installed. This may mean that you have
            #379 4.323 requested an impossible situation or if you are using the unstable
            #379 4.323 distribution that some required packages have not yet been created
            #379 4.323 or been moved out of Incoming.
            #379 4.323 The following information may help to resolve the situation:
            #379 4.323
            #379 4.323 Unsatisfied dependencies:
            #379 4.388  satisfy:command-line : Depends: libssl-dev=3.5.5-1~deb13u2 but it is not installable
            #379 4.390 Error: Unable to correct problems, you have held broken packages.
    "#;
        let pkgs = broken_packages(stderr.lines());
        assert_eq!(pkgs, ["libssl-dev=3.5.5-1~deb13u2"].into());
    }

    #[test]
    fn hide_credentials_from_final_log() {
        let mut msg = "toomanyrequests: You have reached your pull rate limit as 'hubuser': dckr_jti_tookeeeennn-H0jyHY3m7bYZruA=. You may increase the limit by upgrading. https://www.docker.com/increase-rate-limit".to_owned();
        hide_credentials_on_rate_limit(&mut msg);
        assert_eq!(
            msg,
            "toomanyrequests: You have reached your pull rate limit as 'hubuser': *************************************. You may increase the limit by upgrading. https://www.docker.com/increase-rate-limit"
        );
    }
}
