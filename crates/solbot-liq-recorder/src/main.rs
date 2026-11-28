//! Passive recorder of lending-protocol liquidation activity on Solana.
//!
//! Phase 1 of the liquidation-bot research: before building any execution code we want
//! to know how many liquidations happen, how many attempts fail (competition) and how
//! activity correlates with market volatility. Everything is read-only and free
//! (`logsSubscribe` on the public node, no paid credits).
//!
//! Output (daily files in `LIQ_OUT_DIR`, default `logs/liq`):
//!   events-YYYY-MM-DD.csv : recv_ms,slot,program,signature,ok,err,instruction
//!   stats-YYYY-MM-DD.csv  : minute_ms,program,total_txs,failed_txs,liq_txs,liq_failed
//!
//! Env:
//!   LIQ_WS_URL     websocket to read from (default wss://api.mainnet-beta.solana.com)
//!   LIQ_PROGRAMS   comma list of label=PROGRAM_ID pairs (default: klend + marginfi)
//!   LIQ_OUT_DIR    output directory

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::protocol::Message;
use tracing::{error, info, warn};

const DEFAULT_PROGRAMS: &str = "klend=KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD,marginfi=MFv2hWf31Z9kbCa1snEPYctwafyhdvnV7FZnsebVacA";
const DEDUP_CAP: usize = 20_000;

#[derive(Default, Clone, Copy)]
struct MinuteCounts {
    total: u64,
    failed: u64,
    liq: u64,
    liq_failed: u64,
}

struct DayFile {
    day: String,
    w: BufWriter<File>,
}

struct Out {
    dir: PathBuf,
    events: Option<DayFile>,
    stats: Option<DayFile>,
}

impl Out {
    fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            events: None,
            stats: None,
        }
    }

    fn open(dir: &PathBuf, prefix: &str, day: &str, header: &str) -> Option<DayFile> {
        let path = dir.join(format!("{prefix}-{day}.csv"));
        let is_new = !path.exists();
        let f = OpenOptions::new().create(true).append(true).open(&path).ok()?;
        let mut w = BufWriter::new(f);
        if is_new {
            let _ = writeln!(w, "{header}");
        }
        Some(DayFile {
            day: day.to_string(),
            w,
        })
    }

    fn write_event(&mut self, line: &str) {
        let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
        if self.events.as_ref().map(|f| f.day != day).unwrap_or(true) {
            self.events = Self::open(
                &self.dir,
                "events",
                &day,
                "recv_ms,slot,program,signature,ok,err,instruction",
            );
        }
        if let Some(f) = self.events.as_mut() {
            let _ = writeln!(f.w, "{line}");
            let _ = f.w.flush();
        }
    }

    fn write_stats(&mut self, line: &str) {
        let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
        if self.stats.as_ref().map(|f| f.day != day).unwrap_or(true) {
            self.stats = Self::open(
                &self.dir,
                "stats",
                &day,
                "minute_ms,program,total_txs,failed_txs,liq_txs,liq_failed",
            );
        }
        if let Some(f) = self.stats.as_mut() {
            let _ = writeln!(f.w, "{line}");
            let _ = f.w.flush();
        }
    }
}

fn parse_programs() -> Vec<(String, String)> {
    let raw = std::env::var("LIQ_PROGRAMS").unwrap_or_else(|_| DEFAULT_PROGRAMS.to_string());
    raw.split(',')
        .filter_map(|p| {
            let (l, id) = p.split_once('=')?;
            let (l, id) = (l.trim(), id.trim());
            if l.is_empty() || id.is_empty() {
                None
            } else {
                Some((l.to_string(), id.to_string()))
            }
        })
        .collect()
}

/// Returns the liquidation instruction name if one of the logs announces it.
fn liquidation_instruction(logs: &[serde_json::Value]) -> Option<String> {
    for l in logs {
        let Some(s) = l.as_str() else { continue };
        if let Some(pos) = s.find("Instruction: ") {
            let name = s[pos + "Instruction: ".len()..].trim();
            if name.to_lowercase().contains("liquidat") {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// True for the default (all zero bytes) signature the RPC uses for simulated transactions.
fn is_simulated_sig(sig: &str) -> bool {
    !sig.is_empty() && sig.chars().all(|c| c == '1')
}

fn short_err(v: &serde_json::Value) -> String {
    if v.is_null() {
        return String::new();
    }
    let s = v.to_string().replace([',', '\n', '\r'], ";");
    s.chars().take(80).collect()
}

fn flush_minute(out: &mut Out, minute: i64, counts: &mut HashMap<String, MinuteCounts>) {
    for (label, c) in counts.drain() {
        out.write_stats(&format!(
            "{},{},{},{},{},{}",
            minute * 60_000,
            label,
            c.total,
            c.failed,
            c.liq,
            c.liq_failed
        ));
    }
}

async fn run_session(
    ws_url: &str,
    programs: &[(String, String)],
    out: &mut Out,
    seen: &mut HashSet<String>,
    seen_order: &mut VecDeque<String>,
    counts: &mut HashMap<String, MinuteCounts>,
    cur_minute: &mut i64,
) -> Result<()> {
    let (ws, _) = tokio_tungstenite::connect_async(ws_url).await?;
    let (mut write, mut read) = ws.split();

    for (i, (label, id)) in programs.iter().enumerate() {
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": i + 1,
            "method": "logsSubscribe",
            "params": [{ "mentions": [id] }, { "commitment": "confirmed" }]
        });
        write.send(Message::Text(req.to_string())).await?;
        info!(program = %label, "logsSubscribe sent");
    }

    // subscription id -> program label (learned from the subscribe responses)
    let mut sub_labels: HashMap<u64, String> = HashMap::new();
    let mut last_msg = Instant::now();
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    let session_start = Instant::now();

    loop {
        tokio::select! {
            _ = ping.tick() => {
                if last_msg.elapsed() > Duration::from_secs(90) {
                    anyhow::bail!("websocket silent for >90s");
                }
                write.send(Message::Ping(vec![])).await?;
            }
            msg = read.next() => {
                last_msg = Instant::now();
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None => anyhow::bail!("websocket closed after {}s", session_start.elapsed().as_secs()),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(e.into()),
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };

                // subscribe confirmation
                if let (Some(req_id), Some(sub_id)) = (v["id"].as_u64(), v["result"].as_u64()) {
                    if let Some((label, _)) = programs.get((req_id as usize).saturating_sub(1)) {
                        sub_labels.insert(sub_id, label.clone());
                    }
                    continue;
                }
                if v["method"] != "logsNotification" { continue; }
                let sub_id = v["params"]["subscription"].as_u64().unwrap_or(0);
                let label = sub_labels.get(&sub_id).cloned().unwrap_or_else(|| "unknown".to_string());
                let res = &v["params"]["result"];
                let slot = res["context"]["slot"].as_u64().unwrap_or(0);
                let value = &res["value"];
                let Some(sig) = value["signature"].as_str() else { continue };

                // Simulated transactions are streamed with the all-zero signature (base58 "1111...").
                // They are bots probing accounts, not real on-chain attempts: never dedup them, never mix
                // them into the real success/failure counters, and tag them with ok=2.
                let simulated = is_simulated_sig(sig);
                if !simulated {
                    let key = format!("{label}:{sig}");
                    if !seen.insert(key.clone()) { continue; }
                    seen_order.push_back(key);
                    if seen_order.len() > DEDUP_CAP {
                        if let Some(old) = seen_order.pop_front() { seen.remove(&old); }
                    }
                }

                let failed = !value["err"].is_null();
                let logs = value["logs"].as_array().cloned().unwrap_or_default();
                let liq = liquidation_instruction(&logs);

                let now_ms = chrono::Utc::now().timestamp_millis();
                let minute = now_ms / 60_000;
                if minute != *cur_minute {
                    flush_minute(out, *cur_minute, counts);
                    *cur_minute = minute;
                }
                if simulated {
                    if let Some(name) = liq {
                        out.write_event(&format!(
                            "{},{},{},{},2,{},{}",
                            now_ms, slot, label, sig, short_err(&value["err"]), name
                        ));
                    }
                    continue;
                }
                let c = counts.entry(label.clone()).or_default();
                c.total += 1;
                if failed { c.failed += 1; }
                if let Some(name) = liq {
                    c.liq += 1;
                    if failed { c.liq_failed += 1; }
                    out.write_event(&format!(
                        "{},{},{},{},{},{},{}",
                        now_ms, slot, label, sig, if failed { 0 } else { 1 }, short_err(&value["err"]), name
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_liquidation_instruction_names() {
        let logs = vec![
            serde_json::json!("Program KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD invoke [1]"),
            serde_json::json!("Program log: Instruction: LiquidateObligationAndRedeemReserveCollateral"),
        ];
        assert_eq!(
            liquidation_instruction(&logs).as_deref(),
            Some("LiquidateObligationAndRedeemReserveCollateral")
        );
        let deposit = vec![serde_json::json!("Program log: Instruction: DepositReserveLiquidity")];
        assert!(liquidation_instruction(&deposit).is_none());
        let mrgn = vec![serde_json::json!("Program log: Instruction: LendingAccountLiquidate")];
        assert_eq!(liquidation_instruction(&mrgn).as_deref(), Some("LendingAccountLiquidate"));
    }

    #[test]
    fn parses_default_program_list() {
        std::env::remove_var("LIQ_PROGRAMS");
        let p = parse_programs();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].0, "klend");
        assert_eq!(p[1].0, "marginfi");
    }

    #[test]
    fn detects_simulated_signatures() {
        let zero = "1".repeat(64);
        assert!(is_simulated_sig(&zero));
        assert!(!is_simulated_sig("5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW"));
        assert!(!is_simulated_sig(""));
    }

    #[test]
    fn short_err_is_csv_safe() {
        let e = serde_json::json!({"InstructionError": [3, {"Custom": 6016}]});
        let s = short_err(&e);
        assert!(!s.contains(','));
        assert!(s.len() <= 80);
        assert_eq!(short_err(&serde_json::Value::Null), "");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_ansi(false)
        .try_init();

    let ws_url =
        std::env::var("LIQ_WS_URL").unwrap_or_else(|_| "wss://api.mainnet-beta.solana.com".to_string());
    let programs = parse_programs();
    let out_dir = PathBuf::from(std::env::var("LIQ_OUT_DIR").unwrap_or_else(|_| "logs/liq".to_string()));
    info!(ws = %ws_url, programs = programs.len(), dir = %out_dir.display(), "solbot-liq-recorder starting");

    let mut out = Out::new(out_dir);
    let mut seen: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    let mut counts: HashMap<String, MinuteCounts> = HashMap::new();
    let mut cur_minute = chrono::Utc::now().timestamp() / 60;
    let mut fails = 0u32;

    loop {
        let started = Instant::now();
        match run_session(
            &ws_url,
            &programs,
            &mut out,
            &mut seen,
            &mut seen_order,
            &mut counts,
            &mut cur_minute,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(e) => {
                // The public node rotates sessions every ~45-55s, treat longer sessions as normal.
                let jitter = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos() as u64)
                    .unwrap_or(0))
                    % 700;
                if started.elapsed() >= Duration::from_secs(10) {
                    fails = 0;
                    info!(error = %e, "session ended, reconnecting");
                    tokio::time::sleep(Duration::from_millis(300 + jitter)).await;
                } else {
                    fails = fails.saturating_add(1);
                    let base = (2u64 << fails.min(3)).min(10);
                    warn!(error = %e, attempt = fails, "connect failed, backing off");
                    error!("liq-recorder reconnect backoff {}s", base);
                    tokio::time::sleep(Duration::from_millis(base * 1000 + jitter)).await;
                }
            }
        }
    }
}
