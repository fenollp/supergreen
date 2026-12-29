use std::{
    cell::Cell,
    collections::{BTreeSet, HashSet},
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::{info, trace, warn};
use tokio::process::Command;

use crate::{
    PKG, VSN,
    all_our_envs::OUT_DIR,
    cratesio::{self},
    green::Green,
    md::{BuildContext, Md, MdId, NamedMount},
    relative::{self, contents_hash},
    stage::{AsStage, NamedStage, Stage},
    sys::{cargo, fs},
    wrap::{CrateData, mds::in_result},
};

/// Cargo names build scripts after their file: `build.rs` gives `build_script_build`,
/// and `build = "src/tablegen.rs"` gives `build_script_tablegen`.
#[must_use]
pub(crate) fn is_buildrs_executable(name: &str) -> bool {
    name.strip_prefix("build_script_").is_some_and(|stem| !stem.is_empty())
}

/// Only when rustc did produce the executable: else its own error is what's to be reported.
///
/// In its place goes a stand-in, for cargo to run: no shell (eg. dash) gets in between, as these
/// drop environment variables that aren't shell names, eg. tauri's `$DEP_TAURI_CORE:WINDOW_…`.
///
/// TODO: one trick even further: pull a quine: a Shell script that calls to PKG
///       but still manages to embed the whole compiled build script. Thus leaving
///       only one file.
///
/// NOTE: "build_script_build", "build-script-build" also Windows adds ".exe".
#[must_use]
pub(crate) fn exe_dance(mdid: MdId, crate_name: &str, out_dir: &Utf8Path) -> String {
    format!(
        "
if [ -e {exe} ]; then
  mv {exe} {out_dir}/_{crate_name}-{mdid}
  printf '#!/usr/bin/env {PKG}\\n' >{exe}
  chmod +x {exe}
fi
",
        exe = format!("{out_dir}/{crate_name}-{mdid}"),
    )[1..]
        .to_owned()
}

fn real_exe(exe: &Utf8Path, previous_mdid: MdId) -> Utf8PathBuf {
    let name = exe.file_name().expect("PROOF: exe has file_name");
    let name = name.replace('-', "_"); // its crate name
    exe.with_file_name(format!("_{name}-{previous_mdid}"))
}

/// Only reached when the build script was compiled by a runner then reused from the results cache.
async fn exec_locally(exe: &Utf8Path, previous_mdid: MdId) -> Result<()> {
    let real = real_exe(exe, previous_mdid);
    info!("running build script locally: {real}");
    let status = Command::new(&real)
        .kill_on_drop(true)
        // Lets the build script call $RUSTC_WRAPPER (eg. autocfg) without tripping over our re-entry
        .env_remove(CARGOGREEN!())
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn {real}: {e}"))?
        .wait()
        .await
        .map_err(|e| anyhow!("Failed to wait on {real}: {e}"))?;
    if !status.success() {
        bail!("Failed running build script {real}: {status}")
    }
    Ok(())
}

pub(crate) async fn exec_build_script(green: Green, exe: Utf8PathBuf) -> Result<()> {
    let CrateData { crate_name, pkg_name, pkg_version, pkg_manifest_dir } = green.cargo_env();

    // exe: /target/release/build/proc-macro2-2f938e044e3f79bf/build-script-build
    let Some((previous_mdid, target_path)) = || -> Option<_> {
        let mdid = MdId::from_buildrs_exe(&exe)?;
        // target_path: /target/release
        let target_path = exe.ancestors().nth(3)?.to_owned();
        Some((mdid, target_path))
    }() else {
        bail!("BUG: malformed buildrs exe {exe:?}")
    };

    // $OUT_DIR: /target/release/build/proc-macro2-b97492fdd0201a99/out
    let Some(out_dir_var) = green.out_dir() else { bail!("BUG: unset {OUT_DIR}") };
    let Some(mdid) = MdId::from_out_dir_var(out_dir_var) else {
        bail!("BUG: malformed {OUT_DIR}={out_dir_var:?}")
    };

    // Z: for eggZecuting build scripts
    let full_pkg_id = format!("Z {pkg_name} {pkg_version}-{mdid}");
    green.setup_logging(&full_pkg_id)?;

    info!("{PKG}@{VSN} original args: {exe:?} green={green:?}");
    info!("running for target: {:?}", green.buildrs_target());

    let runnerless = green.runner.is_none();
    let paths = runnerless.then(|| green.computed.paths.clone());
    let out_dir_var = out_dir_var.to_owned();
    let crate_id = full_pkg_id.replace(' ', "-");
    let picked = Cell::new(false);
    let exec = |whole| {
        let (crate_name, green) = (crate_name.as_deref(), &green);
        let (crate_id, exe, target_path) = (crate_id.clone(), exe.clone(), target_path.clone());
        let (pkg, dir, out_dir) = (&pkg_name, &pkg_manifest_dir, &out_dir_var);
        let ids = (previous_mdid, mdid);
        do_exec(
            green,
            crate_name,
            pkg,
            dir,
            crate_id,
            out_dir,
            exe,
            target_path,
            ids,
            whole,
            &picked,
        )
    };
    let done = if runnerless || !green.packagelistfallback() {
        exec(false).await
    } else {
        // What cargo hears waits: a build script seeing only some files may fail for want of others
        cargo().hold();
        let done = exec(false).await;
        let held = cargo().release();
        if picked.get()
            && let Err(ref e) = done
        {
            info!("failed: {e}");
            green.warn(&format!(
                "{pkg_name}'s build script ran again seeing all of the workspace, as it failed \
                 seeing only what `cargo package --list` gives"
            ));
            exec(true).await
        } else {
            held.iter().for_each(|(stream, line)| cargo().say(*stream, line));
            done
        }
    };
    let Some(paths) = paths else { return done.map(|_| ()) };
    // Without a runner, the build script runs here: unless a result of this very recipe got reused
    match done {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => info!("no recipe, so no result to reuse: {e}"),
    }
    exec_locally(&exe, previous_mdid).await?;
    paths.compiled_here(mdid);
    Ok(())
}

impl Green {
    /// What the build script being run builds for, when that isn't the host: it may well call
    /// `rustc --target $TARGET`, to probe for features.
    fn buildrs_target(&self) -> Option<&str> {
        self.env(TARGET!()).filter(|&target| Some(target) != self.env(HOST!()))
    }
}

/// Returns whether it's done. Without a runner: only reuses results, and only of this recipe.
#[expect(clippy::too_many_arguments)]
async fn do_exec(
    green: &Green,
    crate_name: Option<&str>,
    pkg_name: &str,
    pkg_manifest_dir: &Utf8Path,
    crate_id: String,
    out_dir_var: &Utf8Path,
    exe: Utf8PathBuf,
    target_path: Utf8PathBuf,
    (previous_mdid, mdid): (MdId, MdId),
    whole: bool,
    picked: &Cell<bool>,
) -> Result<bool> {
    let mut md: Md = mdid.into();
    md.build_script_writes_to(green.computed.paths.rewrite_target_dir(out_dir_var));
    let base = green.rust_base_for(green.buildrs_target())?;
    info!("running on {}", base.stage());
    md.push_rust_base(&base);

    fs().create_dir_all(out_dir_var)
        .map_err(|e| anyhow!("Failed to `mkdir -p {out_dir_var}`: {e}"))?;

    let run_stage = Stage::run(&crate_id)?;
    let out_stage = Stage::output(mdid);

    let mut mds = green.computed.paths.new_mds_cache(&target_path);

    let previous_md = mds.load(previous_mdid)?;
    trace!("previous_md = {previous_md:?}");

    let Some(code_stage) = previous_md.code_stage() else {
        bail!("BUG: no code stage found in {previous_md:?}")
    };
    // Its package's files only, when picked (see `Picks`). Or all of them: a stage of its own,
    // kept till built, as its `.dockerignore` goes once it's dropped.
    let mut all = None;
    if let NamedStage::Relative(rel) = code_stage
        && let Some(pwd) = rel.picked_from()
    {
        picked.set(true);
        if whole {
            all =
                Some(relative::as_stage(mdid, pwd, green.computed.paths.target_dir(), None).await?);
        }
    }
    let code_stage = all.as_ref().unwrap_or(code_stage);

    let previous_out_stage = Stage::output(previous_mdid);
    let previous_out_dst = {
        let real = real_exe(&exe, previous_mdid);
        let base = exe.parent().and_then(Utf8Path::file_name).expect("PROOF: exe has parent");
        format!("/{base}/{}", real.file_name().expect("PROOF: real exe has file_name"))
    };

    let mut run_block = format!("FROM {} AS {run_stage}\n", base.stage());

    run_block
        .push_str(&format!("WORKDIR {}\n", green.computed.paths.rewrite_target_dir(out_dir_var)));
    // Cargo runs build scripts with $PWD set to $CARGO_MANIFEST_DIR, not the code's dir. (TEST= pyrefly)
    run_block.push_str(&format!("WORKDIR {}\n", green.computed.paths.rewrite(pkg_manifest_dir)));

    // Sources mounts: `rw` lets the crate write into these (see `Pkg`'s `writable`), though writes
    // to a mount get dropped once its `RUN` is done
    let mount_flag = |name: &str, src: Option<_>, dst: &Utf8Path, swappity, rw: &str| {
        let dst = green.computed.paths.rewrite(dst);
        let src = src.as_deref().map(|src| format!(",src={src}")).unwrap_or_default();
        let mount = if swappity { format!(",dst={dst}{src}") } else { format!("{src},dst={dst}") };
        format!("  --mount=from={name}{mount}{rw} \\\n")
    };

    let exe = green.computed.paths.rewrite_target_dir(&exe);
    let code_stage_name = code_stage.name().to_string();
    let rw = green.sources_mount_flag(pkg_name);
    if !rw.is_empty() {
        // Copied in, not mounted: what the build script writes there stays in this stage,
        // for compiling the crate to mount (see `Md::run_stage`)
        for (src, dst, _) in code_stage.mounts() {
            let src = src.unwrap_or_else(|| "/".into());
            let dst = green.computed.paths.rewrite(&dst);
            run_block.push_str(&format!("COPY --link --from={code_stage_name} {src} {dst}\n"));
        }
    }
    run_block.push_str(&format!("RUN{} \\\n", green.run_network_flag(pkg_name)));
    run_block.push_str(&format!(
        "  --mount=from={previous_out_stage},src={previous_out_dst},dst={exe} \\\n"
    ));
    let mut mounted: HashSet<_> = [code_stage_name.clone()].into();
    let mut dsts = HashSet::new();
    for (src, dst, swappity) in code_stage.mounts() {
        if rw.is_empty() {
            // Writable still, as it is on the host, though writes get dropped once the script is
            // done: it runs in there, and so do the rustcs it calls, that may make temp dirs there
            // (e.g. rustix's probes, to `-o -`). Read-only with experiment `norwsources`.
            let rw = if green.norwsources() { "" } else { ",rw" };
            run_block.push_str(&mount_flag(&code_stage_name, src, &dst, swappity, rw));
        }
        dsts.insert(dst);
    }

    let mut extern_mds = mds.load_all(previous_md.deps())?;
    extern_mds.push(previous_md);

    // A crate can declare `links = "foo"` in its Cargo.toml.
    // Its build script can then print `cargo:KEY=VALUE` lines.
    // Cargo turns these into `$DEP_<LINKS>_<KEY> --> VALUE` environment variables,
    // but only for the build scripts of crates that depend directly on it.
    // This is how `-sys` crates tell their dependents where things are.
    // For example, libssh2-sys builds libssh2 into its $OUT_DIR and exports `DEP_SSH2_ROOT=<its $OUT_DIR>`
    // and `DEP_SSH2_INCLUDE=<its $OUT_DIR>/include`.
    // The dependent's build script (here ssh2's) then reads those paths to find headers or libraries.
    //
    // So before running a build script, let's search through `DEP_*` values for paths to some build script's $OUT_DIR (under the target dir).
    // Each match gives the MdId of the build-script run that created that dir, then loads that run's md.toml.
    // If the run actually wrote output, it adds a mount of to run's `out-<mdid>` stage at the same $OUT_DIR path.
    for links_mdid in green.out_dirs_in_dep_vars() {
        let Ok(links_md) = mds.load(links_mdid) else { continue };
        let Some(NamedMount { name, mount }) = md.mount_out_dir_of(&links_md) else { continue };
        info!("mounting $DEP_* -links'd buildrs out dir from {name}: {mount}");
    }
    mds.extend_loading_depth1(&mut extern_mds, md.buildrs_runs())?;
    for NamedMount { name, mount } in md.out_dir_mounts() {
        run_block.push_str(&format!(
            "  --mount=from={name},src=/{source},dst={mount} \\\n",
            source = in_result(mount)
        ));
    }

    // $DEP_<LINKS>_<KEY> values may also point into crates' sources: eg. cxx's build script exports
    // $DEP_CXXBRIDGE1_HEADER=<cxx's crate dir>/include/cxx.h that cxx-build, run by dependents'
    // build scripts, symlinks under their own $OUT_DIR. Mount these so such paths resolve.
    // TODO: also handle paths into git checkouts (see checkouts::as_stage)
    for manifest_dir in green.cratesio_dirs_in_dep_vars() {
        let name_dash_version = manifest_dir.file_name().expect("PROOF: <name>-<version> dir");
        let Ok(stage) = Stage::cratesio(name_dash_version) else { continue };
        let true = mounted.insert(stage.to_string()) else { continue };
        let dep_code = match cratesio::named_stage(&green.computed.paths, &manifest_dir).await {
            Ok(dep_code) => dep_code,
            Err(e) => {
                warn!("skipping $DEP_* -pointed sources mount ({manifest_dir}): {e}");
                continue;
            }
        };
        info!("mounting $DEP_* -pointed sources {manifest_dir}");
        for (src, dst, swappity) in dep_code.mounts() {
            run_block.push_str(&mount_flag(dep_code.name(), src, &dst, swappity, ""));
        }
        md.push_stage(&dep_code);
    }

    let mds = md.sort_deps(extern_mds)?;
    info!("sorted {} deps", mds.len());

    if let Some(ref mut all) = all {
        md.push_stage(all);
        if let Some((name, uri)) = all.context() {
            md.local_code = Some(contents_hash(&uri, None)?);
            md.contexts.insert(BuildContext { name, uri });
        }
    }

    if green.buildscriptsources() {
        // Mounts build scripts' dependencies' sources so build scripts that
        // read a dependency's bundled files at execution time may find them
        // (eg. https://lib.rs/crates/protoc-bin-vendored ships `protoc` binaries).
        for dep in &mds {
            let Some(dep_code) = dep.code_stage() else { continue };
            let name = dep_code.name();
            let true = mounted.insert(name.to_string()) else { continue };
            for (src, dst, swappity) in dep_code.mounts() {
                let false = dsts.contains(&dst) else { continue };
                run_block.push_str(&mount_flag(name, src, &dst, swappity, ""));
                dsts.insert(dst);
            }
        }
    }

    md.call_block(
        (&run_stage, run_block),
        crate_name,
        &green.computed.paths,
        false,
        &green.set_envs,
        &green.env,
        exe.as_str(),
        out_dir_var,
        green.bitrepro(),
        &green.answers(),
    )?;

    md.out_block(&out_stage, &run_stage, &green.computed.paths, out_dir_var);
    md.set_recipe(green, &mds);

    // Results first, if of this very recipe: the runner is only for what has none
    if green.runner.is_none() || green.unpackedresults() {
        let md_path = mdid.path(&target_path);
        let reused = green.keeps_results()
            && md.reusable(&mds)
            && green.computed.paths.reuse_out(mdid, out_dir_var, Some((&md, &md_path))).await?;
        if reused || green.runner.is_none() {
            return Ok(reused);
        }
    }

    let (md_path, containerfile_path) = md.finalize(green, &target_path, pkg_name, &mds)?;

    let _ =
        md.do_build(green, &md_path, &containerfile_path, &mds, &out_stage, out_dir_var).await?;
    Ok(true)
}

impl Green {
    /// Build script runs whose `$OUT_DIR` is pointed into by `$DEP_<LINKS>_<KEY>` values.
    ///
    /// A BTreeSet, not an IndexSet: to dedupe them, what's made of these ends up sorted anyway.
    fn out_dirs_in_dep_vars(&self) -> BTreeSet<MdId> {
        let target_dir = format!("{}/", self.computed.paths.target_dir());
        self.dep_vars_parts()
            .filter_map(|part| part.split_once(&target_dir))
            .filter_map(|(_, path)| MdId::from_out_dir_var(path.into()))
            .collect()
    }

    /// Host's crates.io manifest dirs found in `$DEP_<LINKS>_<KEY>` values
    fn cratesio_dirs_in_dep_vars(&self) -> impl Iterator<Item = Utf8PathBuf> {
        let home = self.computed.paths.cratesio_home();
        let prefix = format!("{home}/");
        self.dep_vars_parts().filter_map(move |part| part.split_once(&prefix)).filter_map(
            move |(_, path)| {
                // eg. index.crates.io-<hash>/cxx-1.0.197/include/cxx.h
                let mut dirs = path.split('/');
                let (index, name_dash_version) = (dirs.next()?, dirs.next()?);
                Some(home.join(index).join(name_dash_version))
            },
        )
    }

    /// Words of `$DEP_<LINKS>_<KEY>` values, which are free-form:
    /// paths may come in lists, quoted or embedded in flags (eg. `-I/..`).
    fn dep_vars_parts(&self) -> impl Iterator<Item = &str> {
        self.env
            .iter()
            .filter(|(var, _)| var.starts_with("DEP_"))
            .flat_map(|(_, val)| val.split([':', ' ', ',', ';', '"', '\'']))
    }
}

#[test]
fn out_dirs_in_dep_vars() {
    let mut green = Green::default();
    green.computed.paths.host_target_dir = Some("/t".into());
    green.with_env([
        ("DEP_SSH2_ROOT", "/t/debug/build/libssh2-sys-9999999999999999/out"),
        ("DEP_Z_INCLUDE", "/t/armv7-unknown-linux-musleabihf/debug/build/z-1111111111111111/out/include:/x"),
        ("DEP_ZSTD_CFLAGS", "-I/t/release/build/zstd-sys-0123456789abcdef/out -DX=/t/release/build/lz4-sys-fedcba9876543210/out"),
        ("DEP_SSH2_AGAIN", "/t/debug/build/libssh2-sys-9999999999999999/out/include"),
        ("DEP_A_OUTPUT", "/t/release/build/foo-0123456789abcdef/output"),
        ("DEP_A_RLIB", "/t/release/deps/libfoo-0123456789abcdef.rlib"),
        ("DEP_A_FLAG", "TRUE"),
        ("DEP_W_ROOT", "/elsewhere/debug/build/w-3333333333333333/out"),
        ("DEP_T_ROOT", "/tt/debug/build/w-3333333333333333/out"),
        ("OUT_DIR", "/t/debug/build/y-2222222222222222/out"),
    ]);
    assert_eq!(
        green.out_dirs_in_dep_vars().into_iter().collect::<Vec<_>>(),
        [
            "0123456789abcdef".into(),
            "1111111111111111".into(),
            "9999999999999999".into(),
            "fedcba9876543210".into(),
        ]
    );
}

#[test]
fn cratesio_dirs_in_dep_vars() {
    let mut green = Green::default();
    green.computed.paths.cargo_home = "/c".into();
    let index = "/c/registry/src/index.crates.io-1949cf8c6b5b557f";
    let cache = "/c/registry/cache/index.crates.io-1949cf8c6b5b557f";
    green.with_env([
        ("DEP_CXXBRIDGE1_HEADER", format!("{index}/cxx-1.0.197/include/cxx.h")),
        ("DEP_U_FLAGS", format!("-I{index}/utf-8-0.7.6 -DX")),
        ("DEP_B_QUOTED", format!("'{index}/bzip2-sys-0.1.11+1.0.8'")),
        ("DEP_CXX_AGAIN", format!("{index}/cxx-1.0.197/include")),
        ("DEP_A_CACHED", format!("{cache}/cxx-1.0.197.crate")),
        ("DEP_A_FLAG", "TRUE".into()),
        ("DEP_A_SIBLING", "/c/registry/src-x/i/z-1.0.0".into()),
        ("CARGO_MANIFEST_DIR", format!("{index}/y-1.0.0")),
    ]);
    assert_eq!(
        green.cratesio_dirs_in_dep_vars().collect::<Vec<_>>(),
        [
            format!("{index}/bzip2-sys-0.1.11+1.0.8"),
            format!("{index}/cxx-1.0.197"),
            format!("{index}/cxx-1.0.197"),
            format!("{index}/utf-8-0.7.6"),
        ]
    );
}

#[test]
fn build_scripts_are_told_by_crate_name() {
    for name in ["build_script_build", "build_script_main", "build_script_tablegen"] {
        assert!(is_buildrs_executable(name), "{name}");
    }
    for name in ["build_script_", "build_script", "crc24", "build"] {
        assert!(!is_buildrs_executable(name), "{name}");
    }
}

#[test]
fn real_exe_of_a_build_script_named_after_its_file() {
    let mdid = MdId::new("-18991fc328e7fba2");
    let exe = Utf8Path::new("/t/release/build/crc24-18991fc328e7fba2/build-script-table-gen");
    let out_dir = exe.parent().unwrap();
    let name = "build_script_table_gen";
    assert!(is_buildrs_executable(name));
    assert!(
        exe_dance(mdid, name, out_dir)
            .contains(&format!("\n  mv {out_dir}/{name}-{mdid} {}\n", real_exe(exe, mdid)))
    );
}

#[test]
fn real_exe_is_where_exe_dance_moved_it() {
    let mdid = MdId::new("-2f938e044e3f79bf");
    let exe = Utf8Path::new("/t/debug/build/proc-macro2-2f938e044e3f79bf/build-script-bop");
    let out_dir = exe.parent().unwrap();
    assert_eq!(
        real_exe(exe, mdid),
        "/t/debug/build/proc-macro2-2f938e044e3f79bf/_build_script_bop-2f938e044e3f79bf"
    );
    assert!(
        exe_dance(mdid, "build_script_bop", out_dir).contains(&format!(
            "\n  mv {out_dir}/build_script_bop-{mdid} {}\n",
            real_exe(exe, mdid)
        ))
    );
}

#[cfg(test)]
mod a_build_script_run {
    use crate::wrap::tree::{DEBUG, Krate, MYCRATE, PWD, Run, Src, Tree, ext, mounts, stage};

    #[test]
    fn mounts_local_sources_under_slash_work() {
        const LOCAL_BUILT: &str = "6666666666666666";
        let t = Tree::new();
        t.fs.file(format!("{PWD}/build.rs"), "");
        let (pkg, version, src) = ("mycrate", "0.1.0", Src::Local);
        t.buildrs(Krate { pkg, version, mdid: LOCAL_BUILT, src, ..Default::default() });
        let run = t.run(Run {
            pkg,
            version,
            built: LOCAL_BUILT,
            mdid: MYCRATE,
            src,
            writes: &["out/x"],
            ..Default::default()
        });
        let run = stage(&run, "run-z-mycrate");
        assert!(run.contains("\nWORKDIR /cargo-green\n"), "{run}");
        assert!(run.contains(",dst=/cargo-green/build.rs,src=/build.rs,rw \\\n"), "{run}");
    }

    #[test]
    fn norwsources_mounts_them_read_only() {
        const LOCAL_BUILT: &str = "6666666666666666";
        let mut t = Tree::new();
        t.experiments.push("norwsources");
        t.fs.file(format!("{PWD}/build.rs"), "");
        let (pkg, version, src) = ("mycrate", "0.1.0", Src::Local);
        t.buildrs(Krate { pkg, version, mdid: LOCAL_BUILT, src, ..Default::default() });
        let run = t.run(Run {
            pkg,
            version,
            built: LOCAL_BUILT,
            mdid: MYCRATE,
            src,
            writes: &["out/x"],
            ..Default::default()
        });
        let run = stage(&run, "run-z-mycrate");
        assert!(run.contains(",dst=/cargo-green/build.rs,src=/build.rs \\\n"), "{run}");
    }

    #[test]
    fn writable_mounts_only_that_crate_s_sources_rw() {
        let mut t = Tree::new();
        t.pkg = toml::from_str("[x]\nwritable = true").unwrap();
        let ser = "aaaa000000000001";
        let not_x =
            t.compile(Krate { pkg: "ser", version: "1.0.0", mdid: ser, ..Default::default() });
        assert!(!not_x.contains(",rw"), "{not_x}");
        let externs = vec![ext("ser", ser, "rlib")];
        let (pkg, version, built) = ("x", "1.0.0", "aaaa000000000002");
        let buildrs = t.buildrs(Krate { pkg, version, mdid: built, externs, ..Default::default() });
        let run =
            t.run(Run { pkg, version, built, mdid: "aaaa000000000003", ..Default::default() });

        let srcs = |mounts: String| -> Vec<String> {
            mounts.lines().filter(|l| l.contains("=cratesio-")).map(ToOwned::to_owned).collect()
        };
        let compiling = srcs(mounts(&buildrs, "dep-x-x-"));
        assert_eq!(compiling.len(), 1, "{compiling:?}");
        assert!(compiling[0].contains("=cratesio-x-1.0.0,"), "{compiling:?}");
        assert!(compiling[0].ends_with(",rw"), "{compiling:?}");
        // Its run copies them in instead: see `scenarios::a_crate_writing_into_its_sources`
        assert_eq!(srcs(mounts(&run, "run-z-x-")), Vec::<String>::new());
    }

    /// Results of builds with it are kept: named after recipes with its mounts, they're apart
    #[test]
    fn with_buildscriptsources_runs_are_of_other_recipes() {
        let recipe = |on: bool| {
            let mut t = Tree::new();
            t.experiments.extend(on.then_some("buildscriptsources"));
            let (version, mdid) = ("0.5.0", "aaaa000000000001");
            t.compile(Krate {
                pkg: "pb",
                version,
                mdid,
                src: Src::Git("pb"),
                ..Default::default()
            });
            let externs = vec![ext("pb", mdid, "rlib")];
            let built = "aaaa000000000003";
            t.buildrs(Krate {
                pkg: "x",
                version: "1.0.0",
                mdid: built,
                externs,
                ..Default::default()
            });
            let mdid = "aaaa000000000004";
            let _ = t.run(Run { pkg: "x", version: "1.0.0", built, mdid, ..Default::default() });
            let md = t.md(mdid);
            md.lines().find(|l| l.starts_with("recipe = ")).unwrap().to_owned()
        };
        assert_ne!(recipe(true), recipe(false));
        assert_eq!(recipe(true), recipe(true));
    }

    #[test]
    fn with_buildscriptsources_mounts_checkouts_but_only_once() {
        let mut t = Tree::new();
        t.experiments.push("buildscriptsources");
        let (version, src) = ("0.5.0", |m| Src::Git(m));
        t.compile(Krate {
            pkg: "pb",
            version,
            mdid: "aaaa000000000001",
            src: src("pb"),
            ..Default::default()
        });
        let other = "ostd/libs/align_ext";
        t.compile(Krate {
            pkg: "align_ext",
            version,
            mdid: "aaaa000000000002",
            src: src(other),
            ..Default::default()
        });
        let deps = vec![
            ext("pb", "aaaa000000000001", "rlib"),
            ext("align_ext", "aaaa000000000002", "rlib"),
        ];
        t.buildrs(Krate {
            pkg: "x",
            version: "1.0.0",
            mdid: "aaaa000000000003",
            externs: deps,
            ..Default::default()
        });
        let run = t.run(Run {
            pkg: "x",
            version: "1.0.0",
            built: "aaaa000000000003",
            mdid: "aaaa000000000004",
            ..Default::default()
        });
        let mounts = mounts(&run, "run-z-x");
        let checkout = "dst=$CARGO_HOME/git/checkouts/remarkable-tools-9f4e9942cc4e93a3/268a3ad\n";
        assert_eq!(mounts.matches(checkout).count(), 1, "{mounts}");
    }

    #[test]
    fn points_links_metadata_to_a_mounted_out_dir() {
        const SSH2_BUILT: &str = "8888888888888888";
        const SSH2_RUN: &str = "9999999999999999";
        const GIT2_BUILT: &str = "aaaaaaaaaaaaaaaa";
        let t = Tree::new();
        let (pkg, version) = ("libssh2-sys", "0.3.0");
        t.buildrs(Krate { pkg, version, mdid: SSH2_BUILT, ..Default::default() });
        let writes = &["out/include/libssh2.h"];
        t.run(Run {
            pkg,
            version,
            built: SSH2_BUILT,
            mdid: SSH2_RUN,
            writes,
            ..Default::default()
        });

        let (pkg, version) = ("libgit2-sys", "0.17.0+1.8.1");
        t.buildrs(Krate { pkg, version, mdid: GIT2_BUILT, ..Default::default() });
        let root = format!("{DEBUG}/build/libssh2-sys-{SSH2_RUN}/out");
        let run = t.run(Run {
            pkg,
            version,
            built: GIT2_BUILT,
            mdid: "bbbbbbbbbbbbbbbb",
            vars: &[("DEP_SSH2_ROOT", &root), ("DEP_SSH2_INCLUDE", &format!("{root}/include"))],
            writes: &["out/lib/libgit2.a"],
            ..Default::default()
        });
        let own = stage(&run, "run-z-libgit2-sys");
        assert!(
            own.contains(&format!(
                "DEP_SSH2_ROOT=/target/debug/build/libssh2-sys-{SSH2_RUN}/out \\\n"
            )),
            "{own}"
        );
        let mount = format!(
            "--mount=from=out-{SSH2_RUN},src=/libssh2-sys-{SSH2_RUN}/out,dst=/target/debug/build/libssh2-sys-{SSH2_RUN}/out"
        );
        assert!(own.contains(&mount), "{own}");
    }
}

#[cfg(test)]
mod are_you_there_target_its_me_build_rs {
    use test_case::test_case;

    use crate::{green::Green, redact::Vars};

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const ARM: &str = "aarch64-unknown-linux-gnu";

    #[test_case(HOST, None; "the host")]
    #[test_case(ARM, Some(ARM); "another target")]
    fn is_the_target_unless_it_is(target: &str, expected: Option<&str>) {
        let env: Vars = [("HOST", HOST), ("TARGET", target)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(Green { env, ..Default::default() }.buildrs_target(), expected);
    }
}

#[cfg(test)]
mod stand_in {
    use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};

    use camino::Utf8PathBuf;

    use super::exe_dance;
    use crate::md::MdId;

    /// What `exe_dance` leaves for cargo to run is a build script cargo-green gets told of, with
    /// all of the environment cargo set: tauri's `$DEP_*` names hold colons, which dash drops.
    #[test]
    fn hands_cargo_green_the_build_script_and_every_variable() {
        let dir: Utf8PathBuf = env::temp_dir().try_into().unwrap();
        let dir = dir.join(format!("cargo-green-stand-in-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mdid = MdId::new("-2f938e044e3f79bf");
        let exe = dir.join(format!("build_script_build-{mdid}"));
        fs::write(&exe, "the compiled build script").unwrap();
        // A `cargo-green` that says what it got (bash keeps these variables, as `env` does)
        let fake = dir.join("cargo-green");
        fs::write(&fake, "#!/bin/bash\nprintf 'arg %s\\n' \"$@\"\n/usr/bin/env\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

        let dance = exe_dance(mdid, "build_script_build", &dir);
        let danced = Command::new("sh").args(["-c", &dance]).status().unwrap();

        let colon = "DEP_TAURI_CORE:WINDOW__CORE_PLUGIN___PERMISSION_FILES_PATH";
        let out = Command::new(&exe).env_clear().env("PATH", &dir).env(colon, "x").output();
        let real = dir.join(format!("_build_script_build-{mdid}"));
        let real_is_kept = fs::read_to_string(&real);
        fs::remove_dir_all(&dir).unwrap();
        assert!(danced.success());
        assert_eq!(real_is_kept.unwrap(), "the compiled build script");
        let out = String::from_utf8(out.unwrap().stdout).unwrap();
        assert!(out.lines().any(|l| l == format!("arg {exe}")), "{out}");
        assert!(out.lines().any(|l| l == format!("{colon}=x")), "{out}");
    }
}
