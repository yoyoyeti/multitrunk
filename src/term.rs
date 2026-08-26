//! Minimal terminal styling for human-facing output.
//!
//! Respects `NO_COLOR`, `TERM=dumb`, and non-TTY stdout. No external deps.

use std::fmt::{self, Display, Formatter};
use std::io::IsTerminal;

/// Whether human-facing stdout should use ANSI color.
pub fn stdout_color_enabled() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if matches!(std::env::var_os("TERM").as_deref(), Some(t) if t == "dumb") {
        return false;
    }
    std::io::stdout().is_terminal()
}

#[derive(Clone, Copy)]
pub struct Style {
    color: bool,
}

impl Style {
    pub fn new(color: bool) -> Self {
        Self { color }
    }

    pub fn paint(self, code: &'static str, text: impl Display) -> Painted {
        Painted {
            color: self.color,
            code,
            text: text.to_string(),
        }
    }

    pub fn bold(self, text: impl Display) -> Painted {
        self.paint("1", text)
    }

    pub fn dim(self, text: impl Display) -> Painted {
        self.paint("2", text)
    }

    pub fn cyan(self, text: impl Display) -> Painted {
        self.paint("36", text)
    }

    pub fn green(self, text: impl Display) -> Painted {
        self.paint("32", text)
    }

    pub fn yellow(self, text: impl Display) -> Painted {
        self.paint("33", text)
    }

    pub fn red(self, text: impl Display) -> Painted {
        self.paint("31", text)
    }

    pub fn magenta(self, text: impl Display) -> Painted {
        self.paint("35", text)
    }
}

pub struct Painted {
    color: bool,
    code: &'static str,
    text: String,
}

impl Display for Painted {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.color {
            write!(f, "\x1b[{}m{}\x1b[0m", self.code, self.text)
        } else {
            f.write_str(&self.text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_without_color_is_plain() {
        let s = Style::new(false);
        assert_eq!(s.red("dirty").to_string(), "dirty");
    }

    #[test]
    fn paint_with_color_wraps_ansi() {
        let s = Style::new(true);
        assert_eq!(s.red("dirty").to_string(), "\x1b[31mdirty\x1b[0m");
    }
}
