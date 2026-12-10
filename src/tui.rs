//! Full-screen start screens: explanation, key picker, add and delete.

use crate::Result;
use crate::gateway::{self, KeyInfo};
use crate::store::{self, SavedKey, State};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{event::DisableBracketedPaste, event::EnableBracketedPaste, execute};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, List, ListItem, ListState, Padding, Paragraph, Wrap};
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

pub struct Texts {
    pub unofficial: &'static str,
    intro: &'static [&'static str],
    intro_help: &'static str,
    picker_title: &'static str,
    no_keys: &'static str,
    get_key: &'static str,
    picker_help: &'static str,
    add_title: &'static str,
    add_prompt: &'static str,
    add_help: &'static str,
    checking: &'static str,
    /// `{}` is replaced with the key label.
    delete_q: &'static str,
    loading: &'static str,
    unavailable: &'static str,
    no_limit: &'static str,
    no_expiry: &'static str,
    expires: &'static str,
}

pub static JA: Texts = Texts {
    unofficial: "ロリポップ！AIゲートウェイの利用者による非公式ツール (運営会社とは無関係)",
    intro: &[
        "lolipoper でできること",
        "  選んだ API キーで herdr (端末ワークスペース管理) を起動します。",
        "  その中で claude / codex / pi を打つと、自動でゲートウェイ経由になります。",
        "",
        "起動すると",
        "  herdr の専用セッション「lolipoper」が、lolipoper 専用の設定で開きます。",
        "  いつもの herdr、~/.claude、~/.codex、~/.pi の設定は変更しません。",
        "  キーは各 CLI の起動時にだけ読み出し、シェルの環境変数には置きません。",
        "  Claude Code の出力上限は 8192 トークンです (残高不足の 402 を防ぐため)。",
        "  変えるには CLAUDE_CODE_MAX_OUTPUT_TOKENS を設定してください。",
        "",
        "キーの保存先",
        "  macOS: キーチェーン (サービス名 lolipoper)",
        "  Linux / WSL2: ~/.config/lolipoper/keys/ (パーミッション 0600)",
    ],
    intro_help: "Enter: 次へ   q: 終了",
    picker_title: " API キーを選ぶ ",
    no_keys: "保存済みのキーはありません。a で追加してください。",
    get_key: "キーはコンソール (https://ai-gateway.lolipop.jp) で作成できます。",
    picker_help: "↑↓: 選択   Enter: 起動   a: 追加   d: 削除   q: 終了",
    add_title: " キーを追加 ",
    add_prompt: "API キーを貼り付けてください。名前はコンソールで付けたキー名になります。",
    add_help: "Enter: 確認して保存   Esc: 戻る",
    checking: "確認中…",
    delete_q: "「{}」を削除しますか？ (y/n)",
    loading: "取得中…",
    unavailable: "情報を取得できません",
    no_limit: "上限なし",
    no_expiry: "無期限",
    expires: "期限",
};

pub static EN: Texts = Texts {
    unofficial: "Unofficial tool by a Lolipop! AI Gateway user (not affiliated with the operator)",
    intro: &[
        "What lolipoper does",
        "  Opens herdr (a terminal workspace manager) with the API key you pick.",
        "  Inside it, claude / codex / pi talk to Lolipop! AI Gateway automatically.",
        "",
        "What happens when you start",
        "  herdr opens a dedicated session \"lolipoper\" with lolipoper's own config.",
        "  Your usual herdr, ~/.claude, ~/.codex and ~/.pi settings are not changed.",
        "  The key is read only when a CLI starts, never put in your shell's env.",
        "  Claude Code's output limit is 8192 tokens, so the gateway's balance check",
        "  does not fail with 402. Set CLAUDE_CODE_MAX_OUTPUT_TOKENS to change it.",
        "",
        "Where keys are stored",
        "  macOS: Keychain (service \"lolipoper\")",
        "  Linux / WSL2: ~/.config/lolipoper/keys/ (mode 0600)",
    ],
    intro_help: "Enter: next   q: quit",
    picker_title: " Pick an API key ",
    no_keys: "No saved keys. Press a to add one.",
    get_key: "Create keys in the console: https://ai-gateway.lolipop.jp",
    picker_help: "↑↓: select   Enter: start   a: add   d: delete   q: quit",
    add_title: " Add a key ",
    add_prompt: "Paste a Lolipop! AI Gateway API key. Its name comes from the key name set in the console.",
    add_help: "Enter: check and save   Esc: back",
    checking: "Checking…",
    delete_q: "Delete \"{}\"? (y/n)",
    loading: "loading…",
    unavailable: "unavailable",
    no_limit: "no limit",
    no_expiry: "no expiry",
    expires: "expires",
};

/// Japanese when `LANG` starts with `ja`, English otherwise.
pub fn texts(lang: Option<&str>) -> &'static Texts {
    match lang {
        Some(l) if l.starts_with("ja") => &JA,
        _ => &EN,
    }
}

#[derive(Debug, PartialEq)]
pub enum Screen {
    Intro,
    Picker,
    Add {
        input: String,
        error: Option<String>,
        checking: bool,
    },
    ConfirmDelete,
}

/// What the runner must do after a key press.
#[derive(Debug, PartialEq)]
pub enum Effect {
    None,
    Quit,
    Launch(String),
    Check(String),
    Delete(String),
}

pub struct App {
    pub t: &'static Texts,
    pub screen: Screen,
    pub state: State,
    pub infos: HashMap<String, std::result::Result<KeyInfo, String>>,
    pub list: ListState,
}

impl App {
    pub fn new(t: &'static Texts, state: State) -> App {
        let sel = state
            .last
            .as_ref()
            .and_then(|l| state.keys.iter().position(|k| &k.id == l))
            .or((!state.keys.is_empty()).then_some(0));
        App {
            t,
            screen: Screen::Intro,
            state,
            infos: HashMap::new(),
            list: ListState::default().with_selected(sel),
        }
    }

    fn selected(&self) -> Option<&SavedKey> {
        self.list.selected().and_then(|i| self.state.keys.get(i))
    }

    pub fn on_paste(&mut self, s: &str) {
        if let Screen::Add { input, .. } = &mut self.screen {
            input.extend(s.chars().filter(|c| !c.is_control()));
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Effect {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Effect::Quit;
        }
        match &mut self.screen {
            Screen::Intro => match k.code {
                KeyCode::Enter => self.screen = Screen::Picker,
                KeyCode::Char('q') | KeyCode::Esc => return Effect::Quit,
                _ => {}
            },
            Screen::Picker => match k.code {
                KeyCode::Up | KeyCode::Char('k') => self.list.select_previous(),
                KeyCode::Down | KeyCode::Char('j') => {
                    if self
                        .list
                        .selected()
                        .is_some_and(|i| i + 1 < self.state.keys.len())
                    {
                        self.list.select_next();
                    }
                }
                KeyCode::Enter => {
                    if let Some(k) = self.selected() {
                        return Effect::Launch(k.id.clone());
                    }
                }
                KeyCode::Char('a') => {
                    self.screen = Screen::Add {
                        input: String::new(),
                        error: None,
                        checking: false,
                    }
                }
                KeyCode::Char('d') if self.selected().is_some() => {
                    self.screen = Screen::ConfirmDelete
                }
                KeyCode::Char('q') | KeyCode::Esc => return Effect::Quit,
                _ => {}
            },
            Screen::Add {
                input,
                error,
                checking,
            } => match k.code {
                KeyCode::Esc => self.screen = Screen::Picker,
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Enter if !input.trim().is_empty() => {
                    *error = None;
                    *checking = true;
                    return Effect::Check(input.trim().to_string());
                }
                KeyCode::Char(c) => input.push(c),
                _ => {}
            },
            Screen::ConfirmDelete => {
                self.screen = Screen::Picker;
                if let (KeyCode::Char('y'), Some(k)) = (k.code, self.selected()) {
                    return Effect::Delete(k.id.clone());
                }
            }
        }
        Effect::None
    }

    /// Result of `Effect::Check`: the id the runner saved the key under, or why it did not.
    pub fn checked(&mut self, r: std::result::Result<(String, KeyInfo), String>) {
        match r {
            Ok((id, info)) => {
                self.list
                    .select(self.state.keys.iter().position(|k| k.id == id));
                self.infos.insert(id, Ok(info));
                self.screen = Screen::Picker;
            }
            Err(e) => {
                if let Screen::Add {
                    error, checking, ..
                } = &mut self.screen
                {
                    *error = Some(e);
                    *checking = false;
                }
            }
        }
    }

    /// After the runner removed `id` from `state`.
    pub fn deleted(&mut self, id: &str) {
        self.infos.remove(id);
        let n = self.state.keys.len();
        self.list
            .select((n > 0).then(|| self.list.selected().unwrap_or(0).min(n - 1)));
    }

    fn key_line(&self, k: &SavedKey) -> Line<'static> {
        let t = self.t;
        let detail = match self.infos.get(&k.id) {
            None => t.loading.to_string(),
            Some(Err(_)) => t.unavailable.to_string(),
            Some(Ok(i)) => {
                let limit = i.limit.map_or(t.no_limit.to_string(), yen);
                let exp = i
                    .expires_at
                    .as_deref()
                    .map_or(t.no_expiry.to_string(), |e| {
                        format!("{} {}", t.expires, e.get(..10).unwrap_or(e))
                    });
                format!("{} / {}   {}", yen(i.usage.unwrap_or(0.0)), limit, exp)
            }
        };
        Line::from(vec![
            format!("{:<24}", k.label).bold(),
            "  ".into(),
            detail.dark_gray(),
        ])
    }

    pub fn render(&mut self, f: &mut Frame) {
        let t = self.t;
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .areas(f.area());
        f.render_widget(
            Paragraph::new(vec![
                Line::from("lolipoper".bold().fg(Color::Magenta)),
                Line::from(t.unofficial.yellow()),
            ])
            .wrap(Wrap { trim: false }),
            head,
        );
        let block = |title: &'static str| {
            Block::bordered()
                .title(title)
                .padding(Padding::symmetric(1, 1))
        };
        let help = match &self.screen {
            Screen::Intro => {
                // Lines that are not indented are headings.
                let text: Vec<Line> = t
                    .intro
                    .iter()
                    .map(|s| match s.starts_with(' ') {
                        true => Line::from(*s),
                        false => Line::from(s.bold().fg(Color::Cyan)),
                    })
                    .collect();
                f.render_widget(
                    Paragraph::new(text)
                        .wrap(Wrap { trim: false })
                        .block(block("")),
                    body,
                );
                t.intro_help.to_string()
            }
            Screen::Picker | Screen::ConfirmDelete => {
                if self.state.keys.is_empty() {
                    f.render_widget(
                        Paragraph::new(vec![Line::from(t.no_keys), Line::from(t.get_key)])
                            .wrap(Wrap { trim: false })
                            .block(block(t.picker_title)),
                        body,
                    );
                } else {
                    let items: Vec<ListItem> = self
                        .state
                        .keys
                        .iter()
                        .map(|k| ListItem::new(self.key_line(k)))
                        .collect();
                    let list = List::new(items)
                        .block(block(t.picker_title))
                        .highlight_symbol("> ")
                        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
                    f.render_stateful_widget(list, body, &mut self.list);
                }
                match (&self.screen, self.selected()) {
                    (Screen::ConfirmDelete, Some(k)) => t.delete_q.replace("{}", &k.label),
                    _ => t.picker_help.to_string(),
                }
            }
            Screen::Add {
                input,
                error,
                checking,
            } => {
                let mut lines = vec![
                    Line::from(t.add_prompt),
                    Line::from(t.get_key),
                    Line::from(""),
                    Line::from(format!("> {}", mask(input))),
                ];
                if *checking {
                    lines.push(Line::from(t.checking.cyan()));
                }
                if let Some(e) = error {
                    lines.push(Line::from(e.clone().red()));
                }
                f.render_widget(
                    Paragraph::new(lines)
                        .wrap(Wrap { trim: false })
                        .block(block(t.add_title)),
                    body,
                );
                t.add_help.to_string()
            }
        };
        f.render_widget(Paragraph::new(help.dark_gray()), foot);
    }
}

fn yen(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("¥{v:.0}")
    } else {
        format!("¥{v:.2}")
    }
}

/// Shows only the last 4 characters of a pasted key.
fn mask(s: &str) -> String {
    let n = s.chars().count();
    let tail: String = s.chars().skip(n.saturating_sub(4)).collect();
    format!("{}{tail}", "•".repeat(n.saturating_sub(4).min(32)))
}

/// Runs the start screens. Returns the chosen key id, or `None` if the user quit.
/// The chosen key is saved as `last`.
pub fn run(dir: &Path) -> Result<Option<String>> {
    let state = State::load(dir)?;

    // Fetch usage for every saved key in the background while the intro is shown.
    let (tx, rx) = mpsc::channel();
    for k in &state.keys {
        let (tx, id, dir) = (tx.clone(), k.id.clone(), dir.to_path_buf());
        std::thread::spawn(move || {
            let r = store::get_secret(&dir, &id)
                .and_then(|s| gateway::key_info(&gateway::base_url(), &s))
                .map_err(|e| e.to_string());
            let _ = tx.send((id, r));
        });
    }
    let mut app = App::new(texts(std::env::var("LANG").ok().as_deref()), state);

    ratatui::run(|term| -> Result<Option<String>> {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        let out = loop {
            term.draw(|f| app.render(f))?;
            while let Ok((id, r)) = rx.try_recv() {
                app.infos.insert(id, r);
            }
            if !event::poll(Duration::from_millis(100))? {
                continue;
            }
            let effect = match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
                Event::Paste(s) => {
                    app.on_paste(&s);
                    Effect::None
                }
                _ => Effect::None,
            };
            match effect {
                Effect::None => {}
                Effect::Quit => break None,
                Effect::Launch(id) => {
                    app.state.last = Some(id.clone());
                    app.state.save(dir)?;
                    break Some(id);
                }
                Effect::Check(secret) => {
                    // Show "checking…" while the request blocks.
                    term.draw(|f| app.render(f))?;
                    let r = gateway::key_info(&gateway::base_url(), &secret)
                        .and_then(|info| Ok((app.state.add(dir, &info.label, &secret)?, info)))
                        .map_err(|e| e.to_string());
                    app.checked(r);
                }
                Effect::Delete(id) => {
                    app.state.delete(dir, &id)?;
                    app.deleted(&id);
                }
            }
        };
        execute!(std::io::stdout(), DisableBracketedPaste)?;
        Ok(out)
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

    fn screen_text(app: &mut App) -> String {
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| app.render(f)).unwrap();
        let buf = term.backend().buffer();
        buf.content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
            .replace(' ', "")
    }

    #[test]
    fn language_from_lang() {
        assert!(std::ptr::eq(texts(Some("ja_JP.UTF-8")), &JA));
        assert!(std::ptr::eq(texts(Some("en_US.UTF-8")), &EN));
        assert!(std::ptr::eq(texts(Some("C")), &EN));
        assert!(std::ptr::eq(texts(None), &EN));
    }

    #[test]
    fn intro_says_unofficial_in_both_languages() {
        let mut ja = App::new(&JA, State::default());
        assert!(screen_text(&mut ja).contains("非公式ツール"));
        let mut en = App::new(&EN, State::default());
        assert!(screen_text(&mut en).contains("Unofficialtool"));
    }

    #[test]
    fn cursor_starts_on_last_used_key_and_launches_it() {
        let mut app = App::new(&EN, state(3, Some("k2")));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Effect::None);
        assert_eq!(app.screen, Screen::Picker);
        assert_eq!(app.on_key(key(KeyCode::Enter)), Effect::Launch("k2".into()));
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Effect::Launch("k1".into()));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Effect::Launch("k2".into()));
    }

    #[test]
    fn picker_shows_usage_limit_and_expiry() {
        let mut app = App::new(&EN, state(1, None));
        app.screen = Screen::Picker;
        app.infos.insert(
            "k0".into(),
            Ok(KeyInfo {
                label: "key0".into(),
                limit: Some(1000.0),
                usage: Some(250.5),
                expires_at: Some("2027-01-31T00:00:00Z".into()),
            }),
        );
        let s = screen_text(&mut app);
        assert!(s.contains("key0¥250.50/¥1000expires2027-01-31"), "{s}");
    }

    #[test]
    fn add_key_flow() {
        let mut app = App::new(&EN, state(0, None));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Effect::None,
            "nothing to launch"
        );
        assert!(screen_text(&mut app).contains("https://ai-gateway.lolipop.jp"));
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Effect::None, "empty input");
        app.on_paste("  dummy-key\n");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Effect::Check("dummy-key".into())
        );
        assert!(matches!(app.screen, Screen::Add { checking: true, .. }));
        let s = screen_text(&mut app);
        assert!(!s.contains("dummy-key"), "key must be masked");
        assert!(
            s.contains("https://ai-gateway.lolipop.jp"),
            "where to get a key"
        );

        app.checked(Err("the gateway rejected this key".into()));
        assert!(matches!(
            &app.screen,
            Screen::Add {
                error: Some(_),
                checking: false,
                ..
            }
        ));
        assert!(app.state.keys.is_empty());

        app.on_key(key(KeyCode::Enter));
        // The runner saves the key to `state`, then reports its id.
        app.state.keys.push(SavedKey {
            id: "k9".into(),
            label: "dev".into(),
        });
        app.checked(Ok(("k9".into(), KeyInfo::default())));
        assert_eq!(app.screen, Screen::Picker);
        assert_eq!(app.on_key(key(KeyCode::Enter)), Effect::Launch("k9".into()));
    }

    #[test]
    fn delete_needs_confirmation() {
        let mut app = App::new(&EN, state(2, Some("k1")));
        app.screen = Screen::Picker;
        app.on_key(key(KeyCode::Char('d')));
        assert!(screen_text(&mut app).contains("Delete\"key1\"?"));
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Effect::None);
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Effect::Delete("k1".into())
        );
        app.state.keys.retain(|k| k.id != "k1");
        app.deleted("k1");
        assert_eq!(app.list.selected(), Some(0));
        app.state.keys.clear();
        app.deleted("k0");
        assert_eq!(app.list.selected(), None);
        assert_eq!(app.on_key(key(KeyCode::Char('d'))), Effect::None);
    }

    #[test]
    fn mask_keeps_only_last_four() {
        assert_eq!(mask("abcdefgh"), "••••efgh");
        assert_eq!(mask("ab"), "ab");
    }
}
