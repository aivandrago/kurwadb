//! `kurwa tui`: collections on the left, their keys in the middle (with a filter), the value on the right.
//! Keyboard only, read-only.

use kurwa_core::chain::hex;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

use crate::mask::Masker;
use crate::open::Opened;
use crate::out::{bytes, clip, opt_time, time};
use crate::view::{record_time, resolve, Target};

struct Key {
    key: String,
    label: String,
}

struct App<'a> {
    o: &'a Opened,
    m: &'a Masker,
    colls: Vec<String>,
    coll: ListState,
    keys: Vec<Key>,
    shown: Vec<usize>,
    key: ListState,
    filter: String,
    typing: bool,
    pane: usize,
    scroll: u16,
}

impl<'a> App<'a> {
    fn new(o: &'a Opened, m: &'a Masker) -> App<'a> {
        let s = &o.store;
        let mut colls = s.collections();
        colls.push("cache".into());
        colls.push("counters".into());
        colls.extend(s.chains().into_iter().map(|c| format!("chain:{}", c.name)));
        let mut a = App { o, m, colls, coll: ListState::default(), keys: vec![], shown: vec![], key: ListState::default(), filter: String::new(), typing: false, pane: 0, scroll: 0 };
        a.coll.select(Some(0));
        a.load_keys();
        a
    }

    fn target(&self) -> Option<Target> {
        let name = self.colls.get(self.coll.selected()?)?;
        resolve(&self.o.store, name).ok()
    }

    fn load_keys(&mut self) {
        let s = &self.o.store;
        self.keys = match self.target() {
            Some(Target::Records(c)) => s
                .ids(&c)
                .into_iter()
                .filter_map(|id| {
                    let d = s.get(&c, id)?;
                    let pv = d.text.first().map(|(_, t)| self.m.text(t)).unwrap_or_else(|| self.m.value(&d.body).compact());
                    Some(Key { key: id.to_string(), label: format!("{id}  {}", clip(&pv, 60)) })
                })
                .collect(),
            Some(Target::Cache) => s.cache_entries("", None, usize::MAX, true).into_iter().map(|e| Key { label: format!("{}  {}", e.key, bytes(e.bytes as u64)), key: e.key }).collect(),
            Some(Target::Counters) => s.counters().into_iter().map(|c| Key { label: format!("{} = {}", c.name, c.value), key: c.name }).collect(),
            Some(Target::Chain(c)) => {
                let n = s.chain_len(&c).unwrap_or(0);
                (1..=n).rev().map(|q| Key { key: q.to_string(), label: format!("#{q}") }).collect()
            }
            _ => vec![],
        };
        self.apply_filter();
    }

    fn apply_filter(&mut self) {
        let f = self.filter.to_lowercase();
        self.shown = (0..self.keys.len()).filter(|&i| f.is_empty() || self.keys[i].label.to_lowercase().contains(&f)).collect();
        self.key.select(if self.shown.is_empty() { None } else { Some(0) });
        self.scroll = 0;
    }

    fn value(&self) -> Text<'static> {
        let s = &self.o.store;
        let Some(k) = self.key.selected().and_then(|i| self.shown.get(i)).map(|&i| &self.keys[i]) else { return Text::from("") };
        let mut lines: Vec<String> = Vec::new();
        match self.target() {
            Some(Target::Records(c)) => {
                let id: u64 = k.key.parse().unwrap_or(0);
                if let Some(d) = s.get(&c, id) {
                    lines.push(format!("{c}/{id}  {}  updated {}", bytes(d.body.len() as u64), opt_time(record_time(&d))));
                    for (n, v) in &d.fields {
                        let v = match v {
                            kurwa_core::Val::Int(i) => i.to_string(),
                            kurwa_core::Val::Str(s) => self.m.text(s),
                        };
                        lines.push(format!("  {n} = {v}"));
                    }
                    for (w, t) in &d.text {
                        lines.push(format!("text (weight {w}): {}", self.m.text(t)));
                    }
                    if let Some(v) = s.vector_of(&c, id) {
                        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                        let head: Vec<String> = v.iter().take(8).map(|x| format!("{x:.3}")).collect();
                        lines.push(format!("vector dim {} norm {norm:.3} [{}, …]", v.len(), head.join(", ")));
                    }
                    if let Some(h) = self.o.rep.history.get(&(c.clone(), id)) {
                        lines.push(format!("{} versions in the log since the last snapshot", h.len()));
                    }
                    lines.push(String::new());
                    lines.extend(self.m.value(&d.body).pretty().lines().map(String::from));
                }
            }
            Some(Target::Cache) => {
                if let Some((v, exp)) = s.cache_raw(&k.key) {
                    lines.push(format!("{}  {}  expires {}", k.key, bytes(v.len() as u64), if exp == 0 { "never".into() } else { time(exp) }));
                    lines.push(String::new());
                    lines.extend(self.m.value(&v).pretty().lines().map(String::from));
                }
            }
            Some(Target::Counters) => {
                if let Some(c) = s.counters().into_iter().find(|c| c.name == k.key) {
                    lines.push(format!("{} = {}", c.name, c.value));
                    lines.push(format!("expires {}", if c.expires_at == 0 { "never".into() } else { time(c.expires_at) }));
                }
            }
            Some(Target::Chain(c)) => {
                let q: u64 = k.key.parse().unwrap_or(0);
                if let Some(r) = s.chain_read(&c, q, 1).ok().and_then(|v| v.into_iter().next()) {
                    lines.push(format!("{c}#{}  {}  {}  {}", r.seq, time(r.at), self.m.text(&r.actor), r.kind));
                    if let Some(t) = &r.task {
                        lines.push(format!("task {t}"));
                    }
                    lines.push(format!("prev {}", hex(&r.prev)));
                    lines.push(format!("hash {}", hex(&r.hash)));
                    lines.push(String::new());
                    lines.extend(self.m.value(r.data.as_bytes()).pretty().lines().map(String::from));
                }
            }
            _ => {}
        }
        Text::from(lines.into_iter().map(Line::from).collect::<Vec<_>>())
    }

    fn step(st: &mut ListState, n: usize, d: i64) {
        if n == 0 {
            st.select(None);
            return;
        }
        let cur = st.selected().unwrap_or(0) as i64;
        st.select(Some((cur + d).clamp(0, n as i64 - 1) as usize));
    }

    /// false: quit
    fn key_event(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        if self.typing {
            match code {
                KeyCode::Enter => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.filter.clear();
                    self.apply_filter();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.apply_filter();
                }
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.apply_filter();
                }
                _ => {}
            }
            return true;
        }
        let page = 20;
        match code {
            KeyCode::Char('q') => return false,
            KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => self.pane = (self.pane + 1).min(2),
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => self.pane = self.pane.saturating_sub(1),
            KeyCode::Char('/') => {
                self.pane = 1;
                self.typing = true;
            }
            KeyCode::Esc => {
                self.filter.clear();
                self.apply_filter();
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown | KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp | KeyCode::Home | KeyCode::End => {
                let d: i64 = match code {
                    KeyCode::Down | KeyCode::Char('j') => 1,
                    KeyCode::Up | KeyCode::Char('k') => -1,
                    KeyCode::PageDown => page,
                    KeyCode::PageUp => -page,
                    KeyCode::Home => -1_000_000_000,
                    _ => 1_000_000_000,
                };
                match self.pane {
                    0 => {
                        let n = self.colls.len();
                        Self::step(&mut self.coll, n, d);
                        self.filter.clear();
                        self.load_keys();
                    }
                    1 => {
                        Self::step(&mut self.key, self.shown.len(), d);
                        self.scroll = 0;
                    }
                    _ => self.scroll = (self.scroll as i64 + d).clamp(0, u16::MAX as i64) as u16,
                }
            }
            _ => {}
        }
        true
    }
}

pub fn run(o: &Opened, m: &Masker) -> Result<(), String> {
    let mut app = App::new(o, m);
    let mut term = ratatui::try_init().map_err(|e| format!("terminal: {e}"))?;
    let res = (|| -> std::io::Result<()> {
        loop {
            term.draw(|f| {
                let [main, help] = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
                let [l, mid, r] = Layout::horizontal([Constraint::Percentage(20), Constraint::Percentage(35), Constraint::Percentage(45)]).areas(main);
                let border = |i: usize, title: String| {
                    let b = Block::default().borders(Borders::ALL).title(title);
                    if app.pane == i {
                        b.border_style(Style::default().add_modifier(Modifier::BOLD))
                    } else {
                        b
                    }
                };
                let hl = Style::default().add_modifier(Modifier::REVERSED);
                let items: Vec<ListItem> = app.colls.iter().map(|c| ListItem::new(c.clone())).collect();
                f.render_stateful_widget(List::new(items).block(border(0, " collections ".into())).highlight_style(hl), l, &mut app.coll);
                let items: Vec<ListItem> = app.shown.iter().map(|&i| ListItem::new(app.keys[i].label.clone())).collect();
                let title = if app.typing || !app.filter.is_empty() { format!(" keys {}/{}  /{}{} ", app.shown.len(), app.keys.len(), app.filter, if app.typing { "_" } else { "" }) } else { format!(" keys {} ", app.keys.len()) };
                f.render_stateful_widget(List::new(items).block(border(1, title)).highlight_style(hl), mid, &mut app.key);
                f.render_widget(Paragraph::new(app.value()).block(border(2, " value ".into())).wrap(Wrap { trim: false }).scroll((app.scroll, 0)), r);
                let mode = if app.m.on { "secrets masked" } else { "SECRETS SHOWN" };
                f.render_widget(Paragraph::new(format!(" read-only · {mode} · ←/→ Tab pane · ↑/↓ j/k PgUp/PgDn move · / filter · Esc clear · q quit")), help);
            })?;
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press && !app.key_event(k.code, k.modifiers) {
                    return Ok(());
                }
            }
        }
    })();
    ratatui::restore();
    res.map_err(|e| e.to_string())
}
