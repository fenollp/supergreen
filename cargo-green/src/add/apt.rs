//! Pins the Debian packages bases install.
//!
//! Debian's official images say which snapshot of the archive they were made from, in a comment
//! of their `/etc/apt/sources.list.d/debian.sources`: e.g. `# http://snapshot.debian.org/archive/debian/20260421T000000Z`.
//! Against that snapshot, apt resolves the same packages forever: a build lists them, with
//! their URLs on snapshot.debian.org and their SHA256s. Bases then `ADD --checksum` each `.deb` and
//! install them without network: the same files from the same packages, anywhere, any time.
//!
//! What got resolved is kept in [`Dirs::debs`], only to save running that build again: losing it
//! loses nothing, as it'd be resolved to the same. And building a crate again doesn't need it: these
//! `ADD`s are among the stages its Md holds.

use std::{collections::BTreeSet, process};

use anyhow::{Result, anyhow, bail};
use camino::Utf8PathBuf;
use log::info;
use serde::{Deserialize, Serialize};

use crate::{
    add::{cleanup_apt_leftovers, quote_pkgs, timestamp_what_run_changed},
    build::SOURCE_DATE_EPOCH,
    dirs::{Dirs, tmp},
    ext::sha256_hex,
    green::Green,
    image_uri::ImageUri,
    md::BuildContext,
    stage::{Script, Stage},
    sys::fs,
};

/// The packages apt installs for some packages asked for, atop a (locked) image
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Debs {
    /// As dpkg names it, e.g. `amd64`
    pub(crate) arch: String,
    /// What apt resolved these to, in the order it would download them
    pub(crate) debs: Vec<Deb>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Deb {
    pub(crate) url: String,
    pub(crate) sha256: String,
}

/// The host's architecture, as dpkg names it
#[must_use]
fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "i386",
        "arm" => "armhf",
        "powerpc64" => "ppc64el",
        arch => arch, // riscv64, s390x, ...
    }
}

impl Dirs {
    /// Where the packages that `resolving` lists are kept: named after all that they depend on
    #[must_use]
    fn debs_of(&self, resolving: &str, arch: &str) -> Utf8PathBuf {
        self.debs.join(format!("{arch}-{}.toml", &sha256_hex(resolving)[..16]))
    }
}

impl Green {
    /// `packages` atop `image`, as pinned among our cache dirs
    #[must_use]
    fn pinned_debs(&self, image: &ImageUri, packages: &[String]) -> Option<Debs> {
        let path = self.paths.dirs.as_ref()?.debs_of(&resolving(image, packages), host_arch());
        let txt = fs().read_to_string(&path).ok()?;
        toml::from_str(&txt)
            .inspect_err(|e| info!("resolving packages again: can't parse {path}: {e}"))
            .ok()
    }

    /// `packages` atop `image`, as pinned among our cache dirs or else in the results store (see
    /// [`crate::cache::remote`]): for machines with no runner to pin them with.
    pub(crate) async fn pinned_or_fetched_debs(
        &self,
        image: &ImageUri,
        packages: &[String],
    ) -> Result<Option<Debs>> {
        if let Some(debs) = self.pinned_debs(image, packages) {
            return Ok(Some(debs));
        }
        let Some(dirs) = self.paths.dirs.as_ref() else { return Ok(None) };
        let path = dirs.debs_of(&resolving(image, packages), host_arch());
        if !self.results_store()?.fetch_pins(dirs, &path).await? {
            return Ok(None);
        }
        Ok(self.pinned_debs(image, packages))
    }

    /// Pins `packages` atop `image`: as found among our cache dirs or, failing that, resolved by a
    /// build then written there (and published to the results store, if any).
    pub(crate) async fn pin_debs(&self, image: &ImageUri, packages: &[String]) -> Result<Debs> {
        if let Some(debs) = self.pinned_debs(image, packages) {
            return Ok(debs);
        }
        let resolving = resolving(image, packages);
        let arch = host_arch();
        let path = self.paths.dirs.as_ref().map(|dirs| dirs.debs_of(&resolving, arch));

        info!("resolving OS packages {packages:?} atop {image}");
        let debs = self
            .resolve_debs(&resolving)
            .await
            .map_err(|e| anyhow!("Failed resolving OS packages {packages:?} atop {image}: {e}"))?;
        if debs.arch != arch {
            bail!("Resolved packages for {} on a {arch} host: is the builder remote?", debs.arch)
        }
        if let Some(path) = &path {
            let txt = toml::to_string_pretty(&debs)
                .map_err(|e| anyhow!("Failed encoding {path}: {e}"))?;
            match fs().write_atomic(path, &format!("# {packages:?} atop {image}\n{txt}")) {
                Ok(()) => {
                    info!("pinned {} packages in {path}", debs.debs.len());
                    if let Some(dirs) = self.paths.dirs.as_ref() {
                        self.results_store()?.publish_pins(dirs, path).await;
                    }
                }
                Err(e) => self.warn(&format!(
                    "OS packages get resolved anew each time: can't write {path}: {e}"
                )),
            }
        }
        Ok(debs)
    }

    /// Runs apt in the image, its sources pointed at the snapshot it was made from
    async fn resolve_debs(&self, resolving: &str) -> Result<Debs> {
        let hash = sha256_hex(resolving);
        let target = Stage::apt_pins(&hash[..16]);
        let containerfile = format!(
            "# syntax={}\nARG SOURCE_DATE_EPOCH={SOURCE_DATE_EPOCH}\n{resolving}\nFROM scratch AS {target}\nCOPY --from=resolve /out/ /{PINS}/\n",
            self.syntax.noscheme()
        );

        let dir = tmp().join(format!("{target}-{}", process::id())); // Others may be resolving the same
        let out_dir = dir.join(PINS);
        fs().create_dir_all(&out_dir)
            .map_err(|e| anyhow!("Failed to `mkdir -p {out_dir}`: {e}"))?;
        let path = dir.join("Containerfile");
        fs().write(&path, &containerfile).map_err(|e| anyhow!("Failed writing {path}: {e}"))?;

        let contexts: BTreeSet<BuildContext> = [].into();
        // No result to keep, yet runners keep what they build in our dirs (e.g. bwrap's images)
        if self.runner.is_nix() {
            // Nix builds have no network: bwrap resolves, from the same image
            let (call, built) =
                self.bwrap_build(&path, &target, &contexts, Some((&out_dir, None))).await;
            match built {
                Ok((status, ..)) if status.success() => {}
                Ok((status, ..)) => bail!("`{call}` failed: {status}"),
                Err(e) => bail!("{e}"),
            }
        } else if let Err(e) = self.build_out(&path, &target, &contexts, &out_dir, None).await.built
        {
            bail!("{e}")
        }

        let read = |name: &str| {
            let path = out_dir.join(name);
            fs().read_to_string(&path).map_err(|e| anyhow!("Failed reading {path}: {e}"))
        };
        let debs = parse_debs(&read("debs")?)?;
        let arch = read("arch")?.trim().to_owned();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(Debs { arch, debs })
    }
}

/// `name(=1.2)` for `name=1.2`: `apt-get install`'s syntax, which `apt-get satisfy` doesn't take
/// (it only takes dependencies': it then has no package by that name, nor says so).
#[must_use]
pub(crate) fn as_dependency(package: &str) -> Option<String> {
    let (name, version) = package.split_once('=')?;
    (!name.contains('(') && !name.ends_with(['<', '>'])).then(|| format!("{name}(={version})"))
}

/// Whether a package asks for one exact version (`name=1.2` or `name(=1.2)`), not a range
#[must_use]
pub(crate) fn exactly_versioned(package: &str) -> bool {
    let Some(at) = package.find('=') else { return false };
    !package[..at].ends_with(['<', '>'])
}

/// As many layers as a stage should have: somewhere past 400, mounting it fails with `mount options
/// is too long` (and other snapshotters or kernels may take less)
const MOST_LAYERS: usize = 127;

/// Where the resolving build hands its findings over
const PINS: &str = "apt-pins";

/// `<sha256> <url>` lines
fn parse_debs(txt: &str) -> Result<Vec<Deb>> {
    txt.lines()
        .map(|line| {
            let Some((sha256, url)) = line.split_once(' ') else {
                bail!("Unexpected line {line:?}")
            };
            let true = (sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit())) else {
                bail!("Unexpected SHA256 in {line:?}")
            };
            // Snapshot.debian.org serves HTTPS too, and BuildKit has the CA certificates
            let Some(path) = url.strip_prefix("http://snapshot.debian.org/") else {
                bail!("Unexpected URL in {line:?}")
            };
            let url = format!("https://snapshot.debian.org/{path}");
            Ok(Deb { url, sha256: sha256.to_owned() })
        })
        .collect()
}

/// The stage that lists what apt would download, with SHA256s (apt checks the downloads against the
/// signed snapshot), as apt would get it: from the snapshot the image was made from.
fn resolving(image: &ImageUri, packages: &[String]) -> String {
    let pkgs = quote_pkgs(packages);
    format!(
        r#"FROM --platform=$BUILDPLATFORM {image} AS resolve
SHELL ["/bin/sh", "-eu", "-c"]
RUN <<'EOR'
sources=/etc/apt/sources.list.d/debian.sources
if ! grep -q '^# http://snapshot.debian.org/' $sources; then
  echo "No snapshot.debian.org URL in $sources: can't pin packages" >&2
  exit 1
fi
sed -i -E '/^# http:\/\/snapshot.debian.org/{{s/^# //;h;d}};/^URIs:/{{x;s/^/URIs: /}}' $sources
apt='apt-get -qq -o Acquire::Check-Valid-Until=false'
$apt update
$apt satisfy --print-uris --no-install-recommends -y {pkgs} >/tmp/uris
$apt satisfy --download-only --no-install-recommends -y {pkgs} >/dev/null
mkdir /out
dpkg --print-architecture >/out/arch
while read -r url file _; do
  url=${{url#\'}}; url=${{url%\'}}
  set -- $(sha256sum "/var/cache/apt/archives/$file")
  echo "$1 $url"
done </tmp/uris >/out/debs
EOR
"#,
        image = image.noscheme(),
    )
}

impl Debs {
    /// The stage holding the `.deb`s, named after them
    fn stage(&self) -> Stage {
        Stage::debs(&sha256_hex(self.adds().concat())[..16])
    }

    fn adds(&self) -> Vec<String> {
        let add =
            |Deb { url, sha256 }: &Deb| format!("ADD --checksum=sha256:{sha256} {url} /debs/\n");
        self.debs.iter().map(add).collect()
    }

    /// The stage holding the `.deb`s, last, after those it gathers them from if there are too many
    /// of them for one
    #[must_use]
    pub(crate) fn stages(&self) -> Vec<Script> {
        let stage = self.stage();
        let from_scratch = |stage: Stage, steps: &str| {
            let script = format!("FROM scratch AS {stage}\n{steps}").trim().to_owned();
            Script { stage, script }
        };
        let adds = self.adds();
        if adds.len() <= MOST_LAYERS {
            return vec![from_scratch(stage, &adds.concat())];
        }
        let mut copies = String::new();
        let mut stages = vec![];
        for (i, adds) in adds.chunks(MOST_LAYERS).enumerate() {
            let part = Stage::debs(&format!("{}-{i}", &stage["debs-".len()..]));
            copies.push_str(&format!("COPY --link --from={part} /debs/ /debs/\n"));
            stages.push(from_scratch(part, &adds.concat()));
        }
        stages.push(from_scratch(stage, &copies));
        stages
    }

    /// Installs the `.deb`s, without network
    #[must_use]
    pub(crate) fn as_block(&self, bitrepro: bool) -> String {
        let stage = self.stage();
        let Self { arch, .. } = self;
        format!(
            r#"RUN --network=none \
  --mount=from={stage},src=/debs,dst=/debs \
  <<'EOR'
test "$(dpkg --print-architecture)" = {arch}
DEBIAN_FRONTEND=noninteractive apt-get install -qq -y --no-install-recommends /debs/*.deb >/dev/null
{cleanup}{timestamp}EOR
"#,
            cleanup = cleanup_apt_leftovers(bitrepro),
            timestamp = timestamp_what_run_changed(bitrepro),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Deb, Debs, MOST_LAYERS, host_arch, parse_debs, resolving};
    use crate::{
        dirs::{Dirs, Paths},
        green::Green,
        image_uri::ImageUri,
        stage::Script,
        sys::{Sys, fake::FakeFs},
    };

    #[test]
    fn debs_are_fetched_over_https() {
        let txt = "8f86f1b42498bd67d8f3bc347b53de78ce2aff3da5fbd93cfbcf0444a92de43e http://snapshot.debian.org/archive/debian-security/20260421T000000Z/pool/updates/main/o/openssl/openssl_3.5.5-1%7edeb13u2_amd64.deb\n";
        assert_eq!(
            parse_debs(txt).unwrap(),
            [Deb {
                url: "https://snapshot.debian.org/archive/debian-security/20260421T000000Z/pool/updates/main/o/openssl/openssl_3.5.5-1%7edeb13u2_amd64.deb".to_owned(),
                sha256: "8f86f1b42498bd67d8f3bc347b53de78ce2aff3da5fbd93cfbcf0444a92de43e".to_owned(),
            }]
        );
        assert!(parse_debs("abc http://deb.debian.org/x.deb").is_err());
        assert!(parse_debs(&format!("{} http://deb.debian.org/x.deb", "0".repeat(64))).is_err());
    }

    fn many(n: usize) -> Debs {
        Debs {
            arch: host_arch().to_owned(),
            debs: (0..n)
                .map(|i| Deb {
                    url: format!("https://snapshot.debian.org/{i}.deb"),
                    sha256: "0".repeat(64),
                })
                .collect(),
        }
    }

    #[test]
    fn no_stage_gets_too_many_layers() {
        assert_eq!(many(MOST_LAYERS).stages().len(), 1);

        let debs = many(2 * MOST_LAYERS + 1);
        let stages = debs.stages();
        let layers: Vec<_> = stages.iter().map(|s| s.script.lines().count() - 1).collect();
        assert_eq!(layers, [MOST_LAYERS, MOST_LAYERS, 1, 3]);
        let Script { stage, script } = stages.last().unwrap();
        for part in &stages[..3] {
            assert!(script.contains(&format!("--from={} /debs/ /debs/", part.stage)), "{script}");
        }
        assert!(debs.as_block(false).contains(&format!("--mount=from={stage},")));
    }

    #[tokio::test]
    async fn resolved_packages_do_not_get_resolved_again() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let (dirs, image, packages) =
            (Dirs::faked(), ImageUri::std("debian:trixie"), ["gcc".to_owned()]);
        let debs = many(2);
        let path = dirs.debs_of(&resolving(&image, &packages), host_arch());
        fs.file(path.as_str(), toml::to_string_pretty(&debs).unwrap());

        let paths = Paths { dirs: Some(dirs), ..Default::default() };
        let green = Green { paths, ..Default::default() };
        assert_eq!(green.pin_debs(&image, &packages).await.unwrap(), debs);
    }

    /// Runner `none` resolves nothing: it reads what runners pinned, so as to have their bases
    #[test]
    fn pinned_packages_are_read_without_resolving() {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let (dirs, image, packages) =
            (Dirs::faked(), ImageUri::std("debian:trixie"), ["gcc".to_owned()]);
        let path = dirs.debs_of(&resolving(&image, &packages), host_arch());
        let green =
            Green { paths: Paths { dirs: Some(dirs), ..Default::default() }, ..Default::default() };
        assert_eq!(green.pinned_debs(&image, &packages), None, "none pinned yet");

        fs.file(path.as_str(), "not toml");
        assert_eq!(green.pinned_debs(&image, &packages), None, "unreadable");

        fs.file(path.as_str(), toml::to_string_pretty(&many(2)).unwrap());
        assert_eq!(green.pinned_debs(&image, &packages), Some(many(2)));
        assert_eq!(green.pinned_debs(&image, &["g++".to_owned()]), None, "other packages");
        assert_eq!(green.pinned_debs(&ImageUri::std("debian:sid"), &packages), None, "other image");
    }

    #[test]
    fn what_changes_packages_changes_where_they_are_kept() {
        let path = |image: &str, packages: &[&str], arch: &str| {
            let packages: Vec<_> = packages.iter().map(ToString::to_string).collect();
            Dirs::faked().debs_of(&resolving(&ImageUri::std(image), &packages), arch)
        };
        let gcc = path("debian:trixie", &["gcc"], "amd64");
        assert_ne!(gcc, path("debian:bookworm", &["gcc"], "amd64"));
        assert_ne!(gcc, path("debian:trixie", &["gcc", "make"], "amd64"));
        assert_ne!(gcc, path("debian:trixie", &["gcc"], "arm64"));
    }

    #[test]
    fn installs_offline() {
        let debs = Debs {
            arch: "amd64".to_owned(),
            debs: vec![Deb {
                url: "https://snapshot.debian.org/a.deb".to_owned(),
                sha256: "0".repeat(64),
            }],
        };
        let [Script { stage, script }] = &debs.stages()[..] else { panic!("one stage is enough") };
        assert_eq!(
            *script,
            format!(
                "FROM scratch AS {stage}\nADD --checksum=sha256:{} https://snapshot.debian.org/a.deb /debs/",
                "0".repeat(64)
            )
        );
        assert!(debs.as_block(false).starts_with(&format!(
            "RUN --network=none \\\n  --mount=from={stage},src=/debs,dst=/debs \\\n"
        )));
    }
}

#[cfg(test)]
mod pins_for_all {
    use proptest::prelude::*;

    use super::{Deb, Debs, host_arch, resolving};
    use crate::{
        dirs::{Dirs, Paths},
        green::Green,
        image_uri::ImageUri,
        sys::{Sys, fake::FakeFs},
    };

    proptest! {
        #[test]
        fn only_the_same_packages_atop_the_same_image_read_their_pins(
            pinned in prop::collection::btree_set("[a-z][a-z0-9+.-]{0,8}", 1..4),
            wanted in prop::collection::btree_set("[a-z][a-z0-9+.-]{0,8}", 1..4),
            n in 0..3_usize,
        ) {
            let fs = FakeFs::new();
            let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
            let (dirs, image) = (Dirs::faked(), ImageUri::std("debian:trixie"));
            let (pinned, wanted): (Vec<_>, Vec<_>) = (pinned.into_iter().collect(), wanted.into_iter().collect());
            let debs = Debs {
                arch: host_arch().to_owned(),
                debs: (0..n)
                    .map(|i| Deb {
                        url: format!("https://snapshot.debian.org/{i}.deb"),
                        sha256: "0".repeat(64),
                    })
                    .collect(),
            };
            let path = dirs.debs_of(&resolving(&image, &pinned), host_arch());
            fs.file(path.as_str(), toml::to_string_pretty(&debs).unwrap());

            let green = Green { paths: Paths { dirs: Some(dirs), ..Default::default() }, ..Default::default() };
            let got = green.pinned_debs(&image, &wanted);
            prop_assert_eq!(got, (wanted == pinned).then_some(debs));
        }
    }
}

#[cfg(test)]
mod exact_versions_for_all {
    use proptest::prelude::*;

    use super::{as_dependency, exactly_versioned};

    proptest! {
        #[test]
        fn only_equals_is_exact(name in "[a-z0-9][a-z0-9.+-]{0,20}", version in "[0-9][0-9a-z.+~:-]{0,12}") {
            let (exact, also) = (format!("{name}={version}"), format!("{name}(={version})"));
            prop_assert!(exactly_versioned(&exact), "{}", exact);
            prop_assert!(exactly_versioned(&also), "{}", also);
            prop_assert!(!exactly_versioned(&name), "{}", name);
            for op in [">=", "<=", ">>", "<<"] {
                let range = format!("{name}({op}{version})");
                prop_assert!(!exactly_versioned(&range), "{}", range);
            }
            prop_assert_eq!(as_dependency(&exact), Some(also.clone()));
            prop_assert_eq!(as_dependency(&also), None);
            prop_assert_eq!(as_dependency(&name), None);
            for op in [">=", "<=", ">>", "<<"] {
                prop_assert_eq!(as_dependency(&format!("{name}({op}{version})")), None);
            }
        }
    }
}
