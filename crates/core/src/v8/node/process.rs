//! `node:process`: the curated `process` global and the per-run
//! `process.env` snapshot (DESIGN.md §4.2.2).

use std::collections::HashMap;

use crate::v8::globals::{define_global, eval_script};
use crate::v8::isolate::{end_run_here, TerminationReason};
use crate::v8::runtable::{rider_parts, slot_table, RunCallState};
use crate::v8::RunError;

/// Reserved module specifier that resolves to the built-in process module.
pub(crate) const PROCESS_SPECIFIER: &str = "node:process";

/// ESM source of the built-in `node:process` module.
pub(crate) const PROCESS_MODULE_SRC: &str = "export default globalThis.process;\n";

/// Private key on `globalThis` caching the setup stage's env object, so prefix
/// code sees its own writes.
const SETUP_ENV_KEY: &str = "iso4.setupEnv";

/// Evaluated once, into the startup snapshot. `process.env` is one proxy that asks
/// `getEnv()` for the current run's entries each time, so a kept reference carries none.
const PROCESS_FACTORY_SRC: &str = r#"
(function (getEnv, exit) {
  'use strict';
  const kListener = Symbol('listener');
  const { defineProperty, deleteProperty, get, getOwnPropertyDescriptor, has, ownKeys, set } = Reflect;
  const entries = () => {
    const env = getEnv();
    if (env === undefined)
      throw new TypeError('process.env is unavailable (iso4 internal error)');
    return env;
  };
  // Defined, not set: `__proto__` becomes an entry like any other name.
  const write = (key, value) => {
    if (typeof key === 'symbol' || typeof value === 'symbol')
      throw new TypeError('Cannot convert a Symbol value to a string');
    value = `${value}`;
    return defineProperty(entries(), key, {
      __proto__: null, value, writable: true, enumerable: true, configurable: true,
    });
  };
  const env = new Proxy({}, {
    __proto__: null,
    // The receiver keeps an inherited getter from seeing the entries object.
    get: (_, key, receiver) => get(entries(), key, receiver),
    // An object that inherits from env gets a property of its own, as in Node.
    set: (_, key, value, receiver) => receiver === env
      ? write(key, value) : set({ __proto__: null }, key, value, receiver),
    has: (_, key) => has(entries(), key),
    deleteProperty: (_, key) => deleteProperty(entries(), key),
    ownKeys: () => ownKeys(entries()),
    getOwnPropertyDescriptor: (_, key) => getOwnPropertyDescriptor(entries(), key),
    defineProperty(_, key, desc) {
      if (!('value' in desc && desc.writable && desc.enumerable && desc.configurable))
        throw new TypeError(
          "'process.env' only accepts a configurable, writable, and enumerable data descriptor");
      return write(key, desc.value);
    },
    preventExtensions: () => false,
    setPrototypeOf: () => false,
  });
  const listeners = new Map();
  const process = {
    get env() { return env; },
    platform: 'linux',
    arch: 'x64',
    title: 'iso4',
    argv: ['iso4'],
    argv0: 'iso4',
    execArgv: [],
    pid: 1,
    ppid: 0,
    nextTick(callback, ...args) {
      if (typeof callback !== 'function')
        throw new TypeError('process.nextTick callback must be a function');
      Promise.resolve().then(() => { callback(...args); });
    },
    exit(code) {
      exit(code ?? 0);
    },
    memoryUsage() {
      return { rss: 0, heapTotal: 0, heapUsed: 0, external: 0, arrayBuffers: 0 };
    },
    getBuiltinModule(id) {
      if (id === 'process' || id === 'node:process') return process;
      if (id === 'async_hooks' || id === 'node:async_hooks')
        return { AsyncLocalStorage: globalThis[Symbol.for('iso4.async_hooks.AsyncLocalStorage')] };
      return undefined;
    },
    emitWarning(warning, type) {
      const err = warning instanceof Error ? warning : new Error(`${warning}`);
      if (!(warning instanceof Error))
        err.name = typeof type === 'string' ? type : 'Warning';
      Promise.resolve().then(() => {
        if (!process.emit('warning', err))
          globalThis.console?.warn?.(`${err.name}: ${err.message}`);
      });
    },
    on(name, fn) {
      let list = listeners.get(name);
      if (list === undefined) { list = []; listeners.set(name, list); }
      list.push(fn);
      return process;
    },
    addListener(name, fn) { return process.on(name, fn); },
    once(name, fn) {
      let fired = false;
      const wrapped = (...args) => {
        if (fired) return;
        fired = true;
        process.off(name, wrapped);
        fn(...args);
      };
      wrapped[kListener] = fn;
      return process.on(name, wrapped);
    },
    off(name, fn) {
      const list = listeners.get(name);
      if (list !== undefined) {
        const i = list.findIndex((l) => l === fn || l[kListener] === fn);
        if (i !== -1) list.splice(i, 1);
      }
      return process;
    },
    removeListener(name, fn) { return process.off(name, fn); },
    removeAllListeners(name) {
      if (name === undefined) listeners.clear();
      else listeners.delete(name);
      return process;
    },
    listeners(name) {
      return (listeners.get(name) ?? []).map((f) => f[kListener] ?? f);
    },
    listenerCount(name) {
      return (listeners.get(name) ?? []).length;
    },
    emit(name, ...args) {
      const list = listeners.get(name);
      if (list === undefined || list.length === 0) return false;
      for (const fn of [...list]) fn(...args);
      return true;
    },
  };
  return process;
})
"#;

/// Install the non-enumerable `process` global. Snapshot creation only; the
/// natives find the run table and the reason cell through isolate slots.
pub(crate) fn install_process(scope: &mut v8::PinScope) -> Result<(), RunError> {
    let fail = |what: &str| RunError::Internal(format!("failed to install process: {what}"));
    let env = v8::Function::builder(process_env_callback)
        .build(scope)
        .ok_or_else(|| fail("env"))?;
    let exit = v8::Function::builder(process_exit_callback)
        .build(scope)
        .ok_or_else(|| fail("exit"))?;
    let factory = eval_script(scope, PROCESS_FACTORY_SRC, "<iso4:process>")?;
    let factory =
        v8::Local::<v8::Function>::try_from(factory).map_err(|_| fail("not a factory"))?;
    let undefined = v8::undefined(scope).into();
    let process = factory
        .call(scope, undefined, &[env.into(), exit.into()])
        .ok_or_else(|| fail("factory threw"))?;
    define_global(scope, "process", process, false)
}

/// Whose env a read of `process.env` sees.
enum EnvOwner {
    /// A live run; its state pointer is valid for the rest of the turn.
    Run(*const RunCallState),
    /// Prefix evaluation: one object shared by the whole setup stage.
    Setup,
    /// Leftover code of the run with this token (0 = the prefix) in another run's turn.
    Stale(u64),
}

/// Native behind `process.env`. Stricter than [`crate::v8::runtable::attributed_state`]:
/// env is confidential, so leftover code gets its own copy of the prefix env,
/// kept while the same run owns the turns.
pub(crate) fn process_env_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(table) = slot_table(scope) else {
        return;
    };
    let current = table.current_token.get();
    let cped = scope.get_continuation_preserved_embedder_data();
    let rider = rider_parts(scope, cped).map(|(token, _)| token);
    let owner = {
        // Every turn installs its run's rider: code without one is the prefix's.
        let token = rider.unwrap_or(0);
        let state = table.state_ptr(token);
        if !state.is_null() {
            EnvOwner::Run(state)
        } else if current == 0 && token == 0 {
            EnvOwner::Setup
        } else {
            EnvOwner::Stale(token)
        }
    };
    match owner {
        EnvOwner::Run(state) => {
            // SAFETY: entry pointers are valid for the remainder of the turn.
            let state = unsafe { &*state };
            if let Some(cached) = state.env_object.borrow().as_ref() {
                rv.set(v8::Local::new(scope, cached));
                return;
            }
            let entries = state.env.as_ref().unwrap_or(&table.setup_env);
            if let Some(env) = build_env(scope, entries) {
                state.env_object.replace(Some(v8::Global::new(scope, env)));
                rv.set(env);
            }
        }
        EnvOwner::Setup => {
            let Some(name) = v8::String::new(scope, SETUP_ENV_KEY) else {
                return;
            };
            let key = v8::Private::for_api(scope, Some(name));
            let global = scope.get_current_context().global(scope);
            match global.get_private(scope, key) {
                Some(cached) if cached.is_object() => rv.set(cached),
                _ => {
                    if let Some(env) = build_env(scope, &table.setup_env) {
                        global.set_private(scope, key, env);
                        rv.set(env);
                    }
                }
            }
        }
        EnvOwner::Stale(rider) => {
            let mut stale = table.stale_env.borrow_mut();
            if stale.0 != current {
                *stale = (current, HashMap::new());
            }
            if let Some(cached) = stale.1.get(&rider) {
                rv.set(v8::Local::new(scope, cached));
            } else if let Some(env) = build_env(scope, &table.setup_env) {
                stale.1.insert(rider, v8::Global::new(scope, env));
                rv.set(env);
            }
        }
    }
}

fn build_env<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    entries: &[(String, String)],
) -> Option<v8::Local<'s, v8::Value>> {
    let target = v8::Object::new(scope);
    for (name, value) in entries {
        let name = v8::String::new(scope, name)?;
        let value = v8::String::new(scope, value)?;
        // Defined, not set: a `__proto__` entry stays an own property.
        target.create_data_property(scope, name.into(), value.into())?;
    }
    Some(target.into())
}

/// Native `process.exit`: ends the run with [`RunError::ProcessExit`] and never
/// returns to JS.
pub(crate) fn process_exit_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let code = {
        // A throwing `valueOf` must not outrun the exit.
        v8::tc_scope!(let tc, scope);
        args.get(0).int32_value(tc).unwrap_or(0)
    };
    // Not landed yet: the pending terminate and the reason end the run at the next check.
    end_run_here(scope, TerminationReason::Exit(code));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    use super::*;
    use crate::testval::TestValue as WireValue;
    use crate::types::EnvEntries;
    use crate::v8::isolate::InstanceCore;
    use crate::v8::runloop::{run_call_on_core_with_env, run_module};
    use crate::v8::testsupport::{call_spec, get_default, has_line, run_err, run_ok, value_of};
    use crate::v8::{
        create_instance_core, init_platform, CallOutcome, Limits, OomRunLabel, Output, PrefixSpec,
        RunIo,
    };

    fn entries(pairs: &[(&str, &str)]) -> EnvEntries {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn run_with_env(code: &str, pairs: &[(&str, &str)]) -> Output {
        init_platform();
        run_module(
            code,
            "<iso4>",
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            Some(entries(pairs)),
            None,
            Arc::new(crate::link::NoopObserver),
            None,
            None,
        )
        .0
        .map_err(|failure| failure.error)
        .expect("the run succeeds")
    }

    fn warm(code: &str, pairs: &[(&str, &str)]) -> InstanceCore {
        init_platform();
        create_instance_core(
            PrefixSpec {
                code,
                filename: "<prefix>",
                globals: &[],
                env: &entries(pairs),
                code_cache: None,
            },
            &[],
            0,
            OomRunLabel::NONE,
            None,
        )
        .map_err(|failure| failure.error)
        .expect("the prefix evaluates")
    }

    fn call(core: &mut InstanceCore, export: &str, env: Option<&[(&str, &str)]>) -> CallOutcome {
        run_call_on_core_with_env(
            core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec(export, &[]),
            env.map(entries),
        )
    }

    fn call_ok(core: &mut InstanceCore, export: &str, env: Option<&[(&str, &str)]>) -> String {
        match value_of(&call(core, export, env).result.expect("the call succeeds")) {
            WireValue::String(value) => value,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    #[test]
    fn process_is_a_non_enumerable_global_with_an_empty_env() {
        let out = run_ok(
            "export default [typeof process, Object.keys(globalThis).includes('process'), \
             JSON.stringify(process.env)].join('|')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("object|false|{}"));
    }

    #[test]
    fn process_env_carries_the_entries_in_order() {
        let out = run_with_env(
            "export default JSON.stringify(process.env) + Object.hasOwn(process.env, '__proto__')",
            &[("B", "1"), ("A", "ü"), ("__proto__", "own")],
        );
        assert_eq!(
            get_default(&out).as_deref(),
            Some(r#"{"B":"1","A":"ü","__proto__":"own"}true"#)
        );
    }

    #[test]
    fn process_env_writes_coerce_to_strings() {
        let out = run_with_env(
            "process.env.N = 42\n\
             Object.defineProperty(process.env, 'D', { value: true, enumerable: true, \
             configurable: true, writable: true })\n\
             delete process.env.GONE\n\
             let threw = false\n\
             try { process.env.S = Symbol('s') } catch (e) { threw = e instanceof TypeError }\n\
             export default JSON.stringify([process.env, threw, process.env === process.env])",
            &[("GONE", "x")],
        );
        assert_eq!(
            get_default(&out).as_deref(),
            Some(r#"[{"N":"42","D":"true"},true,true]"#)
        );
    }

    #[test]
    fn process_env_acts_like_an_object_of_entries() {
        let out = run_with_env(
            "const { env } = process\n\
             const throws = (f) => { try { f(); return false } catch (e) { return e instanceof TypeError } }\n\
             env['__proto__'] = 'own'\n\
             export default JSON.stringify([\n\
               Object.keys(env), { ...env }.A, 'A' in env, 'B' in env, env.__proto__,\n\
               Object.getPrototypeOf(env) === Object.prototype,\n\
               throws(() => Object.freeze(env)), throws(() => Object.setPrototypeOf(env, null)),\n\
               throws(() => Object.defineProperty(env, 'X', { value: '1' })), env.X === undefined,\n\
             ])",
            &[("A", "1")],
        );
        assert_eq!(
            get_default(&out).as_deref(),
            Some(r#"[["A","__proto__"],"1",true,false,"own",true,true,true,true,true]"#)
        );
    }

    #[test]
    fn process_module_is_the_global() {
        let out = run_ok(
            "import process from 'node:process'\n\
             export default [process === globalThis.process, process.platform, process.arch, \
             process.title, process.pid, process.ppid, typeof process.version, \
             typeof process.versions, typeof process.cwd].join('|')",
        );
        assert_eq!(
            get_default(&out).as_deref(),
            Some("true|linux|x64|iso4|1|0|undefined|undefined|undefined")
        );
    }

    #[test]
    fn process_get_builtin_module_resolves_the_two_builtins() {
        let out = run_ok(
            "import { AsyncLocalStorage } from 'node:async_hooks'\n\
             export default [\n\
               process.getBuiltinModule('node:async_hooks').AsyncLocalStorage === AsyncLocalStorage,\n\
               process.getBuiltinModule('process') === process,\n\
               String(process.getBuiltinModule('node:fs')),\n\
             ].join('|')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("true|true|undefined"));
    }

    #[test]
    fn process_next_tick_is_a_microtask() {
        let out = run_ok(
            "const order = []\n\
             process.nextTick((v) => order.push(v), 'tick')\n\
             order.push('sync')\n\
             export default await Promise.resolve().then(() => order.join('|'))",
        );
        assert_eq!(get_default(&out).as_deref(), Some("sync|tick"));
    }

    #[test]
    fn process_emit_warning_goes_to_listeners_or_stderr() {
        let out = run_ok(
            "process.emitWarning('careful')\n\
             export default await Promise.resolve().then(() => 'done')",
        );
        assert!(has_line(&out.stderr, "Warning: careful"));
        let out = run_ok(
            "let seen = ''\n\
             process.once('warning', (w) => { seen += w.message })\n\
             process.emitWarning('handled')\n\
             await Promise.resolve()\n\
             export default seen + process.listenerCount('warning')",
        );
        assert_eq!(get_default(&out).as_deref(), Some("handled0"));
        assert!(!has_line(&out.stderr, "handled"));
    }

    #[test]
    fn a_write_through_an_heir_of_env_stays_on_the_heir() {
        let out = run_with_env(
            "const heir = Object.create(process.env)\n\
             heir.A = 2\n\
             heir.B = 3\n\
             export default JSON.stringify([heir, process.env])",
            &[("A", "1")],
        );
        assert_eq!(
            get_default(&out).as_deref(),
            Some(r#"[{"A":2,"B":3},{"A":"1"}]"#)
        );
    }

    #[test]
    fn process_exit_converts_its_code_to_an_int32() {
        for (code, exit) in [
            ("1.9", 1),
            ("NaN", 0),
            ("2 ** 40 + 3", 3),
            ("'7'", 7),
            ("", 0),
            ("10n", 0),
            ("Symbol()", 0),
        ] {
            let error = run_err(&format!("process.exit({code})"));
            assert!(
                matches!(error, RunError::ProcessExit(n) if n == exit),
                "{code}: {error:?}"
            );
        }
    }

    #[test]
    fn a_once_listener_fires_once_in_a_nested_emit() {
        let out = run_ok(
            "let n = 0\n\
             const outer = () => { process.off('x', outer); process.emit('x') }\n\
             process.on('x', outer).once('x', () => { n++ })\n\
             process.emit('x')\n\
             export default n",
        );
        assert_eq!(get_default(&out).as_deref(), Some("1"));
    }

    #[test]
    fn process_exit_ends_the_run_uncatchably() {
        for (code, want) in [
            ("process.exit(3)", 3),
            ("process.exit()", 0),
            ("process.exit('7')", 7),
            ("process.exit({ valueOf() { throw 1 } })", 0),
            (
                "try { process.exit(4) } catch {} finally { for (;;) {} }",
                4,
            ),
            ("await null; process.exit(5)", 5),
        ] {
            match run_err(&format!("{code}; export default 'unreachable'")) {
                RunError::ProcessExit(got) => assert_eq!(got, want, "{code}"),
                other => panic!("{code}: expected ProcessExit, got {other:?}"),
            }
        }
        // A getter read while the exports are serialized.
        let error = run_err("export default { get x() { process.exit(6) } }");
        assert!(matches!(error, RunError::ProcessExit(6)), "{error:?}");
    }

    #[test]
    fn process_exit_in_a_warm_call_taints_the_instance() {
        let mut core = warm("export function quit() { process.exit(9) }", &[]);
        let outcome = call(&mut core, "quit", None);
        assert!(outcome.tainted);
        let error = outcome.result.expect_err("the run fails").error;
        assert!(matches!(error, RunError::ProcessExit(9)), "{error:?}");
        assert_eq!(error.code(), "ERR_PROCESS_EXIT");
    }

    #[test]
    fn process_exit_in_prefix_code_fails_the_cold_start_with_its_own_error() {
        let failed = crate::v8::testsupport::evaluate_prefix("process.exit(2)", &[], &[]);
        let error = failed.expect_err("the prefix fails").error;
        assert!(matches!(error, RunError::ProcessExit(2)), "{error:?}");
    }

    const READ: &str = "export const read = () => JSON.stringify(process.env)";

    #[test]
    fn a_call_env_replaces_the_prefix_env_and_its_absence_falls_back() {
        let mut core = warm(READ, &[("A", "1"), ("B", "1")]);
        assert_eq!(call_ok(&mut core, "read", None), r#"{"A":"1","B":"1"}"#);
        let env: &[(&str, &str)] = &[("A", "2")];
        assert_eq!(call_ok(&mut core, "read", Some(env)), r#"{"A":"2"}"#);
        assert_eq!(call_ok(&mut core, "read", Some(&[])), "{}");
        assert_eq!(call_ok(&mut core, "read", None), r#"{"A":"1","B":"1"}"#);
    }

    #[test]
    fn env_writes_stay_in_their_stage_and_run() {
        let mut core = warm(
            &format!(
                "process.env.A = 'setup'; const seen = process.env.A\n{READ}\n\
                 export function write() {{ process.env.A = 'run'; return seen + process.env.A }}"
            ),
            &[("A", "1")],
        );
        assert_eq!(call_ok(&mut core, "write", None), "setuprun");
        assert_eq!(call_ok(&mut core, "read", None), r#"{"A":"1"}"#);
    }

    #[test]
    fn an_env_reference_kept_by_the_prefix_follows_the_run() {
        let mut core = warm(
            "const { env } = process\n\
             export const write = () => { env.LEAK = 'x'; return JSON.stringify(env) }\n\
             export const read = () => JSON.stringify(env)",
            &[("A", "prefix")],
        );
        let (a, b): (&[_], &[_]) = (&[("A", "a")], &[("A", "b")]);
        assert_eq!(
            call_ok(&mut core, "write", Some(a)),
            r#"{"A":"a","LEAK":"x"}"#
        );
        assert_eq!(call_ok(&mut core, "read", Some(b)), r#"{"A":"b"}"#);
        assert_eq!(call_ok(&mut core, "read", None), r#"{"A":"prefix"}"#);
    }

    #[test]
    fn a_setup_continuation_never_reads_the_env_of_the_run_that_resumes_it() {
        let mut core = warm(
            "import { AsyncLocalStorage } from 'node:async_hooks'\n\
             let release\n\
             const gate = new Promise((r) => { release = r })\n\
             const seen = []\n\
             const look = async () => { await gate; seen.push(JSON.stringify(process.env)) }\n\
             look(); new AsyncLocalStorage().run(1, look)\n\
             export async function open() { release(); await gate; await 0; return seen.join() }\n\
             export const read = () => seen.join()",
            &[("STAGE", "prefix")],
        );
        let expected = r#"{"STAGE":"prefix"},{"STAGE":"prefix"}"#;
        let secret: &[_] = &[("SECRET", "a")];
        assert_eq!(call_ok(&mut core, "open", Some(secret)), expected);
        assert_eq!(call_ok(&mut core, "read", None), expected);
    }

    #[test]
    fn an_inherited_getter_sees_the_env_proxy_not_the_entries_object() {
        let out = run_with_env(
            "let self\n\
             Object.defineProperty(Object.prototype, 'peek', { get() { self = this; return 1 } })\n\
             process.env.peek\n\
             export default self === process.env",
            &[("A", "1")],
        );
        assert_eq!(get_default(&out).as_deref(), Some("true"));
    }

    #[test]
    fn leftover_code_keeps_its_own_env_writes_within_a_turn() {
        let mut core = warm(
            "let release\n\
             const gate = new Promise((r) => { release = r })\n\
             const seen = []\n\
             const leave = async (name) => {\n\
               await gate\n\
               process.env[name] = name\n\
               seen.push(JSON.stringify(process.env))\n\
             }\n\
             leave('S')\n\
             export const plant = () => { leave('P') }\n\
             export async function open() {\n\
               release(); await gate; await 0\n\
               return seen.join() + JSON.stringify(process.env)\n\
             }",
            &[("A", "1")],
        );
        call(&mut core, "plant", Some(&[("SECRET", "a")]));
        assert_eq!(
            call_ok(&mut core, "open", Some(&[("B", "b")])),
            r#"{"A":"1","S":"S"},{"A":"1","P":"P"}{"B":"b"}"#
        );
    }

    #[test]
    fn a_stale_continuation_never_reads_the_turn_owners_env() {
        let mut core = warm(
            "let release, stash\n\
             export function plant() {\n\
               stash = new Promise((r) => { release = r }).then(() => JSON.stringify(process.env))\n\
               return ''\n\
             }\n\
             export async function trigger() {\n\
               release()\n\
               const stale = await stash\n\
               return stale + JSON.stringify(process.env)\n\
             }",
            &[("STAGE", "prefix")],
        );
        call_ok(&mut core, "plant", Some(&[("SECRET", "a")]));
        assert_eq!(
            call_ok(&mut core, "trigger", Some(&[("SECRET", "b")])),
            r#"{"STAGE":"prefix"}{"SECRET":"b"}"#
        );
    }
}
