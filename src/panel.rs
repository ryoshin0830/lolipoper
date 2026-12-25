//! herdr unified right-side panel (`sidebar`: Gateway + Models in one zero-void pane)
//! and `Ctrl+B m` model-picker popup (`models --popup`), with running-harness auto-resume.
//!
//! Security & SRE invariants (N-01..N-05, SRE 3.1/3.2):
//! - Never keeps raw API keys in memory across polls; reads from key storage per request.
//! - Read-only with respect to `state.json` (no key add/delete/secret input inside herdr).
//! - Pauses API-key polling when idle/detached and backs off on errors.
//! - Reads management data from cache and delegates refreshes to a separate process.

use crate::browser;
use crate::gateway::{self, BudgetState, GatewayError, KeyInfo};
use crate::launch::{
    self, Access, Fetch, HarnessStatus, ModelsLock, Pick, RunningHarness, Saved, SessionSummary,
};
use crate::mgmt;
use crate::store::{self, MgmtCache, MgmtKeyMeta, MgmtMeta, Models, SavedKey, State, StatusCache};
use crate::theme::{self, Theme};
use crate::tui::{SPINNER, format_expiry, handle_list_nav, poll_tui_step, truncate_width, yen};
use crate::{Result, is_ja};
use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    HighlightSpacing, LineGauge, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Sidebar,
    ModelsPopup,
    GuidePopup,
    QuitPopup,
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
    /// After a 429 on the lists: this panel asks for nothing before then, not even with `r`.
    limited_until: Option<Instant>,
}

impl PollSchedule {
    /// Providers, and which of them the key may use, only come with the models fetch, so it
    /// runs now when either is missing or old, even when the launcher just wrote the list.
    fn new(now: Instant, has_cached_models: bool, has_cached_providers: bool) -> Self {
        Self {
            next_key_at: now,
            next_models_at: if has_cached_models && has_cached_providers {
                now + Duration::from_secs(600)
            } else {
                now
            },
            key_failures: 0,
            auth_stopped: false,
            last_manual_refresh: None,
            limited_until: None,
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

    fn on_lists_limited(&mut self, now: Instant, secs: u64) {
        let until = now + Duration::from_secs(secs);
        self.limited_until = Some(until);
        self.next_models_at = self.next_models_at.max(until);
    }

    /// Seconds left to wait after a 429.
    fn limited_secs(&self, now: Instant) -> Option<u64> {
        let left = self.limited_until?.checked_duration_since(now)?;
        (!left.is_zero()).then(|| left.as_secs().max(1))
    }

    fn can_manual_refresh(&self, now: Instant) -> bool {
        self.last_manual_refresh
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(5))
    }
}

/// Applies ±20% jitter (0.80..=1.20x).
pub(crate) fn jittered(base_secs: u64, seed: u64) -> Duration {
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

/// `main · suffix` in `width` cells, shortening `main` so the suffix stays readable.
fn with_suffix(main: &str, suffix: Option<&str>, width: usize) -> String {
    match suffix {
        Some(suf) => {
            let suf = format!(" · {suf}");
            let main = truncate_width(main, width.saturating_sub(suf.width()).max(4));
            truncate_width(&format!("{main}{suf}"), width)
        }
        None => truncate_width(main, width),
    }
}

fn pad_col(s: &str, width: usize) -> String {
    let shown = truncate_width(s, width);
    format!("{shown}{}", " ".repeat(width.saturating_sub(shown.width())))
}

/// A line of the model list: a model (Enter: provider left to the gateway), or, under a
/// model two or more providers serve, one of those providers (Enter: pinned to it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRow {
    Model(String),
    Provider {
        model: String,
        provider: String,
        last: bool,
    },
}

impl ModelRow {
    fn model(&self) -> &str {
        match self {
            Self::Model(m) | Self::Provider { model: m, .. } => m,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum PanelAction {
    None,
    Close,
    Refresh,
    /// A model, pinned to a provider or (`None`) left to the gateway.
    SelectModel(String, Option<String>),
    StartRestart(Vec<(usize, RunningHarness)>),
    OpenQuit,
    ConfirmQuit,
    TogglePanelAndClose,
    RestoreShellAndClose,
    OpenConsole,
}

pub struct PanelApp {
    pub ja: bool,
    pub theme: Theme,
    pub mode: PanelMode,
    pub key_id: String,
    pub key_label: String,
    pub active_saved_key: Option<SavedKey>,
    pub mgmt: Option<MgmtMeta>,
    pub mgmt_cache: Option<MgmtCache>,
    pub key_info: Option<KeyInfo>,
    pub key_error: Option<GatewayError>,
    pub key_updated_at: u64,
    pub key_fetching: bool,
    pub models_active: Models,
    pub catalog: Vec<String>,
    /// Providers per model from the public catalog; empty when it could not be loaded,
    /// and then the panel looks and works as it did before providers existed.
    pub providers: gateway::Providers,
    /// Which of them the key in use may not use, as far as the gateway could be asked.
    pub access: Access,
    pub models_error: Option<GatewayError>,
    /// True until the model list, the provider catalog and the access checks have all ended.
    pub models_fetching: bool,
    /// The lists as they were when `r` was pressed, to say what changed; `None` for the
    /// panel's own polls, which stay silent.
    before_refresh: Option<(Vec<String>, gateway::Providers)>,
    /// The model just picked, until it is saved (another process may be saving right now).
    pending_pick: Option<Pick>,
    pub search: String,
    pub searching: bool,
    pub notice: Option<(String, bool)>,
    /// Enter was pressed on a provider the key may not use; until the next key.
    refused: bool,
    pub restart: Option<RestartModal>,
    pub restarting: bool,
    pub sidebar_guide: bool,
    pub quit_confirm: bool,
    pub session_summary: Option<SessionSummary>,
    pub guide_scroll: u16,
    pub list: ListState,
    pub tick: usize,
}

/// `text` in rows of at most `width` cells: broken at spaces, and anywhere in a word longer
/// than a row (Japanese). `Paragraph`'s own wrapping lets a wide character run over an odd
/// width, which loses characters, and does not tell how many rows it takes.
fn wrap_notice(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        for word in line.split_whitespace() {
            if !row.is_empty() {
                // A longer word starts here if at least its first character fits.
                let need = if word.width() > width {
                    2
                } else {
                    word.width()
                };
                if row.width() + 1 + need > width {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.push(' ');
                }
            }
            for c in word.chars() {
                if !row.is_empty() && row.width() + c.width().unwrap_or(0) > width {
                    rows.push(std::mem::take(&mut row));
                }
                row.push(c);
            }
        }
        rows.push(row);
    }
    rows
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
        let active_saved_key = state.keys.iter().find(|k| k.id == key_id).cloned();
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
            active_saved_key,
            mgmt: state.mgmt.clone(),
            mgmt_cache: None,
            key_info,
            key_error: None,
            key_updated_at,
            key_fetching: false,
            models_active,
            catalog,
            providers: gateway::Providers::new(),
            access: Access::default(),
            models_error: None,
            models_fetching: false,
            before_refresh: None,
            pending_pick: None,
            search: String::new(),
            searching: false,
            notice: None,
            refused: false,
            restart: None,
            restarting: false,
            sidebar_guide: false,
            quit_confirm: false,
            session_summary: None,
            guide_scroll: 0,
            list: ListState::default(),
            tick: 0,
        };
        // Position cursor on the active model on startup without reordering the list (M3).
        app.select_active();
        app
    }

    fn s<'a>(&self, ja: &'a str, en: &'a str) -> &'a str {
        if self.ja { ja } else { en }
    }

    fn valid_mgmt_cache(&self) -> Option<&MgmtCache> {
        let meta = self.mgmt.as_ref()?;
        self.mgmt_cache.as_ref().filter(|c| c.belongs_to(meta))
    }

    fn matched_mgmt_key(&self) -> Option<&MgmtKeyMeta> {
        let cache = self.valid_mgmt_cache()?;
        let saved = self.active_saved_key.as_ref()?;
        cache.match_key(saved)
    }

    /// Stable provider ordering (Claude -> OpenAI -> others, preserving gateway order within
    /// each tier). Keeps row positions fixed when switching models so cursor never jumps (M3).
    /// Search also matches provider names (`/vertex`).
    pub fn filtered_models(&self) -> Vec<&String> {
        let mut items: Vec<&String> = self
            .catalog
            .iter()
            .filter(|id| {
                smart_case_contains(id, &self.search)
                    || self
                        .providers_of(id)
                        .iter()
                        .any(|p| smart_case_contains(p, &self.search))
            })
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

    /// The visible list: each model, with its providers under it when it has a choice.
    pub fn rows(&self) -> Vec<ModelRow> {
        let mut rows = Vec::new();
        for id in self.filtered_models() {
            rows.push(ModelRow::Model(id.clone()));
            if self.has_choice(id) {
                let ps = self.providers_of(id);
                rows.extend(ps.iter().enumerate().map(|(i, p)| ModelRow::Provider {
                    model: id.clone(),
                    provider: p.clone(),
                    last: i + 1 == ps.len(),
                }));
            }
        }
        rows
    }

    /// Puts the cursor on the active row (the pinned provider's row when there is one).
    fn select_active(&mut self) {
        match self.rows().iter().position(|r| self.is_row_active(r)) {
            Some(i) => self.list.select(Some(i)),
            None => self.sync_selection(),
        }
    }

    /// The model and provider under the cursor, to find the same row again after the
    /// list changes.
    fn cursor_key(&self) -> Option<(String, Option<String>)> {
        self.selected_row().map(|r| match r {
            ModelRow::Model(m) => (m, None),
            ModelRow::Provider {
                model, provider, ..
            } => (model, Some(provider)),
        })
    }

    /// Puts the cursor back on `key`'s row; on its model's row if the provider is gone.
    fn restore_cursor(&mut self, key: Option<(String, Option<String>)>) {
        let rows = self.rows();
        let at = key.and_then(|(m, p)| {
            rows.iter()
                .position(|r| {
                    matches!(r, ModelRow::Provider { model, provider, .. }
                        if *model == m && Some(provider) == p.as_ref())
                })
                .or_else(|| rows.iter().position(|r| *r == ModelRow::Model(m.clone())))
        });
        match at {
            Some(i) => self.list.select(Some(i)),
            None => self.sync_selection(),
        }
    }

    /// Replaces the model list; the cursor stays on the same model when rows move.
    pub fn set_catalog(&mut self, ids: Vec<String>) {
        let key = self.cursor_key();
        self.catalog = ids;
        self.restore_cursor(key);
    }

    /// Replaces the provider catalog; the cursor stays on the same row when rows move.
    pub fn set_providers(&mut self, p: gateway::Providers) {
        let key = self.cursor_key();
        self.providers = p;
        self.restore_cursor(key);
    }

    /// `r`: the next result is reported, also when a poll was already on its way.
    fn begin_refresh(&mut self) {
        self.notice = None;
        self.before_refresh = Some((self.catalog.clone(), self.providers.clone()));
    }

    /// Takes the result of a model list fetch (already saved for the harnesses). A failure
    /// keeps the list and the providers as they are and shows until a fetch succeeds.
    fn on_models(&mut self, res: std::result::Result<Vec<String>, GatewayError>) {
        match res {
            Ok(ids) => {
                self.set_catalog(ids);
                self.models_error = None;
            }
            Err(e) => {
                self.models_error = Some(e);
                self.before_refresh = None;
            }
        }
    }

    /// Shows what became of a fetched model list.
    fn on_list_saved(&mut self, dir: &Path, ids: Vec<String>, saved: Result<Saved>) {
        match saved {
            Ok(Saved::Yes(_)) => self.on_models(Ok(ids)),
            Ok(Saved::Newer) => self.on_models(Ok(launch::saved_list(dir, &self.key_id))),
            Ok(Saved::OtherKey) => {}
            Err(e) => self.on_save_error(&*e),
        }
    }

    /// Shows what became of a fetched catalog. One that could not be fetched (`None`) hides
    /// every provider choice (a saved pin still shows in GATEWAY and is still sent).
    fn on_providers_saved(
        &mut self,
        dir: &Path,
        providers: Option<gateway::Providers>,
        saved: Result<Saved>,
    ) {
        let gone = match saved {
            Ok(Saved::Yes(gone)) => {
                let ok = providers.is_some();
                self.models_active = store::load_models(dir);
                self.set_providers(providers.unwrap_or_default());
                let head = self.before_refresh.is_some();
                self.report_refresh(ok);
                gone.map(|p| (p, head))
            }
            Ok(Saved::Newer) => {
                self.set_catalog(launch::saved_list(dir, &self.key_id));
                self.set_providers(store::load_providers_cache(dir));
                // A catalog is only ever saved after its own list. If the one there is older,
                // the newer fetch's is still to come, or never will.
                let mtime = |f: &str| store::file_mtime(&dir.join(f));
                self.report_refresh(mtime("providers-cache.json") > mtime(launch::LIST_FILE));
                None
            }
            Ok(Saved::OtherKey) => None,
            Err(e) => {
                self.on_save_error(&*e);
                None
            }
        };
        if let Some((gone, refreshed)) = gone {
            let head = self.notice.take().filter(|_| refreshed);
            let head = head.map_or(String::new(), |(txt, _)| txt + "\n");
            self.notice = Some((
                if self.ja {
                    format!("{head}経由 {gone} は一覧から消えました\n自動に戻しました")
                } else {
                    format!("{head}{gone} no longer serves this model\nBack to auto")
                },
                true,
            ));
        }
    }

    /// Shows which providers the key may not use, once that is known: the marks come after the
    /// list and never hold it back. A pin it denies is already back to auto. This is the end of
    /// a fetch, also of one that failed.
    fn on_access_saved(&mut self, dir: &Path, access: Access, saved: Result<Saved>) {
        self.models_fetching = false;
        // `r` was pressed after the catalog had answered, so nothing was said yet.
        if matches!(saved, Ok(Saved::Yes(_) | Saved::Newer)) {
            self.report_refresh(!self.providers.is_empty());
        }
        match saved {
            Ok(Saved::Yes(gone)) => {
                self.access = access;
                self.models_active = store::load_models(dir);
                if let Some(p) = gone {
                    self.notice = Some((
                        if self.ja {
                            format!("経由 {p} は利用不可になりました\n自動に戻しました")
                        } else {
                            format!("{p} is unavailable now\nBack to auto")
                        },
                        true,
                    ));
                }
            }
            Ok(Saved::Newer) => self.access = Access::load(dir, &self.key_id),
            Ok(Saved::OtherKey) => {}
            Err(e) => self.on_save_error(&*e),
        }
    }

    /// The files are as before, so what is on screen stays too.
    fn on_save_error(&mut self, e: &dyn std::error::Error) {
        self.before_refresh = None;
        self.notice = Some((format!("✗ {e}"), true));
    }

    /// Says what `r` changed, once the model list and the catalog have both answered.
    fn report_refresh(&mut self, catalog_ok: bool) {
        let Some((models, providers)) = self.before_refresh.take() else {
            return;
        };
        let missing_from =
            |a: &[String], b: &[String]| a.iter().filter(|id| !b.contains(id)).count();
        let added = missing_from(&self.catalog, &models);
        let removed = missing_from(&models, &self.catalog);
        let models_part = match (added, removed) {
            (0, 0) => self.s("増減なし", "same models").to_string(),
            _ => format!("{} +{added} −{removed}", self.s("モデル", "models")),
        };
        let head = if catalog_ok {
            self.s("✓ 更新済", "✓ Refreshed")
        } else {
            self.s("一覧だけ更新済", "List only refreshed")
        };
        let mut text = format!("{head} · {models_part}");
        if !catalog_ok {
            text.push_str(self.s(
                "\n✗ 経由は取得できません · r 再試行",
                "\n✗ Providers unavailable · r retry",
            ));
        } else if !providers.is_empty()
            && models.iter().any(|id| {
                self.catalog.contains(id)
                    && gateway::providers_for(&providers, id) != self.providers_of(id)
            })
        {
            text.push_str(self.s("\n経由 (プロバイダー) に変更あり", "\nProviders changed"));
        }
        if added > 0 {
            text.push_str(self.s(
                "\npi・dsh はすぐ選べます\nclaude・codex は ↵ で選び再起動",
                "\npi, dsh: pick it right away\nclaude, codex: ↵ here, restart",
            ));
        }
        self.notice = Some((text, !catalog_ok));
    }

    /// The model in use is no longer in the list. Nothing is switched: the user picks.
    fn active_missing(&self) -> bool {
        !self.catalog.is_empty()
            && self
                .models_active
                .active
                .as_ref()
                .is_some_and(|m| !self.catalog.contains(m))
    }

    /// Drops a pick that is still waiting to be saved; false if there is none.
    fn cancel_pick(&mut self) -> bool {
        let waiting = self.pending_pick.take().is_some();
        if waiting {
            let text = self.s("切り替えを取り消しました", "Switch cancelled");
            self.notice = Some((text.into(), true));
        }
        waiting
    }

    fn sync_selection(&mut self) {
        let n = self.rows().len();
        // Scroll back to the top when the list changes (a search narrows it); the list
        // scrolls down again by itself to keep the cursor in view.
        *self.list.offset_mut() = 0;
        self.list
            .select((n > 0).then(|| self.list.selected().unwrap_or(0).min(n - 1)));
    }

    fn selected_row(&self) -> Option<ModelRow> {
        self.list
            .selected()
            .and_then(|i| self.rows().into_iter().nth(i))
    }

    /// Two or more providers to choose from (one is no choice: nothing extra is shown).
    fn has_choice(&self, id: &str) -> bool {
        self.providers_of(id).len() >= 2
    }

    /// A provider row the key in use may not pin.
    fn is_denied(&self, row: &ModelRow) -> bool {
        matches!(row, ModelRow::Provider { model, provider, .. }
            if self.access.denies(model, provider))
    }

    fn allow_hint(&self) -> &'static str {
        self.s("コンソールで許可", "Allow in console")
    }

    /// `自動 (2社)`: how many providers the gateway can pick from for `id`.
    fn auto_label(&self, id: &str) -> String {
        let n = self
            .providers_of(id)
            .iter()
            .filter(|p| !self.access.denies(id, p))
            .count();
        if self.ja {
            format!("自動 ({n}社)")
        } else {
            format!("auto ({n})")
        }
    }

    /// The row the `●` goes on: the pinned provider's row, else the model's own row.
    fn is_row_active(&self, row: &ModelRow) -> bool {
        let m = &self.models_active;
        if m.active.as_deref() != Some(row.model()) {
            return false;
        }
        let pinned = m.provider.as_deref().filter(|p| {
            self.has_choice(row.model()) && self.providers_of(row.model()).iter().any(|x| x == p)
        });
        match row {
            ModelRow::Model(_) => pinned.is_none(),
            ModelRow::Provider { provider, .. } => pinned == Some(provider.as_str()),
        }
    }

    /// Muted label at the right of a model row: its one provider, or auto when it has a
    /// choice, in the longest form that fits in `room` cells.
    fn row_label(&self, id: &str, room: usize) -> Option<String> {
        let forms = match self.providers_of(id) {
            [] => vec![],
            [p] => vec![p.clone()],
            _ => vec![self.auto_label(id), self.s("自動", "auto").into()],
        };
        forms.into_iter().find(|l| l.width() <= room)
    }

    /// GATEWAY `経由` value for the active model, `None` when there is nothing to say
    /// (no catalog and nothing pinned: the panel then looks as it did before).
    fn via(&self) -> Option<(String, Style)> {
        let m = &self.models_active;
        let id = m.active.as_deref()?;
        if let Some(p) = m.provider.as_deref() {
            let txt = if self.ja {
                format!("{p} 固定")
            } else {
                format!("{p} pinned")
            };
            return Some((txt, self.theme.accent_brand));
        }
        match self.providers_of(id) {
            [] => None,
            [p] => Some((p.clone(), self.theme.text_muted)),
            _ => Some((self.auto_label(id), self.theme.text_primary)),
        }
    }

    /// Footer label for Enter on the highlighted row.
    fn apply_label(&self) -> &'static str {
        match self.selected_row() {
            Some(r) if self.is_denied(&r) => self.s("不可", "n/a"),
            Some(ModelRow::Provider { .. }) => self.s("固定", "pin"),
            Some(ModelRow::Model(id)) if self.has_choice(&id) => self.s("自動", "auto"),
            _ => self.s("適用", "apply"),
        }
    }

    /// Platform providers serving `id` (empty: unknown, show nothing).
    fn providers_of(&self, id: &str) -> &[String] {
        gateway::providers_for(&self.providers, id)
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
        self.key_fetching
            || self.models_fetching
            || self.pending_pick.is_some()
            || self.restarting
            || ((self.mode == PanelMode::QuitPopup || self.quit_confirm)
                && self.session_summary.is_none())
    }

    fn scroll_guide(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.guide_scroll = self.guide_scroll.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.guide_scroll = self.guide_scroll.saturating_add(1);
                true
            }
            KeyCode::PageUp => {
                self.guide_scroll = self.guide_scroll.saturating_sub(6);
                true
            }
            KeyCode::PageDown => {
                self.guide_scroll = self.guide_scroll.saturating_add(6);
                true
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.guide_scroll = 0;
                true
            }
            _ => false,
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> PanelAction {
        self.refused = false;
        if k.code == KeyCode::Esc && self.cancel_pick() {
            return PanelAction::None;
        }
        let is_popup = self.mode != PanelMode::Sidebar;
        let ctrl_c = k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c');

        // Quit confirmation (popup or sidebar modal): ONLY `y`/`Y` quits; `Enter` never quits.
        if self.mode == PanelMode::QuitPopup || self.quit_confirm {
            if ctrl_c || matches!(k.code, KeyCode::Esc | KeyCode::Char('n' | 'N')) {
                if self.mode == PanelMode::QuitPopup {
                    return PanelAction::Close;
                }
                self.quit_confirm = false;
                return PanelAction::None;
            }
            if matches!(k.code, KeyCode::Char('y' | 'Y'))
                && !k
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return PanelAction::ConfirmQuit;
            }
            return PanelAction::None;
        }

        // `Ctrl+B ?` guide action hub popup
        if self.mode == PanelMode::GuidePopup {
            if ctrl_c || matches!(k.code, KeyCode::Esc | KeyCode::Char('?')) {
                return PanelAction::Close;
            }
            if self.scroll_guide(k.code) {
                return PanelAction::None;
            }
            self.notice = None;
            return match k.code {
                KeyCode::Char('i') => PanelAction::TogglePanelAndClose,
                KeyCode::Char('n') => PanelAction::RestoreShellAndClose,
                KeyCode::Char('m') => {
                    self.mode = PanelMode::ModelsPopup;
                    PanelAction::None
                }
                KeyCode::Char('o') => PanelAction::OpenConsole,
                KeyCode::Char('q') => {
                    self.mode = PanelMode::QuitPopup;
                    self.session_summary = None;
                    PanelAction::OpenQuit
                }
                _ => PanelAction::None,
            };
        }

        if ctrl_c {
            if is_popup && self.restarting {
                return PanelAction::None;
            }
            if self.restart.is_some() {
                self.restart = None;
                return PanelAction::None;
            }
            if self.sidebar_guide {
                self.sidebar_guide = false;
                self.guide_scroll = 0;
                return PanelAction::None;
            }
            return if is_popup {
                PanelAction::Close
            } else {
                PanelAction::None
            };
        }

        // Inline sidebar guide view (`?` inside sidebar)
        if self.mode == PanelMode::Sidebar && self.sidebar_guide {
            if matches!(k.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.sidebar_guide = false;
                self.guide_scroll = 0;
                self.notice = None;
                return PanelAction::None;
            }
            if k.code == KeyCode::Char('o') {
                return PanelAction::OpenConsole;
            }
            if k.code == KeyCode::Char('q') {
                self.quit_confirm = true;
                self.session_summary = None;
                return PanelAction::OpenQuit;
            }
            self.scroll_guide(k.code);
            return PanelAction::None;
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
            let len = self.rows().len();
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

        let len = self.rows().len();
        if handle_list_nav(&mut self.list, len, k.code) {
            return PanelAction::None;
        }
        match k.code {
            KeyCode::Char('/') => {
                self.searching = true;
                self.notice = None;
            }
            KeyCode::Enter => {
                if let Some(row) = self.selected_row() {
                    self.notice = None;
                    if self.is_denied(&row) {
                        self.refused = true;
                        return PanelAction::None;
                    }
                    return match row {
                        ModelRow::Model(id) => PanelAction::SelectModel(id, None),
                        ModelRow::Provider {
                            model, provider, ..
                        } => PanelAction::SelectModel(model, Some(provider)),
                    };
                }
            }
            KeyCode::Char('r') => return PanelAction::Refresh,
            KeyCode::Char('o') if self.mode == PanelMode::Sidebar => {
                self.notice = None;
                return PanelAction::OpenConsole;
            }
            KeyCode::Esc => {
                if !self.search.is_empty() {
                    self.search.clear();
                    self.sync_selection();
                } else if is_popup {
                    return PanelAction::Close;
                }
            }
            KeyCode::Char('?') if self.mode == PanelMode::Sidebar => {
                self.sidebar_guide = true;
                self.guide_scroll = 0;
            }
            KeyCode::Char('q') if self.mode == PanelMode::Sidebar => {
                self.quit_confirm = true;
                self.session_summary = None;
                return PanelAction::OpenQuit;
            }
            KeyCode::Char('q') if is_popup => return PanelAction::Close,
            _ => {}
        }
        PanelAction::None
    }

    fn popup_content_area(full: Rect, max_w: u16) -> Rect {
        let inner = full.inner(Margin::new(
            if full.width >= 56 { 2 } else { 1 },
            u16::from(full.height >= 14),
        ));
        if inner.width > max_w + 2 {
            Rect::new(
                inner.x + (inner.width - max_w) / 2,
                inner.y,
                max_w,
                inner.height,
            )
        } else {
            inner
        }
    }

    pub fn render(&mut self, f: &mut Frame) {
        let full = f.area();
        let (min_w, min_h, too_small_msg, too_small_st) = match self.mode {
            PanelMode::GuidePopup => (
                36,
                10,
                self.s(
                    "端末が狭すぎます (最小 36x10) · Esc 閉じる",
                    "Terminal too small (min 36x10) · Esc close",
                ),
                self.theme.status_warn,
            ),
            PanelMode::QuitPopup => (
                28,
                8,
                self.s("終了しますか？ y / Esc", "Quit completely? y / Esc"),
                self.theme.status_error,
            ),
            PanelMode::Sidebar | PanelMode::ModelsPopup => (
                20,
                6,
                self.s(
                    "幅不足 · ^B b · ^B i · ^B ?",
                    "Too narrow · ^B b · ^B i · ^B ?",
                ),
                self.theme.status_warn,
            ),
        };
        if full.width < min_w || full.height < min_h {
            f.render_widget(
                Paragraph::new(Line::styled(too_small_msg, too_small_st)).wrap(Wrap { trim: true }),
                full,
            );
            return;
        }

        let inner = full.inner(Margin::new(
            if full.width >= 36 { 2 } else { 1 },
            u16::from(full.height >= 16),
        ));
        match self.mode {
            PanelMode::GuidePopup => self.render_guide_popup(f, Self::popup_content_area(full, 82)),
            PanelMode::QuitPopup => self.render_quit_body(f, Self::popup_content_area(full, 64)),
            PanelMode::Sidebar if self.sidebar_guide => self.render_sidebar_guide(f, inner),
            PanelMode::Sidebar => self.render_sidebar(f, inner),
            PanelMode::ModelsPopup => self.render_popup_models(f, inner),
        }

        if self.restart.is_some() {
            theme::dim_area(f, full);
            self.render_restart_modal(f, full);
        } else if self.quit_confirm {
            theme::dim_area(f, full);
            let modal_inner = self.theme.open_modal(f, full, 64, 15, "", full.width < 56);
            self.render_quit_body(f, modal_inner);
        }
    }

    /// Unified right-side panel: exact-fit `GATEWAY` on top + `MODELS` (+ inline `GUIDE` when tall enough).
    fn render_sidebar(&mut self, f: &mut Frame, area: Rect) {
        let compact = area.height < 18 || area.width < 26;
        let show_inline_guide = area.height >= 26 && area.width >= 28;
        let cost_rows = self.mgmt_cost_rows(area.width as usize);
        let gw_h = self.gateway_height(compact, cost_rows.len() as u16);
        let [gw_a, gap_a, models_a] = Layout::vertical([
            Constraint::Length(gw_h),
            Constraint::Length(u16::from(!compact)),
            Constraint::Min(6),
        ])
        .areas(area);
        let _ = gap_a;
        self.render_gateway_section(f, gw_a, compact, cost_rows);
        self.render_models_section(f, models_a, compact, true, show_inline_guide);
    }

    /// `Ctrl+B m` model-picker popup.
    fn render_popup_models(&mut self, f: &mut Frame, area: Rect) {
        let compact = area.height < 14 || area.width < 32;
        let head_h = if compact { 2 } else { 3 };
        let [head_a, body_a] =
            Layout::vertical([Constraint::Length(head_h), Constraint::Min(5)]).areas(area);

        let w = head_a.width as usize;
        let active = self.models_active.active.as_deref().unwrap_or("-");
        let via = self.via().map(|(v, _)| v);
        let mut h_lines = vec![
            Line::styled(
                truncate_width(self.s("モデルを選択", "Select Model"), w),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
            Line::from(vec![
                Span::styled(self.s("現在: ", "Active: "), self.theme.text_muted),
                Span::styled(
                    with_suffix(active, via.as_deref(), w.saturating_sub(8).max(8)),
                    self.active_style(),
                ),
            ]),
        ];
        if !compact {
            h_lines.push(Line::from(""));
        }
        f.render_widget(Paragraph::new(h_lines), head_a);
        self.render_models_section(f, body_a, compact, false, false);
    }

    fn active_style(&self) -> Style {
        if self.active_missing() {
            self.theme.status_warn
        } else {
            self.theme.accent_brand
        }
    }

    fn gateway_height(&self, compact: bool, cost_rows: u16) -> u16 {
        if compact {
            return 4;
        }
        let via = u16::from(self.via().is_some());
        if self.matched_mgmt_key().is_some_and(|m| m.blocked)
            || self.key_error.as_ref().is_some_and(GatewayError::is_auth)
        {
            return 5 + via;
        }
        let Some(info) = &self.key_info else {
            return 4 + via;
        };
        let stale = u16::from(self.key_error.is_some());
        match info.budget_state() {
            BudgetState::NoLimit => 5 + cost_rows + stale + via,
            _ => 7 + cost_rows + stale + via,
        }
    }

    fn mgmt_cost_rows(&self, width: usize) -> Vec<Line<'static>> {
        let Some(cache) = self.valid_mgmt_cache() else {
            return Vec::new();
        };
        let val_w = width.saturating_sub(10);
        if cache.auth_error.is_some() {
            return vec![self.kv_row(
                "管理連携",
                "Mgmt",
                self.s("トークン無効 (再起動後 t)", "Token invalid (t on launch)"),
                self.theme.status_warn,
                val_w,
            )];
        }
        let Some(org_cost) = &cache.org_cost else {
            let status = if cache.rate_limited {
                self.s("レート制限中", "Rate limited")
            } else {
                self.s("取得できません", "Unavailable")
            };
            return vec![self.kv_row("費用", "Cost", status, self.theme.status_warn, val_w)];
        };
        let project_cost = self.matched_mgmt_key().map(|key| {
            cache
                .project_costs
                .get(&key.project_id)
                .cloned()
                .unwrap_or_default()
        });
        let (ja_k, en_k, cost) = match &project_cost {
            Some(cost) => ("PJ費用", "Proj cost", cost),
            None => ("組織費用", "Org cost", org_cost),
        };
        let (today, month) = (yen(cost.today_jpy), yen(cost.month_jpy));
        let today = if self.ja {
            format!("今日{today}")
        } else {
            today
        };
        let month = format!("{}{month}", self.s("月", "Mo "));
        let mut value = format!("{today} / {month}");
        if cache.rate_limited {
            let mut rows = vec![self.kv_row(
                ja_k,
                en_k,
                self.s("レート制限中", "Rate limited"),
                self.theme.status_warn,
                val_w,
            )];
            if value.width() > width {
                rows.extend([today, month].map(|text| Line::styled(text, self.theme.text_muted)));
            } else {
                rows.push(Line::styled(value, self.theme.text_muted));
            }
            return rows;
        }
        let cached = self.s(" (キャッシュ)", " (cached)");
        if cache
            .cost_updated_at
            .is_some_and(|at| store::now_unix().saturating_sub(at) >= mgmt::REFRESH_SECS)
            && value.width() + cached.width() <= val_w
        {
            value.push_str(cached);
        }
        let style = if self.key_error.is_some() {
            self.theme.text_muted
        } else {
            self.theme.text_primary
        };
        vec![self.kv_row(ja_k, en_k, &value, style, val_w)]
    }

    fn kv_row(&self, ja: &str, en: &str, val: &str, style: Style, val_w: usize) -> Line<'static> {
        self.theme
            .kv_line(self.s(ja, en), 10, val, style, val_w + 10)
    }

    fn render_gateway_section(
        &self,
        f: &mut Frame,
        area: Rect,
        compact: bool,
        cost_rows: Vec<Line<'static>>,
    ) {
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
        let model_row = self.kv_row("モデル", "Model", active, self.active_style(), val_w);
        let via_row = self
            .via()
            .map(|(txt, st)| self.kv_row("経由", "Via", &txt, st, val_w));

        let is_blocked = self.matched_mgmt_key().is_some_and(|m| m.blocked);

        if compact {
            let (summary, sum_st) = if is_blocked {
                let suf = format!(" · {}", self.s("停止中", "blocked"));
                let k_w = w.saturating_sub(suf.width()).max(4);
                (
                    format!("{}{suf}", truncate_width(&self.key_label, k_w)),
                    self.theme.status_error.add_modifier(Modifier::BOLD),
                )
            } else {
                let txt = match &self.key_info {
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
                (txt, self.theme.text_primary)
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
                Line::styled(truncate_width(&summary, w), sum_st),
                exp_line,
                Line::styled(
                    with_suffix(active, self.models_active.provider.as_deref(), w),
                    self.active_style(),
                ),
            ];
            f.render_widget(Paragraph::new(lines), area);
            return;
        }

        let warning = if is_blocked {
            Some((
                self.s(
                    "✗ このキーはコンソールで停止中です",
                    "✗ This key is blocked in the console",
                ),
                self.s(
                    "o でコンソールを確認 · r で再確認",
                    "o open console · r refresh",
                ),
            ))
        } else if self.key_error.as_ref().is_some_and(GatewayError::is_auth) {
            Some((
                self.s("✗ API キー無効/失効", "✗ API key invalid/revoked"),
                self.s(
                    "再起動してキー切替 (r 再確認)",
                    "Restart to switch key (r retry)",
                ),
            ))
        } else {
            None
        };
        if let Some((warning, hint)) = warning {
            let mut lines = vec![
                header,
                key_row,
                Line::styled(
                    truncate_width(warning, w),
                    self.theme.status_error.add_modifier(Modifier::BOLD),
                ),
                Line::styled(truncate_width(hint, w), self.theme.text_muted),
                model_row,
            ];
            lines.extend(via_row);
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
            let mut lines = vec![header, key_row, st_line, model_row];
            lines.extend(via_row);
            f.render_widget(Paragraph::new(lines), area);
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
            ];
            lines.extend(cost_rows);
            lines.push(model_row);
            lines.extend(via_row);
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
        let mgmt_reset = self
            .matched_mgmt_key()
            .and_then(|m| m.next_budget_reset_at.as_deref())
            .and_then(mgmt::format_reset_short)
            .map(|r| format!("{r}↻"));
        let reset_tag = mgmt_reset.as_deref().or_else(|| info.reset_label(self.ja));
        if let Some(reset) = reset_tag {
            let with_r = format!("{used_val} ({reset})");
            if with_r.width() <= val_w {
                used_val = with_r;
            }
        }
        let mut bot = vec![
            self.kv_row("利用", "Used", &used_val, self.theme.text_muted, val_w),
            exp_row,
        ];
        bot.extend(cost_rows);
        bot.push(model_row);
        bot.extend(via_row);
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
        show_inline_guide: bool,
    ) {
        let w = area.width as usize;
        let filtered: Vec<String> = self.filtered_models().into_iter().cloned().collect();
        let rows = self.rows();
        let notices = self.current_notices();
        let notice_lines: Vec<Line> = notices
            .iter()
            .flat_map(|(txt, st)| {
                wrap_notice(txt, w)
                    .into_iter()
                    .map(|l| Line::styled(l, *st))
            })
            .collect();
        let notice_h = notice_lines.len() as u16;
        let guide_h: u16 = if show_inline_guide { 5 } else { 0 };

        let [
            head_a,
            search_a,
            gap_a,
            list_a,
            notice_a,
            guide_a,
            sep_a,
            foot_a,
        ] = Layout::vertical([
            Constraint::Length(u16::from(show_heading)),
            Constraint::Length(if compact { 1 } else { 3 }),
            Constraint::Length(u16::from(!compact)),
            Constraint::Min(2),
            Constraint::Length(notice_h),
            Constraint::Length(guide_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let _ = gap_a;

        if show_heading {
            // `r` is named on the list it refreshes: the footer is full at this width, and the
            // GUIDE section is not drawn on short panes.
            let title = format!("MODELS ({})", filtered.len());
            let hint = self
                .refresh_label()
                .unwrap_or_else(|| format!("r {}", self.s("更新", "refresh")));
            f.render_widget(
                Paragraph::new(self.section_rule_with_hint(&title, &hint, w)),
                head_a,
            );
        }

        // Search input (rounded surface box on standard size, 1-line in compact) with real cursor
        let count_str = if !show_heading {
            self.refresh_label().unwrap_or_else(|| {
                if self.ja {
                    format!("{}件", filtered.len())
                } else {
                    format!("{}", filtered.len())
                }
            })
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
            let overflows = rows.len() > list_a.height as usize;
            let right_pad: u16 = if overflows { 2 } else { 0 };
            let list_inner = Rect::new(
                list_a.x,
                list_a.y,
                list_a.width.saturating_sub(right_pad),
                list_a.height,
            );
            let name_w = (list_inner.width as usize).saturating_sub(4).max(6);
            let selected = self.list.selected();
            let items: Vec<ListItem> = rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let active = self.is_row_active(row);
                    let mut spans = vec![if active {
                        Span::styled("● ", self.theme.accent_brand)
                    } else {
                        Span::raw("  ")
                    }];
                    let primary_st = if active {
                        self.theme.accent_brand
                    } else {
                        self.theme.text_primary
                    };
                    let id = match row {
                        ModelRow::Provider { provider, last, .. } => {
                            let glyph = if *last { "└ " } else { "├ " };
                            let glyph_st = if selected == Some(i) {
                                primary_st
                            } else {
                                self.theme.border_subtle
                            };
                            spans.push(Span::styled(glyph, glyph_st));
                            let w = name_w.saturating_sub(2);
                            if self.is_denied(row) {
                                // Said in words, so it reads the same without colours. A
                                // narrow pane shortens the words, then the name.
                                let long = self.s("利用不可", "unavailable");
                                let label = if provider.width() + 1 + long.width() <= w {
                                    long
                                } else {
                                    self.s("不可", "n/a")
                                };
                                let name = pad_col(provider, w.saturating_sub(label.width() + 1));
                                let st = if selected == Some(i) {
                                    self.theme.text_primary
                                } else {
                                    self.theme.text_muted
                                };
                                spans.push(Span::styled(format!("{name} {label}"), st));
                            } else {
                                spans.push(Span::styled(truncate_width(provider, w), primary_st));
                            }
                            return ListItem::new(Line::from(spans));
                        }
                        ModelRow::Model(id) => id,
                    };
                    let shown = truncate_width(id, name_w);
                    // The provider goes at the right only where the whole name still fits.
                    let label = self.row_label(id, name_w.saturating_sub(id.width() + 1));
                    let used = shown.width();
                    if let Some((prov, rest)) = shown.split_once('/') {
                        spans.push(Span::styled(format!("{prov}/"), self.theme.text_muted));
                        spans.push(Span::styled(rest.to_string(), primary_st));
                    } else {
                        spans.push(Span::styled(shown, primary_st));
                    }
                    if let Some(l) = label {
                        // On the cursor row, one style across the gap and label keeps the
                        // highlight bar whole under REVERSED (16-colour / NO_COLOR) themes.
                        let st = if selected == Some(i) {
                            primary_st
                        } else {
                            self.theme.text_muted
                        };
                        spans.push(Span::styled(" ".repeat(name_w - used - l.width()), st));
                        spans.push(Span::styled(l, st));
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
                    ScrollbarState::new(rows.len()).position(self.list.selected().unwrap_or(0));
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

        f.render_widget(Paragraph::new(notice_lines), notice_a);

        if show_inline_guide {
            self.render_inline_guide(f, guide_a);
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
                (enter_k, self.apply_label()),
                ("/", self.s("検索", "search")),
                ("r", ref_v),
                ("Esc", self.s("閉じる", "close")),
            ]
        } else if w < 26 && !self.ja {
            let apply = if self.apply_label() == "apply" {
                "use"
            } else {
                self.apply_label()
            };
            vec![("↵", apply), ("?", "?"), ("q", "quit")]
        } else if w < 34 {
            vec![
                ("↵", self.apply_label()),
                ("?", self.s("詳", "help")),
                ("q", self.s("終", "quit")),
            ]
        } else if w < 42 {
            vec![
                ("↵", self.apply_label()),
                ("/", self.s("検索", "find")),
                ("?", self.s("詳", "help")),
                ("q", self.s("終了", "quit")),
            ]
        } else {
            vec![
                ("Enter", self.apply_label()),
                ("/", self.s("検索", "search")),
                ("?", self.s("使い方", "help")),
                ("q", self.s("終了", "quit")),
            ]
        };
        f.render_widget(Paragraph::new(self.theme.keycap_footer(&pairs, w)), foot_a);
    }

    fn section_rule(&self, title: &str, w: usize) -> Line<'static> {
        let label = format!("── {title} ");
        let fill = w.saturating_sub(label.width());
        Line::from(vec![
            Span::styled("── ", self.theme.border_subtle),
            Span::styled(
                format!("{title} "),
                self.theme.text_muted.add_modifier(Modifier::BOLD),
            ),
            Span::styled("─".repeat(fill), self.theme.border_subtle),
        ])
    }

    /// A section rule with `hint` at its right end, left out where it does not fit.
    fn section_rule_with_hint(&self, title: &str, hint: &str, w: usize) -> Line<'static> {
        let tail = hint.width() + 4;
        if title.width() + 5 + tail > w {
            return self.section_rule(title, w);
        }
        let mut line = self.section_rule(title, w - tail);
        line.push_span(Span::styled(format!(" {hint} "), self.theme.text_muted));
        line.push_span(Span::styled("──", self.theme.border_subtle));
        line
    }

    /// Shown in place of the `r` hint while the lists are being fetched.
    fn refresh_label(&self) -> Option<String> {
        self.models_fetching.then(|| {
            format!(
                "{} {}",
                SPINNER[self.tick % SPINNER.len()],
                self.s("更新中", "refreshing")
            )
        })
    }

    fn render_inline_guide(&self, f: &mut Frame, area: Rect) {
        let w = area.width as usize;
        let row1 = self.s(
            "左で claude/codex/pi/dsh を実行",
            "Run claude/codex/pi/dsh left",
        );
        let row2 = self.s(
            "o 開く  ^B i パネル  ^B m モデル",
            "o console  ^B i panel  ^B m models",
        );
        let row3 = self.s("^B q 完全終了  ^B ? 使い方", "^B q quit  ^B ? guide");
        let lines = vec![
            Line::from(""),
            self.section_rule(self.s("使い方", "GUIDE"), w),
            Line::styled(truncate_width(row1, w), self.theme.text_primary),
            Line::styled(truncate_width(row2, w), self.theme.text_muted),
            Line::styled(truncate_width(row3, w), self.theme.text_muted),
        ];
        f.render_widget(Paragraph::new(lines), area);
    }

    fn render_framed_chrome(
        &self,
        f: &mut Frame,
        area: Rect,
        title: Line<'static>,
        footer: &[(&str, &str)],
    ) -> Rect {
        let w = area.width as usize;
        let notice = self.notice.as_ref();
        let notice_rows = notice.map_or(Vec::new(), |(txt, _)| wrap_notice(txt, w));
        let [head_a, sep1_a, body_a, notice_a, sep2_a, foot_a] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(notice_rows.len() as u16),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        f.render_widget(Paragraph::new(title), head_a);
        let rule = Line::styled("─".repeat(w), self.theme.border_subtle);
        f.render_widget(Paragraph::new(rule.clone()), sep1_a);
        if let Some((_, is_err)) = notice {
            let st = if *is_err {
                self.theme.status_warn
            } else {
                self.theme.status_ok
            };
            f.render_widget(Paragraph::new(notice_rows.join("\n")).style(st), notice_a);
        }
        f.render_widget(Paragraph::new(rule), sep2_a);
        f.render_widget(Paragraph::new(self.theme.keycap_footer(footer, w)), foot_a);
        body_a
    }

    fn title_with_hint(&self, title: &str, hint: &str, w: usize) -> Line<'static> {
        Line::from(vec![
            Span::styled(
                title.to_string(),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(w.saturating_sub(title.width() + hint.width()).max(1))),
            Span::styled(hint.to_string(), self.theme.text_muted),
        ])
    }

    fn guide_kv(&self, key: &str, kw: usize, desc: &str) -> Line<'static> {
        Line::from(vec![
            Span::styled(
                pad_col(key, kw),
                self.theme.text_primary.add_modifier(Modifier::BOLD),
            ),
            Span::styled(desc.to_string(), self.theme.text_primary),
        ])
    }

    fn render_scrollable_lines(&mut self, f: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
        let total = lines.len();
        let visible = area.height as usize;
        self.guide_scroll = self.guide_scroll.min(total.saturating_sub(visible) as u16);
        let overflows = total > visible;
        let body_a = if overflows {
            Rect::new(area.x, area.y, area.width.saturating_sub(2), area.height)
        } else {
            area
        };
        f.render_widget(
            Paragraph::new(lines)
                .scroll((self.guide_scroll, 0))
                .wrap(Wrap { trim: false }),
            body_a,
        );
        if overflows {
            let mut sb_state = ScrollbarState::new(total).position(self.guide_scroll as usize);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .track_symbol(None)
                    .thumb_symbol("┃")
                    .thumb_style(self.theme.border_subtle),
                area,
                &mut sb_state,
            );
        }
    }

    /// Shared guide content for both `Ctrl+B ?` popup and inline sidebar `?` view.
    fn render_guide_body(&mut self, f: &mut Frame, area: Rect, narrow: bool, is_popup: bool) {
        /// `(suffix, ja, en)`
        const SHORTCUTS: [(&str, &str, &str); 6] = [
            (
                "m",
                "モデル選択・切替 (稼働中は自動再開)",
                "Select model (auto-resumes CLIs)",
            ),
            (
                "i",
                "右パネル (lolipoper) の表示 / 復元",
                "Show / restore right panel",
            ),
            (
                "l/h",
                "右パネル ⇄ 作業端末の移動",
                "Switch focus: panel <-> shell",
            ),
            (
                "q",
                "完全に終了 (確認つき・サーバー停止)",
                "Quit completely (stops server)",
            ),
            (
                "d",
                "一時離脱 (復帰: lolipoper / 停止: lolipoper stop)",
                "Detach (stop: lolipoper stop)",
            ),
            ("?", "この使い方画面を開く", "Open this guide"),
        ];
        let sec = |ja: &'static str, en: &'static str| {
            Line::styled(self.s(ja, en), self.theme.accent_brand)
        };
        let (indent, prefix, kw) = if narrow {
            ("", "^B ", 8)
        } else {
            ("  ", "  Ctrl+B ", 18)
        };
        let mut lines = Vec::new();
        if !narrow {
            lines.push(Line::from(""));
            lines.push(sec("できること", "What you can do"));
        }
        lines.push(Line::styled(
            format!(
                "{indent}{}",
                self.s(
                    "左の端末で claude / codex / pi / dsh をそのまま実行できます（dsh は dsh web で開きます）。",
                    "Run claude / codex / pi / dsh directly in the left terminal (open dsh with dsh web).",
                )
            ),
            self.theme.text_primary,
        ));
        if !narrow {
            lines.push(Line::styled(
                format!(
                    "{indent}{}",
                    self.s(
                        "選択中のキー・モデルへ自動接続し、~/.claude 等の既存設定は変更しません。",
                        "Auto-routes through your key & model without changing existing configs.",
                    )
                ),
                self.theme.text_muted,
            ));
        }
        lines.push(Line::from(""));
        lines.push(sec(
            if narrow {
                "基本キー (^B の後に押す)"
            } else {
                "よく使うショートカット (Ctrl+B の後に押す)"
            },
            if narrow {
                "Shortcuts (^B then key)"
            } else {
                "Shortcuts (press Ctrl+B, then key)"
            },
        ));
        for (k, ja, en) in SHORTCUTS {
            if narrow && is_popup && k == "?" {
                continue;
            }
            lines.push(self.guide_kv(&format!("{prefix}{k}"), kw, self.s(ja, en)));
        }
        let (o_key, o_desc) = if narrow {
            (
                "o",
                self.s("コンソールをブラウザーで開く", "Open console in browser"),
            )
        } else {
            (
                self.s("  o (サイドバー)", "  o (sidebar)"),
                self.s(
                    "コンソールをブラウザーで開く (この画面からも o で実行可)",
                    "Open console in browser (also works here)",
                ),
            )
        };
        lines.push(self.guide_kv(o_key, kw, o_desc));
        let r_key = if narrow {
            "r"
        } else {
            self.s("  r (サイドバー)", "  r (sidebar)")
        };
        lines.push(self.guide_kv(
            r_key,
            kw,
            self.s(
                "モデル一覧・残高などを最新にする",
                "Refresh models, balance, etc.",
            ),
        ));
        lines.push(Line::from(""));
        lines.push(sec("ペインを閉じたとき", "Closed a pane?"));
        let recovery = if is_popup {
            self.s(
                "右パネル → ^B i (今すぐ i) · 新端末 → ^B c (今すぐ n)",
                "Right panel -> ^B i (or i) · New shell -> ^B c (or n)",
            )
        } else {
            self.s(
                "右パネル → ^B i · 作業端末 → ^B v (分割) / ^B c (タブ)",
                "Right panel -> ^B i · Shell -> ^B v (split) / ^B c (tab)",
            )
        };
        lines.push(Line::styled(
            format!("{indent}{recovery}"),
            self.theme.text_primary,
        ));
        lines.push(Line::styled(
            format!(
                "{indent}{}",
                self.s("herdr 全キー一覧 → ^B H", "All herdr keys -> ^B H")
            ),
            self.theme.text_muted,
        ));
        self.render_scrollable_lines(f, area, lines);
    }

    /// `Ctrl+B ?` guide popup (action hub, no extra outer border inside herdr's popup frame).
    fn render_guide_popup(&mut self, f: &mut Frame, area: Rect) {
        let w = area.width as usize;
        let narrow = area.height < 21 || area.width < 66;
        let pairs: Vec<(&str, &str)> = if w < 52 {
            vec![
                ("i", self.s("欄", "ui")),
                ("n", self.s("新", "sh")),
                ("m", self.s("選", "md")),
                ("o", self.s("開", "go")),
                ("q", self.s("終", "qt")),
                ("Esc", self.s("閉", "x")),
            ]
        } else {
            vec![
                ("i", self.s("パネル", "panel")),
                ("n", self.s("新端末", "shell")),
                ("m", self.s("モデル", "models")),
                ("o", self.s("コンソール", "console")),
                ("q", self.s("終了", "quit")),
                ("Esc", self.s("閉じる", "close")),
            ]
        };
        let title = self.title_with_hint(
            self.s("lolipoper の使い方", "lolipoper Guide"),
            self.s("Esc 閉じる", "Esc close"),
            w,
        );
        let body_a = self.render_framed_chrome(f, area, title, &pairs);
        self.render_guide_body(f, body_a, narrow, true);
    }

    /// Inline guide view inside the right sidebar (`?` key, no double border).
    fn render_sidebar_guide(&mut self, f: &mut Frame, area: Rect) {
        let w = area.width as usize;
        let title =
            self.title_with_hint(self.s("使い方", "Guide"), self.s("Esc 戻る", "Esc back"), w);
        let pairs = [
            ("o", self.s("開く", "web")),
            ("q", self.s("完全終了", "quit")),
            ("Esc", self.s("戻る", "back")),
        ];
        let body_a = self.render_framed_chrome(f, area, title, &pairs);
        self.render_guide_body(f, body_a, true, false);
    }

    fn session_counts_label(&self, sum: &SessionSummary, include_ws: bool) -> String {
        let panes = if self.ja {
            format!("{} ペイン", sum.work_panes)
        } else {
            let pu = if sum.work_panes == 1 { "pane" } else { "panes" };
            format!("{} {pu}", sum.work_panes)
        };
        if !include_ws {
            return panes;
        }
        if self.ja {
            format!("{} ワークスペース · {panes}", sum.workspaces)
        } else {
            let wu = if sum.workspaces == 1 {
                "workspace"
            } else {
                "workspaces"
            };
            format!("{} {wu} · {panes}", sum.workspaces)
        }
    }

    /// Shared quit confirmation body used by both `Ctrl+B q` popup (no extra frame) and sidebar `q` modal.
    fn render_quit_body(&self, f: &mut Frame, area: Rect) {
        let w = area.width as usize;
        let compact = area.height < 13 || area.width < 52;
        let title_txt = if w < 32 {
            self.s("完全に終了しますか？", "Quit completely?")
        } else {
            self.s(
                "lolipoper を完全に終了しますか？",
                "Quit lolipoper completely?",
            )
        };
        let title = Line::styled(
            truncate_width(title_txt, w),
            self.theme.status_error.add_modifier(Modifier::BOLD),
        );
        let pairs: Vec<(&str, &str)> = if w < 34 {
            vec![
                ("y", self.s("終了", "quit")),
                ("Esc", self.s("戻る", "back")),
            ]
        } else {
            vec![
                ("y", self.s("完全に終了", "quit completely")),
                ("Esc", self.s("キャンセル", "cancel")),
            ]
        };
        let body_a = self.render_framed_chrome(f, area, title, &pairs);

        let mut lines: Vec<Line<'static>> = Vec::new();
        if compact {
            lines.push(Line::styled(
                self.s("herdr を完全に停止します。", "Stops herdr and its server."),
                self.theme.text_primary,
            ));
        } else {
            lines.extend([
                Line::from(""),
                Line::styled(
                    self.s(
                        "herdr セッションとバックグラウンドサーバーを停止します。",
                        "Stops the herdr session and background server completely.",
                    ),
                    self.theme.text_primary,
                ),
                Line::styled(
                    self.s(
                        "開いている端末と稼働中の CLI はすべて終了します。",
                        "All open terminals and running CLIs will be terminated.",
                    ),
                    self.theme.text_primary,
                ),
                Line::from(""),
            ]);
        }

        match &self.session_summary {
            None => lines.push(Line::styled(
                format!(
                    "{} {}",
                    SPINNER[self.tick % SPINNER.len()],
                    self.s("セッション状態を確認中…", "Checking session…")
                ),
                self.theme.text_muted,
            )),
            Some(sum) if compact => {
                let any_busy = sum.harnesses.iter().any(|h| h.status.is_busy());
                let base = format!(
                    "{}: {}",
                    self.s("稼働中", "Active"),
                    self.session_counts_label(sum, false)
                );
                let txt = if let Some(first) = sum.harnesses.first() {
                    let more = match (sum.harnesses.len().saturating_sub(1), self.ja) {
                        (0, _) => String::new(),
                        (n, true) => format!(" 他{n}件"),
                        (n, false) => format!(" +{n}"),
                    };
                    format!(
                        "{base} · {} ({}){more}",
                        first.harness.cli_name(),
                        first.status.label(self.ja)
                    )
                } else {
                    base
                };
                lines.push(Line::styled(
                    truncate_width(&txt, w),
                    if any_busy {
                        self.theme.status_warn
                    } else {
                        self.theme.text_muted
                    },
                ));
            }
            Some(sum) if sum.harnesses.is_empty() => {
                lines.push(Line::styled(
                    format!(
                        "{}: {}",
                        self.s("稼働中", "Active"),
                        self.session_counts_label(sum, true)
                    ),
                    self.theme.text_muted,
                ));
            }
            Some(sum) => {
                lines.push(Line::styled(
                    format!(
                        "{} ({})",
                        self.s("稼働中のセッション", "Active session"),
                        self.session_counts_label(sum, true)
                    ),
                    self.theme.text_primary.add_modifier(Modifier::BOLD),
                ));
                for h in sum.harnesses.iter().take(4) {
                    let busy = h.status.is_busy();
                    let st_lbl = h.status.label(self.ja);
                    let tail = if busy {
                        format!(
                            "{st_lbl} {}",
                            self.s("(作業が中断されます)", "(will be interrupted)")
                        )
                    } else {
                        st_lbl.to_string()
                    };
                    let row = format!(
                        "  · {}  {}  {tail}",
                        pad_col(h.harness.cli_name(), 8),
                        truncate_width(&h.location, 16)
                    );
                    lines.push(Line::styled(
                        truncate_width(&row, w),
                        if busy {
                            self.theme.status_warn
                        } else {
                            self.theme.text_muted
                        },
                    ));
                }
                if sum.harnesses.len() > 4 {
                    let rest = sum.harnesses.len() - 4;
                    let more = if self.ja {
                        format!("  他 {rest} 件")
                    } else {
                        format!("  ...and {rest} more")
                    };
                    lines.push(Line::styled(more, self.theme.text_muted));
                }
            }
        }

        if !compact || body_a.height >= 4 {
            lines.push(Line::from(""));
        }
        let detach_hint = if compact {
            self.s("一時離脱: Esc → ^B d", "Detach: Esc -> ^B d")
        } else {
            self.s(
                "一時離脱 (裏で残す): Esc で閉じて Ctrl+B d",
                "To detach and keep running: press Esc, then Ctrl+B d",
            )
        };
        lines.push(Line::styled(detach_hint, self.theme.text_muted));

        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_a);
    }

    /// The last action's result or the fetch error, then the missing-model warning, which
    /// stays until another model is picked.
    fn current_notices(&self) -> Vec<(String, Style)> {
        let mut out = Vec::new();
        if self.refused && self.selected_row().is_some_and(|r| self.is_denied(&r)) {
            out.push((self.allow_hint().into(), self.theme.status_warn));
        } else if let Some((txt, is_err)) = &self.notice {
            out.push((
                txt.clone(),
                if *is_err {
                    self.theme.status_error
                } else {
                    self.theme.status_ok
                },
            ));
        } else if let Some(err) = &self.models_error {
            out.push(if err.is_auth() {
                (
                    self.s(
                        "✗ キー無効のためモデル取得不可",
                        "✗ Invalid key: models unavailable",
                    )
                    .into(),
                    self.theme.status_error,
                )
            } else {
                let why = match err {
                    GatewayError::Network(true) => self.s("タイムアウト", "timeout").into(),
                    GatewayError::Network(false) => self.s("接続不可", "offline").into(),
                    GatewayError::Http(0) => self.s("応答が不正", "bad response").into(),
                    GatewayError::Http(c) => format!("HTTP {c}"),
                    _ => err.short_label(self.ja),
                };
                let then = if self.catalog.is_empty() {
                    self.s("r で再試行", "r to retry")
                } else {
                    self.s(
                        "前の一覧を表示中 · r 再試行",
                        "Showing the last list · r retry",
                    )
                };
                (
                    format!("✗ {} · {why}\n{then}", self.s("更新失敗", "Refresh failed")),
                    self.theme.status_warn,
                )
            });
        }
        if self.active_missing() {
            out.push((
                self.s(
                    "⚠ 使用中のモデルが一覧にありません\n↵ で別のモデルを選んでください",
                    "⚠ Active model is no longer listed\nPick another model with ↵",
                )
                .into(),
                self.theme.status_warn,
            ));
        }
        out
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
    ModelsResult(Fetch, std::result::Result<gateway::ModelList, GatewayError>),
    /// The provider catalog, fetched after each model list that arrived (`None`: not
    /// available).
    ProvidersResult(Fetch, Option<gateway::Providers>),
    /// Which of those providers the key may not use: the last message of every fetch, empty
    /// when it failed. After a 429 anywhere in it, also the seconds to wait.
    AccessResult(Access, Option<u64>),
    HarnessesDetected {
        model: String,
        harnesses: Vec<RunningHarness>,
    },
    RestartUpdate {
        idx: usize,
        state: RestartItemState,
    },
    RestartAllDone,
    SessionSummary(SessionSummary),
}

fn spawn_session_summary(dir: PathBuf, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        let _ = tx.send(PanelMsg::SessionSummary(launch::session_summary(&dir)));
    });
}

fn spawn_fetch_key(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    std::thread::spawn(move || {
        let res = store::get_secret_gateway(&dir, &key_id)
            .and_then(|s| gateway::key_info(&gateway::base_url(), &s));
        let _ = tx.send(PanelMsg::KeyResult(key_id, res));
    });
}

fn spawn_fetch_models(dir: PathBuf, key_id: String, tx: mpsc::Sender<PanelMsg>) {
    let fetch = Fetch::begin(&key_id);
    std::thread::spawn(move || {
        let base = gateway::base_url();
        let res = store::get_secret_gateway(&dir, &key_id)
            .and_then(|s| gateway::models(&base, &s).map(|list| (s, list)));
        let (key, ids) = match res {
            Ok((key, list)) => {
                let ids = list.ids.clone();
                // The list goes out first, so a slow catalog never holds it back.
                let _ = tx.send(PanelMsg::ModelsResult(fetch.clone(), Ok(list)));
                (key, ids)
            }
            Err(e) => {
                let wait = e.rate_wait();
                let _ = tx.send(PanelMsg::ModelsResult(fetch.clone(), Err(e)));
                let unknown = Access::new(fetch, Default::default());
                let _ = tx.send(PanelMsg::AccessResult(unknown, wait));
                return;
            }
        };
        let providers = gateway::providers(&base);
        let shown = providers.as_ref().ok().cloned();
        let _ = tx.send(PanelMsg::ProvidersResult(fetch.clone(), shown));
        let (denied, wait) = match providers {
            Ok(catalog) => gateway::denied_providers(&base, &key, &ids, &catalog),
            Err(e) => (Default::default(), e.rate_wait()),
        };
        let _ = tx.send(PanelMsg::AccessResult(Access::new(fetch, denied), wait));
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

fn spawn_mgmt_refresh(dir: &Path, manual: bool) -> Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("--dir").arg(dir).arg("mgmt-refresh");
    if manual {
        command.arg("--manual");
    }
    Ok(command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?)
}

pub fn run(dir: &Path, mode_str: &str, _popup: bool) -> Result<()> {
    let mode = match mode_str {
        "sidebar" | "status" | "combined" => PanelMode::Sidebar,
        "models" => PanelMode::ModelsPopup,
        "guide" => PanelMode::GuidePopup,
        "quit" => PanelMode::QuitPopup,
        _ => return Err(format!("unknown panel mode: {mode_str}").into()),
    };
    let theme = Theme::detect(Some(dir));
    let state = State::load(dir)?;
    let models_active = store::load_models(dir);
    let cached_status = store::load_status_cache(dir);
    let cached_models = launch::saved_list(dir, state.last.as_deref().unwrap_or_default());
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
    app.mgmt_cache = store::load_mgmt_cache(dir);
    app.providers = store::load_providers_cache(dir);
    app.access = Access::load(dir, &app.key_id);
    app.select_active();

    let state_path = dir.join("state.json");
    let models_path = dir.join("models-state.json");
    let mgmt_cache_path = dir.join("mgmt-cache.json");
    let list_path = dir.join(launch::LIST_FILE);
    let providers_path = dir.join("providers-cache.json");
    let access_path = dir.join(launch::ACCESS_FILE);
    let mut last_state_mtime: Option<SystemTime> = store::file_mtime(&state_path);
    let mut last_models_mtime: Option<SystemTime> = store::file_mtime(&models_path);
    let mut last_mgmt_mtime: Option<SystemTime> = store::file_mtime(&mgmt_cache_path);
    let mut last_list_mtime: Option<SystemTime> = store::file_mtime(&list_path);
    let mut last_providers_mtime: Option<SystemTime> = store::file_mtime(&providers_path);
    let mut last_access_mtime: Option<SystemTime> = store::file_mtime(&access_path);

    let (tx, rx) = mpsc::channel::<PanelMsg>();
    let mut sched = PollSchedule::new(
        Instant::now(),
        has_cached_models,
        !app.providers.is_empty() && app.access.is_fresh(),
    );
    // Fetched lists whose turn to be saved has not come: another process is saving.
    let mut waiting: Vec<PanelMsg> = Vec::new();
    if fresh_status {
        sched.next_key_at = Instant::now() + jittered(60, store::now_unix());
    }
    if mode == PanelMode::QuitPopup {
        spawn_session_summary(dir.to_path_buf(), tx.clone());
    }

    ratatui::run(|term| -> Result<()> {
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut last_mtime_check = Instant::now();
        let mut next_mgmt_at = last_mtime_check + jittered(mgmt::REFRESH_SECS, store::now_unix());
        let mut mgmt_refresh: Option<Child> = None;

        loop {
            let now = Instant::now();
            let wants_key = app.mode == PanelMode::Sidebar;
            let wants_models = matches!(app.mode, PanelMode::Sidebar | PanelMode::ModelsPopup);
            let is_popup = app.mode != PanelMode::Sidebar;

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
                    if let Ok(st) = State::load(dir) {
                        if let Some(new_id) = st.last.as_deref() {
                            app.active_saved_key = st.keys.iter().find(|k| k.id == new_id).cloned();
                            if new_id != app.key_id {
                                app.key_id = new_id.to_string();
                                app.key_label = st.key_label(new_id).unwrap_or(new_id).to_string();
                                app.key_error = None;
                                sched.auth_stopped = false;
                                sched.key_failures = 0;
                                sched.next_key_at = now;
                                sched.next_models_at = now;
                                sched.limited_until = None;
                                // The list of the key before is not this key's.
                                app.set_catalog(launch::saved_list(dir, new_id));
                                app.access = Access::load(dir, new_id);
                            }
                        }
                        app.mgmt = st.mgmt;
                        dirty = true;
                    }
                }
                let mm = store::file_mtime(&models_path);
                if mm != last_models_mtime {
                    last_models_mtime = mm;
                    app.models_active = store::load_models(dir);
                    dirty = true;
                }
                let mgm = store::file_mtime(&mgmt_cache_path);
                if mgm != last_mgmt_mtime {
                    last_mgmt_mtime = mgm;
                    app.mgmt_cache = store::load_mgmt_cache(dir);
                    dirty = true;
                }
                // Another panel, the popup or the launcher fetched newer lists.
                let lm = store::file_mtime(&list_path);
                if lm != last_list_mtime {
                    last_list_mtime = lm;
                    let ids = launch::saved_list(dir, &app.key_id);
                    if !ids.is_empty() {
                        app.on_models(Ok(ids));
                        dirty = true;
                    }
                }
                let pm = store::file_mtime(&providers_path);
                if pm != last_providers_mtime {
                    last_providers_mtime = pm;
                    app.set_providers(store::load_providers_cache(dir));
                    dirty = true;
                }
                let am = store::file_mtime(&access_path);
                if am != last_access_mtime {
                    last_access_mtime = am;
                    app.access = Access::load(dir, &app.key_id);
                    dirty = true;
                }
            }

            if let Some(child) = &mut mgmt_refresh
                && !matches!(child.try_wait(), Ok(None))
            {
                mgmt_refresh = None;
            }
            if wants_key && app.mgmt.is_some() && mgmt_refresh.is_none() && now >= next_mgmt_at {
                next_mgmt_at = now + jittered(mgmt::REFRESH_SECS, store::now_unix());
                if app
                    .valid_mgmt_cache()
                    .is_none_or(|cache| cache.can_auto_refresh(store::now_unix()))
                {
                    mgmt_refresh = spawn_mgmt_refresh(dir, false).ok();
                }
            }

            let key_due =
                wants_key && !app.key_fetching && !sched.auth_stopped && now >= sched.next_key_at;
            let models_due = wants_models
                && !app.models_fetching
                && !sched.auth_stopped
                && now >= sched.next_models_at;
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

            if let Some(pick) = app.pending_pick.take() {
                dirty = true;
                match ModelsLock::try_get(dir).map(|lock| pick.apply(&lock?, dir)) {
                    None => {
                        app.notice = Some((
                            app.s(
                                "別の画面が保存中 · 終わりしだい切り替えます\nEsc で取り消し",
                                "Another panel is saving · switching next\nEsc to cancel",
                            )
                            .into(),
                            true,
                        ));
                        app.pending_pick = Some(pick);
                    }
                    Some(Ok(false)) => {
                        app.models_active = store::load_models(dir);
                        app.access = Access::load(dir, &app.key_id);
                        let text = if pick.is_denied(&app.access) {
                            app.allow_hint()
                        } else {
                            app.s(
                                "モデルかキーが先に変わりました\n切り替えていません",
                                "Model or key changed elsewhere\nNot switched",
                            )
                        };
                        app.notice = Some((text.into(), true));
                    }
                    Some(Ok(true)) => {
                        let id = pick.models.active.clone().unwrap_or_default();
                        app.models_active = pick.models;
                        app.notice = None;
                        if app.restarting {
                            app.notice = Some((app.applied_toast(&id), false));
                        } else {
                            spawn_detect_harnesses(dir.to_path_buf(), id, tx.clone());
                        }
                    }
                    Some(Err(e)) => app.notice = Some((format!("✗ {e}"), true)),
                }
            }

            for msg in std::mem::take(&mut waiting)
                .into_iter()
                .chain(rx.try_iter())
            {
                // Lists are saved in the order they came, and never waited for here.
                let needs_lock = matches!(
                    msg,
                    PanelMsg::ModelsResult(_, Ok(_))
                        | PanelMsg::ProvidersResult(..)
                        | PanelMsg::AccessResult(..)
                );
                let lock = if needs_lock {
                    match waiting
                        .is_empty()
                        .then(|| ModelsLock::try_get(dir))
                        .flatten()
                    {
                        Some(lock) => Some(lock),
                        None => {
                            waiting.push(msg);
                            continue;
                        }
                    }
                } else {
                    None
                };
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
                    PanelMsg::ProvidersResult(fetch, providers) => {
                        let Some(lock) = lock else { continue };
                        let saved = lock.and_then(|l| {
                            launch::save_providers(&l, dir, &fetch, providers.as_ref())
                        });
                        app.on_providers_saved(dir, providers, saved);
                    }
                    PanelMsg::AccessResult(access, wait) => {
                        let Some(lock) = lock else { continue };
                        let saved = lock.and_then(|l| launch::save_access(&l, dir, &access));
                        // Another key has its own limit.
                        if let Some(secs) = wait
                            && !matches!(saved, Ok(Saved::OtherKey))
                        {
                            sched.on_lists_limited(Instant::now(), secs);
                        }
                        app.on_access_saved(dir, access, saved);
                    }
                    PanelMsg::ModelsResult(fetch, Err(e)) => {
                        if fetch.key_id != app.key_id {
                            // The key changed meanwhile: `next_models_at` is already due.
                            continue;
                        }
                        sched.auth_stopped |= e.is_auth();
                        sched.on_models_done(Instant::now(), false, seed);
                        app.on_models(Err(e));
                    }
                    PanelMsg::ModelsResult(fetch, Ok(list)) => {
                        let Some(lock) = lock else { continue };
                        let saved =
                            lock.and_then(|l| launch::save_model_list(&l, dir, &fetch, &list));
                        // After a key switch the new key's fetch is due: do not put it off.
                        if !matches!(saved, Ok(Saved::OtherKey)) {
                            sched.on_models_done(Instant::now(), saved.is_ok(), seed);
                        }
                        app.on_list_saved(dir, list.ids, saved);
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
                    PanelMsg::SessionSummary(summary) => {
                        app.session_summary = Some(summary);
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
                // `q` in the popup: say so instead of losing the pick with the window.
                PanelAction::Close if app.cancel_pick() => {}
                PanelAction::Close => return Ok(()),
                PanelAction::Refresh => {
                    let now = Instant::now();
                    if let Some(secs) = sched.limited_secs(now) {
                        let text = if ja {
                            format!("レート制限中 · あと {secs} 秒")
                        } else {
                            format!("Rate limited · {secs}s left")
                        };
                        app.notice = Some((text, true));
                    } else if sched.can_manual_refresh(now) {
                        sched.last_manual_refresh = Some(now);
                        sched.auth_stopped = false;
                        app.begin_refresh();
                        if wants_key && app.mgmt.is_some() && mgmt_refresh.is_none() {
                            next_mgmt_at = now + jittered(mgmt::REFRESH_SECS, store::now_unix());
                            mgmt_refresh = spawn_mgmt_refresh(dir, true).ok();
                        }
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
                PanelAction::SelectModel(id, provider) => {
                    let next = Models {
                        active: Some(id),
                        provider,
                        fetched: true,
                    };
                    // Saved at the top of the loop, before the next key is read.
                    app.pending_pick = Some(Pick::new(dir, &app.key_id, next));
                }
                PanelAction::StartRestart(targets) => {
                    spawn_restart_harnesses(dir.to_path_buf(), targets, tx.clone());
                }
                PanelAction::OpenQuit => {
                    spawn_session_summary(dir.to_path_buf(), tx.clone());
                }
                PanelAction::ConfirmQuit => {
                    let _ = launch::stop_session(dir);
                    return Ok(());
                }
                PanelAction::TogglePanelAndClose => {
                    let _ = launch::toggle_panel(dir);
                    return Ok(());
                }
                PanelAction::RestoreShellAndClose => {
                    launch::restore_shell_pane(dir);
                    return Ok(());
                }
                PanelAction::OpenConsole => {
                    let notice = browser::open_console_toast(
                        app.mgmt.as_ref().map(|m| m.account_id.as_str()),
                        false,
                        ja,
                    );
                    if !notice.1 && app.mode == PanelMode::GuidePopup {
                        return Ok(());
                    }
                    app.notice = Some(notice);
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
    fn poll_schedule_fetches_models_now_unless_both_caches_exist() {
        let now = Instant::now();
        assert_eq!(
            PollSchedule::new(now, true, true).next_models_at,
            now + Duration::from_secs(600)
        );
        assert_eq!(PollSchedule::new(now, true, false).next_models_at, now);
        assert_eq!(PollSchedule::new(now, false, true).next_models_at, now);
    }

    #[test]
    fn poll_schedule_stops_on_auth_and_backs_off() {
        let now = Instant::now();
        let mut s = PollSchedule::new(now, true, true);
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

        // A 429 on the lists: neither the poll nor `r` before the wait is over.
        s.next_models_at = now;
        s.on_lists_limited(now, 60);
        assert_eq!(s.next_models_at, now + Duration::from_secs(60));
        assert_eq!(s.limited_secs(now + Duration::from_secs(1)), Some(59));
        assert_eq!(s.limited_secs(now + Duration::from_secs(60)), None);
    }

    #[test]
    fn unified_sidebar_stable_order_toast_and_narrow_footers() {
        let st = State {
            keys: vec![store::SavedKey {
                id: "k1".into(),
                label: "dev-project-key".into(),
                remote_key_id: None,
                project_id: None,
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
                provider: None,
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
            PanelAction::SelectModel("claude-opus-5-5".into(), None)
        );
        app.models_active.active = Some("claude-opus-5-5".into());
        assert_eq!(
            app.selected_row().as_ref().map(ModelRow::model),
            Some("claude-opus-5-5")
        );
    }

    #[test]
    fn providers_show_as_labels_and_child_rows_and_vanish_without_a_catalog() {
        let catalog: Vec<String> = [
            "claude-opus-5-5",
            "deepseek/deepseek-v4-1-flash-1214",
            "x/unknown",
        ]
        .map(String::from)
        .to_vec();
        let mut app = PanelApp::new(
            true,
            Theme::light(),
            PanelMode::ModelsPopup,
            &State::default(),
            Models {
                active: Some("claude-opus-5-5".into()),
                provider: None,
                fetched: true,
            },
            None,
            catalog,
        );
        // No catalog: the list, footer and header are what they were before providers.
        assert_eq!(app.rows().len(), 3);
        let plain = render_panel(&mut app, 60, 22);
        assert!(
            !plain.contains("vertex") && !plain.contains("経由") && !plain.contains("·"),
            "{plain}"
        );

        app.providers = [
            ("anthropic/claude-opus-5-5", vec!["vertex"]),
            (
                "deepseek/deepseek-v4-1-flash-1214",
                vec!["alibaba", "tencent"],
            ),
        ]
        .into_iter()
        .map(|(m, p)| (m.to_string(), p.into_iter().map(String::from).collect()))
        .collect();
        let ds = "deepseek/deepseek-v4-1-flash-1214";
        let child = |p: &str, last| ModelRow::Provider {
            model: ds.into(),
            provider: p.into(),
            last,
        };
        assert_eq!(
            app.rows(),
            vec![
                ModelRow::Model("claude-opus-5-5".into()),
                ModelRow::Model(ds.into()),
                child("alibaba", false),
                child("tencent", true),
                ModelRow::Model("x/unknown".into()),
            ],
            "one provider: no child rows"
        );
        let out = render_panel(&mut app, 60, 22);
        assert!(out.contains("現在: claude-opus-5-5 · vertex"), "{out}");
        assert!(
            out.contains("├ alibaba") && out.contains("└ tencent"),
            "{out}"
        );
        assert!(out.contains("自動"), "{out}");
        assert!(out.contains("Enter  適用"), "{out}");

        // Enter on the model row: auto. Enter on a provider row: pinned.
        app.list.select(Some(1));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            PanelAction::SelectModel(ds.into(), None)
        );
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert!(render_panel(&mut app, 60, 22).contains("Enter  固定"));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            PanelAction::SelectModel(ds.into(), Some("tencent".into()))
        );

        // Pinned: ● moves to the provider row; GATEWAY says so.
        app.models_active = Models {
            active: Some(ds.into()),
            provider: Some("tencent".into()),
            fetched: true,
        };
        let active: Vec<_> = app
            .rows()
            .into_iter()
            .filter(|r| app.is_row_active(r))
            .collect();
        assert_eq!(active, vec![child("tencent", true)]);
        assert_eq!(app.via().unwrap().0, "tencent 固定");
        app.mode = PanelMode::Sidebar;
        let side = render_panel(&mut app, 34, 34);
        assert!(side.contains("経由      tencent 固定"), "{side}");
        assert!(side.contains("▎ ● └ tencent"), "{side}");

        // A catalog refresh that adds or drops child rows keeps the cursor on its model.
        app.list.select(Some(4));
        let mut more = app.providers.clone();
        more.insert(
            "anthropic/claude-opus-5-5".into(),
            vec!["vertex".into(), "bedrock".into()],
        );
        app.set_providers(more);
        assert_eq!(
            app.selected_row(),
            Some(ModelRow::Model("x/unknown".into()))
        );
        app.list.select(Some(5));
        let mut fewer = app.providers.clone();
        fewer.insert(ds.into(), vec!["alibaba".into()]);
        app.set_providers(fewer);
        assert_eq!(app.selected_row(), Some(ModelRow::Model(ds.into())));
        app.providers
            .insert(ds.into(), vec!["alibaba".into(), "tencent".into()]);
        app.providers.remove("anthropic/claude-opus-5-5");
        app.providers
            .insert("anthropic/claude-opus-5-5".into(), vec!["vertex".into()]);

        // Search matches provider names too.
        app.search = "tencent".into();
        assert_eq!(app.filtered_models(), vec![ds]);
        app.search.clear();
    }

    #[test]
    fn refreshes_keep_the_cursor_and_a_failed_catalog_hides_choices_but_keeps_the_pin() {
        let ds = "deepseek/deepseek-v4-1-flash-1214";
        let cat = |ms: &[(&str, &[&str])]| -> gateway::Providers {
            ms.iter()
                .map(|(m, ps)| (m.to_string(), ps.iter().map(|p| p.to_string()).collect()))
                .collect()
        };
        let mut app = PanelApp::new(
            true,
            Theme::light(),
            PanelMode::ModelsPopup,
            &State::default(),
            Models {
                active: Some(ds.into()),
                provider: Some("tencent".into()),
                fetched: true,
            },
            None,
            vec!["x/a".into(), "x/b".into(), ds.into()],
        );
        // As at startup: the cached catalog arrives after the panel is built.
        app.providers = cat(&[(ds, &["alibaba", "tencent"])]);
        app.select_active();
        assert_eq!(app.cursor_key(), Some((ds.into(), Some("tencent".into()))));

        // A model list that gains a row above the cursor keeps it on the same model.
        app.list.select(Some(1));
        app.set_catalog(vec!["x/a".into(), "x/new".into(), "x/b".into(), ds.into()]);
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            PanelAction::SelectModel("x/b".into(), None)
        );

        // A provider that moves from last to the middle keeps the cursor on its row.
        app.select_active();
        app.set_providers(cat(&[(ds, &["alibaba", "tencent", "vertex"])]));
        assert_eq!(app.cursor_key(), Some((ds.into(), Some("tencent".into()))));

        // The catalog fetch fails: no provider choices, but the pin still shows and stays.
        app.set_providers(Default::default());
        assert_eq!(app.rows().len(), 4, "no child rows");
        assert_eq!(app.cursor_key(), Some((ds.into(), None)));
        assert!(app.is_row_active(&ModelRow::Model(ds.into())));
        assert_eq!(app.via().unwrap().0, "tencent 固定");
        let out = render_panel(&mut app, 60, 22);
        assert!(!out.contains("├") && !out.contains("自動"), "{out}");
        assert!(out.contains("tencent 固定"), "{out}");
    }

    #[test]
    fn a_denied_provider_is_named_marked_not_counted_and_cannot_be_picked() {
        let ds = "deepseek/flash";
        let names = ["alibaba", "deepinfra", "particle"].map(String::from);
        for (theme, mode) in [
            (Theme::light(), PanelMode::Sidebar),
            (Theme::ansi(), PanelMode::ModelsPopup),
            (Theme::no_color(), PanelMode::Sidebar),
        ] {
            let mut app = refresh_app(mode, ds, &[ds, "x/b"]);
            app.theme = theme;
            app.providers = [(ds.to_string(), names.to_vec())].into();
            app.select_active();

            // Not checked (yet): as before, and every provider can be picked.
            let out = render_panel(&mut app, 60, 40);
            assert!(out.contains("自動 (3社)") && !out.contains("不可"), "{out}");
            app.list.select(Some(2));
            let pin = PanelAction::SelectModel(ds.into(), Some("deepinfra".into()));
            assert_eq!(app.on_key(key(KeyCode::Enter)), pin);

            // The marks arrive: the cursor stays, and only the usable provider counts.
            app.access = Access::new(
                Fetch::begin("k1"),
                [(ds.to_string(), names[1..].to_vec())].into(),
            );
            assert_eq!(app.list.selected(), Some(2));
            let line = |out: &str, name: &str| {
                let l = out.lines().find(|l| l.contains(name));
                l.unwrap_or_else(|| panic!("{name}\n{out}")).to_string()
            };
            let out = render_panel(&mut app, 60, 40);
            assert!(out.contains("自動 (1社)"), "{out}");
            assert!(!line(&out, "├ alibaba").contains("不可"), "{out}");
            assert!(line(&out, "├ deepinfra").contains("利用不可"), "{out}");
            assert!(line(&out, "└ particle").contains("利用不可"), "{out}");
            assert!(out.contains("Enter  不可"), "{out}");

            // Enter: nothing is picked; a line says why, until the next key.
            assert_eq!(app.on_key(key(KeyCode::Enter)), PanelAction::None);
            let out = render_panel(&mut app, 60, 40);
            assert!(out.contains("コンソールで許可"), "{out}");
            app.on_key(key(KeyCode::Up));
            let out = render_panel(&mut app, 60, 40);
            assert!(!out.contains("コンソールで許可"), "{out}");
            assert!(out.contains("Enter  固定"), "{out}");

            // Every width: the row is marked, and the hint takes one line.
            app.list.select(Some(2));
            app.on_key(key(KeyCode::Enter));
            for ja in [true, false] {
                app.ja = ja;
                let (mark, hint) = if ja {
                    ("不可", "コンソールで許可")
                } else {
                    ("n/a", "in console")
                };
                for w in 20..60 {
                    let out = render_panel(&mut app, w, 40);
                    let row = line(&out, "├ deep");
                    assert!(
                        row.contains(mark) || row.contains("unavailable"),
                        "{w}\n{out}"
                    );
                    assert!(out.contains(hint), "{w}\n{out}");
                    assert_eq!(wrap_notice(app.allow_hint(), w as usize - 4).len(), 1);
                }
            }
        }
    }

    #[test]
    fn a_pin_the_key_may_not_use_goes_back_to_auto_and_says_so() {
        let dir = store::tests::tmpdir("panel-access");
        let mut app = refresh_app(PanelMode::Sidebar, "x/a", &["x/a"]);
        app.models_active.provider = Some("p2".into());
        let saved = Models {
            provider: None,
            ..app.models_active.clone()
        };
        store::save_models(&dir, &saved).unwrap();
        let access = Access::new(
            Fetch::begin("k1"),
            [("x/a".to_string(), vec!["p2".to_string()])].into(),
        );
        app.on_access_saved(&dir, access.clone(), Ok(Saved::OtherKey));
        assert_eq!(app.access, Access::default());
        app.on_access_saved(&dir, access, Ok(Saved::Yes(Some("p2".into()))));
        let out = render_panel(&mut app, 38, 40);
        assert!(out.contains("経由 p2 は利用不可になりました"), "{out}");
        assert!(out.contains("自動に戻しました"), "{out}");
        assert!(out.contains("自動 (1社)"), "{out}");

        // A fetch is running until its access checks end, whatever failed before; `r` pressed
        // meanwhile is answered then.
        app.models_fetching = true;
        app.on_models(Err(GatewayError::Http(500)));
        assert!(app.models_fetching);
        app.on_models(list(&["x/a"]));
        let same = app.providers.clone();
        app.on_providers_saved(&dir, Some(same), Ok(Saved::Yes(None)));
        assert!(app.models_fetching);
        app.begin_refresh();
        let unknown = Access::new(Fetch::begin("k1"), Default::default());
        app.on_access_saved(&dir, unknown, Ok(Saved::Yes(None)));
        assert!(!app.models_fetching);
        let out = render_panel(&mut app, 38, 40);
        assert!(
            out.contains("✓ 更新済") && out.contains("自動 (2社)"),
            "{out}"
        );
        assert!(!out.contains("不可"), "the old mark is gone: {out}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A panel on `ids` with `active` in use, and the providers `x/a` runs on.
    fn refresh_app(mode: PanelMode, active: &str, ids: &[&str]) -> PanelApp {
        let mut app = PanelApp::new(
            true,
            Theme::light(),
            mode,
            &State::default(),
            Models {
                active: Some(active.into()),
                provider: None,
                fetched: true,
            },
            None,
            ids.iter().map(|s| s.to_string()).collect(),
        );
        app.providers = [("x/a".to_string(), vec!["p1".to_string(), "p2".to_string()])].into();
        app
    }

    fn list(ids: &[&str]) -> std::result::Result<Vec<String>, GatewayError> {
        Ok(ids.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn refresh_reports_added_and_removed_models_only_when_asked() {
        for mode in [PanelMode::Sidebar, PanelMode::ModelsPopup] {
            let mut app = refresh_app(mode, "x/a", &["x/a", "x/b"]);
            let same = app.providers.clone();
            assert!(
                mode == PanelMode::ModelsPopup || render_panel(&mut app, 38, 40).contains("r 更新")
            );

            // The panel's own poll: the list changes, nothing is said.
            app.on_models(list(&["x/a", "x/b", "x/c"]));
            app.set_providers(same.clone());
            app.report_refresh(true);
            assert_eq!(app.notice, None);

            // `r`: busy until the catalog has answered too, then the result.
            assert_eq!(app.on_key(key(KeyCode::Char('r'))), PanelAction::Refresh);
            app.begin_refresh();
            app.models_fetching = true;
            assert!(app.is_animating());
            assert!(render_panel(&mut app, 38, 40).contains("更新中"));
            app.on_models(list(&["x/a", "x/d", "x/e"]));
            assert!(app.models_fetching && app.notice.is_none());
            app.models_fetching = false;
            app.set_providers(same.clone());
            app.report_refresh(true);
            let out = render_panel(&mut app, 38, 40);
            assert!(out.contains("✓ 更新済 · モデル +2 −2"), "{out}");
            assert!(out.contains("claude・codex は ↵ で選び再起動"), "{out}");

            // Only fewer: no advice on picking new ones. Nothing changed: says so.
            app.begin_refresh();
            app.on_models(list(&["x/a"]));
            app.report_refresh(true);
            assert_eq!(app.notice.as_ref().unwrap().0, "✓ 更新済 · モデル +0 −2");
            app.begin_refresh();
            app.on_models(list(&["x/a"]));
            app.report_refresh(true);
            assert_eq!(app.notice.as_ref().unwrap().0, "✓ 更新済 · 増減なし");

            // The models stay, one of them runs elsewhere.
            app.begin_refresh();
            app.on_models(list(&["x/a"]));
            app.set_providers([("x/a".to_string(), vec!["p3".to_string()])].into());
            app.report_refresh(true);
            assert!(
                app.notice
                    .as_ref()
                    .unwrap()
                    .0
                    .contains("経由 (プロバイダー) に変更あり")
            );

            // The list arrived but the catalog did not.
            app.begin_refresh();
            app.on_models(list(&["x/a"]));
            app.set_providers(Default::default());
            app.report_refresh(false);
            let out = render_panel(&mut app, 38, 40);
            assert!(out.contains("✗ 経由は取得できません · r 再試行"), "{out}");
        }
    }

    #[test]
    fn failed_refresh_keeps_the_list_and_says_why() {
        for (err, why) in [
            (GatewayError::Http(500), "HTTP 500"),
            (GatewayError::Http(0), "応答が不正"),
            (GatewayError::Network(true), "タイムアウト"),
        ] {
            let mut app = refresh_app(PanelMode::Sidebar, "x/a", &["x/a", "x/b"]);
            app.begin_refresh();
            app.models_fetching = true;
            app.on_models(Err(err));
            assert_eq!(app.rows().len(), 4, "models and provider rows stay");
            let out = render_panel(&mut app, 38, 40);
            assert!(out.contains(&format!("✗ 更新失敗 · {why}")), "{out}");
            assert!(out.contains("前の一覧を表示中 · r 再試行"), "{out}");

            // The next good list clears it.
            app.on_models(list(&["x/a", "x/b"]));
            assert!(!render_panel(&mut app, 38, 40).contains("更新失敗"));
        }
    }

    #[test]
    fn a_pick_waiting_to_be_saved_can_be_cancelled_and_keeps_the_panel_awake() {
        for mode in [PanelMode::Sidebar, PanelMode::ModelsPopup] {
            let mut app = refresh_app(mode, "x/a", &["x/a", "x/b"]);
            app.pending_pick = Some(Pick::default());
            assert!(app.is_animating());
            assert_eq!(app.on_key(key(KeyCode::Down)), PanelAction::None);
            assert_eq!(app.list.selected(), Some(1));
            assert_eq!(app.on_key(key(KeyCode::Esc)), PanelAction::None);
            assert!(app.pending_pick.is_none() && !app.is_animating());
            assert_eq!(app.notice.unwrap().0, "切り替えを取り消しました");
        }
    }

    #[test]
    fn what_became_of_a_save_is_what_the_panel_shows() {
        let dir = store::tests::tmpdir("panel-saved");
        let ids = |v: &[&str]| list(v).unwrap();
        let cat = |p: &str| -> gateway::Providers { [("x/a".into(), vec![p.into()])].into() };
        let mut app = refresh_app(PanelMode::Sidebar, "x/a", &["x/a"]);
        let shown = app.providers.clone();

        // The list could not be saved: an error, no "refreshed", the screen stays. So too when
        // the catalog could not be.
        for in_catalog in [false, true] {
            app.begin_refresh();
            if in_catalog {
                app.on_providers_saved(&dir, Some(cat("p9")), Err("disk full".into()));
            } else {
                app.on_list_saved(&dir, ids(&["x/a", "x/b"]), Err("disk full".into()));
                app.on_providers_saved(&dir, Some(cat("p9")), Ok(Saved::OtherKey));
            }
            assert_eq!(app.notice, Some(("✗ disk full".into(), true)));
            assert_eq!((&app.catalog, &app.providers), (&ids(&["x/a"]), &shown));
        }

        // A newer list was saved by another panel: that one is shown and reported. Its catalog
        // is not there yet at first, and may never be, so only the list counts as refreshed.
        let newer = ids(&["x/a", "x/new", "x/new2"]);
        store::save_providers_cache(&dir, &cat("p2")).unwrap();
        for (file, head) in [
            (launch::LIST_FILE, "一覧だけ更新済 · モデル +2 −0"),
            ("providers-cache.json", "✓ 更新済 · モデル +2 −0"),
        ] {
            std::thread::sleep(Duration::from_millis(20));
            if file == launch::LIST_FILE {
                let list = serde_json::json!({ "ids": newer, "verbosity": [] });
                store::write_json(&dir.join(file), &serde_json::json!({ "list": list })).unwrap();
            } else {
                store::save_providers_cache(&dir, &cat("p2")).unwrap();
            }
            app.catalog = ids(&["x/a"]);
            app.begin_refresh();
            app.on_list_saved(&dir, ids(&["x/a", "x/old"]), Ok(Saved::Newer));
            app.on_providers_saved(&dir, Some(cat("p1")), Ok(Saved::Newer));
            assert_eq!((&app.catalog, &app.providers), (&newer, &cat("p2")));
            let text = &app.notice.as_ref().unwrap().0;
            assert!(text.starts_with(head), "{text}");
        }

        // The pinned provider is gone: said below what the refresh changed.
        app.begin_refresh();
        app.on_providers_saved(&dir, Some(cat("p1")), Ok(Saved::Yes(Some("p2".into()))));
        let text = app.notice.unwrap().0;
        assert!(text.starts_with("✓ 更新済") && text.ends_with("自動に戻しました"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_model_gone_from_the_list_is_kept_and_warned_about_until_another_is_picked() {
        for mode in [PanelMode::Sidebar, PanelMode::ModelsPopup] {
            let mut app = refresh_app(mode, "x/a", &["x/a", "x/b"]);
            app.models_active.provider = Some("p2".into());
            app.begin_refresh();
            app.on_models(list(&["x/b"]));
            app.set_providers([("x/b".into(), vec!["p1".into()])].into());
            app.report_refresh(true);
            assert_eq!(app.models_active.active.as_deref(), Some("x/a"));
            let warning = "⚠ 使用中のモデルが一覧にありません";
            let out = render_panel(&mut app, 38, 40);
            assert!(out.contains("+0 −1") && out.contains(warning), "{out}");
            assert!(out.contains("↵ で別のモデルを選んでください"), "{out}");
            app.notice = None;
            assert!(render_panel(&mut app, 38, 40).contains(warning));

            // The longest notices on the smallest panes still leave rows of the list.
            app.begin_refresh();
            app.on_models(list(&["x/b", "x/c"]));
            app.report_refresh(false);
            for (w, h) in [(20, 6), (26, 14), (34, 18)] {
                for ja in [true, false] {
                    app.ja = ja;
                    let out = render_panel(&mut app, w, h);
                    assert!((w, h) == (20, 6) || out.contains("x/b"), "{w}x{h}\n{out}");
                }
            }
            app.ja = true;
            app.notice = None;

            app.models_active.active = Some("x/b".into());
            assert!(!render_panel(&mut app, 38, 40).contains(warning));
        }
    }

    #[test]
    fn notices_are_never_cut_at_any_panel_width() {
        for w in 22..44 {
            for text in [
                "✓ 更新済 · モデル +12 −3\npi・dsh はすぐ選べます\nclaude・codex は ↵ で選び再起動",
                "経由 tencent は一覧から消えました\n自動に戻しました",
                "経由 tencent は利用不可になりました\n自動に戻しました",
                "⚠ 使用中のモデルが一覧にありません\n↵ で別のモデルを選んでください",
            ] {
                let rows = wrap_notice(text, w);
                assert!(rows.iter().all(|r| r.width() <= w), "w={w} {rows:?}");
                let h = rows.len() as u16;
                let backend = ratatui::backend::TestBackend::new(w as u16, h);
                let mut term = ratatui::Terminal::new(backend).unwrap();
                term.draw(|f| f.render_widget(Paragraph::new(rows.join("\n")), f.area()))
                    .unwrap();
                // In exactly the rows reserved, every character is on screen.
                let out = crate::tui::tests::buf_to_string(term.backend().buffer(), w as u16, h);
                let solid = |s: &str| s.split_whitespace().collect::<String>();
                assert_eq!(solid(&out), solid(text), "w={w}\n{out}");
            }
        }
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
                provider: None,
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

    #[test]
    fn guide_popup_actions_and_responsive_renders() {
        let st = State::default();
        let mk = |ja: bool| {
            PanelApp::new(
                ja,
                Theme::light(),
                PanelMode::GuidePopup,
                &st,
                Models::default(),
                None,
                vec!["claude-opus-5-5".into()],
            )
        };
        let mut ja = mk(true);
        let wide_ja = render_panel(&mut ja, 110, 28);
        assert!(wide_ja.contains("lolipoper の使い方"), "{wide_ja}");
        assert!(wide_ja.contains("Ctrl+B i"), "{wide_ja}");
        assert!(wide_ja.contains("Ctrl+B q"), "{wide_ja}");
        assert!(wide_ja.contains("Ctrl+B d"), "{wide_ja}");
        assert!(wide_ja.contains("o  コンソール"), "{wide_ja}");
        assert!(wide_ja.contains("i  パネル"), "{wide_ja}");

        let compact_ja = render_panel(&mut ja, 47, 17);
        assert!(compact_ja.contains("lolipoper の使い方"), "{compact_ja}");
        for k in ["i  欄", "n  新", "m  選", "o  開", "q  終", "Esc  閉"] {
            assert!(
                compact_ja.contains(k),
                "80x24 JA guide missing {k}: {compact_ja}"
            );
        }

        let mut en = mk(false);
        let wide_en = render_panel(&mut en, 110, 28);
        assert!(wide_en.contains("lolipoper Guide"), "{wide_en}");
        assert!(wide_en.contains("o  console"), "{wide_en}");
        assert!(wide_en.contains("i  panel"), "{wide_en}");
        let compact_en = render_panel(&mut en, 47, 17);
        assert!(compact_en.contains("^B q"), "{compact_en}");
        for k in ["i  ui", "n  sh", "m  md", "o  go", "q  qt", "Esc  x"] {
            assert!(
                compact_en.contains(k),
                "80x24 EN guide missing {k}: {compact_en}"
            );
        }

        // Narrow & below-floor fallback.
        let narrow = render_panel(&mut en, 46, 12);
        assert!(narrow.contains("Esc"), "{narrow}");
        let tiny = render_panel(&mut ja, 30, 8);
        assert!(tiny.contains("36x10"), "{tiny}");

        // 1-key action hub transitions.
        assert_eq!(
            ja.on_key(key(KeyCode::Char('i'))),
            PanelAction::TogglePanelAndClose
        );
        assert_eq!(
            ja.on_key(key(KeyCode::Char('n'))),
            PanelAction::RestoreShellAndClose
        );
        assert_eq!(ja.on_key(key(KeyCode::Esc)), PanelAction::Close);
        assert_eq!(ja.on_key(key(KeyCode::Char('m'))), PanelAction::None);
        assert_eq!(ja.mode, PanelMode::ModelsPopup);

        let mut ja2 = mk(true);
        assert_eq!(ja2.on_key(key(KeyCode::Char('q'))), PanelAction::OpenQuit);
        assert_eq!(ja2.mode, PanelMode::QuitPopup);
    }

    #[test]
    fn quit_popup_requires_y_never_enter_and_renders_summary() {
        let st = State::default();
        let mut app = PanelApp::new(
            true,
            Theme::dark(),
            PanelMode::QuitPopup,
            &st,
            Models::default(),
            None,
            vec![],
        );
        // Safety gate: Enter, q, and Ctrl+Y / Alt+Y MUST NOT confirm quit; only plain y/Y confirms.
        assert_eq!(app.on_key(key(KeyCode::Enter)), PanelAction::None);
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), PanelAction::None);
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            PanelAction::None
        );
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT)),
            PanelAction::None
        );
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), PanelAction::Close);
        assert_eq!(app.on_key(key(KeyCode::Esc)), PanelAction::Close);
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            PanelAction::ConfirmQuit
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('Y'))),
            PanelAction::ConfirmQuit
        );

        app.session_summary = Some(SessionSummary {
            workspaces: 1,
            work_panes: 2,
            harnesses: vec![
                RunningHarness {
                    pane_id: "w1:p1".into(),
                    harness: HarnessKind::Claude,
                    status: HarnessStatus::Working,
                    location: "Tab 1 · ~".into(),
                    resume_cmd: "claude --continue".into(),
                },
                RunningHarness {
                    pane_id: "w1:p2".into(),
                    harness: HarnessKind::Pi,
                    status: HarnessStatus::Idle,
                    location: "Tab 2 · ~".into(),
                    resume_cmd: "pi --continue".into(),
                },
            ],
        });
        let wide_ja = render_panel(&mut app, 86, 18);
        assert!(
            wide_ja.contains("lolipoper を完全に終了しますか？"),
            "{wide_ja}"
        );
        assert!(wide_ja.contains("応答中 (作業が中断されます)"), "{wide_ja}");
        assert!(wide_ja.contains("Ctrl+B d"), "{wide_ja}");
        let compact_ja = render_panel(&mut app, 49, 11);
        assert!(
            compact_ja.contains("稼働中: 2 ペイン · claude (応答中)"),
            "{compact_ja}"
        );

        app.ja = false;
        let wide_en = render_panel(&mut app, 86, 18);
        assert!(wide_en.contains("Quit lolipoper completely?"), "{wide_en}");
        assert!(
            wide_en.contains("working (will be interrupted)"),
            "{wide_en}"
        );
        let compact_en = render_panel(&mut app, 49, 11);
        assert!(
            compact_en.contains("Active: 2 panes · claude (working)"),
            "{compact_en}"
        );

        let tiny = render_panel(&mut app, 24, 7);
        assert!(tiny.contains("y / Esc"), "{tiny}");
    }

    #[test]
    fn sidebar_inline_guide_collapse_and_views() {
        let st = State {
            keys: vec![store::SavedKey {
                id: "k1".into(),
                label: "dev-key".into(),
                remote_key_id: None,
                project_id: None,
            }],
            last: Some("k1".into()),
            ..State::default()
        };
        let mut app = PanelApp::new(
            true,
            Theme::light(),
            PanelMode::Sidebar,
            &st,
            Models {
                active: Some("claude-sonnet-5-5".into()),
                provider: None,
                fetched: true,
            },
            None,
            vec!["claude-sonnet-5-5".into()],
        );
        // Wide/tall (38x34 -> inner 34x32): shows inline GUIDE and `?`/`q` footer.
        let tall = render_panel(&mut app, 38, 34);
        assert!(tall.contains("── 使い方"), "{tall}");
        assert!(tall.contains("左で claude/codex/pi/dsh を実行"), "{tall}");
        assert!(tall.contains("?  詳") && tall.contains("q  終了"), "{tall}");
        let wider = render_panel(&mut app, 46, 34);
        assert!(
            wider.contains("?  使い方") && wider.contains("q  終了"),
            "{wider}"
        );

        // Short/narrow (25x22 -> 80x24 toggled sidebar): auto-collapses inline GUIDE and keeps `?`/`q` in both JA & EN (R2).
        let short_ja = render_panel(&mut app, 25, 22);
        assert!(!short_ja.contains("── 使い方"), "{short_ja}");
        assert!(
            short_ja.contains("?  詳") && short_ja.contains("q  終"),
            "{short_ja}"
        );
        app.ja = false;
        let short_en = render_panel(&mut app, 25, 22);
        assert!(!short_en.contains("── GUIDE"), "{short_en}");
        assert!(
            short_en.contains("?  ?") && short_en.contains("q  quit"),
            "{short_en}"
        );
        app.ja = true;

        // `?` toggles inline sidebar guide view; `q` opens QuitModal where Enter does NOT quit.
        app.on_key(key(KeyCode::Char('?')));
        assert!(app.sidebar_guide);
        let guide = render_panel(&mut app, 40, 32);
        assert!(guide.contains("ペインを閉じたとき"), "{guide}");
        app.on_key(key(KeyCode::Esc));
        assert!(!app.sidebar_guide);

        assert_eq!(app.on_key(key(KeyCode::Char('q'))), PanelAction::OpenQuit);
        assert!(app.quit_confirm);
        // M1: both 140x36 sidebar (36x33) and 80x24 sidebar (27x23) MUST show both `y` and `Esc` in JA & EN.
        for (w, h) in [(36, 33), (27, 23)] {
            app.ja = true;
            let m_ja = render_panel(&mut app, w, h);
            assert!(
                m_ja.contains("y  終了") && m_ja.contains("Esc  戻る"),
                "{w}x{h} JA quit modal must keep both y and Esc: {m_ja}"
            );
            app.ja = false;
            let m_en = render_panel(&mut app, w, h);
            assert!(
                m_en.contains("y  quit") && m_en.contains("Esc  back"),
                "{w}x{h} EN quit modal must keep both y and Esc: {m_en}"
            );
        }
        app.ja = true;
        assert_eq!(app.on_key(key(KeyCode::Enter)), PanelAction::None);
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            PanelAction::ConfirmQuit
        );
        assert_eq!(app.on_key(key(KeyCode::Esc)), PanelAction::None);
        assert!(!app.quit_confirm);
    }

    #[test]
    fn sidebar_mgmt_cache_blocked_costs_and_open_console() {
        let pj = "00000000-0000-4000-8000-000000000011";
        let acc = "00000000-0000-4000-8000-000000000001";
        let st = State {
            keys: vec![store::SavedKey {
                id: "k1".into(),
                label: "dev-project-key".into(),
                remote_key_id: Some("rk-1".into()),
                project_id: Some(pj.into()),
            }],
            last: Some("k1".into()),
            mgmt: Some(store::MgmtMeta {
                revision: String::new(),
                account_id: acc.into(),
                display_name: "Example Org".into(),
            }),
            ..State::default()
        };
        let status_cache = StatusCache {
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
                provider: None,
                fetched: true,
            },
            Some(status_cache),
            vec!["claude-sonnet-5-5".into()],
        );
        let mut pj_costs = std::collections::HashMap::new();
        pj_costs.insert(
            pj.to_string(),
            store::CostTotals {
                today_jpy: 85.0,
                month_jpy: 1240.0,
            },
        );
        app.mgmt_cache = Some(MgmtCache {
            keys_complete: true,
            account_id: acc.into(),
            display_name: "Example Org".into(),
            keys: vec![store::MgmtKeyMeta {
                key_id: "rk-1".into(),
                project_id: pj.into(),
                key_alias: "dev-project-key".into(),
                blocked: false,
                next_budget_reset_at: Some("2026-12-31T15:00:00.000Z".into()),
                ..store::MgmtKeyMeta::default()
            }],
            org_cost: Some(store::CostTotals {
                today_jpy: 120.0,
                month_jpy: 3450.0,
            }),
            project_costs: pj_costs,
            ..MgmtCache::default()
        });

        let ja_out = render_panel(&mut app, 42, 34);
        assert!(ja_out.contains("PJ費用"), "{ja_out}");
        assert!(ja_out.contains("今日¥85 / 月¥1,240"), "{ja_out}");
        assert!(ja_out.contains("(1/1↻)"), "{ja_out}");
        assert!(ja_out.contains("o 開く"), "{ja_out}");

        app.ja = false;
        let en_out = render_panel(&mut app, 42, 34);
        assert!(en_out.contains("Proj cost"), "{en_out}");
        assert!(en_out.contains("¥85 / Mo ¥1,240"), "{en_out}");
        assert!(en_out.contains("o console"), "{en_out}");

        let cache = app.mgmt_cache.as_mut().unwrap();
        cache.rate_limited = true;
        cache.project_costs.insert(
            pj.into(),
            store::CostTotals {
                today_jpy: 125.50,
                month_jpy: 1_245.75,
            },
        );
        for (ja, status) in [(true, "レート制限中"), (false, "Rate limited")] {
            app.ja = ja;
            let limited = render_panel(&mut app, 42, 34);
            for expected in [status, "¥125.50", "¥1,245.75"] {
                assert!(limited.contains(expected), "{limited}");
            }
        }

        // `o` triggers OpenConsole from Sidebar and from inline guide.
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            PanelAction::OpenConsole
        );
        app.on_key(key(KeyCode::Char('?')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            PanelAction::OpenConsole
        );
        app.on_key(key(KeyCode::Esc));

        // Blocked key replaces budget gauge with blocked error notice in both normal & compact.
        app.ja = true;
        app.mgmt_cache.as_mut().unwrap().keys[0].blocked = true;
        let blk_ja = render_panel(&mut app, 42, 34);
        assert!(blk_ja.contains("コンソールで停止中"), "{blk_ja}");
        let blk_compact = render_panel(&mut app, 25, 22);
        assert!(blk_compact.contains("停止中"), "{blk_compact}");
        assert!(!blk_compact.contains("PJ費用"), "{blk_compact}");

        // Auth error in mgmt cache displays warning while /v1/key & models keep rendering.
        app.mgmt_cache.as_mut().unwrap().keys[0].blocked = false;
        app.mgmt_cache.as_mut().unwrap().auth_error = Some(401);
        let auth_err = render_panel(&mut app, 42, 34);
        assert!(auth_err.contains("トークン無効"), "{auth_err}");
        assert!(auth_err.contains("¥3,750"), "{auth_err}");

        // GuidePopup `o` emits OpenConsole and displays copyable URL notice on failure.
        app.mode = PanelMode::GuidePopup;
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            PanelAction::OpenConsole
        );
        app.notice = Some((
            format!("開けませんでした:\nhttps://ai-gateway.lolipop.jp/accounts/{acc}"),
            true,
        ));
        let g_err = render_panel(&mut app, 72, 20);
        let flat: String = g_err.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(flat.contains(acc), "{g_err}");
    }
}
