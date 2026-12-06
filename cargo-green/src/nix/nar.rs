//! Reads what `nix-store --dump` streams: a Nix ARchive.
//!
//! Directory entries come sorted by name, a directory before what it holds: the order the tar
//! exporter walks a stage's files in.

use anyhow::{Result, anyhow, bail};

/// One file of the archive, its path relative to the archive's root directory.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Entry<'a> {
    Directory { path: String },
    Regular { path: String, executable: bool, contents: &'a [u8] },
    Symlink { path: String, target: String },
}

/// All entries, depth-first, the root directory itself left out.
pub(super) fn entries(nar: &[u8]) -> Result<Vec<Entry<'_>>> {
    let mut r = Reader { nar, at: 0 };
    r.expect("nix-archive-1")?;
    let mut acc = vec![];
    r.expect("(")?;
    r.expect("type")?;
    match r.str()? {
        b"directory" => r.directory("", &mut acc)?,
        ty => bail!("NAR root isn't a directory: {}", String::from_utf8_lossy(ty)),
    }
    if r.at != nar.len() {
        bail!("NAR has {}B of trailing data", nar.len() - r.at)
    }
    Ok(acc)
}

struct Reader<'a> {
    nar: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    /// Strings are a little-endian u64 length, the bytes, then zeros up to a multiple of 8.
    fn str(&mut self) -> Result<&'a [u8]> {
        let len = self.nar.get(self.at..self.at + 8).ok_or_else(|| anyhow!("NAR truncated"))?;
        let len = u64::from_le_bytes(len.try_into().expect("PROOF: 8 bytes"));
        let len = usize::try_from(len).map_err(|e| anyhow!("NAR string too long: {e}"))?;
        let start = self.at + 8;
        let s = self.nar.get(start..start + len).ok_or_else(|| anyhow!("NAR truncated"))?;
        self.at = start + len.next_multiple_of(8);
        if self.at > self.nar.len() {
            bail!("NAR truncated")
        }
        Ok(s)
    }

    fn expect(&mut self, tag: &str) -> Result<()> {
        let got = self.str()?;
        if got != tag.as_bytes() {
            bail!("NAR: expected {tag:?}, got {:?}", String::from_utf8_lossy(got))
        }
        Ok(())
    }

    fn utf8(&mut self) -> Result<String> {
        let s = self.str()?;
        String::from_utf8(s.to_vec()).map_err(|e| anyhow!("NAR: non UTF-8 name: {e}"))
    }

    /// After `( type directory`
    fn directory(&mut self, dir: &str, acc: &mut Vec<Entry<'a>>) -> Result<()> {
        loop {
            match self.str()? {
                b")" => return Ok(()),
                b"entry" => {}
                tag => bail!("NAR: unexpected {:?} in directory", String::from_utf8_lossy(tag)),
            }
            self.expect("(")?;
            self.expect("name")?;
            let name = self.utf8()?;
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                bail!("NAR: bad entry name {name:?}")
            }
            let path = format!("{dir}{name}");
            self.expect("node")?;
            self.expect("(")?;
            self.expect("type")?;
            match self.str()? {
                b"directory" => {
                    acc.push(Entry::Directory { path: path.clone() });
                    self.directory(&format!("{path}/"), acc)?;
                }
                b"regular" => {
                    let mut executable = false;
                    let mut tag = self.str()?;
                    if tag == b"executable" {
                        self.expect("")?;
                        executable = true;
                        tag = self.str()?;
                    }
                    if tag != b"contents" {
                        bail!("NAR: expected contents, got {:?}", String::from_utf8_lossy(tag))
                    }
                    let contents = self.str()?;
                    self.expect(")")?;
                    acc.push(Entry::Regular { path, executable, contents });
                }
                b"symlink" => {
                    self.expect("target")?;
                    let target = self.utf8()?;
                    self.expect(")")?;
                    acc.push(Entry::Symlink { path, target });
                }
                ty => bail!("NAR: unexpected type {:?}", String::from_utf8_lossy(ty)),
            }
            self.expect(")")?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, entries};

    fn s(acc: &mut Vec<u8>, x: &[u8]) {
        acc.extend_from_slice(&(x.len() as u64).to_le_bytes());
        acc.extend_from_slice(x);
        acc.resize(acc.len().next_multiple_of(8), 0);
    }

    /// A path, then: `None` for a directory, else contents and whether it's executable
    type File<'a> = (&'a str, Option<(&'a [u8], bool)>);

    /// Writes a NAR of a directory holding these, given in NAR order (as `nix-store --dump` does)
    fn nar(files: &[File<'_>]) -> Vec<u8> {
        fn node(acc: &mut Vec<u8>, files: &[File<'_>], dir: &str) {
            for &(path, file) in files {
                let Some(name) = path.strip_prefix(dir) else { continue };
                if name.contains('/') {
                    continue;
                }
                for tag in ["entry", "(", "name"] {
                    s(acc, tag.as_bytes());
                }
                s(acc, name.as_bytes());
                for tag in ["node", "(", "type"] {
                    s(acc, tag.as_bytes());
                }
                match file {
                    None => {
                        s(acc, b"directory");
                        node(acc, files, &format!("{path}/"));
                        s(acc, b")");
                    }
                    Some((contents, executable)) => {
                        s(acc, b"regular");
                        if executable {
                            s(acc, b"executable");
                            s(acc, b"");
                        }
                        s(acc, b"contents");
                        s(acc, contents);
                        s(acc, b")");
                    }
                }
                s(acc, b")");
            }
        }
        let mut acc = vec![];
        for tag in ["nix-archive-1", "(", "type", "directory"] {
            s(&mut acc, tag.as_bytes());
        }
        node(&mut acc, files, "");
        s(&mut acc, b")");
        acc
    }

    #[test]
    fn reads_what_it_is_given() {
        let nar = nar(&[
            ("1", Some((b"", false))),
            ("2", Some((b"warning: x\n", false))),
            ("deps", None),
            ("deps/libx-0123.rlib", Some((b"!<arch>\n", false))),
            ("deps/x-0123", Some((b"\x7fELF", true))),
        ]);
        assert_eq!(
            entries(&nar).unwrap(),
            [
                Entry::Regular { path: "1".into(), executable: false, contents: b"" },
                Entry::Regular { path: "2".into(), executable: false, contents: b"warning: x\n" },
                Entry::Directory { path: "deps".into() },
                Entry::Regular {
                    path: "deps/libx-0123.rlib".into(),
                    executable: false,
                    contents: b"!<arch>\n"
                },
                Entry::Regular {
                    path: "deps/x-0123".into(),
                    executable: true,
                    contents: b"\x7fELF"
                },
            ]
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(entries(b"").is_err());
        let mut nar = nar(&[("1", Some((b"", false)))]);
        nar.push(0);
        assert!(entries(&nar).is_err());
        nar.truncate(nar.len() - 9);
        assert!(entries(&nar).is_err());
    }
}
