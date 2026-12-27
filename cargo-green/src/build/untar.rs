//! Results' tarballs, unpacked where `cargo` wants them

use anyhow::{Result, anyhow, bail};
use async_tar::{Archive as TarArchive, Entry as TarEntry, EntryType};
use camino::{Utf8Path, Utf8PathBuf};
use log::{debug, info, warn};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader, copy, copy_buf, sink};
use tokio_stream::StreamExt;

use super::{STDCOD, STDERR, STDOUT, effects::Effects};
use crate::{
    cache::result::{
        self, Blocking, MD_TOML, ResultWriter, Seen, Tee, new_result, unexpected_header_field,
    },
    dirs::{Paths, virtual_wroot},
    dotd::{env_dep, is_dotd},
    stage::Stage,
    stats::human_size,
    sys::fs,
    wrap::in_result,
};

/// Fails when `out_dir`'s disk can't take the `size` bytes `src` unpacks to: no use building
/// either, then. Quiet about failing to tell.
pub(super) fn room_for(src: &Utf8Path, size: u64, out_dir: &Utf8Path) -> Result<()> {
    let _ = fs().create_dir_all(out_dir);
    let Ok(free) = fs().free_space(out_dir) else { return Ok(()) };
    if free < size {
        bail!(
            "Not enough disk space for {out_dir}: {free} free, {needs} needed to extract {src}",
            free = human_size(free >> 10),
            needs = human_size(size.div_ceil(1 << 10)),
        )
    }
    Ok(())
}

/// What came out of a TAR
#[derive(Default)]
pub(super) struct Untarred {
    pub(super) cod: Option<i32>,
    pub(super) out: String,
    pub(super) err: String,
    pub(super) written: Vec<Utf8PathBuf>,
    pub(super) entries_end: u64,
    pub(super) seen: Seen,
    /// Our own entry
    pub(super) md: Option<String>,
}

pub(super) async fn read_entry<R: AsyncRead + Unpin>(
    f: &mut TarEntry<TarArchive<R>>,
    name: &Utf8Path,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf).await.map_err(|e| anyhow!("Failed unTARing {name}: {e}"))?;
    debug!("produced {}B {name}", buf.len());
    Ok(buf)
}

impl Paths {
    /// Reads the tarball the runner exported
    pub(crate) async fn build_stdout<R: AsyncRead + Unpin>(
        &self,
        stdout: R,
        target: Stage,
        out_dir: Utf8PathBuf,
        result: Option<Utf8PathBuf>,
    ) -> Result<(Option<i32>, Effects, Option<ResultWriter>)> {
        // Let's not fail when we can't store results
        let compressing = result.and_then(|dst| {
            new_result(dst).unwrap_or_else(|e| {
                warn!("unable to create build result: {e}");
                None
            })
        });

        info!("reading TARed build output");
        let mut tar = Tee::new(BufReader::new(stdout), compressing);
        let untarred = self.untar_into(&mut tar, &out_dir).await;
        let _ = copy(&mut tar, &mut sink()).await; // drain what's left in the pipe, after the tarball
        let Untarred { cod, out, err, written, entries_end, .. } = untarred?;
        debug!("produced {target} {}B", tar.count());

        // NOTE: postponing emitting to cargo to after all writes to Md are completed
        // this way we ensure sibling concurrent processes may never miss Md data (such as .writes)
        let effects = Effects::from_stdio(self, &out, &err, written);

        if let Some(code) = cod
            && code != 0
        {
            warn!("discarding failed result since build failed with exit code {code}");
            return Ok((cod, effects, None));
        }

        tar.ensure_short_tail(entries_end)?;
        let result = tar.into_result(entries_end).unwrap_or_else(|e| {
            warn!("unable to create build results: {e}");
            None
        });

        Ok((cod, effects, result))
    }

    pub(super) async fn untar_into<R: AsyncRead + Unpin>(
        &self,
        tar: R,
        out_dir: &Utf8Path,
    ) -> Result<Untarred> {
        let mut u = Untarred::default();

        info!("unTARing an archive");
        let ar = TarArchive::new(tar);
        let mut entries = ar.entries().map_err(|e| anyhow!("Failed reading TAR: {e}"))?;
        // Entries MUST be consumed in sequence
        while let Some(entry) = entries.next().await {
            let mut f = entry.map_err(|e| anyhow!("Failed streaming tarball: {e}"))?;
            let name = f.path().map_err(|e| anyhow!("Failed decoding TARed name: {e}"))?;
            let name: Utf8PathBuf = name.to_string_lossy().to_string().into();
            u.entries_end = result::entry_end(&mut f).await?;
            u.seen.entry(&name);

            let errf = |e| anyhow!("Corrupted result {name}: {e}");
            match name.as_str() {
                STDCOD => {
                    let buf = read_entry(&mut f, &name).await?;
                    u.cod = str::from_utf8(&buf).ok().and_then(|s| s.trim().parse().ok());
                }
                STDOUT => {
                    u.out = String::from_utf8(read_entry(&mut f, &name).await?).map_err(errf)?;
                }
                STDERR => {
                    u.err = String::from_utf8(read_entry(&mut f, &name).await?).map_err(errf)?;
                }
                MD_TOML => {
                    let buf = read_entry(&mut f, &name).await?;
                    u.md = Some(String::from_utf8(buf).map_err(errf)?);
                }
                _ => {
                    let stored = in_result(out_dir);
                    let false = stored.starts_with(&name) else { continue }; // The dirs leading there
                    let name = name.strip_prefix(&stored).unwrap_or(&name);
                    u.written.push(name.to_owned());
                    info!("creating (RW) {name:?}");
                    self.write_build_artifact(out_dir.join(name), &mut f).await?;
                }
            }
        }
        info!("rustc emitted {} files:", u.written.len());
        u.written.sort();
        Ok(u)
    }

    async fn write_build_artifact<R: AsyncRead + Unpin>(
        &self,
        fname: Utf8PathBuf,
        f: &mut TarEntry<TarArchive<R>>,
    ) -> Result<()> {
        let header = f.header();
        let mode = header.mode().map_err(|e| anyhow!("Corrupted result mode: {e}"))?;

        // Anything may be found in results' dir: this isn't worth a panic
        if let Some(field) = unexpected_header_field(header) {
            bail!("Unexpected {field} in the header of {fname}")
        }

        match header.entry_type() {
            EntryType::Regular if is_dotd(&fname) => {
                let buf = read_entry(f, &fname).await?;
                let buf = str::from_utf8(&buf).map_err(|e| anyhow!("Corrupted result .d: {e}"))?;

                // Avoid spurious recompilation when testing local code with eg. `snapbox`
                let buf = buf.replace(&env_dep(CARGO_RUSTC_CURRENT_DIR!(), virtual_wroot()), "");

                // NOTE: rewrite text here so cargo shows host paths and keeps the illusion
                // but really binaries (rlib, rmeta and such) cannot be modified.
                let buf = self.un_rewrite_str(&buf);

                info!("opening (Watomic) file {fname}");
                fs().write_atomic_bytes(&fname, &buf.into_bytes(), mode)
                    .map_err(|e| anyhow!("Failed writing unTARed {fname}: {e}"))?;
            }

            // Artifacts can be big: they go straight to disk
            EntryType::Regular => {
                info!("opening (Watomic) file {fname}");
                let errf = |e| anyhow!("Failed writing unTARed {fname}: {e}");
                let mut file = fs().atomic_writer(&fname, mode).map_err(errf)?;
                let mut chunks = BufReader::with_capacity(64 * 1024, f);
                let size = copy_buf(&mut chunks, &mut Blocking(&mut file)).await.map_err(errf)?;
                file.commit().map_err(errf)?;
                debug!("produced {size}B {fname}");
            }

            EntryType::Directory => {
                info!("creating path {fname}");
                fs().create_dir_all_mode(&fname, mode)
                    .map_err(|e| anyhow!("Failed `mkdir -p {fname}`: {e}"))?;
            }

            EntryType::Symlink => {
                info!("creating symlink {fname}");
                let name = f
                    .link_name()
                    .map_err(|e| anyhow!("Failed reading link name of {fname}: {e}"))?;
                let Some(name) = name else { bail!("Link name not present for {fname}") };
                let Some(name) = Utf8Path::from_path(&name) else {
                    bail!("Link name of {fname} is not UTF-8: {name:?}")
                };
                fs().symlink_file(name, &fname)
                    .map_err(|e| anyhow!("Failed `ln -s {name} {fname}`: {e}"))?;
            }

            entryty => bail!("BUG: unexpected entry type {entryty:?}"),
        }

        match fs().mode(&fname) {
            Err(e) => bail!("BUG: cannot get mode of just-written {fname}: {e}"),
            Ok(w) if w != mode => {
                bail!("BUG: mode of just-written {fname} doesn't match {mode:#o}: {w:#o}")
            }
            Ok(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod s_un_tarring {
    use anyhow::Result;
    use async_tar::Builder as TarBuilder;
    use camino::{Utf8Path, Utf8PathBuf};
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    use super::Untarred;
    use crate::{
        build::{STDCOD, STDERR, STDOUT},
        cache::{
            compressing::head::Head,
            result::{self, MD_TOML, header_for, stored_for_tests},
        },
        dirs::{Dirs, Paths},
        green::Green,
        md::{Md, MdId},
        stage::Stage,
        sys::{Fs, Sys, TAR_BLOCK, fake::FakeFs, fs},
    };

    #[tokio::test]
    async fn bad_results_fall_back_to_building() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let src = dirs.result_of(&Stage::output(mdid), "c0ffee");
        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let out_dir = Utf8Path::new("/target/debug/deps");

        assert!(!paths.reuse_out(mdid, out_dir, None).await?, "nothing there");

        fs.file(&src, "nonsense");
        assert!(!paths.reuse_out(mdid, out_dir, None).await?, "not a result");
        assert_eq!(fs.written(), [] as [Utf8PathBuf; 0], "nothing extracted, bad result removed");

        // Can't write what it holds
        let _ = stored_for_tests(src.as_str()).await?;
        fs.readonly("/ro");
        assert!(!paths.reuse_out(mdid, "/ro".into(), None).await?);
        assert!(!fs.exists(&src));
        Ok(())
    }

    async fn extract(paths: &Paths, src: &Utf8Path, out_dir: &Utf8Path) -> Result<bool> {
        let (_, tar) = result::stream(src)?;
        paths.extract_result(tar, src, out_dir, None).await
    }

    #[tokio::test]
    async fn too_little_room_to_extract_fails() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let src = dirs.result_of(&Stage::output(mdid), "c0ffee");
        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let out_dir = Utf8Path::new("/target/debug/deps");

        let tar = tarball(&[("1", ""), ("2", ""), (MD_TOML, "stamp = 3")]).await?;
        let mut zst = Head::of(&tar).frame();
        zst.extend_from_slice(&compress_to_vec(tar.as_slice(), CompressionLevel::Fastest));
        fakefs.file(&src, &zst);

        fakefs.free_space_left(tar.len() as u64 - 1);
        let e = paths.reuse_out(mdid, out_dir, None).await.unwrap_err().to_string();
        assert!(e.starts_with("Not enough disk space for /target/debug/deps: "), "{e}");
        assert!(e.ends_with(&format!(" needed to extract {src}")), "{e}");
        assert!(!fakefs.exists(&src));

        fakefs.file(&src, &zst);
        fakefs.free_space_left(tar.len() as u64);
        assert!(paths.reuse_out(mdid, out_dir, None).await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_reused_result_gives_back_its_md_when_asked() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let (out_dir, md_path) =
            (Utf8Path::new("/target/debug/deps"), mdid.path("/target/debug".into()));

        let mut md: Md = mdid.into();
        md.push_block(&Stage::output(mdid), "FROM rust AS x\nRUN rustc");
        md.set_recipe(&Green::default(), &[]);
        let recipe = md.recipe_sha256().expect("set");
        let src = dirs.result_of(&Stage::output(mdid), md.recipe());
        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let mut built = md.clone();
        built.writes.push("deps/libx-3333333333333333.rlib".into());
        let built = toml::to_string(&built)?;
        let stored = async |md_toml: &str| -> Result<()> {
            let tar = tarball(&[("1", ""), ("2", ""), (MD_TOML, md_toml)]).await?;
            let mut zst = Head { recipe, ..Head::of(&tar) }.frame();
            zst.extend_from_slice(&compress_to_vec(tar.as_slice(), CompressionLevel::Fastest));
            fakefs.file(&src, &zst);
            Ok(())
        };

        stored(&built).await?;
        assert!(paths.reuse_out(mdid, out_dir, None).await?);
        assert_eq!(fakefs.read(&md_path), None);
        assert!(paths.reuse_out(mdid, out_dir, Some((&md, &md_path))).await?);
        assert_eq!(fakefs.read(&md_path).as_deref(), Some(built.as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn a_result_of_another_recipe_is_kept_unless_named_after_this_one() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let mdid = MdId::from("3333333333333333");
        let (out_dir, md_path) =
            (Utf8Path::new("/target/debug/deps"), mdid.path("/target/debug".into()));

        let md_of = |run: &str| {
            let mut md: Md = mdid.into();
            md.push_block(&Stage::output(mdid), &format!("FROM rust AS x\nRUN {run}"));
            md.set_recipe(&Green::default(), &[]);
            md
        };
        let (old, md) = (md_of("rustc --old"), md_of("rustc --new"));
        let (src_old, src) = (
            dirs.result_of(&Stage::output(mdid), old.recipe()),
            dirs.result_of(&Stage::output(mdid), md.recipe()),
        );
        let paths = Paths { dirs: Some(dirs), ..Default::default() };

        let tar = tarball(&[("1", ""), ("2", ""), (MD_TOML, &toml::to_string(&old)?)]).await?;
        let compressed = compress_to_vec(tar.as_slice(), CompressionLevel::Fastest);
        let stored = |recipe: Option<[u8; 32]>| {
            let mut zst = Head { recipe: recipe.expect("set"), ..Head::of(&tar) }.frame();
            zst.extend_from_slice(&compressed);
            zst
        };

        fakefs.file(&src_old, stored(old.recipe_sha256()));
        assert!(!paths.reuse_out(mdid, out_dir, Some((&md, &md_path))).await?);
        assert_eq!(fakefs.read(&md_path), None, "no Md given back");
        assert!(fs().exists(&src_old), "kept, for going back to that recipe");

        // Named after this recipe, yet of another: told by its head, else by its md.toml
        for recipe in [old.recipe_sha256(), md.recipe_sha256()] {
            fakefs.file(&src, stored(recipe));
            assert!(!paths.reuse_out(mdid, out_dir, Some((&md, &md_path))).await?);
            assert_eq!(fakefs.read(&md_path), None, "no Md given back");
            assert!(!fs().exists(&src), "for this build's result to take its place");
        }
        Ok(())
    }

    async fn tarball(entries: &[(&str, &str)]) -> Result<Vec<u8>> {
        let mut w = TarBuilder::new(vec![]);
        for (fname, data) in entries {
            w.append(&header_for(fname, data.len())?, data.as_bytes()).await?;
        }
        w.finish().await?;
        Ok(w.into_inner().await?)
    }

    #[tokio::test]
    async fn only_sound_results_get_reused() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let src = Utf8Path::new("/results/out-3333333333333333.tar.zst");
        let out_dir = Utf8Path::new("/target/debug/deps");
        let paths = Paths::default();
        let headed = |head: Head, tar: &[u8]| {
            let mut zst = head.frame();
            zst.extend_from_slice(&compress_to_vec(tar, CompressionLevel::Fastest));
            zst
        };
        let zst = |tar: &[u8]| headed(Head::of(tar), tar);

        let good = [("1", "out"), ("2", "err"), ("deps/a.rmeta", "rmeta"), (MD_TOML, "stamp = 3")];
        let good_tar = tarball(&good).await?;
        let good_zst = zst(&good_tar);
        fakefs.file(src, &good_zst);
        assert!(extract(&paths, src, out_dir).await?);
        assert!(fakefs.written().contains(&out_dir.join("a.rmeta")));

        // Of a build script run's OUT_DIR: along with its package's dir
        let run =
            [("1", ""), ("2", ""), ("x-1111111111111111/out/gen.rs", "rs"), (MD_TOML, "stamp = 3")];
        fakefs.file(src, zst(&tarball(&run).await?));
        let run_dir = Utf8Path::new("/target/debug/build/x-1111111111111111/out");
        assert!(extract(&paths, src, run_dir).await?);
        assert!(fakefs.written().contains(&run_dir.join("gen.rs")));

        // A RUN that says nothing still writes its (empty) stdio files
        let silent = [("1", ""), ("2", ""), (MD_TOML, "stamp = 3")];
        fakefs.file(src, zst(&tarball(&silent).await?));
        assert!(extract(&paths, src, out_dir).await?);

        // Results get checked against their head
        let head = Head::of(&good_tar);
        let size = head.size;
        let headed = |head: Head| headed(head, &good_tar);

        let surprise = {
            let mut header = header_for("deps/a.rmeta", "rmeta".len())?;
            header.set_uid(1);
            header.set_cksum();
            let mut w = TarBuilder::new(vec![]);
            w.append(&header, b"rmeta".as_slice()).await?;
            w.finish().await?;
            w.into_inner().await?
        };

        for (bad, why) in [
            (b"nonsense".to_vec(), "Failed"),
            (compress_to_vec(good_tar.as_slice(), CompressionLevel::Fastest), "Bad head"),
            (zst(b"nonsense"), "Failed streaming"),
            // The earlier versions wrote the exporter's tarball as an entry
            (zst(&tarball(&[("result.tar", "tar"), (MD_TOML, "")]).await?), "Missing stdio"),
            (zst(&tarball(&good[..3]).await?), "Last entry"),
            (good_zst[..good_zst.len() - 8].to_vec(), "Failed streaming"),
            (zst(&surprise), "Unexpected uid"),
            (headed(Head { sha256: [0; 32], ..head.clone() }), "not the sha256:0000"),
            (headed(Head { size: size - 1, ..head.clone() }), "more than the"),
            (headed(Head { size: size + 1, ..head }), "bytes, not the"),
        ] {
            fakefs.file(src, bad);
            let e = extract(&paths, src, out_dir).await.expect_err(why).to_string();
            assert!(e.contains(why), "{why:?} not in {e:?}");
        }
        Ok(())
    }

    async fn result(crate_hash: &str, code: i32) -> Result<Vec<u8>> {
        let mut w = TarBuilder::new(vec![]);
        let artifact = format!("deps/libmycrate-{crate_hash}.rlib");
        for (fname, data) in [
            (artifact.as_str(), "rlib"),
            (STDOUT, &format!("out of {crate_hash}")),
            (STDERR, &format!("err of {crate_hash}")),
            (STDCOD, &format!("{code}")),
        ] {
            let header = header_for(fname, data.len())?;
            w.append(&header, data.as_bytes()).await?;
        }
        Ok(w.into_inner().await?)
    }

    #[tokio::test]
    async fn stdio_and_errcode_files_never_reach_host_disk() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let out_dir = Utf8Path::new("/target/debug/deps");
        fs.mkdir(out_dir);

        let paths = Paths::default();
        for (crate_hash, code) in [("1111111111111111", 0), ("2222222222222222", 1)] {
            let tarball = result(crate_hash, code).await?;
            let Untarred { cod, out, err, written, entries_end, .. } =
                paths.untar_into(tarball.as_slice(), out_dir).await?;
            assert_eq!(entries_end, (tarball.len() - 2 * TAR_BLOCK as usize) as u64);
            assert_eq!(cod, Some(code));
            assert_eq!(out, format!("out of {crate_hash}"));
            assert_eq!(err, format!("err of {crate_hash}"));
            assert_eq!(written, [Utf8PathBuf::from(format!("libmycrate-{crate_hash}.rlib"))]);
        }

        assert_eq!(
            fs.written(),
            [
                "/target/debug/deps/libmycrate-1111111111111111.rlib",
                "/target/debug/deps/libmycrate-2222222222222222.rlib",
            ]
        );
        Ok(())
    }
}

#[cfg(test)]
mod build_stdout_for_all {
    use proptest::prelude::*;

    use super::Effects;
    use crate::dirs::Paths;

    fn stdout(out: &str) -> Effects {
        Effects::from_stdio(&Paths::default(), out, "", vec![])
    }

    proptest! {
        #[test]
        fn rustc_env_instructions_set_env_vars_at_line_start(var in "[A-Z_][A-Z0-9_]{0,10}", val in "[!-~]([ -~]{0,20}[!-~])?") {
            for prefix in ["cargo:", "cargo::"] {
                let set = stdout(&format!("{prefix}rustc-env={var}={val}"));
                prop_assert_eq!(set.rustc_envs.into_iter().collect::<Vec<_>>(), vec![(var.clone(), val.clone())]);
                let echoed = stdout(&format!("echo {prefix}rustc-env={var}={val}"));
                prop_assert!(echoed.rustc_envs.is_empty());
            }
        }
    }
}
