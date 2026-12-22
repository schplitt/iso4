//! `console.*` capture: five methods wrapped natively, rendered to one line
//! each, buffered per run under its byte caps and echoed to the observer.

use crate::link::ConsoleStream;
use crate::v8::exceptions::capped_text_lossy;
use crate::v8::isolate::LogBuffers;
use crate::v8::runtable::{attributed_state, slot_table};
use crate::v8::RunError;

/// Wrap five methods on V8's own `console` — replacing the object would delete
/// 18 others. Unwrapped ones no-op: no `ConsoleDelegate` is registered.
/// Table in `docs/conformance.md`.
pub(crate) fn install_console(scope: &mut v8::PinScope) -> Result<(), RunError> {
    let global = scope.get_current_context().global(scope);
    let console_key = v8::String::new(scope, "console")
        .ok_or_else(|| RunError::Internal("failed to intern console".to_string()))?;
    let console: v8::Local<v8::Object> = global
        .get(scope, console_key.into())
        .and_then(|value| value.try_into().ok())
        .ok_or_else(|| RunError::Internal("V8 console object is missing".to_string()))?;

    for name in ["log", "debug", "info"] {
        let key = v8::String::new(scope, name)
            .ok_or_else(|| RunError::Internal(format!("failed to intern console.{name}")))?;
        let function = v8::Function::builder(console_stdout_callback)
            .build(scope)
            .ok_or_else(|| RunError::Internal(format!("failed to create console.{name}")))?;
        console
            .set(scope, key.into(), function.into())
            .ok_or_else(|| RunError::Internal(format!("failed to install console.{name}")))?;
    }

    for name in ["warn", "error"] {
        let key = v8::String::new(scope, name)
            .ok_or_else(|| RunError::Internal(format!("failed to intern console.{name}")))?;
        let function = v8::Function::builder(console_stderr_callback)
            .build(scope)
            .ok_or_else(|| RunError::Internal(format!("failed to create console.{name}")))?;
        console
            .set(scope, key.into(), function.into())
            .ok_or_else(|| RunError::Internal(format!("failed to install console.{name}")))?;
    }

    Ok(())
}

pub(crate) fn console_stdout_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    append_console_line(scope, args, true);
    rv.set_undefined();
}

pub(crate) fn console_stderr_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    append_console_line(scope, args, false);
    rv.set_undefined();
}

/// Render every argument and join with spaces. One TryCatch for the whole
/// line — rendering reads guest properties (`toJSON`, `stack`) that may throw,
/// and the reset between args stops one from leaking into the next.
fn render_console_line(
    scope: &mut v8::PinScope,
    args: &v8::FunctionCallbackArguments,
) -> Option<String> {
    v8::tc_scope!(let tc, scope);
    let mut parts = Vec::with_capacity(args.length() as usize);
    for i in 0..args.length() {
        parts.push(render_console_arg(tc, args.get(i)));
        if tc.has_terminated() {
            return None;
        }
        tc.reset();
    }
    Some(parts.join(" "))
}

/// One console argument as text: JSON for plain data, `String(v)` otherwise.
/// Strings stay unquoted and errors carry their stack. Never throws — a
/// hostile getter degrades to a placeholder. See `docs/conformance.md`.
fn render_console_arg(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> String {
    if value.is_undefined() {
        return "undefined".to_string();
    }
    if value.is_null() {
        return "null".to_string();
    }
    // The common case: a logged string must not gain quotes.
    if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
        return capped_text_lossy(scope, text, usize::MAX);
    }
    if value.is_native_error() {
        return render_error_arg(scope, value);
    }
    if let Ok(typed) = v8::Local::<v8::TypedArray>::try_from(value) {
        return render_typed_array(scope, typed);
    }
    if is_json_renderable(value) {
        if let Some(text) = render_json_arg(scope, value) {
            if text != "{}" {
                return text;
            }
            // JSON said nothing. `String(v)` names a Map, a Promise or a
            // RegExp; for a genuinely empty object it says less than `{}`.
            let named = display_string(scope, value);
            return if named == "[object Object]" {
                text
            } else {
                named
            };
        }
        scope.reset();
        // `String(array)` would join every element into one V8 string.
        if is_json_array(scope, value) {
            return "[object Array]".to_string();
        }
    }
    display_string(scope, value)
}

/// `String(typed)` — the elements joined with commas — cut at `JSON_ARG_BYTES`
/// instead of built whole inside V8.
fn render_typed_array(scope: &v8::PinScope, typed: v8::Local<v8::TypedArray>) -> String {
    let mut out = String::new();
    for i in 0..typed.length() {
        let Some(text) = u32::try_from(i)
            .ok()
            .and_then(|i| typed.get_index(scope, i))
            .and_then(|element| element.to_string(scope))
        else {
            break;
        };
        if i > 0 {
            out.push(',');
        }
        out.push_str(&text.to_rust_string_lossy(scope));
        if out.len() > JSON_ARG_BYTES {
            out.truncate(out.floor_char_boundary(JSON_ARG_BYTES));
            out.push_str("… [truncated by iso4]");
            break;
        }
    }
    out
}

/// Plain data only: primitives, arrays, `{}`-shaped objects, and anything that
/// opts in with a `toJSON` method. A `Promise`, a `Map`, or a class instance
/// serializes to `{}`, so those take the `String(v)` path instead.
fn is_json_renderable(value: v8::Local<v8::Value>) -> bool {
    if value.is_number() || value.is_boolean() || value.is_array() {
        return true;
    }
    // Binary data serializes to a per-byte object — huge and less readable
    // than `String(v)`, which gives the element list.
    value.is_object() && !value.is_array_buffer() && !value.is_array_buffer_view()
}

/// Rendered JSON per argument; the walk stops there and marks the cut.
const JSON_ARG_BYTES: usize = 64 * 1024;
/// Deeper nesting fails the render, as V8's stack limit fails `JSON.stringify`.
const JSON_MAX_DEPTH: usize = 256;

/// What `JSON.stringify(value)` gives, walked here so no guest string is ever
/// flattened. `None` where JSON throws (a cycle, a BigInt) or yields
/// `undefined` (a function, a symbol) — both fall back to `String(v)`.
fn render_json_arg(scope: &mut v8::PinScope, value: v8::Local<v8::Value>) -> Option<String> {
    v8::scope!(let scope, scope);
    let mut walk = JsonWalk {
        out: String::new(),
        stack: Vec::new(),
        to_json: v8::String::new(scope, "toJSON")?,
    };
    let key = v8::String::empty(scope).into();
    let value = walk.resolve(scope, key, value)??;
    match walk.write(scope, value)? {
        Flow::Wrote => Some(walk.out),
        Flow::Full => {
            walk.out.push_str("… [truncated by iso4]");
            Some(walk.out)
        }
    }
}

enum Flow {
    Wrote,
    /// `JSON_ARG_BYTES` reached; `out` holds the cut text.
    Full,
}

struct JsonWalk<'s> {
    out: String,
    stack: Vec<v8::Local<'s, v8::Object>>,
    to_json: v8::Local<'s, v8::String>,
}

impl<'s> JsonWalk<'s> {
    /// The value JSON serializes for `value` at `key`, after `toJSON` and
    /// unwrapping: `Some(None)` when it serializes to `undefined`, `None` when
    /// JSON would throw.
    fn resolve(
        &mut self,
        scope: &mut v8::PinScope<'s, '_>,
        key: v8::Local<'s, v8::Value>,
        mut value: v8::Local<'s, v8::Value>,
    ) -> Option<Option<v8::Local<'s, v8::Value>>> {
        if value.is_object() || value.is_big_int() {
            let to_json = value.to_object(scope)?.get(scope, self.to_json.into())?;
            if let Ok(to_json) = v8::Local::<v8::Function>::try_from(to_json) {
                let key = key.to_string(scope)?;
                value = to_json.call(scope, value, &[key.into()])?;
            }
        }
        if value.is_number_object() {
            value = value.to_number(scope)?.into();
        } else if value.is_string_object() {
            value = value.to_string(scope)?.into();
        } else if value.is_boolean_object() {
            // No rusty_v8 call reads [[BooleanData]]; the serializer writes it
            // as the last byte, `y` or `x`, without running guest code.
            let bytes = crate::blob::serialize_value(scope, value).ok()?;
            value = v8::Boolean::new(scope, bytes.last() == Some(&b'y')).into();
        } else if value.is_big_int() || value.is_big_int_object() {
            return None;
        }
        let skipped = value.is_undefined() || value.is_symbol() || value.is_function();
        Some((!skipped).then_some(value))
    }

    /// Write a value `resolve` returned.
    fn write(
        &mut self,
        scope: &mut v8::PinScope<'s, '_>,
        value: v8::Local<'s, v8::Value>,
    ) -> Option<Flow> {
        if value.is_null() {
            return Some(self.push("null"));
        }
        if value.is_boolean() {
            return Some(self.push(if value.is_true() { "true" } else { "false" }));
        }
        if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
            return Some(self.string(scope, text, true));
        }
        if value.is_number() {
            if !value.number_value(scope)?.is_finite() {
                return Some(self.push("null"));
            }
            let text = value.to_string(scope)?.to_rust_string_lossy(scope);
            return Some(self.push(&text));
        }
        let object = v8::Local::<v8::Object>::try_from(value).ok()?;
        // `JSON.rawJSON` objects have a null prototype; their text goes out as is.
        if object
            .get_prototype(scope)
            .is_some_and(|proto| proto.is_null())
        {
            let global = scope.get_current_context().global(scope);
            let json_key = v8::String::new(scope, "JSON")?;
            let is_raw_key = v8::String::new(scope, "isRawJSON")?;
            let is_raw = global
                .get(scope, json_key.into())?
                .to_object(scope)?
                .get(scope, is_raw_key.into())?;
            if let Ok(is_raw) = v8::Local::<v8::Function>::try_from(is_raw) {
                if is_raw.call(scope, global.into(), &[value])?.is_true() {
                    let raw_key = v8::String::new(scope, "rawJSON")?;
                    let raw = object.get(scope, raw_key.into())?.to_string(scope)?;
                    return Some(self.string(scope, raw, false));
                }
            }
        }
        if self.stack.len() >= JSON_MAX_DEPTH || self.stack.contains(&object) {
            return None;
        }
        self.stack.push(object);
        let flow = if is_json_array(scope, value) {
            self.array(scope, object)
        } else {
            self.object(scope, object)
        };
        self.stack.pop();
        flow
    }

    fn array(
        &mut self,
        scope: &mut v8::PinScope<'s, '_>,
        array: v8::Local<'s, v8::Object>,
    ) -> Option<Flow> {
        let length_key = v8::String::new(scope, "length")?;
        let length = array
            .get(scope, length_key.into())?
            .to_number(scope)?
            .value();
        // V8's JSON throws past the array index range; the walk falls back.
        if length > f64::from(u32::MAX) {
            return None;
        }
        // ToLength: NaN and negatives are 0; the cast truncates.
        let length = if length > 0.0 { length as u32 } else { 0 };
        if let Flow::Full = self.push("[") {
            return Some(Flow::Full);
        }
        for i in 0..length {
            if i > 0 {
                if let Flow::Full = self.push(",") {
                    return Some(Flow::Full);
                }
            }
            let element = array.get_index(scope, i)?;
            let key = v8::Integer::new_from_unsigned(scope, i).into();
            let flow = match self.resolve(scope, key, element)? {
                Some(element) => self.write(scope, element)?,
                None => self.push("null"),
            };
            if let Flow::Full = flow {
                return Some(Flow::Full);
            }
        }
        Some(self.push("]"))
    }

    fn object(
        &mut self,
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
    ) -> Option<Flow> {
        // A typed array's own keys are its indices; listing them all first
        // would allocate one key per byte.
        let typed_length = v8::Local::<v8::TypedArray>::try_from(object)
            .ok()
            .map(|typed| typed.length());
        let keys = match typed_length {
            Some(_) => None,
            None => Some(object.get_own_property_names(
                scope,
                v8::GetPropertyNamesArgs {
                    mode: v8::KeyCollectionMode::OwnOnly,
                    property_filter: v8::PropertyFilter::ONLY_ENUMERABLE
                        | v8::PropertyFilter::SKIP_SYMBOLS,
                    index_filter: v8::IndexFilter::IncludeIndices,
                    // Index keys stay numbers: no string per index up front.
                    key_conversion: v8::KeyConversionMode::KeepNumbers,
                },
            )?),
        };
        let count = typed_length.unwrap_or_else(|| keys.map_or(0, |keys| keys.length() as usize));
        if let Flow::Full = self.push("{") {
            return Some(Flow::Full);
        }
        let mut first = true;
        for i in 0..count {
            let index = u32::try_from(i).ok()?;
            let key: v8::Local<v8::Value> = match keys {
                Some(keys) => keys.get_index(scope, index)?,
                None => v8::Integer::new_from_unsigned(scope, index).into(),
            };
            let member = object.get(scope, key)?;
            // Resolved before the key is written: a skipped member writes nothing.
            let Some(member) = self.resolve(scope, key, member)? else {
                continue;
            };
            if !first {
                if let Flow::Full = self.push(",") {
                    return Some(Flow::Full);
                }
            }
            first = false;
            let name = key.to_string(scope)?;
            if let Flow::Full = self.string(scope, name, true) {
                return Some(Flow::Full);
            }
            if let Flow::Full = self.push(":") {
                return Some(Flow::Full);
            }
            if let Flow::Full = self.write(scope, member)? {
                return Some(Flow::Full);
            }
        }
        Some(self.push("}"))
    }

    /// QuoteJSONString (or the text as is, unquoted), reading at most the
    /// units the budget has room for.
    fn string(
        &mut self,
        scope: &v8::PinScope<'s, '_>,
        text: v8::Local<'s, v8::String>,
        quoted: bool,
    ) -> Flow {
        let length = text.length();
        // Every unit takes at least one byte, so this is all that can fit.
        let room = JSON_ARG_BYTES.saturating_sub(self.out.len());
        let mut units = vec![0u16; length.min(room)];
        text.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
        let cut = units.len() < length;
        if cut && units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
            units.pop();
        }
        if quoted {
            self.out.push('"');
        }
        for decoded in char::decode_utf16(units.iter().copied()) {
            match decoded {
                Ok(c) if !quoted => self.out.push(c),
                Ok('"') => self.out.push_str("\\\""),
                Ok('\\') => self.out.push_str("\\\\"),
                Ok('\u{8}') => self.out.push_str("\\b"),
                Ok('\u{c}') => self.out.push_str("\\f"),
                Ok('\n') => self.out.push_str("\\n"),
                Ok('\r') => self.out.push_str("\\r"),
                Ok('\t') => self.out.push_str("\\t"),
                Ok(c) if c < ' ' => self.out.push_str(&format!("\\u{:04x}", c as u32)),
                Ok(c) => self.out.push(c),
                Err(lone) => self
                    .out
                    .push_str(&format!("\\u{:04x}", lone.unpaired_surrogate())),
            }
            if self.out.len() > JSON_ARG_BYTES {
                return self.cut();
            }
        }
        if cut {
            return self.cut();
        }
        if !quoted {
            return Flow::Wrote;
        }
        self.push("\"")
    }

    fn push(&mut self, text: &str) -> Flow {
        self.out.push_str(text);
        if self.out.len() > JSON_ARG_BYTES {
            return self.cut();
        }
        Flow::Wrote
    }

    fn cut(&mut self) -> Flow {
        self.out
            .truncate(self.out.floor_char_boundary(JSON_ARG_BYTES));
        Flow::Full
    }
}

/// IsArray: an array, or a proxy whose target is one, followed without
/// recursion so a long proxy chain cannot exhaust the native stack.
fn is_json_array<'s>(scope: &v8::PinScope<'s, '_>, mut value: v8::Local<'s, v8::Value>) -> bool {
    loop {
        if value.is_array() {
            return true;
        }
        match v8::Local::<v8::Proxy>::try_from(value) {
            Ok(proxy) => value = proxy.get_target(scope),
            Err(_) => return false,
        }
    }
}

/// The stack is the useful part of a logged error; `Name: message` when it is
/// absent or throws.
fn render_error_arg(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> String {
    if let Ok(object) = v8::Local::<v8::Object>::try_from(value) {
        if let Some(key) = v8::String::new(scope, "stack") {
            if let Some(stack) = object.get(scope, key.into()) {
                if let Ok(text) = v8::Local::<v8::String>::try_from(stack) {
                    return capped_text_lossy(scope, text, usize::MAX);
                }
            }
        }
        scope.reset();
    }
    display_string(scope, value)
}

/// `String(value)`, or a placeholder when even that throws.
fn display_string(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<v8::Value>,
) -> String {
    if scope.has_terminated() {
        return "[unprintable]".to_string();
    }
    // `String(symbol)` throws by spec; ToDetailString renders `Symbol(desc)`.
    if value.is_symbol() {
        let rendered = value
            .to_detail_string(scope)
            .map(|text| capped_text_lossy(scope, text, usize::MAX));
        scope.reset();
        return rendered.unwrap_or_else(|| "[unprintable]".to_string());
    }
    let rendered = value
        .to_string(scope)
        .map(|text| capped_text_lossy(scope, text, usize::MAX));
    scope.reset();
    rendered.unwrap_or_else(|| "[unprintable]".to_string())
}

fn append_console_line(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    stdout: bool,
) {
    let Some(table) = slot_table(scope) else {
        return;
    };

    // A kill mid-render drops the line; the termination stays pending.
    let Some(line) = render_console_line(scope, &args) else {
        return;
    };
    let state = attributed_state(scope, table);
    if state.is_null() {
        // No run owns this line: prefix warm-up output, delivered on the
        // cold-start call. (Uncapped — warm-up is host-authored code under
        // its own fixed budget.)
        append_capped_line(&mut table.setup_logs.borrow_mut(), stdout, line);
        return;
    }
    // SAFETY: entry pointers are valid for the remainder of the turn.
    let entry = unsafe { &*state };
    entry.observer.console(
        entry.addr,
        if stdout {
            ConsoleStream::Stdout
        } else {
            ConsoleStream::Stderr
        },
        &line,
    );
    append_capped_line(&mut entry.logs.borrow_mut(), stdout, line);
}

/// Push one console line into `buffers`, honouring its byte caps. Lines that
/// would push the total over the cap are silently dropped.
fn append_capped_line(buffers: &mut LogBuffers, stdout: bool, line: String) {
    if stdout {
        let limit = buffers.max_stdout_bytes as usize;
        if limit == 0 || buffers.stdout_bytes + line.len() <= limit {
            buffers.stdout_bytes += line.len();
            buffers.stdout.push(line);
        }
    } else {
        let limit = buffers.max_stderr_bytes as usize;
        if limit == 0 || buffers.stderr_bytes + line.len() <= limit {
            buffers.stderr_bytes += line.len();
            buffers.stderr.push(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::link::{Addr, Observer};
    use crate::v8::testsupport::{evaluate_prefix, get_default, has_line, run_code, run_ok};
    use crate::v8::{execute_with_io, init_platform, Limits, RunError, RunIo};

    // ── Console capture ───────────────────────────────────────────────────
    // Requires the console shim (Phase 3+).

    #[test]
    fn console_log_captured_in_stdout() {
        let out = run_ok(r#"console.log("hello from log"); export default 1"#);
        assert!(has_line(&out.stdout, "hello from log"));
    }

    #[test]
    fn console_error_captured_in_stderr() {
        let out = run_ok(r#"console.error("something went wrong"); export default 1"#);
        assert!(has_line(&out.stderr, "something went wrong"));
    }

    #[test]
    fn console_warn_captured_in_stderr() {
        let out = run_ok(r#"console.warn("watch out"); export default 1"#);
        assert!(has_line(&out.stderr, "watch out"));
    }

    #[test]
    fn console_debug_captured_in_stdout() {
        let out = run_ok(r#"console.debug("debugging"); export default 1"#);
        assert!(has_line(&out.stdout, "debugging"));
    }

    #[test]
    fn console_info_captured_in_stdout() {
        let out = run_ok(r#"console.info("just so you know"); export default 1"#);
        assert!(has_line(&out.stdout, "just so you know"));
    }

    #[test]
    fn multiple_console_logs_all_captured() {
        let out = run_ok(
            r#"
            console.log("line one");
            console.log("line two");
            console.log("line three");
            export default 1
            "#,
        );
        assert!(has_line(&out.stdout, "line one"));
        assert!(has_line(&out.stdout, "line two"));
        assert!(has_line(&out.stdout, "line three"));
    }

    #[test]
    fn console_log_does_not_bleed_into_stderr() {
        let out = run_ok(r#"console.log("stdout only"); export default 1"#);
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn console_lines_reach_the_observer_before_the_caps_apply() {
        struct Recorder(Mutex<Vec<(Addr, ConsoleStream, String)>>);
        impl Observer for Recorder {
            fn console(&self, to: Addr, stream: ConsoleStream, line: &str) {
                self.0.lock().unwrap().push((to, stream, line.to_string()));
            }
        }
        init_platform();
        let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
        let out = execute_with_io(
            "console.log('a'); console.error('b'); console.log('c'.repeat(100)); export default 1",
            None,
            Limits {
                max_stdout_bytes: 1,
                ..Default::default()
            },
            &[],
            &[],
            RunIo::None,
            0,
            Arc::new(AtomicU32::new(0)),
            None,
            None,
            Arc::clone(&recorder) as Arc<dyn Observer>,
            None,
            None,
        )
        .0
        .unwrap();
        // The result keeps the capped buffers; the observer saw every line.
        assert_eq!(out.stdout, vec!["a".to_string()]);
        assert_eq!(out.stderr, vec!["b".to_string()]);
        let lines = recorder.0.lock().unwrap();
        assert_eq!(
            *lines,
            vec![
                (Addr::Run(0), ConsoleStream::Stdout, "a".to_string()),
                (Addr::Run(0), ConsoleStream::Stderr, "b".to_string()),
                (Addr::Run(0), ConsoleStream::Stdout, "c".repeat(100)),
            ]
        );
    }

    #[test]
    fn console_log_multiple_args_joined() {
        let out = run_ok(r#"console.log("a", "b", "c"); export default 1"#);
        assert!(has_line(&out.stdout, "a"));
        assert!(has_line(&out.stdout, "b"));
        assert!(has_line(&out.stdout, "c"));
    }

    /// One `console.log(<expr>)` line, rendered.
    fn logged(expr: &str) -> String {
        let out = run_ok(&format!("console.log({expr}); export default 1"));
        assert_eq!(
            out.stdout.len(),
            1,
            "expected one line, got {:?}",
            out.stdout
        );
        out.stdout.into_iter().next().unwrap()
    }

    #[test]
    fn plain_data_logs_as_json() {
        assert_eq!(
            logged("{ user: 'bob', tries: 3 }"),
            r#"{"user":"bob","tries":3}"#
        );
        assert_eq!(logged("[1, 2, 3]"), "[1,2,3]");
        assert_eq!(
            logged("{ nested: { deep: [1] } }"),
            r#"{"nested":{"deep":[1]}}"#
        );
        assert_eq!(logged("{}"), "{}");
    }

    #[test]
    fn a_class_instance_logs_its_own_fields() {
        assert_eq!(
            logged("new (class Bar { constructor() { this.a = 1 } })()"),
            r#"{"a":1}"#
        );
    }

    #[test]
    fn to_json_is_honoured() {
        assert_eq!(
            logged("{ toJSON() { return { via: 'toJSON' } } }"),
            r#"{"via":"toJSON"}"#
        );
    }

    /// JSON renders a Map, a Promise and a RegExp as `{}` — useless. Those
    /// fall back to `String(v)`, which at least names the type.
    #[test]
    fn types_json_cannot_describe_fall_back_to_their_name() {
        assert_eq!(logged("new Map([['k', 1]])"), "[object Map]");
        assert_eq!(logged("new Set([1])"), "[object Set]");
        assert_eq!(logged("Promise.resolve(1)"), "[object Promise]");
        assert_eq!(logged("/re/g"), "/re/g");
    }

    #[test]
    fn strings_are_not_quoted_and_primitives_read_plainly() {
        assert_eq!(logged("'plain'"), "plain");
        assert_eq!(
            logged("null, undefined, 42, true"),
            "null undefined 42 true"
        );
        assert_eq!(logged("() => 1"), "() => 1");
        assert_eq!(logged("Symbol('s')"), "Symbol(s)");
    }

    /// The stack is the point of logging an error.
    #[test]
    fn an_error_logs_its_stack() {
        let line = logged("new Error('boom')");
        assert!(line.starts_with("Error: boom"), "got {line}");
        assert!(line.contains("at "), "expected stack frames, got {line}");
    }

    /// Binary data would JSON-serialize to one entry per byte.
    #[test]
    fn typed_arrays_do_not_serialize_per_byte() {
        assert_eq!(logged("new Uint8Array([1, 2, 3])"), "1,2,3");
    }

    /// Rendering reads guest properties, so it must survive hostile ones.
    /// Both degrade to `String(v)`; neither may fail the run.
    #[test]
    fn unrenderable_arguments_never_fail_the_run() {
        let out = run_ok(
            "const cyc = { a: 1 }; cyc.self = cyc\n\
             console.log(cyc)\n\
             console.log({ get boom() { throw new Error('getter') } })\n\
             console.log('still running')\n\
             export default 'survived'",
        );
        assert_eq!(get_default(&out).as_deref(), Some("survived"));
        assert_eq!(out.stdout.len(), 3, "got {:?}", out.stdout);
        assert_eq!(out.stdout[2], "still running");
    }

    /// The five `install_console` wraps.
    const WRAPPED_CONSOLE_METHODS: &[&str] = &["log", "debug", "info", "warn", "error"];

    const CONSOLE_SURFACE: &str = "Object.getOwnPropertyNames(console).sort().join(' ')";

    /// Present but unwrapped: V8 builtins that no-op with no ConsoleDelegate.
    const INERT_CONSOLE_METHODS: &[&str] = &[
        "assert",
        "clear",
        "count",
        "dir",
        "group",
        "groupEnd",
        "profile",
        "profileEnd",
        "table",
        "time",
        "timeEnd",
        "timeLog",
        "timeStamp",
        "trace",
    ];

    #[test]
    fn the_console_keeps_v8s_full_method_set() {
        let out = run_ok(&format!("export default {CONSOLE_SURFACE}"));
        let surface = get_default(&out).expect("console surface");
        let present: Vec<&str> = surface.split(' ').collect();
        for name in WRAPPED_CONSOLE_METHODS.iter().chain(INERT_CONSOLE_METHODS) {
            assert!(
                present.contains(name),
                "console.{name} missing from {surface}"
            );
        }
    }

    #[test]
    fn unwrapped_console_methods_are_callable_and_silent() {
        let out = run_ok(
            r#"
            console.table([{ a: 1 }]); console.group('g'); console.groupEnd()
            console.count('c'); console.assert(false, 'nope'); console.dir({})
            console.trace('t'); console.time('t'); console.timeEnd('t')
            export default 'survived'
            "#,
        );
        assert_eq!(get_default(&out).as_deref(), Some("survived"));
        assert!(
            out.stdout.is_empty(),
            "unwrapped methods emit nothing, got {:?}",
            out.stdout
        );
        assert!(
            out.stderr.is_empty(),
            "unwrapped methods emit nothing, got {:?}",
            out.stderr
        );
    }

    /// A prefix evaluates against the same console as run code.
    #[test]
    fn the_console_surface_is_identical_in_prefix_and_run_code() {
        let at_run = get_default(&run_ok(&format!("export default {CONSOLE_SURFACE}")))
            .expect("run surface");
        let err =
            evaluate_prefix(&format!("throw new Error({CONSOLE_SURFACE})"), &[], &[]).unwrap_err();
        let RunError::RuntimeError(data) = &err.error else {
            panic!("expected the probe to throw, got {:?}", err.error);
        };
        assert_eq!(data.message, at_run);
    }

    // ── stdout / stderr size limits ───────────────────────────────────────
    // Requires maxStdoutBytes / maxStderrBytes enforcement (Phase 3+).

    #[test]
    fn stdout_exceeding_limit_is_silently_truncated() {
        // Lines that would push stdout over maxStdoutBytes are silently dropped.
        // The run itself must still succeed.
        let limits = Limits {
            max_stdout_bytes: 50, // allow only ~50 bytes of stdout
            ..Limits::default()
        };
        let out = run_code(
            // Each line is "hello" (5 bytes); 20 lines = 100 bytes total.
            // Only the first ~10 lines (50 bytes) should survive.
            r#"
            for (let i = 0; i < 20; i++) { console.log("hello"); }
            export default 1
            "#,
            "<iso4>",
            limits,
        )
        .unwrap();
        // At most 50 bytes worth of lines should have been captured.
        let total: usize = out.stdout.iter().map(|s| s.len()).sum();
        assert!(total <= 50, "stdout bytes {total} exceeded limit 50");
        // At least some output must have been captured.
        assert!(
            !out.stdout.is_empty(),
            "expected some stdout to be captured"
        );
    }

    #[test]
    fn stderr_exceeding_limit_is_silently_truncated() {
        let limits = Limits {
            max_stderr_bytes: 50,
            ..Limits::default()
        };
        let out = run_code(
            r#"
            for (let i = 0; i < 20; i++) { console.error("oops"); }
            export default 1
            "#,
            "<iso4>",
            limits,
        )
        .unwrap();
        let total: usize = out.stderr.iter().map(|s| s.len()).sum();
        assert!(total <= 50, "stderr bytes {total} exceeded limit 50");
        assert!(
            !out.stderr.is_empty(),
            "expected some stderr to be captured"
        );
    }

    #[test]
    fn stdout_limit_zero_means_no_limit() {
        // max_stdout_bytes = 0 disables the cap.
        let limits = Limits {
            max_stdout_bytes: 0,
            ..Limits::default()
        };
        let out = run_code(
            r#"
            for (let i = 0; i < 100; i++) { console.log("line"); }
            export default 1
            "#,
            "<iso4>",
            limits,
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 100);
    }

    #[test]
    fn a_console_line_killed_mid_render_is_dropped() {
        let failure = run_code(
            "console.log({ toJSON() { for (;;) {} } })\n\
             console.log('after')\n\
             export default 1",
            "<iso4>",
            Limits {
                cpu_time_ms: 50,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(failure.error, RunError::CpuTimeout),
            "got {:?}",
            failure.error
        );
        assert!(failure.stdout.is_empty(), "got {:?}", failure.stdout);
    }

    #[test]
    fn a_huge_console_line_is_capped_without_flattening() {
        // Same heap-cap proof as the thrown-message test.
        let out = run_code(
            "console.log('a'.repeat(64 * 1024 * 1024))\nexport default 1",
            "<iso4>",
            Limits {
                max_stdout_bytes: 1024 * 1024,
                hard_memory_mb: 32,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 1);
        assert!(out.stdout[0].ends_with("… [truncated by iso4: 67108864 UTF-16 units total]"));
    }

    #[test]
    fn an_object_holding_a_huge_string_logs_without_flattening() {
        let out = run_code(
            "console.log({ s: 'a'.repeat(64 * 1024 * 1024) })\nexport default 1",
            "<iso4>",
            Limits {
                max_stdout_bytes: 1024 * 1024,
                hard_memory_mb: 32,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 1);
        assert!(
            out.stdout[0].starts_with(r#"{"s":"aaaa"#),
            "got {:.80}",
            out.stdout[0]
        );
        assert!(out.stdout[0].len() < 1024 * 1024);
    }

    /// A failed walk must not fall back to a built-in join of the whole array.
    #[test]
    fn fallbacks_never_join_a_huge_array() {
        for expr in [
            "[1n, 'a'.repeat(200 * 1024 * 1024)]",
            "new Uint8Array(48 * 1024 * 1024)",
        ] {
            let out = run_code(
                &format!("console.log({expr})\nexport default 1"),
                "<iso4>",
                Limits {
                    max_stdout_bytes: 1024 * 1024,
                    hard_memory_mb: 64,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(out.stdout.len(), 1, "for {expr}");
            assert!(out.stdout[0].len() < 128 * 1024, "for {expr}");
        }
    }

    /// The walker must print exactly what `JSON.stringify` would.
    #[test]
    fn object_rendering_matches_json_stringify() {
        for expr in [
            r#"{ q: 'say "hi"\\ \n\t\r\b\f \u0001 \u001f é 😀', [Symbol('s')]: 1 }"#,
            r#"{ lone: '\ud800x\udc00', pair: '\ud83d\ude00' }"#,
            "{ n: NaN, i: -Infinity, z: -0, f: 1.5e300, small: 1e-7 }",
            "[undefined, () => 1, Symbol('x'), null, true, false]",
            "{ u: undefined, f() {}, s: Symbol('x'), kept: 1 }",
            "{ 2: 'b', 1: 'a', z: 'z', a: 'a' }",
            "[new Number(3), new String('s'), new Boolean(false), Object(true)]",
            "{ d: new Date(0), nested: { toJSON(key) { return 'key=' + key } } }",
            "[{ toJSON(key) { return typeof key + key } }]",
            "{ m: new Map([[1, 2]]), t: new Uint8Array([1, 2]), b: new ArrayBuffer(2) }",
            "new Proxy([1, 2], {})",
            "{ p: new Proxy({ a: 1 }, {}) }",
            "Object.defineProperty({ a: 1 }, 'hidden', { value: 2 })",
            "[, 1, , ]",
            "{ get g() { return 'got' } }",
            "Object.assign(Object.create({ inherited: 1 }), { own: 2 })",
            "{ ['x'.repeat(70000)]: undefined, ok: 1 }",
            "{ b: { toJSON() { return Object.assign(new Boolean(false), { toJSON() { return 'no' } }) } } }",
            "[Object.assign(new Boolean(true), { toJSON: undefined, extra: 1 })]",
            "{ n: JSON.rawJSON('12345678901234567890'), s: JSON.rawJSON('\"x\"') }",
            "{ fake: Object.assign(Object.create(null), { rawJSON: '1' }) }",
        ] {
            let out = run_ok(&format!(
                "const v = {expr}\nconsole.log(v)\nexport default JSON.stringify(v)"
            ));
            let expected = get_default(&out).expect("JSON.stringify result");
            assert_eq!(out.stdout, vec![expected], "for {expr}");
        }
    }

    #[test]
    fn deep_nesting_and_bigints_fall_back_like_json_does() {
        assert_eq!(
            logged("(() => { let v = {}; for (let i = 0; i < 10000; i++) v = { v }; return v })()"),
            "[object Object]"
        );
        assert_eq!(logged("{ b: 1n }"), "[object Object]");
        assert_eq!(logged("[Object(1n)]"), "[object Array]");
        // V8's JSON throws past the index range rather than wrapping to `[]`.
        assert_eq!(
            logged("{ p: new Proxy([], { get: (t, k) => k === 'length' ? 2 ** 32 : t[k] }) }"),
            "[object Object]"
        );
    }

    #[test]
    fn a_long_proxy_chain_does_not_exhaust_the_native_stack() {
        let line = logged(
            "(() => { let p = [1]; for (let i = 0; i < 200000; i++) p = new Proxy(p, {}); return { p } })()",
        );
        assert!(
            line == "[object Object]" || line == r#"{"p":[1]}"#,
            "got {line}"
        );
    }

    #[test]
    fn a_huge_object_is_cut_at_the_budget() {
        for expr in ["new Array(1e9)", "{ t: new Uint8Array(256 * 1024 * 1024) }"] {
            let out = run_code(
                &format!("console.log({expr})\nexport default 1"),
                "<iso4>",
                Limits {
                    hard_memory_mb: 512,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(out.stdout.len(), 1, "for {expr}");
            let line = &out.stdout[0];
            assert!(
                line.ends_with("… [truncated by iso4]"),
                "for {expr}: {:.80}",
                line
            );
            assert!(line.len() <= JSON_ARG_BYTES + 64, "for {expr}");
        }
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        let line = logged("['é'.repeat(100000)]");
        assert!(line.starts_with("[\"éé"));
        assert!(
            line.ends_with("é… [truncated by iso4]"),
            "{}",
            &line[line.len() - 40..]
        );
    }
}
