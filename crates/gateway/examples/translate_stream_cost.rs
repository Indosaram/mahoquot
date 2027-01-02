//! CPU and allocation cost of translating one Anthropic SSE stream into OpenAI
//! chunks: each stage alone, all stages together, and the real
//! `streaming_body` the relay serves.
//!
//! `cargo run --release -p mahoquot-gateway --example translate_stream_cost`

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::Hasher;
use std::hint::black_box;
use std::time::Instant;

use bytes::Bytes;
use http_body_util::BodyExt;
use mahoquot_gateway::compat::claude::AnthropicDecoder;
use mahoquot_gateway::compat::events::{CodexEvent, SseParser};
use mahoquot_gateway::compat::render::ChunkRenderer;
use mahoquot_gateway::compat::{
    streaming_body, Protocol, ProtocolSession, ReplyShape, StreamingBodyParams,
};
use serde_json::json;

const FRAMES: usize = 500;
const STREAMS_PER_ROUND: usize = 400;
const ROUNDS: usize = 9;
const MODEL: &str = "claude-opus-5-5";
const CREATED: i64 = 1_798_761_600;

/// Counts on the allocating thread only, so the count costs no atomics.
struct CountingAllocator;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get() + 1));
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get() + 1));
        System.realloc(ptr, layout, size)
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The JSON payloads of a 500-frame text answer.
fn payloads() -> Vec<String> {
    let words = [
        "The",
        " gateway",
        " translates",
        " each",
        " frame",
        ",",
        " then",
        " flushes",
        " it.",
        "\n\n",
        "- `render`",
        " \"quoted\"",
        " 한국어",
        " ok 🚀",
        " fn main() {\n    ",
        "}",
    ];
    let mut out = vec![
        json!({"type":"message_start","message":{"id":"msg_01BenchStream","type":"message","role":"assistant","model":MODEL,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1200,"cache_creation_input_tokens":300,"cache_read_input_tokens":45000,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"ping"}),
    ];
    let tail = [
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1480}}),
        json!({"type":"message_stop"}),
    ];
    for i in 0..FRAMES - out.len() - tail.len() {
        let text: String = (0..3)
            .map(|k| words[(i * 7 + k * 5) % words.len()])
            .collect();
        out.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}));
    }
    out.extend(tail);
    out.iter().map(ToString::to_string).collect()
}

fn framing(wire: &[Bytes]) {
    let mut parser = SseParser::default();
    for chunk in wire {
        parser
            .push_frames(chunk, |frame| {
                black_box(frame);
            })
            .expect("in limits");
    }
}

fn decode(payloads: &[String]) {
    let mut decoder = AnthropicDecoder::new();
    for payload in payloads {
        let mut events = Vec::new();
        decoder.decode(payload.as_bytes(), &mut events);
        black_box(&events);
    }
}

fn render(events: Vec<CodexEvent>) {
    let mut renderer = ChunkRenderer::new(MODEL.into(), CREATED, true);
    for event in events {
        black_box(renderer.render(event));
    }
}

/// The per-chunk work of `streaming_body` without its async plumbing.
fn translate(wire: &[Bytes], mut sink: impl FnMut(&[u8])) {
    let mut parser = SseParser::default();
    let mut decoder = AnthropicDecoder::new();
    let mut renderer = ChunkRenderer::new(MODEL.into(), CREATED, true);
    let mut pending = VecDeque::new();
    for chunk in wire {
        let mut events = Vec::new();
        parser
            .push_frames(chunk, |frame| decoder.decode(frame, &mut events))
            .expect("in limits");
        for event in events {
            pending.extend(renderer.render(event));
        }
        while let Some(frame) = pending.pop_front() {
            sink(&frame);
        }
    }
}

async fn relay_body(wire: &[Bytes]) {
    let mut chunks = wire.to_vec().into_iter();
    let mut body = streaming_body(StreamingBodyParams {
        first: chunks.next().expect("first chunk"),
        upstream: Box::pin(futures::stream::iter(chunks.map(Ok))),
        model: MODEL.into(),
        created: CREATED,
        include_usage: true,
        shape: ReplyShape::Chat,
        session: ProtocolSession {
            protocol: Protocol::Anthropic,
            cursor_reply: None,
            replay: None,
            gemini_tool_names: None,
        },
        upstream_capture: None,
        devin_outcome: None,
    });
    while let Some(frame) = body.frame().await {
        black_box(frame.expect("body frame"));
    }
}

/// Times `run` over inputs made by `setup` outside the clock.
fn measure<T>(mut setup: impl FnMut() -> T, mut run: impl FnMut(T)) -> serde_json::Value {
    let input = setup();
    let before = ALLOCS.with(Cell::get);
    run(input);
    let allocs = ALLOCS.with(Cell::get) - before;

    let mut rounds: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let inputs: Vec<T> = (0..STREAMS_PER_ROUND).map(|_| setup()).collect();
            let started = Instant::now();
            inputs.into_iter().for_each(&mut run);
            started.elapsed().as_nanos() as f64 / (STREAMS_PER_ROUND * FRAMES) as f64
        })
        .skip(1)
        .collect();
    rounds.sort_by(f64::total_cmp);
    let median = (rounds[rounds.len() / 2 - 1] + rounds[rounds.len() / 2]) / 2.0;
    json!({
        "ns_per_frame": median,
        "ns_per_frame_min": rounds[0],
        "ns_per_frame_max": rounds[rounds.len() - 1],
        "frames_per_sec": 1e9 / median,
        "allocs_per_frame": allocs as f64 / FRAMES as f64,
    })
}

fn main() {
    let payloads = payloads();
    let wire: Vec<Bytes> = payloads
        .iter()
        .map(|payload| {
            let kind = payload.split('"').nth(3).expect("event type");
            Bytes::from(format!("event: {kind}\ndata: {payload}\n\n"))
        })
        .collect();
    let mut events = Vec::new();
    let mut decoder = AnthropicDecoder::new();
    for payload in &payloads {
        decoder.decode(payload.as_bytes(), &mut events);
    }
    // Equal digests across two builds mean byte-identical client output.
    let (mut digest, mut output_bytes) = (DefaultHasher::new(), 0);
    translate(&wire, |frame| {
        digest.write(frame);
        output_bytes += frame.len();
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");

    let report = json!({
        "frames_per_stream": wire.len(),
        "streams_per_round": STREAMS_PER_ROUND,
        "rounds_kept": ROUNDS - 1,
        "output_bytes": output_bytes,
        "output_digest": format!("{:016x}", digest.finish()),
        "framing": measure(|| (), |()| framing(&wire)),
        "decode": measure(|| (), |()| decode(&payloads)),
        "render": measure(|| events.clone(), render),
        "translate": measure(|| (), |()| translate(&wire, |frame| { black_box(frame); })),
        "streaming_body": measure(|| (), |()| runtime.block_on(relay_body(&wire))),
    });
    println!("{report:#}");
}
