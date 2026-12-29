mod sample;
mod store;
mod theme;

use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{cursor, execute};
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Cell, Clear, HighlightSpacing, Padding, Paragraph, Row, Sparkline, SparklineBar, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use sample::*;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use theme::*;

const HELP: &str = "lorg: processes, files, sockets, hardware and history in one TUI

usage:
  lorg             open the monitor (sudo lorg sees and acts on every process)
  lorg record      record history every 15 s to $LORG_DB (default /var/lib/lorg/history.db)
  lorg --version   show the version";

/// The least columns and rows that every tab still says something useful in.
const MIN: (u16, u16) = (30, 10);

const TABS: [&str; 5] = ["procs", "net", "files", "hardware", "history"];
/// The order the header shows the tabs in, and that 1-5 and Tab follow. The code keeps
/// calling each tab by its place in TABS.
const ORDER: [usize; 5] = [3, 4, 1, 0, 2];
const SUB: [&str; 6] = ["info", "threads", "files", "maps", "env", "net"];
const COLS: [&str; 9] = ["PID", "USER", "CPU%", "MEM", "READ/s", "WRITE/s", "GPU%", "VRAM", "NAME"];
const NUMERIC: std::ops::RangeInclusive<usize> = 2..=7;
const SPANS: [(i64, &str); 6] = [(3600, "1h"), (6 * 3600, "6h"), (86400, "24h"), (3 * 86400, "3d"), (7 * 86400, "7d"), (30 * 86400, "30d")];
const TICK: Duration = Duration::from_secs(2); // default refresh; < and > change it in 100 ms steps
const GUTTER: u16 = 12;
const RING: usize = 600; // graph history: 20 minutes at one sample per tick
/// rpm at a full gauge for a fan whose driver gives no maximum, until it is seen going faster. Measured
/// flat out on the G513 in the performance profile, 2026-12-21; another machine's fans start from the larger.
fn fan_top(label: &str) -> f64 {
    if label == "cpu_fan" { 5800.0 } else { 6100.0 }
}

/// Boards number their fans from 1 on each chip, so the chip belongs to the name.
fn fan_key(x: &Sensor) -> String {
    format!("{}/{}", x.chip, x.label)
}

/// (label, reading, warning scale, unit, floor, ceiling or None to fit the data) for one history lane
type Lane = (&'static str, fn(&store::Point) -> f64, f64, &'static str, f64, Option<f64>);

/// Whether the terminal is ours: raw, and on the alternate screen.
static OURS: AtomicBool = AtomicBool::new(false);

/// Give the terminal back. Errors are dropped: when its window is gone there is nobody to tell.
fn leave() {
    let _ = ratatui::try_restore();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, cursor::Show);
}

/// End on SIGTERM and its like with the terminal given back; by default they leave it raw and blank.
/// Call before any other thread starts: they are blocked in every thread, so that they reach only this one.
fn end_on_signals() {
    // SAFETY: libc calls on a signal set that this function owns and then moves to the thread.
    let set = unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    std::thread::spawn(move || {
        let mut sig = 0;
        // SAFETY: waits on the set above and writes to a local.
        unsafe { libc::sigwait(&set, &mut sig) };
        let _hold = std::io::stdout().lock(); // no frame is drawn after this
        if OURS.load(Relaxed) {
            leave();
        }
        std::process::exit(128 + sig);
    });
}

fn main() {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {
            if let Err(e) = monitor() {
                eprintln!("lorg: {e}");
                std::process::exit(1);
            }
        }
        ["record"] => {
            if let Err(e) = store::record() {
                eprintln!("lorg record: {}: {e}", store::path().display());
                std::process::exit(1);
            }
        }
        ["-V" | "--version"] => println!("lorg {}", env!("CARGO_PKG_VERSION")),
        ["-h" | "--help"] | ["record", "-h" | "--help"] => println!("{HELP}"),
        _ => {
            eprintln!("lorg: no such option: {}\n\n{HELP}", args.join(" "));
            std::process::exit(2);
        }
    }
}

fn monitor() -> std::io::Result<()> {
    if !std::io::stdout().is_terminal() {
        return Err(std::io::Error::other("the output is not a terminal"));
    }
    end_on_signals();
    let mut app = App::new();
    let mut term = ratatui::try_init()?;
    OURS.store(true, Relaxed);
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let r = app.run(&mut term);
    leave();
    r
}

enum Action {
    Signal(i32, u64, i32), // pid, its start time, the signal
    Disconnect(Conn),
}

/// A row in a list grouped by owning process: the owner line, then its items.
enum Entry {
    /// `only` is set when a one-item group was folded into its owner line
    Owner { pid: i32, name: String, n: usize, flag: usize, only: Option<usize> },
    Item(usize),
}

/// Recent samples for the live graphs, newest last. Fractions for cpu, memory and gpu, bytes/s for the rest.
#[derive(Default)]
struct Rings {
    cpu: VecDeque<f64>,
    mem: VecDeque<f64>,
    swap: VecDeque<f64>,
    cores: Vec<VecDeque<f64>>,
    rx: VecDeque<f64>,
    tx: VecDeque<f64>,
    gpu: Vec<VecDeque<f64>>,
    disk: HashMap<String, [VecDeque<f64>; 2]>, // read, write
    fans: HashMap<String, (f64, bool)>,        // rpm at a full gauge and whether it was seen turning, by `fan_key`
    apu: VecDeque<f64>,                        // watts
    mem_parts: VecDeque<[f64; 3]>,             // ram held by programs, shared and cache, as fractions
}

fn push<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() == RING {
        q.pop_front();
    }
    q.push_back(v);
}

impl Rings {
    fn add(&mut self, s: &Sys) {
        push(&mut self.cpu, s.cpu as f64 / 100.0);
        push(&mut self.mem, s.mem.0 as f64 / s.mem.1.max(1) as f64);
        push(&mut self.swap, s.swap.0 as f64 / s.swap.1.max(1) as f64);
        self.cores.resize_with(s.cores.len(), VecDeque::new);
        for (q, &c) in self.cores.iter_mut().zip(&s.cores) {
            push(q, c as f64 / 100.0);
        }
        push(&mut self.rx, s.net.0);
        push(&mut self.tx, s.net.1);
        push(&mut self.apu, s.power.apu.unwrap_or(0.0));
        let (t, shared) = (s.mem.1.max(1) as f64, s.shared.min(s.mem.0));
        push(&mut self.mem_parts, [(s.mem.0 - shared) as f64 / t, shared as f64 / t, s.cached.saturating_sub(s.shared) as f64 / t]);
        for x in s.sensors.iter().filter(|x| x.fan) {
            let fan = self.fans.entry(fan_key(x)).or_insert_with(|| (x.crit.unwrap_or_else(|| fan_top(&x.label)), false));
            *fan = (fan.0.max(x.value), fan.1 || x.value > 0.0);
        }
        self.gpu.resize_with(s.gpus.len(), VecDeque::new);
        for (q, g) in self.gpu.iter_mut().zip(&s.gpus) {
            push(q, g.busy.unwrap_or(0.0) as f64 / 100.0);
        }
        for (name, r, w) in &s.disks {
            let q = self.disk.entry(name.clone()).or_default();
            push(&mut q[0], *r);
            push(&mut q[1], *w);
        }
    }
}

/// `q` divided by `max`, as a braille graph `w`×`h` cells.
fn graph(q: &VecDeque<f64>, max: f64, w: u16, h: u16, paint: impl Fn(f64) -> Style) -> Vec<Line<'static>> {
    let v: Vec<f64> = q.iter().map(|x| x / max).collect();
    braille(&v, w as usize, h.max(1) as usize, paint)
}

/// A taller rate graph with its value, total since boot and recent peak in a gutter. `up` hangs it
/// from the top in warm colours, so upload mirrors download under a shared middle line.
fn tall_rate(f: &mut Frame, r: Rect, arrow: &str, q: &VecDeque<f64>, v: f64, total: f64, up: bool) {
    let peak = q.iter().fold(1024.0, |a, &b| f64::max(a, b));
    // "since boot 1023.9G ", or narrow "total 1023.9G "
    let narrow = r.width + 4 < NARROW;
    let [gut, g] = Layout::horizontal([Constraint::Length(if narrow { 14 } else { 19 }), Constraint::Fill(1)]).areas(r);
    // most needed first, so a row or two still shows the rate and then the total
    let mut since = vec![Span::styled(if narrow { "total " } else { "since boot " }, faded())];
    since.extend(bytes(total, Style::new()));
    f.render_widget(
        Text::from(vec![
            Line::from(vec![Span::styled(format!("{arrow} "), faded()), Span::styled(format!("{}/s", human(v)), bold().patch(heat(v, IO)))]),
            Line::from(since),
            Line::styled(format!("peak {}", human(peak)), faded()),
        ]),
        gut,
    );
    // shaded by height against the recent peak, like the cpu graph, from the middle line out to white
    // at the peak: download from teal, upload from caramel through golden
    let paint = |x: f64| grad(if up { 0.9 - x * 0.4 } else { 0.1 + x * 0.4 });
    let lines = if up { braille_down(&q.iter().map(|x| x / peak).collect::<Vec<_>>(), g.width as usize, g.height.max(1) as usize, paint) } else { graph(q, peak, g.width, g.height, paint) };
    f.render_widget(Paragraph::new(lines), g);
}

/// Per-core columns in a cpu panel `w` wide inside: each needs about 22 ("C10 " graph " 100%").
fn core_cols(w: u16) -> u16 {
    if w >= 140 {
        4
    } else if w >= 44 {
        2
    } else {
        1
    }
}

/// A hardware panel: one column of air inside each side, so every panel's text starts in the same column.
/// Below this many columns the hardware tab stacks into one column and each panel takes its short form.
const NARROW: u16 = 58;

/// Whether `panel(name, info)` keeps its whole title in a panel `w` wide.
fn fits(name: &str, info: &[Span], w: u16) -> bool {
    name.len() + info.iter().map(Span::width).sum::<usize>() + 6 <= w as usize
}

/// Title info for a panel `w` wide from ranked groups, joined by two spaces: while it does not fit,
/// the least needed group (highest rank) goes; the others keep their order.
fn fit_title(name: &str, mut groups: Vec<(u8, Vec<Span<'static>>)>, w: u16) -> Vec<Span<'static>> {
    loop {
        let mut info = Vec::new();
        for (i, g) in groups.iter().enumerate() {
            if i > 0 {
                info.push(Span::raw("  "));
            }
            info.extend(g.1.iter().cloned());
        }
        if groups.len() <= 1 || fits(name, &info, w) {
            return info;
        }
        let worst = (0..groups.len()).max_by_key(|&i| (groups[i].0, i)).unwrap_or(0);
        groups.remove(worst);
    }
}

fn hw_panel(name: &str, info: Vec<Span<'static>>) -> Block<'static> {
    panel(name, info).padding(Padding::horizontal(1))
}

/// Label/value cells `body` wide: as many per row as their longest label and value allow, the same
/// count on every row where it can be, stretched so the last value ends at the right edge.
fn cell_rows(cells: &[(&str, String, Style)], body: usize) -> Vec<Line<'static>> {
    let lw = cells.iter().map(|c| c.0.len()).max().unwrap_or(0) + 1;
    // values change width as they tick, so reserve 7 (as in "1023.9M") to keep the grid from jumping
    let need = lw + cells.iter().map(|c| c.1.chars().count()).max().unwrap_or(0).max(7);
    let fit = ((body + 3) / (need + 3)).clamp(1, cells.len().max(1));
    let per = cells.len().div_ceil(cells.len().div_ceil(fit));
    let vw = ((body + 3) / per).saturating_sub(3 + lw);
    let rem = (body + 3) % per; // what the division leaves over goes to the last column
    cells
        .chunks(per)
        .map(|row| {
            let mut l = Vec::new();
            for (j, (label, v, st)) in row.iter().enumerate() {
                l.push(Span::styled(format!("{label:<lw$}"), faded()));
                let vw = if j + 1 == per { vw + rem } else { vw };
                l.push(Span::styled(format!("{v:>vw$}"), *st));
                if j + 1 < row.len() {
                    l.push(Span::raw("   "));
                }
            }
            Line::from(l)
        })
        .collect()
}

/// Where the chosen refresh interval is kept between runs.
fn every_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("lorg").join("refresh_ms"))
}

fn load_every() -> Duration {
    let ms = every_file().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| s.trim().parse::<u64>().ok());
    ms.map_or(TICK, |ms| Duration::from_millis(ms.clamp(100, 10_000)))
}

fn save_every(d: Duration) {
    if let Some(p) = every_file() {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(p, d.as_millis().to_string());
    }
}

/// 34859 s -> "9h 40m"; past a day, "3d 4h".
fn dur(secs: f64) -> String {
    let m = (secs / 60.0) as u64;
    let (d, h, m) = (m / 1440, m / 60 % 24, m % 60);
    if d > 0 { format!("{d}d {h}h") } else { format!("{h}h {m:02}m") }
}

struct Open {
    pid: i32,
    tab: usize,
    scroll: u16,
    d: Detail,
    gone: bool, // it has exited, and `d` is the last that was seen of it
}

/// The drives, and their error counts at the start of this boot.
type Drives = (Vec<Disk>, HashMap<String, u64>);

/// A job on a thread of its own, and whether what it did shows in the lists.
type Job = (mpsc::Receiver<Result<String, String>>, bool);

#[derive(Default)]
struct App {
    tab: usize,
    sampler: Option<Sampler>,
    sys: Sys,
    procs: Vec<Proc>,
    users: HashMap<u32, String>,
    me: u32,
    rings: Rings,
    sort: usize,
    rev: bool,
    tree: bool,
    kthreads: bool,
    filter: [String; 5],
    typing: bool,
    help: bool,
    sel: [TableState; 5],
    pick: Option<i32>, // the process you moved to in procs; the selection stays on it as the list re-sorts
    view: Vec<(usize, String)>,
    conns: Vec<Conn>,
    conn_view: Vec<Entry>,
    path: String,
    holders: Vec<Holder>,
    looked: Option<Result<(), String>>, // how the search for `path` went; None before there was one
    file_view: Vec<Entry>,
    mounts: Vec<(String, String, String)>,
    disks: Vec<Disk>,
    disks_at: Option<Instant>,                // when they were last asked for
    disks_rx: Option<mpsc::Receiver<Drives>>, // the answer, while it is awaited
    disks_in: bool,                           // one has come
    err_base: HashMap<String, u64>, // error log counts at the start of this boot, by drive
    hist: Option<rusqlite::Connection>,
    hist_err: Option<String>, // why the history cannot be read
    span: usize,
    end: i64,
    live: bool,
    cursor: usize,
    hist_n: usize,
    series: Vec<Option<store::Point>>,
    top: Vec<store::Top>,
    detail: Option<Open>,
    confirm: Option<(String, String, Action)>, // the question, a short one for narrow screens, what yes does
    msg: String,
    err: bool,
    job: Option<Job>,      // an action that may be waiting for a password
    small: bool,           // the window is under MIN, so nothing but the message about it shows
    left_out: Vec<String>, // what the hardware tab has no room for
    last: Option<Instant>,
    every: Duration,
    hist_at: Option<Instant>,
    marquee: (Option<usize>, Option<Instant>), // selected files row, and since when
    animating: bool,
    quit: bool,
}

impl App {
    fn new() -> Self {
        let mut s = Sampler::new();
        s.sample(false);
        std::thread::sleep(Duration::from_millis(300));
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        let mut a = App { sampler: Some(s), users: users(), me, sort: 2, span: 1, live: true, cursor: usize::MAX, every: load_every(), ..Default::default() };
        a.switch(ORDER[0]); // open on the first tab
        a.tick();
        a
    }

    fn run(&mut self, term: &mut DefaultTerminal) -> std::io::Result<()> {
        while !self.quit {
            self.animating = false;
            term.draw(|f| self.draw(f))?;
            let mut wait = self.every.saturating_sub(self.last.map_or(self.every, |t| t.elapsed()));
            if self.animating {
                wait = wait.min(Duration::from_millis(70)); // a scrolling path redraws between samples
            }
            if self.job.is_some() || self.disks_rx.is_some() {
                wait = wait.min(Duration::from_millis(200));
            }
            if event::poll(wait)? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => self.key(k),
                    Event::Paste(s) if self.typing && !self.small => self.paste(&s),
                    _ => {}
                }
            }
            self.finish(Duration::ZERO);
            if self.disks_rx.is_some() {
                self.load_disks();
            }
            if self.last.is_none_or(|t| t.elapsed() >= self.every) {
                self.tick();
            }
        }
        Ok(())
    }

    fn tick(&mut self) {
        self.last = Some(Instant::now());
        let keep = self.net_key();
        let (sys, procs) = self.sampler.as_mut().map(|s| s.sample(self.tab == 3)).unwrap_or_default();
        self.rings.add(&sys);
        self.sys = sys;
        self.procs = procs;
        for p in &self.procs {
            self.users.entry(p.uid).or_insert_with(|| user_name(p.uid));
        }
        if self.tab == 1 || self.detail.is_some() {
            self.load_conns();
        }
        if let Some(o) = &mut self.detail {
            match detail(o.pid, &self.users) {
                Some(d) if d.start == o.d.start => o.d = d,
                _ => {
                    o.gone = true;
                    self.msg = format!("{} has exited", o.pid);
                    self.err = true;
                }
            }
        }
        if self.tab == 3 {
            self.load_disks();
        }
        // the recorder writes every 15 s, so fast refresh needs no faster database reads
        if self.tab == 4 && (self.hist_err.is_some() || self.live && self.hist_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))) {
            if self.live {
                self.end = store::now();
            }
            self.load_hist();
            self.hist_at = Some(Instant::now());
        }
        self.rebuild(keep);
    }

    fn say(&mut self, r: Result<String, String>) {
        (self.msg, self.err) = match r {
            Ok(m) => (m, false),
            Err(e) => (e, true),
        };
    }

    // ---- lists ------------------------------------------------------------

    fn user(&self, uid: u32) -> &str {
        self.users.get(&uid).map_or("?", |s| s.as_str())
    }

    fn desc(&self) -> bool {
        NUMERIC.contains(&self.sort) != self.rev
    }

    fn cmp(&self, a: &Proc, b: &Proc) -> Ordering {
        let o = match self.sort {
            0 => a.pid.cmp(&b.pid),
            1 => self.user(a.uid).cmp(self.user(b.uid)),
            2 => a.cpu.total_cmp(&b.cpu),
            3 => a.rss.cmp(&b.rss),
            4 => a.io_r.total_cmp(&b.io_r),
            5 => a.io_w.total_cmp(&b.io_w),
            6 => a.gpu.total_cmp(&b.gpu),
            7 => a.vram.cmp(&b.vram),
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        };
        if self.desc() { o.reverse() } else { o }
    }

    fn proc_sel(&self) -> Option<i32> {
        let (i, _) = self.view.get(self.sel[0].selected()?)?;
        Some(self.procs[*i].pid)
    }

    fn net_entry(&self) -> Option<&Entry> {
        self.conn_view.get(self.sel[1].selected()?)
    }

    fn conn_sel(&self) -> Option<Conn> {
        match self.net_entry()? {
            Entry::Item(i) => Some(self.conns[*i].clone()),
            Entry::Owner { .. } => None,
        }
    }

    /// Identity of the selected net row, to find it again after a refresh.
    fn net_key(&self) -> Option<String> {
        Some(match self.net_entry()? {
            Entry::Owner { pid, name, .. } => format!("o{pid}{name}"),
            Entry::Item(i) => format!("s{}{}", self.conns[*i].local, self.conns[*i].remote),
        })
    }

    fn sel_pid(&self) -> Option<i32> {
        let owner = |e: &Entry, items: &dyn Fn(usize) -> i32| match e {
            Entry::Owner { pid, .. } => *pid,
            Entry::Item(i) => items(*i),
        };
        let pid = match self.tab {
            0 => self.proc_sel()?,
            1 => owner(self.net_entry()?, &|i| self.conns[i].pid),
            2 => owner(self.file_view.get(self.sel[2].selected()?)?, &|i| self.holders[i].pid),
            _ => return None,
        };
        (pid > 0).then_some(pid)
    }

    fn load_conns(&mut self) {
        self.conns = connections(&self.procs);
        let key = |c: &Conn| (c.pid == 0, c.name.to_lowercase(), c.pid, c.state != "listen" && c.state != "unconn", c.local.port());
        self.conns.sort_by_key(key);
    }

    fn refilter(&mut self) {
        self.rebuild(self.net_key());
    }

    fn rebuild(&mut self, net: Option<String>) {
        let f = self.filter[0].to_lowercase();
        let has = |s: &str| s.to_lowercase().contains(&f);
        let mut idx: Vec<usize> = (0..self.procs.len())
            .filter(|&i| {
                let p = &self.procs[i];
                (self.kthreads || !p.kthread) && (f.is_empty() || has(&p.name) || has(&p.label) || has(&p.args) || p.pid.to_string() == f || self.user(p.uid) == f)
            })
            .collect();
        idx.sort_by(|&a, &b| self.cmp(&self.procs[a], &self.procs[b]));
        // ponytail: tree turns off while filtering; a filtered tree would need ancestor rows kept
        self.view = if self.tree && f.is_empty() { tree(&self.procs, &idx) } else { idx.into_iter().map(|i| (i, String::new())).collect() };
        let at = self.pick.and_then(|pid| self.view.iter().position(|(i, _)| self.procs[*i].pid == pid));
        self.pick = self.pick.filter(|_| at.is_some());
        let row = at.unwrap_or(self.sel[0].selected().unwrap_or(0).min(self.view.len().saturating_sub(1)));
        self.sel[0].select(Some(row).filter(|_| !self.view.is_empty()));

        let f = self.filter[1].to_lowercase();
        let hits: Vec<usize> = (0..self.conns.len())
            .filter(|&i| {
                let c = &self.conns[i];
                f.is_empty() || format!("{} {} {} {} {} {}", c.proto, c.local, c.remote, c.state, c.pid, c.name).to_lowercase().contains(&f)
            })
            .collect();
        let open = |i: usize| matches!(self.conns[i].state.as_str(), "listen" | "unconn");
        // sockets stay unfolded so their address columns line up
        self.conn_view = group(&hits, |i| (self.conns[i].pid, self.conns[i].name.clone()), open, false);
        let pos = net.and_then(|k| {
            self.conn_view.iter().position(|e| match e {
                Entry::Owner { pid, name, .. } => k == format!("o{pid}{name}"),
                Entry::Item(i) => k == format!("s{}{}", self.conns[*i].local, self.conns[*i].remote),
            })
        });
        self.sel[1].select(pos.or(Some(0)).filter(|_| !self.conn_view.is_empty()));
    }

    fn len(&self) -> usize {
        match self.tab {
            0 => self.view.len(),
            1 => self.conn_view.len(),
            2 if self.path.is_empty() => self.mounts.len(),
            2 => self.file_view.len(),
            4 => self.top.len(),
            _ => 0,
        }
    }

    fn moved(&mut self, d: i64) {
        if self.tab == 3 {
            return; // the dashboard fits the screen; nothing to move
        }
        let n = self.len() as i64;
        if n > 0 {
            let cur = self.sel[self.tab].selected().unwrap_or(0) as i64;
            self.sel[self.tab].select(Some((cur + d).clamp(0, n - 1) as usize));
        }
        if self.tab == 0 {
            self.pick = self.proc_sel();
        }
    }

    // ---- history ----------------------------------------------------------

    fn bucket(&self, i: usize) -> (i64, i64) {
        let span = SPANS[self.span].0;
        let n = self.hist_n.max(1) as i64;
        let from = self.end - span;
        (from + i as i64 * span / n, from + (i as i64 + 1) * span / n)
    }

    /// SMART from udisks, at most every 30 s: it changes slowly and costs a few bus calls. Asked on a thread,
    /// as udisks can take seconds; it mostly takes less than the wait here, so that the first frame has them.
    fn load_disks(&mut self) {
        if self.disks_rx.is_none() && self.disks_at.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || tx.send((smart(), store::boot_errs())));
            self.disks_rx = Some(rx);
            self.disks_at = Some(Instant::now());
        }
        if let Some(rx) = &self.disks_rx {
            let first = self.disks_at.is_some_and(|t| t.elapsed() < Duration::from_millis(10)) && !self.disks_in;
            match rx.recv_timeout(Duration::from_millis(if first { 500 } else { 0 })) {
                Ok((d, e)) => (self.disks, self.err_base, self.disks_in, self.disks_rx) = (d, e, true, None),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => self.disks_rx = None,
            }
        }
        for d in &mut self.disks {
            d.space = space(&d.blocks);
        }
    }

    fn load_hist(&mut self) {
        if self.hist.is_none() {
            (self.hist, self.hist_err) = store::open().map_or_else(|e| (None, Some(e.to_string())), |db| (db, None));
        }
        if self.hist_n == 0 {
            return; // chart width not known until the first draw
        }
        let n = self.hist_n;
        self.cursor = self.cursor.min(n - 1);
        if let Some(db) = &self.hist {
            let span = SPANS[self.span].0;
            match store::series(db, self.end - span, self.end, n) {
                Ok(s) => (self.series, self.hist_err) = (s, None),
                Err(e) => {
                    self.hist_err = Some(e.to_string());
                    self.hist = None; // opened anew next time: the file may have been replaced by then
                    return;
                }
            }
        }
        self.load_top();
    }

    fn load_top(&mut self) {
        let (a, b) = self.bucket(self.cursor);
        if let Some(db) = &self.hist {
            self.top = store::top(db, a, b);
        }
    }

    /// Move the window so it ends at `end`, keeping the cursor on time `t` when it is in view.
    fn view_at(&mut self, end: i64, t: i64) {
        let now = store::now();
        self.live = end >= now;
        self.end = end.min(now);
        let span = SPANS[self.span].0;
        let n = self.hist_n.max(1) as i64;
        self.cursor = ((t - (self.end - span)) * n / span).clamp(0, n - 1) as usize;
        self.load_hist();
    }

    // ---- keys -------------------------------------------------------------

    fn key(&mut self, k: KeyEvent) {
        self.msg.clear();
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        // a question that cannot be seen must not be answered, nor a list moved
        if self.small {
            self.quit = k.code == KeyCode::Char('q');
            return;
        }
        // no other key is held with these: ctrl-x is not x, and must not ask to kill
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        if let Some((_, _, a)) = self.confirm.take() {
            if k.code == KeyCode::Char('y') {
                self.apply(a);
            } else {
                self.say(Ok("cancelled".into()));
            }
            return;
        }
        if self.typing {
            return self.type_key(k.code);
        }
        if k.code == KeyCode::Char('?') {
            self.help = true;
            return;
        }
        if let KeyCode::Char(c @ ('<' | '>')) = k.code {
            let ms = self.every.as_millis() as i64 + if c == '<' { -100 } else { 100 };
            self.every = Duration::from_millis(ms.clamp(100, 10_000) as u64);
            save_every(self.every);
            return;
        }
        if self.detail.is_some() {
            return self.detail_key(k.code);
        }
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char(c @ '1'..='5') => self.switch(ORDER[c as usize - '1' as usize]),
            KeyCode::Tab => self.switch(self.beside(1)),
            KeyCode::BackTab => self.switch(self.beside(TABS.len() - 1)),
            KeyCode::Up | KeyCode::Char('k') => self.moved(-1),
            KeyCode::Down | KeyCode::Char('j') => self.moved(1),
            KeyCode::PageUp => self.moved(-20),
            KeyCode::PageDown => self.moved(20),
            KeyCode::Home => {
                self.moved(-1_000_000);
                self.pick = None; // back to the top of the list, whoever is there
            }
            KeyCode::End => self.moved(1_000_000),
            KeyCode::Char('/') if self.tab <= 2 => {
                if self.tab == 2 {
                    // a new path, not an edit of the last one; the old holders go with it
                    self.path.clear();
                    self.holders.clear();
                    self.looked = None;
                    self.file_view.clear();
                }
                self.typing = true;
            }
            KeyCode::Esc if self.tab <= 1 => {
                self.filter[self.tab].clear();
                self.refilter();
            }
            KeyCode::Enter if self.tab == 2 && self.path.is_empty() => {
                if let Some(m) = self.sel[2].selected().and_then(|i| self.mounts.get(i)) {
                    self.path = m.0.clone();
                    self.find();
                }
            }
            KeyCode::Enter if self.tab <= 2 => {
                if let Some(pid) = self.sel_pid() {
                    self.open(pid);
                }
            }
            KeyCode::Char('x') if self.tab <= 2 => self.ask_signal(libc::SIGTERM),
            KeyCode::Char('X') if self.tab <= 2 => self.ask_signal(libc::SIGKILL),
            code => match self.tab {
                0 => self.procs_key(code),
                1 => self.net_key_press(code),
                2 => self.files_key(code),
                4 => self.hist_key(code),
                _ => {}
            },
        }
    }

    /// The tab `by` places to the right in the header, wrapping around.
    fn beside(&self, by: usize) -> usize {
        let at = ORDER.iter().position(|&t| t == self.tab).unwrap_or(0);
        ORDER[(at + by) % ORDER.len()]
    }

    fn switch(&mut self, t: usize) {
        self.tab = t;
        match t {
            2 if self.path.is_empty() => {
                self.mounts = mounts();
                self.sel[2].select(Some(0).filter(|_| !self.mounts.is_empty()));
            }
            1 => {
                let keep = self.net_key();
                self.load_conns();
                self.rebuild(keep);
            }
            3 => {
                if let Some(s) = self.sampler.as_mut() {
                    (self.sys.sensors, self.sys.power) = s.all_sensors_now();
                }
                self.load_disks();
            }
            4 => {
                if self.live {
                    self.end = store::now();
                }
                self.load_hist();
            }
            _ => {}
        }
    }

    /// Pasted text goes in as one piece: typed out, a line break in it would be ⏎, and the rest commands.
    fn paste(&mut self, s: &str) {
        let s = s.chars().filter(|c| !c.is_control());
        if self.tab == 2 {
            self.path.extend(s);
        } else {
            self.filter[self.tab].extend(s);
            self.refilter();
        }
    }

    fn type_key(&mut self, code: KeyCode) {
        let tab = self.tab;
        let buf = if tab == 2 { &mut self.path } else { &mut self.filter[tab] };
        match code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.typing = false;
                return self.switch(self.beside(if code == KeyCode::Tab { 1 } else { TABS.len() - 1 }));
            }
            KeyCode::Esc => {
                self.typing = false;
                if tab != 2 {
                    buf.clear();
                }
            }
            KeyCode::Enter => {
                self.typing = false;
                if tab == 2 {
                    self.find();
                }
            }
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
        if tab != 2 {
            self.refilter();
        }
    }

    fn detail_key(&mut self, code: KeyCode) {
        let Some(o) = &mut self.detail else { return };
        let pid = o.pid;
        match code {
            KeyCode::Esc | KeyCode::Char('q') => self.detail = None,
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => {
                o.tab = (o.tab + SUB.len() - 1) % SUB.len();
                o.scroll = 0;
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                o.tab = (o.tab + 1) % SUB.len();
                o.scroll = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => o.scroll = o.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => o.scroll = o.scroll.saturating_add(1),
            KeyCode::PageUp => o.scroll = o.scroll.saturating_sub(20),
            KeyCode::PageDown => o.scroll = o.scroll.saturating_add(20),
            KeyCode::Home => o.scroll = 0,
            KeyCode::End => o.scroll = u16::MAX, // drawing stops it at the last page
            KeyCode::Char('x') => self.ask_signal_pid(pid, libc::SIGTERM),
            KeyCode::Char('X') => self.ask_signal_pid(pid, libc::SIGKILL),
            _ => {}
        }
        if self.detail.as_ref().is_some_and(|o| o.tab == 5) {
            self.load_conns();
        }
    }

    fn procs_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Left | KeyCode::Char('h') => self.sort = (self.sort + COLS.len() - 1) % COLS.len(),
            KeyCode::Right | KeyCode::Char('l') => self.sort = (self.sort + 1) % COLS.len(),
            KeyCode::Char('r') => self.rev = !self.rev,
            KeyCode::Char('t') => self.tree = !self.tree,
            KeyCode::Char('a') => self.kthreads = !self.kthreads,
            KeyCode::Char('s') => {
                if let Some(p) = self.proc_sel().and_then(|pid| self.procs.iter().find(|p| p.pid == pid)) {
                    let sig = if p.state == 'T' { libc::SIGCONT } else { libc::SIGSTOP };
                    self.ask_signal_pid(p.pid, sig);
                }
                return;
            }
            KeyCode::Char(c @ ('+' | '=' | '-')) => {
                // nice changes without a question, and until you pick one the top row is whoever is busiest
                // just now, so the first press only takes hold of it
                if self.pick.is_none() {
                    self.pick = self.proc_sel();
                    if let Some(p) = self.procs.iter().find(|p| Some(p.pid) == self.pick) {
                        self.say(Ok(format!("holding {} ({}): press {c} again to change its nice", p.name, p.pid)));
                    }
                    return;
                }
                if let Some(p) = self.proc_sel().and_then(|pid| self.procs.iter().find(|p| p.pid == pid)) {
                    let (pid, start, by) = (p.pid, p.start, if c == '-' { -1 } else { 1 });
                    self.start(false, move || renice(pid, start, by).map(|n| format!("{pid} now runs at nice {n}")));
                }
                return;
            }
            _ => return,
        }
        self.refilter();
    }

    fn net_key_press(&mut self, code: KeyCode) {
        if code != KeyCode::Char('d') {
            return;
        }
        match self.conn_sel() {
            // ss would report success and leave it bound, and cut off any connected one on the same address
            Some(c) if c.proto.starts_with("udp") && c.remote.port() == 0 => self.say(Err("this udp socket is not connected to anyone".into())),
            Some(c) => {
                let q = format!("disconnect {} {} → {} ({})?", c.proto, c.local, remote(&c), c.name);
                // the selected row shows which one when there is room only for the short form
                self.confirm = Some((q, "disconnect it?".into(), Action::Disconnect(c)));
            }
            None => self.say(Err("pick a socket, not the process line".into())),
        }
    }

    fn files_key(&mut self, code: KeyCode) {
        if code == KeyCode::Char('r') {
            self.find();
        }
    }

    fn hist_key(&mut self, code: KeyCode) {
        let n = self.hist_n.max(1);
        let span = SPANS[self.span].0;
        let (a, b) = self.bucket(self.cursor.min(n - 1));
        let end = if self.live { store::now() } else { self.end };
        let t = if self.cursor >= n - 1 { end } else { (a + b) / 2 };
        match code {
            KeyCode::Left | KeyCode::Char('h') => {
                self.cursor = self.cursor.saturating_sub(1);
                self.load_top();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.cursor = (self.cursor + 1).min(n - 1);
                self.load_top();
            }
            KeyCode::Char('[') => {
                self.span = self.span.saturating_sub(1);
                self.view_at(end, t);
            }
            KeyCode::Char(']') => {
                self.span = (self.span + 1).min(SPANS.len() - 1);
                self.view_at(end, t);
            }
            KeyCode::Char(',') => self.view_at(self.end - span / 2, t),
            KeyCode::Char('.') => self.view_at(self.end + span / 2, t),
            KeyCode::Enter => {
                self.span = self.span.saturating_sub(1);
                self.view_at(t + SPANS[self.span].0 / 2, t);
            }
            KeyCode::Char('n') => {
                self.cursor = usize::MAX;
                self.view_at(store::now(), store::now());
            }
            _ => {}
        }
    }

    // ---- actions ----------------------------------------------------------

    fn open(&mut self, pid: i32) {
        match detail(pid, &self.users) {
            Some(d) => {
                self.detail = Some(Open { pid, tab: 0, scroll: 0, d, gone: false });
                self.load_conns(); // the details header counts this process's sockets
            }
            None => self.say(Err(format!("{pid} is gone"))),
        }
    }

    fn ask_signal(&mut self, sig: i32) {
        if let Some(pid) = self.sel_pid() {
            self.ask_signal_pid(pid, sig);
        }
    }

    fn ask_signal_pid(&mut self, pid: i32, sig: i32) {
        // open details stay about the process they were opened on, even when its pid goes to another
        let p = self.procs.iter().find(|p| p.pid == pid && self.detail.as_ref().is_none_or(|o| o.d.start == p.start));
        let Some((name, start)) = p.map(|p| (p.name.as_str(), p.start)) else { return self.say(Err(format!("{pid} has exited"))) };
        // the short form says what the signal does, for narrow screens
        let (s, verb) = match sig {
            libc::SIGTERM => ("TERM", "end"),
            libc::SIGKILL => ("KILL", "kill"),
            libc::SIGSTOP => ("STOP", "pause"),
            _ => ("CONT", "resume"),
        };
        self.confirm = Some((format!("send SIG{s} to {name} ({pid})?"), format!("{verb} {name} ({pid})?"), Action::Signal(pid, start, sig)));
    }

    fn apply(&mut self, a: Action) {
        self.start(true, move || {
            let r = match a {
                Action::Signal(pid, start, sig) => signal(pid, start, sig).map(|()| format!("signal {sig} sent to {pid}")),
                Action::Disconnect(c) => disconnect(&c),
            };
            std::thread::sleep(Duration::from_millis(150)); // for the process or socket to be gone from the lists
            r
        });
    }

    /// Run an action on its own thread: it may ask for a password, and the screen lives on meanwhile.
    fn start(&mut self, shows: bool, f: impl FnOnce() -> Result<String, String> + Send + 'static) {
        if self.job.is_some() {
            return self.say(Err("the last action still waits for a password".into()));
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(f()));
        self.job = Some((rx, shows));
        self.finish(Duration::from_millis(400)); // most need no password and are done by then
    }

    /// Report the running action if it ends within `wait`.
    fn finish(&mut self, wait: Duration) {
        let Some((rx, shows)) = &self.job else { return };
        let r = match rx.recv_timeout(wait) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => return,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the action failed".into()),
        };
        if *shows {
            self.tick();
            if self.tab == 2 && !self.path.is_empty() && !self.typing {
                self.find();
            }
        }
        self.job = None;
        self.say(r);
    }

    fn find(&mut self) {
        let p = match self.path.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", std::env::var("HOME").unwrap_or_default()),
            _ => self.path.clone(),
        };
        // show the real path: ~, // and symlinks resolved, the way holders are reported
        if let Ok(c) = std::fs::canonicalize(&p) {
            self.path = c.display().to_string();
        }
        self.holders = match holders(Path::new(&p), &self.procs) {
            Ok(mut h) => {
                self.looked = Some(Ok(()));
                let rank = |k: &str| if k == "lock" { 0 } else if k.starts_with("fd") { 1 } else if k == "cwd" { 2 } else { 3 };
                h.sort_by(|a, b| (a.name.to_lowercase(), a.pid, rank(&a.kind), &a.what).cmp(&(b.name.to_lowercase(), b.pid, rank(&b.kind), &b.what)));
                h
            }
            Err(e) => {
                self.looked = Some(Err(e));
                Vec::new()
            }
        };
        let idx: Vec<usize> = (0..self.holders.len()).collect();
        self.file_view = group(&idx, |i| (self.holders[i].pid, self.holders[i].name.clone()), |i| self.holders[i].kind == "lock", true);
        self.sel[2].select(Some(0).filter(|_| !self.file_view.is_empty()));
    }

    // ---- drawing ----------------------------------------------------------

    fn draw(&mut self, f: &mut Frame) {
        self.small = f.area().width < MIN.0 || f.area().height < MIN.1;
        if self.small {
            too_small(f);
            return ground(f.buffer_mut());
        }
        let [head, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(f.area());
        self.draw_head(f, head.inner(Margin { horizontal: 1, vertical: 0 }));
        // details sit beside the list when there is room, over it when not
        let (main, side) = match self.detail {
            Some(_) if body.width >= 130 => {
                let [a, b] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(body.width * 2 / 5)]).areas(body);
                (a, Some(b))
            }
            Some(_) => (body, Some(body)),
            None => (body, None),
        };
        if side != Some(main) {
            match self.tab {
                0 => self.draw_procs(f, main),
                1 => self.draw_net(f, main),
                2 => self.draw_files(f, main),
                3 => self.draw_hw(f, main),
                _ => self.draw_hist(f, main),
            }
        }
        if let Some(s) = side {
            let at = self.draw_detail(f, s);
            if let Some(o) = &mut self.detail {
                o.scroll = at;
            }
        }
        let edge = Rect { x: body.x + 2, y: body.bottom().saturating_sub(1), width: body.width.saturating_sub(4), height: 1 };
        // key hints and prompts ride on the bottom border instead of taking a row
        let mut l = self.footer(edge.width as usize);
        if let Some(last) = l.spans.last_mut() {
            last.content = last.content.trim_end().to_string().into();
        }
        l.spans.insert(0, Span::raw(" "));
        l.spans.push(Span::raw(" "));
        // spans patch the border cell they land on; give the ones without a colour the normal one
        for s in &mut l.spans {
            s.style.fg = s.style.fg.or(Some(FG));
        }
        // the refresh interval sits at the right end of the border, like btop's, when the hints leave room
        let every = Line::from(vec![
            Span::raw(" "),
            Span::styled("<", bold().fg(YOU)),
            Span::styled(format!(" {}ms ", self.every.as_millis()), Style::new().fg(FG)),
            Span::styled(">", bold().fg(YOU)),
            Span::raw(" "),
        ]);
        if l.width() + every.width() < edge.width as usize {
            f.render_widget(every.right_aligned(), edge);
        }
        f.render_widget(l, edge);
        if self.help {
            self.draw_help(f, f.area());
        }
        ground(f.buffer_mut());
    }

    fn draw_head(&self, f: &mut Frame, area: Rect) {
        const SUP: [&str; 5] = ["¹", "²", "³", "⁴", "⁵"];
        let mut tabs = Vec::new();
        // short of room the other tabs keep only their numbers, the keys that reach them
        let short = ORDER.iter().map(|&n| TABS[n].len() + 3).sum::<usize>() > area.width as usize;
        for (i, &n) in ORDER.iter().enumerate() {
            let t = TABS[n];
            tabs.push(Span::styled(SUP[i], faded()));
            // the padding inside each tab is the only gap between tabs
            tabs.push(if n == self.tab {
                Span::styled(if no_color() { format!("[{t}]") } else { format!(" {t} ") }, bold().fg(YOU).bg(BAND))
            } else {
                Span::styled(if short { "  ".to_string() } else { format!(" {t} ") }, faded())
            });
        }
        f.render_widget(Line::from(tabs), area);
    }

    fn footer(&self, w: usize) -> Line<'static> {
        // the border's corners and the padding either side leave w - 2 for the text
        let room = w.saturating_sub(2);
        if let Some((q, short, _)) = &self.confirm {
            // short of room the answer keys shrink to "y/n", then the question to its short form, then
            // that gives up its end
            let mut k = keys(&[("y", "yes"), ("any other key", "no")]);
            if 2 + q.chars().count() + 3 + k.iter().map(Span::width).sum::<usize>() - 3 > room {
                k = vec![Span::styled("y", bold().fg(FG)), Span::styled("/n", faded())];
            }
            let qw = room.saturating_sub(2 + 3 + k.iter().map(Span::width).sum::<usize>());
            let q = if q.chars().count() <= qw { q.clone() } else if short.chars().count() <= qw { short.clone() } else { format!("{}?", clip(short.trim_end_matches('?'), qw.saturating_sub(1))) };
            let mut l = vec![Span::styled("▲ ", Style::new().fg(WARM)), Span::styled(q, bold()), Span::raw("   ")];
            l.extend(k);
            return Line::from(l);
        }
        if self.typing {
            let (label, buf) = if self.tab == 2 { ("path ", &self.path) } else { ("filter ", &self.filter[self.tab]) };
            // a long entry keeps its end, where the typing is, and gives up its start
            let buf = fit(buf, room.saturating_sub(label.len() + 1), None).0;
            let mut l = vec![Span::styled(label, faded()), Span::raw(buf), Span::styled("▏", Style::new().fg(YOU))];
            let hint = Span::styled("   ⏎ done  tab leave", faded());
            if l.iter().map(Span::width).sum::<usize>() + hint.width() <= room {
                l.push(hint);
            }
            return Line::from(l);
        }
        if !self.msg.is_empty() {
            let (g, c) = if self.err { ("✗ ", BAD) } else { ("● ", OK) };
            return Line::from(vec![Span::styled(g, Style::new().fg(c)), Span::raw(clip(&self.msg, room.saturating_sub(2)))]);
        }
        if self.job.is_some() {
            return Line::from(vec![Span::styled("◍ ", Style::new().fg(WARM)), Span::raw(clip("waiting for the password dialog", room.saturating_sub(2)))]);
        }
        let left_out = self.left_out.join(", ");
        let no_room = [("no room for", left_out.as_str())];
        let k: &[(&str, &str)] = if self.detail.is_some() {
            &[("←→", "section"), ("j/k", "scroll"), ("x", "term"), ("X", "kill"), ("esc", "close")]
        } else {
            match self.tab {
                0 => &[("⏎", "details"), ("x", "term"), ("←→", "sort"), ("t", "tree"), ("/", "filter")],
                1 => &[("⏎", "details"), ("d", "disconnect"), ("x", "kill owner"), ("/", "filter")],
                2 if self.path.is_empty() => &[("⏎", "check this mount"), ("/", "type a path")],
                2 => &[("/", "path"), ("⏎", "details"), ("x", "term"), ("r", "rescan")],
                3 if left_out.is_empty() => &[],
                3 => &no_room,
                _ => &[("←→", "cursor"), ("[ ]", "span"), ("⏎", "zoom in"), ("n", "now")],
            }
        };
        // short of room the gaps close up, then hints go from the end; "? all keys" stays, it lists them all
        let mut l = keys(k);
        l.extend(keys(&[("?", "all keys")]));
        let fits = |l: &[Span]| l.iter().map(Span::width).sum::<usize>() + 2 - l.last().map_or(0, |s| s.content.len() - s.content.trim_end().len()) <= w;
        if !fits(&l) {
            for s in &mut l {
                if let Some(t) = s.content.strip_suffix(' ') {
                    s.content = t.to_string().into();
                }
            }
        }
        while !fits(&l) && l.len() > 2 {
            l.drain(l.len() - 4..l.len() - 2);
        }
        Line::from(l)
    }

    fn draw_procs(&mut self, f: &mut Frame, area: Rect) {
        let running = self.procs.iter().filter(|p| p.state == 'R').count();
        let arrow = if self.desc() { "↓" } else { "↑" };
        // short of room the sort goes first (the header shows it too), then the running count
        let mut groups = vec![
            (0, vec![Span::raw(self.view.len().to_string()), Span::styled(if self.view.len() == 1 { " process" } else { " processes" }, faded())]),
            (3, vec![Span::raw(running.to_string()), Span::styled(" running", faded())]),
            (4, vec![Span::styled("sorted by ", faded()), Span::raw(format!("{} {arrow}", COLS[self.sort].to_lowercase()))]),
        ];
        if self.tree && self.filter[0].is_empty() {
            groups.push((2, vec![Span::styled("tree", faded())]));
        }
        if self.kthreads {
            groups.push((2, vec![Span::styled("+kernel threads", faded())]));
        }
        if !self.filter[0].is_empty() {
            groups.push((1, vec![Span::styled("matching ", faded()), Span::styled(self.filter[0].clone(), Style::new().fg(YOU))]));
        }
        let b = panel("procs", fit_title("procs", groups, area.width));
        let table = b.inner(area);
        f.render_widget(b, area);

        // columns drop by priority when narrow, so the name and its command line keep 24 cells; then
        // memory (or cpu, when sorted by memory) so the name still keeps 12. The sorted one stays.
        const W: [u16; 8] = [7, 8, 5, 6, 7, 8, 5, 6];
        let mut show = [true; 8];
        let last = if self.sort == 3 { 2 } else { 3 };
        for (drop, need) in [(7, 24), (5, 24), (4, 24), (1, 24), (6, 24), (last, 12)] {
            let fixed: u16 = 4 + W.iter().zip(show).filter(|(_, s)| *s).map(|(w, _)| w + 1).sum::<u16>();
            if table.width.saturating_sub(fixed) >= need {
                break;
            }
            if drop != self.sort {
                show[drop] = false;
            }
        }
        let header = Row::new(std::iter::once(Cell::from("")).chain(COLS.iter().enumerate().filter(|(i, _)| *i == 8 || show[*i]).map(|(i, c)| {
            let line = if i == self.sort { Line::styled(format!("{c}{arrow}"), bold()) } else { Line::styled(*c, faded()) };
            Cell::from(if NUMERIC.contains(&i) { line.right_aligned() } else { line })
        })));
        let total = self.sys.mem.1.max(1) as f64;
        let rows: Vec<Row> = self
            .view
            .iter()
            .map(|(i, pre)| {
                let p = &self.procs[*i];
                let io = p.io_r + p.io_w;
                let name = tier(rank(p.cpu as f64, CPU).max(rank(io, IO)).max(rank(p.gpu as f64, GPU)));
                let state = match p.state {
                    'R' => Span::raw("●"),
                    'D' => Span::styled("◍", Style::new().fg(WARM)),
                    'T' | 't' => Span::styled("‖", Style::new().fg(WARM)),
                    'Z' => Span::styled("z", Style::new().fg(BAD)),
                    _ => Span::raw(" "),
                };
                // another user's I/O is not known, which is not the same as none
                let io_cell = |v: f64| num(if p.hidden { vec![Span::styled("–", faded())] } else { nz(v > 0.0, bytes(v, heat(v, IO))) });
                let user = if p.uid == self.me { String::new() } else { self.user(p.uid).to_string() };
                let cells = [
                    Cell::from(Span::styled(p.pid.to_string(), faded())),
                    Cell::from(Span::styled(user, faded())),
                    num(nz(p.cpu as f64 >= 0.05, vec![Span::styled(format!("{:.1}", p.cpu), heat(p.cpu as f64, CPU))])),
                    num(bytes(p.rss as f64, heat(p.rss as f64 / total * 100.0, MEM))),
                    io_cell(p.io_r),
                    io_cell(p.io_w),
                    num(nz(p.gpu >= 0.5, vec![Span::styled(format!("{:.0}", p.gpu), heat(p.gpu as f64, GPU))])),
                    num(nz(p.vram > 0, bytes(p.vram as f64, heat(p.vram as f64, VRAM)))),
                ];
                let mut out = vec![Cell::from(state)];
                out.extend(cells.into_iter().zip(show).filter(|(_, s)| *s).map(|(c, _)| c));
                out.push(Cell::from(Line::from(vec![
                    Span::styled(pre.clone(), faded()),
                    Span::styled(p.label.clone(), name),
                    Span::styled(format!(" {}", p.args), faded()),
                ])));
                Row::new(out)
            })
            .collect();
        let w = std::iter::once(Constraint::Length(1))
            .chain(W.iter().zip(show).filter(|(_, s)| *s).map(|(w, _)| Constraint::Length(*w)))
            .chain([Constraint::Fill(1)]);
        f.render_stateful_widget(selectable(Table::new(rows, w).header(header)), table, &mut self.sel[0]);
    }

    fn draw_net(&mut self, f: &mut Frame, area: Rect) {
        let listening = self.conns.iter().filter(|c| c.state == "listen").count();
        let connected = self.conns.iter().filter(|c| c.state == "established").count();
        let mut groups = vec![
            (0, vec![Span::raw(self.conns.len().to_string()), Span::styled(" sockets", faded())]),
            (2, vec![Span::raw(listening.to_string()), Span::styled(" listening", faded())]),
            (3, vec![Span::raw(connected.to_string()), Span::styled(" connected", faded())]),
        ];
        if !self.filter[1].is_empty() {
            groups.push((1, vec![Span::styled("matching ", faded()), Span::styled(self.filter[1].clone(), Style::new().fg(YOU))]));
        }
        let b = panel("net", fit_title("net", groups, area.width));
        let inner = b.inner(area);
        f.render_widget(b, area);
        // traffic on top: it shows at a glance whether a disconnect stopped anything. Download grows
        // up and upload hangs down from the same middle line, each up to 3 rows: the list keeps the rest
        let gh = (inner.height / 10).clamp(1, 3);
        let [down, up, _, list] = Layout::vertical([Constraint::Length(gh), Constraint::Length(gh), Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        let s = &self.sys;
        tall_rate(f, down, "↓", &self.rings.rx, s.net.0, s.net_total.0, false);
        tall_rate(f, up, "↑", &self.rings.tx, s.net.1, s.net_total.1, true);
        let row_w = list.width.saturating_sub(2) as usize; // less the selection edge
        let lw = self.conns.iter().map(|c| ep(&c.local).len()).max().unwrap_or(0).min(46);
        let rw = self.conns.iter().map(|c| remote(c).len()).max().unwrap_or(0).min(46);
        let rows: Vec<Row> = self
            .conn_view
            .iter()
            .map(|e| match e {
                Entry::Owner { pid, name, n, flag, .. } => Row::new([owner_line(*pid, name, &format!("{n} socket{}", if *n == 1 { "" } else { "s" }), (*flag > 0).then(|| (format!("{flag} listening"), Style::new())), row_w)]),
                Entry::Item(i) => Row::new([Line::from(sock_line(&self.conns[*i], lw, rw, (row_w < 13 + lw + 2 + rw).then_some(row_w)))]),
            })
            .collect();
        if rows.is_empty() {
            f.render_widget(Line::styled("no sockets match", faded()), list);
            return;
        }
        f.render_stateful_widget(selectable(Table::new(rows, [Constraint::Fill(1)])), list, &mut self.sel[1]);
    }

    fn draw_files(&mut self, f: &mut Frame, area: Rect) {
        let owners = self.file_view.iter().filter(|e| matches!(e, Entry::Owner { pid, .. } if *pid > 0)).count();
        let locks = self.holders.iter().filter(|h| h.kind == "lock").count();
        let mut info = Vec::new();
        if !self.path.is_empty() {
            // the counts go first when short of room, then the path gives up its start to the lock warning
            let lock = (locks > 0).then(|| Span::styled(format!("▲ {locks} lock{}", if locks == 1 { "" } else { "s" }), Style::new().fg(WARM)));
            let room = (area.width as usize).saturating_sub(5 + 6 + lock.as_ref().map_or(0, |l| l.width() + 2));
            let mut groups = vec![
                (0, path(&fit(&self.path, room, None).0, Style::new())),
                (2, vec![Span::styled(format!("{owners} process{}, {} handle{}", if owners == 1 { "" } else { "es" }, self.holders.len(), if self.holders.len() == 1 { "" } else { "s" }), faded())]),
            ];
            groups.extend(lock.map(|l| (1, vec![l])));
            info = fit_title("files", groups, area.width);
        }
        let b = panel("files", info);
        let list = b.inner(area);
        f.render_widget(b, area);
        if self.path.is_empty() {
            // nothing asked yet: explain, and offer the mounted drives as ready answers
            let t = Text::from(vec![
                Line::styled("what is holding it?", bold()),
                Line::from(vec![
                    Span::styled("press ", faded()),
                    Span::styled("/", bold()),
                    Span::styled(" and type a file or folder, or pick a mount below. lorg lists every process that has it open, mapped, as its working directory, or locked, so you can end the one keeping a drive busy.", faded()),
                ]),
            ]);
            let t = Paragraph::new(t).wrap(Wrap { trim: true });
            let [txt, tbl] = Layout::vertical([Constraint::Length(t.line_count(list.width) as u16 + 1), Constraint::Min(0)]).areas(list);
            f.render_widget(t, txt);
            // the type, then the device, go when narrow, so the mount keeps 12 cells
            let n = if list.width >= 12 + 23 + 9 { 3 } else if list.width >= 12 + 23 { 2 } else { 1 };
            let header = Row::new(["MOUNT", "DEVICE", "TYPE"].into_iter().take(n).map(|h| Cell::from(Span::styled(h, faded()))));
            let rows: Vec<Row> = self.mounts.iter().map(|(m, d, t)| Row::new([Line::from(path(m, Style::new())), Line::styled(d.clone(), faded()), Line::styled(t.clone(), faded())].into_iter().take(n))).collect();
            let w = [Constraint::Fill(1), Constraint::Length(22), Constraint::Length(8)].into_iter().take(n);
            f.render_stateful_widget(selectable(Table::new(rows, w).header(header)), tbl, &mut self.sel[2]);
            return;
        }
        if self.holders.is_empty() {
            let l = match &self.looked {
                Some(Ok(())) => Line::styled("nothing holds it, as far as this user can see (sudo lorg sees everyone)", faded()),
                Some(Err(e)) => Line::from(vec![Span::styled("✗ ", Style::new().fg(BAD)), Span::raw(e.clone())]),
                None => Line::styled(if self.typing { "press ⏎ to see what holds it" } else { "not searched yet: press r" }, faded()),
            };
            f.render_widget(Paragraph::new(l).wrap(Wrap { trim: true }), list);
            return;
        }
        let sel = self.sel[2].selected();
        if self.marquee.0 != sel {
            self.marquee = (sel, Some(Instant::now()));
        }
        let ms = self.marquee.1.map_or(0, |t| t.elapsed().as_millis());
        let row_w = list.width.saturating_sub(2) as usize; // less the selection edge
        let mut moving = false;
        let rows: Vec<Row> = self
            .file_view
            .iter()
            .enumerate()
            .map(|(k, e)| {
                let (mut l, i) = match e {
                    Entry::Owner { pid, name, only: Some(i), .. } => {
                        let mut l = owner_line(*pid, name, "", None, row_w);
                        l.spans.push(Span::raw("   "));
                        (l, *i)
                    }
                    Entry::Owner { pid, name, n, flag, .. } => {
                        return Row::new([owner_line(*pid, name, &format!("{n} handles"), (*flag > 0).then(|| ("holds a lock".to_string(), Style::new().fg(WARM))), row_w)]);
                    }
                    Entry::Item(i) => (Line::from(vec![Span::raw("    ")]), *i),
                };
                let mut used = l.spans.iter().map(Span::width).sum::<usize>() + 8;
                // a lone handle beside its owner moves under it when the path would get under 16 cells
                let under = matches!(e, Entry::Owner { .. }) && row_w.saturating_sub(used) < 16;
                if under {
                    l.spans.pop();
                    used = 4 + 8;
                }
                let (spans, m) = holder_spans(&self.holders[i], &self.path, row_w.saturating_sub(used), (sel == Some(k)).then_some(ms));
                moving |= m;
                if under {
                    return Row::new([Text::from(vec![l, Line::from([vec![Span::raw("    ")], spans].concat())])]).height(2);
                }
                l.spans.extend(spans);
                Row::new([l])
            })
            .collect();
        self.animating |= moving;
        f.render_stateful_widget(selectable(Table::new(rows, [Constraint::Fill(1)])), list, &mut self.sel[2]);
    }

    // ---- hardware: a dashboard that fills the screen -----------------------

    fn draw_hw(&mut self, f: &mut Frame, area: Rect) {
        let s = &self.sys;
        let wide = area.width >= 150;
        let narrow = area.width < NARROW;
        let colw = if wide { area.width / 2 } else { area.width };
        // cpu on the left half, one panel per gpu stacked on the right half, as tall as the cpu; narrow,
        // the cpu only as a total and the gpus under it
        let cpuw = if s.gpus.is_empty() || narrow { colw } else { colw / 2 };
        let cores = (s.cores.len().max(1) as u16).div_ceil(core_cols(cpuw.saturating_sub(4))) + 2;
        let ng = s.gpus.len() as u16;
        let top_h = if narrow { 5 + ng * 5 } else { cores.max(ng * 5) }; // a card: border, state, memory, one graph row
        let disk_h = self.disk_lines(colw.saturating_sub(4)).len() as u16 + 2;
        let sens_h = self.sensor_lines(colw.saturating_sub(4)).len() as u16;
        let sens_h = if sens_h > 0 { sens_h + 2 } else { 0 };
        let mem_h = self.mem_lines(colw.saturating_sub(4), true).len() as u16 + 2;
        // the apu graph three rows tall; narrow, the battery's state takes a row of its own
        let pow_h = self.sys.power.bat.is_some() as u16 * (1 + narrow as u16) + self.sys.power.apu.is_some() as u16 * 3;
        let pow_h = if pow_h > 0 { pow_h + 2 } else { 0 };
        let net_h = 8; // three rows a direction
        // no room for the cpu, the cards, memory and the drives: a row for everything says more than two panels
        if area.height < if wide { top_h.max(mem_h + disk_h) } else { top_h + mem_h + disk_h } {
            self.left_out = self.hw_rows(f, area);
            return;
        }
        // under the cpu and the cards, or beside them when wide, the rest in order while they fit, network
        // last with up to three rows a direction
        let mut left = if wide { area.height } else { area.height - top_h };
        let mut left_out = Vec::new();
        let mut h = [mem_h, disk_h, sens_h, pow_h, 0];
        for (x, name) in h.iter_mut().zip(["memory", "storage", "sensors", "power"]) {
            if *x <= left {
                left -= *x;
            } else {
                *x = 0;
                left_out.push(name.to_string());
            }
        }
        if left >= 4 {
            h[4] = left.min(net_h);
            left -= h[4];
        } else {
            left_out.push("network".into());
        }
        let [top, mem, disk, sens, pow, net] = if wide {
            // a quarter of the spare to the power graph, the rest to memory
            let pow = if h[3] > 0 { left / 4 } else { 0 };
            h[3] += pow;
            h[0] += left - pow;
            let [l, r] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(area);
            let [m, d, e, g, n] = Layout::vertical(h.map(Constraint::Length)).areas(r);
            [l, m, d, e, g, n]
        } else {
            // leftover space goes back to the cpu and gpu graphs
            let [m, d, e, g, n] = h;
            Layout::vertical([top_h + left, m, d, e, g, n].map(Constraint::Length)).areas(area)
        };
        let (cpu, gpus) = if narrow {
            // the cpu keeps half of what the cards' minimum leaves, the cards share the other half
            let gx = top.height.saturating_sub(top_h) / 2 / ng.max(1);
            let r = Layout::vertical(std::iter::once(Constraint::Fill(1)).chain((0..ng).map(|_| Constraint::Length(5 + gx)))).split(top);
            (r[0], r[1..].to_vec())
        } else {
            let [cpu, gcol] = Layout::horizontal([Constraint::Length(cpuw), Constraint::Fill(1)]).areas(top);
            (cpu, Layout::vertical(vec![Constraint::Fill(1); s.gpus.len()]).split(gcol).to_vec())
        };
        self.cpu_panel(f, cpu, !narrow);
        for (i, r) in gpus.iter().enumerate() {
            self.gpu_card(f, *r, i);
        }
        for (r, draw) in [(mem, Self::mem_panel as fn(&Self, &mut Frame, Rect)), (disk, Self::disk_panel)] {
            if r.height > 0 {
                draw(self, f, r);
            }
        }
        if sens.height > 0 {
            let b = hw_panel("sensors", vec![]);
            let inner = b.inner(sens);
            f.render_widget(b, sens);
            f.render_widget(Paragraph::new(self.sensor_lines(inner.width)), inner);
        }
        if pow.height > 2 {
            self.power_panel(f, pow);
        }
        if net.height >= 4 {
            let b = hw_panel("network", vec![]);
            let inner = b.inner(net);
            f.render_widget(b, net);
            let [a, c] = Layout::vertical([Constraint::Length(inner.height.div_ceil(2)), Constraint::Fill(1)]).areas(inner);
            tall_rate(f, a, "↓", &self.rings.rx, s.net.0, s.net_total.0, false);
            tall_rate(f, c, "↑", &self.rings.tx, s.net.1, s.net_total.1, true);
        }
        self.left_out = left_out;
    }

    /// The fans, less a board's empty headers: past two, one that has not turned while we look is that.
    fn fans(&self) -> Vec<&Sensor> {
        let mut fans: Vec<&Sensor> = self.sys.sensors.iter().filter(|x| x.fan).collect();
        if fans.len() > 2 {
            fans.retain(|x| self.rings.fans.get(&fan_key(x)).is_some_and(|f| f.1));
        }
        fans
    }

    /// The whole machine a row at a time, for a small window or more cores than fit. The most needed come
    /// first, as a short window cuts the last ones; a taller one gives its spare rows to the cpu graph.
    /// Too short for a graph but wide, it has the cpu on its left half and the rest on the right. Returns what was cut.
    fn hw_rows(&self, f: &mut Frame, area: Rect) -> Vec<String> {
        let s = &self.sys;
        let model = self.sampler.as_ref().map(|x| x.model.as_str()).filter(|m| !m.is_empty()).unwrap_or("cpu");
        let name = clip(model, area.width.saturating_sub(6) as usize);
        let load = vec![Span::styled("load ", faded()), Span::raw(format!("{:.2}", s.load[0]))];
        let up = vec![Span::styled("up ", faded()), Span::raw(dur(s.uptime))];
        let mut info = fit_title(&name, vec![(0, load), (1, up)], area.width);
        if !fits(&name, &info, area.width) {
            info.clear();
        }
        let b = hw_panel(&name, info);
        let inner = b.inner(area);
        f.render_widget(b, area);
        let shown: Vec<&Disk> = self.disks.iter().filter(|d| d.space.is_some() || d.failing() || d.worn()).collect();
        let draw: Vec<(&str, f64)> = s.power.cpu.map(|w| ("cpu", w)).into_iter().chain(s.gpus.iter().filter_map(|g| Some((g.kind, s.gpu_watts(g)?)))).collect();
        let n = 3 + s.gpus.len() + shown.len() + !draw.is_empty() as usize + s.power.bat.is_some() as usize + (s.swap.0 > 0) as usize + !self.fans().is_empty() as usize;
        let two = inner.width >= 88 && (inner.height as usize) < n + 4;
        let width = if two { (inner.width - 2) / 2 } else { inner.width };

        // the controllers' names are the longest labels: "nvme0", "mmcblk0"
        let lw = self.disks.iter().map(|d| d.ctrl.len()).max().unwrap_or(0).clamp(5, 7) + 1; // 5 for "power"
        let label = |l: &str| Span::styled(format!("{l:<lw$.lw$}"), faded());
        let deg = |t: Option<f64>, max: f64| t.map_or(Span::raw(""), |t| Span::styled(format!("{t:.0}°C"), level(t / max)));
        // a gauge, its percentage and one more fact, in the same columns on every row
        // `mid` takes its room from the bar
        let gauge_mid = |l: &str, v: f64, near: f64, style: Style, mid: Vec<Span<'static>>, end: Span<'static>| {
            let mut r = vec![label(l)];
            r.extend(bar(v, (width as usize).saturating_sub(lw + 5 + 8 + mid.iter().map(Span::width).sum::<usize>()), style));
            r.push(Span::styled(format!("{:>5}", format!("{:.0}%", v * 100.0)), bold().patch(level(near))));
            r.extend(mid);
            r.push(Span::raw(" ".repeat(8usize.saturating_sub(end.width()))));
            r.push(end);
            Line::from(r)
        };
        let gauge = |l: &str, v: f64, near: f64, style: Style, end: Span<'static>| gauge_mid(l, v, near, style, vec![], end);
        let of = |(u, t): (u64, u64)| u as f64 / t.max(1) as f64;
        let cpu = s.cpu as f64 / 100.0;
        // the clock beside the load, unless that leaves too little of the bar to read
        let clock = s.ghz.filter(|_| width as usize >= lw + 5 + 8 + 9 + 6).map_or(vec![], |g| vec![Span::raw(format!("  {g:.1}")), Span::styled(" GHz", faded())]);
        let mut rows = vec![gauge_mid("cpu", cpu, cpu, Style::new(), clock, deg(s.cpu_temp(), 95.0)), gauge("ram", of(s.mem), of(s.mem), Style::new(), Span::raw(human(s.mem.0 as f64)))];
        for g in &s.gpus {
            rows.push(match g.busy {
                Some(b) => gauge(g.kind, b as f64 / 100.0, b as f64 / 100.0, Style::new(), deg(g.temp.map(f64::from), 95.0)),
                None => Line::from([vec![label(g.kind)], gpu_state(g.state)].concat()),
            });
        }
        for d in shown {
            let end = if d.failing() {
                Span::styled("failing", bold().fg(BAD))
            } else if d.worn() {
                Span::styled("▲ check", bold().fg(WARM))
            } else {
                deg(self.disk_temp(d), 80.0)
            };
            rows.push(match d.space {
                Some((u, free, _)) => gauge(&d.ctrl, of((u, u + free)), of((u, u + free)), Style::new(), end),
                None => Line::from(vec![label(&d.ctrl), end]),
            });
        }
        // narrow, "/s" goes: two rates of 1023.9K still fit a window 30 wide
        let rate = |v: f64| Span::raw(if area.width < 40 { format!("{:<8}", human(v)) } else { format!("{:<11}", format!("{}/s", human(v))) });
        rows.push(Line::from(vec![label("net"), Span::styled("↓ ", faded()), rate(s.net.0), Span::styled("↑ ", faded()), rate(s.net.1)]));
        if let Some(b) = &s.power.bat {
            let left = if b.status == "discharging" && b.watts > 0.0 { dur(b.now / b.watts * 3600.0) } else if s.power.ac == Some(true) { "on AC".into() } else { String::new() };
            rows.push(gauge("bat", b.pct / 100.0, 1.0 - b.pct / 100.0, grad(1.0 - b.pct / 100.0), Span::raw(left)));
        }
        if s.swap.0 > 0 {
            rows.push(gauge("swap", of(s.swap), of(s.swap), Style::new(), Span::raw(human(s.swap.0 as f64))));
        }
        if !draw.is_empty() {
            let mut l = vec![label("power")];
            for (i, (kind, w)) in draw.into_iter().enumerate() {
                let v = [vec![Span::styled(format!("{}{kind} ", if i > 0 { "  " } else { "" }), faded())], watts(w)].concat();
                if l.iter().chain(&v).map(Span::width).sum::<usize>() <= width as usize {
                    l.extend(v);
                }
            }
            rows.push(Line::from(l));
        }
        let fans: Vec<String> = self.fans().iter().map(|x| format!("{:.0}", x.value)).collect();
        if !fans.is_empty() {
            rows.push(Line::from(vec![label("fans"), Span::raw(fans.join("  ")), Span::styled(" rpm", faded())]));
        }
        let h = inner.height as usize;
        let cut = rows.iter().skip(if two { 2 * h } else { h }).map(|r| r.spans[0].content.trim().to_string()).collect();
        if two {
            // what the right half cannot hold goes under the cpu
            let right = rows.split_off((rows.len() - 1).saturating_sub(h) + 1);
            f.render_widget(Paragraph::new(right), Rect { x: inner.right() - width, width, ..inner });
        }
        let spare = inner.height.saturating_sub(rows.len() as u16);
        if spare > 0 {
            rows.splice(1..1, graph(&self.rings.cpu, 1.0, width, spare, grad));
        }
        f.render_widget(Paragraph::new(rows), Rect { width, ..inner });
        cut
    }

    /// The platform profile and the supply in the title, the battery as a gauge with its time and wear,
    /// then what the cpu package draws over time.
    fn power_panel(&self, f: &mut Frame, area: Rect) {
        let p = &self.sys.power;
        let mut info = Vec::new();
        if let Some(pr) = &p.profile {
            info.push(Span::raw(pr.clone()));
        }
        if let Some(ac) = p.ac {
            info.push(Span::styled(if ac { "  on AC" } else { "  on battery" }, faded()));
            if !fits("power", &info, area.width) {
                info.pop();
            }
        }
        let b = hw_panel("power", info);
        let mut inner = b.inner(area);
        f.render_widget(b, area);
        let w = inner.width as usize;
        let narrow = area.width < NARROW;
        let lab = if narrow { 8 } else { 10 };
        if let Some(bt) = &p.bat {
            let to = |wh: f64| dur(wh.max(0.0) / bt.watts * 3600.0);
            let state = match bt.status.as_str() {
                "discharging" if bt.watts > 0.0 => format!("{} left at {:.1} W", to(bt.now), bt.watts),
                "charging" if bt.watts > 0.0 => format!("charging at {:.0} W, {} to {:.0}%", bt.watts, to(bt.full * bt.limit / 100.0 - bt.now), bt.limit),
                "not charging" if bt.limit < 100.0 => format!("held at {:.0}%", bt.limit),
                s => s.to_string(),
            };
            // narrow, the state and wear move to a row of their own under the gauge
            let pct = Span::raw(format!("{:>5}", format!("{:.0}%", bt.pct)));
            let mut v = vec![Span::raw(if narrow { state } else { format!("  {state}") })];
            if bt.design > 0.0 {
                // wear: what a full charge holds now against new; first to go when short of room
                let wear = Span::styled(format!("   holds {:.0}% of new", bt.full / bt.design * 100.0), faded());
                if v.iter().map(Span::width).sum::<usize>() + wear.width() + if narrow { 0 } else { 20 + pct.width() } <= w {
                    v.push(wear);
                }
            }
            let frac = bt.pct / 100.0;
            let mut l = vec![Span::styled(format!("{:<lab$}", "battery"), faded())];
            let rest_w = if narrow { pct.width() } else { pct.width() + v.iter().map(Span::width).sum::<usize>() };
            l.extend(bar(frac, w.saturating_sub(lab + rest_w), grad(1.0 - frac)));
            l.push(pct);
            let mut rows = vec![Line::from(l)];
            if narrow {
                rows.push(Line::from(v));
            } else {
                rows[0].spans.extend(v);
            }
            let [r, rest] = Layout::vertical([Constraint::Length(rows.len() as u16), Constraint::Fill(1)]).areas(inner);
            f.render_widget(Text::from(rows), r);
            inner = rest;
        }
        if let (Some(a), true) = (p.apu, inner.height > 0) {
            // the scale grows with the peak but starts at the chip's 45 W, so idle reads low
            let peak = self.rings.apu.iter().fold(45.0, |m: f64, &x| m.max(x));
            let lab = if narrow { 5 } else { 10 };
            let [gut, g] = Layout::horizontal([Constraint::Length(lab as u16 + 9), Constraint::Fill(1)]).areas(inner);
            let top = self.rings.apu.iter().fold(0.0, |m: f64, &x| m.max(x));
            f.render_widget(
                Text::from(vec![
                    Line::from(vec![Span::styled(format!("{:<lab$}", "apu"), faded()), Span::styled(format!("{:>8}", format!("{a:.1} W")), bold().patch(level(a / peak)))]),
                    Line::styled(format!("{:<lab$}{:>8}", "peak", format!("{top:.1} W")), faded()),
                ]),
                gut,
            );
            f.render_widget(Paragraph::new(graph(&self.rings.apu, peak, g.width, g.height, grad)), g);
        }
    }

    /// The load, uptime and total over a 0–100% graph, then a row per core when `per_core`.
    fn cpu_panel(&self, f: &mut Frame, area: Rect, per_core: bool) {
        let s = &self.sys;
        // short of room the clock goes first, then the model, then the watts; narrow, with no rows per core,
        // the clock outlasts both
        let clock = if per_core { 4 } else { 1 };
        let mut info = vec![(3, vec![Span::raw(self.sampler.as_ref().map_or(String::new(), |x| x.model.clone()))])];
        info.extend(s.ghz.map(|g| (clock, vec![Span::raw(format!("{g:.1}")), Span::styled(" GHz", faded())])));
        info.extend(s.cpu_temp().map(|t| (0, vec![Span::styled(format!("{t:.0}°C"), level(t / 95.0))])));
        info.extend(s.power.cpu.map(|w| (2, watts(w))));
        let b = hw_panel("cpu", fit_title("cpu", info, area.width));
        let inner = b.inner(area);
        f.render_widget(b, area);
        let n = s.cores.len().max(1);
        let cols = core_cols(inner.width) as usize;
        let rows = if per_core { n.div_ceil(cols) as u16 } else { 0 };
        // a tall panel gives each core up to three rows of history, keeping half or more for the total
        let k = (inner.height / 2 / rows.max(1)).clamp(1, 3);
        let total_h = inner.height.saturating_sub(rows * k);
        let [top, grid] = Layout::vertical([Constraint::Length(total_h.min(inner.height)), Constraint::Fill(1)]).areas(inner);
        let pct = Span::styled(format!("{:.0}%", s.cpu), bold().patch(level(s.cpu as f64 / 100.0)));
        if top.height == 1 {
            let mut l = vec![Span::styled("total ", faded())];
            l.extend(graph(&self.rings.cpu, 1.0, top.width.saturating_sub(11), 1, grad).remove(0).spans);
            l.push(Span::raw(format!("{:>5}", pct.content)).style(pct.style));
            f.render_widget(Line::from(l), top);
        } else if top.height > 0 {
            // load and uptime, the total at the right edge over the per-core values, then the graph
            // across the full width; always 0-100 %, so height and colour bands read the same at any load
            let [head, g] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(top);
            let mut l = vec![Span::styled("load ", faded()), Span::raw(format!("{:.2} {:.2} {:.2}", s.load[0], s.load[1], s.load[2]))];
            let up = [Span::styled("  up ", faded()), Span::raw(dur(s.uptime))];
            let width = |l: &[Span]| l.iter().map(Span::width).sum::<usize>() + pct.width();
            if width(&l) + up.iter().map(Span::width).sum::<usize>() + 2 <= head.width as usize {
                l.extend(up);
            }
            l.push(Span::raw(" ".repeat((head.width as usize).saturating_sub(width(&l)))));
            l.push(pct);
            f.render_widget(Line::from(l), head);
            f.render_widget(Paragraph::new(graph(&self.rings.cpu, 1.0, g.width, g.height, grad)), g);
        }
        let colrects = Layout::horizontal(vec![Constraint::Fill(1); cols]).spacing(2).split(grid);
        for (c, r) in colrects.iter().enumerate() {
            let mut lines = Vec::new();
            for i in (c * rows as usize)..((c + 1) * rows as usize).min(s.cores.len()) {
                let v = s.cores[i] as f64 / 100.0;
                let g = self.rings.cores.get(i).map(|q| graph(q, 1.0, r.width.saturating_sub(9), k, grad));
                // name and load on the bottom row, where the graph starts, so a low load sits beside its name
                for j in 0..k as usize {
                    let base = j + 1 == k as usize;
                    let id = s.core_ids.get(i).unwrap_or(&i);
                    let mut l = vec![Span::styled(if base { format!("C{id:<3}") } else { " ".repeat(4) }, faded())];
                    if let Some(row) = g.as_ref().and_then(|g| g.get(j)) {
                        l.extend(row.spans.iter().cloned());
                    }
                    l.push(if base { Span::styled(format!("{:>4.0}%", v * 100.0), level(v)) } else { Span::raw(" ".repeat(5)) });
                    lines.push(Line::from(l));
                }
            }
            f.render_widget(Paragraph::new(lines), *r);
        }
    }

    /// One card: kind and name in the title, then state, temperature, watts and load, then its memory, then a
    /// 0–100% load graph in the rest. The rows stay, blank, while it is asleep or idle, so nothing jumps.
    fn gpu_card(&self, f: &mut Frame, area: Rect, i: usize) {
        let g = &self.sys.gpus[i];
        // "GeForce RTX 3060 Mobile / Max-Q": short of room the variants after " / " go, then the last word,
        // then the name; the kind alone still says which card it is
        let room = (area.width as usize).saturating_sub(g.kind.len() + 6);
        let base = g.name.split(" / ").next().unwrap_or(&g.name);
        let name = [g.name.as_str(), base, base.rsplit_once(' ').map_or("", |x| x.0)].into_iter().find(|n| n.chars().count() <= room).unwrap_or("");
        let b = hw_panel(g.kind, if name.is_empty() { vec![] } else { vec![Span::raw(name.to_string())] });
        let inner = b.inner(area);
        f.render_widget(b, area);
        let w = inner.width as usize;
        let mut l = gpu_state(g.state);
        if let Some(t) = g.temp {
            l.push(Span::styled(format!("  {t:.0}°C"), level(t as f64 / 95.0)));
        }
        if let Some(p) = self.sys.gpu_watts(g) {
            let v = [vec![Span::raw("  ")], watts(p)].concat();
            // the load at the right edge keeps its room: two of air and "100%"
            if l.iter().chain(&v).map(Span::width).sum::<usize>() + 6 <= w {
                l.extend(v);
            }
        }
        if let Some(b) = g.busy {
            let pct = format!("{b:.0}%");
            let used = l.iter().map(Span::width).sum::<usize>() + pct.len();
            if used + 2 <= w {
                l.push(Span::raw(" ".repeat(w - used)));
                l.push(Span::styled(pct, bold().patch(level(b as f64 / 100.0))));
            }
        }
        let mut lines = vec![Line::from(l)];
        if let Some((u, t)) = g.vram.filter(|&v| v != (0, 0)) {
            // used is padded to its widest ("1023.9M") so the gauge keeps its length as it ticks
            let mut v = vec![Span::raw(" ".repeat(8usize.saturating_sub(human(u as f64).len())))];
            v.extend(bytes(u as f64, Style::new()));
            if w >= 5 + 10 + 18 {
                // the total goes when it would leave the gauge under 10 cells
                v.push(Span::styled(" of ", faded()));
                if t > 0 {
                    v.extend(bytes(t as f64, faded()));
                } else {
                    v.push(Span::styled("–", faded())); // size not learned yet
                }
            }
            let mut l = vec![Span::styled("vram ", faded())];
            l.extend(bar(u as f64 / t.max(1) as f64, w.saturating_sub(5 + v.iter().map(Span::width).sum::<usize>()), Style::new()));
            l.extend(v);
            lines.push(Line::from(l));
        }
        let [txt, ga] = Layout::vertical([Constraint::Length(lines.len() as u16), Constraint::Fill(1)]).areas(inner);
        f.render_widget(Paragraph::new(lines), txt);
        if let Some(q) = self.rings.gpu.get(i).filter(|_| ga.height > 0) {
            f.render_widget(Paragraph::new(graph(q, 1.0, ga.width, ga.height, grad)), ga);
        }
    }

    /// A bar split by what holds the memory, its key in the title, then used of total and a 0–100% history.
    fn mem_panel(&self, f: &mut Frame, area: Rect) {
        let s = &self.sys;
        let mut info = vec![Span::styled("used ", Style::new().fg(YOU)), Span::styled("shared ", Style::new().fg(WARM)), Span::styled("cache", Style::new().fg(FG))];
        let key = info.len();
        for (i, t) in s.sensors.iter().filter(|x| chip_name(&x.chip) == "memory").enumerate() {
            info.push(Span::styled(if i == 0 { "   dimm " } else { " " }, faded()));
            info.push(Span::styled(format!("{:.0}°C", t.value), level(t.value / t.crit.unwrap_or(85.0))));
        }
        if !fits("memory", &info, area.width) {
            info.truncate(key); // the dimm temperatures go before the key to the colours
        }
        let b = hw_panel("memory", info);
        let inner = b.inner(area);
        f.render_widget(b, area);
        if inner.height <= 2 {
            f.render_widget(Paragraph::new(self.mem_lines(inner.width, true)), inner);
            return;
        }
        // with room: the bars across the width, then their parts over time piled up in the same colours
        let [bars, g] = Layout::vertical([Constraint::Length(2), Constraint::Fill(1)]).areas(inner);
        f.render_widget(Paragraph::new(self.mem_lines(inner.width, false)), bars);
        f.render_widget(Paragraph::new(stacked(&self.rings.mem_parts.iter().copied().collect::<Vec<_>>(), g.width as usize, g.height as usize, [YOU, WARM, FG])), g);
    }

    /// The ram and swap rows; `side` puts a 0–100% history in their last third.
    fn mem_lines(&self, w: u16, side: bool) -> Vec<Line<'static>> {
        let s = &self.sys;
        let body = w as usize;
        let narrow = w + 4 < NARROW;
        let side = side && !narrow;
        let lab = if narrow { 5 } else { 10 };
        let lw = if side { body.saturating_sub(3) * 2 / 3 } else { body }; // the bar is the point; the history is a glance
        let rw = body.saturating_sub(3 + lw);
        let mut lines = Vec::new();
        let rows = [("ram", s.mem, &self.rings.mem), ("swap", s.swap, &self.rings.swap)];
        let text = |(u, t): (u64, u64)| [bytes(u as f64, Style::new()), vec![Span::styled(" of ", faded())], bytes(t as f64, faded())].concat();
        // both bars end where the wider "used of total" starts, so they keep one length
        let vw = rows.iter().map(|r| text(r.1).iter().map(Span::width).sum::<usize>()).max().unwrap_or(0) + 1;
        for (label, (u, t), q) in rows {
            let v = text((u, t));
            let pad = vw - v.iter().map(Span::width).sum::<usize>();
            let bw = lw.saturating_sub(lab + vw);
            // programs, then shared (tmpfs and graphics buffers: counted as cache but never given back),
            // then the cache the kernel gives back on demand; ends rounded from running totals so the
            // parts always add up to the whole
            let parts = if label == "ram" { [(u.saturating_sub(s.shared), YOU), (s.shared, WARM), (s.cached.saturating_sub(s.shared), FG)] } else { [(u, YOU), (0, WARM), (0, FG)] };
            let mut l = vec![Span::styled(format!("{label:<lab$}"), faded())];
            let (mut sum, mut end) = (0, 0);
            for (b, c) in parts {
                sum += b;
                let e = ((sum.min(t) as f64 / t.max(1) as f64 * bw as f64).round() as usize).max(end);
                l.push(Span::styled("━".repeat(e - end), Style::new().fg(c)));
                end = e;
            }
            l.push(Span::styled("─".repeat(bw - end), Style::new().fg(TRACK)));
            l.push(Span::raw(" ".repeat(pad)));
            l.extend(v);
            if side {
                l.push(Span::raw("   "));
                l.extend(graph(q, 1.0, rw as u16, 1, grad).remove(0).spans);
            }
            lines.push(Line::from(l));
        }
        lines
    }

    /// °C from the NVMe sensor, else what udisks last read from the drive.
    fn disk_temp(&self, d: &Disk) -> Option<f64> {
        let live = self.sys.sensors.iter().find(|s| s.chip == d.ctrl && s.label == "Composite").map(|s| s.value);
        live.or_else(|| d.a.get("temperature").map(|&k| k as f64 - 273.0).filter(|&t| t > 0.0))
    }

    fn disk_panel(&self, f: &mut Frame, area: Rect) {
        let b = hw_panel("storage", vec![]);
        let inner = b.inner(area);
        f.render_widget(b, area);
        f.render_widget(Paragraph::new(self.disk_lines(inner.width)), inner);
    }

    /// Each drive as a block `w` wide: a header with the verdict and temperature at the right edge, a
    /// space gauge, read and write graphs mirrored like network, then lifetime counters as label/value
    /// cells. Every fact sits in the same place for every drive, so they compare at a glance.
    fn disk_lines(&self, w: u16) -> Vec<Line<'static>> {
        let w = w as usize;
        if self.disks.is_empty() {
            return vec![Line::styled(if self.disks_in { "no drives found" } else { "asking udisks about the drives" }, faded())];
        }
        let k = |c: u64| c as f64 - 273.0;
        let narrow = w + 4 < NARROW as usize;
        let lab = if narrow { 6 } else { 10 };
        let mut lines = Vec::new();
        // a drive with nothing mounted shows only when its health needs a look
        let shown = self.disks.iter().filter(|d| d.space.is_some() || d.failing() || d.get("media_errors") > 0);
        for (n, d) in shown.enumerate() {
            if n > 0 {
                lines.push(Line::raw(""));
            }
            // header: name on the left, verdict and temperature on the right
            let left = vec![Span::styled(d.model.replace('_', " "), bold()), Span::styled(format!("  {}", d.ctrl), faded())];
            let mut right = vec![if d.a.is_empty() {
                Span::styled("no health data", faded())
            } else if d.failing() {
                Span::styled(format!("✗ {}", d.warnings.join(", ")), bold().fg(BAD))
            } else if d.worn() {
                Span::styled("▲ check: worn, spare low or media errors", bold().fg(WARM))
            } else {
                Span::styled("● healthy", Style::new().fg(OK))
            }];
            if let Some(t) = self.disk_temp(d) {
                let rated = Some(k(d.get("wctemp"))).filter(|&w| w > 0.0);
                right.push(Span::styled(format!("   {t:.0}°C"), bold().patch(level(t / rated.unwrap_or(80.0)))));
                right.extend(rated.map(|w| Span::styled(format!(" max {w:.0}°C"), faded())));
            }
            let width = |r: &[Span]| left.iter().chain(r).map(Span::width).sum::<usize>();
            if width(&right) + 2 > w && right.len() == 3 {
                right.pop(); // short of room: the rated maximum goes first
            }
            let left = if width(&right) + 2 > w {
                vec![Span::styled(d.ctrl.clone(), bold())] // then the model, the controller still names it
            } else {
                left
            };
            let used_w = left.iter().chain(&right).map(Span::width).sum::<usize>();
            let mut l = left;
            l.push(Span::raw(" ".repeat(w.saturating_sub(used_w).max(2))));
            l.extend(right);
            lines.push(Line::from(l));

            // space on what is mounted from it, like vram
            let mut l = vec![Span::styled(format!("{:<lab$}", "used"), faded())];
            match d.space {
                Some((u, free, size)) => {
                    let mut v = vec![Span::raw(" ".repeat(8usize.saturating_sub(human(u as f64).len())))];
                    v.extend(bytes(u as f64, Style::new()));
                    if w >= lab + 10 + 18 {
                        // the size goes when it would leave the gauge under 10 cells, like vram
                        v.push(Span::styled(" of ", faded()));
                        v.extend(bytes(size as f64, faded()));
                    }
                    l.extend(bar(u as f64 / (u + free).max(1) as f64, w.saturating_sub(lab + v.iter().map(Span::width).sum::<usize>()), Style::new()));
                    l.extend(v);
                }
                None => l.push(Span::styled("not mounted", faded())),
            }
            lines.push(Line::from(l));

            // read rising and write hanging from one middle line, shaded by height like network
            let (r, wr) = self.sys.disks.iter().filter(|x| d.blocks.contains(&x.0)).fold((0.0, 0.0), |a, x| (a.0 + x.1, a.1 + x.2));
            let q = d.blocks.first().and_then(|b| self.rings.disk.get(b));
            for (i, (name, rate)) in [("read", r), ("write", wr)].into_iter().enumerate() {
                let mut l = vec![Span::styled(format!("{name:<lab$}"), faded()), Span::styled(format!("{:>8} ", format!("{}/s", human(rate))), bold().patch(heat(rate, IO)))];
                if let Some(q) = q {
                    let peak = q[i].iter().fold(1024.0 * 1024.0, |a: f64, &b| a.max(b));
                    let v: Vec<f64> = q[i].iter().map(|x| x / peak).collect();
                    let gw = w.saturating_sub(l.iter().map(Span::width).sum());
                    let paint = |x: f64| grad(if i == 1 { 0.9 - x * 0.4 } else { 0.1 + x * 0.4 });
                    let g = if i == 1 { braille_down(&v, gw, 1, paint) } else { braille(&v, gw, 1, paint) };
                    l.extend(g.into_iter().flat_map(|x| x.spans));
                }
                lines.push(Line::from(l));
            }

            if d.a.is_empty() {
                continue;
            }
            // lifetime: label/value cells, as many per row as fit
            let hours = d.hours.map_or("–".to_string(), thousands);
            let size = |b: u64| human(b as f64);
            // SATA drives keep only these two
            let sata = [("hours on", hours.clone(), Style::new()), ("bad sectors", thousands(d.get("media_errors")), if d.worn() { Style::new().fg(WARM) } else { Style::new() })];
            let nvme = || [
                ("read total", size(d.get("total_data_read")), Style::new()),
                ("written total", size(d.get("total_data_written")), Style::new()),
                ("hours on", hours, Style::new()),
                ("power cycles", thousands(d.get("power_cycles")), Style::new()),
                ("unsafe shutdowns", thousands(d.get("unsafe_shutdowns")), Style::new()),
                // the lifetime count climbs with harmless rejections (Samsung 970s refuse some of the
                // kernel's Identify commands at every start), so show only what came after boot
                match self.err_base.get(&d.id) {
                    Some(&b) => {
                        let new = d.get("num_err_log_entries").saturating_sub(b);
                        ("errors this boot", format!("+{}", thousands(new)), if new > 0 { Style::new().fg(WARM) } else { Style::new() })
                    }
                    None => ("error log", thousands(d.get("num_err_log_entries")), Style::new()),
                },
            ];
            // one to a row they would outgrow the panel: the health verdict above already sums them up
            let cells = if d.a.contains_key("total_data_read") { nvme().to_vec() } else { sata.to_vec() };
            let rows = cell_rows(&cells, w);
            if rows.len() < cells.len() {
                lines.extend(rows);
            }
        }
        if lines.is_empty() {
            lines.push(Line::styled("nothing is mounted from the drives here", faded()));
        }
        lines
    }

    /// Temperatures in a grid, cpu last so it sits beside the fans; the fans stacked in one column to
    /// the right with a gauge each, like vram, or in full-width rows under the grid when short of room.
    fn sensor_lines(&self, w: u16) -> Vec<Line<'static>> {
        let s = &self.sys;
        let w = w as usize;
        let mut temps: Vec<&Sensor> = s.sensors.iter().filter(|x| !x.fan && !x.chip.starts_with("nvme") && x.chip != "amdgpu" && chip_name(&x.chip) != "memory").collect();
        temps.sort_by_key(|x| chip_name(&x.chip) == "cpu");
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let temps: Vec<(String, &Sensor)> = temps
            .iter()
            .map(|x| {
                let twins = temps.iter().filter(|y| chip_name(&y.chip) == chip_name(&x.chip)).count();
                let nth = seen.entry(chip_name(&x.chip)).and_modify(|n| *n += 1).or_insert(1);
                let label = if !x.label.starts_with("temp") { format!("{} {}", chip_name(&x.chip), x.label.replace("Package id", "pkg")) } else if twins > 1 { format!("{} {nth}", chip_name(&x.chip)) } else { chip_name(&x.chip).to_string() };
                (label, *x)
            })
            .collect();
        let fans = self.fans();
        let (t, n) = (temps.len(), fans.len());
        // narrow, two columns of air, then "55°" without the C when two cells would not fit side by side
        let compact = w + 4 < NARROW as usize;
        let lw = temps.iter().map(|x| x.0.chars().count()).max().unwrap_or(0).min(12) + !compact as usize;
        let (vw, gap) = if !compact { (6, 3) } else if w + 2 >= 2 * (lw + 5 + 1 + 2) { (5, 2) } else { (4, 2) };
        let tw = lw + vw + 1 + gap; // label, " 55°C" or " 55°", the warning mark, the air
        let fl = fans.iter().map(|x| x.label.len()).max().unwrap_or(0) + 1;
        let fan_min = fl + 6 + 9; // label, a 6-cell gauge, " 2800 rpm"
        // fans beside the grid when that is shorter than the grid with the fans under it
        let stack_c = ((w + gap) / tw).clamp(1, t.max(1));
        let side_c = if n > 0 && t > 0 && w >= fan_min + tw { t.div_ceil(n).min((w - fan_min) / tw) } else { 0 };
        let side = side_c > 0 && n.max(t.div_ceil(side_c)) < t.div_ceil(stack_c) + n;
        let c = if side { side_c } else { stack_c };
        let mut lines: Vec<Vec<Span<'static>>> = temps
            .chunks(c)
            .map(|row| {
                let mut l = Vec::new();
                for (label, x) in row {
                    let frac = x.value / x.crit.unwrap_or(100.0);
                    let mark = if frac >= 0.75 { "▲" } else { " " };
                    l.push(Span::styled(format!("{label:<lw$.lw$}"), faded()));
                    let v = if vw == 4 { format!("{:>4}", format!("{:.0}°", x.value)) } else { format!("{:>w$}", format!("{:.0}°C", x.value), w = vw) };
                    l.push(Span::styled(format!("{v}{mark}"), level(frac)));
                    l.push(Span::raw(" ".repeat(gap)));
                }
                l.push(Span::raw(" ".repeat((c - row.len()) * tw)));
                l
            })
            .collect();
        let fw = if side { w - c * tw } else { w };
        let at = if side { 0 } else { lines.len() };
        for (i, x) in fans.iter().enumerate() {
            let v = if x.value > 0.0 { format!("{:.0} rpm", x.value) } else { "stopped".into() };
            let mut l = vec![Span::styled(format!("{:<fl$}", x.label.replace('_', " ")), faded())];
            l.extend(bar(x.value / self.rings.fans.get(&fan_key(x)).map_or_else(|| fan_top(&x.label), |f| f.0), fw.saturating_sub(fl + 9), Style::new()));
            l.push(Span::raw(format!("{v:>9}")));
            match lines.get_mut(at + i) {
                Some(row) => row.extend(l),
                None => lines.push(if side { [vec![Span::raw(" ".repeat(c * tw))], l].concat() } else { l }),
            }
        }
        lines.into_iter().map(Line::from).collect()
    }

    fn draw_hist(&mut self, f: &mut Frame, area: Rect) {
        // the programs under the chart, or beside it where a wide window is too short for both
        let [upper, lower] = if area.height < 16 && area.width >= 120 {
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(60)]).areas(area)
        } else {
            Layout::vertical([Constraint::Percentage(62), Constraint::Fill(1)]).areas(area)
        };
        let n = (upper.width.saturating_sub(GUTTER + 2) as usize).max(10);
        if n != self.hist_n {
            // resized: stay on the time under the cursor, not on its column, unless that is the newest
            let t = (self.hist_n > 0 && self.cursor < self.hist_n - 1).then(|| self.bucket(self.cursor)).map(|(a, b)| (a + b) / 2);
            let span = SPANS[self.span].0;
            self.hist_n = n;
            self.cursor = t.map_or(usize::MAX, |t| ((t - (self.end - span)) * n as i64 / span).clamp(0, n as i64 - 1) as usize);
            self.load_hist();
        }
        if let Some(e) = &self.hist_err {
            let p = store::path().display().to_string();
            let e = if e.contains(&p) { e.clone() } else { format!("{p}: {e}") };
            let broken = e.contains("not a database") || e.contains("malformed");
            let mut t = vec![Line::styled("the history cannot be read", bold()), Line::default(), Line::styled(e, faded())];
            if broken {
                t.push(Line::styled("to start a new one, move that file away and run: sudo systemctl restart lorg-record", faded()));
            }
            f.render_widget(Paragraph::new(t).centered().wrap(Wrap { trim: true }), center(area, 9, 100));
            return;
        }
        if self.hist.is_none() {
            let t = Text::from(vec![
                Line::styled("no history yet", bold()),
                Line::default(),
                Line::styled(format!("nothing at {}. start the recorder from the lorg folder:", store::path().display()), faded()),
                Line::default(),
                Line::raw("sudo install -Dm755 target/release/lorg /usr/local/bin/lorg"),
                Line::raw("sudo install -Dm644 lorg-record.service /etc/systemd/system/"),
                Line::raw("sudo systemctl enable --now lorg-record"),
            ]);
            let p = Paragraph::new(t).centered().wrap(Wrap { trim: true });
            let short = || Paragraph::new("no history yet: the recorder has not run. The README says how to install it").centered().wrap(Wrap { trim: true });
            let p = if p.line_count(area.width.min(100)) > area.height as usize { short() } else { p };
            f.render_widget(&p, center(area, p.line_count(area.width.min(100)) as u16, 100));
            return;
        }
        // span picker, then live or paused, in the panel's top edge
        let mut l = Vec::new();
        for (i, (_, label)) in SPANS.iter().enumerate() {
            l.push(if i == self.span { Span::styled(*label, bold().fg(YOU)) } else { Span::styled(*label, faded()) });
            l.push(Span::raw(" "));
        }
        l.push(Span::raw("  "));
        let state = if self.live { vec![Span::styled("● ", Style::new().fg(YOU)), Span::raw("live")] } else { vec![Span::styled("‖ paused", faded())] };
        l.extend(state.clone());
        if !fits("history", &l, upper.width) {
            // short of room only the chosen span shows; [ ] still step through the others
            l = [vec![Span::styled(SPANS[self.span].1, bold().fg(YOU)), Span::raw("  ")], state].concat();
        }
        let b = panel("history", l);
        let inner = b.inner(upper);
        f.render_widget(b, upper);
        let [lanes, axis] = Layout::vertical([Constraint::Fill(1), Constraint::Length(2)]).areas(inner);

        // small multiples: one lane per reading, sharing the time axis and the cursor
        let at = self.series.get(self.cursor).copied().flatten();
        let lane_defs: [Lane; 5] = [
            ("cpu", |p| p.cpu, 100.0, "%", 0.0, None),
            ("memory", |p| p.mem, 100.0, "%", 0.0, Some(100.0)),
            ("igpu", |p| p.igpu, 100.0, "%", 0.0, None),
            ("dgpu", |p| p.dgpu, 100.0, "%", 0.0, None),
            ("cpu temp", |p| p.temp, 95.0, "°C", 25.0, Some(95.0)),
        ];
        // on a short screen the air between lanes goes first, then lanes from the end: each needs a row for
        // its name and one for its value
        let rects = if lanes.height < 5 * 3 + 4 {
            Layout::vertical(vec![Constraint::Fill(1); (lanes.height as usize / 2).clamp(1, 5)]).split(lanes)
        } else {
            Layout::vertical([Constraint::Fill(3), Constraint::Fill(2), Constraint::Fill(2), Constraint::Fill(2), Constraint::Fill(2)]).spacing(1).split(lanes)
        };
        let empty = self.series.iter().all(|p| p.is_none());
        for (r, (label, get, lim, unit, lo, hi)) in rects.iter().zip(lane_defs) {
            let [g, s] = Layout::horizontal([Constraint::Length(GUTTER), Constraint::Min(0)]).areas(*r);
            // fit idle-looking lanes to the data, on round ceilings, and say so in the gutter
            let peak = self.series.iter().flatten().map(get).fold(0.0, f64::max);
            let hi = hi.unwrap_or_else(|| [5.0, 10.0, 25.0, 50.0, 100.0].into_iter().find(|&c| c >= peak).unwrap_or(100.0));
            let value = at.map(|p| get(&p));
            let v = value.map_or(Span::styled("–", faded()), |v| Span::styled(format!("{v:.0}{unit}"), bold().patch(level(v / lim))));
            let scale = Line::styled(format!("{lo:.0}–{hi:.0}{unit}"), faded());
            f.render_widget(Text::from(vec![Line::styled(label, faded()), Line::from(v), scale]), g);
            let bars: Vec<SparklineBar> = self
                .series
                .iter()
                .enumerate()
                .map(|(i, p)| match p {
                    Some(p) => {
                        let v = get(p);
                        let st = if i == self.cursor { Style::new().fg(YOU) } else { Style::new() };
                        SparklineBar::from(Some((((v - lo) / (hi - lo)).clamp(0.0, 1.0) * 1000.0) as u64)).style(st)
                    }
                    None => SparklineBar::from(None),
                })
                .collect();
            let base = Rect { y: s.bottom().saturating_sub(1), height: 1, ..s };
            let s = Rect { height: s.height.saturating_sub(1), ..s };
            f.render_widget(Line::styled("─".repeat(base.width as usize), Style::new().fg(TRACK)), base);
            f.render_widget(Sparkline::default().data(bars).max(1000).absent_value_symbol(" "), s);
            // shade each row by the real value it stands for, the end of a bar by its own, so the gradient
            // rises with height and a lane zoomed to 0-5 % stays quiet teal instead of looking busy
            let x = s.x + self.cursor as u16;
            for (cx, p) in (s.left()..s.right()).zip(&self.series) {
                let Some(v) = p.as_ref().map(get).filter(|_| cx != x) else { continue };
                for y in s.top()..s.bottom() {
                    let row = (hi - lo) * (s.bottom() - y) as f64 / s.height as f64;
                    f.buffer_mut()[(cx, y)].set_fg(load(row.min(v - lo) / (lim - lo)));
                }
            }
            if x < s.right() {
                for y in s.top()..=s.bottom() {
                    f.buffer_mut()[(x, y)].set_bg(BAND);
                }
            }
        }
        if empty {
            f.render_widget(Line::styled("nothing recorded in this window", faded()).centered(), center(lanes, 1, 40));
        }

        // time axis, with the cursor's time under the cursor
        let span = SPANS[self.span].0;
        let fmt = if span < 86400 { "%H:%M" } else if span == 86400 { "%a %H:%M" } else if span <= 7 * 86400 { "%a %d" } else { "%d %b" };
        let ax = Rect { x: axis.x + GUTTER, width: axis.width.saturating_sub(GUTTER), height: 1, ..axis };
        let from = self.end - span;
        let buf = f.buffer_mut();
        let (c0, c1) = self.bucket(self.cursor);
        let cur = fmt_time((c0 + c1) / 2, if span < 86400 { "%H:%M:%S" } else if span == 86400 { "%a %H:%M" } else { "%d %b %H:%M" });
        let cw = cur.chars().count() as u16;
        let cx = (ax.x + self.cursor as u16).saturating_sub(cw / 2).clamp(ax.x, ax.right().saturating_sub(cw));
        // edges plus three ticks between, skipping any the cursor's label or the one before would touch
        let mut free = ax.x;
        for q in 0..=4u16 {
            let t = fmt_time(from + span * q as i64 / 4, fmt);
            let tw = t.chars().count() as u16;
            let x = (ax.x + ax.width * q / 4).saturating_sub(tw * q / 4).min(ax.right().saturating_sub(tw));
            if x >= free && (x + tw + 2 <= cx || x >= cx + cw + 2) {
                buf.set_string(x, ax.y, &t, faded());
                free = x + tw + 2;
            }
        }
        buf.set_string(cx, ax.y, &cur, bold().fg(YOU));
        buf.set_string(ax.x + self.cursor as u16, ax.y + 1, "▲", Style::new().fg(YOU));

        let mut info = vec![Span::styled("between ", faded()), Span::raw(fmt_time(c0, "%a %d %b %H:%M:%S")), Span::styled(" and ", faded()), Span::raw(fmt_time(c1, "%H:%M:%S"))];
        if !fits("busiest", &info, lower.width) {
            info = vec![Span::raw(fmt_time(c0, "%d %b %H:%M")), Span::styled("–", faded()), Span::raw(fmt_time(c1, "%H:%M"))];
        }
        let b = panel("busiest", info);
        let table = b.inner(lower);
        f.render_widget(b, lower);
        let max = self.top.iter().map(|t| t.cpu).fold(0.0, f64::max).max(0.1);
        // columns drop by priority when narrow, so the program keeps 12 cells, and longer names end in "…"
        const W: [u16; 6] = [10, 6, 9, 8, 5, 5];
        let mut show = [true; 7];
        for drop in [5, 4, 0, 3] {
            if table.width.saturating_sub(W.iter().zip(show).filter(|(_, s)| *s).map(|(w, _)| w + 1).sum()) >= 12 {
                break;
            }
            show[drop] = false;
        }
        let header = Row::new(["", "CPU%", "PEAK MEM", "IO/s", "GPU%", "PIDS", "PROGRAM"].into_iter().enumerate().filter(|(i, _)| show[*i]).map(|(i, h)| {
            let line = Line::styled(h, faded());
            Cell::from(if i == 6 || i == 0 { line } else { line.right_aligned() })
        }));
        let name_w = (table.width as usize).saturating_sub(2 + W.iter().zip(show).filter(|(_, s)| *s).map(|(w, _)| *w as usize + 1).sum::<usize>());
        let rows: Vec<Row> = self
            .top
            .iter()
            .map(|t| {
                let name = tier(rank(t.cpu, CPU).max(rank(t.io, IO)).max(rank(t.gpu, GPU)));
                let cells = [
                    Cell::from(Line::from(bar(t.cpu / max, 10, grad(steps(t.cpu, CPU))))),
                    num(vec![Span::styled(format!("{:.1}", t.cpu), heat(t.cpu, CPU))]),
                    num(nz(t.rss > 0, bytes(t.rss as f64, Style::new()))),
                    num(nz(t.io > 0.0, bytes(t.io, heat(t.io, IO)))),
                    num(nz(t.gpu >= 0.5, vec![Span::styled(format!("{:.0}", t.gpu), heat(t.gpu, GPU))])),
                    num(vec![Span::styled(t.pids.to_string(), faded())]),
                    Cell::from(Span::styled(clip(&t.name, name_w), name)),
                ];
                Row::new(cells.into_iter().zip(show).filter(|(_, s)| *s).map(|(c, _)| c))
            })
            .collect();
        if rows.is_empty() {
            f.render_widget(Line::styled("no samples in this slice", faded()), table);
            return;
        }
        let w = W.into_iter().zip(show).filter(|(_, s)| *s).map(|(w, _)| Constraint::Length(w)).chain([Constraint::Fill(1)]);
        let t = Table::new(rows, w);
        // with a single row to fill, a program says more than the column names
        let t = if table.height > 1 { t.header(header) } else { t };
        f.render_stateful_widget(selectable(t), table, &mut self.sel[4]);
    }

    /// Returns how far it is scrolled: no further than the last page.
    fn draw_detail(&self, f: &mut Frame, area: Rect) -> u16 {
        let Some(o) = &self.detail else { return 0 };
        f.render_widget(Clear, area);
        let info = |k: &str| o.d.info.iter().find(|(key, _)| *key == k).map_or("", |(_, v)| v.as_str());
        let b = panel(info("name"), fit_title(info("name"), vec![(1, vec![Span::styled(o.pid.to_string(), faded())]), (2, vec![Span::styled(if o.gone { "exited" } else { state_word(info("state")) }, faded())])], area.width));
        let r = b.inner(area);
        f.render_widget(b, area);
        let cmdline = info("cmdline");
        let cl = (cmdline.chars().count() as u16).div_ceil(r.width.max(1)).clamp(1, 3);
        let mut t = Vec::new();
        let socks: Vec<&Conn> = self.conns.iter().filter(|c| c.pid == o.pid).collect();
        let counts = [None, Some(o.d.threads.len()), Some(o.d.files.len()), Some(o.d.maps.len()), Some(o.d.env.len()), Some(socks.len())];
        for (i, (label, n)) in SUB.iter().zip(counts).enumerate() {
            t.push(if i == o.tab { Span::styled(*label, bold().fg(YOU)) } else { Span::styled(*label, faded()) });
            if let Some(n) = n {
                t.push(Span::styled(format!(" {n}"), faded()));
            }
            t.push(Span::raw("   "));
        }
        // the sections wrap when narrow, and so do long values below them
        let t = Paragraph::new(Line::from(t)).wrap(Wrap { trim: true });
        let [cmd, tabs, body] = Layout::vertical([Constraint::Length(cl), Constraint::Length(t.line_count(r.width) as u16 + 1), Constraint::Min(0)]).areas(r);
        f.render_widget(Paragraph::new(Span::styled(cmdline.to_string(), faded())).wrap(Wrap { trim: false }), cmd);
        f.render_widget(t, tabs);
        let lines: Vec<Line> = match o.tab {
            0 => o
                .d
                .info
                .iter()
                .filter(|(k, _)| !matches!(*k, "name" | "cmdline" | "state"))
                .flat_map(|(k, v)| {
                    let key = Span::styled(format!("{k:>10}  "), faded());
                    let vw = (body.width as usize).saturating_sub(12).max(8);
                    if v.chars().count() <= vw {
                        let mut l = vec![key];
                        l.extend(if matches!(*k, "exe" | "cwd") { path(v, Style::new()) } else { vec![Span::raw(v.clone())] });
                        return vec![Line::from(l)];
                    }
                    // too long for the row: pieces that hang under the value column, cut after a space
                    // where there is one (paths have none and are cut anywhere)
                    let (mut rest, mut out) = (v.as_str(), Vec::new());
                    while !rest.is_empty() {
                        let mut cut = rest.char_indices().nth(vw).map_or(rest.len(), |(i, _)| i);
                        if cut < rest.len() {
                            cut = rest[..cut].rfind(' ').map_or(cut, |i| i + 1);
                        }
                        out.push(Line::from(vec![if out.is_empty() { key.clone() } else { Span::raw(" ".repeat(12)) }, Span::raw(rest[..cut].to_string())]));
                        rest = &rest[cut..];
                    }
                    out
                })
                .collect(),
            1 => o
                .d
                .threads
                .iter()
                .map(|s| {
                    let mut w = s.split_whitespace();
                    let (tid, st, cpu) = (w.next().unwrap_or(""), w.next().unwrap_or(""), w.next().unwrap_or(""));
                    let rest: Vec<&str> = w.collect();
                    Line::from(vec![Span::styled(format!("{tid:>8}  "), faded()), Span::styled(format!("{st}  {cpu:>9}  "), faded()), Span::raw(rest.join(" "))])
                })
                .collect(),
            2 => o
                .d
                .files
                .iter()
                .map(|s| {
                    let (fd, t) = s.trim_start().split_once("  ").unwrap_or(("", s));
                    let mut l = vec![Span::styled(format!("{fd:>5}  "), faded())];
                    l.extend(if t.starts_with('/') { path(t, Style::new()) } else { vec![Span::styled(t.to_string(), faded())] });
                    Line::from(l)
                })
                .collect(),
            3 => o.d.maps.iter().map(|m| Line::from(path(m, Style::new()))).collect(),
            4 => o
                .d
                .env
                .iter()
                .map(|e| {
                    let (k, v) = e.split_once('=').unwrap_or((e, ""));
                    Line::from(vec![Span::raw(k.to_string()), Span::styled(format!("={v}"), faded())])
                })
                .collect(),
            _ => {
                let lw = socks.iter().map(|c| ep(&c.local).len()).max().unwrap_or(0);
                let rw = socks.iter().map(|c| remote(c).len()).max().unwrap_or(0);
                let w = body.width as usize;
                socks.iter().map(|c| Line::from(sock_line(c, lw, rw, (w < 13 + lw + 2 + rw).then_some(w)))).collect()
            }
        };
        let lines = if lines.is_empty() { vec![Line::styled("nothing here, or not visible without root", faded())] } else { lines };
        let p = Paragraph::new(lines);
        let p = if o.tab == 0 { p } else { p.wrap(Wrap { trim: false }) };
        let last = p.line_count(body.width).saturating_sub(body.height as usize).min(u16::MAX as usize) as u16;
        let at = o.scroll.min(last);
        f.render_widget(p.scroll((at, 0)), body);
        at
    }

    fn draw_help(&self, f: &mut Frame, area: Rect) {
        let mut groups: [(&str, &[(&str, &str)]); 6] = [
            ("anywhere", &[("1-5", "tab"), ("tab", "next tab"), ("j/k", "move"), ("/", "filter"), ("< >", "refresh -/+ 100 ms"), ("?", "keys"), ("q", "quit")]),
            ("procs", &[("⏎", "details"), ("x", "term"), ("X", "kill"), ("s", "stop/continue"), ("+ -", "nice"), ("←→", "sort column"), ("r", "reverse"), ("t", "tree"), ("a", "kernel threads")]),
            ("net", &[("⏎", "owner details"), ("d", "disconnect socket"), ("x X", "term/kill owner")]),
            ("files", &[("/", "path"), ("⏎", "details"), ("x X", "term/kill holder"), ("r", "rescan")]),
            ("history", &[("←→", "cursor"), ("[ ]", "shorter/longer span"), (", .", "back/forward"), ("⏎", "zoom in"), ("n", "jump to now")]),
            ("details", &[("←→", "section"), ("j/k", "scroll"), ("x X", "term/kill"), ("esc", "close")]),
        ];
        // up to four keys a row, fewer when the overlay is narrow: border, padding and indent take 8
        let room = (area.width.min(84) as usize).saturating_sub(8);
        // too short for all of them (24 rows): the keys that work here come first
        if area.height < 26 {
            let here = if self.detail.is_some() { "details" } else { TABS[self.tab] };
            groups.sort_by_key(|g| g.0 != here);
        }
        let mut lines = Vec::new();
        for (name, k) in groups {
            lines.push(Line::styled(name, bold()));
            let mut row: Vec<Span> = Vec::new();
            for (n, pair) in k.iter().enumerate() {
                let next = keys(std::slice::from_ref(pair));
                let w = |v: &[Span]| v.iter().map(Span::width).sum::<usize>();
                if !row.is_empty() && (n % 4 == 0 || w(&row) + w(&next) - 3 > room) {
                    lines.push(Line::from([vec![Span::raw("  ")], std::mem::take(&mut row)].concat()));
                }
                row.extend(next);
            }
            lines.push(Line::from([vec![Span::raw("  ")], row].concat()));
            lines.push(Line::default());
        }
        let r = center(area, lines.len() as u16 + 2, 84);
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(lines).block(panel("keys", vec![]).padding(ratatui::widgets::Padding::horizontal(2))), r);
    }
}

/// Group consecutive items with the same owner: an owner line, then its items.
fn group(items: &[usize], owner: impl Fn(usize) -> (i32, String), flagged: impl Fn(usize) -> bool, fold: bool) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let o = owner(items[i]);
        let j = items[i..].iter().position(|&k| owner(k) != o).map_or(items.len(), |p| i + p);
        let flag = items[i..j].iter().filter(|&&k| flagged(k)).count();
        let only = (fold && j - i == 1).then_some(items[i]);
        out.push(Entry::Owner { pid: o.0, name: o.1, n: j - i, flag, only });
        if only.is_none() {
            out.extend(items[i..j].iter().map(|&k| Entry::Item(k)));
        }
        i = j;
    }
    out
}

fn tree(procs: &[Proc], idx: &[usize]) -> Vec<(usize, String)> {
    let present: HashSet<i32> = idx.iter().map(|&i| procs[i].pid).collect();
    let mut kids: HashMap<i32, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for &i in idx {
        let pp = procs[i].ppid;
        if present.contains(&pp) && pp != procs[i].pid {
            kids.entry(pp).or_default().push(i);
        } else {
            roots.push(i);
        }
    }
    fn walk(i: usize, pre: &str, branch: String, procs: &[Proc], kids: &HashMap<i32, Vec<usize>>, out: &mut Vec<(usize, String)>) {
        out.push((i, branch));
        if let Some(ks) = kids.get(&procs[i].pid) {
            for (n, &k) in ks.iter().enumerate() {
                let last = n + 1 == ks.len();
                let next = format!("{pre}{}", if last { "  " } else { "│ " });
                walk(k, &next, format!("{pre}{}", if last { "└ " } else { "├ " }), procs, kids, out);
            }
        }
    }
    let mut out = Vec::with_capacity(idx.len());
    for r in roots {
        walk(r, "", String::new(), procs, &kids, &mut out);
    }
    out
}

/// Selection: a blue edge and a band one step above the background; no reverse video.
fn selectable(t: Table<'_>) -> Table<'_> {
    t.row_highlight_style(Style::new().bg(BAND))
        .highlight_symbol(Text::from(Span::styled("▌ ", Style::new().fg(YOU))))
        .highlight_spacing(HighlightSpacing::Always)
        .column_spacing(1)
}

fn num(spans: Vec<Span<'static>>) -> Cell<'static> {
    Cell::from(Line::from(spans).right_aligned())
}

/// Blank instead of a zero, so the busy rows stand out.
fn nz(show: bool, spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    if show { spans } else { Vec::new() }
}

fn center(area: Rect, height: u16, width: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

/// In place of everything else in a window under `MIN`: what it lacks, in as many words as fit.
fn too_small(f: &mut Frame) {
    let a = f.area();
    let more = |least: u16, has: u16, what: &str, how: &str| {
        let n = least.saturating_sub(has);
        (n > 0).then(|| format!("{n} {what}{} {how}", if n == 1 { "" } else { "s" }))
    };
    let lacks: Vec<String> = [more(MIN.0, a.width, "column", "wider"), more(MIN.1, a.height, "row", "taller")].into_iter().flatten().collect();
    let title = Line::styled("window too small", bold());
    let needs = Line::styled(format!("needs {}×{}", MIN.0, MIN.1), bold().fg(YOU));
    let now = Line::styled(format!("now {}×{}", a.width, a.height), faded());
    let mut long = vec![title.clone(), Line::default(), Line::raw(format!("make it {}", lacks.join(" and "))), Line::default(), now.clone(), needs.clone()];
    long.extend([Line::default(), Line::from(keys(&[("q", "quit")])).centered()]);
    let t = [long, vec![title.clone(), now, needs.clone()], vec![title, needs.clone()], vec![needs]]
        .into_iter()
        .map(|l| Paragraph::new(l).centered().wrap(Wrap { trim: true }))
        .find(|p| p.line_count(a.width) <= a.height as usize)
        .unwrap_or_else(|| Paragraph::new(format!("{}×{}", MIN.0, MIN.1)));
    f.render_widget(&t, center(a, t.line_count(a.width) as u16, a.width));
}

/// Whole watts: the split between a cpu and its graphics is no finer than that.
fn watts(w: f64) -> Vec<Span<'static>> {
    vec![Span::raw(format!("{w:.0}")), Span::styled(" W", faded())]
}

fn gpu_state(state: &str) -> Vec<Span<'static>> {
    match state {
        "asleep" => vec![Span::styled("○ asleep", faded())],
        "idle" | "load unknown" => vec![Span::raw("◐ "), Span::styled(state.to_string(), faded())],
        "can't sleep" => vec![Span::styled("▲ can't sleep", Style::new().fg(WARM))],
        s => vec![Span::raw("● "), Span::styled(s.to_string(), faded())],
    }
}

fn state_word(s: &str) -> &'static str {
    match s {
        "R" => "running",
        "S" => "sleeping",
        "D" => "waiting on disk",
        "T" | "t" => "stopped",
        "Z" => "zombie",
        "I" => "idle",
        _ => "",
    }
}

fn chip_name(chip: &str) -> &str {
    match chip {
        "k10temp" | "coretemp" | "zenpower" => "cpu",
        "spd5118" | "jc42" => "memory",
        "acpitz" => "board",
        c if c.starts_with("mt7921") || c.starts_with("iwlwifi") || c.starts_with("ath") => "wi-fi",
        c if c.starts_with("r8169") => "ethernet",
        c => c,
    }
}

/// "name  pid   count   flag" in `w` cells: short of room the flag goes, then the count, then the pid.
fn owner_line(pid: i32, name: &str, count: &str, flag: Option<(String, Style)>, w: usize) -> Line<'static> {
    let mut l = if pid > 0 {
        vec![Span::styled(name.to_string(), bold()), Span::styled(format!("  {pid}"), faded())]
    } else if name != "?" {
        vec![Span::styled(name.to_string(), bold())] // the kernel itself: a mount, a loop device, swap
    } else {
        vec![Span::styled("owner hidden", bold()), Span::styled("  sudo lorg shows it", faded())]
    };
    if !count.is_empty() {
        l.push(Span::styled(format!("   {count}"), faded()));
    }
    if let Some((text, st)) = flag {
        l.push(Span::styled(format!("   {text}"), st));
    }
    while l.len() > 1 && l.iter().map(Span::width).sum::<usize>() > w {
        l.pop();
    }
    Line::from(l)
}

/// "fd 7    /mnt/usb/notes.txt", the path cut to `budget` (sliding when `scroll` is set) and
/// left out when it is the target itself. Also says whether it is sliding.
fn holder_spans(h: &Holder, target: &str, budget: usize, scroll: Option<u128>) -> (Vec<Span<'static>>, bool) {
    let kind = if h.kind == "lock" { Style::new().fg(WARM) } else { faded() };
    let mut l = vec![Span::styled(format!("{:<8}", h.kind), kind)];
    if h.kind != "lock" && h.what == target.trim_end_matches('/') {
        return (l, false);
    }
    let (shown, moving) = fit(&h.what, budget, scroll);
    l.extend(if h.kind == "lock" { vec![Span::raw(shown)] } else { path(&shown, Style::new()) });
    (l, moving)
}

fn ep(a: &SocketAddr) -> String {
    if a.ip().is_unspecified() { format!("*:{}", a.port()) } else { a.to_string() }
}

fn remote(c: &Conn) -> String {
    if c.remote.port() == 0 { "*".into() } else { c.remote.to_string() }
}

/// "    ●  tcp   *:22                    listen"
/// One socket under its owner. `short`, the row's width when both addresses would not fit: the far
/// end alone when connected, else the local address, with less indent, its host cut before the port.
fn sock_line(c: &Conn, lw: usize, rw: usize, short: Option<usize>) -> Vec<Span<'static>> {
    // connected is alive (seafoam), half-open is worth a look (golden), the rest stays neutral
    let (glyph, gs) = match c.state.as_str() {
        "listen" => ("●", Style::new()),
        "established" => ("→", Style::new().fg(OK)),
        "unconn" => ("○", faded()),
        "syn_sent" | "syn_recv" => ("⇢", Style::new().fg(WARM)),
        _ => ("·", faded()),
    };
    let split = |s: String| -> Vec<Span<'static>> {
        match s.rfind(':') {
            Some(i) if s != "*" => vec![Span::styled(s[..=i].to_string(), faded()), Span::raw(s[i + 1..].to_string())],
            _ => vec![Span::styled(s, faded())],
        }
    };
    let (l, r) = (ep(&c.local), remote(c));
    if let Some(w) = short {
        let mut out = vec![Span::raw("  "), Span::styled(glyph, gs), Span::raw(" "), Span::styled(format!("{:<5}", c.proto), faded())];
        let a = if c.state == "established" { r } else { l };
        let room = w.saturating_sub(9);
        let a = match a.rfind(':') {
            Some(i) if a.chars().count() > room => format!("{}{}", clip(&a[..i], room.saturating_sub(a.len() - i)), &a[i..]),
            _ => a,
        };
        out.extend(split(a));
        return out;
    }
    let mut out = vec![Span::raw("    "), Span::styled(glyph, gs), Span::raw("  "), Span::styled(format!("{:<6}", c.proto), faded())];
    out.extend(split(l.clone()));
    out.push(Span::raw(" ".repeat(lw.saturating_sub(l.len()) + 2)));
    out.extend(split(r.clone()));
    out.push(Span::raw(" ".repeat(rw.saturating_sub(r.len()) + 2)));
    out.push(Span::styled(c.state.replace('_', " "), if gs.fg.is_none() { faded() } else { gs }));
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn narrow_titles() {
        use ratatui::text::Span;
        let g = |r: u8, t: &str| (r, vec![Span::raw(t.to_string())]);
        let text = |v: Vec<Span>| v.iter().map(|s| s.content.to_string()).collect::<String>();
        // "net" + 6 for the corners and gaps: 30 wide holds the first two groups, the rank-3 one goes
        let t = super::fit_title("net", vec![g(0, "69 sockets"), g(3, "9 connected"), g(2, "20 listening")], 33);
        assert_eq!(text(t), "69 sockets  20 listening");
        assert_eq!(text(super::fit_title("net", vec![g(0, "69 sockets"), g(2, "20 listening")], 10)), "69 sockets");
        assert_eq!(super::clip("kworker/u64:7", 8), "kworker…");
        assert_eq!(super::clip("lorg", 8), "lorg");
        // wide characters take two cells: the file name stays, in no more than the budget
        assert_eq!(super::clip("日本語", 5), "日本…");
        assert_eq!(super::fit("/日本語/写真.jpg", 10, None).0, "…/写真.jpg");
    }

    #[test]
    fn tree_order() {
        let p = |pid, ppid| super::Proc { pid, ppid, ..Default::default() };
        let procs = vec![p(1, 0), p(10, 1), p(11, 10), p(12, 1)];
        let t = super::tree(&procs, &[0, 1, 2, 3]);
        let got: Vec<String> = t.iter().map(|(i, pre)| format!("{pre}{}", procs[*i].pid)).collect();
        assert_eq!(got, ["1", "├ 10", "│ └ 11", "└ 12"]);
    }

    #[test]
    fn grouping() {
        let owners = [(5, "a"), (5, "a"), (7, "b")];
        let g = super::group(&[0, 1, 2], |i| (owners[i].0, owners[i].1.to_string()), |i| i == 1, true);
        let shape: Vec<String> = g
            .iter()
            .map(|e| match e {
                super::Entry::Owner { pid, n, flag, .. } => format!("o{pid}:{n}:{flag}"),
                super::Entry::Item(i) => format!("i{i}"),
            })
            .collect();
        // the one-item group for pid 7 folds into its owner line
        assert_eq!(shape, ["o5:2:1", "i0", "i1", "o7:1:0"]);
    }
}
