use anyhow::{Result, ensure};

use super::{
    Check,
    buildkit::{IMAGE, OURS, build_tarball, exported, ours, text_of},
};
use crate::{green::Green, rustup::DIST_SERVER, stage::Stage};

pub(super) const UNPACKED_MTIMES: Check = Check {
    name: "unpacked archives keep their files' mtimes",
    expected: "an archive ADD --unpack'ed then COPY'd (--chmod) holds the mtimes its entries had",
    why: "Toolchains get installed from their components' archives: unpacked by ADD, then COPY'd into the base. Their files keep the archives' mtimes, which is what makes bases the same bits wherever they get built: only what the install's RUN writes gets dated.",
    fixes: &["Please report it: bases then need their toolchain's files dated by a RUN"],
    builder: true,
};

/// The smallest component archive there is, of a toolchain's: unpacked like any other.
const ARCHIVE: &str = "dist/2025-02-20/rust-analysis-1.85.0-x86_64-unknown-linux-gnu.tar.xz";
const SHA256: &str = "d1006f54393a0737df9943749a9ed6e467542b90777cfb9e0eeb1cb6e5ea0587";

/// Installs a component's archive as bases do (see `install_block`), then lists the mtimes and
/// modes of what got copied. Without the build cache: it'd hold what an older BuildKit did.
///
/// Archives' dirs and files are dated differently (`2006-07-24`, `2025-02-17`): neither the time
/// the build ran at nor `$SOURCE_DATE_EPOCH`.
pub(super) async fn unpacked_archives_keep_their_files_mtimes(green: &mut Green) -> Result<()> {
    let dir = "rust-analysis-1.85.0-x86_64-unknown-linux-gnu";
    let containerfile = ours(
        green,
        &format!(
            r#"FROM scratch AS dist-{OURS}
ADD --link --unpack --checksum=sha256:{SHA256} {DIST_SERVER}/{ARCHIVE} /
FROM {IMAGE} AS run-{OURS}
COPY --link --from=dist-{OURS} --chmod=a+w --exclude=manifest.in /{dir}/rust-analysis* /t/
RUN mkdir /o && cd /t && find . -mindepth 1 -exec stat -c '%n %a %Y' {{}} + | sort >/o/seen
FROM scratch AS out-{OURS}
COPY --link --from=run-{OURS} /o /
"#
        ),
    );
    let target = Stage::output(OURS.into());

    let (tarball, progress) = build_tarball(green, &containerfile, &target, &[], true).await?;
    progress.some_ran()?;
    let seen = text_of(&exported(&tarball, true).await?, "seen")?;
    let rustlib = "./lib/rustlib/x86_64-unknown-linux-gnu";
    let expected = format!(
        "./lib 777 1153704088
./lib/rustlib 777 1153704088
{rustlib} 777 1153704088
{rustlib}/analysis 777 1153704088
{rustlib}/analysis/removed.json 666 1739816247
"
    );
    ensure!(seen == expected, "unpacked then copied, got:\n{seen}");
    Ok(())
}
