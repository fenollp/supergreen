//! Does `rustc` write `--cfg`s (or `--check-cfg`s) into `.rmeta` files in the order it got them?
//!
//! rustcs from at least 1.73 to 1.98 (and nightlies up to 2026-07-24) do: a doc comment's links
//! to items gone with their cfg get resolved in the order of the `--cfg`s (and `--check-cfg`s),
//! and written so. 1.99 doesn't, likely since <https://github.com/rust-lang/rust/pull/159718>.
//! `--check-cfg` asks for `-Zunstable-options` before 1.80: there cargo doesn't pass them.

pub(super) const SCRIPT: &str = r#"cat >c.rs <<'EOF'
#[cfg(a)] pub fn a() {}
#[cfg(b)] pub fn b() {}
/// [a] [b]
pub fn c() {}
EOF
c() { mkdir "$1"; rustc --crate-type=lib --crate-name=c --emit=metadata --out-dir "$@" c.rs; }
c ab --cfg a --cfg b
c ba --cfg b --cfg a
cmp -s ab/libc.rmeta ba/libc.rmeta || { echo true; exit; }
if c kab --check-cfg 'cfg(a)' --check-cfg 'cfg(b)' 2>/dev/null; then
  c kba --check-cfg 'cfg(b)' --check-cfg 'cfg(a)'
  cmp -s kab/libc.rmeta kba/libc.rmeta || { echo true; exit; }
fi
echo false"#;
