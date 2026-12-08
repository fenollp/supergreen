use std::fmt::Write;

use indexmap::IndexSet;

use super::{BuildStats, ReplayStats, human_size};
use crate::{PKG, coloring::Paint, r#final::Finals};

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
    /// Why stored results did not get reused: each a recipe change (see `Md::recipe_change`)
    pub(crate) missed: Vec<String>,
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

        // Most common causes first, then by name: the same report for the same misses
        let mut whys: Vec<(usize, &str)> = vec![];
        for why in &self.missed {
            match whys.iter_mut().find(|(_, w)| *w == why) {
                Some((n, _)) => *n += 1,
                None => whys.push((1, why)),
            }
        }
        whys.sort_unstable_by(|(n, a), (m, b)| m.cmp(n).then(a.cmp(b)));
        if !whys.is_empty() {
            let whys: Vec<_> = whys.iter().map(|(n, why)| format!("{n} {why}")).collect();
            let missed = self.missed.len();
            let _ = writeln!(
                lines,
                "{}  {}",
                label("missed"),
                yellow.apply_to(format!(
                    "{missed} result{} of another recipe: {}",
                    if missed == 1 { "" } else { "s" },
                    whys.join(", ")
                ))
            );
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

    use super::{BuildStats, ReplayStats, Report, secs};
    use crate::coloring::Paint;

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

    #[test]
    fn a_build_says_why_results_missed() {
        let report = Report {
            built: vec![built(false, 8_000)],
            missed: ["env FOO", "a dependency's recipe", "base image", "a dependency's recipe"]
                .map(str::to_owned)
                .into(),
            wall_ms: 9_000,
            ..Report::default()
        };

        assert_data_eq!(
            report.report(&Paint::plain(80)),
            str![[r#"
cargo-green: 1 crate — 1 built
      missed  4 results of another recipe: 2 a dependency's recipe, 1 base image, 1 env FOO
        time  wall 9.00s · building 8.00s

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
