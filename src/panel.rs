//! herdr right-side panels: Gateway status (`status`), supported models & batch switch
//! (`models`, also used by `Ctrl+B m --popup`), and merged single-pane fallback (`combined`).
//!
//! Security & SRE invariants (N-01..N-05, SRE 3.1/3.2):
//! - Never keeps raw API keys in memory across polls; reads from key storage per request.
//! - Read-only with respect to `state.json` (no key add/delete/secret input inside herdr).
//! - Stops auto-polling on 401/403 or when idle/detached; backs off with jitter.

use crate::gateway::{self, BudgetState, GatewayError, KeyInfo};
use crate::launch::{self, ModelPreset};
use crate::store::{self, Models, State, StatusCache};
use crate::tui::{
    SPINNER, bold_fg, fg, format_expiry, handle_list_nav, pad_width, poll_tui_step, truncate_width,
    yen,
};
use crate::{Result, is_ja};
use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Status,
    Models,
    Combined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelCompat {
    ClaudePi,
    CodexPi,
    PiOnly,
}

impl ModelCompat {
    fn of(id: &str) -> Self {
        if id.starts_with("claude-") {
            Self::ClaudePi
        } else if launch::codex_name(id).is_some() {
            Self::CodexPi
        } else {
            Self::PiOnly
        }
    }

    fn badge(self) -> &'static str {
        match self {
            Self::ClaudePi => "[C  P]",
            Self::CodexPi => "[ X P]",
            Self::PiOnly => "[   P]",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliFilter {
    All,
    Claude,
    Codex,
    Pi,
}

impl CliFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Claude,
            Self::Claude => Self::Codex,
            Self::Codex => Self::Pi,
            Self::Pi => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Claude => "Claude [C]",
            Self::Codex => "Codex [X]",
            Self::Pi => "pi [P]",
        }
    }

    fn matches(self, id: &str) -> bool {
        match self {
            Self::All | Self::Pi => true,
            Self::Claude => ModelCompat::of(id) == ModelCompat::ClaudePi,
            Self::Codex => ModelCompat::of(id) == ModelCompat::CodexPi,
        }
    }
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
    Apply(Models, String),
}

pub struct PanelApp {
    pub ja: bool,
    pub mode: PanelMode,
    /// True when the user pressed `m` inside `Gateway` pane to open inline model switching (R6).
    temp_models: bool,
    pub popup: bool,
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
    pub filter: CliFilter,
    pub search: String,
    pub searching: bool,
    pub confirming_model: Option<String>,
    pub notice: Option<(String, bool)>, // (text, is_error)
    pub list: ListState,
    pub tick: usize,
}

impl PanelApp {
    pub fn new(
        ja: bool,
        mode: PanelMode,
        popup: bool,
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
        let mut app = Self {
            ja,
            mode,
            temp_models: false,
            popup,
            key_id,
            key_label,
            key_info,
            key_error: None,
            key_updated_at,
            key_fetching: false,
            models_active,
            catalog: cached_models,
            models_error: None,
            models_fetching: false,
            filter: CliFilter::All,
            search: String::new(),
            searching: false,
            confirming_model: None,
            notice: None,
            list: ListState::default(),
            tick: 0,
        };
        app.sync_selection();
        app
    }

    fn s<'a>(&self, ja: &'a str, en: &'a str) -> &'a str {
        if self.ja { ja } else { en }
    }

    /// Lists matching models prioritized for daily use: active models (`◉`) first,
    /// then Claude (`[C  P]`), then Codex (`[ X P]`), then other pi-only (`[   P]`),
    /// preserving gateway order within each tier.
    pub fn filtered_models(&self) -> Vec<&String> {
        let mut items: Vec<&String> = self
            .catalog
            .iter()
            .filter(|id| self.filter.matches(id) && smart_case_contains(id, &self.search))
            .collect();
        items.sort_by_key(|id| {
            if self.is_model_active(id) {
                0
            } else {
                match ModelCompat::of(id) {
                    ModelCompat::ClaudePi => 1,
                    ModelCompat::CodexPi => 2,
                    ModelCompat::PiOnly => 3,
                }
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

    /// M7: only primary 3 CLIs (`claude` / `codex` / `pi`) get the `◉` active dot,
    /// matching the `Gateway` pane (excludes `claude_haiku`-only matches).
    fn is_model_active(&self, id: &str) -> bool {
        self.models_active.claude.as_deref() == Some(id)
            || self.models_active.pi.as_deref() == Some(id)
            || launch::codex_name(id)
                .as_deref()
                .is_some_and(|c| self.models_active.codex.as_deref() == Some(c))
    }

    pub fn on_key(&mut self, k: KeyEvent) -> PanelAction {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return if self.popup {
                PanelAction::Close
            } else {
                PanelAction::None
            };
        }
        if self.mode == PanelMode::Status && !self.temp_models {
            return match k.code {
                KeyCode::Char('r') => PanelAction::Refresh,
                KeyCode::Char('m') => {
                    self.temp_models = true;
                    PanelAction::None
                }
                KeyCode::Esc | KeyCode::Char('q') if self.popup => PanelAction::Close,
                _ => PanelAction::None,
            };
        }

        // Confirmation bar for Enter on a model row (M1: compact keys so 34-col panes never clip).
        if let Some(id) = self.confirming_model.clone() {
            let compat = ModelCompat::of(&id);
            match k.code {
                KeyCode::Esc => self.confirming_model = None,
                KeyCode::Enter => {
                    self.confirming_model = None;
                    return self.apply_for_compatible(&id);
                }
                KeyCode::Char('c') if compat == ModelCompat::ClaudePi => {
                    self.confirming_model = None;
                    return self.apply_single_cli(&id, 'c');
                }
                KeyCode::Char('x') if compat == ModelCompat::CodexPi => {
                    self.confirming_model = None;
                    return self.apply_single_cli(&id, 'x');
                }
                KeyCode::Char('p') => {
                    self.confirming_model = None;
                    return self.apply_single_cli(&id, 'p');
                }
                _ => {}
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
            KeyCode::Char('f') => {
                self.filter = self.filter.next();
                self.sync_selection();
            }
            KeyCode::Char('1') => return self.apply_preset(ModelPreset::High),
            KeyCode::Char('2') => return self.apply_preset(ModelPreset::Balanced),
            KeyCode::Char('3') => return self.apply_preset(ModelPreset::Fast),
            KeyCode::Char('0') => return self.apply_preset(ModelPreset::Default),
            KeyCode::Enter => {
                if let Some(id) = self.selected_model() {
                    self.confirming_model = Some(id);
                    self.notice = None;
                }
            }
            KeyCode::Char(ch @ ('c' | 'h' | 'x' | 'p')) => {
                if let Some(id) = self.selected_model() {
                    return self.apply_single_cli(&id, ch);
                }
            }
            KeyCode::Char('r') => return PanelAction::Refresh,
            KeyCode::Esc => {
                if !self.search.is_empty() {
                    self.search.clear();
                    self.sync_selection();
                } else if self.temp_models {
                    self.temp_models = false;
                } else if self.popup {
                    return PanelAction::Close;
                }
            }
            KeyCode::Char('q') if self.popup => return PanelAction::Close,
            _ => {}
        }
        PanelAction::None
    }

    fn apply_preset(&mut self, preset: ModelPreset) -> PanelAction {
        if self.catalog.is_empty() {
            self.notice = Some((
                self.s(
                    "✗ モデル一覧が未取得です (r で再取得)",
                    "✗ Model list is empty (press r to refresh)",
                )
                .into(),
                true,
            ));
            return PanelAction::None;
        }
        let next = launch::compute_preset(preset, &self.models_active, &self.catalog);
        // R4: unified label ("標準" / "Balanced"); M4: concise notice so "(next launch)" never clips.
        let name = match (preset, self.ja) {
            (ModelPreset::High, true) => "高性能",
            (ModelPreset::High, false) => "High",
            (ModelPreset::Balanced, true) => "標準",
            (ModelPreset::Balanced, false) => "Balanced",
            (ModelPreset::Fast, true) => "軽量",
            (ModelPreset::Fast, false) => "Fast",
            (ModelPreset::Default, true) => "既定",
            (ModelPreset::Default, false) => "Default",
        };
        let extra = if next.codex.is_none() {
            self.s(" ⋅ codex 未対応", " ⋅ no codex")
        } else {
            ""
        };
        let msg = if self.ja {
            format!("✓ {name}へ変更 (次回起動から){extra}")
        } else {
            format!("✓ Applied {name} (next launch){extra}")
        };
        PanelAction::Apply(next, msg)
    }

    fn apply_for_compatible(&mut self, id: &str) -> PanelAction {
        let mut next = self.models_active.clone();
        next.pi = Some(id.to_string());
        let who = match ModelCompat::of(id) {
            ModelCompat::ClaudePi => {
                next.claude = Some(id.to_string());
                "claude+pi"
            }
            ModelCompat::CodexPi => {
                next.codex = launch::codex_name(id);
                "codex+pi"
            }
            ModelCompat::PiOnly => "pi",
        };
        let msg = if self.ja {
            format!("✓ {who} を変更 (次回起動から)")
        } else {
            format!("✓ Updated {who} (next launch)")
        };
        PanelAction::Apply(next, msg)
    }

    fn apply_single_cli(&mut self, id: &str, which: char) -> PanelAction {
        let mut next = self.models_active.clone();
        let compat = ModelCompat::of(id);
        let applied: std::result::Result<(&str, String), (&str, &str)> = match which {
            'c' if compat == ModelCompat::ClaudePi => {
                next.claude = Some(id.into());
                Ok(("claude", id.into()))
            }
            'h' if compat == ModelCompat::ClaudePi => {
                next.claude_haiku = Some(id.into());
                Ok(("haiku", id.into()))
            }
            'c' | 'h' => Err((
                "✗ Claude は claude-* のみ対応",
                "✗ Claude only supports claude-*",
            )),
            'x' => match launch::codex_name(id) {
                Some(cx) => {
                    next.codex = Some(cx.clone());
                    Ok(("codex", cx))
                }
                None => Err((
                    "✗ Codex は openai/* のみ対応",
                    "✗ Codex only supports openai/*",
                )),
            },
            'p' => {
                next.pi = Some(id.into());
                Ok(("pi", id.into()))
            }
            _ => return PanelAction::None,
        };
        match applied {
            Ok((cli, val)) => PanelAction::Apply(
                next,
                if self.ja {
                    format!("✓ {cli}={val} (次回起動から)")
                } else {
                    format!("✓ {cli}={val} (next launch)")
                },
            ),
            Err((j, e)) => {
                self.notice = Some((self.s(j, e).into(), true));
                PanelAction::None
            }
        }
    }

    pub fn render(&mut self, f: &mut Frame) {
        let area = f.area();
        if self.temp_models {
            self.render_models(f, area);
            return;
        }
        match self.mode {
            PanelMode::Status => self.render_status(f, area),
            PanelMode::Models => self.render_models(f, area),
            PanelMode::Combined => self.render_combined(f, area),
        }
    }

    fn render_status(&self, f: &mut Frame, area: Rect) {
        // M3: actionable recovery guidance when too narrow (< 20 cols or < 4 rows).
        if area.width < 20 || area.height < 4 {
            let lines = vec![
                Line::styled(self.s("幅不足", "too narrow"), fg(Color::Yellow)),
                Line::styled(
                    self.s("^B b 左欄畳む", "^B b hide bar"),
                    fg(Color::DarkGray),
                ),
                Line::styled(self.s("^B i 閉じる", "^B i close"), fg(Color::DarkGray)),
            ];
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
            return;
        }
        // R5: pin footer 1 row at the bottom so offline lines never push it off-screen.
        let [body, foot_a] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
        let w = body.width as usize;
        let h = body.height as usize;
        let narrow = w < 30;
        let short = h < 9;
        let spin = SPINNER[self.tick % SPINNER.len()];

        let mut lines: Vec<Line> = vec![Line::from(vec![
            Span::styled(self.s("キー: ", "Key: "), fg(Color::DarkGray)),
            Span::styled(
                truncate_width(&self.key_label, w.saturating_sub(6).max(8)),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ])];

        if let Some(err) = &self.key_error
            && err.is_auth()
        {
            lines.push(Line::styled(
                self.s("✗ API キー無効/失効", "✗ API key invalid/revoked"),
                bold_fg(Color::Red),
            ));
            lines.push(Line::styled(
                self.s(
                    "再起動してキー切替 (r 再確認)",
                    "Restart to switch key (r retry)",
                ),
                fg(Color::DarkGray),
            ));
        } else if let Some(info) = &self.key_info {
            let stale = self.key_error.is_some();
            let dim = |st: Style| if stale { fg(Color::DarkGray) } else { st };
            let usage = info.usage.unwrap_or(0.0);
            match info.budget_state() {
                BudgetState::NoLimit => {
                    lines.push(Line::styled(
                        format!("{}: {}", self.s("利用額", "Usage"), yen(usage)),
                        dim(Style::default().add_modifier(Modifier::BOLD)),
                    ));
                    lines.push(Line::styled(
                        self.s("上限なし (キー上限)", "No key limit"),
                        fg(Color::DarkGray),
                    ));
                }
                bs => {
                    let (lim, rem) = (info.limit.unwrap_or(0.0), info.remaining().unwrap_or(0.0));
                    let pct = if lim > 0.0 {
                        ((usage / lim) * 100.0).clamp(0.0, 100.0)
                    } else {
                        100.0
                    };
                    let (rem_label, rem_col) = match bs {
                        BudgetState::Exhausted => {
                            (self.s("✗ 上限到達", "✗ Limit reached").into(), Color::Red)
                        }
                        BudgetState::Low => (
                            format!("! {}: {}", self.s("上限残", "Limit left"), yen(rem)),
                            Color::Yellow,
                        ),
                        _ => (
                            format!("{}: {}", self.s("上限残", "Limit left"), yen(rem)),
                            Color::Green,
                        ),
                    };
                    lines.push(Line::styled(rem_label, dim(bold_fg(rem_col))));
                    if short {
                        lines.push(Line::styled(
                            format!("{pct:.0}% ({} / {})", yen(usage), yen(lim)),
                            fg(Color::DarkGray),
                        ));
                    } else {
                        let bar_w = w.saturating_sub(8).clamp(6, 20);
                        let filled = ((pct / 100.0) * bar_w as f64).round() as usize;
                        let bar = format!(
                            "[{}{}] {:>3.0}%",
                            "#".repeat(filled.min(bar_w)),
                            "-".repeat(bar_w.saturating_sub(filled)),
                            pct
                        );
                        let bar_col = match bs {
                            BudgetState::Exhausted => Color::Red,
                            BudgetState::Low => Color::Yellow,
                            _ => Color::Cyan,
                        };
                        lines.push(Line::styled(bar, dim(fg(bar_col))));
                        // M3 + R5: omit labels when narrow so amounts never clip; localize limit_reset.
                        let mut uline = if narrow {
                            format!("{} / {}", yen(usage), yen(lim))
                        } else if self.ja {
                            format!("利用 {} / {}", yen(usage), yen(lim))
                        } else {
                            format!("Used {} / {}", yen(usage), yen(lim))
                        };
                        if let Some(reset) = info.reset_label(self.ja) {
                            let with_r = format!("{uline} ({reset})");
                            if with_r.width() <= w {
                                uline = with_r;
                            }
                        }
                        lines.push(Line::styled(truncate_width(&uline, w), fg(Color::DarkGray)));
                    }
                }
            }
            let (exp_str, exp_st) = format_expiry(info, self.ja);
            lines.push(Line::from(vec![
                Span::styled(self.s("期限: ", "Expires: "), fg(Color::DarkGray)),
                Span::styled(exp_str, dim(exp_st)),
            ]));
            if stale {
                let age = store::age_label(self.key_updated_at, self.ja);
                let msg = if self.ja {
                    format!("! オフライン ({age} ⋅ r 再試行)")
                } else {
                    format!("! Offline ({age} ⋅ r retry)")
                };
                lines.push(Line::styled(truncate_width(&msg, w), fg(Color::Yellow)));
            }
        } else if self.key_fetching {
            lines.push(Line::styled(
                format!("{spin} {}", self.s("状態を取得中…", "Fetching status…")),
                fg(Color::Cyan),
            ));
        } else if let Some(err) = &self.key_error {
            lines.push(Line::styled(
                format!("! {}", err.short_label(self.ja)),
                fg(Color::Yellow),
            ));
        }

        if short {
            let c = short_model(self.models_active.claude.as_deref());
            let x = short_model(self.models_active.codex.as_deref());
            let p = short_model(self.models_active.pi.as_deref());
            lines.push(Line::styled(
                truncate_width(&format!("C:{c} X:{x} P:{p}"), w),
                fg(Color::Cyan),
            ));
        } else {
            lines.push(Line::from(""));
            let title = if narrow {
                self.s("モデル (内のみ)", "Models (local)")
            } else {
                self.s(
                    "適用中モデル (lolipoper内のみ)",
                    "Active models (lolipoper only)",
                )
            };
            lines.push(Line::styled(truncate_width(title, w), bold_fg(Color::Cyan)));
            let c_val = self.models_active.claude.as_deref().unwrap_or("-");
            let x_val =
                self.models_active
                    .codex
                    .as_deref()
                    .unwrap_or(if self.models_active.fetched {
                        self.s("未対応", "N/A")
                    } else {
                        "-"
                    });
            let p_val = self.models_active.pi.as_deref().unwrap_or("-");
            let (lc, lx, lp) = if narrow {
                ("C:", "X:", "P:")
            } else {
                (" claude: ", " codex : ", " pi    : ")
            };
            lines.push(Line::from(truncate_width(&format!("{lc}{c_val}"), w)));
            lines.push(Line::styled(
                truncate_width(&format!("{lx}{x_val}"), w),
                if self.models_active.codex.is_none() && self.models_active.fetched {
                    fg(Color::Yellow)
                } else {
                    Style::default()
                },
            ));
            lines.push(Line::from(truncate_width(&format!("{lp}{p_val}"), w)));
        }

        if h >= 10 && !narrow {
            lines.push(Line::styled(
                self.s("※組織残高は API 非対応", "Org balance: N/A via API"),
                fg(Color::DarkGray),
            ));
        }
        f.render_widget(Paragraph::new(lines), body);

        // R4 + ponytail #8: relative age + unified Ctrl+B m label pinned to bottom row.
        let age = if self.key_updated_at == 0 {
            String::new()
        } else {
            format!("{} ⋅ ", store::age_label(self.key_updated_at, self.ja))
        };
        let mut foot = format!(
            "{age}{}",
            self.s("r 更新 ⋅ Ctrl+B m", "r refresh ⋅ Ctrl+B m")
        );
        if self.key_fetching && self.key_info.is_some() {
            foot.push_str(&format!(" {spin}"));
        }
        f.render_widget(
            Paragraph::new(Line::styled(truncate_width(&foot, w), fg(Color::DarkGray))),
            foot_a,
        );
    }

    fn render_models(&mut self, f: &mut Frame, area: Rect) {
        if area.width < 24 || area.height < 7 {
            f.render_widget(
                Paragraph::new(Line::styled(
                    self.s("Ctrl+B m で開く", "Ctrl+B m to open"),
                    fg(Color::Cyan),
                )),
                area,
            );
            return;
        }
        if self.popup || self.temp_models {
            let [title_a, body_a] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(6)]).areas(area);
            // M2: compact title when < 46 cols so "(lolipoper..." never clips.
            let title = if area.width < 46 {
                self.s("モデル切替 (lolipoper内)", "Models (lolipoper only)")
            } else {
                self.s(
                    "モデル一覧・一括変更 (lolipoper 内のみ有効)",
                    "Supported Models & Batch Switch (lolipoper only)",
                )
            };
            f.render_widget(
                Paragraph::new(Line::styled(
                    truncate_width(title, area.width as usize),
                    bold_fg(Color::Magenta),
                )),
                title_a,
            );
            self.render_models_body(f, body_a, true);
        } else {
            self.render_models_body(f, area, false);
        }
    }

    fn render_combined(&mut self, f: &mut Frame, area: Rect) {
        if area.width < 24 || area.height < 10 {
            self.render_status(f, area);
            return;
        }
        let top_h = 6.min(area.height / 2);
        let [top, sep, bottom] = Layout::vertical([
            Constraint::Length(top_h),
            Constraint::Length(1),
            Constraint::Min(4),
        ])
        .areas(area);
        self.render_status(f, top);
        f.render_widget(
            Paragraph::new(Line::styled(
                "─".repeat(area.width as usize),
                fg(Color::DarkGray),
            )),
            sep,
        );
        self.render_models_body(f, bottom, false);
    }

    fn render_models_body(&mut self, f: &mut Frame, area: Rect, show_active: bool) {
        let w = area.width as usize;
        // M2 + R4: full 4 rows (blank + 3 CLIs, no redundant heading) when >= 15 rows;
        // 1-row active summary on compact popups (80x24) so current models stay visible.
        let active_h = if !show_active {
            0
        } else if area.height >= 15 {
            4
        } else {
            1
        };
        let notice = self.current_notice(w);
        let notice_h = u16::from(notice.is_some());

        let [
            active_a,
            preset_a,
            search_a,
            sep1,
            list_a,
            sep2,
            notice_a,
            foot_a,
        ] = Layout::vertical([
            Constraint::Length(active_h),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(2),
            Constraint::Length(1),
            Constraint::Length(notice_h),
            Constraint::Length(1),
        ])
        .areas(area);

        if active_h == 4 {
            let c = self.models_active.claude.as_deref().unwrap_or("-");
            let h = self.models_active.claude_haiku.as_deref().unwrap_or("-");
            let x = self
                .models_active
                .codex
                .as_deref()
                .unwrap_or(self.s("未対応", "N/A"));
            let p = self.models_active.pi.as_deref().unwrap_or("-");
            let lines = vec![
                Line::from(""),
                Line::from(truncate_width(
                    &format!(" [C] claude : {c}  (haiku: {h})"),
                    w,
                )),
                Line::from(truncate_width(&format!(" [X] codex  : {x}"), w)),
                Line::from(truncate_width(&format!(" [P] pi     : {p}"), w)),
            ];
            f.render_widget(Paragraph::new(lines), active_a);
        } else if active_h == 1 {
            let c = short_model(self.models_active.claude.as_deref());
            let x = short_model(self.models_active.codex.as_deref());
            let p = short_model(self.models_active.pi.as_deref());
            let line = format!("{} C:{c} X:{x} P:{p}", self.s("現在", "Now"));
            f.render_widget(
                Paragraph::new(Line::styled(truncate_width(&line, w), fg(Color::DarkGray))),
                active_a,
            );
        }

        // R4: unified "標準" / "Balanced" label across all views.
        let preset_line = if w >= 52 {
            self.s(
                "一括: [1]高性能  [2]標準  [3]軽量  [0]既定",
                "Batch: [1]High  [2]Balanced  [3]Fast  [0]Default",
            )
        } else {
            self.s(
                "[1]高性能 [2]標準 [3]軽量 [0]既定",
                "[1]Hi [2]Bal [3]Fast [0]Def",
            )
        };
        f.render_widget(
            Paragraph::new(Line::styled(
                truncate_width(preset_line, w),
                fg(Color::Cyan),
            )),
            preset_a,
        );

        let filtered: Vec<String> = self.filtered_models().into_iter().cloned().collect();
        let scope_tag = format!(
            "[{}: {}/{}]",
            self.filter.label(),
            filtered.len(),
            self.catalog.len()
        );
        let search_left = if self.searching {
            format!("/ {}_", self.search)
        } else if !self.search.is_empty() {
            format!("/ {}", self.search)
        } else {
            self.s("/ 絞り込み…", "/ Filter…").into()
        };
        let left_w = w.saturating_sub(scope_tag.width() + 1).max(8);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    pad_width(&search_left, left_w),
                    if self.searching {
                        bold_fg(Color::Cyan)
                    } else {
                        fg(Color::DarkGray)
                    },
                ),
                Span::raw(" "),
                Span::styled(scope_tag, fg(Color::DarkGray)),
            ])),
            search_a,
        );

        let hline = "─".repeat(w);
        f.render_widget(
            Paragraph::new(Line::styled(hline.clone(), fg(Color::DarkGray))),
            sep1,
        );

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
                    "利用可能なテキストモデルがありません (r で再取得)",
                    "No text models available (press r to refresh)",
                )
                .into()
            } else if self.filter == CliFilter::Codex && self.search.is_empty() {
                self.s(
                    "このキーで使える OpenAI モデルはありません",
                    "No OpenAI models available for this key",
                )
                .into()
            } else {
                self.s("一致するモデルがありません", "No matching models")
                    .into()
            };
            f.render_widget(
                Paragraph::new(Line::styled(msg, fg(Color::Yellow))).wrap(Wrap { trim: true }),
                list_a,
            );
        } else {
            let sel = self.list.selected();
            // R3: render minimal scrollbar only when rows overflow; leave 1-col gap after badge.
            let overflows = filtered.len() > list_a.height as usize;
            let right_pad = if overflows { 2 } else { 0 };
            let list_w = (list_a.width as usize).saturating_sub(right_pad);
            let id_w = list_w.saturating_sub(2 + 1 + 6).max(8);
            let items: Vec<ListItem> = filtered
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    let mark = if self.is_model_active(id) {
                        "◉ "
                    } else {
                        "  "
                    };
                    let badge = ModelCompat::of(id).badge();
                    let id_col = pad_width(id, id_w);
                    if sel == Some(i) {
                        ListItem::new(
                            Line::from(format!("{mark}{id_col} {badge}"))
                                .style(Style::default().add_modifier(Modifier::REVERSED)),
                        )
                    } else {
                        ListItem::new(Line::from(vec![
                            Span::styled(mark, fg(Color::Green)),
                            Span::raw(id_col),
                            Span::raw(" "),
                            Span::styled(badge, fg(Color::DarkGray)),
                        ]))
                    }
                })
                .collect();
            let list_inner = Rect::new(
                list_a.x,
                list_a.y,
                list_a.width.saturating_sub(right_pad as u16),
                list_a.height,
            );
            f.render_stateful_widget(List::new(items), list_inner, &mut self.list);
            if overflows {
                let mut sb_state = ScrollbarState::new(filtered.len()).position(sel.unwrap_or(0));
                f.render_stateful_widget(
                    Scrollbar::new(ScrollbarOrientation::VerticalRight)
                        .begin_symbol(None)
                        .end_symbol(None)
                        .track_symbol(None)
                        .thumb_symbol("┃"),
                    list_a,
                    &mut sb_state,
                );
            }
        }

        f.render_widget(
            Paragraph::new(Line::styled(hline, fg(Color::DarkGray))),
            sep2,
        );

        if let Some((txt, st)) = notice {
            f.render_widget(
                Paragraph::new(Line::styled(truncate_width(&txt, w), st)),
                notice_a,
            );
        }

        // M2 + R4: unified 0-3 + middot separators; popup always keeps Esc visible on the right.
        let (foot_full, foot_short) = if self.popup || self.temp_models {
            (
                self.s(
                    "Enter 適用 ⋅ c/x/p 個別 ⋅ / 検索 ⋅ f 絞込 ⋅ 0-3 一括 ⋅ r 更新 ⋅ Esc 閉じる",
                    "Enter apply ⋅ c/x/p CLI ⋅ / filter ⋅ f scope ⋅ 0-3 batch ⋅ r refresh ⋅ Esc close",
                ),
                self.s(
                    "↵ 適用 ⋅ c/x/p ⋅ / ⋅ f ⋅ 0-3 ⋅ Esc 閉",
                    "↵ apply ⋅ c/x/p ⋅ / ⋅ f ⋅ 0-3 ⋅ Esc",
                ),
            )
        } else {
            (
                self.s(
                    "Enter 適用 ⋅ c/x/p 個別 ⋅ / 検索 ⋅ f 絞込 ⋅ 0-3 一括 ⋅ r 更新",
                    "Enter apply ⋅ c/x/p CLI ⋅ / filter ⋅ f scope ⋅ 0-3 batch ⋅ r refresh",
                ),
                self.s(
                    "↵ 適用 ⋅ / 検索 ⋅ f 絞込 ⋅ 0-3",
                    "↵ apply ⋅ / find ⋅ f scope ⋅ 0-3",
                ),
            )
        };
        let foot = if foot_full.width() <= w {
            foot_full
        } else {
            foot_short
        };
        f.render_widget(
            Paragraph::new(Line::styled(truncate_width(foot, w), fg(Color::DarkGray))),
            foot_a,
        );
    }

    /// Resolves the single bottom notice row `(text, style)` for confirm bar / apply feedback / error.
    fn current_notice(&self, w: usize) -> Option<(String, Style)> {
        if let Some(id) = &self.confirming_model {
            // M1: omit model name when w < 54 (it is already highlighted above) so keys never clip.
            let txt = match (ModelCompat::of(id), w < 54) {
                (ModelCompat::ClaudePi, true) => self
                    .s(
                        "適用: ↵ C+P ⋅ c C ⋅ p P ⋅ Esc",
                        "Apply: ↵ C+P ⋅ c C ⋅ p P ⋅ Esc",
                    )
                    .into(),
                (ModelCompat::ClaudePi, false) => format!(
                    "{id}: {}",
                    self.s(
                        "[Enter] claude+pi ⋅ [c] claude ⋅ [p] pi ⋅ [Esc] 戻る",
                        "[Enter] claude+pi ⋅ [c] claude ⋅ [p] pi ⋅ [Esc] cancel"
                    )
                ),
                (ModelCompat::CodexPi, true) => self
                    .s(
                        "適用: ↵ X+P ⋅ x X ⋅ p P ⋅ Esc",
                        "Apply: ↵ X+P ⋅ x X ⋅ p P ⋅ Esc",
                    )
                    .into(),
                (ModelCompat::CodexPi, false) => {
                    let cx = launch::codex_name(id).unwrap_or_else(|| id.clone());
                    format!(
                        "{cx}: {}",
                        self.s(
                            "[Enter] codex+pi ⋅ [x] codex ⋅ [p] pi ⋅ [Esc] 戻る",
                            "[Enter] codex+pi ⋅ [x] codex ⋅ [p] pi ⋅ [Esc] cancel"
                        )
                    )
                }
                (ModelCompat::PiOnly, true) => self
                    .s("pi に適用: ↵ 確定 ⋅ Esc 戻る", "Apply to pi: ↵ ok ⋅ Esc")
                    .into(),
                (ModelCompat::PiOnly, false) => format!(
                    "{id}: {}",
                    self.s(
                        "[Enter] pi に適用 ⋅ [Esc] 戻る",
                        "[Enter] apply to pi ⋅ [Esc] cancel"
                    )
                ),
            };
            return Some((txt, bold_fg(Color::Yellow)));
        }
        if let Some((txt, is_err)) = &self.notice {
            return Some((
                txt.clone(),
                fg(if *is_err { Color::Red } else { Color::Green }),
            ));
        }
        if let Some(err) = &self.models_error {
            let (txt, col) = if err.is_auth() {
                (
                    self.s(
                        "✗ キー無効のためモデル取得不可",
                        "✗ Invalid key: models unavailable",
                    ),
                    Color::Red,
                )
            } else {
                (
                    self.s(
                        "! オフライン (キャッシュ表示 ⋅ r 再取得)",
                        "! Offline (cached list ⋅ r retry)",
                    ),
                    Color::Yellow,
                )
            };
            return Some((txt.into(), fg(col)));
        }
        None
    }
}

fn short_model(m: Option<&str>) -> String {
    let Some(s) = m else { return "-".into() };
    truncate_width(s.strip_prefix("claude-").unwrap_or(s), 10)
}

enum PanelMsg {
    KeyResult(String, std::result::Result<KeyInfo, GatewayError>),
    ModelsResult(std::result::Result<Vec<String>, GatewayError>),
}

fn spawn_fetch_key(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        // Read secret per request and zeroize/drop immediately (IMPL-BRIEF & N-01, S-16).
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

pub fn run(dir: &Path, mode_str: &str, popup: bool) -> Result<()> {
    let mode = match mode_str {
        "status" => PanelMode::Status,
        "models" => PanelMode::Models,
        "combined" => PanelMode::Combined,
        _ => return Err(format!("unknown panel mode: {mode_str}").into()),
    };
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
        mode,
        popup,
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
    let wants_key = matches!(mode, PanelMode::Status | PanelMode::Combined);
    let wants_models = matches!(mode, PanelMode::Models | PanelMode::Combined);

    ratatui::run(|term| -> Result<()> {
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut last_mtime_check = Instant::now();

        loop {
            let now = Instant::now();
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

            // Check activity only when a poll is actually due (ponytail #7).
            let key_due =
                wants_key && !app.key_fetching && !sched.auth_stopped && now >= sched.next_key_at;
            let models_due = (wants_models || app.temp_models)
                && !app.models_fetching
                && !sched.auth_stopped
                && now >= sched.next_models_at;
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
                                    app.models_active
                                        .pi
                                        .as_deref()
                                        .or(app.models_active.claude.as_deref()),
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
                }
            }

            let animating = app.key_fetching || app.models_fetching;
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
                        if (wants_models || app.temp_models)
                            && !app.models_fetching
                            && !app.key_id.is_empty()
                        {
                            app.models_fetching = true;
                            spawn_fetch_models(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                        }
                    }
                }
                PanelAction::Apply(next, msg) => match launch::apply_models(dir, &next) {
                    Ok(()) => {
                        app.models_active = next;
                        last_models_mtime = store::file_mtime(&models_path);
                        app.notice = Some((msg, false));
                    }
                    Err(e) => app.notice = Some((format!("✗ {e}"), true)),
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn status_panel_renders_budget_localized_reset_and_m_key() {
        let st = State {
            keys: vec![store::SavedKey {
                id: "k1".into(),
                label: "dev-key".into(),
            }],
            last: Some("k1".into()),
            ..State::default()
        };
        let models = Models {
            claude: Some("claude-opus-5-5".into()),
            claude_haiku: Some("claude-haiku-5-5".into()),
            codex: Some("gpt-6-sol".into()),
            pi: Some("claude-opus-5-5".into()),
            fetched: true,
        };
        let cache = StatusCache {
            key_id: "k1".into(),
            label: "dev-key".into(),
            info: Some(KeyInfo {
                label: "dev-key".into(),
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
            PanelMode::Status,
            false,
            &st,
            models,
            Some(cache),
            vec![],
        );
        let out = render_panel(&mut app, 34, 13);
        assert!(out.contains("上限残: ¥3,750"), "{out}");
        assert!(out.contains("毎月"), "{out}");
        assert!(out.contains("組織残高は API 非対応"), "{out}");
        assert!(out.contains("Ctrl+B m"), "{out}");
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), PanelAction::None);

        // Narrow 22-col never clips ¥5,000 into ¥5⋯ (M3).
        let narrow = render_panel(&mut app, 22, 13);
        assert!(narrow.contains("¥1,250 / ¥5,000"), "{narrow}");

        // R6: `m` toggles inline models view and Esc returns.
        app.on_key(key(KeyCode::Char('m')));
        assert!(app.temp_models);
        app.on_key(key(KeyCode::Esc));
        assert!(!app.temp_models);
    }

    #[test]
    fn models_panel_m1_m2_m4_m7_r3_r4() {
        let st = State::default();
        let catalog = vec![
            "claude-opus-5-5".into(),
            "claude-sonnet-5-5".into(),
            "claude-haiku-5-5".into(),
            "openai/gpt-6-sol".into(),
            "openai/gpt-5-6-sol".into(),
        ];
        let mut app = PanelApp::new(
            true,
            PanelMode::Models,
            false,
            &st,
            launch::pick_models(&catalog),
            None,
            catalog,
        );
        // M7: haiku does NOT get ◉ active mark when claude is opus.
        let docked = render_panel(&mut app, 34, 16);
        assert!(docked.contains("◉ claude-opus-5-5"), "{docked}");
        assert!(docked.contains("  claude-haiku-5-5"), "{docked}");
        // R3: no scrollbar when 5 items fit inside list height.
        assert!(!docked.contains("┃") && !docked.contains("▲"), "{docked}");

        // M1: compact confirm bar fits 34 cols completely.
        app.on_key(key(KeyCode::Enter));
        let confirm = render_panel(&mut app, 34, 16);
        assert!(
            confirm.contains("適用: ↵ C+P ⋅ c C ⋅ p P ⋅ Esc"),
            "{confirm}"
        );
        app.on_key(key(KeyCode::Esc));

        // M4 + R4: preset 2 ("標準") emits concise unclipped notice.
        let PanelAction::Apply(m, msg) = app.on_key(key(KeyCode::Char('2'))) else {
            panic!("expected Apply");
        };
        assert_eq!(m.claude.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(m.codex.as_deref(), Some("gpt-5.6-sol"));
        assert!(
            msg.contains("標準") && msg.contains("次回起動から"),
            "{msg}"
        );

        // M2: compact popup keeps Esc visible and shows 1-line active summary.
        app.popup = true;
        app.models_active = m;
        let pop = render_panel(&mut app, 38, 14);
        assert!(pop.contains("モデル切替 (lolipoper内)"), "{pop}");
        assert!(pop.contains("現在 C:"), "{pop}");
        assert!(pop.contains("Esc"), "{pop}");
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), PanelAction::Close);
    }

    #[test]
    fn models_list_prioritizes_active_then_claude_codex_then_others() {
        let st = State::default();
        // Gateway returns alphabetical list starting with alibaba/..., burying active models.
        let catalog = vec![
            "alibaba/qwen-3".into(),
            "amazon/nova-lite".into(),
            "claude-haiku-5-5".into(),
            "claude-opus-5-5".into(),
            "google/gemini-2.5-pro".into(),
            "openai/gpt-5-6-sol".into(),
            "openai/gpt-6-sol".into(),
        ];
        let mut app = PanelApp::new(
            true,
            PanelMode::Models,
            false,
            &st,
            launch::pick_models(&catalog),
            None,
            catalog,
        );
        let ordered: Vec<&str> = app
            .filtered_models()
            .into_iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            ordered,
            vec![
                "claude-opus-5-5",
                "openai/gpt-6-sol",
                "claude-haiku-5-5",
                "openai/gpt-5-6-sol",
                "alibaba/qwen-3",
                "amazon/nova-lite",
                "google/gemini-2.5-pro",
            ]
        );
        // Rendered docked pane shows active models at the top instead of alibaba/...
        let docked = render_panel(&mut app, 34, 10);
        let opus_pos = docked.find("◉ claude-opus-5-5").expect(&docked);
        let gpt_pos = docked.find("◉ openai/gpt-6-sol").expect(&docked);
        assert!(opus_pos < gpt_pos, "{docked}");
        // Same ordering applies in Ctrl+B m popup.
        app.popup = true;
        let pop = render_panel(&mut app, 60, 14);
        assert!(pop.find("◉ claude-opus-5-5").unwrap() < pop.find("claude-haiku-5-5").unwrap());
    }
}
