//! Tools around cargo's dep-info files

use camino::Utf8PathBuf;

/// Is this a dep-info filename
#[must_use]
pub(crate) fn is_dotd(fname: impl AsRef<str>) -> bool {
    fname.as_ref().ends_with(".d")
}

/// Produce a dep-info dependency on an environment variable binding
#[must_use]
pub(crate) fn env_dep(key: &str, val: &str) -> String {
    format!("# env-dep:{key}={val}\n")
}

/// The files a dep-info lists, each on a line of its own (as `path:`), as rustc writes them
pub(crate) fn listed(dotd: &str) -> impl Iterator<Item = Utf8PathBuf> + '_ {
    dotd.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.strip_suffix(':'))
        .filter(|path| !path.is_empty())
        .map(|path| path.replace("\\ ", " ").into())
}

#[test]
fn lists_files_rustc_read() {
    let dotd = "/t/deps/liba-1.rmeta: src/lib.rs src/a\\ b.rs /o/gen.rs\n\nsrc/lib.rs:\nsrc/a\\ b.rs:\n/o/gen.rs:\n\n# env-dep:X=1\n";
    let files: Vec<_> = listed(dotd).collect();
    assert_eq!(files, ["src/lib.rs", "src/a b.rs", "/o/gen.rs"]);
}
