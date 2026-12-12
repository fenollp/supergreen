use anyhow::{Result, ensure};

use super::{
    Check,
    buildkit::{IMAGE, OURS, build_tarball_with, exported, ours, text_of},
};
use crate::{
    green::Green,
    proxies::{PROXY_VARS, Proxies},
    redact::Vars,
    stage::Stage,
};

pub(super) const PROXY_ARGS: Check = Check {
    name: "proxy settings aren't cache keys",
    expected: "a RUN sees the --build-arg=HTTP_PROXY=.. (and such) it's given, and comes out of the build cache when given others",
    why: "Steps with network access get the host's proxy settings as build args. Changing other build args misses the cache, but BuildKit predefines these and leaves them out of its cache keys: so builds behind different proxies share their cache.",
    fixes: &["If only this one fails, please report it: changing proxies then costs cache hits"],
    builder: true,
};

/// Runs a step for real (without the build cache) with some proxy settings then, with the cache,
/// asks for that same step with others.
///
/// This only holds as long as our Containerfiles don't declare these with an `ARG`:
/// <https://docs.docker.com/reference/dockerfile/#predefined-args>.
pub(super) async fn proxy_settings_are_not_cache_keys(green: &mut Green) -> Result<()> {
    let containerfile = ours(
        green,
        &format!(
            r#"FROM {IMAGE} AS run-{OURS}
RUN mkdir /o && env | grep -i '_proxy=' | sort >/o/seen
FROM scratch AS out-{OURS}
COPY --link --from=run-{OURS} /o /
"#
        ),
    );
    let target = Stage::output(OURS.into());
    let given = |host: &str| {
        let env: Vars = PROXY_VARS.iter().map(|&var| (var.to_owned(), host.to_owned())).collect();
        Proxies::from_env(&env).build_args().collect::<Vec<_>>()
    };

    let args = given("one.invalid");
    let (tarball, progress) =
        build_tarball_with(green, &containerfile, &target, &[], true, &args).await?;
    progress.some_ran()?;
    let first = text_of(&exported(&tarball, true).await?, "seen")?;
    for var in PROXY_VARS {
        let set = format!("{var}=one.invalid");
        ensure!(first.lines().any(|line| line == set), "no {set} in this RUN's env:\n{first}");
    }

    let args = given("two.invalid");
    let (tarball, progress) =
        build_tarball_with(green, &containerfile, &target, &[], false, &args).await?;
    progress.all_cached()?;
    let second = text_of(&exported(&tarball, true).await?, "seen")?;
    ensure!(second == first, "cached, yet differs:\n{second}");
    Ok(())
}
