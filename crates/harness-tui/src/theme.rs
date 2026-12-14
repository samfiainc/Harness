//! Colour themes. Every style used by the render layer comes from a [`Theme`].

use std::{fmt, str::FromStr};

use ratatui::style::{Color, Modifier, Style};

/// The selectable built-in themes.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ThemeName {
    #[default]
    Dark,
    Light,
    /// Uses terminal attributes only (bold, dim, italic, underline, reverse).
    NoColor,
}

impl ThemeName {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::NoColor];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::NoColor => "no-color",
        }
    }

    /// The theme after this one, used by a bare `/theme` to cycle.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::NoColor,
            Self::NoColor => Self::Dark,
        }
    }

    /// Resolves the startup theme: an explicit flag wins, then `NO_COLOR` (any non-empty
    /// value, per <https://no-color.org>), then `HARNESS_THEME`, then the dark default.
    #[must_use]
    pub fn resolve(
        flag: Option<Self>,
        no_color: Option<&str>,
        harness_theme: Option<&str>,
    ) -> Self {
        if let Some(flag) = flag {
            return flag;
        }
        if no_color.is_some_and(|value| !value.is_empty()) {
            return Self::NoColor;
        }
        harness_theme.and_then(|value| value.parse().ok()).unwrap_or_default()
    }

    /// [`ThemeName::resolve`] against the process environment.
    #[must_use]
    pub fn from_env(flag: Option<Self>) -> Self {
        let no_color = std::env::var("NO_COLOR").ok();
        let theme = std::env::var("HARNESS_THEME").ok();
        Self::resolve(flag, no_color.as_deref(), theme.as_deref())
    }
}

impl fmt::Display for ThemeName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Returned when a theme name is not one of the built-ins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownTheme(pub String);

impl fmt::Display for UnknownTheme {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown theme `{}`; expected dark, light, or no-color", self.0)
    }
}

impl std::error::Error for UnknownTheme {}

impl FromStr for ThemeName {
    type Err = UnknownTheme;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            "no-color" | "nocolor" | "no_color" | "none" | "mono" => Ok(Self::NoColor),
            other => Err(UnknownTheme(other.to_owned())),
        }
    }
}

/// Styles for every visual element. Construct with [`Theme::named`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Theme {
    pub name: ThemeName,
    pub text: Style,
    pub dim: Style,
    pub accent: Style,
    pub user: Style,
    pub assistant: Style,
    pub system: Style,
    pub thinking: Style,
    pub heading: Style,
    pub strong: Style,
    pub emphasis: Style,
    pub strike: Style,
    pub inline_code: Style,
    pub code_block: Style,
    pub code_label: Style,
    pub quote: Style,
    pub link: Style,
    pub link_url: Style,
    pub list_marker: Style,
    pub rule: Style,
    pub table_border: Style,
    pub table_header: Style,
    pub syntax_keyword: Style,
    pub syntax_string: Style,
    pub syntax_comment: Style,
    pub syntax_number: Style,
    pub syntax_type: Style,
    pub syntax_function: Style,
    pub syntax_key: Style,
    pub syntax_punctuation: Style,
    pub diff_added: Style,
    pub diff_removed: Style,
    pub diff_hunk: Style,
    pub diff_meta: Style,
    pub tool_name: Style,
    pub tool_running: Style,
    pub tool_ok: Style,
    pub tool_error: Style,
    pub tool_output: Style,
    pub info: Style,
    pub warning: Style,
    pub error: Style,
    pub border: Style,
    pub border_focus: Style,
    pub status_bar: Style,
    pub status_key: Style,
    /// The permission mode in the status bar.
    pub mode: Style,
    /// The permission mode when nothing asks first (`auto`): deliberately loud.
    pub mode_auto: Style,
    pub popup: Style,
    pub popup_selected: Style,
    pub modal_border: Style,
}

impl Default for Theme {
    fn default() -> Self {
        Self::named(ThemeName::default())
    }
}

impl Theme {
    #[must_use]
    pub fn named(name: ThemeName) -> Self {
        match name {
            ThemeName::Dark => Self::dark(),
            ThemeName::Light => Self::light(),
            ThemeName::NoColor => Self::no_color(),
        }
    }

    fn dark() -> Self {
        let base = Style::new();
        let fg = |color| Style::new().fg(color);
        let code_bg = Color::Indexed(235);
        Self {
            name: ThemeName::Dark,
            text: base,
            dim: fg(Color::DarkGray),
            accent: fg(Color::LightGreen).add_modifier(Modifier::BOLD),
            user: fg(Color::LightCyan).add_modifier(Modifier::BOLD),
            assistant: fg(Color::LightGreen).add_modifier(Modifier::BOLD),
            system: fg(Color::Yellow).add_modifier(Modifier::BOLD),
            thinking: fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
            heading: fg(Color::LightBlue).add_modifier(Modifier::BOLD),
            strong: base.add_modifier(Modifier::BOLD),
            emphasis: base.add_modifier(Modifier::ITALIC),
            strike: base.add_modifier(Modifier::CROSSED_OUT),
            inline_code: fg(Color::LightYellow).bg(code_bg),
            code_block: fg(Color::Gray).bg(code_bg),
            code_label: fg(Color::Black).bg(Color::Indexed(244)),
            quote: fg(Color::Gray).add_modifier(Modifier::ITALIC),
            link: fg(Color::LightBlue).add_modifier(Modifier::UNDERLINED),
            link_url: fg(Color::DarkGray),
            list_marker: fg(Color::LightCyan),
            rule: fg(Color::DarkGray),
            table_border: fg(Color::DarkGray),
            table_header: base.add_modifier(Modifier::BOLD),
            syntax_keyword: fg(Color::LightMagenta),
            syntax_string: fg(Color::LightGreen),
            syntax_comment: fg(Color::Indexed(244)).add_modifier(Modifier::ITALIC),
            syntax_number: fg(Color::LightYellow),
            syntax_type: fg(Color::LightCyan),
            syntax_function: fg(Color::LightBlue),
            syntax_key: fg(Color::LightBlue),
            syntax_punctuation: fg(Color::Gray),
            diff_added: fg(Color::LightGreen).bg(Color::Indexed(22)),
            diff_removed: fg(Color::LightRed).bg(Color::Indexed(52)),
            diff_hunk: fg(Color::LightCyan),
            diff_meta: fg(Color::DarkGray).add_modifier(Modifier::BOLD),
            tool_name: base.add_modifier(Modifier::BOLD),
            tool_running: fg(Color::Yellow),
            tool_ok: fg(Color::Green),
            tool_error: fg(Color::LightRed),
            tool_output: fg(Color::Gray),
            info: fg(Color::LightBlue),
            warning: fg(Color::Yellow),
            error: fg(Color::LightRed),
            border: fg(Color::DarkGray),
            border_focus: fg(Color::LightCyan),
            status_bar: fg(Color::Gray),
            status_key: fg(Color::LightCyan),
            mode: fg(Color::LightCyan),
            mode_auto: fg(Color::Black).bg(Color::LightRed).add_modifier(Modifier::BOLD),
            popup: fg(Color::Gray).bg(Color::Indexed(236)),
            popup_selected: fg(Color::Black).bg(Color::LightCyan),
            modal_border: fg(Color::Yellow),
        }
    }

    fn light() -> Self {
        let base = Style::new();
        let fg = |color| Style::new().fg(color);
        let code_bg = Color::Indexed(254);
        Self {
            name: ThemeName::Light,
            text: base,
            dim: fg(Color::Indexed(244)),
            accent: fg(Color::Indexed(28)).add_modifier(Modifier::BOLD),
            user: fg(Color::Indexed(25)).add_modifier(Modifier::BOLD),
            assistant: fg(Color::Indexed(28)).add_modifier(Modifier::BOLD),
            system: fg(Color::Indexed(130)).add_modifier(Modifier::BOLD),
            thinking: fg(Color::Indexed(244)).add_modifier(Modifier::ITALIC),
            heading: fg(Color::Indexed(25)).add_modifier(Modifier::BOLD),
            strong: base.add_modifier(Modifier::BOLD),
            emphasis: base.add_modifier(Modifier::ITALIC),
            strike: base.add_modifier(Modifier::CROSSED_OUT),
            inline_code: fg(Color::Indexed(88)).bg(code_bg),
            code_block: fg(Color::Indexed(236)).bg(code_bg),
            code_label: fg(Color::White).bg(Color::Indexed(244)),
            quote: fg(Color::Indexed(240)).add_modifier(Modifier::ITALIC),
            link: fg(Color::Indexed(25)).add_modifier(Modifier::UNDERLINED),
            link_url: fg(Color::Indexed(244)),
            list_marker: fg(Color::Indexed(25)),
            rule: fg(Color::Indexed(250)),
            table_border: fg(Color::Indexed(250)),
            table_header: base.add_modifier(Modifier::BOLD),
            syntax_keyword: fg(Color::Indexed(90)),
            syntax_string: fg(Color::Indexed(28)),
            syntax_comment: fg(Color::Indexed(244)).add_modifier(Modifier::ITALIC),
            syntax_number: fg(Color::Indexed(130)),
            syntax_type: fg(Color::Indexed(30)),
            syntax_function: fg(Color::Indexed(25)),
            syntax_key: fg(Color::Indexed(25)),
            syntax_punctuation: fg(Color::Indexed(240)),
            diff_added: fg(Color::Indexed(22)).bg(Color::Indexed(194)),
            diff_removed: fg(Color::Indexed(88)).bg(Color::Indexed(224)),
            diff_hunk: fg(Color::Indexed(30)),
            diff_meta: fg(Color::Indexed(244)).add_modifier(Modifier::BOLD),
            tool_name: base.add_modifier(Modifier::BOLD),
            tool_running: fg(Color::Indexed(130)),
            tool_ok: fg(Color::Indexed(28)),
            tool_error: fg(Color::Indexed(160)),
            tool_output: fg(Color::Indexed(240)),
            info: fg(Color::Indexed(25)),
            warning: fg(Color::Indexed(130)),
            error: fg(Color::Indexed(160)),
            border: fg(Color::Indexed(250)),
            border_focus: fg(Color::Indexed(25)),
            status_bar: fg(Color::Indexed(240)),
            status_key: fg(Color::Indexed(25)),
            mode: fg(Color::Indexed(25)),
            mode_auto: fg(Color::White).bg(Color::Indexed(160)).add_modifier(Modifier::BOLD),
            popup: fg(Color::Indexed(236)).bg(Color::Indexed(253)),
            popup_selected: fg(Color::White).bg(Color::Indexed(25)),
            modal_border: fg(Color::Indexed(130)),
        }
    }

    fn no_color() -> Self {
        let base = Style::new();
        let bold = base.add_modifier(Modifier::BOLD);
        let dim = base.add_modifier(Modifier::DIM);
        let italic = base.add_modifier(Modifier::ITALIC);
        let underlined = base.add_modifier(Modifier::UNDERLINED);
        let reversed = base.add_modifier(Modifier::REVERSED);
        Self {
            name: ThemeName::NoColor,
            text: base,
            dim,
            accent: bold,
            user: bold,
            assistant: bold,
            system: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading: bold.add_modifier(Modifier::UNDERLINED),
            strong: bold,
            emphasis: italic,
            strike: base.add_modifier(Modifier::CROSSED_OUT),
            inline_code: bold,
            code_block: base,
            code_label: reversed,
            quote: italic,
            link: underlined,
            link_url: dim,
            list_marker: bold,
            rule: dim,
            table_border: dim,
            table_header: bold,
            syntax_keyword: bold,
            syntax_string: base,
            syntax_comment: dim,
            syntax_number: base,
            syntax_type: base,
            syntax_function: base,
            syntax_key: base,
            syntax_punctuation: base,
            diff_added: bold,
            diff_removed: dim,
            diff_hunk: underlined,
            diff_meta: bold,
            tool_name: bold,
            tool_running: base,
            tool_ok: base,
            tool_error: bold,
            tool_output: dim,
            info: base,
            warning: bold,
            error: bold.add_modifier(Modifier::UNDERLINED),
            border: dim,
            border_focus: base,
            status_bar: dim,
            status_key: bold,
            mode: base,
            mode_auto: reversed.add_modifier(Modifier::BOLD),
            popup: base,
            popup_selected: reversed,
            modal_border: bold,
        }
    }

    /// Every style in the theme, for invariants such as "no-color sets no colours".
    #[must_use]
    pub fn styles(&self) -> Vec<Style> {
        vec![
            self.text,
            self.dim,
            self.accent,
            self.user,
            self.assistant,
            self.system,
            self.thinking,
            self.heading,
            self.strong,
            self.emphasis,
            self.strike,
            self.inline_code,
            self.code_block,
            self.code_label,
            self.quote,
            self.link,
            self.link_url,
            self.list_marker,
            self.rule,
            self.table_border,
            self.table_header,
            self.syntax_keyword,
            self.syntax_string,
            self.syntax_comment,
            self.syntax_number,
            self.syntax_type,
            self.syntax_function,
            self.syntax_key,
            self.syntax_punctuation,
            self.diff_added,
            self.diff_removed,
            self.diff_hunk,
            self.diff_meta,
            self.tool_name,
            self.tool_running,
            self.tool_ok,
            self.tool_error,
            self.tool_output,
            self.info,
            self.warning,
            self.error,
            self.border,
            self.border_focus,
            self.status_bar,
            self.status_key,
            self.mode,
            self.mode_auto,
            self.popup,
            self.popup_selected,
            self.modal_border,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_theme_never_sets_a_colour() {
        for style in Theme::named(ThemeName::NoColor).styles() {
            assert_eq!(style.fg, None, "{style:?}");
            assert_eq!(style.bg, None, "{style:?}");
        }
    }

    #[test]
    fn coloured_themes_differ_and_report_their_name() {
        let dark = Theme::named(ThemeName::Dark);
        let light = Theme::named(ThemeName::Light);
        assert_eq!(dark.name, ThemeName::Dark);
        assert_eq!(light.name, ThemeName::Light);
        assert_ne!(dark.code_block, light.code_block);
        assert!(dark.styles().iter().any(|style| style.fg.is_some()));
    }

    #[test]
    fn resolution_prefers_flag_then_no_color_then_env() {
        use ThemeName::{Dark, Light, NoColor};
        assert_eq!(ThemeName::resolve(Some(Light), Some("1"), Some("dark")), Light);
        assert_eq!(ThemeName::resolve(None, Some("1"), Some("light")), NoColor);
        assert_eq!(ThemeName::resolve(None, Some(""), Some("light")), Light);
        assert_eq!(ThemeName::resolve(None, None, Some("bogus")), Dark);
        assert_eq!(ThemeName::resolve(None, None, None), Dark);
    }

    #[test]
    fn names_round_trip_and_cycle() {
        for name in ThemeName::ALL {
            assert_eq!(name.to_string().parse::<ThemeName>(), Ok(name));
        }
        assert_eq!("NoColor".parse::<ThemeName>(), Ok(ThemeName::NoColor));
        assert!("solarized".parse::<ThemeName>().unwrap_err().to_string().contains("solarized"));
        assert_eq!(ThemeName::Dark.next().next().next(), ThemeName::Dark);
    }
}
