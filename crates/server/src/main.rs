//! iso4-v8 — V8 host binary for the iso4 sandbox.
//!
//! See DESIGN.md §8 for the crate layout.

mod activity;
mod crash;
mod grant;
mod hardening;
mod oom;
mod outbox;
mod process;
mod session;
mod shares;
mod wire;

use iso4_core::{Engine, EngineOptions};
use iso4_types as types;
use iso4_wire::frame as ipc;

use std::num::NonZeroUsize;
use std::os::unix::net::UnixListener;
use std::sync::Arc;

fn main() {
    // If the container ever OOMs, the kernel must take this process, not
    // the Node host.
    oom::prefer_this_process_as_victim();

    let Args {
        socket: socket_path,
        warm_budget_bytes,
        host_reserve_bytes,
        idle_settle_secs,
        cores,
        max_waiting,
        node_pid,
        node_start,
        child,
        tick,
        activity,
    } = parse_args();
    let child = Arc::new(child);

    // Before V8 starts and before the file lock, which would refuse the crash file.
    crash::install(&socket_path, child.key.as_deref());

    // Before the locks: afterwards nothing shared can be mapped.
    let activity = activity.and_then(activity::map);

    // Opened before the file lock, which hides `/proc/<pid>`.
    let node = node_pid.and_then(|pid| process::open_node(pid, node_start));

    let grants = Arc::new(grant::Grants::default());

    // One engine for all connections. Access control is the owner-only
    // directory the host created the socket path in.
    let preloaded = match Engine::preload(EngineOptions {
        cores,
        max_waiting,
        on_fatal: Some(crash::on_fatal),
        warm_budget_bytes,
        host_reserve_bytes,
        idle_settle_secs,
        admission: Some(grants.clone()),
        activity,
        ..EngineOptions::default()
    }) {
        Ok(preloaded) => preloaded,
        Err(e) => {
            iso4_core::log!("[iso4-v8] {e}");
            std::process::exit(1);
        }
    };

    // Before any thread: the file rules cover only this thread and later ones.
    let sandbox = hardening::lock_files(&socket_path);

    let peers = Arc::new(process::Peers::default());
    if node_pid.is_some() {
        process::watch(node, Arc::clone(&peers));
    }

    let engine = match preloaded.start() {
        Ok(engine) => Arc::new(engine),
        Err(e) => {
            iso4_core::log!("[iso4-v8] {e}");
            std::process::exit(1);
        }
    };

    // A relative path says little in a log. Asked for before the syscall lock.
    let shown = std::path::absolute(&socket_path).unwrap_or_else(|_| socket_path.clone().into());
    let shown = shown.display();

    // No pre-bind cleanup: the host hands this process a fresh path inside a
    // per-sandbox private directory, so a file already at it means two
    // children were given the same path. Deleting it would hide that bug;
    // failing the bind surfaces it.
    let listener = match UnixListener::bind(&socket_path) {
        Ok(l) => l,
        Err(e) => {
            iso4_core::log!("[iso4-v8] failed to bind socket at {shown}: {e}");
            std::process::exit(1);
        }
    };

    iso4_core::log!("[iso4-v8] listening on {shown}");

    // One line answering what a capacity refusal makes an operator ask:
    // where the lines sit and what derived them.
    const MB: u64 = 1024 * 1024;
    let warm_budget_bytes = engine.stats().warm_budget_bytes;
    let budget = if warm_budget_bytes == 0 {
        "disabled".to_string()
    } else {
        format!("{} MB", warm_budget_bytes / MB)
    };
    let default_heap_mb = types::DEFAULT_MEMORY_MB;
    let warm_ceiling_mb = default_heap_mb + types::heap_band_mb(default_heap_mb);
    let capacity = engine.capacity();
    match (capacity.container_limit_bytes, capacity.limit_source) {
        (Some(limit), Some(source)) => iso4_core::log!(
            "[iso4-v8] capacity: container limit {} MB ({source}), host reserve {} MB, \
             admission line {} MB, warm budget {budget}, default run heap \
             {default_heap_mb} MB (warm-run ceiling {warm_ceiling_mb} MB)",
            limit / MB,
            capacity.host_reserve_bytes / MB,
            capacity.admission_line_bytes / MB,
        ),
        _ => iso4_core::log!(
            "[iso4-v8] capacity: container limit unreadable — admission line disabled; \
             warm budget {budget}, default run heap {default_heap_mb} MB \
             (warm-run ceiling {warm_ceiling_mb} MB)"
        ),
    }

    // Last before the first accept: the bind needs calls the filter refuses.
    hardening::lock_syscalls(sandbox);

    let conns = Arc::new(session::Connections::new(grants));
    for stream in listener.incoming() {
        match stream {
            // A drained child serves no new connection.
            Ok(stream) if conns.is_drained() => drop(stream),
            Ok(stream) => {
                let engine = Arc::clone(&engine);
                let child = Arc::clone(&child);
                let conns = Arc::clone(&conns);
                let present = peers.enter();
                std::thread::spawn(move || {
                    session::handle_client(stream, engine, child, conns, tick);
                    drop(present);
                });
            }
            Err(e) => {
                iso4_core::log!("[iso4-v8] accept error: {e}");
                break;
            }
        }
    }
}

struct Args {
    socket: String,
    warm_budget_bytes: Option<u64>,
    host_reserve_bytes: u64,
    idle_settle_secs: u64,
    cores: Option<NonZeroUsize>,
    max_waiting: Option<NonZeroUsize>,
    node_pid: Option<i32>,
    node_start: Option<u64>,
    child: ipc::ChildFacts,
    tick: std::time::Duration,
    activity: Option<i32>,
}

fn parse_args() -> Args {
    let args: Vec<String> = std::env::args().collect();
    let mut socket: Option<String> = None;
    let mut warm_budget_bytes: Option<u64> = None;
    let mut host_reserve_bytes: u64 = EngineOptions::default().host_reserve_bytes;
    let mut idle_settle_secs: u64 = 0;
    let mut cores: Option<NonZeroUsize> = None;
    let mut max_waiting: Option<NonZeroUsize> = None;
    let mut tick = session::DEFAULT_TICK;
    let mut activity: Option<i32> = None;
    let mut node_pid: Option<i32> = None;
    let mut node_start: Option<u64> = None;
    let mut key: Option<String> = None;
    let mut id: Option<u64> = None;
    let mut kind = ipc::ChildKind::None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => {
                socket = Some(args[i + 1].clone());
                i += 2;
            }
            "--warm-budget-bytes" if i + 1 < args.len() => {
                // The one RSS mark the registry sheds against; absent = derived
                // by the engine. Concurrency needs no flag — the host pool
                // bounds it, and there is no instance-count cap (celld's stance).
                match args[i + 1].parse::<u64>() {
                    Ok(n) if n > 0 => warm_budget_bytes = Some(n),
                    _ => {
                        iso4_core::log!(
                            "[iso4-v8] --warm-budget-bytes must be a positive integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--host-reserve-bytes" if i + 1 < args.len() => {
                // What the container limit owes the Node host before any
                // line is drawn. 0 is valid (no reserve); absent keeps the
                // default the host mirrors.
                match args[i + 1].parse::<u64>() {
                    Ok(n) => host_reserve_bytes = n,
                    Err(_) => {
                        iso4_core::log!(
                            "[iso4-v8] --host-reserve-bytes must be a non-negative integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--idle-settle-secs" if i + 1 < args.len() => {
                // Opt-in: an instance idle this long collects once, then
                // parks. 0 or absent leaves it off.
                match args[i + 1].parse::<u64>() {
                    Ok(n) => idle_settle_secs = n,
                    Err(_) => {
                        iso4_core::log!(
                            "[iso4-v8] --idle-settle-secs must be a non-negative integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--cores" if i + 1 < args.len() => {
                // Replaces the machine's core count; absent keeps it.
                match args[i + 1].parse::<NonZeroUsize>() {
                    Ok(n) => cores = Some(n),
                    _ => {
                        iso4_core::log!(
                            "[iso4-v8] --cores must be an integer of at least 1, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--max-waiting" if i + 1 < args.len() => {
                // Replaces the default cap of 1024 fresh runs waiting for a core.
                match args[i + 1].parse::<NonZeroUsize>() {
                    Ok(n) => max_waiting = Some(n),
                    _ => {
                        iso4_core::log!(
                            "[iso4-v8] --max-waiting must be an integer of at least 1, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--tick-ms" if i + 1 < args.len() => {
                // How often a supervisor peer gets a StatsPush.
                match args[i + 1].parse::<u64>() {
                    Ok(n) if n >= 1 => tick = std::time::Duration::from_millis(n),
                    _ => {
                        iso4_core::log!(
                            "[iso4-v8] --tick-ms must be an integer of at least 1, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--activity-fd" if i + 1 < args.len() => {
                // The open table in which this process notes what it runs.
                match args[i + 1].parse::<i32>() {
                    Ok(n) if n > 2 => activity = Some(n),
                    _ => {
                        iso4_core::log!(
                            "[iso4-v8] --activity-fd must be an open descriptor above 2, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--node-pid" if i + 1 < args.len() => {
                // Exit once this pid is gone, or nobody is connected for 30 s.
                match args[i + 1].parse::<i32>() {
                    Ok(n) if n >= 1 => node_pid = Some(n),
                    _ => {
                        iso4_core::log!(
                            "[iso4-v8] --node-pid must be a positive integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--node-start" if i + 1 < args.len() => {
                // The start time that tells the process of `--node-pid` from a
                // later one with its pid, as this system counts it.
                match args[i + 1].parse::<u64>() {
                    Ok(n) => node_start = Some(n),
                    Err(_) => {
                        iso4_core::log!(
                            "[iso4-v8] --node-start must be a non-negative integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--key" if i + 1 < args.len() => {
                // Every Run and Precompile must carry this key; absent = keyless.
                let value = &args[i + 1];
                if value.is_empty() || value.len() > ipc::MAX_KEY_BYTES {
                    iso4_core::log!(
                        "[iso4-v8] --key must be 1 to {} bytes, got {}",
                        ipc::MAX_KEY_BYTES,
                        value.len()
                    );
                    std::process::exit(1);
                }
                key = Some(value.clone());
                i += 2;
            }
            "--id" if i + 1 < args.len() => {
                match args[i + 1].parse::<u64>() {
                    Ok(n) => id = Some(n),
                    Err(_) => {
                        iso4_core::log!(
                            "[iso4-v8] --id must be a non-negative integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--kind" if i + 1 < args.len() => {
                // Only reported on Hello; absent = none.
                kind = match args[i + 1].as_str() {
                    "prefix" => ipc::ChildKind::Prefix,
                    "oneoff" => ipc::ChildKind::Oneoff,
                    "quarantine" => ipc::ChildKind::Quarantine,
                    other => {
                        iso4_core::log!(
                            "[iso4-v8] --kind must be prefix, oneoff or quarantine, got {other:?}"
                        );
                        std::process::exit(1);
                    }
                };
                i += 2;
            }
            arg => {
                // Fatal, like every other bad input here: continuing would
                // silently run a mistyped flag at its default.
                iso4_core::log!("[iso4-v8] unknown argument: {arg}");
                std::process::exit(1);
            }
        }
    }

    let socket = socket.unwrap_or_else(|| {
        iso4_core::log!("[iso4-v8] --socket <path> is required");
        std::process::exit(1);
    });

    let id = id.unwrap_or_else(|| {
        iso4_core::log!("[iso4-v8] --id <u64> is required");
        std::process::exit(1);
    });

    Args {
        socket,
        warm_budget_bytes,
        host_reserve_bytes,
        idle_settle_secs,
        cores,
        max_waiting,
        node_pid,
        node_start,
        child: ipc::ChildFacts { id, kind, key },
        tick,
        activity,
    }
}
