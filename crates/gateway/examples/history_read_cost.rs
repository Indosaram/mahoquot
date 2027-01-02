//! Read latency of the request-history store while rows are being written.
//!
//! cargo run --release -p mahoquot-gateway --example history_read_cost -- \
//!     [--rows 200000] [--seconds 10] [--out result.json]
//!
//! Every phase has one writer inserting 100 rows/s through the public API:
//! - `solo`: one caller cycles through the reads, so nothing queues behind another read.
//! - `concurrent`: one thread per read kind, each pausing 5 ms between calls.
//! - `backfill`: the `concurrent` load while `recompute_estimated_costs` rewrites every row.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mahoquot_gateway::request_history::{
    GroupDimension, HistoryConfig, HistoryQuery, HistoryState, ModelPrice, RequestHistory,
    TimeBucket, UsageEvent,
};
use serde_json::{json, Value};

const NOW_MS: i64 = 1_800_000_000_000;
const DAY_MS: i64 = 86_400_000;
const ACCOUNTS: u64 = 40;
const MODELS: u64 = 10;
const SEED_BATCH: u64 = 2_000;
const WRITE_INTERVAL: Duration = Duration::from_millis(10);
const THINK_TIME: Duration = Duration::from_millis(5);
const READS: [&str; 4] = ["count_24h", "group_7d", "detail", "totals_all"];

type Samples = BTreeMap<&'static str, Vec<f64>>;

/// SplitMix64, so every run seeds the same rows and reads the same ids.
fn mix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn event(event_id: String, seed: u64, occurred_at_ms: i64) -> UsageEvent {
    let random = mix(seed);
    let failed = random % 20 == 0;
    let input_tokens = 1_000 + random % 50_000;
    let output_tokens = 50 + random % 2_000;
    UsageEvent {
        event_id,
        occurred_at_ms,
        account_identifier: format!("account-{:02}@example.com", random % ACCOUNTS),
        provider: ["codex", "claude", "antigravity", "kiro"][(random % 4) as usize].to_string(),
        model: format!("model-{}", (random >> 16) % MODELS),
        key_identifier: Some(format!("{:064x}", random % 5)),
        session_identifier: Some(format!("{:064x}", random % 5_000)),
        status_code: if failed { 429 } else { 200 },
        succeeded: !failed,
        input_tokens,
        output_tokens,
        cached_input_tokens: input_tokens / 2,
        cached_input_tokens_known: true,
        cache_write_tokens: 0,
        cache_write_tokens_known: false,
        reasoning_tokens: output_tokens / 2,
        total_tokens: input_tokens + output_tokens,
        latency_ms: 200 + random % 20_000,
        fast: false,
        tokens_reported: true,
    }
}

fn seed(store: &RequestHistory, rows: u64) {
    let step = 30.0 * DAY_MS as f64 / rows as f64;
    for start in (0..rows).step_by(SEED_BATCH as usize) {
        let batch: Vec<_> = (start..(start + SEED_BATCH).min(rows))
            .map(|i| {
                let at = NOW_MS - 30 * DAY_MS + (i as f64 * step) as i64;
                event(format!("seed-{i}"), i, at)
            })
            .collect();
        store.insert_batch(&batch).expect("seed batch");
    }
}

fn range(days: i64) -> HistoryQuery {
    HistoryQuery {
        start_ms: Some(NOW_MS - days * DAY_MS),
        end_ms: Some(NOW_MS),
        ..HistoryQuery::default()
    }
}

fn group_query() -> HistoryQuery {
    HistoryQuery {
        time_bucket: Some(TimeBucket::Day),
        group_by: vec![GroupDimension::Model, GroupDimension::Provider],
        ..range(7)
    }
}

fn read(store: &RequestHistory, name: &str, rows: u64, sequence: u64) {
    match name {
        "count_24h" => {
            store.count(&range(1)).expect("count");
        }
        "group_7d" => {
            store.query(&group_query()).expect("group");
        }
        "detail" => {
            let id = format!("seed-{}", mix(sequence) % rows);
            store.detail(&id).expect("detail").expect("seeded row");
        }
        "totals_all" => {
            store.totals().expect("totals");
        }
        other => unreachable!("unknown read {other}"),
    }
}

fn timed(run: impl FnOnce()) -> f64 {
    let started = Instant::now();
    run();
    started.elapsed().as_secs_f64() * 1_000.0
}

/// Run `body` with a 100 rows/s writer alongside it.
fn with_writer<T>(
    store: &RequestHistory,
    next_row: &AtomicU64,
    body: impl FnOnce() -> T,
) -> (T, Vec<f64>) {
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut samples = Vec::new();
            let mut due = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let i = next_row.fetch_add(1, Ordering::Relaxed);
                let row = event(format!("live-{i}"), i, NOW_MS + i as i64);
                samples.push(timed(|| assert!(store.insert(&row).expect("live insert"))));
                due += WRITE_INTERVAL;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
            samples
        });
        let result = body();
        stop.store(true, Ordering::Relaxed);
        (result, writer.join().expect("writer"))
    })
}

fn solo(store: &RequestHistory, rows: u64, budget: Duration) -> Samples {
    let started = Instant::now();
    let mut samples = Samples::new();
    let mut sequence = 0;
    while started.elapsed() < budget {
        for name in READS {
            let ms = timed(|| read(store, name, rows, sequence));
            samples.entry(name).or_default().push(ms);
        }
        sequence += 1;
    }
    samples
}

fn concurrent(store: &RequestHistory, rows: u64, finished: impl Fn() -> bool + Sync) -> Samples {
    std::thread::scope(|scope| {
        let readers = READS.map(|name| {
            let finished = &finished;
            scope.spawn(move || {
                let mut samples = Vec::new();
                while !finished() {
                    let sequence = samples.len() as u64;
                    samples.push(timed(|| read(store, name, rows, sequence)));
                    std::thread::sleep(THINK_TIME);
                }
                (name, samples)
            })
        });
        readers
            .into_iter()
            .map(|reader| reader.join().expect("reader"))
            .collect()
    })
}

fn summary(mut samples: Vec<f64>) -> Value {
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() as f64 * q).ceil() as usize).max(1) - 1];
    json!({"n": samples.len(), "p50_ms": at(0.50), "p99_ms": at(0.99), "max_ms": at(1.0)})
}

fn report((reads, inserts): (Samples, Vec<f64>)) -> Value {
    let mut out: serde_json::Map<_, _> = reads
        .into_iter()
        .map(|(name, samples)| (name.to_string(), summary(samples)))
        .collect();
    out.insert("insert".to_string(), summary(inserts));
    Value::Object(out)
}

/// Same SQL shape the store builds for the count and group reads.
fn query_plans(path: &Path) -> Value {
    let connection = rusqlite::Connection::open(path).expect("plan connection");
    let filter = "FROM usage_events e WHERE e.occurred_at_ms >= 1 AND e.occurred_at_ms < 2";
    let plan = |sql: String| -> Vec<String> {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("plan");
        let rows = statement
            .query_map([], |row| row.get(3))
            .expect("plan rows");
        rows.collect::<Result<_, _>>().expect("plan row")
    };
    json!({
        "count_24h": plan(format!("SELECT COUNT(*) {filter}")),
        "group_7d": plan(format!(
            "SELECT (occurred_at_ms / {DAY_MS}) * {DAY_MS}, e.model, e.provider, SUM(input_tokens) \
             {filter} GROUP BY 1, 2, 3 ORDER BY 1, 2, 3 LIMIT 10001"
        )),
        "detail": plan("SELECT * FROM usage_events e WHERE e.event_id='x'".to_string()),
    })
}

fn argument(name: &str) -> Option<String> {
    let mut arguments = std::env::args().skip_while(|argument| argument != name);
    arguments.next()?;
    Some(arguments.next().expect("argument value"))
}

fn main() {
    let rows = argument("--rows").map_or(200_000, |v| v.parse().expect("--rows"));
    let seconds = argument("--seconds").map_or(10, |v| v.parse().expect("--seconds"));
    let budget = Duration::from_secs(seconds);
    let dir = std::env::temp_dir().join(format!("mahoquot-history-bench-{}", std::process::id()));
    let path = dir.join("history.sqlite");
    let HistoryState::Ready(store) = RequestHistory::open_with_config(
        &path,
        HistoryConfig {
            retention: None,
            max_size_bytes: None,
            ..HistoryConfig::default()
        },
    ) else {
        panic!("open bench database")
    };
    seed(&store, rows);
    let database_bytes = std::fs::metadata(&path).expect("database file").len();

    let next_row = AtomicU64::new(0);
    let solo = with_writer(&store, &next_row, || solo(&store, rows, budget));
    let deadline = Instant::now() + budget;
    let mixed = with_writer(&store, &next_row, || {
        concurrent(&store, rows, || Instant::now() >= deadline)
    });

    for model in 0..MODELS {
        store
            .set_model_price(&ModelPrice {
                model: format!("model-{model}"),
                version: "bench".to_string(),
                input_per_million: 3.0,
                output_per_million: 15.0,
                cached_input_per_million: 0.3,
                effective_from_ms: 0,
            })
            .expect("price");
    }
    let recomputed = AtomicBool::new(false);
    let mut backfill_ms = 0.0;
    let backfill = with_writer(&store, &next_row, || {
        std::thread::scope(|scope| {
            let job = scope.spawn(|| {
                let ms = timed(|| {
                    let updated = store.recompute_estimated_costs().expect("recompute");
                    assert!(updated >= rows, "backfill rewrote only {updated} rows");
                });
                recomputed.store(true, Ordering::Relaxed);
                ms
            });
            let samples = concurrent(&store, rows, || recomputed.load(Ordering::Relaxed));
            backfill_ms = job.join().expect("backfill");
            samples
        })
    });

    // The ranges end before the live rows begin, so these must match between builds.
    let grouped = store.query(&group_query()).expect("group");
    let result = json!({
        "rows": rows,
        "seconds_per_phase": seconds,
        "database_bytes": database_bytes,
        "results": {
            "count_24h": store.count(&range(1)).expect("count"),
            "group_7d_groups": grouped.groups.len(),
            "group_7d_requests": grouped.totals.requests,
            "group_7d_total_tokens": grouped.totals.total_tokens,
        },
        "query_plans": query_plans(&path),
        "backfill_ms": backfill_ms,
        "solo": report(solo),
        "concurrent": report(mixed),
        "backfill": report(backfill),
    });
    let text = serde_json::to_string_pretty(&result).expect("json");
    println!("{text}");
    if let Some(out) = argument("--out") {
        std::fs::write(out, text).expect("write result");
    }
    drop(store);
    std::fs::remove_dir_all(&dir).expect("remove bench database");
}
