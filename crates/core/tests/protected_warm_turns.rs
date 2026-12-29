//! The production start order on V8's protected platform (memory protection
//! keys on x86_64 PKU hosts): warm turns hop the loop threads without a fault,
//! and loops started from a thread made before V8 are refused there.

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::AtomicU32;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use iso4_core::testing::testval::{to_blob, TestValue};
use iso4_core::{Addr, Caller, Engine, EngineOptions, Inbound, NoopObserver, Outbound};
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
    let engine = Arc::new(std::thread::scope(|scope| {
        let (early_pkru, early_up) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let early = scope.spawn(move || {
            early_pkru.send(iso4_core::testing::thread_pkru()).ok();
            if wait.recv().is_err() {
                return Ok(());
            }
            iso4_core::testing::start_loops(1, 1)
        });
        let early_pkru = early_up.recv().expect("early thread up");

        let engine = Engine::start(EngineOptions {
            cores: Some(std::num::NonZeroUsize::new(4).unwrap()),
            ..EngineOptions::default()
        })
        .expect("engine start");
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
        go.send(()).expect("signal the early thread");
        let early = early.join().expect("early thread");
        if v8_key {
            let err = early.expect_err("refused without V8's key");
            assert!(err.contains("memory protection key"), "{err}");
        } else {
            assert!(early.is_ok(), "{early:?}");
        }
        engine
    }));

    let (link, host) = iso4_core::testing::channel_link();
    let caller = Caller {
        link,
        observer: Arc::new(NoopObserver),
        call_ids: Arc::new(AtomicU32::new(0)),
        brand_key: String::new(),
    };
    let heap = types::HeapLimits {
        soft_memory_mb: 0,
        hard_memory_mb: 64,
    };
    let prefixes = ["p0", "p1", "p2", "p3"];
    for id in prefixes {
        engine
            .prepare(
                id.to_string(),
                "export async function f(n) { await ready(); let s = 0; for (let i = 0; i < n; i++) { \
                 await new Promise((r) => setTimeout(r, 1)); s += i } return s }"
                    .to_string(),
                None,
                heap,
                vec![types::HostGlobalDef::bridge("ready")],
                Vec::new(),
                Vec::new(),
                [0; 16],
            )
            .expect("stored");
    }
    // Wait for each call to leave the ready queue before submitting the next.
    // Hold the replies until the whole batch has started, so timer turns still overlap.
    let mut run_id = 0;
    for _ in 0..8 {
        let mut ready = Vec::new();
        let mut pending = HashSet::new();
        for id in prefixes {
            for _ in 0..4 {
                run_id += 1;
                let req = types::PrefixRunRequest {
                    env: None,
                    run_id,
                    prefix_id: id.to_string(),
                    hash: [0; 16],
                    limits: types::RunLimits::default(),
                    globals: vec![types::HostGlobalDef::bridge("ready")],
                    import_rebinds: Vec::new(),
                    call: types::CallSpec {
                        export_path: "f".to_string(),
                        args_blob: to_blob(&TestValue::Array(vec![TestValue::Number(5.0)])),
                    },
                };
                let mut handle = None;
                engine
                    .prefix_run(req, &caller, &mut |run| handle = Some(run))
                    .expect("prefix_run refused");
                let (addr, msg) = host
                    .recv_timeout(Duration::from_secs(30))
                    .expect("the call reached ready()");
                assert_eq!(addr, Addr::Run(run_id));
                let Outbound::BridgeCall {
                    call_id, target, ..
                } = msg
                else {
                    panic!("expected ready(), got {msg:?}");
                };
                assert_eq!(target, types::BridgeTarget::Global("ready".to_string()));
                ready.push((handle.expect("run registered"), call_id));
                pending.insert(addr);
            }
        }
        for (handle, call_id) in ready {
            handle.deliver(Inbound::BridgeResponse {
                call_id,
                result: Ok(None),
            });
        }
        while !pending.is_empty() {
            let (addr, msg) = host
                .recv_timeout(Duration::from_secs(30))
                .expect("a result");
            assert!(pending.remove(&addr), "unexpected result for {addr:?}");
            match msg {
                Outbound::Result {
                    completion: types::RunCompletion::Success(_),
                } => {}
                other => panic!("expected a success, got {other:?}"),
            }
        }
    }
}
