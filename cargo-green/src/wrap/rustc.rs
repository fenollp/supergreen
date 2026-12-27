use std::{cell::Cell, collections::HashSet, future::Future};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use log::info;

use crate::{
    PKG, VSN,
    challenges::Challenge,
    checkouts,
    cratesio::{self},
    dirs::locate_path,
    green::Green,
    incremental::Incremental,
    md::{BuildContext, Md, MdId, NamedMount},
    relative::{self, contents_hash},
    rustc_arguments::{Arg, RustcArgs, as_rustc},
    stage::{AsStage, Stage},
    sys::{cargo, fs},
    wrap::{CrateData, build_script::is_buildrs_executable, envs::safeify, mds::in_result},
};

pub(crate) async fn wrap_rustc(
    green: Green,
    arguments: Vec<String>,
    pwd: &Utf8Path,
    fallback: impl Future<Output = Result<()>>,
) -> Result<()> {
    let (st @ RustcArgs { mdid: Some(mdid), .. }, args) =
        as_rustc(pwd, &arguments, green.out_dir(), &green.answers())?
    else {
        bail!("BUG: missing MdId in {arguments:?}")
    };

    let CrateData { crate_name, pkg_name, pkg_version, pkg_manifest_dir } = green.cargo_env();

    let crate_name = crate_name.or_else(|| {
        args.iter().find_map(|arg| match arg {
            Arg::Pair(flag, name) if flag == "--crate-name" => Some(name.clone()),
            _ => None,
        })
    });
    let buildrs = crate_name.as_deref().is_some_and(is_buildrs_executable);
    let kind = if buildrs { 'X' } else { 'N' }; // building buildrs eXe or Normal
    let full_pkg_id = format!("{kind} {pkg_name} {pkg_version} {mdid}");

    green.setup_logging(&full_pkg_id)?;

    info!("{PKG}@{VSN} original args: {arguments:?} pwd={pwd} st={st:?} green={green:?}");
    info!("building for target: {:?}", st.target);

    let runnerless = green.runner.is_none();
    let paths = runnerless.then(|| green.computed.paths.clone());
    let rustc_stage = Stage::dep(&full_pkg_id.replace(' ', "-"))?;
    let picked = Cell::new(false);
    let wrap = |pick| {
        let (rustc_stage, args, st) = (rustc_stage.clone(), args.clone(), st.clone());
        let (crate_name, green) = (crate_name.as_deref(), &green);
        do_wrap_rustc(
            green,
            crate_name,
            &pkg_name,
            &pkg_manifest_dir,
            rustc_stage,
            pwd,
            args,
            st,
            pick,
            &picked,
        )
    };
    let done = if runnerless || !green.packagelistfallback() {
        wrap(true).await
    } else {
        // What cargo hears waits: a build seeing only some files may fail for want of others
        cargo().hold();
        let done = wrap(true).await;
        let held = cargo().release();
        if picked.get()
            && let Err(ref e) = done
            && relative::misses_files(&e.to_string(), held.iter().map(|(_, line)| line.as_str()))
        {
            info!("missing files: {e}");
            green.warn(&format!(
                "{pkg_name} got built again seeing all of the workspace, as it read files out of \
                 what `cargo package --list` gives"
            ));
            wrap(false).await
        } else {
            held.iter().for_each(|(stream, line)| cargo().say(*stream, line));
            done
        }
    };
    let Some(paths) = paths else { return done.map(|_| ()) };
    // Without a runner, rustc runs here: unless a result of this very recipe got reused
    match done {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => info!("no recipe, so no result to reuse: {e}"),
    }
    fallback.await?;
    paths.compiled_here(mdid);
    Ok(())
}

/// Returns whether it's done. Without a runner: only reuses results, and only of this recipe.
#[expect(clippy::too_many_arguments)]
async fn do_wrap_rustc(
    green: &Green,
    crate_name: Option<&str>,
    pkg_name: &str,
    pkg_manifest_dir: &Utf8Path,
    rustc_stage: Stage,
    pwd: &Utf8Path,
    args: Vec<Arg>,
    RustcArgs { externs, mdid, incremental, input, out_dir, target_path, target }: RustcArgs,
    pick: bool,
    picked: &Cell<bool>,
) -> Result<bool> {
    let mdid = mdid.expect("mdid set");
    let mut md: Md = mdid.into();

    let base = green.rust_base_for(target.as_deref())?;
    info!("building on {}", base.stage());
    md.push_rust_base(&base);

    fs().create_dir_all(&out_dir).map_err(|e| anyhow!("Failed to `mkdir -p {out_dir}`: {e}"))?;
    let incremental = Incremental::new(green, mdid, incremental)?;

    info!("picked {rustc_stage} for {input}");

    let mut rustc_block = format!("FROM {} AS {rustc_stage}\n", base.stage());

    // WORKDIRs create these dirs. The last one is where rustc runs: where cargo runs it, as what
    // rustc writes may tell (e.g. `.rmeta` files) and what it runs may read (e.g. proc macros).
    rustc_block
        .push_str(&format!("WORKDIR {}\n", green.computed.paths.rewrite_target_dir(&out_dir)));
    if let Some(ref incremental) = incremental {
        let dir = green.computed.paths.rewrite_target_dir(incremental.dir());
        rustc_block.push_str(&format!("WORKDIR {dir}\n"));
    }
    let workdir: Utf8PathBuf = green.computed.paths.rewrite(pwd).into();
    rustc_block.push_str(&format!("WORKDIR {workdir}\n"));

    // TODO: support non-crates.io crates managers + proxies
    // TODO: use --secret mounts for private deps (and secret direct artifacts)
    let mut code_stage = if green.computed.paths.is_cratesio(&input) {
        // Input is of a crate dep (hosted at crates.io)
        // Let's optimize this case by fetching & caching crate tarball

        cratesio::named_stage(&green.computed.paths, pkg_manifest_dir).await?
    } else if green.computed.paths.is_checkout(pkg_manifest_dir) {
        // Input is of a git checked out dep

        checkouts::as_stage(&green.computed.paths, pkg_manifest_dir).await?
    } else if input.is_relative() {
        // Input is local code

        let picks = match green.computed.paths.dirs {
            Some(ref dirs) if pick => {
                picked.set(true);
                Some((green.picks(pwd, pkg_manifest_dir, &input).await, &dirs.picked))
            }
            _ => None,
        };
        let picks = picks.as_ref().map(|(picks, into)| (picks, into.as_path()));
        relative::as_stage(mdid, pwd, green.computed.paths.target_dir(), picks).await?
    } else {
        bail!("BUG: unhandled input {input:?} ({pkg_manifest_dir})")
    };
    md.push_stage(&code_stage);

    if let Some((name, uri)) = code_stage.context() {
        info!("loading {name:?}: {uri}");
        if name.is_local() {
            // Once its .dockerignore is written (see `Relative::context`): read as runners do
            md.local_code = Some(contents_hash(&uri, None)?);
        }
        md.contexts = [BuildContext { name, uri }].into();
        info!("loading 1 build context");
    }

    let mut mds_cache = green.computed.paths.new_mds_cache(&target_path);
    let mds = md.assemble_build_dependencies(
        &mut mds_cache,
        externs,
        green.out_dir().map(|p| green.computed.paths.rewrite_target_dir(p)).as_deref(),
    )?;

    rustc_block.push_str(&format!("RUN{} \\\n", green.run_network_flag(pkg_name)));
    let rw = green.sources_mount_flag(pkg_name);
    // Sources its build script may have written into, kept in the stage that ran it
    let written = match green.out_dir().and_then(MdId::from_out_dir_var) {
        Some(run) if !rw.is_empty() => mds_cache.load(run)?.run_stage().cloned(),
        _ => None,
    };
    let mut dsts = HashSet::new();
    for (src, dst, swappity) in code_stage.mounts() {
        let dst = green.computed.paths.rewrite(&dst);
        dsts.insert(dst.clone());
        let (name, src) = match written {
            Some(ref run) => (run, Some(dst.clone().into())),
            None => (code_stage.name(), src),
        };
        let src = src.as_deref().map(|src| format!(",src={src}")).unwrap_or_default();
        let mount = if swappity { format!(",dst={dst}{src}") } else { format!("{src},dst={dst}") };
        rustc_block.push_str(&format!("  --mount=from={name}{mount}{rw} \\\n"));
    }
    // Sources of the crates it depends on that export macros, where they were built from, for a
    // rustc that reads them when it can (see `Challenge::ReadsMacrosSources`): that changes what
    // it makes.
    let reads_macros_sources = green.answers().yes(Challenge::ReadsMacrosSources);
    for dep in mds.iter().filter(|dep| reads_macros_sources && dep.may_export_macros()) {
        let Some(dep_code) = dep.code_stage() else { continue };
        for (src, dst, swappity) in dep_code.mounts() {
            let dst = green.computed.paths.rewrite(&dst);
            let true = dsts.insert(dst.clone()) else { continue };
            let src = src.as_deref().map(|src| format!(",src={src}")).unwrap_or_default();
            let mount =
                if swappity { format!(",dst={dst}{src}") } else { format!("{src},dst={dst}") };
            rustc_block.push_str(&format!("  --mount=from={}{mount} \\\n", dep_code.name()));
        }
    }
    for NamedMount { name, mount } in md.externs() {
        let located = locate_path(
            |path| path.join("deps").join(mount),
            &target_path,
            green.computed.paths.host_profile_dir(&target_path).as_deref(),
        );
        let dst = green.computed.paths.rewrite_target_dir(&located);
        let dst = dst.strip_prefix(&workdir).unwrap_or(&dst);
        rustc_block.push_str(&format!("  --mount=from={name},dst={dst},src=/deps/{mount} \\\n"));
    }
    // Its own `$OUT_DIR` too: some write there as they compile (eg. tauri's `generate_context!`)
    let own_out_dir = green.out_dir().map(|p| green.computed.paths.rewrite_target_dir(p));
    for NamedMount { name, mount } in md.out_dir_mounts() {
        let rw = if own_out_dir.as_ref().is_some_and(|own| own.as_str() == mount.as_str()) {
            rw
        } else {
            ""
        };
        rustc_block.push_str(&format!(
            "  --mount=from={name},src=/{source},dst={mount}{rw} \\\n",
            source = in_result(mount)
        ));
    }

    let out_stage = Stage::output(mdid);

    // Only the packages being worked on that pull in `snapbox` (which expands
    // `option_env!("CARGO_RUSTC_CURRENT_DIR")` in its users' code) have a use for it.
    let locates_sources = green.is_primary() && md.does_depend_on("snapbox");

    let call = {
        let input = green.computed.paths.rewrite_str(input.as_str());

        let args = args
            .into_iter()
            .map(|arg| arg.valmap(|x| green.computed.paths.rewrite_target_dir_str(x)))
            .map(|arg| safeify(&arg.to_string()))
            .collect::<Result<Vec<_>>>()?
            .join(" ");

        format!("rustc {args} {input}")
    };
    md.call_block(
        (&rustc_stage, rustc_block),
        crate_name,
        &green.computed.paths,
        locates_sources,
        &green.set_envs,
        &green.env,
        &call,
        &out_dir,
        green.bitrepro(),
        &green.answers(),
    )?;

    if let Some(ref incremental) = incremental {
        incremental.push_block(green, &mut md, &rustc_stage);
    }

    md.out_block(&out_stage, &rustc_stage, &green.computed.paths, &out_dir);
    md.set_recipe(green, &mds);

    // Results first, if of this very recipe: the runner is only for what has none
    if green.runner.is_none() || green.unpackedresults() {
        let md_path = mdid.path(&target_path);
        let reused = green.keeps_results()
            && md.reusable(&mds)
            && green.computed.paths.reuse_out(mdid, &out_dir, Some((&md, &md_path))).await?;
        if reused || green.runner.is_none() {
            return Ok(reused);
        }
    }

    let (md_path, containerfile_path) = md.finalize(green, &target_path, pkg_name, &mds)?;

    // TODO: use tracing instead:
    // https://docs.rs/tracing-subscriber/latest/tracing_subscriber/fmt/struct.Subscriber.html
    // https://crates.io/crates/tracing-appender
    // https://github.com/tugglecore/rust-tracing-primer
    // TODO: `cargo green -v{N+1} ..` starts a TUI showing colored logs on above `cargo -v{N} ..`

    let compacted =
        md.do_build(green, &md_path, &containerfile_path, &mds, &out_stage, &out_dir).await?;
    if reads_macros_sources && md.exports_macros == Some(true) && !rw.is_empty() {
        // Crates using its macros would see its sources without what its build script wrote there
        bail!(
            "{pkg_name}'s sources are writable and export macros: rustc reads macros' sources when \
             compiling crates that use them, which would not see what its build script wrote there"
        )
    }

    if let Some(incremental) = incremental {
        let (built_from, contexts) = md.build_inputs(&containerfile_path, compacted.as_ref());
        incremental.build(green, built_from, &contexts).await?;
    }

    drop(code_stage); // Some impl cleans up files

    Ok(true)
}
