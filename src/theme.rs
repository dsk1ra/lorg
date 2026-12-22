//! Look: neutral. A near-black ground that lorg paints itself, so a light or low-contrast terminal
//! theme cannot show through, grey borders and bands, white and grey text. Colour is kept for meaning: cyan marks where you are (active tab, selection edge,
//! cursor), and graphs and bars run a smooth load gradient through the user's palette, dark
//! teal, dark cyan, white, golden orange, burnt caramel, so a quiet machine is dim and colour
//! rises with load. Tall graphs and bars shade along their height or length, as btop's do. Text stays neutral until a value nears its limit. Sections are
//! rounded grey panels whose titles live in the border, so structure costs no rows.

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType};

pub const BG: Color = Color::Rgb(0x0B, 0x0E, 0x14); // the ground everything is painted on
pub const FG: Color = Color::Rgb(0xD4, 0xD4, 0xD4); // plain text, 13:1 on the ground and 10:1 on the band
pub const BORDER: Color = Color::Rgb(0x3A, 0x3A, 0x3A); // neutral panel edges
pub const BAND: Color = Color::Rgb(0x26, 0x26, 0x26); // neutral grey behind your row, tab and cursor
pub const TRACK: Color = Color::Rgb(0x2E, 0x2E, 0x2E); // empty gauge, baselines
pub const YOU: Color = Color::Rgb(0x17, 0xB3, 0xB5); // the accent: palette cyan lifted to 7.4:1
pub const FADED: Color = Color::Rgb(0x8A, 0x8A, 0x8A); // the dimmed grey: labels and units, 5.6:1
pub const IDLE: Color = Color::Rgb(0xA8, 0xA8, 0xA8); // data that is there but quiet
pub const WARM: Color = Color::Rgb(0xEE, 0x9B, 0x00); // golden orange: busy
pub const HOT: Color = Color::Rgb(0xCA, 0x67, 0x02); // burnt caramel: near the limit
pub const BAD: Color = Color::Rgb(0xE0, 0x45, 0x2F); // oxidized iron lifted from 2.7 to 4.6:1: failing
pub const OK: Color = Color::Rgb(0x94, 0xD2, 0xBD); // seafoam, same palette family: healthy

/// Last over a finished frame: whatever set no colour gets lorg's own instead of the terminal's.
pub fn ground(buf: &mut Buffer) {
    for c in &mut buf.content {
        if c.bg == Color::Reset {
            c.bg = BG;
        }
        if c.fg == Color::Reset {
            c.fg = FG;
        }
    }
}

pub fn faded() -> Style {
    Style::new().fg(FADED)
}

pub fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// `t` = [lit, bright, warm, hot] -> 0 faded, 1 normal, 2 bold, 3 orange, 4 red.
pub fn rank(v: f64, t: [f64; 4]) -> u8 {
    t.iter().take_while(|&&x| v >= x).count() as u8
}

pub fn tier(r: u8) -> Style {
    match r {
        0 => Style::new().fg(IDLE),
        1 => Style::new(),
        2 => bold(),
        3 => bold().fg(WARM),
        _ => bold().fg(HOT),
    }
}

pub fn heat(v: f64, t: [f64; 4]) -> Style {
    tier(rank(v, t))
}

const MIB: f64 = 1024.0 * 1024.0;
pub const CPU: [f64; 4] = [0.05, 2.0, 25.0, 75.0]; // % of the whole machine
pub const MEM: [f64; 4] = [0.5, 5.0, 20.0, 40.0]; // % of RAM
pub const IO: [f64; 4] = [1.0, MIB, 50.0 * MIB, 300.0 * MIB]; // bytes/s
pub const GPU: [f64; 4] = [0.5, 10.0, 50.0, 90.0]; // %
pub const VRAM: [f64; 4] = [1.0, 256.0 * MIB, 2048.0 * MIB, 6144.0 * MIB]; // bytes

/// Text colour for a value against its limit: normal, golden from 75 %, caramel from 90 %, iron at it.
pub fn level(frac: f64) -> Style {
    if frac >= 1.0 {
        Style::new().fg(BAD)
    } else if frac >= 0.9 {
        Style::new().fg(HOT)
    } else if frac >= 0.75 {
        Style::new().fg(WARM)
    } else {
        Style::new()
    }
}

/// The load gradient for graphics: dark teal, dark cyan, white, golden orange, burnt caramel,
/// each exact at the middle of its fifth (10, 30, 50, 70, 90 %) and blended in between.
/// Oxidized iron stays for failures.
pub fn load(frac: f64) -> Color {
    const STOPS: [(f64, [u8; 3]); 5] = [
        (0.1, [0x00, 0x5F, 0x73]),
        (0.3, [0x0A, 0x93, 0x96]),
        (0.5, [0xE6, 0xED, 0xEF]),
        (0.7, [0xEE, 0x9B, 0x00]),
        (0.9, [0xCA, 0x67, 0x02]),
    ];
    let f = frac.clamp(0.1, 0.9);
    let i = STOPS.iter().position(|s| s.0 >= f).unwrap_or(4).max(1);
    let ((a, ca), (b, cb)) = (STOPS[i - 1], STOPS[i]);
    let t = (f - a) / (b - a);
    let mix = |k: usize| (ca[k] as f64 + (cb[k] as f64 - ca[k] as f64) * t).round() as u8;
    Color::Rgb(mix(0), mix(1), mix(2))
}

pub fn grad(frac: f64) -> Style {
    Style::new().fg(load(frac))
}

/// Load of a value on a four-step scale like `IO`, for the gradient.
pub fn steps(v: f64, t: [f64; 4]) -> f64 {
    rank(v, t) as f64 / 4.0
}

/// Offset into a line `over` characters too long, sliding back and forth: rest at the start,
/// glide to the end, rest, glide back. `ms` counts from when the line was selected.
pub fn pingpong(over: usize, ms: u128) -> usize {
    const REST: u128 = 1200;
    const STEP: u128 = 70;
    let run = over as u128 * STEP;
    let t = ms % (2 * (REST + run));
    if t < REST {
        0
    } else if t < REST + run {
        ((t - REST) / STEP) as usize
    } else if t < 2 * REST + run {
        over
    } else {
        over - ((t - 2 * REST - run) / STEP).min(over as u128) as usize
    }
}

/// Cells that a character takes on screen: two for Chinese, Japanese, Korean and most emoji.
fn cells(c: char) -> usize {
    if c.is_ascii() { 1 } else { Span::raw(c.to_string()).width() }
}

/// `s` cut to `w` cells with "…" at the end when longer.
pub fn clip(s: &str, w: usize) -> String {
    if s.chars().map(cells).sum::<usize>() <= w {
        return s.to_string();
    }
    let mut used = 1; // the "…"
    let head = s.chars().take_while(|&c| {
        used += cells(c);
        used <= w
    });
    head.chain(std::iter::once('…')).collect()
}

/// Whether the user asked for no colours (no-color.org): what only a colour would say needs a character.
pub fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

/// `p` cut to `budget` cells. Idle lines keep their tail ("…/lib64/libc.so.6") so the
/// file name stays; with `scroll` (ms since selection) the window slides over the whole line.
/// Returns the text and whether it is moving.
pub fn fit(p: &str, budget: usize, scroll: Option<u128>) -> (String, bool) {
    let c: Vec<(char, usize)> = p.chars().map(|c| (c, cells(c))).collect();
    if c.iter().map(|x| x.1).sum::<usize>() <= budget {
        return (p.to_string(), false);
    }
    if budget < 2 {
        return (String::new(), false);
    }
    // where the longest end that takes `room` cells starts
    let tail = |room: usize| {
        let mut used = 0;
        c.len() - c.iter().rev().take_while(|x| { used += x.1; used <= room }).count()
    };
    match scroll {
        Some(ms) => {
            let mut used = 0;
            (c[pingpong(tail(budget), ms)..].iter().take_while(|x| { used += x.1; used <= budget }).map(|x| x.0).collect(), true)
        }
        None => (std::iter::once('…').chain(c[tail(budget - 1)..].iter().map(|x| x.0)).collect(), false),
    }
}

/// A gauge `width` cells wide, half-cell precision: a heavy line where filled, in the load gradient
/// along its length unless `style` brings its own colour, and a thin one for the rest.
pub fn bar(frac: f64, width: usize, style: Style) -> Vec<Span<'static>> {
    let halves = (frac.clamp(0.0, 1.0) * width as f64 * 2.0).round() as usize;
    let used = halves.div_ceil(2);
    let mut out: Vec<Span<'static>> = (0..used)
        .map(|i| {
            let ch = if i * 2 + 1 == halves { "╸" } else { "━" };
            Span::styled(ch, if style.fg.is_none() { style.fg(load((i as f64 + 0.5) / width as f64)) } else { style })
        })
        .collect();
    out.push(Span::styled("─".repeat(width.saturating_sub(used)), Style::new().fg(TRACK)));
    out
}

/// A section: dim rounded border, bold name and faded summary in the top edge.
pub fn panel(name: &str, info: Vec<Span<'static>>) -> Block<'static> {
    let mut t = vec![Span::raw(" "), Span::styled(name.to_string(), bold().fg(FG))];
    if !info.is_empty() {
        t.push(Span::raw("  "));
        // the border colour would otherwise leak into title text that sets no colour of its own
        t.extend(info.into_iter().map(|s| if s.style.fg.is_none() { s.patch_style(Style::new().fg(FG)) } else { s }));
    }
    t.push(Span::raw(" "));
    Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(BORDER)).title(Line::from(t))
}

/// Area graph in braille: two samples per cell, four dots per row, newest on the right,
/// blank on the left until there is enough history. `vals` are 0..=1; a nonzero value
/// always shows a dot. Each cell is styled by `paint` of its larger sample.
pub fn braille(vals: &[f64], w: usize, h: usize, paint: impl Fn(f64) -> Style) -> Vec<Line<'static>> {
    area(vals, w, h, paint, false)
}

/// The same graph hung from the top edge, to mirror under another one.
pub fn braille_down(vals: &[f64], w: usize, h: usize, paint: impl Fn(f64) -> Style) -> Vec<Line<'static>> {
    area(vals, w, h, paint, true)
}

fn area(vals: &[f64], w: usize, h: usize, paint: impl Fn(f64) -> Style, down: bool) -> Vec<Line<'static>> {
    // dot bits of each column, from the baseline out
    let (l, rt): ([u32; 4], [u32; 4]) = if down { ([0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]) } else { ([0x40, 0x04, 0x02, 0x01], [0x80, 0x20, 0x10, 0x08]) };
    let n = (w * 2).min(vals.len());
    let pad = w * 2 - n;
    let v = |i: usize| if i < pad { None } else { Some(vals[vals.len() - n + i - pad].clamp(0.0, 1.0)) };
    let dots = |x: Option<f64>| x.map_or(0, |x| ((x * (h * 4) as f64).round() as usize).max((x > 0.0) as usize));
    (0..h)
        .map(|r| {
            let nearer = if down { r } else { h - 1 - r }; // rows between this one and the baseline
            let below = nearer * 4;
            let mut spans: Vec<Span<'static>> = Vec::new();
            for c in 0..w {
                let (a, b) = (v(2 * c), v(2 * c + 1));
                let (da, db) = (dots(a).saturating_sub(below).min(4), dots(b).saturating_sub(below).min(4));
                let ch = char::from_u32(0x2800 + l[..da].iter().sum::<u32>() + rt[..db].iter().sum::<u32>()).unwrap_or(' ');
                // a cell takes the colour of the highest level it draws, so tall graphs band by height
                let top = (nearer + 1) as f64 / h as f64;
                let st = paint(a.unwrap_or(0.0).max(b.unwrap_or(0.0)).min(top));
                match spans.last_mut() {
                    Some(last) if last.style == st => last.content.to_mut().push(ch),
                    _ => spans.push(Span::styled(ch.to_string(), st)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// Parts of a whole piled up in braille, bottom part first, two samples per cell like `braille`. A cell
/// takes the colour of the part most of its dots are in.
pub fn stacked(vals: &[[f64; 3]], w: usize, h: usize, colors: [Color; 3]) -> Vec<Line<'static>> {
    let (l, rt) = ([0x40u32, 0x04, 0x02, 0x01], [0x80u32, 0x20, 0x10, 0x08]); // dot bits from the bottom up
    let n = (w * 2).min(vals.len());
    let pad = w * 2 - n;
    // where each part ends, in dots from the bottom
    let ends = |i: usize| {
        let mut e = [0usize; 3];
        if i >= pad {
            let mut sum = 0.0;
            for (k, x) in vals[vals.len() - n + i - pad].iter().enumerate() {
                sum += x.max(0.0);
                e[k] = (sum.min(1.0) * (h * 4) as f64).round() as usize;
            }
        }
        e
    };
    (0..h)
        .map(|r| {
            let below = (h - 1 - r) * 4;
            let mut spans: Vec<Span<'static>> = Vec::new();
            for c in 0..w {
                let (mut bits, mut count) = (0, [0; 3]);
                for (side, e) in [(&l, ends(2 * c)), (&rt, ends(2 * c + 1))] {
                    for (d, bit) in side.iter().enumerate() {
                        if let Some(k) = e.iter().position(|&x| below + d < x) {
                            bits += bit;
                            count[k] += 1;
                        }
                    }
                }
                let ch = char::from_u32(0x2800 + bits).unwrap_or(' ');
                let most = (0..3).max_by_key(|&k| (count[k], k)).unwrap_or(0);
                let st = if bits == 0 { Style::new() } else { Style::new().fg(colors[most]) };
                match spans.last_mut() {
                    Some(last) if last.style == st => last.content.to_mut().push(ch),
                    _ => spans.push(Span::styled(ch.to_string(), st)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// "178.4" + faded "M": the unit steps back so the digits read first.
pub fn bytes(b: f64, style: Style) -> Vec<Span<'static>> {
    let s = crate::sample::human(b);
    let (n, u) = s.split_at(s.len() - 1);
    vec![Span::styled(n.to_string(), style), Span::styled(u.to_string(), faded())]
}

/// 13403 -> "13,403"
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "/usr/lib64/" faded + "libc.so.6" plain.
pub fn path(p: &str, style: Style) -> Vec<Span<'static>> {
    match p.rfind('/') {
        Some(i) if i + 1 < p.len() => vec![Span::styled(p[..=i].to_string(), faded()), Span::styled(p[i + 1..].to_string(), style)],
        _ => vec![Span::styled(p.to_string(), style)],
    }
}

/// Key in bold, what it does faded.
pub fn keys(pairs: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (k, what) in pairs {
        out.push(Span::styled(k.to_string(), bold().fg(FG)));
        out.push(Span::styled(format!(" {what}   "), faded()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable() {
        // WCAG contrast of every text colour on the ground, and that nothing is left to the terminal
        let lum = |c: Color| {
            let Color::Rgb(r, g, b) = c else { panic!("{c:?} is the terminal's") };
            let l = |v: u8| if v < 11 { v as f64 / 255.0 / 12.92 } else { ((v as f64 / 255.0 + 0.055) / 1.055).powf(2.4) };
            0.2126 * l(r) + 0.7152 * l(g) + 0.0722 * l(b)
        };
        for c in [FG, YOU, FADED, IDLE, WARM, HOT, BAD, OK] {
            assert!((lum(c) + 0.05) / (lum(BG) + 0.05) >= 4.5, "{c:?}");
        }
        let mut b = Buffer::with_lines(["ab"]);
        b.content[1].set_fg(YOU).set_bg(BAND);
        ground(&mut b);
        assert_eq!([b.content[0].fg, b.content[0].bg, b.content[1].fg, b.content[1].bg], [FG, BG, YOU, BAND]);
    }

    #[test]
    fn shapes() {
        let b: String = bar(0.5, 4, Style::new()).iter().map(|s| s.content.to_string()).collect();
        assert_eq!(b, "━━──");
        let b: String = bar(0.4, 4, Style::new()).iter().map(|s| s.content.to_string()).collect();
        assert_eq!(b, "━╸──");
        // 2 rows = 8 dots: 0 is blank, 0.01 still shows one dot, 1.0 fills the column
        let g: Vec<String> = braille(&[0.0, 0.01, 0.5, 1.0], 2, 2, |_| Style::new()).iter().map(|l| l.to_string()).collect();
        assert_eq!(g, ["\u{2800}\u{28B8}", "\u{2880}\u{28FF}"]); // 0.5 fills only the bottom row
        // short history is padded on the left
        let g: Vec<String> = braille(&[1.0], 2, 1, |_| Style::new()).iter().map(|l| l.to_string()).collect();
        assert_eq!(g, ["\u{2800}\u{28B8}"]);
        // hung from the top: the same dots mirrored, rows in reverse
        let g: Vec<String> = braille_down(&[0.0, 0.01, 0.5, 1.0], 2, 2, |_| Style::new()).iter().map(|l| l.to_string()).collect();
        assert_eq!(g, ["\u{2808}\u{28FF}", "\u{2800}\u{28B8}"]);
        // piled parts: a quarter used and a quarter cache in 8 dots, padded on the left; a cell split
        // evenly goes to the upper part
        let g = stacked(&[[0.25, 0.0, 0.25]], 1, 2, [Color::Red, Color::Green, Color::Blue]);
        assert_eq!(g.iter().map(|l| l.to_string()).collect::<Vec<_>>(), ["\u{2800}", "\u{28B8}"]);
        assert_eq!(g[1].spans[0].style.fg, Some(Color::Blue));
        assert_eq!(thousands(13403), "13,403");
        assert_eq!(thousands(999), "999");
        let p: Vec<String> = path("/usr/lib/libc.so", Style::new()).iter().map(|s| s.content.to_string()).collect();
        assert_eq!(p, ["/usr/lib/", "libc.so"]);
        // idle lines keep the file name; a selected one rests at the start, reaches the end, comes back
        assert_eq!(fit("/usr/lib/libc.so", 8, None).0, "…libc.so");
        assert_eq!(fit("/usr/lib/libc.so", 8, Some(0)).0, "/usr/lib");
        assert_eq!(pingpong(8, 1200 + 8 * 70), 8);
        assert_eq!(pingpong(8, 2 * 1200 + 8 * 70 + 8 * 70 - 1), 1);
        assert_eq!(pingpong(8, 2 * (1200 + 8 * 70)), 0);
        assert_eq!(fit("short", 8, Some(5000)), ("short".to_string(), false));
        // the gradient hits its stops exactly and clamps outside them
        assert_eq!(load(0.0), Color::Rgb(0x00, 0x5F, 0x73));
        assert_eq!(load(0.1), Color::Rgb(0x00, 0x5F, 0x73));
        assert_eq!(load(0.2), Color::Rgb(0x05, 0x79, 0x85)); // halfway from teal to cyan
        assert_eq!(load(0.5), Color::Rgb(0xE6, 0xED, 0xEF));
        assert_eq!(load(0.7), Color::Rgb(0xEE, 0x9B, 0x00));
        assert_eq!(load(2.0), Color::Rgb(0xCA, 0x67, 0x02));
    }
}
