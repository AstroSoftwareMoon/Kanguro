//! `kanguro ui`: containers, usage, logs, ports and Compose projects.

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use kanguro_runtime::inspect::status_text;
use kanguro_runtime::logs::{ReadOpts, read};
use kanguro_runtime::{Container, Engine, Error, Result, State, Status, stats};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Paragraph, Row, Sparkline, Table, TableState, Tabs, Wrap};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const TERRACOTTA: Color = Color::Rgb(200, 100, 60);
const CREAM: Color = Color::Rgb(240, 225, 200);
const PROJECT: &str = "com.docker.compose.project";

#[derive(Clone)]
pub struct Line1 {
    pub c: Container,
    pub s: State,
    pub cpu: f64,
    pub mem: u64,
    pub limit: u64,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Containers,
    Projects,
    Images,
    Volumes,
}
const TABS: [(Tab, &str); 4] =
    [(Tab::Containers, "Containers"), (Tab::Projects, "Projects"), (Tab::Images, "Images"), (Tab::Volumes, "Volumes")];

pub struct App {
    tab: Tab,
    rows: Vec<Line1>,
    images: Vec<[String; 3]>,
    volumes: Vec<[String; 3]>,
    prev: BTreeMap<String, Value>,
    history: BTreeMap<String, VecDeque<u64>>,
    sel: TableState,
    log: Vec<String>,
    follow: bool,
    scroll: u16,
    filter: String,
    typing: bool,
    message: Option<(String, Instant)>,
    /// Action waiting for a second key press.
    confirm: Option<(String, String)>,
    big_log: bool,
}

impl App {
    fn new() -> Self {
        Self {
            tab: Tab::Containers,
            rows: vec![],
            images: vec![],
            volumes: vec![],
            prev: BTreeMap::new(),
            history: BTreeMap::new(),
            sel: TableState::default().with_selected(0),
            log: vec![],
            follow: true,
            scroll: 0,
            filter: String::new(),
            typing: false,
            message: None,
            confirm: None,
            big_log: false,
        }
    }
    fn refresh(&mut self, e: &Engine) {
        let mut rows = Vec::new();
        for c in e.containers().unwrap_or_default() {
            if !self.filter.is_empty() && !c.name.contains(&self.filter) && !c.config.image.contains(&self.filter) {
                continue;
            }
            let s = e.state(&c.id);
            let (mut cpu, mut mem, mut limit) = (0.0, 0, 0);
            if s.status.is_up() {
                let v = stats::sample(&c.id, &c.name, &e.cgroup_of(&c), s.pid, false, self.prev.get(&c.id));
                (cpu, mem, limit) = stats::summary(&v);
                self.prev.insert(c.id.clone(), v);
                let h = self.history.entry(c.id.clone()).or_default();
                h.push_back((cpu * 10.0) as u64);
                if h.len() > 200 {
                    h.pop_front();
                }
            }
            rows.push(Line1 { c, s, cpu, mem, limit });
        }
        rows.sort_by(|a, b| (!a.s.status.is_up(), &a.c.name).cmp(&(!b.s.status.is_up(), &b.c.name)));
        self.rows = rows;
        if self.tab == Tab::Images {
            self.images = e
                .store
                .images()
                .unwrap_or_default()
                .iter()
                .map(|i| [e.store.tags_of(&i.id).join(", "), i.id.short().to_string(), size(i.size)])
                .collect();
            self.images.sort();
        }
        if self.tab == Tab::Volumes {
            self.volumes = e
                .volumes
                .list()
                .unwrap_or_default()
                .iter()
                .map(|v| [v.name.clone(), e.volume_users(&v.name).join(", "), v.mountpoint.clone()])
                .collect();
        }
        let n = self.len();
        match self.sel.selected() {
            Some(i) if i >= n => self.sel.select(n.checked_sub(1)),
            None if n > 0 => self.sel.select(Some(0)),
            _ => {}
        }
        self.load_log(e);
    }
    fn load_log(&mut self, e: &Engine) {
        self.log.clear();
        if let Some(r) = self.current().cloned() {
            let _ = read(
                &e.log_path(&r.c),
                &ReadOpts { tail: Some(500), ..Default::default() },
                || false,
                |_, b| {
                    self.log.push(clean(&String::from_utf8_lossy(b)));
                    Ok(())
                },
            );
        }
    }
    fn len(&self) -> usize {
        match self.tab {
            Tab::Containers => self.rows.len(),
            Tab::Projects => self.projects().len(),
            Tab::Images => self.images.len(),
            Tab::Volumes => self.volumes.len(),
        }
    }
    fn current(&self) -> Option<&Line1> {
        if self.tab == Tab::Containers { self.sel.selected().and_then(|i| self.rows.get(i)) } else { None }
    }
    fn projects(&self) -> Vec<(String, usize, usize, f64, u64)> {
        let mut m: BTreeMap<&str, (usize, usize, f64, u64)> = BTreeMap::new();
        for r in &self.rows {
            if let Some(p) = r.c.config.labels.get(PROJECT) {
                let x = m.entry(p).or_default();
                x.0 += r.s.status.is_up() as usize;
                x.1 += 1;
                x.2 += r.cpu;
                x.3 += r.mem;
            }
        }
        m.into_iter().map(|(k, v)| (k.to_string(), v.0, v.1, v.2, v.3)).collect()
    }
    /// Containers the action applies to: one, or a whole project.
    fn targets(&self) -> Vec<Container> {
        match self.tab {
            Tab::Containers => self.current().map(|r| r.c.clone()).into_iter().collect(),
            Tab::Projects => {
                let p = self.sel.selected().and_then(|i| self.projects().get(i).map(|p| p.0.clone()));
                self.rows.iter().filter(|r| r.c.config.labels.get(PROJECT) == p.as_ref()).map(|r| r.c.clone()).collect()
            }
            _ => vec![],
        }
    }
    fn act(&mut self, e: &Engine, what: &str) {
        let t = self.targets();
        if t.is_empty() {
            return;
        }
        let names = t.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ");
        // Off the drawing thread: stopping can take a while.
        let (e2, w) = (e.clone(), what.to_string());
        std::thread::spawn(move || {
            for c in t {
                let up = e2.state(&c.id).status;
                let _ = match w.as_str() {
                    "toggle" if up.is_up() => e2.stop(&c.id, None, None).map(|_| ()),
                    "toggle" => e2.start(&c.id),
                    "restart" => e2.restart(&c.id, None, None),
                    "pause" => e2.pause(&c.id, up == Status::Running),
                    "remove" => e2.remove(&c.id, true, false),
                    _ => Ok(()),
                };
            }
        });
        self.message = Some((format!("{what}: {names}"), Instant::now()));
    }
}

/// Remove control sequences: a log must not be able to draw on the screen.
fn clean(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                while it.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
        } else if c == '\t' {
            o.push_str("    ");
        } else if !c.is_control() {
            o.push(c);
        }
    }
    o
}
fn size(n: u64) -> String {
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", ["", "KiB", "MiB", "GiB", "TiB"][i]) }
}
fn ports(s: &State) -> String {
    let mut v: Vec<String> = s
        .ports
        .iter()
        .map(|p| {
            format!(
                "{}→{}{}",
                p.host_port,
                p.container_port,
                if p.proto.as_str() == "tcp" { String::new() } else { format!("/{}", p.proto.as_str()) }
            )
        })
        .collect();
    v.dedup();
    v.join(" ")
}

pub fn draw(f: &mut Frame, a: &mut App) {
    let [top, main, bottom] = Layout::vertical([Constraint::Length(1), Constraint::Min(5), Constraint::Length(1)]).areas(f.area());
    let up = a.rows.iter().filter(|r| r.s.status.is_up()).count();
    let [l, r] = Layout::horizontal([Constraint::Min(20), Constraint::Length(34)]).areas(top);
    let tabs = Tabs::new(TABS.iter().map(|t| t.1))
        .select(TABS.iter().position(|t| t.0 == a.tab))
        .style(Style::new().fg(Color::Gray))
        .highlight_style(Style::new().fg(TERRACOTTA).add_modifier(Modifier::BOLD))
        .divider("·");
    f.render_widget(tabs, l);
    f.render_widget(
        Paragraph::new(format!("{up}/{} running  {}", a.rows.len(), size(a.rows.iter().map(|r| r.mem).sum())))
            .right_aligned()
            .style(Style::new().fg(CREAM)),
        r,
    );

    let title = if a.typing || !a.filter.is_empty() {
        format!(" kanguro · /{}{} ", a.filter, if a.typing { "▏" } else { "" })
    } else {
        " kanguro ".into()
    };
    let block = |t: String| {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(TERRACOTTA))
            .title(Span::styled(t, Style::new().fg(CREAM).add_modifier(Modifier::BOLD)))
    };
    let head =
        |h: &[&'static str]| Row::new(h.iter().map(|x| Cell::from(*x))).style(Style::new().fg(TERRACOTTA).add_modifier(Modifier::BOLD));
    let hl = Style::new().bg(Color::Rgb(70, 45, 35)).add_modifier(Modifier::BOLD);
    let (list, detail) = if a.big_log && a.tab == Tab::Containers {
        (Rect::default(), main)
    } else if a.tab == Tab::Containers {
        let [x, y] = Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(main);
        (x, y)
    } else {
        (main, Rect::default())
    };
    if list.area() > 0 {
        match a.tab {
            Tab::Containers => {
                let rows = a.rows.iter().map(|r| {
                    let (dot, col) = match r.s.status {
                        Status::Running if r.s.health.as_ref().is_some_and(|h| h.status == "unhealthy") => ("●", Color::Yellow),
                        Status::Running => ("●", Color::Green),
                        Status::Paused | Status::Restarting => ("◐", Color::Yellow),
                        Status::Exited if r.s.exit_code != 0 => ("○", Color::Red),
                        _ => ("○", Color::DarkGray),
                    };
                    let live = |s: String| if r.s.status.is_up() { s } else { String::new() };
                    Row::new(vec![
                        Cell::from(Span::styled(dot, Style::new().fg(col))),
                        Cell::from(r.c.name.clone()),
                        Cell::from(r.c.config.image.clone()).style(Style::new().fg(Color::Gray)),
                        Cell::from(status_text(&r.s)).style(Style::new().fg(col)),
                        Cell::from(live(format!("{:>5.1}%", r.cpu))),
                        Cell::from(live(size(r.mem))),
                        Cell::from(ports(&r.s)).style(Style::new().fg(CREAM)),
                    ])
                });
                let t = Table::new(
                    rows,
                    [
                        Constraint::Length(1),
                        Constraint::Fill(2),
                        Constraint::Fill(2),
                        Constraint::Fill(2),
                        Constraint::Length(7),
                        Constraint::Length(10),
                        Constraint::Fill(2),
                    ],
                )
                .header(head(&["", "NAME", "IMAGE", "STATUS", "CPU", "MEMORY", "PORTS"]))
                .block(block(title))
                .row_highlight_style(hl);
                f.render_stateful_widget(t, list, &mut a.sel);
            }
            Tab::Projects => {
                let p = a.projects();
                let t = Table::new(
                    p.iter().map(|p| Row::new(vec![p.0.clone(), format!("{}/{}", p.1, p.2), format!("{:.1}%", p.3), size(p.4)])),
                    [Constraint::Fill(2), Constraint::Length(10), Constraint::Length(8), Constraint::Length(12)],
                )
                .header(head(&["PROJECT", "RUNNING", "CPU", "MEMORY"]))
                .block(block(title))
                .row_highlight_style(hl);
                f.render_stateful_widget(t, list, &mut a.sel);
            }
            Tab::Images | Tab::Volumes => {
                let (rows, h) =
                    if a.tab == Tab::Images { (&a.images, ["NAME", "ID", "SIZE"]) } else { (&a.volumes, ["NAME", "USED BY", "FOLDER"]) };
                let t =
                    Table::new(rows.iter().map(|r| Row::new(r.clone())), [Constraint::Fill(2), Constraint::Fill(1), Constraint::Fill(2)])
                        .header(head(&h))
                        .block(block(title))
                        .row_highlight_style(hl);
                f.render_stateful_widget(t, list, &mut a.sel);
            }
        }
    }
    if detail.area() > 0 {
        let cur = a.current().cloned();
        let name = cur.as_ref().map(|r| r.c.name.clone()).unwrap_or_default();
        let [info, logs] = Layout::horizontal([Constraint::Length(if a.big_log { 0 } else { 34 }), Constraint::Min(10)]).areas(detail);
        if let Some(r) = &cur
            && info.area() > 0
        {
            let b = block(format!(" {name} "));
            let inner = b.inner(info);
            f.render_widget(b, info);
            let [txt, spark] = Layout::vertical([Constraint::Min(3), Constraint::Length(4)]).areas(inner);
            let kv = |k: &str, v: String| Line::from(vec![Span::styled(format!("{k:<9}"), Style::new().fg(TERRACOTTA)), Span::raw(v)]);
            let mut l = vec![
                kv("id", r.c.short_id().into()),
                kv("network", r.c.net_mode().into()),
                kv(
                    "restart",
                    if r.c.host_config.restart_policy.is_none() { "no".into() } else { r.c.host_config.restart_policy.name.clone() },
                ),
            ];
            if r.limit > 0 {
                l.push(kv("memory", format!("{} / {}", size(r.mem), size(r.limit))));
            }
            l.extend(r.c.mounts.iter().map(|m| kv("mount", format!("{}{}", m.destination, if m.rw { "" } else { " (ro)" }))));
            if !r.s.error.is_empty() {
                l.push(kv("error", r.s.error.clone()));
            }
            f.render_widget(Paragraph::new(l).wrap(Wrap { trim: false }), txt);
            let h: Vec<u64> =
                a.history.get(&r.c.id).map(|h| h.iter().rev().take(spark.width as usize).rev().copied().collect()).unwrap_or_default();
            f.render_widget(Sparkline::default().data(&h).style(Style::new().fg(TERRACOTTA)), spark);
        }
        let h = logs.height.saturating_sub(2);
        let max = (a.log.len() as u16).saturating_sub(h);
        a.scroll = if a.follow { max } else { a.scroll.min(max) };
        let text: Vec<Line> = a.log.iter().skip(a.scroll as usize).take(h as usize).map(|l| Line::raw(l.clone())).collect();
        f.render_widget(Paragraph::new(text).block(block(format!(" logs {}", if a.follow { "" } else { "(paused) " }))), logs);
    }
    let help = match (&a.confirm, &a.message) {
        (Some((_, q)), _) => Line::styled(format!(" {q}  y/n"), Style::new().fg(Color::Yellow)),
        (_, Some((m, t))) if t.elapsed() < Duration::from_secs(3) => Line::styled(format!(" {m}"), Style::new().fg(Color::Green)),
        _ => Line::styled(
            " ↑↓ select  tab view  s start/stop  r restart  p pause  d remove  l logs  f follow  / filter  q quit",
            Style::new().fg(Color::DarkGray),
        ),
    };
    f.render_widget(Paragraph::new(help), bottom);
}

pub fn run(e: &Engine) -> Result<()> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return Err(Error::Invalid("`kanguro ui` needs a terminal".into()));
    }
    let mut term = ratatui::init();
    let r = main_loop(e, &mut term);
    ratatui::restore();
    r
}

fn main_loop(e: &Engine, term: &mut ratatui::DefaultTerminal) -> Result<()> {
    let mut a = App::new();
    let mut last: Option<Instant> = None;
    loop {
        if last.is_none_or(|t| t.elapsed() > Duration::from_millis(1000)) {
            a.refresh(e);
            last = Some(Instant::now());
        }
        term.draw(|f| draw(f, &mut a))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(k) = event::read()? else { continue };
        if k.kind == KeyEventKind::Release {
            continue;
        }
        if a.typing {
            match k.code {
                KeyCode::Enter | KeyCode::Esc => a.typing = false,
                KeyCode::Backspace => drop(a.filter.pop()),
                KeyCode::Char(c) => a.filter.push(c),
                _ => {}
            }
            last = None;
            continue;
        }
        if let Some((what, _)) = a.confirm.take() {
            if matches!(k.code, KeyCode::Char('y' | 's')) {
                a.act(e, &what);
            }
            continue;
        }
        let n = a.len();
        let pos = a.sel.selected().unwrap_or(0);
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc if !a.big_log => return Ok(()),
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
            KeyCode::Esc | KeyCode::Char('q' | 'l') if a.big_log => a.big_log = false,
            KeyCode::Char('l') | KeyCode::Enter => a.big_log = true,
            KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                a.sel.select(Some((pos + 1).min(n - 1)));
                a.follow = true;
                a.load_log(e);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                a.sel.select(Some(pos.saturating_sub(1)));
                a.follow = true;
                a.load_log(e);
            }
            KeyCode::PageUp => {
                a.follow = false;
                a.scroll = a.scroll.saturating_sub(10);
            }
            KeyCode::PageDown => a.scroll += 10,
            KeyCode::Char('f') => a.follow = !a.follow,
            KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left => {
                let i = TABS.iter().position(|t| t.0 == a.tab).unwrap_or(0);
                let step = if matches!(k.code, KeyCode::Tab | KeyCode::Right) { 1 } else { TABS.len() - 1 };
                a.tab = TABS[(i + step) % TABS.len()].0;
                a.sel.select(Some(0));
                last = None;
            }
            KeyCode::Char('/') => a.typing = true,
            KeyCode::Char('s') => a.act(e, "toggle"),
            KeyCode::Char('r') => a.act(e, "restart"),
            KeyCode::Char('p') => a.act(e, "pause"),
            KeyCode::Char('d') if !a.targets().is_empty() => {
                let t = a.targets().iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ");
                a.confirm = Some(("remove".into(), format!("Remove {t}? Volumes are kept.")));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    #[test]
    fn draws_without_data_and_at_any_size() {
        for (w, h) in [(120, 40), (40, 10), (10, 3), (1, 1)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut a = App::new();
            for tab in TABS {
                a.tab = tab.0;
                t.draw(|f| draw(f, &mut a)).unwrap();
            }
        }
    }
    #[test]
    fn logs_cannot_control_the_terminal() {
        assert_eq!(clean("\x1b[2J\x1b[31mred\x1b[0m\x07 a\tb\r\n"), "red a    b");
    }
}
