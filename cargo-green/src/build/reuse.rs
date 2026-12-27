//! Stored results, put to use in place of builds

use std::time::Instant;

use anyhow::{Error, Result, anyhow};
use camino::Utf8Path;
use log::{debug, info, warn};
use tokio::io::{AsyncRead, copy, sink};

use super::untar::{Untarred, room_for};
use crate::{
    cache::result::{self},
    dirs::Paths,
    md::{Change, Md, MdId},
    stage::Stage,
    stats::{Missed, ReplayStats, ms_since},
    sys::fs,
};

impl Paths {
    /// Returns whether `target`'s result was extracted into `out_dir`.
    ///
    /// Results' dir may hold anything (others than us can write there): a bad result isn't worth
    /// stopping compilation for, whatever comes next builds it. A disk too full to extract it is.
    /// It gets removed whatever the failure: the next build with a runner stores it again.
    /// With `expected`: only a result of this recipe gets reused (results are named after theirs),
    /// then its Md gets written at the path given (for dependents to find). Without one of this
    /// recipe, the latest result of another one tells what changed. Without `expected`: the latest
    /// result gets reused.
    pub(crate) async fn reuse_out(
        &self,
        mdid: MdId,
        out_dir: &Utf8Path,
        expected: Option<(&Md, &Utf8Path)>,
    ) -> Result<bool> {
        let target = Stage::output(mdid);
        debug!("trying to reuse exported result for {target}");
        let Some(ref dirs) = self.dirs else { return Ok(false) };
        let src = match expected {
            Some((expected, _)) => dirs.result_of(&target, expected.recipe()),
            None => {
                let Some(latest) = dirs.results_of(&target).into_iter().next() else {
                    return Ok(false);
                };
                latest
            }
        };
        if !fs().exists(&src) {
            if let Some((expected, _)) = expected
                && let Some(latest) = dirs.results_of(&target).into_iter().next()
            {
                // Kept: going back to its recipe reuses it
                let stored = result::md_alone(&latest).ok();
                let why = self.missed(expected, stored.as_deref(), "recipe");
                info!("not reusing {latest}: {why}");
            }
            return Ok(false);
        }
        info!("reusing exported result {src}");
        result::still_wanted(&src);

        let start = Instant::now();
        let stamp = fs().stamp(&src).ok();
        let discard = |why: &Error| {
            warn!("discarding result {src}: {why}");
            let Some(stamp) = stamp else { return };
            let Err(e) = result::remove_same(&*fs(), &src, stamp) else { return };
            warn!("could not discard {src}: {e}");
        };
        let reused = match result::stream(&src) {
            Err(e) => Err(e),
            // Named after this recipe yet of another, as its head says (put there by something
            // else than us): its md.toml is then read only to say why
            Ok((head, _))
                if let Some((md, _)) = expected
                    && md.recipe_sha256() != Some(head.recipe) =>
            {
                let stored = result::md_alone(&src).ok();
                Err(self.missed(md, stored.as_deref(), "result's head"))
            }
            Ok((head, tar)) => {
                room_for(&src, head.size, out_dir).inspect_err(discard)?;
                self.extract_result(tar, &src, out_dir, expected).await
            }
        }
        .inspect_err(discard)
        .unwrap_or(false);

        if reused && let Some(chitchat) = self.chitchat() {
            let replay = ReplayStats {
                replaying_ms: ms_since(start),
                read_bytes: std::fs::metadata(&src).map(|m| m.len()).unwrap_or_default(),
            };
            if let Some(stats) = dirs.stats_of_result(&src) {
                chitchat.replayed(mdid, replay, &stats);
            }
        }

        Ok(reused)
    }

    pub(super) async fn extract_result(
        &self,
        mut tar: impl AsyncRead + Unpin,
        src: &Utf8Path,
        out_dir: &Utf8Path,
        expected: Option<(&Md, &Utf8Path)>,
    ) -> Result<bool> {
        fs().create_dir_all(out_dir).map_err(|e| anyhow!("Failed to `mkdir -p {out_dir}`: {e}"))?;

        // NOTE: checks as it extracts: what comes out of a bad result gets replaced once it's built
        let untarred = self.untar_into(&mut tar, out_dir).await?;
        untarred.seen.ensure_sound()?;
        // Unread: the end of the archive. Reaching it checks all of the tarball against its head
        let _ = copy(&mut tar, &mut sink()).await.map_err(|e| anyhow!("Bad result: {e}"))?;
        let Untarred { cod, out, err, written, md, .. } = untarred;

        // Shouldn't happen: we're not caching build failures
        if let Some(code) = cod
            && code != 0
        {
            warn!("discarding failed result (exit code {code}): {src}");
            let _ = fs().remove_file(src);
            return Ok(false);
        }

        if let Some((expected, md_path)) = expected {
            // NOTE: what got extracted gets replaced once built
            let md = match md {
                Some(md) if expected.recipe_change(&md).is_none() => md,
                md => return Err(self.missed(expected, md.as_deref(), "md.toml")),
            };
            info!("opening (Watomic) Md {md_path}");
            fs().write_atomic(md_path, &md)
                .map_err(|e| anyhow!("Failed writing {md_path}: {e}"))?;
        }

        // Forward the wrapped rustc's stdio so cargo behaves as if it had run rustc itself.
        let _ = self.fwd_stdout(&out, None);
        let _ = self.fwd_stderr(&err, None);
        info!("reused {} files from {src}", written.len());
        Ok(true)
    }
}

impl Paths {
    /// The stored result, of `stored` md.toml, isn't of the `expected` recipe: says which part of
    /// it changed (`otherwise` when that can't be told).
    fn missed(&self, expected: &Md, stored: Option<&str>, otherwise: &str) -> Error {
        let change = (stored.and_then(|md| expected.recipe_change(md)))
            .unwrap_or_else(|| Change::Own(otherwise.to_owned()));
        let why = anyhow!("Result of another recipe, as {change} changed");
        if let Some(chitchat) = self.chitchat() {
            let (this, name) = (expected.this(), expected.name());
            chitchat.missed(Missed { this, name, change });
        }
        why
    }
}
