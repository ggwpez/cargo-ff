//! Tiny styling layer for rustc-flavored warnings on stderr. Off when
//! stderr is not a tty, when `NO_COLOR` is set, or when output is being
//! captured (CI logs etc.). `CLICOLOR_FORCE=1` overrides and forces on.

use anstyle::{AnsiColor, Style};
use std::sync::OnceLock;

/// Pre-configured styles matching rustc's diagnostic colors: bold
/// yellow `warning:`, cyan frame (`-->`, `=`), bold cyan `note:` /
/// `help:`.
#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub warning: Style,
    pub frame: Style,
    pub note: Style,
    pub help: Style,
}

impl Palette {
    fn colored() -> Self {
        let cyan = Style::new().fg_color(Some(AnsiColor::Cyan.into()));
        Self {
            warning: Style::new().bold().fg_color(Some(AnsiColor::Yellow.into())),
            frame: cyan,
            note: cyan.bold(),
            help: cyan.bold(),
        }
    }

    fn plain() -> Self {
        Self {
            warning: Style::new(),
            frame: Style::new(),
            note: Style::new(),
            help: Style::new(),
        }
    }
}

pub(crate) fn palette() -> &'static Palette {
    static CACHE: OnceLock<Palette> = OnceLock::new();
    CACHE.get_or_init(|| {
        if should_color() {
            Palette::colored()
        } else {
            Palette::plain()
        }
    })
}

/// `CLICOLOR_FORCE` (any non-empty value other than `"0"`) wins — useful when
/// piping to a pager or CI log viewer that supports color. Otherwise a
/// non-empty `NO_COLOR` disables color, matching the no-color.org convention.
/// Falls back to stderr-is-tty as the default heuristic.
fn should_color() -> bool {
    use std::io::IsTerminal;
    let force = std::env::var_os("CLICOLOR_FORCE");
    let no_color = std::env::var_os("NO_COLOR");
    should_color_with(
        force.as_deref(),
        no_color.as_deref(),
        std::io::stderr().is_terminal(),
    )
}

fn should_color_with(
    clicolor_force: Option<&std::ffi::OsStr>,
    no_color: Option<&std::ffi::OsStr>,
    is_tty: bool,
) -> bool {
    if let Some(v) = clicolor_force
        && !v.is_empty()
        && v != "0"
    {
        return true;
    }
    if let Some(v) = no_color
        && !v.is_empty()
    {
        return false;
    }
    is_tty
}

#[cfg(test)]
mod tests {
    use super::should_color_with;
    use std::ffi::OsStr;

    #[test]
    fn color_env_precedence_and_empty_values() {
        let s = OsStr::new;
        // Default follows TTY.
        assert!(should_color_with(None, None, true));
        assert!(!should_color_with(None, None, false));

        // Empty CLICOLOR_FORCE or "0" does not force color.
        assert!(!should_color_with(Some(s("")), None, false));
        assert!(!should_color_with(Some(s("0")), None, false));
        assert!(should_color_with(Some(s("1")), None, false));

        // Non-empty NO_COLOR disables color on a TTY; empty NO_COLOR has no effect.
        assert!(should_color_with(None, Some(s("")), true));
        assert!(!should_color_with(None, Some(s("1")), true));

        // CLICOLOR_FORCE overrides NO_COLOR.
        assert!(should_color_with(Some(s("1")), Some(s("1")), false));
    }
}
