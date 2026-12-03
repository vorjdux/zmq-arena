//! zmq-arena target wrapper: zmq.rs (the `zeromq` crate, pure-Rust `ZeroMQ` on Tokio).
//!
//! All five kinds over the trait-based `zeromq` 0.7 API. The crate's sockets take
//! a full endpoint string ("tcp://host:port", "<ipc:///path>") and manage peer
//! accept/connect internally, so one bind fair-queues (PULL) or load-balances
//! (PUSH) across N connected peers; there is no manual accept loop as in the
//! lower-level engines.
//!
//! Role and bind contract, set by the orchestrator (see targets/README.md):
//!   throughput  PULL(sub) binds,  PUSH(pub) connects
//!   latency     REP(sub) binds,   REQ(pub) connects
//!   pubsub      PUB(pub) binds,   SUB(sub) connect    (--bind on pub)
//!   fanout      PUSH(pub) binds,  PULL(sub) connect   (--bind on pub)
//!   fanin       PULL(sub) binds,  PUSH(pub) connect   (--bind on sub)
//!
//! Fan-out and fan-in were rejected up front under 0.6, where a bound PUSH did
//! not round-robin to connecting PULL peers and a bound PULL did not fair-queue
//! across several connecting PUSH peers (both hung against this topology). 0.7
//! reworked the send path around bounded per-peer writer queues; a standalone
//! probe against 0.7.0 (one bound PUSH to two PULLs, two PUSH peers to one bound
//! PULL, 10k messages each) delivered every message, split evenly on fan-out,
//! so both kinds are implemented now.
//!
//! Duration-based kinds are TCP only, matching the orchestrator, which rejects
//! multi-peer cells on non-TCP transports.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::{Parser, ValueEnum};
use futures_util::StreamExt;
use zeromq::prelude::*;
use zeromq::{PubSocket, PullSocket, PushSocket, RepSocket, ReqSocket, SubSocket, ZmqMessage};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Role {
    Pub,
    Sub,
}

#[derive(Parser, Debug)]
#[command(name = "zeromq-rs-target", version, about = "zmq-arena zmq.rs wrapper")]
struct Cli {
    #[arg(long, value_enum)]
    role: Role,
    #[arg(long, default_value = "throughput")]
    kind: String,
    #[arg(long)]
    transport: String,
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    payload_bytes: u32,
    #[arg(long)]
    messages: u64,
    #[arg(long, default_value_t = 0)]
    warmup: u64,
    #[arg(long)]
    peers: Option<u32>,
    #[arg(long, default_value = "default")]
    variant: String,
    /// Present on the binding side of a multi-peer kind.
    #[arg(long)]
    bind: bool,
    /// Measurement window for duration-based kinds (pubsub/fanout/fanin).
    #[arg(long, default_value_t = 0.0)]
    duration_secs: f64,
    /// Accepted and ignored; zmq.rs tuning knobs are not wired yet.
    #[arg(long = "knob")]
    knobs: Vec<String>,
}

/// One-line JSON classification the orchestrator captures into each record. The
/// engine version is read from Cargo.lock at build time (see build.rs).
fn describe() -> String {
    // zmq.rs picks its runtime at compile time, so this binary reports whichever
    // one it was built with. Both drive epoll on Linux (tokio through mio,
    // async-std through polling) and both are multi-threaded executors, so the
    // difference these two series measure is the reactor and scheduler, not the
    // IO model or the protocol code.
    #[cfg(feature = "tokio-rt")]
    let runtime = "tokio";
    #[cfg(feature = "async-std-rt")]
    let runtime = "async_std";
    #[cfg(feature = "async-dispatcher-rt")]
    let runtime = "async_dispatcher";
    format!(
        concat!(
            "{{\"engine\":\"zmq.rs\",\"lib_version\":\"{}\",\"binding_version\":null,",
            "\"lib_language\":\"Rust\",\"impl\":\"native\",\"ffi_to\":null,",
            "\"language\":\"Rust\",\"concurrency\":\"async\",\"threading\":\"multi\",",
            "\"io\":\"epoll\",\"runtime\":\"{}\"}}"
        ),
        env!("ENGINE_VERSION"),
        runtime
    )
}

/// IO lanes this wrapper is allowed, from `--knob io_threads=N`.
///
/// Without it a tokio runtime silently sizes itself to the whole machine while
/// libzmq sat on its default of one IO thread, so a PUB/SUB cell with 32
/// subscribers compared one engine's single lane against another's four. The
/// lane count is a first-class part of the configuration being measured, so the
/// matrix states it and every engine gets the same budget.
fn io_threads(knobs: &[String]) -> usize {
    knobs
        .iter()
        .filter_map(|k| k.split_once('='))
        .find(|(k, _)| *k == "io_threads")
        .and_then(|(_, v)| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1)
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("describe") {
        println!("{}", describe());
        return Ok(());
    }
    let cli = Cli::parse();
    eprintln!(
        "zeromq-rs-target: role={:?} kind={} transport={} endpoint={} payload={}B msgs={} warmup={} variant={}",
        cli.role,
        cli.kind,
        cli.transport,
        cli.endpoint,
        cli.payload_bytes,
        cli.messages,
        cli.warmup,
        cli.variant
    );

    let lanes = io_threads(&cli.knobs);
    block_on_runtime(lanes, run(cli))
}

/// Drive the wrapper's future on whichever runtime this binary was built with,
/// with `lanes` IO threads so every engine in the grid gets the same budget.
#[cfg(feature = "tokio-rt")]
fn block_on_runtime<F: std::future::Future<Output = Result<()>>>(
    lanes: usize,
    fut: F,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(lanes)
        .enable_all()
        .build()?;
    rt.block_on(fut)
}

/// async-std sizes its pool from `ASYNC_STD_THREAD_COUNT`, read once when the
/// pool is first touched, so it has to be set before anything else runs.
#[cfg(feature = "async-std-rt")]
fn block_on_runtime<F: std::future::Future<Output = Result<()>>>(
    lanes: usize,
    fut: F,
) -> Result<()> {
    // SAFETY: single-threaded at this point; no other thread can be reading the
    // environment while we set it.
    unsafe {
        std::env::set_var("ASYNC_STD_THREAD_COUNT", lanes.to_string());
    }
    async_std::task::block_on(fut)
}

/// async-dispatcher does not own an executor: it dispatches tasks to one the
/// host application installs, which is the point of it (Zed hands scheduling to
/// its platform event loop). A benchmark peer has no host loop, so it installs
/// the crate's own `thread_dispatcher`, a single worker thread draining a
/// channel of runnables. Spawned work therefore runs on that one thread while
/// this thread blocks on the result.
/// async-dispatcher's `thread_dispatcher` is a single worker draining a queue,
/// so its lane count is fixed at one and `lanes` has nothing to size.
#[cfg(feature = "async-dispatcher-rt")]
fn block_on_runtime<F: std::future::Future<Output = Result<()>>>(
    _lanes: usize,
    fut: F,
) -> Result<()> {
    async_dispatcher::set_dispatcher(async_dispatcher::thread_dispatcher());
    async_dispatcher::block_on(fut)
}

async fn run(cli: Cli) -> Result<()> {
    let payload = ZmqMessage::from(vec![b'x'; cli.payload_bytes as usize]);
    let ep = cli.endpoint.as_str();
    let role = cli.role;
    let duration = Duration::from_secs_f64(cli.duration_secs);
    match cli.kind.as_str() {
        "throughput" => run_throughput(role, ep, cli.messages, cli.warmup, &payload).await,
        "latency" => run_latency(role, ep, cli.messages, cli.warmup, &payload).await,
        "pubsub" => run_pubsub(role, ep, duration, &payload).await,
        "fanout" => run_fanout(role, ep, duration, &payload).await,
        "fanin" => run_fanin(role, ep, duration, &payload).await,
        other => bail!("zmq.rs: kind '{other}' not implemented"),
    }
}

// ── throughput (PUSH/PULL) ──────────────────────────────────────────────────

/// PUSH connects and sends `messages + warmup` messages; PULL binds, drains the
/// `warmup` prefix untimed, then times only the `messages` steady-state block and
/// prints `THROUGHPUT <messages> <elapsed_secs>`. Timing the measured block inside
/// the target (not the orchestrator's wall clock) keeps process spawn, the
/// connection handshake, and the warmup transfer out of the rate. zmq.rs applies
/// its own back-pressure, so the send loop blocks on the socket HWM rather than
/// dropping.
async fn run_throughput(
    role: Role,
    ep: &str,
    messages: u64,
    warmup: u64,
    payload: &ZmqMessage,
) -> Result<()> {
    match role {
        Role::Sub => {
            let mut pull = PullSocket::new();
            pull.bind(ep).await?;
            for _ in 0..warmup {
                pull.recv().await?;
            }
            // Warmup drained; start the clock and time only the steady-state block.
            let t0 = Instant::now();
            for _ in 0..messages {
                pull.recv().await?;
            }
            let elapsed = t0.elapsed().as_secs_f64().max(1e-9);
            println!("THROUGHPUT {messages} {elapsed:.6}");
        }
        Role::Pub => {
            let mut push = PushSocket::new();
            let mut events = push.monitor();
            push.connect(ep).await?;
            for _ in 0..(messages + warmup) {
                push.send(payload.clone()).await?;
            }
            // 0.7 send only means the message is in the per-peer writer queue,
            // not that it was written, and the crate has no linger or flush. Exiting
            // here dropped the queue's tail: the IPC throughput cell hung with
            // the PULL short of its count. Linger the way libzmq does by default
            // instead: hold the socket until the PULL, which leaves only after
            // counting every message, disconnects. 0.7 does not emit Disconnected
            // to a PUSH monitor on a smoke-test host, so the wait is also capped by
            // a watchdog under the orchestrator's 5 s producer grace. The writer
            // queue is bounded, so its tail drains in far less than 3 s.
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_secs(3));
                std::process::exit(0);
            });
            while let Some(event) = events.next().await {
                if matches!(event, zeromq::SocketEvent::Disconnected(_)) {
                    break;
                }
            }
        }
    }
    Ok(())
}

// ── latency (REQ/REP) ───────────────────────────────────────────────────────

/// REP binds and echoes until the peer disconnects. REQ connects, runs `warmup`
/// untimed round-trips, then times `messages` and prints the quantiles the
/// orchestrator parses.
async fn run_latency(
    role: Role,
    ep: &str,
    messages: u64,
    warmup: u64,
    payload: &ZmqMessage,
) -> Result<()> {
    match role {
        Role::Sub => {
            let mut rep = RepSocket::new();
            rep.bind(ep).await?;
            loop {
                let Ok(msg) = rep.recv().await else { break }; // client gone
                if rep.send(msg).await.is_err() {
                    break;
                }
            }
        }
        Role::Pub => {
            let mut req = ReqSocket::new();
            req.connect(ep).await?;
            for _ in 0..warmup {
                req.send(payload.clone()).await?;
                req.recv().await?;
            }
            let mut rtts: Vec<u64> = Vec::with_capacity(messages as usize);
            for _ in 0..messages {
                let t = Instant::now();
                req.send(payload.clone()).await?;
                req.recv().await?;
                rtts.push(t.elapsed().as_nanos() as u64);
            }
            print_latency(&mut rtts);
        }
    }
    Ok(())
}

fn print_latency(rtts: &mut [u64]) {
    if rtts.is_empty() {
        println!("LATENCY 0 0 0 0 0 0 0");
        return;
    }
    rtts.sort_unstable();
    let q = |p: f64| -> u64 {
        let idx = ((rtts.len() as f64 * p) as usize).min(rtts.len() - 1);
        rtts[idx]
    };
    println!(
        "LATENCY {} {} {} {} {} {} {}",
        rtts.len(),
        rtts[0],
        q(0.50),
        q(0.90),
        q(0.99),
        q(0.999),
        rtts[rtts.len() - 1]
    );
}

// ── pub/sub (PUB/SUB) ───────────────────────────────────────────────────────

/// PUB binds and broadcasts forever (killed by the orchestrator). SUB connects,
/// subscribes to everything, and counts for the window. TCP only.
///
/// The publish loop runs as a task on the runtime, yielding every
/// `PUB_YIELD_EVERY` sends, rather than inline on the `block_on` thread. 0.7 made
/// `PubSocket::send` a non-blocking push into a bounded queue (dropping when full,
/// and a no-op with no subscribers), drained by an internal fan-out task that
/// loops until the queue is empty. Fed from the `block_on` thread, which no
/// executor lane accounts for, the queue never empties: the fan-out task holds
/// a worker indefinitely and the subscriber writer and subscription reader
/// tasks never run. With `io_threads=1` no subscriber received a single
/// message and the PUB grew to ~1 GB; with 2 or 4 lanes one of two subscribers
/// was still starved. Running the producer on the runtime puts it under the same
/// lane budget as the engine's own tasks, which is what the budget means anyway.
async fn run_pubsub(role: Role, ep: &str, duration: Duration, payload: &ZmqMessage) -> Result<()> {
    require_tcp("pubsub", ep)?;
    match role {
        Role::Pub => {
            let mut publisher = PubSocket::new();
            publisher.bind(ep).await?;
            let payload = payload.clone();
            spawn_join(async move {
                let mut sent: u32 = 0;
                while publisher.send(payload.clone()).await.is_ok() {
                    sent = sent.wrapping_add(1);
                    if sent.is_multiple_of(PUB_YIELD_EVERY) {
                        yield_now().await;
                    }
                }
            })
            .await?;
        }
        Role::Sub => {
            let mut sub = SubSocket::new();
            sub.connect(ep).await?;
            sub.subscribe("").await?;
            count_window(&mut sub, duration).await;
        }
    }
    Ok(())
}

// ── fan-out (1 PUSH -> N PULL) ───────────────────────────────────────────────

/// PUSH binds and sends until the orchestrator kills it; each PULL connects and
/// counts its own share over the window. TCP only.
async fn run_fanout(role: Role, ep: &str, duration: Duration, payload: &ZmqMessage) -> Result<()> {
    require_tcp("fanout", ep)?;
    match role {
        Role::Pub => {
            let mut push = PushSocket::new();
            push.bind(ep).await?;
            // A bound PUSH with no connected peer fails the send instead of
            // waiting for one, so retry (yielding, so the accept task can run)
            // until the PULLs arrive. The orchestrator kills this process.
            loop {
                if push.send(payload.clone()).await.is_err() {
                    yield_now().await;
                }
            }
        }
        Role::Sub => {
            let mut pull = PullSocket::new();
            pull.connect(ep).await?;
            count_window(&mut pull, duration).await;
        }
    }
    Ok(())
}

// ── fan-in (N PUSH -> 1 PULL) ────────────────────────────────────────────────

/// PULL binds and counts everything the N connected PUSH peers deliver over the
/// window; each PUSH sends until killed. TCP only.
async fn run_fanin(role: Role, ep: &str, duration: Duration, payload: &ZmqMessage) -> Result<()> {
    require_tcp("fanin", ep)?;
    match role {
        Role::Sub => {
            let mut pull = PullSocket::new();
            pull.bind(ep).await?;
            count_window(&mut pull, duration).await;
        }
        Role::Pub => {
            let mut push = PushSocket::new();
            push.connect(ep).await?;
            while push.send(payload.clone()).await.is_ok() {}
        }
    }
    Ok(())
}

// ── shared helpers ──────────────────────────────────────────────────────────

/// Sends between cooperative yields in the PUB loop. Swept on a dev host (not a
/// bench host), 64 B, 2 subscribers, 1 lane, msgs/s per subscriber:
/// N=1 0.42M/0.33M/0.23M (tokio/async-std/async-dispatcher), N=16 2.4M/2.2M/1.9M,
/// N=64 3.2M/3.3M/3.1M, N=256 3.6M/3.5M/3.1M, N=1024 3.4M/3.5M/3.6M. 256 is the
/// knee: below it the yields dominate, above it the curve is flat within noise.
const PUB_YIELD_EVERY: u32 = 256;

/// Run `fut` as a task on this binary's runtime and wait for it.
#[cfg(feature = "tokio-rt")]
async fn spawn_join<F: std::future::Future<Output = ()> + Send + 'static>(fut: F) -> Result<()> {
    tokio::spawn(fut).await?;
    Ok(())
}

#[cfg(feature = "async-std-rt")]
async fn spawn_join<F: std::future::Future<Output = ()> + Send + 'static>(fut: F) -> Result<()> {
    async_std::task::spawn(fut).await;
    Ok(())
}

#[cfg(feature = "async-dispatcher-rt")]
async fn spawn_join<F: std::future::Future<Output = ()> + Send + 'static>(fut: F) -> Result<()> {
    async_dispatcher::spawn(fut).await;
    Ok(())
}

/// Return Pending once, waking immediately, so the executor can run other tasks.
/// Written by hand because tokio, async-std and async-dispatcher each have their
/// own `yield_now` and this has to work on all three.
fn yield_now() -> impl std::future::Future<Output = ()> {
    let mut yielded = false;
    std::future::poll_fn(move |cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
}

/// Count received messages over `duration`, starting the clock on the first
/// message to skip the connect/accept ramp, then print `THROUGHPUT count secs`.
async fn count_window<S: SocketRecv>(sock: &mut S, duration: Duration) {
    if sock.recv().await.is_err() {
        println!("THROUGHPUT 0 0.000001");
        return;
    }
    let mut count: u64 = 1;
    let t0 = Instant::now();
    let deadline = t0 + duration;
    while Instant::now() < deadline {
        match sock.recv().await {
            Ok(_) => count += 1,
            Err(_) => break, // producer gone
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    println!("THROUGHPUT {count} {elapsed:.6}");
}

fn require_tcp(kind: &str, ep: &str) -> Result<()> {
    if !ep.starts_with("tcp://") {
        bail!("zmq.rs {kind}: tcp only (got {ep})");
    }
    Ok(())
}
