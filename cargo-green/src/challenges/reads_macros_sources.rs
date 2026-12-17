//! Does `rustc` read the sources of the crates whose macros it expands, making other bits
//! without them?
//!
//! `format_args!` (so `format!`, `write!`, ...) in a crate's `macro_rules!`, expanded in
//! another crate, gets spans depending on whether rustc can read the macro's sources (there,
//! and unchanged). These spans make it into crates' hashes, and dep-info files don't list
//! these sources. Since 1.70 for format strings with arguments (rust-lang/rust#109664), and
//! since 1.89 for any (rust-lang/rust#142594, fixed by rust-lang/rust#166377). Reported as
//! rust-lang/rust#167367, the rest fixed by rust-lang/rust#167732.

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
