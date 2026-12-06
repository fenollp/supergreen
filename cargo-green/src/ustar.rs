//! Writes the tarball BuildKit's tar exporter would have, given the same files: so results are
//! the same bytes, whichever runner built them.
//!
//! The exporter is Go's `archive/tar` writing USTAR headers: octal fields zero-padded and
//! NUL-terminated, a checksum of 6 digits then NUL then space, `ustar\0` `00`, empty user and
//! group names, uid & gid 0, devices 0, mtime `$SOURCE_DATE_EPOCH`. A directory comes before what
//! it holds, its name ending with `/`. No entry for the root. Two zeroed blocks end the archive.

use anyhow::{Result, bail};

use crate::{build::SOURCE_DATE_EPOCH, sys::TAR_BLOCK};

/// One file of a stage's output, its path relative to the stage's root.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Entry<'a> {
    Directory { path: String },
    Regular { path: String, executable: bool, contents: &'a [u8] },
    Symlink { path: String, target: String },
}

const BLOCK: usize = TAR_BLOCK as usize;
const NAME: usize = 100;
const PREFIX: usize = 155;

/// Entries must come as the exporter walks files: sorted by name, a directory before what it holds.
pub(crate) fn from_entries(entries: &[Entry<'_>]) -> Result<Vec<u8>> {
    let mut tar = vec![];
    for entry in entries {
        match entry {
            Entry::Directory { path } => {
                tar.extend(header(&format!("{path}/"), 0o755, 0, b'5', "")?);
            }
            Entry::Regular { path, executable, contents } => {
                let mode = if *executable { 0o755 } else { 0o644 };
                tar.extend(header(path, mode, contents.len() as u64, b'0', "")?);
                tar.extend_from_slice(contents);
                tar.resize(tar.len().next_multiple_of(BLOCK), 0);
            }
            Entry::Symlink { path, target } => {
                tar.extend(header(path, 0o777, 0, b'2', target)?);
            }
        }
    }
    tar.resize(tar.len() + 2 * BLOCK, 0);
    Ok(tar)
}

fn header(path: &str, mode: u32, size: u64, typeflag: u8, link: &str) -> Result<[u8; BLOCK]> {
    let mut h = [0u8; BLOCK];
    let (prefix, name) = split_ustar_path(path)?;
    if link.len() > NAME || !link.is_ascii() {
        bail!("Unsupported symlink target (as BuildKit would write it): {link:?}")
    }
    if size >= 0o77_777_777_777 {
        bail!("Unsupported entry size {size}B for {path}")
    }
    put(&mut h[0..100], name.as_bytes());
    octal(&mut h[100..108], mode.into());
    octal(&mut h[108..116], 0); // uid
    octal(&mut h[116..124], 0); // gid
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], SOURCE_DATE_EPOCH);
    h[156] = typeflag;
    put(&mut h[157..257], link.as_bytes());
    put(&mut h[257..263], b"ustar\0");
    put(&mut h[263..265], b"00");
    // uname & gname: empty
    octal(&mut h[329..337], 0); // devmajor
    octal(&mut h[337..345], 0); // devminor
    put(&mut h[345..500], prefix.as_bytes());

    h[148..156].fill(b' ');
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    octal(&mut h[148..155], sum);
    h[155] = b' ';
    Ok(h)
}

fn put(field: &mut [u8], data: &[u8]) {
    field[..data.len()].copy_from_slice(data);
}

/// Go's `formatOctal`: zero-padded to the field's width minus one, then a NUL
fn octal(field: &mut [u8], val: u64) {
    let digits = format!("{val:0width$o}", width = field.len() - 1);
    put(field, digits.as_bytes());
    field[field.len() - 1] = 0;
}

/// Go's `splitUSTARPath`: names longer than 100 bytes go partly in the prefix field
fn split_ustar_path(path: &str) -> Result<(&str, &str)> {
    let unsupported = || -> Result<(&str, &str)> {
        bail!("Unsupported path (BuildKit would write PAX records for it): {path:?}")
    };
    if !path.is_ascii() {
        return unsupported();
    }
    if path.len() <= NAME {
        return Ok(("", path));
    }
    let mut len = path.len();
    if len > PREFIX + 1 {
        len = PREFIX + 1;
    } else if path.as_bytes()[len - 1] == b'/' {
        len -= 1;
    }
    let Some(i) = path[..len].rfind('/') else { return unsupported() };
    let (plen, nlen) = (i, path.len() - i - 1);
    if i == 0 || nlen > NAME || nlen == 0 || plen > PREFIX {
        return unsupported();
    }
    Ok((&path[..i], &path[i + 1..]))
}

#[cfg(test)]
mod tests {
    use async_tar::Archive as TarArchive;
    use tokio_stream::StreamExt;

    use super::{Entry, from_entries, split_ustar_path};

    /// The first entry of a BuildKit result: an empty `1`, as `od -c` shows it
    #[test]
    fn writes_headers_as_the_tar_exporter_does() {
        let tar =
            from_entries(&[Entry::Regular { path: "1".into(), executable: false, contents: b"" }])
                .unwrap();
        assert_eq!(tar.len(), 3 * 512);
        let h = &tar[..512];
        assert_eq!(&h[..2], b"1\x00");
        assert_eq!(
            &h[100..156],
            b"0000644\x000000000\x000000000\x0000000000000\x0000000000010\x00007257\x00 "
        );
        assert_eq!(h[156], b'0');
        assert_eq!(&h[257..265], b"ustar\x0000");
        assert_eq!(&h[329..345], b"0000000\x000000000\x00");
        assert!(tar[512..].iter().all(|&b| b == 0));
    }

    #[test]
    fn directories_end_with_a_slash() {
        let tar = from_entries(&[Entry::Directory { path: "deps".into() }]).unwrap();
        assert_eq!(&tar[..6], b"deps/\x00");
        assert_eq!(&tar[100..108], b"0000755\x00");
        assert_eq!(tar[156], b'5');
        assert_eq!(&tar[148..156], b"010141\x00 ");
    }

    #[tokio::test]
    async fn parses_back() {
        let tar = from_entries(&[
            Entry::Regular { path: "2".into(), executable: false, contents: b"hello\n" },
            Entry::Directory { path: "deps".into() },
            Entry::Regular { path: "deps/x".into(), executable: true, contents: &[1; 513] },
        ])
        .unwrap();
        let ar = TarArchive::new(tar.as_slice());
        let mut entries = ar.entries().unwrap();
        let mut got = vec![];
        while let Some(e) = entries.next().await {
            let e = e.unwrap();
            let h = e.header();
            let path = e.path().unwrap().display().to_string();
            got.push((path, h.mode().unwrap(), h.size().unwrap()));
        }
        assert_eq!(
            got,
            [("2".into(), 0o644, 6), ("deps/".into(), 0o755, 0), ("deps/x".into(), 0o755, 513)]
        );
    }

    #[test]
    fn long_paths_use_the_prefix() {
        let dir = "d".repeat(60);
        let file = "f".repeat(60);
        let path = format!("{dir}/{file}");
        assert_eq!(split_ustar_path(&path).unwrap(), (dir.as_str(), file.as_str()));
        assert!(split_ustar_path(&"f".repeat(101)).is_err());
        assert!(split_ustar_path("é").is_err());
    }
}
