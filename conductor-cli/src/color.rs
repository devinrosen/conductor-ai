//! Color for the CLI's text output: whether to use it, and what the colors mean.

use std::io::IsTerminal;

use anstream::{AutoStream, ColorChoice};
use anstyle::{AnsiColor, Style};
use clap::ValueEnum;

/// Something failed or is stuck until a person acts.
pub(crate) const ATTENTION: Style = AnsiColor::Red.on_default();
/// Waits for a person's answer.
pub(crate) const WAITING_FOR_PERSON: Style = AnsiColor::Yellow.on_default();
/// In progress.
pub(crate) const ACTIVE: Style = AnsiColor::Cyan.on_default();
/// Nothing to look at now.
pub(crate) const MUTED: Style = Style::new().dimmed();
/// The terminal's own text color.
pub(crate) const DEFAULT: Style = Style::new();

/// The value of a `--color` flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorWhen {
    /// Only on a terminal, and not when `NO_COLOR` is set
    #[default]
    Auto,
    /// Even when piped or with `NO_COLOR` set
    Always,
    /// No color
    Never,
}

/// Styles text, or leaves it as it is when color is off.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Painter {
    enabled: bool,
}

impl Painter {
    pub(crate) fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    /// The painter for text printed to stdout.
    pub(crate) fn stdout(when: ColorWhen) -> Self {
        let stdout = std::io::stdout();
        // Covers `NO_COLOR`, `CLICOLOR=0` and `TERM=dumb`.
        let env_allows = AutoStream::choice(&stdout) != ColorChoice::Never;
        Self::new(use_color(when, stdout.is_terminal(), env_allows))
    }

    /// `text` in `style`. Pad `text` first: the codes count as characters in a format width.
    pub(crate) fn paint(self, text: &str, style: Style) -> String {
        if self.enabled && !style.is_plain() {
            format!("{style}{text}{style:#}")
        } else {
            text.to_string()
        }
    }
}

/// `auto` asks for a terminal as well as the environment's consent: with `CLICOLOR_FORCE` set
/// anstream allows color in a pipe, and piped output must stay plain.
fn use_color(when: ColorWhen, is_terminal: bool, env_allows: bool) -> bool {
    match when {
        ColorWhen::Auto => is_terminal && env_allows,
        ColorWhen::Always => true,
        ColorWhen::Never => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_needs_a_terminal_and_the_environment_and_the_others_ignore_both() {
        for is_terminal in [false, true] {
            for env_allows in [false, true] {
                assert_eq!(
                    use_color(ColorWhen::Auto, is_terminal, env_allows),
                    is_terminal && env_allows
                );
                assert!(use_color(ColorWhen::Always, is_terminal, env_allows));
                assert!(!use_color(ColorWhen::Never, is_terminal, env_allows));
            }
        }
    }

    #[test]
    fn paint_adds_codes_only_when_enabled_and_styled() {
        let off = Painter::new(false);
        assert_eq!(off.paint("failed   ", ATTENTION), "failed   ");
        let on = Painter::new(true);
        assert_eq!(on.paint("ready", DEFAULT), "ready");
        for style in [ATTENTION, WAITING_FOR_PERSON, ACTIVE, MUTED] {
            let painted = on.paint("failed   ", style);
            assert!(painted.starts_with('\x1b'), "{painted:?}");
            assert_eq!(
                anstream::adapter::strip_str(&painted).to_string(),
                "failed   "
            );
        }
    }
}
