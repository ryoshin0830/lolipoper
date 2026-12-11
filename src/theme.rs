//! Light / Dark / 16-color ANSI / NO_COLOR semantic theme tokens and shared Ratatui helpers.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding};
use std::io::IsTerminal;
use std::path::Path;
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

    pub fn name(&self) -> &'static str {
        if *self == Self::light() {
            "light"
        } else if *self == Self::dark() {
            "dark"
        } else if *self == Self::no_color() {
            "no_color"
        } else {
            "ansi"
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Self::light()),
            "dark" => Some(Self::dark()),
            "ansi" => Some(Self::ansi()),
            _ => None,
        }
    }

    /// Detects the active terminal theme. Must be called before entering raw mode
    /// so `terminal-light` can safely issue a single OSC 11 background query.
    /// When running inside a virtual PTY multiplexer (`herdr`) that does not answer
    /// OSC 11, falls back to the outer terminal theme cached at `<dir>/state/theme` (M1).
    pub fn detect(dir: Option<&Path>) -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let env_override = std::env::var("LOLIPOPER_THEME").ok();
        #[cfg(debug_assertions)]
        let env_override = env_override.or_else(|| std::env::var("LOLIPOPER_DEBUG_THEME").ok());
        let colorterm = std::env::var("COLORTERM").ok();
        let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let cached = dir.and_then(|d| std::fs::read_to_string(d.join("state").join("theme")).ok());
        Self::resolve(
            no_color,
            env_override.as_deref(),
            colorterm.as_deref(),
            cached.as_deref(),
            || is_tty.then(|| terminal_light::luma().ok()).flatten(),
        )
    }

    /// Persists the outer terminal's detected theme so inner herdr panels match it (M1).
    pub fn save_cache(&self, dir: &Path) {
        let _ = crate::store::atomic_write(
            &dir.join("state").join("theme"),
            self.name().as_bytes(),
            0o600,
        );
    }

    fn resolve(
        no_color: bool,
        env_override: Option<&str>,
        colorterm: Option<&str>,
        cached: Option<&str>,
        query_luma: impl FnOnce() -> Option<f32>,
    ) -> Self {
        if no_color {
            return Self::no_color();
        }
        if let Some(t) = env_override.and_then(Self::from_name) {
            return t;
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
            None => cached.and_then(Self::from_name).unwrap_or_else(Self::ansi),
        }
    }

    /// Accent rail highlight symbol (`▎ `) styled with `border.focus`.
    pub fn rail(&self) -> Line<'static> {
        Line::from(Span::styled("▎ ", self.border_focus))
    }

    /// Key-value row (`label` padded to `label_w` in muted style + truncated `val`).
    pub fn kv_line(
        &self,
        label: &str,
        label_w: usize,
        val: &str,
        val_st: Style,
        max_w: usize,
    ) -> Line<'static> {
        let pad = " ".repeat(label_w.saturating_sub(label.width()));
        Line::from(vec![
            Span::styled(format!("{label}{pad}"), self.text_muted),
            Span::styled(
                crate::tui::truncate_width(val, max_w.saturating_sub(label_w).max(8)),
                val_st,
            ),
        ])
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

    /// Rounded surface input box (shared by add-key modal and model search box).
    pub fn input_block(&self, focused: bool) -> Block<'static> {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(if focused {
                self.border_focus
            } else {
                self.border_subtle
            })
            .style(self.surface)
            .padding(Padding::horizontal(1))
    }

    /// Clears and renders a centered rounded modal, returning its padded inner `Rect`.
    pub fn open_modal(
        &self,
        f: &mut Frame,
        area: Rect,
        max_w: u16,
        height: u16,
        title: &str,
        compact: bool,
    ) -> Rect {
        let rect = centered_rect(area, max_w, height);
        f.render_widget(Clear, rect);
        let block = self.modal_block(title, true, compact);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        inner
    }

    /// Keycap-style footer (` Enter ` `起動`   ` a ` `追加` ...) that tightens
    /// spacing when narrow and ALWAYS preserves the last pair (exit key like `Esc`/`q`)
    /// by dropping middle pairs first if horizontal space overflows (M2).
    pub fn keycap_footer(&self, pairs: &[(&str, &str)], max_w: usize) -> Line<'static> {
        let formatted: Vec<(String, String, usize)> = pairs
            .iter()
            .map(|(k, v)| {
                let cap = format!(" {k} ");
                let label = if v.is_empty() {
                    String::new()
                } else {
                    format!(" {v}")
                };
                let w = cap.width() + label.width();
                (cap, label, w)
            })
            .collect();
        let sum_w: usize = formatted.iter().map(|(_, _, w)| *w).sum();
        let gaps = formatted.len().saturating_sub(1);
        let gap = if sum_w + gaps * 2 <= max_w { 2 } else { 1 };
        let gap_str = if gap == 2 { "  " } else { " " };

        let mut chosen: Vec<&(String, String, usize)> = Vec::new();
        if sum_w + gaps * gap <= max_w {
            chosen.extend(formatted.iter());
        } else if let Some((last, head)) = formatted.split_last() {
            let mut used = last.2;
            if used <= max_w {
                for item in head {
                    if used + gap + item.2 <= max_w {
                        chosen.push(item);
                        used += gap + item.2;
                    }
                }
                chosen.push(last);
            } else if last.0.width() <= max_w {
                return Line::from(Span::styled(last.0.clone(), self.keycap));
            }
        }

        let mut spans: Vec<Span<'static>> = Vec::new();
        for (cap, label, _) in chosen {
            if !spans.is_empty() {
                spans.push(Span::raw(gap_str));
            }
            spans.push(Span::styled(cap.clone(), self.keycap));
            if !label.is_empty() {
                spans.push(Span::styled(label.clone(), self.text_muted));
            }
        }
        Line::from(spans)
    }
}

/// Computes a centered sub-rect clamped cleanly inside `area`.
pub fn centered_rect(area: Rect, max_w: u16, height: u16) -> Rect {
    let margin_x = if area.width <= 36 { 0 } else { 2 };
    let w = max_w
        .min(area.width.saturating_sub(margin_x))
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
    fn resolves_light_dark_ansi_cached_and_no_color() {
        assert_eq!(
            Theme::resolve(
                true,
                Some("light"),
                Some("truecolor"),
                Some("light"),
                || { Some(0.9) }
            ),
            Theme::no_color()
        );
        assert_eq!(
            Theme::resolve(false, Some("light"), None, None, || None),
            Theme::light()
        );
        assert_eq!(
            Theme::resolve(false, None, None, Some("light"), || Some(0.9)),
            Theme::ansi()
        );
        assert_eq!(
            Theme::resolve(false, None, Some("truecolor"), None, || Some(0.9)),
            Theme::light()
        );
        assert_eq!(
            Theme::resolve(false, None, Some("24bit"), None, || Some(0.1)),
            Theme::dark()
        );
        assert_eq!(
            Theme::resolve(false, None, Some("truecolor"), Some("light"), || None),
            Theme::light()
        );
        assert_eq!(
            Theme::resolve(false, None, Some("truecolor"), None, || None),
            Theme::ansi()
        );
    }

    #[test]
    fn keycap_footer_preserves_trailing_exit_key_on_overflow() {
        let t = Theme::light();
        let line = t.keycap_footer(
            &[
                ("Enter", "apply"),
                ("/", "search"),
                ("r", "refresh"),
                ("Esc", "close"),
            ],
            34,
        );
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains(" Enter  apply"), "{text}");
        assert!(text.contains(" Esc  close"), "must keep exit key: {text}");
        assert!(
            !text.contains("refresh"),
            "should drop middle pair first: {text}"
        );
    }
}
