use crate::green::Green;

pub(crate) const EXPERIMENTS: &[&str] = &[
    //
    "bitrepro",
    "buildscriptsources",
    "cachebuildkit",
    "finalpathcomments",
    "finalpathnonprimary",
    "incremental",
    "norwsources",
    "repro",
    "rerunsfail",
];

/// Experiments that change neither what builds make nor whether they run: with any other on,
/// results are neither reused nor stored, as they're named the same either way.
const KEEP_RESULTS: &[&str] =
    &["cachebuildkit", "finalpathcomments", "finalpathnonprimary", "rerunsfail"];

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
    experiment!(finalpathcomments);
    experiment!(finalpathnonprimary);
    experiment!(incremental);
    experiment!(norwsources);
    experiment!(repro);
    experiment!(rerunsfail);

    /// Whether results get reused and stored: not with experiments that may change what builds
    /// make, or that check that they make the same
    #[must_use]
    pub(crate) fn keeps_results(&self) -> bool {
        self.experiment.iter().all(|ex| KEEP_RESULTS.contains(&ex.as_str()))
    }
}

#[cfg(test)]
mod keeps_results {
    use test_case::test_case;

    use super::{EXPERIMENTS, KEEP_RESULTS};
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

    /// Each experiment must be put in a bucket: a new one fails this until it is.
    #[test]
    fn every_experiment_decides() {
        for ex in EXPERIMENTS {
            let keeps = match *ex {
                // Where BuildKit's cache goes
                "cachebuildkit" => true,
                // What gets written next to builds, and how
                "finalpathcomments" | "finalpathnonprimary" => true,
                // How reruns get reported
                "rerunsfail" => true,
                // Rebuild to check builds make the same bits: reusing results would skip that
                "bitrepro" | "repro" => false,
                // Builds see more, which they may make use of
                "buildscriptsources" => false,
                // Builds get wrapped that otherwise don't
                "incremental" => false,
                // Build scripts writing into their sources fail
                "norwsources" => false,
                _ => panic!("Put experiment {ex:?} in a bucket: does it keep results or not?"),
            };
            assert_eq!(KEEP_RESULTS.contains(ex), keeps, "{ex}");
        }
        assert!(KEEP_RESULTS.iter().all(|ex| EXPERIMENTS.contains(ex)));
    }
}
