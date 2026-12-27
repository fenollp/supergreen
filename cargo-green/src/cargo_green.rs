use std::{collections::BTreeSet, mem};

use anyhow::{Error, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{debug, info, warn};

use crate::{
    PKG, REPO, VSN,
    add::{apt::exactly_versioned, is_alpine},
    all_our_envs::{
        CARGOGREEN_BUILDER_IMAGE, CARGOGREEN_EXPERIMENT, CARGOGREEN_FINAL_PATH,
        CARGOGREEN_SYNTAX_IMAGE, find_unknowns,
    },
    base_image::{BASE_IMAGE, BASE_IMAGE_LOCKED, RustBase, baseline},
    checkouts,
    containerfile::Containerfile,
    cratesio::{self},
    dirs::{Dirs, cargo_home},
    doctor,
    experiments::EXPERIMENTS,
    r#final::Final,
    green::{Green, validate_csv},
    image_uri::{SYNTAX_IMAGE_LOCKED, fetch_digest},
    lockfile::{CargoLock, Crate},
    remote::RemoteDaemon,
    runner::Runner,
    runner_limits::reserve_for,
    rustup::Pinned,
    stage::{Script, Stage},
    supergreen,
    sys::fs,
};

pub(crate) struct Startup {
    pub(crate) toolchain: Pinned,
    pub(crate) rustup_home: Utf8PathBuf,
    pub(crate) wroot: Utf8PathBuf,
    pub(crate) verbose: bool,
    pub(crate) runner: Runner,
    pub(crate) dirs: Option<Dirs>,
}

pub(crate) async fn main(
    green: &mut Green,
    Startup { toolchain, rustup_home, wroot, verbose, runner, dirs }: Startup,
    remote: Option<&RemoteDaemon>,
) -> Result<Option<Error>> {
    green.computed.paths.wroot = wroot;

    // Needed by every cmd call below
    green.computed.verbose = verbose;
    green.computed.color = green.env.color();

    // Fail early rather than once the build is done
    // TODO? provide a way to export final as flatpack
    if let Some(path) = green.env(CARGOGREEN_FINAL_PATH!()) {
        green.r#final.path = Some(Final::path_from_env(path, CARGOGREEN_FINAL_PATH)?);
    }

    green.runner = runner;
    green.find_cli().await;

    green.computed.paths.cargo_home = cargo_home()?;
    if supergreen::doctoring() {
        doctor::first_step(green.computed.color, &green.computed.paths)?; // Doctor reports on these, rather than fixing them
    } else {
        green.computed.paths.setup()?;
    }
    green.computed.paths.dirs = dirs;

    green.computed.pool = remote.and_then(|r| r.pooled(runner, green.computed.paths.dirs.as_ref()));

    validate_csv(&mut green.experiment, CARGOGREEN_EXPERIMENT!(), &green.env)?;
    let (known, nopes): (Vec<_>, Vec<_>) = mem::take(&mut green.experiment)
        .into_iter()
        .partition(|ex| EXPERIMENTS.contains(&ex.as_str()));
    green.experiment = known;
    if !nopes.is_empty() {
        green.warn(&format!(
            "{CARGOGREEN_EXPERIMENT} contains unknown experiment names, ignoring: {nopes:?}"
        ));
    }
    green.experiments_go_together()?;

    green.computed.paths.norewrite = green.norewrite();

    match init(green, &toolchain, &rustup_home, remote).await {
        Err(e) if supergreen::doctoring() => Ok(Some(e)),
        res => res.map(|()| None),
    }
}

/// Finish bootstrapping
/// We stopped short earlier so `doctor` can report /all while staying read-only/
async fn init(
    green: &mut Green,
    toolchain @ Pinned { name, .. }: &Pinned,
    rustup_home: &Utf8Path,
    remote: Option<&RemoteDaemon>,
) -> Result<()> {
    if let Some(builder_image) = green.env(CARGOGREEN_BUILDER_IMAGE!()) {
        let img = builder_image
            .try_into()
            .map_err(|e| anyhow!("{CARGOGREEN_BUILDER_IMAGE}={builder_image:?} {e}"))?;
        // Don't use 'maybe_lock_image', only 'fetch_digest': cmd uses builder.
        green.builder.image = Some(fetch_digest(&green.runner, &img).await?);
    }

    let builder = green.runner_env(BUILDX_BUILDER!()).map(ToOwned::to_owned);
    if !supergreen::creating_builder() {
        green.maybe_setup_builder(builder.as_deref(), remote, reserve_for(green)).await?;
        green.maybe_inspect_builder().await?;
    }

    if let Some(syntax) = green.env(CARGOGREEN_SYNTAX_IMAGE!()) {
        green.syntax =
            syntax.try_into().map_err(|e| anyhow!("{CARGOGREEN_SYNTAX_IMAGE}={syntax:?} {e}"))?;
    }
    if green.syntax.is_empty() {
        // TODO: dynamically lock, if network is up.
        green.syntax = SYNTAX_IMAGE_LOCKED.clone();
    }
    // Use local hashed image if one matching exists locally
    green.syntax = green.maybe_lock_image(&green.syntax).await?;
    // otherwise default to a hash found through some Web API
    green.syntax = fetch_digest(&green.runner, &green.syntax).await?;

    if !green.base.image.locked() {
        if green.base.image.as_str() == BASE_IMAGE.as_str() {
            // TODO: dynamically lock, if network is up.
            green.base.image = BASE_IMAGE_LOCKED.clone();
        }
        let base = green.maybe_lock_image(&green.base.image).await?;
        green.base.image = fetch_digest(&green.runner, &base).await?;
    }

    let packages = baseline().union(&green.add).apt;
    if supergreen::needs_base() && !is_alpine(&green.base.image) && !packages.is_empty() {
        let image = green.base.image.clone();
        if green.runner.is_none() {
            // Nothing to resolve them with, yet results of bases that pinned them are reused
            green.computed.debs = green.pinned_debs(&image, &packages);
        } else {
            match green.pin_debs(&image, &packages).await {
                Ok(debs) => green.computed.debs = Some(debs),
                // Installing online would get these from elsewhere than the image's snapshot, if at all
                Err(e) if packages.iter().any(|p| exactly_versioned(p)) => {
                    let exact: Vec<_> = packages.iter().filter(|p| exactly_versioned(p)).collect();
                    bail!(
                        "Failed pinning OS packages, some asking for exact versions {exact:?}: {e}"
                    )
                }
                // Else Nix would build without them, linking against Nix's own
                Err(e) if green.runner.is_nix() && !green.nixcrates() => {
                    bail!("Nix builds have no network: OS packages must get pinned, yet {e}")
                }
                Err(e) => green.warn(&format!(
                    "installing OS packages online, as they couldn't be pinned: {e}"
                )),
            }
        }
    }

    green.computed.toolchain = Some(toolchain.to_owned());
    for component in toolchain.installed_that_build(rustup_home) {
        if !green.components.contains(&component) {
            green.components.push(component);
        }
    }
    green.components.sort();
    if green.norewrite() {
        // Then bases install the toolchain where the host has it: where std's sources are ends
        // up in what rustc builds. And builds see the host's `$CARGO_HOME`, as rustup sets it.
        green.computed.rustup_home = Some(rustup_home.to_owned());
        green.computed.cargo_home = Some(green.computed.paths.cargo_home.clone());
    }
    green.computed.dist_server = green.dist_server_mirror()?;
    green.computed.dist = Some(toolchain.dist(&green.components, rustup_home).map_err(|e| {
        anyhow!("Failed finding toolchain {name}'s archives, please report to {REPO}: {e}")
    })?);
    if green.runner.is_nix()
        && !green.nixcrates()
        && green.computed.debs.is_some()
        && let Some(dirs) = green.computed.paths.dirs.as_mut()
    {
        // Nix then builds bases whole, from their image: results are BuildKit's bits
        dirs.results_suffix = None;
    }
    green.computed.rust = Some(green.make_rust_base(None)?);

    let unknowns = find_unknowns(&green.env);
    if !unknowns.is_empty() {
        bail!("Ignored environment variable(s): {}", unknowns.join(" "))
    }

    Ok(())
}

impl Green {
    /// Fills the builder's cache with what builds start from.
    /// * no Cargo.lock needed, but fetches its crates and git dependencies if given
    /// * pull images as they are given (maybe locked)
    /// * TODO: push caches (tags?) ~ find last containerfile and rerun that build with cacheto
    ///
    /// Besides the host's, pulls the bases of `targets`. Wrappers make the base of whatever they
    /// build for, so a target missing here only isn't pulled ahead of time.
    pub(crate) async fn prebuild(
        &self,
        lock: Option<&CargoLock>,
        targets: &[String],
    ) -> Result<()> {
        info!("{PKG}@{VSN} original args: {:?} wroot={:?}", self.env, self.computed.paths.wroot);

        let crates = lock.map(CargoLock::crates).unwrap_or_default();
        info!("found {} packages", crates.len());
        let gits = lock.map(CargoLock::gits).unwrap_or_default();
        info!("found {} git repositories", gits.len());

        let mut bases = vec![self.rust_base().clone()];
        for target in targets {
            let base = self.rust_base_for(Some(target))?;
            if !bases.contains(&base) {
                bases.push(base);
            }
        }

        let stage = Stage::prebuild();
        let containerfile = self.prebuild_containerfile(&stage, &bases, &crates, &gits);

        self.gc_sentinels();
        let sentinel = self.sentinel_path(&format!("{stage}-{}", containerfile.hashed()), "done");
        info!("checking the existence of {sentinel}");
        if sentinel.exists() {
            let _ = fs().touch(&sentinel); // Still in use
            return Ok(());
        }

        let path = sentinel.with_extension("Dockerfile");
        containerfile.write_to(&path)?;

        if !self.runner.is_buildkit() {
            info!("Skipping prebuild (runner:{})", self.runner);
            return Ok(());
        }
        self.build_cacheonly(&path, &stage)
            .await
            .inspect(|()| {
                if let Err(e) = fs().write(&sentinel, "") {
                    warn!("Failed creating sentinel {sentinel}: {e}")
                }
            })
            .map_err(|e| anyhow!("{path}\n\nUnable to prebuild: {e}"))
    }

    /// `ADD`s what builds `ADD` (crates and git dependencies, as (URL, commit)), the same way.
    fn prebuild_containerfile(
        &self,
        stage: &Stage,
        bases: &[RustBase],
        crates: &[Crate],
        gits: &[(String, String)],
    ) -> Containerfile {
        let mut containerfile = self.new_containerfile();

        // Bases alike share some stages: each gets defined once
        let mut defined = BTreeSet::new();
        for Script { stage, script } in bases.iter().flat_map(|base| &base.stages) {
            if defined.insert(stage) {
                containerfile.pushln(script);
            }
        }

        let crates = crates.iter().map(|Crate { name, version, checksum }| {
            let name_dash_version = format!("{name}-{version}");
            debug!("will fetch crate {name_dash_version}");
            cratesio::add_step(name, &name_dash_version, checksum)
        });
        let gits = gits.iter().map(|(repo, commit)| {
            debug!("will fetch {repo} at {commit}");
            checkouts::add_step(repo, commit)
        });
        let adds: Vec<_> = crates.chain(gits).collect();

        let stager = |i| format!("{stage}-{i}");
        // 127: https://github.com/docker/docs/issues/8230
        let leaves = adds.chunks(127).len();
        for (i, adds) in adds.chunks(127).enumerate() {
            containerfile.push(&format!("FROM scratch AS {}\n", stager(i)));
            for add in adds {
                containerfile.pushln(add.trim());
            }
        }

        containerfile.push(&format!("FROM scratch AS {stage}\n"));
        for leaf in 0..leaves {
            containerfile.push(&format!("COPY --link --from={stg} / /{stg}\n", stg = stager(leaf)));
        }
        for base in bases {
            containerfile.push(&format!("COPY --link --from={stg} / /{stg}\n", stg = base.stage()));
        }
        containerfile
    }
}

#[cfg(test)]
mod all_your_base_are_belong_to_us {
    use anyhow::Result;

    use crate::{
        green::{Computed, Green},
        lockfile::Crate,
        runner::Runner,
        rustup::Pinned,
        stage::Stage,
        sys::{Sys, fake::FakeFs},
    };

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const ARM: &str = "aarch64-unknown-linux-gnu";
    const MUSL: &str = "armv7-unknown-linux-musleabihf";

    #[test]
    fn fetches_git_dependencies_as_builds_do() {
        let crates: Vec<_> = (0..126)
            .map(|i| Crate {
                name: format!("c{i}"),
                version: "1.0.0".to_owned(),
                checksum: "0".repeat(64),
            })
            .collect();
        let commit = "df9b810011cd416b8e3fc02911f2f496acb8475e";
        let gits: Vec<_> =
            (0..2).map(|i| (format!("https://github.com/o/repo{i}"), commit.to_owned())).collect();

        let green = Green::default();
        let containerfile = green.prebuild_containerfile(&Stage::prebuild(), &[], &crates, &gits);

        assert_snapshots_eq!(
            containerfile.as_str(),
            snapbox::str![[r#"
...
FROM scratch AS prebuild-0
ADD --chown=0:0 --unpack --checksum=sha256:0000000000000000000000000000000000000000000000000000000000000000 \
  https://static.crates.io/crates/c0/c0-1.0.0.crate /
...
  https://static.crates.io/crates/c125/c125-1.0.0.crate /
ADD --keep-git-dir=false \
  https://github.com/o/repo0.git#df9b810011cd416b8e3fc02911f2f496acb8475e /
FROM scratch AS prebuild-1
ADD --keep-git-dir=false \
  https://github.com/o/repo1.git#df9b810011cd416b8e3fc02911f2f496acb8475e /
FROM scratch AS prebuild
COPY --link --from=prebuild-0 / /prebuild-0
COPY --link --from=prebuild-1 / /prebuild-1

"#]]
        );
    }

    #[test]
    fn fetches_a_lone_crate() {
        let crates =
            [Crate { name: "c".to_owned(), version: "1.0.0".to_owned(), checksum: "0".repeat(64) }];

        let green = Green::default();
        let containerfile = green.prebuild_containerfile(&Stage::prebuild(), &[], &crates, &[]);

        assert_snapshots_eq!(
            containerfile.as_str(),
            snapbox::str![[r#"
...
FROM scratch AS prebuild-0
ADD --chown=0:0 --unpack --checksum=sha256:0000000000000000000000000000000000000000000000000000000000000000 \
  https://static.crates.io/crates/c/c-1.0.0.crate /
FROM scratch AS prebuild
COPY --link --from=prebuild-0 / /prebuild-0

"#]]
        );
    }

    #[tokio::test]
    async fn builds_the_base_of_each_target_once() -> Result<()> {
        let toolchain = Some(Pinned::parse(&format!("1.99.0-{HOST}"))?);
        let computed =
            Computed { toolchain, dist: Some(crate::rustup::faked()), ..Default::default() };
        let mut green = Green { runner: Runner::None, computed, ..Default::default() };
        green.computed.rust = Some(green.make_rust_base(None)?);
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });

        green.prebuild(None, &[ARM, HOST, MUSL, ARM].map(ToOwned::to_owned)).await?;

        let path = fs.written().into_iter().find(|p| p.extension() == Some("Dockerfile")).unwrap();
        let containerfile = fs.read(&path).unwrap();
        for target in [None, Some(ARM), Some(MUSL)] {
            let stg = green.rust_base_for(target)?.stage().clone();
            assert_eq!(
                containerfile.matches(&format!(" AS {stg}\n")).count(),
                1,
                "{containerfile}"
            );
            let copy = format!("COPY --link --from={stg} / /{stg}\n");
            assert_eq!(containerfile.matches(&copy).count(), 1, "{containerfile}");
        }
        assert_eq!(containerfile.matches(" / /rust-").count(), 3, "{containerfile}");
        Ok(())
    }
}
