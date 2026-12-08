//! Incremental compilation: off, unless `$CARGOGREEN_EXPERIMENT=incremental`.

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_toml::Manifest;

use crate::{
    all_our_envs::{CARGO_BUILD_INCREMENTAL, CARGO_INCREMENTAL, CARGOGREEN_EXPERIMENT},
    green::Green,
    md::{Md, MdId},
    redact::Vars,
    stage::Stage,
    sys::fs,
};

/// A `rustc` wrapped invocation
pub(crate) struct Incremental {
    stage: Stage,
    /// The host's `-Cincremental=` directory
    dir: Utf8PathBuf,
}

impl Incremental {
    pub(crate) fn new(green: &Green, mdid: MdId, dir: Option<Utf8PathBuf>) -> Result<Option<Self>> {
        let Some(dir) = dir.filter(|_| green.incremental()) else { return Ok(None) };
        fs().create_dir_all(&dir).map_err(|e| anyhow!("Failed to `mkdir -p {dir}`: {e}"))?;
        let stage = Stage::incremental(mdid);
        Ok(Some(Self { stage, dir }))
    }

    /// For rustc to find its directory, in its stage.
    pub(crate) fn workdir(&self, green: &Green) -> String {
        format!("WORKDIR {}\n", green.paths.rewrite_target_dir(&self.dir))
    }

    pub(crate) fn push_block(&self, green: &Green, md: &mut Md, rustc_stage: &Stage) {
        let Self { dir, stage } = self;
        let mut block = format!("FROM scratch AS {stage}\n");
        let dir = green.paths.rewrite_target_dir(dir);
        block.push_str(&format!("COPY --link --from={rustc_stage} {dir} /\n"));
        md.push_block(stage, &block);
    }

    pub(crate) async fn build(
        &self,
        green: &Green,
        md: &Md,
        containerfile: &Utf8Path,
    ) -> Result<()> {
        let Self { dir, stage } = self;
        let built = green.build_out(containerfile, stage, &md.contexts, dir).await.built;
        if let Err(ref e) = built {
            green.warn(&format!("Error building incremental data: {e}"));
        }
        built
    }
}

impl Green {
    /// Warns when we disable incremental compilation of local code.
    ///
    /// Not `install`, `package` nor `publish`: these build a fresh copy of the code, once.
    /// Not `doc` nor `rustdoc`: `rustdoc` isn't given `-C incremental`.
    /// Not `fetch`, `update` nor `supergreen`: these don't compile.
    pub(crate) fn warn_about_disabling_incremental(&self, manifest: &Manifest) {
        let asked = asked_by(&self.env, manifest).join(", ");
        if !asked.is_empty() {
            let mut msg = format!(
                "incremental compilation is off ({CARGO_INCREMENTAL}=0), despite {asked}:\n"
            );
            msg.push_str(&format!(
                "  it busts the cache, unless {CARGOGREEN_EXPERIMENT}=incremental"
            ));
            self.warn(&msg);
        }
    }
}

/// What asks for incremental compilation, explicitly, that `$CARGO_INCREMENTAL=0` overrides.
///
/// NOTE: only sees the environment and the root manifest's `[profile.*]`. Missed:
/// * `.cargo/config.toml`'s `build.incremental` and `[profile.*]`: reading cargo's merged
///   configuration takes `cargo config get`, which is nightly-only (`-Zunstable-options`).
/// * The `dev` and `test` profiles' default (`incremental = true`): not asked for, so no warning.
/// * Which profile the build uses: any profile asking for it counts.
#[must_use]
fn asked_by(env: &Vars, manifest: &Manifest) -> Vec<String> {
    let mut asked = vec![];

    // Cargo only reads "1" as on: https://doc.rust-lang.org/cargo/reference/environment-variables.html
    if env.get_nonempty(CARGO_INCREMENTAL!()) == Some("1") {
        asked.push(format!("{CARGO_INCREMENTAL}=1"));
    }
    if env.get_nonempty(CARGO_BUILD_INCREMENTAL!()) == Some("true") {
        asked.push(format!("{CARGO_BUILD_INCREMENTAL}=true"));
    }
    for (var, val) in env.iter() {
        if var.starts_with("CARGO_PROFILE_") && var.ends_with("_INCREMENTAL") && val == "true" {
            asked.push(format!("${var}=true"));
        }
    }

    let profiles = &manifest.profile;
    let named = [
        ("dev", &profiles.dev),
        ("release", &profiles.release),
        ("test", &profiles.test),
        ("bench", &profiles.bench),
    ];
    let named = named.into_iter().filter_map(|(name, profile)| Some((name, profile.as_ref()?)));
    let custom = profiles.custom.iter().map(|(name, profile)| (name.as_str(), profile));
    for (name, profile) in named.chain(custom) {
        if profile.incremental == Some(true) {
            asked.push(format!("[profile.{name}] incremental = true"));
        }
    }

    asked
}

#[cfg(test)]
mod tests {
    use cargo_toml::Manifest;

    use super::asked_by;
    use crate::{
        redact::Vars,
        wrap::tree::{DEBUG, Krate, MYCRATE, Src, Tree, stage},
    };

    #[test]
    fn the_incremental_dir_is_the_guests() {
        let mut t = Tree::new();
        t.experiments.push("incremental");
        let mycrate = t.compile(Krate {
            pkg: "mycrate",
            version: "0.1.0",
            mdid: MYCRATE,
            src: Src::Local,
            crate_types: &["bin"],
            args: format!("-C incremental={DEBUG}/incremental/mycrate-{MYCRATE}"),
            ..Default::default()
        });
        let dir = format!("/target/debug/incremental/mycrate-{MYCRATE}");
        assert!(mycrate.contains(&format!("\nWORKDIR {dir}\n")), "{mycrate}");
        assert!(mycrate.contains(&format!(" -Cincremental={dir} ")), "{mycrate}");
        let inc = stage(&mycrate, &format!("inc-{MYCRATE}"));
        assert!(inc.contains(&format!(" {dir} /\n")), "{inc}");
    }

    #[test]
    fn asked_explicitly() {
        let env = Vars::from([
            ("CARGO_INCREMENTAL", "1"),
            ("CARGO_BUILD_INCREMENTAL", "false"),
            ("CARGO_PROFILE_DEV_INCREMENTAL", "true"),
            ("CARGO_PROFILE_RELEASE_INCREMENTAL", "false"),
        ]);
        let manifest = Manifest::from_str(
            r#"
[package]
name = "p"
[profile.release]
incremental = true
[profile.dev]
incremental = false
[profile.fast]
inherits = "release"
incremental = true
"#,
        )
        .unwrap();
        assert_eq!(
            asked_by(&env, &manifest),
            [
                "$CARGO_INCREMENTAL=1",
                "$CARGO_PROFILE_DEV_INCREMENTAL=true",
                "[profile.release] incremental = true",
                "[profile.fast] incremental = true",
            ]
        );
    }

    #[test]
    fn not_asked() {
        let env = Vars::from([("CARGO_INCREMENTAL", "0")]);
        let manifest =
            Manifest::from_str("[package]\nname = \"p\"\n[profile.dev]\nopt-level = 1\n").unwrap();
        assert!(asked_by(&env, &manifest).is_empty());
        assert!(asked_by(&Vars::default(), &Manifest::from_str("").unwrap()).is_empty());
    }
}
