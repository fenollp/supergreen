use std::ffi::{OsStr, OsString};

use anyhow::{Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use pico_args::Arguments;

use crate::{
    dirs::{Paths, hashed_args, replace_tokens, tmp},
    redact::Vars,
    sys::fs,
};

const VIRTUAL_TARGET_DIR: &str = "/target/";

/// <https://bford.info/cachedir/>
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55
# This file is a cache directory tag created by cargo-green.
# For information about cache directory tags see https://bford.info/cachedir/
";

/// Bare `VIRTUAL_TARGET_DIR` ie. `"/target"`
#[must_use]
pub(crate) fn virtual_target_dir() -> &'static str {
    VIRTUAL_TARGET_DIR.trim_end_matches('/')
}

/// Returns it, and whether it's `cargo install`'s own (in `$TMPDIR`): one to remove once it
/// installed, as `cargo` does with its own temporary target dirs. One that failed stays, for the
/// same command to pick up from.
pub(crate) fn create_current_target_dir<'a>(
    from_env: Option<&str>,
    args: impl Iterator<Item = &'a OsStr>,
    env: &Vars,
    pwd: &Utf8Path,
    is_install: bool,
) -> Result<(Utf8PathBuf, bool)> {
    let args = args.map(Into::into).collect::<Vec<_>>();
    let target_dir = Arguments::from_vec(args.clone())
        .opt_value_from_str("--target-dir")
        .map_err(|e| anyhow!("Bad --target-dir argument: {e}"))?;
    let temporary = is_install && target_dir.is_none() && from_env.is_none();
    let target_dir = if let Some(target_dir) = target_dir {
        target_dir
    } else if let Some(target_dir) = from_env {
        target_dir.to_owned()
    } else if false {
        todo!("check build.target-dir in config.toml.s")
    } else if is_install {
        tmp().join(hashed_args(env, args.iter().map(OsString::as_os_str))).to_string()
    } else {
        pwd.join("target").to_string() // TODO: fallback to workspace root, not necessarily $PWD
    };
    let target_dir = Utf8PathBuf::from(target_dir);

    let ours = !fs().exists(&target_dir); // mimic cargo
    fs().create_dir_all(&target_dir)
        .map_err(|e| anyhow!("Failed to `mkdir -p {target_dir}`: {e}"))?;
    if ours {
        let tag = target_dir.join("CACHEDIR.TAG");
        fs().write_atomic(&tag, CACHEDIR_TAG).map_err(|e| anyhow!("Failed tagging {tag}: {e}"))?;
    }

    let target_dir = fs()
        .canonicalize(&target_dir)
        .map_err(|e| anyhow!("Failed to canonicalize target dir {target_dir}: {e}"))?;
    Ok((target_dir, temporary))
}

impl Paths {
    pub(crate) fn target_dir(&self) -> &Utf8Path {
        self.host_target_dir.as_deref().expect("PROOF: set in main for wrap'd commands")
    }

    /// NOTE: text rewrites are no-ops before main sets the target dir:
    /// e.g. when showing errors of the prebuild, which has no target dir paths.
    pub(crate) fn un_rewrite_target_dir_str(&self, txt: &str) -> String {
        let Some(target_dir) = self.host_target_dir.as_ref().filter(|_| !self.norewrite) else {
            return txt.to_owned();
        };
        let txt = replace_tokens(txt, VIRTUAL_TARGET_DIR, &format!("{target_dir}/"), false);
        replace_tokens(&txt, virtual_target_dir(), target_dir.as_str(), true)
    }

    /// NOTE: text rewrites are no-ops before main sets the target dir:
    /// e.g. when showing errors of the prebuild, which has no target dir paths.
    pub(crate) fn rewrite_target_dir_str(&self, txt: &str) -> String {
        let Some(target_dir) = self.host_target_dir.as_ref().filter(|_| !self.norewrite) else {
            return txt.to_owned();
        };
        let txt = replace_tokens(txt, &format!("{target_dir}/"), VIRTUAL_TARGET_DIR, false);
        replace_tokens(&txt, target_dir.as_str(), virtual_target_dir(), true)
    }

    pub(crate) fn rewrite_target_dir(&self, path: &Utf8Path) -> Utf8PathBuf {
        if self.norewrite {
            return path.to_owned();
        }
        path.strip_prefix(self.target_dir())
            .map(|path| Utf8Path::new(VIRTUAL_TARGET_DIR).join(path))
            .unwrap_or_else(|_| path.to_owned())
    }
}

#[test]
fn no_text_rewrites_without_target_dir() {
    let paths = Paths::default(); // host_target_dir yet unset
    let txt = "error: couldn't read `/target/debug/build/x/out/y.rs`";
    assert_eq!(paths.un_rewrite_target_dir_str(txt), txt);
    assert_eq!(paths.rewrite_target_dir_str(txt), txt);
}

#[test]
fn target_dir_var() {
    let paths = Paths { host_target_dir: Some("/some/path".into()), ..Default::default() };

    assert_eq!(paths.target_dir().as_str(), "/some/path");

    assert_eq!(paths.host_profile_dir("/some/path/release".into()), None);
    assert_eq!(
        paths.host_profile_dir("/some/path/armv7-unknown-linux-musleabihf/release".into()),
        Some("/some/path/release".into())
    );

    assert_eq!(
        paths
            .rewrite_target_dir("/some/path/release/deps/target_lexicon-8a85e67f3430b2ca.d".into()),
        "/target/release/deps/target_lexicon-8a85e67f3430b2ca.d"
    );

    assert_eq!(
        paths.rewrite_target_dir_str(
            "/some/path/release/deps/target_lexicon-8a85e67f3430b2ca.d: /home/pete/.cargo/registry/src/index.crates.io-0000000000000000/target-lexicon-0.12.16/src/lib.rs"
        ),
        "/target/release/deps/target_lexicon-8a85e67f3430b2ca.d: /home/pete/.cargo/registry/src/index.crates.io-0000000000000000/target-lexicon-0.12.16/src/lib.rs"
    );

    assert_eq!(
        paths.rewrite_target_dir_str(
            "/some/path/debug/deps/cc-63321ad70751c592.d: /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/lib.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target/apple.rs"
        ),
        "/target/debug/deps/cc-63321ad70751c592.d: /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/lib.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target/apple.rs"
    );

    assert_eq!(
        paths.un_rewrite_target_dir_str(
            "/target/release/deps/target_lexicon-8a85e67f3430b2ca.d: /home/pete/.cargo/registry/src/index.crates.io-0000000000000000/target-lexicon-0.12.16/src/lib.rs"
        ),
        "/some/path/release/deps/target_lexicon-8a85e67f3430b2ca.d: /home/pete/.cargo/registry/src/index.crates.io-0000000000000000/target-lexicon-0.12.16/src/lib.rs"
    );

    assert_eq!(
        paths.un_rewrite_target_dir_str(
            "/target/debug/deps/cc-63321ad70751c592.d: /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/lib.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target/apple.rs"
        ),
        "/some/path/debug/deps/cc-63321ad70751c592.d: /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/lib.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target.rs /home/pete/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/cc-1.2.47/src/target/apple.rs"
    );

    assert_eq!(
        paths.un_rewrite_target_dir_str(
            "error: couldn't read `/target/armv7-unknown-linux-musleabihf/release/build/pb-bd1e88e219ae6eda/out/hypercards.rs`: No such file or directory (os error 2)"
        ),
        "error: couldn't read `/some/path/armv7-unknown-linux-musleabihf/release/build/pb-bd1e88e219ae6eda/out/hypercards.rs`: No such file or directory (os error 2)"
    );
}

#[test]
fn the_bare_target_dir_is_rewritten() {
    let paths = Paths { host_target_dir: Some("/a/tgt".into()), ..Default::default() };
    assert_eq!(paths.rewrite_target_dir_str("x /a/tgt y"), "x /target y");
    assert_eq!(paths.un_rewrite_target_dir_str("x /target y"), "x /a/tgt y");
}

#[cfg(test)]
mod tag_youre_it {
    use std::{ffi::OsStr, iter::empty};

    use super::create_current_target_dir;
    use crate::{
        redact::Vars,
        sys::{Sys, fake::FakeFs},
    };

    #[test]
    fn only_the_target_dirs_we_create_get_tagged() {
        let fakefs = FakeFs::new();
        fakefs.file("/theirs/some.file", "");
        let _guard = Sys::install(Sys { fs: fakefs.clone(), ..Sys::fake() });

        let create = |dir: &str| {
            let args = empty();
            let (dir, temporary) =
                create_current_target_dir(Some(dir), args, &Vars::default(), "/".into(), false)
                    .unwrap();
            assert!(!temporary);
            dir
        };
        assert_eq!(create("/new/out"), "/new/out");
        let tag = fakefs.read("/new/out/CACHEDIR.TAG").expect("tagged");
        assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"), "{tag}");
        assert_eq!(fakefs.read("/new/CACHEDIR.TAG"), None, "only the target dir itself");

        let _ = create("/theirs");
        assert_eq!(fakefs.read("/theirs/CACHEDIR.TAG"), None, "was there already");
    }

    /// Only `cargo install`'s own target dir goes once it installed: not one it was given
    #[test]
    fn installs_remove_only_their_own_target_dirs() {
        let _guard = Sys::install(Sys::fake());
        let create = |from_env: Option<&str>, args: &[&str], is_install: bool| {
            let args = args.iter().map(OsStr::new);
            let created =
                create_current_target_dir(from_env, args, &Vars::default(), "/".into(), is_install);
            created.unwrap().1
        };
        assert!(create(None, &["install", "x"], true));
        assert!(!create(Some("/env"), &["install", "x"], true));
        assert!(!create(None, &["install", "--target-dir", "/arg", "x"], true));
        assert!(!create(None, &["build"], false));
    }
}
