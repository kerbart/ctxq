//! Doc → code links: lexical mentions of indexed source files and code-graph
//! symbols found in documentation passages (no LLM, no parser).
//!
//! A runbook or an ADR often names the code that implements it (`Arbitrator.cs`,
//! `src/auth/safeReturnPath.ts`, `ArbitrateAsync`, `energy_band_score`). At sync
//! time every documentation chunk is scanned for such mentions; those that
//! resolve to a single indexed code file are stored in `doc_links`. At search
//! time a documentation passage that ranks high lends a fraction of its score
//! to the code it cites (one hop), and code hits carry the doc citing them.
//!
//! Storage is the lexical truth (every resolved mention); policies that depend
//! on the whole corpus (mentions found in too many chunks are not specific) are
//! applied when the links are loaded.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};

use crate::core::lexical::is_code_path;

/// Bump when extraction or resolution changes: every link is rebuilt.
pub const LINKER_VERSION: &str = "links-v2";
/// Shortest identifier treated as a specific name (`getId` is not).
const MIN_IDENT: usize = 6;
/// A name defined in more files than this is never resolved.
const MAX_IDENT_FILES: usize = 8;
/// A mention found in more chunks than this is a common word of the corpus.
pub const MAX_DF: usize = 40;

const META_TARGETS: &str = "links_targets_sig";

/// Documentation extensions excluded as link sources: data and config files
/// list paths mechanically (manifests, lockfiles) rather than document code.
const DATA_EXTS: &[&str] = &[
    "json",
    "jsonc",
    "yaml",
    "yml",
    "toml",
    "xml",
    "lock",
    "ini",
    "cfg",
    "conf",
    "env",
    "csv",
    "tsv",
    "properties",
    "csproj",
    "sln",
    "config",
    "plist",
    "svg",
    "ipynb",
];

pub fn init_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS doc_links (
            chunk_id TEXT NOT NULL,
            doc_path TEXT NOT NULL,
            code_path TEXT NOT NULL,
            mention TEXT NOT NULL,
            line INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_doc_links_doc ON doc_links(doc_path);
        CREATE TABLE IF NOT EXISTS doc_link_state (
            doc_path TEXT PRIMARY KEY,
            sig TEXT NOT NULL
        );
        "#,
    )?;
    Ok(())
}

/// Passages of this file may cite code.
pub fn is_link_source(path: &str) -> bool {
    if is_code_path(path) {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.starts_with('.') {
        return false; // .gitignore, .env.example…
    }
    match name.rsplit_once('.') {
        Some((_, ext)) => !DATA_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)),
        None => true,
    }
}

/// `routeLocation`, `energy_band_score`, `MAX_RETRIES`: long enough and shaped
/// like an identifier (inner capital or underscore), not a prose word.
pub fn is_specific_ident(s: &str) -> bool {
    if s.len() < MIN_IDENT || !s.is_ascii() {
        return false;
    }
    let b = s.as_bytes();
    if !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    if !b
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'$')
    {
        return false;
    }
    let camel = b
        .windows(2)
        .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase());
    let snake = b
        .windows(3)
        .any(|w| w[0].is_ascii_alphanumeric() && w[1] == b'_' && w[2].is_ascii_alphanumeric());
    camel || snake
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn stem(path: &str) -> &str {
    let name = file_name(path);
    name.split_once('.').map_or(name, |(s, _)| s)
}

/// What a documentation chunk may resolve to: indexed code files and the
/// symbols the code graph found in them.
#[derive(Default)]
pub struct Targets {
    paths: Vec<String>,
    /// Every `/`-boundary suffix of a target path (≥ 2 segments).
    by_suffix: HashMap<String, Vec<usize>>,
    /// File name with extension.
    by_name: HashMap<String, Vec<usize>>,
    /// Specific identifiers: symbol names and file stems → (file, line).
    by_ident: HashMap<String, Vec<(usize, usize)>>,
}

impl Targets {
    /// `symbols`: (name, path, start line) from the code graph.
    pub fn build(
        code_paths: impl IntoIterator<Item = String>,
        symbols: &[(String, String, usize)],
    ) -> Self {
        let mut paths: Vec<String> = code_paths.into_iter().collect();
        paths.sort();
        paths.dedup();
        let index: HashMap<&str, usize> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_str(), i))
            .collect();
        let mut t = Targets::default();
        for (i, p) in paths.iter().enumerate() {
            let segs: Vec<&str> = p.split('/').collect();
            for k in 0..segs.len().saturating_sub(1) {
                t.by_suffix.entry(segs[k..].join("/")).or_default().push(i);
            }
            t.by_name
                .entry(file_name(p).to_string())
                .or_default()
                .push(i);
            let st = stem(p);
            if is_specific_ident(st) {
                t.by_ident.entry(st.to_string()).or_default().push((i, 0));
            }
        }
        for (name, path, line) in symbols {
            if !is_specific_ident(name) {
                continue;
            }
            if let Some(&i) = index.get(path.as_str()) {
                t.by_ident.entry(name.clone()).or_default().push((i, *line));
            }
        }
        for v in t.by_ident.values_mut() {
            v.sort_unstable();
            v.dedup_by_key(|x| x.0); // one entry per file, its first definition
        }
        t.paths = paths;
        t
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Changes whenever a resolution could change.
    fn signature(&self) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        LINKER_VERSION.hash(&mut h);
        self.paths.hash(&mut h);
        let mut idents: Vec<(&String, &Vec<(usize, usize)>)> = self.by_ident.iter().collect();
        idents.sort();
        idents.hash(&mut h);
        format!("{:016x}", h.finish())
    }
}

/// One resolved mention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub code_path: String,
    /// The text that resolved (identifier, file name or path).
    pub mention: String,
    /// Definition line of a symbol, 0 for a file mention.
    pub line: usize,
}

static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z_$][A-Za-z0-9_$]*(?:(?:::|[./\\-])[A-Za-z0-9_$]+)*").unwrap()
});

/// Segments shared from the root: disambiguates `Program.cs` cited from the
/// docs of one repository of a multi-repo workspace.
fn common_prefix(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(x, y)| x == y)
        .count()
}

/// The single file among `cands` (or the one closest to the citing doc).
fn pick(doc_path: &str, t: &Targets, cands: &[(usize, usize)]) -> Option<(usize, usize)> {
    match cands.len() {
        0 => None,
        1 => Some(cands[0]),
        n if n > MAX_IDENT_FILES => None,
        _ => {
            // `routeLocation` names both `routeLocation.ts` and its test file.
            let main: Vec<(usize, usize)> = cands
                .iter()
                .copied()
                .filter(|c| !is_test_path(&t.paths[c.0]))
                .collect();
            if main.len() == 1 {
                return Some(main[0]);
            }
            let cands = if main.is_empty() { cands } else { &main[..] };
            let scored: Vec<(usize, (usize, usize))> = cands
                .iter()
                .map(|&c| (common_prefix(doc_path, &t.paths[c.0]), c))
                .collect();
            let best = scored.iter().map(|s| s.0).max().unwrap_or(0);
            let mut top = scored.iter().filter(|s| s.0 == best);
            let first = top.next()?;
            (best >= 1 && top.next().is_none()).then_some(first.1)
        }
    }
}

fn is_test_path(p: &str) -> bool {
    let name = file_name(p);
    p.split('/')
        .any(|s| matches!(s, "test" | "tests" | "__tests__" | "spec"))
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.starts_with("test_")
        || stem(p).ends_with("Tests")
        || stem(p).ends_with("Test")
        || stem(p).ends_with("_test")
}

fn files(v: &[usize]) -> Vec<(usize, usize)> {
    v.iter().map(|&i| (i, 0)).collect()
}

/// Mentions of `text` (a passage of `doc_path`) resolving to a target file,
/// one per file (first resolution wins: path, then file name, then symbol).
pub fn extract(doc_path: &str, text: &str, t: &Targets) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut tried: HashSet<&str> = HashSet::new();
    let mut push = |hit: Option<(usize, usize)>, m: &str, out: &mut Vec<Mention>| {
        if let Some((i, line)) = hit {
            if seen.insert(i) && t.paths[i] != doc_path {
                out.push(Mention {
                    code_path: t.paths[i].clone(),
                    mention: m.to_string(),
                    line,
                });
            }
            true
        } else {
            false
        }
    };
    for m in TOKEN_RE.find_iter(text) {
        let raw = m.as_str().trim_end_matches(['.', '-', '/', '\\', ':']);
        if raw.len() < 4 || !tried.insert(raw) {
            continue;
        }
        let norm = raw.replace('\\', "/");
        let name = file_name(&norm);
        let has_ext = is_code_path(name) && name.contains('.');
        if norm.contains('/') && has_ext {
            // Longest known suffix: absolute paths and URLs end in the repo path.
            let segs: Vec<&str> = norm
                .split('/')
                .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                .collect();
            let mut done = false;
            for k in 0..segs.len().saturating_sub(1) {
                let suffix = segs[k..].join("/");
                if let Some(v) = t.by_suffix.get(&suffix) {
                    done = push(pick(doc_path, t, &files(v)), &suffix, &mut out);
                    break;
                }
            }
            if done {
                continue;
            }
        }
        if has_ext {
            if let Some(v) = t.by_name.get(name) {
                if push(pick(doc_path, t, &files(v)), name, &mut out) {
                    continue;
                }
            }
        }
        // Identifiers, qualified ones included (`Resolver.ArbitrateAsync`,
        // `crate::links::extract`, `self.energy_band_score`).
        let parts = norm.replace("::", ".");
        for part in parts.split(['.', '/', '-']) {
            if !is_specific_ident(part) {
                continue;
            }
            if let Some(v) = t.by_ident.get(part) {
                push(pick(doc_path, t, v), part, &mut out);
            }
        }
    }
    out
}

fn hash_ids<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for id in ids {
        id.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

#[derive(Debug, Default, Clone)]
pub struct LinkReport {
    pub docs_relinked: usize,
    pub links: usize,
    pub full: bool,
}

fn load_targets(conn: &Connection) -> Result<Targets> {
    let mut stmt = conn.prepare("SELECT DISTINCT source_path FROM doc_chunks")?;
    let code: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .filter(|p| is_code_path(p))
        .collect();
    let has_graph: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='code_symbols'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    let mut symbols = Vec::new();
    if has_graph {
        let mut stmt = conn.prepare("SELECT name, path, start_line FROM code_symbols")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as usize,
            ))
        })?;
        symbols = rows.filter_map(|r| r.ok()).collect();
    }
    Ok(Targets::build(code, &symbols))
}

/// Brings `doc_links` up to date with `doc_chunks` and the code graph:
/// documents whose chunks changed are re-scanned, everything when the set of
/// targets (code files, symbols, linker version) moved.
pub fn refresh(conn: &Connection) -> Result<LinkReport> {
    init_tables(conn)?;
    let targets = load_targets(conn)?;
    let tsig = targets.signature();
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM index_meta WHERE key = ?1",
            [META_TARGETS],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    let full = stored.as_deref() != Some(tsig.as_str());
    // Signature of every link source: its chunk ids (content-derived).
    let mut sigs: HashMap<String, String> = HashMap::new();
    {
        let mut stmt =
            conn.prepare("SELECT source_path, id FROM doc_chunks ORDER BY source_path, id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut cur: Option<String> = None;
        let mut ids: Vec<String> = Vec::new();
        let mut flush = |src: Option<String>, ids: &mut Vec<String>| {
            if let Some(s) = src {
                if is_link_source(&s) {
                    sigs.insert(s, hash_ids(ids.iter().map(String::as_str)));
                }
            }
            ids.clear();
        };
        for row in rows {
            let (src, id) = row?;
            if cur.as_deref() != Some(src.as_str()) {
                flush(cur.take(), &mut ids);
                cur = Some(src);
            }
            ids.push(id);
        }
        flush(cur.take(), &mut ids);
    }
    let state: HashMap<String, String> = {
        let mut stmt = conn.prepare("SELECT doc_path, sig FROM doc_link_state")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.filter_map(|r| r.ok()).collect()
    };
    let todo: BTreeSet<&String> = sigs
        .iter()
        .filter(|(p, s)| full || state.get(*p) != Some(*s))
        .map(|(p, _)| p)
        .collect();
    let gone: Vec<&String> = state.keys().filter(|p| !sigs.contains_key(*p)).collect();
    let mut report = LinkReport {
        full,
        ..Default::default()
    };
    if !full && todo.is_empty() && gone.is_empty() {
        return Ok(report);
    }
    let tx = conn.unchecked_transaction()?;
    if full {
        tx.execute("DELETE FROM doc_links", [])?;
        tx.execute("DELETE FROM doc_link_state", [])?;
    } else {
        for p in todo.iter().copied().chain(gone.iter().copied()) {
            tx.execute("DELETE FROM doc_links WHERE doc_path = ?1", [p])?;
            tx.execute("DELETE FROM doc_link_state WHERE doc_path = ?1", [p])?;
        }
    }
    {
        let mut read = tx.prepare("SELECT id, content FROM doc_chunks WHERE source_path = ?1")?;
        let mut ins = tx.prepare(
            "INSERT INTO doc_links (chunk_id, doc_path, code_path, mention, line) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut st =
            tx.prepare("INSERT OR REPLACE INTO doc_link_state (doc_path, sig) VALUES (?1, ?2)")?;
        for p in &todo {
            if !targets.is_empty() {
                let rows: Vec<(String, String)> = read
                    .query_map([p.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .filter_map(|r| r.ok())
                    .collect();
                for (id, content) in rows {
                    for m in extract(p, &content, &targets) {
                        ins.execute(params![id, p, m.code_path, m.mention, m.line as i64])?;
                        report.links += 1;
                    }
                }
            }
            st.execute(params![p, sigs[*p]])?;
            report.docs_relinked += 1;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO index_meta (key, value) VALUES (?1, ?2)",
        params![META_TARGETS, tsig],
    )?;
    tx.commit()?;
    Ok(report)
}

/// Links loaded for search.
#[derive(Default)]
pub struct LinkIndex {
    /// Chunk id → cited code (path, definition line or 0).
    pub by_chunk: HashMap<String, Vec<(String, usize)>>,
    /// Code path → documents citing it, most mentions first.
    pub cited_by: HashMap<String, Vec<String>>,
}

impl LinkIndex {
    /// Builds from raw rows (chunk id, doc path, code path, mention, line),
    /// dropping mentions found in more than `max_df` chunks.
    pub fn from_rows(rows: Vec<(String, String, String, String, usize)>, max_df: usize) -> Self {
        let mut df: HashMap<(&str, &str), usize> = HashMap::new();
        for r in &rows {
            *df.entry((r.3.as_str(), r.2.as_str())).or_default() += 1;
        }
        let keep: Vec<bool> = rows
            .iter()
            .map(|r| df[&(r.3.as_str(), r.2.as_str())] <= max_df)
            .collect();
        let mut idx = LinkIndex::default();
        let mut counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
        for (r, k) in rows.into_iter().zip(keep) {
            if !k {
                continue;
            }
            let (chunk, doc, code, _, line) = r;
            *counts
                .entry(code.clone())
                .or_default()
                .entry(doc)
                .or_default() += 1;
            idx.by_chunk.entry(chunk).or_default().push((code, line));
        }
        for (code, docs) in counts {
            let mut v: Vec<(String, usize)> = docs.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            idx.cited_by
                .insert(code, v.into_iter().map(|x| x.0).collect());
        }
        idx
    }

    /// Missing table (index built before links existed) = no links.
    pub fn load(conn: &Connection) -> Self {
        let rows = conn
            .prepare("SELECT chunk_id, doc_path, code_path, mention, line FROM doc_links")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)? as usize,
                    ))
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .unwrap_or_default();
        Self::from_rows(rows, MAX_DF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets() -> Targets {
        Targets::build(
            [
                "backend/Resolvers/Arbitrator.cs".to_string(),
                "front/src/auth/safeReturnPath.ts".to_string(),
                "ingester/assets/energy_band.py".to_string(),
                "repoA/Program.cs".to_string(),
                "repoB/Program.cs".to_string(),
                "repoB/src/util.ts".to_string(),
                "front/src/utils/routeLocation.ts".to_string(),
                "front/src/utils/routeLocation.test.ts".to_string(),
            ],
            &[
                (
                    "ArbitrateAsync".into(),
                    "backend/Resolvers/Arbitrator.cs".into(),
                    42,
                ),
                (
                    "energy_band_score".into(),
                    "ingester/assets/energy_band.py".into(),
                    7,
                ),
                ("Evaluate".into(), "repoB/src/util.ts".into(), 3),
                ("formatDate".into(), "repoA/Program.cs".into(), 1),
                ("formatDate".into(), "repoB/src/util.ts".into(), 9),
            ],
        )
    }

    fn cited(doc: &str, text: &str) -> Vec<(String, usize)> {
        extract(doc, text, &targets())
            .into_iter()
            .map(|m| (m.code_path, m.line))
            .collect()
    }

    #[test]
    fn specific_identifiers_only() {
        assert!(is_specific_ident("routeLocation"));
        assert!(is_specific_ident("energy_band_score"));
        assert!(is_specific_ident("MAX_RETRIES"));
        assert!(!is_specific_ident("Evaluate"));
        assert!(!is_specific_ident("getId"));
        assert!(!is_specific_ident("contract"));
        assert!(!is_specific_ident("état_civil"));
    }

    #[test]
    fn resolves_file_names_paths_and_symbols() {
        let c = cited(
            "docs/adr/007-arbitrage.md",
            "L'arbitrage est fait par `Arbitrator.cs` (méthode `ArbitrateAsync()`), \
             le retour par front/src/auth/safeReturnPath.ts et le score par energy_band_score.",
        );
        assert_eq!(
            c,
            vec![
                ("backend/Resolvers/Arbitrator.cs".to_string(), 0),
                ("front/src/auth/safeReturnPath.ts".to_string(), 0),
                ("ingester/assets/energy_band.py".to_string(), 7),
            ]
        );
    }

    #[test]
    fn qualified_names_windows_paths_and_urls() {
        assert_eq!(cited("d.md", "call Resolver.ArbitrateAsync here")[0].1, 42);
        assert_eq!(
            cited("d.md", r"see C:\work\front\src\auth\safeReturnPath.ts")[0].0,
            "front/src/auth/safeReturnPath.ts"
        );
        assert_eq!(
            cited(
                "d.md",
                "https://git.example.com/org/x/-/blob/main/ingester/assets/energy_band.py"
            )[0]
            .0,
            "ingester/assets/energy_band.py"
        );
    }

    #[test]
    fn ambiguity_is_resolved_by_proximity_or_dropped() {
        assert_eq!(
            cited("x.md", "routeLocation")[0].0,
            "front/src/utils/routeLocation.ts"
        );
        assert!(cited("notes/readme.md", "voir Program.cs").is_empty());
        assert_eq!(
            cited("repoA/docs/run.md", "voir Program.cs")[0].0,
            "repoA/Program.cs"
        );
        assert_eq!(
            cited("repoB/README.md", "formatDate()")[0].0,
            "repoB/src/util.ts"
        );
        assert!(cited("other/x.md", "formatDate()").is_empty());
    }

    #[test]
    fn prose_words_and_short_names_do_not_link() {
        assert!(cited("d.md", "Evaluate the contract, then util and Program.").is_empty());
    }

    #[test]
    fn link_sources_exclude_code_and_data() {
        assert!(is_link_source("docs/adr.md"));
        assert!(is_link_source("specs/Spec.docx"));
        assert!(is_link_source("README"));
        assert!(!is_link_source("src/a.ts"));
        assert!(!is_link_source("package.json"));
        assert!(!is_link_source("deploy/values.yaml"));
        assert!(!is_link_source("app/.gitignore"));
    }

    #[test]
    fn common_mentions_are_dropped_at_load() {
        let mut rows = Vec::new();
        for i in 0..5 {
            rows.push((
                format!("c{i}"),
                format!("d{i}.md"),
                "a.ts".to_string(),
                "aaaBbb".to_string(),
                0,
            ));
        }
        rows.push((
            "c9".into(),
            "d9.md".into(),
            "b.ts".into(),
            "bbbCcc".into(),
            3,
        ));
        let idx = LinkIndex::from_rows(rows, 4);
        assert!(!idx.by_chunk.contains_key("c0"));
        assert_eq!(idx.by_chunk["c9"], vec![("b.ts".to_string(), 3)]);
        assert_eq!(idx.cited_by["b.ts"], vec!["d9.md".to_string()]);
    }

    #[test]
    fn refresh_is_incremental() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE doc_chunks (id TEXT PRIMARY KEY, source_path TEXT, content TEXT);
             CREATE TABLE index_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO doc_chunks VALUES ('k1', 'src/routeLocation.ts', 'export function x(){}');
             INSERT INTO doc_chunks VALUES ('d1', 'docs/a.md', 'see routeLocation.ts');
             INSERT INTO doc_chunks VALUES ('d2', 'docs/b.md', 'nothing');",
        )
        .unwrap();
        let r = refresh(&conn).unwrap();
        assert!(r.full);
        assert_eq!((r.docs_relinked, r.links), (2, 1));
        let r = refresh(&conn).unwrap();
        assert_eq!((r.full, r.docs_relinked), (false, 0));
        conn.execute_batch(
            "UPDATE doc_chunks SET id = 'd2b', content = 'uses routeLocation' WHERE id = 'd2'",
        )
        .unwrap();
        let r = refresh(&conn).unwrap();
        assert_eq!((r.full, r.docs_relinked, r.links), (false, 1, 1));
        let idx = LinkIndex::load(&conn);
        assert_eq!(idx.cited_by["src/routeLocation.ts"].len(), 2);
        conn.execute_batch("DELETE FROM doc_chunks WHERE source_path = 'docs/a.md'")
            .unwrap();
        refresh(&conn).unwrap();
        assert_eq!(
            LinkIndex::load(&conn).cited_by["src/routeLocation.ts"],
            vec!["docs/b.md".to_string()]
        );
    }
}
