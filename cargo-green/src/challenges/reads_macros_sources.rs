//! Does `rustc` read the sources of the crates whose macros it expands, making other bits
//! without them?
//!
//! `format_args!` (so `format!`, `write!`, ...) in a crate's `macro_rules!`, expanded in another
//! crate, gets spans that depend on whether rustc can read the macro's sources there, and on what
//! they hold. These spans make it into crates' hashes. A rustc bug, as:
//! 1. rustc reads a file that isn't one of its inputs;
//! 2. its dep-info (`.d`) doesn't list that file, so cargo, sccache or Bazel can't know what it
//!    makes depends on it;
//! 3. the bits change when `cargo clean gc` removed the registry's sources, or when someone edited
//!    them (appending a comment is enough).
//!
//! Two causes:
//! * `format!("{}", x)`: since 1.70 (1.69 makes the same bits), from
//!   <https://github.com/rust-lang/rust/pull/109664>. A placeholder's span falls back to its
//!   argument's when the dependency's file can't be read: `-Zdump-mir` shows `2:63: 2:65` (the
//!   `{}`) against `2:68: 2:69` (the `x`). Still so with nightly-2026-12-18.
//! * `format!("x")`, without placeholders: since 1.89, from
//!   <https://github.com/rust-lang/rust/pull/142594> (see
//!   <https://github.com/rust-lang/rust/issues/153898>), fixed by
//!   <https://github.com/rust-lang/rust/pull/166377> (merged 2026-11-27: nightly-2026-12-18 makes
//!   the same bits).
//!
//! Reported as <https://github.com/rust-lang/rust/issues/167367>, all of it fixed by
//! <https://github.com/rust-lang/rust/pull/167732> (untried here): imported format strings' spans
//! then point at their whole literal. Not reading imported files' snippets at all would do too,
//! but was turned down there for less precise error messages.
//!
//! Until then builds get their dependencies' sources mounted, the only way around: bigger cache
//! keys, more misses. Once fixed: builds in containers, sandboxes or elsewhere make the same bits
//! as local ones, so shared caches hit; no chain of rebuilds downstream (crates' hashes cover
//! their dependencies'); and checking builds are reproducible no longer depends on whether
//! `rust-src` is installed.

pub(super) const SCRIPT: &str = r#"mkdir a
cat >a/lib.rs <<'EOF'
#[macro_export]
macro_rules! m { () => {
  pub fn f(x: u8) -> String { format!("{}", x) }
  pub fn g() -> String { format!("x") }
} }
EOF
echo 'a::m!();' >b.rs
rustc --edition=2021 --crate-type=lib --crate-name=a --emit=metadata -o liba.rmeta a/lib.rs
b() { mkdir "$1"; rustc --edition=2021 --crate-type=lib --crate-name=b --emit=metadata --extern a=liba.rmeta --out-dir "$1" b.rs; }
b with
mv a away
b without
cmp -s with/libb.rmeta without/libb.rmeta && echo false || echo true"#;
