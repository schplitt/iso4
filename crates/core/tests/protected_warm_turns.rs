//! The production start order on V8's protected platform (memory protection
//! keys on x86_64 PKU hosts): warm turns hop the loop threads without a fault,
//! and loops started from a thread made before V8 are refused there.

use std::io::Write;
use std::sync::atomic::AtomicU32;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use iso4_core::testing::testval::{to_blob, TestValue};
use iso4_core::{Caller, Engine, EngineOptions, NoopObserver, Outbound};
use iso4_types as types;

/// Linux /proc/cpuinfo has `ospke`: the OS enabled protection keys.
fn ospke() -> bool {
    std::fs::read_to_string("/proc/cpuinfo")
        .map(|info| {
            info.lines()
                .find(|l| l.starts_with("flags"))
                .is_some_and(|l| l.split_whitespace().any(|f| f == "ospke"))
        })
        .unwrap_or(false)
}

#[test]
fn warm_turns_run_on_protected_loops_started_after_v8() {
    let (early_pkru, early_up) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let early = std::thread::spawn(move || {
        early_pkru.send(iso4_core::testing::thread_pkru()).ok();
        wait.recv().ok();
        iso4_core::testing::start_loops(1, 1)
    });
    let early_pkru = early_up.recv().expect("early thread up");

    let engine = Arc::new(
        Engine::start(EngineOptions {
            cores: Some(std::num::NonZeroUsize::new(4).unwrap()),
            ..EngineOptions::default()
        })
        .expect("engine start"),
    );
    // V8 took a key iff its thread lost an access-disable bit the early one kept.
    let v8_key = match (early_pkru, iso4_core::testing::thread_pkru()) {
        (Some(early), Some(v8)) => early & !v8 & 0x5555_5555 != 0,
        _ => false,
    };
    // Uncaptured, so the CI log shows whether this ran on a PKU host.
    writeln!(
        std::io::stderr(),
        "pku: ospke={} v8_key={}",
        u8::from(ospke()),
        u8::from(v8_key)
    )
    .ok();
    let (link, host) = iso4_core::testing::channel_link();
    let member = types::MemberId([1; 16]);
    let caller = Caller {
        link,
        observer: Arc::new(NoopObserver),
        call_ids: Arc::new(AtomicU32::new(0)),
        brand_key: String::new(),
        member,
    };
    let heap = types::HeapLimits {
        soft_memory_mb: 0,
        hard_memory_mb: 64,
    };
    let prefixes = ["p0", "p1", "p2", "p3"];
    for id in prefixes {
        engine
            .prepare(
                member,
                id.to_string(),
                "export async function f(n) { let s = 0; for (let i = 0; i < n; i++) { \
                 await new Promise((r) => setTimeout(r, 1)); s += i } return s }"
                    .to_string(),
                None,
                heap,
                Vec::new(),
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
    }
    // Rounds of concurrent calls: new and reused instances, timer turns on any loop.
    let mut run_id = 0;
    for _ in 0..8 {
        let mut sent = 0;
        for id in prefixes {
            for _ in 0..4 {
                run_id += 1;
                let req = types::PrefixRunRequest {
                    run_id,
                    prefix_id: id.to_string(),
                    hash: [0; 16],
                    limits: types::RunLimits::default(),
                    globals: Vec::new(),
                    import_rebinds: Vec::new(),
                    call: types::CallSpec {
                        export_path: "f".to_string(),
                        args_blob: to_blob(&TestValue::Array(vec![TestValue::Number(5.0)])),
                    },
                };
                engine
                    .prefix_run(req, &caller, &mut |_| {})
                    .expect("prefix_run refused");
                sent += 1;
            }
        }
        for _ in 0..sent {
            let (_, msg) = host
                .recv_timeout(Duration::from_secs(30))
                .expect("a result");
            match msg {
                Outbound::Result {
                    completion: types::RunCompletion::Success(_),
                } => {}
                other => panic!("expected a success, got {other:?}"),
            }
        }
    }

    go.send(()).ok();
    let early = early.join().expect("early thread");
    if v8_key {
        let err = early.expect_err("refused without V8's key");
        assert!(err.contains("memory protection key"), "{err}");
    } else {
        assert!(early.is_ok(), "{early:?}");
    }
}
