//! Says why a stored result was not reused, in the words of the recipe.

use std::fmt::{self, Display, Formatter};

use serde::{Deserialize, Serialize};

use crate::md::MdId;

/// What made a stored result one of another recipe
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Change {
    /// Its own recipe changed: named after what changed (eg. `env FOO`, `base image`)
    Own(String),
    /// That dependency's own recipe changed (and maybe others' after it)
    Dep(MdId),
}

impl Display for Change {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Own(why) => write!(f, "{why}"),
            Self::Dep(mdid) => write!(f, "dependency {mdid}"),
        }
    }
}

/// How much of a recipe line gets shown.
const WIDTH: usize = 110;

/// Names the first change between two recipes, `had` (stored) and `wants`, and shows it.
///
/// Recipes are written line by line and in a stable order, so the first line that differs is
/// the change that cost us the result: what it *is* reads off the line itself.
#[must_use]
pub(crate) fn first_change(had: &str, wants: &str) -> (String, [String; 2]) {
    let (mut had, mut wants) = (had.lines(), wants.lines());
    loop {
        let (a, b) = (had.next(), wants.next());
        if a == b {
            if a.is_none() {
                // Same lines: nothing to explain, which is a caller's bug.
                return ("recipe".to_owned(), [String::new(), String::new()]);
            }
            continue;
        }
        let (a, b) = (a.unwrap_or_default(), b.unwrap_or_default());
        // `rustc` calls run long: show around where they part, not their whole.
        let at = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
        return (name_of(a, b), [format!("- {}", around(a, at)), format!("+ {}", around(b, at))]);
    }
}

/// The stretch of a line around the character `at`, elided on either side as needed.
#[must_use]
fn around(line: &str, at: usize) -> String {
    let line = line.trim_end();
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= WIDTH {
        return line.to_owned();
    }
    let start = at.saturating_sub(WIDTH / 3).min(chars.len().saturating_sub(WIDTH));
    let end = (start + WIDTH).min(chars.len());
    let elided = |yes| if yes { "…" } else { "" };
    format!(
        "{}{}{}",
        elided(start != 0),
        chars[start..end].iter().collect::<String>().trim(),
        elided(end != chars.len())
    )
}

/// Reads back what a recipe line is about, so a change reads as a cause and not as a diff.
#[must_use]
fn name_of(had: &str, wants: &str) -> String {
    for line in [wants, had] {
        let trimmed = line.trim_start().trim_end_matches(&[' ', '\\'][..]);
        if line.starts_with("FROM ") {
            return "base image".to_owned();
        }
        if trimmed.contains("apt-get ") || trimmed.contains("apk add") {
            return "system packages".to_owned();
        }
        if trimmed.contains("rustup component") {
            return "toolchain components".to_owned();
        }
        if trimmed.contains("rustup ") || trimmed.contains("RUSTUP_TOOLCHAIN=") {
            return "toolchain".to_owned();
        }
        if let Some(assignment) = trimmed.strip_prefix("env ").unwrap_or(trimmed).split(' ').next()
            && let Some((var, _)) = assignment.split_once('=')
            && !var.is_empty()
            && var.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return format!("env {var}");
        }
        if trimmed.starts_with("rustc ") {
            return "rustc call".to_owned();
        }
        if trimmed.starts_with("--mount=") {
            return "mounted dependency".to_owned();
        }
        if trimmed.starts_with("ADD ") || trimmed.starts_with("COPY ") {
            return "sources".to_owned();
        }
    }
    "recipe".to_owned()
}

#[test]
fn changes_are_named_after_what_their_line_is_about() {
    let recipe = "FROM rust AS rust-base
RUN \\
  --mount=from=out-1111111111111111,source=/libx.rlib,dst=/libx.rlib \\
    env CARGO_PKG_NAME=mycrate \\
      rustc --crate-name mycrate src/lib.rs
";
    for (what, change) in [
        ("base image", recipe.replace("FROM rust ", "FROM rust:1.42 ")),
        ("mounted dependency", recipe.replace("libx.rlib,", "liby.rlib,")),
        ("env CARGO_PKG_NAME", recipe.replace("=mycrate", "=other")),
        ("rustc call", recipe.replace("src/lib.rs", "src/main.rs")),
    ] {
        let (why, diff) = first_change(recipe, &change);
        assert_eq!(why, what, "{diff:?}");
        assert!(diff[0].starts_with("- ") && diff[1].starts_with("+ "), "{diff:?}");
    }
}

#[test]
fn long_lines_are_shown_around_where_they_part() {
    let had = format!("rustc {} --cfg a", "-C x ".repeat(50));
    let wants = format!("rustc {} --cfg b", "-C x ".repeat(50));
    let (why, [minus, plus]) = first_change(&had, &wants);
    assert_eq!(why, "rustc call");
    assert!(minus.starts_with("- …") && minus.ends_with("--cfg a"), "{minus}");
    assert!(plus.ends_with("--cfg b"), "{plus}");
}
