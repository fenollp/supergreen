//! While cargo runs, looks at a few of the stored results: for bad and unused ones not to pile up.
//! Unused answers of challenges (see [`crate::challenges`]) go too.
//!
//! A build never waits for this: it's told to stop once cargo is done, then dies with the plugin.
//! Stopping anywhere is safe, as all it ever does is read files and remove some.
//!
//! What it costs doesn't grow with how many results there are, only how long it takes to get to
//! see them all does.

use std::{
    hash::{BuildHasher, RandomState},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use camino::{Utf8Path, Utf8PathBuf};
use log::{info, warn};
use tokio::{runtime::Handle, task, time};

use crate::{
    cache::result::{Checked, discard_if_bad, remove_same},
    dirs::Dirs,
    sys::{Stamp, SysFs, fs},
};

/// Builds shorter than this go without: it would show on those, and they store few results, if any.
const GRACE: Duration = Duration::from_secs(5);

/// How many of results' 256 buckets get listed
const BUCKETS: usize = 8;

/// How many results get read, at most
const CHECKS: usize = 32;

/// No more results get read once that many (compressed) bytes were: the last one may go past it
const BYTES: u64 = 64 << 20;

/// How many unused results get removed, at most
const EVICTIONS: usize = 64;

/// Results (and answers) no build wanted for that long get removed. Builds touch the ones they
/// come across, once a day at most.
const UNUSED: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Goes on until dropped, at most: see [`Dirs::upkeep`].
pub(crate) struct Upkeep {
    stop: Arc<AtomicBool>,
}

impl Drop for Upkeep {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed); // Not waiting on the thread
    }
}

impl Dirs {
    /// Looks after stored results while cargo runs, until what this gives is dropped.
    #[must_use]
    pub(crate) fn upkeep(&self) -> Upkeep {
        let stop = Arc::new(AtomicBool::new(false));
        let round = Round { fs: fs(), dirs: self.clone(), stop: stop.clone() };
        // Detached: dies with the runtime, which never waits on it (see `block_on` in main.rs)
        drop(task::spawn(async move {
            time::sleep(GRACE).await;
            if round.stopped() {
                return;
            }
            let rt = Handle::current();
            let _ = task::spawn_blocking(move || round.run(&rt))
                .await
                .inspect(|tally| info!("upkeep: {tally:?}"))
                .inspect_err(|e| warn!("upkeep: {e}"));
        }));
        Upkeep { stop }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Tally {
    seen: usize,
    evicted: usize,
    /// Answers of challenges
    forgotten: usize,
    checked: usize,
    discarded: usize,
    read: u64,
}

struct Round {
    /// Other threads do not see `fs()`: hold on to it.
    fs: SysFs,
    dirs: Dirs,
    stop: Arc<AtomicBool>,
}

impl Round {
    /// Blocks: `rt` drives what reads results.
    fn run(&self, rt: &Handle) -> Tally {
        let mut results = self.sample();
        let mut tally = Tally { seen: results.len(), ..Default::default() };

        results.sort_by_key(|(stamp, _)| stamp.modified); // Oldest first
        let now = SystemTime::now();
        let unused = results.partition_point(|(stamp, _)| {
            now.duration_since(stamp.modified).is_ok_and(|unused| unused > UNUSED)
        });
        for (stamp, src) in results.drain(..unused).take(EVICTIONS) {
            if self.stopped() {
                return tally;
            }
            if remove_same(&*self.fs, &src, stamp).is_ok() {
                self.forget_stats(&src);
                tally.evicted += 1;
            }
        }

        tally.forgotten = self.forget_unused_answers(now);

        while tally.checked < CHECKS && tally.read < BYTES && !results.is_empty() {
            if self.stopped() {
                break;
            }
            // The lowest of two dice: mostly old ones, though any may come out
            let (_, src) = results.swap_remove(below(results.len()).min(below(results.len())));
            let (checked, read) = rt.block_on(discard_if_bad(&*self.fs, &src, &self.stop));
            tally.checked += 1;
            tally.read += read;
            if matches!(checked, Checked::Discarded) {
                self.forget_stats(&src);
                tally.discarded += 1;
            }
        }
        tally
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// All results of some buckets, picked at random
    fn sample(&self) -> Vec<(Stamp, Utf8PathBuf)> {
        let within = |dir: &Utf8Path| self.fs.read_dir(dir).unwrap_or_default();
        let mut buckets = within(&self.dirs.results);
        let mut results = vec![];
        for _ in 0..BUCKETS.min(buckets.len()) {
            if self.stopped() {
                break;
            }
            let bucket = buckets.swap_remove(below(buckets.len()));
            results.extend(
                within(&bucket)
                    .into_iter()
                    .filter(|path| path.as_str().ends_with(".tar.zst"))
                    .filter_map(|path| Some((self.fs.stamp(&path).ok()?, path))),
            );
        }
        results
    }

    /// Answers no build read for long: answers of other bases, or of other versions of ours
    fn forget_unused_answers(&self, now: SystemTime) -> usize {
        let answers = self.fs.read_dir(&self.dirs.answers).unwrap_or_default();
        let mut forgotten = 0;
        for path in answers.into_iter().filter(|path| path.extension() == Some("toml")) {
            if self.stopped() || forgotten == EVICTIONS {
                break;
            }
            let Ok(stamp) = self.fs.stamp(&path) else { continue };
            let unused = now.duration_since(stamp.modified).is_ok_and(|unused| unused > UNUSED);
            if unused && remove_same(&*self.fs, &path, stamp).is_ok() {
                forgotten += 1;
            }
        }
        forgotten
    }

    /// What building a result cost is of no use without it.
    fn forget_stats(&self, src: &Utf8Path) {
        if let Some(stats) = self.dirs.stats_of_result(src) {
            let _ = self.fs.remove_file(&stats); // There may be none
        }
    }
}

/// Some number under `n`, which isn't 0. Random enough for picking files.
fn below(n: usize) -> usize {
    let random = RandomState::new().hash_one(n);
    usize::try_from(random % n as u64).expect("PROOF: under n, a usize")
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, atomic::AtomicBool},
        time::Duration,
    };

    use anyhow::Result;
    use camino::Utf8PathBuf;
    use tokio::runtime::Builder;

    use super::{CHECKS, EVICTIONS, Round, Tally, UNUSED, below};
    use crate::{
        cache::result::stored_for_tests,
        dirs::Dirs,
        sys::{Fs, Sys, fake::FakeFs},
    };

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn round(fs: &Arc<FakeFs>, stopped: bool) -> Result<Tally> {
        let stop = Arc::new(AtomicBool::new(stopped));
        let rt = Builder::new_multi_thread().worker_threads(1).build()?;
        Ok(Round { fs: fs.clone(), dirs: Dirs::faked(), stop }.run(rt.handle()))
    }

    fn result(i: usize) -> (Utf8PathBuf, Utf8PathBuf) {
        let name = format!("33/out-{i:016x}");
        (format!("/results/{name}.tar.zst").into(), format!("/stats/{name}.toml").into())
    }

    /// A good result, read by none of the fakes' users
    fn good() -> Result<Vec<u8>> {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let rt = Builder::new_current_thread().build()?;
        rt.block_on(stored_for_tests("/elsewhere.tar.zst"))
    }

    #[test]
    fn bad_and_unused_results_go() -> Result<()> {
        let fs = FakeFs::new();
        assert_eq!(round(&fs, false)?, Tally::default(), "no results dir");

        let good = good()?;
        let [fresh, unused, bad] = [1, 2, 3].map(result);
        for (src, stats) in [&fresh, &unused, &bad] {
            fs.file(src, &good);
            fs.file(stats, "");
        }
        fs.age(&fresh.0, UNUSED - DAY);
        fs.age(&unused.0, UNUSED + DAY);
        fs.file(&bad.0, "nonsense");
        fs.file("/results/33/.out-3.tar.zst.being-written", "");
        let all = fs.written();

        assert_eq!(round(&fs, true)?, Tally::default(), "told to stop");
        assert_eq!(fs.written(), all);

        let tally = round(&fs, false)?;
        assert_eq!((tally.seen, tally.evicted, tally.checked, tally.discarded), (3, 1, 2, 1));
        let being_written = "/results/33/.out-3.tar.zst.being-written".into();
        assert_eq!(fs.written(), [being_written, fresh.0.clone(), fresh.1]);

        // Wanted by a build
        fs.age(&fresh.0, UNUSED + DAY);
        fs.touch(&fresh.0)?;
        assert_eq!(round(&fs, false)?.evicted, 0);
        Ok(())
    }

    #[test]
    fn unused_answers_go() -> Result<()> {
        let fs = FakeFs::new();
        let [fresh, unused] = ["/answers/answers-1.toml", "/answers/answers-2.toml"];
        for answers in [fresh, unused] {
            fs.file(answers, "yes = []\n");
        }
        fs.age(fresh, UNUSED - DAY);
        fs.age(unused, UNUSED + DAY);

        assert_eq!(round(&fs, true)?.forgotten, 0, "told to stop");
        assert_eq!(round(&fs, false)?.forgotten, 1);
        assert_eq!(fs.written(), [Utf8PathBuf::from(fresh)]);
        Ok(())
    }

    #[test]
    fn does_so_much_at_once() -> Result<()> {
        let fs = FakeFs::new();
        for i in 0..1000 {
            let (src, _) = result(i);
            fs.file(&src, "nonsense");
            if i < 500 {
                fs.age(&src, UNUSED + DAY);
            }
        }
        let tally = round(&fs, false)?;
        assert_eq!((tally.seen, tally.evicted, tally.checked), (1000, EVICTIONS, CHECKS));
        assert_eq!(fs.written().len(), 1000 - EVICTIONS - CHECKS);
        Ok(())
    }

    #[test]
    fn any_gets_picked() {
        let mut picked = [false; 8];
        for _ in 0..1000 {
            picked[below(8)] = true;
        }
        assert_eq!(picked, [true; 8]);
        assert_eq!(below(1), 0);
    }
}
