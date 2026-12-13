//! Brings projects and threads over from other places on this machine:
//!
//! - Polaris (Electron) and other instances that share its database
//!   (`statev2.sqlite`, including T3 Code),
//! - other Polaris (Rust) state folders (`rust-state.json`),
//! - OpenCode's own sessions (`opencode*.db`).
//!
//! Sources are only ever read: a database and its WAL are copied to a private
//! temp folder and queried there. SQLite is built in, so nothing needs to be
//! installed.

use crate::model::*;
use crate::store::{Store, home_dir};
use anyhow::{Result, bail};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn user_home() -> PathBuf {
    crate::platform::home()
}

pub fn default_db() -> PathBuf {
    user_home().join(".polaris/userdata/statev2.sqlite")
}

/// `$XDG_DATA_HOME/opencode`, else `~/.local/share/opencode`.
pub fn opencode_data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join(".local/share"))
        .join("opencode")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The Electron database layout (Polaris, T3 Code).
    Electron,
    /// Another Polaris (Rust) state file.
    Rust,
    OpenCode,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub kind: Kind,
    pub label: String,
    pub path: PathBuf,
}

/// What a folder holds that can be imported.
fn sources_in(dir: &Path) -> Vec<Source> {
    let mut out = vec![];
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let app = if name.contains("t3") { "T3 Code" } else { "Polaris" };
    for (rel, note) in [("userdata/statev2.sqlite", ""), ("dev/statev2.sqlite", " (dev)"), ("statev2.sqlite", "")] {
        let path = dir.join(rel);
        if path.is_file() {
            out.push(Source { kind: Kind::Electron, label: format!("{app}{note} · {}", dir.display()), path });
        }
    }
    let rust = dir.join("rust-state.json");
    if rust.is_file() {
        out.push(Source { kind: Kind::Rust, label: format!("Polaris (Rust) · {}", dir.display()), path: rust });
    }
    let mut dbs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("opencode") && n.ends_with(".db")))
        // Only real OpenCode databases: other apps keep files with this name.
        .filter(|p| dir.ends_with("opencode") && p.is_file())
        .collect();
    dbs.sort();
    for path in dbs {
        out.push(Source { kind: Kind::OpenCode, label: format!("OpenCode · {}", path.display()), path });
    }
    out
}

/// Everything importable in the usual places, leaving out this instance's own state.
pub fn discover() -> Vec<Source> {
    discover_in(&user_home(), &opencode_data_dir(), &home_dir())
}

fn discover_in(home: &Path, opencode: &Path, own: &Path) -> Vec<Source> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(".polaris") || n.starts_with(".t3")
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for var in ["T3CODE_HOME", "POLARIS_HOME"] {
        if let Some(p) = std::env::var_os(var) {
            dirs.push(PathBuf::from(p));
        }
    }
    dirs.push(opencode.to_owned());
    let own = own.join("rust-state.json");
    let mut seen = HashSet::new();
    dirs.iter()
        .flat_map(|d| sources_in(d))
        .filter(|s| s.path != own)
        .filter(|s| seen.insert(s.path.canonicalize().unwrap_or_else(|_| s.path.clone())))
        .collect()
}

/// The sources in a folder the user picked.
pub fn in_folder(dir: &Path) -> Vec<Source> {
    let own = home_dir().join("rust-state.json");
    sources_in(dir).into_iter().filter(|s| s.path != own).collect()
}

/// What an import found and did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Projects the sources have.
    pub found: usize,
    /// Projects that were not in Polaris yet.
    pub added: Vec<String>,
    /// Projects Polaris already had (their new threads are still brought over).
    pub already: usize,
    /// Projects whose folder no longer exists, by name.
    pub missing: Vec<String>,
    pub threads: usize,
    /// Sources that could not be read, with why.
    pub failed: Vec<String>,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Found {} project(s): {} added", self.found, self.added.len())?;
        if self.already > 0 {
            write!(f, ", {} already here", self.already)?;
        }
        if !self.missing.is_empty() {
            write!(f, ", {} skipped because the folder is gone ({})", self.missing.len(), self.missing.join(", "))?;
        }
        write!(f, ". {} new thread(s).", self.threads)?;
        if !self.failed.is_empty() {
            write!(f, " Could not read: {}.", self.failed.join("; "))?;
        }
        Ok(())
    }
}

/// A project as a source describes it, with the threads to bring over.
struct Incoming {
    name: String,
    path: PathBuf,
    threads: Vec<Thread>,
}

/// Imports every source. Running it again only adds what is new; one broken
/// source does not stop the others.
pub fn run(store: &mut Store, sources: &[Source]) -> Result<Report> {
    if sources.is_empty() {
        bail!("Nothing to import was found");
    }
    let mut report = Report::default();
    for s in sources {
        match read(s) {
            Ok(projects) => merge(store, projects, &mut report)?,
            Err(e) => report.failed.push(format!("{} ({e:#})", s.label)),
        }
    }
    if report.failed.len() == sources.len() {
        bail!("{}", report.failed.join("; "));
    }
    store.save()?;
    Ok(report)
}

fn merge(store: &mut Store, projects: Vec<Incoming>, report: &mut Report) -> Result<()> {
    for p in projects {
        report.found += 1;
        if !p.path.is_dir() {
            report.missing.push(p.name);
            continue;
        }
        // A project Polaris already has keeps its name and its hidden state.
        let existing = p.path.canonicalize().ok().and_then(|c| store.state.projects.iter().find(|x| x.path == c).map(|x| x.id.clone()));
        let pid = match existing {
            Some(id) => {
                report.already += 1;
                id
            }
            None => {
                let id = store.add_project(&p.path)?;
                store.rename_project(&id, p.name.clone())?;
                report.added.push(p.name);
                id
            }
        };
        for mut t in p.threads {
            // The same conversation can arrive twice: by id, or by the agent's session.
            let known = store.state.threads.iter().any(|x| x.id == t.id || (t.session_id.is_some() && x.session_id == t.session_id && x.provider == t.provider));
            if known {
                continue;
            }
            t.project_id = pid.clone();
            store.state.threads.push(t);
            report.threads += 1;
        }
    }
    Ok(())
}

fn read(s: &Source) -> Result<Vec<Incoming>> {
    match s.kind {
        Kind::Rust => rust_state(&s.path),
        Kind::Electron => with_copy(&s.path, electron),
        Kind::OpenCode => with_copy(&s.path, opencode),
    }
}

// ------------------------------------------------- Claude Code, Codex & OpenCode

/// One project folder the agent CLIs have conversations about.
#[derive(Clone, Debug)]
pub struct Folder {
    pub path: PathBuf,
    pub name: String,
    pub updated_at: u64,
    pub threads: Vec<Thread>,
}

impl Folder {
    /// The agents with conversations here, in picker order.
    pub fn agents(&self) -> Vec<ProviderKind> {
        ProviderKind::ALL.iter().copied().filter(|p| self.threads.iter().any(|t| t.provider == *p)).collect()
    }
}

/// Every folder with sessions kept by Claude Code, Codex or OpenCode on this
/// computer, newest first. Only reads.
pub fn scan_sessions() -> Vec<Folder> {
    let home = user_home();
    let claude = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".claude"));
    let codex = std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".codex"));
    let mut found: Vec<(PathBuf, Thread)> = vec![];
    for file in jsonl_files(&claude.join("projects"), 1) {
        found.extend(std::fs::read_to_string(&file).ok().and_then(|text| claude_session(&text)));
    }
    for file in jsonl_files(&codex.join("sessions"), 4) {
        found.extend(std::fs::read_to_string(&file).ok().and_then(|text| codex_session(&text)));
    }
    for s in sources_in(&opencode_data_dir()) {
        for project in read(&s).unwrap_or_default() {
            found.extend(project.threads.into_iter().map(|t| (project.path.clone(), t)));
        }
    }
    group(found)
}

fn group(found: Vec<(PathBuf, Thread)>) -> Vec<Folder> {
    let mut out: Vec<Folder> = vec![];
    for (path, t) in found {
        if !path.is_dir() {
            continue;
        }
        match out.iter_mut().find(|f| f.path == path) {
            Some(f) => {
                f.updated_at = f.updated_at.max(t.updated_at);
                f.threads.push(t);
            }
            None => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
                out.push(Folder { name, updated_at: t.updated_at, path, threads: vec![t] });
            }
        }
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.updated_at));
    out
}

/// Brings the chosen folders in, each as a project with its conversations.
pub fn import_folders(store: &mut Store, folders: Vec<Folder>) -> Result<Report> {
    if folders.is_empty() {
        bail!("Choose at least one folder");
    }
    let mut report = Report::default();
    merge(store, folders.into_iter().map(|f| Incoming { name: f.name, path: f.path, threads: f.threads }).collect(), &mut report)?;
    store.save()?;
    Ok(report)
}

/// `*.jsonl` files up to `depth` folders below `dir`.
/// Every model response in OpenCode's databases, for the usage history.
pub(crate) fn opencode_usage(dir: &Path) -> Vec<crate::history::Entry> {
    let mut out = vec![];
    for s in sources_in(dir).into_iter().filter(|s| s.kind == Kind::OpenCode) {
        let found = with_copy(&s.path, |db| {
            let mut got = vec![];
            for table in ["message", "session_message"] {
                if has_table(db, table) {
                    let sql = format!("SELECT id, data FROM {table}");
                    got.extend(rows(db, &sql, |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?);
                }
            }
            Ok(got)
        });
        out.extend(found.unwrap_or_default().into_iter().filter_map(|(id, data)| crate::history::opencode_message(&id, "", &data)));
    }
    out
}

fn jsonl_files(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() && depth > 0 {
            out.extend(jsonl_files(&path, depth - 1));
        } else if kind.is_file() && path.extension().is_some_and(|x| x == "jsonl") {
            out.push(path);
        }
    }
    out
}

/// The text blocks of a message's `content` (a string, or a list of blocks).
fn blocks(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(list) => list
            .iter()
            .filter(|b| matches!(b["type"].as_str(), Some("text" | "input_text" | "output_text")))
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn title_of(messages: &[Message]) -> String {
    let first = messages.iter().find_map(|m| match m {
        Message::User { text, .. } => text.lines().map(str::trim).find(|l| !l.is_empty()),
        _ => None,
    });
    first.map(|l| l.chars().take(60).collect()).unwrap_or_else(|| "Imported session".into())
}

/// Text the CLIs write for themselves, not something a person typed.
fn machine_text(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('<') || t.starts_with("Caveat:") || t.starts_with("# AGENTS.md")
}

fn push(messages: &mut Vec<Message>, role: &str, text: String) {
    if role == "user" && machine_text(&text) {
        return;
    }
    messages.extend(message(role, text));
}

fn finish(provider: ProviderKind, session: String, cwd: String, title: Option<String>, messages: Vec<Message>, at: u64) -> Option<(PathBuf, Thread)> {
    if session.is_empty() || cwd.is_empty() || !messages.iter().any(|m| matches!(m, Message::User { .. })) {
        return None;
    }
    let title = title.unwrap_or_else(|| title_of(&messages));
    let mut t = thread(new_id("thread"), provider, title, Some(session), messages, at);
    t.settled = Some(true);
    Some((PathBuf::from(cwd), t))
}

/// A Claude Code transcript (`~/.claude/projects/<folder>/<session>.jsonl`).
fn claude_session(text: &str) -> Option<(PathBuf, Thread)> {
    let (mut session, mut cwd, mut title, mut messages, mut at) = (String::new(), String::new(), None, vec![], 0);
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(s) = v["aiTitle"].as_str().or_else(|| v["summary"].as_str()) {
            title = Some(s.to_owned());
        }
        let role = v["type"].as_str().unwrap_or_default();
        if !matches!(role, "user" | "assistant") || v["isSidechain"] == true || v["isMeta"] == true || v["isCompactSummary"] == true {
            continue;
        }
        if session.is_empty() {
            session = v["sessionId"].as_str().unwrap_or_default().to_owned();
        }
        if cwd.is_empty() {
            cwd = v["cwd"].as_str().unwrap_or_default().to_owned();
        }
        at = v["timestamp"].as_str().map(iso_secs).unwrap_or(at).max(at);
        push(&mut messages, role, blocks(&v["message"]["content"]));
    }
    finish(ProviderKind::Claude, session, cwd, title, messages, at)
}

/// A Codex rollout (`~/.codex/sessions/<y>/<m>/<d>/rollout-*.jsonl`).
fn codex_session(text: &str) -> Option<(PathBuf, Thread)> {
    let (mut session, mut cwd, mut messages, mut at) = (String::new(), String::new(), vec![], 0);
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let p = &v["payload"];
        at = v["timestamp"].as_str().map(iso_secs).unwrap_or(at).max(at);
        match v["type"].as_str() {
            Some("session_meta") if session.is_empty() => {
                // Sub-agent rollouts are part of their parent's conversation.
                if p["source"]["subagent"] != Value::Null {
                    return None;
                }
                session = p["id"].as_str().unwrap_or_default().to_owned();
                cwd = p["cwd"].as_str().unwrap_or_default().to_owned();
            }
            Some("response_item") if p["type"] == "message" => push(&mut messages, p["role"].as_str().unwrap_or_default(), blocks(&p["content"])),
            _ => {}
        }
    }
    finish(ProviderKind::Codex, session, cwd, None, messages, at)
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn reads_claude_and_codex_transcripts() {
        let claude = concat!(
            r#"{"type":"user","sessionId":"s1","cwd":"/w","timestamp":"2026-11-09T20:00:00Z","message":{"content":"<command-name>x</command-name>"}}"#, "\n",
            r#"{"type":"user","sessionId":"s1","cwd":"/w","timestamp":"2026-11-09T20:00:01Z","message":{"content":"Fix the bug\nplease"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-11-09T20:00:05Z","message":{"content":[{"type":"thinking","thinking":"no"},{"type":"text","text":"Done"}]}}"#, "\n",
            r#"{"type":"user","isSidechain":true,"message":{"content":"inner"}}"#,
        );
        let (path, t) = claude_session(claude).unwrap();
        assert_eq!((path, t.title.as_str(), t.messages.len(), t.settled), (PathBuf::from("/w"), "Fix the bug", 2, Some(true)));
        let codex = concat!(
            r#"{"type":"session_meta","payload":{"id":"c1","cwd":"/w"}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]}}"#, "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Add tests"}]}}"#,
        );
        let (_, t) = codex_session(codex).unwrap();
        assert_eq!((t.session_id.as_deref(), t.messages.len()), (Some("c1"), 1));
        assert!(codex_session("").is_none());
    }
}

/// Runs `f` on a private copy of the database and its WAL.
fn with_copy<R>(source: &Path, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
    if !source.is_file() {
        bail!("{} does not exist", source.display());
    }
    let tmp = std::env::temp_dir().join(new_id("polaris-import"));
    // Owner-only: the copy holds whole conversations and /tmp is shared.
    crate::store::private_dir(&tmp)?;
    let result = (|| {
        let db = tmp.join("copy.sqlite");
        copy_with_retry(source, &db)?;
        let mut wal = source.as_os_str().to_owned();
        wal.push("-wal");
        if Path::new(&wal).exists() {
            copy_with_retry(Path::new(&wal), &tmp.join("copy.sqlite-wal"))?;
        }
        f(&Connection::open(&db)?)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// Copy a database file the owning app may briefly hold locked (Windows
/// denies the read while Electron writes): a few short retries, then error.
fn copy_with_retry(source: &Path, dest: &Path) -> Result<u64> {
    let mut last = None;
    for attempt in 0..3 {
        match std::fs::copy(source, dest) {
            Ok(n) => return Ok(n),
            Err(e) if attempt < 2 => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(last.unwrap().into())
}

fn rows<T>(db: &Connection, sql: &str, f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>) -> Result<Vec<T>> {
    let mut st = db.prepare(sql)?;
    let out = st.query_map([], f)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

fn has_table(db: &Connection, name: &str) -> bool {
    db.query_row("select 1 from sqlite_master where type = 'table' and name = ?1", [name], |_| Ok(())).is_ok()
}

fn thread(id: String, provider: ProviderKind, title: String, session_id: Option<String>, messages: Vec<Message>, updated_at: u64) -> Thread {
    Thread { id, project_id: String::new(), provider, title, session_id, model: None, effort: None, access: Default::default(), messages, updated_at, seed: None, settled: None, snoozed_until: None, snoozed_at: None }
}

fn message(role: &str, text: String) -> Option<Message> {
    if text.trim().is_empty() {
        return None;
    }
    match role {
        "user" => Some(Message::User { text, attachments: vec![] }),
        "assistant" => Some(Message::Assistant { text }),
        _ => None,
    }
}

/// ISO-8601 (`2026-11-09T20:16:16.485Z`) to unix seconds, without a date crate.
fn iso_secs(s: &str) -> u64 {
    let n = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let (y, m, d) = (n(0, 4), n(5, 7), n(8, 10));
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + n(11, 13) * 3600 + n(14, 16) * 60 + n(17, 19)).max(0) as u64
}

fn electron(db: &Connection) -> Result<Vec<Incoming>> {
    if !has_table(db, "projection_projects") || !has_table(db, "orchestration_v2_projection_threads") {
        bail!("this database has a layout Polaris does not know");
    }
    let projects = rows(db, "select project_id, title, workspace_root from projection_projects where deleted_at is null", |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?;
    let native = if has_table(db, "orchestration_v2_projection_provider_threads") {
        "(select json_extract(p.payload_json,'$.nativeThreadRef.nativeId') from orchestration_v2_projection_provider_threads p \
          where p.thread_id=t.thread_id order by p.updated_at desc limit 1)"
    } else {
        "null"
    };
    let threads = rows(
        db,
        &format!("select t.thread_id, t.project_id, t.title, t.default_provider, t.updated_at, {native} from orchestration_v2_projection_threads t where t.deleted_at is null and t.archived_at is null"),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?)),
    )?;
    let messages = rows(
        db,
        "select thread_id, role, json_extract(payload_json,'$.text') from orchestration_v2_projection_messages where role in ('user','assistant') order by created_at, message_id",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
    )?;
    Ok(projects
        .into_iter()
        .map(|(pid, name, root)| {
            let list = threads
                .iter()
                .filter(|t| t.1 == pid)
                .map(|(id, _, title, provider, updated, native)| {
                    let p = provider.to_lowercase();
                    let kind = if p.contains("codex") {
                        Some(ProviderKind::Codex)
                    } else if p.contains("opencode") {
                        Some(ProviderKind::OpenCode)
                    } else {
                        p.contains("claude").then_some(ProviderKind::Claude)
                    };
                    // Only an agent this app drives can resume its own session.
                    let session = native.clone().filter(|n| kind.is_some() && !n.is_empty() && !n.contains("pending") && !n.contains('%'));
                    let msgs = messages.iter().filter(|m| &m.0 == id).filter_map(|m| message(&m.1, m.2.clone()?)).collect();
                    thread(format!("e-{id}"), kind.unwrap_or(ProviderKind::Claude), title.clone(), session, msgs, iso_secs(updated))
                })
                .collect();
            Incoming { name, path: PathBuf::from(root), threads: list }
        })
        .collect())
}

/// The visible text of one OpenCode part, if it is prose the user saw.
fn part_text(data: &str) -> Option<String> {
    let v: Value = serde_json::from_str(data).ok()?;
    if v["type"] != "text" || v["synthetic"] == true || v["ignored"] == true {
        return None;
    }
    v["text"].as_str().map(str::to_owned)
}

/// OpenCode's sessions, from its 2.x tables and the older 1.x ones.
fn opencode(db: &Connection) -> Result<Vec<Incoming>> {
    let v2 = has_table(db, "session_v2");
    let v1 = has_table(db, "session") && has_table(db, "message") && has_table(db, "part");
    if !v2 && !v1 {
        bail!("this is not an OpenCode database Polaris knows");
    }
    let mut projects: Vec<Incoming> = vec![];
    let mut seen = HashSet::new();
    for (table, new) in [("session_v2", true), ("session", false)] {
        if (new && !v2) || (!new && !v1) {
            continue;
        }
        // Sub-agent sessions have a parent: only conversations the user started.
        let sessions = rows(db, &format!("select id, directory, coalesce(title, ''), time_updated from {table} where parent_id is null and time_archived is null order by time_updated"), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
        })?;
        for (id, dir, title, updated) in sessions {
            if !seen.insert(id.clone()) {
                continue;
            }
            let msgs = if new { messages_v2(db, &id)? } else { messages_v1(db, &id)? };
            if msgs.is_empty() {
                continue;
            }
            let title = if title.trim().is_empty() {
                msgs.iter().find_map(|m| match m {
                    Message::User { text, .. } => Some(crate::provider::short(text, 60)),
                    _ => None,
                })
                .unwrap_or_else(|| "OpenCode session".into())
            } else {
                title
            };
            let t = thread(format!("oc-{id}"), ProviderKind::OpenCode, title, Some(id), msgs, (updated.max(0) / 1000) as u64);
            let path = PathBuf::from(&dir);
            match projects.iter_mut().find(|p| p.path == path) {
                Some(p) => p.threads.push(t),
                None => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(dir);
                    projects.push(Incoming { name, path, threads: vec![t] });
                }
            }
        }
    }
    Ok(projects)
}

fn messages_v2(db: &Connection, session: &str) -> Result<Vec<Message>> {
    let mut st = db.prepare("select id, type, data from session_message where session_id = ?1 order by seq")?;
    let list = st
        .query_map([session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut parts = db.prepare("select data from session_part where message_id = ?1 order by ordinal")?;
    let mut out = vec![];
    for (id, role, data) in list {
        let text = match role.as_str() {
            "user" => serde_json::from_str::<Value>(&data).ok().and_then(|v| v["text"].as_str().map(str::to_owned)).unwrap_or_default(),
            "assistant" => {
                let found = parts.query_map([&id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                found.iter().filter_map(|d| part_text(d)).collect::<Vec<_>>().join("\n\n")
            }
            _ => continue,
        };
        out.extend(message(&role, text));
    }
    Ok(out)
}

fn messages_v1(db: &Connection, session: &str) -> Result<Vec<Message>> {
    let mut st = db.prepare("select id, data from message where session_id = ?1 order by time_created, id")?;
    let list = st.query_map([session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut parts = db.prepare("select data from part where message_id = ?1 order by id")?;
    let mut out = vec![];
    for (id, data) in list {
        let role = serde_json::from_str::<Value>(&data).ok().and_then(|v| v["role"].as_str().map(str::to_owned)).unwrap_or_default();
        let found = parts.query_map([&id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        out.extend(message(&role, found.iter().filter_map(|d| part_text(d)).collect::<Vec<_>>().join("\n\n")));
    }
    Ok(out)
}

fn rust_state(path: &Path) -> Result<Vec<Incoming>> {
    let other = Store::open(path.to_owned())?.state;
    Ok(other
        .projects
        .iter()
        .map(|p| Incoming { name: p.name.clone(), path: p.path.clone(), threads: other.threads.iter().filter(|t| t.project_id == p.id).cloned().collect() })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(new_id(&format!("polaris-test-{name}")));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn iso_parse() {
        assert_eq!(iso_secs("1970-01-02T00:00:00.000Z"), 86400);
        assert_eq!(iso_secs("2026-11-09T20:16:16.485Z"), 1794255376);
    }

    #[test]
    fn finds_every_instance_but_itself() {
        let home = tmp("home");
        for f in [".polaris/userdata/statev2.sqlite", ".polaris/rust-state.json", ".polaris-work/rust-state.json", ".t3/userdata/statev2.sqlite", ".local/share/opencode/opencode.db"] {
            let p = home.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        let found = discover_in(&home, &home.join(".local/share/opencode"), &home.join(".polaris"));
        let has = |end: &str| found.iter().any(|s| s.path.ends_with(end));
        assert!(has(".polaris/userdata/statev2.sqlite") && has(".polaris-work/rust-state.json") && has(".t3/userdata/statev2.sqlite") && has("opencode/opencode.db"));
        assert!(!has(".polaris/rust-state.json"));
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn imports_opencode_sessions_once() {
        let dir = tmp("oc");
        let project = tmp("proj");
        let data = dir.join("opencode");
        std::fs::create_dir_all(&data).unwrap();
        let db = Connection::open(data.join("opencode.db")).unwrap();
        db.execute_batch(
            "create table session_v2(id text, parent_id text, directory text, title text, time_updated integer, time_archived integer);
             create table session_message(id text, session_id text, type text, seq integer, data text);
             create table session_part(message_id text, ordinal integer, data text);",
        )
        .unwrap();
        db.execute("insert into session_v2 values('ses_1', null, ?1, 'Fix it', 5000, null)", [project.to_str().unwrap()]).unwrap();
        db.execute_batch(
            r#"insert into session_message values('m1','ses_1','user',1,'{"text":"hello"}');
               insert into session_message values('m2','ses_1','assistant',2,'{}');
               insert into session_part values('m2',0,'{"type":"reasoning","text":"hidden"}');
               insert into session_part values('m2',1,'{"type":"text","text":"hi"}');"#,
        )
        .unwrap();
        drop(db);
        let mut store = Store::open(dir.join("state.json")).unwrap();
        let sources = sources_in(&data);
        let r = run(&mut store, &sources).unwrap();
        assert_eq!((r.added.len(), r.threads), (1, 1));
        let t = &store.state.threads[0];
        assert_eq!((t.session_id.as_deref(), t.provider, t.updated_at, t.messages.len()), (Some("ses_1"), ProviderKind::OpenCode, 5, 2));
        assert!(matches!(&t.messages[1], Message::Assistant { text } if text == "hi"));
        assert_eq!(run(&mut store, &sources).unwrap().threads, 0);

        // Another Polaris (Rust) instance brings the same project and thread: nothing doubles.
        let mut other = Store::open(dir.join("other.json")).unwrap();
        run(&mut other, &[Source { kind: Kind::Rust, label: "r".into(), path: dir.join("state.json") }]).unwrap();
        assert_eq!((other.state.projects.len(), other.state.threads.len()), (1, 1));
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(project).ok();
    }
}
