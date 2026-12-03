//! zmq-arena target wrapper: r0z (maintained fork of rust-zmq and tmq).
//!
//! r0z is not an engine. It is a workspace of three crates over libzmq: `r0z`
//! (the synchronous binding, a fork of rust-zmq), `r0z-sys` (the FFI layer) and
//! `r0z-async` (a fork of tmq 0.5.0). The ZMTP implementation being measured is
//! therefore libzmq, as for the `libzmq`, `rust_zmq` and `tmq` targets. Like
//! zmq-sys, r0z-sys compiles libzmq from source through `zeromq-src` and links
//! it statically, but at 0.3.1 that source is 4.3.5, not the 4.3.4 rust-zmq and
//! tmq carry: the `rust_zmq` / `r0z` gap is binding fork plus a libzmq patch
//! release, not binding alone. `describe` reports the linked version.
//!
//! Every runtime r0z ships is its own variant (AGENTS.md). r0z-async selects
//! its adapter per socket with `with_runtime::<R>()`, statically dispatched, so
//! all of them are compiled into this one binary and `--variant` picks:
//!
//!   default    the synchronous `r0z` API, blocking calls on the main thread
//!   tokio      r0z-async on a Tokio multi-thread runtime (as the tmq target)
//!   `async_io` r0z-async on `async_io::block_on` (the adapter smol uses too)
//!   compio     r0z-async on a compio runtime (single thread, `PollFd` on the
//!              libzmq notification fd; `io_uring` driver where the kernel has it)
//!
//! In every async variant libzmq's own IO threads do the socket IO; the runtime
//! only waits on libzmq's `ZMQ_FD` readiness and drives the futures wrapper.
//!
//! Role and bind contract, set by the orchestrator (see targets/README.md):
//!   throughput  PULL(sub) binds,  PUSH(pub) connects
//!   latency     REP(sub) binds,   REQ(pub) connects
//!   pubsub      PUB(pub) binds,   SUB(sub) connects   (--bind on pub)
//!   fanout      PUSH(pub) binds,  PULL(sub) connects  (--bind on pub)
//!   fanin       PULL(sub) binds,  PUSH(pub) connects  (--bind on sub)
//!
//! Tuning: r0z ships no benchmark peer. Its only benches are r0z-async's
//! criterion micro-benchmarks (`benches/poll.rs`, `benches/owned_send.rs`),
//! which time the readiness poll and buffer ownership on a bare context with no
//! socket options, so there is nothing there to tune against. The knobs applied
//! are the ones the matrix already hands the other libzmq bindings:
//! `io_threads` on the context, `sndhwm` / `rcvhwm` on the data sockets.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, ValueEnum};
use futures::{SinkExt, StreamExt};
use r0z_async::runtime::{AsyncIo, Compio, Runtime, Tokio};
use r0z_async::{FromZmqSocket, Multipart, SocketBuilder};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Role {
    Pub,
    Sub,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Variant {
    Sync,
    Tokio,
    AsyncIo,
    Compio,
}

impl Variant {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "default" | "sync" => Self::Sync,
            "tokio" => Self::Tokio,
            "async_io" => Self::AsyncIo,
            "compio" => Self::Compio,
            other => bail!("r0z: unknown variant '{other}' (default|tokio|async_io|compio)"),
        })
    }
}

#[derive(Parser, Debug)]
#[command(name = "r0z-target", version, about = "zmq-arena r0z wrapper")]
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
    #[arg(long = "knob", value_parser = parse_knob)]
    knobs: Vec<(String, String)>,
}

fn parse_knob(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((k, v)) => Ok((k.trim().to_string(), v.trim().to_string())),
        None => Err(format!("knob must be key=value, got `{s}`")),
    }
}

/// One-line JSON classification, variant-aware because concurrency and
/// threading differ per runtime. The libzmq version comes from `r0z::version()`,
/// i.e. the statically linked bundled build, not the system package.
fn describe(variant: &str) -> String {
    // `threading` stays `native` for every variant, as for tmq: the socket IO
    // runs on libzmq's own threads whichever runtime waits on its readiness fd.
    // `io` stays `epoll` for the same reason, compio's io_uring driver included:
    // it only polls the notification fd, it does not carry the transport.
    let (concurrency, threading) = match Variant::parse(variant) {
        Ok(Variant::Sync) | Err(_) => ("sync", "native"),
        Ok(Variant::Tokio | Variant::AsyncIo | Variant::Compio) => ("async", "native"),
    };
    let (maj, min, pat) = r0z::version();
    format!(
        concat!(
            "{{\"engine\":\"libzmq\",\"lib_version\":\"{}.{}.{}\",\"binding_version\":\"{}\",",
            "\"lib_language\":\"C++\",\"impl\":\"ffi\",\"ffi_to\":\"C\",",
            "\"language\":\"Rust\",\"concurrency\":\"{}\",\"threading\":\"{}\",\"io\":\"epoll\"}}"
        ),
        maj,
        min,
        pat,
        env!("BINDING_VERSION"),
        concurrency,
        threading
    )
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("describe") {
        println!(
            "{}",
            describe(arg_value(&args, "--variant").unwrap_or("default"))
        );
        return Ok(());
    }
    let cli = Cli::parse();
    let variant = Variant::parse(&cli.variant)?;
    let knobs: BTreeMap<String, String> = cli.knobs.iter().cloned().collect();
    eprintln!(
        "r0z-target: role={:?} kind={} transport={} endpoint={} payload={}B msgs={} warmup={} variant={}",
        cli.role,
        cli.kind,
        cli.transport,
        cli.endpoint,
        cli.payload_bytes,
        cli.messages,
        cli.warmup,
        cli.variant
    );
    let k = Knobs::from(&knobs);
    match variant {
        Variant::Sync => sync::run(&cli, &k),
        Variant::Tokio => {
            // Same runtime shape as the tmq target: multi-thread, sized by the
            // matrix's IO-lane budget so a runtime does not silently size itself
            // to the whole machine while libzmq sits on one IO thread.
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(k.io_threads.unwrap_or(1).max(1) as usize)
                .enable_all()
                .build()?;
            rt.block_on(run_async::<Tokio>(&cli, &k))
        }
        Variant::AsyncIo => async_io::block_on(run_async::<AsyncIo>(&cli, &k)),
        Variant::Compio => {
            // Sockets must be created and polled inside this runtime: compio
            // registrations are thread-local, so bind/connect happen in run_async.
            let rt = compio::runtime::Runtime::new()?;
            rt.block_on(run_async::<Compio>(&cli, &k))
        }
    }
}

// ── knobs ───────────────────────────────────────────────────────────────────

struct Knobs {
    io_threads: Option<i32>,
    sndhwm: Option<i32>,
    rcvhwm: Option<i32>,
}

impl From<&BTreeMap<String, String>> for Knobs {
    fn from(m: &BTreeMap<String, String>) -> Self {
        let get = |k: &str| m.get(k).and_then(|v| v.parse::<i32>().ok());
        Self {
            io_threads: get("io_threads").filter(|n| *n > 0),
            sndhwm: get("sndhwm"),
            rcvhwm: get("rcvhwm"),
        }
    }
}

fn make_context(k: &Knobs) -> Result<r0z::Context> {
    let ctx = r0z::Context::new();
    if let Some(n) = k.io_threads {
        ctx.set_io_threads(n)?;
    }
    Ok(ctx)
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

// ── async variants (r0z-async, generic over the runtime adapter) ────────────

/// HWM must be set before bind/connect to apply to the pipes created there, so
/// it goes on the builder rather than on the built socket.
fn hwm<T: FromZmqSocket>(b: SocketBuilder<T>, k: &Knobs) -> SocketBuilder<T> {
    let b = match k.sndhwm {
        Some(v) => b.set_sndhwm(v),
        None => b,
    };
    match k.rcvhwm {
        Some(v) => b.set_rcvhwm(v),
        None => b,
    }
}

fn multipart(payload: &[u8]) -> Multipart {
    Multipart::from(vec![r0z::Message::from(payload)])
}

async fn run_async<R: Runtime>(cli: &Cli, k: &Knobs) -> Result<()> {
    let ctx = make_context(k)?;
    let ep = cli.endpoint.as_str();
    let payload = vec![b'x'; cli.payload_bytes as usize];
    let duration = Duration::from_secs_f64(cli.duration_secs);
    let ctx_err = |what: &str| format!("{what} {ep}");
    match (cli.kind.as_str(), cli.role) {
        // PULL binds and is measured; PUSH connects and sends until killed, so
        // the consumer's count is the sole stop condition.
        ("throughput", Role::Sub) => {
            let mut pull = hwm(r0z_async::pull(&ctx).with_runtime::<R>(), k)
                .bind(ep)
                .with_context(|| ctx_err("bind"))?;
            recv_measured(&mut pull, cli.warmup, cli.messages, payload.len()).await?;
        }
        ("throughput" | "fanin", Role::Pub) => {
            let mut push = hwm(r0z_async::push(&ctx).with_runtime::<R>(), k)
                .connect(ep)
                .with_context(|| ctx_err("connect"))?;
            while push.send(multipart(&payload)).await.is_ok() {}
        }
        // REP echoes the received multipart back unchanged until the REQ side
        // goes away. 0.3 RequestReply borrows the socket for send and recv
        // rather than threading type-state through ownership as tmq did.
        ("latency", Role::Sub) => {
            let mut rep = r0z_async::reply(&ctx)
                .with_runtime::<R>()
                .bind(ep)
                .with_context(|| ctx_err("bind"))?;
            while let Ok(msg) = rep.recv().await {
                if rep.send(msg).await.is_err() {
                    break;
                }
            }
        }
        ("latency", Role::Pub) => {
            let mut req = r0z_async::request(&ctx)
                .with_runtime::<R>()
                .connect(ep)
                .with_context(|| ctx_err("connect"))?;
            for _ in 0..cli.warmup {
                req.send(multipart(&payload)).await?;
                check_len(&req.recv().await?, payload.len())?;
            }
            let mut rtts: Vec<u64> = Vec::with_capacity(cli.messages as usize);
            for _ in 0..cli.messages {
                let t = Instant::now();
                req.send(multipart(&payload)).await?;
                let reply = req.recv().await?;
                rtts.push(t.elapsed().as_nanos() as u64);
                check_len(&reply, payload.len())?;
            }
            print_latency(&mut rtts);
        }
        ("pubsub", Role::Pub) => {
            let mut publisher = hwm(r0z_async::publish(&ctx).with_runtime::<R>(), k)
                .bind(ep)
                .with_context(|| ctx_err("bind"))?;
            while publisher.send(multipart(&payload)).await.is_ok() {}
        }
        ("pubsub", Role::Sub) => {
            let mut sub = hwm(r0z_async::subscribe(&ctx).with_runtime::<R>(), k)
                .connect(ep)
                .with_context(|| ctx_err("connect"))?
                .subscribe(b"")?;
            count_window(&mut sub, duration, payload.len()).await?;
        }
        ("fanout", Role::Pub) => {
            let mut push = hwm(r0z_async::push(&ctx).with_runtime::<R>(), k)
                .bind(ep)
                .with_context(|| ctx_err("bind"))?;
            while push.send(multipart(&payload)).await.is_ok() {}
        }
        ("fanout", Role::Sub) => {
            let mut pull = hwm(r0z_async::pull(&ctx).with_runtime::<R>(), k)
                .connect(ep)
                .with_context(|| ctx_err("connect"))?;
            count_window(&mut pull, duration, payload.len()).await?;
        }
        ("fanin", Role::Sub) => {
            let mut pull = hwm(r0z_async::pull(&ctx).with_runtime::<R>(), k)
                .bind(ep)
                .with_context(|| ctx_err("bind"))?;
            count_window(&mut pull, duration, payload.len()).await?;
        }
        (other, _) => bail!("r0z: kind '{other}' not implemented"),
    }
    Ok(())
}

/// The payload has to have crossed the socket and been read back: check the
/// received frame's length rather than only counting stream items.
fn check_len(m: &Multipart, want: usize) -> Result<()> {
    match m.iter().next() {
        Some(f) if f.len() == want => Ok(()),
        Some(f) => bail!("r0z: received {} bytes, expected {want}", f.len()),
        None => bail!("r0z: received an empty multipart"),
    }
}

/// Receive `warmup` untimed, then time `messages` and print the rate line.
async fn recv_measured<S>(stream: &mut S, warmup: u64, messages: u64, len: usize) -> Result<()>
where
    S: futures::Stream<Item = r0z_async::Result<Multipart>> + Unpin,
{
    for _ in 0..warmup {
        let Some(Ok(m)) = stream.next().await else {
            println!("THROUGHPUT 0 0.000001");
            return Ok(());
        };
        check_len(&m, len)?;
    }
    let t0 = Instant::now();
    let mut measured = 0u64;
    while measured < messages {
        match stream.next().await {
            Some(Ok(m)) => {
                check_len(&m, len)?;
                measured += 1;
            }
            _ => break,
        }
    }
    let elapsed = t0.elapsed().as_secs_f64().max(1e-9);
    println!("THROUGHPUT {measured} {elapsed:.6}");
    Ok(())
}

/// Count received messages over `duration`, starting the clock on the first
/// message so the connect ramp is excluded. Like the tmq target, the receive is
/// unbounded: r0z-async ignores native RCVTIMEO and a runtime timer per message
/// would itself be the cost being measured.
async fn count_window<S>(stream: &mut S, duration: Duration, len: usize) -> Result<()>
where
    S: futures::Stream<Item = r0z_async::Result<Multipart>> + Unpin,
{
    let Some(Ok(first)) = stream.next().await else {
        println!("THROUGHPUT 0 0.000001");
        return Ok(());
    };
    check_len(&first, len)?;
    let mut count: u64 = 1;
    let t0 = Instant::now();
    let deadline = t0 + duration;
    while Instant::now() < deadline {
        match stream.next().await {
            Some(Ok(m)) => {
                check_len(&m, len)?;
                count += 1;
            }
            _ => break,
        }
    }
    let elapsed = t0.elapsed().as_secs_f64().max(1e-9);
    println!("THROUGHPUT {count} {elapsed:.6}");
    Ok(())
}

// ── sync variant (the `r0z` crate, blocking calls) ──────────────────────────

/// Mirrors the rust-zmq target line for line, so the `rust_zmq` / `r0z` pair
/// differs only in the binding fork and the libzmq release under it.
mod sync {
    use super::{Cli, Duration, Instant, Knobs, Result, Role, make_context, print_latency};
    use anyhow::{Context as _, bail};

    fn apply_hwm(sock: &r0z::Socket, k: &Knobs) -> Result<()> {
        if let Some(v) = k.sndhwm {
            sock.set_sndhwm(v)?;
        }
        if let Some(v) = k.rcvhwm {
            sock.set_rcvhwm(v)?;
        }
        Ok(())
    }

    fn socket(
        ctx: &r0z::Context,
        ty: r0z::SocketType,
        k: &Knobs,
        ep: &str,
        bind: bool,
    ) -> Result<r0z::Socket> {
        let sock = ctx.socket(ty)?;
        if !matches!(ty, r0z::REQ | r0z::REP) {
            apply_hwm(&sock, k)?;
        }
        if bind {
            sock.bind(ep).with_context(|| format!("bind {ep}"))?;
        } else {
            sock.connect(ep).with_context(|| format!("connect {ep}"))?;
        }
        Ok(sock)
    }

    pub fn run(cli: &Cli, k: &Knobs) -> Result<()> {
        let ctx = make_context(k)?;
        let ep = cli.endpoint.as_str();
        let payload = vec![b'x'; cli.payload_bytes as usize];
        let duration = Duration::from_secs_f64(cli.duration_secs);
        let total = cli.messages + cli.warmup;
        match (cli.kind.as_str(), cli.role) {
            ("throughput", Role::Sub) => {
                let sock = socket(&ctx, r0z::PULL, k, ep, true)?;
                let mut buf = vec![0u8; payload.len().max(1)];
                let mut count = 0u64;
                while count < cli.warmup {
                    if sock.recv_into(&mut buf, 0).is_err() {
                        break;
                    }
                    count += 1;
                }
                let t0 = Instant::now();
                let mut measured = 0u64;
                while count < total {
                    match sock.recv_into(&mut buf, 0) {
                        Ok(n) if n == payload.len() => {}
                        Ok(n) => bail!("r0z: received {n} bytes, expected {}", payload.len()),
                        Err(_) => break,
                    }
                    count += 1;
                    measured += 1;
                }
                let elapsed = t0.elapsed().as_secs_f64().max(1e-9);
                println!("THROUGHPUT {measured} {elapsed:.6}");
            }
            // PUSH/PULL is lossless under HWM back-pressure and the sync socket
            // keeps the native infinite linger, so sending exactly `total` and
            // exiting still delivers every message.
            ("throughput", Role::Pub) => {
                let sock = socket(&ctx, r0z::PUSH, k, ep, false)?;
                for _ in 0..total {
                    sock.send(&payload[..], 0)?;
                }
            }
            ("latency", Role::Sub) => {
                let sock = socket(&ctx, r0z::REP, k, ep, true)?;
                let mut buf = vec![0u8; payload.len().max(1)];
                while let Ok(n) = sock.recv_into(&mut buf, 0) {
                    sock.send(&buf[..n.min(buf.len())], 0)?;
                }
            }
            ("latency", Role::Pub) => {
                let sock = socket(&ctx, r0z::REQ, k, ep, false)?;
                let mut buf = vec![0u8; payload.len().max(1)];
                for _ in 0..cli.warmup {
                    sock.send(&payload[..], 0)?;
                    sock.recv_into(&mut buf, 0)?;
                }
                let mut rtts: Vec<u64> = Vec::with_capacity(cli.messages as usize);
                for _ in 0..cli.messages {
                    let t = Instant::now();
                    sock.send(&payload[..], 0)?;
                    let n = sock.recv_into(&mut buf, 0)?;
                    rtts.push(t.elapsed().as_nanos() as u64);
                    if n != payload.len() {
                        bail!("r0z: echo of {n} bytes, expected {}", payload.len());
                    }
                }
                print_latency(&mut rtts);
            }
            ("pubsub", Role::Pub) => send_forever(&socket(&ctx, r0z::PUB, k, ep, true)?, &payload),
            ("pubsub", Role::Sub) => {
                let sock = socket(&ctx, r0z::SUB, k, ep, false)?;
                sock.set_subscribe(b"")?;
                count_window(&sock, duration, payload.len())?;
            }
            ("fanout", Role::Pub) => send_forever(&socket(&ctx, r0z::PUSH, k, ep, true)?, &payload),
            ("fanout", Role::Sub) => {
                count_window(&socket(&ctx, r0z::PULL, k, ep, false)?, duration, payload.len())?;
            }
            ("fanin", Role::Sub) => {
                count_window(&socket(&ctx, r0z::PULL, k, ep, true)?, duration, payload.len())?;
            }
            ("fanin", Role::Pub) => {
                send_forever(&socket(&ctx, r0z::PUSH, k, ep, false)?, &payload);
            }
            (other, _) => bail!("r0z: kind '{other}' not implemented"),
        }
        Ok(())
    }

    fn send_forever(sock: &r0z::Socket, payload: &[u8]) {
        while sock.send(payload, 0).is_ok() {}
    }

    /// A 200 ms recv timeout lets the loop observe the deadline if the stream
    /// stalls, as the rust-zmq target does; libzmq returns EAGAIN on timeout.
    fn count_window(sock: &r0z::Socket, duration: Duration, len: usize) -> Result<()> {
        sock.set_rcvtimeo(200)?;
        let mut buf = vec![0u8; len.max(1)];
        loop {
            match sock.recv_into(&mut buf, 0) {
                Ok(_) => break,
                Err(r0z::Error::EAGAIN) => {}
                Err(e) => {
                    println!("THROUGHPUT 0 0.000001");
                    return Err(e.into());
                }
            }
        }
        let mut count: u64 = 1;
        let t0 = Instant::now();
        let deadline = t0 + duration;
        while Instant::now() < deadline {
            match sock.recv_into(&mut buf, 0) {
                Ok(n) if n == len => count += 1,
                Ok(n) => bail!("r0z: received {n} bytes, expected {len}"),
                Err(r0z::Error::EAGAIN) => {}
                Err(_) => break,
            }
        }
        let elapsed = t0.elapsed().as_secs_f64().max(1e-9);
        println!("THROUGHPUT {count} {elapsed:.6}");
        Ok(())
    }
}
