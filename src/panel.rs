//! herdr right-side panels: Gateway status (`status`), supported models & batch switch
//! (`models`, also used by `Ctrl+B m --popup`), and merged single-pane fallback (`combined`).
//!
//! Security & SRE invariants (N-01..N-05, SRE 3.1/3.2):
//! - Never stores raw API keys in memory across polls; reads from the key store per request.
//! - Read-only with respect to `state.json` (no key add/delete/secret input inside herdr).
//! - Stops auto-polling on 401/403 or when no herdr client is attached; backs off with jitter.

use crate::gateway::{self, ExpiryState, GatewayError, KeyInfo};
use crate::launch::{self, ModelPreset};
use crate::store::{self, Models, State, StatusCache};
use crate::tui::{PasteGuard, SPINNER, bold_fg, fg, pad_width, suspend, truncate_width, yen};
use crate::{Result, is_ja};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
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
            Self::Claude => id.starts_with("claude-"),
            Self::Codex => launch::codex_name(id).is_some(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelNotice {
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct PollSchedule {
    pub next_key_at: Instant,
    pub next_models_at: Instant,
    pub key_failures: u32,
    pub auth_stopped: bool,
    pub last_manual_refresh: Option<Instant>,
}

impl PollSchedule {
    pub fn new(now: Instant, has_cached_models: bool) -> Self {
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

    pub fn on_key_ok(&mut self, now: Instant, jitter_seed: u64) {
        self.key_failures = 0;
        self.auth_stopped = false;
        self.next_key_at = now + jittered(60, jitter_seed);
    }

    pub fn on_key_err(&mut self, now: Instant, err: &GatewayError, jitter_seed: u64) {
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
        self.next_key_at = now + jittered(base_secs, jitter_seed);
    }

    pub fn on_models_done(&mut self, now: Instant, ok: bool, jitter_seed: u64) {
        let base = if ok { 600 } else { 180 };
        self.next_models_at = now + jittered(base, jitter_seed);
    }

    pub fn can_manual_refresh(&self, now: Instant) -> bool {
        self.last_manual_refresh
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(5))
    }
}

/// Applies ±20% jitter (0.80..=1.20x) using a cheap deterministic hash of `seed`.
pub fn jittered(base_secs: u64, seed: u64) -> Duration {
    let h = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let pct = 80 + ((h >> 32) % 41); // 80..=120
    Duration::from_millis((base_secs * 1000 * pct) / 100)
}

pub fn model_badge(id: &str) -> &'static str {
    if id.starts_with("claude-") {
        "[C  P]"
    } else if launch::codex_name(id).is_some() {
        "[ X P]"
    } else {
        "[   P]"
    }
}

fn smart_case_contains(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.chars().any(|c| c.is_uppercase()) {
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
    Suspend,
}

pub struct PanelApp {
    pub ja: bool,
    pub mode: PanelMode,
    pub popup: bool,
    pub key_id: String,
    pub key_label: String,
    pub key_info: Option<KeyInfo>,
    pub key_error: Option<GatewayError>,
    pub key_updated_hm: String,
    pub key_fetching: bool,
    pub models_active: Models,
    pub catalog: Vec<String>,
    pub models_error: Option<GatewayError>,
    pub models_fetching: bool,
    pub filter: CliFilter,
    pub search: String,
    pub searching: bool,
    pub confirming_model: Option<String>,
    pub notice: Option<ModelNotice>,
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
        let (key_info, key_updated_hm) = match cached_status.filter(|c| c.key_id == key_id) {
            Some(c) => {
                if !c.label.is_empty() {
                    key_label = c.label;
                }
                (c.info, c.updated_hm)
            }
            None => (None, String::new()),
        };
        let mut app = Self {
            ja,
            mode,
            popup,
            key_id,
            key_label,
            key_info,
            key_error: None,
            key_updated_hm,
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

    pub fn filtered_models(&self) -> Vec<&String> {
        self.catalog
            .iter()
            .filter(|id| self.filter.matches(id) && smart_case_contains(id, &self.search))
            .collect()
    }

    fn sync_selection(&mut self) {
        let n = self.filtered_models().len();
        if n == 0 {
            self.list.select(None);
        } else {
            let cur = self.list.selected().unwrap_or(0).min(n - 1);
            self.list.select(Some(cur));
        }
    }

    fn selected_model(&self) -> Option<String> {
        let items = self.filtered_models();
        self.list
            .selected()
            .and_then(|i| items.get(i).copied())
            .cloned()
    }

    fn is_model_active(&self, id: &str) -> bool {
        self.models_active.claude.as_deref() == Some(id)
            || self.models_active.claude_haiku.as_deref() == Some(id)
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
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('z') {
            return PanelAction::Suspend;
        }
        if self.mode == PanelMode::Status {
            return match k.code {
                KeyCode::Char('r') => PanelAction::Refresh,
                KeyCode::Esc | KeyCode::Char('q') if self.popup => PanelAction::Close,
                _ => PanelAction::None,
            };
        }

        // Confirmation bar for Enter on a model row
        if let Some(id) = self.confirming_model.clone() {
            let is_claude = id.starts_with("claude-");
            let codex_id = launch::codex_name(&id);
            match k.code {
                KeyCode::Esc => {
                    self.confirming_model = None;
                }
                KeyCode::Enter => {
                    self.confirming_model = None;
                    return self.apply_for_compatible(&id);
                }
                KeyCode::Char('c') if is_claude => {
                    self.confirming_model = None;
                    return self.apply_single_cli(&id, 'c');
                }
                KeyCode::Char('x') if codex_id.is_some() => {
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
            if k.modifiers.contains(KeyModifiers::CONTROL) {
                match k.code {
                    KeyCode::Char('j') => self.move_sel(1),
                    KeyCode::Char('k') => self.move_sel(-1),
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
                KeyCode::Enter => {
                    self.searching = false;
                }
                KeyCode::Up => self.move_sel(-1),
                KeyCode::Down => self.move_sel(1),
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

        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::PageUp => self.move_sel(-10),
            KeyCode::PageDown => self.move_sel(10),
            KeyCode::Char('g') | KeyCode::Home => {
                if !self.filtered_models().is_empty() {
                    self.list.select(Some(0));
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if let Some(last) = self.filtered_models().len().checked_sub(1) {
                    self.list.select(Some(last));
                }
            }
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
                } else if self.popup {
                    return PanelAction::Close;
                }
            }
            KeyCode::Char('q') if self.popup => return PanelAction::Close,
            _ => {}
        }
        PanelAction::None
    }

    fn move_sel(&mut self, delta: isize) {
        let n = self.filtered_models().len();
        if n == 0 {
            self.list.select(None);
            return;
        }
        let cur = self.list.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (n - 1) as isize) as usize;
        self.list.select(Some(next));
    }

    fn apply_preset(&mut self, preset: ModelPreset) -> PanelAction {
        if self.catalog.is_empty() {
            self.notice = Some(ModelNotice {
                text: self
                    .s(
                        "✗ モデル一覧が未取得です (r で再取得)",
                        "✗ Model list is empty (press r to refresh)",
                    )
                    .into(),
                is_error: true,
            });
            return PanelAction::None;
        }
        let next = launch::compute_preset(preset, &self.models_active, &self.catalog);
        let name = match (preset, self.ja) {
            (ModelPreset::High, true) => "高性能",
            (ModelPreset::High, false) => "High",
            (ModelPreset::Balanced, true) => "バランス",
            (ModelPreset::Balanced, false) => "Balanced",
            (ModelPreset::Fast, true) => "軽量",
            (ModelPreset::Fast, false) => "Fast/Eco",
            (ModelPreset::Default, true) => "既定",
            (ModelPreset::Default, false) => "Default",
        };
        let c = next.claude.as_deref().unwrap_or("-");
        let x = next
            .codex
            .as_deref()
            .unwrap_or(self.s("(OpenAIなし)", "(no OpenAI)"));
        let p = next.pi.as_deref().unwrap_or("-");
        let msg = if self.ja {
            format!("✓ {name}へ一括変更: claude={c}, codex={x}, pi={p} (次回起動から反映)")
        } else {
            format!("✓ Applied {name}: claude={c}, codex={x}, pi={p} (next CLI launch)")
        };
        PanelAction::Apply(next, msg)
    }

    fn apply_for_compatible(&mut self, id: &str) -> PanelAction {
        let mut next = self.models_active.clone();
        next.pi = Some(id.to_string());
        let msg = if id.starts_with("claude-") {
            next.claude = Some(id.to_string());
            if self.ja {
                format!("✓ claude + pi に {id} を適用 (次回起動から反映)")
            } else {
                format!("✓ Applied {id} to claude + pi (next launch)")
            }
        } else if let Some(cx) = launch::codex_name(id) {
            next.codex = Some(cx.clone());
            if self.ja {
                format!("✓ codex ({cx}) + pi に適用 (次回起動から反映)")
            } else {
                format!("✓ Applied to codex ({cx}) + pi (next launch)")
            }
        } else if self.ja {
            format!("✓ pi に {id} を適用 (次回起動から反映)")
        } else {
            format!("✓ Applied {id} to pi (next launch)")
        };
        PanelAction::Apply(next, msg)
    }

    fn apply_single_cli(&mut self, id: &str, which: char) -> PanelAction {
        let mut next = self.models_active.clone();
        match which {
            'c' => {
                if !id.starts_with("claude-") {
                    self.notice = Some(ModelNotice {
                        text: self
                            .s(
                                "✗ Claude Code は claude-* モデルのみ対応",
                                "✗ Claude Code only supports claude-* models",
                            )
                            .into(),
                        is_error: true,
                    });
                    return PanelAction::None;
                }
                next.claude = Some(id.to_string());
                PanelAction::Apply(
                    next,
                    if self.ja {
                        format!("✓ claude を {id} に変更 (次回起動から反映)")
                    } else {
                        format!("✓ Set claude={id} (next launch)")
                    },
                )
            }
            'h' => {
                if !id.starts_with("claude-") {
                    self.notice = Some(ModelNotice {
                        text: self
                            .s(
                                "✗ Claude haiku は claude-* モデルのみ対応",
                                "✗ Claude haiku only supports claude-* models",
                            )
                            .into(),
                        is_error: true,
                    });
                    return PanelAction::None;
                }
                next.claude_haiku = Some(id.to_string());
                PanelAction::Apply(
                    next,
                    if self.ja {
                        format!("✓ claude_haiku を {id} に変更 (次回起動から反映)")
                    } else {
                        format!("✓ Set claude_haiku={id} (next launch)")
                    },
                )
            }
            'x' => {
                let Some(cx) = launch::codex_name(id) else {
                    self.notice = Some(ModelNotice {
                        text: self
                            .s(
                                "✗ Codex は openai/* モデルのみ対応",
                                "✗ Codex only supports openai/* models",
                            )
                            .into(),
                        is_error: true,
                    });
                    return PanelAction::None;
                };
                next.codex = Some(cx.clone());
                PanelAction::Apply(
                    next,
                    if self.ja {
                        format!("✓ codex を {cx} に変更 (次回起動から反映)")
                    } else {
                        format!("✓ Set codex={cx} (next launch)")
                    },
                )
            }
            'p' => {
                next.pi = Some(id.to_string());
                PanelAction::Apply(
                    next,
                    if self.ja {
                        format!("✓ pi を {id} に変更 (次回起動から反映)")
                    } else {
                        format!("✓ Set pi={id} (next launch)")
                    },
                )
            }
            _ => PanelAction::None,
        }
    }

    pub fn render(&mut self, f: &mut Frame) {
        let area = f.area();
        match self.mode {
            PanelMode::Status => self.render_status(f, area),
            PanelMode::Models => self.render_models(f, area),
            PanelMode::Combined => self.render_combined(f, area),
        }
    }

    fn render_status(&self, f: &mut Frame, area: Rect) {
        if area.width < 20 || area.height < 4 {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    self.s("幅不足", "too small"),
                    fg(Color::Yellow),
                ))),
                area,
            );
            return;
        }
        let w = area.width as usize;
        let h = area.height as usize;
        let narrow = w < 33;
        let short = h < 10;
        let spin = SPINNER[self.tick % SPINNER.len()];

        let mut lines: Vec<Line> = Vec::new();
        let name = truncate_width(&self.key_label, w.saturating_sub(6).max(8));
        lines.push(Line::from(vec![
            Span::styled(self.s("キー: ", "Key: "), fg(Color::DarkGray)),
            Span::styled(name, Style::default().add_modifier(Modifier::BOLD)),
        ]));

        // Auth error banner takes top priority
        if let Some(err) = &self.key_error
            && err.is_auth()
        {
            lines.push(Line::from(Span::styled(
                self.s(
                    "✗ API キーが無効または失効しました",
                    "✗ API key is invalid or revoked",
                ),
                bold_fg(Color::Red),
            )));
            lines.push(Line::from(Span::styled(
                self.s(
                    "lolipoper を再起動してキー切替 (r 再確認)",
                    "Restart lolipoper to switch key (r retry)",
                ),
                fg(Color::DarkGray),
            )));
        } else if let Some(info) = &self.key_info {
            let stale = self.key_error.is_some();
            let dim_if_stale = |st: Style| {
                if stale { fg(Color::DarkGray) } else { st }
            };
            let usage = info.usage.unwrap_or(0.0);
            match (info.limit, info.remaining()) {
                (Some(lim), Some(rem)) => {
                    let pct = if lim > 0.0 {
                        ((usage / lim) * 100.0).clamp(0.0, 100.0)
                    } else {
                        100.0
                    };
                    let (rem_label, rem_style) = if rem <= 0.0 {
                        (
                            self.s("✗ 上限到達", "✗ Limit reached").to_string(),
                            bold_fg(Color::Red),
                        )
                    } else if (lim > 0.0 && rem / lim <= 0.15) || rem <= 500.0 {
                        (
                            format!("! {}: {}", self.s("上限残", "Limit left"), yen(rem)),
                            bold_fg(Color::Yellow),
                        )
                    } else {
                        (
                            format!("{}: {}", self.s("上限残", "Limit left"), yen(rem)),
                            bold_fg(Color::Green),
                        )
                    };
                    lines.push(Line::from(Span::styled(rem_label, dim_if_stale(rem_style))));
                    if short {
                        lines.push(Line::from(Span::styled(
                            format!("{:.0}% ({} / {})", pct, yen(usage), yen(lim)),
                            fg(Color::DarkGray),
                        )));
                    } else {
                        let bar_w = w.saturating_sub(8).clamp(8, 20);
                        let filled = ((pct / 100.0) * bar_w as f64).round() as usize;
                        let bar = format!(
                            "[{}{}] {:>3.0}%",
                            "#".repeat(filled.min(bar_w)),
                            "-".repeat(bar_w.saturating_sub(filled)),
                            pct
                        );
                        let bar_color = if rem <= 0.0 {
                            fg(Color::Red)
                        } else if (lim > 0.0 && rem / lim <= 0.15) || rem <= 500.0 {
                            fg(Color::Yellow)
                        } else {
                            fg(Color::Cyan)
                        };
                        lines.push(Line::from(Span::styled(bar, dim_if_stale(bar_color))));
                        let mut uline = if self.ja {
                            format!("利用 {} / 上限 {}", yen(usage), yen(lim))
                        } else {
                            format!("Used {} / Limit {}", yen(usage), yen(lim))
                        };
                        if let Some(reset) = info.limit_reset.as_deref().filter(|s| !s.is_empty()) {
                            let with_reset = format!("{uline} ({reset})");
                            if with_reset.width() <= w {
                                uline = with_reset;
                            }
                        }
                        lines.push(Line::from(Span::styled(
                            truncate_width(&uline, w),
                            fg(Color::DarkGray),
                        )));
                    }
                }
                _ => {
                    lines.push(Line::from(Span::styled(
                        format!("{}: {}", self.s("利用額", "Usage"), yen(usage)),
                        dim_if_stale(Style::default().add_modifier(Modifier::BOLD)),
                    )));
                    lines.push(Line::from(Span::styled(
                        self.s("上限なし (キー上限)", "No key limit"),
                        fg(Color::DarkGray),
                    )));
                }
            }

            let exp_state = gateway::expiry_status(info.expires_at.as_deref());
            let (exp_str, exp_st) = match (&info.expires_at, exp_state) {
                (None, _) => (
                    self.s("無期限", "no expiry").to_string(),
                    fg(Color::DarkGray),
                ),
                (Some(e), ExpiryState::Expired) => (
                    format!("{} ✗", e.get(..10).unwrap_or(e)),
                    bold_fg(Color::Red),
                ),
                (Some(e), ExpiryState::Soon) => {
                    (format!("{} !", e.get(..10).unwrap_or(e)), fg(Color::Yellow))
                }
                (Some(e), _) => (e.get(..10).unwrap_or(e).to_string(), fg(Color::DarkGray)),
            };
            lines.push(Line::from(vec![
                Span::styled(self.s("期限: ", "Expires: "), fg(Color::DarkGray)),
                Span::styled(exp_str, dim_if_stale(exp_st)),
            ]));
            if stale {
                let msg = if self.ja {
                    format!("! オフライン (最終 {} ⋅ r 再試行)", self.key_updated_hm)
                } else {
                    format!("! Offline (last {} ⋅ r retry)", self.key_updated_hm)
                };
                lines.push(Line::from(Span::styled(
                    truncate_width(&msg, w),
                    fg(Color::Yellow),
                )));
            }
        } else if self.key_fetching {
            lines.push(Line::from(Span::styled(
                format!(
                    "{spin} {}",
                    self.s("ゲートウェイ状態を取得中…", "Fetching gateway status…")
                ),
                fg(Color::Cyan),
            )));
        } else if let Some(err) = &self.key_error {
            lines.push(Line::from(Span::styled(
                format!("! {}", err.short_label(self.ja)),
                fg(Color::Yellow),
            )));
        }

        // Active models section
        if short {
            let c = short_model(self.models_active.claude.as_deref());
            let x = short_model(self.models_active.codex.as_deref());
            let p = short_model(self.models_active.pi.as_deref());
            lines.push(Line::from(Span::styled(
                truncate_width(&format!("C:{c} X:{x} P:{p}"), w),
                fg(Color::Cyan),
            )));
        } else {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                truncate_width(
                    self.s(
                        "適用中モデル (lolipoper内のみ)",
                        "Active models (lolipoper only)",
                    ),
                    w,
                ),
                bold_fg(Color::Cyan),
            )));
            let c_val = self.models_active.claude.as_deref().unwrap_or("-");
            let x_val =
                self.models_active
                    .codex
                    .as_deref()
                    .unwrap_or(if self.models_active.fetched {
                        self.s("未対応 (OpenAIなし)", "N/A (no OpenAI)")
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
            lines.push(Line::from(Span::styled(
                truncate_width(&format!("{lx}{x_val}"), w),
                if self.models_active.codex.is_none() && self.models_active.fetched {
                    fg(Color::Yellow)
                } else {
                    Style::default()
                },
            )));
            lines.push(Line::from(truncate_width(&format!("{lp}{p_val}"), w)));
        }

        if h >= 11 && !narrow {
            lines.push(Line::from(Span::styled(
                self.s("※組織残高は API 非対応", "Org balance: N/A via API"),
                fg(Color::DarkGray),
            )));
        }

        // Footer freshness + key hints
        let mut foot = if self.key_updated_hm.is_empty() {
            if w < 36 {
                self.s("r 更新 ⋅ ^B m 変更", "r refresh ⋅ ^B m").to_string()
            } else {
                self.s("r 更新 ⋅ Ctrl+B m 変更", "r refresh ⋅ Ctrl+B m edit")
                    .to_string()
            }
        } else if w < 38 {
            if self.ja {
                format!("{} ⋅ r 更新 ⋅ ^B m 変更", self.key_updated_hm)
            } else {
                format!("{} ⋅ r refresh ⋅ ^B m", self.key_updated_hm)
            }
        } else if self.ja {
            format!("更新 {} ⋅ r 更新 ⋅ Ctrl+B m 変更", self.key_updated_hm)
        } else {
            format!("{} ⋅ r refresh ⋅ Ctrl+B m edit", self.key_updated_hm)
        };
        if self.key_fetching && self.key_info.is_some() {
            foot.push_str(&format!(" {spin}"));
        }
        lines.push(Line::from(Span::styled(
            truncate_width(&foot, w),
            fg(Color::DarkGray),
        )));

        f.render_widget(Paragraph::new(lines), area);
    }

    fn render_models(&mut self, f: &mut Frame, area: Rect) {
        if area.width < 28 || area.height < 8 {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    self.s("Ctrl+B m で開く", "Ctrl+B m to open"),
                    fg(Color::Cyan),
                ))),
                area,
            );
            return;
        }
        if self.popup {
            let [title_a, body_a] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(6)]).areas(area);
            let title = self.s(
                "モデル一覧・一括変更 (lolipoper 内のみ有効)",
                "Supported Models & Batch Switch (lolipoper only)",
            );
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_width(title, area.width as usize),
                    bold_fg(Color::Magenta),
                ))),
                title_a,
            );
            self.render_models_body(f, body_a, body_a.height >= 16);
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
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(area.width as usize),
                fg(Color::DarkGray),
            ))),
            sep,
        );
        self.render_models_body(f, bottom, false);
    }

    fn render_models_body(&mut self, f: &mut Frame, area: Rect, show_active_header: bool) {
        let w = area.width as usize;
        let active_h = if show_active_header && area.height >= 16 {
            4
        } else {
            0
        };
        let notice_h = if self.confirming_model.is_some()
            || self.notice.is_some()
            || self.models_error.is_some()
        {
            1
        } else {
            0
        };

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

        if active_h > 0 {
            let c = self.models_active.claude.as_deref().unwrap_or("-");
            let h = self.models_active.claude_haiku.as_deref().unwrap_or("-");
            let x = self
                .models_active
                .codex
                .as_deref()
                .unwrap_or(self.s("未対応", "N/A"));
            let p = self.models_active.pi.as_deref().unwrap_or("-");
            let lines = vec![
                Line::from(Span::styled(
                    self.s("現在の設定:", "Active models:"),
                    fg(Color::DarkGray),
                )),
                Line::from(truncate_width(
                    &format!(" [C] claude : {c}  (haiku: {h})"),
                    w,
                )),
                Line::from(truncate_width(&format!(" [X] codex  : {x}"), w)),
                Line::from(truncate_width(&format!(" [P] pi     : {p}"), w)),
            ];
            f.render_widget(Paragraph::new(lines), active_a);
        }

        let preset_line = if w >= 62 {
            self.s(
                "一括: [1]高性能  [2]バランス  [3]軽量  [0]既定",
                "Batch: [1]High  [2]Balanced  [3]Fast  [0]Default",
            )
        } else {
            self.s(
                "[1]高性能 [2]標準 [3]軽量 [0]既定",
                "[1]Hi [2]Bal [3]Fast [0]Def",
            )
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_width(preset_line, w),
                fg(Color::Cyan),
            ))),
            preset_a,
        );

        let filtered: Vec<String> = self.filtered_models().into_iter().cloned().collect();
        let total = self.catalog.len();
        let shown = filtered.len();
        let scope_tag = format!("[{}: {shown}/{total}]", self.filter.label());
        let search_left = if self.searching {
            format!("/ {}_", self.search)
        } else if !self.search.is_empty() {
            format!("/ {}", self.search)
        } else {
            self.s("/ 絞り込み…", "/ Filter…").to_string()
        };
        let left_w = w.saturating_sub(scope_tag.width() + 1).max(8);
        let search_line = Line::from(vec![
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
        ]);
        f.render_widget(Paragraph::new(search_line), search_a);

        let hline = "─".repeat(w);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(hline.clone(), fg(Color::DarkGray)))),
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
                Paragraph::new(Line::from(Span::styled(msg, fg(Color::Yellow))))
                    .wrap(Wrap { trim: true }),
                list_a,
            );
        } else {
            let sel = self.list.selected();
            let list_w = list_a.width.saturating_sub(1) as usize; // leave 1 col for scrollbar
            let id_w = list_w.saturating_sub(2 + 1 + 6).max(10);
            let items: Vec<ListItem> = filtered
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    let active = self.is_model_active(id);
                    let mark = if active { "◉ " } else { "  " };
                    let badge = model_badge(id);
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
                list_a.width.saturating_sub(1),
                list_a.height,
            );
            f.render_stateful_widget(List::new(items), list_inner, &mut self.list);
            let mut sb_state = ScrollbarState::new(filtered.len()).position(sel.unwrap_or(0));
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight),
                list_a,
                &mut sb_state,
            );
        }

        f.render_widget(
            Paragraph::new(Line::from(Span::styled(hline, fg(Color::DarkGray)))),
            sep2,
        );

        if notice_h > 0 {
            if let Some(id) = &self.confirming_model {
                let prompt = if id.starts_with("claude-") {
                    if self.ja {
                        format!("{id}: [Enter] claude+pi ⋅ [c] claude ⋅ [p] pi ⋅ [Esc] 戻る")
                    } else {
                        format!("{id}: [Enter] claude+pi ⋅ [c] claude ⋅ [p] pi ⋅ [Esc] cancel")
                    }
                } else if let Some(cx) = launch::codex_name(id) {
                    if self.ja {
                        format!("{cx}: [Enter] codex+pi ⋅ [x] codex ⋅ [p] pi ⋅ [Esc] 戻る")
                    } else {
                        format!("{cx}: [Enter] codex+pi ⋅ [x] codex ⋅ [p] pi ⋅ [Esc] cancel")
                    }
                } else if self.ja {
                    format!("{id} を pi に適用: [Enter] 適用 ⋅ [Esc] 戻る")
                } else {
                    format!("Apply {id} to pi: [Enter] apply ⋅ [Esc] cancel")
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        truncate_width(&prompt, w),
                        bold_fg(Color::Yellow),
                    ))),
                    notice_a,
                );
            } else if let Some(n) = &self.notice {
                let st = if n.is_error {
                    fg(Color::Red)
                } else {
                    fg(Color::Green)
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(truncate_width(&n.text, w), st))),
                    notice_a,
                );
            } else if let Some(err) = &self.models_error {
                let txt = if err.is_auth() {
                    self.s(
                        "✗ キー無効のためモデル取得不可",
                        "✗ Invalid key: models unavailable",
                    )
                } else {
                    self.s(
                        "! オフライン (キャッシュ表示 ⋅ r 再取得)",
                        "! Offline (cached list ⋅ r retry)",
                    )
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        truncate_width(txt, w),
                        if err.is_auth() {
                            fg(Color::Red)
                        } else {
                            fg(Color::Yellow)
                        },
                    ))),
                    notice_a,
                );
            }
        }

        let foot = if self.popup {
            self.s(
                "Enter 適用 ⋅ c/x/p 個別 ⋅ / 検索 ⋅ f 絞込 ⋅ 1-3 一括 ⋅ Esc 閉じる",
                "Enter apply ⋅ c/x/p CLI ⋅ / filter ⋅ f scope ⋅ 1-3 batch ⋅ Esc close",
            )
        } else if w >= 48 {
            self.s(
                "Enter 適用 ⋅ c/x/p 個別 ⋅ / 検索 ⋅ f 絞込 ⋅ 1-3 一括 ⋅ r 更新",
                "Enter apply ⋅ c/x/p CLI ⋅ / filter ⋅ f scope ⋅ 1-3 batch ⋅ r refresh",
            )
        } else {
            self.s(
                "↵ 適用 / 検索 f 絞込 1-3 一括",
                "↵ apply / find f scope 1-3",
            )
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_width(foot, w),
                fg(Color::DarkGray),
            ))),
            foot_a,
        );
    }
}

fn short_model(m: Option<&str>) -> String {
    let Some(s) = m else { return "-".into() };
    let s = s.strip_prefix("claude-").unwrap_or(s);
    truncate_width(s, 10)
}

enum PanelMsg {
    KeyResult(String, std::result::Result<KeyInfo, GatewayError>),
    ModelsResult(std::result::Result<Vec<String>, GatewayError>),
}

fn spawn_fetch_key(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        // Read secret per request and drop immediately (IMPL-BRIEF & N-01).
        let res = match store::get_secret(&dir, &key_id) {
            Ok(secret) => gateway::key_info_fast(&gateway::base_url(), &secret),
            Err(_) => Err(GatewayError::AuthInvalid),
        };
        let _ = tx.send(PanelMsg::KeyResult(key_id, res));
    });
}

fn spawn_fetch_models(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        let res = match store::get_secret(&dir, &key_id) {
            Ok(secret) => gateway::models(&gateway::base_url(), &secret),
            Err(_) => Err(GatewayError::AuthInvalid),
        };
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
    let cached_models = store::load_models_cache(dir)
        .map(|c| c.models)
        .unwrap_or_default();
    let has_cached_models = !cached_models.is_empty();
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
    let wants_key = matches!(mode, PanelMode::Status | PanelMode::Combined);
    let wants_models = matches!(mode, PanelMode::Models | PanelMode::Combined);

    // If cached status is fresh (<30s), wait one normal interval before the first poll.
    if let Some(c) = store::load_status_cache(dir)
        && c.key_id == app.key_id
        && store::now_unix().saturating_sub(c.updated_at) < 30
    {
        sched.next_key_at = Instant::now() + jittered(60, store::now_unix());
    }

    ratatui::run(|term| -> Result<()> {
        let _paste = PasteGuard::enable()?;
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut last_mtime_check = Instant::now();

        loop {
            let now = Instant::now();

            // Detect key switch or model switch from other panes / popups via file mtime.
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

            // Trigger scheduled background polls (paused when detached or auth-stopped).
            let attached = popup || store::has_attached_client(dir);
            if attached && !app.key_id.is_empty() {
                if wants_key && !app.key_fetching && !sched.auth_stopped && now >= sched.next_key_at
                {
                    app.key_fetching = true;
                    dirty = true;
                    spawn_fetch_key(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                }
                if wants_models
                    && !app.models_fetching
                    && !sched.auth_stopped
                    && now >= sched.next_models_at
                {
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
                        match res {
                            Ok(info) => {
                                if !info.label.is_empty() {
                                    app.key_label = info.label.clone();
                                }
                                let hm = store::local_hm();
                                let cache = StatusCache {
                                    key_id: id,
                                    label: app.key_label.clone(),
                                    info: Some(info.clone()),
                                    error_short: None,
                                    auth_failed: false,
                                    updated_at: store::now_unix(),
                                    updated_hm: hm.clone(),
                                };
                                let _ = store::save_status_cache(dir, &cache);
                                app.key_info = Some(info);
                                app.key_error = None;
                                app.key_updated_hm = hm;
                                sched.on_key_ok(Instant::now(), seed);
                            }
                            Err(e) => {
                                let cache = StatusCache {
                                    key_id: id,
                                    label: app.key_label.clone(),
                                    info: app.key_info.clone(),
                                    error_short: Some(e.short_label(ja)),
                                    auth_failed: e.is_auth(),
                                    updated_at: store::now_unix(),
                                    updated_hm: app.key_updated_hm.clone(),
                                };
                                let _ = store::save_status_cache(dir, &cache);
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

            if dirty {
                term.draw(|f| app.render(f))?;
                dirty = false;
            }

            let wait = if animating {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(400)
            };
            if !event::poll(wait)? {
                continue;
            }
            let action = match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    dirty = true;
                    app.on_key(k)
                }
                Event::Resize(_, _) => {
                    dirty = true;
                    PanelAction::None
                }
                _ => PanelAction::None,
            };
            match action {
                PanelAction::None => {}
                PanelAction::Close => return Ok(()),
                PanelAction::Suspend => {
                    suspend(term)?;
                    dirty = true;
                }
                PanelAction::Refresh => {
                    let now = Instant::now();
                    if sched.can_manual_refresh(now) {
                        sched.last_manual_refresh = Some(now);
                        sched.auth_stopped = false;
                        if wants_key && !app.key_fetching && !app.key_id.is_empty() {
                            app.key_fetching = true;
                            spawn_fetch_key(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                        }
                        if wants_models && !app.models_fetching && !app.key_id.is_empty() {
                            app.models_fetching = true;
                            spawn_fetch_models(dir.to_path_buf(), app.key_id.clone(), tx.clone());
                        }
                    }
                }
                PanelAction::Apply(next, msg) => match launch::apply_models(dir, &next) {
                    Ok(()) => {
                        app.models_active = next;
                        last_models_mtime = store::file_mtime(&models_path);
                        app.notice = Some(ModelNotice {
                            text: msg,
                            is_error: false,
                        });
                    }
                    Err(e) => {
                        app.notice = Some(ModelNotice {
                            text: format!("✗ {e}"),
                            is_error: true,
                        });
                    }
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
    fn poll_schedule_stops_on_auth_and_backs_off_on_errors() {
        let now = Instant::now();
        let mut s = PollSchedule::new(now, true);
        s.on_key_err(now, &GatewayError::Network, 42);
        assert!(!s.auth_stopped);
        assert_eq!(s.key_failures, 1);
        let d1 = s.next_key_at.duration_since(now).as_secs();
        assert!((48..=72).contains(&d1), "d1={d1}");

        s.on_key_err(now, &GatewayError::Network, 42);
        let d2 = s.next_key_at.duration_since(now).as_secs();
        assert!((96..=144).contains(&d2), "d2={d2}");

        s.on_key_err(now, &GatewayError::RateLimited(Some(180)), 42);
        let d3 = s.next_key_at.duration_since(now).as_secs();
        assert!((144..=216).contains(&d3), "d3={d3}");

        s.on_key_err(now, &GatewayError::AuthInvalid, 42);
        assert!(s.auth_stopped, "401 must halt automatic polling");

        s.on_key_ok(now, 42);
        assert!(!s.auth_stopped);
        assert_eq!(s.key_failures, 0);
    }

    #[test]
    fn status_panel_renders_budget_models_and_api_note() {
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
                limit_reset: None,
                usage: Some(1250.0),
                expires_at: Some("2027-03-31T00:00:00Z".into()),
            }),
            error_short: None,
            auth_failed: false,
            updated_at: 1,
            updated_hm: "12:04".into(),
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
        let out = render_panel(&mut app, 38, 13);
        assert!(out.contains("上限残: ¥3,750"), "{out}");
        assert!(out.contains("組織残高は API 非対応"), "{out}");
        assert!(out.contains("claude-opus-5-5"), "{out}");
        assert!(out.contains("gpt-6-sol"), "{out}");
        // Non-popup ignores q so user cannot accidentally kill the permanent pane.
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), PanelAction::None);
    }

    #[test]
    fn models_panel_search_filter_preset_and_apply() {
        let st = State::default();
        let catalog = vec![
            "claude-opus-5-5".into(),
            "claude-sonnet-5-5".into(),
            "claude-haiku-5-5".into(),
            "openai/gpt-6-sol".into(),
            "openai/gpt-5-6-sol".into(),
            "openai/gpt-6-astra".into(),
            "google/gemini-2.5-pro".into(),
        ];
        let mut app = PanelApp::new(
            false,
            PanelMode::Models,
            true,
            &st,
            launch::pick_models(&catalog),
            None,
            catalog,
        );
        // Batch preset 2 -> Balanced
        let act = app.on_key(key(KeyCode::Char('2')));
        let PanelAction::Apply(m, msg) = act else {
            panic!("expected Apply, got {act:?}");
        };
        assert_eq!(m.claude.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(m.codex.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(m.pi.as_deref(), Some("claude-sonnet-5-5"));
        assert!(msg.contains("Balanced"));

        // Filter to Codex -> only openai/* remain
        app.on_key(key(KeyCode::Char('f'))); // Claude
        assert_eq!(app.filtered_models().len(), 3);
        app.on_key(key(KeyCode::Char('f'))); // Codex
        assert_eq!(app.filtered_models().len(), 3);

        // Search narrows list (smart-case)
        app.on_key(key(KeyCode::Char('/')));
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.filtered_models(), vec!["openai/gpt-5-6-sol"]);
        app.on_key(key(KeyCode::Enter)); // finish search
        // Enter opens confirm bar, second Enter applies codex+pi
        assert_eq!(app.on_key(key(KeyCode::Enter)), PanelAction::None);
        let PanelAction::Apply(m2, _) = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected Apply");
        };
        assert_eq!(m2.codex.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(m2.pi.as_deref(), Some("openai/gpt-5-6-sol"));

        // Popup closes on q
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), PanelAction::Close);
    }

    #[test]
    fn combined_mode_renders_in_short_pane() {
        let st = State {
            keys: vec![store::SavedKey {
                id: "k1".into(),
                label: "dev".into(),
            }],
            last: Some("k1".into()),
            ..State::default()
        };
        let catalog = vec!["claude-opus-5-5".into(), "openai/gpt-6-sol".into()];
        let mut app = PanelApp::new(
            true,
            PanelMode::Combined,
            false,
            &st,
            launch::pick_models(&catalog),
            None,
            catalog,
        );
        let out = render_panel(&mut app, 38, 22);
        assert!(out.contains("キー: dev"), "{out}");
        assert!(out.contains("claude-opus-5-5"), "{out}");
        assert!(out.contains("[C  P]"), "{out}");
    }
}
