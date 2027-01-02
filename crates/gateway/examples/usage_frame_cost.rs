//! Per-frame cost of the Interactions SSE usage hook.
//!
//! `parse_every_frame` is a full parse of each frame; `relay_hook` is the
//! function the relay calls. `*_with_sse_parser` adds the SSE framing the
//! relay performs before either of them.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use mahoquot_gateway::compat::events::SseParser;
use mahoquot_gateway::relay::{interactions_frame_usage, parse_interactions_usage};
use mahoquot_gateway::usage::ResponseTokenUsage;

struct CountingAllocator;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const FRAMES: usize = 500;
const STREAMS: usize = 2_000;
const ROUNDS: usize = 9;

fn stream_frames() -> Vec<Vec<u8>> {
    let mut frames: Vec<Vec<u8>> = (0..FRAMES - 1)
        .map(|i| {
            format!(
                r#"{{"event_type":"step.delta","event_id":"evt_{i:06}","index":0,"delta":{{"type":"text","text":" token {i} of the \"streamed\" answer\n"}}}}"#
            )
            .into_bytes()
        })
        .collect();
    frames.push(
        br#"{"event_type":"interaction.completed","interaction":{"id":"int_1","object":"interaction","model":"gemini-3-pro","status":"completed","usage":{"input_tokens":1200,"output_tokens":499,"total_tokens":1699,"cached_tokens":1024,"reasoning_tokens":64}}}"#
            .to_vec(),
    );
    frames
}

fn last_usage(
    frames: &[Vec<u8>],
    extract: impl Fn(&[u8]) -> Option<ResponseTokenUsage>,
) -> Option<ResponseTokenUsage> {
    let mut captured = None;
    for frame in frames {
        if let Some(usage) = extract(black_box(frame)) {
            captured = Some(usage);
        }
    }
    captured
}

fn split_frames(chunks: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut parser = SseParser::default();
    let mut out = Vec::new();
    for chunk in chunks {
        let mut frames = Vec::new();
        parser
            .push_raw_data(black_box(chunk), &mut frames)
            .expect("fixture is within the SSE limits");
        out.append(&mut frames);
    }
    out
}

fn measure(run: impl Fn() -> Option<ResponseTokenUsage>) -> serde_json::Value {
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    let usage = run().expect("the final frame reports usage");
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;
    assert_eq!((usage.input_tokens, usage.output_tokens), (1200, 499));

    let mut rounds: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let started = Instant::now();
            for _ in 0..STREAMS {
                black_box(run());
            }
            started.elapsed().as_nanos() as f64 / (STREAMS * FRAMES) as f64
        })
        .collect();
    rounds.sort_by(f64::total_cmp);
    let median = rounds[ROUNDS / 2];
    serde_json::json!({
        "ns_per_frame": median,
        "ns_per_frame_min": rounds[0],
        "ns_per_frame_max": rounds[ROUNDS - 1],
        "frames_per_sec": 1e9 / median,
        "allocations_per_stream": allocations,
    })
}

fn main() {
    let frames = stream_frames();
    let chunks: Vec<Vec<u8>> = frames
        .iter()
        .map(|frame| [b"data: ", frame.as_slice(), b"\n\n"].concat())
        .collect();
    let bytes: usize = frames.iter().map(Vec::len).sum();

    let report = serde_json::json!({
        "frames_per_stream": FRAMES,
        "mean_frame_bytes": bytes / FRAMES,
        "streams_per_round": STREAMS,
        "rounds": ROUNDS,
        "parse_every_frame": measure(|| last_usage(&frames, parse_interactions_usage)),
        "relay_hook": measure(|| last_usage(&frames, interactions_frame_usage)),
        "parse_every_frame_with_sse_parser":
            measure(|| last_usage(&split_frames(&chunks), parse_interactions_usage)),
        "relay_hook_with_sse_parser":
            measure(|| last_usage(&split_frames(&chunks), interactions_frame_usage)),
    });
    println!("{report:#}");
}
