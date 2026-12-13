//! `server.getUsageSummary`: token/cost buckets for the web UI's Usage page
//! and dashboard tile, built from the agent CLIs' own transcripts via
//! `polaris_core::history` (the same scan the native app's charts read).
//!
//! Days are bucketed in the machine's local zone: the contracts carry an IANA
//! zone, but without a tz database the local offset (which is that zone, for
//! the local row) is the honest approximation; DST transitions inside a long
//! window can shift an hour boundary.
//! shortcut: local offset instead of IANA rules, upgrade if multi-zone rows appear.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use polaris_core::history::{Entry, Rates, Tokens, rate_for};
use polaris_core::model::ProviderKind;
use serde_json::{Value, json};

use crate::server::{epoch_to_iso, now_iso};

#[derive(Debug, Clone)]
pub struct UsageInput {
    pub since_day: String,
    pub until_day: String,
    pub time_zone: String,
    pub hourly: bool,
    pub since_t: Option<i64>,
    pub until_t: Option<i64>,
}

impl UsageInput {
    pub fn from_payload(payload: &Value) -> Self {
        let get = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
        let now_day = epoch_to_iso(crate::server::now_ms() as u64 / 1000);
        let today = &now_day[..10];
        Self {
            since_day: get("sinceDay").filter(|s| s.len() == 10).unwrap_or_else(|| today.to_string()),
            until_day: get("untilDay").filter(|s| s.len() == 10).unwrap_or_else(|| today.to_string()),
            time_zone: get("timeZone").filter(|s| !s.is_empty()).unwrap_or_else(|| "UTC".to_string()),
            hourly: payload.get("resolution").and_then(Value::as_str) == Some("hour"),
            since_t: get("sinceTime").and_then(|s| parse_iso_utc(&s)),
            until_t: get("untilTime").and_then(|s| parse_iso_utc(&s)),
        }
    }
}

/// Scans transcripts and prices them, off the calling task.
pub async fn summary(payload: &Value) -> Value {
    let input = UsageInput::from_payload(payload);
    let started = Instant::now();
    let rates = polaris_core::history::rates().await;
    let entries = tokio::task::spawn_blocking(polaris_core::history::scan)
        .await
        .unwrap_or_default();
    let pricing = pricing_value(&rates);
    let value = build_summary(
        entries,
        &rates,
        &input,
        polaris_core::platform::local_offset(),
        pricing,
        started.elapsed().as_millis(),
    );
    if cfg!(debug_assertions) {
        let buckets = value["buckets"].as_array().map(|b| b.len()).unwrap_or(0);
        eprintln!("[usage] {}..{} buckets={buckets}", input.since_day, input.until_day);
    }
    value
}

fn pricing_value(rates: &Rates) -> Value {
    if rates.is_empty() {
        return json!({
            "status": "unavailable",
            "source": "none",
            "fetchedAt": null,
            "knownModels": 0,
        });
    }
    let path = polaris_core::store::home_dir().join("model-prices.json");
    let fetched_at = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| epoch_to_iso(d.as_secs()));
    json!({
        "status": "cached",
        "source": "litellm",
        "fetchedAt": fetched_at,
        "knownModels": rates.len(),
    })
}

#[derive(Default)]
struct Acc {
    uncached_input: u64,
    cached_input: u64,
    cache_creation: u64,
    output: u64,
    cost_usd: f64,
    cache_savings_usd: f64,
    records: u64,
    unpriced_records: u64,
    sessions: HashSet<String>,
    any_provider_reported: bool,
    any_model_priced: bool,
    category: [f64; 4],
    fast_cost_usd: f64,
    fast_standard_usd: f64,
    any_fast: bool,
}

fn provider_kind(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Claude => "claude",
        ProviderKind::Codex => "codex",
        ProviderKind::OpenCode => "opencode",
    }
}

fn day_of(epoch_secs: i64, offset: i64) -> String {
    let local = epoch_secs + offset;
    let iso = epoch_to_iso(local.max(0) as u64);
    iso[..10].to_string()
}

fn hour_start_of(epoch_secs: i64, offset: i64) -> String {
    let local_hour = (epoch_secs + offset).div_euclid(3600) * 3600;
    epoch_to_iso((local_hour - offset).max(0) as u64)
}

pub fn build_summary(
    entries: Vec<Entry>,
    rates: &Rates,
    input: &UsageInput,
    offset: i64,
    pricing: Value,
    scan_ms: u128,
) -> Value {
    let mut buckets: HashMap<(String, Option<String>, String, String), Acc> = HashMap::new();
    let mut sessions_by_provider: HashMap<String, HashSet<String>> = HashMap::new();

    for entry in &entries {
        let at = entry.at as i64;
        let in_window = if input.hourly && input.since_t.is_some() && input.until_t.is_some() {
            at >= input.since_t.unwrap() && at < input.until_t.unwrap()
        } else {
            let day = day_of(at, offset);
            day.as_str() >= input.since_day.as_str() && day.as_str() <= input.until_day.as_str()
        };
        if !in_window {
            continue;
        }
        let provider = provider_kind(entry.provider).to_string();
        if let Some(session) = &entry.session {
            sessions_by_provider
                .entry(provider.clone())
                .or_default()
                .insert(session.clone());
        }

        let key = (
            day_of(at, offset),
            input.hourly.then(|| hour_start_of(at, offset)),
            provider,
            entry.model.clone(),
        );
        let acc = buckets.entry(key).or_default();
        acc.uncached_input += entry.tokens.input;
        acc.cached_input += entry.tokens.cache_read;
        acc.cache_creation += entry.tokens.cache_write;
        acc.output += entry.tokens.output;
        acc.records += 1;
        if let Some(session) = &entry.session {
            acc.sessions.insert(session.clone());
        }

        let rate = rate_for(rates, &entry.model);
        let standard = |t: Tokens, rate: &polaris_core::history::Rate| {
            t.input as f64 * rate.input
                + t.cache_read as f64 * rate.cache_read
                + t.cache_write as f64 * rate.cache_write
                + t.output as f64 * rate.output
        };
        if let Some(cost) = entry.cost.filter(|c| c.is_finite()) {
            acc.any_provider_reported = true;
            acc.cost_usd += cost;
            if entry.fast {
                acc.any_fast = true;
                acc.fast_cost_usd += cost;
                if let Some(rate) = rate {
                    acc.fast_standard_usd += standard(entry.tokens, rate);
                }
            }
        } else if let Some(rate) = rate {
            let mult = if entry.fast { rate.fast } else { 1.0 };
            let base = standard(entry.tokens, rate);
            let cost = base * mult;
            acc.any_model_priced = true;
            acc.cost_usd += cost;
            acc.cache_savings_usd +=
                entry.tokens.cache_read as f64 * (rate.input - rate.cache_read) * mult;
            acc.category[0] += entry.tokens.input as f64 * rate.input * mult;
            acc.category[1] += entry.tokens.cache_read as f64 * rate.cache_read * mult;
            acc.category[2] += entry.tokens.cache_write as f64 * rate.cache_write * mult;
            acc.category[3] += entry.tokens.output as f64 * rate.output * mult;
            if entry.fast {
                acc.any_fast = true;
                acc.fast_cost_usd += cost;
                acc.fast_standard_usd += base;
            }
        } else {
            acc.unpriced_records += 1;
        }
    }

    let mut bucket_values: Vec<Value> = buckets
        .into_iter()
        .map(|((day, hour_start, provider, model), acc)| {
            let cost_source = if acc.records > 0 && acc.unpriced_records == acc.records {
                "unpriced"
            } else if acc.any_provider_reported {
                "providerReported"
            } else {
                "modelPriced"
            };
            let mut bucket = json!({
                "day": day,
                "provider": provider,
                "model": model,
                "totals": {
                    "uncachedInputTokens": acc.uncached_input,
                    "cachedInputTokens": acc.cached_input,
                    "cacheCreationTokens": acc.cache_creation,
                    "outputTokens": acc.output,
                    "reasoningTokens": 0,
                },
                "costUsd": acc.cost_usd,
                "cacheSavingsUsd": acc.cache_savings_usd,
                "costSource": cost_source,
                "records": acc.records,
                "unpricedRecords": acc.unpriced_records,
                "sessions": acc.sessions.len(),
            });
            if let Some(hour_start) = hour_start {
                bucket["hourStart"] = json!(hour_start);
            }
            if acc.any_model_priced && !acc.any_provider_reported {
                bucket["categoryCostUsd"] = json!({
                    "input": acc.category[0],
                    "cacheRead": acc.category[1],
                    "cacheWrite": acc.category[2],
                    "output": acc.category[3],
                });
            }
            if acc.any_fast && acc.fast_cost_usd > 0.0 {
                bucket["fastCostUsd"] = json!(acc.fast_cost_usd);
                bucket["speedPremiumUsd"] = json!((acc.fast_cost_usd - acc.fast_standard_usd).max(0.0));
            }
            bucket
        })
        .collect();
    bucket_values.sort_by(|a, b| {
        let key = |v: &Value| {
            (
                v["day"].as_str().unwrap_or_default().to_string(),
                v["hourStart"].as_str().unwrap_or_default().to_string(),
                v["provider"].as_str().unwrap_or_default().to_string(),
                v["model"].as_str().unwrap_or_default().to_string(),
            )
        };
        key(a).cmp(&key(b))
    });

    json!({
        "contractVersion": 6,
        "readAt": now_iso(),
        "timeZone": input.time_zone,
        "sinceDay": input.since_day,
        "untilDay": input.until_day,
        "buckets": bucket_values,
        "sources": source_values(&sessions_by_provider),
        "pricing": pricing,
        "scanDurationMs": scan_ms,
    })
}

fn source_values(sessions_by_provider: &HashMap<String, HashSet<String>>) -> Value {
    let home = polaris_core::platform::home();
    let dir_for = |var: &str, rel: &str| {
        std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.join(rel))
    };
    let host_id = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "local".to_string());
    let dirs = [
        ("claude", dir_for("CLAUDE_CONFIG_DIR", ".claude")),
        ("codex", dir_for("CODEX_HOME", ".codex")),
        ("opencode", polaris_core::import::opencode_data_dir()),
    ];
    Value::Array(
        dirs.into_iter()
            .map(|(provider, dir)| {
                json!({
                    "fingerprint": {
                        "hostId": host_id,
                        "provider": provider,
                        "resolvedHomePath": dir.display().to_string(),
                        "volumeId": "",
                    },
                    "status": if dir.is_dir() { "ok" } else { "missing" },
                    "scannedFiles": 0,
                    "skippedFiles": 0,
                    "malformedRecords": 0,
                    "distinctSessions": sessions_by_provider
                        .get(provider)
                        .map(|s| s.len())
                        .unwrap_or(0),
                    "message": null,
                })
            })
            .collect(),
    )
}

/// Parses `YYYY-MM-DDTHH:MM:SS(.fff)(Z|±HH:MM)` to epoch seconds (UTC).
/// JS `toISOString()` always emits the `Z` form this handles exactly.
fn parse_iso_utc(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let year = num(0..4)?;
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') || bytes.get(10) != Some(&b'T') {
        return None;
    }
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let min = num(14..16)?;
    let sec = num(17..19)?;
    let zone = &text[19..];
    let zone = zone.strip_prefix('.').map(|rest| {
        let end = rest.find(['Z', '+', '-']).unwrap_or(rest.len());
        &rest[end..]
    }).unwrap_or(zone);
    let offset: i64 = if zone == "Z" || zone.is_empty() {
        0
    } else if zone.len() == 6 && (zone.starts_with('+') || zone.starts_with('-')) {
        let sign: i64 = if zone.starts_with('-') { -1 } else { 1 };
        sign * (zone[1..3].parse::<i64>().ok()? * 3600 + zone[4..6].parse::<i64>().ok()? * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month as u32, day as u32);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec - offset)
}

/// Howard Hinnant's `days_from_civil`: inverse of `server::civil_from_days`.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use polaris_core::history::Rate;

    fn entry(at: u64, provider: ProviderKind, model: &str, tokens: Tokens) -> Entry {
        Entry {
            at,
            provider,
            model: model.to_string(),
            cwd: String::new(),
            session: None,
            tokens,
            cost: None,
            fast: false,
            key: None,
        }
    }

    fn input() -> UsageInput {
        UsageInput {
            since_day: "2026-01-01".into(),
            until_day: "2026-01-02".into(),
            time_zone: "UTC".into(),
            hourly: false,
            since_t: None,
            until_t: None,
        }
    }

    fn rates() -> Rates {
        let mut rates = Rates::new();
        rates.insert(
            "test-model".into(),
            Rate { input: 0.001, output: 0.002, cache_read: 0.0005, cache_write: 0.0015, fast: 2.0 },
        );
        rates
    }

    // 2026-01-01T12:00:00Z
    const NOON_JAN1: u64 = 1_767_268_800;

    #[test]
    fn buckets_tokens_cost_sessions_and_sources() {
        let mut priced = entry(
            NOON_JAN1,
            ProviderKind::Claude,
            "test-model",
            Tokens { input: 1000, cache_read: 2000, cache_write: 500, output: 100 },
        );
        priced.session = Some("s1".into());
        let mut reported = priced.clone();
        reported.session = Some("s1".into());
        reported.cost = Some(9.0);
        let mut other_day = entry(
            NOON_JAN1 - 86_400,
            ProviderKind::Claude,
            "test-model",
            Tokens { input: 10, cache_read: 0, cache_write: 0, output: 10 },
        );
        other_day.session = Some("s0".into());

        let summary = build_summary(
            vec![priced, reported, other_day],
            &rates(),
            &input(),
            0,
            json!({"status": "cached"}),
            7,
        );
        assert_eq!(summary["contractVersion"], 6);
        let buckets = summary["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1, "entry before sinceDay is filtered out: {buckets:?}");
        let bucket = &buckets[0];
        assert_eq!(bucket["day"], "2026-01-01");
        assert_eq!(bucket["totals"]["uncachedInputTokens"], 2000);
        assert_eq!(bucket["totals"]["cachedInputTokens"], 4000);
        assert_eq!(bucket["totals"]["cacheCreationTokens"], 1000);
        assert_eq!(bucket["totals"]["outputTokens"], 200);
        assert_eq!(bucket["records"], 2);
        assert_eq!(bucket["sessions"], 1);
        // One provider-reported ($9) + one model-priced ($2.95).
        assert!((bucket["costUsd"].as_f64().unwrap() - 11.95).abs() < 1e-9);
        assert_eq!(bucket["costSource"], "providerReported");
        assert!((bucket["cacheSavingsUsd"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        // Mixed sources: no category split claimed.
        assert!(bucket.get("categoryCostUsd").is_none());

        let sources = summary["sources"].as_array().unwrap();
        let claude = sources.iter().find(|s| s["fingerprint"]["provider"] == "claude").unwrap();
        assert_eq!(claude["distinctSessions"], 1);
        assert!(claude["status"].as_str().is_some_and(|s| s == "ok" || s == "missing"));
    }

    #[test]
    fn unpriced_and_fast_buckets() {
        let mut fast = entry(
            NOON_JAN1,
            ProviderKind::Codex,
            "test-model",
            Tokens { input: 100, cache_read: 0, cache_write: 0, output: 0 },
        );
        fast.fast = true;
        let unknown = entry(
            NOON_JAN1,
            ProviderKind::OpenCode,
            "mystery-model",
            Tokens { input: 5, cache_read: 0, cache_write: 0, output: 5 },
        );
        let summary = build_summary(vec![fast, unknown], &rates(), &input(), 0, json!({"status": "cached"}), 1);
        let buckets = summary["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        let by_model = |name: &str| buckets.iter().find(|b| b["model"] == name).unwrap().clone();
        let fast_bucket = by_model("test-model");
        assert_eq!(fast_bucket["costSource"], "modelPriced");
        // 100 tokens * $0.001 * fast(2.0) = $0.20; premium over standard = $0.10.
        assert!((fast_bucket["fastCostUsd"].as_f64().unwrap() - 0.2).abs() < 1e-9);
        assert!((fast_bucket["speedPremiumUsd"].as_f64().unwrap() - 0.1).abs() < 1e-9);
        assert_eq!(fast_bucket["categoryCostUsd"]["input"], 0.2);
        let unknown_bucket = by_model("mystery-model");
        assert_eq!(unknown_bucket["costSource"], "unpriced");
        assert_eq!(unknown_bucket["unpricedRecords"], 1);
        assert_eq!(unknown_bucket["costUsd"], 0.0);
    }

    #[test]
    fn parse_iso_round_trips_epoch_to_iso() {
        assert_eq!(parse_iso_utc("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso_utc("2026-01-01T12:00:00Z"), Some(NOON_JAN1 as i64));
        assert_eq!(parse_iso_utc("2026-01-01T13:00:00+01:00"), Some(NOON_JAN1 as i64));
        assert_eq!(parse_iso_utc("garbage"), None);
    }
}
