use std::{collections::BTreeMap, fmt::Write};

use indexmap::IndexSet;

use super::{BuildStats, Missed, ReplayStats, human_size};
use crate::{
    PKG,
    coloring::Paint,
    r#final::Finals,
    md::{Change, MdId},
};

/// The whole run, as its wrappers told it.
#[derive(Debug, Default)]
pub(crate) struct Report {
    /// Crates this run built.
    pub(crate) built: Vec<BuildStats>,
    /// Crates this run replayed, with what building them had cost (when that was recorded).
    pub(crate) replayed: Vec<(ReplayStats, BuildStats)>,
    /// Crates this run compiled itself, with no runner
    pub(crate) compiled_here: usize,
    /// Results this run stored in the results cache: new ones
    pub(crate) stored: usize,
    /// Stored results that were of another recipe (see `Md::recipe_change`)
    pub(crate) missed: Vec<Missed>,
    /// What wrappers warned about
    pub(crate) warnings: IndexSet<String>,
    /// Steps that should have been cached: how many ran, and for how long (in ms)
    pub(crate) reran: (u32, u64),
    /// What to write the final path out of
    pub(crate) finals: Finals,
    /// How long the build took, as the one who waited on it saw it.
    pub(crate) wall_ms: u64,
}

impl Report {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.built.is_empty()
            && self.replayed.is_empty()
            && self.compiled_here == 0
            && self.missed.is_empty()
    }

    /// What to warn the user about, once the build is over. Of steps that ran again, only how many:
    /// each crate depending on these says so, and logs have the details.
    pub(crate) fn warnings(&self) -> impl Iterator<Item = String> + use<'_> {
        let (steps, ms) = self.reran;
        let reran = (steps != 0).then(|| {
            let s = if steps == 1 { "" } else { "s" };
            let took = secs(ms);
            format!("{steps} step{s} ran again ({took}) instead of being cached (eg. after BuildKit's GC)")
        });
        self.warnings.iter().cloned().chain(reran)
    }

    /// The report, as printed once the build is over, in the colors of `paint`: two lines.
    ///
    /// What was saved is what replayed builds had taken, minus what replaying them took. It is
    /// a total over crates that mostly ran side by side, not a wall-clock claim: so it is told
    /// as a share of what building everything would have taken (all the same sums).
    #[must_use]
    pub(crate) fn report(&self, paint: &Paint) -> String {
        let (green, yellow, cyan) = (&paint.ok, &paint.skip, &paint.note);
        // Cargo's own status style: bold green labels, right-aligned on 12 columns.
        let label = |txt: &str| paint.title.apply_to(format!("{txt:>12}"));

        let (replayed, built, here) = (self.replayed.len(), self.built.len(), self.compiled_here);
        let total = replayed + built + here;
        let remotely = self.built.iter().filter(|b| b.remote).count();

        let mut counts = vec![];
        if replayed != 0 {
            let share = percent(count(replayed), count(total));
            counts.push(green.apply_to(format!("{replayed} replayed ({share}%)")).to_string());
        }
        if built != 0 {
            counts.push(yellow.apply_to(format!("{built} built")).to_string());
        }
        if remotely != 0 {
            counts.push(cyan.apply_to(format!("{remotely} remotely")).to_string());
        }
        if here != 0 {
            counts.push(yellow.apply_to(format!("{here} compiled on the host")).to_string());
        }
        if self.stored != 0 {
            counts.push(green.apply_to(format!("{} new", self.stored)).to_string());
        }
        let mut lines = format!(
            "{} {total} crate{} — {}\n",
            paint.title.apply_to(format!("{PKG}:")),
            if total == 1 { "" } else { "s" },
            counts.join(", "),
        );

        for (n, line) in self.rebuilt().into_iter().enumerate() {
            let label = label(if n == 0 { "rebuilt" } else { "" });
            let _ = writeln!(lines, "{label}  {}", yellow.apply_to(line));
        }

        let replaying: u64 = self.replayed.iter().map(|(r, _)| r.replaying_ms).sum();
        let building: u64 = self.built.iter().map(|b| b.building_ms).sum();
        let was: u64 = self.replayed.iter().map(|(_, b)| b.building_ms).sum();
        let saved = was.saturating_sub(replaying);

        let mut times = vec![];
        if saved != 0 {
            let share = percent(saved, was + building);
            times.push(green.apply_to(format!("saved {} ({share}%)", secs(saved))).to_string());
        }
        for (what, ms) in [("wall", self.wall_ms), ("total", replaying), ("building", building)] {
            if ms != 0 {
                times.push(format!("{what} {}", secs(ms)));
            }
        }
        // Compressed tarballs, as stored in the results cache
        let read: u64 = self.replayed.iter().map(|(r, _)| r.read_bytes).sum();
        if read != 0 {
            times.push(format!("{} read back", human_size(read.div_ceil(1_024))));
        }
        if !times.is_empty() {
            let _ = writeln!(lines, "{}  {}", label("time"), times.join(" · "));
        }

        lines
    }
}

impl Report {
    /// Why crates got built again, one line per change: crates whose own recipe changed the same
    /// way, then how many of the others were built on them.
    ///
    /// A crate whose own recipe is the same was missed for a dependency's: that dependency was
    /// most likely missed too, and gets named then. Most crates first, then by name: the same
    /// report for the same misses.
    #[must_use]
    fn rebuilt(&self) -> Vec<String> {
        let mut own: BTreeMap<&str, Vec<&Missed>> = BTreeMap::new();
        let mut on: BTreeMap<MdId, usize> = BTreeMap::new();
        for missed in &self.missed {
            match &missed.change {
                Change::Own(why) => own.entry(why).or_default().push(missed),
                Change::Dep(dep) => *on.entry(*dep).or_default() += 1,
            }
        }
        let mut own: Vec<_> = own.into_iter().collect();
        own.sort_by(|(a, xs), (b, ys)| ys.len().cmp(&xs.len()).then(a.cmp(b)));

        let crates = |n: usize| format!("{n} crate{}", if n == 1 { "" } else { "s" });
        let mut lines = vec![];
        for (why, mut misses) in own {
            misses.sort_by(|a, b| a.name.cmp(&b.name));
            let mut line = match &misses[..] {
                [missed] => format!("{} (its {why} changed)", missed.name),
                _ => {
                    let mut names: Vec<_> =
                        misses.iter().take(5).map(|m| m.name.as_str()).collect();
                    if misses.len() > names.len() {
                        names.push("…");
                    }
                    format!("{}: {why} changed ({})", crates(misses.len()), names.join(", "))
                }
            };
            let dependents: usize = misses.iter().filter_map(|m| on.remove(&m.this)).sum();
            if dependents != 0 {
                let it = if misses.len() == 1 { "it" } else { "them" };
                let _ = write!(line, ", and {} depended on {it}", crates(dependents));
            }
            lines.push(line);
        }
        // Built on dependencies that were not missed this run (eg. they had no stored result)
        let others: usize = on.into_values().sum();
        if others != 0 {
            lines.push(format!("{}: a dependency changed", crates(others)));
        }
        lines
    }
}

/// Whole percents of `part` in `whole`, rounded down (and 0 when there is no `whole`)
#[must_use]
fn percent(part: u64, whole: u64) -> u64 {
    (part.saturating_mul(100)).checked_div(whole).unwrap_or_default().min(100)
}

fn count(n: usize) -> u64 {
    n.try_into().unwrap_or(u64::MAX)
}

/// `830ms`, `5.23s`, `13m`, `5m9s`, `1h2m`
#[must_use]
fn secs(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{}.{:02}s", ms / 1_000, (ms % 1_000) / 10),
        _ => {
            let s = ms / 1_000;
            let mut out = String::new();
            for (n, unit) in [(s / 3_600, 'h'), (s / 60 % 60, 'm'), (s % 60, 's')] {
                if n != 0 {
                    let _ = write!(out, "{n}{unit}");
                }
            }
            out
        }
    }
}

#[cfg(test)]
mod printed {
    use snapbox::{assert_data_eq, str};

    use super::{BuildStats, Missed, ReplayStats, Report, secs};
    use crate::{
        coloring::Paint,
        md::{Change, MdId},
    };

    fn replayed(building_ms: u64) -> (ReplayStats, BuildStats) {
        (
            ReplayStats { replaying_ms: 40, read_bytes: 3_000_000 },
            BuildStats { building_ms, ..BuildStats::default() },
        )
    }

    fn built(remote: bool, building_ms: u64) -> BuildStats {
        BuildStats { remote, building_ms }
    }

    #[test]
    fn a_build_that_replayed_everything_says_what_it_saved() {
        let report = Report {
            replayed: vec![replayed(4_000), replayed(32_000), replayed(20_000)],
            wall_ms: 1_200,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 3 crates — 3 replayed (100%)
        time  saved 55.88s (99%) · wall 1.20s · total 120ms · 8.6MiB read back

"#]]
        );
    }

    #[test]
    fn a_build_says_what_it_built() {
        let report = Report {
            built: vec![built(true, 92_000), built(false, 8_000)],
            stored: 2,
            wall_ms: 94_000,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 2 crates — 2 built, 1 remotely, 2 new
        time  wall 1m34s · building 1m40s

"#]]
        );
    }

    fn missed(n: u64, name: &str, change: Change) -> Missed {
        Missed { this: MdId::from(n), name: name.to_owned(), change }
    }

    fn own(why: &str) -> Change {
        Change::Own(why.to_owned())
    }

    #[test]
    fn a_build_says_which_crates_it_rebuilt_and_why() {
        // A build script fix changes how ring gets built: ring and the 14 crates built on it
        let ring = 0x1111;
        let mut misses = vec![missed(ring, "ring", own("rustc call"))];
        misses.extend((0..14).map(|n| missed(0x2000 + n, "rustls", Change::Dep(ring.into()))));
        let report = Report {
            replayed: (0..105).map(|_| replayed(3_000)).collect(),
            compiled_here: 15,
            missed: misses,
            wall_ms: 31_000,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 120 crates — 105 replayed (87%), 15 compiled on the host
     rebuilt  ring (its rustc call changed), and 14 crates depended on it
        time  saved 5m10s (98%) · wall 31.00s · total 4.20s · 300.4MiB read back

"#]]
        );
    }

    #[test]
    fn a_build_says_which_crates_one_change_rebuilt() {
        // $CARGOGREEN_SET_ENVS gained FOO, which 3 crates read; the crate on one of them is
        // rebuilt too, and another crate's dependency had no stored result
        let report = Report {
            replayed: vec![replayed(3_000)],
            compiled_here: 5,
            missed: vec![
                missed(1, "openssl-sys", own("env FOO")),
                missed(2, "libz-sys", own("env FOO")),
                missed(3, "cc", own("env FOO")),
                missed(4, "openssl", Change::Dep(1.into())),
                missed(5, "zip", Change::Dep(6.into())),
            ],
            wall_ms: 9_000,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 6 crates — 1 replayed (16%), 5 compiled on the host
     rebuilt  3 crates: env FOO changed (cc, libz-sys, openssl-sys), and 1 crate depended on them
              1 crate: a dependency changed
        time  saved 2.96s (98%) · wall 9.00s · total 40ms · 2.9MiB read back

"#]]
        );
    }

    #[test]
    fn a_build_that_missed_everything_says_so() {
        let report = Report {
            compiled_here: 120,
            missed: (0..120)
                .map(|n| missed(n, &format!("crate{n:03}"), own("base image")))
                .collect(),
            wall_ms: 95_000,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 120 crates — 120 compiled on the host
     rebuilt  120 crates: base image changed (crate000, crate001, crate002, crate003, crate004, …)
        time  wall 1m35s

"#]]
        );
    }

    #[test]
    fn times_read_as_times() {
        assert_eq!(secs(0), "0ms");
        assert_eq!(secs(830), "830ms");
        assert_eq!(secs(5_234), "5.23s");
        assert_eq!(secs(59_999), "59.99s");
        assert_eq!(secs(60_000), "1m");
        assert_eq!(secs(309_000), "5m9s");
        assert_eq!(secs(780_000), "13m");
        assert_eq!(secs(3_725_000), "1h2m5s");
        assert_eq!(secs(3_600_000), "1h");
    }

    #[test]
    fn a_build_without_runner_says_what_it_compiled_on_the_host() {
        let report = Report {
            replayed: (0..105).map(|_| replayed(3_000)).collect(),
            compiled_here: 15,
            wall_ms: 31_000,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 120 crates — 105 replayed (87%), 15 compiled on the host
        time  saved 5m10s (98%) · wall 31.00s · total 4.20s · 300.4MiB read back

"#]]
        );
    }

    #[test]
    fn a_mixed_build_tells_shares_not_wall_clock_claims() {
        let report = Report {
            replayed: vec![replayed(6_000)],
            built: vec![built(true, 2_000), built(false, 2_000)],
            compiled_here: 0,
            stored: 1,
            missed: vec![],
            wall_ms: 1_200,
            ..Report::default()
        };
        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 3 crates — 1 replayed (33%), 2 built, 1 remotely, 1 new
        time  saved 5.96s (59%) · wall 1.20s · total 40ms · building 4.00s · 2.9MiB read back

"#]]
        );
    }

    #[test]
    fn colors_only_wrap_the_text() {
        let report =
            Report { replayed: vec![replayed(4_000)], wall_ms: 1_200, ..Report::default() };
        let colored = report.report(&Paint::for_stderr(true));
        let plain = report.report(&Paint::plain(80));
        assert!(colored.starts_with('\x1b'), "{colored:?}");
        assert_ne!(colored, plain);
        // Colors only wrap text: strip them and there is the plain report
        let mut stripped = String::new();
        let mut in_escape = false;
        for c in colored.chars() {
            match (in_escape, c) {
                (_, '\x1b') => in_escape = true,
                (true, 'm') => in_escape = false,
                (false, c) => stripped.push(c),
                (true, _) => {}
            }
        }
        assert_eq!(stripped, plain);
        assert_eq!(colored.lines().count(), 2, "one line of counts, one of times");
        assert!(!plain.contains('\x1b'));
    }
}
