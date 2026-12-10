//! Single-screen launcher TUI + shared rendering/terminal helpers.

use crate::gateway::{self, BudgetState, ExpiryState, GatewayError, KeyInfo};
use crate::launch;
use crate::store::{self, SavedKey, State};
use crate::theme::{self, Theme};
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
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Cell, Clear, HighlightSpacing, ListState, Padding, Paragraph, Row, Table,
    TableState, Wrap,
};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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

/// Shared expiry string + semantic style for launcher and sidebar (never appends `!`).
pub(crate) fn format_expiry(
    info: &KeyInfo,
    ja: bool,
    theme: &Theme,
    with_expired_label: bool,
) -> (String, Style) {
    match (&info.expires_at, info.expiry_state()) {
        (None, _) => (
            if ja { "無期限" } else { "no expiry" }.into(),
            theme.text_muted,
        ),
        (Some(e), ExpiryState::Expired) => {
            let d = e.get(..10).unwrap_or(e);
            let txt = if with_expired_label {
                if ja {
                    format!("期限切れ ({d})")
                } else {
                    format!("expired ({d})")
                }
            } else {
                d.into()
            };
            (txt, theme.status_error.add_modifier(Modifier::BOLD))
        }
        (Some(e), ExpiryState::Soon) => (e.get(..10).unwrap_or(e).into(), theme.status_warn),
        (Some(e), _) => (e.get(..10).unwrap_or(e).into(), theme.text_muted),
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

/// Shared selection navigation (`Up`/`Down`/`j`/`k`/`PgUp`/`PgDn`/`g`/`G`/`Home`/`End`).
fn nav_target(selected: Option<usize>, len: usize, code: KeyCode) -> Option<Option<usize>> {
    let clamp = |delta: isize| {
        (len > 0)
            .then(|| (selected.unwrap_or(0) as isize + delta).clamp(0, (len - 1) as isize) as usize)
    };
    Some(match code {
        KeyCode::Up | KeyCode::Char('k') => clamp(-1),
        KeyCode::Down | KeyCode::Char('j') => clamp(1),
        KeyCode::PageUp => clamp(-10),
        KeyCode::PageDown => clamp(10),
        KeyCode::Char('g') | KeyCode::Home => (len > 0).then_some(0),
        KeyCode::Char('G') | KeyCode::End => len.checked_sub(1),
        _ => return None,
    })
}

pub(crate) fn handle_list_nav(list: &mut ListState, len: usize, code: KeyCode) -> bool {
    nav_target(list.selected(), len, code)
        .map(|n| list.select(n))
        .is_some()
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
    StopSession,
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
        is_danger: bool,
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
    StopSession,
    StartLaunch { id: String, allow_no_models: bool },
    Suspend,
}

pub struct App {
    pub ja: bool,
    pub theme: Theme,
    pub mode: Mode,
    pub state: State,
    /// `None` = loading, `Some(Ok)` = fetched, `Some(Err)` = error.
    pub infos: HashMap<String, Option<std::result::Result<KeyInfo, GatewayError>>>,
    pub table: TableState,
    pub session_running: bool,
    pub started_at: Instant,
    pub tick: usize,
    next_id: u64,
}

impl App {
    pub fn new(ja: bool, theme: Theme, state: State) -> Self {
        let sel = state
            .last
            .as_ref()
            .and_then(|l| state.keys.iter().position(|k| &k.id == l))
            .or((!state.keys.is_empty()).then_some(0));
        let infos = state.keys.iter().map(|k| (k.id.clone(), None)).collect();
        let mut table = TableState::default();
        table.select(sel);
        Self {
            ja,
            theme,
            mode: Mode::Picker,
            state,
            infos,
            table,
            session_running: false,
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
        self.table.selected().and_then(|i| self.state.keys.get(i))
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
                if let Some(next) = nav_target(self.table.selected(), self.state.keys.len(), k.code)
                {
                    self.table.select(next);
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
                                    is_danger: false,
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
                                is_danger: true,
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
                    KeyCode::Char('s') if self.session_running => {
                        self.mode = Mode::Confirm {
                            msg: self
                                .s(
                                    "稼働中の lolipoper セッションを完全に停止しますか？ (全ペイン終了)",
                                    "Stop the running lolipoper session? (Closes all panes)",
                                )
                                .into(),
                            is_danger: true,
                            target: ConfirmTarget::StopSession,
                        };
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
                        let trimmed = input.trim().to_string();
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
                        ConfirmTarget::StopSession => Action::StopSession,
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
                self.table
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
        self.table
            .select((n > 0).then(|| self.table.selected().unwrap_or(0).min(n - 1)));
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
                (s, self.theme.text_muted, "-".into(), self.theme.text_muted)
            }
            Some(Err(e)) => {
                let st = if e.is_auth() {
                    self.theme.status_error
                } else {
                    self.theme.status_warn
                };
                (
                    e.short_label(self.ja),
                    st,
                    "-".into(),
                    self.theme.text_muted,
                )
            }
            Some(Ok(i)) => {
                let (exp_text, exp_style) = format_expiry(i, self.ja, &self.theme, false);
                if i.expiry_state() == ExpiryState::Expired {
                    return (
                        self.s("期限切れ", "expired").into(),
                        self.theme.status_error,
                        exp_text,
                        exp_style,
                    );
                }
                let usage = i.usage.unwrap_or(0.0);
                let (u_text, u_style) = match i.budget_state() {
                    BudgetState::Exhausted => (
                        self.s("上限到達", "limit reached").into(),
                        self.theme.status_error,
                    ),
                    BudgetState::Low | BudgetState::Ok => {
                        let low = i.budget_state() == BudgetState::Low;
                        let (lim, rem) = (i.limit.unwrap_or(0.0), i.remaining().unwrap_or(0.0));
                        let s = match (compact, self.ja) {
                            (true, true) => format!("残 {}", yen(rem)),
                            (true, false) => format!("{} left", yen(rem)),
                            (false, true) => {
                                format!("残 {} ({} / {})", yen(rem), yen(usage), yen(lim))
                            }
                            (false, false) => {
                                format!("{} left ({} / {})", yen(rem), yen(usage), yen(lim))
                            }
                        };
                        let st = if low {
                            self.theme.status_warn
                        } else {
                            self.theme.status_ok
                        };
                        (s, st)
                    }
                    BudgetState::NoLimit => {
                        let s = if self.ja {
                            format!("利用 {}", yen(usage))
                        } else {
                            format!("{} used", yen(usage))
                        };
                        (s, self.theme.text_primary)
                    }
                };
                (u_text, u_style, exp_text, exp_style)
            }
        }
    }

    pub fn render(&mut self, f: &mut Frame) {
        let full = f.area();
        if full.width < 48 || full.height < 12 {
            let msg = if self.ja {
                format!(
                    "端末が狭すぎます (最小 48x12、現在 {}x{})",
                    full.width, full.height
                )
            } else {
                format!(
                    "Terminal too small (need 48x12, got {}x{})",
                    full.width, full.height
                )
            };
            let top = full.height.saturating_sub(2) / 2;
            let [_, mid, _] = Layout::vertical([
                Constraint::Length(top),
                Constraint::Min(1),
                Constraint::Min(0),
            ])
            .areas(full);
            f.render_widget(
                Paragraph::new(Line::styled(msg, self.theme.status_warn))
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true }),
                mid,
            );
            return;
        }

        // Outer padding + centered 96-col container on wide terminals (designer-v2 §3-1).
        let hpad = if full.width >= 80 { 2 } else { 1 };
        let vpad = u16::from(full.height >= 16);
        let max_inner_w = 96u16;
        let inner_w = full.width.saturating_sub(hpad * 2).min(max_inner_w);
        let inner_x = full.x + (full.width.saturating_sub(inner_w)) / 2;
        let area = Rect::new(
            inner_x,
            full.y + vpad,
            inner_w,
            full.height.saturating_sub(vpad * 2),
        );

        let wide = area.width >= 68;
        let has_confirm = matches!(self.mode, Mode::Confirm { .. });
        let head_h = if wide { 3 } else { 2 };
        let alert_h = if has_confirm { 3 } else { 0 };

        let [head, body, alert, sep, foot] = Layout::vertical([
            Constraint::Length(head_h),
            Constraint::Min(4),
            Constraint::Length(alert_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);

        // Header
        let debug_mock = gateway::is_debug_base_url();
        let tagline = match (debug_mock, area.width < 68) {
            (true, true) => self.s("[DEBUG] ローカルモック接続中", "[DEBUG] Local mock"),
            (true, false) => self.s(
                "[DEBUG] ローカルモック接続中 (本番ゲートウェイ不使用)",
                "[DEBUG] Connected to local mock (not production gateway)",
            ),
            (false, true) => self.s(
                "非公式ランチャー (運営無関係)",
                "Unofficial launcher (not affiliated)",
            ),
            (false, false) => self.s(
                "ロリポップ！AIゲートウェイ 非公式ランチャー (運営会社とは無関係)",
                "Unofficial Lolipop! AI Gateway launcher (not affiliated)",
            ),
        };
        let tag_style = if debug_mock {
            self.theme.status_warn
        } else {
            self.theme.text_muted
        };
        let badge = self
            .session_running
            .then(|| self.s("● 稼働中", "● running"));
        let badge_reserve = badge.map_or(0, |b| b.width() + 2);
        let max_tag = (area.width as usize).saturating_sub("lolipoper   ".len() + badge_reserve);
        let shown_tag = truncate_width(tagline, max_tag);
        let mut h1_spans = vec![
            Span::styled("lolipoper", self.theme.accent_brand),
            Span::raw("   "),
            Span::styled(shown_tag.clone(), tag_style),
        ];
        if let Some(b) = badge {
            let used = "lolipoper   ".len() + shown_tag.width() + b.width();
            let gap = (area.width as usize).saturating_sub(used).max(1);
            h1_spans.push(Span::raw(" ".repeat(gap)));
            h1_spans.push(Span::styled(b, self.theme.status_ok));
        }
        let mut h_lines = vec![Line::from(h1_spans)];
        if wide {
            h_lines.push(Line::styled(
                truncate_width(
                    self.s(
                        "herdr 内で claude / codex / pi が自動接続 · 既存設定は変更しません",
                        "Auto-routes claude / codex / pi in herdr · Existing configs untouched",
                    ),
                    area.width as usize,
                ),
                self.theme.text_muted,
            ));
        }
        h_lines.push(Line::from(""));
        f.render_widget(Paragraph::new(h_lines), head);

        let hline = "─".repeat(area.width as usize);
        if self.state.keys.is_empty() {
            self.render_empty_card(f, body);
        } else {
            self.render_key_table(f, body, wide);
        }

        if let Mode::Confirm {
            msg,
            is_danger,
            target,
        } = &self.mode
        {
            let border_st = if *is_danger {
                self.theme.status_error
            } else {
                self.theme.status_warn
            };
            let text_w = (alert.width as usize).saturating_sub(6).max(8);
            let text = match target {
                ConfirmTarget::Delete(_) => {
                    let (pre, suf) = if self.ja {
                        ("「", "」を削除しますか？ (鍵保存先からも消去)")
                    } else {
                        ("Delete \"", "\"? (Also removed from key storage)")
                    };
                    let budget = text_w.saturating_sub(pre.width() + suf.width()).max(6);
                    format!("{pre}{}{suf}", truncate_width(msg, budget))
                }
                ConfirmTarget::LaunchRisk(_) | ConfirmTarget::StopSession => {
                    truncate_width(msg, text_w)
                }
            };
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(border_st)
                .padding(Padding::horizontal(2));
            f.render_widget(
                Paragraph::new(Line::styled(text, border_st.add_modifier(Modifier::BOLD)))
                    .block(block),
                alert,
            );
        }

        f.render_widget(
            Paragraph::new(Line::styled(hline, self.theme.border_subtle)),
            sep,
        );
        self.render_footer(f, foot);

        // Foreground modals with dimmed backdrop (anchor inside body when narrow to avoid header overlap, M4-a)
        let modal_area = if full.width < 96 { body } else { full };
        let prep_modal = |f: &mut Frame| {
            if full.width < 96 {
                f.render_widget(Clear, body);
            }
            theme::dim_area(f, full);
        };
        match &self.mode {
            Mode::Add {
                input,
                error,
                checking,
                ..
            } => {
                prep_modal(f);
                self.render_add_modal(f, modal_area, input, error.as_deref(), *checking);
            }
            Mode::Help => {
                prep_modal(f);
                self.render_help_modal(f, modal_area);
            }
            Mode::Launching {
                label,
                status,
                failed,
                started,
                ..
            } => {
                prep_modal(f);
                self.render_launching_modal(f, modal_area, label, status, *failed, *started);
            }
            _ => {}
        }
    }

    fn render_empty_card(&self, f: &mut Frame, body: Rect) {
        let card = theme::centered_rect(body, 56, 11);
        let cta = self.theme.keycap_footer(
            &[("Enter / a", self.s("API キーを追加", "Add API key"))],
            card.width.saturating_sub(6) as usize,
        );
        let lines = vec![
            Line::styled(
                self.s(
                    "保存済みの API キーがありません。",
                    "No saved API keys yet.",
                ),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
            Line::from(""),
            Line::styled(
                self.s(
                    "1. コンソールでキーを作成",
                    "1. Create an API key in the console",
                ),
                self.theme.text_primary,
            ),
            Line::styled("   https://ai-gateway.lolipop.jp", self.theme.accent_brand),
            Line::styled(
                self.s(
                    "2. Enter または a で貼り付けて開始",
                    "2. Press Enter or a to paste and start",
                ),
                self.theme.text_primary,
            ),
            Line::from(""),
            cta,
        ];
        let block = self.theme.modal_block(
            self.s(" はじめに ", " Getting started "),
            false,
            card.width < 44,
        );
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            card,
        );
    }

    fn render_key_table(&mut self, f: &mut Frame, body: Rect, show_exp: bool) {
        let usage_w: u16 = if show_exp {
            if body.width >= 86 { 32 } else { 29 }
        } else {
            (body.width / 2).clamp(16, 26)
        };
        let exp_w: u16 = 11;
        let extra = if show_exp { exp_w as usize + 2 } else { 0 };
        let name_budget = (body.width as usize)
            .saturating_sub(6 + usage_w as usize + extra)
            .max(10);

        let mut header_cells = vec![
            Cell::from(format!("  {}", self.s("キー名", "Key"))),
            Cell::from(self.s("残高 / 利用額", "Balance / Usage")),
        ];
        let mut widths = vec![Constraint::Fill(1), Constraint::Length(usage_w)];
        if show_exp {
            header_cells.push(Cell::from(self.s("有効期限", "Expires")));
            widths.push(Constraint::Length(exp_w));
        }
        let header = Row::new(header_cells)
            .style(self.theme.text_muted)
            .bottom_margin(1);

        let rows: Vec<Row> = self
            .state
            .keys
            .iter()
            .map(|k| {
                let is_last = self.state.last.as_deref() == Some(k.id.as_str());
                let (u_text, u_style, exp_text, exp_style) = self.format_key_cols(k, !show_exp);
                let name_line = Line::from(vec![
                    if is_last {
                        Span::styled("● ", self.theme.accent_brand)
                    } else {
                        Span::raw("  ")
                    },
                    Span::styled(
                        truncate_width(&k.label, name_budget),
                        if is_last {
                            self.theme.text_primary.add_modifier(Modifier::BOLD)
                        } else {
                            self.theme.text_primary
                        },
                    ),
                ]);
                let mut cells = vec![
                    Cell::from(name_line),
                    Cell::from(Line::styled(
                        truncate_width(&u_text, usage_w as usize),
                        u_style,
                    )),
                ];
                if show_exp {
                    cells.push(Cell::from(Line::styled(exp_text, exp_style)));
                }
                Row::new(cells)
            })
            .collect();

        let table = Table::new(rows, widths)
            .header(header)
            .column_spacing(2)
            .highlight_symbol(self.theme.rail())
            .highlight_spacing(HighlightSpacing::Always)
            .row_highlight_style(self.theme.row_selected);
        f.render_stateful_widget(table, body, &mut self.table);

        // Draw continuous hairline in the 1-row margin below the Table header.
        if body.height >= 2 {
            let line_area = Rect::new(body.x, body.y + 1, body.width, 1);
            f.render_widget(
                Paragraph::new(Line::styled(
                    "─".repeat(body.width as usize),
                    self.theme.border_subtle,
                )),
                line_area,
            );
        }
    }

    fn render_footer(&self, f: &mut Frame, foot: Rect) {
        let pairs: Vec<(&str, &str)> = match &self.mode {
            Mode::Confirm { target, .. } => vec![
                (
                    "y",
                    match target {
                        ConfirmTarget::Delete(_) => self.s("削除を実行", "confirm delete"),
                        ConfirmTarget::StopSession => self.s("停止を実行", "stop"),
                        ConfirmTarget::LaunchRisk(_) => self.s("起動する", "launch"),
                    },
                ),
                (
                    self.s("その他キー", "any key"),
                    self.s("キャンセル", "cancel"),
                ),
            ],
            Mode::Help => vec![("? / Esc", self.s("閉じる", "close"))],
            Mode::Add {
                checking: Some(_), ..
            }
            | Mode::Launching { failed: None, .. } => {
                vec![("Esc", self.s("キャンセル", "cancel"))]
            }
            Mode::Add { .. } => vec![
                ("Enter", self.s("確認して保存", "verify & save")),
                ("Ctrl+U", self.s("全消去", "clear")),
                ("Esc", self.s("キャンセル", "cancel")),
            ],
            Mode::Launching {
                failed: Some(can_continue),
                ..
            } => {
                let mut v = vec![("r", self.s("再試行", "retry"))];
                if *can_continue {
                    v.push(("Enter", self.s("そのまま続行", "continue anyway")));
                }
                v.push(("Esc", self.s("戻る", "back")));
                v
            }
            Mode::Picker if self.state.keys.is_empty() => {
                let mut v = vec![("Enter / a", self.s("追加", "add"))];
                if self.session_running {
                    v.push(("s", self.s("停止", "stop")));
                }
                v.push(("?", self.s("詳細", "details")));
                v.push(("q", self.s("終了", "quit")));
                v
            }
            Mode::Picker if self.session_running => vec![
                ("Enter", self.s("再接続", "resume")),
                ("a", self.s("追加", "add")),
                ("d", self.s("削除", "delete")),
                ("s", self.s("停止", "stop")),
                ("?", self.s("詳細", "details")),
                ("q", self.s("終了", "quit")),
            ],
            Mode::Picker => vec![
                ("Enter", self.s("起動", "launch")),
                ("a", self.s("追加", "add")),
                ("d", self.s("削除", "delete")),
                ("r", self.s("更新", "refresh")),
                ("?", self.s("詳細", "details")),
                ("q", self.s("終了", "quit")),
            ],
        };
        f.render_widget(
            Paragraph::new(self.theme.keycap_footer(&pairs, foot.width as usize)),
            foot,
        );
    }

    fn render_add_modal(
        &self,
        f: &mut Frame,
        area: Rect,
        input: &str,
        error: Option<&str>,
        checking: Option<Instant>,
    ) {
        let inner = self.theme.open_modal(
            f,
            area,
            64,
            12,
            self.s(" API キーを追加 ", " Add API key "),
            area.width < 66,
        );

        let [desc_a, gap_a, input_a, status_a] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .areas(inner);
        let _ = gap_a;

        let desc = vec![
            Line::styled(
                self.s(
                    "コンソール (https://ai-gateway.lolipop.jp) のキーを貼付",
                    "Paste a key from the console (https://ai-gateway.lolipop.jp)",
                ),
                self.theme.text_primary,
            ),
            Line::styled(
                self.s(
                    "キー名はコンソールから自動取得されます。",
                    "The key name is fetched automatically from the console.",
                ),
                self.theme.text_muted,
            ),
        ];
        f.render_widget(Paragraph::new(desc), desc_a);

        // Rounded input field + real terminal cursor via Frame::set_cursor_position
        let masked = mask(input);
        let field_block = self.theme.input_block(checking.is_none());
        let field_inner = field_block.inner(input_a);
        let shown = if masked.is_empty() && checking.is_none() {
            Line::styled(
                self.s("キーを貼り付け...", "Paste API key..."),
                self.theme.text_muted,
            )
        } else {
            Line::styled(masked.clone(), self.theme.text_primary)
        };
        f.render_widget(Paragraph::new(shown).block(field_block), input_a);

        if checking.is_none() && field_inner.width > 0 && field_inner.height > 0 {
            let cursor_x =
                field_inner.x + (masked.width() as u16).min(field_inner.width.saturating_sub(1));
            f.set_cursor_position((cursor_x, field_inner.y));
        }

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
            f.render_widget(
                Paragraph::new(Line::styled(msg, self.theme.accent_brand)),
                status_a,
            );
        } else if let Some(err) = error {
            let lines = vec![
                Line::styled(format!("✗ {err}"), self.theme.status_error),
                Line::styled(
                    self.s(
                        "キーを確認するか Ctrl+U で消去して貼り付け直してください。",
                        "Check the key or press Ctrl+U to clear and paste again.",
                    ),
                    self.theme.text_muted,
                ),
            ];
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), status_a);
        }
    }

    fn render_help_modal(&self, f: &mut Frame, area: Rect) {
        let inner = self.theme.open_modal(
            f,
            area,
            74,
            21,
            self.s(" lolipoper について ", " About lolipoper "),
            area.width < 66 || area.height <= 22,
        );
        let head = |s: &'static str| Line::styled(s, self.theme.accent_brand);
        let body = |s: &'static str| Line::styled(s, self.theme.text_primary);
        let mut lines = if self.ja {
            vec![
                body("ロリポップ！AIゲートウェイ利用者による非公式ツールです。"),
                Line::from(""),
                head("仕組み"),
                body(" · herdr 専用セッションで起動 (~/.claude / ~/.codex / ~/.pi は非変更)"),
                body(" · キーは各 CLI 起動時のみ読み出し、シェル環境変数に置きません"),
                body(" · Claude Code 出力上限は既定 8192 (402 防止。環境変数で上書可)"),
                Line::from(""),
                head("キーの保存先"),
                body(" · macOS キーチェーン / Linux ~/.config/lolipoper/keys (0600)"),
                Line::from(""),
                head("herdr 内ショートカット"),
                body(" · Ctrl+B ?: 使い方とペイン復元メニューを開く"),
                body(" · Ctrl+B m: モデル選択 (全ハーネスへ適用・稼働中は自動再開)"),
                body(" · Ctrl+B i: 右側パネル (lolipoper) の表示 / 復元 / 非表示"),
                body(" · Ctrl+B q: lolipoper を完全に終了 (確認つき・サーバー停止)"),
                body(" · Ctrl+B d: 作業を残して一時離脱 (停止は lolipoper stop)"),
            ]
        } else {
            vec![
                body("Unofficial tool made by a Lolipop! AI Gateway user."),
                Line::from(""),
                head("How it works"),
                body(" - Dedicated herdr session (~/.claude, ~/.codex, ~/.pi untouched)"),
                body(" - Reads the key only when a CLI starts; never exported to shell"),
                body(" - Sets CLAUDE_CODE_MAX_OUTPUT_TOKENS=8192 unless already set"),
                Line::from(""),
                head("Key storage"),
                body(" - macOS Keychain (lolipoper) / Linux ~/.config/lolipoper/keys (0600)"),
                Line::from(""),
                head("Inside herdr"),
                body(" - Ctrl+B ?: Open guide & pane recovery hub"),
                body(" - Ctrl+B m: Select model for all harnesses (auto-resumes CLIs)"),
                body(" - Ctrl+B i: Show / restore / hide right lolipoper panel"),
                body(" - Ctrl+B q: Quit lolipoper completely (confirm, stops server)"),
                body(" - Ctrl+B d: Detach & keep running (stop: lolipoper stop)"),
            ]
        };
        if (inner.height as usize) < lines.len() {
            lines.retain(|l| l.width() > 0);
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn render_launching_modal(
        &self,
        f: &mut Frame,
        area: Rect,
        label: &str,
        status: &str,
        failed: Option<bool>,
        started: Instant,
    ) {
        let inner = self.theme.open_modal(
            f,
            area,
            64,
            8,
            self.s(" 起動中 ", " Launching "),
            area.width < 66,
        );
        let lines = match failed {
            None => {
                let spin = SPINNER[self.tick % SPINNER.len()];
                vec![Line::styled(
                    format!(
                        "{spin} {status} ({label}, {}s)",
                        started.elapsed().as_secs()
                    ),
                    self.theme.accent_brand,
                )]
            }
            Some(can_continue) => {
                let mut v = vec![Line::styled(format!("✗ {status}"), self.theme.status_error)];
                if can_continue {
                    v.push(Line::styled(
                        self.s(
                            "初回のため pi / codex はモデル未取得のままでは使えません。",
                            "First launch: pi / codex need the model list to work properly.",
                        ),
                        self.theme.status_warn,
                    ));
                }
                v
            }
        };
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

enum BgMsg {
    KeyInfo(String, std::result::Result<KeyInfo, GatewayError>),
    SessionRunning(bool),
    Checked {
        check_id: u64,
        secret: SecretString,
        res: std::result::Result<KeyInfo, GatewayError>,
    },
    LaunchProgress(u64, String),
    LaunchReady(u64),
    LaunchErr(u64, String, bool),
}

/// Fetches saved key metadata across at most 3 worker threads to avoid Keychain
/// lock contention and gateway bursts (S-16, P2-1).
fn spawn_key_fetches(dir: &Path, ids: Vec<String>, tx: mpsc::Sender<BgMsg>) {
    if ids.is_empty() {
        return;
    }
    let chunk_size = ids.len().div_ceil(3);
    let base = gateway::base_url();
    for chunk in ids.chunks(chunk_size) {
        let (chunk, tx, dir, base) = (chunk.to_vec(), tx.clone(), dir.to_path_buf(), base.clone());
        std::thread::spawn(move || {
            for id in chunk {
                let res =
                    store::get_secret_gateway(&dir, &id).and_then(|s| gateway::key_info(&base, &s));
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
    let theme = Theme::detect(Some(dir));
    theme.save_cache(dir);
    let state = State::load(dir)?;
    let (tx, rx) = mpsc::channel::<BgMsg>();
    let ids: Vec<String> = state.keys.iter().map(|k| k.id.clone()).collect();
    spawn_key_fetches(dir, ids, tx.clone());
    {
        let (dir_bg, tx_bg) = (dir.to_path_buf(), tx.clone());
        std::thread::spawn(move || {
            let _ = tx_bg.send(BgMsg::SessionRunning(launch::is_session_running(&dir_bg)));
        });
    }

    let ja = is_ja();
    let mut app = App::new(ja, theme, state);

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
                    BgMsg::SessionRunning(running) => {
                        app.session_running = running;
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
                Action::StopSession => {
                    let (dir_bg, tx_bg) = (dir.to_path_buf(), tx.clone());
                    std::thread::spawn(move || {
                        let _ = launch::stop_session(&dir_bg);
                        let _ =
                            tx_bg.send(BgMsg::SessionRunning(launch::is_session_running(&dir_bg)));
                    });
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
    fn single_screen_table_and_responsive_layouts() {
        let mut ja = App::new(true, Theme::light(), State::default());
        let empty_ja = render_at(&mut ja, 80, 24);
        assert!(empty_ja.contains("非公式ランチャー") && empty_ja.contains("╭ はじめに"));
        let mut en = App::new(false, Theme::dark(), State::default());
        let empty_en = render_at(&mut en, 80, 24);
        assert!(empty_en.contains("Unofficial") && empty_en.contains("╭ Getting started"));

        let mut st = state(0, Some("k0"));
        st.keys.push(SavedKey {
            id: "k0".into(),
            label: "個人開発用キー（日本語名）".into(),
        });
        let mut app = App::new(true, Theme::light(), st);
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
        // 140x36 uses centered 96-col container, accent rail `▎`, and last dot `●`.
        let wide = render_at(&mut app, 140, 36);
        let key_row = wide
            .lines()
            .find(|l| l.contains("2027-03-31"))
            .unwrap()
            .trim_end();
        assert!(key_row.contains("▎ ●"), "{key_row}");
        assert!(key_row.contains("残 ¥3,750 (¥1,250 / ¥5,000)"), "{key_row}");
        assert!(!key_row.contains('!'), "no ! next to expiry: {key_row}");

        // 60x18 shows compact notice cleanly.
        let narrow = render_at(&mut app, 60, 18);
        assert!(narrow.contains("非公式ランチャー (運営無関係)"), "{narrow}");
        let mut en60 = App::new(false, Theme::dark(), state(1, None));
        let en_out = render_at(&mut en60, 60, 18);
        assert!(
            en_out.contains("Unofficial launcher (not affiliated)"),
            "{en_out}"
        );
        // < 48x12 centered notice.
        let tiny = render_at(&mut app, 44, 10);
        assert!(tiny.contains("48x12"), "{tiny}");
    }

    #[test]
    fn cursor_add_delete_help_flows() {
        let mut app = App::new(false, Theme::dark(), state(3, Some("k2")));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::StartLaunch {
                id: "k2".into(),
                allow_no_models: false
            }
        );
        app.mode = Mode::Picker;
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(app.table.selected(), Some(0));
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(app.table.selected(), Some(2));

        app.on_key(key(KeyCode::Char('?')));
        let h = render_at(&mut app, 80, 24);
        for k in ["Ctrl+B ?", "Ctrl+B m", "Ctrl+B i", "Ctrl+B q", "Ctrl+B d"] {
            assert!(h.contains(k), "help modal missing {k}: {h}");
        }
        assert!(h.contains("? / Esc"), "{h}");
        // M4-a: Help modal never collides with header row 2 (`h╭`).
        assert!(!h.contains("h╭") && !h.contains("A╭"), "{h}");
        app.on_key(key(KeyCode::Esc));

        // Running session badge, resume/stop footer, and `s` stop confirmation.
        app.session_running = true;
        let run_en = render_at(&mut app, 80, 24);
        assert!(run_en.contains("● running"), "{run_en}");
        assert!(run_en.contains("Enter  resume"), "{run_en}");
        assert!(run_en.contains("s  stop"), "{run_en}");
        app.ja = true;
        let run_ja = render_at(&mut app, 80, 24);
        assert!(run_ja.contains("● 稼働中"), "{run_ja}");
        assert!(run_ja.contains("Enter  再接続"), "{run_ja}");
        assert!(run_ja.contains("s  停止"), "{run_ja}");
        app.on_key(key(KeyCode::Char('s')));
        let confirm_stop = render_at(&mut app, 80, 24);
        assert!(
            confirm_stop.contains("完全に停止しますか"),
            "{confirm_stop}"
        );
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), Action::StopSession);
        app.ja = false;
        app.session_running = false;

        app.on_key(key(KeyCode::Char('d')));
        let d = render_at(&mut app, 80, 24);
        assert!(
            d.contains("Delete \"key2\"") && d.contains("confirm delete"),
            "{d}"
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::Delete("k2".into())
        );

        let mut empty = App::new(false, Theme::light(), state(0, None));
        empty.on_key(key(KeyCode::Enter));
        empty.on_paste("  dummy-secret-1234\n");
        let Action::StartCheck { check_id, secret } = empty.on_key(key(KeyCode::Enter)) else {
            panic!("expected StartCheck");
        };
        assert_eq!(&*secret, "dummy-secret-1234");
        assert!(render_at(&mut empty, 80, 24).contains("*************1234"));
        empty.on_key(key(KeyCode::Esc));
        empty.on_checked(check_id, Err("late".into()));
        assert!(matches!(empty.mode, Mode::Add { error: None, .. }));
        empty.on_key(ctrl('u'));
        assert!(matches!(&empty.mode, Mode::Add { input, .. } if input.is_empty()));
    }

    #[test]
    fn mask_and_yen_and_expiry_without_bang() {
        assert_eq!(mask("ab"), "**");
        assert_eq!(mask("12345678"), "********");
        assert_eq!(mask("123456789"), "*****6789");
        assert_eq!(yen(1250.0), "¥1,250");
        assert_eq!(yen(1250.5), "¥1,250.50");
        assert_eq!(truncate_width("日本語テスト", 7), "日本語⋯");
        let soon = KeyInfo {
            expires_at: Some("2026-12-12T00:00:00Z".into()),
            ..KeyInfo::default()
        };
        let (s, _) = format_expiry(&soon, true, &Theme::light(), true);
        assert!(!s.contains('!'), "expiry must never contain !: {s}");
    }
}
