use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use futures::future::LocalBoxFuture;

use crate::{
    build::{Built, Effects},
    dotd::is_dotd,
    green::Green,
    md::BuildContext,
    stage::Stage,
    sys::{Builds, fs},
};

/// A runner whose builds report `stdout` and `stderr`, as their call left them in its
/// result, and having written `written`.
pub(crate) struct FakeBuilds {
    stdout: String,
    stderr: String,
    written: Vec<Utf8PathBuf>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    containerfiles: Vec<Utf8PathBuf>, // Built, in order.
    contexts: Vec<Vec<BuildContext>>, // Given each build, in order.
    failures: VecDeque<String>,       // What the next builds fail with.
}

impl FakeBuilds {
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Self::with_stdio("", "", [""; 0])
    }

    #[must_use]
    pub(crate) fn with_written<P: AsRef<Utf8Path>>(
        files: impl IntoIterator<Item = P>,
    ) -> Arc<Self> {
        Self::with_stdio("", "", files)
    }

    #[must_use]
    pub(crate) fn with_stdio<P: AsRef<Utf8Path>>(
        stdout: &str,
        stderr: &str,
        written: impl IntoIterator<Item = P>,
    ) -> Arc<Self> {
        Arc::new(Self {
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            written: written.into_iter().map(|x| x.as_ref().into()).collect(),
            inner: Mutex::default(),
        })
    }

    /// The next build fails with `e`.
    pub(crate) fn fail_next(&self, e: &str) {
        self.lock().failures.push_back(e.to_owned());
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    #[must_use]
    pub(crate) fn built(&self) -> Vec<Utf8PathBuf> {
        self.lock().containerfiles.clone()
    }

    /// The build contexts each build was given.
    #[must_use]
    pub(crate) fn contexts(&self) -> Vec<Vec<BuildContext>> {
        self.lock().contexts.clone()
    }
}

impl Builds for FakeBuilds {
    fn build_out<'a>(
        &'a self,
        green: &'a Green,
        containerfile: &'a Utf8Path,
        target: &'a Stage,
        contexts: &'a BTreeSet<BuildContext>,
        out_dir: &'a Utf8Path,
        _: Option<&'a Utf8Path>,
    ) -> LocalBoxFuture<'a, Built> {
        Box::pin(async move {
            let data = "Some data\n";
            for written in &self.written {
                let path = out_dir.join(written);
                // Dep-infos planted ahead (see `Tree::exporting_macros`) stay as they are
                if is_dotd(written) && fs().exists(&path) {
                    continue;
                }
                fs().write(&path, data).unwrap();
            }
            let mut inner = self.lock();
            inner.containerfiles.push(containerfile.to_owned());
            inner.contexts.push(contexts.iter().cloned().collect());
            let built = inner.failures.pop_front().map_or(Ok(()), |e| bail!(e));
            drop(inner);
            let call = format!("docker buildx build --target={target}");
            let envs = format!("{}=\"1\"", DOCKER_BUILDKIT!());
            let effects = Effects::from_stdio(
                &green.computed.paths,
                &self.stdout,
                &self.stderr,
                self.written.clone(),
            );
            Built { call, envs, effects, result: None, built }
        })
    }

    fn build_cacheonly<'a>(
        &'a self,
        _green: &'a Green,
        containerfile: &'a Utf8Path,
        _target: &'a Stage,
    ) -> LocalBoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut inner = self.lock();
            inner.containerfiles.push(containerfile.to_owned());
            inner.contexts.push(vec![]);
            drop(inner);
            Ok(())
        })
    }
}
