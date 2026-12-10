//! Single-screen launcher TUI + shared rendering/terminal helpers.

use crate::gateway::{self, ExpiryState, GatewayError, KeyInfo};
use crate::launch::{self, LaunchPlan};
use crate::store::{self, SavedKey, State, StatusCache};
use crate::{Result, is_ja, t};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(crate) fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

pub(crate) fn fg(color: Color) -> Style {
    if no_color() {
        Style::default()
    } else {
        Style::default().fg(color)
    }
}

pub(crate) fn bold_fg(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

/// Ensures bracketed paste is always disabled even on early `?` return or panic (P0-5).
pub(crate) struct PasteGuard;

impl PasteGuard {
    pub fn enable() -> Result<Self> {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for PasteGuard {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    }
}

/// Suspends the TUI cleanly on Ctrl+Z and restores it after `fg`.
pub(crate) fn suspend(term: &mut ratatui::DefaultTerminal) -> Result<()> {
    let _ = execute!(
        std::io::stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    let _ = std::process::Command::new("kill")
        .args(["-TSTP", &std::process::id().to_string()])
        .status();
    enable_raw_mode()?;
    execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste
    )?;
    term.clear()?;
    Ok(())
}

/// Formats JPY amounts with thousands separators (`¥1,250`, `¥1,250.50`).
pub(crate) fn yen(v: f64) -> String {
    let neg = v < 0.0;
    let abs = v.abs();
    let (int_part, frac_part) = if abs.fract() == 0.0 {
        (format!("{abs:.0}"), String::new())
    } else {
        let s = format!("{abs:.2}");
        match s.split_once('.') {
            Some((i, f)) => (i.to_string(), format!(".{f}")),
            None => (s, String::new()),
        }
    };
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    for (idx, ch) in int_part.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let grouped: String = grouped.chars().rev().collect();
    if neg {
        format!("-¥{grouped}{frac_part}")
    } else {
        format!("¥{grouped}{frac_part}")
    }
}

/// Truncates `s` to at most `max_w` terminal display columns, adding `⋯` when clipped.
pub(crate) fn truncate_width(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if s.width() <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    let budget = max_w.saturating_sub(1);
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > budget {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('⋯');
    out
}

/// Truncates or right-pads `s` with spaces to exact `width` display columns.
pub(crate) fn pad_width(s: &str, width: usize) -> String {
    let t = truncate_width(s, width);
    let pad = width.saturating_sub(t.width());
    if pad == 0 {
        t
    } else {
        format!("{t}{}", " ".repeat(pad))
    }
}

pub(crate) fn centered_rect(area: Rect, max_w: u16, height: u16) -> Rect {
    let w = max_w
        .min(area.width.saturating_sub(2))
        .max(20)
        .min(area.width);
    let h = height.min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

/// Masks a pasted key with ASCII `*` (narrow width on all terminals).
/// Keys of 8 chars or fewer are fully masked; longer keys keep only the last 4 chars.
fn mask(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 {
        return "*".repeat(n);
    }
    let tail: String = s.chars().skip(n - 4).collect();
    format!("{}{tail}", "*".repeat((n - 4).min(32)))
}

#[derive(Debug, Clone, PartialEq)]
pub enum KeyFetch {
    Loading,
    Ok(KeyInfo),
    Err(KeyFetchError),
}

#[derive(Debug, Clone, PartialEq)]
pub enum KeyFetchError {
    Gateway(GatewayError),
    KeychainLocked,
    Other,
}

impl KeyFetchError {
    fn short(&self, ja: bool) -> String {
        match self {
            Self::Gateway(g) => g.short_label(ja),
            Self::KeychainLocked => {
                if ja {
                    "キーチェーンロック".into()
                } else {
                    "keychain locked".into()
                }
            }
            Self::Other => {
                if ja {
                    "取得失敗 (r で再取得)".into()
                } else {
                    "unavailable (r to retry)".into()
                }
            }
        }
    }

    fn is_auth(&self) -> bool {
        matches!(self, Self::Gateway(g) if g.is_auth())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LaunchStage {
    FetchingModels,
    ModelsFailed { err: String, has_cache: bool },
    PreparingHerdr,
    HerdrFailed(String),
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Picker,
    Add {
        input: String,
        error: Option<String>,
        checking: Option<Instant>,
        check_gen: u64,
    },
    ConfirmDelete,
    ConfirmRisk {
        id: String,
        reason: String,
    },
    Help,
    Launching {
        id: String,
        label: String,
        stage: LaunchStage,
        started: Instant,
    },
}

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    RefreshAll,
    StartCheck { check_id: u64, secret: String },
    Delete(String),
    StartLaunch { id: String, allow_no_models: bool },
    Suspend,
}

pub struct App {
    pub ja: bool,
    pub mode: Mode,
    pub state: State,
    pub infos: HashMap<String, KeyFetch>,
    pub list: ListState,
    pub started_at: Instant,
    pub tick: usize,
    next_gen: u64,
}

impl App {
    pub fn new(ja: bool, state: State) -> Self {
        let sel = state
            .last
            .as_ref()
            .and_then(|l| state.keys.iter().position(|k| &k.id == l))
            .or((!state.keys.is_empty()).then_some(0));
        let mut infos = HashMap::new();
        for k in &state.keys {
            infos.insert(k.id.clone(), KeyFetch::Loading);
        }
        Self {
            ja,
            mode: Mode::Picker,
            state,
            infos,
            list: ListState::default().with_selected(sel),
            started_at: Instant::now(),
            tick: 0,
            next_gen: 1,
        }
    }

    fn s<'a>(&self, ja: &'a str, en: &'a str) -> &'a str {
        if self.ja { ja } else { en }
    }

    pub fn is_animating(&self) -> bool {
        matches!(
            self.mode,
            Mode::Add {
                checking: Some(_),
                ..
            } | Mode::Launching {
                stage: LaunchStage::FetchingModels | LaunchStage::PreparingHerdr,
                ..
            }
        ) || self.infos.values().any(|v| matches!(v, KeyFetch::Loading))
    }

    fn selected(&self) -> Option<&SavedKey> {
        self.list.selected().and_then(|i| self.state.keys.get(i))
    }

    fn open_add(&mut self) {
        self.mode = Mode::Add {
            input: String::new(),
            error: None,
            checking: None,
            check_gen: 0,
        };
    }

    pub fn on_paste(&mut self, s: &str) {
        if let Mode::Add {
            input,
            error,
            checking: None,
            ..
        } = &mut self.mode
        {
            let clean: String = s.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                input.push_str(&clean);
                *error = None;
            }
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('z') {
            return Action::Suspend;
        }
        match &mut self.mode {
            Mode::Help => match k.code {
                KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Picker,
                _ => {}
            },
            Mode::Picker => match k.code {
                KeyCode::Up | KeyCode::Char('k') => self.list.select_previous(),
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(n) = self.state.keys.len().checked_sub(1) {
                        let cur = self.list.selected().unwrap_or(0);
                        self.list.select(Some((cur + 1).min(n)));
                    }
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    if !self.state.keys.is_empty() {
                        self.list.select(Some(0));
                    }
                }
                KeyCode::Char('G') | KeyCode::End => {
                    if let Some(last) = self.state.keys.len().checked_sub(1) {
                        self.list.select(Some(last));
                    }
                }
                KeyCode::Enter => {
                    if self.state.keys.is_empty() {
                        self.open_add();
                    } else if let Some(k) = self.selected().cloned() {
                        if let Some(reason) = self.launch_risk_reason(&k.id) {
                            self.mode = Mode::ConfirmRisk { id: k.id, reason };
                        } else {
                            return self.begin_launch(&k.id, &k.label, false);
                        }
                    }
                }
                KeyCode::Char('a') => self.open_add(),
                KeyCode::Char('d') if self.selected().is_some() => {
                    self.mode = Mode::ConfirmDelete;
                }
                KeyCode::Char('r') if !self.state.keys.is_empty() => {
                    for k in &self.state.keys {
                        self.infos.insert(k.id.clone(), KeyFetch::Loading);
                    }
                    self.started_at = Instant::now();
                    return Action::RefreshAll;
                }
                KeyCode::Char('?') => self.mode = Mode::Help,
                KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
                _ => {}
            },
            Mode::Add {
                input,
                error,
                checking,
                check_gen,
            } => {
                if checking.is_some() {
                    if k.code == KeyCode::Esc {
                        *checking = None;
                        *check_gen = 0;
                    }
                    return Action::None;
                }
                if k.modifiers.contains(KeyModifiers::CONTROL) {
                    match k.code {
                        KeyCode::Char('u') => {
                            input.clear();
                            *error = None;
                        }
                        KeyCode::Char('w') => {
                            while input.ends_with(char::is_whitespace) {
                                input.pop();
                            }
                            while input.chars().last().is_some_and(|c| !c.is_whitespace()) {
                                input.pop();
                            }
                            *error = None;
                        }
                        _ => {}
                    }
                    return Action::None;
                }
                match k.code {
                    KeyCode::Esc => self.mode = Mode::Picker,
                    KeyCode::Backspace => {
                        input.pop();
                        *error = None;
                    }
                    KeyCode::Enter => {
                        let trimmed = input.trim().to_string();
                        if trimmed.is_empty() {
                            return Action::None;
                        }
                        let check_id = self.next_gen;
                        self.next_gen += 1;
                        *error = None;
                        *checking = Some(Instant::now());
                        *check_gen = check_id;
                        return Action::StartCheck {
                            check_id,
                            secret: trimmed,
                        };
                    }
                    KeyCode::Char(c) if !c.is_control() => {
                        input.push(c);
                        *error = None;
                    }
                    _ => {}
                }
            }
            Mode::ConfirmDelete => {
                let target = self.selected().map(|k| k.id.clone());
                self.mode = Mode::Picker;
                if let (KeyCode::Char('y' | 'Y'), Some(id)) = (k.code, target) {
                    return Action::Delete(id);
                }
            }
            Mode::ConfirmRisk { id, .. } => {
                let id = id.clone();
                let label = self.state.key_label(&id).unwrap_or(&id).to_string();
                self.mode = Mode::Picker;
                if matches!(k.code, KeyCode::Char('y' | 'Y')) {
                    return self.begin_launch(&id, &label, false);
                }
            }
            Mode::Launching {
                id, label, stage, ..
            } => {
                let id = id.clone();
                let label = label.clone();
                match stage {
                    LaunchStage::FetchingModels | LaunchStage::PreparingHerdr => {
                        if k.code == KeyCode::Esc {
                            self.mode = Mode::Picker;
                        }
                    }
                    LaunchStage::ModelsFailed { .. } => match k.code {
                        KeyCode::Char('r') => {
                            return self.begin_launch(&id, &label, false);
                        }
                        KeyCode::Enter => {
                            return self.begin_launch(&id, &label, true);
                        }
                        KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Picker,
                        _ => {}
                    },
                    LaunchStage::HerdrFailed(_) => match k.code {
                        KeyCode::Char('r') => return self.begin_launch(&id, &label, false),
                        KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Picker,
                        _ => {}
                    },
                }
            }
        }
        Action::None
    }

    fn begin_launch(&mut self, id: &str, label: &str, allow_no_models: bool) -> Action {
        self.mode = Mode::Launching {
            id: id.to_string(),
            label: label.to_string(),
            stage: LaunchStage::FetchingModels,
            started: Instant::now(),
        };
        Action::StartLaunch {
            id: id.to_string(),
            allow_no_models,
        }
    }

    fn launch_risk_reason(&self, id: &str) -> Option<String> {
        match self.infos.get(id) {
            Some(KeyFetch::Err(e)) if e.is_auth() => Some(
                self.s(
                    "このキーは無効または失効しています。そのまま起動しますか？",
                    "This key is invalid or revoked. Launch anyway?",
                )
                .into(),
            ),
            Some(KeyFetch::Ok(info))
                if gateway::expiry_status(info.expires_at.as_deref()) == ExpiryState::Expired =>
            {
                Some(
                    self.s(
                        "このキーは有効期限が切れています。そのまま起動しますか？",
                        "This key has expired. Launch anyway?",
                    )
                    .into(),
                )
            }
            Some(KeyFetch::Ok(info)) if info.remaining().is_some_and(|r| r <= 0.0) => Some(
                self.s(
                    "このキーは上限額に達しています。そのまま起動しますか？",
                    "This key has reached its spending limit. Launch anyway?",
                )
                .into(),
            ),
            _ => None,
        }
    }

    pub fn on_checked(
        &mut self,
        check_id: u64,
        res: std::result::Result<(String, KeyInfo), String>,
    ) {
        let Mode::Add {
            error,
            checking,
            check_gen,
            ..
        } = &mut self.mode
        else {
            return;
        };
        if *check_gen != check_id {
            return;
        }
        match res {
            Ok((id, info)) => {
                self.list
                    .select(self.state.keys.iter().position(|k| k.id == id));
                self.infos.insert(id, KeyFetch::Ok(info));
                self.mode = Mode::Picker;
            }
            Err(e) => {
                *error = Some(e);
                *checking = None;
                *check_gen = 0;
            }
        }
    }

    pub fn on_deleted(&mut self, id: &str) {
        self.infos.remove(id);
        let n = self.state.keys.len();
        self.list
            .select((n > 0).then(|| self.list.selected().unwrap_or(0).min(n - 1)));
    }

    fn row_line(&self, k: &SavedKey, selected: bool, area_w: u16) -> Line<'static> {
        let mark = if self.state.last.as_deref() == Some(k.id.as_str()) {
            "* "
        } else {
            "  "
        };
        let (name_w, usage_w, show_exp) = key_table_cols(area_w as usize);
        let (usage_text, usage_color, exp_text, exp_color) = self.format_key_cols(k, !show_exp);
        let name_col = pad_width(&k.label, name_w);
        let usage_col = if show_exp {
            pad_width(&usage_text, usage_w)
        } else {
            truncate_width(&usage_text, usage_w)
        };

        if selected {
            // Single selection signal: REVERSED without overriding foreground colors.
            let mut spans = vec![
                Span::raw(mark),
                Span::raw(name_col),
                Span::raw("  "),
                Span::raw(usage_col),
            ];
            if show_exp {
                spans.push(Span::raw("  "));
                spans.push(Span::raw(exp_text));
            }
            Line::from(spans).style(Style::default().add_modifier(Modifier::REVERSED))
        } else {
            let mut spans = vec![
                Span::styled(mark, fg(Color::Cyan)),
                Span::styled(name_col, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::styled(usage_col, usage_color),
            ];
            if show_exp {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(exp_text, exp_color));
            }
            Line::from(spans)
        }
    }

    fn format_key_cols(&self, k: &SavedKey, compact: bool) -> (String, Style, String, Style) {
        let spin = SPINNER[self.tick % SPINNER.len()];
        let show_spin = self.started_at.elapsed() >= Duration::from_millis(150);
        match self.infos.get(&k.id) {
            None | Some(KeyFetch::Loading) => {
                let s = if show_spin {
                    format!("{spin} {}", self.s("取得中…", "loading…"))
                } else {
                    self.s("取得中…", "loading…").to_string()
                };
                (s, fg(Color::DarkGray), "-".into(), fg(Color::DarkGray))
            }
            Some(KeyFetch::Err(e)) => {
                let (prefix, color) = if e.is_auth() {
                    ("✗ ", fg(Color::Red))
                } else {
                    ("! ", fg(Color::Yellow))
                };
                (
                    format!("{prefix}{}", e.short(self.ja)),
                    color,
                    "-".into(),
                    fg(Color::DarkGray),
                )
            }
            Some(KeyFetch::Ok(i)) => {
                let exp_state = gateway::expiry_status(i.expires_at.as_deref());
                let (exp_text, exp_style) = match (&i.expires_at, exp_state) {
                    (None, _) => (
                        self.s("無期限", "no expiry").to_string(),
                        fg(Color::DarkGray),
                    ),
                    (Some(e), ExpiryState::Expired) => {
                        (format!("{} ✗", e.get(..10).unwrap_or(e)), fg(Color::Red))
                    }
                    (Some(e), ExpiryState::Soon) => {
                        (format!("{} !", e.get(..10).unwrap_or(e)), fg(Color::Yellow))
                    }
                    (Some(e), _) => (e.get(..10).unwrap_or(e).to_string(), fg(Color::DarkGray)),
                };
                if exp_state == ExpiryState::Expired {
                    return (
                        self.s("✗ 期限切れ", "✗ expired").to_string(),
                        fg(Color::Red),
                        exp_text,
                        exp_style,
                    );
                }
                let usage = i.usage.unwrap_or(0.0);
                let (u_text, u_style) = match (i.limit, i.remaining()) {
                    (Some(lim), Some(rem)) => {
                        let ratio = if lim > 0.0 { rem / lim } else { 0.0 };
                        if rem <= 0.0 {
                            (
                                self.s("✗ 上限到達", "✗ limit reached").to_string(),
                                fg(Color::Red),
                            )
                        } else {
                            let low = ratio <= 0.15 || rem <= 500.0;
                            let pre = if low { "! " } else { "" };
                            let s = match (compact, self.ja) {
                                (true, true) => format!("{pre}残 {}", yen(rem)),
                                (true, false) => format!("{pre}{} left", yen(rem)),
                                (false, true) => {
                                    format!("{pre}残 {} ({} / {})", yen(rem), yen(usage), yen(lim))
                                }
                                (false, false) => {
                                    format!(
                                        "{pre}{} left ({} / {})",
                                        yen(rem),
                                        yen(usage),
                                        yen(lim)
                                    )
                                }
                            };
                            (s, fg(if low { Color::Yellow } else { Color::Green }))
                        }
                    }
                    _ => {
                        let s = if compact {
                            if self.ja {
                                format!("利用 {}", yen(usage))
                            } else {
                                format!("{} used", yen(usage))
                            }
                        } else if self.ja {
                            format!("利用 {} (上限なし)", yen(usage))
                        } else {
                            format!("{} used (no limit)", yen(usage))
                        };
                        (s, Style::default())
                    }
                };
                (u_text, u_style, exp_text, exp_style)
            }
        }
    }

    fn selected_detail_bar(&self) -> Option<String> {
        let k = self.selected()?;
        let (u, _, e, _) = self.format_key_cols(k, false);
        Some(format!("{}  {u}  {} {e}", k.label, self.s("期限", "exp")))
    }

    pub fn render(&mut self, f: &mut Frame) {
        let area = f.area();
        if area.width < 48 || area.height < 12 {
            let msg = if self.ja {
                format!(
                    "端末が狭すぎます (最小 48x12、現在 {}x{})",
                    area.width, area.height
                )
            } else {
                format!(
                    "Terminal too small (need 48x12, got {}x{})",
                    area.width, area.height
                )
            };
            let p = Paragraph::new(Line::from(Span::styled(msg, fg(Color::Yellow))))
                .wrap(Wrap { trim: true });
            f.render_widget(p, area);
            return;
        }

        let wide_head = area.width >= 80;
        let has_confirm = matches!(self.mode, Mode::ConfirmDelete | Mode::ConfirmRisk { .. });
        let narrow_detail = !self.state.keys.is_empty() && area.width < 80 && !has_confirm;
        let head_h = if wide_head { 2 } else { 1 };
        let alert_h = if has_confirm || narrow_detail { 1 } else { 0 };

        let [head, body, alert, sep, foot] = Layout::vertical([
            Constraint::Length(head_h),
            Constraint::Min(3),
            Constraint::Length(alert_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        // Header (no outer box; 1-2 clean lines)
        let mut h_lines = vec![Line::from(vec![
            Span::styled("lolipoper", bold_fg(Color::Magenta)),
            Span::raw("  "),
            Span::styled(
                self.s(
                    "ロリポップ！AIゲートウェイ 非公式ランチャー (運営会社とは無関係)",
                    "Unofficial Lolipop! AI Gateway launcher (not affiliated)",
                ),
                fg(Color::Yellow),
            ),
        ])];
        if wide_head {
            h_lines.push(Line::from(Span::styled(
                self.s(
                    "herdr 内で claude / codex / pi が自動接続 ⋅ 既存設定は変更しません",
                    "Auto-routes claude / codex / pi in herdr ⋅ Existing configs untouched",
                ),
                fg(Color::DarkGray),
            )));
        }
        f.render_widget(Paragraph::new(h_lines), head);

        let hline = "─".repeat(area.width as usize);
        if self.state.keys.is_empty() {
            let lines = vec![
                Line::from(Span::styled(hline.clone(), fg(Color::DarkGray))),
                Line::from(""),
                Line::from(format!(
                    "  {}",
                    self.s(
                        "保存済みの API キーがありません。",
                        "No saved API keys yet."
                    )
                )),
                Line::from(""),
                Line::from(format!(
                    "  {}",
                    self.s(
                        "1. コンソールで API キーを作成: https://ai-gateway.lolipop.jp",
                        "1. Create an API key in the console: https://ai-gateway.lolipop.jp",
                    )
                )),
                Line::from(format!(
                    "  {}",
                    self.s(
                        "2. Enter または a でキーを追加して起動",
                        "2. Press Enter or a to add a key and start",
                    )
                )),
                Line::from(""),
                Line::from(Span::styled(
                    format!(
                        "  [ {} ]",
                        self.s("Enter / a: API キーを追加", "Enter / a: Add API key")
                    ),
                    bold_fg(Color::Cyan),
                )),
            ];
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
        } else {
            let [tbl_head, tbl_sep, tbl_list] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .areas(body);

            let (name_w, usage_w, show_exp) = key_table_cols(area.width as usize);
            let header_line = if show_exp {
                format!(
                    "  {}  {}  {}",
                    pad_width(self.s("キー名", "Key"), name_w),
                    pad_width(self.s("上限残 / 利用額", "Remaining / Usage"), usage_w),
                    self.s("有効期限", "Expires")
                )
            } else {
                format!(
                    "  {}  {}",
                    pad_width(self.s("キー名", "Key"), name_w),
                    self.s("残額 / 利用額", "Left / Usage")
                )
            };
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(header_line, fg(Color::DarkGray)))),
                tbl_head,
            );
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(hline.clone(), fg(Color::DarkGray)))),
                tbl_sep,
            );

            let sel = self.list.selected();
            let items: Vec<ListItem> = self
                .state
                .keys
                .iter()
                .enumerate()
                .map(|(idx, k)| ListItem::new(self.row_line(k, sel == Some(idx), area.width)))
                .collect();
            f.render_stateful_widget(List::new(items), tbl_list, &mut self.list);
        }

        // Alert / confirmation / narrow detail bar
        if alert_h > 0 {
            match &self.mode {
                Mode::ConfirmDelete => {
                    if let Some(k) = self.selected() {
                        let (pre, suf) = if self.ja {
                            ("! 「", "」を削除しますか？ (鍵保存先からも消去) [y/N]")
                        } else {
                            ("! Delete \"", "\"? Also removed from key storage [y/N]")
                        };
                        let budget = (area.width as usize)
                            .saturating_sub(pre.width() + suf.width())
                            .max(6);
                        let msg = format!("{pre}{}{suf}", truncate_width(&k.label, budget));
                        f.render_widget(
                            Paragraph::new(Line::from(Span::styled(
                                truncate_width(&msg, area.width as usize),
                                bold_fg(Color::Red),
                            ))),
                            alert,
                        );
                    }
                }
                Mode::ConfirmRisk { reason, .. } => {
                    let suf = " [y/N]";
                    let budget = (area.width as usize).saturating_sub(2 + suf.width()).max(8);
                    let msg = format!("! {}{suf}", truncate_width(reason, budget));
                    f.render_widget(
                        Paragraph::new(Line::from(Span::styled(msg, bold_fg(Color::Yellow)))),
                        alert,
                    );
                }
                _ if narrow_detail => {
                    if let Some(d) = self.selected_detail_bar() {
                        f.render_widget(
                            Paragraph::new(Line::from(Span::styled(
                                truncate_width(&d, area.width as usize),
                                fg(Color::Cyan),
                            ))),
                            alert,
                        );
                    }
                }
                _ => {}
            }
        }

        f.render_widget(
            Paragraph::new(Line::from(Span::styled(hline, fg(Color::DarkGray)))),
            sep,
        );
        let foot_text = if self.state.keys.is_empty() {
            self.s(
                "Enter / a 追加 ⋅ ? 詳細 ⋅ q 終了",
                "Enter / a add ⋅ ? details ⋅ q quit",
            )
        } else if area.width < 60 {
            self.s("↵ 起動 a 追加 d 削除 ? q", "↵ go a add d del ? q")
        } else {
            self.s(
                "Enter 起動 ⋅ a 追加 ⋅ d 削除 ⋅ r 更新 ⋅ ? 詳細 ⋅ q 終了",
                "Enter launch ⋅ a add ⋅ d delete ⋅ r refresh ⋅ ? details ⋅ q quit",
            )
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_width(foot_text, area.width as usize),
                fg(Color::DarkGray),
            ))),
            foot,
        );

        // Overlays
        match &self.mode {
            Mode::Add {
                input,
                error,
                checking,
                ..
            } => self.render_add_overlay(f, area, input, error.as_deref(), *checking),
            Mode::Help => self.render_help_overlay(f, area),
            Mode::Launching {
                label,
                stage,
                started,
                ..
            } => self.render_launching_overlay(f, area, label, stage, *started),
            _ => {}
        }
    }

    fn render_add_overlay(
        &self,
        f: &mut Frame,
        area: Rect,
        input: &str,
        error: Option<&str>,
        checking: Option<Instant>,
    ) {
        let popup = centered_rect(area, 70, 10);
        f.render_widget(Clear, popup);
        let title = self.s(" API キーを追加 ", " Add API key ");
        let mut lines = vec![
            Line::from(self.s(
                "コンソール (https://ai-gateway.lolipop.jp) のキーを貼り付け",
                "Paste a key from the console (https://ai-gateway.lolipop.jp)",
            )),
            Line::from(Span::styled(
                self.s(
                    "名前はコンソール上のキー名が自動取得されます。",
                    "The key name is fetched automatically from the console.",
                ),
                fg(Color::DarkGray),
            )),
            Line::from(""),
        ];
        let masked = mask(input);
        let input_line = if checking.is_some() {
            Line::from(format!("{}: {masked}", self.s("キー", "Key")))
        } else {
            Line::from(vec![
                Span::raw(format!("{}: {masked}", self.s("キー", "Key"))),
                Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
            ])
        };
        lines.push(input_line);

        if let Some(started) = checking {
            let secs = started.elapsed().as_secs();
            let spin = SPINNER[self.tick % SPINNER.len()];
            let msg = if started.elapsed() >= Duration::from_millis(150) {
                if self.ja {
                    format!("{spin} ゲートウェイに確認中… ({secs}s)")
                } else {
                    format!("{spin} Verifying with gateway… ({secs}s)")
                }
            } else {
                self.s("確認中…", "Verifying…").to_string()
            };
            lines.push(Line::from(Span::styled(msg, fg(Color::Cyan))));
        } else if let Some(err) = error {
            lines.push(Line::from(Span::styled(format!("✗ {err}"), fg(Color::Red))));
            lines.push(Line::from(Span::styled(
                self.s(
                    "  キーを確認するか Ctrl+U で消去して貼り付け直してください。",
                    "  Check the key or press Ctrl+U to clear and paste again.",
                ),
                fg(Color::DarkGray),
            )));
        } else {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(""));
        let help = if checking.is_some() {
            self.s("Esc キャンセル", "Esc cancel")
        } else {
            self.s(
                "Enter 確認して保存 ⋅ Ctrl+U 全消去 ⋅ Esc キャンセル",
                "Enter verify & save ⋅ Ctrl+U clear ⋅ Esc cancel",
            )
        };
        lines.push(Line::from(Span::styled(help, fg(Color::DarkGray))));

        let block = Block::bordered()
            .title(title)
            .padding(Padding::horizontal(1))
            .border_style(fg(Color::Cyan));
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            popup,
        );
    }

    fn render_help_overlay(&self, f: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 72, 19);
        f.render_widget(Clear, popup);
        let title = self.s(
            " lolipoper について (? / Esc で閉じる) ",
            " About lolipoper (? / Esc to close) ",
        );
        let head = |s: &'static str| Line::from(Span::styled(s, bold_fg(Color::Cyan)));
        let lines = if self.ja {
            vec![
                Line::from("ロリポップ！AIゲートウェイ利用者による非公式ツールです。"),
                Line::from(""),
                head("仕組み"),
                Line::from(" ・herdr 専用セッション「lolipoper」で起動します"),
                Line::from(" ・~/.claude / ~/.codex / ~/.pi / 通常の herdr は変更しません"),
                Line::from(" ・キーは各 CLI 起動時のみ読み出し、シェル環境変数に置きません"),
                Line::from(" ・Claude Code の出力上限は既定 8192 (402 防止。環境変数で上書可)"),
                Line::from(""),
                head("キーの保存先"),
                Line::from(" ・macOS: キーチェーン (サービス名 lolipoper)"),
                Line::from(" ・Linux / WSL2: ~/.config/lolipoper/keys/ (0600)"),
                Line::from(""),
                head("herdr 内ショートカット"),
                Line::from(" ・Ctrl+B m: モデル一覧・一括変更ポップアップ"),
                Line::from(" ・Ctrl+B i: 右側ペイン (状態 / モデル一覧) の表示切替"),
            ]
        } else {
            vec![
                Line::from("Unofficial tool made by a Lolipop! AI Gateway user."),
                Line::from(""),
                head("How it works"),
                Line::from(" - Opens a dedicated herdr session \"lolipoper\""),
                Line::from(" - Does not modify ~/.claude, ~/.codex, ~/.pi, or usual herdr"),
                Line::from(" - Reads the key only when a CLI starts; never exported to shell"),
                Line::from(" - Sets CLAUDE_CODE_MAX_OUTPUT_TOKENS=8192 unless already set"),
                Line::from(""),
                head("Key storage"),
                Line::from(" - macOS: Keychain (service \"lolipoper\")"),
                Line::from(" - Linux / WSL2: ~/.config/lolipoper/keys/ (mode 0600)"),
                Line::from(""),
                head("Inside herdr"),
                Line::from(" - Ctrl+B m: Models & batch model switcher popup"),
                Line::from(" - Ctrl+B i: Toggle right-side Gateway / Models pane"),
            ]
        };
        let block = Block::bordered()
            .title(title)
            .padding(Padding::horizontal(1))
            .border_style(fg(Color::Cyan));
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            popup,
        );
    }

    fn render_launching_overlay(
        &self,
        f: &mut Frame,
        area: Rect,
        label: &str,
        stage: &LaunchStage,
        started: Instant,
    ) {
        let popup = centered_rect(area, 68, 8);
        f.render_widget(Clear, popup);
        let spin = SPINNER[self.tick % SPINNER.len()];
        let secs = started.elapsed().as_secs();
        let title = self.s(" 起動中 ", " Launching ");
        let lines = match stage {
            LaunchStage::FetchingModels => vec![
                Line::from(Span::styled(
                    if self.ja {
                        format!("{spin} モデル一覧を取得中… ({label}, {secs}s)")
                    } else {
                        format!("{spin} Fetching model list… ({label}, {secs}s)")
                    },
                    fg(Color::Cyan),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    self.s("Esc キャンセル", "Esc cancel"),
                    fg(Color::DarkGray),
                )),
            ],
            LaunchStage::PreparingHerdr => vec![
                Line::from(Span::styled(
                    if self.ja {
                        format!(
                            "{spin} herdr {} を確認・準備中… ({secs}s)",
                            launch::HERDR_VERSION
                        )
                    } else {
                        format!(
                            "{spin} Checking/preparing herdr {}… ({secs}s)",
                            launch::HERDR_VERSION
                        )
                    },
                    fg(Color::Cyan),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    self.s("Esc キャンセル", "Esc cancel"),
                    fg(Color::DarkGray),
                )),
            ],
            LaunchStage::ModelsFailed { err, has_cache } => vec![
                Line::from(Span::styled(
                    format!(
                        "✗ {}: {err}",
                        self.s("モデル一覧の取得に失敗", "Failed to fetch models")
                    ),
                    fg(Color::Red),
                )),
                Line::from(Span::styled(
                    if *has_cache {
                        self.s(
                            "前回のモデル設定のまま起動するか、再試行してください。",
                            "Retry or continue with the previously saved models.",
                        )
                    } else {
                        self.s(
                            "初回のため pi / codex はモデル未取得のままでは使えません。",
                            "First launch: pi / codex need the model list to work properly.",
                        )
                    },
                    fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    self.s(
                        "r 再試行 ⋅ Enter そのまま続行 ⋅ Esc 戻る",
                        "r retry ⋅ Enter continue anyway ⋅ Esc back",
                    ),
                    fg(Color::DarkGray),
                )),
            ],
            LaunchStage::HerdrFailed(err) => vec![
                Line::from(Span::styled(
                    format!(
                        "✗ {}",
                        self.s("herdr の準備に失敗しました", "Failed to prepare herdr")
                    ),
                    fg(Color::Red),
                )),
                Line::from(err.clone()),
                Line::from(""),
                Line::from(Span::styled(
                    self.s("r 再試行 ⋅ Esc 戻る", "r retry ⋅ Esc back"),
                    fg(Color::DarkGray),
                )),
            ],
        };
        let block = Block::bordered()
            .title(title)
            .padding(Padding::horizontal(1))
            .border_style(fg(Color::Cyan));
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            popup,
        );
    }
}

fn key_table_cols(w: usize) -> (usize, usize, bool) {
    let (name_w, show_exp) = if w >= 100 {
        (36, true)
    } else if w >= 80 {
        (26, true)
    } else if w >= 60 {
        (24, false)
    } else {
        (w.saturating_sub(22).clamp(12, 20), false)
    };
    let usage_w = if show_exp {
        w.saturating_sub(2 + name_w + 2 + 14).max(18)
    } else {
        w.saturating_sub(2 + name_w + 2).max(12)
    };
    (name_w, usage_w, show_exp)
}

enum BgMsg {
    KeyInfo(String, KeyFetch),
    Checked {
        check_id: u64,
        secret: String,
        res: std::result::Result<KeyInfo, GatewayError>,
    },
    LaunchProgress(u64, LaunchStage),
    LaunchReady(u64, LaunchPlan),
    LaunchErr(u64, LaunchStage),
}

fn spawn_key_fetches(dir: &Path, ids: Vec<String>, tx: mpsc::Sender<BgMsg>) {
    if ids.is_empty() {
        return;
    }
    let queue = Arc::new(Mutex::new(ids));
    let workers = 3.min(queue.lock().unwrap().len());
    for _ in 0..workers {
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let base = gateway::base_url();
            loop {
                let id = {
                    let mut q = queue.lock().unwrap();
                    q.pop()
                };
                let Some(id) = id else { break };
                let res = match store::get_secret(&dir, &id) {
                    Ok(s) => match gateway::key_info(&base, &s) {
                        Ok(info) => KeyFetch::Ok(info),
                        Err(e) => KeyFetch::Err(KeyFetchError::Gateway(e)),
                    },
                    Err(e) => {
                        let msg = e.to_string();
                        if store::is_keychain_locked_error(&msg) {
                            KeyFetch::Err(KeyFetchError::KeychainLocked)
                        } else {
                            KeyFetch::Err(KeyFetchError::Other)
                        }
                    }
                };
                if tx.send(BgMsg::KeyInfo(id, res)).is_err() {
                    break;
                }
            }
        });
    }
}

fn spawn_launch_prep(
    launch_id: u64,
    dir: PathBuf,
    key_id: String,
    allow_no_models: bool,
    ja: bool,
    tx: mpsc::Sender<BgMsg>,
) {
    std::thread::spawn(move || {
        match launch::prepare_models(&dir, &key_id) {
            Ok(()) => {}
            Err(e) => {
                let has_cache = dir.join("pi").join("models.json").exists();
                if !allow_no_models && !has_cache {
                    let _ = tx.send(BgMsg::LaunchErr(
                        launch_id,
                        LaunchStage::ModelsFailed {
                            err: e.localized(ja),
                            has_cache,
                        },
                    ));
                    return;
                }
            }
        }
        let _ = tx.send(BgMsg::LaunchProgress(
            launch_id,
            LaunchStage::PreparingHerdr,
        ));
        match launch::prepare_session(&dir) {
            Ok(plan) => {
                let _ = tx.send(BgMsg::LaunchReady(launch_id, plan));
            }
            Err(e) => {
                let _ = tx.send(BgMsg::LaunchErr(
                    launch_id,
                    LaunchStage::HerdrFailed(e.to_string()),
                ));
            }
        }
    });
}

/// Runs the single-screen launcher TUI. Returns a ready `LaunchPlan`, or `None` if quit.
pub fn run(dir: &Path) -> Result<Option<LaunchPlan>> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(t(
            "対話端末 (TTY) が必要です。端末上で `lolipoper` を実行してください。",
            "An interactive terminal (TTY) is required. Run `lolipoper` in a terminal.",
        )
        .into());
    }
    let state = State::load(dir)?;
    let (tx, rx) = mpsc::channel::<BgMsg>();
    let ids: Vec<String> = state.keys.iter().map(|k| k.id.clone()).collect();
    spawn_key_fetches(dir, ids, tx.clone());

    let ja = is_ja();
    let mut app = App::new(ja, state);

    ratatui::run(|term| -> Result<Option<LaunchPlan>> {
        let _paste = PasteGuard::enable()?;
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut launch_gen: u64 = 0;

        loop {
            while let Ok(msg) = rx.try_recv() {
                dirty = true;
                match msg {
                    BgMsg::KeyInfo(id, res) => {
                        if let KeyFetch::Ok(info) = &res
                            && !info.label.is_empty()
                            && let Some(saved) = app.state.keys.iter_mut().find(|k| k.id == id)
                            && saved.label != info.label
                        {
                            saved.label = info.label.clone();
                            let _ = app.state.save(dir);
                        }
                        app.infos.insert(id, res);
                    }
                    BgMsg::Checked {
                        check_id,
                        secret,
                        res,
                    } => {
                        let out = match res {
                            Ok(info) => app
                                .state
                                .add(dir, &info.label, &secret)
                                .map(|id| (id, info))
                                .map_err(|e| e.to_string()),
                            Err(e) => Err(e.localized(ja)),
                        };
                        app.on_checked(check_id, out);
                    }
                    BgMsg::LaunchProgress(lid, st) if lid == launch_gen => {
                        if let Mode::Launching { stage, .. } = &mut app.mode {
                            *stage = st;
                        }
                    }
                    BgMsg::LaunchErr(lid, st) if lid == launch_gen => {
                        if let Mode::Launching { stage, .. } = &mut app.mode {
                            *stage = st;
                        }
                    }
                    BgMsg::LaunchReady(lid, plan) if lid == launch_gen => {
                        if let Mode::Launching { id, label, .. } = &app.mode {
                            app.state.last = Some(id.clone());
                            app.state.save(dir)?;
                            // Seed status-cache.json so tab_bar_right and Gateway show immediately.
                            if let Some(KeyFetch::Ok(info)) = app.infos.get(id) {
                                let cache = StatusCache {
                                    key_id: id.clone(),
                                    label: label.clone(),
                                    info: Some(info.clone()),
                                    error_short: None,
                                    auth_failed: false,
                                    updated_at: store::now_unix(),
                                    updated_hm: store::local_hm(),
                                };
                                let _ = store::save_status_cache(dir, &cache);
                            }
                            return Ok(Some(plan));
                        }
                    }
                    BgMsg::LaunchProgress(..) | BgMsg::LaunchErr(..) | BgMsg::LaunchReady(..) => {}
                }
            }

            if app.is_animating() && last_tick.elapsed() >= Duration::from_millis(120) {
                app.tick = app.tick.wrapping_add(1);
                last_tick = Instant::now();
                dirty = true;
            }

            if dirty {
                term.draw(|f| app.render(f))?;
                dirty = false;
            }

            let wait = if app.is_animating() {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(250)
            };
            if !event::poll(wait)? {
                continue;
            }
            let action = match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    dirty = true;
                    app.on_key(k)
                }
                Event::Paste(s) => {
                    dirty = true;
                    app.on_paste(&s);
                    Action::None
                }
                Event::Resize(_, _) => {
                    dirty = true;
                    Action::None
                }
                _ => Action::None,
            };
            match action {
                Action::None => {}
                Action::Quit => return Ok(None),
                Action::Suspend => {
                    suspend(term)?;
                    dirty = true;
                }
                Action::RefreshAll => {
                    let ids: Vec<String> = app.state.keys.iter().map(|k| k.id.clone()).collect();
                    spawn_key_fetches(dir, ids, tx.clone());
                }
                Action::StartCheck { check_id, secret } => {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let res = gateway::key_info(&gateway::base_url(), &secret);
                        let _ = tx.send(BgMsg::Checked {
                            check_id,
                            secret,
                            res,
                        });
                    });
                }
                Action::Delete(id) => {
                    app.state.delete(dir, &id)?;
                    app.on_deleted(&id);
                }
                Action::StartLaunch {
                    id,
                    allow_no_models,
                } => {
                    launch_gen += 1;
                    app.state.last = Some(id.clone());
                    app.state.save(dir)?;
                    spawn_launch_prep(
                        launch_gen,
                        dir.to_path_buf(),
                        id,
                        allow_no_models,
                        ja,
                        tx.clone(),
                    );
                }
            }
        }
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    pub fn buf_to_string(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
        (0..h)
            .map(|y| {
                let mut line = String::new();
                let mut skip = false;
                for x in 0..w {
                    if skip {
                        skip = false;
                        continue;
                    }
                    let sym = buf[(x, y)].symbol();
                    line.push_str(sym);
                    if sym.width() == 2 {
                        skip = true;
                    }
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn state(n: usize, last: Option<&str>) -> State {
        State {
            keys: (0..n)
                .map(|i| SavedKey {
                    id: format!("k{i}"),
                    label: format!("key{i}"),
                })
                .collect(),
            last: last.map(String::from),
            ..State::default()
        }
    }

    fn render_at(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| app.render(f)).unwrap();
        buf_to_string(term.backend().buffer(), w, h)
    }

    #[test]
    fn single_screen_shows_unofficial_in_both_languages() {
        let mut ja = App::new(true, State::default());
        assert!(render_at(&mut ja, 80, 24).contains("非公式ランチャー"));
        let mut en = App::new(false, State::default());
        assert!(render_at(&mut en, 80, 24).contains("Unofficial"));
    }

    #[test]
    fn cursor_starts_on_last_key_and_launches_directly_without_intro() {
        let mut app = App::new(false, state(3, Some("k2")));
        assert_eq!(app.mode, Mode::Picker);
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::StartLaunch {
                id: "k2".into(),
                allow_no_models: false
            }
        );
        app.mode = Mode::Picker;
        app.on_key(key(KeyCode::Up));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::StartLaunch {
                id: "k1".into(),
                allow_no_models: false
            }
        );
        app.mode = Mode::Picker;
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(app.list.selected(), Some(0));
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(app.list.selected(), Some(2));
    }

    #[test]
    fn cjk_and_remaining_usage_align_cleanly() {
        let mut st = state(0, None);
        st.keys.push(SavedKey {
            id: "k0".into(),
            label: "個人開発用キー（日本語名）".into(),
        });
        let mut app = App::new(true, st);
        app.infos.insert(
            "k0".into(),
            KeyFetch::Ok(KeyInfo {
                label: "個人開発用キー（日本語名）".into(),
                limit: Some(5000.0),
                limit_remaining: Some(3750.0),
                limit_reset: None,
                usage: Some(1250.0),
                expires_at: Some("2027-03-31T00:00:00Z".into()),
            }),
        );
        let s = render_at(&mut app, 80, 24);
        assert!(s.contains("残 ¥3,750 (¥1,250 / ¥5,000)"), "{s}");
        assert!(s.contains("2027-03-31"), "{s}");
        // Narrow mode hides expiry column and renders detail bar instead of crashing.
        let narrow = render_at(&mut app, 64, 18);
        assert!(narrow.contains("残 ¥3,750"), "{narrow}");
        // Too small terminal shows explicit message.
        let tiny = render_at(&mut app, 40, 10);
        assert!(tiny.contains("48x12"), "{tiny}");
    }

    #[test]
    fn add_key_and_cancel_async_check() {
        let mut app = App::new(false, state(0, None));
        // Empty picker opens Add directly on Enter.
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert!(matches!(app.mode, Mode::Add { .. }));
        app.on_paste("  dummy-secret-1234\n");
        let act = app.on_key(key(KeyCode::Enter));
        let Action::StartCheck { check_id, secret } = act else {
            panic!("expected StartCheck, got {act:?}");
        };
        assert_eq!(secret, "dummy-secret-1234");
        let s = render_at(&mut app, 80, 24);
        assert!(!s.contains("dummy-secret-1234"), "key must be masked");
        assert!(s.contains("*************1234"), "{s}");
        // Esc cancels verification; stale completion is ignored.
        app.on_key(key(KeyCode::Esc));
        app.on_checked(check_id, Err("late error".into()));
        assert!(matches!(app.mode, Mode::Add { error: None, .. }));
        // Ctrl+U clears input.
        app.on_key(ctrl('u'));
        assert!(matches!(&app.mode, Mode::Add { input, .. } if input.is_empty()));
    }

    #[test]
    fn delete_and_help_overlay() {
        let mut app = App::new(false, state(2, Some("k1")));
        app.on_key(key(KeyCode::Char('?')));
        assert_eq!(app.mode, Mode::Help);
        assert!(render_at(&mut app, 80, 24).contains("Ctrl+B m"));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Picker);

        app.on_key(key(KeyCode::Char('d')));
        assert!(render_at(&mut app, 80, 24).contains("[y/N]"));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::Delete("k1".into())
        );
    }

    #[test]
    fn mask_and_yen_and_width() {
        assert_eq!(mask("ab"), "**");
        assert_eq!(mask("12345678"), "********");
        assert_eq!(mask("123456789"), "*****6789");
        assert_eq!(yen(1250.0), "¥1,250");
        assert_eq!(yen(1250.5), "¥1,250.50");
        assert_eq!(pad_width("日本語", 8), "日本語  ");
        assert_eq!(truncate_width("日本語テスト", 7), "日本語⋯");
    }
}
