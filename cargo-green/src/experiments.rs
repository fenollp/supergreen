use crate::green::Green;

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
    "repro",
    "rerunswarn",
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
    experiment!(compactcontexts);
    experiment!(compactfolder);
    experiment!(compactimages);
    experiment!(finalpathcomments);
    experiment!(finalpathnonprimary);
    experiment!(incremental);
    experiment!(repro);
    experiment!(rerunswarn);
}
