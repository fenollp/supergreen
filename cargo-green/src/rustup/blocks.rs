use std::hash::{Hash, Hasher};

use anyhow::Result;
use siphasher::sip::SipHasher13;

use super::{Dist, Tarball};
use crate::{
    add::timestamp_what_run_changed,
    all_our_envs::RUSTUP_DIST_SERVER,
    stage::{Script, Stage},
};

/// A stage holding the toolchain's archives, each unpacked: e.g.
/// `/cargo-1.94.0-x86_64-unknown-linux-gnu/cargo/bin/cargo`
///
/// Named after its contents, as bases with other components or targets need other archives.
///
/// `--link`: each archive gets fetched and unpacked on its own, all at once, and stays cached
/// whatever the others (e.g. when adding a component).
///
/// Archives get fetched from `$RUSTUP_DIST_SERVER`: a global `ARG` (see
/// [`crate::containerfile::Containerfile`]) defaulting to [`super::DIST_SERVER`], set as a
/// `--build-arg` when the user's rustup uses a mirror (see [`crate::base_image::BaseImage`]).
/// That keeps the cache hits mirrors would otherwise cost:
/// * this text stays the same, and so do the names of this stage and of the bases needing it;
/// * BuildKit keys an `ADD --checksum` by the file's name (the URL's last segment), the checksum
///   and the file's permissions (and the auth header's secret, if any): not by its URL. Its HTTP
///   source (`source/http`) says so: with a checksum, `CacheKey` hashes `formatCacheKey`'s
///   `{Filename, Perm, UID, GID, Checksum, …}` without ever resolving the URL. So an archive
///   fetched from a mirror is the very cache entry of one fetched from `static.rust-lang.org`;
/// * a build arg only gets into the cache keys of the steps it gets expanded in: here only into
///   these `ADD`s' URLs.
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
            format!(
                "ADD --link --unpack --checksum=sha256:{sha256} {RUSTUP_DIST_SERVER}/dist/{path} /\n"
            )
        })
        .collect();

    let mut hasher = SipHasher13::new();
    adds.hash(&mut hasher);
    let stage = Stage::rust_dist(hasher.finish());
    let script = format!("FROM scratch AS {stage}\nARG {}\n{adds}", RUSTUP_DIST_SERVER!());
    let script = script.trim().to_owned();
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
    // Sorted by name, as the test sorts rustup's. Tarballs come by package then target:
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

/// Installing a toolchain from its archives makes the same files as `rustup-init` does, but for
/// rustup's own: [`Dist`] says what's missing and how it'd come back.
///
/// Builds both (`rustup-init`'s `components` sorted: see [`rustup_init`]), each listing what got
/// installed (with the env `cargo` gives what it runs), then compares these lists. Only the lists (and rustup's manifest, which pins the
/// archives) leave the containers: into a temporary dir.
///
/// Needs `docker`, and network: skipped without the former. Out of nextest's default run, as
/// all `slow` tests: see `.config/nextest.toml`.
#[cfg(test)]
mod slow {
    use std::{
        collections::BTreeMap,
        env,
        io::Write,
        process::{Command, Stdio},
        time::SystemTime,
    };

    use camino::Utf8Path;
    use test_case::test_case;

    use crate::{
        base_image::{BaseImage, CARGO_HOME, RUSTUP_HOME, RustBase},
        green::Green,
        image_uri::SYNTAX_IMAGE_LOCKED,
        md::ContextDir,
        rustup::{DIST_SERVER, Pinned},
        stage::{Script, Stage},
        sys::{Sys, fs},
    };

    /// Path => what's there: type, mode and digest (or where a link points)
    type Tree = BTreeMap<String, String>;

    /// What an install got listed as
    struct Listed {
        tree: Tree,
        /// Path => mtime, in seconds
        mtimes: BTreeMap<String, u64>,
        /// What `cargo` runs things with
        env: BTreeMap<String, String>,
    }

    const CROSS: &str = "aarch64-unknown-linux-musl";

    /// Not yet 1.100: cargo-green doesn't build with it yet.
    ///
    /// `rustc-dev` sorts before `rustc`, and `llvm-tools` is a rename (of `llvm-tools-preview`).
    #[test_case("1.99.1", None, &["clippy", "rust-src"], false; "with clippy and sources")]
    #[test_case("1.99.1", Some(CROSS), &["rustfmt", "llvm-tools", "rustc-dev"], true; "cross and more, bitrepro")]
    fn same_files_as_rustup_init(
        version: &str,
        target: Option<&str>,
        components: &[&str],
        bitrepro: bool,
    ) {
        let docker_info = Command::new("docker").arg("info").stdout(Stdio::null()).status();
        if !docker_info.is_ok_and(|status| status.success()) {
            return eprintln!("SKIPPED: no docker");
        }
        let _guard = Sys::install(Sys { fs: Sys::real().fs, ..Sys::fake() });
        let started = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();

        let host = format!("{}-unknown-linux-gnu", env::consts::ARCH);
        let toolchain = Pinned::parse(&format!("{version}-{host}")).unwrap();
        let mut green = Green {
            base: BaseImage { toolchain: Some(toolchain.clone()), ..Default::default() },
            components: components.iter().map(ToString::to_string).collect(),
            experiment: if bitrepro { vec!["bitrepro".to_owned()] } else { vec![] },
            ..Default::default()
        };
        let ctx = ContextDir::new(&format!("as-rustup-{version}")).unwrap();

        let args = target.map(|t| format!(" --target {t}")).unwrap_or_default()
            + &(if components.is_empty() {
                String::new()
            } else {
                format!(" --component {}", components.join(","))
            });
        let (install_rustup, needs) = rustup_init(&toolchain.name, &host, &args);
        let theirs = green.rust_base_spec(target).block(needs, &install_rustup);
        let theirs = install(&ctx.0, "theirs", &theirs, &toolchain.name);
        // Exported as under $RUSTUP_HOME
        let rustup_home = ctx.0.join("theirs").join(RUSTUP_HOME.trim_start_matches('/'));
        green.base.dist = Some(toolchain.dist(&green.components, &rustup_home).unwrap());
        let ours = install(&ctx.0, "ours", &green.make_rust_base(target).unwrap(), &toolchain.name);

        // Rustup's own files: see Dist
        let toolchain_dir = format!("{RUSTUP_HOME}/toolchains/{}", toolchain.name);
        let rustups = [
            format!("{CARGO_HOME}/bin/rustup"),
            format!("{CARGO_HOME}/env"),
            format!("{RUSTUP_HOME}/downloads"),
            format!("{RUSTUP_HOME}/settings.toml"),
            format!("{RUSTUP_HOME}/tmp"),
            format!("{RUSTUP_HOME}/update-hashes"),
            format!("{RUSTUP_HOME}/update-hashes/{}", toolchain.name),
            // Of use only to a rustup binary, and rustup rewrites it as it reads it
            format!("{toolchain_dir}/lib/rustlib/multirust-channel-manifest.toml"),
        ];
        let bin = format!("{CARGO_HOME}/bin/");
        let mut diffs = vec![];
        for (path, what) in &theirs.tree {
            let ours = ours.tree.get(path);
            if rustups.contains(path) && ours.is_none() {
                continue;
            }
            // Rustup's proxies (all of them, whatever got installed) are links to rustup: ours
            // link to the toolchain's binaries, those there are.
            if let Some(name) = path.strip_prefix(&bin)
                && what == "link -> rustup"
            {
                match ours {
                    None => {}
                    Some(ours) if *ours == format!("link -> {toolchain_dir}/bin/{name}") => {}
                    Some(ours) => diffs.push(format!("{path}: {ours} vs {what}")),
                }
                continue;
            }
            match ours {
                None => diffs.push(format!("only rustup-init's: {path} {what}")),
                Some(ours) if ours != what => diffs.push(format!("{path}: {ours} vs {what}")),
                Some(_) => {}
            }
        }
        for (path, what) in &ours.tree {
            if !theirs.tree.contains_key(path) {
                diffs.push(format!("only ours: {path} {what}"));
            }
        }
        for path in &rustups {
            assert!(theirs.tree.contains_key(path), "rustup-init's install has no {path}");
        }
        assert_eq!(diffs, Vec::<String>::new());

        // What rustup's proxies add to the env of what they run
        let mut env_diffs = vec![];
        for (var, val) in &theirs.env {
            match (ours.env.get(var), var.as_str()) {
                (None, "LD_LIBRARY_PATH") => assert_eq!(*val, format!("{toolchain_dir}/lib")),
                (None, "RUST_RECURSION_COUNT" | "RUSTUP_TOOLCHAIN_SOURCE") => {}
                (Some(ours), _) if ours == val => {}
                (Some(_), "TRACEPARENT") => {} // BuildKit's, of each build
                (ours, _) => env_diffs.push(format!("{var}={val} vs {ours:?}")),
            }
        }
        for (var, val) in &ours.env {
            if !theirs.env.contains_key(var) {
                env_diffs.push(format!("only ours: {var}={val}"));
            }
        }
        assert_eq!(env_diffs, Vec::<String>::new());

        // Ours are dated as their archives are, whatever bitrepro: what the copies made on their
        // way and what the RUN wrote get the newest of these dates, not the time of the build.
        let newest = *ours.mtimes.values().max().unwrap();
        assert!(newest < started, "{newest} isn't from an archive");
        let rustlib = format!("{toolchain_dir}/lib/rustlib");
        let made = ["/usr/local", CARGO_HOME, &bin[..bin.len() - 1], RUSTUP_HOME]
            .into_iter()
            .map(ToOwned::to_owned)
            .chain([format!("{RUSTUP_HOME}/toolchains"), rustlib.clone()])
            .chain(
                ["components", "rust-installer-version", "multirust-config.toml"]
                    .map(|f| format!("{rustlib}/{f}")),
            )
            .chain(ours.tree.keys().filter(|path| path.starts_with(&bin)).cloned());
        for path in made {
            assert_eq!(ours.mtimes[&path], newest, "{path}");
        }
    }

    /// Builds a base then lists its `$RUSTUP_HOME` and `$CARGO_HOME` (and the
    /// env `cargo` runs things with), exporting that (and the manifest rustup keeps, if any)
    /// into `ctx/name`.
    fn install(ctx: &Utf8Path, name: &str, base: &RustBase, toolchain: &str) -> Listed {
        let rustlib = format!("{RUSTUP_HOME}/toolchains/{toolchain}/lib/rustlib");
        let containerfile = format!(
            r#"# syntax={syntax}
ARG {RUSTUP_DIST_SERVER}={DIST_SERVER}
{script}
FROM {stage} AS listed
RUN --network=none <<'EOR'
mkdir -p /out{rustlib} /tmp/bin
printf '#!/bin/sh\nenv\n' >/tmp/bin/cargo-envdump
chmod +x /tmp/bin/cargo-envdump
PATH=/tmp/bin:$PATH cargo envdump >/out/env
cd /
homes="${{RUSTUP_HOME#/}} ${{CARGO_HOME#/}}"
find $homes -printf '%y\t%m\t%l\t%p\n' >/out/types
find $homes -type f -exec sha256sum {{}} + >/out/sums
{{ find $homes -printf '%Ts\t%p\n'; stat -c '%Y	%n' usr/local; }} >/out/mtimes
manifest={rustlib}/multirust-channel-manifest.toml
if [ -f $manifest ]; then cp $manifest /out{rustlib}/; fi
EOR

FROM scratch
COPY --from=listed /out /
"#,
            syntax = SYNTAX_IMAGE_LOCKED.noscheme(),
            RUSTUP_DIST_SERVER = RUSTUP_DIST_SERVER!(),
            script = base.script(),
            stage = base.stage(),
        );

        let out = ctx.join(name);
        let mut build = Command::new("docker")
            .args(["buildx", "build", "--progress=plain", "-f-", "-o"])
            .arg(format!("type=local,dest={out}"))
            .arg(ctx)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        build.stdin.take().unwrap().write_all(containerfile.as_bytes()).unwrap();
        let res = build.wait_with_output().unwrap();
        assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));

        let read = |file: &str| fs().read_to_string(&out.join(file)).unwrap();
        let sums: BTreeMap<_, _> = read("sums")
            .lines()
            .map(|line| {
                let (sum, path) = line.split_once("  ").unwrap();
                (path.to_owned(), sum.to_owned())
            })
            .collect();
        let tree = read("types")
            .lines()
            .map(|line| {
                let [ty, mode, link, path] = line.splitn(4, '\t').collect::<Vec<_>>()[..] else {
                    panic!("BUG: unexpected listing line {line:?}")
                };
                let what = match ty {
                    "l" => format!("link -> {link}"),
                    "d" => format!("dir {mode}"),
                    "f" => format!("file {mode} {}", sums[path]),
                    _ => format!("{ty} {mode}"),
                };
                (format!("/{path}"), what)
            })
            .collect();
        let mtimes = read("mtimes")
            .lines()
            .map(|line| {
                let (t, path) = line.split_once('\t').unwrap();
                (format!("/{path}"), t.parse().unwrap())
            })
            .collect();
        let env = read("env")
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(var, val)| (var.to_owned(), val.to_owned()))
            .collect();
        Listed { tree, mtimes, env }
    }

    /// Installs the toolchain online, with `rustup-init`: its `RUN`, and the stage `ADD`ing it.
    ///
    /// `rustup` installs components concurrently, listing them in download-order: sorted here,
    /// as [`super::install_block`] writes them, for the lists to compare. See (closed)
    /// [fix(dist): write lib/rustlib/components in sorted order](https://github.com/rust-lang/rustup/pull/5199)
    fn rustup_init(toolchain: &str, host: &str, args: &str) -> (String, Script) {
        // `rustup-init` (that is `rustup`) 1.29.0
        let checksum = match host {
            "aarch64-unknown-linux-gnu" => {
                "9732d6c5e2a098d3521fca8145d826ae0aaa067ef2385ead08e6feac88fa5792"
            }
            "x86_64-unknown-linux-gnu" => {
                "4acc9acc76d5079515b46346a485974457b5a79893cfb01112423c89aeb5aa10"
            }
            _ => unreachable!("an unexpected host: {host}"),
        };
        let rustup = Stage::new(&format!("rustup-{toolchain}"));
        let install = format!(
            r#"
RUN \
  --mount=from={rustup},src=/rustup-init,dst=/rustup-init \
  <<'EOR'
/rustup-init --verbose -y --no-modify-path --profile minimal --default-toolchain {toolchain} --default-host {host}{args}
chmod -R a+w $RUSTUP_HOME $CARGO_HOME
for f in $RUSTUP_HOME/toolchains/*/lib/rustlib/components; do sort -o "$f" "$f"; done
EOR
"#
        );
        let script = format!(
            r#"
FROM scratch AS {rustup}
ADD --chmod=u+x --checksum=sha256:{checksum} \
  https://static.rust-lang.org/rustup/archive/1.29.0/{host}/rustup-init /rustup-init
"#
        );
        (install, Script { stage: rustup, script: script.trim().to_owned() })
    }
}
