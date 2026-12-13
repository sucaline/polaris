//! What the agent CLIs have used on this computer, read from their own
//! transcripts, so Cost and Tokens cover turns run anywhere (terminal, the
//! Electron app, here). Follows the Electron server's `usage/` readers.
//!
//! Prices come from LiteLLM's public table (the one `ccusage` uses), fetched
//! with `curl` and kept for a day. Nothing about the user is sent. A model the
//! table lacks counts its tokens and is reported as unpriced.

use crate::model::{ProviderKind, UsageRecord, now_secs};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const PRICES_URL: &str = "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const PRICES_TTL: u64 = 24 * 3600;
const KEEP_DAYS: u64 = 366;
/// A forked Codex rollout re-stamps its parent's history in one burst.
const FORK_COPY_MAX_GAP: f64 = 1.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

impl Tokens {
    pub fn total(self) -> u64 {
        self.input + self.cache_read + self.cache_write + self.output
    }
}

/// One model response.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub at: u64,
    pub provider: ProviderKind,
    pub model: String,
    pub cwd: String,
    /// Transcript session this response belongs to, when the CLI records one.
    pub session: Option<String>,
    pub tokens: Tokens,
    /// What the CLI itself recorded, when it did.
    pub cost: Option<f64>,
    pub fast: bool,
    /// Resumed sessions repeat earlier lines; the first of a key wins.
    pub key: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// Multiple of the above for fast mode.
    pub fast: f64,
}

impl Rate {
    fn cost(&self, t: Tokens, fast: bool) -> f64 {
        let usd = t.input as f64 * self.input + t.cache_read as f64 * self.cache_read + t.cache_write as f64 * self.cache_write + t.output as f64 * self.output;
        if fast { usd * self.fast } else { usd }
    }
}

pub type Rates = HashMap<String, Rate>;

pub fn parse_rates(json: &str) -> Rates {
    let Ok(Value::Object(table)) = serde_json::from_str::<Value>(json) else { return Rates::new() };
    let mut out = Rates::new();
    for (name, e) in &table {
        let (Some(input), Some(output)) = (e["input_cost_per_token"].as_f64(), e["output_cost_per_token"].as_f64()) else { continue };
        let fast = e["provider_specific_entry"]["fast"]
            .as_f64()
            .or_else(|| e["input_cost_per_token_priority"].as_f64().filter(|_| input > 0.0).map(|p| p / input))
            .filter(|m| *m > 0.0)
            .unwrap_or(1.0);
        let rate = Rate {
            input,
            output,
            cache_read: e["cache_read_input_token_cost"].as_f64().unwrap_or(input),
            cache_write: e["cache_creation_input_token_cost"].as_f64().unwrap_or(input),
            fast,
        };
        out.insert(name.trim().to_lowercase(), rate);
    }
    // Bare names for provider-qualified entries, unless they disagree.
    let mut bare: HashMap<String, Option<Rate>> = HashMap::new();
    for (name, rate) in &out {
        let Some((_, short)) = name.rsplit_once('/') else { continue };
        if out.contains_key(short) {
            continue;
        }
        let held = bare.entry(short.to_owned()).or_insert(Some(*rate));
        if *held != Some(*rate) {
            *held = None;
        }
    }
    out.extend(bare.into_iter().filter_map(|(n, r)| Some((n, r?))));
    out
}

pub fn rate_for<'a>(rates: &'a Rates, model: &str) -> Option<&'a Rate> {
    let m = model.trim().to_lowercase();
    // `claude-fable-5-1[1m]`: the table only knows the base name.
    let m = m.split('[').next().unwrap_or_default();
    rates.get(m).or_else(|| m.rsplit_once('/').and_then(|(_, short)| rates.get(short)))
}

fn at_secs(v: &Value) -> Option<(u64, f64)> {
    let s = v.as_str()?;
    let secs = crate::usage::parse_iso(s)?;
    let millis = s.split_once('.').map(|(_, r)| r.chars().take_while(char::is_ascii_digit).take(3).collect::<String>()).and_then(|d| format!("0.{d}").parse::<f64>().ok());
    Some((secs, secs as f64 + millis.unwrap_or(0.0)))
}

pub fn claude_line(line: &str) -> Option<Entry> {
    if !line.contains("\"usage\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if v["type"] != "assistant" {
        return None;
    }
    let m = &v["message"];
    let u = m["usage"].as_object()?;
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let model = m["model"].as_str().filter(|m| !m.is_empty() && *m != "<synthetic>")?;
    let tokens = Tokens { input: n("input_tokens"), cache_read: n("cache_read_input_tokens"), cache_write: n("cache_creation_input_tokens"), output: n("output_tokens") };
    let (message, request) = (m["id"].as_str(), v["requestId"].as_str());
    let key = (message.is_some() || request.is_some()).then(|| format!("{}:{}", message.unwrap_or_default(), request.unwrap_or_default()));
    Some(Entry {
        at: at_secs(&v["timestamp"])?.0,
        provider: ProviderKind::Claude,
        model: model.to_owned(),
        cwd: v["cwd"].as_str().unwrap_or_default().to_owned(),
        session: v["sessionId"].as_str().map(str::to_owned),
        tokens,
        cost: v["costUSD"].as_f64(),
        fast: u.get("speed").and_then(Value::as_str) == Some("fast"),
        key,
    })
}

/// Carried down a Codex rollout: its usage events name neither model nor folder.
#[derive(Default)]
pub struct Codex {
    model: String,
    cwd: String,
    session: String,
    fast: bool,
    last: String,
    met: bool,
    fork_anchor: Option<f64>,
}

impl Codex {
    pub fn line(&mut self, line: &str) -> Option<Entry> {
        if !["\"token_count\"", "\"turn_context\"", "\"session_meta\"", "\"thread_settings_applied\""].iter().any(|k| line.contains(k)) {
            return None;
        }
        let v: Value = serde_json::from_str(line).ok()?;
        let p = &v["payload"];
        match (v["type"].as_str(), p["type"].as_str()) {
            (Some("session_meta"), _) if !self.met => {
                self.met = true;
                self.cwd = p["cwd"].as_str().unwrap_or_default().to_owned();
                self.session = p["id"].as_str().unwrap_or_default().to_owned();
                if p["forked_from_id"].is_string() || p["source"]["subagent"]["thread_spawn"]["parent_thread_id"].is_string() {
                    self.fork_anchor = at_secs(&v["timestamp"]).map(|a| a.1);
                }
            }
            (Some("turn_context"), _) => {
                if let Some(m) = p["model"].as_str() {
                    self.model = m.to_owned();
                }
            }
            (_, Some("thread_settings_applied")) => {
                self.fast = matches!(p["thread_settings"]["service_tier"].as_str(), Some("priority" | "fast" | "ultrafast"));
            }
            (_, Some("token_count")) => {
                let u = &p["info"]["last_token_usage"];
                let (at, exact) = at_secs(&v["timestamp"])?;
                if !u.is_object() || self.model.is_empty() {
                    return None;
                }
                let signature = u.to_string();
                if signature == self.last {
                    return None;
                }
                self.last = signature;
                if let Some(anchor) = self.fork_anchor {
                    if exact - anchor < FORK_COPY_MAX_GAP {
                        self.fork_anchor = Some(exact);
                        return None;
                    }
                    self.fork_anchor = None;
                }
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                let (input, read, write) = (n("input_tokens"), n("cached_input_tokens"), n("cache_write_input_tokens"));
                // Codex counts the cached part inside `input_tokens`.
                let tokens = Tokens { input: input.saturating_sub(read + write), cache_read: read, cache_write: write, output: n("output_tokens") };
                if tokens.total() == 0 {
                    return None;
                }
                return Some(Entry { at, provider: ProviderKind::Codex, model: self.model.clone(), cwd: self.cwd.clone(), session: (!self.session.is_empty()).then(|| self.session.clone()), tokens, cost: None, fast: self.fast, key: None });
            }
            _ => {}
        }
        None
    }
}

pub fn opencode_message(id: &str, cwd: &str, data: &str) -> Option<Entry> {
    let v: Value = serde_json::from_str(data).ok()?;
    if v["role"].as_str().is_some_and(|r| r != "assistant") {
        return None;
    }
    let model = v["model"]["id"].as_str().or(v["model"]["modelID"].as_str()).or(v["modelID"].as_str())?;
    let u = &v["tokens"];
    let n = |x: &Value| x.as_u64().unwrap_or(0);
    let tokens = Tokens { input: n(&u["input"]), cache_read: n(&u["cache"]["read"]), cache_write: n(&u["cache"]["write"]), output: n(&u["output"]) + n(&u["reasoning"]) };
    if tokens.total() == 0 {
        return None;
    }
    Some(Entry {
        at: v["time"]["created"].as_u64()? / 1000,
        provider: ProviderKind::OpenCode,
        model: model.to_owned(),
        cwd: v["path"]["cwd"].as_str().unwrap_or(cwd).to_owned(),
        session: v["sessionID"].as_str().map(str::to_owned),
        tokens,
        // OpenCode writes zero for models it has no rate for: estimate those.
        cost: v["cost"].as_f64().filter(|c| *c > 0.0),
        fast: false,
        key: Some(format!("opencode:{id}")),
    })
}

/// `.jsonl` files under `dir` touched since `since`.
fn transcripts(dir: &Path, depth: usize, since: u64, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, Ok(kind)) = (e.path(), e.file_type()) else { continue };
        if kind.is_dir() && depth > 0 {
            transcripts(&path, depth - 1, since, out);
        } else if kind.is_file() && path.extension().is_some_and(|x| x == "jsonl") {
            let modified = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|m| m.duration_since(UNIX_EPOCH).ok());
            if modified.is_none_or(|m| m.as_secs() >= since) {
                out.push(path);
            }
        }
    }
}

fn lines(path: &Path, mut f: impl FnMut(&str)) {
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(path) else { return };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        f(&line);
    }
}

/// Everything the three CLIs recorded in the last year, oldest first.
pub fn scan_in(claude: &Path, codex: &Path, opencode: &Path) -> Vec<Entry> {
    let since = now_secs().saturating_sub(KEEP_DAYS * 86_400);
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut push = |e: Entry, out: &mut Vec<Entry>| {
        if e.at >= since && e.key.as_ref().is_none_or(|k| seen.insert(k.clone())) {
            out.push(e);
        }
    };
    let mut files = vec![];
    transcripts(&claude.join("projects"), 4, since, &mut files);
    files.sort();
    for f in &files {
        lines(f, |l| {
            if let Some(e) = claude_line(l) {
                push(e, &mut out);
            }
        });
    }
    files.clear();
    transcripts(&codex.join("sessions"), 4, since, &mut files);
    for f in &files {
        let mut state = Codex::default();
        lines(f, |l| {
            if let Some(e) = state.line(l) {
                push(e, &mut out);
            }
        });
    }
    for e in crate::import::opencode_usage(opencode) {
        push(e, &mut out);
    }
    out.sort_by_key(|e| e.at);
    out
}

pub fn scan() -> Vec<Entry> {
    let home = crate::platform::home();
    let dir = |var: &str, rel: &str| std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(rel));
    scan_in(&dir("CLAUDE_CONFIG_DIR", ".claude"), &dir("CODEX_HOME", ".codex"), &crate::import::opencode_data_dir())
}

/// The scanned history priced, in the shape the charts read.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub records: Vec<UsageRecord>,
    /// Models with tokens but no known price.
    pub unpriced: Vec<String>,
}

/// `projects` are (id, folder): a record belongs to the deepest folder holding it.
pub fn price(entries: &[Entry], rates: &Rates, projects: &[(String, PathBuf)]) -> History {
    let mut unpriced = HashSet::new();
    let records = entries
        .iter()
        .map(|e| {
            let cost = e.cost.or_else(|| rate_for(rates, &e.model).map(|r| r.cost(e.tokens, e.fast)));
            if cost.is_none() {
                unpriced.insert(e.model.clone());
            }
            let project = projects.iter().filter(|(_, p)| Path::new(&e.cwd).starts_with(p)).max_by_key(|(_, p)| p.as_os_str().len());
            UsageRecord {
                at: e.at,
                project_id: project.map(|(id, _)| id.clone()).unwrap_or_default(),
                provider: e.provider,
                model: e.model.clone(),
                cost_usd: cost.unwrap_or(0.0),
                input_tokens: e.tokens.input + e.tokens.cache_read + e.tokens.cache_write,
                output_tokens: e.tokens.output,
            }
        })
        .collect();
    let mut unpriced: Vec<String> = unpriced.into_iter().collect();
    unpriced.sort();
    History { records, unpriced }
}

/// The cached price table, refreshed when older than a day. A failed refresh
/// keeps the old one.
pub async fn rates() -> Rates {
    let path = crate::store::home_dir().join("model-prices.json");
    let age = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok()).and_then(|m| m.elapsed().ok());
    if age.is_none_or(|a| a.as_secs() > PRICES_TTL) {
        let got = crate::platform::acmd("curl")
            .args(["-q", "-sS", "-f", "-m", "20", "--proto", "=https", PRICES_URL])
            .output()
            .await;
        if let Ok(out) = got
            && out.status.success()
            && !parse_rates(&String::from_utf8_lossy(&out.stdout)).is_empty()
            && crate::store::private_dir(&crate::store::home_dir()).is_ok()
        {
            crate::store::write_private(&path, &out.stdout).ok();
        }
    }
    parse_rates(&std::fs::read_to_string(&path).unwrap_or_default())
}

/// Scans and prices off the async threads.
pub async fn load(projects: Vec<(String, PathBuf)>) -> History {
    let rates = rates().await;
    tokio::task::spawn_blocking(move || price(&scan(), &rates, &projects)).await.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::new_id;

    #[test]
    fn reads_prices_and_counts_transcripts_once() {
        let dir = std::env::temp_dir().join(new_id("history"));
        std::fs::create_dir_all(dir.join("claude/projects/p")).unwrap();
        std::fs::create_dir_all(dir.join("codex/sessions")).unwrap();
        let now = now_secs();
        let day = crate::usage::tests_iso(now - 60);
        let claude = format!(r#"{{"type":"assistant","timestamp":"{day}","cwd":"/w/app/sub","requestId":"r","message":{{"id":"m","model":"claude-x[1m]","usage":{{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100}}}}}}"#);
        std::fs::write(dir.join("claude/projects/p/a.jsonl"), format!("{claude}\n{claude}\n")).unwrap();
        std::fs::write(dir.join("claude/projects/p/b.jsonl"), &claude).unwrap();
        let token = format!(r#"{{"type":"event_msg","timestamp":"{day}","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":50,"cached_input_tokens":20,"output_tokens":7}}}}}}}}"#);
        let codex = [r#"{"type":"turn_context","payload":{"model":"gpt-y"}}"#, &token, &token].join("\n");
        std::fs::write(dir.join("codex/sessions/c.jsonl"), codex).unwrap();

        let entries = scan_in(&dir.join("claude"), &dir.join("codex"), &dir.join("none"));
        assert_eq!(entries.len(), 2, "repeated lines count once");
        let rates = parse_rates(r#"{"anthropic/claude-x":{"input_cost_per_token":1.0,"output_cost_per_token":2.0,"cache_read_input_token_cost":0.5}}"#);
        let h = price(&entries, &rates, &[("outer".into(), "/w".into()), ("app".into(), "/w/app".into())]);
        let c = h.records.iter().find(|r| r.provider == ProviderKind::Claude).unwrap();
        assert_eq!((c.cost_usd, c.input_tokens, c.output_tokens, c.project_id.as_str()), (70.0, 110, 5, "app"));
        let x = h.records.iter().find(|r| r.provider == ProviderKind::Codex).unwrap();
        assert_eq!((x.input_tokens, x.output_tokens, x.cost_usd), (50, 7, 0.0));
        assert_eq!(h.unpriced, vec!["gpt-y".to_owned()]);
        std::fs::remove_dir_all(dir).ok();
    }
}
