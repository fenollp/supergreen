//! What we print gets colors the way cargo decides: `$CARGO_TERM_COLOR` then the terminal.

use std::io::{self, IsTerminal};

use termimad::{
    CompoundStyle, MadSkin,
    crossterm::style::{Attribute, Color},
    terminal_size,
};

use crate::{cargo_arguments::ColorMode, green::Green, redact::Vars};

impl Vars {
    /// Whether what we print on stdout gets colors, the way cargo decides it: `$CARGO_TERM_COLOR`
    /// when it says so (that's how CI logs get theirs, not being terminals), else terminals only
    /// and unless `$NO_COLOR`.
    #[must_use]
    pub(crate) fn color(&self) -> bool {
        self.color_on(None, io::stdout().is_terminal())
    }

    /// Same, for what we print on stderr (warnings)
    #[must_use]
    fn color_stderr(&self) -> bool {
        self.color_on(None, io::stderr().is_terminal())
    }

    /// Same, when cargo was given a `--color <WHEN>` flag (which wins over `$CARGO_TERM_COLOR`)
    #[must_use]
    pub(crate) fn color_stderr_flagged(&self, flag: Option<ColorMode>) -> bool {
        self.color_on(flag, io::stderr().is_terminal())
    }

    #[must_use]
    fn color_on(&self, flag: Option<ColorMode>, terminal: bool) -> bool {
        wants_colors(
            flag.map(ColorMode::as_str).or_else(|| self.get_nonempty(CARGO_TERM_COLOR!())),
            self.get_nonempty(NO_COLOR!()),
            terminal,
        )
    }
}

/// What a warning looks like, the way cargo shows its own: a bold yellow `warning:` then the message.
#[must_use]
fn warning_line(color: bool, message: &str) -> String {
    labelled_line(color, Color::Yellow, "warning", message) // Cargo's WARN
}

/// Same, for errors: a bold red `error:` then the message.
#[must_use]
fn error_line(color: bool, message: &str) -> String {
    labelled_line(color, Color::Red, "error", message) // Cargo's ERROR
}

#[must_use]
fn labelled_line(color: bool, hue: Color, label: &str, message: &str) -> String {
    let label = if color {
        let mut style = CompoundStyle::with_fg(hue);
        style.add_attr(Attribute::Bold);
        style.apply_to(label).to_string()
    } else {
        label.to_owned()
    };
    format!("{label}: {message}")
}

impl Green {
    /// Tell the user something is off, without stopping: on stderr, and in the logs.
    ///
    /// Wrappers have the plugin print it, once the build is over: cargo takes what they print for
    /// `rustc`'s, so it would show it again on each later build that finds that crate fresh.
    pub(crate) fn warn(&self, message: &str) {
        log::warn!("{message}");
        if let Some(chitchat) = self.computed.paths.chitchat() {
            chitchat.warn(message);
        } else {
            eprintln!("{}", warning_line(self.env.color_stderr(), message));
        }
    }

    /// Same, for what we're stopping on. Wrappers do print it: cargo shows it along with the crate
    /// that failed, and never again as it has to build that crate anew.
    pub(crate) fn fail(&self, message: &str) {
        log::error!("{message}");
        eprintln!("{}", error_line(self.env.color_stderr(), message));
    }
}

#[cfg(test)]
mod diagnostics_are_cargo_shaped {
    use super::{error_line, warning_line};

    #[test]
    fn plain() {
        assert_eq!(warning_line(false, "it is off"), "warning: it is off");
        assert_eq!(error_line(false, "it broke"), "error: it broke");
    }

    #[test]
    fn colored() {
        for (line, label) in
            [(warning_line(true, "it is off"), "warning"), (error_line(true, "it is off"), "error")]
        {
            assert!(line.starts_with('\u{1b}'), "{line:?}");
            assert!(line.contains(label), "{line:?}");
            assert!(line.ends_with(": it is off"), "{line:?}");
        }
    }
}

#[must_use]
fn wants_colors(term_color: Option<&str>, no_color: Option<&str>, terminal: bool) -> bool {
    match term_color {
        Some("always") => true,
        Some("never") => false,
        _ => terminal && no_color.is_none_or(str::is_empty),
    }
}

#[cfg(test)]
#[test_case::test_case(Some("always"), None, false => true)]
#[test_case::test_case(Some("always"), None, true => true)]
#[test_case::test_case(Some("never"), None, true => false)]
#[test_case::test_case(Some("never"), None, false => false)]
#[test_case::test_case(Some("auto"), None, true => true)]
#[test_case::test_case(Some("auto"), None, false => false)]
#[test_case::test_case(Some("auto"), Some("1"), true => false)]
#[test_case::test_case(None, None, true => true)]
#[test_case::test_case(None, None, false => false)]
#[test_case::test_case(None, Some("1"), true => false)]
#[test_case::test_case(None, Some(""), true => true)]
#[test_case::test_case(Some("nonsense"), None, false => false)]
fn colors_follow_cargo_then_the_terminal(
    term_color: Option<&str>,
    no_color: Option<&str>,
    terminal: bool,
) -> bool {
    wants_colors(term_color, no_color, terminal)
}

/// How reports get laid out: our text goes through `skin`, what's not ours stays as it came.
pub(crate) struct Paint {
    /// Wraps paragraphs, shows `*labels:*` and what's between backticks
    skin: MadSkin,
    pub(crate) title: CompoundStyle,
    pub(crate) label: CompoundStyle,
    pub(crate) ok: CompoundStyle,
    pub(crate) skip: CompoundStyle,
    pub(crate) fail: CompoundStyle,
    /// Cargo's NOTE
    pub(crate) note: CompoundStyle,
    width: usize,
}

impl Paint {
    const MAX_WIDTH: usize = 100;
    /// Where the details of a check start
    pub(crate) const INDENT: usize = 8;

    #[must_use]
    pub(crate) fn plain(width: usize) -> Self {
        let none = CompoundStyle::default;
        let (title, label, ok, skip, fail, note) = (none(), none(), none(), none(), none(), none());
        Self { skin: MadSkin::no_style(), title, label, ok, skip, fail, note, width }
    }

    /// Colored when `color` (see [`Vars::color`]), as wide as the terminal up to `MAX_WIDTH`
    #[must_use]
    pub(crate) fn for_stdout(color: bool) -> Self {
        Self::new(color, io::stdout().is_terminal())
    }

    /// Same, for what we print on stderr (see [`Vars::color_stderr`])
    #[must_use]
    pub(crate) fn for_stderr(color: bool) -> Self {
        Self::new(color, io::stderr().is_terminal())
    }

    #[must_use]
    fn new(color: bool, terminal: bool) -> Self {
        if !color {
            return Self::plain(Self::MAX_WIDTH);
        }

        // Cargo's palette, named as in its src/cargo/util/style.rs: there it's anstyle's bright
        // colors, which are crossterm's plain ones.
        let bold = |color| {
            let mut style = CompoundStyle::with_fg(color);
            style.add_attr(Attribute::Bold);
            style
        };
        let label = CompoundStyle::with_fg(Color::Blue); // Not cargo's

        let inline_code = bold(Color::Cyan); // LITERAL
        let skin = MadSkin { italic: label, inline_code, ..Default::default() };

        Self {
            skin,
            title: bold(Color::Green), // HEADER
            label,
            ok: bold(Color::Green),    // GOOD
            skip: bold(Color::Yellow), // WARN
            fail: bold(Color::Red),    // ERROR
            note: bold(Color::Cyan),   // NOTE
            width: if terminal {
                (terminal_size().0 as usize).min(Self::MAX_WIDTH)
            } else {
                Self::MAX_WIDTH // CI logs have colors but no terminal to measure
            },
        }
    }

    /// A title, a blank line, then `body` as it came. Only the title when there's no body.
    #[must_use]
    pub(crate) fn section(&self, title: &str, body: &str) -> String {
        let mut text = format!("{}\n", self.title.apply_to(title));
        if body.trim_end().is_empty() {
            return text;
        }
        text.push('\n');
        for line in body.trim_end().lines() {
            text.push_str(format!("  {line}").trim_end());
            text.push('\n');
        }
        text
    }

    /// Markdown wrapped to fit, every line starting at `indent`
    #[must_use]
    pub(crate) fn paragraph(&self, indent: usize, markdown: &str) -> String {
        let pad = " ".repeat(indent);
        let width = self.width.saturating_sub(indent).max(20);
        let wrapped = self.skin.text(markdown, Some(width)).to_string();
        wrapped.lines().map(|line| format!("{pad}{}\n", line.trim_end())).collect()
    }
}

#[cfg(test)]
mod the_flag_wins {
    use crate::{cargo_arguments::ColorMode, redact::Vars};

    #[test]
    fn over_the_environment() {
        let env = Vars::from([("CARGO_TERM_COLOR", "never")]);
        assert!(env.color_on(Some(ColorMode::Always), false));
        assert!(!env.color_on(None, true));
        assert!(env.color_on(Some(ColorMode::Auto), true), "auto is the terminal's call");
        assert!(
            !Vars::from([("CARGO_TERM_COLOR", "always")]).color_on(Some(ColorMode::Never), true)
        );
    }
}
