// Our own MetaData utils

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io::ErrorKind,
    ops::Deref,
    rc::Rc,
    str::FromStr,
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use indexmap::{IndexMap, IndexSet};
use log::{debug, info, log_enabled, trace, warn};
use serde::{Deserialize, Serialize};
use szyk::Node;

use crate::{
    PKG,
    all_our_envs::{CARGO_TARGET_DIR, OUT_DIR},
    base_image::RustBase,
    containerfile::Containerfile,
    dirs::Paths,
    dotd::is_dotd,
    ext::sha256_hex,
    green::Green,
    stage::{AsBlock, AsStage, NamedStage, Script, Stage},
    sys::fs,
};

mod build_context;
mod compact;
mod given;
mod md_id;
mod mds;
mod named_mount;
mod recipe_change;

pub(crate) use build_context::{BuildContext, ContextDir};
pub(crate) use compact::Compacted;
pub(crate) use md_id::MdId;
pub(crate) use mds::Mds;
pub(crate) use named_mount::NamedMount;
pub(crate) use recipe_change::Change;

pub(crate) const DIESES: &str = "##";

/// Version of the `md.toml` format: bump it only when a field changes meaning or layout.
///
/// Changing how we build calls for no bump: a stored result only gets reused if made by the very
/// recipe it'd be built with now (see [`Md::recipe_change`]). One made by another `cargo-green`
/// simply gets built again, then replaced: no need to throw away all others with it.
///
/// What still relies on it:
/// * Mds of the target dir: cargo calls nobody for fresh crates, so these get read as they are
/// * the fields [`Md::recipe_change`] leaves out, which only building writes (eg. `writes`)
pub(crate) const STAMP: u8 = 5;

/// Sequence stages carefully avoiding duplication
fn append_blocks<'a, B: AsRef<str>>(
    blocks: &mut String,
    visited: &mut BTreeSet<&'a str>,
    stages: impl IntoIterator<Item = (&'a str, B)>,
) {
    for (name, block) in stages {
        if visited.insert(name) {
            blocks.push_str(block.as_ref());
            blocks.push('\n');
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Md {
    #[serde(default)]
    stamp: u8,

    this: MdId,

    /// A BTreeSet, not an IndexSet: these only become mounts, which BuildKit sorts by target anyway.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    externs: BTreeSet<NamedMount>,

    /// All transitive dependencies, in the order [`Self::sort_deps`] toposorted them
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deps: Vec<MdId>,

    /// Whether its code holds `#[macro_export]`s: crates depending on it then see its sources, as
    /// rustc reads them when it can (see `wrap::rustc`). Unknown (eg. not yet built) counts as yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) exports_macros: Option<bool>,

    ///

    /// Set when executing a build script (not when building it): contains its `$OUT_DIR`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writes_to: Option<Utf8PathBuf>,

    /// Build script runs whose `$OUT_DIR` this needs (their `out-<mdid>` stages)
    /// A BTreeSet, not an IndexSet: these only ever get loaded one by one, in whichever order.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    buildrs_runs: BTreeSet<MdId>,

    /// Mounts of build script runs' `$OUT_DIR`s (see `out_dir_mount`)
    /// A BTreeSet, not an IndexSet: these only become mounts, which BuildKit sorts by target anyway.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    out_dir_mounts: BTreeSet<NamedMount>,

    /// Environment variables this sets: those its build script run printed (see `rustc_envs`)
    /// An IndexMap, not a BTreeMap: these stay in the order build scripts printed them.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub(crate) set_envs: IndexMap<String, String>,

    /// What this build script run printed as `cargo::rustc-env=VAR=VAL`, for its crate to set
    /// An IndexMap, not a BTreeMap: these stay in the order build scripts printed them. A variable
    /// printed many times, with differing values, keeps its first place and its last value.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub(crate) rustc_envs: IndexMap<String, String>,

    ///

    /// Out-of-build directories that get mounted (eg. crate code under $PWD)
    /// A BTreeSet, not an IndexSet: each gets passed by name, order meaningless.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) contexts: BTreeSet<BuildContext>,

    /// Digest of the local code this builds (eg. a workspace member's), as its build context holds
    /// it (see [`crate::relative::contents_hash`]): cargo names it the same across edits of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_code: Option<String>,

    /// An IndexSet, not a BTreeSet: stages get written in this order.
    stages: IndexSet<NamedStage>,

    /// Digest of the whole recipe: these `stages` and all of its dependencies' (see
    /// [`Self::set_recipe`]). Those only appear above by `cargo`'s hash, which stays the same when
    /// how they get built changes: this then tells a result built on their older outputs apart.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    recipe: String,

    /// Digest of each dependency's own stages (see [`Self::set_recipe`]): when [`Self::recipe`]
    /// changed, those that differ tell which dependency's recipe changed, of all built before.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    recipes: BTreeMap<MdId, String>,

    /// Paths of the files that are the result of the build
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) writes: Vec<Utf8PathBuf>,

    /// Lines written to STDOUT
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stdout: Vec<String>,

    /// Lines written to STDERR
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stderr: Vec<String>,
}

impl FromStr for Md {
    type Err = toml::de::Error;
    fn from_str(md_raw: &str) -> Result<Self, Self::Err> {
        toml::de::from_str(md_raw)
    }
}

impl From<MdId> for Md {
    fn from(this: MdId) -> Self {
        Self {
            stamp: STAMP,
            this,

            externs: BTreeSet::new(),
            deps: vec![],
            exports_macros: None,
            buildrs_runs: BTreeSet::new(),
            writes_to: None,
            out_dir_mounts: BTreeSet::new(),
            set_envs: IndexMap::new(),
            rustc_envs: IndexMap::new(),
            contexts: BTreeSet::new(),
            local_code: None,
            stages: IndexSet::new(),
            recipe: String::new(),
            recipes: BTreeMap::new(),
            writes: vec![],
            stdout: vec![],
            stderr: vec![],
        }
    }
}

impl Md {
    pub(crate) fn build_script_writes_to(&mut self, to: Utf8PathBuf) {
        self.writes_to = Some(to);
    }

    /// Whether crates depending on this may need its sources: when it may export macros
    #[must_use]
    pub(crate) fn may_export_macros(&self) -> bool {
        !self.is_buildrs_run() && self.exports_macros != Some(false)
    }

    /// Whether this is about executing a build script (not building it)
    #[must_use]
    pub(crate) fn is_buildrs_run(&self) -> bool {
        self.writes_to.is_some()
    }

    #[must_use]
    pub(crate) fn this(&self) -> MdId {
        self.this
    }

    pub(crate) fn externs(&self) -> impl Iterator<Item = &NamedMount> {
        self.externs.iter()
    }

    /// Is lib crate `name` among the (transitive) dependencies.
    #[must_use]
    pub(crate) fn does_depend_on(&self, name: &str) -> bool {
        // E.g. libsnapbox-e44df32b5d502568.rmeta (crate names never contain dashes)
        let prefix = format!("lib{name}-");
        self.externs()
            .filter_map(|NamedMount { mount, .. }| mount.file_name())
            .any(|xtern| xtern.starts_with(&prefix))
    }

    pub(crate) fn deps(&self) -> impl Iterator<Item = MdId> + use<'_> {
        self.deps.iter().cloned()
    }

    /// Suggests a clean slate: some state of the target dir doesn't match what we expected.
    pub(crate) fn unkempt(target_dir: &Utf8Path) -> anyhow::Error {
        anyhow!(
            r#"
    Looks like `{PKG}` ran on an unkempt project. That's alright!
    Let's remove the current {CARGO_TARGET_DIR} {target_dir}
    then run your command again.
"#
        )
    }

    fn from_file(path: &Utf8Path, target_dir: &Utf8Path) -> Result<Self> {
        info!("opening (RO) md {path}");
        let txt = fs().read_to_string(path).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                warn!("couldn't find Md, unexpectedly: suggesting a clean slate");
                return Self::unkempt(target_dir);
            }

            anyhow!("Failed reading Md {path}: {e}")
        })?;

        Self::from_stamped_str(&txt, path, target_dir)
    }

    /// Checks the stamp before strict parsing: an incompatible Md may have unknown fields.
    fn from_stamped_str(txt: &str, path: &Utf8Path, target_dir: &Utf8Path) -> Result<Self> {
        let stamp = Self::stamp(txt);
        if stamp != Some(STAMP) {
            warn!("found incompatible Md, unexpectedly: suggesting a clean slate");
            bail!(
                r#"
    Md {path} was written by an incompatible `{PKG}` (stamp: {stamp:?}, expected: {STAMP}).
    Let's remove the current $CARGO_TARGET_DIR {target_dir}
    then run your command again.
"#
            )
        }

        Self::from_str(txt).map_err(|e| anyhow!("Failed deserializing Md {path}: {e}"))
    }

    /// Whether `stored` (eg. a result's) was made of this very recipe, all but what building wrote:
    /// `None` when it was, else what changed: its own recipe (named after what changed, eg.
    /// `env FOO`, `base image`) or a dependency's.
    ///
    /// Results are named after cargo's hash, which knows nothing of how we build, and after their
    /// recipe: this checks one of this name is indeed of it (others than us can write there), and
    /// tells what changed since one of another recipe. Comparing recipes, not versions of
    /// `cargo-green`, keeps all results that the change of version left the same.
    ///
    /// `rustc_envs` are left out as building writes them: they are what a build script run printed.
    /// A crate's `set_envs`, from its build script run, are part of its recipe.
    #[must_use]
    pub(crate) fn recipe_change(&self, stored: &str) -> Option<Change> {
        let own = |why: &str| Some(Change::Own(why.to_owned()));
        if Self::stamp(stored) != Some(STAMP) {
            return own("md.toml format");
        }
        let Ok(stored) = Self::from_str(stored) else { return own("md.toml") };

        if self.stages != stored.stages {
            let blocks =
                |md: &Self| md.own_blocks().map(|(_, block)| block).collect::<Vec<_>>().join("\n");
            let (why, [had, wants]) = recipe_change::first_change(&blocks(&stored), &blocks(self));
            debug!("recipes differ on {why}:\n{had}\n{wants}");
            return Some(Change::Own(why));
        }
        if self.local_code != stored.local_code {
            return own("local code");
        }
        if self.set_envs != stored.set_envs {
            let var = (self.set_envs.iter().chain(&stored.set_envs))
                .find(|(var, val)| {
                    self.set_envs.get(*var) != Some(val) || stored.set_envs.get(*var) != Some(val)
                })
                .map(|(var, _)| var.as_str())
                .unwrap_or_default();
            return Some(Change::Own(format!("env {var}")));
        }
        if self.recipe != stored.recipe {
            // In the order dependencies get built: the first that changed caused the others to
            let changed = self.deps().find(|dep| self.recipes.get(dep) != stored.recipes.get(dep));
            return Some(changed.map_or_else(|| Change::Own("recipe".to_owned()), Change::Dep));
        }

        // The rest: what this one is and depends on, all of which [`Self::recipe`] covers too.
        let recipe = |md: &Self| {
            let built = Self {
                rustc_envs: IndexMap::new(),
                writes: vec![],
                stdout: vec![],
                stderr: vec![],
                exports_macros: None, // Told by what it wrote
                ..md.clone()
            };
            toml::to_string(&built).ok()
        };
        let (Some(this), Some(stored)) = (recipe(self), recipe(&stored)) else {
            return own("md.toml");
        };
        if let Some((this, stored)) = this.lines().zip(stored.lines()).find(|(a, b)| a != b) {
            debug!("recipes differ: {this:?} vs (stored) {stored:?}");
        }
        (this != stored).then(|| Change::Own("dependencies".to_owned()))
    }

    /// Digest of the whole recipe: see [`Self::set_recipe`]
    #[must_use]
    pub(crate) fn recipe(&self) -> &str {
        &self.recipe
    }

    /// [`Self::recipe`] as bytes, as results' heads hold it. `None` before [`Self::set_recipe`].
    #[must_use]
    pub(crate) fn recipe_sha256(&self) -> Option<[u8; 32]> {
        let mut sha256 = [0; 32];
        for (n, byte) in sha256.iter_mut().enumerate() {
            *byte = u8::from_str_radix(self.recipe.get(2 * n..2 * n + 2)?, 16).ok()?;
        }
        (self.recipe.len() == 64).then_some(sha256)
    }

    /// What people call this: its crate's name, and which part of it this builds or runs (eg.
    /// `ring`, `ring's build script`, `ring's build script run`). Read off its stage's name, eg.
    /// `dep-n-ring-0.17.14-<mdid>`: cargo's hash alone says nothing.
    #[must_use]
    pub(crate) fn name(&self) -> String {
        let this = format!("-{}", self.this);
        let named = self.stages.iter().find_map(|ns| {
            let name = ns.name().as_str();
            let id = name.strip_prefix("dep-").or_else(|| name.strip_prefix("run-"))?;
            // Build scripts' runs end with `<version>-<mdid>` too
            id.strip_suffix(&this)
        });
        let Some((kind, name_dash_version)) = named.and_then(|id| id.split_once('-')) else {
            return self.this.to_string();
        };
        // Crate names may hold dashes and digits (eg. `md-5`): versions start with `N.N.N`.
        let semver = |v: &str| {
            let digits = |p: &str| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit());
            let mut parts = v.splitn(3, '.');
            let (major, minor, patch) = (parts.next(), parts.next(), parts.next());
            major.is_some_and(digits)
                && minor.is_some_and(digits)
                && patch.is_some_and(|p| p.starts_with(|c: char| c.is_ascii_digit()))
        };
        let name = name_dash_version
            .match_indices('-')
            .find(|(at, _)| semver(&name_dash_version[at + 1..]))
            .map_or(name_dash_version, |(at, _)| &name_dash_version[..at]);
        match kind {
            "x" => format!("{name}'s build script"),
            "z" => format!("{name}'s build script run"),
            _ => name.to_owned(),
        }
    }

    fn stamp(txt: &str) -> Option<u8> {
        #[derive(Deserialize)]
        struct Stamped {
            #[serde(default)]
            stamp: u8,
        }

        match toml::de::from_str(txt) {
            Ok(Stamped { stamp }) => Some(stamp),
            Err(e) => {
                warn!("Bad stamp: {e}");
                None
            }
        }
    }

    pub(crate) fn write_to(&self, paths: &Paths, path: &Utf8Path) -> Result<String> {
        let md_ser = self
            .to_string_pretty()
            .map_err(|e| anyhow!("Failed serializing Md {}: {e}", self.this))?;

        info!("opening (Watomic) Md {path}");
        fs().write_atomic(path, &md_ser).map_err(|e| anyhow!("Failed writing {path}: {e}"))?;
        if let Some(chitchat) = paths.chitchat() {
            chitchat.evict_md(path); // Tell plugin: after write, before cargo stdio forward
        }

        if log_enabled!(log::Level::Trace) {
            match fs().read_to_string(path) {
                Ok(data) => data,
                Err(e) => format!("Failed reading {path}: {e}"),
            }
            .lines()
            .filter(|x| !x.is_empty())
            .for_each(|line| trace!("❯ {line}"));
        }

        Ok(md_ser)
    }

    pub(crate) fn to_string_pretty(&self) -> Result<String> {
        if !self.stages.iter().any(NamedStage::is_rust) {
            bail!("BUG: Md {} is missing its Rust base stage", self.this)
        }
        Ok(toml::to_string_pretty(self)?)
    }

    pub(crate) fn buildrs_runs(&self) -> impl Iterator<Item = MdId> {
        self.buildrs_runs.iter().cloned()
    }

    pub(crate) fn insert_buildrs_out_dir_mount(&mut self, mdid: MdId, mount: NamedMount) {
        self.buildrs_runs.insert(mdid);
        self.out_dir_mounts.insert(mount);
    }

    /// Mount the `$OUT_DIR` of build script run `run` (if it wrote anything)
    pub(crate) fn mount_out_dir_of(&mut self, run: &Self) -> Option<&NamedMount> {
        let mount = run.buildrs_out_mount()?;
        self.buildrs_runs.insert(run.this);
        self.out_dir_mounts.insert(mount.clone());
        self.out_dir_mounts.get(&mount)
    }

    pub(crate) fn out_dir_mounts(&self) -> impl Iterator<Item = &NamedMount> {
        self.out_dir_mounts.iter()
    }

    /// Make a mountable $OUT_DIR path (finding its stage)
    /// Could also be a path to an extern's .rlib, .rmeta, ...
    #[must_use]
    fn mount_output(&self, path: &Utf8Path) -> NamedMount {
        NamedMount { name: self.output_stage(), mount: path.to_owned() }
    }

    /// Mount of the `$OUT_DIR` this build script run wrote to, if it wrote anything
    #[must_use]
    pub(crate) fn buildrs_out_mount(&self) -> Option<NamedMount> {
        let out_dir = self.writes_to.as_deref()?;
        (!self.writes.is_empty()).then(|| self.mount_output(out_dir))
    }

    /// Its stages, in order: each comes after those it uses, starting with its Rust base's.
    /// A blank line sets that base apart from the stages built on it.
    fn own_blocks(&self) -> impl Iterator<Item = (&str, String)> {
        self.stages.iter().filter_map(|ns| {
            let mut block = ns.as_block()?.trim().to_owned();
            if ns.is_rust() {
                block.push('\n');
            }
            Some((ns.name().as_str(), block))
        })
    }

    /// The stage of this build script run, where it may have written into its own sources
    #[must_use]
    pub(crate) fn run_stage(&self) -> Option<&Stage> {
        self.stages.iter().map(NamedStage::name).find(|name| name.is_run())
    }

    #[must_use]
    pub(crate) fn code_stage(&self) -> Option<&NamedStage> {
        self.stages.iter().find(|ns| {
            let name = ns.name();
            name.is_local() || name.is_remote()
        })
    }

    /// Whether results of this recipe may be reused: not if any of it builds local code (eg. a
    /// workspace member's) of no known contents, as cargo's hash stays the same across edits of it
    /// and stages only name its files. Recipes cover the digests of what local code holds,
    /// crates.io crates' code never changes, git dependencies' recipes name their commit.
    #[must_use]
    pub(crate) fn reusable(&self, deps: &[Rc<Self>]) -> bool {
        !self.of_unknown_local_code() && !deps.iter().any(|dep| dep.of_unknown_local_code())
    }

    #[must_use]
    fn of_unknown_local_code(&self) -> bool {
        self.local_code.is_none() && self.code_stage().is_some_and(|ns| ns.name().is_local())
    }

    #[must_use]
    fn output_stage(&self) -> Stage {
        Stage::output(self.this)
    }

    pub(crate) fn push_stage(&mut self, ns: &NamedStage) {
        self.stages.insert(ns.clone());
    }

    /// The Rust base comes first: every other stage builds on it.
    pub(crate) fn push_rust_base(&mut self, base: &RustBase) {
        self.stages.extend(base.stages.iter().cloned().map(NamedStage::Script));
    }

    pub(crate) fn push_block(&mut self, name: &Stage, block: &str) {
        let ns = Script { stage: name.clone(), script: block.trim().to_owned() };
        self.stages.insert(NamedStage::Script(ns));
    }

    // https://github.com/rust-lang/cargo/issues/12059#issuecomment-1537457492
    //   https://github.com/rust-lang/rust/issues/63012 : Tracking issue for -Z binary-dep-depinfo
    pub(crate) fn assemble_build_dependencies(
        &mut self,
        mds: &mut Mds,
        externs: IndexSet<String>,
        out_dir_var: Option<&Utf8Path>,
    ) -> Result<Vec<Rc<Self>>> {
        let has_rmetas = externs.iter().any(|xtern| xtern.ends_with(".rmeta"));

        let (buildrs_runs, out_dir_mounts, extern_mdids) = walk_transitives(mds, externs)?;
        self.out_dir_mounts = out_dir_mounts;
        self.buildrs_runs = buildrs_runs;
        let (filtered, mut extern_mds) = keep_result_providers(mds, extern_mdids, has_rmetas)?;
        self.externs = filtered;

        if let Some(out_dir) = out_dir_var {
            let z_mdid = MdId::from_out_dir_var(out_dir)
                .ok_or_else(|| anyhow!("BUG: unexpected {OUT_DIR}={out_dir} format"))?;
            let z_dep_md = mds.load(z_mdid)?;
            info!("also mounting buildrs out dir {out_dir}");
            self.insert_buildrs_out_dir_mount(z_dep_md.this, z_dep_md.mount_output(out_dir));

            for (var, val) in &z_dep_md.rustc_envs {
                self.set_envs.entry(var.to_owned()).or_insert_with(|| val.to_owned());
            }
        }

        mds.extend_loading_depth1(&mut extern_mds, self.buildrs_runs())?;

        let mds = self.sort_deps(extern_mds)?;
        info!("sorted {} deps", self.deps.len());

        Ok(mds)
    }

    pub(crate) fn sort_deps(&mut self, mds: Vec<Rc<Self>>) -> Result<Vec<Rc<Self>>> {
        let mut dag: Vec<_> = mds
            .iter()
            .map(|md| Node::new(md.this, md.deps().collect(), Some(Rc::clone(md))))
            .collect();
        dag.push(Node::new(self.this, mds.iter().map(|md| md.this).collect(), None));

        let mut sorted =
            szyk::sort(&dag, self.this).map_err(|e| anyhow!("Failed toposorting: {e:?}"))?;
        sorted.pop();
        let sorted: Vec<_> = sorted.into_iter().map(|md| md.expect("wrapped")).collect();

        self.deps = sorted.iter().map(|md| md.this).collect();
        self.contexts.extend(sorted.iter().flat_map(|md| md.contexts.iter().cloned()));
        Ok(sorted)
    }

    pub(crate) fn comment_pretty(line: &str, buf: &mut String) {
        const MAX: usize = u16::MAX as usize - (DIESES.len() + 1 + '\n'.len_utf8());
        let max = MAX.min(line.len());
        //> dockerfile line greater than max allowed size of 65535
        let line = &line[..max];
        if line.is_empty() {
            buf.push_str(DIESES);
            buf.push('\n');
            return;
        }
        buf.push_str(DIESES);
        buf.push(' ');
        buf.push_str(line);
        buf.push('\n');
    }

    /// The blocks of each of `leaves`, along with those of its predecessors: each only once.
    /// Of the `replaced` predecessors only the stages others mount get written (e.g. their
    /// sources): their results are to be given as build contexts.
    #[must_use]
    fn blocks_along_with_predecessors<'a, M: Deref<Target = Self> + 'a>(
        leaves: impl IntoIterator<Item = (&'a Self, &'a [M])>,
        replaced: &BTreeSet<MdId>,
        finalpathcomments: bool,
    ) -> String {
        let leaves: Vec<_> = leaves.into_iter().collect();
        let mounted: HashSet<&str> = leaves
            .iter()
            .flat_map(|&(leaf, mds)| {
                let kept = mds.iter().map(Deref::deref).filter(|md| !replaced.contains(&md.this));
                kept.chain([leaf])
            })
            .flat_map(|md| &md.stages)
            .filter_map(|ns| match ns {
                NamedStage::Script(Script { script, .. }) => Some(script),
                _ => None,
            })
            .flat_map(|script| script.split_whitespace())
            .filter_map(|word| word.strip_prefix("--mount=from=")?.split(',').next())
            .collect();

        let mut blocks = String::new();
        let mut visited = BTreeSet::new(); // Only ever asked what it holds, never iterated
        let mut seen = BTreeSet::new(); // Same
        for (nth, (leaf, mds)) in leaves.into_iter().enumerate() {
            if nth != 0 {
                blocks.push('\n');
            }
            for md in mds.iter().filter(|md| seen.insert(md.this)) {
                if replaced.contains(&md.this) {
                    // Only the stages others mount, e.g. its sources: not what builds its result
                    let output = md.output_stage();
                    let mounted = md
                        .own_blocks()
                        .filter(|(name, _)| mounted.contains(name) && *name != output.as_str());
                    append_blocks(&mut blocks, &mut visited, mounted);
                    continue;
                }
                append_blocks(&mut blocks, &mut visited, md.own_blocks());
                blocks.push('\n');
                if finalpathcomments {
                    for line in toml::to_string_pretty(&**md).expect("previously enc").lines() {
                        Self::comment_pretty(line, &mut blocks);
                    }
                    blocks.push('\n');
                }
            }
            append_blocks(&mut blocks, &mut visited, leaf.own_blocks());
        }
        blocks
    }

    /// Sets [`Self::recipe`], from what the runner would get: the syntax, then stages.
    ///
    /// A dependency's stages are its own recipe's: so a change to how any one gets built, however
    /// deep, changes the digest of every crate built on it. Comments are left out, `## md.toml`s
    /// included: these hold outputs (and earlier digests).
    ///
    /// Also keeps each dependency's own digest, for a change to be traced back to the one
    /// dependency it started from. Short ones: telling a change apart needs no more.
    pub(crate) fn set_recipe(&mut self, green: &Green, mds: &[Rc<Self>]) {
        let blocks = Self::blocks_along_with_predecessors([(&*self, mds)], &BTreeSet::new(), false);
        // What local code holds, as its stages only name its files: nothing for any other code
        let local_code: String = (mds.iter().map(|md| &**md).chain([&*self]))
            .filter_map(|md| Some(format!("{} {}\n", md.this, md.local_code.as_ref()?)))
            .collect();
        self.recipe = sha256_hex(format!("{}\n{blocks}{local_code}", green.syntax.noscheme()));
        self.recipes = (mds.iter())
            .map(|md| {
                let mut own: Vec<_> = md.own_blocks().map(|(_, block)| block).collect();
                own.extend(md.local_code.clone());
                let mut digest = sha256_hex(own.join("\n"));
                digest.truncate(16);
                (md.this, digest)
            })
            .collect();
    }

    /// No filesystem accessed here.
    #[must_use]
    pub(crate) fn containerfile(
        &self,
        green: &Green,
        mds: &[Rc<Self>],
        replaced: &BTreeSet<MdId>,
    ) -> Containerfile {
        Self::containerfile_of(green, [(self, mds)], replaced)
    }

    /// The Containerfile that builds all of `leaves`, given their predecessors.
    /// No filesystem accessed here.
    #[must_use]
    pub(crate) fn containerfile_of<'a, M: Deref<Target = Self> + 'a>(
        green: &Green,
        leaves: impl IntoIterator<Item = (&'a Self, &'a [M])>,
        replaced: &BTreeSet<MdId>,
    ) -> Containerfile {
        let mut containerfile = green.new_containerfile();
        containerfile.push(&Self::blocks_along_with_predecessors(
            leaves,
            replaced,
            green.finalpathcomments(),
        ));
        containerfile
    }

    pub(crate) fn finalize(
        &self,
        green: &Green,
        target_path: &Utf8Path,
        pkg_name: &str,
        mds: &[Rc<Self>],
    ) -> Result<(Utf8PathBuf, Utf8PathBuf)> {
        let md_path = self.this.path(target_path);
        let containerfile_path = target_path.join(format!("{pkg_name}-{}.Dockerfile", self.this));

        self.write_to(&green.computed.paths, &md_path)?;
        let containerfile = self.containerfile(green, mds, &BTreeSet::new());
        containerfile.write_to(&containerfile_path)?;

        Ok((md_path, containerfile_path))
    }
}

/// Aggregate deps and $OUT_DIR mounts from transitive deps
fn walk_transitives(
    mds: &mut Mds,
    externs: IndexSet<String>,
) -> Result<(BTreeSet<MdId>, BTreeSet<NamedMount>, BTreeSet<MdId>)> {
    let mut buildrs_runs = BTreeSet::new(); // BTreeSet, not IndexSet: order meaningless.
    let mut out_dir_mounts = BTreeSet::new(); // BTreeSet, not IndexSet: order meaningless.
    let mut extern_mdids = BTreeSet::new(); // BTreeSet, not IndexSet: order meaningless.

    for xtern in externs {
        // E.g. libproc_macro2-e44df32b5d502568.rmeta
        trace!("❯ extern {xtern}");
        let xtern = MdId::from_extern_filename(&xtern)?;

        extern_mdids.insert(xtern);

        let extern_md = mds.load(xtern)?;
        buildrs_runs.extend(extern_md.buildrs_runs());
        // What it links with: what its own rustc call mounted (not what its build script did)
        let links = extern_md
            .externs()
            .filter_map(|NamedMount { mount, .. }| mount.file_name())
            .map(MdId::from_extern_filename)
            .collect::<Result<HashSet<_>>>()?;
        for transitive in &extern_md.deps {
            trace!("❯ transitive {transitive}");
            let trans_md = mds.load(*transitive)?;
            if let Some(ref out_dir) = trans_md.writes_to {
                let mount = trans_md.buildrs_out_mount();
                let skip = if mount.is_none() { "skip " } else { "" };
                info!("{skip}mounting buildrs out dir {out_dir}");
                out_dir_mounts.extend(mount);
            } else if links.contains(transitive) {
                extern_mdids.insert(*transitive);
            }
        }
    }

    Ok((buildrs_runs, out_dir_mounts, extern_mdids))
}

/// Keep deps that actually provide files to mount
///
/// `extern_mdids` is a BTreeSet, not an IndexSet: order meaningless.
fn keep_result_providers(
    mds: &mut Mds,
    extern_mdids: BTreeSet<MdId>,
    has_rmetas: bool,
) -> Result<(BTreeSet<NamedMount>, Vec<Rc<Md>>)> {
    let mut externs = BTreeSet::new(); // Not an IndexSet: these only become mounts, which BuildKit sorts by target anyway
    let mut extern_mds = Vec::with_capacity(extern_mdids.len());

    for dep in extern_mdids {
        let dep_md = mds.load(dep)?;

        let has_rmeta = |w: &Utf8PathBuf| matches!(w.extension(), Some("rmeta"));
        let dep_has_rmeta = dep_md.writes.iter().any(has_rmeta);

        let is_rust_lib = |w: &Utf8PathBuf| matches!(w.extension(), Some("rmeta" | "rlib"));
        let dep_is_rust_lib = dep_md.writes.iter().any(is_rust_lib);

        externs.extend(
            dep_md
                .writes
                .iter()
                .filter(|w| !is_dotd(w))
                .filter(|w| !dep_is_rust_lib || is_rust_lib(w))
                .filter(|w: &&Utf8PathBuf| {
                    !if has_rmetas {
                        dep_has_rmeta && w.as_str().ends_with(".rlib")
                    } else {
                        w.as_str().ends_with(".rmeta")
                    }
                })
                .filter(|_| !dep_md.is_buildrs_run()) // Never need transitive deps' build scripts
                .filter_map(|w| w.file_name())
                .map(|xtern| dep_md.mount_output(xtern.into())),
        );
        extern_mds.push(dep_md);
    }

    Ok((externs, extern_mds))
}

#[test]
fn rustc_envs_round_trip_reads_back_in_order_build_scripts_printed_them() {
    use crate::stage::bona_fide_bases::X86_64;

    let mut md: Md = MdId::from(0x711ba64e1183a234).into();
    md.stages.insert(NamedStage::Script(Script {
        stage: Stage::new(X86_64),
        script: format!("FROM rust AS {X86_64}"),
    }));
    md.rustc_envs.insert("B".to_owned(), "1".to_owned());
    md.rustc_envs.insert("A".to_owned(), "2".to_owned());
    md.rustc_envs.insert("S".to_owned(), String::new());
    md.rustc_envs.insert("E".to_owned(), String::new());
    let written = md.to_string_pretty().unwrap();
    let read: Md = written.parse().unwrap();
    assert_eq!(read.rustc_envs.keys().collect::<Vec<_>>(), ["B", "A", "S", "E"]);
    assert_eq!(read.to_string_pretty().unwrap(), written);
}

#[test]
fn stamp_is_checked_before_strict_parsing() {
    let (path, target_dir) = ("/t/release/711ba64e1183a234.toml".into(), "/t".into());
    let parse = |txt: &str| Md::from_stamped_str(txt, path, target_dir);

    let old = "stamp = 1\nthis = \"711ba64e1183a234\"\nbuildrs = true\nstages = []\n";
    let err = parse(old).unwrap_err().to_string();
    assert!(err.contains("incompatible `cargo-green` (stamp: Some(1), expected: "), "{err}");

    let unstamped = "this = \"711ba64e1183a234\"\nstages = []\n";
    let err = parse(unstamped).unwrap_err().to_string();
    assert!(err.contains("(stamp: Some(0), expected: "), "{err}");

    let unknown =
        format!("stamp = {STAMP}\nthis = \"711ba64e1183a234\"\nbuildrs = true\nstages = []\n");
    let err = parse(&unknown).unwrap_err().to_string();
    assert!(err.contains("Failed deserializing Md") && err.contains("buildrs"), "{err}");

    let ok = format!("stamp = {STAMP}\nthis = \"711ba64e1183a234\"\nstages = []\n");
    assert_eq!(parse(&ok).unwrap().this(), MdId::from(0x711ba64e1183a234));
}

#[test]
fn only_results_of_the_same_recipe_are_the_same() {
    let mut md: Md = MdId::from(0x711ba64e1183a234).into();
    md.push_block(&md.output_stage(), "FROM rust AS x\nRUN rustc");

    let mut built = md.clone();
    built.writes.push("deps/libx-711ba64e1183a234.rlib".into());
    built.stdout.push("warning: x".to_owned());
    let _ = built.rustc_envs.insert("X".to_owned(), "1".to_owned());
    built.exports_macros = Some(false);
    let built = toml::to_string(&built).unwrap();
    assert_eq!(md.recipe_change(&built), None, "what building wrote is no part of the recipe");

    let mut envs = md.clone();
    let _ = envs.set_envs.insert("X".to_owned(), "1".to_owned());
    assert_eq!(
        envs.recipe_change(&built),
        Some(Change::Own("env X".to_owned())),
        "what its RUN sets is"
    );

    let mut other = md.clone();
    other.push_block(&Stage::new("y"), "FROM rust AS y\nRUN true");
    assert_eq!(
        other.recipe_change(&built),
        Some(Change::Own("base image".to_owned())),
        "another recipe"
    );

    let old = built.replace(&format!("stamp = {STAMP}"), "stamp = 1");
    assert_eq!(md.recipe_change(&old), Some(Change::Own("md.toml format".to_owned())), "stamp");
    assert_eq!(md.recipe_change("nonsense"), Some(Change::Own("md.toml format".to_owned())));
}

#[test]
fn a_result_built_on_another_recipe_of_a_dependency_is_another_recipe() {
    let green = Green::default();
    let dep = |script: &str| {
        let mut dep: Md = MdId::from(0x1111111111111111).into();
        dep.push_block(&dep.output_stage(), script);
        Rc::new(dep)
    };
    let mut md: Md = MdId::from(0x711ba64e1183a234).into();
    md.push_block(&md.output_stage(), "FROM rust AS x\nRUN rustc");
    md.deps.push(MdId::from(0x1111111111111111));

    let mut built = md.clone();
    built.set_recipe(&green, &[dep("FROM rust AS d\nRUN rustc")]);
    let built = toml::to_string(&built).unwrap();

    md.set_recipe(&green, &[dep("FROM rust AS d\nRUN rustc")]);
    assert_eq!(md.recipe_change(&built), None, "same dependency, same recipe");

    md.set_recipe(&green, &[dep("FROM rust AS d\nRUN rustc --cfg changed")]);
    assert_eq!(
        md.recipe_change(&built),
        Some(Change::Dep(MdId::from(0x1111111111111111))),
        "a dependency built otherwise, though of the same hash"
    );
}

#[test]
fn mds_are_named_after_their_crate() {
    let named = |stage: &str| {
        let mut md: Md = MdId::from(0x711ba64e1183a234).into();
        md.push_block(&Stage::new("rust-73ef3471d48c7e96"), "FROM rust AS rust-73ef3471d48c7e96");
        md.push_block(&Stage::new(stage), "FROM rust AS x\nRUN rustc");
        md.name()
    };
    assert_eq!(named("dep-n-ring-0.17.14-711ba64e1183a234"), "ring");
    assert_eq!(named("dep-n-openssl-sys-0.9.104-711ba64e1183a234"), "openssl-sys");
    assert_eq!(named("dep-n-md-5-0.10.6-711ba64e1183a234"), "md-5");
    assert_eq!(named("dep-n-ab-2d-1.0.0-rc.1-711ba64e1183a234"), "ab-2d");
    assert_eq!(named("dep-x-ring-0.17.14-711ba64e1183a234"), "ring's build script");
    assert_eq!(named("run-z-ring-0.17.14-711ba64e1183a234"), "ring's build script run");
    assert_eq!(named("dep-n-ring-0.17.14-1111111111111111"), "711ba64e1183a234", "another's");
}

#[test]
fn results_of_local_code_are_not_reusable() {
    let cratesio = |mdid: u64| {
        let mut md: Md = MdId::from(mdid).into();
        md.push_block(&Stage::cratesio("x-1.0.0").unwrap(), "FROM rust AS x\nADD x.crate /");
        md
    };
    let local = |mdid: u64| {
        let mut md: Md = MdId::from(mdid).into();
        md.push_block(&Stage::local(MdId::from(mdid)), "FROM scratch AS y\nCOPY . /");
        md
    };

    assert!(cratesio(1).reusable(&[]));
    assert!(cratesio(1).reusable(&[Rc::new(cratesio(2))]));
    assert!(!local(1).reusable(&[]), "its code may have changed");
    assert!(!cratesio(1).reusable(&[Rc::new(local(2))]), "a dependency's may have (eg. [patch]ed)");

    let known = |mdid: u64| Md { local_code: Some("c0de".to_owned()), ..local(mdid) };
    assert!(known(1).reusable(&[]), "its recipe covers what its code holds");
    assert!(cratesio(1).reusable(&[Rc::new(known(2))]), "and so do those built on it");
    assert!(!known(1).reusable(&[Rc::new(local(2))]));
}

#[test]
fn edits_of_local_code_change_the_recipes_built_on_it() {
    let green = Green::default();
    let local = |code: Option<&str>| {
        let mut md: Md = MdId::from(0x1111111111111111).into();
        md.push_block(&Stage::local(md.this), "FROM scratch AS y\nCOPY . /");
        md.local_code = code.map(ToOwned::to_owned);
        md.set_recipe(&green, &[]);
        md
    };
    let on = |dep: &Md| {
        let mut md: Md = MdId::from(0x711ba64e1183a234).into();
        md.push_block(&md.output_stage(), "FROM rust AS x\nRUN rustc");
        md.deps.push(dep.this);
        md.set_recipe(&green, &[Rc::new(dep.clone())]);
        md
    };

    let (was, is) = (local(Some("c0de")), local(Some("edited")));
    let stored = toml::to_string(&was).unwrap();
    assert_eq!(local(Some("c0de")).recipe_change(&stored), None);
    assert_eq!(is.recipe_change(&stored), Some(Change::Own("local code".to_owned())));
    assert_ne!(was.recipe(), is.recipe());

    let stored = toml::to_string(&on(&was)).unwrap();
    assert_eq!(on(&was).recipe_change(&stored), None);
    assert_eq!(on(&is).recipe_change(&stored), Some(Change::Dep(was.this)));

    // No local code, no change: results of other code keep their names
    let mut cratesio: Md = MdId::from(0x711ba64e1183a234).into();
    cratesio.push_block(&cratesio.output_stage(), "FROM rust AS x\nRUN rustc");
    cratesio.set_recipe(&green, &[]);
    let blocks = Md::blocks_along_with_predecessors(
        [(&cratesio, &[] as &[Rc<Md>])],
        &BTreeSet::new(),
        false,
    );
    let digest = sha256_hex(format!("{}\n{blocks}", green.syntax.noscheme()));
    assert_eq!(cratesio.recipe(), digest);
}

#[test]
fn mount_out_dir_of_build_script_runs_that_wrote() {
    let out_dir = "/target/release/build/libssh2-sys-9999999999999999/out";
    let mut run: Md = MdId::from(0x9999999999999999).into();
    run.push_block(&run.output_stage(), "FROM ...\nRUN bla");

    let mut md: Md = MdId::from(0x711ba64e1183a234).into();
    assert_eq!(md.mount_out_dir_of(&run), None, "not a run");

    run.build_script_writes_to(out_dir.into());
    assert_eq!(md.mount_out_dir_of(&run), None, "wrote nothing");

    run.writes.push("libssh2.a".into());
    let mount = md.mount_output(out_dir.into());
    assert_eq!(md.mount_out_dir_of(&run), Some(&mount));
    assert_eq!(md.mount_out_dir_of(&run), Some(&mount), "idempotent");
    assert_eq!(md.buildrs_runs().collect::<Vec<_>>(), [run.this]);
    assert_eq!(md.out_dir_mounts().collect::<Vec<_>>(), [&mount]);
}

#[test]
fn does_depend_on_transitive_externs() {
    let mut md: Md = MdId::from(0x711ba64e1183a234).into();
    for mount in ["libsnapbox_macros-e44df32b5d502568.so", "libanstream-0a1b2c3d4e5f6071.rmeta"] {
        md.externs.insert(md.mount_output(mount.into()));
    }
    assert!(!md.does_depend_on("snapbox"));
    assert!(md.does_depend_on("anstream"));

    md.externs.insert(md.mount_output("libsnapbox-8f8abc5509437f29.rmeta".into()));
    assert!(md.does_depend_on("snapbox"));
}

#[test]
fn md_ser() {
    use crate::stage::bona_fide_bases::X86_64;

    let rust = Stage::new(X86_64);

    let md = Md {
        stamp: STAMP,
        this: 0x711ba64e1183a234.into(),
        externs: [NamedMount { name: rust.clone(), mount: "blop".into() }].into(),
        deps: [0x81529f4c2380d9ec.into(), 0x88a4324b2aff6db9.into()].into(),
        exports_macros: Some(false),
        buildrs_runs: [0xa2ba26818f759606.into()].into(),
        writes_to: None,
        out_dir_mounts: [].into(),
        set_envs: [].into(),
        rustc_envs: [].into(),
        contexts: [BuildContext { name: Stage::new("rust"), uri: "/some/local/path".into() }]
            .into(),
        local_code: None,
        stages: [NamedStage::Script(Script {
            stage: rust,
            script: format!("FROM rust AS {X86_64}"),
        })]
        .into(),
        recipe: "c0ffee".to_owned(),
        recipes: [(0x81529f4c2380d9ec.into(), "decafbad".to_owned())].into(),
        writes: vec![
            "deps/primeorder-06397107ab8300fa.d".into(),
            "deps/libprimeorder-06397107ab8300fa.rmeta".into(),
            "deps/libprimeorder-06397107ab8300fa.rlib".into(),
        ],
        stdout: vec![],
        stderr: vec![],
    };

    pretty_assertions::assert_eq!(
        &format!(
            r#"
stamp = {STAMP}
this = "711ba64e1183a234"
deps = [
    "81529f4c2380d9ec",
    "88a4324b2aff6db9",
]
exports_macros = false
buildrs_runs = ["a2ba26818f759606"]
recipe = "c0ffee"
writes = [
    "deps/primeorder-06397107ab8300fa.d",
    "deps/libprimeorder-06397107ab8300fa.rmeta",
    "deps/libprimeorder-06397107ab8300fa.rlib",
]

[[externs]]
name = "rust-548bc4362232b1e5"
mount = "blop"

[[contexts]]
name = "rust"
uri = "/some/local/path"

[[stages]]

[stages.Script]
stage = "rust-548bc4362232b1e5"
script = "FROM rust AS rust-548bc4362232b1e5"

[recipes]
81529f4c2380d9ec = "decafbad"
"#
        )[1..],
        md.to_string_pretty().unwrap()
    );
}

#[test]
fn md_utils() {
    let origin = &r#"
this = "9494aa6093cd94c9"
deps = ["0dc1fe2644e3176a"]
contexts = [
  { name = "input_src_lib_rs--rustversion-1.0.9", uri = "/home/maison/.cargo/registry/src/github.com-1ecc6299db9ec823/rustversion-1.0.9" },
  { name = "crate_out-...", uri = "/home/maison/code/thing.git/target/debug/build/rustversion-ae69baa7face5565/out" },
  { name = "cwd-5b79a479b19b5f41", uri = "/tmp/cwd-5b79a479b19b5f41" },
]
stages = []
"#[1..];

    let contexts = [
        BuildContext {
            name: Stage::new("input_src_lib_rs--rustversion-1.0.9"),
            uri: "/home/maison/.cargo/registry/src/github.com-1ecc6299db9ec823/rustversion-1.0.9"
                .into(),
        },
        BuildContext {
            name: Stage::new("crate_out-..."),
            uri: "/home/maison/code/thing.git/target/debug/build/rustversion-ae69baa7face5565/out"
                .into(),
        },
        BuildContext {
            name: Stage::new("cwd-5b79a479b19b5f41"),
            uri: "/tmp/cwd-5b79a479b19b5f41".into(),
        },
    ];
    let md = Md::from_str(origin).unwrap();
    assert_eq!(md.this, 0x9494aa6093cd94c9.into());
    assert_eq!(md.deps().collect::<Vec<_>>(), vec![0x0dc1fe2644e3176a.into()]);
    dbg!(&md.contexts);
    pretty_assertions::assert_eq!(md.contexts, contexts.clone().into());
}

#[test]
fn md_parsing_failure() {
    let origin = r#"this = "81529f4c2380d9ec"
deps = [[]]
contexts = [
  { name = "rust", uri = "docker-image://docker.io/library/rust:1.77.2-slim@sha256:090d8d4e37850b349b59912647cc7a35c6a64dba8168f6998562f02483fa37d7" },
]
"#;

    let err = Md::from_str(origin).err().map(|x| x.to_string()).unwrap_or_default();
    dbg!(&err);
    assert!(err.contains("\n2 | deps = [[]]\n"));
    assert!(err.contains("\ninvalid type: sequence, expected a string\n"));
}

#[cfg(test)]
mod dependents {
    use crate::wrap::tree::{AUTOCFG, DEBUG, Krate, Tree, stage};

    /// A dependency's build-dependencies are not mounted into its dependents, which never link
    /// them. (corpus: vixargs's own stage mounted `libautocfg` and `libversion_check`)
    #[test]
    fn dont_mount_build_dependencies() {
        let containerfile = Tree::new().grow();
        let own_stage = containerfile.split_once("AS dep-n-mycrate").unwrap().1;
        assert!(!own_stage.contains(&format!("  --mount=from=out-{AUTOCFG},")), "{own_stage}");
    }

    /// A library built as several crate types has only its `.rlib` mounted into its dependents,
    /// which link only that. (corpus: gifski's bin mounted its `.a` and `.so`)
    #[test]
    fn mount_only_the_linked_crate_type() {
        const LIB: &str = "abababababababab";
        let t = Tree::new();
        let (pkg, version) = ("gifski", "1.34.0");
        t.compile(Krate {
            pkg,
            version,
            mdid: LIB,
            crate_types: &["lib", "cdylib", "staticlib"],
            ..Default::default()
        });
        let bin = t.compile(Krate {
            pkg,
            version,
            mdid: "babababababababa",
            crate_types: &["bin"],
            externs: vec![format!("gifski={DEBUG}/deps/libgifski-{LIB}.rlib")],
            ..Default::default()
        });
        let own = stage(&bin, "dep-n-gifski-1.34.0-babababababababa");
        assert!(own.contains(&format!("/deps/libgifski-{LIB}.rlib \\\n")), "{own}");
        for ext in ["so", "a"] {
            assert!(!own.contains(&format!("/deps/libgifski-{LIB}.{ext} \\\n")), "{ext} in {own}");
        }
    }
}

#[cfg(test)]
mod local_code_for_all {
    use std::rc::Rc;

    use proptest::prelude::*;

    use super::{Md, MdId};
    use crate::{green::Green, stage::Stage};

    proptest! {
        #[test]
        fn recipes_built_on_local_code_differ_as_its_contents_do(
            a in "[0-9a-f]{64}",
            b in "[0-9a-f]{64}",
        ) {
            let green = Green::default();
            let recipes = |code: &str| {
                let mut local: Md = MdId::from(0x1111111111111111).into();
                local.push_block(&Stage::local(local.this), "FROM scratch AS y\nCOPY . /");
                local.local_code = Some(code.to_owned());
                local.set_recipe(&green, &[]);
                let mut on: Md = MdId::from(0x711ba64e1183a234).into();
                on.push_block(&on.output_stage(), "FROM rust AS x\nRUN rustc");
                on.deps.push(local.this);
                on.set_recipe(&green, &[Rc::new(local.clone())]);
                (local.recipe().to_owned(), on.recipe().to_owned())
            };
            let ((la, oa), (lb, ob)) = (recipes(&a), recipes(&b));
            prop_assert_eq!(la == lb, a == b);
            prop_assert_eq!(oa == ob, a == b);
            prop_assert_ne!(la, oa);
        }
    }
}
