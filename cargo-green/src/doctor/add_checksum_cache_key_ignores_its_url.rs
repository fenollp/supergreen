use anyhow::{Result, ensure};

use super::{
    Check,
    buildkit::{OURS, build, ours},
};
use crate::{green::Green, stage::Stage};

pub(super) const ADD_URLS: Check = Check {
    name: "ADD --checksum's cache key ignores its URL",
    expected: "an ADD --checksum of a file from another host, same name and checksum, comes out of the build cache",
    why: "Toolchains' archives get ADD'ed by checksum. Builds fetching them from a mirror then share the build cache of builds that didn't, as BuildKit keys an ADD --checksum by its file's name and checksum only. Nothing breaks if this stops being true: such builds just download again.",
    fixes: &["If only this one fails, please report it: mirrors then cost cache hits"],
    builder: true,
};

/// The smallest component archive there is, of a toolchain's.
const ARCHIVE: &str = "dist/2025-02-20/rust-analysis-1.85.0-x86_64-unknown-linux-gnu.tar.xz";
const SHA256: &str = "d1006f54393a0737df9943749a9ed6e467542b90777cfb9e0eeb1cb6e5ea0587";

/// Fetches an archive from Rust's dist server, then the same file from a host that can't exist
/// (`.invalid` never resolves, RFC 2606): only the build cache can provide it.
///
/// BuildKit's HTTP source keys an `ADD --checksum` by its file's name (the URL's last segment),
/// checksum and permissions: its URL isn't part of it (`source/http`'s `formatCacheKey`).
pub(super) async fn add_checksum_cache_key_ignores_its_url(green: &mut Green) -> Result<()> {
    let [official, mirror] = ["https://static.rust-lang.org", "https://mirror.invalid"].map(|at| {
        let add = format!("ADD --link --unpack --checksum=sha256:{SHA256} {at}/{ARCHIVE} /");
        ours(green, &format!("FROM scratch AS out-{OURS}\n{add}\n"))
    });
    let target = Stage::output(OURS.into());

    // Fetched now unless cached already
    let (first, _) = build(green, &official, &target, &[], false).await?;
    ensure!(!first.is_empty(), "nothing got unpacked");

    // Building at all is the proof: BuildKit says this step is DONE, not CACHED
    let (second, _) = build(green, &mirror, &target, &[], false).await?;
    ensure!(second == first, "the mirror's isn't the official server's: {second:?} vs {first:?}");
    Ok(())
}
