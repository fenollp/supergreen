//! Results start with what they decompress to, as zstd decompressors skip over its frame.
//!
//! Known before decompressing, it lets one check there is room to extract a result, and stop at
//! what was announced. Readers that have seen nothing of a result yet (streaming it from a
//! bucket, say) can decide before getting the rest.
//!
//! Layout, little-endian: a skippable frame (magic `0x184D2A50`, then the length of what follows,
//! a `u32`) holding [`GREEN`] then fields. Each field: a tag (`u8`), the length of its value
//! (`u16`), its value. So that this format can grow:
//! * readers go over fields of tags they don't know, unless that tag has [`CRITICAL`] set: then
//!   they must refuse the result.
//! * a tag never changes meaning: a field of a new kind gets a new tag.
//!
//! containerd and BuildKit take such files as zstd layers (their compression detection accepts a
//! leading skippable frame; klauspost/compress' decoder skips it), as does the `zstd` CLI.

use std::io::{self, Read};

use sha2::{Digest, Sha256};

use crate::ext::hex;

/// One of zstd's skippable frames, which decompressors go over without outputting anything.
const SKIPPABLE: u32 = 0x184d_2a50;

/// What our frames hold first: other skippable frames are none of ours.
const GREEN: &[u8] = b"green";

/// Set on tags of fields that readers must understand
const CRITICAL: u8 = 0x80;

/// sha256 digest of the tarball: 32 bytes
const SHA256: u8 = 0x01;

/// Size of the tarball, uncompressed, in bytes: `u64`
const SIZE: u8 = 0x02;

/// Where, in the result file, the zstd frame holding `md.toml` starts: `u64`
const MD_AT: u8 = 0x03;

/// sha256 digest of what that frame decompresses to: 32 bytes
const MD_SHA256: u8 = 0x04;

/// Size of what that frame decompresses to, in bytes: `u64`
const MD_SIZE: u8 = 0x05;

/// Digest of the recipe that built the result (its `md.toml`'s `recipe`): 32 bytes
const RECIPE: u8 = 0x06;

/// The length of the frames written today. Fixed: it's written last, over room left first.
pub(crate) const LEN: usize =
    8 + GREEN.len() + (3 + 32) + (3 + 8) + (3 + 8) + (3 + 32) + (3 + 8) + (3 + 32);

/// Beyond which a frame isn't read: none of ours, and not worth the memory
const MAX_PAYLOAD: u32 = 4 << 10;

/// The most a result may say it decompresses to: past it, it's refused. Results are rustc's
/// outputs (the biggest yet seen: a 1.7GiB executable): this leaves room.
const MAX_SIZE: u64 = 4 << 30;

/// Biggest `md.toml` we support, decompressed: it's read in memory
const MAX_MD_SIZE: u64 = 64 << 20;

/// What a result decompresses to
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Head {
    /// sha256 digest of the tarball
    pub(crate) sha256: [u8; 32],
    /// Bytes in the tarball, uncompressed
    pub(crate) size: u64,
    /// Where the last zstd frame starts, in bytes from the start of the result: it holds our
    /// entry, `md.toml`, and the end of the archive. So it reads on its own, without
    /// decompressing all that comes before it.
    pub(crate) md_at: u64,
    /// sha256 digest of what that last frame decompresses to: what's read on its own gets checked
    /// on its own. Also, vouching for a head (signing it, say) vouches for all of the result.
    pub(crate) md_sha256: [u8; 32],
    /// Bytes that last frame decompresses to
    pub(crate) md_size: u64,
    /// Digest of the recipe that built the result, as its `md.toml` has it: one of another recipe
    /// is told from this alone. Its head being all that's fetched then, from a bucket say.
    pub(crate) recipe: [u8; 32],
}

impl Head {
    /// Head of that tarball, as if `md.toml` came first
    #[cfg(test)]
    #[must_use]
    pub(crate) fn of(tar: &[u8]) -> Self {
        let md_sha256 = Sha256::digest(tar).into();
        let md_size = tar.len() as u64;
        let (size, md_at, recipe) = (md_size, LEN as u64, [0; 32]);
        Self { sha256: md_sha256, size, md_at, md_sha256, md_size, recipe }
    }

    #[must_use]
    pub(crate) fn frame(&self) -> Vec<u8> {
        let mut payload = GREEN.to_vec();
        for (tag, value) in [
            (SHA256, self.sha256.as_slice()),
            (SIZE, &self.size.to_le_bytes()),
            (MD_AT, &self.md_at.to_le_bytes()),
            (MD_SHA256, &self.md_sha256),
            (MD_SIZE, &self.md_size.to_le_bytes()),
            (RECIPE, &self.recipe),
        ] {
            payload.push(tag);
            let len = u16::try_from(value.len()).expect("PROOF: short values");
            payload.extend_from_slice(&len.to_le_bytes());
            payload.extend_from_slice(value);
        }
        let len = u32::try_from(payload.len()).expect("PROOF: short payload");
        let mut frame = SKIPPABLE.to_le_bytes().to_vec();
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&payload);
        frame
    }

    /// Reads a result's head, leaving `zst` at what's to decompress. Fails without one.
    pub(crate) fn read(zst: &mut impl Read) -> io::Result<Self> {
        let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, format!("Bad head: {e}"));
        let mut start = [0; 8];
        zst.read_exact(&mut start)?;
        let [m0, m1, m2, m3, l0, l1, l2, l3] = start;
        let len = u32::from_le_bytes([l0, l1, l2, l3]);
        if u32::from_le_bytes([m0, m1, m2, m3]) != SKIPPABLE || len > MAX_PAYLOAD {
            return Err(bad("none".to_owned()));
        }
        let mut payload = vec![0; len as usize];
        zst.read_exact(&mut payload)?;
        Self::parse(&payload).map_err(bad)
    }

    fn parse(payload: &[u8]) -> Result<Self, String> {
        let Some(mut fields) = payload.strip_prefix(GREEN) else {
            return Err("not ours".to_owned());
        };
        let (mut sha256, mut size) = (None, None);
        let (mut md_at, mut md_sha256, mut md_size, mut recipe) = (None, None, None, None);
        while !fields.is_empty() {
            let [tag, l0, l1, rest @ ..] = fields else { return Err("truncated field".to_owned()) };
            let len = u16::from_le_bytes([*l0, *l1]) as usize;
            let Some((value, rest)) = rest.split_at_checked(len) else {
                return Err(format!("truncated field {tag:#04x}"));
            };
            fields = rest;
            match *tag {
                SHA256 if sha256.is_none() => {
                    sha256 = Some(value.try_into().map_err(|_| "bad sha256")?);
                }
                SIZE if size.is_none() => {
                    let n = u64::from_le_bytes(value.try_into().map_err(|_| "bad size")?);
                    if n > MAX_SIZE {
                        return Err(format!("{n} bytes is more than results may be ({MAX_SIZE})"));
                    }
                    size = Some(n);
                }
                MD_AT if md_at.is_none() => {
                    md_at = Some(u64::from_le_bytes(value.try_into().map_err(|_| "bad md_at")?));
                }
                MD_SHA256 if md_sha256.is_none() => {
                    md_sha256 = Some(value.try_into().map_err(|_| "bad md_sha256")?);
                }
                MD_SIZE if md_size.is_none() => {
                    let n = u64::from_le_bytes(value.try_into().map_err(|_| "bad md_size")?);
                    if n > MAX_MD_SIZE {
                        return Err(format!(
                            "{n} bytes is more than md.toml may be ({MAX_MD_SIZE})"
                        ));
                    }
                    md_size = Some(n);
                }
                RECIPE if recipe.is_none() => {
                    recipe = Some(value.try_into().map_err(|_| "bad recipe")?);
                }
                SHA256 | SIZE | MD_AT | MD_SHA256 | MD_SIZE | RECIPE => {
                    return Err(format!("field {tag:#04x} twice"));
                }
                tag if tag & CRITICAL != 0 => {
                    return Err(format!("unknown critical field {tag:#04x}"));
                }
                _ => {}
            }
        }
        let (Some(sha256), Some(size), Some(md_at), Some(md_sha256), Some(md_size), Some(recipe)) =
            (sha256, size, md_at, md_sha256, md_size, recipe)
        else {
            return Err("missing fields".to_owned());
        };
        Ok(Self { sha256, size, md_at, md_sha256, md_size, recipe })
    }

    /// Fails reading past [`Self::size`] bytes, and at their end unless they are as announced.
    #[must_use]
    pub(crate) fn checking<R: Read>(&self, tar: R) -> Checked<R> {
        let Self { sha256, size, .. } = *self;
        Checked { inner: tar, sha256, size, hasher: Sha256::new(), read: 0 }
    }

    /// Same for the last frame alone: see [`Self::md_at`]
    #[must_use]
    pub(crate) fn checking_md<R: Read>(&self, tar: R) -> Checked<R> {
        let Self { md_sha256: sha256, md_size: size, .. } = *self;
        Checked { inner: tar, sha256, size, hasher: Sha256::new(), read: 0 }
    }
}

/// A tarball, or the end of one, as it decompresses: held to what its [`Head`] announced
pub(crate) struct Checked<R> {
    inner: R,
    sha256: [u8; 32],
    size: u64,
    hasher: Sha256,
    read: u64,
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        let Self { sha256, size, .. } = *self;
        let bad = |e: String| Err(io::Error::new(io::ErrorKind::InvalidData, e));
        if self.read > size {
            return bad(format!("more than the {size} bytes announced"));
        }
        self.hasher.update(&buf[..n]);
        if n == 0 && !buf.is_empty() {
            if self.read != size {
                return bad(format!("{} bytes, not the {size} announced", self.read));
            }
            let got: [u8; 32] = self.hasher.clone().finalize().into();
            if got != sha256 {
                return bad(format!(
                    "sha256:{}, not the sha256:{} announced",
                    hex(&got),
                    hex(&sha256)
                ));
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};

    use ruzstd::{decoding::StreamingDecoder, encoding::compress_to_vec};

    use super::{CRITICAL, GREEN, Head, LEN, MAX_MD_SIZE, MAX_PAYLOAD, MAX_SIZE, SKIPPABLE};
    use crate::cache::compressing::LEVEL;

    fn head() -> Head {
        let (md_sha256, recipe) = ([0xcd; 32], [0xef; 32]);
        Head { sha256: [0xab; 32], size: 3, md_at: 1_234, md_sha256, md_size: 2, recipe }
    }

    fn frame_of(payload: &[u8]) -> Vec<u8> {
        let mut frame = SKIPPABLE.to_le_bytes().to_vec();
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn read(mut zst: &[u8]) -> io::Result<(Head, &[u8])> {
        Head::read(&mut zst).map(|head| (head, zst))
    }

    #[test]
    fn layout() {
        let frame = head().frame();
        assert_eq!(frame.len(), LEN);
        let mut expected = vec![0x50, 0x2a, 0x4d, 0x18, 143, 0, 0, 0];
        expected.extend_from_slice(b"green");
        expected.extend_from_slice(&[0x01, 32, 0]);
        expected.extend_from_slice(&[0xab; 32]);
        expected.extend_from_slice(&[0x02, 8, 0, 3, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[0x03, 8, 0, 0xd2, 0x04, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[0x04, 32, 0]);
        expected.extend_from_slice(&[0xcd; 32]);
        expected.extend_from_slice(&[0x05, 8, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[0x06, 32, 0]);
        expected.extend_from_slice(&[0xef; 32]);
        assert_eq!(frame, expected);
    }

    #[test]
    fn reads_back_and_leaves_the_rest() {
        let mut zst = head().frame();
        zst.extend_from_slice(b"rest");
        assert_eq!(read(&zst).unwrap(), (head(), b"rest".as_slice()));
    }

    #[test]
    fn zstd_decodes_what_follows() {
        let tar = [7u8; 3 << 16];
        let mut zst = Head::of(&tar).frame();
        zst.extend_from_slice(&compress_to_vec(tar.as_slice(), LEVEL));

        // ruzstd doesn't skip skippable frames itself
        assert!(StreamingDecoder::new(zst.as_slice()).is_err());

        let (head, rest) = read(&zst).unwrap();
        let mut decoded = vec![];
        let decoder = StreamingDecoder::new(rest).unwrap();
        head.checking(decoder).read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, tar);
    }

    #[test]
    fn results_without_one_are_refused() {
        let zst = [0x28, 0xb5, 0x2f, 0xfd, 1, 2, 3, 4, 5];
        assert_eq!(read(&zst).unwrap_err().to_string(), "Bad head: none");
        assert!(read(&zst[..3]).is_err());
        assert!(read(&frame_of(&vec![0; MAX_PAYLOAD as usize + 1])).is_err());
    }

    #[test]
    fn goes_over_unknown_fields_unless_critical() {
        let frame = head().frame();
        let mut payload = frame[8..].to_vec();
        payload.extend_from_slice(&[0x7f, 2, 0, 9, 9]);
        assert_eq!(read(&frame_of(&payload)).unwrap().0, head());

        payload.extend_from_slice(&[CRITICAL | 0x03, 0, 0]);
        assert!(read(&frame_of(&payload)).is_err());
    }

    #[test]
    fn refuses_bad_ones() {
        let frame = head().frame();
        let (size, md_at) = (8 + GREEN.len() + 35, LEN - 35 - 11 - 35 - 11);
        let (md_sha256, md_size, recipe) = (LEN - 35 - 11 - 35, LEN - 35 - 11, LEN - 35);
        for payload in [
            &frame[8..LEN - 1],   // Truncated
            &frame[8..recipe],    // No recipe
            &frame[8..md_size],   // No md_size either
            &frame[8..md_sha256], // No md_sha256 either
            &frame[8..md_at],     // No md_at either
            &frame[8..size],      // No size either
            GREEN,                // Nothing
        ] {
            assert!(read(&frame_of(payload)).is_err(), "{payload:?}");
        }
        let mut twice = frame[8..].to_vec();
        twice.extend_from_slice(&frame[size..md_at]);
        assert!(read(&frame_of(&twice)).is_err());

        let e = read(&Head { size: MAX_SIZE + 1, ..head() }.frame()).unwrap_err();
        assert!(e.to_string().contains("more than results may be"), "{e}");
        assert!(read(&Head { size: MAX_SIZE, ..head() }.frame()).is_ok());

        let e = read(&Head { md_size: MAX_MD_SIZE + 1, ..head() }.frame()).unwrap_err();
        assert!(e.to_string().contains("more than md.toml may be"), "{e}");
        assert!(read(&Head { md_size: MAX_MD_SIZE, ..head() }.frame()).is_ok());
    }

    #[test]
    fn holds_tarballs_to_it() {
        let tar = b"abc";
        let head = Head::of(tar);
        let mut out = vec![];
        head.checking(tar.as_slice()).read_to_end(&mut out).unwrap();
        assert_eq!(out, tar);

        for (tar, why) in [
            (b"abcd".as_slice(), "more than the 3 bytes announced"),
            (b"ab", "2 bytes, not the 3 announced"),
            (b"abd", "not the sha256:"),
        ] {
            let e = head.checking(tar).read_to_end(&mut vec![]).unwrap_err();
            assert!(e.to_string().contains(why), "{e}");
        }
    }
}
