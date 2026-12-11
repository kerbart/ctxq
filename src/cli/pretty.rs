//! Search results for a human at a terminal: colour, a relevance bar, the
//! query terms highlighted, clickable paths (OSC 8). Only when stdout is a
//! TTY and NO_COLOR is unset; pipes, scripts and agents keep the stable text
//! of `daemon::format_results`.

use std::io::IsTerminal;
use std::path::Path;

use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressStyle};
use regex::Regex;
use serde_json::Value;

/// What a search is doing while the human waits (stderr, TTY only; a no-op
/// for pipes and agents). Cleared before the results are printed.
pub struct Waiting {
    bar: Option<ProgressBar>,
    start: Instant,
}

impl Waiting {
    pub fn start(first: &str) -> Self {
        let bar = (enabled() && std::io::stderr().is_terminal()).then(|| {
            let pb = ProgressBar::new_spinner();
            pb.set_style(ProgressStyle::with_template("  {spinner:.yellow} {msg} {elapsed:.dim}").unwrap());
            pb.enable_steady_tick(Duration::from_millis(90));
            pb.set_message(first.to_string());
            pb
        });
        Self { bar, start: Instant::now() }
    }

    pub fn stage(&self, msg: &str) {
        if let Some(pb) = &self.bar {
            pb.set_message(msg.to_string());
        }
    }

    pub fn done(self) -> Duration {
        if let Some(pb) = &self.bar {
            pb.finish_and_clear();
        }
        self.start.elapsed()
    }
}

fn human_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{} MB", n >> 20),
        n => format!("{} KB", (n >> 10).max(1)),
    }
}

/// « loading the index (860 MB) » for the stage messages.
pub fn index_size(db: &Path) -> String {
    std::fs::metadata(db).map(|m| human_bytes(m.len())).unwrap_or_default()
}

const ACCENT: &str = "\x1b[38;5;179m";
const PATH: &str = "\x1b[38;5;110m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const MUTE: &str = "\x1b[38;5;242m";
const RESET: &str = "\x1b[0m";

/// stdout is a terminal and colour is welcome.
pub fn enabled() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").map_or(true, |t| t != "dumb")
}

fn width() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let cols = if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
        ws.ws_col as usize
    } else {
        std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()).unwrap_or(100)
    };
    cols.clamp(40, 140)
}

/// Words of the query worth highlighting (3+ characters), longest first.
fn highlighter(query: &str) -> Option<Regex> {
    let mut words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.')
        .filter(|w| w.chars().count() >= 3)
        .map(regex::escape)
        .collect();
    if words.is_empty() {
        return None;
    }
    words.sort_by_key(|w| std::cmp::Reverse(w.len()));
    Regex::new(&format!("(?i)({})", words.join("|"))).ok()
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Up to `rows` lines of the passage, each cut to the terminal width.
fn excerpt(text: &str, rows: usize, max: usize, hl: Option<&Regex>, full: bool, fr: bool) -> Vec<String> {
    // Blank lines and markdown table rules (`|---|:--|`) carry nothing for a reader.
    let rule = |l: &str| !l.is_empty() && l.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
    let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty() && !rule(l.trim())).collect();
    let take = if full { lines.len() } else { rows.min(lines.len()) };
    let mut out: Vec<String> = lines[..take]
        .iter()
        .map(|l| {
            let l = cut(l, max);
            match hl {
                Some(re) => re.replace_all(&l, format!("{RESET}{ACCENT}{BOLD}$1{RESET}{DIM}")).into_owned(),
                None => l,
            }
        })
        .collect();
    if !full && lines.len() > take {
        let n = lines.len() - take;
        out.push(if fr {
            format!("… {n} ligne{} de plus", if n > 1 { "s" } else { "" })
        } else {
            format!("… {n} more line{}", if n > 1 { "s" } else { "" })
        });
    }
    out
}

/// Clickable `path:line` (OSC 8 file:// link) when the path resolves.
fn link(source: &str, start: u64, end: u64, root: &Path) -> String {
    let abs = if let Some(rest) = source.strip_prefix("~/") {
        std::env::var_os("HOME").map(|h| Path::new(&h).join(rest))
    } else if Path::new(source).is_absolute() {
        Some(Path::new(source).to_path_buf())
    } else {
        Some(root.join(source))
    };
    let shown = format!("{PATH}{source}{RESET}{MUTE}:{start}-{end}{RESET}");
    match abs {
        Some(p) if p.exists() => format!("\x1b]8;;file://{}\x1b\\{shown}\x1b]8;;\x1b\\", p.display()),
        _ => shown,
    }
}

pub fn render(query: &str, data: &Value, full: bool, fr: bool, root: &Path, took: Option<Duration>) -> String {
    let w = width();
    let results: Vec<&Value> = data["results"].as_array().into_iter().flatten().collect();
    let best = results.iter().filter_map(|r| r["score"].as_f64()).fold(0.0_f64, f64::max).max(1e-9);
    let hl = highlighter(query);
    let mut out = String::new();
    let count = if fr {
        format!("{} résultat{}", results.len(), if results.len() > 1 { "s" } else { "" })
    } else {
        format!("{} result{}", results.len(), if results.len() > 1 { "s" } else { "" })
    };
    let took = took
        .map(|d| if d.as_millis() < 1000 { format!(" · {} ms", d.as_millis()) } else { format!(" · {:.1} s", d.as_secs_f64()) })
        .unwrap_or_default();
    out.push_str(&format!("\n {ACCENT}{BOLD}ctx{RESET}{ACCENT}q{RESET}  {BOLD}{}{RESET}  {MUTE}{count}{took}{RESET}\n", cut(query, w.saturating_sub(30))));
    if let Some(w) = data["warning"].as_str() {
        out.push_str(&format!(" {ACCENT}⚠{RESET} {MUTE}{w}{RESET}\n"));
    }
    if results.is_empty() {
        out.push_str(&format!("\n   {MUTE}{}{RESET}\n\n", if fr { "aucun passage trouvé" } else { "no passage found" }));
        return out;
    }
    for (i, r) in results.iter().enumerate() {
        let score = r["score"].as_f64().unwrap_or(0.0);
        let filled = ((score / best) * 8.0).round().clamp(1.0, 8.0) as usize;
        let bar = format!("{ACCENT}{}{RESET}{MUTE}{}{RESET}", "━".repeat(filled), "━".repeat(8 - filled));
        let crumb = r["breadcrumb"].as_str().or(r["title"].as_str()).unwrap_or("").replace(" > ", " › ");
        let origin = r["origin"].as_str().map(|o| format!("  {MUTE}[{o}]{RESET}")).unwrap_or_default();
        out.push_str(&format!(
            "\n {ACCENT}{BOLD}{:>2}{RESET}  {bar} {MUTE}{:.2}{RESET}  {BOLD}{}{RESET}{origin}\n",
            i + 1,
            score,
            cut(&crumb, w.saturating_sub(22))
        ));
        let lines = &r["lines"];
        out.push_str(&format!(
            "     {}\n",
            link(r["source"].as_str().unwrap_or(""), lines[0].as_u64().unwrap_or(0), lines[1].as_u64().unwrap_or(0), root)
        ));
        for l in excerpt(r["text"].as_str().unwrap_or(""), 3, w.saturating_sub(8), hl.as_ref(), full, fr) {
            out.push_str(&format!("     {MUTE}│{RESET} {DIM}{l}{RESET}\n"));
        }
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_rank_path_and_highlight() {
        let data = json!({"results": [{"rank": 1, "score": 0.9, "breadcrumb": "Ports > api", "text": "api listens on port 3042",
            "source": "infra/ports.md", "lines": [4, 6]}]});
        let out = render("port api", &data, false, false, Path::new("/nonexistent"), Some(Duration::from_millis(42)));
        assert!(out.contains("infra/ports.md"));
        assert!(out.contains("Ports › api"));
        assert!(out.contains(&format!("{ACCENT}{BOLD}port")));
        assert!(out.contains("1 result"));
        assert!(out.contains("42 ms"));
    }

    #[test]
    fn table_rules_are_skipped() {
        let lines = excerpt("| a | b |\n|---|:--|\n| 1 | 2 |", 3, 80, None, false, false);
        assert_eq!(lines, ["| a | b |", "| 1 | 2 |"]);
    }

    #[test]
    fn empty_results_say_so() {
        let out = render("x", &json!({"results": []}), false, true, Path::new("/"), None);
        assert!(out.contains("aucun passage"));
    }
}
