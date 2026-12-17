//! Single-screen launcher TUI + shared rendering/terminal helpers.

use crate::browser;
use crate::gateway::{self, BudgetState, ExpiryState, GatewayError, KeyInfo};
use crate::launch;
use crate::mgmt::{self, AccountInfo, CreateKeyReq, IssuedKey};
use crate::store::{self, MgmtCache, MgmtKeyMeta, MgmtProject, SavedKey, State};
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
    let Some(expiry) = &info.expires_at else {
        return (
            if ja { "無期限" } else { "no expiry" }.into(),
            theme.text_muted,
        );
    };
    let date = gateway::jst_date(expiry).map_or_else(
        || expiry.get(..10).unwrap_or(expiry).into(),
        |date| date.to_string(),
    );
    match info.expiry_state() {
        ExpiryState::Expired => {
            let label = if with_expired_label {
                let status = if ja { "期限切れ" } else { "expired" };
                format!("{status} ({date})")
            } else {
                date
            };
            (label, theme.status_error.add_modifier(Modifier::BOLD))
        }
        ExpiryState::Soon => (date, theme.status_warn),
        _ => (date, theme.text_muted),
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
    match s.strip_prefix("mgmt_") {
        Some(rest) => format!("mgmt_{}", mask(rest)),
        None => mask(s),
    }
}

const EXPIRY_PRESETS: [u32; 6] = [1, 7, 30, 90, 180, 365];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueFormFocus {
    Alias,
    Expiry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStep {
    Create,
    Confirm,
    Save,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueRetry {
    Recover,
    Confirm,
    Save,
}

#[derive(Debug, PartialEq)]
pub struct IssueFailure {
    message: String,
    retry: Option<IssueRetry>,
}

#[derive(Debug, PartialEq)]
pub enum IssueWizard {
    LoadingProjects {
        started: Instant,
        error: Option<String>,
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
        confirming: bool,
        focus: IssueFormFocus,
        error: Option<String>,
    },
    Provisioning {
        req: CreateKeyReq,
        project_name: String,
        issued: Option<IssuedKey>,
        failure: Option<IssueFailure>,
        step: IssueStep,
        started: Instant,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmTarget {
    Delete(String),
    DeleteMgmtToken,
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
    MgmtInput {
        input: SecretString,
        error: Option<String>,
        checking: Option<Instant>,
        check_id: u64,
        replacing: bool,
    },
    MgmtManage,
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
    Provision(CreateKeyReq, Option<IssuedKey>),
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
    mgmt_gen: u64,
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
            mgmt_gen: 0,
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
                IssueWizard::LoadingProjects { error: None, .. }
                    | IssueWizard::Provisioning { failure: None, .. }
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
        });
        Action::LoadProjects
    }

    fn default_issue_form(projects: Vec<MgmtProject>, project_idx: usize) -> IssueWizard {
        IssueWizard::Form {
            projects,
            project_idx,
            alias: format!("lolipoper-{}", mgmt::jst_today_compact(store::now_unix())),
            expiry_idx: 2, // 30 days
            confirming: false,
            focus: IssueFormFocus::Alias,
            error: None,
        }
    }

    pub fn on_paste(&mut self, s: &str) {
        let clean = SecretString::new(s.chars().filter(|c| !c.is_control()).collect());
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
                focus: IssueFormFocus::Alias,
                error,
                confirming: false,
                ..
            }) => {
                alias.extend(
                    clean
                        .chars()
                        .take(128usize.saturating_sub(alias.chars().count())),
                );
                *error = None;
            }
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
                            self.open_add();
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
                    KeyCode::Char('a') => self.open_add(),
                    KeyCode::Char('n') if self.state.mgmt.is_some() => {
                        return self.open_issue_wizard();
                    }
                    KeyCode::Char('o') => return Action::OpenConsole { tokens_page: false },
                    KeyCode::Char('t') => {
                        if self.state.mgmt.is_some() {
                            self.mode = Mode::MgmtManage;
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
            Mode::Add { .. } | Mode::MgmtInput { .. } => {
                return self.on_secret_key(k);
            }
            Mode::MgmtManage => match k.code {
                KeyCode::Char('r') => self.open_mgmt_input(true),
                KeyCode::Char('d') => {
                    self.mode = Mode::Confirm {
                        msg: self
                            .s(
                                "管理トークンを削除しますか？",
                                "Remove the saved management token?",
                            )
                            .into(),
                        is_danger: true,
                        target: ConfirmTarget::DeleteMgmtToken,
                    }
                }
                KeyCode::Char('o') => return Action::OpenConsole { tokens_page: true },
                KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Picker,
                _ => {}
            },
            Mode::IssueKey(_) => {
                return self.on_key_issue_wizard(k, plain);
            }
            Mode::Confirm { target, .. } => {
                let target = target.clone();
                self.mode = if target == ConfirmTarget::DeleteMgmtToken {
                    Mode::MgmtManage
                } else {
                    Mode::Picker
                };
                if plain && matches!(k.code, KeyCode::Char('y' | 'Y')) {
                    return match target {
                        ConfirmTarget::Delete(id) => Action::Delete(id),
                        ConfirmTarget::DeleteMgmtToken => Action::DeleteMgmtToken,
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

    fn on_secret_key(&mut self, k: KeyEvent) -> Action {
        let (management, replacing) = match self.mode {
            Mode::MgmtInput { replacing, .. } => (true, replacing),
            _ => (false, false),
        };
        let (Mode::Add {
            input,
            error,
            checking,
            check_id,
        }
        | Mode::MgmtInput {
            input,
            error,
            checking,
            check_id,
            ..
        }) = &mut self.mode
        else {
            return Action::None;
        };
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
                }
                KeyCode::Char('o') => {
                    return Action::OpenConsole {
                        tokens_page: replacing,
                    };
                }
                _ => {}
            }
            return Action::None;
        }
        match k.code {
            KeyCode::Esc => {
                self.mode = if replacing {
                    Mode::MgmtManage
                } else {
                    Mode::Picker
                }
            }
            KeyCode::Backspace => {
                input.pop();
                *error = None;
            }
            KeyCode::Enter if !input.trim().is_empty() => {
                let secret = SecretString::new(input.trim().to_owned());
                let id = self.next_id;
                let action = if management {
                    match mgmt::parse_mgmt_account_id(&secret) {
                        Ok(account_id) => Action::StartMgmtCheck {
                            check_id: id,
                            account_id,
                            token: secret,
                        },
                        Err(e) => {
                            *error = Some(e.localized(self.ja).into());
                            return Action::None;
                        }
                    }
                } else {
                    Action::StartCheck {
                        check_id: id,
                        secret,
                    }
                };
                self.next_id += 1;
                *check_id = id;
                *checking = Some(Instant::now());
                *error = None;
                return action;
            }
            KeyCode::Char(c) if !c.is_control() => {
                input.push(c);
                *error = None;
            }
            _ => {}
        }
        Action::None
    }

    fn on_key_issue_wizard(&mut self, k: KeyEvent, plain: bool) -> Action {
        let Mode::IssueKey(wiz) = &mut self.mode else {
            return Action::None;
        };
        match wiz {
            IssueWizard::LoadingProjects { error, .. } => match k.code {
                KeyCode::Esc => self.mode = Mode::Picker,
                KeyCode::Char('o') if error.is_some() => {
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
                confirming: true, ..
            } => match k.code {
                KeyCode::Esc => {
                    if let IssueWizard::Form { confirming, .. } = wiz {
                        *confirming = false;
                    }
                }
                KeyCode::Enter => return self.start_issue_provisioning(),
                KeyCode::Char('y' | 'Y') if plain => return self.start_issue_provisioning(),
                _ => {}
            },
            IssueWizard::Form {
                projects,
                project_idx,
                alias,
                expiry_idx,
                focus,
                error,
                confirming,
            } => match k.code {
                KeyCode::Esc if projects.len() >= 2 => {
                    let mut list = ListState::default();
                    list.select(Some(*project_idx));
                    *wiz = IssueWizard::SelectProject {
                        projects: std::mem::take(projects),
                        list,
                    };
                }
                KeyCode::Esc => self.mode = Mode::Picker,
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                    *focus = match focus {
                        IssueFormFocus::Alias => IssueFormFocus::Expiry,
                        IssueFormFocus::Expiry => IssueFormFocus::Alias,
                    };
                }
                KeyCode::Left => *expiry_idx = expiry_idx.saturating_sub(1),
                KeyCode::Right => *expiry_idx = (*expiry_idx + 1).min(EXPIRY_PRESETS.len() - 1),
                KeyCode::Char('h') if *focus == IssueFormFocus::Expiry => {
                    *expiry_idx = expiry_idx.saturating_sub(1);
                }
                KeyCode::Char('l') if *focus == IssueFormFocus::Expiry => {
                    *expiry_idx = (*expiry_idx + 1).min(EXPIRY_PRESETS.len() - 1);
                }
                KeyCode::Backspace if *focus == IssueFormFocus::Alias => {
                    alias.pop();
                    *error = None;
                }
                KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    if *focus == IssueFormFocus::Alias {
                        alias.clear();
                        *error = None;
                    }
                }
                KeyCode::Char(c) if plain && !c.is_control() && *focus == IssueFormFocus::Alias => {
                    if alias.chars().count() < 128 {
                        alias.push(c);
                        *error = None;
                    }
                }
                KeyCode::Enter => {
                    if alias.trim().is_empty() {
                        *error = Some(
                            if self.ja {
                                "キー名を入力してください。"
                            } else {
                                "Enter a key name."
                            }
                            .into(),
                        );
                        *focus = IssueFormFocus::Alias;
                    } else {
                        *confirming = true;
                    }
                }
                _ => {}
            },
            IssueWizard::Provisioning {
                req,
                issued,
                failure,
                step,
                started,
                ..
            } => {
                let Some(err) = failure else {
                    return Action::None;
                };
                match k.code {
                    KeyCode::Esc => self.mode = Mode::Picker,
                    KeyCode::Char('r') => match err.retry {
                        Some(IssueRetry::Save) => return Action::RetryIssueSave,
                        Some(retry) => {
                            req.recovery = retry == IssueRetry::Recover;
                            *step = if req.recovery {
                                IssueStep::Create
                            } else {
                                IssueStep::Confirm
                            };
                            *failure = None;
                            *started = Instant::now();
                            return Action::Provision(req.clone(), issued.take());
                        }
                        None => {}
                    },
                    _ => {}
                }
            }
        }
        Action::None
    }

    fn start_issue_provisioning(&mut self) -> Action {
        let Mode::IssueKey(IssueWizard::Form {
            projects,
            project_idx,
            alias,
            expiry_idx,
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
        let req = CreateKeyReq {
            project_id: proj.project_id.clone(),
            key_alias: alias.trim().to_owned(),
            expires_in_days: EXPIRY_PRESETS[*expiry_idx],
            operation_id: op_id,
            attempt_id: att_id,
            recovery: false,
        };
        self.mode = Mode::IssueKey(IssueWizard::Provisioning {
            req: req.clone(),
            project_name: proj.display_name.clone(),
            issued: None,
            failure: None,
            step: IssueStep::Create,
            started: Instant::now(),
        });
        Action::Provision(req, None)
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
                    error: Some(
                        self.s(
                            "プロジェクトがありません。o でコンソールを開いて作成してください。",
                            "No projects found. Press o to open the console and create one.",
                        )
                        .into(),
                    ),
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
                });
            }
        }
    }

    fn check_pending(&self, cid: u64) -> bool {
        matches!(self.mode,
            Mode::Add { check_id, checking: Some(_), .. }
            | Mode::MgmtInput { check_id, checking: Some(_), .. }
            if check_id == cid
        )
    }

    fn show_check_error(&mut self, cid: u64, message: String) {
        if let Mode::Add {
            error,
            checking,
            check_id,
            ..
        }
        | Mode::MgmtInput {
            error,
            checking,
            check_id,
            ..
        } = &mut self.mode
            && *check_id == cid
        {
            *error = Some(message);
            *checking = None;
            *check_id = 0;
        }
    }

    pub fn on_mgmt_checked(&mut self, cid: u64, res: std::result::Result<AccountInfo, String>) {
        if !self.check_pending(cid) {
            return;
        }
        match res {
            Ok(acct) => {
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
            Err(e) => self.show_check_error(cid, e),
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
                    (true, Some(d)) => {
                        format!("上限に達しました (次回 {d})。そのまま起動しますか？")
                    }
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
        if !self.check_pending(cid) {
            return;
        }
        match res {
            Ok((id, info)) => {
                self.table
                    .select(self.state.keys.iter().position(|k| k.id == id));
                self.infos.insert(id, Some(Ok(info)));
                self.mode = Mode::Picker;
            }
            Err(e) => self.show_check_error(cid, e),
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
                        let mut txt = self.s("上限到達", "limit reached").to_owned();
                        if wide_cols && let Some(date) = reset_ymd {
                            let resets = self.s("次回リセット", "resets");
                            txt.push_str(&format!(" ({resets} {date})"));
                        } else if !wide_cols && let Some(short) = reset_short {
                            txt.push_str(&format!(" ({short}↻)"));
                        }
                        (txt, self.theme.status_error)
                    }
                    BudgetState::Low | BudgetState::Ok => {
                        let low = i.budget_state() == BudgetState::Low;
                        let (lim, rem) = (i.limit.unwrap_or(0.0), i.remaining().unwrap_or(0.0));
                        let rem = yen(rem);
                        let mut s = if self.ja {
                            format!("残 {rem}")
                        } else {
                            format!("{rem} left")
                        };
                        if !compact {
                            let spent = format!("{} / {}", yen(usage), yen(lim));
                            let detail = match reset_short {
                                Some(short) if wide_cols => format!("{spent} · {short}↻"),
                                Some(short) => format!("{short}↻"),
                                None => spent,
                            };
                            s.push_str(&format!(" ({detail})"));
                        }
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
        let prefix = self.s("組織: ", "Org: ");
        let (summary, style) = if let Some(code) = self.mgmt_auth_error() {
            let status = if code == 403 {
                self.s(
                    "✗ オーナー権限なし (403 · t で確認/削除)",
                    "✗ No owner permission (403 · t to check/remove)",
                )
            } else {
                self.s(
                    "✗ 管理トークン期限切れ (401 · t で更新/削除)",
                    "✗ Management token expired (401 · t to update/remove)",
                )
            };
            (status.into(), self.theme.status_error)
        } else if self
            .mgmt_cache
            .as_ref()
            .is_some_and(|cache| cache.rate_limited && cache.org_cost.is_none())
            || matches!(self.mgmt_error, Some(GatewayError::RateLimited(_)))
        {
            (
                self.s("レート制限中 (r で再取得)", "Rate limited (r to retry)")
                    .into(),
                self.theme.status_warn,
            )
        } else if let Some(cache) = &self.mgmt_cache
            && let Some(cost) = &cache.org_cost
        {
            let (today, month) = (yen(cost.today_jpy), yen(cost.month_jpy));
            let mut summary = if self.ja {
                format!("今日 {today} · 今月 {month}")
            } else {
                format!("Today {today} · Month {month}")
            };
            if cache.rate_limited {
                summary.push_str(self.s(" (制限中)", " (rate limited)"));
            } else {
                if width >= 68 {
                    summary.push_str(self.s(" (組織計)", " (org total)"));
                }
                if width >= 86
                    && let Some(project) =
                        self.selected().and_then(|key| self.matched_mgmt_key(key))
                {
                    let label = self.s("選択PJ 今月", "Selected PJ");
                    let cost = cache
                        .project_costs
                        .get(&project.project_id)
                        .map_or(0.0, |c| c.month_jpy);
                    summary.push_str(&format!(" · {label} {}", yen(cost)));
                }
            }
            (
                summary,
                if cache.rate_limited {
                    self.theme.text_muted
                } else {
                    self.theme.text_primary
                },
            )
        } else if self.mgmt_loading {
            let spin = SPINNER[self.tick % SPINNER.len()];
            (
                format!("{spin} {}", self.s("取得中…", "loading…")),
                self.theme.text_muted,
            )
        } else if self.mgmt_error.is_some() || self.mgmt_cache.is_some() {
            (
                self.s(
                    "管理情報を取得できませんでした (r で再試行)",
                    "Could not fetch org info (r to retry)",
                )
                .into(),
                self.theme.status_warn,
            )
        } else {
            (String::new(), self.theme.text_primary)
        };
        let gap = if summary.is_empty() { "" } else { "   " };
        let org_width = width.saturating_sub(prefix.width() + summary.width() + gap.len());
        Some(Line::from(vec![
            Span::styled(prefix, self.theme.text_muted),
            Span::styled(truncate_width(&org, org_width), self.theme.text_primary),
            Span::raw(gap),
            Span::styled(summary, style),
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
                Some((msg, _, _, _)) => msg
                    .lines()
                    .map(|line| line.width().div_ceil(area.width as usize).max(1))
                    .sum::<usize>()
                    .min(3) as u16,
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
            (false, true) => self.s("AIゲートウェイ ランチャー", "AI Gateway launcher"),
            (false, false) => self.s(
                "ロリポップ！AIゲートウェイ ランチャー",
                "Lolipop! AI Gateway launcher",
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
                        "herdr 内で claude / codex / pi / dsh が自動接続 · 既存設定は変更しません",
                        "Auto-routes claude / codex / pi / dsh in herdr · Existing configs untouched",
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
                ConfirmTarget::LaunchRisk(_)
                | ConfirmTarget::StopSession
                | ConfirmTarget::DeleteMgmtToken => truncate_width(msg, text_w),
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
        match &mut self.mode {
            Mode::Add { .. } | Mode::MgmtInput { .. } => {
                prep_modal(f);
                self.render_secret_modal(f, modal_area);
            }
            Mode::MgmtManage => {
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
        if !has_confirm && let Some((msg, is_err, _, _)) = &self.toast {
            let st = if *is_err {
                self.theme.status_warn
            } else {
                self.theme.status_ok
            };
            f.render_widget(
                Paragraph::new(msg.as_str())
                    .style(st)
                    .wrap(Wrap { trim: true }),
                alert,
            );
        }
    }

    fn render_empty_card(&self, f: &mut Frame, body: Rect) {
        let card = theme::centered_rect(body, 64, 13);
        let cw = card.width.saturating_sub(6) as usize;
        let connected = self.state.mgmt.is_some();
        let mut lines = vec![
            Line::styled(
                self.s(
                    "保存済みの API キーがありません。",
                    "No saved API keys yet.",
                ),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
            Line::from(""),
        ];
        if connected {
            lines.push(Line::styled(
                self.s(
                    "この画面から API キーを発行して開始できます。",
                    "Issue a new API key directly from here to get started.",
                ),
                self.theme.text_primary,
            ));
        } else {
            lines.push(Line::styled(
                self.s(
                    "コンソールで API キーを作成し、Enter または a で貼り付けます。",
                    "Create an API key in the console, then press Enter or a to paste it.",
                ),
                self.theme.text_primary,
            ));
        }
        let mut actions = vec![
            ("o", self.s("コンソールを開く", "Open console")),
            ("Enter / a", self.s("貼付", "Paste key")),
        ];
        if connected {
            actions.insert(0, ("n", self.s("API キーを発行", "Issue API key")));
        }
        lines.extend([
            Line::from(""),
            self.theme.keycap_footer(&actions, cw),
            Line::from(""),
            Line::styled(
                if connected {
                    self.s(
                        "t で管理トークンを確認・変更・削除",
                        "Press t to view, replace, or remove the management token",
                    )
                } else {
                    self.s(
                        "任意: t で管理トークンを設定すると直接キー発行もできます",
                        "Optional: press t to add a management token to issue keys",
                    )
                },
                self.theme.text_muted,
            ),
        ]);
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
        if let Mode::IssueKey(IssueWizard::Provisioning { failure: None, .. }) = &self.mode {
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
                        ConfirmTarget::Delete(_) | ConfirmTarget::DeleteMgmtToken => {
                            self.s("削除を実行", "confirm delete")
                        }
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
            Mode::MgmtManage => vec![
                ("r", self.s("差し替え", "replace")),
                ("d", self.s("削除", "remove")),
                ("o", self.s("コンソールで管理", "manage in console")),
                ("Esc", self.s("閉じる", "close")),
            ],
            Mode::IssueKey(wiz) => match wiz {
                IssueWizard::LoadingProjects { error, .. } => {
                    let mut v = Vec::new();
                    if error.is_some() {
                        v.push(("r", self.s("再試行", "retry")));
                    }
                    if error.is_some() {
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
                IssueWizard::Form {
                    confirming: false, ..
                } => vec![
                    ("Enter", self.s("次へ", "next")),
                    ("Tab", self.s("項目移動", "next field")),
                    ("←→", self.s("期限選択", "expiry")),
                    ("Ctrl+U", self.s("消去", "clear")),
                    ("Esc", self.s("戻る", "back")),
                ],
                IssueWizard::Form {
                    confirming: true, ..
                } => vec![
                    ("Enter / y", self.s("発行して保存", "issue & save")),
                    ("Esc", self.s("入力へ戻る", "back to edit")),
                ],
                IssueWizard::Provisioning { failure, .. } => {
                    let mut pairs = Vec::new();
                    if let Some(retry) = failure.as_ref().and_then(|err| err.retry) {
                        let label = match retry {
                            IssueRetry::Recover => self.s("発行結果を再確認", "recover issuance"),
                            IssueRetry::Confirm => self.s("有効化を再試行", "retry activation"),
                            IssueRetry::Save => self.s("再保存", "retry save"),
                        };
                        pairs.push(("r", label));
                    }
                    pairs.push(("Esc", self.s("戻る", "back")));
                    pairs
                }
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
            Mode::Picker => {
                let empty = self.state.keys.is_empty();
                let mut pairs = if empty {
                    vec![("Enter / a", self.s("貼付", "paste"))]
                } else {
                    vec![
                        (
                            "Enter",
                            if self.session_running {
                                self.s("再接続", "resume")
                            } else {
                                self.s("起動", "launch")
                            },
                        ),
                        ("a", self.s("追加", "add")),
                    ]
                };
                if has_mgmt {
                    pairs.push(("n", self.s("発行", "issue")));
                }
                if !empty {
                    pairs.push(("d", self.s("削除", "del")));
                }
                if self.session_running {
                    pairs.push(("s", self.s("停止", "stop")));
                }
                pairs.extend([
                    ("o", self.s("開く", "web")),
                    ("t", self.s("管理", "mgmt")),
                    ("?", self.s("詳細", "help")),
                    ("r", self.s("更新", "refresh")),
                    ("q", self.s("終了", "quit")),
                ]);
                pairs
            }
        };
        f.render_widget(Paragraph::new(self.theme.keycap_footer(&pairs, w)), foot);
    }

    fn render_input(
        theme: &Theme,
        f: &mut Frame,
        input_a: Rect,
        masked: &str,
        placeholder: &str,
        focused: bool,
    ) {
        if input_a.height == 1 {
            f.render_widget(Paragraph::new(Line::styled(masked, theme.surface)), input_a);
            if focused && input_a.width > 0 {
                f.set_cursor_position((
                    input_a.x + (masked.width() as u16).min(input_a.width - 1),
                    input_a.y,
                ));
            }
            return;
        }
        let field_block = theme.input_block(focused);
        let field_inner = field_block.inner(input_a);
        let shown = if masked.is_empty() && focused {
            Line::styled(placeholder, theme.text_muted)
        } else {
            Line::styled(masked, theme.text_primary)
        };
        f.render_widget(Paragraph::new(shown).block(field_block), input_a);
        if focused && field_inner.width > 0 && field_inner.height > 0 {
            let cx =
                field_inner.x + (masked.width() as u16).min(field_inner.width.saturating_sub(1));
            f.set_cursor_position((cx, field_inner.y));
        }
    }

    fn render_secret_modal(&self, f: &mut Frame, area: Rect) {
        let management = matches!(self.mode, Mode::MgmtInput { .. });
        let (Mode::Add {
            input,
            error,
            checking,
            ..
        }
        | Mode::MgmtInput {
            input,
            error,
            checking,
            ..
        }) = &self.mode
        else {
            return;
        };
        let primary = self.theme.text_primary;
        let muted = self.theme.text_muted;
        let desc = if management {
            vec![
                Line::styled(
                    self.s(
                        "設定は任意です。費用表示・停止中警告・キー発行を追加できます。",
                        "Optional. Enables cost summaries, blocked warnings and key issuance.",
                    ),
                    primary.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    self.s(
                        "オーナー全権限のため、期限付き (例: 30日) を推奨します。",
                        "Full owner access. A short expiry (e.g. 30 days) is recommended.",
                    ),
                    self.theme.status_warn,
                ),
                Line::styled(
                    self.s(
                        "用途は読み取りとキー発行のみです。",
                        "Used to read account data and issue keys.",
                    ),
                    muted,
                ),
                Line::styled(
                    format!(
                        "{}: {}",
                        self.s("保存先", "Storage"),
                        self.mgmt_storage_label()
                    ),
                    muted,
                ),
            ]
        } else {
            vec![
                Line::styled(
                    self.s(
                        "コンソール (https://ai-gateway.lolipop.jp) のキーを貼付",
                        "Paste a key from the console (https://ai-gateway.lolipop.jp)",
                    ),
                    primary,
                ),
                Line::styled(
                    self.s(
                        "キー名はコンソールから自動取得されます。",
                        "The key name is fetched automatically from the console.",
                    ),
                    muted,
                ),
            ]
        };
        let (width, title, masked, placeholder) = if management {
            (
                72,
                self.s(
                    " マネジメントトークンを設定 (任意) ",
                    " Set Management Token (Optional) ",
                ),
                mask_mgmt(input),
                self.s("mgmt_... トークンを貼り付け...", "Paste mgmt_... token..."),
            )
        } else {
            (
                64,
                self.s(" API キーを追加 ", " Add API key "),
                mask(input),
                self.s("キーを貼り付け...", "Paste API key..."),
            )
        };
        let compact = area.width < width + 2 || area.height <= 16;
        let inner = self.theme.open_modal(
            f,
            area,
            width,
            if management { 16 } else { 12 },
            title,
            compact,
        );
        let desc_h = desc
            .iter()
            .map(|line| line.width().div_ceil((inner.width as usize).max(1)))
            .sum::<usize>();
        let [desc_a, input_a, status_a] = Layout::vertical([
            Constraint::Length((desc_h as u16).min(inner.height.saturating_sub(4))),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .areas(inner);
        f.render_widget(Paragraph::new(desc).wrap(Wrap { trim: true }), desc_a);
        Self::render_input(
            &self.theme,
            f,
            input_a,
            &masked,
            placeholder,
            checking.is_none(),
        );
        if let Some(started) = checking {
            let spin = SPINNER[self.tick % SPINNER.len()];
            let secs = started.elapsed().as_secs();
            let status = self.s("確認中…", "Verifying…");
            let msg = if started.elapsed() >= Duration::from_millis(150) {
                format!("{spin} {status} ({secs}s)")
            } else {
                status.into()
            };
            f.render_widget(
                Paragraph::new(Line::styled(msg, self.theme.accent_brand)),
                status_a,
            );
        } else if let Some(err) = error {
            f.render_widget(
                Paragraph::new(Line::styled(err.as_str(), self.theme.status_error))
                    .wrap(Wrap { trim: true }),
                status_a,
            );
        }
    }

    fn mgmt_storage_label(&self) -> &'static str {
        if cfg!(target_os = "macos") {
            self.s("macOS キーチェーン", "macOS Keychain")
        } else {
            "~/.config/lolipoper/keys/mgmt-token (0600)"
        }
    }

    fn render_mgmt_manage_modal(&self, f: &mut Frame, area: Rect) {
        let Some(meta) = &self.state.mgmt else {
            return;
        };
        let inner = self.theme.open_modal(
            f,
            area,
            64,
            10,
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
        let lines = vec![
            self.theme.kv_line(
                self.s("組織", "Org"),
                11,
                &org_val,
                self.theme.text_primary.add_modifier(Modifier::BOLD),
                iw,
            ),
            self.theme
                .kv_line(self.s("状態", "Status"), 11, st_text, st_style, iw),
            self.theme.kv_line(
                self.s("保存先", "Storage"),
                11,
                self.mgmt_storage_label(),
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
        ];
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
            IssueWizard::LoadingProjects { started, error } => {
                let inner = theme.open_modal(
                    f,
                    area,
                    60,
                    9,
                    s(" API キーを発行 ", " Issue API Key "),
                    area.width < 64,
                );
                let lines = if let Some(err) = error {
                    vec![
                        Line::styled(err.clone(), theme.status_error),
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
                focus,
                error,
                confirming: false,
            } => {
                let modal_h = 12 + u16::from(error.is_some());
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
                let compact_form = inner.height < 8 + u16::from(error.is_some());
                let proj_h = if compact_form { 1 } else { 2 };
                let alias_h = if compact_form { 1 } else { 3 };
                let [proj_a, lbl_a, alias_a, exp_lbl_a, chips_a, err_a] = Layout::vertical([
                    Constraint::Length(proj_h),
                    Constraint::Length(1),
                    Constraint::Length(alias_h),
                    Constraint::Length(1),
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
                Self::render_input(
                    &theme,
                    f,
                    alias_a,
                    alias,
                    "",
                    *focus == IssueFormFocus::Alias,
                );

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

                if let Some(err) = error {
                    f.render_widget(
                        Paragraph::new(Line::styled(format!("✗ {err}"), theme.status_error)),
                        err_a,
                    );
                }
            }
            IssueWizard::Form {
                projects,
                project_idx,
                alias,
                expiry_idx,
                confirming: true,
                ..
            } => {
                let expires_in_days = EXPIRY_PRESETS[*expiry_idx];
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
                let exp_date = mgmt::jst_date_plus_days(store::now_unix(), expires_in_days);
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
                    theme.kv_line(s("組織", "Org"), 14, &org, bold, iw),
                    theme.kv_line(s("プロジェクト", "Project"), 14, proj_name, bold, iw),
                    theme.kv_line(s("キー名", "Key name"), 14, alias, bold, iw),
                    theme.kv_line(s("有効期限", "Expires"), 14, &exp_val, bold, iw),
                ];
                f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
            IssueWizard::Provisioning {
                req,
                project_name,
                issued,
                failure,
                step,
                started,
            } => {
                let (title, message, hint) = match failure {
                    None => (
                        s(" API キーを発行中 ", " Issuing API Key "),
                        format!(
                            "{} {} ({}s)",
                            SPINNER[tick % SPINNER.len()],
                            match step {
                                IssueStep::Create if req.recovery => s(
                                    "1/3 同じ操作 ID で発行結果を再確認中…",
                                    "1/3 Recovering key issuance…",
                                ),
                                IssueStep::Create => s("1/3 キーを発行中…", "1/3 Creating key…"),
                                IssueStep::Confirm => s(
                                    "2/3 発行済み · キーを有効化中…",
                                    "2/3 Key issued · activating…",
                                ),
                                IssueStep::Save =>
                                    s("3/3 有効化済み · キーを保存中…", "3/3 Key active · saving…",),
                            },
                            started.elapsed().as_secs()
                        ),
                        "",
                    ),
                    Some(err) => {
                        let (title, hint) = match err.retry {
                            Some(IssueRetry::Recover) => (
                                s(
                                    " 発行結果を確認できませんでした ",
                                    " Could Not Confirm Key Issuance ",
                                ),
                                s(
                                    "r で同じ操作 ID を使って再確認します。",
                                    "Press r to recover using the same operation ID.",
                                ),
                            ),
                            Some(IssueRetry::Confirm) => (
                                s(" キーを有効化できませんでした ", " Could Not Activate Key "),
                                s(
                                    "発行から60分以内に r で有効化を再試行できます。",
                                    "Press r to retry activation within 60 minutes of issuance.",
                                ),
                            ),
                            Some(IssueRetry::Save) => (
                                s(
                                    " 有効化済みのキーを保存できませんでした ",
                                    " Could Not Save Activated Key ",
                                ),
                                s(
                                    "保存先を確認して r で再保存。Esc で未保存のキーを破棄します。",
                                    "Check key storage, then press r to retry. Esc discards the unsaved key.",
                                ),
                            ),
                            None => (
                                s(
                                    " API キーの発行を完了できませんでした ",
                                    " Key Issuance Failed ",
                                ),
                                "",
                            ),
                        };
                        (title, err.message.clone(), hint)
                    }
                };
                let inner =
                    theme.open_modal(f, area, 72, 12, title, area.width < 74 || area.height <= 16);
                let alias = issued
                    .as_ref()
                    .map_or(req.key_alias.as_str(), |key| &key.key_alias);
                let target = format!("{}{alias} ({project_name})", s("対象: ", "Target: "));
                let mut lines = vec![
                    Line::styled(
                        truncate_width(&target, inner.width as usize),
                        theme.text_muted,
                    ),
                    Line::styled(
                        message,
                        if failure.is_some() {
                            theme.status_error
                        } else {
                            theme.accent_brand
                        },
                    ),
                ];
                if !hint.is_empty() {
                    lines.push(Line::styled(hint, theme.text_muted));
                }
                f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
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
        if (inner.height as usize) < lines.len() {
            lines.retain(|l| l.width() > 0 && l.style != self.theme.accent_brand);
        }
        // Allow room for the console URL below the modal. Prioritize the shortcut reference.
        let extra = lines.len().saturating_sub(inner.height as usize).min(3);
        if extra > 0 {
            lines.drain(1..1 + extra);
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
    MgmtSnapshot(u64, Result<Option<MgmtCache>>),
    IssueActivating(String),
    ProjectsLoaded(Instant, std::result::Result<Vec<MgmtProject>, GatewayError>),
    IssueProvisioned {
        operation_id: String,
        issued: Option<IssuedKey>,
        failure: Option<IssueFailure>,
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

fn refresh_mgmt(app: &mut App, dir: &Path, tx: &mpsc::Sender<BgMsg>, manual: bool) {
    if app.state.mgmt.is_none() {
        return;
    }
    app.mgmt_loading = true;
    app.mgmt_gen += 1;
    let generation = app.mgmt_gen;
    let (dir, tx) = (dir.to_path_buf(), tx.clone());
    std::thread::spawn(move || {
        let _ = tx.send(BgMsg::MgmtSnapshot(
            generation,
            mgmt::refresh_cache(&dir, manual),
        ));
    });
}

fn finish_issue_save(app: &mut App, dir: &Path, tx: &mpsc::Sender<BgMsg>) {
    let Mode::IssueKey(IssueWizard::Provisioning {
        req,
        issued: Some(key),
        failure,
        ..
    }) = &mut app.mode
    else {
        return;
    };
    let label = &key.key_alias;
    match app.state.add_with_meta(
        dir,
        label,
        &key.secret,
        Some(key.key_id.clone()),
        Some(req.project_id.clone()),
    ) {
        Ok(id) => {
            let toast = if app.ja {
                format!("✓ 「{label}」を発行して登録しました (Enter で起動)")
            } else {
                format!("✓ Issued & saved \"{label}\" (Enter to launch)")
            };
            app.table
                .select(app.state.keys.iter().position(|k| k.id == id));
            app.infos.insert(id.clone(), None);
            app.mode = Mode::Picker;
            app.set_toast(toast, false, false);
            spawn_key_fetches(dir, vec![id], tx.clone());
            refresh_mgmt(app, dir, tx, true);
        }
        Err(e) => {
            *failure = Some(IssueFailure {
                message: e.to_string(),
                retry: Some(IssueRetry::Save),
            })
        }
    }
}

fn provision_key(
    base: &str,
    token: std::result::Result<SecretString, GatewayError>,
    account_id: &str,
    req: CreateKeyReq,
    mut issued: Option<IssuedKey>,
    ja: bool,
    progress: &mpsc::Sender<BgMsg>,
) -> BgMsg {
    let failure = (|| {
        let token = token.map_err(|e| (e, None))?;
        if issued.is_none() {
            issued = Some(
                mgmt::create_api_key(base, &token, account_id, &req).map_err(|e| {
                    let retry = matches!(
                        e,
                        GatewayError::Network(_) | GatewayError::Http(0 | 500..=599)
                    )
                    .then_some(IssueRetry::Recover);
                    (e, retry)
                })?,
            );
        }
        let _ = progress.send(BgMsg::IssueActivating(req.operation_id.clone()));
        mgmt::confirm_api_key(
            base,
            &token,
            account_id,
            &req.project_id,
            &req.operation_id,
            &req.attempt_id,
        )
        .map_err(|e| {
            let retry = matches!(
                e,
                GatewayError::Network(_)
                    | GatewayError::RateLimited(_)
                    | GatewayError::Http(0 | 500..=599)
            )
            .then_some(IssueRetry::Confirm);
            (e, retry)
        })
    })()
    .err()
    .map(|(error, retry)| {
        let message = if issued.is_some() && matches!(error, GatewayError::Http(404 | 409 | 410)) {
            if ja {
                "有効化期限切れ、または無効な操作です。最初から発行し直してください。"
            } else {
                "Activation expired or is invalid. Start a new issuance."
            }
            .into()
        } else {
            mgmt::mgmt_error_message(&error, ja)
        };
        if retry.is_none() {
            issued = None;
        }
        IssueFailure { message, retry }
    });
    BgMsg::IssueProvisioned {
        operation_id: req.operation_id,
        issued,
        failure,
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
        if let Err(e) = launch::check_socket_path(&dir) {
            let _ = tx.send(BgMsg::LaunchErr(launch_id, e.to_string(), false));
            return;
        }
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
        .and_then(|m| store::load_mgmt_cache(dir).filter(|c| c.belongs_to(m)));
    let mut app = App::new(ja, theme, state);
    app.mgmt_cache = cached_mgmt;
    refresh_mgmt(&mut app, dir, &tx, false);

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
                        if !app.check_pending(check_id) {
                            continue;
                        }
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
                        if !app.check_pending(check_id) {
                            continue;
                        }
                        let out =
                            res.map_err(|e| mgmt::mgmt_error_message(&e, ja))
                                .and_then(|acct| {
                                    app.state
                                        .save_mgmt_token(
                                            dir,
                                            &token,
                                            &acct.account_id,
                                            &acct.display_name,
                                        )
                                        .map_err(|e| e.to_string())?;
                                    Ok(acct)
                                });
                        let saved = out.is_ok();
                        app.on_mgmt_checked(check_id, out);
                        if saved {
                            app.mgmt_cache = None;
                            refresh_mgmt(&mut app, dir, &tx, true);
                        }
                    }
                    BgMsg::MgmtSnapshot(generation, res) => {
                        if generation != app.mgmt_gen || app.state.mgmt.is_none() {
                            continue;
                        }
                        app.mgmt_loading = false;
                        match res {
                            Ok(Some(cache)) => {
                                app.mgmt_cache = Some(cache);
                                app.mgmt_error = None;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                app.mgmt_error = Some(
                                    e.downcast::<GatewayError>()
                                        .map_or(GatewayError::Network(false), |e| *e),
                                );
                            }
                        }
                    }
                    BgMsg::IssueActivating(operation_id) => {
                        if let Mode::IssueKey(IssueWizard::Provisioning { req, step, .. }) =
                            &mut app.mode
                            && req.operation_id == operation_id
                        {
                            *step = IssueStep::Confirm;
                        }
                    }
                    BgMsg::ProjectsLoaded(started, res) => {
                        if matches!(app.mode, Mode::IssueKey(IssueWizard::LoadingProjects { started: current, .. }) if current == started)
                        {
                            app.on_projects_loaded(res);
                        }
                    }
                    BgMsg::IssueProvisioned {
                        operation_id,
                        issued,
                        failure,
                    } => {
                        if let Mode::IssueKey(IssueWizard::Provisioning {
                            req,
                            issued: key,
                            failure: error,
                            step,
                            ..
                        }) = &mut app.mode
                            && req.operation_id == operation_id
                        {
                            *key = issued;
                            *error = failure;
                            if error.is_none() {
                                *step = IssueStep::Save;
                                // Try to show the stage before storage without risking the activated key.
                                let _ = term.draw(|f| app.render(f));
                                finish_issue_save(&mut app, dir, &tx);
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
                    app.on_paste(&SecretString::new(s));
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
                    let account = app.state.mgmt.as_ref().map(|m| m.account_id.as_str());
                    let (msg, failed) = browser::open_console_toast(account, tokens_page, ja);
                    app.set_toast(msg, failed, failed);
                }
                Action::RefreshAll => {
                    let ids: Vec<String> = app.state.keys.iter().map(|k| k.id.clone()).collect();
                    spawn_key_fetches(dir, ids, tx.clone());
                    refresh_mgmt(&mut app, dir, &tx, true);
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
                    app.mgmt_gen += 1;
                    app.mgmt_loading = false;
                    if let Err(e) = app.state.delete_mgmt_token(dir) {
                        let message = if app.state.mgmt.is_some() {
                            app.s("削除できませんでした。", "Could not remove token.")
                        } else {
                            app.mgmt_cache = None;
                            app.mgmt_error = None;
                            app.mode = Mode::Picker;
                            app.s(
                                "トークンを削除しましたが、キャッシュを消去できませんでした。",
                                "Token removed. Could not clear its cache.",
                            )
                        };
                        app.set_toast(format!("{message} {e}"), true, false);
                        continue;
                    }
                    app.mgmt_cache = None;
                    app.mgmt_error = None;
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
                    if let Mode::IssueKey(IssueWizard::LoadingProjects { started, .. }) = app.mode
                        && let Some(m) = &app.state.mgmt
                    {
                        let acc = m.account_id.clone();
                        spawn_mgmt(dir, tx.clone(), move |base, tok| {
                            BgMsg::ProjectsLoaded(
                                started,
                                tok.and_then(|t| mgmt::list_projects(base, &t, &acc)),
                            )
                        });
                    }
                }
                Action::Provision(req, issued) => {
                    if let Some(m) = &app.state.mgmt {
                        let acc = m.account_id.clone();
                        let progress = tx.clone();
                        spawn_mgmt(dir, tx.clone(), move |base, tok| {
                            provision_key(base, tok, &acc, req, issued, ja, &progress)
                        });
                    }
                }
                Action::RetryIssueSave => {
                    if let Mode::IssueKey(IssueWizard::Provisioning {
                        failure, started, ..
                    }) = &mut app.mode
                    {
                        *failure = None;
                        *started = Instant::now();
                    }
                    let _ = term.draw(|f| app.render(f));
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
    use crate::store::MgmtMeta;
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
        assert!(
            empty_ja.contains("ロリポップ！AIゲートウェイ ランチャー")
                && empty_ja.contains("╭ はじめに")
        );
        let mut en = App::new(false, Theme::dark(), State::default());
        let empty_en = render_at(&mut en, 80, 24);
        assert!(
            empty_en.contains("Lolipop! AI Gateway launcher")
                && empty_en.contains("╭ Getting started")
        );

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
        assert!(narrow.contains("AIゲートウェイ ランチャー"), "{narrow}");
        assert!(!narrow.contains("運営"), "{narrow}");
        let mut en60 = App::new(false, Theme::dark(), state(1, None));
        let en_out = render_at(&mut en60, 60, 18);
        assert!(en_out.contains("AI Gateway launcher"), "{en_out}");
        assert!(!en_out.contains("affiliated"), "{en_out}");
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
            expires_at: Some("2026-12-11T15:00:00.000Z".into()),
            ..KeyInfo::default()
        };
        let (s, _) = format_expiry(&soon, true, &Theme::light(), true);
        assert!(s.contains("2026-12-12"), "{s}");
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
                revision: String::new(),
                account_id: "00000000-0000-4000-8000-000000000001".into(),
                display_name: "Example Org".into(),
            }),
            ..State::default()
        };
        let mut with_tok = App::new(true, Theme::light(), st_empty);
        with_tok.mgmt_cache = Some(MgmtCache {
            keys_complete: true,
            account_id: "00000000-0000-4000-8000-000000000001".into(),
            display_name: "Example Org".into(),
            org_cost: Some(store::CostTotals {
                today_jpy: 0.0,
                month_jpy: 1240.0,
            }),
            ..MgmtCache::default()
        });
        let conn_ja = render_at(&mut with_tok, 80, 24);
        assert!(conn_ja.contains("組織: Example Org"), "{conn_ja}");
        assert!(conn_ja.contains("今月 ¥1,240 (組織計)"), "{conn_ja}");
        assert!(conn_ja.contains("API キーを発行"), "{conn_ja}");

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
                revision: String::new(),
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
            keys_complete: true,
            account_id: "00000000-0000-4000-8000-000000000001".into(),
            display_name: "Example Org".into(),
            keys: vec![
                MgmtKeyMeta {
                    key_id: "rk-1".into(),
                    project_id: pj.into(),
                    key_alias: "dev-key".into(),
                    blocked: false,
                    next_budget_reset_at: Some("2026-12-31T15:00:00.000Z".into()),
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
                    next_budget_reset_at: Some("2026-12-31T15:00:00.000Z".into()),
                    ..MgmtKeyMeta::default()
                },
            ],
            org_cost: Some(store::CostTotals {
                today_jpy: 120.0,
                month_jpy: 3450.0,
            }),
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
        assert!(out60.contains("今日 ¥120 · 今月 ¥3,450"), "{out60}");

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
        assert!(warn_ex.contains("次回 2027-01-01"), "{warn_ex}");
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
            check_id: cancelled,
            ..
        } = app.on_key(key(KeyCode::Enter))
        else {
            panic!("expected StartMgmtCheck");
        };
        assert!(app.check_pending(cancelled));
        app.on_key(key(KeyCode::Esc));
        assert!(!app.check_pending(cancelled));
        let Action::StartMgmtCheck {
            check_id,
            account_id,
            ..
        } = app.on_key(key(KeyCode::Enter))
        else {
            panic!("expected StartMgmtCheck");
        };
        assert!(app.check_pending(check_id));
        assert!(!app.check_pending(cancelled));
        assert_eq!(account_id, "00000000-0000-4000-8000-000000000001");
        app.state.mgmt = Some(MgmtMeta {
            revision: String::new(),
            account_id: account_id.clone(),
            display_name: "Example Org".into(),
        });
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

        app.on_key(key(KeyCode::Char('a')));
        assert!(matches!(app.mode, Mode::Add { .. }));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::LoadProjects);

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
        assert!(step2_tight.contains("[ 30日 ]"), "{step2_tight}");
        app.on_key(key(KeyCode::Enter));
        let step3 = render_at(&mut app, 80, 24);
        assert!(step3.contains("3/3: 内容を確認"), "{step3}");
        assert!(step3.contains("default-project"), "{step3}");

        let Action::Provision(req1, None) = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected StartIssueCreate");
        };
        assert!(!req1.recovery);

        // Simulate timeout -> recovery screen -> `r` sends recovery: true with IDENTICAL UUIDs.
        if let Mode::IssueKey(IssueWizard::Provisioning { failure, .. }) = &mut app.mode {
            *failure = Some(IssueFailure {
                message: "timeout".into(),
                retry: Some(IssueRetry::Recover),
            });
        }
        let rec_view = render_at(&mut app, 80, 24);
        assert!(rec_view.contains("同じ操作 ID"), "{rec_view}");
        let Action::Provision(req2, None) = app.on_key(key(KeyCode::Char('r'))) else {
            panic!("expected recovery StartIssueCreate");
        };
        assert_eq!(req2.operation_id, req1.operation_id);
        assert_eq!(req2.attempt_id, req1.attempt_id);
        assert!(req2.recovery);
    }
}
