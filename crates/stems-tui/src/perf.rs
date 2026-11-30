//! The dashboard with a large stem set and a full log ring: fixtures, the
//! regression test of the terminal loop under a flood, and measurements.
//!
//! The measurements are `#[ignore]`d (they print timings):
//!
//! ```text
//! cargo test -p stems-tui --release perf:: -- --ignored --nocapture
//! ```
//!
//! [`bulk_up_against_a_daemon`] needs a running daemon and is skipped by
//! that filter unless `STEMS_PERF_SOCKET` is set (see its docs).

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stems_api::{Event, StatusResult, StatusSummary, StemStatus};
use stems_core::logs::LogRecord;

use crate::logs::LOG_RING;
use crate::model::{AttachMode, Model, Msg, RpcResult, ViewKind};
use crate::prefs::Prefs;
use crate::update::update;
use crate::view::view;

pub(crate) fn stem_name(i: usize) -> String {
    format!("svc-{i:03}")
}

fn stem(i: usize, state: &str) -> StemStatus {
    let glyph = match state {
        "healthy" => "healthy",
        "stopped" => "stopped",
        _ => "transitioning",
    };
    serde_json::from_value(json!({
        "name": stem_name(i), "type": "process", "state": state, "glyph": glyph,
        "reason": Value::Null, "pid": 1000 + i, "pgid": 1000 + i,
        "ports": [{"name": "http", "port": 20000 + i, "auto": false}],
        "uptime_s": 3, "started_at": null, "restarts": 0,
        "health": null, "error": null
    }))
    .expect("stem status")
}

pub(crate) fn status(n: usize, state: &str) -> StatusResult {
    let stems: Vec<StemStatus> = (0..n).map(|i| stem(i, state)).collect();
    let summary = StatusSummary::of(&stems);
    StatusResult { stems, summary }
}

pub(crate) fn log(i: usize, stems: usize) -> LogRecord {
    serde_json::from_value(json!({
        "ts": (chrono::DateTime::parse_from_rfc3339("2026-09-26T12:00:00Z").unwrap()
            + chrono::Duration::milliseconds(i as i64)).to_rfc3339(),
        "stem": stem_name(i % stems.max(1)), "stream": "out", "tag": null,
        "level": if i.is_multiple_of(7) { json!("warn") } else { json!("info") },
        "text": format!("startup line {i}: listening on 127.0.0.1, warming caches, all good"),
        "fields": null
    }))
    .expect("log record")
}

pub(crate) fn state_event(seq: u64, stems: usize) -> Event {
    let (from, to) = if seq.is_multiple_of(2) {
        ("starting", "healthy")
    } else {
        ("pending", "starting")
    };
    serde_json::from_value(json!({
        "ts": "2026-09-26T12:00:00Z", "seq": seq, "kind": "stem.state",
        "stem": stem_name(seq as usize % stems.max(1)), "from": from, "to": to,
        "reason": null, "actor": "daemon", "data": {}
    }))
    .expect("event")
}

/// The dependency shape of [`big_model`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shape {
    /// Layers of 25 stems, each depending on two stems of the layer before.
    Layered,
    /// One long chain with fan-in (as many columns as stems).
    Deep,
}

fn deps(i: usize, shape: Shape) -> Vec<String> {
    let on: [Option<usize>; 2] = match shape {
        Shape::Deep => [i.checked_sub(1), i.checked_sub(10)],
        Shape::Layered => {
            let (layer, k) = (i / 25, i % 25);
            match layer.checked_sub(1) {
                Some(l) => [Some(l * 25 + k), Some(l * 25 + (k + 7) % 25)],
                None => [None, None],
            }
        }
    };
    on.into_iter().flatten().map(stem_name).collect()
}

/// `n` stems in `view`, the split log pane open and `lines` merged log
/// lines in the ring.
pub(crate) fn big_model(n: usize, lines: usize, view_kind: ViewKind, shape: Shape) -> Model {
    let mut m = Model::new(AttachMode::Attach, Prefs::default(), Some(view_kind));
    m.size = (200, 60);
    update(&mut m, Msg::Status(Box::new(status(n, "starting"))));
    let names: Vec<String> = (0..n).map(stem_name).collect();
    let stems = (0..n)
        .map(|i| {
            crate::graph::GraphStem::from_config(
                &stem_name(i),
                &json!({"type": "process", "depends_on": deps(i, shape)}),
            )
        })
        .collect();
    update(
        &mut m,
        Msg::Rpc(RpcResult::Graph {
            names,
            result: Ok(stems),
        }),
    );
    if view_kind != ViewKind::Logs {
        m.log_pane.visible = true;
    }
    // Settle the subscription the reducer asks for, then fill the ring.
    update(&mut m, Msg::Tick);
    let generation = m.log_pane.generation;
    for i in 0..lines {
        update(
            &mut m,
            Msg::Log {
                generation,
                record: Box::new(log(i, n)),
            },
        );
    }
    m
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// Per-frame cost (view + buffer diff into a `TestBackend`) and the
/// per-message reducer cost, 150 stems and a full ring.
#[test]
#[ignore = "measurement: prints timings"]
fn frame_and_update_cost() {
    for (kind, shape) in [
        (ViewKind::Table, Shape::Layered),
        (ViewKind::Graph, Shape::Layered),
        (ViewKind::Graph, Shape::Deep),
        (ViewKind::Logs, Shape::Layered),
    ] {
        let mut m = big_model(150, LOG_RING, kind, shape);
        assert_eq!(m.log_pane.ring.len(), LOG_RING);
        let backend = ratatui::backend::TestBackend::new(200, 60);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        let generation = m.log_pane.generation;
        let mut frames = Vec::new();
        for i in 0..60 {
            // A new line and a state change per frame, as during a bulk
            // `up` (the pane scrolls, a glyph changes).
            update(
                &mut m,
                Msg::Log {
                    generation,
                    record: Box::new(log(LOG_RING + i, 150)),
                },
            );
            update(&mut m, Msg::Event(Box::new(state_event(i as u64, 150))));
            let t = Instant::now();
            term.draw(|f| view(&m, f)).unwrap();
            frames.push(t.elapsed());
        }
        let n = 20_000;
        let logs: Vec<Msg> = (0..n)
            .map(|i| Msg::Log {
                generation,
                record: Box::new(log(i, 150)),
            })
            .collect();
        let t = Instant::now();
        for msg in logs {
            update(&mut m, msg);
        }
        let per_log = t.elapsed() / n as u32;
        let events: Vec<Msg> = (0..n)
            .map(|i| Msg::Event(Box::new(state_event(i as u64, 150))))
            .collect();
        let t = Instant::now();
        for msg in events {
            update(&mut m, msg);
        }
        let per_event = t.elapsed() / n as u32;
        println!(
            "{kind:?} ({shape:?}): frame median {:?} (min {:?}, max {:?}); update per Log {per_log:?}, per Event {per_event:?}",
            median(frames.clone()),
            frames.iter().min().unwrap(),
            frames.iter().max().unwrap(),
        );
    }
}

// ---------------------------------------------------------------------------
// The terminal loop under a flood (`runner::drive` on a `TestBackend`)

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::mpsc;

use crate::model::{Outcome, SignalKind};
use crate::pacing::Pacing;
use crate::runner::{LoopStats, Queues, drive};

fn key(c: char) -> Msg {
    Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

/// What a [`flood`] run saw.
#[derive(Clone, Copy, Debug, Default)]
struct FloodRun {
    /// Frames drawn until the last background message was on screen.
    frames: u64,
    /// Messages applied by then.
    messages: u64,
    /// Messages applied between sending the key and the frame showing it.
    key_behind: u64,
    /// From sending the key to the frame showing it.
    key_latency: Duration,
    /// From the first frame to the frame showing the last message.
    total: Duration,
}

/// Run the terminal loop on `model` with `logs` log records and `events`
/// state events already queued; after the first frame a `?` key is sent
/// (behind the backlog on the one queue with `single_queue`, as before the
/// input queue existed). Ends once a frame showed the last log line and
/// the key's effect.
async fn flood(
    mut model: Model,
    logs: usize,
    events: usize,
    pacing: Pacing,
    single_queue: bool,
) -> FloodRun {
    let stems = model.stems.len();
    let before = model.log_pane.ring.len();
    let generation = model.log_pane.generation;
    let (tx, background) = mpsc::unbounded_channel();
    let (input_tx, input) = mpsc::unbounded_channel();
    let every = (logs / events.max(1)).max(1);
    for i in 0..logs {
        let record = Box::new(log(before + i, stems));
        tx.send(Msg::Log { generation, record }).unwrap();
        if i.is_multiple_of(every) && i / every < events {
            let e = state_event((i / every) as u64, stems);
            tx.send(Msg::Event(Box::new(e))).unwrap();
        }
    }
    // The last line: the run ends when a frame shows it.
    let mut last = log(before + logs, stems);
    last.text = "the last line".into();
    let record = Box::new(last);
    tx.send(Msg::Log { generation, record }).unwrap();

    let (w, h) = model.size;
    let backend = ratatui::backend::TestBackend::new(w, h);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    let mut queues = Queues { input, background };
    let mut run = FloodRun::default();
    let mut started: Option<Instant> = None;
    let mut key_sent: Option<(Instant, u64)> = None;
    let mut key_seen = false;
    let mut done = false;
    let drawn = |m: &Model, stats: LoopStats| {
        let now = Instant::now();
        let start = *started.get_or_insert(now);
        match key_sent {
            None => {
                let to = if single_queue { &tx } else { &input_tx };
                to.send(key('?')).unwrap();
                key_sent = Some((now, stats.messages));
            }
            Some((at, messages)) if m.help && !key_seen => {
                key_seen = true;
                run.key_latency = now - at;
                run.key_behind = stats.messages - messages;
            }
            Some(_) => {}
        }
        let shown = m
            .log_pane
            .ring
            .iter()
            .next_back()
            .is_some_and(|l| l.record.text == "the last line");
        if shown && key_seen && !done {
            done = true;
            run.frames = stats.frames;
            run.messages = stats.messages;
            run.total = now - start;
            input_tx.send(Msg::Signal(SignalKind::Terminate)).unwrap();
        }
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(600),
        drive(
            &mut term,
            &mut model,
            &mut queues,
            pacing,
            |_| None,
            async |_, _| Ok(Err("no editor in this test".to_string())),
            drawn,
        ),
    )
    .await
    .expect("the loop drew the last message and ended")
    .expect("no terminal error");
    assert_eq!(outcome, Outcome::Detach);
    assert!(key_seen, "a frame showed the help overlay");
    run
}

/// The regression: a backlog of log records and events costs a few
/// frames, not one per message; a key is applied and drawn ahead of the
/// backlog; the last message ends up on screen.
#[tokio::test]
async fn a_flood_is_batched_and_input_is_not_queued_behind_it() {
    let (logs, events) = (6_000, 400);
    let model = big_model(100, 0, ViewKind::Table, Shape::Layered);
    let run = flood(model, logs, events, Pacing::default(), false).await;
    assert!(
        run.messages > (logs + events) as u64,
        "every message was applied: {run:?}"
    );
    assert!(
        run.frames * 20 < run.messages,
        "far fewer frames than messages: {run:?}"
    );
    assert_eq!(
        run.key_behind, 1,
        "the key was applied before anything queued, and drawn at once: {run:?}"
    );
}

/// Before/after: the same flood through the loop with the batching off
/// and the key on the background queue (the old loop), then as shipped.
#[tokio::test]
#[ignore = "measurement: prints timings"]
async fn flood_before_and_after() {
    for kind in [ViewKind::Table, ViewKind::Graph, ViewKind::Logs] {
        for (name, pacing, single) in [
            (
                "before (frame per message, one queue)",
                Pacing::unbatched(),
                true,
            ),
            ("after  (batched, input queue)", Pacing::default(), false),
        ] {
            let model = big_model(150, LOG_RING, kind, Shape::Layered);
            let run = flood(model, 10_000, 600, pacing, single).await;
            println!(
                "{kind:?} {name}: key shown after {:?} ({} messages applied first), \
                 {} frames for {} messages, backlog on screen after {:?}",
                run.key_latency,
                run.key_behind - 1,
                run.frames,
                run.messages,
                run.total
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The loop against a real daemon during a bulk `up`

/// Percentiles of `v` as text.
fn spread(mut v: Vec<Duration>) -> String {
    if v.is_empty() {
        return "none".into();
    }
    v.sort();
    let at = |p: usize| v[(v.len() - 1) * p / 100];
    format!(
        "n={} median {:?} p95 {:?} max {:?}",
        v.len(),
        at(50),
        at(95),
        at(100)
    )
}

/// The dashboard loop (on a `TestBackend`, on a current-thread runtime as
/// in the CLI) against a running daemon while every stem of its workspace
/// is brought up. Prints the latency of a key
/// probe (from sending `?` to the frame showing its effect), the latency
/// of the `status` refreshes and the frame/message counts.
///
/// * `STEMS_PERF_SOCKET`: the daemon's socket (required);
/// * `STEMS_PERF_PACING`: `after` (default) or `before` (a frame per
///   message, keys on the background queue);
/// * `STEMS_PERF_UP`: `other` (default: `up` from a second client, as
///   `stems up` does), `tui` (`up` as a dashboard action) or `tui-shared`
///   (the action on the dashboard client's own connection, as it was
///   before actions got a connection of their own);
/// * `STEMS_PERF_VIEW`: `logs` (default, merged), `graph` or `table`.
#[tokio::test]
#[ignore = "measurement: needs a daemon (STEMS_PERF_SOCKET)"]
async fn bulk_up_against_a_daemon() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use stems_api::client::{Client, ClientOptions};

    use crate::actions::Action;
    use crate::model::Cmd;
    use crate::runner::{exec, subscribe_logs};

    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let Some(socket) = env("STEMS_PERF_SOCKET") else {
        println!("bulk_up_against_a_daemon: STEMS_PERF_SOCKET is not set, skipped");
        return;
    };
    let before = env("STEMS_PERF_PACING").as_deref() == Some("before");
    let up_from = env("STEMS_PERF_UP").unwrap_or_else(|| "other".into());
    let up_in_tui = up_from != "other";
    let up_shared = up_from == "tui-shared";
    let view_kind = match env("STEMS_PERF_VIEW").as_deref() {
        Some("graph") => ViewKind::Graph,
        Some("table") => ViewKind::Table,
        _ => ViewKind::Logs,
    };
    let connect = async |actor: &str| {
        Arc::new(
            Client::connect(&socket, ClientOptions::new(actor))
                .await
                .expect("connect"),
        )
    };
    let client = connect("tui:perf").await;

    let mut model = Model::new(AttachMode::Attach, Prefs::default(), Some(view_kind));
    model.size = (200, 60);
    if view_kind == ViewKind::Logs {
        model.log_pane.merged = true;
    } else {
        model.log_pane.visible = true;
    }
    let (tx, background) = mpsc::unbounded_channel();
    let (input_tx, input) = mpsc::unbounded_channel();
    let mut queues = Queues { input, background };
    {
        let (c, tx) = (client.clone(), tx.clone());
        let mut events = c.subscribe_events(None).await.expect("events");
        tokio::spawn(async move {
            use futures::StreamExt;
            while let Some(e) = events.next().await {
                let _ = tx.send(Msg::Event(Box::new(e)));
            }
        });
    }

    // (when it was sent, how long it took)
    let status_times: Arc<Mutex<Vec<(Duration, Duration)>>> = Arc::default();
    let origin = Instant::now();
    let mut log_task: Option<tokio::task::JoinHandle<()>> = None;
    let run = |cmds: Vec<Cmd>| {
        for cmd in cmds {
            let (c, tx, times) = (client.clone(), tx.clone(), status_times.clone());
            match cmd {
                Cmd::Exit(_) | Cmd::Copy { .. } | Cmd::SavePref { .. } | Cmd::OpenEditor { .. } => {
                }
                Cmd::SubscribeLogs(sub) => {
                    if let Some(h) = log_task.take() {
                        h.abort();
                    }
                    log_task = Some(tokio::spawn(async move {
                        if let Ok(h) = subscribe_logs(&c, &sub, tx).await {
                            let _ = h.await;
                        }
                    }));
                }
                cmd => {
                    tokio::spawn(async move {
                        let t = Instant::now();
                        let msg = exec(&c, &cmd).await;
                        if cmd == Cmd::RefreshStatus {
                            times.lock().unwrap().push((t - origin, t.elapsed()));
                        }
                        if let Some(m) = msg {
                            let _ = tx.send(m);
                        }
                    });
                }
            }
        }
        None
    };

    // The key probe: `?` toggles the help overlay; the next one is sent
    // 100 ms after a frame showed the previous one.
    let loaded = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let probe: Arc<Mutex<Option<Instant>>> = Arc::default();
    let seen = Arc::new(tokio::sync::Notify::new());
    let key_times: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let up_time: Arc<Mutex<Option<Duration>>> = Arc::default();
    {
        let (loaded, finished, probe, seen) = (
            loaded.clone(),
            finished.clone(),
            probe.clone(),
            seen.clone(),
        );
        let (tx, input_tx, up_time) = (tx.clone(), input_tx.clone(), up_time.clone());
        let up_client = if up_in_tui {
            client.clone()
        } else {
            connect("cli:perf").await
        };
        tokio::spawn(async move {
            while !loaded.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (done, up_tx) = (finished.clone(), tx.clone());
            tokio::spawn(async move {
                let (finished, tx) = (done, up_tx);
                let t = Instant::now();
                let action = Action::UpAll { profile: None };
                let msg = if up_shared {
                    let result = up_client
                        .call_with_timeout::<Value>(
                            action.method(),
                            action.params(),
                            crate::actions::ACTION_TIMEOUT,
                        )
                        .await
                        .map_err(Box::new);
                    Some(Msg::Rpc(RpcResult::Action { action, result }))
                } else {
                    exec(&up_client, &Cmd::Action(action)).await
                };
                *up_time.lock().unwrap() = Some(t.elapsed());
                if let (true, Some(m)) = (up_in_tui, msg) {
                    let _ = tx.send(m);
                }
                // Let the tail of the logs through, then stop probing.
                tokio::time::sleep(Duration::from_secs(2)).await;
                finished.store(true, Ordering::SeqCst);
            });
            while !finished.load(Ordering::SeqCst) {
                *probe.lock().unwrap() = Some(Instant::now());
                let to = if before { &tx } else { &input_tx };
                let _ = to.send(key('?'));
                seen.notified().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let _ = input_tx.send(Msg::Signal(SignalKind::Terminate));
        });
    }
    let mut help = false;
    let mut last = LoopStats::default();
    let drawn = |m: &Model, stats: LoopStats| {
        last = stats;
        if m.loaded {
            loaded.store(true, Ordering::SeqCst);
        }
        if m.help != help {
            help = m.help;
            if let Some(at) = probe.lock().unwrap().take() {
                key_times.lock().unwrap().push(at.elapsed());
                seen.notify_one();
            }
        }
    };
    let pacing = if before {
        Pacing::unbatched()
    } else {
        Pacing::default()
    };
    let backend = ratatui::backend::TestBackend::new(200, 60);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    let started = Instant::now();
    let outcome = drive(
        &mut term,
        &mut model,
        &mut queues,
        pacing,
        run,
        async |_, _| Ok(Err("no editor in this test".to_string())),
        drawn,
    )
    .await
    .expect("no terminal error");
    assert_eq!(outcome, Outcome::Detach);
    let states: std::collections::BTreeMap<String, usize> =
        model.stems.iter().fold(Default::default(), |mut m, s| {
            *m.entry(s.state.to_string()).or_default() += 1;
            m
        });
    println!(
        "{view_kind:?}, pacing {}, up from {}: {} stems {states:?}, {} log lines in the ring",
        if before { "before" } else { "after" },
        match up_from.as_str() {
            "tui-shared" => "the dashboard client's connection",
            "tui" => "the dashboard (a connection of its own)",
            _ => "another client",
        },
        model.stems.len(),
        model.log_pane.ring.len(),
    );
    println!(
        "  up took {:?}; loop ran {:?}: {} frames, {} messages",
        up_time.lock().unwrap().unwrap_or_default(),
        started.elapsed(),
        last.frames,
        last.messages
    );
    println!(
        "  key -> frame: {}",
        spread(key_times.lock().unwrap().clone())
    );
    let status = status_times.lock().unwrap().clone();
    println!(
        "  status RPC:   {}",
        spread(status.iter().map(|s| s.1).collect())
    );
    let series: Vec<String> = status
        .iter()
        .map(|(at, took)| format!("{:.1}s:{}ms", at.as_secs_f64(), took.as_millis()))
        .collect();
    println!("  status RPC over time: {}", series.join(" "));
}
