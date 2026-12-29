use anyhow::{Result, bail};

use crate::{all_our_envs::CARGOGREEN_EXPERIMENT, green::Green};

pub(crate) const EXPERIMENTS: &[&str] = &[
    //
    "bitrepro",
    "buildscriptsources",
    "cachebuildkit",
    "compactcontexts",
    "compactfolder",
    "compactimages",
    "finalpathcomments",
    "finalpathnonprimary",
    "incremental",
    "nixcrates",
    "norewrite",
    "norwsources",
    "packagelistfallback",
    "repro",
    "rerunsfail",
    "unpackedresults",
];

/// Experiments that change neither what builds make nor whether they run: with any other on,
/// results are neither reused nor stored, as they're named the same either way.
const KEEP_RESULTS: &[&str] = &[
    // Changes what build scripts see, but their stages say so: results are named after these
    "buildscriptsources",
    "cachebuildkit",
    "compactcontexts",
    "compactfolder",
    "compactimages",
    "finalpathcomments",
    "finalpathnonprimary",
    // Changes what builds make, but its results are named apart (`.nix`)
    "nixcrates",
    // Builds see more files, which results are named after
    "packagelistfallback",
    "rerunsfail",
    "unpackedresults",
];

macro_rules! experiment {
    ($name:tt) => {
        pub(crate) fn $name(&self) -> bool {
            self.experiment.iter().any(|ex| ex == stringify!($name))
        }
    };
}

impl Green {
    experiment!(bitrepro);
    experiment!(buildscriptsources);
    experiment!(cachebuildkit);
    experiment!(compactfolder);
    experiment!(compactimages);
    experiment!(finalpathcomments);
    experiment!(finalpathnonprimary);
    experiment!(incremental);
    experiment!(nixcrates);
    experiment!(norewrite);
    experiment!(norwsources);
    experiment!(packagelistfallback);
    experiment!(repro);
    experiment!(rerunsfail);
    experiment!(unpackedresults);

    /// Whether results get reused and stored: not with experiments that may change what builds
    /// make, or that check that they make the same
    #[must_use]
    pub(crate) fn keeps_results(&self) -> bool {
        self.experiment.iter().all(|ex| KEEP_RESULTS.contains(&ex.as_str()))
    }

    /// Whether builds too big for the runner get their dependencies' results handed over
    #[must_use]
    pub(crate) fn compacts(&self) -> bool {
        self.experiment.iter().any(|ex| COMPACTING.contains(&ex.as_str()))
    }

    /// Fails on experiments that make no sense together.
    pub(crate) fn experiments_go_together(&self) -> Result<()> {
        let on = |set: &[&str], is: bool| -> Vec<_> {
            self.experiment.iter().filter(|ex| set.contains(&ex.as_str()) == is).collect()
        };
        let (compacting, not_storing) = (on(COMPACTING, true), on(KEEP_RESULTS, false));
        if compacting.len() > 1 && compacting.iter().any(|ex| *ex == "compactcontexts") {
            bail!(
                "{CARGOGREEN_EXPERIMENT} has {compacting:?} on: compactcontexts hands each result \
                 over as is, other ways group them: drop either"
            )
        }
        if !compacting.is_empty() && !not_storing.is_empty() {
            bail!(
                "{CARGOGREEN_EXPERIMENT} has {compacting:?} hand stored results over, \
                 yet with {not_storing:?} on results don't get stored: drop either"
            )
        }
        Ok(())
    }
}

/// Experiments on how stored results get handed over, for when a Containerfile is too big
const COMPACTING: &[&str] = &["compactcontexts", "compactfolder", "compactimages"];

#[cfg(test)]
mod keeps_results {
    use test_case::test_case;

    use super::{COMPACTING, EXPERIMENTS, KEEP_RESULTS};
    use crate::green::Green;

    #[test_case(&[], true)]
    #[test_case(&["finalpathnonprimary", "rerunsfail"], true)]
    #[test_case(&["cachebuildkit", "finalpathcomments"], true)]
    #[test_case(&["incremental"], false)]
    #[test_case(&["rerunsfail", "repro"], false)]
    fn with(experiments: &[&str], keeps: bool) {
        let experiment = experiments.iter().map(|&ex| ex.to_owned()).collect();
        let green = Green { experiment, ..Default::default() };
        assert_eq!(green.keeps_results(), keeps);
    }

    #[test_case(&[], true)]
    #[test_case(&["compactcontexts"], true)]
    #[test_case(&["compactcontexts", "finalpathcomments"], true)]
    #[test_case(&["incremental"], true)]
    #[test_case(&["compactcontexts", "incremental"], false)]
    #[test_case(&["repro", "compactcontexts"], false)]
    #[test_case(&["compactimages"], true)]
    #[test_case(&["compactcontexts", "compactimages"], false)]
    #[test_case(&["compactimages", "bitrepro"], false)]
    #[test_case(&["compactfolder", "compactimages"], true)]
    #[test_case(&["compactfolder", "compactcontexts"], false)]
    #[test_case(&["compactfolder", "norwsources"], false)]
    fn go_together(experiments: &[&str], fine: bool) {
        let experiment = experiments.iter().map(|&ex| ex.to_owned()).collect();
        let green = Green { experiment, ..Default::default() };
        let res = green.experiments_go_together();
        assert_eq!(res.is_ok(), fine, "{res:?}");
    }

    #[test]
    fn compacting_keeps_results() {
        assert!(COMPACTING.iter().all(|ex| KEEP_RESULTS.contains(ex)));
    }

    /// Each experiment must be put in a bucket: a new one fails this until it is.
    #[test]
    fn every_experiment_decides() {
        for ex in EXPERIMENTS {
            let keeps = match *ex {
                // Where BuildKit's cache goes
                "cachebuildkit" => true,
                // What gets written next to builds, and how
                "finalpathcomments" | "finalpathnonprimary" => true,
                // How builds get their dependencies' results: they use stored ones
                "compactcontexts" | "compactfolder" | "compactimages" => true,
                // How reruns get reported
                "rerunsfail" => true,
                // How dependencies are handed to builds: as their results, which hold the same bits
                "unpackedresults" => true,
                // Nix builds what links its own way, but then names results apart (`.nix`)
                "nixcrates" => true,
                // Rebuild to check builds make the same bits: reusing results would skip that
                "bitrepro" | "repro" => false,
                // Build scripts see more, through mounts their recipes have
                "buildscriptsources" => true,
                // Builds get wrapped that otherwise don't
                "incremental" => false,
                // Builds see the host's paths, so results hold them
                "norewrite" => false,
                // Build scripts writing into their sources fail
                "norwsources" => false,
                // Builds failing seeing fewer files get built again seeing more, named after these
                "packagelistfallback" => true,
                _ => panic!("Put experiment {ex:?} in a bucket: does it keep results or not?"),
            };
            assert_eq!(KEEP_RESULTS.contains(ex), keeps, "{ex}");
        }
        assert!(KEEP_RESULTS.iter().all(|ex| EXPERIMENTS.contains(ex)));
    }
}
