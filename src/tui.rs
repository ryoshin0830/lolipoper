//! Single-screen launcher TUI + shared rendering/terminal helpers.

use crate::browser;
use crate::gateway::{self, BudgetState, ExpiryState, GatewayError, KeyInfo};
use crate::launch;
use crate::mgmt::{self, AccountInfo, CreateKeyReq, IssuedKey};
use crate::store::{self, MgmtCache, MgmtKeyMeta, MgmtMeta, MgmtProject, SavedKey, State};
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
    Block, BorderType, Cell, Clear, HighlightSpacing, List, ListItem, ListState, Padding,
    Paragraph, Row, Table, TableState, Wrap,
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

fn mask_mgmt(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("mgmt_") {
        let n = rest.chars().count();
        if n > 5 {
            let tail: String = rest.chars().skip(n - 4).collect();
            return format!("mgmt_{}{tail}", "*".repeat((n - 4).min(36)));
        }
    }
    mask(s)
}

const EXPIRY_PRESETS: [u32; 5] = [7, 30, 90, 180, 365];
const EXPIRY_CUSTOM_IDX: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueFormFocus {
    Alias,
    Expiry,
    CustomDays,
}

#[derive(Debug, PartialEq)]
pub enum ProvisionStage {
    Creating {
        recovery: bool,
    },
    CreateTimedOut {
        error: String,
    },
    CreateFailed {
        error: String,
    },
    Confirming {
        remote_key_id: String,
        secret: SecretString,
    },
    ConfirmFailed {
        remote_key_id: String,
        secret: SecretString,
        error: String,
        retryable: bool,
    },
    SavingFailed {
        remote_key_id: String,
        secret: SecretString,
        error: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum IssueWizard {
    LoadingProjects {
        started: Instant,
        error: Option<String>,
        empty: bool,
    },
    SelectProject {
        projects: Vec<MgmtProject>,
        list: ListState,
    },
    Form {
        projects: Vec<MgmtProject>,
        project_idx: usize,
        alias: String,
        expiry_idx: usize,
        custom_days: String,
        focus: IssueFormFocus,
        error: Option<String>,
    },
    Confirm {
        projects: Vec<MgmtProject>,
        project_idx: usize,
        alias: String,
        expires_in_days: u32,
        expiry_idx: usize,
        custom_days: String,
    },
    Provisioning {
        project_id: String,
        project_name: String,
        alias: String,
        expires_in_days: u32,
        operation_id: String,
        attempt_id: String,
        stage: ProvisionStage,
        started: Instant,
    },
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
    AddChoice {
        list: ListState,
    },
    Add {
        input: SecretString,
        error: Option<String>,
        checking: Option<Instant>,
        check_id: u64,
    },
    MgmtInput {
        input: SecretString,
        error: Option<String>,
        checking: Option<Instant>,
        check_id: u64,
        replacing: bool,
    },
    MgmtManage {
        confirm_delete: bool,
    },
    IssueKey(IssueWizard),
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
    OpenConsole {
        tokens_page: bool,
    },
    StartCheck {
        check_id: u64,
        secret: SecretString,
    },
    StartMgmtCheck {
        check_id: u64,
        account_id: String,
        token: SecretString,
    },
    DeleteMgmtToken,
    LoadProjects,
    StartIssueCreate(CreateKeyReq),
    RetryIssueConfirm {
        project_id: String,
        operation_id: String,
        attempt_id: String,
    },
    RetryIssueSave,
    Delete(String),
    StopSession,
    StartLaunch {
        id: String,
        allow_no_models: bool,
    },
    Suspend,
}

pub struct App {
    pub ja: bool,
    pub theme: Theme,
    pub mode: Mode,
    pub state: State,
    /// `None` = loading, `Some(Ok)` = fetched, `Some(Err)` = error.
    pub infos: HashMap<String, Option<std::result::Result<KeyInfo, GatewayError>>>,
    pub mgmt_cache: Option<MgmtCache>,
    pub mgmt_loading: bool,
    pub mgmt_error: Option<GatewayError>,
    /// `(message, is_error, persistent_until_key, created_at)`
    pub toast: Option<(String, bool, bool, Instant)>,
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
            mgmt_cache: None,
            mgmt_loading: false,
            mgmt_error: None,
            toast: None,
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

    pub fn set_toast(&mut self, msg: String, is_error: bool, persistent: bool) {
        self.toast = Some((msg, is_error, persistent, Instant::now()));
    }

    pub fn expire_toast(&mut self) -> bool {
        if let Some((_, _, false, ts)) = &self.toast
            && ts.elapsed() >= Duration::from_secs(3)
        {
            self.toast = None;
            return true;
        }
        false
    }

    pub fn mgmt_org_name(&self) -> String {
        self.mgmt_cache
            .as_ref()
            .map(|c| c.display_name.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| self.state.mgmt.as_ref().map(|m| m.display_name.as_str()))
            .filter(|s| !s.is_empty())
            .or_else(|| self.state.mgmt.as_ref().map(|m| m.account_id.as_str()))
            .unwrap_or("")
            .to_string()
    }

    pub fn mgmt_auth_error(&self) -> Option<u16> {
        if let Some(GatewayError::Auth(c)) = self.mgmt_error {
            return Some(c);
        }
        self.mgmt_cache.as_ref().and_then(|c| c.auth_error)
    }

    fn matched_mgmt_key(&self, k: &SavedKey) -> Option<&MgmtKeyMeta> {
        self.state.mgmt.as_ref()?;
        self.mgmt_cache.as_ref()?.match_key(k)
    }

    pub fn is_animating(&self) -> bool {
        matches!(
            self.mode,
            Mode::Add {
                checking: Some(_),
                ..
            } | Mode::MgmtInput {
                checking: Some(_),
                ..
            } | Mode::IssueKey(
                IssueWizard::LoadingProjects {
                    error: None,
                    empty: false,
                    ..
                } | IssueWizard::Provisioning {
                    stage: ProvisionStage::Creating { .. } | ProvisionStage::Confirming { .. },
                    ..
                }
            ) | Mode::Launching { failed: None, .. }
        ) || self.infos.values().any(Option::is_none)
            || (self.mgmt_loading && self.mgmt_cache.is_none())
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

    fn open_add_entry(&mut self) {
        if self.state.mgmt.is_some() {
            let mut list = ListState::default();
            list.select(Some(0));
            self.mode = Mode::AddChoice { list };
        } else {
            self.open_add();
        }
    }

    fn open_mgmt_input(&mut self, replacing: bool) {
        self.mode = Mode::MgmtInput {
            input: SecretString::default(),
            error: None,
            checking: None,
            check_id: 0,
            replacing,
        };
    }

    fn open_issue_wizard(&mut self) -> Action {
        self.mode = Mode::IssueKey(IssueWizard::LoadingProjects {
            started: Instant::now(),
            error: None,
            empty: false,
        });
        Action::LoadProjects
    }

    fn default_issue_form(projects: Vec<MgmtProject>, project_idx: usize) -> IssueWizard {
        IssueWizard::Form {
            projects,
            project_idx,
            alias: format!("lolipoper-{}", mgmt::jst_today_compact(store::now_unix())),
            expiry_idx: 1, // 30 days
            custom_days: String::new(),
            focus: IssueFormFocus::Alias,
            error: None,
        }
    }

    pub fn on_paste(&mut self, s: &str) {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        match &mut self.mode {
            Mode::Add {
                input,
                error,
                checking: None,
                ..
            }
            | Mode::MgmtInput {
                input,
                error,
                checking: None,
                ..
            } => {
                input.push_str(&clean);
                *error = None;
            }
            Mode::IssueKey(IssueWizard::Form {
                alias,
                custom_days,
                focus,
                error,
                ..
            }) => match focus {
                IssueFormFocus::Alias => {
                    alias.push_str(&clean);
                    *error = None;
                }
                IssueFormFocus::CustomDays => {
                    for c in clean.chars().filter(|c| c.is_ascii_digit()) {
                        if custom_days.len() < 4 {
                            custom_days.push(c);
                        }
                    }
                    *error = None;
                }
                IssueFormFocus::Expiry => {}
            },
            _ => {}
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        self.toast = None;
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            match k.code {
                KeyCode::Char('c') => return Action::Quit,
                KeyCode::Char('z') => return Action::Suspend,
                _ => {}
            }
        }
        let plain = !k
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match &mut self.mode {
            Mode::Help => {
                if matches!(k.code, KeyCode::Char('?' | 'q') | KeyCode::Esc) {
                    self.mode = Mode::Picker;
                } else if k.code == KeyCode::Char('o') && plain {
                    return Action::OpenConsole { tokens_page: false };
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
                            self.open_add_entry();
                        } else if let Some(k) = self.selected().cloned() {
                            if let Some(reason) = self.launch_risk_reason(&k) {
                                self.mode = Mode::Confirm {
                                    msg: reason,
                                    is_danger: false,
                                    target: ConfirmTarget::LaunchRisk(k.id),
                                };
                            } else {
                                return self.begin_launch(&k.id, &k.label, false);
                            }
                        }
                    }
                    KeyCode::Char('a') => self.open_add_entry(),
                    KeyCode::Char('n') if self.state.mgmt.is_some() => {
                        return self.open_issue_wizard();
                    }
                    KeyCode::Char('o') => return Action::OpenConsole { tokens_page: false },
                    KeyCode::Char('t') => {
                        if self.state.mgmt.is_some() {
                            self.mode = Mode::MgmtManage {
                                confirm_delete: false,
                            };
                        } else {
                            self.open_mgmt_input(false);
                        }
                    }
                    KeyCode::Char('d') => {
                        if let Some(k) = self.selected().cloned() {
                            self.mode = Mode::Confirm {
                                msg: k.label,
                                is_danger: true,
                                target: ConfirmTarget::Delete(k.id),
                            };
                        }
                    }
                    KeyCode::Char('r')
                        if !self.state.keys.is_empty() || self.state.mgmt.is_some() =>
                    {
                        for k in &self.state.keys {
                            self.infos.insert(k.id.clone(), None);
                        }
                        if self.state.mgmt.is_some() {
                            self.mgmt_loading = true;
                            self.mgmt_error = None;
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
            Mode::AddChoice { list } => {
                if handle_list_nav(list, 2, k.code) {
                    return Action::None;
                }
                match k.code {
                    KeyCode::Enter => {
                        if list.selected().unwrap_or(0) == 0 {
                            return self.open_issue_wizard();
                        }
                        self.open_add();
                    }
                    KeyCode::Char('o') => return Action::OpenConsole { tokens_page: false },
                    KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Picker,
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
                if k.modifiers.contains(KeyModifiers::CONTROL) {
                    match k.code {
                        KeyCode::Char('u') => {
                            input.clear();
                            *error = None;
                            return Action::None;
                        }
                        KeyCode::Char('o') => {
                            return Action::OpenConsole { tokens_page: false };
                        }
                        _ => {}
                    }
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
            Mode::MgmtInput {
                input,
                error,
                checking,
                check_id,
                replacing,
            } => {
                let replacing = *replacing;
                if checking.is_some() {
                    if k.code == KeyCode::Esc {
                        *checking = None;
                        *check_id = 0;
                    }
                    return Action::None;
                }
                if k.modifiers.contains(KeyModifiers::CONTROL) {
                    match k.code {
                        KeyCode::Char('u') => {
                            input.clear();
                            *error = None;
                            return Action::None;
                        }
                        KeyCode::Char('o') => {
                            return Action::OpenConsole {
                                tokens_page: replacing && self.state.mgmt.is_some(),
                            };
                        }
                        _ => {}
                    }
                }
                match k.code {
                    KeyCode::Esc => {
                        self.mode = if replacing && self.state.mgmt.is_some() {
                            Mode::MgmtManage {
                                confirm_delete: false,
                            }
                        } else {
                            Mode::Picker
                        };
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        *error = None;
                    }
                    KeyCode::Enter => {
                        let trimmed = input.trim().to_string();
                        if trimmed.is_empty() {
                            return Action::None;
                        }
                        match mgmt::parse_mgmt_account_id(&trimmed) {
                            Ok(account_id) => {
                                let id = self.next_id;
                                self.next_id += 1;
                                *error = None;
                                *checking = Some(Instant::now());
                                *check_id = id;
                                return Action::StartMgmtCheck {
                                    check_id: id,
                                    account_id,
                                    token: SecretString::new(trimmed),
                                };
                            }
                            Err(e) => {
                                *error = Some(e.localized(self.ja).to_string());
                            }
                        }
                    }
                    KeyCode::Char(c) if !c.is_control() => {
                        input.push(c);
                        *error = None;
                    }
                    _ => {}
                }
            }
            Mode::MgmtManage { confirm_delete } => {
                if *confirm_delete {
                    *confirm_delete = false;
                    if plain && matches!(k.code, KeyCode::Char('y' | 'Y')) {
                        return Action::DeleteMgmtToken;
                    }
                    return Action::None;
                }
                match k.code {
                    KeyCode::Char('r') => self.open_mgmt_input(true),
                    KeyCode::Char('d') => *confirm_delete = true,
                    KeyCode::Char('o') => return Action::OpenConsole { tokens_page: true },
                    KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Picker,
                    _ => {}
                }
            }
            Mode::IssueKey(_) => {
                return self.on_key_issue_wizard(k, plain);
            }
            Mode::Confirm { target, .. } => {
                let target = target.clone();
                self.mode = Mode::Picker;
                if plain && matches!(k.code, KeyCode::Char('y' | 'Y')) {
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

    fn on_key_issue_wizard(&mut self, k: KeyEvent, plain: bool) -> Action {
        let Mode::IssueKey(wiz) = &mut self.mode else {
            return Action::None;
        };
        match wiz {
            IssueWizard::LoadingProjects { error, empty, .. } => match k.code {
                KeyCode::Esc => self.mode = Mode::Picker,
                KeyCode::Char('o') if *empty || error.is_some() => {
                    return Action::OpenConsole { tokens_page: false };
                }
                KeyCode::Char('r') if error.is_some() => {
                    return self.open_issue_wizard();
                }
                _ => {}
            },
            IssueWizard::SelectProject { projects, list } => {
                let n = projects.len();
                if handle_list_nav(list, n, k.code) {
                    return Action::None;
                }
                match k.code {
                    KeyCode::Esc => self.mode = Mode::Picker,
                    KeyCode::Enter => {
                        let idx = list.selected().unwrap_or(0).min(n.saturating_sub(1));
                        let taken = std::mem::take(projects);
                        self.mode = Mode::IssueKey(Self::default_issue_form(taken, idx));
                    }
                    _ => {}
                }
            }
            IssueWizard::Form {
                projects,
                project_idx,
                alias,
                expiry_idx,
                custom_days,
                focus,
                error,
            } => {
                let is_custom = *expiry_idx == EXPIRY_CUSTOM_IDX;
                if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('u') {
                    match focus {
                        IssueFormFocus::Alias => alias.clear(),
                        IssueFormFocus::CustomDays => custom_days.clear(),
                        IssueFormFocus::Expiry => {}
                    }
                    *error = None;
                    return Action::None;
                }
                match k.code {
                    KeyCode::Esc => {
                        if projects.len() >= 2 {
                            let idx = *project_idx;
                            let taken = std::mem::take(projects);
                            let mut list = ListState::default();
                            list.select(Some(idx));
                            self.mode = Mode::IssueKey(IssueWizard::SelectProject {
                                projects: taken,
                                list,
                            });
                        } else {
                            self.mode = Mode::Picker;
                        }
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        *focus = match (*focus, is_custom) {
                            (IssueFormFocus::Alias, _) => IssueFormFocus::Expiry,
                            (IssueFormFocus::Expiry, true) => IssueFormFocus::CustomDays,
                            (IssueFormFocus::Expiry, false) | (IssueFormFocus::CustomDays, _) => {
                                IssueFormFocus::Alias
                            }
                        };
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        *focus = match (*focus, is_custom) {
                            (IssueFormFocus::Alias, true) => IssueFormFocus::CustomDays,
                            (IssueFormFocus::Alias, false) | (IssueFormFocus::CustomDays, _) => {
                                IssueFormFocus::Expiry
                            }
                            (IssueFormFocus::Expiry, _) => IssueFormFocus::Alias,
                        };
                    }
                    KeyCode::Left => {
                        *expiry_idx = expiry_idx.saturating_sub(1);
                        if *expiry_idx != EXPIRY_CUSTOM_IDX && *focus == IssueFormFocus::CustomDays
                        {
                            *focus = IssueFormFocus::Expiry;
                        }
                        *error = None;
                    }
                    KeyCode::Right => {
                        *expiry_idx = (*expiry_idx + 1).min(EXPIRY_CUSTOM_IDX);
                        *error = None;
                    }
                    KeyCode::Char('h') if *focus == IssueFormFocus::Expiry => {
                        *expiry_idx = expiry_idx.saturating_sub(1);
                        *error = None;
                    }
                    KeyCode::Char('l') if *focus == IssueFormFocus::Expiry => {
                        *expiry_idx = (*expiry_idx + 1).min(EXPIRY_CUSTOM_IDX);
                        *error = None;
                    }
                    KeyCode::Backspace => match focus {
                        IssueFormFocus::Alias => {
                            alias.pop();
                            *error = None;
                        }
                        IssueFormFocus::CustomDays => {
                            custom_days.pop();
                            *error = None;
                        }
                        IssueFormFocus::Expiry => {}
                    },
                    KeyCode::Enter => {
                        let clean_alias = alias.trim().to_string();
                        if clean_alias.is_empty() || clean_alias.chars().count() > 128 {
                            *error = Some(
                                if self.ja {
                                    "キー名を入力してください (1〜128文字)。"
                                } else {
                                    "Enter a key name (1-128 characters)."
                                }
                                .into(),
                            );
                            return Action::None;
                        }
                        let days = if *expiry_idx == EXPIRY_CUSTOM_IDX {
                            match custom_days.trim().parse::<u32>() {
                                Ok(d) if (1..=3650).contains(&d) => d,
                                _ => {
                                    *error = Some(
                                        if self.ja {
                                            "日数は 1〜3650 の整数で入力してください。"
                                        } else {
                                            "Enter a number between 1 and 3650 days."
                                        }
                                        .into(),
                                    );
                                    *focus = IssueFormFocus::CustomDays;
                                    return Action::None;
                                }
                            }
                        } else {
                            EXPIRY_PRESETS[*expiry_idx]
                        };
                        let idx = *project_idx;
                        let exp_idx = *expiry_idx;
                        let custom = custom_days.clone();
                        let taken = std::mem::take(projects);
                        self.mode = Mode::IssueKey(IssueWizard::Confirm {
                            projects: taken,
                            project_idx: idx,
                            alias: clean_alias,
                            expires_in_days: days,
                            expiry_idx: exp_idx,
                            custom_days: custom,
                        });
                    }
                    KeyCode::Char(c) if !c.is_control() => match focus {
                        IssueFormFocus::Alias => {
                            if alias.chars().count() < 128 {
                                alias.push(c);
                                *error = None;
                            }
                        }
                        IssueFormFocus::CustomDays => {
                            if c.is_ascii_digit() && custom_days.len() < 4 {
                                custom_days.push(c);
                                *error = None;
                            }
                        }
                        IssueFormFocus::Expiry => {}
                    },
                    _ => {}
                }
            }
            IssueWizard::Confirm {
                projects,
                project_idx,
                alias,
                expiry_idx,
                custom_days,
                ..
            } => match k.code {
                KeyCode::Esc => {
                    let idx = *project_idx;
                    let a = alias.clone();
                    let exp_idx = *expiry_idx;
                    let custom = custom_days.clone();
                    let taken = std::mem::take(projects);
                    self.mode = Mode::IssueKey(IssueWizard::Form {
                        projects: taken,
                        project_idx: idx,
                        alias: a,
                        expiry_idx: exp_idx,
                        custom_days: custom,
                        focus: IssueFormFocus::Alias,
                        error: None,
                    });
                }
                KeyCode::Enter => {
                    return self.start_issue_provisioning();
                }
                KeyCode::Char('y' | 'Y') if plain => {
                    return self.start_issue_provisioning();
                }
                _ => {}
            },
            IssueWizard::Provisioning {
                project_id,
                alias,
                expires_in_days,
                operation_id,
                attempt_id,
                stage,
                started,
                ..
            } => match stage {
                ProvisionStage::Creating { .. } | ProvisionStage::Confirming { .. } => {}
                ProvisionStage::CreateTimedOut { .. } => match k.code {
                    KeyCode::Char('r') => {
                        let act = Action::StartIssueCreate(CreateKeyReq {
                            project_id: project_id.clone(),
                            key_alias: alias.clone(),
                            expires_in_days: *expires_in_days,
                            operation_id: operation_id.clone(),
                            attempt_id: attempt_id.clone(),
                            recovery: true,
                        });
                        *stage = ProvisionStage::Creating { recovery: true };
                        *started = Instant::now();
                        return act;
                    }
                    KeyCode::Esc => self.mode = Mode::Picker,
                    _ => {}
                },
                ProvisionStage::CreateFailed { .. } => {
                    if matches!(k.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                        self.mode = Mode::Picker;
                    }
                }
                ProvisionStage::ConfirmFailed {
                    remote_key_id,
                    secret,
                    retryable,
                    ..
                } => match k.code {
                    KeyCode::Char('r') if *retryable => {
                        let rkid = std::mem::take(remote_key_id);
                        let sec = std::mem::take(secret);
                        let act = Action::RetryIssueConfirm {
                            project_id: project_id.clone(),
                            operation_id: operation_id.clone(),
                            attempt_id: attempt_id.clone(),
                        };
                        *stage = ProvisionStage::Confirming {
                            remote_key_id: rkid,
                            secret: sec,
                        };
                        *started = Instant::now();
                        return act;
                    }
                    KeyCode::Esc => self.mode = Mode::Picker,
                    _ => {}
                },
                ProvisionStage::SavingFailed { .. } => match k.code {
                    KeyCode::Char('r') => return Action::RetryIssueSave,
                    KeyCode::Esc => self.mode = Mode::Picker,
                    _ => {}
                },
            },
        }
        Action::None
    }

    fn start_issue_provisioning(&mut self) -> Action {
        let Mode::IssueKey(IssueWizard::Confirm {
            projects,
            project_idx,
            alias,
            expires_in_days,
            ..
        }) = &self.mode
        else {
            return Action::None;
        };
        let Some(proj) = projects.get(*project_idx) else {
            self.mode = Mode::Picker;
            return Action::None;
        };
        let (Ok(op_id), Ok(att_id)) = (mgmt::new_uuid_v4(), mgmt::new_uuid_v4()) else {
            self.set_toast(
                self.s("UUID の生成に失敗しました。", "Failed to generate UUID.")
                    .into(),
                true,
                true,
            );
            self.mode = Mode::Picker;
            return Action::None;
        };
        let project_id = proj.project_id.clone();
        let project_name = proj.display_name.clone();
        let alias = alias.clone();
        let days = *expires_in_days;
        let act = Action::StartIssueCreate(CreateKeyReq {
            project_id: project_id.clone(),
            key_alias: alias.clone(),
            expires_in_days: days,
            operation_id: op_id.clone(),
            attempt_id: att_id.clone(),
            recovery: false,
        });
        self.mode = Mode::IssueKey(IssueWizard::Provisioning {
            project_id,
            project_name,
            alias,
            expires_in_days: days,
            operation_id: op_id,
            attempt_id: att_id,
            stage: ProvisionStage::Creating { recovery: false },
            started: Instant::now(),
        });
        act
    }

    pub fn on_projects_loaded(&mut self, res: std::result::Result<Vec<MgmtProject>, GatewayError>) {
        if !matches!(
            self.mode,
            Mode::IssueKey(IssueWizard::LoadingProjects { .. })
        ) {
            return;
        }
        match res {
            Ok(projects) if projects.is_empty() => {
                self.mode = Mode::IssueKey(IssueWizard::LoadingProjects {
                    started: Instant::now(),
                    error: None,
                    empty: true,
                });
            }
            Ok(projects) if projects.len() == 1 => {
                self.mode = Mode::IssueKey(Self::default_issue_form(projects, 0));
            }
            Ok(projects) => {
                let mut list = ListState::default();
                list.select(Some(0));
                self.mode = Mode::IssueKey(IssueWizard::SelectProject { projects, list });
            }
            Err(e) => {
                if e.is_auth() {
                    self.mgmt_error = Some(e.clone());
                }
                self.mode = Mode::IssueKey(IssueWizard::LoadingProjects {
                    started: Instant::now(),
                    error: Some(mgmt::mgmt_error_message(&e, self.ja)),
                    empty: false,
                });
            }
        }
    }

    pub fn on_mgmt_checked(&mut self, cid: u64, res: std::result::Result<AccountInfo, String>) {
        let Mode::MgmtInput {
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
            Ok(acct) => {
                self.state.mgmt = Some(MgmtMeta {
                    account_id: acct.account_id,
                    display_name: acct.display_name.clone(),
                });
                self.mgmt_error = None;
                self.mgmt_loading = true;
                self.mode = Mode::Picker;
                let msg = if self.ja {
                    format!(
                        "✓ 組織「{}」の管理トークンを保存しました",
                        acct.display_name
                    )
                } else {
                    format!("✓ Saved management token for \"{}\"", acct.display_name)
                };
                self.set_toast(msg, false, false);
            }
            Err(e) => {
                *error = Some(e);
                *checking = None;
                *check_id = 0;
            }
        }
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

    fn launch_risk_reason(&self, k: &SavedKey) -> Option<String> {
        let mk = self.matched_mgmt_key(k);
        if mk.is_some_and(|m| m.blocked) {
            return Some(
                self.s(
                    "このキーはコンソールで停止中です。そのまま起動しますか？",
                    "This key is blocked in the console. Launch anyway?",
                )
                .into(),
            );
        }
        match self.infos.get(&k.id).and_then(|v| v.as_ref()) {
            Some(Err(e)) if e.is_auth() => Some(
                self.s(
                    "このキーは無効または失効しています。そのまま起動しますか？",
                    "This key is invalid or revoked. Launch anyway?",
                )
                .into(),
            ),
            Some(Ok(i)) if i.expiry_state() == ExpiryState::Expired => Some(
                self.s(
                    "このキーは有効期限が切れています。そのまま起動しますか？",
                    "This key has expired. Launch anyway?",
                )
                .into(),
            ),
            Some(Ok(i)) if i.budget_state() == BudgetState::Exhausted => {
                let reset = mk
                    .and_then(|m| m.next_budget_reset_at.as_deref())
                    .and_then(mgmt::format_reset_ymd);
                Some(match (self.ja, reset) {
                    (true, Some(d)) => format!(
                        "このキーは上限額に達しています (次回リセット {d})。そのまま起動しますか？"
                    ),
                    (false, Some(d)) => {
                        format!("This key has reached its limit (resets {d}). Launch anyway?")
                    }
                    (true, None) => "このキーは上限額に達しています。そのまま起動しますか？".into(),
                    (false, None) => {
                        "This key has reached its spending limit. Launch anyway?".into()
                    }
                })
            }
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

    fn format_key_cols(
        &self,
        k: &SavedKey,
        compact: bool,
        wide_cols: bool,
    ) -> (String, Style, String, Style) {
        let spin = SPINNER[self.tick % SPINNER.len()];
        let show_spin = self.started_at.elapsed() >= Duration::from_millis(150);
        let mk = self.matched_mgmt_key(k);
        let reset_short = mk
            .and_then(|m| m.next_budget_reset_at.as_deref())
            .and_then(mgmt::format_reset_short);
        let reset_ymd = mk
            .and_then(|m| m.next_budget_reset_at.as_deref())
            .and_then(mgmt::format_reset_ymd);
        let info_res = self.infos.get(&k.id).and_then(|v| v.as_ref());
        // Priority: blocked > expired > exhausted > normal (designer-v4 §3-2).
        if mk.is_some_and(|m| m.blocked) {
            let (exp_text, exp_style) = match info_res {
                Some(Ok(i)) => format_expiry(i, self.ja, &self.theme, false),
                _ => (
                    mk.and_then(|m| m.expires_at.as_deref())
                        .and_then(|e| e.get(..10))
                        .unwrap_or("-")
                        .into(),
                    self.theme.text_muted,
                ),
            };
            return (
                self.s("停止中", "blocked").into(),
                self.theme.status_error,
                exp_text,
                exp_style,
            );
        }
        match info_res {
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
                    BudgetState::Exhausted => {
                        let txt = match (wide_cols, self.ja, reset_ymd, reset_short.as_deref()) {
                            (true, true, Some(d), _) => format!("上限到達 (次回リセット {d})"),
                            (true, false, Some(d), _) => format!("limit reached (resets {d})"),
                            (false, true, _, Some(r)) => format!("上限到達 ({r}↻)"),
                            (false, false, _, Some(r)) => format!("limit reached ({r}↻)"),
                            _ => self.s("上限到達", "limit reached").into(),
                        };
                        (txt, self.theme.status_error)
                    }
                    BudgetState::Low | BudgetState::Ok => {
                        let low = i.budget_state() == BudgetState::Low;
                        let (lim, rem) = (i.limit.unwrap_or(0.0), i.remaining().unwrap_or(0.0));
                        let s = match (compact, wide_cols, self.ja, reset_short.as_deref()) {
                            (true, _, true, _) => format!("残 {}", yen(rem)),
                            (true, _, false, _) => format!("{} left", yen(rem)),
                            (false, true, true, Some(r)) => {
                                format!("残 {} ({} / {} · {r}↻)", yen(rem), yen(usage), yen(lim))
                            }
                            (false, true, false, Some(r)) => {
                                format!("{} left ({} / {} · {r}↻)", yen(rem), yen(usage), yen(lim))
                            }
                            (false, false, true, Some(r)) => format!("残 {} ({r}↻)", yen(rem)),
                            (false, false, false, Some(r)) => format!("{} left ({r}↻)", yen(rem)),
                            (false, _, true, None) => {
                                format!("残 {} ({} / {})", yen(rem), yen(usage), yen(lim))
                            }
                            (false, _, false, None) => {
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

    fn org_summary_line(&self, width: usize) -> Option<Line<'static>> {
        self.state.mgmt.as_ref()?;
        let org = self.mgmt_org_name();
        let prefix = if self.ja { "組織: " } else { "Org: " };
        if let Some(code) = self.mgmt_auth_error() {
            let msg = match (code, self.ja) {
                (403, true) => "✗ オーナー権限なし (403 · t で確認/削除)",
                (403, false) => "✗ No owner permission (403 · t to check/remove)",
                (_, true) => "✗ 管理トークン期限切れ (401 · t で更新/削除)",
                (_, false) => "✗ Management token expired (401 · t to update/remove)",
            };
            let org_budget = width
                .saturating_sub(prefix.width() + msg.width() + 3)
                .max(8);
            return Some(Line::from(vec![
                Span::styled(prefix, self.theme.text_muted),
                Span::styled(truncate_width(&org, org_budget), self.theme.text_primary),
                Span::raw("   "),
                Span::styled(msg, self.theme.status_error),
            ]));
        }
        if let Some(cache) = &self.mgmt_cache {
            let num_st = if cache.rate_limited {
                self.theme.text_muted
            } else {
                self.theme.text_primary
            };
            let today = yen(cache.org_cost.today_jpy);
            let month = yen(cache.org_cost.month_jpy);
            let selected_pj = if width >= 86 {
                self.selected()
                    .and_then(|k| self.matched_mgmt_key(k))
                    .map(|mk| {
                        cache
                            .project_costs
                            .get(&mk.project_id)
                            .map(|c| c.month_jpy)
                            .unwrap_or(0.0)
                    })
            } else {
                None
            };
            let summary = match (width < 68, self.ja, selected_pj) {
                (true, true, _) => format!("今日{today} / 今月{month}"),
                (true, false, _) => format!("Today {today} / Mo {month}"),
                (false, true, Some(pj)) => format!(
                    "今日 {today} · 今月 {month} (組織計) · 選択PJ 今月 {}",
                    yen(pj)
                ),
                (false, false, Some(pj)) => format!(
                    "Today {today} · Month {month} (org total) · Selected PJ {}",
                    yen(pj)
                ),
                (false, true, None) => format!("今日 {today} · 今月 {month} (組織計)"),
                (false, false, None) => format!("Today {today} · Month {month} (org total)"),
            };
            let gap = if width < 68 { " " } else { "   " };
            let org_budget = width
                .saturating_sub(prefix.width() + summary.width() + gap.len())
                .max(8);
            return Some(Line::from(vec![
                Span::styled(prefix, self.theme.text_muted),
                Span::styled(truncate_width(&org, org_budget), self.theme.text_primary),
                Span::raw(gap),
                Span::styled(summary, num_st),
            ]));
        }
        if self.mgmt_loading {
            let spin = SPINNER[self.tick % SPINNER.len()];
            return Some(Line::from(vec![
                Span::styled(prefix, self.theme.text_muted),
                Span::styled(truncate_width(&org, width / 2), self.theme.text_primary),
                Span::raw("   "),
                Span::styled(
                    format!("{spin} {}", self.s("取得中…", "loading…")),
                    self.theme.text_muted,
                ),
            ]));
        }
        if self.mgmt_error.is_some() {
            let msg = self.s(
                "管理情報を取得できませんでした (r で再試行)",
                "Could not fetch org info (r to retry)",
            );
            let org_budget = width
                .saturating_sub(prefix.width() + msg.width() + 3)
                .max(8);
            return Some(Line::from(vec![
                Span::styled(prefix, self.theme.text_muted),
                Span::styled(truncate_width(&org, org_budget), self.theme.text_primary),
                Span::raw("   "),
                Span::styled(msg, self.theme.status_warn),
            ]));
        }
        Some(Line::from(vec![
            Span::styled(prefix, self.theme.text_muted),
            Span::styled(
                truncate_width(&org, width.saturating_sub(prefix.width())),
                self.theme.text_primary,
            ),
        ]))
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
        let has_mgmt = self.state.mgmt.is_some();
        let has_confirm = matches!(self.mode, Mode::Confirm { .. });
        let head_h = (if wide { 3 } else { 2 }) + u16::from(has_mgmt);
        let toast_h = if has_confirm {
            0
        } else {
            match &self.toast {
                None => 0,
                Some((msg, _, _, _)) if msg.width() > area.width as usize => {
                    (msg.width().div_ceil((area.width as usize).max(1)) as u16 + 1).min(3)
                }
                Some(_) => 1,
            }
        };
        let alert_h = if has_confirm { 3 } else { toast_h };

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
        if let Some(org_line) = self.org_summary_line(area.width as usize) {
            h_lines.push(org_line);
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
        } else if let Some((msg, is_err, _, _)) = &self.toast {
            let st = if *is_err {
                self.theme.status_warn
            } else {
                self.theme.status_ok
            };
            f.render_widget(
                Paragraph::new(Line::styled(msg.as_str(), st)).wrap(Wrap { trim: false }),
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
        match &mut self.mode {
            Mode::AddChoice { .. } => {
                prep_modal(f);
                self.render_add_choice_modal(f, modal_area);
            }
            Mode::Add { .. } => {
                prep_modal(f);
                self.render_add_modal(f, modal_area);
            }
            Mode::MgmtInput { .. } => {
                prep_modal(f);
                self.render_mgmt_input_modal(f, modal_area);
            }
            Mode::MgmtManage { .. } => {
                prep_modal(f);
                self.render_mgmt_manage_modal(f, modal_area);
            }
            Mode::IssueKey(_) => {
                prep_modal(f);
                self.render_issue_wizard_modal(f, modal_area);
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
                let (label, status, failed, started) =
                    (label.clone(), status.clone(), *failed, *started);
                prep_modal(f);
                self.render_launching_modal(f, modal_area, &label, &status, failed, started);
            }
            _ => {}
        }
    }

    fn render_empty_card(&self, f: &mut Frame, body: Rect) {
        let card = theme::centered_rect(body, 64, 13);
        let cw = card.width.saturating_sub(6) as usize;
        let lines = if self.state.mgmt.is_some() {
            let org = self.mgmt_org_name();
            let connected = if self.ja {
                format!("組織「{org}」に接続済みです。")
            } else {
                format!("Connected to \"{org}\".")
            };
            let cta = self.theme.keycap_footer(
                &[
                    (
                        "Enter / a",
                        self.s("API キーを発行・追加", "Issue or add key"),
                    ),
                    ("o", self.s("コンソールを開く", "Open console")),
                ],
                cw,
            );
            vec![
                Line::styled(
                    connected,
                    self.theme.text_primary.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    self.s(
                        "保存済みの API キーがありません。",
                        "No saved API keys yet.",
                    ),
                    self.theme.text_primary,
                ),
                Line::from(""),
                Line::styled(
                    self.s(
                        "この画面から API キーをそのまま発行して開始できます。",
                        "Issue a new API key directly from here to get started.",
                    ),
                    self.theme.text_primary,
                ),
                Line::from(""),
                cta,
                Line::from(""),
                Line::styled(
                    self.s(
                        "t で管理トークンを確認・変更・削除できます",
                        "Press t to view, replace, or remove the management token",
                    ),
                    self.theme.text_muted,
                ),
            ]
        } else {
            let cta = self.theme.keycap_footer(
                &[
                    ("o", self.s("コンソールを開く", "Open console")),
                    ("Enter / a", self.s("API キーを追加", "Add API key")),
                ],
                cw,
            );
            vec![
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
                        "1. コンソールで API キーを作成",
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
                Line::from(""),
                Line::styled(
                    self.s(
                        "任意: t で管理トークンを設定すると直接キー発行もできます",
                        "Optional: press t to add a management token to issue keys",
                    ),
                    self.theme.text_muted,
                ),
            ]
        };
        let compact = card.width < 52 || card.height < 12;
        let block =
            self.theme
                .modal_block(self.s(" はじめに ", " Getting started "), false, compact);
        let mut shown = lines;
        if (block.inner(card).height as usize) < shown.len() {
            shown.retain(|l| l.width() > 0);
        }
        f.render_widget(
            Paragraph::new(shown)
                .wrap(Wrap { trim: false })
                .block(block),
            card,
        );
    }

    fn render_key_table(&mut self, f: &mut Frame, body: Rect, show_exp: bool) {
        let wide_cols = body.width >= 86;
        let usage_w: u16 = if show_exp {
            if wide_cols { 36 } else { 29 }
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
                let (u_text, u_style, exp_text, exp_style) =
                    self.format_key_cols(k, !show_exp, wide_cols);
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
        let w = foot.width as usize;
        let has_mgmt = self.state.mgmt.is_some();
        if let Mode::IssueKey(IssueWizard::Provisioning {
            stage: ProvisionStage::Creating { .. } | ProvisionStage::Confirming { .. },
            ..
        }) = &self.mode
        {
            f.render_widget(
                Paragraph::new(Line::styled(
                    self.s(
                        " (完了までそのままお待ちください)",
                        " (Please wait until completion)",
                    ),
                    self.theme.text_muted,
                )),
                foot,
            );
            return;
        }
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
            Mode::Help => vec![
                ("o", self.s("コンソール", "console")),
                ("? / Esc", self.s("閉じる", "close")),
            ],
            Mode::AddChoice { .. } => vec![
                ("Enter", self.s("選択", "select")),
                ("↑↓", self.s("移動", "move")),
                ("o", self.s("コンソール", "console")),
                ("Esc", self.s("キャンセル", "cancel")),
            ],
            Mode::Add {
                checking: Some(_), ..
            }
            | Mode::MgmtInput {
                checking: Some(_), ..
            }
            | Mode::Launching { failed: None, .. } => {
                vec![("Esc", self.s("キャンセル", "cancel"))]
            }
            Mode::Add { .. } => vec![
                ("Enter", self.s("確認して保存", "verify & save")),
                ("Ctrl+O", self.s("コンソール", "console")),
                ("Ctrl+U", self.s("全消去", "clear")),
                ("Esc", self.s("キャンセル", "cancel")),
            ],
            Mode::MgmtInput { .. } => vec![
                ("Enter", self.s("確認して保存", "verify & save")),
                ("Ctrl+O", self.s("コンソールを開く", "open console")),
                ("Ctrl+U", self.s("全消去", "clear")),
                ("Esc", self.s("戻る", "back")),
            ],
            Mode::MgmtManage {
                confirm_delete: true,
            } => vec![
                ("y", self.s("削除を実行", "confirm remove")),
                (
                    self.s("その他キー", "any key"),
                    self.s("キャンセル", "cancel"),
                ),
            ],
            Mode::MgmtManage {
                confirm_delete: false,
            } => vec![
                ("r", self.s("差し替え", "replace")),
                ("d", self.s("削除", "remove")),
                ("o", self.s("コンソールで管理", "manage in console")),
                ("Esc", self.s("閉じる", "close")),
            ],
            Mode::IssueKey(wiz) => match wiz {
                IssueWizard::LoadingProjects { error, empty, .. } => {
                    let mut v = Vec::new();
                    if error.is_some() {
                        v.push(("r", self.s("再試行", "retry")));
                    }
                    if *empty || error.is_some() {
                        v.push(("o", self.s("コンソール", "console")));
                    }
                    v.push(("Esc", self.s("戻る", "back")));
                    v
                }
                IssueWizard::SelectProject { .. } => vec![
                    ("Enter", self.s("次へ", "next")),
                    ("↑↓", self.s("選択", "select")),
                    ("Esc", self.s("戻る", "back")),
                ],
                IssueWizard::Form { .. } => vec![
                    ("Tab", self.s("項目移動", "next field")),
                    ("←→", self.s("期限選択", "expiry")),
                    ("Enter", self.s("確認へ", "review")),
                    ("Ctrl+U", self.s("消去", "clear")),
                    ("Esc", self.s("戻る", "back")),
                ],
                IssueWizard::Confirm { .. } => vec![
                    ("Enter / y", self.s("発行して保存", "issue & save")),
                    ("Esc", self.s("入力へ戻る", "back to edit")),
                ],
                IssueWizard::Provisioning { stage, .. } => match stage {
                    ProvisionStage::CreateTimedOut { .. } => vec![
                        (
                            "r",
                            self.s("同じ操作を再確認 (recovery)", "retry safely (recovery)"),
                        ),
                        ("Esc", self.s("中止して戻る", "abort")),
                    ],
                    ProvisionStage::ConfirmFailed {
                        retryable: true, ..
                    } => vec![
                        ("r", self.s("有効化を再試行", "retry confirm")),
                        ("Esc", self.s("中止して戻る", "abort")),
                    ],
                    ProvisionStage::SavingFailed { .. } => vec![
                        ("r", self.s("再保存", "retry save")),
                        ("Esc", self.s("中止して戻る", "abort")),
                    ],
                    _ => vec![("Esc", self.s("戻る", "back"))],
                },
            },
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
                let mut v = vec![(
                    "Enter / a",
                    if has_mgmt {
                        self.s("発行・追加", "issue/add")
                    } else {
                        self.s("追加", "add")
                    },
                )];
                if self.session_running {
                    v.push(("s", self.s("停止", "stop")));
                }
                v.push(("o", self.s("コンソール", "console")));
                v.push(("t", self.s("管理トークン", "mgmt token")));
                v.push(("?", self.s("詳細", "details")));
                v.push(("q", self.s("終了", "quit")));
                v
            }
            Mode::Picker => {
                let wide_foot = w >= 86;
                let enter_lbl = if self.session_running {
                    self.s("再接続", "resume")
                } else {
                    self.s("起動", "launch")
                };
                let add_lbl = if has_mgmt && (wide_foot || !self.session_running) {
                    self.s("追加/発行", "add/issue")
                } else {
                    self.s("追加", "add")
                };
                let del_lbl = if wide_foot {
                    self.s("削除", "delete")
                } else {
                    self.s("削除", "del")
                };
                let open_lbl = if wide_foot {
                    self.s("コンソール", "console")
                } else if self.session_running {
                    self.s("開く", "web")
                } else if has_mgmt && self.ja {
                    "開く"
                } else {
                    self.s("コンソール", "console")
                };
                let help_lbl = if wide_foot {
                    self.s("詳細", "details")
                } else if self.session_running && self.ja {
                    "詳"
                } else {
                    self.s("詳細", "help")
                };
                let mut v = vec![("Enter", enter_lbl), ("a", add_lbl), ("d", del_lbl)];
                if self.session_running {
                    v.push(("s", self.s("停止", "stop")));
                }
                if wide_foot {
                    v.push(("r", self.s("更新", "refresh")));
                }
                v.push(("o", open_lbl));
                v.push(("t", self.s("管理", "mgmt")));
                v.push(("?", help_lbl));
                v.push(("q", self.s("終了", "quit")));
                v
            }
        };
        f.render_widget(Paragraph::new(self.theme.keycap_footer(&pairs, w)), foot);
    }

    fn render_add_choice_modal(&mut self, f: &mut Frame, area: Rect) {
        let org = self.mgmt_org_name();
        let ja = self.ja;
        let theme = self.theme;
        let s = |j: &'static str, e: &'static str| if ja { j } else { e };
        let Mode::AddChoice { list } = &mut self.mode else {
            return;
        };
        let inner = theme.open_modal(
            f,
            area,
            60,
            11,
            s(" API キーを追加 ", " Add API Key "),
            area.width < 64,
        );
        let [head_a, gap_a, list_a] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(4),
        ])
        .areas(inner);
        let _ = gap_a;
        let prompt = if ja {
            format!("追加方法を選んでください (組織: {org})")
        } else {
            format!("Choose how to add a key (Org: {org})")
        };
        f.render_widget(
            Paragraph::new(Line::styled(
                truncate_width(&prompt, head_a.width as usize),
                theme.text_muted,
            )),
            head_a,
        );
        let items = vec![
            ListItem::new(vec![
                Line::styled(
                    s(
                        "新しく API キーを発行する (おすすめ)",
                        "Issue a new API key (recommended)",
                    ),
                    theme.text_primary.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    s(
                        "プロジェクト・名前・期限を選んで自動登録",
                        "Pick project, name & expiry — saved automatically",
                    ),
                    theme.text_muted,
                ),
                Line::from(""),
            ]),
            ListItem::new(vec![
                Line::styled(
                    s("既存の API キーを貼り付ける", "Paste an existing API key"),
                    theme.text_primary.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    s(
                        "コンソールで発行済みの sk-... を貼付",
                        "Paste an sk-... key from the console",
                    ),
                    theme.text_muted,
                ),
            ]),
        ];
        let widget = List::new(items)
            .highlight_symbol(theme.rail())
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(theme.row_selected);
        f.render_stateful_widget(widget, list_a, list);
    }

    fn render_masked_input(
        &self,
        f: &mut Frame,
        input_a: Rect,
        masked: &str,
        placeholder: &str,
        focused: bool,
    ) {
        let field_block = self.theme.input_block(focused);
        let field_inner = field_block.inner(input_a);
        let shown = if masked.is_empty() && focused {
            Line::styled(placeholder, self.theme.text_muted)
        } else {
            Line::styled(masked, self.theme.text_primary)
        };
        f.render_widget(Paragraph::new(shown).block(field_block), input_a);
        if focused && field_inner.width > 0 && field_inner.height > 0 {
            let cx =
                field_inner.x + (masked.width() as u16).min(field_inner.width.saturating_sub(1));
            f.set_cursor_position((cx, field_inner.y));
        }
    }

    fn kv_line(
        theme: &Theme,
        label: &str,
        label_w: usize,
        val: &str,
        val_st: Style,
        max_w: usize,
    ) -> Line<'static> {
        let pad = " ".repeat(label_w.saturating_sub(label.width()));
        Line::from(vec![
            Span::styled(format!("{label}{pad}"), theme.text_muted),
            Span::styled(
                truncate_width(val, max_w.saturating_sub(label_w).max(8)),
                val_st,
            ),
        ])
    }

    fn render_add_modal(&self, f: &mut Frame, area: Rect) {
        let Mode::Add {
            input,
            error,
            checking,
            ..
        } = &self.mode
        else {
            return;
        };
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

        let masked = mask(input);
        self.render_masked_input(
            f,
            input_a,
            &masked,
            self.s("キーを貼り付け...", "Paste API key..."),
            checking.is_none(),
        );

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

    fn render_mgmt_input_modal(&self, f: &mut Frame, area: Rect) {
        let Mode::MgmtInput {
            input,
            error,
            checking,
            ..
        } = &self.mode
        else {
            return;
        };
        let compact = area.width < 72 || area.height < 18;
        let inner = self.theme.open_modal(
            f,
            area,
            70,
            16,
            self.s(
                " マネジメントトークンを設定 (任意) ",
                " Set Management Token (Optional) ",
            ),
            compact,
        );
        let desc_h = if compact { 6 } else { 7 };
        let [desc_a, input_a, status_a] = Layout::vertical([
            Constraint::Length(desc_h),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .areas(inner);

        let mut desc = if self.ja {
            vec![
                Line::styled(
                    "設定は任意です。無くてもこれまで通り全機能が使えます。",
                    self.theme.text_primary.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    "設定すると費用表示・停止中警告・ここからの API キー発行が使えます。",
                    self.theme.text_primary,
                ),
                Line::from(""),
                Line::styled(
                    "! オーナー全権限のため、期限付き (例: 30日) の発行を推奨します。",
                    self.theme.status_warn,
                ),
                Line::styled(
                    "  lolipoper は読み取りとキー発行のみ行います (削除等は非実装)。",
                    self.theme.text_muted,
                ),
                Line::styled(
                    "保存先: macOS キーチェーン / Linux 0600 ファイル",
                    self.theme.text_muted,
                ),
            ]
        } else {
            vec![
                Line::styled(
                    "Optional — all existing features work without this token.",
                    self.theme.text_primary.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    "Enables cost summary, blocked warnings & direct key issuance.",
                    self.theme.text_primary,
                ),
                Line::from(""),
                Line::styled(
                    "! Full owner access: a short expiry (e.g. 30d) is recommended.",
                    self.theme.status_warn,
                ),
                Line::styled(
                    "  lolipoper only reads status & issues API keys (no deletes).",
                    self.theme.text_muted,
                ),
                Line::styled(
                    "Storage: macOS Keychain / Linux 0600 file",
                    self.theme.text_muted,
                ),
            ]
        };
        if compact {
            desc.retain(|l| l.width() > 0);
        }
        f.render_widget(Paragraph::new(desc).wrap(Wrap { trim: false }), desc_a);

        let masked = mask_mgmt(input);
        self.render_masked_input(
            f,
            input_a,
            &masked,
            self.s("mgmt_... トークンを貼り付け...", "Paste mgmt_... token..."),
            checking.is_none(),
        );

        if let Some(started) = checking {
            let secs = started.elapsed().as_secs();
            let spin = SPINNER[self.tick % SPINNER.len()];
            let msg = format!(
                "{spin} {} ({secs}s)",
                self.s("組織を確認中…", "Verifying token…")
            );
            f.render_widget(
                Paragraph::new(Line::styled(msg, self.theme.accent_brand)),
                status_a,
            );
        } else if let Some(err) = error {
            f.render_widget(
                Paragraph::new(Line::styled(format!("✗ {err}"), self.theme.status_error))
                    .wrap(Wrap { trim: false }),
                status_a,
            );
        }
    }

    fn render_mgmt_manage_modal(&self, f: &mut Frame, area: Rect) {
        let Mode::MgmtManage { confirm_delete } = &self.mode else {
            return;
        };
        let Some(meta) = &self.state.mgmt else {
            return;
        };
        let inner = self.theme.open_modal(
            f,
            area,
            64,
            13,
            self.s(
                " マネジメントトークン (任意) ",
                " Management Token (Optional) ",
            ),
            area.width < 66,
        );
        let org = self.mgmt_org_name();
        let org_val = format!("{org} ({})", meta.account_id);
        let (st_text, st_style) = match self.mgmt_auth_error() {
            Some(401) => (
                self.s(
                    "✗ 期限切れまたは無効 (HTTP 401)",
                    "✗ Expired or invalid (HTTP 401)",
                ),
                self.theme.status_error,
            ),
            Some(403) => (
                self.s(
                    "✗ オーナー権限なし (HTTP 403)",
                    "✗ No owner permission (HTTP 403)",
                ),
                self.theme.status_error,
            ),
            _ => (
                self.s(
                    "✓ 接続正常 (読み取り・キー発行のみ使用)",
                    "✓ Connected (read & key issuance only)",
                ),
                self.theme.status_ok,
            ),
        };
        let iw = inner.width as usize;
        let mut lines = vec![
            Self::kv_line(
                &self.theme,
                self.s("組織", "Org"),
                11,
                &org_val,
                self.theme.text_primary.add_modifier(Modifier::BOLD),
                iw,
            ),
            Self::kv_line(
                &self.theme,
                self.s("状態", "Status"),
                11,
                st_text,
                st_style,
                iw,
            ),
            Self::kv_line(
                &self.theme,
                self.s("保存先", "Storage"),
                11,
                store::mgmt_storage_label(self.ja),
                self.theme.text_primary,
                iw,
            ),
            Line::from(""),
            Line::styled(
                self.s(
                    "トークンを削除しても、登録済み API キーはそのまま残ります。",
                    "Removing this token keeps all saved API keys intact.",
                ),
                self.theme.text_muted,
            ),
            Line::from(""),
        ];
        if *confirm_delete {
            lines.push(Line::styled(
                self.s(
                    "マネジメントトークンを削除しますか？",
                    "Remove the saved management token?",
                ),
                self.theme.status_error.add_modifier(Modifier::BOLD),
            ));
            lines.push(self.theme.keycap_footer(
                &[
                    ("y", self.s("削除を実行", "confirm remove")),
                    (
                        self.s("その他キー", "any key"),
                        self.s("キャンセル", "cancel"),
                    ),
                ],
                inner.width as usize,
            ));
        } else {
            lines.push(self.theme.keycap_footer(
                &[
                    ("r", self.s("差し替え", "replace")),
                    ("d", self.s("削除", "remove")),
                    ("o", self.s("コンソールで管理", "manage in console")),
                    ("Esc", self.s("閉じる", "close")),
                ],
                inner.width as usize,
            ));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn render_issue_wizard_modal(&mut self, f: &mut Frame, area: Rect) {
        let ja = self.ja;
        let theme = self.theme;
        let tick = self.tick;
        let org = self.mgmt_org_name();
        let s = |j: &'static str, e: &'static str| if ja { j } else { e };
        let Mode::IssueKey(wiz) = &mut self.mode else {
            return;
        };
        match wiz {
            IssueWizard::LoadingProjects {
                started,
                error,
                empty,
            } => {
                let inner = theme.open_modal(
                    f,
                    area,
                    60,
                    9,
                    s(" API キーを発行 ", " Issue API Key "),
                    area.width < 64,
                );
                let lines = if *empty {
                    vec![
                        Line::styled(
                            s(
                                "プロジェクトが見つかりません。",
                                "No projects found in this organization.",
                            ),
                            theme.status_warn,
                        ),
                        Line::styled(
                            s(
                                "o でコンソールを開いてプロジェクトを作成してください。",
                                "Press o to open the console and create a project.",
                            ),
                            theme.text_muted,
                        ),
                    ]
                } else if let Some(err) = error {
                    vec![
                        Line::styled(format!("✗ {err}"), theme.status_error),
                        Line::styled(
                            s("r で再試行 / Esc で戻る", "r to retry / Esc to go back"),
                            theme.text_muted,
                        ),
                    ]
                } else {
                    let spin = SPINNER[tick % SPINNER.len()];
                    vec![Line::styled(
                        format!(
                            "{spin} {} ({}s)",
                            s("プロジェクト一覧を取得中…", "Loading projects…"),
                            started.elapsed().as_secs()
                        ),
                        theme.accent_brand,
                    )]
                };
                f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
            IssueWizard::SelectProject { projects, list } => {
                let h = (projects.len().min(8) as u16) + 7;
                let inner = theme.open_modal(
                    f,
                    area,
                    62,
                    h,
                    s(
                        " API キーを発行 (1/3: プロジェクトを選択) ",
                        " Issue API Key (1/3: Select Project) ",
                    ),
                    area.width < 64,
                );
                let [head_a, gap_a, list_a] = Layout::vertical([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Min(2),
                ])
                .areas(inner);
                let _ = gap_a;
                f.render_widget(
                    Paragraph::new(Line::styled(
                        format!("{}{org}", s("組織: ", "Org: ")),
                        theme.text_muted,
                    )),
                    head_a,
                );
                let iw = (list_a.width as usize).saturating_sub(4);
                let items: Vec<ListItem> = projects
                    .iter()
                    .map(|p| {
                        let count = match (p.key_count, ja) {
                            (Some(n), true) => format!("キー {n} 件"),
                            (Some(1), false) => "1 key".into(),
                            (Some(n), false) => format!("{n} keys"),
                            (None, _) => String::new(),
                        };
                        let name_w = iw.saturating_sub(count.width() + 2).max(10);
                        let shown = truncate_width(&p.display_name, name_w);
                        let gap = iw.saturating_sub(shown.width() + count.width()).max(1);
                        ListItem::new(Line::from(vec![
                            Span::styled(shown, theme.text_primary),
                            Span::raw(" ".repeat(gap)),
                            Span::styled(count, theme.text_muted),
                        ]))
                    })
                    .collect();
                let widget = List::new(items)
                    .highlight_symbol(theme.rail())
                    .highlight_spacing(HighlightSpacing::Always)
                    .highlight_style(theme.row_selected);
                f.render_stateful_widget(widget, list_a, list);
            }
            IssueWizard::Form {
                projects,
                project_idx,
                alias,
                expiry_idx,
                custom_days,
                focus,
                error,
            } => {
                let is_custom = *expiry_idx == EXPIRY_CUSTOM_IDX;
                let has_err = error.is_some();
                let modal_h = 13 + u16::from(is_custom) + u16::from(has_err);
                let inner = theme.open_modal(
                    f,
                    area,
                    66,
                    modal_h,
                    s(
                        " API キーを発行 (2/3: 名前と有効期限) ",
                        " Issue API Key (2/3: Name & Expiry) ",
                    ),
                    area.width < 68 || area.height < 16,
                );
                let proj_name = projects
                    .get(*project_idx)
                    .map(|p| p.display_name.as_str())
                    .unwrap_or("");
                let compact_form = inner.height < 9 + u16::from(is_custom);
                let proj_h = if compact_form { 1 } else { 2 };
                let alias_h = if compact_form { 1 } else { 3 };
                let [
                    proj_a,
                    lbl_a,
                    alias_a,
                    exp_lbl_a,
                    chips_a,
                    custom_a,
                    prev_a,
                    err_a,
                ] = Layout::vertical([
                    Constraint::Length(proj_h),
                    Constraint::Length(1),
                    Constraint::Length(alias_h),
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Length(u16::from(is_custom)),
                    Constraint::Length(1),
                    Constraint::Min(0),
                ])
                .areas(inner);

                f.render_widget(
                    Paragraph::new(Line::styled(
                        truncate_width(
                            &format!("{}{proj_name}", s("プロジェクト: ", "Project: ")),
                            proj_a.width as usize,
                        ),
                        theme.text_muted,
                    )),
                    proj_a,
                );
                f.render_widget(
                    Paragraph::new(Line::styled(
                        s("キー名", "Key name"),
                        if *focus == IssueFormFocus::Alias {
                            theme.text_primary.add_modifier(Modifier::BOLD)
                        } else {
                            theme.text_muted
                        },
                    )),
                    lbl_a,
                );
                let ainner = if compact_form {
                    f.render_widget(
                        Paragraph::new(Line::styled(alias.as_str(), theme.surface)),
                        alias_a,
                    );
                    alias_a
                } else {
                    let ablock = theme.input_block(*focus == IssueFormFocus::Alias);
                    let inn = ablock.inner(alias_a);
                    f.render_widget(
                        Paragraph::new(Line::styled(alias.as_str(), theme.text_primary))
                            .block(ablock),
                        alias_a,
                    );
                    inn
                };
                if *focus == IssueFormFocus::Alias && ainner.width > 0 && ainner.height > 0 {
                    let cx = ainner.x + (alias.width() as u16).min(ainner.width.saturating_sub(1));
                    f.set_cursor_position((cx, ainner.y));
                }

                f.render_widget(
                    Paragraph::new(Line::styled(
                        s("有効期限 (←/→ で選択)", "Expires in (←/→ to pick)"),
                        if *focus == IssueFormFocus::Expiry {
                            theme.text_primary.add_modifier(Modifier::BOLD)
                        } else {
                            theme.text_muted
                        },
                    )),
                    exp_lbl_a,
                );
                let chip_labels: Vec<String> = EXPIRY_PRESETS
                    .iter()
                    .map(|d| {
                        if ja {
                            format!("{d}日")
                        } else {
                            format!("{d}d")
                        }
                    })
                    .chain(std::iter::once(s("カスタム", "Custom").to_string()))
                    .collect();
                let chip_line = if (chips_a.width as usize) < 48 {
                    let cur = &chip_labels[*expiry_idx];
                    Line::from(vec![
                        Span::styled("← ", theme.text_muted),
                        Span::styled(
                            format!("[ {cur} ]"),
                            theme.row_selected.add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(" →", theme.text_muted),
                    ])
                } else {
                    let mut spans = Vec::new();
                    for (idx, lbl) in chip_labels.iter().enumerate() {
                        if idx > 0 {
                            spans.push(Span::raw("  "));
                        }
                        if idx == *expiry_idx {
                            spans.push(Span::styled(
                                format!("[ {lbl} ]"),
                                theme.row_selected.add_modifier(Modifier::BOLD),
                            ));
                        } else {
                            spans.push(Span::styled(lbl.clone(), theme.text_muted));
                        }
                    }
                    Line::from(spans)
                };
                f.render_widget(Paragraph::new(chip_line), chips_a);

                if is_custom {
                    let prefix = s("日数 (1〜3650): ", "Days (1-3650): ");
                    let box_st = if *focus == IssueFormFocus::CustomDays {
                        theme.border_focus.add_modifier(Modifier::BOLD)
                    } else {
                        theme.text_primary
                    };
                    let shown = if custom_days.is_empty() {
                        "____"
                    } else {
                        custom_days.as_str()
                    };
                    f.render_widget(
                        Paragraph::new(Line::from(vec![
                            Span::styled(prefix, theme.text_muted),
                            Span::styled(format!("[ {shown} ]"), box_st),
                        ])),
                        custom_a,
                    );
                    if *focus == IssueFormFocus::CustomDays && custom_a.width > 0 {
                        let cx = custom_a.x
                            + (prefix.width() + 2 + custom_days.width())
                                .min(custom_a.width.saturating_sub(1) as usize)
                                as u16;
                        f.set_cursor_position((cx, custom_a.y));
                    }
                }

                let preview_days = if is_custom {
                    custom_days
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|d| (1..=3650).contains(d))
                } else {
                    Some(EXPIRY_PRESETS[*expiry_idx])
                };
                let preview = match (preview_days, ja) {
                    (Some(d), true) => format!(
                        "期限予定: {} · 予算上限等は発行後コンソールで可",
                        mgmt::jst_date_plus_days(store::now_unix(), d)
                    ),
                    (Some(d), false) => format!(
                        "Expires: {} · Set budgets in console afterward",
                        mgmt::jst_date_plus_days(store::now_unix(), d)
                    ),
                    (None, true) => "1〜3650 日を入力してください".into(),
                    (None, false) => "Enter 1-3650 days".into(),
                };
                f.render_widget(
                    Paragraph::new(Line::styled(
                        truncate_width(&preview, prev_a.width as usize),
                        theme.text_muted,
                    )),
                    prev_a,
                );
                if let Some(err) = error {
                    f.render_widget(
                        Paragraph::new(Line::styled(format!("✗ {err}"), theme.status_error)),
                        err_a,
                    );
                }
            }
            IssueWizard::Confirm {
                projects,
                project_idx,
                alias,
                expires_in_days,
                ..
            } => {
                let inner = theme.open_modal(
                    f,
                    area,
                    62,
                    12,
                    s(
                        " API キーを発行 (3/3: 内容を確認) ",
                        " Issue API Key (3/3: Confirm) ",
                    ),
                    area.width < 64,
                );
                let proj_name = projects
                    .get(*project_idx)
                    .map(|p| p.display_name.as_str())
                    .unwrap_or("");
                let exp_date = mgmt::jst_date_plus_days(store::now_unix(), *expires_in_days);
                let exp_val = if ja {
                    format!("{expires_in_days}日 ({exp_date} まで)")
                } else {
                    format!("{expires_in_days} days (until {exp_date})")
                };
                let iw = inner.width as usize;
                let bold = theme.text_primary.add_modifier(Modifier::BOLD);
                let lines = vec![
                    Line::styled(
                        s(
                            "以下の内容で API キーを新規発行し、lolipoper に自動保存します。",
                            "Issue a new API key with these settings and save it to lolipoper?",
                        ),
                        theme.text_primary,
                    ),
                    Line::from(""),
                    Self::kv_line(&theme, s("組織", "Org"), 14, &org, bold, iw),
                    Self::kv_line(
                        &theme,
                        s("プロジェクト", "Project"),
                        14,
                        proj_name,
                        bold,
                        iw,
                    ),
                    Self::kv_line(&theme, s("キー名", "Key name"), 14, alias, bold, iw),
                    Self::kv_line(&theme, s("有効期限", "Expires"), 14, &exp_val, bold, iw),
                ];
                f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
            IssueWizard::Provisioning {
                project_name,
                alias,
                stage,
                started,
                ..
            } => {
                let spin = SPINNER[tick % SPINNER.len()];
                let secs = started.elapsed().as_secs();
                let step1_ok = || {
                    Line::styled(
                        format!("✓ 1. {}", s("API キーを発行しました", "Created API key")),
                        theme.status_ok,
                    )
                };
                let step3_pending = || {
                    Line::styled(
                        format!("· 3. {}", s("鍵保存先へ安全に保存", "Save to key storage")),
                        theme.text_muted,
                    )
                };
                let (title, lines) = match stage {
                    ProvisionStage::Creating { recovery } => (
                        s(" API キーを発行中 ", " Issuing API Key "),
                        vec![
                            Line::styled(
                                format!(
                                    "{spin} 1. {} ({secs}s)",
                                    if *recovery {
                                        s(
                                            "同じ操作 ID で発行結果を再確認中…",
                                            "Recovering key issuance…",
                                        )
                                    } else {
                                        s("API キーを発行しています…", "Creating API key…")
                                    }
                                ),
                                theme.accent_brand,
                            ),
                            Line::styled(
                                format!("· 2. {}", s("キーを有効化", "Activate key")),
                                theme.text_muted,
                            ),
                            step3_pending(),
                        ],
                    ),
                    ProvisionStage::CreateTimedOut { error } => (
                        s(
                            " 発行結果を確認できませんでした ",
                            " Could Not Confirm Key Issuance ",
                        ),
                        vec![
                            Line::styled(format!("✗ {error}"), theme.status_error),
                            Line::styled(
                                s(
                                    "サーバー側で作成済みの可能性があるため、同じ操作 ID で安全に再確認 (重複発行しません) できます。",
                                    "Retry safely with the same operation ID (no duplicate key will be created).",
                                ),
                                theme.text_primary,
                            ),
                            Line::from(""),
                            Line::styled(
                                format!("{}{alias} ({project_name})", s("対象: ", "Target: ")),
                                theme.text_muted,
                            ),
                        ],
                    ),
                    ProvisionStage::CreateFailed { error } => (
                        s(" API キーを発行できませんでした ", " Key Issuance Failed "),
                        vec![
                            Line::styled(format!("✗ {error}"), theme.status_error),
                            Line::styled(
                                s("Esc で一覧へ戻ります。", "Press Esc to return."),
                                theme.text_muted,
                            ),
                        ],
                    ),
                    ProvisionStage::Confirming { .. } => (
                        s(" API キーを発行中 ", " Issuing API Key "),
                        vec![
                            step1_ok(),
                            Line::styled(
                                format!(
                                    "{spin} 2. {} ({secs}s)",
                                    s("キーを有効化しています…", "Activating key…")
                                ),
                                theme.accent_brand,
                            ),
                            step3_pending(),
                        ],
                    ),
                    ProvisionStage::ConfirmFailed {
                        error, retryable, ..
                    } => (
                        s(
                            " キーの有効化を完了できませんでした ",
                            " Could Not Activate Key ",
                        ),
                        vec![
                            step1_ok(),
                            Line::styled(
                                format!(
                                    "✗ 2. {}: {error}",
                                    s("有効化 (confirm) に失敗", "Activation (confirm) failed")
                                ),
                                theme.status_error,
                            ),
                            Line::styled(
                                if *retryable {
                                    s(
                                        "     (60分以内であれば r で有効化を再試行できます)",
                                        "     (Press r to retry confirm within 60 minutes)",
                                    )
                                } else {
                                    s(
                                        "     有効化期限が切れたか無効な操作です。最初から発行し直してください。",
                                        "     Confirmation expired or invalid. Please issue a new key.",
                                    )
                                },
                                theme.text_muted,
                            ),
                            step3_pending(),
                        ],
                    ),
                    ProvisionStage::SavingFailed { error, .. } => (
                        s(" 鍵保存先へ保存できませんでした ", " Could Not Save Key "),
                        vec![
                            step1_ok(),
                            Line::styled(
                                format!("✓ 2. {}", s("キーを有効化しました", "Activated key")),
                                theme.status_ok,
                            ),
                            Line::styled(format!("✗ 3. {error}"), theme.status_error),
                            Line::styled(
                                s(
                                    "     ロック解除後に r で再保存できます (security unlock-keychain)",
                                    "     Unlock storage then press r to retry saving",
                                ),
                                theme.text_muted,
                            ),
                        ],
                    ),
                };
                let inner = theme.open_modal(f, area, 64, 10, title, area.width < 66);
                f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
        }
    }

    fn render_help_modal(&self, f: &mut Frame, area: Rect) {
        let inner = self.theme.open_modal(
            f,
            area,
            76,
            23,
            self.s(" lolipoper について ", " About lolipoper "),
            area.width < 68 || area.height <= 23,
        );
        let head = |s: &'static str| Line::styled(s, self.theme.accent_brand);
        let body = |s: &'static str| Line::styled(s, self.theme.text_primary);
        let mut lines = if self.ja {
            vec![
                body("ロリポップ！AIゲートウェイ利用者による非公式ツールです。"),
                Line::from(""),
                head("仕組み・保存先"),
                body(" · herdr 専用セッションで起動 (~/.claude / ~/.codex / ~/.pi は非変更)"),
                body(" · キーは各 CLI 起動時のみ読み出し、シェル環境変数に置きません"),
                body(" · Claude Code 出力上限は既定 8192 (402 防止。環境変数で上書可)"),
                body(" · o コンソールを開く / t 管理トークン (任意・読取とキー発行のみ)"),
                body(" · 保存先: macOS キーチェーン / Linux ~/.config/lolipoper/keys (0600)"),
                Line::from(""),
                head("herdr 内ショートカット"),
                body(" · Ctrl+B ?: 使い方とペイン復元メニューを開く (o でコンソール)"),
                body(" · Ctrl+B m: モデル選択 (全ハーネスへ適用・稼働中は自動再開)"),
                body(" · Ctrl+B i: 右側パネル (lolipoper) の表示 / 復元 / 非表示"),
                body(" · Ctrl+B q: lolipoper を完全に終了 (確認つき・サーバー停止)"),
                body(" · Ctrl+B d: 作業を残して一時離脱 (停止は lolipoper stop)"),
            ]
        } else {
            vec![
                body("Unofficial tool made by a Lolipop! AI Gateway user."),
                Line::from(""),
                head("How it works & storage"),
                body(" - Dedicated herdr session (~/.claude, ~/.codex, ~/.pi untouched)"),
                body(" - Reads the key only when a CLI starts; never exported to shell"),
                body(" - Sets CLAUDE_CODE_MAX_OUTPUT_TOKENS=8192 unless already set"),
                body(" - o: open console / t: optional mgmt token (read & key issue only)"),
                body(" - Storage: macOS Keychain / Linux ~/.config/lolipoper/keys (0600)"),
                Line::from(""),
                head("Inside herdr"),
                body(" - Ctrl+B ?: Open guide & pane recovery hub (o opens console)"),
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
    MgmtChecked {
        check_id: u64,
        token: SecretString,
        res: std::result::Result<AccountInfo, GatewayError>,
    },
    MgmtSnapshot(std::result::Result<MgmtCache, GatewayError>),
    ProjectsLoaded(std::result::Result<Vec<MgmtProject>, GatewayError>),
    IssueCreated {
        operation_id: String,
        res: std::result::Result<IssuedKey, GatewayError>,
    },
    IssueConfirmed {
        operation_id: String,
        res: std::result::Result<(), GatewayError>,
    },
    LaunchProgress(u64, String),
    LaunchReady(u64),
    LaunchErr(u64, String, bool),
}

fn spawn_mgmt<F>(dir: &Path, tx: mpsc::Sender<BgMsg>, f: F)
where
    F: FnOnce(&str, std::result::Result<SecretString, GatewayError>) -> BgMsg + Send + 'static,
{
    let (dir, base) = (dir.to_path_buf(), gateway::base_url());
    std::thread::spawn(move || {
        let _ = tx.send(f(&base, store::get_mgmt_token(&dir)));
    });
}

fn spawn_mgmt_snapshot(
    dir: &Path,
    account_id: String,
    prev: Option<MgmtCache>,
    tx: mpsc::Sender<BgMsg>,
) {
    spawn_mgmt(dir, tx, move |base, tok| {
        BgMsg::MgmtSnapshot(tok.and_then(|t| {
            mgmt::fetch_snapshot(base, &t, &account_id, prev.as_ref(), store::now_unix())
        }))
    });
}

fn finish_issue_save(app: &mut App, dir: &Path, tx: &mpsc::Sender<BgMsg>) {
    let Mode::IssueKey(IssueWizard::Provisioning {
        project_id,
        alias,
        stage,
        ..
    }) = &mut app.mode
    else {
        return;
    };
    let res = match stage {
        ProvisionStage::Confirming {
            remote_key_id,
            secret,
        }
        | ProvisionStage::SavingFailed {
            remote_key_id,
            secret,
            ..
        } => app.state.add_with_meta(
            dir,
            alias,
            secret,
            Some(remote_key_id.clone()),
            Some(project_id.clone()),
        ),
        _ => return,
    };
    let label = alias.clone();
    match res {
        Ok(id) => {
            app.table
                .select(app.state.keys.iter().position(|k| k.id == id));
            app.infos.insert(id.clone(), None);
            app.mode = Mode::Picker;
            let toast = if app.ja {
                format!("✓ 「{label}」を発行して登録しました (Enter で起動)")
            } else {
                format!("✓ Issued & saved \"{label}\" (Enter to launch)")
            };
            app.set_toast(toast, false, false);
            spawn_key_fetches(dir, vec![id], tx.clone());
            if let Some(m) = &app.state.mgmt {
                app.mgmt_loading = true;
                spawn_mgmt_snapshot(
                    dir,
                    m.account_id.clone(),
                    app.mgmt_cache.clone(),
                    tx.clone(),
                );
            }
        }
        Err(e) => {
            if let Mode::IssueKey(IssueWizard::Provisioning { stage, .. }) = &mut app.mode {
                let err_s = e.to_string();
                match stage {
                    ProvisionStage::SavingFailed { error, .. } => *error = err_s,
                    ProvisionStage::Confirming {
                        remote_key_id,
                        secret,
                    } => {
                        let rkid = std::mem::take(remote_key_id);
                        let sec = std::mem::take(secret);
                        *stage = ProvisionStage::SavingFailed {
                            remote_key_id: rkid,
                            secret: sec,
                            error: err_s,
                        };
                    }
                    _ => {}
                }
            }
        }
    }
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
    let cached_mgmt = state
        .mgmt
        .as_ref()
        .and_then(|m| store::load_mgmt_cache(dir).filter(|c| c.account_id == m.account_id));
    let mut app = App::new(ja, theme, state);
    app.mgmt_cache = cached_mgmt;
    if let Some(m) = &app.state.mgmt {
        app.mgmt_loading = true;
        spawn_mgmt_snapshot(
            dir,
            m.account_id.clone(),
            app.mgmt_cache.clone(),
            tx.clone(),
        );
    }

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
                    BgMsg::MgmtChecked {
                        check_id,
                        token,
                        res,
                    } => {
                        let out = match res {
                            Ok(acct) => match store::set_mgmt_token(dir, &token) {
                                Ok(()) => {
                                    app.state.mgmt = Some(MgmtMeta {
                                        account_id: acct.account_id.clone(),
                                        display_name: acct.display_name.clone(),
                                    });
                                    match app.state.save(dir) {
                                        Ok(()) => Ok(acct),
                                        Err(e) => Err(e.to_string()),
                                    }
                                }
                                Err(e) => Err(e.to_string()),
                            },
                            Err(e) => Err(mgmt::mgmt_error_message(&e, ja)),
                        };
                        let ok_account = out.as_ref().ok().map(|a| a.account_id.clone());
                        app.on_mgmt_checked(check_id, out);
                        if let Some(acc_id) = ok_account {
                            spawn_mgmt_snapshot(dir, acc_id, None, tx.clone());
                        }
                    }
                    BgMsg::MgmtSnapshot(res) => {
                        app.mgmt_loading = false;
                        match res {
                            Ok(cache) => {
                                if let Some(m) = &mut app.state.mgmt
                                    && m.account_id == cache.account_id
                                    && m.display_name != cache.display_name
                                {
                                    m.display_name = cache.display_name.clone();
                                    let _ = app.state.save(dir);
                                }
                                let _ = store::save_mgmt_cache(dir, &cache);
                                app.mgmt_cache = Some(cache);
                                app.mgmt_error = None;
                            }
                            Err(e) => {
                                if let GatewayError::Auth(code) = e
                                    && let Some(m) = &app.state.mgmt
                                {
                                    let mut cache = app.mgmt_cache.clone().unwrap_or_default();
                                    cache.account_id = m.account_id.clone();
                                    cache.display_name = m.display_name.clone();
                                    cache.auth_error = Some(code);
                                    cache.updated_at = store::now_unix();
                                    let _ = store::save_mgmt_cache(dir, &cache);
                                    app.mgmt_cache = Some(cache);
                                }
                                app.mgmt_error = Some(e);
                            }
                        }
                    }
                    BgMsg::ProjectsLoaded(res) => {
                        app.on_projects_loaded(res);
                    }
                    BgMsg::IssueCreated { operation_id, res } => {
                        let mut confirm_req = None;
                        if let Mode::IssueKey(IssueWizard::Provisioning {
                            project_id,
                            alias,
                            operation_id: cur_op,
                            attempt_id,
                            stage,
                            started,
                            ..
                        }) = &mut app.mode
                            && cur_op == &operation_id
                        {
                            match res {
                                Ok(issued) => {
                                    *alias = issued.key_alias;
                                    confirm_req = Some((
                                        project_id.clone(),
                                        cur_op.clone(),
                                        attempt_id.clone(),
                                    ));
                                    *stage = ProvisionStage::Confirming {
                                        remote_key_id: issued.key_id,
                                        secret: issued.secret,
                                    };
                                    *started = Instant::now();
                                }
                                Err(e @ GatewayError::Network(_)) => {
                                    *stage = ProvisionStage::CreateTimedOut {
                                        error: mgmt::mgmt_error_message(&e, ja),
                                    };
                                }
                                Err(e) => {
                                    if e.is_auth() {
                                        app.mgmt_error = Some(e.clone());
                                    }
                                    *stage = ProvisionStage::CreateFailed {
                                        error: mgmt::mgmt_error_message(&e, ja),
                                    };
                                }
                            }
                        }
                        if let Some((pj, op, att)) = confirm_req
                            && let Some(m) = &app.state.mgmt
                        {
                            let acc = m.account_id.clone();
                            spawn_mgmt(dir, tx.clone(), move |base, tok| {
                                let res = tok.and_then(|t| {
                                    mgmt::confirm_api_key(base, &t, &acc, &pj, &op, &att)
                                });
                                BgMsg::IssueConfirmed {
                                    operation_id: op,
                                    res,
                                }
                            });
                        }
                    }
                    BgMsg::IssueConfirmed { operation_id, res } => {
                        let matches_op = matches!(
                            &app.mode,
                            Mode::IssueKey(IssueWizard::Provisioning {
                                operation_id: cur_op,
                                stage: ProvisionStage::Confirming { .. },
                                ..
                            }) if cur_op == &operation_id
                        );
                        if !matches_op {
                            continue;
                        }
                        match res {
                            Ok(()) => finish_issue_save(&mut app, dir, &tx),
                            Err(e) => {
                                let retryable = matches!(
                                    e,
                                    GatewayError::Network(_)
                                        | GatewayError::RateLimited(_)
                                        | GatewayError::Http(500..=599)
                                );
                                if let Mode::IssueKey(IssueWizard::Provisioning { stage, .. }) =
                                    &mut app.mode
                                {
                                    let prev = std::mem::replace(
                                        stage,
                                        ProvisionStage::CreateFailed {
                                            error: String::new(),
                                        },
                                    );
                                    if let ProvisionStage::Confirming {
                                        remote_key_id,
                                        secret,
                                    } = prev
                                    {
                                        *stage = ProvisionStage::ConfirmFailed {
                                            remote_key_id,
                                            secret,
                                            error: mgmt::mgmt_error_message(&e, ja),
                                            retryable,
                                        };
                                    }
                                }
                            }
                        }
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

            if app.expire_toast() {
                dirty = true;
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
                Action::OpenConsole { tokens_page } => {
                    let url = browser::console_url(
                        app.state.mgmt.as_ref().map(|m| m.account_id.as_str()),
                        tokens_page,
                    );
                    match browser::open_in_browser(&url) {
                        Ok(()) => app.set_toast(
                            app.s(
                                "✓ コンソールをブラウザーで開きました",
                                "✓ Opened console in browser",
                            )
                            .into(),
                            false,
                            false,
                        ),
                        Err(_) => {
                            let prefix = app.s("開けませんでした", "Could not open browser");
                            app.set_toast(format!("{prefix}: {url}"), true, true);
                        }
                    }
                }
                Action::RefreshAll => {
                    let ids: Vec<String> = app.state.keys.iter().map(|k| k.id.clone()).collect();
                    spawn_key_fetches(dir, ids, tx.clone());
                    if let Some(m) = &app.state.mgmt {
                        spawn_mgmt_snapshot(
                            dir,
                            m.account_id.clone(),
                            app.mgmt_cache.clone(),
                            tx.clone(),
                        );
                    }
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
                Action::StartMgmtCheck {
                    check_id,
                    account_id,
                    token,
                } => {
                    let tx = tx.clone();
                    let base = gateway::base_url();
                    std::thread::spawn(move || {
                        let res = mgmt::get_account(&base, &token, &account_id);
                        let _ = tx.send(BgMsg::MgmtChecked {
                            check_id,
                            token,
                            res,
                        });
                    });
                }
                Action::DeleteMgmtToken => {
                    let _ = store::delete_mgmt_token(dir);
                    store::remove_mgmt_cache(dir);
                    app.state.mgmt = None;
                    app.state.save(dir)?;
                    app.mgmt_cache = None;
                    app.mgmt_error = None;
                    app.mgmt_loading = false;
                    app.mode = Mode::Picker;
                    app.set_toast(
                        app.s(
                            "✓ マネジメントトークンを削除しました",
                            "✓ Removed management token",
                        )
                        .into(),
                        false,
                        false,
                    );
                }
                Action::LoadProjects => {
                    if let Some(m) = &app.state.mgmt {
                        let acc = m.account_id.clone();
                        spawn_mgmt(dir, tx.clone(), move |base, tok| {
                            BgMsg::ProjectsLoaded(
                                tok.and_then(|t| mgmt::list_projects(base, &t, &acc)),
                            )
                        });
                    }
                }
                Action::StartIssueCreate(req) => {
                    if let Some(m) = &app.state.mgmt {
                        let acc = m.account_id.clone();
                        spawn_mgmt(dir, tx.clone(), move |base, tok| {
                            let res = tok.and_then(|t| mgmt::create_api_key(base, &t, &acc, &req));
                            BgMsg::IssueCreated {
                                operation_id: req.operation_id,
                                res,
                            }
                        });
                    }
                }
                Action::RetryIssueConfirm {
                    project_id,
                    operation_id,
                    attempt_id,
                } => {
                    if let Some(m) = &app.state.mgmt {
                        let acc = m.account_id.clone();
                        spawn_mgmt(dir, tx.clone(), move |base, tok| {
                            let res = tok.and_then(|t| {
                                mgmt::confirm_api_key(
                                    base,
                                    &t,
                                    &acc,
                                    &project_id,
                                    &operation_id,
                                    &attempt_id,
                                )
                            });
                            BgMsg::IssueConfirmed { operation_id, res }
                        });
                    }
                }
                Action::RetryIssueSave => {
                    finish_issue_save(&mut app, dir, &tx);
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
                    remote_key_id: None,
                    project_id: None,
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
            remote_key_id: None,
            project_id: None,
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
        assert_eq!(
            mask_mgmt("mgmt_acc_01JXYZ_g1_secretvaluea9f2"),
            "mgmt_*************************a9f2"
        );
    }

    #[test]
    fn mgmt_empty_list_blocked_reset_and_auth_error_renders() {
        // Without mgmt token: empty state shows `o` CTA + optional `t` hint, zero org line.
        let mut no_tok = App::new(true, Theme::light(), State::default());
        let empty_ja = render_at(&mut no_tok, 80, 24);
        assert!(empty_ja.contains("コンソールを開く"), "{empty_ja}");
        assert!(empty_ja.contains("任意: t で管理トークン"), "{empty_ja}");
        assert!(!empty_ja.contains("組織:"), "{empty_ja}");
        assert_eq!(
            no_tok.on_key(key(KeyCode::Char('o'))),
            Action::OpenConsole { tokens_page: false }
        );

        // With mgmt token & 0 keys: connected card + org summary line.
        let st_empty = State {
            mgmt: Some(MgmtMeta {
                account_id: "00000000-0000-4000-8000-000000000001".into(),
                display_name: "Example Org".into(),
            }),
            ..State::default()
        };
        let mut with_tok = App::new(true, Theme::light(), st_empty);
        with_tok.mgmt_cache = Some(MgmtCache {
            account_id: "00000000-0000-4000-8000-000000000001".into(),
            display_name: "Example Org".into(),
            org_cost: store::CostTotals {
                today_jpy: 0.0,
                month_jpy: 1240.0,
            },
            ..MgmtCache::default()
        });
        let conn_ja = render_at(&mut with_tok, 80, 24);
        assert!(
            conn_ja.contains("組織「Example Org」に接続済み"),
            "{conn_ja}"
        );
        assert!(conn_ja.contains("今月 ¥1,240 (組織計)"), "{conn_ja}");
        assert!(conn_ja.contains("発行・追加"), "{conn_ja}");

        // Key list with blocked, reset date, and project cost on 80x24 / 140x36 / 60x18 (JA & EN).
        let pj = "00000000-0000-4000-8000-000000000011";
        let st = State {
            keys: vec![
                SavedKey {
                    id: "k1".into(),
                    label: "dev-key".into(),
                    remote_key_id: Some("rk-1".into()),
                    project_id: Some(pj.into()),
                },
                SavedKey {
                    id: "k2".into(),
                    label: "paused-key".into(),
                    remote_key_id: None,
                    project_id: None,
                },
                SavedKey {
                    id: "k3".into(),
                    label: "exhausted-key".into(),
                    remote_key_id: None,
                    project_id: None,
                },
            ],
            last: Some("k1".into()),
            mgmt: Some(MgmtMeta {
                account_id: "00000000-0000-4000-8000-000000000001".into(),
                display_name: "Example Org".into(),
            }),
            ..State::default()
        };
        let mut app = App::new(true, Theme::light(), st);
        app.infos.insert(
            "k1".into(),
            Some(Ok(KeyInfo {
                label: "dev-key".into(),
                limit: Some(5000.0),
                limit_remaining: Some(3750.0),
                usage: Some(1250.0),
                expires_at: Some("2027-03-31T00:00:00Z".into()),
                ..KeyInfo::default()
            })),
        );
        app.infos.insert(
            "k2".into(),
            Some(Ok(KeyInfo {
                label: "paused-key".into(),
                limit: Some(5000.0),
                limit_remaining: Some(4000.0),
                usage: Some(1000.0),
                expires_at: Some("2027-06-01T00:00:00Z".into()),
                ..KeyInfo::default()
            })),
        );
        app.infos.insert(
            "k3".into(),
            Some(Ok(KeyInfo {
                label: "exhausted-key".into(),
                limit: Some(5000.0),
                limit_remaining: Some(0.0),
                usage: Some(5000.0),
                expires_at: Some("2027-06-01T00:00:00Z".into()),
                ..KeyInfo::default()
            })),
        );
        let mut pj_costs = HashMap::new();
        pj_costs.insert(
            pj.to_string(),
            store::CostTotals {
                today_jpy: 85.0,
                month_jpy: 1240.0,
            },
        );
        app.mgmt_cache = Some(MgmtCache {
            account_id: "00000000-0000-4000-8000-000000000001".into(),
            display_name: "Example Org".into(),
            keys: vec![
                MgmtKeyMeta {
                    key_id: "rk-1".into(),
                    project_id: pj.into(),
                    key_alias: "dev-key".into(),
                    blocked: false,
                    next_budget_reset_at: Some("2027-01-01T00:00:00Z".into()),
                    ..MgmtKeyMeta::default()
                },
                MgmtKeyMeta {
                    key_id: "rk-2".into(),
                    project_id: pj.into(),
                    key_alias: "paused-key".into(),
                    blocked: true,
                    ..MgmtKeyMeta::default()
                },
                MgmtKeyMeta {
                    key_id: "rk-3".into(),
                    project_id: pj.into(),
                    key_alias: "exhausted-key".into(),
                    blocked: false,
                    next_budget_reset_at: Some("2027-01-01T00:00:00Z".into()),
                    ..MgmtKeyMeta::default()
                },
            ],
            org_cost: store::CostTotals {
                today_jpy: 120.0,
                month_jpy: 3450.0,
            },
            project_costs: pj_costs,
            ..MgmtCache::default()
        });

        let out80 = render_at(&mut app, 80, 24);
        assert!(out80.contains("今日 ¥120 · 今月 ¥3,450"), "{out80}");
        assert!(out80.contains("残 ¥3,750 (1/1↻)"), "{out80}");
        assert!(out80.contains("停止中"), "{out80}");
        assert!(out80.contains("上限到達 (1/1↻)"), "{out80}");

        let out140 = render_at(&mut app, 140, 36);
        assert!(out140.contains("選択PJ 今月 ¥1,240"), "{out140}");
        assert!(
            out140.contains("残 ¥3,750 (¥1,250 / ¥5,000 · 1/1↻)"),
            "{out140}"
        );
        assert!(
            out140.contains("上限到達 (次回リセット 2027-01-01)"),
            "{out140}"
        );

        // Narrow 60x18 fits compact org line.
        let out60 = render_at(&mut app, 60, 18);
        assert!(out60.contains("今日¥120 / 今月¥3,450"), "{out60}");

        // Selecting blocked key and pressing Enter triggers launch risk confirmation.
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        let warn_blocked = render_at(&mut app, 140, 36);
        assert!(
            warn_blocked.contains("コンソールで停止中"),
            "{warn_blocked}"
        );
        app.on_key(key(KeyCode::Esc));

        // Selecting exhausted key shows next reset date in confirmation.
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        let warn_ex = render_at(&mut app, 140, 36);
        assert!(warn_ex.contains("次回リセット 2027-01-01"), "{warn_ex}");
        app.on_key(key(KeyCode::Esc));

        // 401 management token error switches only org bar while key list remains functional.
        app.mgmt_error = Some(GatewayError::Auth(401));
        let out_err = render_at(&mut app, 80, 24);
        assert!(out_err.contains("管理トークン期限切れ (401"), "{out_err}");
        assert!(out_err.contains("dev-key"), "{out_err}");

        // EN 80x24 check.
        app.ja = false;
        app.mgmt_error = None;
        let out80_en = render_at(&mut app, 80, 24);
        assert!(out80_en.contains("Today ¥120 · Month ¥3,450"), "{out80_en}");
        assert!(out80_en.contains("blocked"), "{out80_en}");
        assert!(out80_en.contains("limit reached (1/1↻)"), "{out80_en}");
    }

    #[test]
    fn mgmt_token_modal_and_issue_wizard_recovery_flow() {
        let mut app = App::new(true, Theme::dark(), State::default());
        app.on_key(key(KeyCode::Char('t')));
        let modal = render_at(&mut app, 80, 24);
        assert!(
            modal.contains("マネジメントトークンを設定 (任意)"),
            "{modal}"
        );
        assert!(modal.contains("オーナー全権限"), "{modal}");

        // Pasting an sk- API key gives immediate local guidance without calling API.
        app.on_paste("sk-wrong-key-12345");
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        let err_sk = render_at(&mut app, 80, 24);
        assert!(err_sk.contains("API キーのようです"), "{err_sk}");

        // Ctrl+U clears, paste valid mgmt token, Enter triggers StartMgmtCheck.
        app.on_key(ctrl('u'));
        app.on_paste("mgmt_00000000-0000-4000-8000-000000000001_g1_dummysecret1234");
        let Action::StartMgmtCheck {
            check_id,
            account_id,
            ..
        } = app.on_key(key(KeyCode::Enter))
        else {
            panic!("expected StartMgmtCheck");
        };
        assert_eq!(account_id, "00000000-0000-4000-8000-000000000001");
        app.on_mgmt_checked(
            check_id,
            Ok(AccountInfo {
                account_id: account_id.clone(),
                display_name: "Example Org".into(),
            }),
        );
        assert!(app.state.mgmt.is_some());

        // `t` now opens MgmtManage with `o` tokens page and inline `d` -> `y` removal.
        app.on_key(key(KeyCode::Char('t')));
        let mgmt_view = render_at(&mut app, 80, 24);
        assert!(mgmt_view.contains("Example Org"), "{mgmt_view}");
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            Action::OpenConsole { tokens_page: true }
        );
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.on_key(ctrl('y')), Action::None);
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), Action::DeleteMgmtToken);
        app.mode = Mode::Picker;

        // `a` opens AddChoice when mgmt token is set; Enter on item 0 loads projects.
        app.on_key(key(KeyCode::Char('a')));
        let choice = render_at(&mut app, 80, 24);
        assert!(choice.contains("新しく API キーを発行する"), "{choice}");
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::LoadProjects);

        // 2 projects -> SelectProject -> Form -> custom expiry -> Confirm -> Provisioning + recovery.
        app.on_projects_loaded(Ok(vec![
            MgmtProject {
                project_id: "00000000-0000-4000-8000-000000000011".into(),
                display_name: "default-project".into(),
                key_count: Some(2),
            },
            MgmtProject {
                project_id: "00000000-0000-4000-8000-000000000022".into(),
                display_name: "sandbox".into(),
                key_count: Some(0),
            },
        ]));
        let step1 = render_at(&mut app, 80, 24);
        assert!(step1.contains("1/3: プロジェクトを選択"), "{step1}");
        app.on_key(key(KeyCode::Enter));
        let step2 = render_at(&mut app, 80, 24);
        assert!(step2.contains("2/3: 名前と有効期限"), "{step2}");
        assert!(step2.contains("[ 30日 ]"), "{step2}");
        let step2_narrow = render_at(&mut app, 60, 18);
        assert!(step2_narrow.contains("lolipoper-"), "{step2_narrow}");
        assert!(step2_narrow.contains("[ 30日 ]"), "{step2_narrow}");
        let step2_tight = render_at(&mut app, 50, 18);
        assert!(step2_tight.contains("← [ 30日 ] →"), "{step2_tight}");
        app.on_key(key(KeyCode::Enter));
        let step3 = render_at(&mut app, 80, 24);
        assert!(step3.contains("3/3: 内容を確認"), "{step3}");
        assert!(step3.contains("default-project"), "{step3}");

        let Action::StartIssueCreate(req1) = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected StartIssueCreate");
        };
        assert!(!req1.recovery);

        // Simulate timeout -> recovery screen -> `r` sends recovery: true with IDENTICAL UUIDs.
        if let Mode::IssueKey(IssueWizard::Provisioning { stage, .. }) = &mut app.mode {
            *stage = ProvisionStage::CreateTimedOut {
                error: "timeout".into(),
            };
        }
        let rec_view = render_at(&mut app, 80, 24);
        assert!(rec_view.contains("同じ操作 ID"), "{rec_view}");
        let Action::StartIssueCreate(req2) = app.on_key(key(KeyCode::Char('r'))) else {
            panic!("expected recovery StartIssueCreate");
        };
        assert_eq!(req2.operation_id, req1.operation_id);
        assert_eq!(req2.attempt_id, req1.attempt_id);
        assert!(req2.recovery);
    }
}
