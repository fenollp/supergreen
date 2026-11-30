//! Build scripts we wrap call us back by name (see [`crate::wrap`]),
//! so let's make sure we're the only [`PKG`] in `$PATH,

use std::{
    collections::BTreeSet,
    env::{self, consts::EXE_SUFFIX},
};

use anyhow::{Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};

use crate::{PKG, redact::Vars, sys::fs};

const WHY: &str = "build scripts get wrapped to call it back by name, through $PATH, \
                   and another version may not understand the settings of this one";

/// Fails unless `$PATH` leads to the running binary, and to no other of ours.
pub(crate) fn check(env: &Vars) -> Result<()> {
    let me = env::current_exe().map_err(|e| anyhow!("Failed to find {PKG} binary: {e}"))?;
    let me = Utf8PathBuf::try_from(me).map_err(|e| anyhow!("Corrupted {PKG} path: {e}"))?;
    only_me(env.get(PATH!()).map(String::as_str).unwrap_or_default(), &me)
}

/// Fails unless `$PATH` leads to `me`, and to no other binary of ours.
fn only_me(path: &str, me: &Utf8Path) -> Result<()> {
    let me = fs().canonicalize(me).map_err(|e| anyhow!("Failed to canonicalize {me}: {e}"))?;
    let name = format!("{PKG}{EXE_SUFFIX}");

    let mut found: BTreeSet<Utf8PathBuf> = env::split_paths(path)
        .filter_map(|dir| Utf8PathBuf::from_path_buf(dir.join(&name)).ok())
        .filter_map(|candidate| fs().canonicalize(&candidate).ok())
        .filter(|exe| !fs().is_dir(exe) && fs().mode(exe).is_ok_and(|mode| mode & 0o111 != 0))
        .collect();
    if found.is_empty() {
        bail!("`{PKG}` is not in $PATH: {WHY}. Add the directory of {me}")
    }

    found.insert(me.clone());
    if found.len() > 1 {
        let found: String = found.iter().map(|exe| format!("\n  {exe}")).collect();
        bail!(
            "$PATH must lead to the running `{PKG}` ({me}) and no other: {WHY}. Remove all but one \
             of:{found}"
        )
    }
    Ok(())
}

#[cfg(test)]
mod no_doppelgangers {
    use camino::Utf8Path;
    use test_case::test_case;

    use super::only_me;
    use crate::sys::{Sys, fs};

    fn setup() {
        for (path, mode) in
            [("/a/cargo-green", 0o755), ("/b/cargo-green", 0o755), ("/not-exe/cargo-green", 0o644)]
        {
            let path = Utf8Path::new(path);
            fs().create_dir_all(path.parent().unwrap()).unwrap();
            fs().write_atomic_bytes(path, b"ELF", mode).unwrap();
        }
        fs().create_dir_all("/link".into()).unwrap();
        fs().symlink_file("/a/cargo-green".into(), "/link/cargo-green".into()).unwrap();
        fs().create_dir_all("/dir/cargo-green".into()).unwrap();
    }

    #[test_case("/a"; "alone")]
    #[test_case("/nope:/a:/a"; "twice")]
    #[test_case("/link:/a"; "through a symlink")]
    #[test_case("/not-exe:/dir:/a"; "beside what can't run")]
    fn fine(path: &str) {
        let _guard = Sys::install(Sys::fake());
        setup();
        only_me(path, "/a/cargo-green".into()).unwrap();
    }

    #[test_case("/a:/b", "no other"; "two")]
    #[test_case("/b", "no other"; "another one")]
    #[test_case("/nope:/not-exe", "is not in $PATH"; "none")]
    fn fails(path: &str, why: &str) {
        let _guard = Sys::install(Sys::fake());
        setup();
        let err = only_me(path, "/a/cargo-green".into()).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
    }
}
