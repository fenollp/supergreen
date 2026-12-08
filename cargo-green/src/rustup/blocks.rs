use std::hash::{Hash, Hasher};

use anyhow::{Result, bail};
use siphasher::sip::SipHasher13;

use super::{CHECKSUMS, DIST_SERVER, Dist, Tarball, VERSION};
use crate::{
    REPO,
    add::timestamp_what_run_changed,
    stage::{Script, Stage},
};

/// Installs the toolchain online, with `rustup-init`: its `RUN`, and the stage `ADD`ing it.
pub(crate) fn rustup_init(
    toolchain: &str,
    host: &str,
    args: &str,
    bitrepro: bool,
) -> Result<(String, Script)> {
    let Some(checksum) = CHECKSUMS.get(host) else {
        bail!("Unhandled rustup host {host:?} please report to {REPO}")
    };
    let rustup = Stage::rustup(toolchain)?;
    let install = format!(
        r#"
RUN \
  --mount=from={rustup},src=/rustup-init,dst=/rustup-init \
  <<'EOR'
/rustup-init --verbose -y --no-modify-path --profile minimal --default-toolchain {toolchain} --default-host {host}{args}
chmod -R a+w $RUSTUP_HOME $CARGO_HOME
{sorted_components}{timestamp}EOR
"#,
        sorted_components = sort_components(bitrepro),
        timestamp = timestamp_what_run_changed(bitrepro),
    );
    let script = format!(
        r#"
FROM scratch AS {rustup}
ADD --chmod=u+x --checksum=sha256:{checksum} \
  https://static.rust-lang.org/rustup/archive/{VERSION}/{host}/rustup-init /rustup-init
"#
    );
    Ok((install, Script { stage: rustup, script: script.trim().to_owned() }))
}

/// A stage holding the toolchain's archives, each unpacked: e.g.
/// `/cargo-1.94.0-x86_64-unknown-linux-gnu/cargo/bin/cargo`
///
/// Named after its contents, as bases with other components or targets need other archives.
///
/// `--link`: each archive gets fetched and unpacked on its own, all at once, and stays cached
/// whatever the others (e.g. when adding a component).
pub(crate) fn dist_block(
    dist: &Dist,
    host: &str,
    components: &[String],
    target: Option<&str>,
) -> Result<(Script, Vec<Tarball>)> {
    let tarballs = dist.tarballs(host, components, target)?;
    let adds: String = tarballs
        .iter()
        .map(|Tarball { path, sha256, .. }| {
            format!("ADD --link --unpack --checksum=sha256:{sha256} {DIST_SERVER}/dist/{path} /\n")
        })
        .collect();

    let mut hasher = SipHasher13::new();
    adds.hash(&mut hasher);
    let stage = Stage::rust_dist(hasher.finish());
    let script = format!("FROM scratch AS {stage}\n{adds}").trim().to_owned();
    Ok((Script { stage, script }, tarballs))
}

/// Installs a toolchain from its unpacked archives, as rustup does (see [`Dist`]): each
/// component's files get copied into the toolchain directory, and its `manifest.in`, listing
/// them, into `lib/rustlib/` (named after the component).
/// Then come the few files rustup writes itself.
///
/// The component's directory inside its archive is named either `<pkg>` or `<pkg>-<target>`
/// (rustup tries both), and the installer's own files there (`components`, `install.sh`, …) are
/// named otherwise: hence `<pkg>*`.
///
/// Archives hold directories rustup doesn't create, empty ones: rustup creates those of the files
/// listed, and copies whole the directories listed (as `dir:…`).
///
/// What gets copied is made writable, as rustup's install is (for later `rustup` or
/// `cargo install` calls by any user). So are the dirs the copies made on their way, and
/// `$CARGO_HOME`: the only ones `--chmod` doesn't reach.
///
/// `$CARGO_HOME/bin` links to the toolchain's binaries, where rustup puts its proxies: for
/// whoever looks for `cargo` or `rustc` there.
///
/// Files keep their archives' mtimes: one per release, for all files of all its archives. What the
/// copies made on their way and what the `RUN` writes gets dated as `bin/cargo` (the minimal
/// profile's) is, whatever the bitrepro experiment: so the base's files are the same bits,
/// wherever and whenever it gets built.
pub(crate) fn install_block(
    dist: &Stage,
    tarballs: &[Tarball],
    toolchain_dir: &str,
    bitrepro: bool,
) -> String {
    let mut copies = String::new();
    let mut names = vec![];
    let mut config = String::from("config_version = \"1\"\n");
    for tarball @ Tarball { pkg, target, .. } in tarballs {
        let (dir, name) = (tarball.dir(), tarball.name());
        copies.push_str(&format!(
            "COPY --link --from={dist} --chmod=a+w --exclude=manifest.in /{dir}/{pkg}* {toolchain_dir}/\n"
        ));
        copies.push_str(&format!(
            "COPY --link --from={dist} --chmod=a+w /{dir}/{pkg}*/manifest.in {toolchain_dir}/lib/rustlib/manifest-{name}\n"
        ));
        names.push(name);
        let target = target.as_deref().unwrap_or("*");
        config.push_str(&format!(
            "\n[[components]]\npkg = \"{pkg}\"\ntarget = \"{target}\"\nis_extension = false\n"
        ));
    }
    // Sorted by name, as sort_components sorts rustup's. Tarballs come by package then target:
    // rustc's before rustc-dev's, whereas `rustc-dev-<target>` sorts before `rustc-<target>`.
    names.sort_unstable();
    let names: String = names.iter().map(|name| format!(" \\\n  {name}")).collect();
    format!(
        r#"{copies}RUN --network=none <<'EOR'
cd {toolchain_dir}/lib/rustlib
printf '%s\n'{names} >components
printf 3 >rust-installer-version
cat >multirust-config.toml <<'EOF'
{config}EOF
chmod a+w components rust-installer-version multirust-config.toml
cd ../..
dirs=$(sed -n 's|^dir:||p' lib/rustlib/manifest-*)
find . -mindepth 1 -type d -empty | while IFS= read -r d; do
  d=${{d#./}}
  for dir in $dirs; do case "$d/" in "$dir"/*) continue 2;; esac; done
  rmdir -p --ignore-fail-on-non-empty "$d"
done
mkdir -p $CARGO_HOME/bin
ln -s {toolchain_dir}/bin/* $CARGO_HOME/bin/
chmod a+w $RUSTUP_HOME $RUSTUP_HOME/toolchains . $CARGO_HOME $CARGO_HOME/bin
find $RUSTUP_HOME $CARGO_HOME -newer bin/cargo -exec touch --no-dereference -r bin/cargo {{}} +
touch -r bin/cargo ${{RUSTUP_HOME%/*}} ${{CARGO_HOME%/*}}
{timestamp}EOR
"#,
        timestamp = timestamp_what_run_changed(bitrepro),
    )
}

/// `rustup` installs components concurrently, listing them in download-order.
///
/// Only `rustup-init`'s install needs this: [`install_block`] writes them already sorted, as
/// rustup's own fix would.
///
/// See (closed) [fix(dist): write lib/rustlib/components in sorted order](https://github.com/rust-lang/rustup/pull/5199)
fn sort_components(bitrepro: bool) -> &'static str {
    if bitrepro {
        "for f in $RUSTUP_HOME/toolchains/*/lib/rustlib/components; do sort -o \"$f\" \"$f\"; done\n"
    } else {
        ""
    }
}
