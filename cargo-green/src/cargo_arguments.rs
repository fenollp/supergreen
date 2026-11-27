use std::{ffi::OsStr, ops::Deref};

use clap::{ArgAction, Parser, Subcommand, ValueEnum};

/// Parse `cargo [OPTIONS] [SUBCOMMAND]` arguments.
///
/// Does extra work so CargoArgs.verbose (and .color) also represent the subcommand's.
pub(crate) fn parse<'a>(args: impl IntoIterator<Item = &'a OsStr>) -> Option<CargoArgs> {
    let parsed @ CargoArgs { mut verbose, mut color, .. } = CargoArgs::try_parse_from(args).ok()?;
    verbose += parsed
        .command
        .clone()
        .as_deref()
        .into_iter()
        .flatten()
        .take_while(|arg| *arg != "--")
        .map(|arg| match arg.as_str() {
            v if v.trim_end_matches('v') == "-" => v.chars().filter(|c| *c == 'v').count() as u8,
            "--verbose" => 1,
            _ => 0,
        })
        .sum::<u8>();

    // `cargo build --color always`: the flag follows the subcommand, which swallowed it
    let mut after = parsed.command.iter().flat_map(|c| c.iter()).take_while(|arg| *arg != "--");
    while let Some(arg) = after.next() {
        let when = match arg.strip_prefix("--color=") {
            Some(when) => Some(when),
            None if arg == "--color" => after.next().map(String::as_str),
            None => None,
        };
        if let Some(mode) = when.and_then(|when| ColorMode::from_str(when, true).ok()) {
            color = Some(mode);
        }
    }

    Some(CargoArgs { verbose, color, ..parsed })
}

#[derive(Clone, Debug, Parser)]
#[command(no_binary_name = true, disable_help_flag = true, disable_version_flag = true)]
pub(crate) struct CargoArgs {
    #[arg(short = 'V', long)]
    version: bool,

    #[arg(long)]
    list: bool,

    #[arg(long, value_name = "CODE")]
    explain: Option<String>,

    #[arg(short, long, action = ArgAction::Count)]
    pub(crate) verbose: u8,

    #[arg(short, long)]
    quiet: bool,

    #[arg(long, value_name = "WHEN", value_enum)]
    color: Option<ColorMode>,

    #[arg(short = 'C', value_name = "DIRECTORY")]
    chdir: Option<String>,

    #[arg(long)]
    locked: bool,

    #[arg(long)]
    offline: bool,

    #[arg(long)]
    frozen: bool,

    #[arg(long, value_name = "KEY=VALUE|PATH")]
    config: Vec<String>,

    #[arg(short = 'Z', value_name = "FLAG")]
    unstable_flags: Vec<String>,

    #[arg(short = 'h', long)]
    help: bool,

    #[command(subcommand)]
    command: Option<CargoSubcommand>,
}

impl CargoArgs {
    /// `--color <WHEN>`, wherever it was passed: if it was.
    pub(crate) fn color(&self) -> Option<ColorMode> {
        self.color
    }

    /// `cargo -Z bla --color=always build ..` => `build`
    pub(crate) fn subcommand(&self) -> Option<String> {
        self.command.as_deref()?.iter().next().cloned()
    }

    /// The targets to build for, from the first of these that gives any, as cargo picks them:
    /// * each `--target` of the subcommand: cargo takes more than one since 1.64
    /// * `--config build.target=…`, before or after the subcommand: the last one
    /// * `$CARGO_BUILD_TARGET`, given as `build_target`
    ///
    /// TODO: read the other ways cargo is told of targets:
    /// * `build.target` in config files: `.cargo/config.toml` of the current dir and of its
    ///   parents, `$CARGO_HOME/config.toml`, and those given as `--config <PATH>`
    /// * aliases that pass `--target`: `[alias]` in those files and `$CARGO_ALIAS_<NAME>`
    /// * `package.forced-target` of `Cargo.toml` (unstable: `-Zper-package-target`)
    ///
    /// These take resolving cargo's configuration as cargo does (which file wins, which merge),
    /// and there is no stable `cargo config get` to ask cargo instead.
    pub(crate) fn targets(&self, build_target: Option<&str>) -> Vec<String> {
        let mut args = self.command.iter().flat_map(|c| c.iter()).take_while(|arg| *arg != "--");
        let (mut targets, mut configs) = (vec![], self.config.clone());
        while let Some(arg) = args.next() {
            if let Some(target) = arg.strip_prefix("--target=") {
                targets.push(target.to_owned());
            } else if arg == "--target" {
                targets.extend(args.next().cloned());
            } else if let Some(config) = arg.strip_prefix("--config=") {
                configs.push(config.to_owned());
            } else if arg == "--config" {
                configs.extend(args.next().cloned());
            }
        }
        if !targets.is_empty() {
            return targets;
        }
        if let Some(targets) = configs.iter().rev().find_map(|config| config_build_target(config)) {
            return targets;
        }
        build_target.map(ToOwned::to_owned).into_iter().collect()
    }
}

/// The targets of a `--config build.target=…` (a string or an array of strings), not of a path
fn config_build_target(config: &str) -> Option<Vec<String>> {
    let config: toml::Table = config.parse().ok()?;
    match config.get("build")?.get("target")? {
        toml::Value::String(target) => Some(vec![target.clone()]),
        toml::Value::Array(targets) => {
            targets.iter().map(|target| target.as_str().map(ToOwned::to_owned)).collect()
        }
        _ => None,
    }
}

#[derive(Clone, Debug, Subcommand)]
enum CargoSubcommand {
    #[command(external_subcommand)]
    External(Vec<String>),
}

impl Deref for CargoSubcommand {
    type Target = Vec<String>;

    fn deref(&self) -> &Self::Target {
        let CargoSubcommand::External(extra) = self;
        extra
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum ColorMode {
    Auto,
    Always,
    Never,
}

impl ColorMode {
    /// As cargo takes it: `always`
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

#[test]
fn find_cargo_subcommand() {
    fn sub(args: &[&str]) -> Option<String> {
        parse(args.iter().map(|&x| OsStr::new(x)))?.subcommand()
    }

    assert_eq!("install", sub(&["install", "smth"]).unwrap());
    assert_eq!("build", sub(&["-Zbla", "build"]).unwrap());
    assert_eq!("build", sub(&["-Z", "bla", "build"]).unwrap());
    assert_eq!("build", sub(&["--color", "always", "build"]).unwrap());
    assert_eq!("build", sub(&["--color=always", "build"]).unwrap());
    assert_eq!("check", sub(&["-vv", "--frozen", "check"]).unwrap());
    assert_eq!("t", sub(&["-C", "some/dir", "-q", "t"]).unwrap());
    assert_eq!("r", sub(&["--config", "build.jobs=2", "-Z", "a", "-Zb", "r"]).unwrap());
    assert_eq!("fetch", sub(&["fetch"]).unwrap());
    assert_eq!("test", sub(&["test", "--all-targets", "--frozen"]).unwrap());

    assert_eq!(None, sub(&[]));
    assert_eq!(None, sub(&["--version"]));
    assert_eq!(None, sub(&["-V"]));
    assert_eq!(None, sub(&["--list"]));
    assert_eq!(None, sub(&["--explain", "E0308"]));
    assert_eq!(None, sub(&["-h"]));
    assert_eq!(None, sub(&["--definitely-not-a-cargo-flag", "build"]));

    assert_eq!("run", sub(&["run", "--color", "always"]).unwrap());
    assert_eq!("b", sub(&["b", "-Zunstable-options", "--", "-q"]).unwrap());
}

#[test]
fn find_cargo_targets() {
    fn targets(args: &[&str], build_target: Option<&str>) -> Vec<String> {
        let args = parse(args.iter().map(|&x| OsStr::new(x)));
        args.map(|a| a.targets(build_target)).unwrap_or_default()
    }
    const NONE: [&str; 0] = [];

    assert_eq!(targets(&["fetch"], None), NONE);
    assert_eq!(targets(&["fetch", "--target", "a-b-c"], None), ["a-b-c"]);
    assert_eq!(
        targets(&["-vv", "fetch", "--target=a-b-c", "--target", "d-e-f"], None),
        ["a-b-c", "d-e-f"]
    );
    assert_eq!(targets(&["fetch", "--target-dir", "x", "--target-dir=y"], None), NONE);
    assert_eq!(targets(&["run", "--", "--target", "a-b-c"], None), NONE);
    assert_eq!(targets(&["fetch", "--target"], None), NONE);

    // Then the last --config that sets some, wherever it is
    assert_eq!(targets(&["--config", "build.target='a-b-c'", "fetch"], None), ["a-b-c"]);
    assert_eq!(
        targets(&["fetch", "--config=build.target=['a-b-c', 'd-e-f']"], None),
        ["a-b-c", "d-e-f"]
    );
    assert_eq!(
        targets(
            &["--config=build.target='a-b-c'", "fetch", "--config", "build.target='d-e-f'"],
            None
        ),
        ["d-e-f"]
    );
    assert_eq!(
        targets(&["fetch", "--config", "build.target='a-b-c'", "--config", "build.jobs=1"], None),
        ["a-b-c"]
    );
    assert_eq!(targets(&["fetch", "--config", ".cargo/some.toml"], None), NONE);
    assert_eq!(targets(&["fetch", "--config", "build.target=1"], None), NONE);

    // Then $CARGO_BUILD_TARGET
    assert_eq!(targets(&["fetch"], Some("a-b-c")), ["a-b-c"]);
    assert_eq!(targets(&["fetch", "--config", "build.target='d-e-f'"], Some("a-b-c")), ["d-e-f"]);
    assert_eq!(targets(&["fetch", "--target", "d-e-f"], Some("a-b-c")), ["d-e-f"]);
}

#[test]
fn find_cargo_color() {
    fn color(args: &[&str]) -> Option<ColorMode> {
        parse(args.iter().map(|&x| OsStr::new(x)))?.color()
    }

    assert_eq!(None, color(&["build"]));
    assert_eq!(Some(ColorMode::Always), color(&["--color", "always", "build"]));
    assert_eq!(Some(ColorMode::Never), color(&["--color=never", "build"]));
    assert_eq!(Some(ColorMode::Auto), color(&["--color=auto", "build"]));
    // After the subcommand too
    assert_eq!(Some(ColorMode::Always), color(&["build", "--color", "always"]));
    assert_eq!(Some(ColorMode::Never), color(&["build", "--color=never", "--release"]));
    // The last one wins
    assert_eq!(Some(ColorMode::Never), color(&["--color=always", "build", "--color=never"]));
    // Flags after `--` are the program's, not cargo's
    assert_eq!(None, color(&["run", "--", "--color=always"]));
    assert_eq!(None, color(&["run", "--", "--color", "always"]));
    assert_eq!(Some(ColorMode::Never), color(&["--color=never", "run", "--", "--color=always"]));
    // Nonsense is cargo's to complain about
    assert_eq!(None, color(&["build", "--color=sometimes"]));
    assert_eq!(None, color(&["build", "--color"]));

    assert_eq!("always", ColorMode::Always.as_str());
}

#[test]
fn find_cargo_verbosity() {
    fn verbosity(args: &[&str]) -> u8 {
        parse(args.iter().map(|&x| OsStr::new(x))).map(|a| a.verbose).unwrap_or_default()
    }

    assert_eq!(1, verbosity(&["-v", "build"]));
    assert_eq!(1, verbosity(&["--verbose", "build"]));
    assert_eq!(2, verbosity(&["-vv", "--frozen", "check"]));
    assert_eq!(1, verbosity(&["build", "--verbose"]));
    assert_eq!(5, verbosity(&["-vvv", "install", "--verbose", "-v"]));

    assert_eq!(0, verbosity(&["build"]));
    assert_eq!(0, verbosity(&["-q", "build"]));
    assert_eq!(0, verbosity(&[]));
    assert_eq!(0, verbosity(&["--definitely-not-a-cargo-flag", "-v", "build"]));
    assert_eq!(0, verbosity(&["b", "--", "-v"]));
    assert_eq!(0, verbosity(&["-Zavoid-dev-deps", "build"]));
}
