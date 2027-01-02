//! The `herdr` palette: the theme herdr's own `config.toml` names, with its
//! `[theme.custom]` colors, painted in the view's roles.

use std::path::Path;

use ratatui::style::Color;
use serde::Deserialize;

use super::{Colors, Paint, Rgb};

/// The tokens of a herdr theme that the view's roles take, by herdr's names.
#[derive(Clone, Copy)]
struct Tokens {
    accent: Color,
    mauve: Color,
    yellow: Color,
    overlay0: Color,
    subtext0: Color,
    text: Color,
    panel_bg: Color,
}

// herdr's built-in dark themes, copied from `impl Palette` in its
// src/app/state.rs at v0.9.5:
// https://github.com/herdrdev/herdr/blob/v0.9.5/src/app/state.rs

const CATPPUCCIN: Tokens = Tokens {
    accent: Color::Rgb(137, 180, 250),
    mauve: Color::Rgb(203, 166, 247),
    yellow: Color::Rgb(249, 226, 175),
    overlay0: Color::Rgb(108, 112, 134),
    subtext0: Color::Rgb(166, 173, 200),
    text: Color::Rgb(205, 214, 244),
    panel_bg: Color::Rgb(24, 24, 37),
};

const TERMINAL: Tokens = Tokens {
    accent: Color::Blue,
    mauve: Color::Gray,
    yellow: Color::Yellow,
    overlay0: Color::Gray,
    subtext0: Color::Gray,
    text: Color::Reset,
    panel_bg: Color::Reset,
};

const TOKYO_NIGHT: Tokens = Tokens {
    accent: Color::Rgb(122, 162, 247),
    mauve: Color::Rgb(187, 154, 247),
    yellow: Color::Rgb(224, 175, 104),
    overlay0: Color::Rgb(86, 95, 137),
    subtext0: Color::Rgb(169, 177, 214),
    text: Color::Rgb(192, 202, 245),
    panel_bg: Color::Rgb(26, 27, 38),
};

const DRACULA: Tokens = Tokens {
    accent: Color::Rgb(189, 147, 249),
    mauve: Color::Rgb(255, 121, 198),
    yellow: Color::Rgb(241, 250, 140),
    overlay0: Color::Rgb(98, 114, 164),
    subtext0: Color::Rgb(210, 210, 220),
    text: Color::Rgb(248, 248, 242),
    panel_bg: Color::Rgb(40, 42, 54),
};

const NORD: Tokens = Tokens {
    accent: Color::Rgb(136, 192, 208),
    mauve: Color::Rgb(180, 142, 173),
    yellow: Color::Rgb(235, 203, 139),
    overlay0: Color::Rgb(76, 86, 106),
    subtext0: Color::Rgb(216, 222, 233),
    text: Color::Rgb(236, 239, 244),
    panel_bg: Color::Rgb(46, 52, 64),
};

const GRUVBOX: Tokens = Tokens {
    accent: Color::Rgb(215, 153, 33),
    mauve: Color::Rgb(211, 134, 155),
    yellow: Color::Rgb(250, 189, 47),
    overlay0: Color::Rgb(146, 131, 116),
    subtext0: Color::Rgb(213, 196, 161),
    text: Color::Rgb(235, 219, 178),
    panel_bg: Color::Rgb(40, 40, 40),
};

const ONE_DARK: Tokens = Tokens {
    accent: Color::Rgb(97, 175, 239),
    mauve: Color::Rgb(198, 120, 221),
    yellow: Color::Rgb(229, 192, 123),
    overlay0: Color::Rgb(92, 99, 112),
    subtext0: Color::Rgb(150, 156, 168),
    text: Color::Rgb(171, 178, 191),
    panel_bg: Color::Rgb(40, 44, 52),
};

const SOLARIZED: Tokens = Tokens {
    accent: Color::Rgb(38, 139, 210),
    mauve: Color::Rgb(211, 54, 130),
    yellow: Color::Rgb(181, 137, 0),
    overlay0: Color::Rgb(88, 110, 117),
    subtext0: Color::Rgb(131, 148, 150),
    text: Color::Rgb(147, 161, 161),
    panel_bg: Color::Rgb(0, 43, 54),
};

const KANAGAWA: Tokens = Tokens {
    accent: Color::Rgb(126, 156, 216),
    mauve: Color::Rgb(149, 127, 184),
    yellow: Color::Rgb(192, 163, 110),
    overlay0: Color::Rgb(114, 113, 105),
    subtext0: Color::Rgb(200, 195, 170),
    text: Color::Rgb(220, 215, 186),
    panel_bg: Color::Rgb(31, 31, 40),
};

const ROSE_PINE: Tokens = Tokens {
    accent: Color::Rgb(196, 167, 231),
    mauve: Color::Rgb(196, 167, 231),
    yellow: Color::Rgb(246, 193, 119),
    overlay0: Color::Rgb(110, 106, 134),
    subtext0: Color::Rgb(200, 197, 220),
    text: Color::Rgb(224, 222, 244),
    panel_bg: Color::Rgb(25, 23, 36),
};

const VESPER: Tokens = Tokens {
    accent: Color::Rgb(255, 199, 153),
    mauve: Color::Rgb(255, 209, 168),
    yellow: Color::Rgb(255, 199, 153),
    overlay0: Color::Rgb(92, 92, 92),
    subtext0: Color::Rgb(160, 160, 160),
    text: Color::Rgb(255, 255, 255),
    panel_bg: Color::Rgb(26, 26, 26),
};

/// The part of herdr's `config.toml` that picks its colors.
#[derive(Default, Deserialize)]
#[serde(default)]
struct HerdrConfig {
    theme: ThemeTable,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ThemeTable {
    name: Option<String>,
    auto_switch: bool,
    dark_name: Option<String>,
    custom: toml::Table,
}

/// The colors of the theme that `config`, the file herdr reads, names. With
/// `auto_switch` on that is always its dark one.
pub(super) fn colors(config: Option<&Path>) -> Result<Colors, String> {
    let config = config.ok_or("no home directory to find herdr's config in")?;
    let unreadable = |e: &str| format!("herdr's config {}: {e}", config.display());
    let text = std::fs::read_to_string(config).map_err(|e| unreadable(&e.to_string()))?;
    let HerdrConfig { theme } = toml::from_str(&text).map_err(|e| unreadable(e.message()))?;
    // herdr's own default when its config names none.
    let name = theme.name.unwrap_or("catppuccin".into());
    let name = match theme.dark_name {
        _ if !theme.auto_switch => name,
        Some(dark) => dark,
        None => dark_sibling(&name).map_or(name, Into::into),
    };
    let mut tokens =
        built_in(&name).ok_or_else(|| format!("unknown theme {name:?} in herdr's config"))?;
    tokens.customize(&theme.custom);
    if theme.auto_switch
        && let Some(dark) = theme.custom.get("dark").and_then(toml::Value::as_table)
    {
        tokens.customize(dark);
    }
    Ok(tokens.colors())
}

/// The dark theme herdr pairs with a light one when its config sets no
/// `dark_name`, copied from `sibling_theme_names` in its src/app/mod.rs at
/// v0.9.5: https://github.com/herdrdev/herdr/blob/v0.9.5/src/app/mod.rs
fn dark_sibling(light: &str) -> Option<&'static str> {
    Some(match normalized(light).as_str() {
        "catppuccin-latte" | "latte" | "light" => "catppuccin",
        "tokyo-night-day" | "tokyo-day" | "tokyonight-day" => "tokyo-night",
        "gruvbox-light" => "gruvbox",
        "one-light" | "onelight" => "one-dark",
        "solarized-light" => "solarized",
        "kanagawa-lotus" | "lotus" => "kanagawa",
        "rose-pine-dawn" | "rosepine-dawn" | "dawn" => "rose-pine",
        _ => return None,
    })
}

/// A theme's name as herdr compares it.
fn normalized(name: &str) -> String {
    name.to_lowercase().replace([' ', '_'], "-")
}

/// A dark theme by any name herdr takes for it (`canonical_theme_name` in its
/// src/config/theme.rs).
fn built_in(name: &str) -> Option<Tokens> {
    Some(match normalized(name).as_str() {
        "catppuccin" | "catppuccin-mocha" => CATPPUCCIN,
        "terminal" => TERMINAL,
        "tokyo-night" | "tokyonight" => TOKYO_NIGHT,
        "dracula" => DRACULA,
        "nord" => NORD,
        "gruvbox" | "gruvbox-dark" => GRUVBOX,
        "one-dark" | "onedark" => ONE_DARK,
        "solarized" | "solarized-dark" => SOLARIZED,
        "kanagawa" => KANAGAWA,
        "rose-pine" | "rosepine" => ROSE_PINE,
        "vesper" => VESPER,
        _ => return None,
    })
}

impl Tokens {
    /// Takes the colors `custom` sets, leaving a token it resets or gives no
    /// color herdr knows as the theme has it.
    fn customize(&mut self, custom: &toml::Table) {
        for (name, token) in [
            ("accent", &mut self.accent),
            ("mauve", &mut self.mauve),
            ("yellow", &mut self.yellow),
            ("overlay0", &mut self.overlay0),
            ("subtext0", &mut self.subtext0),
            ("text", &mut self.text),
            ("panel_bg", &mut self.panel_bg),
        ] {
            let color = custom.get(name).and_then(toml::Value::as_str);
            if let Some(color) = color.and_then(parse_color) {
                *token = color;
            }
        }
    }

    fn colors(self) -> Colors {
        let (primary, accent) = (paint(self.mauve), paint(self.accent));
        Colors {
            primary,
            accent,
            accent_light: paint(self.yellow),
            muted: paint(self.overlay0),
            soft: paint(self.subtext0),
            on_accent: on_accent(self.accent, self.panel_bg),
            bright: paint(self.text),
            wordmark_end: accent.truecolor,
            wordmark_steps: wordmark_steps(self.mauve, self.accent),
        }
    }
}

/// A `[theme.custom]` color as herdr's `parse_color` (src/config/theme.rs)
/// reads it, but `None` for `reset`, its aliases and anything unknown.
fn parse_color(color: &str) -> Option<Color> {
    let color = color.trim().to_lowercase();
    if let Some(hex) = color.strip_prefix('#') {
        let digits: Vec<u8> = hex
            .chars()
            .map(|c| c.to_digit(16).map(|d| d as u8))
            .collect::<Option<_>>()?;
        return match digits[..] {
            [r, g, b] => Some(Color::Rgb(r * 17, g * 17, b * 17)),
            [r, r2, g, g2, b, b2] => Some(Color::Rgb(r * 16 + r2, g * 16 + g2, b * 16 + b2)),
            _ => None,
        };
    }
    if let Some(parts) = color.strip_prefix("rgb(").and_then(|c| c.strip_suffix(')')) {
        let parts: Vec<u8> = parts
            .split(',')
            .map(|part| part.trim().parse().ok())
            .collect::<Option<_>>()?;
        let [r, g, b] = parts[..] else { return None };
        return Some(Color::Rgb(r, g, b));
    }
    Some(match color.as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" | "purple" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "lightred" => Color::LightRed,
        "lightgreen" => Color::LightGreen,
        "lightyellow" => Color::LightYellow,
        "lightblue" => Color::LightBlue,
        "lightmagenta" => Color::LightMagenta,
        "lightcyan" => Color::LightCyan,
        _ => return None,
    })
}

fn paint(color: Color) -> Paint {
    Paint {
        truecolor: color,
        indexed: match color {
            Color::Rgb(r, g, b) => Color::Indexed(nearest_index((r, g, b))),
            ansi => ansi,
        },
    }
}

/// The text color on `accent`: `panel_bg`, as herdr has it, or black or white
/// where that falls under 4.5:1. `None` on an ANSI accent, whose RGB only the
/// terminal knows.
fn on_accent(accent: Color, panel_bg: Color) -> Option<Paint> {
    let Color::Rgb(r, g, b) = accent else {
        return None;
    };
    let panel_bg = match panel_bg {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    };
    let (r2, g2, b2) = readable((r, g, b), panel_bg);
    let quantized = |rgb| xterm_rgb(nearest_index(rgb));
    let indexed = readable(quantized((r, g, b)), panel_bg.map(quantized));
    Some(Paint {
        truecolor: Color::Rgb(r2, g2, b2),
        indexed: Color::Indexed(nearest_index(indexed)),
    })
}

fn readable(background: Rgb, preferred: Option<Rgb>) -> Rgb {
    const BLACK: Rgb = (0, 0, 0);
    const WHITE: Rgb = (255, 255, 255);
    match preferred {
        Some(text) if contrast(text, background) >= 4.5 => text,
        _ if contrast(BLACK, background) >= contrast(WHITE, background) => BLACK,
        _ => WHITE,
    }
}

/// Five steps from `from` to `to`, or a change halfway when either is an ANSI
/// color, which can't be blended.
fn wordmark_steps(from: Color, to: Color) -> [Color; 5] {
    let (Color::Rgb(r, g, b), Color::Rgb(r2, g2, b2)) = (from, to) else {
        let (from, to) = (paint(from).indexed, paint(to).indexed);
        return [from, from, from, to, to];
    };
    let blend =
        |a: u8, b: u8, step: u16| ((u16::from(a) * (4 - step) + u16::from(b) * step) / 4) as u8;
    [0, 1, 2, 3, 4].map(|step| {
        let rgb = (blend(r, r2, step), blend(g, g2, step), blend(b, b2, step));
        Color::Indexed(nearest_index(rgb))
    })
}

/// The 256-color index closest to `rgb`, past the 16 ANSI colors, which each
/// terminal sets its own way.
fn nearest_index((r, g, b): Rgb) -> u8 {
    let distance = |index: &u8| {
        let (r2, g2, b2) = xterm_rgb(*index);
        [(r, r2), (g, g2), (b, b2)]
            .map(|(a, b)| u32::from(a.abs_diff(b)).pow(2))
            .iter()
            .sum::<u32>()
    };
    (16..=255).min_by_key(distance).unwrap_or(16)
}

/// The xterm RGB of a 256-color index from 16 up.
pub(super) fn xterm_rgb(index: u8) -> Rgb {
    match index {
        232.. => {
            let v = 8 + 10 * (index - 232);
            (v, v, v)
        }
        16.. => {
            let level = |n: u8| [0, 95, 135, 175, 215, 255][usize::from(n)];
            let i = index - 16;
            (level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        _ => panic!("ANSI color {index} has no fixed RGB"),
    }
}

/// WCAG 2 contrast ratio.
pub(super) fn contrast(a: Rgb, b: Rgb) -> f64 {
    let luminance = |(r, g, b): Rgb| {
        let channel = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    };
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Colors, String> {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, text).unwrap();
        colors(Some(&config))
    }

    fn named(name: &str) -> Colors {
        read(&format!("[theme]\nname = {name:?}\n")).unwrap()
    }

    fn rgb(r: u8, g: u8, b: u8, index: u8) -> Paint {
        super::super::paint((r, g, b), index)
    }

    #[test]
    fn tokyo_nights_tokens_paint_each_role_with_256_color_fallbacks() {
        let colors = named("tokyo-night");
        assert_eq!(colors.primary, rgb(187, 154, 247, 141));
        assert_eq!(colors.accent, rgb(122, 162, 247, 111));
        assert_eq!(colors.accent_light, rgb(224, 175, 104, 179));
        assert_eq!(colors.muted, rgb(86, 95, 137, 60));
        assert_eq!(colors.soft, rgb(169, 177, 214, 146));
        assert_eq!(colors.on_accent, Some(rgb(26, 27, 38, 234)));
        assert_eq!(colors.bright, rgb(192, 202, 245, 153));
        assert_eq!(colors.wordmark_end, Color::Rgb(122, 162, 247));
        assert_eq!(colors.wordmark_steps[0], Color::Indexed(141));
        assert_eq!(colors.wordmark_steps[4], Color::Indexed(111));
    }

    /// herdr's name, accent and mauve for each dark theme with RGB colors.
    const RGB_THEMES: [(&str, Rgb, Rgb); 10] = [
        ("catppuccin", (137, 180, 250), (203, 166, 247)),
        ("tokyo-night", (122, 162, 247), (187, 154, 247)),
        ("dracula", (189, 147, 249), (255, 121, 198)),
        ("nord", (136, 192, 208), (180, 142, 173)),
        ("gruvbox", (215, 153, 33), (211, 134, 155)),
        ("one-dark", (97, 175, 239), (198, 120, 221)),
        ("solarized", (38, 139, 210), (211, 54, 130)),
        ("kanagawa", (126, 156, 216), (149, 127, 184)),
        ("rose-pine", (196, 167, 231), (196, 167, 231)),
        ("vesper", (255, 199, 153), (255, 209, 168)),
    ];

    #[test]
    fn each_built_in_dark_theme_has_its_own_palette() {
        for (name, (r, g, b), (r2, g2, b2)) in RGB_THEMES {
            let colors = named(name);
            assert_eq!(colors.accent.truecolor, Color::Rgb(r, g, b), "{name}");
            assert_eq!(colors.primary.truecolor, Color::Rgb(r2, g2, b2), "{name}");
        }
    }

    fn rgb_of(color: Color) -> Rgb {
        match color {
            Color::Rgb(r, g, b) => (r, g, b),
            Color::Indexed(i) => xterm_rgb(i),
            other => panic!("not a fixed color: {other:?}"),
        }
    }

    #[test]
    fn the_selected_row_reaches_4_5_to_1_in_every_theme_and_on_a_custom_accent() {
        let custom = ["#101010", "#777777", "#0000ff", "#ffff00"]
            .map(|accent| format!("[theme.custom]\naccent = {accent:?}\n"));
        let themes = RGB_THEMES.map(|(name, ..)| format!("[theme]\nname = {name:?}\n"));
        for text in themes.iter().chain(&custom) {
            let colors = read(text).unwrap();
            let on_accent = colors.on_accent.unwrap();
            for (fg, bg) in [
                (on_accent.truecolor, colors.accent.truecolor),
                (on_accent.indexed, colors.accent.indexed),
            ] {
                let ratio = contrast(rgb_of(fg), rgb_of(bg));
                assert!(ratio >= 4.5, "{text}: {fg:?} on {bg:?} is {ratio:.2}");
            }
        }
    }

    #[test]
    fn terminal_paints_only_in_the_terminals_own_colors() {
        let colors = named("terminal");
        for (paint, color) in [
            (colors.accent, Color::Blue),
            (colors.primary, Color::Gray),
            (colors.accent_light, Color::Yellow),
            (colors.muted, Color::Gray),
            (colors.soft, Color::Gray),
            (colors.bright, Color::Reset),
        ] {
            assert_eq!((paint.truecolor, paint.indexed), (color, color));
        }
        assert_eq!(colors.on_accent, None);
        assert_eq!(colors.wordmark_end, Color::Blue);
        assert_eq!(
            colors.wordmark_steps,
            [
                Color::Gray,
                Color::Gray,
                Color::Gray,
                Color::Blue,
                Color::Blue
            ]
        );
    }

    #[test]
    fn a_config_naming_no_theme_is_herdrs_default_catppuccin() {
        for text in ["", "[theme]\n", "[keys]\nprefix = \"ctrl+b\"\n"] {
            assert_eq!(read(text), Ok(named("catppuccin")), "{text:?}");
        }
    }

    #[test]
    fn a_theme_goes_by_any_name_herdr_takes() {
        for (alias, name) in [
            ("Tokyo Night", "tokyo-night"),
            ("tokyonight", "tokyo-night"),
            ("rose_pine", "rose-pine"),
            ("catppuccin-mocha", "catppuccin"),
            ("gruvbox-dark", "gruvbox"),
            ("onedark", "one-dark"),
            ("solarized-dark", "solarized"),
        ] {
            assert_eq!(named(alias), named(name), "{alias}");
        }
    }

    #[test]
    fn custom_tokens_override_the_themes() {
        let colors = read(
            "[theme]\nname = \"tokyo-night\"\n[theme.custom]\n\
             accent = \"#f5c2e7\"\ntext = \"rgb(1, 2, 3)\"\nmauve = \"#abc\"\n\
             yellow = \"LightRed\"\noverlay0 = \"darkgrey\"\nsubtext0 = \"white\"\n\
             panel_bg = \"#000001\"\n",
        )
        .unwrap();
        assert_eq!(colors.accent.truecolor, Color::Rgb(0xf5, 0xc2, 0xe7));
        assert_eq!(colors.wordmark_end, Color::Rgb(0xf5, 0xc2, 0xe7));
        assert_eq!(colors.bright.truecolor, Color::Rgb(1, 2, 3));
        assert_eq!(colors.primary.truecolor, Color::Rgb(0xaa, 0xbb, 0xcc));
        assert_eq!(colors.accent_light.indexed, Color::LightRed);
        assert_eq!(colors.muted.truecolor, Color::DarkGray);
        assert_eq!(colors.soft.truecolor, Color::White);
        assert_eq!(colors.on_accent.unwrap().truecolor, Color::Rgb(0, 0, 1));
    }

    #[test]
    fn a_reset_unknown_or_roleless_custom_token_is_ignored() {
        for custom in [
            "accent = \"reset\"",
            "text = \" Transparent \"",
            "accent = \"#12\"",
            "accent = \"#ééé\"",
            "accent = \"rgb(1, 2)\"",
            "accent = \"rgb(1, 2, 256)\"",
            "accent = \"mustard\"",
            "accent = 3",
            "red = \"#010203\"",
            "sidebar_bg = \"#010203\"",
            "not_a_token = \"#010203\"",
        ] {
            let text = format!("[theme]\nname = \"nord\"\n[theme.custom]\n{custom}\n");
            assert_eq!(read(&text), Ok(named("nord")), "{custom}");
        }
    }

    #[test]
    fn auto_switch_takes_the_dark_name_and_dark_colors_else_the_name() {
        let theme = |auto_switch: bool, dark_name: &str| {
            read(&format!(
                "[theme]\nname = \"nord\"\nauto_switch = {auto_switch}\n{dark_name}\n\
                 light_name = \"one-light\"\n\
                 [theme.custom.dark]\ntext = \"#010203\"\n\
                 [theme.custom.light]\naccent = \"#040506\"\n"
            ))
            .unwrap()
        };
        let dark_name = "dark_name = \"dracula\"";
        let dark_text = |colors| Colors {
            bright: rgb(1, 2, 3, 16),
            ..colors
        };
        assert_eq!(theme(true, dark_name), dark_text(named("dracula")));
        assert_eq!(theme(true, ""), dark_text(named("nord")));
        assert_eq!(theme(false, dark_name), named("nord"));
    }

    #[test]
    fn auto_switch_with_no_dark_name_takes_a_light_themes_dark_sibling() {
        for (light, dark) in [
            ("catppuccin-latte", "catppuccin"),
            ("latte", "catppuccin"),
            ("light", "catppuccin"),
            ("tokyo-night-day", "tokyo-night"),
            ("tokyo-day", "tokyo-night"),
            ("tokyonight-day", "tokyo-night"),
            ("gruvbox-light", "gruvbox"),
            ("one-light", "one-dark"),
            ("onelight", "one-dark"),
            ("solarized-light", "solarized"),
            ("kanagawa-lotus", "kanagawa"),
            ("lotus", "kanagawa"),
            ("rose-pine-dawn", "rose-pine"),
            ("rosepine-dawn", "rose-pine"),
            ("dawn", "rose-pine"),
            ("Rose Pine_Dawn", "rose-pine"),
        ] {
            let theme = format!("[theme]\nname = {light:?}\n");
            let switching = format!("{theme}auto_switch = true\n");
            assert_eq!(read(&switching), Ok(named(dark)), "{light}");
            assert_eq!(
                read(&format!("{switching}dark_name = \"dracula\"\n")),
                Ok(named("dracula")),
                "{light}"
            );
            assert_eq!(
                read(&theme),
                Err(format!("unknown theme {light:?} in herdr's config"))
            );
        }
    }

    #[test]
    fn an_explicit_light_dark_name_is_not_swapped_for_its_sibling() {
        let text = "[theme]\nname = \"nord\"\nauto_switch = true\ndark_name = \"one-light\"\n";
        let err = read(text).unwrap_err();
        assert_eq!(err, "unknown theme \"one-light\" in herdr's config");
    }

    #[test]
    fn a_theme_with_no_palette_here_is_an_error_naming_it() {
        for name in ["solarised", "catppuccin-latte"] {
            let err = read(&format!("[theme]\nname = {name:?}\n")).unwrap_err();
            assert_eq!(err, format!("unknown theme {name:?} in herdr's config"));
        }
    }

    #[test]
    fn a_missing_or_malformed_config_is_an_error_naming_the_file() {
        let missing = Path::new("/nonexistent/herdr/config.toml");
        let err = colors(Some(missing)).unwrap_err();
        assert!(
            err.starts_with("herdr's config /nonexistent/herdr/config.toml: "),
            "{err}"
        );
        for text in ["[theme", "theme = 3\n", "[theme]\nname = 3\n"] {
            let err = read(text).unwrap_err();
            assert!(err.contains("config.toml: "), "{text:?}: {err}");
        }
        assert!(colors(None).unwrap_err().contains("herdr's config"));
    }
}
