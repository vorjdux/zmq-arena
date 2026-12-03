# Target wrapper contract

Every target is a standalone binary spawned by the orchestrator as a distinct OS
process. The harness owns isolation and measurement; the wrapper owns the socket
implementation and its tuning. This file is the contract a wrapper must honor to
participate in the grid.

## Unified CLI

All wrappers parse the same flags. The orchestrator passes them verbatim.

```
--role <pub|sub>          producer or consumer end (see the kinds table for the
                          concrete socket each role maps to per kind)
--kind <throughput|latency|pubsub|fanout|fanin>
--transport <tcp|ipc|inproc>   tcp = loopback inside a netns; ipc = unix socket;
                          inproc = in-process (single process, no isolated pair)
--endpoint <string>       full ZMTP endpoint, e.g. tcp://127.0.0.1:5555 or ipc:///run/arena.sock
--payload-bytes <u32>     fixed message size
--messages <u64>          steady-state measurement count
--warmup <u64>            messages discarded before measurement
--peers <u32>             subscriber/pusher count for pubsub/fanout/fanin
--variant <name>          runtime variant selector (see Variants below)
--knob <key=value>        repeatable; maintainer-owned tuning (see below)
```

## describe: self-reported classification

A wrapper invoked as `<binary> describe` (no other flags) prints one line of JSON
to stdout and exits 0. The orchestrator runs this once per binary and embeds the
result in every record, so the dashboard can filter and rank by classification and
track library-version evolution across runs without a central registry. The
target is the source of truth.

```json
{"engine":"libzmq","lib_version":"4.3.5","binding_version":null,
 "lib_language":"C++","impl":"native","ffi_to":null,"language":"Rust",
 "concurrency":"sync","threading":"native","io":"epoll"}
```

| field | meaning |
|-------|---------|
| `engine` | the implementation being measured (libzmq, zmq.rs, omq, rzmq, celerity, monocoque, ...). A binding reports the engine it binds, not itself: rust-zmq, tmq and r0z all report `libzmq` |
| `lib_version` | the engine's own version. Read it from the linked library where possible (libzmq: `zmq_version()`); a build script that parses Cargo.lock supplies it for pure-Rust crates, so it tracks the lockfile |
| `binding_version` | for an FFI binding, the binding crate's version; `null` when native |
| `lib_language` | the engine's implementation language (libzmq is C++; the pure-Rust engines are Rust) |
| `impl` | `native` if the wrapper language reaches the engine directly, `ffi` if through a foreign binding |
| `ffi_to` | the language the FFI calls into (`C` for the libzmq binding); `null` when native |
| `language` | the wrapper / what you write socket code against (C++ for the libzmq C++ target, Rust for the rest) |
| `concurrency` | `sync` or `async` |
| `threading` | `single`, `multi`, or `native` (OS threads) |
| `io` | readiness or completion model: `epoll`, `io_uring`, ... |

A target with a runtime-selected `--variant` whose threading or concurrency differs
per variant should make `describe` variant-aware (read `--variant` and branch); the
current targets are single-variant, so `describe` is binary-level. Implement it as
a fast path before argument parsing. Pure-Rust targets get `lib_version` from a
`build.rs` that reads the engine crate's entry in the committed Cargo.lock.

## Benchmark kinds

The harness drives five kinds, mirroring the omq comparison matrix. `--kind`
selects the kind; `--role` plus `--peers` select this process's part.

| kind | producer role (`--role pub`) | consumer role (`--role sub`) | peers | metric |
|------|------------------------------|------------------------------|-------|--------|
| `throughput` | PUSH, sends | PULL, counts | none | msgs/s, MB/s |
| `latency` | REQ client, round-trips | REP server | none | p50/p90/p99/p99.9 |
| `pubsub` | PUB, sends | SUB, counts | N subscribers | msgs/s, MB/s |
| `fanout` | one PUSH | one of N PULL | N pulls | msgs/s (x peers) |
| `fanin` | one of N PUSH (connect) | one PULL (bind) | N pushes | msgs/s |

`fanout` and `fanin` are TCP-only upstream. `inproc` applies to `throughput`
and `latency` only and runs in a single process, so it is the one kind/transport
combination that does not honor the arena's process-isolation rule; it is
included for parity with omq and flagged as such in the records.

## Reporting the result

The measured process writes exactly one result line to stdout and exits 0. The
harness parses that line and nothing else; anything else on stdout is ignored.

| kind | who reports | line |
|------|-------------|------|
| `throughput`, `pubsub`, `fanout`, `fanin` | the consumer (`--role sub`) | `THROUGHPUT <messages> <seconds>` |
| `latency` | the REQ client (`--role pub`) | `LATENCY <count> <min> <p50> <p90> <p99> <p999> <max>` |

`<seconds>` is the wrapper's own steady-state window: warmup excluded, timed
around the measured block only. Latency figures are nanoseconds.

The wrapper times itself rather than letting the harness time the process,
because the harness's clock spans process spawn, the connection handshake and
the warmup transfer. For a compiled binary that overhead is a millisecond; for a
runtime that boots a VM or imports an interpreter it is hundreds, and charging
that to the benchmark would read as the language being slow at messaging.

A missing line fails the cell. The harness does not fall back to timing the
process itself: it cannot distinguish a target that does not report from one
that never started, and a process that dies on launch would otherwise be
recorded as a spectacular throughput result rather than as the failure it is.

## Variants

A single target binary may expose more than one runtime. Each runtime is a
distinct measured series (a *variant*), selected with `--variant`. This mirrors
omq, where `omq-tokio` / `omq-tokio-mt` are
the same binary in different runtime modes.

| variant | binary / target dir | engine | io model | threading | how selected |
|---------|---------------------|--------|----------|-----------|--------------|
| `libzmq` | libzmq_cpp_target | libzmq | epoll | native threads | single variant |
| `rust_zmq` | rust_zmq_target | libzmq | epoll | native threads | single variant |
| `tmq` | tmq_target | libzmq | epoll | native threads + tokio | single variant |
| `r0z` | r0z_target | libzmq | epoll | native threads, sync API | `--variant default` |
| `r0z_tokio` | r0z_target | libzmq | epoll | native threads + tokio | `--variant tokio` |
| `r0z_async_io` | r0z_target | libzmq | epoll | native threads + async-io | `--variant async_io` |
| `r0z_compio` | r0z_target | libzmq | epoll | native threads + compio | `--variant compio` |
| `pyzmq_pyzmq` | pyzmq_target | libzmq | epoll | native threads, Python | `--variant pyzmq` |
| `pyzmq_pyomq` | pyzmq_target | omq | epoll | omq-owned threads, Python | `--variant pyomq` |
| `zeromq_rs` | zeromq_rs_target | zmq.rs | epoll | tokio | default build |
| `zeromq_rs_async_std` | zeromq_rs_target | zmq.rs | epoll | async-std | separate build, see below |
| `zeromq_rs_async_dispatcher` | zeromq_rs_target | zmq.rs | epoll | async-dispatcher | separate build, see below |
| `omq_tokio` | omq_tokio_target | omq | mio/epoll | current-thread | `--variant default` |
| `omq_tokio_mt` | omq_tokio_target | omq | mio/epoll | multi-thread | `--variant multi_thread` |
| `omq_blocking` | omq_tokio_target | omq | mio/epoll | sync API, omq-owned IO threads | `--variant blocking` |
| `zmq_rs` | zmq_rs_target | zmq-rs | mio/epoll | sync API, zmq-rs-owned IO threads | single variant |
| `monocoque` | monocoque_target | monocoque | io_uring (compio) | thread-per-core | default build |
| `monocoque_tokio` | monocoque_target | monocoque | epoll (tokio) | thread-per-core | separate build, see below |
| `monocoque_smol` | monocoque_target | monocoque | epoll (smol) | thread-per-core | separate build, see below |
| `rzmq` | rzmq_target | rzmq | epoll | tokio | `--variant default` |
| `rzmq_io_uring` | rzmq_target | rzmq | io_uring | tokio | `--variant io_uring` |
| `celerity` | celerity_target | celerity | epoll | tokio | single variant; REQ/REP and PUB/SUB only |
| `omq_rb` | omq_rb_target | omq.rb | epoll | Async fibres, one thread | single variant |
| `netmq` | netmq_target | netmq | epoll | native threads | single variant |
| `jeromq` | jeromq_target | jeromq | epoll | native threads | single variant |

Every runtime an engine ships is its own variant. Where the runtime is a
compile-time choice the wrapper is built once per runtime into its own target
dir; where it is a run-time choice it is selected with `--variant`.

The wrapper maps `--variant` to its engine's runtime configuration (for omq-tokio
this is the tokio runtime flavor). Where an engine picks its runtime at compile
time rather than at run time, as monocoque does, one wrapper is built once per
runtime into separate target directories and the binaries are listed as separate variants
in the matrix; `--variant` cannot express a choice the binary already made. Each
variant carries category tags (engine, io model, threading) in the result
record, so the dashboard can compare any subset of variants or group them by
category. Variants in the same category (for example all `io_uring` engines, or
all `single`-thread runtimes) are directly comparable.

## Knob convention

Tuning belongs to the implementation, not the harness. The harness never sets a
socket option itself; it forwards whatever `--knob key=value` pairs the matrix
declared. A wrapper applies the knobs it understands and ignores keys it does
not, so the matrix can carry one superset of knobs across every implementation.

Knobs in use today: `sndhwm`, `rcvhwm` and `io_threads` (libzmq and rust-zmq).
monocoque takes none: since 1.0 a socket is one multiplexer on the thread that
owns it, so the `pub_workers` knob its 0.4 PUB needed has nothing left to set.

Recommended keys where the underlying library supports them:

| key          | meaning                              |
|--------------|--------------------------------------|
| `sndhwm`     | send high-water mark (messages)      |
| `rcvhwm`     | receive high-water mark (messages)   |
| `io_threads` | ZMQ context I/O thread count         |
| `batch_size` | application-level send batch         |
| `sq_depth`   | io_uring submission queue depth      |
| `tcp_nodelay`| disable Nagle (where exposed)        |

Environment-variable form is also accepted: `ARENA_KNOB_SNDHWM=1000`. CLI flags
win over environment on conflict.

## When measurement starts

Every wrapper starts its clock at the same point, and this is the part most
worth getting right, because a target that begins timing a moment earlier than
another is not being compared with it.

| kind | untimed prologue | clock starts |
|------|------------------|--------------|
| `throughput` | drain exactly `--warmup` messages | after the warmup-th message |
| `latency` | `--warmup` full round trips | before each timed round trip |
| duration kinds | none | after the first message arrives, counted as 1 |

A duration cell reports the window it observed, so a subscriber that joins late
measures from its own first message rather than from when the publisher started.

Two things are deliberately not uniform yet, and both belong to the publisher
rather than the clock:

- **How a PUB knows a subscriber has joined.** monocoque and celerity block
  until every expected subscriber has joined; libzmq publishes immediately and
  lets the consumer's first message define the start; the Python, Ruby, C# and
  Java wrappers settle for a fixed `ARENA_PUB_SETTLE` (2s), because none of
  those libraries exposes a join signal on a plain PUB. Waiting is the better
  behaviour and where a library offers it, the wrapper should use it.
- **Whether a receive is bounded.** libzmq sets `ZMQ_RCVTIMEO` so its window
  loop can end at the deadline; the others block until a message arrives, so a
  stalled cell can run past the window and understate its own rate.

## Protocol rules

A submission is valid only if it respects these. PRs that violate them are
rejected by the harness validator, not by maintainer review.

1. No data dropping. The subscriber must receive exactly `messages` payloads in
   the measurement block. HWM-induced drops on a `pub_sub` socket count as a
   failed cell.
2. True serialization bounds. The payload must cross the socket and be read back
   on the consumer; no eliding the round-trip.
3. Single measurement block. Warmup is separate; steady-state count is fixed by
   the matrix, not the wrapper.

## Endpoint and IPC notes

The orchestrator passes a full endpoint via `--endpoint`. IPC addressing is not
uniform across engines: zmq.rs and rzmq use pathname sockets (`ipc:///tmp/...`),
while libzmq and omq also accept Linux abstract-namespace sockets (`ipc://@name`).
A matrix cell must use the form its target supports. celerity fails closed on
non-loopback TCP unless CURVE-RS is configured, so netns-loopback cells must use
a loopback address.

## Adding a target

1. Create `targets/<name>_target/` as a standalone project. Do not add it to the
   orchestrator's `Cargo.toml` workspace. Each target owns its dependency
   closure, `[profile.release]`, `Cargo.lock`, and toolchain pin so it is
   measured exactly as it ships. A shared workspace would unify versions,
   features, and the release profile across implementations and skew the
   comparison.
2. Implement the unified CLI and the two roles.
3. Add a `Dockerfile` beside it that builds the target and leaves an executable
   at `/app/target`. It ends with `RUN /app/target describe`, so an image that
   cannot answer the contract fails at build time rather than mid-run. Anything
   the target needs from the environment goes in a launcher script rather than
   an `ENV` line: `docker export` flattens the filesystem and drops image
   metadata, so `ENV` does not survive it.
4. Add the target to `IMAGES` in the `Makefile`, and add its matrix entry with
   `rootfs` pointing at `targets/<name>_target/rootfs` and `binary` at the path
   inside that tree.
5. Register it in `variants.json`, which is what the dashboard colours, groups
   and filters by. `render_variants.py` refuses a matrix variant with no entry.

The toolchain lives in the image and never on the bench host, which is what
makes any language admissible: the contract with the harness is the
spawned-process CLI, not a shared crate. See `docs/CONTAINERS.md` for why the
image is a build artifact rather than a runtime.
