#[cfg(test)]
use camino::{Utf8Path, Utf8PathBuf};

use crate::dirs::{Paths, replace_tokens};

const VIRTUAL_WROOT: &str = "/work/";

/// Bare `VIRTUAL_WROOT` ie. `"/work"`
#[must_use]
pub(crate) fn virtual_wroot() -> &'static str {
    VIRTUAL_WROOT.trim_end_matches('/')
}

impl Paths {
    pub(crate) fn un_rewrite_wroot_str(&self, txt: &str) -> String {
        let wroot = format!("{}/", self.wroot);
        let txt = replace_tokens(txt, VIRTUAL_WROOT, &wroot, false);
        replace_tokens(&txt, virtual_wroot(), self.wroot.as_str(), true)
    }

    pub(crate) fn rewrite_wroot_str(&self, txt: &str) -> String {
        let wroot = format!("{}/", self.wroot);
        let txt = replace_tokens(txt, &wroot, VIRTUAL_WROOT, false);
        replace_tokens(&txt, self.wroot.as_str(), virtual_wroot(), true)
    }

    #[cfg(test)]
    fn rewrite_wroot(&self, path: &Utf8Path) -> Utf8PathBuf {
        match path.strip_prefix(&self.wroot) {
            Ok(rel) if rel.as_str().is_empty() => virtual_wroot().into(),
            Ok(rel) => Utf8Path::new(VIRTUAL_WROOT).join(rel),
            Err(_) => path.to_owned(),
        }
    }
}

#[cfg(test)]
mod home_away_from_home {
    use camino::Utf8PathBuf;

    use super::Paths;

    #[test]
    fn virtual_wroot_pins_local_paths() {
        let wroot: Utf8PathBuf = "/some/path".into();
        let paths = Paths { wroot: wroot.clone(), ..Default::default() };

        assert_eq!(paths.rewrite_wroot(&wroot.join("src/lib.rs")), "/work/src/lib.rs");
        assert_eq!(
            paths.un_rewrite_wroot_str("/work/src/lib.rs"),
            wroot.join("src/lib.rs").as_str()
        );

        // Bare workspace root, no trailing path segment
        assert_eq!(paths.rewrite_wroot(&wroot), "/work");
        assert_eq!(paths.rewrite_wroot_str(&format!("WORKDIR {wroot}")), "WORKDIR /work");
        assert_eq!(paths.un_rewrite_wroot_str("WORKDIR /work"), format!("WORKDIR {wroot}"));
        assert_eq!(
            paths.rewrite_wroot_str(&format!("CARGO_MANIFEST_DIR={wroot}")),
            "CARGO_MANIFEST_DIR=/work"
        );
        assert_eq!(
            paths.un_rewrite_wroot_str("CARGO_MANIFEST_DIR=/work"),
            format!("CARGO_MANIFEST_DIR={wroot}")
        );

        assert_eq!(
            paths.rewrite_wroot_str(&format!("CARGO_MANIFEST_DIR={wroot}/thing")),
            "CARGO_MANIFEST_DIR=/work/thing"
        );
        assert_eq!(
            paths.un_rewrite_wroot_str("CARGO_MANIFEST_DIR=/work/thing"),
            format!("CARGO_MANIFEST_DIR={wroot}/thing")
        );

        // The workspace root as prefix of a longer name must not match
        assert_eq!(paths.rewrite_wroot_str(&format!("{wroot}.bak/x")), format!("{wroot}.bak/x"));
        assert_eq!(paths.rewrite_wroot_str(&format!("{wroot}2/x")), format!("{wroot}2/x"));
        assert_eq!(paths.un_rewrite_wroot_str("/workspace/x"), "/workspace/x");

        let unrelated =
            "$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/anyhow-1.0.100/src/lib.rs";
        assert_eq!(paths.rewrite_wroot_str(unrelated), unrelated);
        assert_eq!(paths.un_rewrite_wroot_str(unrelated), unrelated);
    }
}
