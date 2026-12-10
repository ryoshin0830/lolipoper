//! Light / Dark / 16-color ANSI / NO_COLOR semantic theme tokens and shared Ratatui helpers.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub surface: Style,
    pub row_selected: Style,
    pub keycap: Style,
    pub border_subtle: Style,
    pub border_focus: Style,
    pub text_primary: Style,
    pub text_muted: Style,
    pub accent_brand: Style,
    pub status_ok: Style,
    pub status_warn: Style,
    pub status_error: Style,
}

impl Theme {
    pub const fn light() -> Self {
        let primary = Color::Rgb(15, 23, 42);
        Self {
            surface: Style::new().fg(primary).bg(Color::Rgb(242, 244, 247)),
            row_selected: Style::new().fg(primary).bg(Color::Rgb(219, 234, 254)),
            keycap: Style::new()
                .fg(primary)
                .bg(Color::Rgb(226, 232, 240))
                .add_modifier(Modifier::BOLD),
            border_subtle: Style::new().fg(Color::Rgb(196, 203, 214)),
            border_focus: Style::new().fg(Color::Rgb(37, 99, 235)),
            text_primary: Style::new().fg(primary),
            text_muted: Style::new().fg(Color::Rgb(100, 116, 139)),
            accent_brand: Style::new()
                .fg(Color::Rgb(15, 118, 110))
                .add_modifier(Modifier::BOLD),
            status_ok: Style::new().fg(Color::Rgb(21, 128, 61)),
            status_warn: Style::new().fg(Color::Rgb(180, 83, 9)),
            status_error: Style::new().fg(Color::Rgb(185, 28, 28)),
        }
    }

    pub const fn dark() -> Self {
        let primary = Color::Rgb(235, 240, 247);
        Self {
            surface: Style::new().fg(primary).bg(Color::Rgb(26, 29, 36)),
            row_selected: Style::new().fg(primary).bg(Color::Rgb(36, 48, 68)),
            keycap: Style::new()
                .fg(primary)
                .bg(Color::Rgb(45, 51, 63))
                .add_modifier(Modifier::BOLD),
            border_subtle: Style::new().fg(Color::Rgb(62, 68, 82)),
            border_focus: Style::new().fg(Color::Rgb(96, 165, 250)),
            text_primary: Style::new().fg(primary),
            text_muted: Style::new().fg(Color::Rgb(134, 144, 162)),
            accent_brand: Style::new()
                .fg(Color::Rgb(45, 212, 191))
                .add_modifier(Modifier::BOLD),
            status_ok: Style::new().fg(Color::Rgb(74, 222, 128)),
            status_warn: Style::new().fg(Color::Rgb(251, 191, 36)),
            status_error: Style::new().fg(Color::Rgb(248, 113, 113)),
        }
    }

    pub const fn ansi() -> Self {
        Self {
            surface: Style::new(),
            row_selected: Style::new().add_modifier(Modifier::REVERSED),
            keycap: Style::new().add_modifier(Modifier::BOLD),
            border_subtle: Style::new().fg(Color::DarkGray),
            border_focus: Style::new().fg(Color::Cyan),
            text_primary: Style::new(),
            text_muted: Style::new().fg(Color::DarkGray),
            accent_brand: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            status_ok: Style::new().fg(Color::Green),
            status_warn: Style::new().fg(Color::Yellow),
            status_error: Style::new().fg(Color::Red),
        }
    }

    pub const fn no_color() -> Self {
        Self {
            surface: Style::new(),
            row_selected: Style::new().add_modifier(Modifier::REVERSED),
            keycap: Style::new().add_modifier(Modifier::BOLD),
            border_subtle: Style::new(),
            border_focus: Style::new().add_modifier(Modifier::BOLD),
            text_primary: Style::new(),
            text_muted: Style::new().add_modifier(Modifier::DIM),
            accent_brand: Style::new().add_modifier(Modifier::BOLD),
            status_ok: Style::new(),
            status_warn: Style::new().add_modifier(Modifier::BOLD),
            status_error: Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Detects the active terminal theme. Must be called before entering raw mode
    /// so `terminal-light` can safely issue a single OSC 11 background query.
    pub fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let colorterm = std::env::var("COLORTERM").ok();
        #[cfg(debug_assertions)]
        if !no_color && let Ok(v) = std::env::var("LOLIPOPER_DEBUG_THEME") {
            match v.to_ascii_lowercase().as_str() {
                "light" => return Self::light(),
                "dark" => return Self::dark(),
                "ansi" => return Self::ansi(),
                _ => {}
            }
        }
        Self::resolve(no_color, colorterm.as_deref(), || {
            terminal_light::luma().ok()
        })
    }

    fn resolve(
        no_color: bool,
        colorterm: Option<&str>,
        query_luma: impl FnOnce() -> Option<f32>,
    ) -> Self {
        if no_color {
            return Self::no_color();
        }
        let truecolor = colorterm.is_some_and(|c| {
            let lower = c.to_ascii_lowercase();
            lower.contains("truecolor") || lower.contains("24bit")
        });
        if !truecolor {
            return Self::ansi();
        }
        match query_luma() {
            Some(luma) if luma > 0.5 => Self::light(),
            Some(_) => Self::dark(),
            None => Self::ansi(),
        }
    }

    /// Accent rail highlight symbol (`▎ `) styled with `border.focus`.
    pub fn rail(&self) -> Line<'static> {
        Line::from(Span::styled("▎ ", self.border_focus))
    }

    /// Rounded card/modal block with generous padding.
    pub fn modal_block<'a>(&self, title: &'a str, focused: bool, compact: bool) -> Block<'a> {
        let pad = if compact {
            Padding::horizontal(1)
        } else {
            Padding::new(2, 2, 1, 1)
        };
        let border = if focused {
            self.border_focus
        } else {
            self.border_subtle
        };
        let mut b = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border)
            .padding(pad);
        if !title.is_empty() {
            b = b.title(Span::styled(
                title,
                self.text_primary.add_modifier(Modifier::BOLD),
            ));
        }
        b
    }

    /// Keycap-style footer (` Enter ` `起動`   ` a ` `追加` ...) that tightens
    /// inter-pair spacing on narrow panels and drops trailing pairs cleanly when tight.
    pub fn keycap_footer(&self, pairs: &[(&str, &str)], max_w: usize) -> Line<'static> {
        let pair_w =
            |k: &str, v: &str| k.width() + 2 + if v.is_empty() { 0 } else { v.width() + 1 };
        let total_2: usize = pairs.iter().map(|(k, v)| pair_w(k, v)).sum::<usize>()
            + pairs.len().saturating_sub(1) * 2;
        let gap = if total_2 <= max_w { 2 } else { 1 };
        let gap_str = if gap == 2 { "  " } else { " " };

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;
        for (key, verb) in pairs {
            let sep_w = if spans.is_empty() { 0 } else { gap };
            let cap = format!(" {key} ");
            let label = if verb.is_empty() {
                String::new()
            } else {
                format!(" {verb}")
            };
            let need = sep_w + cap.width() + label.width();
            if used + need > max_w {
                if spans.is_empty() && cap.width() <= max_w {
                    spans.push(Span::styled(cap, self.keycap));
                }
                break;
            }
            if sep_w > 0 {
                spans.push(Span::raw(gap_str));
            }
            spans.push(Span::styled(cap, self.keycap));
            if !label.is_empty() {
                spans.push(Span::styled(label, self.text_muted));
            }
            used += need;
        }
        Line::from(spans)
    }
}

/// Computes a centered sub-rect clamped cleanly inside `area`.
pub fn centered_rect(area: Rect, max_w: u16, height: u16) -> Rect {
    let w = max_w
        .min(area.width.saturating_sub(2))
        .max(24.min(area.width));
    let h = height
        .min(area.height.saturating_sub(2))
        .max(5.min(area.height));
    Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    )
}

/// Dims every cell in `area` behind a foreground modal.
pub fn dim_area(f: &mut Frame, area: Rect) {
    let buf = f.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)].modifier.insert(Modifier::DIM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_light_dark_ansi_and_no_color() {
        assert_eq!(
            Theme::resolve(true, Some("truecolor"), || Some(0.9)),
            Theme::no_color()
        );
        assert_eq!(Theme::resolve(false, None, || Some(0.9)), Theme::ansi());
        assert_eq!(
            Theme::resolve(false, Some("truecolor"), || Some(0.9)),
            Theme::light()
        );
        assert_eq!(
            Theme::resolve(false, Some("24bit"), || Some(0.1)),
            Theme::dark()
        );
        assert_eq!(
            Theme::resolve(false, Some("truecolor"), || None),
            Theme::ansi()
        );
    }

    #[test]
    fn keycap_footer_fits_budget_and_drops_overflow() {
        let t = Theme::light();
        let line = t.keycap_footer(&[("Enter", "起動"), ("a", "追加"), ("q", "終了")], 24);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains(" Enter  起動"), "{text}");
        assert!(text.contains(" a  追加"), "{text}");
        assert!(
            !text.contains("終了"),
            "should drop overflowing pair: {text}"
        );
    }
}
