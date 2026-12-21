//! Memory-only streaming compression

use std::{
    future::poll_fn,
    io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write},
    mem,
    task::{Context, Poll, ready},
};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use ruzstd::{
    decoding::{FrameDecoder, StreamingDecoder},
    encoding::{self, CompressionLevel},
};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{
        mpsc::{Receiver, channel},
        oneshot,
    },
    task::{JoinHandle, spawn_blocking},
};
use tokio_util::sync::PollSender;

use self::head::Head;
use crate::sys::AtomicWriter;

pub(crate) mod head;

/// How much of what's fed is held back from compression, so it can still be cut off: where results'
/// entries end, and ours go, is only known once all of the tarball was read. Far more than the two
/// zeroed blocks the exporter ends with: more than this following the entries is a bug.
///
/// cf [`crate::cache::result::Tee::ensure_short_tail`].
pub(crate) const HELD_BACK: usize = 64 << 10;

/// Bytes on their way to becoming the file at `dst`: compressed on tokio's blocking pool.
pub(crate) struct Compressing {
    dst: Utf8PathBuf,
    chunks: PollSender<Vec<u8>>,
    /// What [`Self::finish`] ends with, compressed in a frame of its own, and the recipe
    tail: oneshot::Sender<(Vec<u8>, [u8; 32])>,
    task: JoinHandle<io::Result<Box<dyn AtomicWriter>>>,
    held: Vec<u8>,
    sent: u64,
}

impl Compressing {
    /// `zst` writes to `dst`
    ///
    /// Panics outside of a tokio runtime.
    #[must_use]
    pub(crate) fn start(dst: Utf8PathBuf, mut zst: Box<dyn AtomicWriter>) -> Self {
        // Bounded: a slow compression slows reading down, instead of filling memory
        let (chunks, received) = channel(16);
        let (tail, tailed) = oneshot::channel::<(Vec<u8>, [u8; 32])>();
        let task = spawn_blocking(move || {
            // Room for what's only known once all was compressed
            zst.write_all(&[0; head::LEN])?;
            let mut raw = Hashing::new(Chunks { received, chunk: Cursor::default() });
            compress(&mut raw, &mut zst)?;

            // The tail gets a frame of its own: it then reads without the rest
            let md_at = zst.stream_position()?;
            let (tail, recipe) = tailed.blocking_recv().map_err(|_| io::Error::other("no tail"))?;
            let (md_sha256, md_size) = (Sha256::digest(&tail).into(), tail.len() as u64);
            let Hashing { hasher, read, .. } = raw;
            let mut raw = Hashing { inner: tail.as_slice(), hasher, read };
            compress(&mut raw, &mut zst)?;

            let Hashing { hasher, read, .. } = raw;
            let _ = zst.seek(SeekFrom::Start(0))?;
            let sha256 = hasher.finalize().into();
            let head = Head { sha256, size: read, md_at, md_sha256, md_size, recipe };
            zst.write_all(&head.frame())?;
            Ok(zst)
        });
        Self { dst, chunks: PollSender::new(chunks), tail, task, held: vec![], sent: 0 }
    }

    #[must_use]
    pub(crate) fn dst(&self) -> &Utf8Path {
        &self.dst
    }

    /// Waits for room to [`Self::push`] into.
    pub(crate) fn poll_reserve(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // Fails only if compression is gone: [`Self::finish`] tells
        let _ = ready!(self.chunks.poll_reserve(cx));
        Poll::Ready(())
    }

    /// Fails only if compression is gone: [`Self::finish`] tells.
    ///
    /// Panics without a [`Self::poll_reserve`] first.
    fn send(&mut self, chunk: Vec<u8>) {
        let len = chunk.len() as u64;
        let _ = self.chunks.send_item(chunk);
        self.sent += len;
    }

    /// [`Self::poll_reserve`] first.
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.held.extend_from_slice(bytes);
        if self.held.len() >= 2 * HELD_BACK {
            let kept = self.held.split_off(self.held.len() - HELD_BACK);
            let chunk = mem::replace(&mut self.held, kept);
            self.send(chunk);
        }
    }

    /// Forgets what was pushed past the first `len` bytes. `false` if too late for that: some of it
    /// is already being compressed, or `len` doesn't fit what's held.
    #[must_use]
    pub(crate) fn cut_at(&mut self, len: u64) -> bool {
        let kept = len.checked_sub(self.sent);
        let Some(kept) = kept.and_then(|n| usize::try_from(n).ok()) else { return false };
        self.held.truncate(kept);
        true
    }

    /// Compresses what's held back, then `tail` in a frame of its own (see [`Head::md_at`]).
    /// The head then says which `recipe` built it. Committing the writer is left to the caller.
    pub(crate) async fn finish(
        mut self,
        tail: Vec<u8>,
        recipe: [u8; 32],
    ) -> Result<Box<dyn AtomicWriter>> {
        let held = mem::take(&mut self.held);
        poll_fn(|cx| self.poll_reserve(cx)).await;
        self.send(held);
        let Self { dst, chunks, tail: tails, task, .. } = self;
        drop(chunks); // The end of the first frame
        let _ = tails.send((tail, recipe)); // Compression gone: its task tells
        task.await
            .map_err(|e| anyhow!("BUG: compression of {dst} did not finish: {e}"))?
            .map_err(|e| anyhow!("Failed compressing {dst}: {e}"))
    }
}

/// Reads the chunks sent, until no more can be. Blocks: for [`spawn_blocking`] tasks.
struct Chunks {
    received: Receiver<Vec<u8>>,
    chunk: Cursor<Vec<u8>>,
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.chunk.read(buf)?;
            if n != 0 || buf.is_empty() {
                return Ok(n);
            }
            let Some(chunk) = self.received.blocking_recv() else { return Ok(0) };
            self.chunk = Cursor::new(chunk);
        }
    }
}

/// Hashes and counts what's read through it
pub(crate) struct Hashing<R> {
    inner: R,
    pub(crate) hasher: Sha256,
    pub(crate) read: u64,
}

impl<R> Hashing<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self { inner, hasher: Sha256::new(), read: 0 }
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.read += n as u64;
        Ok(n)
    }
}

// TODO: checkup on (Implement the Default and Better compression levels)[https://github.com/KillingSpark/zstd-rs/pull/135]
/// The one compression level of results
pub(crate) const LEVEL: CompressionLevel = CompressionLevel::Fastest;

pub(crate) fn compress(from: impl Read, into: impl Write) -> io::Result<()> {
    let (mut from, mut into) = (KeepsFirstError::new(from), KeepsFirstError::new(into));
    // The only level implemented besides `Uncompressed`: on results, ~3x faster than gzip's
    // default level, though ~50% bigger. No checksum (ruzstd's `hash` feature): less `unsafe`.
    encoding::compress(&mut from, &mut into, LEVEL);
    from.error.or(into.error).map_or(Ok(()), Err)
}

/// Decompresses frame after frame: results hold two (see [`Head::md_at`]), and ruzstd's decoder
/// stops at the end of the first.
pub(crate) fn decompress<R: Read>(zst: R) -> io::Result<Frames<R>> {
    let decoder = StreamingDecoder::new(BufReader::new(zst)).map_err(io::Error::other)?;
    Ok(Frames { decoder: Some(decoder) })
}

/// See [`decompress`]
pub(crate) struct Frames<R: Read> {
    decoder: Option<StreamingDecoder<BufReader<R>, FrameDecoder>>,
}

impl<R: Read> Read for Frames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(decoder) = &mut self.decoder else { return Ok(0) };
            let n = decoder.read(buf)?;
            if n != 0 || buf.is_empty() {
                return Ok(n);
            }
            // That frame is over: another follows, or nothing
            let mut zst = self.decoder.take().expect("PROOF: just matched").into_inner();
            if zst.fill_buf()?.is_empty() {
                return Ok(0);
            }
            self.decoder = Some(StreamingDecoder::new(zst).map_err(io::Error::other)?);
        }
    }
}

/// ruzstd panics when it can't read or write, and not being able to store a result must not fail a
/// build: this never fails, and gets asked afterwards.
struct KeepsFirstError<T> {
    inner: T,
    error: Option<io::Error>,
}

impl<T> KeepsFirstError<T> {
    fn new(inner: T) -> Self {
        Self { inner, error: None }
    }
}

impl<R: Read> Read for KeepsFirstError<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.error.is_some() {
            return Ok(0);
        }
        Ok(self.inner.read(buf).unwrap_or_else(|e| {
            self.error = Some(e);
            0
        }))
    }
}

impl<W: Write> Write for KeepsFirstError<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.error.is_none()
            && let Err(e) = self.inner.write_all(buf)
        {
            self.error = Some(e);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{self, Read, Seek, SeekFrom, Write};

    use super::compress;
    use crate::sys::AtomicWriter;

    #[test]
    fn not_being_able_to_write_is_an_error_not_a_panic() {
        let e = compress([10; 1 << 20].as_slice(), Broken).expect_err("nowhere to write");
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);

        let e = compress(Broken, vec![]).expect_err("nothing to read");
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
    }

    pub(crate) struct Broken;

    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::StorageFull, "disk full"))
        }
    }

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::StorageFull, "disk full"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Broken {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Err(io::Error::new(io::ErrorKind::StorageFull, "disk full"))
        }
    }

    impl AtomicWriter for Broken {
        fn commit(self: Box<Self>) -> io::Result<()> {
            unreachable!("nothing to commit")
        }
    }
}
