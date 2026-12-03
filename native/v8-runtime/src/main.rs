//! iso4-v8 — V8 host binary for the iso4 sandbox.
//!
//! See DESIGN.md §8 for the planned module layout and §9 for the phased
//! build plan.

use iso4_v8_runtime::{
    blob, container, hardening, ipc, oom, policy, rss, session, v8 as sandbox, warm,
};

use std::os::unix::net::UnixListener;
use std::sync::Arc;

fn main() {
    // If the container ever OOMs, the kernel must take this process, not
    // the Node host.
    oom::prefer_this_process_as_victim();

    let (socket_path, warm_budget_bytes, host_reserve_bytes, idle_settle_secs) = parse_args();

    // Before any line is drawn: the admission line is derived from it.
    container::set_host_reserve_bytes(host_reserve_bytes);
    sandbox::set_idle_settle_secs(idle_settle_secs);

    // A budget with no readable meter would silently never be enforced —
    // fail at startup instead (rationale: DESIGN.md §13.2.1).
    if warm_budget_bytes > 0 && rss::process_rss_bytes().is_none() {
        eprintln!(
            "[iso4-v8] cannot read this process's resident memory, so the \
             {warm_budget_bytes}-byte memory budget could never be enforced. \
             This OS has no resident-memory reader, or /proc is not readable. \
             Mount it, or pass memoryBudgetMb: 0 to run without a budget."
        );
        std::process::exit(1);
    }

    // 0 when no container limit is readable (line disabled).
    let hard_line_bytes = container::admission_line_bytes();

    // Before the file rules: the RSS meter keeps the fd it opens now, and the
    // core count is read once. A missing statm is the documented fallback.
    #[cfg(target_os = "linux")]
    let rss_unread =
        rss::process_rss_bytes().is_none() && std::path::Path::new("/proc/self/statm").exists();
    let cores = warm::cores();
    let sandbox = hardening::lock_files(&socket_path);
    #[cfg(target_os = "linux")]
    if rss_unread && matches!(sandbox, hardening::Sandbox::On { .. }) {
        eprintln!(
            "[iso4-v8] process RSS unreadable at startup; it stays unread under the OS sandbox"
        );
    }

    // A live isolate keeps V8's shared read-only heap, which V8 frees with the
    // last isolate; without it every one-off at concurrency 1 rebuilds it.
    let (keeper_ready, keeper_up) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("iso4-keeper".to_string())
        .spawn(move || {
            sandbox::init_platform();
            let _keeper = ::v8::Isolate::new(iso4_v8_runtime::snapshot::create_params());
            keeper_ready.send(()).ok();
            loop {
                std::thread::park();
            }
        })
        .expect("spawn keeper thread");
    keeper_up.recv().expect("keeper isolate created");

    // Compute the V8 serialization probe (and with it this binary's write
    // format version) once, in a throwaway isolate, before any connection
    // arrives. The handshake in `session.rs` is then a byte comparison — no
    // isolate plumbing in the session layer, no per-connection cost.
    blob::probe();

    // No pre-bind cleanup: the host hands this process a fresh path inside a
    // per-sandbox private directory, so a file already at it means two
    // children were given the same path. Deleting it would hide that bug;
    // failing the bind surfaces it.
    let listener = match UnixListener::bind(&socket_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[iso4-v8] failed to bind socket at {socket_path}: {e}");
            std::process::exit(1);
        }
    };

    eprintln!("[iso4-v8] listening on {socket_path}");

    // One line answering what a capacity refusal makes an operator ask:
    // where the lines sit and what derived them.
    const MB: u64 = 1024 * 1024;
    let budget = if warm_budget_bytes == 0 {
        "disabled".to_string()
    } else {
        format!("{} MB", warm_budget_bytes / MB)
    };
    let default_heap_mb = ipc::DEFAULT_MEMORY_MB;
    let warm_ceiling_mb = default_heap_mb + policy::heap_band_mb(default_heap_mb);
    match container::limit_info() {
        Some((limit, source)) => eprintln!(
            "[iso4-v8] capacity: container limit {} MB ({source}), host reserve {} MB, \
             admission line {} MB, warm budget {budget}, default run heap \
             {default_heap_mb} MB (warm-run ceiling {warm_ceiling_mb} MB)",
            limit / MB,
            container::host_reserve_bytes() / MB,
            hard_line_bytes / MB,
        ),
        None => eprintln!(
            "[iso4-v8] capacity: container limit unreadable — admission line disabled; \
             warm budget {budget}, default run heap {default_heap_mb} MB \
             (warm-run ceiling {warm_ceiling_mb} MB)"
        ),
    }

    // Shared state across all connection threads: prefix snapshots and the
    // counter used to generate unique PrefixIds. Access control is the
    // owner-only directory the host created the socket path in — the kernel
    // checks it on every connect, so no application-level secret is needed.
    let shared = Arc::new(session::SharedState::new(
        warm_budget_bytes,
        hard_line_bytes,
    ));

    // Cold start: one run per core until a completed run reports its shape.
    warm::seed_slot_allowance(cores);

    hardening::lock_syscalls(sandbox);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || session::handle_client(stream, shared));
            }
            Err(e) => {
                eprintln!("[iso4-v8] accept error: {e}");
                break;
            }
        }
    }
}

fn parse_args() -> (String, u64, u64, u64) {
    let args: Vec<String> = std::env::args().collect();
    let mut socket: Option<String> = None;
    let mut warm_budget_bytes: u64 = 0;
    let mut host_reserve_bytes: u64 = container::DEFAULT_HOST_RESERVE_BYTES;
    let mut idle_settle_secs: u64 = 0;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => {
                socket = Some(args[i + 1].clone());
                i += 2;
            }
            "--warm-budget-bytes" if i + 1 < args.len() => {
                // The one RSS mark the registry sheds against. 0 is
                // valid and means watermarks off; absent means the same.
                // Concurrency needs no flag — the host pool bounds it, and
                // there is no instance-count cap (celld's stance).
                match args[i + 1].parse::<u64>() {
                    Ok(n) => warm_budget_bytes = n,
                    Err(_) => {
                        eprintln!(
                            "[iso4-v8] --warm-budget-bytes must be a non-negative integer, got {:?}",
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
                        eprintln!(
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
                        eprintln!(
                            "[iso4-v8] --idle-settle-secs must be a non-negative integer, got {:?}",
                            args[i + 1]
                        );
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            arg => {
                // Fatal, like every other bad input here. Continuing would
                // leave a mistyped `--warm-budget-bytes` at its initial 0,
                // which means watermarks off — the memory ceiling silently
                // absent, with one stderr line to say so.
                eprintln!("[iso4-v8] unknown argument: {arg}");
                std::process::exit(1);
            }
        }
    }

    let socket = socket.unwrap_or_else(|| {
        eprintln!("[iso4-v8] --socket <path> is required");
        std::process::exit(1);
    });

    (
        socket,
        warm_budget_bytes,
        host_reserve_bytes,
        idle_settle_secs,
    )
}
