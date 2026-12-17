//! Challenges: small builds that tell what the base's `rustc` does, rather than guessing it from
//! its version.
//!
//! Some `rustc`s build other bits depending on what cargo-green changes about their calls (the
//! order of their arguments, which files they can read). Each [`Challenge`] reproduces one such
//! case, and its answer decides whether builds work around it. Version numbers would also do,
//! but only for the toolchains we tried: nightlies, betas and fixes come and go.
//!
//! All challenges run as one `RUN` on the host's Rust base, ahead of builds and as the plugin
//! prebuilds (see [`Green::challenge_rustc`]). Their [`Answers`] then get stored by the name of
//! the stage asking them, a hash of the base (toolchain, image, components, …), of the
//! challenges and of this version of cargo-green: one run per base, until cargo-green changes.
//! Answers no run read for a while get removed (see [`crate::dirs::Dirs::upkeep`]). Wrappers get
//! them from the plugin, in [`crate::base_image::BaseImage`].
//!
//! Without answers (no runner and none stored, or challenges that failed), builds assume the worst
//! of `rustc`: see [`Answers::default`].

use std::{
    collections::BTreeSet,
    hash::{Hash, Hasher},
};

use anyhow::{Result, anyhow, bail};
use camino::Utf8Path;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use siphasher::sip::SipHasher13;

mod cfgs_in_order;
mod reads_macros_sources;

use crate::{
    VSN,
    cache::result::still_wanted,
    dirs::tmp,
    green::Green,
    stage::{Script, Stage},
    sys::fs,
};

/// A question to the base's `rustc`, which a shell script answers: run in a directory of its own,
/// it prints `true` or `false`. It fails (and so do all challenges) only when something unrelated
/// to its question goes wrong: it should answer whatever the `rustc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Challenge {
    /// Whether `rustc` writes `--cfg`s (or `--check-cfg`s) into `.rmeta` files in the order it got
    /// them, rather than in an order of its own: then they don't get sorted.
    CfgsInOrder,
    /// Whether `rustc` reads the sources of the crates whose macros it expands, building other bits
    /// without them: then builds see these sources.
    ReadsMacrosSources,
}

impl Challenge {
    /// Every challenge, each once
    const ALL: &[Self] = &[Self::CfgsInOrder, Self::ReadsMacrosSources];

    /// As it gets serialized
    #[must_use]
    fn name(self) -> &'static str {
        match self {
            Self::CfgsInOrder => "cfgs-in-order",
            Self::ReadsMacrosSources => "reads-macros-sources",
        }
    }

    #[must_use]
    fn script(self) -> &'static str {
        match self {
            Self::CfgsInOrder => cfgs_in_order::SCRIPT,
            Self::ReadsMacrosSources => reads_macros_sources::SCRIPT,
        }
    }
}

/// What a base's `rustc` does, as [`Challenge::ALL`] found out: the challenges it answered `true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Answers {
    yes: BTreeSet<Challenge>,
}

impl Default for Answers {
    /// The worst: what `rustc` does when it does all it may.
    fn default() -> Self {
        Self { yes: Challenge::ALL.iter().copied().collect() }
    }
}

impl Answers {
    /// Answers of a `rustc` that answered `true` to these challenges only
    #[cfg(test)]
    #[must_use]
    pub(crate) fn only(yes: &[Challenge]) -> Self {
        Self { yes: yes.iter().copied().collect() }
    }

    /// Whether `rustc` answered `true` to that challenge
    #[must_use]
    pub(crate) fn yes(&self, challenge: Challenge) -> bool {
        self.yes.contains(&challenge)
    }

    /// Reads the answers of a run: `answer(name)` gives what challenge `name` printed.
    fn read(answer: impl Fn(&str) -> Result<String>) -> Result<Self> {
        let mut yes = BTreeSet::new();
        for &challenge in Challenge::ALL {
            let name = challenge.name();
            match answer(name)?.trim() {
                "true" => {
                    let _ = yes.insert(challenge);
                }
                "false" => {}
                said => bail!("Challenge {name} answered neither true nor false: {said:?}"),
            }
        }
        Ok(Self { yes })
    }

    /// One line per challenge
    #[must_use]
    pub(crate) fn told(&self) -> String {
        let told: Vec<_> = Challenge::ALL
            .iter()
            .map(|&challenge| format!("{}: {}", challenge.name(), self.yes(challenge)))
            .collect();
        if told.is_empty() { "(no challenges)".to_owned() } else { told.join("\n") }
    }
}

/// The stage asking all challenges of the rustc of `base`, and the one exporting their answers:
/// one file per challenge, named after it.
fn challenges(base: &Stage) -> (Script, Stage) {
    let mut run = String::from("set -eu\nmkdir /answers\ncd \"$(mktemp -d)\"\n");
    for &challenge in Challenge::ALL {
        let (name, script) = (challenge.name(), challenge.script());
        run.push_str(&format!("mkdir {name}\n(\ncd {name}\n{script}\n) >/answers/{name}\n"));
    }

    let mut hasher = SipHasher13::new();
    base.hash(&mut hasher);
    run.hash(&mut hasher);
    VSN.hash(&mut hasher); // Others may make something else of the same answers
    let hash = hasher.finish();
    let (asking, answers) = (Stage::challenges(hash), Stage::answers(hash));

    let script = format!(
        "FROM {base} AS {asking}\nRUN --network=none <<'EOR'\n{run}EOR\n\n\
         FROM scratch AS {answers}\nCOPY --link --from={asking} /answers/ /"
    );
    (Script { stage: asking, script }, answers)
}

impl Green {
    /// What the rustc of the host's base does, for wrappers to know: from a previous run of the
    /// same challenges on the same base, or else by running them. `None` should challenges fail,
    /// or without a runner and none stored (then nothing builds in containers, but recipes must
    /// still be written as with one, for its stored results to be reused).
    pub(crate) async fn challenge_rustc(&self) -> Option<Answers> {
        let (asking, answers) = challenges(self.rust_base().stage());
        let stored = self.paths.dirs.as_ref().map(|dirs| dirs.answered(&answers));
        if let Some(stored) = &stored
            && let Some(answers) = read_stored(stored)
        {
            return Some(answers);
        }
        if self.runner.is_none() {
            return None;
        }
        self.ask(&asking, &answers, stored.as_deref())
            .await
            .inspect_err(|e| self.warn(&format!("Builds assume the worst of rustc: {e}")))
            .ok()
    }

    /// Runs the challenges, whatever answers were stored, then stores them.
    pub(crate) async fn ask_rustc(&self) -> Result<Answers> {
        let (asking, answers) = challenges(self.rust_base().stage());
        let stored = self.paths.dirs.as_ref().map(|dirs| dirs.answered(&answers));
        self.ask(&asking, &answers, stored.as_deref()).await
    }

    async fn ask(
        &self,
        asking: &Script,
        answers: &Stage,
        stored: Option<&Utf8Path>,
    ) -> Result<Answers> {
        let mut containerfile = self.new_containerfile();
        for Script { script, .. } in self.rust_base().stages.iter().chain([asking]) {
            containerfile.pushln(script);
        }
        let path = self.sentinel_path(answers, "Dockerfile");
        containerfile.write_to(&path)?;

        let out_dir = tmp().join(answers.as_str());
        fs().create_dir_all(&out_dir).map_err(|e| anyhow!("Failed `mkdir -p {out_dir}`: {e}"))?;
        // Answers aren't a crate's: they don't go with results
        let built = self.build_out(&path, answers, &[].into(), &out_dir, None).await;
        built.built.map_err(|e| anyhow!("{path}\n\nUnable to challenge rustc: {e}"))?;

        let read = Answers::read(|name| read_answer(&out_dir, name));
        if let Err(e) = fs().remove_dir_all(&out_dir) {
            warn!("Failed removing {out_dir}: {e}");
        }
        let read = read?;
        info!("rustc answered {read:?}");

        if let Some(stored) = stored {
            let txt = toml::to_string(&read).expect("PROOF: a set of names");
            if let Err(e) = fs().write_atomic(stored, &txt) {
                warn!("Failed storing answers to {stored}: {e}");
            }
        }
        Ok(read)
    }

    /// What wrappers know of `rustc`: its answers, or the worst.
    #[must_use]
    pub(crate) fn answers(&self) -> Answers {
        self.base.answers.clone().unwrap_or_default()
    }
}

/// Answers a previous run stored, which then are still wanted
fn read_stored(stored: &Utf8Path) -> Option<Answers> {
    let txt = fs()
        .read_to_string(stored)
        .inspect_err(|e| info!("asking challenges, as {stored} can't be read: {e}"))
        .ok()?;
    let answers = toml::from_str(&txt)
        .inspect_err(|e| warn!("asking challenges again, as {stored} doesn't answer them: {e}"))
        .ok()?;
    still_wanted(stored);
    Some(answers)
}

fn read_answer(out_dir: &Utf8Path, name: &str) -> Result<String> {
    let path = out_dir.join(name);
    fs().read_to_string(&path).map_err(|e| anyhow!("Failed reading {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use anyhow::{Result, anyhow};

    use super::{Answers, Challenge, challenges};
    use crate::{
        base_image::BaseImage,
        dirs::Dirs,
        green::Green,
        runner::Runner,
        rustup::Pinned,
        stage::Stage,
        sys::{
            Sys,
            fake::{FakeBuilds, FakeFs},
        },
    };

    fn said(answers: &[(&str, &str)]) -> Result<Answers> {
        let answers: BTreeMap<_, _> = answers.iter().copied().collect();
        Answers::read(|name| {
            answers.get(name).map(|&a| format!("{a}\n")).ok_or_else(|| anyhow!("no {name}"))
        })
    }

    #[test]
    fn each_challenge_is_listed_once_under_its_name() {
        let all: BTreeSet<_> = Challenge::ALL.iter().collect();
        assert_eq!(all.len(), Challenge::ALL.len());
        for &challenge in Challenge::ALL {
            let serialized = toml::Value::try_from(challenge).unwrap();
            assert_eq!(serialized.as_str(), Some(challenge.name()));
        }
    }

    #[test]
    fn the_worst_is_assumed_by_default() {
        let worst = Answers::default();
        assert!(Challenge::ALL.iter().all(|&challenge| worst.yes(challenge)));
        let all: Vec<_> = Challenge::ALL.iter().map(|c| (c.name(), "true")).collect();
        assert_eq!(said(&all).unwrap(), worst);
        // Stored as they are read
        assert_eq!(toml::from_str::<Answers>(&toml::to_string(&worst).unwrap()).unwrap(), worst);
    }

    #[test]
    fn answers_are_true_or_false() {
        let all = |said| Challenge::ALL.iter().map(move |c| (c.name(), said)).collect::<Vec<_>>();
        assert_eq!(said(&all("false")).unwrap(), Answers::only(&[]));
        assert_eq!(said(&all("true")).unwrap(), Answers::default());
        let e = said(&all("yes")).unwrap_err().to_string();
        assert!(e.ends_with(r#" answered neither true nor false: "yes""#), "{e}");
        assert!(said(&[]).is_err());
    }

    #[test]
    fn challenges_run_on_the_base_and_only_answers_get_out() {
        let (asking, answers) = challenges(&Stage::new("rust-0123456789abcdef"));
        assert!(
            asking.script.starts_with(&format!("FROM rust-0123456789abcdef AS {}\n", asking.stage))
        );
        assert!(asking.script.contains("RUN --network=none <<'EOR'\n"));
        assert!(asking.script.ends_with(&format!(
            "FROM scratch AS {answers}\nCOPY --link --from={} /answers/ /",
            asking.stage
        )));
        for challenge in Challenge::ALL {
            assert!(asking.script.contains(&format!(") >/answers/{}\n", challenge.name())));
        }
        // Another base, other answers
        let (_, other) = challenges(&Stage::new("rust-fedcba9876543210"));
        assert_ne!(answers, other);
    }

    fn green() -> Green {
        let toolchain = Some(Pinned::parse("1.99.0-x86_64-unknown-linux-gnu").unwrap());
        let base =
            BaseImage { toolchain, dist: Some(crate::rustup::faked()), ..Default::default() };
        let mut green = Green { runner: Runner::Docker, base, ..Default::default() };
        green.base.rust = Some(green.make_rust_base(None).unwrap());
        green.paths.dirs = Some(Dirs::faked());
        green
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stored_answers_get_used_rather_than_asked_again() {
        let green = green();
        let (_, answers) = challenges(green.rust_base().stage());
        let stored = green.paths.dirs.as_ref().unwrap().answered(&answers);
        let fs = FakeFs::new();
        fs.file(stored.as_str(), "yes = []\n");
        let builds = FakeBuilds::new();
        let _guard = Sys::install(Sys { fs, builds: builds.clone(), ..Sys::fake() });

        assert_eq!(green.challenge_rustc().await, Some(Answers { yes: BTreeSet::new() }));
        assert!(builds.built().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn answers_to_unknown_challenges_get_asked_again() {
        let green = green();
        let (_, answers) = challenges(green.rust_base().stage());
        let stored = green.paths.dirs.as_ref().unwrap().answered(&answers);
        let fs = FakeFs::new();
        fs.file(stored.as_str(), "yes = [\"what-was-that\"]\n");
        let builds = FakeBuilds::new();
        builds.fail_next("nope");
        let _guard = Sys::install(Sys { fs, builds: builds.clone(), ..Sys::fake() });

        assert_eq!(green.challenge_rustc().await, None);
        assert_eq!(builds.built().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failing_challenges_leave_no_answers() {
        let green = green();
        let fs = FakeFs::new();
        let builds = FakeBuilds::new();
        builds.fail_next("nope");
        let _guard = Sys::install(Sys { fs: fs.clone(), builds: builds.clone(), ..Sys::fake() });

        assert_eq!(green.challenge_rustc().await, None);
        assert_eq!(builds.built().len(), 1);
        assert!(!fs.written().iter().any(|p| p.extension() == Some("toml")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_runner_no_answers() {
        let mut green = green();
        green.runner = Runner::None;
        let builds = FakeBuilds::new();
        let _guard = Sys::install(Sys { builds: builds.clone(), ..Sys::fake() });

        assert_eq!(green.challenge_rustc().await, None);
        assert!(builds.built().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_runner_still_uses_stored_answers() {
        let mut green = green();
        green.runner = Runner::None;
        let (_, answers) = challenges(green.rust_base().stage());
        let stored = green.paths.dirs.as_ref().unwrap().answered(&answers);
        let fs = FakeFs::new();
        fs.file(stored.as_str(), "yes = [\"cfgs-in-order\"]\n");
        let builds = FakeBuilds::new();
        let _guard = Sys::install(Sys { fs, builds: builds.clone(), ..Sys::fake() });

        let answers = green.challenge_rustc().await.unwrap();
        assert!(answers.yes(Challenge::CfgsInOrder));
        assert!(builds.built().is_empty());
    }
}
