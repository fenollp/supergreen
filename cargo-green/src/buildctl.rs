//! Builds through `buildctl`, BuildKit's own client, with runner `buildkit`: talking to the
//! `buildkitd` at `$BUILDKIT_HOST` (`unix:///run/buildkit/buildkitd.sock` by default). So no
//! Docker CLI is needed, nor any buildx builder: the daemon is the builder.
//!
//! Its flags spell what `docker buildx build`'s do (see [`Green::with_docker_args`]):
//! * the Containerfile comes from a local dir (`--local=dockerfile=…`), not STDIN
//! * `--build-context=name=…` becomes `--opt=context:name=…`, plus `--local=name=dir` for dirs
//!   and `--oci-layout=name=dir` for OCI layouts
//! * `--build-arg=K=V` becomes `--opt=build-arg:K=V`, `--target=` becomes `--opt=target=`
//! * `--cache-from=`/`--cache-to=` become `--import-cache=`/`--export-cache=`
//! * exporting nothing is `--output=type=cacheonly`'s counterpart
//!
//! Builders, caches and images get managed with a `docker` CLI that has buildx, when there's one
//! (see [`Green::cli`]): builds then go to the managed builder's daemon, through its container.
//! Without, there are no builders to set up nor caches nor images to inspect: images get locked
//! by asking their registry.
//!
//! As of 2026-07 no Rust crate implements enough of BuildKit's client side (its gRPC session's
//! `FileSend`, for the tar exporter; local cache backends; named contexts) to do without
//! `buildctl`. See <https://lib.rs/crates/buildkit-client>.

use std::{collections::BTreeSet, process::Stdio};

use camino::Utf8Path;
use log::info;

use crate::{
    build::Sent, cmd::Cmd, green::Green, md::BuildContext, proxies::is_proxy_build_arg,
    runner::Runner, stage::Stage,
};

const BUILD_ARG: &str = "--build-arg=";

impl Green {
    /// `buildctl`'s own flags: before its subcommand's
    pub(crate) fn buildctl_global_args(&self, cmd: &mut Cmd) {
        if let Some(dir) = self.env.get_nonempty(CARGOGREEN_BUILDKIT_TLSDIR!()) {
            cmd.arg(format!("--tlsdir={dir}"));
        }
    }

    /// `buildctl build`'s flags, for what [`Green::with_docker_args`] has buildx do
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn with_buildctl_args(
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
        self.buildctl_global_args(cmd);
        cmd.arg("build");

        // The builtin frontend, which still honors a `# syntax=` line
        cmd.arg("--frontend=dockerfile.v0");
        cmd.arg(format!("--local=dockerfile={sent}"));
        cmd.arg(format!("--opt=filename={}", Sent::FILE));
        // The frontend wants a main context: that dir too (see Sent), as stages read only named ones
        cmd.arg(format!("--local=context={sent}"));

        if self.repro() {
            cmd.arg("--no-cache");
        }

        for img in self.cache.from_images.iter().chain(self.cache.images.iter()) {
            cmd.arg(format!("--import-cache=type=registry,ref={}", img.noscheme()));
        }
        for img in self.cache.to_images.iter().chain(self.cache.images.iter()) {
            // A daemon of its own always exports all of the cache (no `docker` driver here)
            cmd.arg(format!(
                "--export-cache=type=registry,ref={},mode=max,oci-mediatypes=true,image-manifest=true,ignore-error=false",
                img.noscheme()
            ));
        }

        let proxies = self.run_proxies(containerfile);
        let build_args = proxies.build_args().chain(self.base.dist_server.as_ref().map(|server| {
            let server = server.as_str().trim_end_matches('/');
            format!("{BUILD_ARG}{}={server}", RUSTUP_DIST_SERVER!())
        }));
        for arg in build_args {
            cmd.arg(as_buildctl_build_arg(&arg));
        }

        cmd.arg(format!("--opt=target={target}"));

        if out_dir.is_some() {
            cmd.arg("--output=type=tar"); // No dest: to STDOUT
        }
        // else: exporting nothing, as buildx's --output=type=cacheonly

        if let Some(dst) = export {
            cmd.arg(as_buildctl_cache_arg(&self.builder.export_arg(dst)));
        }
        if let Some(ref dirs) = self.paths.dirs
            && self.cachebuildkit()
            && let Some(src) = dirs.runner_cache(target)
        {
            cmd.arg(as_buildctl_cache_arg(&self.builder.import_arg(&src)));
        }

        for context in contexts {
            for arg in context_args(context) {
                cmd.arg(arg);
            }
        }

        if out_dir.is_some() {
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
        } else if !tui {
            cmd.stderr(Stdio::piped()); // tee to Effects.stderr: to try_to_help
        }
        // else: BuildKit's ANSI progress UI
        if !tui {
            cmd.arg("--progress=plain");
        }

        let call = cmd.show();
        let envs = cmd.envs_string(&self.runner.buildnoop_envs());
        if !tui {
            info!("Starting `{envs} {call}`");
            if cmd.verbose {
                eprintln!("Starting `{envs} {call}`");
            }
        }
        let call = recipe_call(&call)
            .replace(cmd.as_std().get_program().to_str().unwrap(), &self.runner.to_string());
        (call, envs)
    }
}

/// What the recipe shows of a call: no host paths, nor what changes nothing of what's built
#[must_use]
fn recipe_call(call: &str) -> String {
    let noops = Runner::Buildkit;
    call.split_whitespace()
        .filter(|flag| !noops.buildnoop_flags().any(|prefix| flag.starts_with(prefix)))
        .filter(|flag| {
            !flag
                .strip_prefix("--opt=build-arg:")
                .is_some_and(|arg| is_proxy_build_arg(&format!("{BUILD_ARG}{arg}")))
        })
        .filter(|flag| !flag.starts_with("--tlsdir="))
        .filter(|flag| !flag.starts_with("--opt=target="))
        .filter(|flag| !flag.starts_with("--opt=filename="))
        .filter(|flag| !flag.starts_with("--local=") && !flag.starts_with("--oci-layout="))
        // Results given in place of recipes: the final path has the recipes
        .filter(|flag| {
            !["out-", "chunk-", "unpacked="]
                .iter()
                .any(|given| flag.starts_with(&format!("--opt=context:{given}")))
        })
        .filter(|flag| *flag != "--progress=plain")
        .map(|flag| if flag.starts_with("--output=") { "--output=." } else { flag })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `--build-arg=K=V` as `--opt=build-arg:K=V`
#[must_use]
pub(crate) fn as_buildctl_build_arg(arg: &str) -> String {
    let kv = arg.strip_prefix(BUILD_ARG).expect("PROOF: a --build-arg=");
    format!("--opt=build-arg:{kv}")
}

/// `--cache-from=…`/`--cache-to=…` as `--import-cache=…`/`--export-cache=…`
#[must_use]
fn as_buildctl_cache_arg(arg: &str) -> String {
    if let Some(spec) = arg.strip_prefix("--cache-from=") {
        return format!("--import-cache={spec}");
    }
    let spec = arg.strip_prefix("--cache-to=").expect("PROOF: a --cache-to=");
    format!("--export-cache={spec}")
}

/// A named context's flags: a frontend option, plus whatever the session has to serve
#[must_use]
fn context_args(BuildContext { name, uri }: &BuildContext) -> Vec<String> {
    let uri = uri.as_str();
    if uri.starts_with("docker-image://") {
        return vec![format!("--opt=context:{name}={uri}")];
    }
    if let Some((dir, digest)) =
        uri.strip_prefix("oci-layout://").and_then(|layout| layout.rsplit_once('@'))
    {
        return vec![
            format!("--oci-layout={name}={dir}"),
            format!("--opt=context:{name}=oci-layout://{name}@{digest}"),
        ];
    }
    vec![format!("--local={name}={uri}"), format!("--opt=context:{name}=local:{name}")]
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;

    use super::{as_buildctl_cache_arg, context_args};
    use crate::{
        cmd::Cmd,
        dirs::{Dirs, Paths},
        green::Green,
        md::BuildContext,
        runner::Runner,
        stage::Stage,
        sys::{Sys, fake::FakeFs},
    };

    fn context(name: &str, uri: &str) -> BuildContext {
        BuildContext { name: Stage::new(name), uri: uri.into() }
    }

    #[test]
    fn contexts_of_all_kinds() {
        let args = |name, uri| context_args(&context(name, uri)).join(" ");
        assert_eq!(
            args("cwd-01", "/home/u/mycrate"),
            "--local=cwd-01=/home/u/mycrate --opt=context:cwd-01=local:cwd-01"
        );
        assert_eq!(
            args("rust-base", "docker-image://docker.io/library/rust:1@sha256:ab"),
            "--opt=context:rust-base=docker-image://docker.io/library/rust:1@sha256:ab"
        );
        assert_eq!(
            args("out-01", "oci-layout:///cas/01/out-01@sha256:cd"),
            "--oci-layout=out-01=/cas/01/out-01 --opt=context:out-01=oci-layout://out-01@sha256:cd"
        );
    }

    #[test]
    fn runner_caches() {
        let green = Green::default();
        let dst = Utf8Path::new("/cache/out-01");
        assert!(
            as_buildctl_cache_arg(&green.builder.import_arg(dst))
                .starts_with("--import-cache=type=local,src=/cache/out-01")
        );
        assert!(
            as_buildctl_cache_arg(&green.builder.export_arg(dst))
                .starts_with("--export-cache=type=local,dest=/cache/out-01,")
        );
    }

    /// The full call, then what the recipe shows of it (both `(call, envs)`).
    fn args(green: &Green, out_dir: bool) -> String {
        let mut cmd = Cmd::fake("/usr/bin/buildctl");
        let contexts = [
            context("cwd-0000000000000001", "/home/u/mycrate"),
            context("out-0000000000000002", "oci-layout:///cas/00/out-0000000000000002@sha256:ef"),
        ]
        .into();
        let target = Stage::output(1_u64.into());
        let (call, envs) = green.with_buildctl_args(
            &mut cmd,
            Utf8Path::new("/tmp/x/x.Dockerfile"),
            Utf8Path::new("/run/cargo-green/sent"),
            &target,
            &contexts,
            out_dir.then_some(Utf8Path::new("/home/u/mycrate/target/debug/deps")),
            None,
            false,
        );
        format!("{}\n{call}\n{envs}\n", cmd.show().replace(' ', "\n  "))
    }

    #[test]
    fn build_args() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        fs.file("/tmp/x/x.Dockerfile", "FROM a\nRUN --network=none \\\n  true\n");
        let mut green = Green { runner: Runner::Buildkit, ..Default::default() };
        green.paths = Paths { dirs: Some(Dirs::faked()), ..Default::default() };
        green.base.dist_server = Some("https://rsproxy.cn".parse().unwrap());
        snapbox::assert_data_eq!(
            args(&green, true),
            snapbox::str![[r#"
/usr/bin/buildctl
  build
  --frontend=dockerfile.v0
  --local=dockerfile=/run/cargo-green/sent
  --opt=filename=Containerfile
  --local=context=/run/cargo-green/sent
  --opt=build-arg:RUSTUP_DIST_SERVER=https://rsproxy.cn
  --opt=target=out-0000000000000001
  --output=type=tar
  --local=cwd-0000000000000001=/home/u/mycrate
  --opt=context:cwd-0000000000000001=local:cwd-0000000000000001
  --oci-layout=out-0000000000000002=/cas/00/out-0000000000000002
  --opt=context:out-0000000000000002=oci-layout://out-0000000000000002@sha256:ef
  --progress=plain
buildkit build --frontend=dockerfile.v0 --output=. --opt=context:cwd-0000000000000001=local:cwd-0000000000000001


"#]]
        );
    }
}
