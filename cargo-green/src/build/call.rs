//! Build calls' arguments, and what recipes show of them

use std::{collections::BTreeSet, process::Stdio};

use camino::Utf8Path;
use log::info;

use super::sent::Sent;
use crate::{
    builder::Driver,
    cmd::Cmd,
    green::Green,
    md::BuildContext,
    proxies::{Proxies, any_run_has_network},
    stage::Stage,
    sys::fs,
};

/// A build call's arguments, each along with what recipes show of it: what changes what gets
/// built, none of what's the host's (paths, caches, proxies, ...)
#[derive(Debug, Default)]
pub(crate) struct Call(Vec<(String, Option<String>)>);

impl Call {
    /// An argument recipes show as is
    pub(crate) fn shown(&mut self, arg: impl Into<String>) {
        let arg = arg.into();
        self.0.push((arg.clone(), Some(arg)));
    }

    /// An argument recipes show as `shown`
    pub(crate) fn shown_as(&mut self, arg: impl Into<String>, shown: &str) {
        self.0.push((arg.into(), Some(shown.to_owned())));
    }

    /// An argument recipes don't show
    pub(crate) fn hidden(&mut self, arg: impl Into<String>) {
        self.0.push((arg.into(), None));
    }

    pub(crate) fn args(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(arg, _)| arg.as_str())
    }

    /// The call as recipes show it, `program` first
    #[must_use]
    pub(crate) fn recipe(&self, program: &str) -> String {
        let shown = self.0.iter().filter_map(|(_, shown)| shown.as_deref());
        [program].into_iter().chain(shown).collect::<Vec<_>>().join(" ")
    }
}

/// Whether a context is of results given in place of their recipes: recipes don't show these, as
/// the final path has the recipes
#[must_use]
pub(crate) fn is_given(name: &Stage) -> bool {
    let name = name.as_str();
    name.starts_with("out-") || name.starts_with("chunk-") || name == "unpacked"
}

impl Green {
    /// The proxy settings for `RUN`s of this Containerfile: none unless one has network access
    pub(crate) fn run_proxies(&self, containerfile: &Utf8Path) -> Proxies {
        let remote = || self.env.remote_daemon(self.runner).ok().flatten();
        let has_network =
            || fs().read_to_string(containerfile).is_ok_and(|script| any_run_has_network(&script));
        if Proxies::from_env(&self.env).is_empty() || !has_network() {
            return Proxies::default();
        }
        Proxies::for_daemon(&self.env, remote().as_ref())
    }

    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub(crate) fn with_docker_args(
        &self,
        cmd: &mut Cmd,
        containerfile: &Utf8Path,
        sent: &Utf8Path,
        target: &Stage,
        contexts: &BTreeSet<BuildContext>,
        out_dir: Option<&Utf8Path>,
        export: Option<&Utf8Path>,
        tui: bool,
    ) -> (String, String) {
        //TODO: if allowing additional-build-arguments, deny: --build-arg=BUILDKIT_SYNTAX=
        let mut call = Call::default();
        call.shown("build");

        if self.repro() {
            call.hidden("--no-cache");
        }

        for img in self.cache.from_images.iter().chain(self.cache.images.iter()) {
            let img = img.noscheme();
            call.hidden(format!("--cache-from=type=registry,ref={img}"));
        }

        if !self.cache.to_images.is_empty() || !self.cache.images.is_empty() {
            let maxready =
                self.computed.builder_driver.as_ref().is_some_and(|d| *d != Driver::default());
            for img in self.cache.to_images.iter().chain(self.cache.images.iter()) {
                let img = img.noscheme();
                call.hidden(format!(
                    "--cache-to=type=registry,ref={img}{mode}{compression},ignore-error={ignore_error},{manifest}",

                    // ERROR: Cache export is not supported for the docker driver.
                    // Switch to a different driver, or turn on the containerd image store, and try again.
                    // Learn more at https://docs.docker.com/go/build-cache-backends/
                    mode = if maxready { ",mode=max" } else { "" },

                    // TODO? compression=zstd,force-compression=true
                    compression = "",

                    // Some registries reject manifest lists as caches: export an OCI image manifest.
                    // The default since BuildKit v0.21 (April 2025): set for older builders too.
                    // * <https://github.com/moby/buildkit/issues/2251>
                    // * <https://github.com/moby/buildkit/pull/3724>
                    // * <https://gitlab.com/gitlab-org/container-registry/-/issues/407>
                    manifest = "oci-mediatypes=true,image-manifest=true",

                    // TODO? if error when registry is unreachable, possible setting language: =1:my.org;0:some.org 1|0
                    ignore_error = "false",
                ));

                if maxready {
                    continue;
                }

                // TODO: include enough info for repro
                // => rustc shortcommit, ..?
                // Can buildx give list of all inputs? || short hash(dockerfile + call + envs)
                //TODO: include --target=platform in image tag, per: https://github.com/docker/buildx/discussions/1382
                call.shown(format!("--tag={img}:{target}"));

                if self.is_primary() {
                    // MAY tag >1 times
                    call.shown(format!("--tag={img}:latest"));
                }
            }
            if !maxready {
                call.shown("--build-arg=BUILDKIT_INLINE_CACHE=1"); // https://docs.docker.com/build/cache/backends/inline
                call.shown("--load"); //FIXME: this should not be needed
            }
        }

        if false {
            // TODO: https://docs.docker.com/build/attestations/
            call.shown("--provenance=mode=max");
            call.shown("--sbom=true");
        }
        //cmd.arg("--metadata-file=/tmp/meta.json"); => {"buildx.build.ref": "default/default/o5c4435yz6o6xxxhdvekx5lmn"}

        //TODO? --annotation=(PLATFORM=)KEY=VALUE

        // How downloads get there, not what they are
        for arg in self.run_proxies(containerfile).build_args() {
            call.hidden(arg);
        }

        if let Some(ref server) = self.computed.dist_server {
            let server = server.as_str().trim_end_matches('/');
            call.hidden(format!("--build-arg={}={server}", RUSTUP_DIST_SERVER!()));
        }

        call.hidden("--platform=local");
        call.hidden("--pull=false");
        call.hidden(format!("--target={target}"));

        // // https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry#labelling-container-images
        // cmd.arg(format!("--label=org.opencontainers.image.description={target}"));

        if out_dir.is_some() {
            call.shown_as("--output=type=tar", "--output=.");
        } else {
            // https://docs.docker.com/build/exporters/#cache-only-export
            call.shown_as("--output=type=cacheonly", "--output=.");
        }

        if let Some(dst) = export {
            call.hidden(self.builder.export_arg(dst));
        }
        if let Some(ref dirs) = self.computed.paths.dirs
            && self.runner.is_buildkit()
            && self.cachebuildkit()
            && let Some(src) = dirs.runner_cache(target)
        {
            call.hidden(self.builder.import_arg(&src));
        }

        // cmd.arg("--build-arg=BUILDKIT_MULTI_PLATFORM=1"); // "deterministic output"? adds /linux_amd64/ to extracted cratesio

        // TODO: do without local Docker-compatible CLI
        // https://github.com/pyaillet/doggy
        // https://lib.rs/crates/bollard

        for BuildContext { name, uri } in contexts {
            let arg = format!("--build-context={name}={uri}");
            if is_given(name) {
                call.hidden(arg);
            } else {
                call.shown(arg);
            }
        }

        // Neither via STDIN (see Sent): the filesystem context is the dir of the file, empty but for it
        call.hidden(format!("--file={}", sent.join(Sent::FILE)));
        call.shown_as(sent.as_str(), "-");
        cmd.args(call.args());
        if out_dir.is_some() {
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
        } else if !tui {
            cmd.stderr(Stdio::piped()); // tee to Effects.stderr: to try_to_help
        }
        // else: BuildKit's ANSI progress UI

        let shown = cmd.show();
        let envs = cmd.envs_string(&self.runner.buildnoop_envs());
        if !tui {
            info!("Starting `{envs} {shown}` (of {containerfile})");
            if cmd.verbose {
                eprintln!("Starting `{envs} {shown}` (of {containerfile})");
            }
        }
        let call = call.recipe(&self.runner.to_string());

        (call, envs)
    }
}

#[cfg(test)]
mod now_you_see_me {
    use super::Call;

    #[test]
    fn calls_show_only_what_recipes_show() {
        let mut call = Call::default();
        call.shown("build");
        call.hidden("--cache-from=type=registry,ref=r.io/x");
        call.shown("--build-arg=A=with spaces");
        call.shown_as("/run/cargo-green/sent", "-");
        let args: Vec<_> = call.args().collect();
        assert_eq!(
            args,
            [
                "build",
                "--cache-from=type=registry,ref=r.io/x",
                "--build-arg=A=with spaces",
                "/run/cargo-green/sent"
            ]
        );
        assert_eq!(call.recipe("docker"), "docker build --build-arg=A=with spaces -");
    }
}

#[cfg(test)]
mod docker_args {
    use camino::Utf8Path;

    use crate::{
        build::Sent,
        builder::Driver,
        cache::Cache,
        cmd::Cmd,
        dirs::{Dirs, Paths},
        green::{Computed, Green},
        md::{BuildContext, ContextDir},
        redact::Vars,
        runner::Runner,
        stage::Stage,
        sys::{Sys, fake::FakeFs},
    };

    /// The full call, then what the recipe shows of it (both `(call, envs)`).
    fn args(green: &Green, out_dir: bool, export: bool) -> String {
        let mut cmd = Cmd::fake("/usr/bin/docker");
        let contexts = [
            BuildContext {
                name: Stage::new("cwd-0000000000000001"),
                uri: "/home/u/mycrate".into(),
            },
            BuildContext { name: Stage::new("cwd-0000000000000002"), uri: "/home/u/other".into() },
        ]
        .into();
        let target = Stage::output(1_u64.into());
        let (call, envs) = green.with_docker_args(
            &mut cmd,
            Utf8Path::new("/x.Dockerfile"),
            Utf8Path::new("/run/cargo-green/sent"),
            &target,
            &contexts,
            out_dir.then_some(Utf8Path::new("/home/u/mycrate/target/debug/deps")),
            export.then_some(Utf8Path::new("/cache/out-0000000000000001")),
            false,
        );
        format!("{}\n{call}\n{envs}\n", cmd.show().replace(' ', "\n  "))
    }

    fn images(names: &[&str]) -> Vec<crate::image_uri::ImageUri> {
        names.iter().map(|n| format!("docker-image://{n}").try_into().unwrap()).collect()
    }

    /// The password shows in none of what gets logged nor written
    #[test]
    fn with_proxies() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let env = [(https_proxy!(), "http://me:pw@p:3128"), (NO_PROXY!(), "a, .b")].into();
        let mut green = Green { env, runner: Runner::Docker, ..Default::default() };
        let shown = |green: &Green, script: &str| {
            fs.file("/x.Dockerfile", script);
            args(green, true, false).replace("\n  ", " ")
        };

        let closed = shown(&green, "FROM a\nRUN --network=none \\\n  true\n");
        assert!(!closed.contains("--build-arg"), "{closed}");

        let open = shown(&green, "FROM a\nRUN \\\n  true\n");
        let (full, recipe) = open.split_once('\n').unwrap();
        let proxies = "--build-arg=NO_PROXY=a,.b --build-arg=https_proxy=http://me:***@p:3128";
        assert!(full.contains(proxies), "{full}");
        assert!(!recipe.to_lowercase().contains("proxy"), "{recipe}");

        green.env = Vars::from([(DOCKER_HOST!(), "ssh://me@h"), (https_proxy!(), "http://p:3128")]);
        let far = shown(&green, "FROM a\nRUN \\\n  true\n");
        assert!(!far.contains("--build-arg"), "{far}");
    }

    #[test]
    fn with_a_rustup_mirror() {
        let _guard = Sys::install(Sys::fake());
        let mut green = Green::default();
        green.computed.dist_server = Some("https://rsproxy.cn".parse().unwrap());
        assert_snapshots_eq!(
            args(&green, true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --build-arg=RUSTUP_DIST_SERVER=https://rsproxy.cn
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    /// What builds read: no `##` line, in a dir gone once done with
    #[test]
    fn sent_without_our_lines() {
        let tmp = ContextDir::new("test-sent").unwrap();
        let paths = Paths {
            dirs: Some(Dirs { var_run: tmp.0.clone(), ..Dirs::faked() }),
            ..Default::default()
        };
        let sent = Sent::of(&paths, "# syntax=s\n## md\nFROM a\n## more\nRUN b\n").unwrap();
        let dir = sent.dir().to_owned();
        assert!(dir.starts_with(&tmp.0), "{dir}");
        let read = std::fs::read_to_string(dir.join(Sent::FILE)).unwrap();
        assert_eq!(read, "# syntax=s\nFROM a\nRUN b\n");
        drop(sent);
        assert!(!dir.exists(), "{dir}");
    }

    #[test]
    fn by_default() {
        let _guard = Sys::install(Sys::fake());
        assert_snapshots_eq!(
            args(&Green::default(), true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    #[test]
    fn cache_images_with_the_docker_driver() {
        let _guard = Sys::install(Sys::fake());
        let green = Green {
            cache: Cache {
                from_images: images(&["r.io/from"]),
                to_images: images(&["r.io/to"]),
                images: images(&["r.io/both"]),
            },
            env: [("CARGO_PRIMARY_PACKAGE", "1")].into(),
            ..Default::default()
        };
        assert_snapshots_eq!(
            args(&green, true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --cache-from=type=registry,ref=r.io/from
  --cache-from=type=registry,ref=r.io/both
  --cache-to=type=registry,ref=r.io/to,ignore-error=false,oci-mediatypes=true,image-manifest=true
  --tag=r.io/to:out-0000000000000001
  --tag=r.io/to:latest
  --cache-to=type=registry,ref=r.io/both,ignore-error=false,oci-mediatypes=true,image-manifest=true
  --tag=r.io/both:out-0000000000000001
  --tag=r.io/both:latest
  --build-arg=BUILDKIT_INLINE_CACHE=1
  --load
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --tag=r.io/to:out-0000000000000001 --tag=r.io/to:latest --tag=r.io/both:out-0000000000000001 --tag=r.io/both:latest --build-arg=BUILDKIT_INLINE_CACHE=1 --load --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    #[test]
    fn cache_images_with_another_driver() {
        let _guard = Sys::install(Sys::fake());
        let green = Green {
            computed: Computed {
                builder_driver: Some(Driver::DockerContainer),
                ..Default::default()
            },
            cache: Cache { images: images(&["r.io/both"]), ..Default::default() },
            ..Default::default()
        };
        assert_snapshots_eq!(
            args(&green, true, false),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --cache-from=type=registry,ref=r.io/both
  --cache-to=type=registry,ref=r.io/both,mode=max,ignore-error=false,oci-mediatypes=true,image-manifest=true
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=tar
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }

    #[test]
    fn repro_cacheonly_and_local_cache() {
        let fs = FakeFs::new();
        fs.file("/cache/out-0000000000000001/index.json", "{}");
        let _guard = Sys::install(Sys { fs, ..Sys::fake() });
        let green = Green {
            experiment: vec!["repro".into(), "cachebuildkit".into()],
            computed: Computed {
                builder_driver: Some(Driver::DockerContainer),
                paths: Paths {
                    dirs: Some(Dirs {
                        results: "/results".into(),
                        cas: "/cas".into(),
                        unpacked: "/unpacked".into(),
                        picked: "/picked".into(),
                        stats: "/stats".into(),
                        answers: "/answers".into(),
                        debs: "/debs".into(),
                        buildkit: "/cache".into(),
                        var_run: "/run".into(),
                        results_suffix: None,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_snapshots_eq!(
            args(&green, false, true),
            snapbox::str![[r#"
/usr/bin/docker
  build
  --no-cache
  --platform=local
  --pull=false
  --target=out-0000000000000001
  --output=type=cacheonly
  --cache-to=type=local,dest=/cache/out-0000000000000001,ignore-error=true,mode=max,oci-mediatypes=true,image-manifest=true,compression=gzip,compression-level=0,force-compression=false
  --build-context=cwd-0000000000000001=/home/u/mycrate
  --build-context=cwd-0000000000000002=/home/u/other
  --file=/run/cargo-green/sent/Containerfile
  /run/cargo-green/sent
docker build --output=. --build-context=cwd-0000000000000001=/home/u/mycrate --build-context=cwd-0000000000000002=/home/u/other -


"#]]
        );
    }
}
