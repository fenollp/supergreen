use std::{
    fs, io,
    io::Write,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    time::SystemTime,
};

use atomic_write_file::AtomicWriteFile;
use camino::{Utf8Path, Utf8PathBuf};
use futures::future::BoxFuture;
use rustix::fs::{StatVfs, statvfs};
use sha2::{Digest, Sha256};
use tokio::{fs::File, io::AsyncReadExt};

use crate::{
    cache::compressing::HELD_BACK,
    ext::hex,
    sys::{Allocated, AtomicWriter, Fs, Reader, Stamp, fs::TAR_BLOCK},
};

pub(crate) struct RealFs;

impl AtomicWriter for AtomicWriteFile {
    fn commit(self: Box<Self>) -> io::Result<()> {
        Self::commit(*self)
    }
}

impl Fs for RealFs {
    fn open(&self, path: &Utf8Path) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(io::BufReader::new(fs::File::open(path)?)))
    }

    fn read_to_string(&self, path: &Utf8Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(&self, path: &Utf8Path, data: &str) -> io::Result<()> {
        fs::write(path, data)
    }

    fn write_atomic(&self, path: &Utf8Path, data: &str) -> io::Result<()> {
        let mut file = AtomicWriteFile::open(path)?;
        file.write_all(data.as_bytes())?;
        file.commit()
    }

    fn write_atomic_bytes(&self, path: &Utf8Path, data: &[u8], mode: u32) -> io::Result<()> {
        let mut opts = AtomicWriteFile::options();
        opts.mode(mode);
        let mut file = opts.open(path)?;
        file.write_all(data)?;
        file.commit()
    }

    fn atomic_writer(&self, path: &Utf8Path, mode: u32) -> io::Result<Box<dyn AtomicWriter>> {
        let mut opts = AtomicWriteFile::options();
        opts.mode(mode);
        Ok(Box::new(opts.open(path)?))
    }

    fn append(&self, path: &Utf8Path, data: &str) -> io::Result<()> {
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(data.as_bytes())
    }

    fn create_dir_all(&self, path: &Utf8Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn create_dir_all_mode(&self, path: &Utf8Path, mode: u32) -> io::Result<()> {
        fs::DirBuilder::new().mode(mode).recursive(true).create(path)
    }

    fn symlink_file(&self, original: &Utf8Path, link: &Utf8Path) -> io::Result<()> {
        let _ = symlink::remove_symlink_file(link);
        symlink::symlink_file(original, link)
    }

    fn hard_link(&self, original: &Utf8Path, link: &Utf8Path) -> io::Result<()> {
        fs::hard_link(original, link)
    }

    fn symlink_dir(&self, original: &Utf8Path, link: &Utf8Path) -> io::Result<()> {
        symlink::symlink_dir(original, link)
    }

    fn read_link(&self, link: &Utf8Path) -> io::Result<Utf8PathBuf> {
        link.read_link_utf8()
    }

    fn canonicalize(&self, path: &Utf8Path) -> io::Result<Utf8PathBuf> {
        path.canonicalize_utf8()
    }

    fn mode(&self, path: &Utf8Path) -> io::Result<u32> {
        Ok(path.symlink_metadata()?.mode() & 0o777)
    }

    fn uid(&self, path: &Utf8Path) -> io::Result<u32> {
        Ok(path.symlink_metadata()?.uid())
    }

    fn allocated(&self, path: &Utf8Path) -> io::Result<Allocated> {
        let md = path.symlink_metadata()?;
        Ok(Allocated {
            bytes: md.blocks() * TAR_BLOCK, // st_blocks is in 512B units, whatever the filesystem's
            is_dir: md.is_dir(),
            hard_linked: (md.nlink() > 1 && !md.is_dir()).then(|| (md.dev(), md.ino())),
        })
    }

    fn stamp(&self, path: &Utf8Path) -> io::Result<Stamp> {
        let md = path.symlink_metadata()?;
        Ok(Stamp { modified: md.modified()?, file: (md.dev(), md.ino()) })
    }

    fn touch(&self, path: &Utf8Path) -> io::Result<()> {
        fs::File::open(path)?.set_modified(SystemTime::now())
    }

    fn free_space(&self, path: &Utf8Path) -> io::Result<u64> {
        let StatVfs { f_bavail, f_frsize, .. } = statvfs(path.as_std_path())?;
        Ok(f_bavail.saturating_mul(f_frsize))
    }

    fn set_mode(&self, path: &Utf8Path, mode: u32) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    fn remove_file(&self, path: &Utf8Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir_all(&self, path: &Utf8Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }

    fn rename(&self, from: &Utf8Path, to: &Utf8Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn exists(&self, path: &Utf8Path) -> bool {
        path.exists()
    }

    fn is_dir(&self, path: &Utf8Path) -> bool {
        path.is_dir()
    }

    fn is_symlink(&self, path: &Utf8Path) -> bool {
        path.is_symlink()
    }

    fn is_socket(&self, path: &Utf8Path) -> bool {
        path.symlink_metadata().is_ok_and(|md| md.file_type().is_socket())
    }

    fn read_dir(&self, path: &Utf8Path) -> io::Result<Vec<Utf8PathBuf>> {
        path.read_dir_utf8()?.map(|entry| Ok(entry?.into_path())).collect()
    }

    fn sha256<'a>(&'a self, path: &'a Utf8Path) -> BoxFuture<'a, io::Result<String>> {
        Box::pin(async move {
            let mut file = File::open(path).await?;
            let (mut hasher, mut buf) = (Sha256::new(), vec![0; HELD_BACK]);
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    return Ok(hex(&hasher.finalize()));
                }
                hasher.update(&buf[..n]);
            }
        })
    }
}
