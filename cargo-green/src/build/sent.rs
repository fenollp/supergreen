//! Containerfiles as builds read them

use anyhow::{Result, anyhow};
use camino::Utf8Path;

use crate::{
    dirs::Paths,
    md::{ContextDir, DIESES},
    sys::fs,
};

/// A Containerfile as builds read it: without our `##` lines, in a dir of its own (gone once
/// dropped) that is also their filesystem context. Builds see no file from there: ours `ADD`
/// nor `COPY` none of the default context.
///
/// Not via STDIN: `buildx` then copies it into dirs of `$TMPDIR` (`dockerfile*`, `empty-dir*`) that
/// stay when it dies of a SIGHUP or a SIGPIPE (e.g. as its terminal closes, or as we stop first).
/// Ours go in [`crate::dirs::Dirs::var_run`] when we have it: per user, emptied at logout.
pub(crate) struct Sent(ContextDir);

impl Sent {
    pub(crate) const FILE: &str = "Containerfile";

    pub(crate) fn new(paths: &Paths, containerfile: &Utf8Path) -> Result<Self> {
        let script = fs()
            .read_to_string(containerfile)
            .map_err(|e| anyhow!("Failed reading {containerfile}: {e}"))?;
        Self::of(paths, &script)
    }

    pub(crate) fn of(paths: &Paths, script: &str) -> Result<Self> {
        let within = paths.dirs.as_ref().map_or_else(crate::dirs::tmp, |dirs| dirs.var_run.clone());
        let ctx = ContextDir::within(&within, "sent")?;
        let path = ctx.0.join(Self::FILE);
        let sent: String = script
            .lines()
            .filter(|line| !line.starts_with(DIESES))
            .flat_map(|line| [line, "\n"])
            .collect();
        // Same fs as ContextDir's
        std::fs::write(&path, sent).map_err(|e| anyhow!("Failed writing {path}: {e}"))?;
        Ok(Self(ctx))
    }

    #[must_use]
    pub(crate) fn dir(&self) -> &Utf8Path {
        &self.0.0
    }
}
