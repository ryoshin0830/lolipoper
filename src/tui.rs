//! Single-screen launcher TUI + shared rendering/terminal helpers.

use crate::gateway::{self, BudgetState, ExpiryState, GatewayError, KeyInfo};
use crate::launch;
use crate::store::{self, SavedKey, State};
use crate::{Result, SecretString, is_ja, t};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap};
use std::collections::{HashMap, VecDeque};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn no_color() -> bool {
    static NC: OnceLock<bool> = OnceLock::new();
    *NC.get_or_init(|| std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()))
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
struct PasteGuard;

impl PasteGuard {
    fn enable() -> Result<Self> {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for PasteGuard {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    }
}

fn suspend(term: &mut ratatui::DefaultTerminal) -> Result<()> {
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
    let raw = if v.abs().fract() == 0.0 {
        format!("{:.0}", v.abs())
    } else {
        format!("{:.2}", v.abs())
    };
    let (int, frac) = raw
        .split_once('.')
        .map_or((raw.as_str(), ""), |(i, f)| (i, f));
    let mut grouped = String::new();
    for (idx, ch) in int.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let grouped: String = grouped.chars().rev().collect();
    let sign = if v < 0.0 { "-" } else { "" };
    if frac.is_empty() {
        format!("{sign}¥{grouped}")
    } else {
        format!("{sign}¥{grouped}.{frac}")
    }
}

/// Shared expiry string + semantic style for launcher and status panel.
pub(crate) fn format_expiry(info: &KeyInfo, ja: bool) -> (String, Style) {
    match (&info.expires_at, info.expiry_state()) {
        (None, _) => (
            if ja { "無期限" } else { "no expiry" }.into(),
            fg(Color::DarkGray),
        ),
        (Some(e), ExpiryState::Expired) => (
            format!("{} ✗", e.get(..10).unwrap_or(e)),
            bold_fg(Color::Red),
        ),
        (Some(e), ExpiryState::Soon) => {
            (format!("{} !", e.get(..10).unwrap_or(e)), fg(Color::Yellow))
        }
        (Some(e), _) => (e.get(..10).unwrap_or(e).into(), fg(Color::DarkGray)),
    }
}

/// Truncates `s` to at most `max_w` terminal display columns, adding `⋯` when clipped.
pub(crate) fn truncate_width(s: &str, max_w: usize) -> String {
    if max_w == 0 || s.width() <= max_w {
        return if max_w == 0 { String::new() } else { s.into() };
    }
    let (mut out, mut w, budget) = (String::new(), 0, max_w.saturating_sub(1));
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

pub(crate) fn pad_width(s: &str, width: usize) -> String {
    let t = truncate_width(s, width);
    let pad = width.saturating_sub(t.width());
    if pad == 0 {
        t
    } else {
        format!("{t}{}", " ".repeat(pad))
    }
}

/// Shared list navigation (`Up`/`Down`/`j`/`k`/`PgUp`/`PgDn`/`g`/`G`/`Home`/`End`).
pub(crate) fn handle_list_nav(list: &mut ListState, len: usize, code: KeyCode) -> bool {
    let delta: Option<isize> = match code {
        KeyCode::Up | KeyCode::Char('k') => Some(-1),
        KeyCode::Down | KeyCode::Char('j') => Some(1),
        KeyCode::PageUp => Some(-10),
        KeyCode::PageDown => Some(10),
        KeyCode::Char('g') | KeyCode::Home => {
            list.select((len > 0).then_some(0));
            return true;
        }
        KeyCode::Char('G') | KeyCode::End => {
            list.select(len.checked_sub(1));
            return true;
        }
        _ => None,
    };
    if let Some(d) = delta {
        if len == 0 {
            list.select(None);
        } else {
            let cur = list.selected().unwrap_or(0) as isize;
            list.select(Some((cur + d).clamp(0, (len - 1) as isize) as usize));
        }
        return true;
    }
    false
}

/// Shared TUI loop helper: redraws if dirty and polls crossterm events.
pub(crate) fn poll_tui_step(
    term: &mut ratatui::DefaultTerminal,
    animating: bool,
    dirty: &mut bool,
    render: impl FnOnce(&mut Frame),
) -> Result<Option<Event>> {
    if *dirty {
        term.draw(render)?;
        *dirty = false;
    }
    let wait = Duration::from_millis(if animating { 80 } else { 300 });
    if !event::poll(wait)? {
        return Ok(None);
    }
    let ev = event::read()?;
    if matches!(ev, Event::Resize(_, _)) {
        *dirty = true;
        return Ok(None);
    }
    Ok(Some(ev))
}

fn mask(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 {
        return "*".repeat(n);
    }
    let tail: String = s.chars().skip(n - 4).collect();
    format!("{}{tail}", "*".repeat((n - 4).min(32)))
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmTarget {
    Delete(String),
    LaunchRisk(String),
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Picker,
    Add {
        input: SecretString,
        error: Option<String>,
        checking: Option<Instant>,
        check_id: u64,
    },
    Confirm {
        msg: String,
        color: Color,
        target: ConfirmTarget,
    },
    Help,
    Launching {
        id: String,
        label: String,
        status: String,
        /// `Some(can_continue)` on failure; `None` while still in progress.
        failed: Option<bool>,
        started: Instant,
    },
}

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    RefreshAll,
    StartCheck { check_id: u64, secret: SecretString },
    Delete(String),
    StartLaunch { id: String, allow_no_models: bool },
    Suspend,
}

pub struct App {
    pub ja: bool,
    pub mode: Mode,
    pub state: State,
    /// `None` = loading, `Some(Ok)` = fetched, `Some(Err)` = error.
    pub infos: HashMap<String, Option<std::result::Result<KeyInfo, GatewayError>>>,
    pub list: ListState,
    pub started_at: Instant,
    pub tick: usize,
    next_id: u64,
}

impl App {
    pub fn new(ja: bool, state: State) -> Self {
        let sel = state
            .last
            .as_ref()
            .and_then(|l| state.keys.iter().position(|k| &k.id == l))
            .or((!state.keys.is_empty()).then_some(0));
        let infos = state.keys.iter().map(|k| (k.id.clone(), None)).collect();
        Self {
            ja,
            mode: Mode::Picker,
            state,
            infos,
            list: ListState::default().with_selected(sel),
            started_at: Instant::now(),
            tick: 0,
            next_id: 1,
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
            } | Mode::Launching { failed: None, .. }
        ) || self.infos.values().any(Option::is_none)
    }

    fn selected(&self) -> Option<&SavedKey> {
        self.list.selected().and_then(|i| self.state.keys.get(i))
    }

    fn open_add(&mut self) {
        self.mode = Mode::Add {
            input: SecretString::default(),
            error: None,
            checking: None,
            check_id: 0,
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
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            match k.code {
                KeyCode::Char('c') => return Action::Quit,
                KeyCode::Char('z') => return Action::Suspend,
                _ => {}
            }
        }
        match &mut self.mode {
            Mode::Help => {
                if matches!(k.code, KeyCode::Char('?' | 'q') | KeyCode::Esc) {
                    self.mode = Mode::Picker;
                }
            }
            Mode::Picker => {
                if handle_list_nav(&mut self.list, self.state.keys.len(), k.code) {
                    return Action::None;
                }
                match k.code {
                    KeyCode::Enter => {
                        if self.state.keys.is_empty() {
                            self.open_add();
                        } else if let Some(k) = self.selected().cloned() {
                            if let Some(reason) = self.launch_risk_reason(&k.id) {
                                self.mode = Mode::Confirm {
                                    msg: reason.into(),
                                    color: Color::Yellow,
                                    target: ConfirmTarget::LaunchRisk(k.id),
                                };
                            } else {
                                return self.begin_launch(&k.id, &k.label, false);
                            }
                        }
                    }
                    KeyCode::Char('a') => self.open_add(),
                    KeyCode::Char('d') => {
                        if let Some(k) = self.selected().cloned() {
                            self.mode = Mode::Confirm {
                                msg: k.label,
                                color: Color::Red,
                                target: ConfirmTarget::Delete(k.id),
                            };
                        }
                    }
                    KeyCode::Char('r') if !self.state.keys.is_empty() => {
                        for k in &self.state.keys {
                            self.infos.insert(k.id.clone(), None);
                        }
                        self.started_at = Instant::now();
                        return Action::RefreshAll;
                    }
                    KeyCode::Char('?') => self.mode = Mode::Help,
                    KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
                    _ => {}
                }
            }
            Mode::Add {
                input,
                error,
                checking,
                check_id,
            } => {
                if checking.is_some() {
                    if k.code == KeyCode::Esc {
                        *checking = None;
                        *check_id = 0;
                    }
                    return Action::None;
                }
                if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('u') {
                    input.clear();
                    *error = None;
                    return Action::None;
                }
                match k.code {
                    KeyCode::Esc => self.mode = Mode::Picker,
                    KeyCode::Backspace => {
                        input.pop();
                        *error = None;
                    }
                    KeyCode::Enter => {
                        let trimmed = input.as_str().trim().to_string();
                        if trimmed.is_empty() {
                            return Action::None;
                        }
                        let id = self.next_id;
                        self.next_id += 1;
                        *error = None;
                        *checking = Some(Instant::now());
                        *check_id = id;
                        return Action::StartCheck {
                            check_id: id,
                            secret: SecretString::new(trimmed),
                        };
                    }
                    KeyCode::Char(c) if !c.is_control() => {
                        input.push(c);
                        *error = None;
                    }
                    _ => {}
                }
            }
            Mode::Confirm { target, .. } => {
                let target = target.clone();
                self.mode = Mode::Picker;
                if matches!(k.code, KeyCode::Char('y' | 'Y')) {
                    return match target {
                        ConfirmTarget::Delete(id) => Action::Delete(id),
                        ConfirmTarget::LaunchRisk(id) => {
                            let label = self.state.key_label(&id).unwrap_or(&id).to_string();
                            self.begin_launch(&id, &label, false)
                        }
                    };
                }
            }
            Mode::Launching {
                id, label, failed, ..
            } => {
                let (id, label, failed) = (id.clone(), label.clone(), *failed);
                match (failed, k.code) {
                    (None, KeyCode::Esc) => self.mode = Mode::Picker,
                    (Some(_), KeyCode::Char('r')) => return self.begin_launch(&id, &label, false),
                    (Some(true), KeyCode::Enter) => return self.begin_launch(&id, &label, true),
                    (Some(_), KeyCode::Esc | KeyCode::Char('q')) => self.mode = Mode::Picker,
                    _ => {}
                }
            }
        }
        Action::None
    }

    fn begin_launch(&mut self, id: &str, label: &str, allow_no_models: bool) -> Action {
        let status = self
            .s("モデル一覧を取得中…", "Fetching model list…")
            .to_string();
        self.mode = Mode::Launching {
            id: id.into(),
            label: label.into(),
            status,
            failed: None,
            started: Instant::now(),
        };
        Action::StartLaunch {
            id: id.into(),
            allow_no_models,
        }
    }

    fn launch_risk_reason(&self, id: &str) -> Option<&'static str> {
        match self.infos.get(id).and_then(|v| v.as_ref()) {
            Some(Err(e)) if e.is_auth() => Some(self.s(
                "このキーは無効または失効しています。そのまま起動しますか？",
                "This key is invalid or revoked. Launch anyway?",
            )),
            Some(Ok(i)) if i.expiry_state() == ExpiryState::Expired => Some(self.s(
                "このキーは有効期限が切れています。そのまま起動しますか？",
                "This key has expired. Launch anyway?",
            )),
            Some(Ok(i)) if i.budget_state() == BudgetState::Exhausted => Some(self.s(
                "このキーは上限額に達しています。そのまま起動しますか？",
                "This key has reached its spending limit. Launch anyway?",
            )),
            _ => None,
        }
    }

    pub fn on_checked(&mut self, cid: u64, res: std::result::Result<(String, KeyInfo), String>) {
        let Mode::Add {
            error,
            checking,
            check_id,
            ..
        } = &mut self.mode
        else {
            return;
        };
        if *check_id != cid {
            return;
        }
        match res {
            Ok((id, info)) => {
                self.list
                    .select(self.state.keys.iter().position(|k| k.id == id));
                self.infos.insert(id, Some(Ok(info)));
                self.mode = Mode::Picker;
            }
            Err(e) => {
                *error = Some(e);
                *checking = None;
                *check_id = 0;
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
        let (u_text, u_style, exp_text, exp_style) = self.format_key_cols(k, !show_exp);
        let name_col = pad_width(&k.label, name_w);
        let usage_col = if show_exp {
            pad_width(&u_text, usage_w)
        } else {
            truncate_width(&u_text, usage_w)
        };
        let s = |st: Style| if selected { Style::default() } else { st };
        let mut spans = vec![
            Span::styled(mark, s(fg(Color::Cyan))),
            Span::styled(name_col, s(Style::default().add_modifier(Modifier::BOLD))),
            Span::raw("  "),
            Span::styled(usage_col, s(u_style)),
        ];
        if show_exp {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(exp_text, s(exp_style)));
        }
        let line = Line::from(spans);
        if selected {
            line.style(Style::default().add_modifier(Modifier::REVERSED))
        } else {
            line
        }
    }

    fn format_key_cols(&self, k: &SavedKey, compact: bool) -> (String, Style, String, Style) {
        let spin = SPINNER[self.tick % SPINNER.len()];
        let show_spin = self.started_at.elapsed() >= Duration::from_millis(150);
        match self.infos.get(&k.id).and_then(|v| v.as_ref()) {
            None => {
                let txt = self.s("取得中…", "loading…");
                let s = if show_spin {
                    format!("{spin} {txt}")
                } else {
                    txt.into()
                };
                (s, fg(Color::DarkGray), "-".into(), fg(Color::DarkGray))
            }
            Some(Err(e)) => {
                let (pre, col) = if e.is_auth() {
                    ("✗ ", Color::Red)
                } else {
                    ("! ", Color::Yellow)
                };
                (
                    format!("{pre}{}", e.short_label(self.ja)),
                    fg(col),
                    "-".into(),
                    fg(Color::DarkGray),
                )
            }
            Some(Ok(i)) => {
                let (exp_text, exp_style) = format_expiry(i, self.ja);
                if i.expiry_state() == ExpiryState::Expired {
                    return (
                        self.s("✗ 期限切れ", "✗ expired").into(),
                        fg(Color::Red),
                        exp_text,
                        exp_style,
                    );
                }
                let usage = i.usage.unwrap_or(0.0);
                let (u_text, u_style) = match i.budget_state() {
                    BudgetState::Exhausted => (
                        self.s("✗ 上限到達", "✗ limit reached").into(),
                        fg(Color::Red),
                    ),
                    BudgetState::Low | BudgetState::Ok => {
                        let low = i.budget_state() == BudgetState::Low;
                        let pre = if low { "! " } else { "" };
                        let (lim, rem) = (i.limit.unwrap_or(0.0), i.remaining().unwrap_or(0.0));
                        let s = match (compact, self.ja) {
                            (true, true) => format!("{pre}残 {}", yen(rem)),
                            (true, false) => format!("{pre}{} left", yen(rem)),
                            (false, true) => {
                                format!("{pre}残 {} ({} / {})", yen(rem), yen(usage), yen(lim))
                            }
                            (false, false) => {
                                format!("{pre}{} left ({} / {})", yen(rem), yen(usage), yen(lim))
                            }
                        };
                        (s, fg(if low { Color::Yellow } else { Color::Green }))
                    }
                    BudgetState::NoLimit => {
                        let s = match (compact, self.ja) {
                            (true, true) => format!("利用 {}", yen(usage)),
                            (true, false) => format!("{} used", yen(usage)),
                            (false, true) => format!("利用 {} (上限なし)", yen(usage)),
                            (false, false) => format!("{} used (no limit)", yen(usage)),
                        };
                        (s, Style::default())
                    }
                };
                (u_text, u_style, exp_text, exp_style)
            }
        }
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
            let top = area.height.saturating_sub(2) / 2;
            let [_, mid, _] = Layout::vertical([
                Constraint::Length(top),
                Constraint::Min(1),
                Constraint::Min(0),
            ])
            .areas(area);
            f.render_widget(
                Paragraph::new(Line::styled(msg, fg(Color::Yellow)))
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true }),
                mid,
            );
            return;
        }

        let wide = area.width >= 80;
        let has_confirm = matches!(self.mode, Mode::Confirm { .. });
        // R1: 3-line header on >= 80 cols (blank line separates header from table headings).
        let head_h = if wide { 3 } else { 1 };
        let alert_h = u16::from(has_confirm);

        let [head, body, alert, sep, foot] = Layout::vertical([
            Constraint::Length(head_h),
            Constraint::Min(3),
            Constraint::Length(alert_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        // Header (M6: compact unofficial notice on < 76 cols, always truncated cleanly)
        let tagline = if gateway::is_debug_base_url() {
            self.s(
                "[DEBUG] ローカルモック接続中 (本番ゲートウェイ不使用)",
                "[DEBUG] Connected to local mock (not production gateway)",
            )
        } else if area.width < 76 {
            self.s(
                "非公式ランチャー (運営無関係)",
                "Unofficial launcher (not affiliated)",
            )
        } else {
            self.s(
                "ロリポップ！AIゲートウェイ 非公式ランチャー (運営会社とは無関係)",
                "Unofficial Lolipop! AI Gateway launcher (not affiliated)",
            )
        };
        let max_tag = (area.width as usize).saturating_sub("lolipoper  ".len());
        let mut h_lines = vec![Line::from(vec![
            Span::styled("lolipoper", bold_fg(Color::Magenta)),
            Span::raw("  "),
            Span::styled(truncate_width(tagline, max_tag), fg(Color::Yellow)),
        ])];
        if wide {
            h_lines.push(Line::styled(
                truncate_width(
                    self.s(
                        "herdr 内で claude / codex / pi が自動接続 ⋅ 既存設定は変更しません",
                        "Auto-routes claude / codex / pi in herdr ⋅ Existing configs untouched",
                    ),
                    area.width as usize,
                ),
                fg(Color::DarkGray),
            ));
            h_lines.push(Line::from(""));
        }
        f.render_widget(Paragraph::new(h_lines), head);

        let hline = "─".repeat(area.width as usize);
        if self.state.keys.is_empty() {
            let lines = vec![
                Line::styled(hline.clone(), fg(Color::DarkGray)),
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
                Line::styled(
                    format!(
                        "  [ {} ]",
                        self.s("Enter / a: API キーを追加", "Enter / a: Add API key")
                    ),
                    bold_fg(Color::Cyan),
                ),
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
                Paragraph::new(Line::styled(header_line, fg(Color::DarkGray))),
                tbl_head,
            );
            f.render_widget(
                Paragraph::new(Line::styled(hline.clone(), fg(Color::DarkGray))),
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

        if let Mode::Confirm { msg, color, target } = &self.mode {
            let text = match target {
                ConfirmTarget::Delete(_) => {
                    let (pre, suf) = if self.ja {
                        ("! 「", "」を削除しますか？ (鍵保存先からも消去) [y/N]")
                    } else {
                        ("! Delete \"", "\"? Also removed from key storage [y/N]")
                    };
                    let budget = (area.width as usize)
                        .saturating_sub(pre.width() + suf.width())
                        .max(6);
                    format!("{pre}{}{suf}", truncate_width(msg, budget))
                }
                ConfirmTarget::LaunchRisk(_) => {
                    let suf = " [y/N]";
                    let budget = (area.width as usize).saturating_sub(2 + suf.width()).max(8);
                    format!("! {}{suf}", truncate_width(msg, budget))
                }
            };
            f.render_widget(Paragraph::new(Line::styled(text, bold_fg(*color))), alert);
        }

        f.render_widget(
            Paragraph::new(Line::styled(hline, fg(Color::DarkGray))),
            sep,
        );
        // R2 + M6: mode-aware footer; auto-shortens whenever full width exceeds terminal width.
        let (foot_full, foot_short) = match &self.mode {
            Mode::Confirm { .. } => (
                self.s(
                    "y 実行 ⋅ その他キー キャンセル",
                    "y confirm ⋅ any other key cancel",
                ),
                self.s("y 実行 ⋅ 他 キャンセル", "y confirm ⋅ other cancel"),
            ),
            Mode::Help => (
                self.s("? / Esc 閉じる", "? / Esc close"),
                self.s("Esc 閉じる", "Esc close"),
            ),
            Mode::Add {
                checking: Some(_), ..
            } => (
                self.s("Esc キャンセル", "Esc cancel"),
                self.s("Esc キャンセル", "Esc cancel"),
            ),
            Mode::Add { .. } => (
                self.s(
                    "Enter 確認して保存 ⋅ Ctrl+U 全消去 ⋅ Esc キャンセル",
                    "Enter verify & save ⋅ Ctrl+U clear ⋅ Esc cancel",
                ),
                self.s("↵ 保存 ⋅ ^U 消去 ⋅ Esc 戻", "↵ save ⋅ ^U clear ⋅ Esc"),
            ),
            Mode::Launching { failed: None, .. } => (
                self.s("Esc キャンセル", "Esc cancel"),
                self.s("Esc キャンセル", "Esc cancel"),
            ),
            Mode::Launching {
                failed: Some(true), ..
            } => (
                self.s(
                    "r 再試行 ⋅ Enter そのまま続行 ⋅ Esc 戻る",
                    "r retry ⋅ Enter continue anyway ⋅ Esc back",
                ),
                self.s("r 再試行 ⋅ ↵ 続行 ⋅ Esc", "r retry ⋅ ↵ continue ⋅ Esc"),
            ),
            Mode::Launching {
                failed: Some(false),
                ..
            } => (
                self.s("r 再試行 ⋅ Esc 戻る", "r retry ⋅ Esc back"),
                self.s("r 再試行 ⋅ Esc", "r retry ⋅ Esc"),
            ),
            Mode::Picker if self.state.keys.is_empty() => (
                self.s(
                    "Enter / a 追加 ⋅ ? 詳細 ⋅ q 終了",
                    "Enter / a add ⋅ ? details ⋅ q quit",
                ),
                self.s("↵/a 追加 ⋅ ? ⋅ q", "↵/a add ⋅ ? ⋅ q"),
            ),
            Mode::Picker => (
                self.s(
                    "Enter 起動 ⋅ a 追加 ⋅ d 削除 ⋅ r 更新 ⋅ ? 詳細 ⋅ q 終了",
                    "Enter launch ⋅ a add ⋅ d delete ⋅ r refresh ⋅ ? details ⋅ q quit",
                ),
                self.s(
                    "↵ 起動 ⋅ a 追加 ⋅ d 削除 ⋅ r ⋅ ? ⋅ q",
                    "Enter go ⋅ a add ⋅ d del ⋅ r ⋅ ? ⋅ q",
                ),
            ),
        };
        let foot_text = if foot_full.width() <= area.width as usize {
            foot_full
        } else {
            foot_short
        };
        f.render_widget(
            Paragraph::new(Line::styled(
                truncate_width(foot_text, area.width as usize),
                fg(Color::DarkGray),
            )),
            foot,
        );

        // Overlays (R2: on < 96 cols, clear entire body to avoid 2-char edge fragments)
        match &self.mode {
            Mode::Add {
                input,
                error,
                checking,
                ..
            } => {
                let mut lines = vec![
                    Line::from(self.s(
                        "コンソール (https://ai-gateway.lolipop.jp) のキーを貼り付け",
                        "Paste a key from the console (https://ai-gateway.lolipop.jp)",
                    )),
                    Line::styled(
                        self.s(
                            "名前はコンソール上のキー名が自動取得されます。",
                            "The key name is fetched automatically from the console.",
                        ),
                        fg(Color::DarkGray),
                    ),
                    Line::from(""),
                ];
                let masked = mask(input.as_str());
                let mut row = vec![Span::raw(format!("{}: {masked}", self.s("キー", "Key")))];
                if checking.is_none() {
                    row.push(Span::styled(
                        " ",
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                }
                lines.push(Line::from(row));
                if let Some(started) = checking {
                    let secs = started.elapsed().as_secs();
                    let spin = SPINNER[self.tick % SPINNER.len()];
                    let msg = if started.elapsed() >= Duration::from_millis(150) {
                        format!(
                            "{spin} {} ({secs}s)",
                            self.s("ゲートウェイに確認中…", "Verifying with gateway…")
                        )
                    } else {
                        self.s("確認中…", "Verifying…").into()
                    };
                    lines.push(Line::styled(msg, fg(Color::Cyan)));
                } else if let Some(err) = error {
                    lines.push(Line::styled(format!("✗ {err}"), fg(Color::Red)));
                    lines.push(Line::styled(
                        self.s(
                            "  キーを確認するか Ctrl+U で消去して貼り付け直してください。",
                            "  Check the key or press Ctrl+U to clear and paste again.",
                        ),
                        fg(Color::DarkGray),
                    ));
                }
                render_modal(
                    f,
                    area,
                    body,
                    self.s(" API キーを追加 ", " Add API key "),
                    70,
                    11,
                    lines,
                );
            }
            Mode::Help => {
                let head = |s: &'static str| Line::styled(s, bold_fg(Color::Cyan));
                let lines = if self.ja {
                    vec![
                        Line::from("ロリポップ！AIゲートウェイ利用者による非公式ツールです。"),
                        Line::from(""),
                        head("仕組み"),
                        Line::from(" ・herdr 専用セッション「lolipoper」で起動します"),
                        Line::from(" ・~/.claude / ~/.codex / ~/.pi / 通常の herdr は変更しません"),
                        Line::from(
                            " ・キーは各 CLI 起動時のみ読み出し、シェル環境変数に置きません",
                        ),
                        Line::from(
                            " ・Claude Code の出力上限は既定 8192 (402 防止。環境変数で上書可)",
                        ),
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
                        Line::from(
                            " - Reads the key only when a CLI starts; never exported to shell",
                        ),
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
                render_modal(
                    f,
                    area,
                    body,
                    self.s(" lolipoper について ", " About lolipoper "),
                    72,
                    17,
                    lines,
                );
            }
            Mode::Launching {
                label,
                status,
                failed,
                started,
                ..
            } => {
                let lines = match failed {
                    None => {
                        let spin = SPINNER[self.tick % SPINNER.len()];
                        vec![Line::styled(
                            format!(
                                "{spin} {status} ({label}, {}s)",
                                started.elapsed().as_secs()
                            ),
                            fg(Color::Cyan),
                        )]
                    }
                    Some(can_continue) => {
                        let mut v = vec![Line::styled(format!("✗ {status}"), fg(Color::Red))];
                        if *can_continue {
                            v.push(Line::styled(
                                self.s(
                                    "初回のため pi / codex はモデル未取得のままでは使えません。",
                                    "First launch: pi / codex need the model list to work properly.",
                                ),
                                fg(Color::Yellow),
                            ));
                        }
                        v
                    }
                };
                render_modal(
                    f,
                    area,
                    body,
                    self.s(" 起動中 ", " Launching "),
                    68,
                    7,
                    lines,
                );
            }
            _ => {}
        }
    }
}

/// Renders a modal: full-width clean sheet over `body` on `< 96` cols (R2), centered box on wide screens.
fn render_modal(
    f: &mut Frame,
    area: Rect,
    body: Rect,
    title: &'static str,
    max_w: u16,
    height: u16,
    lines: Vec<Line<'static>>,
) {
    let rect = if area.width < 96 {
        f.render_widget(Clear, body);
        let h = height.min(body.height);
        let y = body.y + body.height.saturating_sub(h) / 2;
        Rect::new(body.x, y, body.width, h)
    } else {
        let w = max_w.min(area.width.saturating_sub(2));
        let h = height.min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        Rect::new(x, y, w, h)
    };
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(title)
        .padding(Padding::horizontal(1))
        .border_style(fg(Color::Cyan));
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
}

/// 2-tier responsive table columns (M5: cap layout width at 104 so 140-col terminals stay compact).
fn key_table_cols(w: usize) -> (usize, usize, bool) {
    if w >= 80 {
        let col_w = w.min(104);
        let name_w = if w >= 100 { 32 } else { 26 };
        let usage_w = col_w.saturating_sub(2 + name_w + 2 + 14).clamp(18, 38);
        (name_w, usage_w, true)
    } else {
        let name_w = (w / 2).clamp(14, 24);
        let usage_w = w.saturating_sub(2 + name_w + 2).max(12);
        (name_w, usage_w, false)
    }
}

enum BgMsg {
    KeyInfo(String, std::result::Result<KeyInfo, GatewayError>),
    Checked {
        check_id: u64,
        secret: SecretString,
        res: std::result::Result<KeyInfo, GatewayError>,
    },
    LaunchProgress(u64, String),
    LaunchReady(u64),
    LaunchErr(u64, String, bool),
}

/// Fetches saved key metadata using at most 3 concurrent workers to avoid Keychain
/// lock contention and gateway bursts (S-16, P2-1).
fn spawn_key_fetches(dir: &Path, ids: Vec<String>, tx: mpsc::Sender<BgMsg>) {
    let workers = ids.len().min(3);
    if workers == 0 {
        return;
    }
    let queue = Arc::new(Mutex::new(VecDeque::from(ids)));
    let base = gateway::base_url();
    for _ in 0..workers {
        let (queue, tx, dir, base) = (
            Arc::clone(&queue),
            tx.clone(),
            dir.to_path_buf(),
            base.clone(),
        );
        std::thread::spawn(move || {
            while let Some(id) = queue.lock().ok().and_then(|mut q| q.pop_front()) {
                let res = store::get_secret_gateway(&dir, &id)
                    .and_then(|s| gateway::key_info(&base, s.as_str()));
                let _ = tx.send(BgMsg::KeyInfo(id, res));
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
        if let Err(e) = launch::prepare_models(&dir, &key_id)
            && !allow_no_models
            && !dir.join("pi").join("models.json").exists()
        {
            let msg = format!(
                "{}: {}",
                if ja {
                    "モデル一覧の取得に失敗"
                } else {
                    "Failed to fetch models"
                },
                e.localized(ja)
            );
            let _ = tx.send(BgMsg::LaunchErr(launch_id, msg, true));
            return;
        }
        let prep_msg = if ja {
            format!("herdr {} を確認・準備中…", launch::HERDR_VERSION)
        } else {
            format!("Checking/preparing herdr {}…", launch::HERDR_VERSION)
        };
        let _ = tx.send(BgMsg::LaunchProgress(launch_id, prep_msg));
        match launch::prepare_session(&dir) {
            Ok(()) => {
                let _ = tx.send(BgMsg::LaunchReady(launch_id));
            }
            Err(e) => {
                let _ = tx.send(BgMsg::LaunchErr(launch_id, e.to_string(), false));
            }
        }
    });
}

/// Runs the single-screen launcher TUI. Returns `true` when ready to `exec_herdr`.
pub fn run(dir: &Path) -> Result<bool> {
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

    ratatui::run(|term| -> Result<bool> {
        let _paste = PasteGuard::enable()?;
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut launch_gen: u64 = 0;

        loop {
            while let Ok(msg) = rx.try_recv() {
                dirty = true;
                match msg {
                    BgMsg::KeyInfo(id, res) => {
                        if let Ok(info) = &res
                            && !info.label.is_empty()
                            && let Some(saved) = app.state.keys.iter_mut().find(|k| k.id == id)
                            && saved.label != info.label
                        {
                            saved.label = info.label.clone();
                            let _ = app.state.save(dir);
                        }
                        app.infos.insert(id, Some(res));
                    }
                    BgMsg::Checked {
                        check_id,
                        secret,
                        res,
                    } => {
                        let out = match res {
                            Ok(info) => app
                                .state
                                .add(dir, &info.label, secret.as_str())
                                .map(|id| (id, info))
                                .map_err(|e| e.to_string()),
                            Err(e) => Err(e.localized(ja)),
                        };
                        app.on_checked(check_id, out);
                    }
                    BgMsg::LaunchProgress(lid, msg) if lid == launch_gen => {
                        if let Mode::Launching { status, .. } = &mut app.mode {
                            *status = msg;
                        }
                    }
                    BgMsg::LaunchErr(lid, msg, can_continue) if lid == launch_gen => {
                        if let Mode::Launching { status, failed, .. } = &mut app.mode {
                            *status = msg;
                            *failed = Some(can_continue);
                        }
                    }
                    BgMsg::LaunchReady(lid) if lid == launch_gen => {
                        if let Mode::Launching { id, label, .. } = &app.mode {
                            app.state.last = Some(id.clone());
                            app.state.save(dir)?;
                            if let Some(Some(Ok(info))) = app.infos.get(id) {
                                store::update_status_cache(dir, id, label, None, Ok(info), ja);
                            }
                            return Ok(true);
                        }
                    }
                    BgMsg::LaunchProgress(..) | BgMsg::LaunchErr(..) | BgMsg::LaunchReady(..) => {}
                }
            }

            let animating = app.is_animating();
            if animating && last_tick.elapsed() >= Duration::from_millis(120) {
                app.tick = app.tick.wrapping_add(1);
                last_tick = Instant::now();
                dirty = true;
            }
            let Some(ev) = poll_tui_step(term, animating, &mut dirty, |f| app.render(f))? else {
                continue;
            };
            let action = match ev {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    dirty = true;
                    app.on_key(k)
                }
                Event::Paste(s) => {
                    dirty = true;
                    app.on_paste(&s);
                    Action::None
                }
                _ => Action::None,
            };
            match action {
                Action::None => {}
                Action::Quit => return Ok(false),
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
                        let res = gateway::key_info(&gateway::base_url(), secret.as_str());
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
                let (mut line, mut skip) = (String::new(), false);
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
    fn single_screen_and_responsive_layouts() {
        let mut ja = App::new(true, State::default());
        assert!(render_at(&mut ja, 80, 24).contains("非公式ランチャー"));
        let mut en = App::new(false, State::default());
        assert!(render_at(&mut en, 80, 24).contains("Unofficial"));

        let mut st = state(0, None);
        st.keys.push(SavedKey {
            id: "k0".into(),
            label: "個人開発用キー（日本語名）".into(),
        });
        let mut app = App::new(true, st);
        app.infos.insert(
            "k0".into(),
            Some(Ok(KeyInfo {
                label: "個人開発用キー（日本語名）".into(),
                limit: Some(5000.0),
                limit_remaining: Some(3750.0),
                limit_reset: None,
                usage: Some(1250.0),
                expires_at: Some("2027-03-31T00:00:00Z".into()),
            })),
        );
        // 140x36 keeps columns compact (no 60-col gap between usage and expiry).
        let wide = render_at(&mut app, 140, 36);
        let key_row = wide
            .lines()
            .find(|l| l.contains("2027-03-31"))
            .unwrap()
            .trim_end();
        assert!(key_row.contains("残 ¥3,750 (¥1,250 / ¥5,000)"), "{key_row}");
        assert!(!key_row.contains(&" ".repeat(20)), "no huge gap: {key_row}");
        // 60x18 shows short unofficial notice cleanly without mid-word clipping.
        let narrow = render_at(&mut app, 60, 18);
        assert!(narrow.contains("非公式ランチャー (運営無関係)"), "{narrow}");
        let mut en60 = App::new(false, state(1, None));
        let en_out = render_at(&mut en60, 60, 18);
        assert!(
            en_out.contains("Unofficial launcher (not affiliated)"),
            "{en_out}"
        );
        assert!(en_out.contains("q"), "{en_out}");
        // < 48x12 centered notice.
        let tiny = render_at(&mut app, 44, 10);
        assert!(tiny.contains("48x12"), "{tiny}");
    }

    #[test]
    fn cursor_add_delete_help_flows() {
        let mut app = App::new(false, state(3, Some("k2")));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::StartLaunch {
                id: "k2".into(),
                allow_no_models: false
            }
        );
        app.mode = Mode::Picker;
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(app.list.selected(), Some(0));
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(app.list.selected(), Some(2));

        // Help clears full body on 80x24 (no edge fragments) and switches footer.
        app.on_key(key(KeyCode::Char('?')));
        let h = render_at(&mut app, 80, 24);
        assert!(h.contains("Ctrl+B m") && h.contains("? / Esc close"), "{h}");
        app.on_key(key(KeyCode::Esc));

        // Delete confirmation updates footer.
        app.on_key(key(KeyCode::Char('d')));
        let d = render_at(&mut app, 80, 24);
        assert!(d.contains("[y/N]") && d.contains("y confirm"), "{d}");
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::Delete("k2".into())
        );

        // Add key + async cancel.
        let mut empty = App::new(false, state(0, None));
        empty.on_key(key(KeyCode::Enter));
        empty.on_paste("  dummy-secret-1234\n");
        let Action::StartCheck { check_id, secret } = empty.on_key(key(KeyCode::Enter)) else {
            panic!("expected StartCheck");
        };
        assert_eq!(secret.as_str(), "dummy-secret-1234");
        assert!(render_at(&mut empty, 80, 24).contains("*************1234"));
        empty.on_key(key(KeyCode::Esc));
        empty.on_checked(check_id, Err("late".into()));
        assert!(matches!(empty.mode, Mode::Add { error: None, .. }));
        empty.on_key(ctrl('u'));
        assert!(matches!(&empty.mode, Mode::Add { input, .. } if input.is_empty()));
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
