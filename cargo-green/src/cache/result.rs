//! Build results are the artifacts of the runner's `rustc` (and build scripts) invocations:
//! the tarball BuildKit's tar exporter produced, with our `md.toml` appended to it.
//!
//! Stored compressed, as two zstd frames: the exporter's entries, then ours with the end of the
//! archive. Their head says where that last one starts: an `md.toml` reads without the rest.

use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, ready},
    time::Duration,
};

use anyhow::{Result, anyhow, bail};
use async_tar::{Archive as TarArchive, Entry as TarEntry, EntryType, Header};
use camino::{Utf8Path, Utf8PathBuf};
use log::{debug, info, warn};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf, copy, sink};
use tokio_stream::StreamExt;

use crate::{
    build::{SOURCE_DATE_EPOCH, STDCOD, STDERR, STDOUT},
    cache::{
        compressing::{Compressing, HELD_BACK, decompress, head::Head},
        oci::Layer,
    },
    dirs::Dirs,
    md::Md,
    stage::Stage,
    sys::{Fs, Reader, Stamp, TAR_BLOCK, TAR_MODE, fs},
};

/// Results' own entry, appended last.
///
/// Can't clash with what the tar exporter produces: the stdio files and the out dir.
pub(crate) const MD_TOML: &str = "md.toml";

/// How much of a recipe's digest goes in its results' names: plenty to tell one crate's apart
const RECIPE_IN_NAME: usize = 16;

impl Dirs {
    /// Where that stage's result of that recipe (see `Md::recipe`) goes, eg.
    /// `eb/out-eb09e02c579e5fe1-0123456789abcdef.tar.zst`: one per recipe, as cargo's hash
    /// knows nothing of how we build.
    #[must_use]
    pub(crate) fn result_of(&self, target: &Stage, recipe: &str) -> Utf8PathBuf {
        self.results.join(format!("{}.tar.zst", self.named(target, recipe)))
    }

    /// What building that result cost: kept out of it for its bytes not to vary.
    #[must_use]
    pub(crate) fn stats_of(&self, target: &Stage, recipe: &str) -> Utf8PathBuf {
        self.stats.join(format!("{}.toml", self.named(target, recipe)))
    }

    /// The file [`Self::stats_of`] gives, from the one [`Self::result_of`] does
    #[must_use]
    pub(crate) fn stats_of_result(&self, result: &Utf8Path) -> Option<Utf8PathBuf> {
        let bucketed =
            result.strip_prefix(&self.results).ok()?.as_str().strip_suffix(".tar.zst")?;
        Some(self.stats.join(format!("{bucketed}.toml")))
    }

    /// That stage's results, of any recipe, latest built or reused first
    #[must_use]
    pub(crate) fn results_of(&self, target: &Stage) -> Vec<Utf8PathBuf> {
        let prefix = self.results.join(format!("{}-", target.bucketed()));
        let Some(bucket) = prefix.parent() else { return vec![] };
        let Ok(files) = fs().read_dir(bucket) else { return vec![] };
        let ext = format!("{}.tar.zst", self.results_suffix.as_deref().unwrap_or_default());
        let ours = |f: &Utf8PathBuf| {
            let recipe =
                f.as_str().strip_prefix(prefix.as_str()).and_then(|f| f.strip_suffix(&ext));
            recipe.is_some_and(|recipe| !recipe.contains('.')) // Not another runner's
        };
        let mut results: Vec<_> = (files.into_iter())
            .filter(ours)
            .map(|f| (fs().stamp(&f).ok().map(|stamp| stamp.modified), f))
            .collect();
        results.sort_by(|(a, x), (b, y)| b.cmp(a).then(x.cmp(y)));
        results.into_iter().map(|(_, f)| f).collect()
    }

    /// `<bucket>/<stage>-<recipe><results_suffix>`
    fn named(&self, target: &Stage, recipe: &str) -> String {
        let recipe = recipe.get(..RECIPE_IN_NAME).unwrap_or(recipe);
        let suffix = self.results_suffix.as_deref().unwrap_or_default();
        format!("{}-{recipe}{suffix}", target.bucketed())
    }
}

/// Where to pipe the tarball to, unless the result is stored already
pub(crate) fn new_result(dst: Utf8PathBuf) -> Result<Option<Compressing>> {
    if fs().exists(&dst) {
        // Reading all of it would take too long here. Its head tells what isn't a result, or
        // is one from another version: these would otherwise stay there, never reused.
        if !has_bad_head(&dst) {
            still_wanted(&dst);
            return Ok(None);
        }
        warn!("replacing unusable result {dst}");
        fs().remove_file(&dst).map_err(|e| anyhow!("Failed removing {dst}: {e}"))?;
    }
    // NOTE: TOCTOU on dst is okay as long as writing it is atomic
    if let Some(bucket) = dst.parent() {
        fs().create_dir_all(bucket).map_err(|e| anyhow!("Failed to `mkdir -p {bucket}`: {e}"))?;
    }
    let zst = fs()
        .atomic_writer(&dst, TAR_MODE)
        .map_err(|e| anyhow!("Failed opening (Watomic) result {dst}: {e}"))?;
    Ok(Some(Compressing::start(dst, zst)))
}

/// Compresses what's read through it, if it can: not being able to store a result doesn't fail a
/// build.
pub(crate) struct Tee<R> {
    inner: R,
    compressing: Option<Compressing>,
    count: u64,
}

impl<R> Tee<R> {
    #[must_use]
    pub(crate) fn new(inner: R, compressing: Option<Compressing>) -> Self {
        Self { inner, compressing, count: 0 }
    }

    /// How many bytes went through
    #[must_use]
    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    /// Fails if more follows the entries than compression holds back: no result could be made of
    /// such a tarball. Better to stop (and be told about it) than to silently never store any.
    pub(crate) fn ensure_short_tail(&self, entries_end: u64) -> Result<()> {
        let tail = self.count.saturating_sub(entries_end);
        if tail > HELD_BACK as u64 {
            bail!(
                "BUG: {tail}B follow the tarball's entries (max: {HELD_BACK}B): please report this"
            )
        }
        Ok(())
    }

    /// Given where entries end: where the end-of-archive marker starts, and where ours goes.
    /// [`Self::ensure_short_tail`] first.
    pub(crate) fn into_result(self, entries_end: u64) -> Result<Option<ResultWriter>> {
        let Some(mut compressing) = self.compressing else { return Ok(None) };
        if entries_end == 0 || self.count < entries_end + 2 * TAR_BLOCK {
            bail!("Truncated tarball: {}B, entries end at {entries_end}B", self.count)
        }
        if !compressing.cut_at(entries_end) {
            bail!("BUG: unable to cut compression at {entries_end}B, where entries end")
        }
        Ok(Some(ResultWriter { compressing }))
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Tee<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        // Room first: what gets read can't be given back
        if let Some(compressing) = &mut me.compressing {
            ready!(compressing.poll_reserve(cx));
        }
        let before = buf.filled().len();
        let polled = Pin::new(&mut me.inner).poll_read(cx, buf);
        let read = &buf.filled()[before..];
        me.count += read.len() as u64;
        if let Some(compressing) = &mut me.compressing {
            compressing.push(read);
        }
        polled
    }
}

/// The most a tar header's own (11 octal digits) size field holds: 8GiB - 1.
/// Anything bigger comes with a PAX `size` record, or in GNU's base-256.
const MAX_HEADER_SIZE: u64 = 0o77_777_777_777;

/// Where this entry ends: where the next one, or the end-of-archive marker, starts.
///
/// Fails on entries of 8GiB and more: the exporter has no reason to write any, and these have
/// their size in PAX records, which these positions don't account for.
/// Better to stop (and be told about it) than to produce a corrupted result.
pub(crate) async fn entry_end<R: AsyncRead + Unpin>(
    f: &mut TarEntry<TarArchive<R>>,
) -> Result<u64> {
    let name = f.path().map_err(|e| anyhow!("Bad name in tarball: {e}"))?;
    let name = name.to_string_lossy().to_string();

    let records = f.pax_extensions().await;
    let records = records.map_err(|e| anyhow!("Failed reading PAX records of {name}: {e}"))?;
    if let Some(records) = records
        && records
            .into_iter()
            .filter_map(std::result::Result::ok)
            .find(|r| r.key_bytes() == b"size")
            .is_some()
    {
        bail!(
            "BUG: entry {name} overrides its size through an unsupported PAX record: please report this"
        )
    }

    let size = f.header().entry_size();
    let size = size.map_err(|e| anyhow!("Failed reading the size of {name}: {e}"))?;
    if size >= MAX_HEADER_SIZE {
        bail!("BUG: entry {name} is of >=8GiB ({size}B): please report this")
    }

    // NOTE: an entry's PAX or GNU long name headers come before its own: they're counted in
    Ok(f.raw_file_position() + size.next_multiple_of(TAR_BLOCK))
}

/// The tar exporter's tarball, compressed straight to disk up to its end-of-archive marker, then
/// completed with our entry.
///
/// Results are bit-reproducible, as is the tarball they start from
/// (see `doctor::tar_exporter_writes_deterministic_tarballs`)
/// given Md's contents are:
/// * our entry's header is all fixed (see [`header_for`]): GNU format, path, size, mode,
///   uid & gid, empty user & group names, mtime `$SOURCE_DATE_EPOCH`, no PAX records
/// * `md.toml` serializes an Md made of ordered items
/// * padding and the end-of-archive marker are zeros
/// * compression is ruzstd's, at a fixed level, without checksum nor dictionary:
///   a zstd frame holds neither names nor timestamps
pub(crate) struct ResultWriter {
    compressing: Compressing,
}

impl ResultWriter {
    /// No-op when another build already stored the result.
    ///
    /// Its head says which `recipe` built it: the one `md_ser` has.
    ///
    /// Returns what was written, once the tarball wrote successfully.
    pub(crate) async fn finalize(self, md_ser: &str, recipe: [u8; 32]) -> Result<Option<Layer>> {
        let Self { compressing } = self;
        let dst = compressing.dst().to_owned();

        macro_rules! check {
            () => {{
                if fs().exists(&dst) {
                    debug!("{dst} already exists, dropping work");
                    return Ok(None);
                }
            }};
        }

        check!();
        let header = header_for(MD_TOML, md_ser.len())?;
        let mut ours = header.as_bytes().to_vec();
        ours.extend_from_slice(md_ser.as_bytes());
        // Pad our entry, then end the archive with two zeroed blocks
        let block = TAR_BLOCK as usize;
        ours.resize(ours.len().next_multiple_of(block) + 2 * block, 0);

        info!("compressing the rest of result");
        let zst = compressing.finish(ours, recipe).await?;

        check!();
        info!("writing result to {dst}");
        if let Err(e) = zst.commit() {
            bail!("Failed writing result {dst}: {e}")
        }

        // Its digest covers its head, which is written last over its start: read it back whole
        let errf = |e: io::Error| anyhow!("Failed reading back result {dst}: {e}");
        let zst = fs().open(&dst).map_err(errf)?;
        Ok(Some(Layer::of_stored(dst.clone(), zst).map_err(errf)?))
    }
}

/// Sync IO on async's side: it blocks, as all of what handles results does. Decompresses on the
/// go for TAR parsers, and writes what they extract.
pub(crate) struct Blocking<T>(pub(crate) T);

impl<R: Read + Unpin> AsyncRead for Blocking<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let n = self.get_mut().0.read(buf.initialize_unfilled())?;
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl<W: Write + Unpin> AsyncWrite for Blocking<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.get_mut().0.write(buf))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.get_mut().0.flush())
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// Reads a result as it decompresses: the tar exporter's tarball, with [`MD_TOML`] last.
///
/// Held to its [`Head`]: reading it to its end checks it all.
pub(crate) fn stream(src: &Utf8Path) -> Result<(Head, impl AsyncRead + Unpin + Send + use<>)> {
    let mut zst = fs().open(src).map_err(|e| anyhow!("Failed reading tarball {src}: {e}"))?;
    let head = Head::read(&mut zst).map_err(|e| anyhow!("Failed reading {src}: {e}"))?;
    let tar = decompress(zst).map_err(|e| anyhow!("Failed decoding {src}: {e}"))?;
    let tar = Blocking(head.checking(tar));
    Ok((head, tar))
}

/// Reads the [`MD_TOML`] of the result at `src` alone (see [`md_of`])
pub(crate) fn md_alone(src: &Utf8Path) -> Result<String> {
    let mut zst = fs().open(src).map_err(|e| anyhow!("Failed reading tarball {src}: {e}"))?;
    let head = Head::read(&mut zst).map_err(|e| anyhow!("Failed reading {src}: {e}"))?;
    md_of(&head, &mut zst)
}

/// Reads a result's [`MD_TOML`] alone, without decompressing the rest: from its own frame, checked
/// against its own digest and size.
fn md_of(head: &Head, zst: &mut impl Reader) -> Result<String> {
    let _ = zst.seek(SeekFrom::Start(head.md_at))?;
    let mut ours = vec![];
    let _ = head
        .checking_md(decompress(zst)?)
        .read_to_end(&mut ours)
        .map_err(|e| anyhow!("Bad {MD_TOML} frame: {e}"))?;
    let Some((header, rest)) = ours.split_at_checked(TAR_BLOCK as usize) else {
        bail!("Truncated {MD_TOML}")
    };
    let header = Header::from_byte_slice(header);
    if header.path()?.to_str() != Some(MD_TOML) {
        bail!("Last frame isn't {MD_TOML}'s")
    }
    let Some(md) = rest.get(..usize::try_from(header.entry_size()?)?) else {
        bail!("Truncated {MD_TOML}")
    };
    Ok(str::from_utf8(md)?.to_owned())
}

/// Which entries were met in a tarball, to tell results from anything else found in their dir
#[derive(Default)]
pub(crate) struct Seen {
    has_stdio: bool,
    last: Utf8PathBuf,
}

impl Seen {
    pub(crate) fn entry(&mut self, name: &Utf8Path) {
        name.clone_into(&mut self.last);
        self.has_stdio |= matches!(name.as_str(), STDCOD | STDOUT | STDERR);
    }

    /// What every RUN writes is there, and our entry is last
    pub(crate) fn ensure_sound(&self) -> Result<()> {
        if !self.has_stdio {
            bail!("Missing stdio entries")
        }
        if self.last != MD_TOML {
            bail!("Last entry isn't {MD_TOML}: {:?}", self.last)
        }
        Ok(())
    }
}

/// Fails on results that wouldn't get reused: reads all of one, extracting nothing.
/// Also when its [`MD_TOML`] doesn't read alone.
pub(crate) async fn ensure_usable(mut zst: impl Reader + Unpin) -> Result<()> {
    let head = Head::read(&mut zst)?;
    let start = zst.stream_position()?;
    let alone = md_of(&head, &mut zst)?;
    let md = alone.parse::<Md>().map_err(|e| anyhow!("Unreadable {MD_TOML}: {}", e.message()))?;
    if md.recipe_sha256() != Some(head.recipe) {
        bail!("{MD_TOML} isn't of the recipe its head says")
    }

    let _ = zst.seek(SeekFrom::Start(start))?;
    let mut tar = Blocking(head.checking(decompress(zst)?));
    let (mut seen, mut md) = (Seen::default(), String::new());
    let mut entries = TarArchive::new(&mut tar).entries()?;
    while let Some(entry) = entries.next().await {
        let mut f = entry?;
        if let Some(field) = unexpected_header_field(f.header()) {
            bail!("Unexpected {field} in an entry's header")
        }
        let name = Utf8PathBuf::from(f.path()?.to_string_lossy().into_owned());
        seen.entry(&name);
        if name == MD_TOML {
            let _ = f.read_to_string(&mut md).await?;
        }
    }
    drop(entries);
    seen.ensure_sound()?;
    // The end of the archive: reaching it checks all of the tarball against its head
    let _ = copy(&mut tar, &mut sink()).await?;
    if md != alone {
        bail!("{MD_TOML} isn't the same when read alone")
    }
    Ok(())
}

/// How often a result gets touched, at most: builds come across hundreds.
const TOUCHED_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Keeps that result from being taken for an unused one (see [`Dirs::upkeep`]).
pub(crate) fn still_wanted(src: &Utf8Path) {
    let lately = |stamp: Stamp| stamp.modified.elapsed().is_ok_and(|ago| ago < TOUCHED_EVERY);
    if !fs().stamp(src).is_ok_and(lately)
        && let Err(e) = fs().touch(src)
    {
        debug!("could not touch {src}: {e}"); // Someone else's, or read-only
    }
}

fn has_bad_head(src: &Utf8Path) -> bool {
    let stop = AtomicBool::new(false);
    let Ok(zst) = fs().open(src) else { return false };
    let mut zst = Watched::new(zst, &stop);
    Head::read(&mut zst).is_err() && !zst.gave_up
}

/// What came out of checking a stored result
#[derive(Debug)]
pub(crate) enum Checked {
    Usable,
    /// Bad, and removed
    Discarded,
    /// Could not be read (or not to its end), or removed: that says nothing of it
    Unknown,
}

/// Removes a result that wouldn't get reused (see [`ensure_usable`]), for a good one to take its
/// place. Also returns how many bytes of it got read. Gives up once told to `stop`.
pub(crate) async fn discard_if_bad(
    fs: &dyn Fs,
    src: &Utf8Path,
    stop: &AtomicBool,
) -> (Checked, u64) {
    let (Ok(stamp), Ok(zst)) = (fs.stamp(src), fs.open(src)) else { return (Checked::Unknown, 0) };
    let mut zst = Watched::new(zst, stop);
    let usable = ensure_usable(&mut zst).await;
    let Watched { gave_up, read, .. } = zst;
    let checked = match usable {
        Ok(()) => Checked::Usable,
        Err(_) if gave_up => Checked::Unknown,
        Err(e) => match remove_same(fs, src, stamp) {
            Ok(()) => {
                warn!("discarded bad result {src}: {e}");
                Checked::Discarded
            }
            Err(failed) => {
                warn!("could not discard bad result {src} ({e}): {failed}");
                Checked::Unknown
            }
        },
    };
    (checked, read)
}

/// Removes that file unless it's another by now: some other build may have just replaced it.
/// Still racy, though barely: losing a good result only costs building it again.
pub(crate) fn remove_same(fs: &dyn Fs, path: &Utf8Path, stamp: Stamp) -> io::Result<()> {
    if fs.stamp(path)? != stamp {
        return Err(io::Error::other("changed in the meantime"));
    }
    fs.remove_file(path)
}

/// Tells what's wrong with a file from what's wrong with reading it: a failing disk, say, or being
/// told to stop.
struct Watched<'a> {
    zst: Box<dyn Reader>,
    stop: &'a AtomicBool,
    read: u64,
    gave_up: bool,
}

impl<'a> Watched<'a> {
    fn new(zst: Box<dyn Reader>, stop: &'a AtomicBool) -> Self {
        Self { zst, stop, read: 0, gave_up: false }
    }
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = if self.stop.load(Ordering::Relaxed) {
            Err(io::Error::other("told to stop"))
        } else {
            self.zst.read(buf)
        };
        match read {
            Ok(n) => self.read += n as u64,
            Err(_) => self.gave_up = true,
        }
        read
    }
}

impl Seek for Watched<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.zst.seek(pos)
    }
}

pub(crate) fn header_for(fname: &str, len: usize) -> Result<Header> {
    let mut header = Header::new_gnu();
    header.set_path(fname).map_err(|e| anyhow!("Failed setting {fname} path: {e}"))?;
    match u64::try_from(len) {
        Ok(n) if n < MAX_HEADER_SIZE => header.set_size(n),
        _ => bail!("BUG: tarball too big: {len}B (>={MAX_HEADER_SIZE})"),
    }
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(SOURCE_DATE_EPOCH);
    header.set_username("").map_err(|e| anyhow!("Failed setting {fname} username: {e}"))?;
    header.set_groupname("").map_err(|e| anyhow!("Failed setting {fname} groupname: {e}"))?;
    header.set_entry_type(EntryType::Regular);
    header.set_device_major(0).map_err(|e| anyhow!("Failed setting {fname} devmaj: {e}"))?;
    header.set_device_minor(0).map_err(|e| anyhow!("Failed setting {fname} devmin: {e}"))?;
    header.set_mode(TAR_MODE);
    header.set_cksum();
    assert_tarball_header(&header);
    Ok(header)
}

fn assert_tarball_header(header: &Header) {
    if let Some(field) = unexpected_header_field(header) {
        panic!("Unexpected {field} in tar header: {header:?}")
    }
}

/// Which field of this header isn't what the tar exporter (given our global `ARG`) and we write
#[must_use]
pub(crate) fn unexpected_header_field(header: &Header) -> Option<&'static str> {
    [
        ("uid", header.uid().ok() == Some(0)),
        ("gid", header.gid().ok() == Some(0)),
        ("mtime", header.mtime().ok() == Some(SOURCE_DATE_EPOCH)),
        ("username", header.username() == Ok(Some(""))),
        ("groupname", header.groupname() == Ok(Some(""))),
        ("device major", header.device_major().ok() == Some(Some(0))),
        ("device minor", header.device_minor().ok() == Some(Some(0))),
    ]
    .into_iter()
    .find_map(|(field, expected)| (!expected).then_some(field))
}

#[cfg(test)]
pub(crate) use are_ya_winning::stored_for_tests;

#[cfg(test)]
mod are_ya_winning {
    use std::{
        io::{Cursor, Read},
        sync::atomic::AtomicBool,
    };

    use anyhow::{Result, anyhow};
    use async_tar::{Archive as TarArchive, Builder as TarBuilder, EntryType, Header};
    use camino::{Utf8Path, Utf8PathBuf};
    use ruzstd::encoding::compress_to_vec;
    use tokio::io::{AsyncReadExt, copy, sink};
    use tokio_stream::StreamExt;

    use super::{
        Checked, HELD_BACK, Head, MAX_HEADER_SIZE, MD_TOML, ResultWriter, TOUCHED_EVERY, Tee,
        assert_tarball_header, decompress, discard_if_bad, ensure_usable, entry_end, header_for,
        new_result, remove_same, stream,
    };
    use crate::{
        cache::compressing::{Compressing, LEVEL, compress, head, tests::Broken},
        dirs::Dirs,
        ext::sha256_hex,
        green::Green,
        md::{Md, MdId},
        stage::Stage,
        sys::{Fs, Sys, TAR_BLOCK, fake::FakeFs, fs},
    };

    const MARKER: usize = 2 * TAR_BLOCK as usize;

    /// What results get named after
    const RECIPE: &str = "c0ffee";

    /// As the tar exporter writes them: entries, then two zeroed blocks (no further padding)
    async fn exported() -> Result<Vec<u8>> {
        let mut exported = TarBuilder::new(vec![]);
        for (fname, data) in [("1", "out"), ("deps/libfoo-3333333333333333.rmeta", "rmeta")] {
            exported.append(&header_for(fname, data.len())?, data.as_bytes()).await?;
        }
        exported.finish().await?;
        Ok(exported.into_inner().await?)
    }

    async fn compressed_at(dst: &str, exported: &[u8]) -> Result<ResultWriter> {
        let zst = fs().atomic_writer(dst.into(), 0o644)?;
        let compressing = Compressing::start(dst.into(), zst);
        let mut tee = Tee::new(exported, Some(compressing));
        let _ = copy(&mut tee, &mut sink()).await?;
        Ok(tee.into_result((exported.len() - MARKER) as u64)?.expect("compressing"))
    }

    /// A result's file for that tarball, whose entries but ours end `at`: its head, then the
    /// entries compressed, then ours and the end of the archive, compressed apart.
    fn stored_as(tar: &[u8], at: usize) -> Vec<u8> {
        let entries = compress_to_vec(&tar[..at], LEVEL);
        let md_at = (head::LEN + entries.len()) as u64;
        let Head { md_sha256, md_size, .. } = Head::of(&tar[at..]);
        let mut zst = Head { md_at, md_sha256, md_size, ..Head::of(tar) }.frame();
        zst.extend_from_slice(&entries);
        zst.extend_from_slice(&compress_to_vec(&tar[at..], LEVEL));
        zst
    }

    /// A result as builds write them
    pub(crate) async fn stored_for_tests(dst: &str) -> Result<Vec<u8>> {
        let mut md = Md::from(MdId::from("3333333333333333"));
        md.set_recipe(&Green::default(), &[]);
        let recipe = md.recipe_sha256().expect("set");
        let md = toml::to_string(&md)?;
        let _ = compressed_at(dst, &exported().await?).await?.finalize(&md, recipe).await?;
        stored(dst.into())
    }

    #[tokio::test]
    async fn usable_results_read_whole_and_their_md_alone() -> Result<()> {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let good = stored_for_tests("/results/out.tar.zst").await?;
        ensure_usable(Cursor::new(good.clone())).await?;

        let head = Head::read(&mut good.as_slice())?;
        let with = |head: Head| {
            let mut zst = head.frame();
            zst.extend_from_slice(&good[head::LEN..]);
            zst
        };
        for (bad, why) in [
            (b"nonsense".to_vec(), "Bad head: none"),
            (with(Head { md_sha256: [0; 32], ..head.clone() }), "Bad md.toml frame: sha256:"),
            (with(Head { md_size: head.md_size - 1, ..head.clone() }), "Bad md.toml frame: more"),
            (with(Head { md_size: head.md_size + 1, ..head.clone() }), "Bad md.toml frame: "),
            (with(Head { md_at: head::LEN as u64, ..head.clone() }), "Bad md.toml frame: more"),
            (with(Head { sha256: [0; 32], ..head.clone() }), "not the sha256:0000"),
            (with(Head { recipe: [0; 32], ..head.clone() }), "isn't of the recipe its head says"),
        ] {
            let e = ensure_usable(Cursor::new(bad)).await.expect_err(why).to_string();
            assert!(e.contains(why), "{why:?} not in {e:?}");
        }

        // Wherever a byte goes bad, be it only in what's read alone. Few don't matter, such as the
        // size of zstd's window: these decompress to the same.
        let unpacked = |zst: &[u8]| -> Result<Vec<u8>> {
            let mut tar = vec![];
            let _ = Read::read_to_end(&mut decompress(&zst[head::LEN..])?, &mut tar)?;
            Ok(tar)
        };
        let tar = unpacked(&good)?;
        let mut harmless = 0;
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            if ensure_usable(Cursor::new(bad.clone())).await.is_ok() {
                assert_eq!(unpacked(&bad)?, tar, "byte {at} went unseen");
                harmless += 1;
            }
        }
        assert!(harmless * 10 < good.len(), "{harmless} of {} bytes", good.len());
        Ok(())
    }

    /// Reads a result: the tar exporter's tarball, with [`MD_TOML`] last.
    fn read(src: &Utf8Path) -> Result<Vec<u8>> {
        let stored = stored(src)?;
        let mut zst = stored.as_slice();
        let head = Head::read(&mut zst)?;
        let mut buf = vec![];
        let _ = head.checking(decompress(zst)?).read_to_end(&mut buf)?;
        Ok(buf)
    }

    fn stored(src: &Utf8Path) -> Result<Vec<u8>> {
        let mut zst = vec![];
        let _ = fs().open(src)?.read_to_end(&mut zst)?;
        Ok(zst)
    }

    /// Extracts the named entries of a result in one pass, in the order asked, each empty when absent.
    async fn extract<const N: usize>(src: &Utf8Path, fnames: [&str; N]) -> Result<[Vec<u8>; N]> {
        let tar = read(src)?;

        let mut inners = [const { Vec::new() }; N];
        let ar = TarArchive::new(tar.as_slice());
        let mut entries = ar.entries().map_err(|e| anyhow!("Failed reading {src}: {e}"))?;
        while let Some(entry) = entries.next().await {
            let mut f = entry.map_err(|e| anyhow!("Failed streaming tarball {src}: {e}"))?;
            let name = f
                .path()
                .map_err(|e| anyhow!("Failed decoding {src} entry name: {e}"))?
                .to_string_lossy()
                .to_string();
            let Some(at) = fnames.iter().position(|fname| *fname == name) else { continue };
            let _ = f
                .read_to_end(&mut inners[at])
                .await
                .map_err(|e| anyhow!("Failed extracting {name} from {src}: {e}"))?;
        }
        Ok(inners)
    }

    async fn end_of_first_entry(tar: Vec<u8>) -> Result<u64> {
        let ar = TarArchive::new(tar.as_slice());
        let mut entries = ar.entries()?;
        let mut f = entries.next().await.expect("an entry")?;
        entry_end(&mut f).await
    }

    #[tokio::test]
    async fn entries_end_after_their_padding() -> Result<()> {
        let mut w = TarBuilder::new(vec![]);
        w.append(&header_for("a", 3)?, &[1u8, 2, 3][..]).await?;
        assert_eq!(end_of_first_entry(w.into_inner().await?).await?, 2 * TAR_BLOCK);
        Ok(())
    }

    #[tokio::test]
    async fn entries_of_8gib_and_more_are_refused_with_a_pax_size_record() -> Result<()> {
        let records = b"20 size=99999999999\n";
        let mut pax = Header::new_gnu();
        pax.set_path("pax")?;
        pax.set_entry_type(EntryType::XHeader);
        pax.set_size(records.len() as u64);
        pax.set_cksum();

        let mut w = TarBuilder::new(vec![]);
        w.append(&pax, &records[..]).await?;
        w.append(&header_for("big", 3)?, &[1u8, 2, 3][..]).await?;
        let err = end_of_first_entry(w.into_inner().await?).await.unwrap_err();
        assert!(err.to_string().starts_with("BUG: "), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn entries_of_8gib_and_more_are_refused_with_a_big_header_size() -> Result<()> {
        let mut header = header_for("big", 3)?;
        header.set_size(MAX_HEADER_SIZE);
        header.set_cksum();
        let mut tar = header.as_bytes().to_vec();
        tar.extend([0; 512]);
        let err = end_of_first_entry(tar).await.unwrap_err();
        assert!(err.to_string().starts_with("BUG: "), "{err}");
        Ok(())
    }

    #[test]
    fn we_never_write_entries_of_8gib_and_more() {
        let err = header_for("big", usize::try_from(MAX_HEADER_SIZE).unwrap()).unwrap_err();
        assert!(err.to_string().starts_with("BUG: "), "{err}");
    }

    #[tokio::test]
    async fn roundtripping() -> Result<()> {
        let mut w = TarBuilder::new(vec![]);

        let some_data = vec![10, 10, 10];
        let header = header_for("some.file", some_data.len())?;
        w.append(&header, some_data.as_slice()).await?;

        let tar = w.into_inner().await?;
        let mut zst = vec![];
        compress(tar.as_slice(), &mut zst)?;
        assert_eq!(zst[..4], [0x28, 0xb5, 0x2f, 0xfd]); // zstd's magic number
        assert_eq!(zst, compress_to_vec(tar.as_slice(), LEVEL));
        let mut buf = vec![];
        let _ = Read::read_to_end(&mut decompress(zst.as_slice())?, &mut buf)?;
        let r = TarArchive::new(buf.as_slice());

        let mut entries = r.entries()?;
        let entry = entries.next().await.expect("we wrote 1 entry");
        let mut entry = entry?;
        let header_bis = entry.header();
        assert_tarball_header(header_bis);

        assert_eq!(header.as_bytes(), header_bis.as_bytes());
        assert_eq!(header.path().ok(), header_bis.path().ok());
        assert_eq!(header.link_name().ok(), header_bis.link_name().ok());
        assert_eq!(header.entry_size().ok(), header_bis.entry_size().ok());
        assert_eq!(header.size().ok(), header_bis.size().ok());
        assert_eq!(entry.header().entry_size().unwrap(), header.entry_size().unwrap());

        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).await?;
        assert_eq!(buf, some_data);

        Ok(())
    }

    #[tokio::test]
    async fn writing_results_is_bit_reproducible() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });

        let exported = exported().await?;
        let mut written = vec![];
        for dst in ["/a/out-3333333333333333.tar.zst", "/b/out-3333333333333333.tar.zst"] {
            let written_by = compressed_at(dst, &exported).await?;
            let layer = written_by.finalize("stamp = 3\n", [0; 32]).await?.expect("written");
            let zst = stored(dst.into())?;
            // Hashed as written, as if read back
            assert_eq!(layer.size, zst.len() as u64);
            assert_eq!(layer.digest, sha256_hex(&zst));
            let mut tar = vec![];
            let _ = Read::read_to_end(&mut decompress(&zst[head::LEN..])?, &mut tar)?;
            assert_eq!(layer.diff_id, sha256_hex(&tar));
            written.push(zst);
        }
        assert_eq!(written[0], written[1]);

        // As if all of it were at hand: however it's read, compression gives the same bytes
        let mut whole = exported[..exported.len() - MARKER].to_vec();
        whole.extend_from_slice(header_for(MD_TOML, "stamp = 3\n".len())?.as_bytes());
        whole.extend_from_slice(b"stamp = 3\n");
        whole.resize(whole.len().next_multiple_of(TAR_BLOCK as usize) + MARKER, 0);
        assert_eq!(written[0], stored_as(&whole, exported.len() - MARKER));

        // Ours reads on its own
        let at = usize::try_from(Head::read(&mut written[0].as_slice())?.md_at)?;
        let mut ours = vec![];
        let _ = decompress(&written[0][at..])?.read_to_end(&mut ours)?;
        assert_eq!(ours, whole[exported.len() - MARKER..]);

        // Each header, ours included, is as results' must be
        let tar = read("/a/out-3333333333333333.tar.zst".into())?;
        let ar = TarArchive::new(tar.as_slice());
        let mut entries = ar.entries()?;
        let mut names = vec![];
        while let Some(entry) = entries.next().await {
            let f = entry?;
            assert_tarball_header(f.header());
            assert!(f.header().as_gnu().is_some() || f.header().as_ustar().is_some());
            names.push(f.path()?.to_string_lossy().into_owned());
        }
        assert_eq!(names, ["1", "deps/libfoo-3333333333333333.rmeta", MD_TOML]);
        Ok(())
    }

    #[tokio::test]
    async fn not_being_able_to_write_only_loses_the_result() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let exported = exported().await?;
        let end = (exported.len() - MARKER) as u64;

        fakefs.readonly("/ro");
        let dirs = Dirs { results: "/ro".into(), ..Dirs::faked() };
        let target = Stage::new("out-3333333333333333");
        assert!(new_result(dirs.result_of(&target, RECIPE)).is_err(), "read-only");

        let compressing = Compressing::start("/results/out.tar.zst".into(), Box::new(Broken));
        let mut tee = Tee::new(exported.as_slice(), Some(compressing));
        let mut read = vec![];
        let _ = tee.read_to_end(&mut read).await?;
        assert_eq!(read, exported, "reading through is unaffected");
        let result = tee.into_result(end)?.expect("compressing");
        let e = result.finalize("stamp = 3", [0; 32]).await.unwrap_err().to_string();
        assert!(e.contains("Failed compressing"), "{e}");
        Ok(())
    }

    #[tokio::test]
    async fn only_results_of_ours_are_not_stored_again() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let (dirs, target) = (Dirs::faked(), Stage::new("out-3333333333333333"));
        let dst = dirs.result_of(&target, RECIPE);
        assert_eq!(dirs.stats_of_result(&dst), Some(dirs.stats_of(&target, RECIPE)));

        assert!(new_result(dst.clone())?.is_some(), "none there");
        fakefs.file(&dst, "written by an earlier version");
        assert!(new_result(dst.clone())?.is_some(), "would never get reused");
        assert!(!fakefs.exists(&dst));

        let _ = stored_for_tests(dst.as_str()).await?;
        for (age, touched) in [(TOUCHED_EVERY / 2, false), (TOUCHED_EVERY * 2, true)] {
            fakefs.age(&dst, age);
            let stamp = fakefs.stamp(&dst)?;
            assert!(new_result(dst.clone())?.is_none());
            assert_eq!(fakefs.stamp(&dst)? != stamp, touched, "{age:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_bad_results_are_discarded() -> Result<()> {
        let fs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fs.clone(), ..Sys::fake() });
        let src = Utf8Path::new("/results/out.tar.zst");
        let (go, stop) = (AtomicBool::new(false), AtomicBool::new(true));

        let good = stored_for_tests(src.as_str()).await?;
        let (checked, read) = discard_if_bad(&*fs, src, &go).await;
        assert!(matches!(checked, Checked::Usable) && read >= good.len() as u64);

        let mut bad = good;
        bad.truncate(bad.len() - 1);
        fs.file(src, &bad);
        assert!(matches!(discard_if_bad(&*fs, src, &stop).await, (Checked::Unknown, 0)));
        assert!(fs.exists(src), "told to stop: it was not read");
        assert!(matches!(discard_if_bad(&*fs, src, &go).await, (Checked::Discarded, _)));
        assert!(!fs.exists(src));
        assert!(matches!(discard_if_bad(&*fs, src, &go).await, (Checked::Unknown, 0)));
        Ok(())
    }

    #[tokio::test]
    async fn only_the_file_looked_at_is_removed() -> Result<()> {
        let fs = FakeFs::new();
        let src = Utf8Path::new("/results/out.tar.zst");
        fs.file(src, "bad");
        let stamp = fs.stamp(src)?;
        fs.file(src, "good");
        assert!(remove_same(&*fs, src, stamp).is_err());
        assert!(fs.exists(src));
        remove_same(&*fs, src, fs.stamp(src)?)?;
        assert!(!fs.exists(src));
        Ok(())
    }

    #[tokio::test]
    async fn tarballs_bigger_than_what_is_held_back() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });

        let data: Vec<u8> = (0..50 * HELD_BACK + 7).map(|i| (i * 31 % 251) as u8).collect();
        let mut tar = TarBuilder::new(vec![]);
        tar.append(&header_for("big", data.len())?, data.as_slice()).await?;
        tar.finish().await?;
        let exported = tar.into_inner().await?;

        let dst = "/results/out.tar.zst";
        let _ = compressed_at(dst, &exported).await?.finalize("stamp = 3", [0; 32]).await?;
        let mut whole = exported[..exported.len() - MARKER].to_vec();
        whole.extend_from_slice(header_for(MD_TOML, "stamp = 3".len())?.as_bytes());
        whole.extend_from_slice(b"stamp = 3");
        whole.resize(whole.len().next_multiple_of(TAR_BLOCK as usize) + MARKER, 0);
        assert_eq!(read(dst.into())?, whole);
        assert_eq!(stored(dst.into())?, stored_as(&whole, exported.len() - MARKER));
        let (_, mut streamed) = stream(dst.into())?;
        let mut all = vec![];
        let _ = streamed.read_to_end(&mut all).await?;
        assert_eq!(all, whole, "streams through both frames, checked against its head");

        // Too much after the entries to hold back
        let mut padded = exported.clone();
        padded.resize(padded.len() + 3 * HELD_BACK, 0);
        let zst = fs().atomic_writer("/results/padded.tar.zst".into(), 0o644)?;
        let compressing = Compressing::start("/results/padded.tar.zst".into(), zst);
        let mut tee = Tee::new(padded.as_slice(), Some(compressing));
        let _ = copy(&mut tee, &mut sink()).await?;
        let end = (exported.len() - MARKER) as u64;
        let e = tee.ensure_short_tail(end).unwrap_err().to_string();
        assert!(e.starts_with("BUG: "), "{e}");
        tee.ensure_short_tail(tee.count() - HELD_BACK as u64)?;
        drop(tee); // Without a result
        assert!(!fs().exists("/results/padded.tar.zst".into()));
        Ok(())
    }

    #[tokio::test]
    async fn extracting_entries_in_one_pass() -> Result<()> {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dst: Utf8PathBuf = "/results/33/out-3333333333333333-c0ffee.tar.zst".into();

        let exported = exported().await?;
        let end = (exported.len() - MARKER) as u64;

        let dirs = Dirs::faked();
        let target = Stage::new("out-3333333333333333");

        // Stops short of the end-of-archive marker
        let mut tee = Tee::new(&exported[..exported.len() - MARKER], new_result(dst.clone())?);
        let _ = copy(&mut tee, &mut sink()).await?;
        let e = tee.into_result(end).err().expect("no marker").to_string();
        assert!(e.contains("Truncated"), "{e}");

        let mut tee = Tee::new(exported.as_slice(), new_result(dst.clone())?);
        let _ = copy(&mut tee, &mut sink()).await?;
        assert_eq!(tee.count(), exported.len() as u64);
        tee.into_result(end)?.expect("not stored yet").finalize("stamp = 3", [0; 32]).await?;
        assert_eq!(fakefs.written(), std::slice::from_ref(&dst), "nothing else gets left behind");

        assert_eq!(dirs.result_of(&target, RECIPE), dst);
        assert!(new_result(dst.clone())?.is_none(), "already stored");
        compressed_at(dst.as_str(), &exported).await?.finalize("not stored", [0; 32]).await?;
        assert_eq!(fakefs.written(), std::slice::from_ref(&dst), "another build already stored it");

        let [md, missing, out] = extract(&dst, [MD_TOML, "nope", "1"]).await?;
        assert_eq!(out, b"out");
        assert_eq!(md, b"stamp = 3");
        assert!(missing.is_empty());

        // The exporter's entries come first, untouched: only its end-of-archive marker moved
        let tar = read(&dst)?;
        let mut streamed = vec![];
        let _ = stream(&dst)?.1.read_to_end(&mut streamed).await?;
        assert_eq!(streamed, tar);
        assert_eq!(tar[..exported.len() - MARKER], exported[..exported.len() - MARKER]);
        assert_eq!(tar[tar.len() - MARKER..], vec![0; MARKER]);
        assert!(tar.len().is_multiple_of(TAR_BLOCK as usize));
        Ok(())
    }

    #[test]
    fn entries_are_bucketed_by_hash() {
        let _guard = Sys::install(Sys { fs: FakeFs::new(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let id = MdId::from("eb09e02c579e5fe1");

        let out = Stage::output(id);
        let recipe = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let (result, stats) = (dirs.result_of(&out, recipe), dirs.stats_of(&out, recipe));
        assert_eq!(result, "/results/eb/out-eb09e02c579e5fe1-0123456789abcdef.tar.zst");
        assert_eq!(stats, "/stats/eb/out-eb09e02c579e5fe1-0123456789abcdef.toml");

        let nix = Dirs { results_suffix: Some(".nix".to_owned()), ..Dirs::faked() };
        let (result, stats) = (nix.result_of(&out, recipe), nix.stats_of(&out, recipe));
        assert_eq!(result, "/results/eb/out-eb09e02c579e5fe1-0123456789abcdef.nix.tar.zst");
        assert_eq!(stats, "/stats/eb/out-eb09e02c579e5fe1-0123456789abcdef.nix.toml");
        assert_eq!(nix.stats_of_result(&result), Some(stats));

        let cache = dirs.new_runner_cache(&Stage::incremental(id)).unwrap();
        assert_eq!(cache.unwrap(), "/buildkit/eb/inc-eb09e02c579e5fe1");
    }

    #[test]
    fn results_of_a_stage_are_listed_latest_first() {
        let fakefs = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });
        let dirs = Dirs::faked();
        let (this, other) =
            (Stage::new("out-3333333333333333"), Stage::new("out-3333333333333334"));

        for (n, recipe) in ["aa", "bb", "cc", "dd", "ee"].into_iter().enumerate() {
            fakefs.file(dirs.result_of(&this, recipe), recipe);
            fakefs.age(dirs.result_of(&this, recipe), TOUCHED_EVERY * (10 - n as u32));
        }
        fakefs.file(dirs.result_of(&other, "aa"), "aa");
        // Reused lately
        fakefs.age(dirs.result_of(&this, "aa"), TOUCHED_EVERY);

        let listed = |stage| dirs.results_of(stage).into_iter().map(|r| fakefs.read(&r));
        let listed: Vec<_> = listed(&this).chain(listed(&other)).flatten().collect();
        assert_eq!(listed, ["aa", "ee", "dd", "cc", "bb", "aa"], "all kept, latest first");
    }

    #[test]
    #[should_panic(expected = "BUG")]
    fn cant_bucket_nonhashed() {
        let _ = Stage::new("short").bucketed();
    }
}
