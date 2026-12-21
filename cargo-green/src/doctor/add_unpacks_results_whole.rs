use anyhow::{Result, ensure};
use async_tar::Builder as TarBuilder;
use tokio::io::{copy, sink};

use super::{
    Check,
    buildkit::{OURS, build_in, exported, ours},
};
use crate::{
    build::{SOURCE_DATE_EPOCH, STDOUT},
    cache::{
        compressing::{Compressing, HELD_BACK},
        result::{MD_TOML, Tee, header_for},
    },
    green::Green,
    md::ContextDir,
    stage::Stage,
    sys::{TAR_BLOCK, TAR_MODE, fs},
};

pub(super) const ADD_RESULTS: Check = Check {
    name: "ADD --unpack reads results whole",
    expected: "a result made here comes out of ADD --unpack with all its files, the last one included",
    why: "A result is one tarball, compressed as two zstd frames that follow a small header of ours. That's valid zstd, yet some decompressors stop after a first frame, or don't go over such a header. BuildKit reading it whole lets results be handed to builds as they are stored.",
    fixes: &["If only this one fails, please report it: your builds don't rely on it (yet)"],
    builder: true,
};

/// Writes a result just as builds do (see [`Compressing`]), then has BuildKit unpack it.
///
/// Its decompressor is picked by a file's first bytes, which here are a skippable frame's, and it
/// has to go on past the first zstd frame: `md.toml` is alone in the last one.
pub(super) async fn add_unpacks_results_whole(green: &mut Green) -> Result<()> {
    let nonce = ContextDir::nonce()?; // Never cached
    let big = (0..5 * HELD_BACK).map(|i| (i * i % 251) as u8).collect::<Vec<_>>(); // Many blocks
    let out = format!("out of {nonce}\n").into_bytes();
    let md = format!("# {nonce}\n");

    let mut tar = TarBuilder::new(vec![]);
    for (fname, data) in [(STDOUT, &out), ("big", &big)] {
        tar.append(&header_for(fname, data.len())?, data.as_slice()).await?;
    }
    tar.finish().await?;
    let tar = tar.into_inner().await?;

    let ctx = ContextDir::new("doctor-result")?;
    let fname = "result.tar.zst";
    let dst = ctx.0.join(fname);
    let compressing = Compressing::start(dst.clone(), fs().atomic_writer(&dst, TAR_MODE)?);
    let mut tee = Tee::new(tar.as_slice(), Some(compressing));
    let _ = copy(&mut tee, &mut sink()).await?;
    let result = tee.into_result(tar.len() as u64 - 2 * TAR_BLOCK)?.expect("PROOF: compressing");
    // Of no recipe: it's never reused
    ensure!(result.finalize(&md, [0; 32]).await?.is_some(), "{dst} exists already");

    let add = format!("FROM scratch AS out-{OURS}\nADD --link --unpack {fname} /\n");
    let tarball = build_in(green, &ours(green, &add), &Stage::output(OURS.into()), &ctx.0).await?;
    let mut unpacked = exported(&tarball, true).await?;
    for (fname, data) in [(STDOUT, out), ("big", big), (MD_TOML, md.into_bytes())] {
        let got = unpacked.remove(fname);
        ensure!(got.is_some(), "{fname} wasn't unpacked, others were: {:?}", unpacked.keys());
        ensure!(got == Some((SOURCE_DATE_EPOCH, data)), "{fname} was unpacked with other contents");
    }
    ensure!(unpacked.is_empty(), "also unpacked: {:?}", unpacked.keys());
    Ok(())
}
