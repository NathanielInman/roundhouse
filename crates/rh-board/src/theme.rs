//! Turns the bar's stylesheet into the drawer's color tokens, so the drawer
//! looks like it grew out of the bar. Only tokens the bar actually defines
//! are overridden; the rest keep the built-in theme.

use rh_core::config::Config;
use rh_core::waybar::BarTheme;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba(pub f64, pub f64, pub f64, pub f64);

impl Rgba {
    pub fn css(self) -> String {
        format!(
            "rgba({}, {}, {}, {:.3})",
            (self.0 * 255.0).round() as u8,
            (self.1 * 255.0).round() as u8,
            (self.2 * 255.0).round() as u8,
            self.3
        )
    }

    pub fn mix(self, o: Rgba, t: f64) -> Rgba {
        Rgba(
            self.0 + (o.0 - self.0) * t,
            self.1 + (o.1 - self.1) * t,
            self.2 + (o.2 - self.2) * t,
            self.3 + (o.3 - self.3) * t,
        )
    }

    pub fn with_alpha(self, a: f64) -> Rgba {
        Rgba(self.0, self.1, self.2, a)
    }
}

/// Relative luminance (WCAG).
fn luminance(c: Rgba) -> f64 {
    let f = |v: f64| {
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * f(c.0) + 0.7152 * f(c.1) + 0.0722 * f(c.2)
}

/// WCAG contrast, 1 to 21.
pub fn contrast(a: Rgba, b: Rgba) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `c`, moved toward white or black (whichever `bg` is not) until it reads on
/// `bg` at `ratio`.
pub fn legible(c: Rgba, bg: Rgba, ratio: f64) -> Rgba {
    let white = Rgba(1.0, 1.0, 1.0, 1.0);
    let black = Rgba(0.0, 0.0, 0.0, 1.0);
    let to = if contrast(white, bg) >= contrast(black, bg) {
        white
    } else {
        black
    };
    (0..=50)
        .map(|i| c.mix(to, f64::from(i) / 50.0))
        .find(|m| contrast(*m, bg) >= ratio)
        .unwrap_or(to)
}

/// Contrast text needs on the panel. A little over WCAG's 4.5, since some of
/// it sits on a tint.
const TEXT: f64 = 5.0;
/// Contrast a mark (a sparkline, a meter) needs.
const MARK: f64 = 3.0;

/// The lamp's colors: the bar's own names for them, else the built-in one.
const STATUS: [(&str, &[&str], &str); 3] = [
    ("rh_calm", &["good", "success", "green"], "#a3be8c"),
    ("rh_heads_up", &["warning", "yellow"], "#ebcb8b"),
    ("rh_act", &["critical", "error", "red"], "#bf616a"),
];

/// Reads `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(...)` and `rgba(...)`.
pub fn parse_color(s: &str) -> Option<Rgba> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        let h = |i: usize, n: usize| {
            u8::from_str_radix(&hex[i..i + n], 16)
                .ok()
                .map(|v| if n == 1 { v * 17 } else { v } as f64 / 255.0)
        };
        return match hex.len() {
            3 => Some(Rgba(h(0, 1)?, h(1, 1)?, h(2, 1)?, 1.0)),
            6 => Some(Rgba(h(0, 2)?, h(2, 2)?, h(4, 2)?, 1.0)),
            8 => Some(Rgba(h(0, 2)?, h(2, 2)?, h(4, 2)?, h(6, 2)?)),
            _ => None,
        };
    }
    let inner = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<f64> = inner
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    match parts.as_slice() {
        [r, g, b] => Some(Rgba(r / 255.0, g / 255.0, b / 255.0, 1.0)),
        [r, g, b, a] => Some(Rgba(r / 255.0, g / 255.0, b / 255.0, *a)),
        _ => None,
    }
}

/// The CSS that layers the bar's look over the built-in theme.
pub fn css(bar: Option<&BarTheme>, cfg: &Config) -> String {
    let mut out = String::new();
    let mut font = cfg.theme.font.clone();
    if let Some(t) = bar.filter(|_| cfg.theme.from == "waybar") {
        // Only the bar's hue counts: a floating bar is often transparent
        // (rgba(.., 0)), and mixing that alpha into the tiles would make
        // the drawer see-through.
        let bg = t
            .background
            .as_deref()
            .and_then(parse_color)
            .map(|c| c.with_alpha(1.0));
        let fg = t
            .foreground
            .as_deref()
            .and_then(parse_color)
            .map(|c| c.with_alpha(1.0));
        if let Some(bg) = bg {
            out.push_str(&format!(
                "@define-color rh_panel {};\n",
                bg.with_alpha(0.97).css()
            ));
            let well = bg.mix(Rgba(0.0, 0.0, 0.0, 1.0), 0.35);
            let accent = ["accent", "frost"]
                .iter()
                .find_map(|n| t.colors.get(*n).and_then(|c| parse_color(c)))
                .or_else(|| parse_color("#88c0d0"));
            let accent = cfg
                .theme
                .accent
                .as_deref()
                .and_then(parse_color)
                .or(accent)
                .map(|a| legible(a.with_alpha(1.0), bg, MARK));
            if let Some(a) = accent {
                // The selected tab's label sits on the accent.
                out.push_str(&format!(
                    "@define-color rh_well {};\n",
                    legible(well, a, TEXT).css()
                ));
                out.push_str(&format!("@define-color rh_accent {};\n", a.css()));
            }
            // A light bar needs darker signals than the built-in ones.
            for (token, names, fallback) in STATUS {
                let c = names
                    .iter()
                    .find_map(|n| t.colors.get(*n).and_then(|c| parse_color(c)))
                    .or_else(|| parse_color(fallback));
                if let Some(c) = c {
                    let c = legible(c.with_alpha(1.0), bg, TEXT);
                    out.push_str(&format!("@define-color {token} {};\n", c.css()));
                }
            }
        }
        if let Some(fg) = fg {
            out.push_str(&format!("@define-color rh_fg {};\n", fg.css()));
            if let Some(bg) = bg {
                out.push_str(&format!(
                    "@define-color rh_dim {};\n",
                    legible(fg.mix(bg, 0.45), bg, TEXT).css()
                ));
                out.push_str(&format!(
                    "@define-color rh_tile {};\n",
                    bg.mix(fg, 0.05).css()
                ));
                out.push_str(&format!(
                    "@define-color rh_tile_border {};\n",
                    bg.mix(fg, 0.12).css()
                ));
            }
        }
        if let Some(b) = t.border.as_deref().and_then(parse_color) {
            out.push_str(&format!("@define-color rh_border {};\n", b.css()));
        }
        if let Some(h) = t.hover.as_deref().and_then(parse_color) {
            out.push_str(&format!("@define-color rh_tile_hover {};\n", h.css()));
        }
        // Without a background to read against, the bar's accent as it is.
        if bg.is_none() {
            for name in ["accent", "frost"] {
                if let Some(c) = t.colors.get(name).and_then(|c| parse_color(c)) {
                    out.push_str(&format!("@define-color rh_accent {};\n", c.css()));
                    break;
                }
            }
        }
        if font.is_none() {
            font = t.font.clone();
        }
    }
    // One the user set is theirs, whatever it reads like.
    if let Some(a) = cfg.theme.accent.as_deref().and_then(parse_color) {
        out.push_str(&format!("@define-color rh_accent {};\n", a.css()));
    }
    if let Some(f) = font {
        let f = f.replace('"', "");
        out.push_str(&format!(
            "window.roundhouse {{ font-family: \"{f}\", monospace; }}\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert_eq!(parse_color("#fff"), Some(Rgba(1.0, 1.0, 1.0, 1.0)));
        assert_eq!(
            parse_color("#282A2E").unwrap().css(),
            "rgba(40, 42, 46, 1.000)"
        );
        assert_eq!(parse_color("rgba(10, 20, 30, 0.5)").unwrap().3, 0.5);
        assert!(parse_color("teal").is_none());
    }

    #[test]
    fn follows_the_bar() {
        let t = rh_core::waybar::parse_style("* { font-family: \"PragmataPro Liga\", monospace; }\nwindow#waybar { background: #282A2E; color: #C5C8C6; }");
        let c = css(Some(&t), &Config::default());
        assert!(c.contains("@define-color rh_panel rgba(40, 42, 46, 0.970);"));
        assert!(c.contains("font-family: \"PragmataPro Liga\""));
        let mut cfg = Config::default();
        cfg.theme.from = "none".into();
        assert!(css(Some(&t), &cfg).is_empty());
    }

    fn token(css: &str, name: &str) -> Rgba {
        let l = css
            .lines()
            .rfind(|l| l.starts_with(&format!("@define-color {name} ")))
            .unwrap_or_else(|| panic!("{name} is not set:\n{css}"));
        let v = l.rsplit_once(&format!("{name} ")).unwrap().1;
        parse_color(v.trim_end_matches(';')).unwrap()
    }

    /// Amber is the signal that must read, on a light bar too.
    #[test]
    fn text_reads_on_any_bar() {
        for bg in [
            "#282A2E", "#fafafa", "#eceff4", "#000000", "#1e1e2e", "#808080",
        ] {
            let t = rh_core::waybar::parse_style(&format!(
                "window#waybar {{ background: {bg}; color: {}; }}",
                if contrast(parse_color(bg).unwrap(), parse_color("#000").unwrap()) > 5.0 {
                    "#222222"
                } else {
                    "#dddddd"
                }
            ));
            let c = css(Some(&t), &Config::default());
            let bg = parse_color(bg).unwrap();
            for name in ["rh_dim", "rh_calm", "rh_heads_up", "rh_act"] {
                let got = contrast(token(&c, name), bg);
                assert!(got >= 4.5, "{name} is {got:.2}:1 on {}", bg.css());
            }
            let on = contrast(token(&c, "rh_well"), token(&c, "rh_accent"));
            assert!(on >= 4.5, "the selected tab is {on:.2}:1");
        }
    }

    /// The built-in theme too.
    #[test]
    fn the_built_in_theme_reads() {
        let css = include_str!("style.css");
        let bg = token(css, "rh_panel").with_alpha(1.0);
        for name in ["rh_fg", "rh_dim", "rh_calm", "rh_heads_up", "rh_act"] {
            let got = contrast(token(css, name), bg);
            assert!(got >= 4.5, "{name} is {got:.2}:1");
        }
        for d in css
            .split(['{', '}', ';'])
            .filter(|d| d.contains("font-size"))
        {
            assert!(d.ends_with("pt"), "{d}: type in px ignores text scaling");
        }
    }

    #[test]
    fn bar_names_for_the_signals_win() {
        let t = rh_core::waybar::parse_style(
            "@define-color critical #ff8888;\nwindow#waybar { background: #282A2E; color: #C5C8C6; }",
        );
        let c = css(Some(&t), &Config::default());
        assert_eq!(token(&c, "rh_act"), parse_color("#ff8888").unwrap());
    }

    #[test]
    fn transparent_bar_keeps_an_opaque_drawer() {
        let t = rh_core::waybar::parse_style(
            "window#waybar { background: rgba(40, 42, 46, 0); color: #C5C8C6; }",
        );
        let c = css(Some(&t), &Config::default());
        assert!(c.contains("@define-color rh_panel rgba(40, 42, 46, 0.970);"));
        assert!(
            !c.contains(", 0.000)"),
            "no tile may inherit the bar's zero alpha: {c}"
        );
    }
}
