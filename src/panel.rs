//! herdr unified right-side panel (`sidebar`: Gateway + Models in one zero-void pane)
//! and `Ctrl+B m` model-picker popup (`models --popup`), with running-harness auto-resume.
//!
//! Security & SRE invariants (N-01..N-05, SRE 3.1/3.2):
//! - Never keeps raw API keys in memory across polls; reads from key storage per request.
//! - Read-only with respect to `state.json` (no key add/delete/secret input inside herdr).
//! - Stops auto-polling on 401/403 or when idle/detached; backs off with jitter.

use crate::gateway::{self, BudgetState, GatewayError, KeyInfo};
use crate::launch::{self, RunningHarness};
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
    Block, BorderType, Clear, HighlightSpacing, LineGauge, List, ListItem, ListState, Padding,
    Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Sidebar,
    Models { popup: bool },
}

impl PanelMode {
    fn is_popup(self) -> bool {
        matches!(self, Self::Models { popup: true })
    }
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
            list: ListState::default(),
            tick: 0,
        };
        app.sync_selection();
        app
    }

    fn s<'a>(&self, ja: &'a str, en: &'a str) -> &'a str {
        if self.ja { ja } else { en }
    }

    /// Prioritizes the active model, then Claude/Anthropic, then OpenAI, then others,
    /// preserving gateway order within each tier and hiding excluded models.
    pub fn filtered_models(&self) -> Vec<&String> {
        let mut items: Vec<&String> = self
            .catalog
            .iter()
            .filter(|id| !gateway::is_excluded_model(id) && smart_case_contains(id, &self.search))
            .collect();
        items.sort_by_key(|id| {
            if self.is_model_active(id) {
                0
            } else if launch::is_claude_model(id) {
                1
            } else if id.starts_with("openai/") {
                2
            } else {
                3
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

    pub fn applied_toast(&self, model: &str) -> String {
        if gateway::is_small_context_model(model) {
            if self.ja {
                format!("✓ {model} に変更 · 文脈長が小さく Claude Code で溢れることがあります")
            } else {
                format!("✓ Switched to {model} · Small context window may overflow in Claude Code")
            }
        } else if self.ja {
            format!("✓ {model} に変更しました (次回起動から反映)")
        } else {
            format!("✓ Switched to {model} (applies on next launch)")
        }
    }

    pub fn open_restart_confirm(&mut self, model: String, harnesses: Vec<RunningHarness>) {
        if harnesses.is_empty() {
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
        self.key_fetching
            || self.models_fetching
            || matches!(
                self.restart,
                Some(RestartModal::Running {
                    finished_at: None,
                    ..
                })
            )
    }

    pub fn on_key(&mut self, k: KeyEvent) -> PanelAction {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            if self.restart.is_some() {
                self.restart = None;
                return PanelAction::None;
            }
            return if self.mode.is_popup() {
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
                            {
                                it.checked = !it.checked;
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('n') => {
                            let m = model.clone();
                            self.restart = None;
                            self.notice = Some((self.applied_toast(&m), false));
                        }
                        KeyCode::Enter => {
                            let selected: Vec<(usize, RunningHarness)> = items
                                .iter()
                                .enumerate()
                                .filter(|(_, it)| it.checked)
                                .map(|(i, it)| (i, it.target.clone()))
                                .collect();
                            if selected.is_empty() {
                                let m = model.clone();
                                self.restart = None;
                                self.notice = Some((self.applied_toast(&m), false));
                                return PanelAction::None;
                            }
                            let next_items: Vec<RestartItem> = items
                                .iter()
                                .map(|it| RestartItem {
                                    target: it.target.clone(),
                                    checked: it.checked,
                                    state: if it.checked {
                                        RestartItemState::Pending
                                    } else {
                                        RestartItemState::Skipped
                                    },
                                })
                                .collect();
                            let m = model.clone();
                            self.restart = Some(RestartModal::Running {
                                model: m,
                                items: next_items,
                                finished_at: None,
                            });
                            return PanelAction::StartRestart(selected);
                        }
                        _ => {}
                    }
                }
                RestartModal::Running { finished_at, .. } => {
                    let done = finished_at.is_some();
                    if matches!(k.code, KeyCode::Esc)
                        || (done && matches!(k.code, KeyCode::Enter | KeyCode::Char('q')))
                    {
                        self.restart = None;
                        if self.mode.is_popup() && done {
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
                } else if self.mode.is_popup() {
                    return PanelAction::Close;
                }
            }
            KeyCode::Char('q') if self.mode.is_popup() => return PanelAction::Close,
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
            PanelMode::Models { .. } => self.render_popup_models(f, inner),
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

    /// `Ctrl+B m` model-picker popup (`models --popup`).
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
        if let Some(err) = &self.key_error
            && err.is_auth()
        {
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

    fn render_gateway_section(&self, f: &mut Frame, area: Rect, compact: bool) {
        let w = area.width as usize;
        let spin = SPINNER[self.tick % SPINNER.len()];
        let age = if self.key_fetching {
            spin.to_string()
        } else if self.key_updated_at == 0 {
            String::new()
        } else {
            format!("{} ↻", store::age_label(self.key_updated_at, self.ja))
        };

        // Row 0: `GATEWAY` left + `<age> ↻` right
        let header_line = {
            let left = "GATEWAY";
            let gap = w.saturating_sub(left.width() + age.width()).max(1);
            Line::from(vec![
                Span::styled(left, self.theme.text_muted.add_modifier(Modifier::BOLD)),
                Span::raw(" ".repeat(gap)),
                Span::styled(age, self.theme.text_muted),
            ])
        };

        let active_model = self.models_active.active.as_deref().unwrap_or("-");

        if compact {
            let mut lines = vec![header_line];
            let budget = match &self.key_info {
                Some(info) => match info.budget_state() {
                    BudgetState::NoLimit => format!(
                        "{} {}",
                        self.s("利用", "Used"),
                        yen(info.usage.unwrap_or(0.0))
                    ),
                    BudgetState::Exhausted => self.s("上限到達", "Limit reached").into(),
                    _ => {
                        let lim = info.limit.unwrap_or(0.0);
                        let usage = info.usage.unwrap_or(0.0);
                        let rem = info.remaining().unwrap_or(0.0);
                        let pct = if lim > 0.0 {
                            ((usage / lim) * 100.0).clamp(0.0, 100.0)
                        } else {
                            100.0
                        };
                        if self.ja {
                            format!("残 {} ({pct:.0}%)", yen(rem))
                        } else {
                            format!("{} left ({pct:.0}%)", yen(rem))
                        }
                    }
                },
                None => self.key_label.clone(),
            };
            lines.push(Line::styled(
                truncate_width(&format!("{} · {budget}", self.key_label), w),
                self.theme.text_primary,
            ));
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
            lines.push(exp_line);
            lines.push(Line::styled(
                truncate_width(active_model, w),
                self.theme.accent_brand,
            ));
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        let lbl = |ja: &str, en: &str| {
            let s = if self.ja { ja } else { en };
            let pad = 10usize.saturating_sub(s.width());
            format!("{s}{}", " ".repeat(pad))
        };
        let val_w = w.saturating_sub(10).max(8);

        // Auth error state
        if let Some(err) = &self.key_error
            && err.is_auth()
        {
            let lines = vec![
                header_line,
                Line::from(vec![
                    Span::styled(lbl("キー", "Key"), self.theme.text_muted),
                    Span::styled(
                        truncate_width(&self.key_label, val_w),
                        self.theme.text_primary.add_modifier(Modifier::BOLD),
                    ),
                ]),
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
                Line::from(vec![
                    Span::styled(lbl("モデル", "Model"), self.theme.text_muted),
                    Span::styled(truncate_width(active_model, val_w), self.theme.accent_brand),
                ]),
            ];
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        // Loading / initial error without cached info
        let Some(info) = &self.key_info else {
            let status_line = if self.key_fetching {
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
            let lines = vec![
                header_line,
                Line::from(vec![
                    Span::styled(lbl("キー", "Key"), self.theme.text_muted),
                    Span::styled(
                        truncate_width(&self.key_label, val_w),
                        self.theme.text_primary.add_modifier(Modifier::BOLD),
                    ),
                ]),
                status_line,
                Line::from(vec![
                    Span::styled(lbl("モデル", "Model"), self.theme.text_muted),
                    Span::styled(truncate_width(active_model, val_w), self.theme.accent_brand),
                ]),
            ];
            f.render_widget(Paragraph::new(lines), area);
            return;
        };

        let stale = self.key_error.is_some();
        let usage = info.usage.unwrap_or(0.0);
        let (exp_str, exp_st) = format_expiry(info, self.ja, &self.theme, true);

        let key_row = Line::from(vec![
            Span::styled(lbl("キー", "Key"), self.theme.text_muted),
            Span::styled(
                truncate_width(&self.key_label, val_w),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
        ]);
        let exp_row = Line::from(vec![
            Span::styled(lbl("期限", "Expires"), self.theme.text_muted),
            Span::styled(
                truncate_width(&exp_str, val_w),
                if stale { self.theme.text_muted } else { exp_st },
            ),
        ]);
        let model_row = Line::from(vec![
            Span::styled(lbl("モデル", "Model"), self.theme.text_muted),
            Span::styled(truncate_width(active_model, val_w), self.theme.accent_brand),
        ]);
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
            let mut lines = vec![
                header_line,
                key_row,
                Line::from(vec![
                    Span::styled(lbl("利用額", "Used"), self.theme.text_muted),
                    Span::styled(
                        truncate_width(
                            &if self.ja {
                                format!("{} (上限なし)", yen(usage))
                            } else {
                                format!("{} (no limit)", yen(usage))
                            },
                            val_w,
                        ),
                        if stale {
                            self.theme.text_muted
                        } else {
                            self.theme.text_primary.add_modifier(Modifier::BOLD)
                        },
                    ),
                ]),
                exp_row,
                model_row,
            ];
            if let Some(off) = offline_row {
                lines.push(off);
            }
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        // Limited key: render top 3 rows, Ratatui LineGauge (row 3), and bottom rows.
        let (lim, rem) = (info.limit.unwrap_or(0.0), info.remaining().unwrap_or(0.0));
        let ratio = if lim > 0.0 {
            (usage / lim).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let bs = info.budget_state();
        let (rem_val, rem_st, fill_st) = match bs {
            BudgetState::Exhausted => (
                self.s("上限到達", "Limit reached").to_string(),
                self.theme.status_error.add_modifier(Modifier::BOLD),
                self.theme.status_error,
            ),
            BudgetState::Low => (
                yen(rem),
                self.theme.status_warn.add_modifier(Modifier::BOLD),
                self.theme.status_warn,
            ),
            _ => (
                yen(rem),
                self.theme.status_ok.add_modifier(Modifier::BOLD),
                self.theme.accent_brand,
            ),
        };
        let rem_row = Line::from(vec![
            Span::styled(lbl("上限残", "Left"), self.theme.text_muted),
            Span::styled(
                truncate_width(&rem_val, val_w),
                if stale { self.theme.text_muted } else { rem_st },
            ),
        ]);

        let [top_a, gauge_a, bot_a] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Min(3),
        ])
        .areas(area);

        f.render_widget(Paragraph::new(vec![header_line, key_row, rem_row]), top_a);

        let gauge = LineGauge::default()
            .filled_symbol(symbols::line::THICK_HORIZONTAL)
            .unfilled_symbol(symbols::line::HORIZONTAL)
            .filled_style(if stale {
                self.theme.text_muted
            } else {
                fill_st
            })
            .unfilled_style(self.theme.border_subtle)
            .ratio(ratio)
            .label(Span::styled(
                format!("{:>3.0}%", ratio * 100.0),
                self.theme.text_muted,
            ));
        f.render_widget(gauge, gauge_a);

        let mut used_val = format!("{} / {}", yen(usage), yen(lim));
        if let Some(reset) = info.reset_label(self.ja) {
            let with_r = format!("{used_val} ({reset})");
            if with_r.width() <= val_w {
                used_val = with_r;
            }
        }
        let used_row = Line::from(vec![
            Span::styled(lbl("利用", "Used"), self.theme.text_muted),
            Span::styled(truncate_width(&used_val, val_w), self.theme.text_muted),
        ]);
        let mut bot_lines = vec![used_row, exp_row, model_row];
        if let Some(off) = offline_row {
            bot_lines.push(off);
        }
        f.render_widget(Paragraph::new(bot_lines), bot_a);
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

        let head_h = u16::from(show_heading);
        let search_h: u16 = if compact { 1 } else { 3 };
        let gap_h = u16::from(!compact);
        let notice_h = u16::from(notice.is_some());

        let [head_a, search_a, gap_a, list_a, notice_a, sep_a, foot_a] = Layout::vertical([
            Constraint::Length(head_h),
            Constraint::Length(search_h),
            Constraint::Length(gap_h),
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

        // Search input (rounded box on standard size, 1-line in compact) with real cursor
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
            let sblock = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(if self.searching {
                    self.theme.border_focus
                } else {
                    self.theme.border_subtle
                })
                .style(self.theme.surface)
                .padding(Padding::horizontal(1));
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
            // Rail ("▎ ") = 2 cols + active dot ("● " / "  ") = 2 cols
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
                Paragraph::new(Line::styled(truncate_width(&txt, w), st)),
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
        } else if self.mode.is_popup() {
            vec![
                ("Enter", self.s("適用", "apply")),
                ("/", self.s("検索", "search")),
                ("r", self.s("更新", "refresh")),
                ("Esc", self.s("閉", "close")),
            ]
        } else {
            vec![
                ("Enter", self.s("適用", "apply")),
                ("/", self.s("検索", "search")),
                ("r", self.s("更新", "refresh")),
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
        let compact = area.width < 58;
        let Some(modal) = &mut self.restart else {
            return;
        };
        match modal {
            RestartModal::Confirm { model, items, list } => {
                let any_busy = items.iter().any(|it| it.target.status.is_busy());
                let small_ctx = gateway::is_small_context_model(model);
                let extra_notes = u16::from(any_busy) + u16::from(small_ctx);
                let checked_count = items.iter().filter(|it| it.checked).count();
                let base_h = if compact { 7 } else { 9 };
                let desired_h = base_h + items.len().min(6) as u16 + extra_notes;
                let rect = theme::centered_rect(area, 74, desired_h);
                f.render_widget(Clear, rect);
                let block = self.theme.modal_block(
                    if self.ja {
                        " モデルを適用して再開 "
                    } else {
                        " Restart & Resume with New Model "
                    },
                    true,
                    compact,
                );
                let inner = block.inner(rect);
                f.render_widget(block, rect);
                let iw = inner.width as usize;

                let [head_a, list_a, note_a, foot_a] = Layout::vertical([
                    Constraint::Length(3),
                    Constraint::Min(1),
                    Constraint::Length(extra_notes + u16::from(extra_notes > 0)),
                    Constraint::Length(1),
                ])
                .areas(inner);

                let (h1, h2) = if iw < 44 {
                    (
                        if self.ja {
                            format!("適用: {model}")
                        } else {
                            format!("Model: {model}")
                        },
                        if self.ja {
                            "稼働中を再開しますか？"
                        } else {
                            "Restart running CLIs?"
                        },
                    )
                } else {
                    (
                        if self.ja {
                            format!("モデルを {model} に変更しました。")
                        } else {
                            format!("Switched model to {model}.")
                        },
                        if self.ja {
                            "稼働中のハーネスを再起動して会話を続けますか？"
                        } else {
                            "Restart running harnesses and continue their conversations?"
                        },
                    )
                };
                let head = vec![
                    Line::styled(
                        truncate_width(&h1, iw),
                        self.theme.text_primary.add_modifier(Modifier::BOLD),
                    ),
                    Line::styled(truncate_width(h2, iw), self.theme.text_muted),
                ];
                f.render_widget(Paragraph::new(head), head_a);

                let rows: Vec<ListItem> = items
                    .iter()
                    .map(|it| {
                        let box_s = if it.checked { "[x] " } else { "[ ] " };
                        let cli = it.target.harness.cli_name();
                        let st_lbl = it.target.status.label(self.ja);
                        let st_style = if it.target.status.is_busy() {
                            self.theme.status_warn
                        } else {
                            self.theme.status_ok
                        };
                        if iw < 54 {
                            let line = if iw < 34 {
                                format!("{box_s}{cli} ({st_lbl})")
                            } else {
                                let tab_short = it
                                    .target
                                    .location
                                    .split(" · ")
                                    .next()
                                    .unwrap_or(&it.target.location);
                                format!("{box_s}{cli} · {tab_short} ({st_lbl})")
                            };
                            ListItem::new(Line::styled(
                                truncate_width(&line, iw.saturating_sub(2)),
                                if it.target.status.is_busy() {
                                    self.theme.status_warn
                                } else {
                                    self.theme.text_primary
                                },
                            ))
                        } else {
                            let loc = truncate_width(&it.target.location, 18);
                            let loc_pad = " ".repeat(18usize.saturating_sub(loc.width()));
                            let cli_pad = " ".repeat(8usize.saturating_sub(cli.width()));
                            let st_pad = " ".repeat(10usize.saturating_sub(st_lbl.width()));
                            ListItem::new(Line::from(vec![
                                Span::styled(box_s, self.theme.accent_brand),
                                Span::styled(
                                    format!("{cli}{cli_pad}"),
                                    self.theme.text_primary.add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(format!("{loc}{loc_pad} "), self.theme.text_muted),
                                Span::styled(format!("{st_lbl}{st_pad}"), st_style),
                                Span::styled(
                                    truncate_width(&it.target.resume_cmd, iw.saturating_sub(44)),
                                    self.theme.text_muted,
                                ),
                            ]))
                        }
                    })
                    .collect();
                let lwidget = List::new(rows)
                    .highlight_symbol(self.theme.rail())
                    .highlight_spacing(HighlightSpacing::Always)
                    .highlight_style(self.theme.row_selected);
                f.render_stateful_widget(lwidget, list_a, list);

                if extra_notes > 0 {
                    let mut notes = Vec::new();
                    if any_busy {
                        notes.push(Line::styled(
                            truncate_width(
                                if self.ja {
                                    "※ 応答中のハーネスは初期オフです (Space で切替)"
                                } else {
                                    "Working harnesses are unchecked by default (Space to toggle)."
                                },
                                iw,
                            ),
                            self.theme.status_warn,
                        ));
                    }
                    if small_ctx {
                        notes.push(Line::styled(
                            truncate_width(
                                if self.ja {
                                    "※ 文脈長が小さく Claude Code で溢れることがあります"
                                } else {
                                    "Note: Small context window may overflow in Claude Code."
                                },
                                iw,
                            ),
                            self.theme.text_muted,
                        ));
                    }
                    f.render_widget(Paragraph::new(notes), note_a);
                }

                let foot = if iw < 44 {
                    self.theme.keycap_footer(
                        &[
                            ("Enter", if self.ja { "再開" } else { "go" }),
                            ("Space", if self.ja { "切替" } else { "tog" }),
                            ("Esc", if self.ja { "閉" } else { "skip" }),
                        ],
                        iw,
                    )
                } else {
                    let enter_lbl = if self.ja {
                        format!("選択中を再開 ({checked_count}件)")
                    } else {
                        format!("restart checked ({checked_count})")
                    };
                    self.theme.keycap_footer(
                        &[
                            ("Enter", &enter_lbl),
                            ("Space", if self.ja { "切替" } else { "toggle" }),
                            (
                                "Esc",
                                if self.ja {
                                    "再起動せず閉じる"
                                } else {
                                    "skip"
                                },
                            ),
                        ],
                        iw,
                    )
                };
                f.render_widget(Paragraph::new(foot), foot_a);
            }
            RestartModal::Running {
                items, finished_at, ..
            } => {
                let rect = theme::centered_rect(area, 72, 6 + items.len().min(6) as u16);
                f.render_widget(Clear, rect);
                let title = if finished_at.is_some() {
                    if self.ja {
                        " ハーネスを再開しました "
                    } else {
                        " Harness Resume Complete "
                    }
                } else if self.ja {
                    " ハーネスを再開中 "
                } else {
                    " Restarting Harnesses "
                };
                let block = self.theme.modal_block(title, true, compact);
                let inner = block.inner(rect);
                f.render_widget(block, rect);
                let iw = inner.width as usize;

                let [rows_a, foot_a] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
                let spin = SPINNER[self.tick % SPINNER.len()];
                let lines: Vec<Line> = items
                    .iter()
                    .map(|it| {
                        let cli = it.target.harness.cli_name();
                        let (icon, st_style, detail) = match it.state {
                            RestartItemState::Pending => (
                                "·",
                                self.theme.text_muted,
                                if self.ja {
                                    "待機中…"
                                } else {
                                    "pending…"
                                }
                                .to_string(),
                            ),
                            RestartItemState::Skipped => (
                                "·",
                                self.theme.text_muted,
                                if self.ja { "スキップ" } else { "skipped" }.to_string(),
                            ),
                            RestartItemState::WaitingShell(secs) => (
                                spin,
                                self.theme.accent_brand,
                                if self.ja {
                                    format!("シェル復帰を待機中… ({secs}s)")
                                } else {
                                    format!("Waiting for shell… ({secs}s)")
                                },
                            ),
                            RestartItemState::Resumed => (
                                "✓",
                                self.theme.status_ok,
                                if self.ja {
                                    format!("再開しました ({})", it.target.resume_cmd)
                                } else {
                                    format!("resumed ({})", it.target.resume_cmd)
                                },
                            ),
                            RestartItemState::Failed => (
                                "!",
                                self.theme.status_warn,
                                if self.ja {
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
                            let loc = truncate_width(&it.target.location, 16);
                            let loc_pad = " ".repeat(16usize.saturating_sub(loc.width()));
                            let cli_pad = " ".repeat(8usize.saturating_sub(cli.width()));
                            format!("{icon} {cli}{cli_pad}{loc}{loc_pad} {detail}")
                        };
                        Line::styled(truncate_width(&text, iw), st_style)
                    })
                    .collect();
                f.render_widget(Paragraph::new(lines), rows_a);

                let foot = if finished_at.is_some() {
                    self.theme.keycap_footer(
                        &[("Enter / Esc", if self.ja { "閉じる" } else { "close" })],
                        iw,
                    )
                } else {
                    self.theme.keycap_footer(
                        &[(
                            "Esc",
                            if self.ja {
                                "バックグラウンドで続行"
                            } else {
                                "continue in background"
                            },
                        )],
                        iw,
                    )
                };
                f.render_widget(Paragraph::new(foot), foot_a);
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

pub fn run(dir: &Path, mode_str: &str, popup: bool) -> Result<()> {
    let mode = match mode_str {
        "sidebar" | "status" | "combined" => PanelMode::Sidebar,
        "models" => PanelMode::Models { popup },
        _ => return Err(format!("unknown panel mode: {mode_str}").into()),
    };
    let theme = Theme::detect();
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

    ratatui::run(|term| -> Result<()> {
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut last_mtime_check = Instant::now();

        loop {
            let now = Instant::now();
            // Auto-close RestartModal::Running after 1.5s when all selected harnesses resumed cleanly.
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
                    if popup {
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
                && (popup || store::is_session_active(dir))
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
                            spawn_detect_harnesses(dir.to_path_buf(), id, tx.clone());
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
    use crate::launch::{HarnessKind, HarnessStatus};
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
    fn unified_sidebar_renders_gateway_gauge_and_single_model_no_v1_noise() {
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
            "claude-sonnet-5-5".into(),
            "claude-opus-5-5".into(),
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
        let out = render_panel(&mut app, 44, 34);
        assert!(out.contains("GATEWAY"), "{out}");
        assert!(out.contains("¥3,750"), "{out}");
        assert!(out.contains("25%"), "{out}");
        assert!(out.contains("MODELS (4)"), "excluded gpt-oss-20b: {out}");
        assert!(!out.contains("gpt-oss-20b"), "{out}");
        assert!(!out.contains("組織残高"), "no org balance noise: {out}");
        assert!(!out.contains("[C  P]"), "no compat badges: {out}");
        assert!(!out.contains("高性能"), "no presets: {out}");
        assert!(out.contains("▎ ● claude-sonnet-5-5"), "{out}");
        // Enter selects model directly without per-CLI confirmation bar
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            PanelAction::SelectModel("claude-sonnet-5-5".into())
        );
        // Active model is ordered first, then claude, then openai, then others
        let ordered: Vec<&str> = app
            .filtered_models()
            .into_iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            ordered,
            vec![
                "claude-sonnet-5-5",
                "claude-opus-5-5",
                "openai/gpt-6-sol",
                "alibaba/qwen3-32b",
            ]
        );
    }

    #[test]
    fn restart_modal_defaults_idle_on_and_working_off_and_small_ctx_toast() {
        let st = State::default();
        let mut app = PanelApp::new(
            true,
            Theme::dark(),
            PanelMode::Models { popup: true },
            &st,
            Models {
                active: Some("claude-opus-5-5".into()),
                fetched: true,
            },
            None,
            vec!["claude-opus-5-5".into(), "alibaba/qwen3-32b".into()],
        );
        assert!(
            app.applied_toast("alibaba/qwen3-32b")
                .contains("文脈長が小さく")
        );
        assert!(
            !app.applied_toast("claude-opus-5-5")
                .contains("文脈長が小さく")
        );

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
                    status: HarnessStatus::Working,
                    location: "Tab 2 · api-server".into(),
                    resume_cmd: "codex resume --last".into(),
                },
            ],
        );
        let modal_out = render_panel(&mut app, 80, 24);
        assert!(modal_out.contains("[x] claude"), "{modal_out}");
        assert!(modal_out.contains("[ ] codex"), "{modal_out}");
        assert!(modal_out.contains("選択中を再開 (1件)"), "{modal_out}");

        // Enter starts restart only for the checked idle harness.
        let act = app.on_key(key(KeyCode::Enter));
        let PanelAction::StartRestart(targets) = act else {
            panic!("expected StartRestart, got {act:?}");
        };
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].1.pane_id, "w1:p1");
    }
}
