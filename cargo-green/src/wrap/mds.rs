use std::{collections::HashSet, time::Instant};

use anyhow::{Result, anyhow, bail};
use camino::Utf8Path;
use log::{debug, info, warn};

use crate::{
    add::retimestamp,
    build::{Built, Effects, STDCOD, STDERR, STDOUT},
    dirs::Paths,
    dotd::is_dotd,
    green::Green,
    md::{Md, MdId},
    redact::{Redacted, Vars},
    runner_limits::explain_if_too_big,
    rustc_arguments::reencode_rustflags,
    stage::Stage,
    stats::{BuildStats, ms_since},
    wrap::{
        build_script::{exe_dance, is_buildrs_executable},
        envs::fmap_env,
    },
};

impl Md {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn call_block(
        &mut self,
        (stage, mut block): (&Stage, String),
        crate_name: Option<&str>,
        paths: &Paths,
        locates_sources: bool,
        green_set_envs: &[String],
        env: &Vars,
        call: &str,
        out_dir: Option<&Utf8Path>,
        bitrepro: bool,
    ) -> Result<()> {
        block.push_str("  <<'EOR'\n");
        block.push_str("export \\\n");

        let mut set: HashSet<_> = [CARGO!(), "RUSTC", RUSTUP_TOOLCHAIN!()].into();
        macro_rules! export_env {
            ($var:expr, $val:expr) => {{
                let just = set.insert($var);
                if just {
                    block.push_str(&format!("  {}={} \\\n", $var, paths.rewrite_env($val)?));
                }
                just
            }};
        }

        let is_run = self.is_buildrs_run();
        for (k, v) in env {
            let Some((k, v)) = fmap_env((k.as_str(), v.as_str()), is_run) else { continue };
            // Like cargo: set even when empty (e.g. `CARGO_PKG_DESCRIPTION` for `env!()`)
            if k == CARGO_ENCODED_RUSTFLAGS!() {
                let v = reencode_rustflags(v, |val| paths.rewrite_str(val))?;
                export_env!(k, &v);
            } else {
                export_env!(k, v);
            }
        }

        // Crates for testing (eg. `snapbox`) rely on $CARGO_RUSTC_CURRENT_DIR
        // (cargo support discontinued since https://github.com/rust-lang/cargo/pull/14799)
        // to locate sources at runtime and we remapped local sources under `VIRTUAL_WROOT`
        if locates_sources {
            let (var, val) = (CARGO_RUSTC_CURRENT_DIR!(), paths.wroot.as_str());
            if export_env!(var, val) {
                warn!("remmapping ${var}={val:?} env");
            }
        }

        for (var, val) in &self.set_envs {
            if export_env!(var, val) {
                warn!("setting rustc-env: ${:?}", Redacted(var, val));
            }
        }

        for var in green_set_envs {
            let Some(val) = env.get(var.as_str()) else { continue };
            if export_env!(var, val) {
                warn!("passing ${:?} env through", Redacted(var, val));
            }
        }

        if false {
            // https://github.com/maelstrom-software/maelstrom/blob/ef90f8a990722352e55ef1a2f219ef0fc77e7c8c/crates/maelstrom-util/src/elf.rs#L4
            for var in ["PATH", "DYLD_FALLBACK_LIBRARY_PATH", "LD_LIBRARY_PATH", "LIBPATH"] {
                let Some(val) = env.get(var) else { continue };
                if export_env!(var, val) {
                    debug!("system env set (skipped): ${:?}", Redacted(var, val));
                }
            }
        }

        block.push_str(&format!("  {}=1\n", CARGOGREEN!())); // Exports terminator

        let out_dir = out_dir.map(|d| paths.rewrite_target_dir(d)).unwrap_or(".".into());
        // TODO: let out_dir = out_dir.map(|_| "$OLDPWD").unwrap_or("$PWD"); whence  https://github.com/moby/buildkit/issues/6698  [frontend] $OLDPWD is unset (after >1 WORKDIR layers)
        let outdir_stdio = format!("{out_dir}/..")
            .replace("./..", "..")
            .replace("/out/..", "")
            .replace("/deps/..", "");
        let outfile = |part: &str| format!("{outdir_stdio}/{part}");

        block.push_str(&format!("{call} \\\n"));
        let (stdout, stderr, stdcod) = (outfile(STDOUT), outfile(STDERR), outfile(STDCOD));
        block.push_str(&format!("  1>{stdout} 2>{stderr} || echo $? >{stdcod}\n"));

        let mdid = self.this();
        if let Some(crate_name) = crate_name
            && is_buildrs_executable(crate_name)
        {
            block.push_str(&exe_dance(mdid, crate_name, &out_dir));
        }

        if bitrepro {
            block.push_str(&touch_what_run_wrote(mdid, is_run, &out_dir, &outdir_stdio));
        }
        block.push_str("EOR\n");

        self.push_block(stage, &block);
        Ok(())
    }

    /// TODO? in Dockerfile, when using outputs:
    /// => skip the COPY (--mount=from=out-08c4d63ed4366a99) use the stage directly
    /// See also: [exporter: add src option to local and tar exporters - #7117](https://github.com/moby/buildkit/pull/7117)
    pub(crate) fn out_block(
        &mut self,
        stage: &Stage,
        prev: &Stage,
        paths: &Paths,
        out_dir: &Utf8Path,
    ) {
        let mut block = format!("FROM scratch AS {stage}\n");
        let out_dir = paths.rewrite_target_dir(out_dir);
        let base = out_dir.file_name().expect("PROOF: out_dir has a file name");
        let up = out_dir.parent().expect("PROOF: out_dir has parents");
        // --parents keeps paths after the ./ pivot
        block.push_str(&format!(
            "COPY --link --parents --from={prev} {up}/./{base} {up}/./[_12] /\n"
        ));
        self.push_block(stage, &block);
    }

    pub(crate) async fn do_build(
        &mut self,
        green: &Green,
        md_path: &Utf8Path,
        containerfile_path: &Utf8Path,
        stage: &Stage,
        out_dir: &Utf8Path,
        store: bool,
    ) -> Result<()> {
        let start = Instant::now();
        let Built {
            call,
            envs,
            effects: Effects { written, stdout, stderr, rustc_envs, progress },
            result,
            built,
        } = green.build_out(containerfile_path, stage, &self.contexts, out_dir).await;
        let building_ms = ms_since(start);
        let built = built.map_err(|e| explain_if_too_big(containerfile_path, e));

        if built.is_ok() {
            progress.check_contexts()?;
            if let Err(e) = progress.check_previous() {
                previous_reran(green, &e, progress.reran())?;
            }
        }

        green
            .maybe_write_final_path(containerfile_path, &self.contexts, &call, &envs)
            .map_err(|e| anyhow!("Failed producing final path: {e}"))?;

        let mut md_ser = None;
        if !written.is_empty() || !stdout.is_empty() || !stderr.is_empty() || !rustc_envs.is_empty()
        {
            self.writes = written;
            self.stdout = stdout;
            self.stderr = stderr;
            self.set_envs = rustc_envs;
            info!("re-opening (RW) crate's md {md_path}");
            md_ser = Some(self.write_to(&green.paths, md_path)?);
        }

        // Now that Md is ready for other processes to use, let's emit to cargo, finally.
        self.stdout.iter().for_each(|line| green.paths.fwd_stdout_to_cargo(line));
        self.stderr.iter().for_each(|line| green.paths.fwd_stderr_to_cargo(line));

        // Results of local code (or built on some) are named the same across edits of it (see
        // `Md::reusable`): stored, they'd be replayed stale.
        let result = result.filter(|_| {
            if !store {
                debug!("not storing the result of local code, nor of crates built on some");
            }
            store
        });

        if built.is_ok() {
            let (mut stats_file, mut stored) = (None, false);
            if let Some(result) = result {
                let storing = async {
                    let md_ser = match md_ser {
                        Some(md_ser) => md_ser,
                        None => self
                            .to_string_pretty()
                            .map_err(|e| anyhow!("Failed serializing Md {md_path}: {e}"))?,
                    };
                    let storing = Instant::now();
                    let wrote = result.finalize(&md_ser).await?;
                    info!("stored result in {}ms", ms_since(storing));
                    Ok::<_, anyhow::Error>(wrote)
                };
                match storing.await {
                    Err(e) => warn!("unable to finish writing result: {e}"),
                    Ok(wrote) => {
                        stored = wrote;
                        stats_file =
                            green.paths.dirs.as_ref().map(|dirs| dirs.stats_from_stage(stage));
                    }
                }
            }

            if let Some(chitchat) = green.paths.chitchat() {
                let stats = BuildStats { remote: green.pool.is_some(), building_ms };
                chitchat.built(self.this(), stats, stats_file.as_deref(), stored);
            }
        }

        let base = green.paths.rewrite_target_dir(out_dir);
        let base = base.file_name().expect("PROOF: out_dir has a file name");
        let bin_name = green.env(CARGO_BIN_NAME!());
        let final_stage = format!(
            "FROM scratch\n{}\n",
            self.writes
                .iter()
                .filter_map(|w| w.file_name().map(|f| (w, f)))
                .filter(|(_, f)| !is_dotd(f))
                .filter(|(_, f)| !f.ends_with(".dwp")) // TODO? should we be dropping this
                .map(|(w, f)| (w, f.replace(&format!("-{}", self.this()), "")))
                .map(|(w, f)| (w, installed_as(bin_name, f)))
                .map(|(src, dst)| format!("COPY --link --from={stage} /{base}/{src} /{dst}"))
                .collect::<Vec<_>>()
                .join("\n")
        );

        green
            .maybe_append_to_final_path(md_path, final_stage)
            .map_err(|e| anyhow!("Failed finishing final path: {e}"))?;

        built
    }
}

/// Names a written file as `cargo install` does: a binary after its target (eg. jxl_cli,
/// cargo-hack, kebab-tool.wasm), whose crate name spells dashes as underscores.
/// Target names have no dots, so what follows the first one is the file's extension.
#[must_use]
fn installed_as(bin_name: Option<&str>, f: String) -> String {
    bin_name
        .filter(|bin| f.split('.').next() == Some(&bin.replace('-', "_")))
        .map(|bin| format!("{bin}{}", &f[bin.len()..]))
        .unwrap_or(f)
}

#[test]
fn installed_as_cargo_install_names_them() {
    for (bin_name, f, installed) in [
        (Some("jxl_cli"), "jxl_cli", "jxl_cli"),
        (Some("cargo-hack"), "cargo_hack", "cargo-hack"),
        (Some("Mixed_Case-tool"), "Mixed_Case_tool", "Mixed_Case-tool"),
        (Some("kebab-tool"), "kebab_tool.wasm", "kebab-tool.wasm"),
        (Some("kebab-tool"), "kebab_tool.exe", "kebab-tool.exe"),
        (Some("snake_tool"), "snake_tool.wasm", "snake_tool.wasm"),
        (Some("kebab-tool"), "libkebab_tool.rlib", "libkebab_tool.rlib"),
        (Some("kebab-tool"), "kebab_tool_extra", "kebab_tool_extra"),
        (None, "my_bin", "my_bin"),
        (None, "libmy_crate.rlib", "libmy_crate.rlib"),
    ] {
        assert_eq!(installed_as(bin_name, f.to_owned()), installed, "{bin_name:?} {f}");
    }
}

/// Maybe BuildKit's GC dropped some previously cached layers,
/// or we switched to another builder since `cargo` built these crates.
/// Only costs time: warns, unless the `rerunsfail` experiment is on.
fn previous_reran(green: &Green, e: &anyhow::Error, reran: (u32, u64)) -> Result<()> {
    if green.rerunsfail() {
        warn!("{e}");
        bail!("{e}\n{}", Md::unkempt(green.paths.target_dir()))
    }
    if let Some(chitchat) = green.paths.chitchat() {
        warn!("{e}");
        chitchat.reran(reran); // Told once for the whole build
    } else {
        green.warn(&e.to_string());
    }
    Ok(())
}

/// What a RUN wrote lands in its layer with the time it was written at.
///
/// Set it to `$SOURCE_DATE_EPOCH`, for the (runner) build cache to be bit-reproducible.
/// Needed neither for cache hits (they're keyed on contents, not mtimes) nor for results
/// (the buildkit tar exporter rewrites their timestamps). See `doctor` for more.
// TODO: [COPY --rewrite-timestamp ... to apply SOURCE_DATE_EPOCH build arg value to the timestamps of the files](https://github.com/moby/buildkit/issues/6348)
#[must_use]
fn touch_what_run_wrote(
    mdid: MdId,
    is_run: bool,
    out_dir: &Utf8Path,
    outdir_stdio: &str,
) -> String {
    let touch = retimestamp();
    let mut block = format!("{touch} --no-create {outdir_stdio}/[_12]\n");
    // A build script run's OUT_DIR is all its own; rustc's out dir is read-only mounts to files
    // (so: no dirs but those rustc made)
    let name = if is_run { "" } else { &format!(" \\( -name '*-{mdid}*' -o -type d \\)") };
    block.push_str(&format!("find {out_dir}/{name} -exec {touch} {{}} +\n"));
    // out_dir may be relative to the WORKDIR, and holds the stdio files' dir
    block.push_str(&format!(
        "d=$(cd {out_dir} && pwd); while [ -n \"$d\" ]; do {touch} \"$d\"; d=${{d%/*}}; done\n"
    ));
    block
}

#[cfg(test)]
mod do_build {
    use std::sync::Arc;

    use anyhow::anyhow;
    use camino::Utf8Path;

    use super::{Green, Md, Stage, previous_reran};
    use crate::{
        dirs::Paths,
        r#final::Final,
        md::MdId,
        stage::bona_fide_bases::X86_64,
        sys::{
            Sys,
            fake::{FakeBuilds, FakeFs},
        },
    };

    macro_rules! WROOT {
        ($path:literal) => {
            concat!("/home/u/wrk", $path)
        };
    }

    const CONTAINERFILE: &str = WROOT!("/target/debug/mycrate-3333333333333333.Dockerfile");
    const MD: &str = WROOT!("/target/debug/3333333333333333.toml");
    const FINAL: &str = WROOT!("/recipe.Dockerfile");

    fn with<P: AsRef<Utf8Path>>(
        files: impl IntoIterator<Item = P>,
        f: impl AsyncFnOnce(Green, Arc<FakeFs>, Arc<FakeBuilds>) -> (),
    ) {
        const GENERATED: &str = "\
FROM rust AS rust-7298ec5d11aecc1d
FROM rust-7298ec5d11aecc1d AS dep-n-mycrate-0.1.0
";
        let fs = FakeFs::new();
        fs.file(CONTAINERFILE, GENERATED);

        let builds = FakeBuilds::with_written(files);
        let _guard = Sys::install(Sys { fs: fs.clone(), builds: builds.clone(), ..Sys::fake() });

        let green = Green {
            r#final: Final { path: Some(FINAL.into()) },
            experiment: ["finalpathnonprimary".into()].into(),
            paths: Paths {
                wroot: WROOT!("").into(),
                host_target_dir: Some(WROOT!("/target").into()),
                ..Default::default()
            },
            ..Default::default()
        };

        use tokio::runtime::Builder;
        Builder::new_current_thread().build().unwrap().block_on(f(green, fs, builds));
    }

    #[test]
    fn cargo_envs_are_set_even_empty() {
        let paths = Paths {
            wroot: WROOT!("").into(),
            cargo_home: "/home/u/.cargo".into(),
            ..Default::default()
        };
        let env = crate::redact::Vars::from([
            ("CARGO_PKG_DESCRIPTION", ""),
            ("CARGO_PKG_VERSION_PRE", ""),
            ("CARGO_PKG_NAME", "mycrate"),
            ("RUSTFLAGS", "-Dwarnings"),
            (CARGO_ENCODED_RUSTFLAGS!(), ""),
        ]);
        for buildrs in [false, true] {
            let mut md: Md = MdId::from(0x3333333333333333_u64).into();
            md.push_block(&Stage::new(X86_64), "FROM rust AS rust-7298ec5d11aecc1d");
            if buildrs {
                md.build_script_writes_to(
                    "/target/debug/build/mycrate-3333333333333333/out".into(),
                );
            }
            let stage = Stage::new("dep-n-mycrate-0.1.0");
            md.call_block(
                (&stage, String::new()),
                None,
                &paths,
                false,
                &[],
                &env,
                "rustc",
                None,
                false,
            )
            .unwrap();
            let md = md.to_string_pretty().unwrap();
            assert!(md.contains("CARGO_PKG_DESCRIPTION= "), "{md}");
            assert!(md.contains("CARGO_PKG_VERSION_PRE= "), "{md}");
            assert!(md.contains("CARGO_PKG_NAME=mycrate "), "{md}");
            assert!(!md.contains(" RUSTFLAGS="), "{md}");
            assert_eq!(md.contains("CARGO_ENCODED_RUSTFLAGS= "), buildrs, "{md}");
        }
    }

    #[test]
    fn previous_stages_that_ran_again_only_fail_when_told_to() {
        let e = anyhow!("1 step of previous stages ran again");
        let paths = Paths { host_target_dir: Some(WROOT!("/target").into()), ..Default::default() };
        let mut green = Green { paths, ..Default::default() };
        previous_reran(&green, &e, (1, 200)).unwrap();

        green.experiment = vec!["rerunsfail".into()];
        let err = previous_reran(&green, &e, (1, 200)).unwrap_err().to_string();
        assert!(err.starts_with("1 step of previous stages ran again\n"), "{err}");
        assert!(err.contains(concat!(" ", WROOT!("/target"), "\n")), "{err}");
    }

    #[test]
    fn a_too_big_containerfile_fails_saying_so() {
        let mdid: MdId = 0x3333333333333333_u64.into();
        let mut md: Md = mdid.into();
        md.push_block(&Stage::new(X86_64), "FROM rust AS rust-7298ec5d11aecc1d");

        with([""; 0], async |green, _, builds| {
            let out = WROOT!("/target/debug/deps").into();
            let stage = Stage::output(mdid);

            builds.fail_next("Runner failed to build: something else");
            let e = md.do_build(&green, MD.into(), CONTAINERFILE.into(), &stage, out, true).await;
            assert_eq!(e.unwrap_err().to_string(), "Runner failed to build: something else");

            builds.fail_next("failed to solve: ResourceExhausted: trying to send message larger than max (16939723 vs. 16777216)");
            let e = md.do_build(&green, MD.into(), CONTAINERFILE.into(), &stage, out, true).await;
            let e = e.unwrap_err().to_string();
            assert!(e.contains(&format!("{CONTAINERFILE} (0MiB) is too big for BuildKit")), "{e}");
            assert!(e.contains("trying to send message larger than max"), "{e}");
        });
    }

    #[test]
    fn the_recipe_ends_with_the_crate_s_artifacts() {
        let mdid: MdId = 0x3333333333333333_u64.into();
        let mut md: Md = mdid.into();
        md.push_block(&Stage::new(X86_64), "FROM rust AS rust-7298ec5d11aecc1d");

        let written = [
            // Kept
            "libmycrate-3333333333333333.rlib",
            "libmycrate-3333333333333333.rmeta",
            // Without $CARGO_BIN_NAME, kept as named
            "my_bin-3333333333333333",
            // Dropped
            "mycrate-3333333333333333.d",
            "my_bin-3333333333333333.dwp",
        ];

        with(written, async |green, fs, builds| {
            md.do_build(
                &green,
                MD.into(),
                CONTAINERFILE.into(),
                &Stage::output(mdid),
                WROOT!("/target/debug/deps").into(),
                true,
            )
            .await
            .unwrap();

            assert_eq!(builds.built(), [CONTAINERFILE]);

            let all_written = fs
                .written()
                .into_iter()
                .filter(|p| !written.iter().any(|f| p.as_str().ends_with(f)))
                .collect::<Vec<_>>();
            assert_eq!(all_written, [FINAL, MD, CONTAINERFILE]);
            snapbox::assert_data_eq!(
                fs.read(FINAL).unwrap(),
                snapbox::str![[r#"
...
FROM scratch
COPY --link --from=out-3333333333333333 /deps/libmycrate-3333333333333333.rlib /libmycrate.rlib
COPY --link --from=out-3333333333333333 /deps/libmycrate-3333333333333333.rmeta /libmycrate.rmeta
COPY --link --from=out-3333333333333333 /deps/my_bin-3333333333333333 /my_bin

"#]]
            );
        });
    }
}
