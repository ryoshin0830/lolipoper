//! herdr unified right-side panel (`sidebar`: Gateway + Models in one zero-void pane)
//! and `Ctrl+B m` model-picker popup (`models --popup`), with running-harness auto-resume.
//!
//! Security & SRE invariants (N-01..N-05, SRE 3.1/3.2):
//! - Never keeps raw API keys in memory across polls; reads from key storage per request.
//! - Read-only with respect to `state.json` (no key add/delete/secret input inside herdr).
//! - Stops auto-polling on 401/403 or when idle/detached; backs off with jitter.

use crate::gateway::{self, BudgetState, GatewayError, KeyInfo};
use crate::launch::{self, HarnessStatus, RunningHarness};
use crate::store::{self, Models, State, StatusCache};
use crate::theme::{self, Theme};
use crate::tui::{SPINNER, format_expiry, handle_list_nav, poll_tui_step, truncate_width, yen};
use crate::{Result, is_ja};
use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    HighlightSpacing, LineGauge, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Sidebar,
    ModelsPopup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartItemState {
    Pending,
    Skipped,
    WaitingShell(u64),
    Resumed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartItem {
    pub target: RunningHarness,
    pub checked: bool,
    pub state: RestartItemState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartModal {
    Confirm {
        model: String,
        items: Vec<RestartItem>,
        list: ListState,
    },
    Running {
        model: String,
        items: Vec<RestartItem>,
        finished_at: Option<Instant>,
    },
}

struct PollSchedule {
    next_key_at: Instant,
    next_models_at: Instant,
    key_failures: u32,
    auth_stopped: bool,
    last_manual_refresh: Option<Instant>,
}

impl PollSchedule {
    fn new(now: Instant, has_cached_models: bool) -> Self {
        Self {
            next_key_at: now,
            next_models_at: if has_cached_models {
                now + Duration::from_secs(600)
            } else {
                now
            },
            key_failures: 0,
            auth_stopped: false,
            last_manual_refresh: None,
        }
    }

    fn on_key_ok(&mut self, now: Instant, seed: u64) {
        self.key_failures = 0;
        self.auth_stopped = false;
        self.next_key_at = now + jittered(60, seed);
    }

    fn on_key_err(&mut self, now: Instant, err: &GatewayError, seed: u64) {
        if err.is_auth() {
            self.auth_stopped = true;
            return;
        }
        self.key_failures = self.key_failures.saturating_add(1);
        let base_secs = match err {
            GatewayError::RateLimited(Some(ra)) => (*ra).clamp(60, 900),
            GatewayError::RateLimited(None) => {
                (120u64.saturating_mul(1u64 << (self.key_failures - 1).min(3))).min(900)
            }
            _ => (60u64.saturating_mul(1u64 << (self.key_failures - 1).min(4))).min(600),
        };
        self.next_key_at = now + jittered(base_secs, seed);
    }

    fn on_models_done(&mut self, now: Instant, ok: bool, seed: u64) {
        self.next_models_at = now + jittered(if ok { 600 } else { 180 }, seed);
    }

    fn can_manual_refresh(&self, now: Instant) -> bool {
        self.last_manual_refresh
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(5))
    }
}

/// Applies ±20% jitter (0.80..=1.20x).
fn jittered(base_secs: u64, seed: u64) -> Duration {
    let h = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let pct = 80 + ((h >> 32) % 41);
    Duration::from_millis((base_secs * 1000 * pct) / 100)
}

fn smart_case_contains(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.chars().any(char::is_uppercase) {
        haystack.contains(needle)
    } else {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }
}

fn pad_col(s: &str, width: usize) -> String {
    let shown = truncate_width(s, width);
    format!("{shown}{}", " ".repeat(width.saturating_sub(shown.width())))
}

#[derive(Debug, PartialEq)]
pub enum PanelAction {
    None,
    Close,
    Refresh,
    SelectModel(String),
    StartRestart(Vec<(usize, RunningHarness)>),
}

pub struct PanelApp {
    pub ja: bool,
    pub theme: Theme,
    pub mode: PanelMode,
    pub key_id: String,
    pub key_label: String,
    pub key_info: Option<KeyInfo>,
    pub key_error: Option<GatewayError>,
    pub key_updated_at: u64,
    pub key_fetching: bool,
    pub models_active: Models,
    pub catalog: Vec<String>,
    pub models_error: Option<GatewayError>,
    pub models_fetching: bool,
    pub search: String,
    pub searching: bool,
    pub notice: Option<(String, bool)>,
    pub restart: Option<RestartModal>,
    pub restarting: bool,
    pub list: ListState,
    pub tick: usize,
}

impl PanelApp {
    pub fn new(
        ja: bool,
        theme: Theme,
        mode: PanelMode,
        state: &State,
        models_active: Models,
        cached_status: Option<StatusCache>,
        cached_models: Vec<String>,
    ) -> Self {
        let key_id = state.last.clone().unwrap_or_default();
        let mut key_label = state.key_label(&key_id).unwrap_or(&key_id).to_string();
        let (key_info, key_updated_at) = match cached_status.filter(|c| c.key_id == key_id) {
            Some(c) => {
                if !c.label.is_empty() {
                    key_label = c.label;
                }
                (c.info, c.updated_at)
            }
            None => (None, 0),
        };
        let catalog: Vec<String> = cached_models
            .into_iter()
            .filter(|id| !gateway::is_excluded_model(id))
            .collect();
        let mut app = Self {
            ja,
            theme,
            mode,
            key_id,
            key_label,
            key_info,
            key_error: None,
            key_updated_at,
            key_fetching: false,
            models_active,
            catalog,
            models_error: None,
            models_fetching: false,
            search: String::new(),
            searching: false,
            notice: None,
            restart: None,
            restarting: false,
            list: ListState::default(),
            tick: 0,
        };
        // Position cursor on the active model on startup without reordering the list (M3).
        let init_idx = app.models_active.active.as_deref().and_then(|act| {
            app.filtered_models()
                .iter()
                .position(|id| id.as_str() == act)
        });
        if init_idx.is_some() {
            app.list.select(init_idx);
        } else {
            app.sync_selection();
        }
        app
    }

    fn s<'a>(&self, ja: &'a str, en: &'a str) -> &'a str {
        if self.ja { ja } else { en }
    }

    /// Stable provider ordering (Claude -> OpenAI -> others, preserving gateway order within
    /// each tier). Keeps row positions fixed when switching models so cursor never jumps (M3).
    pub fn filtered_models(&self) -> Vec<&String> {
        let mut items: Vec<&String> = self
            .catalog
            .iter()
            .filter(|id| smart_case_contains(id, &self.search))
            .collect();
        items.sort_by_key(|id| {
            if launch::is_claude_model(id) {
                0
            } else if id.starts_with("openai/") {
                1
            } else {
                2
            }
        });
        items
    }

    fn sync_selection(&mut self) {
        let n = self.filtered_models().len();
        self.list
            .select((n > 0).then(|| self.list.selected().unwrap_or(0).min(n - 1)));
    }

    fn selected_model(&self) -> Option<String> {
        let items = self.filtered_models();
        self.list
            .selected()
            .and_then(|i| items.get(i).copied())
            .cloned()
    }

    fn is_model_active(&self, id: &str) -> bool {
        self.models_active.active.as_deref() == Some(id)
    }

    /// Concise toast without repeating the model ID already visible above (M4-b).
    pub fn applied_toast(&self, model: &str) -> String {
        if gateway::is_small_context_model(model) {
            self.s(
                "✓ 適用 · 文脈長小 (Claude 注意)",
                "✓ Applied · Small ctx (Claude)",
            )
            .into()
        } else {
            self.s("✓ 適用済 (次回起動から反映)", "✓ Applied (next launch)")
                .into()
        }
    }

    pub fn open_restart_confirm(&mut self, model: String, harnesses: Vec<RunningHarness>) {
        if harnesses.is_empty() || self.restarting {
            self.notice = Some((self.applied_toast(&model), false));
            return;
        }
        let items: Vec<RestartItem> = harnesses
            .into_iter()
            .map(|target| {
                let checked = !target.status.is_busy();
                RestartItem {
                    target,
                    checked,
                    state: RestartItemState::Pending,
                }
            })
            .collect();
        let mut list = ListState::default();
        list.select(Some(0));
        self.restart = Some(RestartModal::Confirm { model, items, list });
    }

    pub fn is_animating(&self) -> bool {
        self.key_fetching || self.models_fetching || self.restarting
    }

    pub fn on_key(&mut self, k: KeyEvent) -> PanelAction {
        let is_popup = self.mode == PanelMode::ModelsPopup;
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            if is_popup && self.restarting {
                return PanelAction::None;
            }
            if self.restart.is_some() {
                self.restart = None;
                return PanelAction::None;
            }
            return if is_popup {
                PanelAction::Close
            } else {
                PanelAction::None
            };
        }

        // Restart confirmation / progress modal takes priority.
        if let Some(modal) = &mut self.restart {
            match modal {
                RestartModal::Confirm { model, items, list } => {
                    if handle_list_nav(list, items.len(), k.code) {
                        return PanelAction::None;
                    }
                    match k.code {
                        KeyCode::Char(' ') => {
                            if let Some(idx) = list.selected()
                                && let Some(it) = items.get_mut(idx)
                                && it.target.status != HarnessStatus::Blocked
                            {
                                it.checked = !it.checked;
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Enter => {
                            let selected: Vec<(usize, RunningHarness)> = if k.code == KeyCode::Enter
                            {
                                items
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, it)| {
                                        it.checked && it.target.status != HarnessStatus::Blocked
                                    })
                                    .map(|(i, it)| (i, it.target.clone()))
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            if selected.is_empty() {
                                let m = model.clone();
                                self.restart = None;
                                self.notice = Some((self.applied_toast(&m), false));
                                return PanelAction::None;
                            }
                            for it in items.iter_mut() {
                                it.state =
                                    if it.checked && it.target.status != HarnessStatus::Blocked {
                                        RestartItemState::Pending
                                    } else {
                                        RestartItemState::Skipped
                                    };
                            }
                            let taken = std::mem::take(items);
                            let m = std::mem::take(model);
                            self.restart = Some(RestartModal::Running {
                                model: m,
                                items: taken,
                                finished_at: None,
                            });
                            self.restarting = true;
                            return PanelAction::StartRestart(selected);
                        }
                        _ => {}
                    }
                }
                RestartModal::Running { finished_at, .. } => {
                    let done = finished_at.is_some();
                    // In popup mode, prevent premature close while worker thread is mid-restart (Sec #7).
                    if is_popup && !done {
                        return PanelAction::None;
                    }
                    if matches!(k.code, KeyCode::Esc)
                        || (done && matches!(k.code, KeyCode::Enter | KeyCode::Char('q')))
                    {
                        self.restart = None;
                        if is_popup && done {
                            return PanelAction::Close;
                        }
                    }
                }
            }
            return PanelAction::None;
        }

        // Incremental search mode
        if self.searching {
            let len = self.filtered_models().len();
            if k.modifiers.contains(KeyModifiers::CONTROL) {
                match k.code {
                    KeyCode::Char('j') => {
                        handle_list_nav(&mut self.list, len, KeyCode::Down);
                    }
                    KeyCode::Char('k') => {
                        handle_list_nav(&mut self.list, len, KeyCode::Up);
                    }
                    KeyCode::Char('u') => {
                        self.search.clear();
                        self.sync_selection();
                    }
                    _ => {}
                }
                return PanelAction::None;
            }
            match k.code {
                KeyCode::Esc => {
                    self.searching = false;
                    self.search.clear();
                    self.sync_selection();
                }
                KeyCode::Enter => self.searching = false,
                KeyCode::Up | KeyCode::Down => {
                    handle_list_nav(&mut self.list, len, k.code);
                }
                KeyCode::Backspace => {
                    self.search.pop();
                    self.sync_selection();
                }
                KeyCode::Char(c) if !c.is_control() => {
                    self.search.push(c);
                    self.sync_selection();
                }
                _ => {}
            }
            return PanelAction::None;
        }

        let len = self.filtered_models().len();
        if handle_list_nav(&mut self.list, len, k.code) {
            return PanelAction::None;
        }
        match k.code {
            KeyCode::Char('/') => {
                self.searching = true;
                self.notice = None;
            }
            KeyCode::Enter => {
                if let Some(id) = self.selected_model() {
                    self.notice = None;
                    return PanelAction::SelectModel(id);
                }
            }
            KeyCode::Char('r') => return PanelAction::Refresh,
            KeyCode::Esc => {
                if !self.search.is_empty() {
                    self.search.clear();
                    self.sync_selection();
                } else if is_popup {
                    return PanelAction::Close;
                }
            }
            KeyCode::Char('q') if is_popup => return PanelAction::Close,
            _ => {}
        }
        PanelAction::None
    }

    pub fn render(&mut self, f: &mut Frame) {
        let full = f.area();
        if full.width < 20 || full.height < 6 {
            let msg = self.s(
                "幅不足 · Ctrl+B b 左欄畳む · Ctrl+B i 閉じる",
                "Too narrow · Ctrl+B b hide bar · Ctrl+B i close",
            );
            f.render_widget(
                Paragraph::new(Line::styled(msg, self.theme.status_warn)).wrap(Wrap { trim: true }),
                full,
            );
            return;
        }

        let hpad: u16 = if full.width >= 32 { 2 } else { 1 };
        let vpad: u16 = u16::from(full.height >= 16);
        let inner = Rect::new(
            full.x + hpad,
            full.y + vpad,
            full.width.saturating_sub(hpad * 2),
            full.height.saturating_sub(vpad * 2),
        );

        match self.mode {
            PanelMode::Sidebar => self.render_sidebar(f, inner),
            PanelMode::ModelsPopup => self.render_popup_models(f, inner),
        }

        if self.restart.is_some() {
            theme::dim_area(f, full);
            self.render_restart_modal(f, full);
        }
    }

    /// Unified right-side panel: exact-fit `GATEWAY` on top + `MODELS` filling remaining height.
    fn render_sidebar(&mut self, f: &mut Frame, area: Rect) {
        let compact = area.height < 18 || area.width < 26;
        let gw_h = self.gateway_height(compact);
        let [gw_a, gap_a, models_a] = Layout::vertical([
            Constraint::Length(gw_h),
            Constraint::Length(u16::from(!compact)),
            Constraint::Min(6),
        ])
        .areas(area);
        let _ = gap_a;
        self.render_gateway_section(f, gw_a, compact);
        self.render_models_section(f, models_a, compact, true);
    }

    /// `Ctrl+B m` model-picker popup.
    fn render_popup_models(&mut self, f: &mut Frame, area: Rect) {
        let compact = area.height < 14 || area.width < 32;
        let head_h = if compact { 2 } else { 3 };
        let [head_a, body_a] =
            Layout::vertical([Constraint::Length(head_h), Constraint::Min(5)]).areas(area);

        let w = head_a.width as usize;
        let active = self.models_active.active.as_deref().unwrap_or("-");
        let mut h_lines = vec![
            Line::styled(
                truncate_width(self.s("モデルを選択", "Select Model"), w),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
            Line::from(vec![
                Span::styled(self.s("現在: ", "Active: "), self.theme.text_muted),
                Span::styled(
                    truncate_width(active, w.saturating_sub(8).max(8)),
                    self.theme.accent_brand,
                ),
            ]),
        ];
        if !compact {
            h_lines.push(Line::from(""));
        }
        f.render_widget(Paragraph::new(h_lines), head_a);
        self.render_models_section(f, body_a, compact, false);
    }

    fn gateway_height(&self, compact: bool) -> u16 {
        if compact {
            return 4;
        }
        if self.key_error.as_ref().is_some_and(GatewayError::is_auth) {
            return 5;
        }
        let Some(info) = &self.key_info else {
            return 4;
        };
        let stale = u16::from(self.key_error.is_some());
        match info.budget_state() {
            BudgetState::NoLimit => 5 + stale,
            _ => 7 + stale,
        }
    }

    fn kv_row(&self, ja: &str, en: &str, val: &str, style: Style, val_w: usize) -> Line<'static> {
        let k = self.s(ja, en);
        let label = format!("{k}{}", " ".repeat(10usize.saturating_sub(k.width())));
        Line::from(vec![
            Span::styled(label, self.theme.text_muted),
            Span::styled(truncate_width(val, val_w), style),
        ])
    }

    fn render_gateway_section(&self, f: &mut Frame, area: Rect, compact: bool) {
        let w = area.width as usize;
        let val_w = w.saturating_sub(10).max(8);
        let spin = SPINNER[self.tick % SPINNER.len()];
        let age = if self.key_fetching {
            spin.to_string()
        } else if self.key_updated_at == 0 {
            String::new()
        } else {
            format!("{} ↻", store::age_label(self.key_updated_at, self.ja))
        };
        let header = Line::from(vec![
            Span::styled(
                "GATEWAY",
                self.theme.text_muted.add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(w.saturating_sub(7 + age.width()).max(1))),
            Span::styled(age, self.theme.text_muted),
        ]);

        let active = self.models_active.active.as_deref().unwrap_or("-");
        let key_row = self.kv_row(
            "キー",
            "Key",
            &self.key_label,
            self.theme.text_primary.add_modifier(Modifier::BOLD),
            val_w,
        );
        let model_row = self.kv_row("モデル", "Model", active, self.theme.accent_brand, val_w);

        if compact {
            let summary = match &self.key_info {
                Some(info) => match info.budget_state() {
                    BudgetState::NoLimit => format!(
                        "{} · {} {}",
                        self.key_label,
                        self.s("利用", "Used"),
                        yen(info.usage.unwrap_or(0.0))
                    ),
                    BudgetState::Exhausted => format!(
                        "{} · {}",
                        self.key_label,
                        self.s("上限到達", "Limit reached")
                    ),
                    _ => {
                        let lim = info.limit.unwrap_or(0.0);
                        let pct = if lim > 0.0 {
                            ((info.usage.unwrap_or(0.0) / lim) * 100.0).clamp(0.0, 100.0)
                        } else {
                            100.0
                        };
                        let rem = yen(info.remaining().unwrap_or(0.0));
                        if self.ja {
                            format!("{} · 残 {rem} ({pct:.0}%)", self.key_label)
                        } else {
                            format!("{} · {rem} left ({pct:.0}%)", self.key_label)
                        }
                    }
                },
                None => self.key_label.clone(),
            };
            let exp_line = match &self.key_info {
                Some(info) => {
                    let (e, st) = format_expiry(info, self.ja, &self.theme, true);
                    Line::from(vec![
                        Span::styled(self.s("期限 ", "Exp "), self.theme.text_muted),
                        Span::styled(truncate_width(&e, w.saturating_sub(5).max(8)), st),
                    ])
                }
                None => Line::styled(
                    truncate_width(self.s("状態を取得中…", "Fetching status…"), w),
                    self.theme.text_muted,
                ),
            };
            let lines = vec![
                header,
                Line::styled(truncate_width(&summary, w), self.theme.text_primary),
                exp_line,
                Line::styled(truncate_width(active, w), self.theme.accent_brand),
            ];
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        if self.key_error.as_ref().is_some_and(GatewayError::is_auth) {
            let lines = vec![
                header,
                key_row,
                Line::styled(
                    truncate_width(
                        self.s("✗ API キー無効/失効", "✗ API key invalid/revoked"),
                        w,
                    ),
                    self.theme.status_error.add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    truncate_width(
                        self.s(
                            "再起動してキー切替 (r 再確認)",
                            "Restart to switch key (r retry)",
                        ),
                        w,
                    ),
                    self.theme.text_muted,
                ),
                model_row,
            ];
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        let Some(info) = &self.key_info else {
            let st_line = if self.key_fetching {
                Line::styled(
                    format!("{spin} {}", self.s("状態を取得中…", "Fetching status…")),
                    self.theme.accent_brand,
                )
            } else if let Some(err) = &self.key_error {
                Line::styled(
                    truncate_width(&err.short_label(self.ja), w),
                    self.theme.status_warn,
                )
            } else {
                Line::styled("-", self.theme.text_muted)
            };
            f.render_widget(
                Paragraph::new(vec![header, key_row, st_line, model_row]),
                area,
            );
            return;
        };

        let stale = self.key_error.is_some();
        let dim = |st: Style| if stale { self.theme.text_muted } else { st };
        let usage = info.usage.unwrap_or(0.0);
        let (exp_str, exp_st) = format_expiry(info, self.ja, &self.theme, true);
        let exp_row = self.kv_row("期限", "Expires", &exp_str, dim(exp_st), val_w);
        let offline_row = stale.then(|| {
            let a = store::age_label(self.key_updated_at, self.ja);
            let msg = if self.ja {
                format!("オフライン ({a} · r 再試行)")
            } else {
                format!("Offline ({a} · r retry)")
            };
            Line::styled(truncate_width(&msg, w), self.theme.status_warn)
        });

        if info.budget_state() == BudgetState::NoLimit {
            let u_val = if self.ja {
                format!("{} (上限なし)", yen(usage))
            } else {
                format!("{} (no limit)", yen(usage))
            };
            let mut lines = vec![
                header,
                key_row,
                self.kv_row(
                    "利用額",
                    "Used",
                    &u_val,
                    dim(self.theme.text_primary.add_modifier(Modifier::BOLD)),
                    val_w,
                ),
                exp_row,
                model_row,
            ];
            lines.extend(offline_row);
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        let (lim, rem) = (info.limit.unwrap_or(0.0), info.remaining().unwrap_or(0.0));
        let ratio = if lim > 0.0 {
            (usage / lim).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let (rem_val, fill_st) = match info.budget_state() {
            BudgetState::Exhausted => (
                self.s("上限到達", "Limit reached").to_string(),
                self.theme.status_error,
            ),
            BudgetState::Low => (yen(rem), self.theme.status_warn),
            _ => (yen(rem), self.theme.status_ok),
        };
        let rem_row = self.kv_row(
            "上限残",
            "Left",
            &rem_val,
            dim(fill_st.add_modifier(Modifier::BOLD)),
            val_w,
        );
        let mut used_val = format!("{} / {}", yen(usage), yen(lim));
        if let Some(reset) = info.reset_label(self.ja) {
            let with_r = format!("{used_val} ({reset})");
            if with_r.width() <= val_w {
                used_val = with_r;
            }
        }
        let mut bot = vec![
            self.kv_row("利用", "Used", &used_val, self.theme.text_muted, val_w),
            exp_row,
            model_row,
        ];
        bot.extend(offline_row);

        let [top_a, gauge_a, bot_a] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Min(3),
        ])
        .areas(area);

        f.render_widget(Paragraph::new(vec![header, key_row, rem_row]), top_a);
        // R2: no leading space so `%` aligns flush with left column.
        let gauge_fill = if info.budget_state() == BudgetState::Ok {
            self.theme.accent_brand
        } else {
            fill_st
        };
        let gauge = LineGauge::default()
            .filled_symbol(symbols::line::THICK_HORIZONTAL)
            .unfilled_symbol(symbols::line::HORIZONTAL)
            .filled_style(dim(gauge_fill))
            .unfilled_style(self.theme.border_subtle)
            .ratio(ratio)
            .label(Span::styled(
                format!("{:.0}%", ratio * 100.0),
                self.theme.text_muted,
            ));
        f.render_widget(gauge, gauge_a);
        f.render_widget(Paragraph::new(bot), bot_a);
    }

    fn render_models_section(
        &mut self,
        f: &mut Frame,
        area: Rect,
        compact: bool,
        show_heading: bool,
    ) {
        let w = area.width as usize;
        let filtered: Vec<String> = self.filtered_models().into_iter().cloned().collect();
        let notice = self.current_notice();
        let notice_h: u16 = match &notice {
            None => 0,
            Some((txt, _)) if txt.width() > w && area.height >= 12 => 2,
            Some(_) => 1,
        };

        let [head_a, search_a, gap_a, list_a, notice_a, sep_a, foot_a] = Layout::vertical([
            Constraint::Length(u16::from(show_heading)),
            Constraint::Length(if compact { 1 } else { 3 }),
            Constraint::Length(u16::from(!compact)),
            Constraint::Min(2),
            Constraint::Length(notice_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let _ = gap_a;

        if show_heading {
            let label = format!("── MODELS ({}) ", filtered.len());
            let fill = w.saturating_sub(label.width());
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("── ", self.theme.border_subtle),
                    Span::styled(
                        format!("MODELS ({}) ", filtered.len()),
                        self.theme.text_muted.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("─".repeat(fill), self.theme.border_subtle),
                ])),
                head_a,
            );
        }

        // Search input (rounded surface box on standard size, 1-line in compact) with real cursor
        let count_str = if !show_heading {
            if self.ja {
                format!("{}件", filtered.len())
            } else {
                format!("{}", filtered.len())
            }
        } else {
            String::new()
        };
        let (search_text, search_st) = if self.searching || !self.search.is_empty() {
            (format!("/ {}", self.search), self.theme.text_primary)
        } else {
            (
                self.s("/ モデルを検索...", "/ Search models...").into(),
                self.theme.text_muted,
            )
        };
        let s_inner = if compact {
            search_a
        } else {
            let sblock = self.theme.input_block(self.searching);
            let inner = sblock.inner(search_a);
            f.render_widget(sblock, search_a);
            inner
        };
        let sw = s_inner.width as usize;
        let avail = sw.saturating_sub(count_str.width() + 1).max(6);
        let shown = truncate_width(&search_text, avail);
        let st = if compact && self.searching {
            self.theme.text_primary.add_modifier(Modifier::BOLD)
        } else {
            search_st
        };
        let mut spans = vec![Span::styled(shown.clone(), st)];
        if !count_str.is_empty() {
            let pad = sw.saturating_sub(shown.width() + count_str.width()).max(1);
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(count_str, self.theme.text_muted));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), s_inner);
        if self.searching && s_inner.width > 0 && s_inner.height > 0 {
            let cx = s_inner.x
                + (format!("/ {}", self.search).width() as u16)
                    .min(s_inner.width.saturating_sub(1));
            f.set_cursor_position((cx, s_inner.y));
        }

        // Model List + overflow-only Scrollbar
        if filtered.is_empty() {
            let msg = if self.models_fetching {
                format!(
                    "{} {}",
                    SPINNER[self.tick % SPINNER.len()],
                    self.s("モデル一覧を取得中…", "Fetching models…")
                )
            } else if self
                .models_error
                .as_ref()
                .is_some_and(GatewayError::is_auth)
            {
                self.s(
                    "✗ モデル取得不可 (キー無効)",
                    "✗ Cannot load models (invalid key)",
                )
                .into()
            } else if self.catalog.is_empty() {
                self.s(
                    "利用可能なモデルがありません (r で再取得)",
                    "No models available (press r to refresh)",
                )
                .into()
            } else {
                self.s("一致するモデルがありません", "No matching models")
                    .into()
            };
            f.render_widget(
                Paragraph::new(Line::styled(msg, self.theme.status_warn)).wrap(Wrap { trim: true }),
                list_a,
            );
        } else {
            let overflows = filtered.len() > list_a.height as usize;
            let right_pad: u16 = if overflows { 2 } else { 0 };
            let list_inner = Rect::new(
                list_a.x,
                list_a.y,
                list_a.width.saturating_sub(right_pad),
                list_a.height,
            );
            let name_w = (list_inner.width as usize).saturating_sub(4).max(6);
            let items: Vec<ListItem> = filtered
                .iter()
                .map(|id| {
                    let active = self.is_model_active(id);
                    let mut spans = vec![if active {
                        Span::styled("● ", self.theme.accent_brand)
                    } else {
                        Span::raw("  ")
                    }];
                    let shown = truncate_width(id, name_w);
                    let primary_st = if active {
                        self.theme.accent_brand
                    } else {
                        self.theme.text_primary
                    };
                    if let Some((prov, rest)) = shown.split_once('/') {
                        spans.push(Span::styled(format!("{prov}/"), self.theme.text_muted));
                        spans.push(Span::styled(rest.to_string(), primary_st));
                    } else {
                        spans.push(Span::styled(shown, primary_st));
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect();
            let list = List::new(items)
                .highlight_symbol(self.theme.rail())
                .highlight_spacing(HighlightSpacing::Always)
                .highlight_style(self.theme.row_selected);
            f.render_stateful_widget(list, list_inner, &mut self.list);

            if overflows {
                let mut sb_state =
                    ScrollbarState::new(filtered.len()).position(self.list.selected().unwrap_or(0));
                f.render_stateful_widget(
                    Scrollbar::new(ScrollbarOrientation::VerticalRight)
                        .begin_symbol(None)
                        .end_symbol(None)
                        .track_symbol(None)
                        .thumb_symbol("┃")
                        .thumb_style(self.theme.border_subtle),
                    list_a,
                    &mut sb_state,
                );
            }
        }

        if let Some((txt, st)) = notice {
            f.render_widget(
                Paragraph::new(Line::styled(txt, st)).wrap(Wrap { trim: true }),
                notice_a,
            );
        }

        f.render_widget(
            Paragraph::new(Line::styled("─".repeat(w), self.theme.border_subtle)),
            sep_a,
        );

        let pairs: Vec<(&str, &str)> = if self.searching {
            vec![
                ("Enter", self.s("確定", "done")),
                ("Esc", self.s("クリア", "clear")),
            ]
        } else if self.mode == PanelMode::ModelsPopup {
            let enter_k = if w < 44 { "↵" } else { "Enter" };
            let ref_v = if w < 44 && !self.ja {
                "sync"
            } else {
                self.s("更新", "refresh")
            };
            vec![
                (enter_k, self.s("適用", "apply")),
                ("/", self.s("検索", "search")),
                ("r", ref_v),
                ("Esc", self.s("閉じる", "close")),
            ]
        } else {
            let enter_k = if w < 32 && !self.ja { "↵" } else { "Enter" };
            let ref_v = if w < 32 && !self.ja {
                "sync"
            } else {
                self.s("更新", "refresh")
            };
            vec![
                (enter_k, self.s("適用", "apply")),
                ("/", self.s("検索", "search")),
                ("r", ref_v),
            ]
        };
        f.render_widget(Paragraph::new(self.theme.keycap_footer(&pairs, w)), foot_a);
    }

    fn current_notice(&self) -> Option<(String, Style)> {
        if let Some((txt, is_err)) = &self.notice {
            return Some((
                txt.clone(),
                if *is_err {
                    self.theme.status_error
                } else {
                    self.theme.status_ok
                },
            ));
        }
        if let Some(err) = &self.models_error {
            return Some(if err.is_auth() {
                (
                    self.s(
                        "✗ キー無効のためモデル取得不可",
                        "✗ Invalid key: models unavailable",
                    )
                    .into(),
                    self.theme.status_error,
                )
            } else {
                (
                    self.s(
                        "オフライン (キャッシュ表示 · r 再取得)",
                        "Offline (cached list · r retry)",
                    )
                    .into(),
                    self.theme.status_warn,
                )
            });
        }
        None
    }

    fn render_restart_modal(&mut self, f: &mut Frame, area: Rect) {
        let ja = self.ja;
        let s = |j: &'static str, e: &'static str| if ja { j } else { e };
        let theme = self.theme;
        let is_popup = self.mode == PanelMode::ModelsPopup;
        let tick = self.tick;
        let compact = area.width < 58;
        let Some(modal) = &mut self.restart else {
            return;
        };

        match modal {
            RestartModal::Confirm { model, items, list } => {
                let any_busy = items.iter().any(|it| it.target.status.is_busy());
                let small_ctx = gateway::is_small_context_model(model);
                let extra = u16::from(any_busy) + u16::from(small_ctx);
                let checked = items
                    .iter()
                    .filter(|it| it.checked && it.target.status != HarnessStatus::Blocked)
                    .count();
                let h = (if compact { 7 } else { 9 }) + items.len().min(6) as u16 + extra;
                let inner = theme.open_modal(
                    f,
                    area,
                    74,
                    h,
                    s(
                        " モデルを適用して再開 ",
                        " Restart & Resume with New Model ",
                    ),
                    compact,
                );
                let iw = inner.width as usize;

                let [head_a, list_a, note_a, foot_a] = Layout::vertical([
                    Constraint::Length(3),
                    Constraint::Min(1),
                    Constraint::Length(extra + u16::from(extra > 0)),
                    Constraint::Length(1),
                ])
                .areas(inner);

                let (h1, h2) = if iw < 44 {
                    (
                        format!("{}{model}", s("適用: ", "Model: ")),
                        s("稼働中を再開しますか？", "Restart running CLIs?"),
                    )
                } else {
                    (
                        if ja {
                            format!("モデルを {model} に変更しました。")
                        } else {
                            format!("Switched model to {model}.")
                        },
                        s(
                            "稼働中のハーネスを再起動して会話を続けますか？",
                            "Restart running harnesses and continue their conversations?",
                        ),
                    )
                };
                f.render_widget(
                    Paragraph::new(vec![
                        Line::styled(
                            truncate_width(&h1, iw),
                            theme.text_primary.add_modifier(Modifier::BOLD),
                        ),
                        Line::styled(truncate_width(h2, iw), theme.text_muted),
                    ]),
                    head_a,
                );

                let rows: Vec<ListItem> = items
                    .iter()
                    .map(|it| {
                        let box_s = if it.checked { "[x] " } else { "[ ] " };
                        let cli = it.target.harness.cli_name();
                        let st_lbl = it.target.status.label(ja);
                        let st_style = if it.target.status.is_busy() {
                            theme.status_warn
                        } else {
                            theme.status_ok
                        };
                        if iw < 54 {
                            let line = if iw < 34 {
                                format!("{box_s}{cli} ({st_lbl})")
                            } else {
                                let tab = it
                                    .target
                                    .location
                                    .split(" · ")
                                    .next()
                                    .unwrap_or(&it.target.location);
                                format!("{box_s}{cli} · {tab} ({st_lbl})")
                            };
                            ListItem::new(Line::styled(
                                truncate_width(&line, iw.saturating_sub(2)),
                                if it.target.status.is_busy() {
                                    theme.status_warn
                                } else {
                                    theme.text_primary
                                },
                            ))
                        } else {
                            ListItem::new(Line::from(vec![
                                Span::styled(box_s, theme.accent_brand),
                                Span::styled(
                                    pad_col(cli, 8),
                                    theme.text_primary.add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    format!("{} ", pad_col(&it.target.location, 18)),
                                    theme.text_muted,
                                ),
                                Span::styled(pad_col(st_lbl, 10), st_style),
                                Span::styled(
                                    truncate_width(&it.target.resume_cmd, iw.saturating_sub(44)),
                                    theme.text_muted,
                                ),
                            ]))
                        }
                    })
                    .collect();
                let lwidget = List::new(rows)
                    .highlight_symbol(theme.rail())
                    .highlight_spacing(HighlightSpacing::Always)
                    .highlight_style(theme.row_selected);
                f.render_stateful_widget(lwidget, list_a, list);

                if extra > 0 {
                    let mut notes = Vec::new();
                    if any_busy {
                        notes.push(Line::styled(
                            truncate_width(
                                s(
                                    "※ 応答中/承認待ちは初期オフ (承認待ちは自動再開不可)",
                                    "Working/blocked unchecked (blocked cannot auto-resume).",
                                ),
                                iw,
                            ),
                            theme.status_warn,
                        ));
                    }
                    if small_ctx {
                        notes.push(Line::styled(
                            truncate_width(
                                s(
                                    "※ 文脈長が小さく Claude Code で溢れることがあります",
                                    "Note: Small context window may overflow in Claude Code.",
                                ),
                                iw,
                            ),
                            theme.text_muted,
                        ));
                    }
                    f.render_widget(Paragraph::new(notes), note_a);
                }

                let enter_lbl = if iw < 36 {
                    s("再開", "go").to_string()
                } else if ja {
                    format!("選択中を再開 ({checked}件)")
                } else {
                    format!("restart checked ({checked})")
                };
                let pairs: Vec<(&str, &str)> = if iw < 36 {
                    vec![
                        ("↵", &enter_lbl),
                        ("Spc", s("切替", "tog")),
                        ("Esc", s("中止", "skip")),
                    ]
                } else {
                    vec![
                        ("Enter", &enter_lbl),
                        ("Space", s("切替", "toggle")),
                        ("Esc", s("再起動せず閉じる", "skip")),
                    ]
                };
                f.render_widget(Paragraph::new(theme.keycap_footer(&pairs, iw)), foot_a);
            }
            RestartModal::Running {
                items, finished_at, ..
            } => {
                let done = finished_at.is_some();
                let title = if done {
                    s(" ハーネスを再開しました ", " Harness Resume Complete ")
                } else {
                    s(" ハーネスを再開中 ", " Restarting Harnesses ")
                };
                let inner =
                    theme.open_modal(f, area, 72, 6 + items.len().min(6) as u16, title, compact);
                let iw = inner.width as usize;

                let [rows_a, foot_a] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
                let spin = SPINNER[tick % SPINNER.len()];
                let lines: Vec<Line> = items
                    .iter()
                    .map(|it| {
                        let cli = it.target.harness.cli_name();
                        let (icon, st, detail) = match it.state {
                            RestartItemState::Pending => {
                                ("·", theme.text_muted, s("待機中…", "pending…").to_string())
                            }
                            RestartItemState::Skipped => {
                                ("·", theme.text_muted, s("スキップ", "skipped").to_string())
                            }
                            RestartItemState::WaitingShell(secs) => (
                                spin,
                                theme.accent_brand,
                                format!(
                                    "{} ({secs}s)",
                                    s("シェル復帰を待機中…", "Waiting for shell…")
                                ),
                            ),
                            RestartItemState::Resumed => (
                                "✓",
                                theme.status_ok,
                                format!(
                                    "{} ({})",
                                    s("再開しました", "resumed"),
                                    it.target.resume_cmd
                                ),
                            ),
                            RestartItemState::Failed => (
                                "!",
                                theme.status_warn,
                                if ja {
                                    format!(
                                        "自動終了できませんでした (手動で {})",
                                        it.target.resume_cmd
                                    )
                                } else {
                                    format!(
                                        "could not exit automatically (run {} manually)",
                                        it.target.resume_cmd
                                    )
                                },
                            ),
                        };
                        let text = if iw < 50 {
                            format!("{icon} {cli}  {detail}")
                        } else {
                            format!(
                                "{icon} {}{} {detail}",
                                pad_col(cli, 8),
                                pad_col(&it.target.location, 16)
                            )
                        };
                        Line::styled(truncate_width(&text, iw), st)
                    })
                    .collect();
                f.render_widget(Paragraph::new(lines), rows_a);

                let foot_line = if done {
                    theme.keycap_footer(&[("Enter / Esc", s("閉じる", "close"))], iw)
                } else if is_popup {
                    Line::styled(
                        truncate_width(
                            s("完了までお待ちください…", "Waiting for resume to finish…"),
                            iw,
                        ),
                        theme.text_muted,
                    )
                } else {
                    theme.keycap_footer(&[("Esc", s("バックグラウンドで続行", "background"))], iw)
                };
                f.render_widget(Paragraph::new(foot_line), foot_a);
            }
        }
    }
}

enum PanelMsg {
    KeyResult(String, std::result::Result<KeyInfo, GatewayError>),
    ModelsResult(std::result::Result<Vec<String>, GatewayError>),
    HarnessesDetected {
        model: String,
        harnesses: Vec<RunningHarness>,
    },
    RestartUpdate {
        idx: usize,
        state: RestartItemState,
    },
    RestartAllDone,
}

fn spawn_fetch_key(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        let res = store::get_secret_gateway(&dir, &key_id)
            .and_then(|s| gateway::key_info(&gateway::base_url(), &s));
        let _ = tx.send(PanelMsg::KeyResult(key_id, res));
    });
}

fn spawn_fetch_models(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        let res = store::get_secret_gateway(&dir, &key_id)
            .and_then(|s| gateway::models(&gateway::base_url(), &s));
        let _ = tx.send(PanelMsg::ModelsResult(res));
    });
}

fn spawn_detect_harnesses(dir: PathBuf, model: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        let harnesses = launch::detect_running_harnesses(&dir);
        let _ = tx.send(PanelMsg::HarnessesDetected { model, harnesses });
    });
}

fn spawn_restart_harnesses(
    dir: PathBuf,
    targets: Vec<(usize, RunningHarness)>,
    tx: mpsc::Sender<PanelMsg>,
) {
    std::thread::spawn(move || {
        for (idx, target) in targets {
            let _ = tx.send(PanelMsg::RestartUpdate {
                idx,
                state: RestartItemState::WaitingShell(0),
            });
            let res = launch::restart_harness_pane(&dir, &target, |secs| {
                let _ = tx.send(PanelMsg::RestartUpdate {
                    idx,
                    state: RestartItemState::WaitingShell(secs),
                });
            });
            let next_state = if res.is_ok() {
                RestartItemState::Resumed
            } else {
                RestartItemState::Failed
            };
            let _ = tx.send(PanelMsg::RestartUpdate {
                idx,
                state: next_state,
            });
        }
        let _ = tx.send(PanelMsg::RestartAllDone);
    });
}

pub fn run(dir: &Path, mode_str: &str, _popup: bool) -> Result<()> {
    let mode = match mode_str {
        "sidebar" | "status" | "combined" => PanelMode::Sidebar,
        "models" => PanelMode::ModelsPopup,
        _ => return Err(format!("unknown panel mode: {mode_str}").into()),
    };
    let theme = Theme::detect(Some(dir));
    let state = State::load(dir)?;
    let models_active = store::load_models(dir);
    let cached_status = store::load_status_cache(dir);
    let cached_models = store::load_models_cache(dir);
    let has_cached_models = !cached_models.is_empty();
    let fresh_status = cached_status.as_ref().is_some_and(|c| {
        Some(c.key_id.as_str()) == state.last.as_deref()
            && store::now_unix().saturating_sub(c.updated_at) < 30
    });

    let ja = is_ja();
    let mut app = PanelApp::new(
        ja,
        theme,
        mode,
        &state,
        models_active,
        cached_status,
        cached_models,
    );

    let state_path = dir.join("state.json");
    let models_path = dir.join("models-state.json");
    let mut last_state_mtime: Option<SystemTime> = store::file_mtime(&state_path);
    let mut last_models_mtime: Option<SystemTime> = store::file_mtime(&models_path);

    let (tx, rx) = mpsc::channel::<PanelMsg>();
    let mut sched = PollSchedule::new(Instant::now(), has_cached_models);
    if fresh_status {
        sched.next_key_at = Instant::now() + jittered(60, store::now_unix());
    }
    let wants_key = mode == PanelMode::Sidebar;
    let is_popup = mode == PanelMode::ModelsPopup;

    ratatui::run(|term| -> Result<()> {
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut last_mtime_check = Instant::now();

        loop {
            let now = Instant::now();
            if let Some(RestartModal::Running {
                items,
                finished_at: Some(fin),
                model,
            }) = &app.restart
            {
                let any_failed = items.iter().any(|it| it.state == RestartItemState::Failed);
                if !any_failed && fin.elapsed() >= Duration::from_millis(1500) {
                    let msg = app.applied_toast(model);
                    app.restart = None;
                    app.notice = Some((msg, false));
                    dirty = true;
                    if is_popup {
                        return Ok(());
                    }
                }
            }

            if last_mtime_check.elapsed() >= Duration::from_millis(500) {
                last_mtime_check = now;
                let sm = store::file_mtime(&state_path);
                if sm != last_state_mtime {
                    last_state_mtime = sm;
                    if let Ok(st) = State::load(dir)
                        && let Some(new_id) = st.last.as_deref()
                        && new_id != app.key_id
                    {
                        app.key_id = new_id.to_string();
                        app.key_label = st.key_label(new_id).unwrap_or(new_id).to_string();
                        app.key_error = None;
                        sched.auth_stopped = false;
                        sched.key_failures = 0;
                        sched.next_key_at = now;
                        sched.next_models_at = now;
                        dirty = true;
                    }
                }
                let mm = store::file_mtime(&models_path);
                if mm != last_models_mtime {
                    last_models_mtime = mm;
                    app.models_active = store::load_models(dir);
                    dirty = true;
                }
            }

            let key_due =
                wants_key && !app.key_fetching && !sched.auth_stopped && now >= sched.next_key_at;
            let models_due =
                !app.models_fetching && !sched.auth_stopped && now >= sched.next_models_at;
            if (key_due || models_due)
                && !app.key_id.is_empty()
                && (is_popup || store::is_session_active(dir))
            {
                if key_due {
                    app.key_fetching = true;
                    dirty = true;
                    spawn_fetch_key(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                }
                if models_due {
                    app.models_fetching = true;
                    dirty = true;
                    spawn_fetch_models(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                }
            }

            while let Ok(msg) = rx.try_recv() {
                dirty = true;
                let seed = store::now_unix() ^ (app.tick as u64);
                match msg {
                    PanelMsg::KeyResult(id, res) => {
                        app.key_fetching = false;
                        if id != app.key_id {
                            continue;
                        }
                        let cache = store::update_status_cache(
                            dir,
                            &id,
                            &app.key_label,
                            app.key_info.clone(),
                            res.as_ref(),
                            ja,
                        );
                        app.key_label = cache.label;
                        app.key_updated_at = cache.updated_at;
                        match res {
                            Ok(info) => {
                                app.key_info = Some(info);
                                app.key_error = None;
                                sched.on_key_ok(Instant::now(), seed);
                            }
                            Err(e) => {
                                sched.on_key_err(Instant::now(), &e, seed);
                                app.key_error = Some(e);
                            }
                        }
                    }
                    PanelMsg::ModelsResult(res) => {
                        app.models_fetching = false;
                        match res {
                            Ok(ids) => {
                                let _ = store::save_models_cache(dir, &ids);
                                let _ = launch::write_pi(
                                    dir,
                                    &ids,
                                    app.models_active.active.as_deref(),
                                );
                                app.catalog = ids;
                                app.models_error = None;
                                app.sync_selection();
                                sched.on_models_done(Instant::now(), true, seed);
                            }
                            Err(e) => {
                                if e.is_auth() {
                                    sched.auth_stopped = true;
                                }
                                app.models_error = Some(e);
                                sched.on_models_done(Instant::now(), false, seed);
                            }
                        }
                    }
                    PanelMsg::HarnessesDetected { model, harnesses } => {
                        app.open_restart_confirm(model, harnesses);
                    }
                    PanelMsg::RestartUpdate { idx, state } => {
                        if let Some(RestartModal::Running { items, .. }) = &mut app.restart
                            && let Some(it) = items.get_mut(idx)
                        {
                            it.state = state;
                        }
                    }
                    PanelMsg::RestartAllDone => {
                        app.restarting = false;
                        if let Some(RestartModal::Running { finished_at, .. }) = &mut app.restart {
                            *finished_at = Some(Instant::now());
                        }
                    }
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
                    store::touch_activity(dir);
                    dirty = true;
                    app.on_key(k)
                }
                _ => PanelAction::None,
            };
            match action {
                PanelAction::None => {}
                PanelAction::Close => return Ok(()),
                PanelAction::Refresh => {
                    let now = Instant::now();
                    if sched.can_manual_refresh(now) {
                        sched.last_manual_refresh = Some(now);
                        sched.auth_stopped = false;
                        if wants_key && !app.key_fetching && !app.key_id.is_empty() {
                            app.key_fetching = true;
                            spawn_fetch_key(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                        }
                        if !app.models_fetching && !app.key_id.is_empty() {
                            app.models_fetching = true;
                            spawn_fetch_models(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                        }
                    }
                }
                PanelAction::SelectModel(id) => {
                    let next = Models {
                        active: Some(id.clone()),
                        fetched: true,
                    };
                    match launch::apply_models(dir, &next) {
                        Ok(()) => {
                            app.models_active = next;
                            last_models_mtime = store::file_mtime(&models_path);
                            if app.restarting {
                                app.notice = Some((app.applied_toast(&id), false));
                            } else {
                                spawn_detect_harnesses(dir.to_path_buf(), id, tx.clone());
                            }
                        }
                        Err(e) => app.notice = Some((format!("✗ {e}"), true)),
                    }
                }
                PanelAction::StartRestart(targets) => {
                    spawn_restart_harnesses(dir.to_path_buf(), targets, tx.clone());
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::HarnessKind;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn render_panel(app: &mut PanelApp, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| app.render(f)).unwrap();
        crate::tui::tests::buf_to_string(term.backend().buffer(), w, h)
    }

    #[test]
    fn poll_schedule_stops_on_auth_and_backs_off() {
        let now = Instant::now();
        let mut s = PollSchedule::new(now, true);
        s.on_key_err(now, &GatewayError::Network(false), 42);
        assert!((48..=72).contains(&s.next_key_at.duration_since(now).as_secs()));
        s.on_key_err(now, &GatewayError::Network(false), 42);
        assert!((96..=144).contains(&s.next_key_at.duration_since(now).as_secs()));
        s.on_key_err(now, &GatewayError::RateLimited(Some(180)), 42);
        assert!((144..=216).contains(&s.next_key_at.duration_since(now).as_secs()));
        s.on_key_err(now, &GatewayError::Auth(401), 42);
        assert!(s.auth_stopped);
        s.on_key_ok(now, 42);
        assert!(!s.auth_stopped && s.key_failures == 0);
    }

    #[test]
    fn unified_sidebar_stable_order_toast_and_narrow_footers() {
        let st = State {
            keys: vec![store::SavedKey {
                id: "k1".into(),
                label: "dev-project-key".into(),
            }],
            last: Some("k1".into()),
            ..State::default()
        };
        let catalog = vec![
            "alibaba/qwen3-32b".into(),
            "openai/gpt-oss-20b".into(),
            "claude-opus-5-5".into(),
            "claude-sonnet-5-5".into(),
            "openai/gpt-6-sol".into(),
        ];
        let cache = StatusCache {
            key_id: "k1".into(),
            label: "dev-project-key".into(),
            info: Some(KeyInfo {
                label: "dev-project-key".into(),
                limit: Some(5000.0),
                limit_remaining: Some(3750.0),
                limit_reset: Some("monthly".into()),
                usage: Some(1250.0),
                expires_at: Some("2027-03-31T00:00:00Z".into()),
            }),
            error_short: None,
            auth_failed: false,
            updated_at: store::now_unix(),
        };
        let mut app = PanelApp::new(
            true,
            Theme::light(),
            PanelMode::Sidebar,
            &st,
            Models {
                active: Some("claude-sonnet-5-5".into()),
                fetched: true,
            },
            Some(cache),
            catalog,
        );
        // M3: stable order (Claude -> OpenAI -> others), initial cursor on active model.
        let ordered: Vec<&str> = app
            .filtered_models()
            .into_iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            ordered,
            vec![
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "openai/gpt-6-sol",
                "alibaba/qwen3-32b",
            ]
        );
        assert_eq!(app.list.selected(), Some(1));

        let out = render_panel(&mut app, 34, 34);
        assert!(out.contains("GATEWAY"), "{out}");
        assert!(out.contains("¥3,750"), "{out}");
        assert!(out.contains("25%"), "{out}");
        assert!(out.contains("MODELS (4)"), "excluded gpt-oss-20b: {out}");
        assert!(!out.contains("gpt-oss-20b"), "{out}");
        assert!(!out.contains("組織残高"), "no org balance noise: {out}");
        assert!(!out.contains("[C  P]"), "no compat badges: {out}");
        assert!(out.contains("▎ ● claude-sonnet-5-5"), "{out}");

        // M4-b & R3: small-context toast stays readable on 34-col sidebar.
        app.notice = Some((app.applied_toast("alibaba/qwen3-32b"), false));
        let with_toast = render_panel(&mut app, 34, 34);
        assert!(with_toast.contains("文脈"), "{with_toast}");

        // M3: selecting index 0 does not jump cursor away from index 0.
        app.on_key(key(KeyCode::Up));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            PanelAction::SelectModel("claude-opus-5-5".into())
        );
        app.models_active.active = Some("claude-opus-5-5".into());
        assert_eq!(app.selected_model().as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn restart_modal_safety_gates_and_m2_r3_narrow_esc_visibility() {
        let st = State::default();
        let mut app = PanelApp::new(
            false,
            Theme::dark(),
            PanelMode::ModelsPopup,
            &st,
            Models {
                active: Some("claude-opus-5-5".into()),
                fetched: true,
            },
            None,
            vec!["claude-opus-5-5".into(), "alibaba/qwen3-32b".into()],
        );
        // M2 & R3: 80x24 English popup (inner ~44 cols) MUST keep Esc visible.
        let pop_en = render_panel(&mut app, 44, 18);
        assert!(pop_en.contains("Esc"), "popup must keep Esc: {pop_en}");

        // Blocked cannot be toggled on by Space; idle defaults on, working defaults off.
        app.ja = true;
        app.open_restart_confirm(
            "claude-sonnet-5-5".into(),
            vec![
                RunningHarness {
                    pane_id: "w1:p1".into(),
                    harness: HarnessKind::Claude,
                    status: HarnessStatus::Idle,
                    location: "Tab 1 · lolipoper".into(),
                    resume_cmd: "claude --continue".into(),
                },
                RunningHarness {
                    pane_id: "w1:p2".into(),
                    harness: HarnessKind::Codex,
                    status: HarnessStatus::Blocked,
                    location: "Tab 2 · api-server".into(),
                    resume_cmd: "codex resume --last".into(),
                },
            ],
        );
        // M2 & R3: 34-col sidebar RestartModal MUST keep full "Esc  中止" without mid-word clipping.
        let narrow_modal = render_panel(&mut app, 34, 34);
        assert!(
            narrow_modal.contains("Esc  中止"),
            "narrow modal must show full Esc 中止: {narrow_modal}"
        );
        assert!(
            !narrow_modal.contains("Esc  閉 "),
            "narrow modal must not truncate Esc label: {narrow_modal}"
        );

        // Try toggling blocked item -> must stay unchecked!
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char(' ')));
        let act = app.on_key(key(KeyCode::Enter));
        let PanelAction::StartRestart(targets) = act else {
            panic!("expected StartRestart, got {act:?}");
        };
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].1.pane_id, "w1:p1");
        assert!(app.restarting);

        // Sec #7: popup refuses to close while restarting is in progress.
        assert_eq!(app.on_key(key(KeyCode::Esc)), PanelAction::None);
    }
}
