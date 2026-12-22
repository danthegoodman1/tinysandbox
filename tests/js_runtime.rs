#![cfg(feature = "js")]

// Node compatibility expectations in this file were regenerated with Node v24.15.0.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tinysandbox::sandbox::{FetchRequest, FetchResponse, HostError, JsGlobals, Limits, Sandbox};
use tinysandbox::vfs::{InMemoryVfs, OpenMode, Vfs, VfsQuota};

#[tokio::test]
async fn js_runs_shared_vfs_and_commonjs_portable_corpus() {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FileFixture {
        path: String,
        text: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Case {
        name: String,
        entry: String,
        argv: Vec<String>,
        files: Vec<FileFixture>,
        exit_code: i32,
        stdout: String,
        stderr_prefix: String,
    }

    let cases: Vec<Case> =
        serde_json::from_str(include_str!("fixtures/js_vfs_portable_corpus.json"))
            .expect("valid portable VFS corpus");
    for case in cases {
        let vfs = Arc::new(InMemoryVfs::default());
        vfs.mkdir("/app").expect("create app directory");
        for file in &case.files {
            let path = file
                .path
                .strip_prefix("/workspace")
                .expect("portable fixture lives under /workspace");
            write_vfs_file(vfs.as_ref(), path, file.text.as_bytes());
        }
        let sandbox_vfs: Arc<dyn Vfs> = vfs;
        let sandbox = Sandbox::builder()
            .mount_arc("workspace", sandbox_vfs)
            .build();
        let arguments = case.argv.iter().skip(2).cloned().collect::<Vec<_>>();
        let command = std::iter::once("js".to_owned())
            .chain(std::iter::once(case.entry.clone()))
            .chain(arguments)
            .collect::<Vec<_>>()
            .join(" ");
        let result = sandbox.exec(&command).await;
        assert_eq!(
            result.exit_code, case.exit_code,
            "{}: {}",
            case.name, result.stderr
        );
        assert_eq!(result.stdout, case.stdout, "{}", case.name);
        assert!(
            result.stderr.starts_with(&case.stderr_prefix),
            "{}: {}",
            case.name,
            result.stderr
        );
    }
}

#[tokio::test]
async fn js_eval_console_process_and_node_verified_shape() {
    // The console/process subset used here was checked against Node:
    // multiple console args are space-joined, argv carries user args, and env
    // values are visible through process.env.
    let sandbox = Sandbox::builder().env("TOKEN", "abc").build();
    let result = sandbox
        .exec("js -e 'console.log(\"hello\", { token: process.env.TOKEN }); console.error(process.argv[2]); process.exit(3)' arg")
        .await;

    assert_eq!(result.exit_code, 3);
    assert_eq!(result.stdout, "hello { token: 'abc' }\n");
    assert_eq!(result.stderr, "arg\n");
    assert!(result.metrics.peak_wasm_memory_bytes.unwrap_or_default() > 0);
}

#[tokio::test]
async fn js_usage_errors_report_message_and_status() {
    // Node has no `js` wrapper, so these pin the tinysandbox CLI contract for the
    // reviewer-requested wrapper failures.
    let sandbox = Sandbox::builder().build();

    let bare = sandbox.exec("js").await;
    assert_eq!(bare.exit_code, 1);
    assert_eq!(bare.stderr, "js: usage: js [-e code] script.js [args...]\n");

    let missing_eval_arg = sandbox.exec("js -e").await;
    assert_eq!(missing_eval_arg.exit_code, 1);
    assert_eq!(
        missing_eval_arg.stderr,
        "js: option requires an argument -- e\n"
    );

    let missing_script = sandbox.exec("js missing.js").await;
    assert_eq!(missing_script.exit_code, 1);
    assert_eq!(
        missing_script.stderr,
        "js: missing.js: no such file or directory\n"
    );
}

#[tokio::test]
async fn js_global_is_callable_from_guest() {
    // Verifies the generated global binding calls the host handler and returns
    // its JSON value to the script.
    let sandbox = Sandbox::builder()
        .js_global("echo", |args| async move {
            Ok(json!({ "seen": args["value"].clone(), "ok": true }))
        })
        .build();

    let result = sandbox
        .exec("js -e '(async () => { const out = await echo({ value: \"hello\" }); console.log(out.seen, out.ok) })()'")
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "hello true\n");
}

#[tokio::test]
async fn js_global_json_values_round_trip_faithfully() {
    // Nested objects, arrays, unicode, nulls, booleans, and numeric values must
    // survive both guest-to-host and host-to-guest serialization.
    let sandbox = Sandbox::builder()
        .js_global("roundTrip", |args| async move {
            Ok(json!({
                "received": args,
                "unicode": "hello λ 🙂",
                "numbers": [1, 2.5, -3],
                "nested": { "ok": true, "none": null },
            }))
        })
        .build();
    let script = r#"
(async () => {
  const value = await roundTrip({
    text: 'hi λ 🙂',
    list: [1, 2.5, { deep: true }],
    nothing: null
  })
  console.log(JSON.stringify(value))
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    let value: Value = serde_json::from_str(result.stdout.trim()).expect("valid JSON stdout");
    assert_eq!(
        value,
        json!({
            "received": {
                "text": "hi λ 🙂",
                "list": [1, 2.5, { "deep": true }],
                "nothing": null,
            },
            "unicode": "hello λ 🙂",
            "numbers": [1, 2.5, -3],
            "nested": { "ok": true, "none": null },
        })
    );
}

#[tokio::test]
async fn js_global_arguments_preserve_undefined_and_scalars() {
    // The glue maps an omitted argument to JSON null while preserving scalar
    // argument values without wrapping them in an object.
    let sandbox = Sandbox::builder()
        .js_global("echo", |args| async move { Ok(args) })
        .build();
    let script = r#"
(async () => {
  console.log(JSON.stringify([
    await echo(),
    await echo(42),
    await echo('s')
  ]))
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    let value: Value = serde_json::from_str(result.stdout.trim()).expect("valid JSON stdout");
    assert_eq!(value, json!([null, 42, "s"]));
}

#[tokio::test]
async fn js_global_error_is_catchable_with_code() {
    // Handler errors become ordinary guest Error objects with message and
    // optional code fields.
    let sandbox = Sandbox::builder()
        .js_global("fail", |_args| async {
            Err(HostError::new("access denied").with_code("E_DENIED"))
        })
        .build();
    let script = r#"
(async () => {
try {
  await fail({ id: 1 })
} catch (err) {
  console.log(err.message)
  console.log(err.code)
}
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "access denied\nE_DENIED\n");
}

#[tokio::test]
async fn js_global_handlers_use_embedder_runtime_and_wall_timeout() {
    // A timer-backed handler proves globals run on the embedder runtime; a
    // pending handler must return a guest-visible timeout error.
    let timed = Sandbox::builder()
        .js_global("delay", |_args| async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            Ok(json!("done"))
        })
        .build()
        .exec("js -e '(async () => console.log(await delay()))()'")
        .await;
    assert_eq!(timed.exit_code, 0, "stderr: {}", timed.stderr);
    assert_eq!(timed.stdout, "done\n");

    let sandbox = Sandbox::builder()
        .limits(Limits::default().with_wall_time(Duration::from_millis(500)))
        .js_global("hang", |_args| async {
            std::future::pending::<Result<Value, HostError>>().await
        })
        .build();
    let start = Instant::now();
    let result = sandbox
        .exec("js -e '(async () => { try { await hang() } catch (err) { console.log(err.message) } })()'")
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(result.stdout, "global 'hang' timed out\n");
}

#[tokio::test]
async fn js_fetch_get_json_happy_path() {
    // Verifies the global fetch binding calls the host transport and exposes
    // status, status text, headers, and JSON body helpers.
    let seen = Arc::new(Mutex::new(Vec::<FetchRequest>::new()));
    let handler_seen = Arc::clone(&seen);
    let sandbox = Sandbox::builder()
        .fetch(move |request| {
            let handler_seen = Arc::clone(&handler_seen);
            async move {
                handler_seen
                    .lock()
                    .expect("record fetch request")
                    .push(request);
                Ok(FetchResponse {
                    status: 200,
                    headers: vec![
                        ("content-type".to_owned(), "application/json".to_owned()),
                        ("x-answer".to_owned(), "42".to_owned()),
                    ],
                    body: br#"{"ok":true}"#.to_vec(),
                })
            }
        })
        .build();
    let script = r#"
(async () => {
  const res = await fetch('https://example.test/data')
  console.log(res.ok, res.status, res.statusText, res.headers.get('Content-Type'))
  const data = await res.json()
  console.log(data.ok)
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "true 200 OK application/json\ntrue\n");
    let seen = seen.lock().expect("fetch request recorded");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].url, "https://example.test/data");
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].body, None);
}

#[tokio::test]
async fn js_fetch_post_string_body_and_header_object() {
    // Header objects normalize to case-insensitive names and string bodies are
    // transported as UTF-8 bytes.
    let seen = Arc::new(Mutex::new(Vec::<FetchRequest>::new()));
    let handler_seen = Arc::clone(&seen);
    let sandbox = Sandbox::builder()
        .fetch(move |request| {
            let handler_seen = Arc::clone(&handler_seen);
            async move {
                handler_seen
                    .lock()
                    .expect("record fetch request")
                    .push(request);
                Ok(FetchResponse {
                    status: 204,
                    headers: Vec::new(),
                    body: Vec::new(),
                })
            }
        })
        .build();
    let script = r#"
(async () => {
  const res = await fetch('https://example.test/post', {
    method: 'post',
    headers: { 'Content-Type': 'text/plain', 'X-Token': 'abc' },
    body: 'hello'
  })
  console.log(res.status, res.ok)
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "204 true\n");
    let seen = seen.lock().expect("fetch request recorded");
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].body.as_deref(), Some(b"hello".as_slice()));
    assert!(
        seen[0]
            .headers
            .iter()
            .any(|(name, value)| name == "content-type" && value == "text/plain")
    );
    assert!(
        seen[0]
            .headers
            .iter()
            .any(|(name, value)| name == "x-token" && value == "abc")
    );
}

#[tokio::test]
async fn js_fetch_binary_body_round_trips_bytes() {
    // Request and response bodies use base64 at the host boundary so binary
    // bytes survive without UTF-8 coercion.
    let seen = Arc::new(Mutex::new(Vec::<FetchRequest>::new()));
    let handler_seen = Arc::clone(&seen);
    let sandbox = Sandbox::builder()
        .fetch(move |request| {
            let handler_seen = Arc::clone(&handler_seen);
            async move {
                handler_seen
                    .lock()
                    .expect("record fetch request")
                    .push(request);
                Ok(FetchResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: vec![9, 8, 7, 0],
                })
            }
        })
        .build();
    let script = r#"
(async () => {
  const res = await fetch('https://example.test/binary', {
    method: 'POST',
    body: new Uint8Array([0, 255, 4, 128])
  })
  const bytes = new Uint8Array(await res.arrayBuffer())
  console.log(Array.from(bytes).join(','))
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "9,8,7,0\n");
    let seen = seen.lock().expect("fetch request recorded");
    assert_eq!(seen[0].body.as_deref(), Some(&[0, 255, 4, 128][..]));
}

#[tokio::test]
async fn js_fetch_handler_error_rejects_with_fetch_failed_cause() {
    // Handler errors follow undici's catchable TypeError shape and preserve the
    // host error message on `cause`.
    let sandbox = Sandbox::builder()
        .fetch(|_request| async { Err(HostError::new("upstream unavailable")) })
        .build();
    let script = r#"
(async () => {
  try {
    await fetch('https://example.test/fail')
  } catch (err) {
    console.log(err.name, err.message)
    console.log(err.cause && err.cause.message)
  }
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "TypeError fetch failed\nupstream unavailable\n"
    );
}

#[tokio::test]
async fn js_fetch_hanging_handler_rejects_before_command_timeout() {
    // A stuck handler should use the remaining wall-time budget to produce a
    // catchable fetch rejection before the outer command timeout wins.
    let sandbox = Sandbox::builder()
        .limits(Limits::default().with_wall_time(Duration::from_millis(500)))
        .fetch(|_request| async {
            std::future::pending::<Result<FetchResponse, HostError>>().await
        })
        .build();
    let start = Instant::now();
    let script = r#"
(async () => {
  try {
    await fetch('https://example.test/hang')
  } catch (err) {
    console.log(err.name, err.message)
    console.log(err.cause && err.cause.message)
  }
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(result.stdout, "TypeError fetch failed\nfetch timed out\n");
}

#[tokio::test]
async fn js_fetch_without_handler_rejects_but_global_exists() {
    // The fetch global is always present, while network access remains disabled
    // until the embedder provides a handler.
    let sandbox = Sandbox::builder().build();
    let script = r#"
(async () => {
  console.log(typeof fetch)
  try {
    await fetch('https://example.test/')
  } catch (err) {
    console.log(err.name, err.message)
    console.log(err.cause && err.cause.message)
  }
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert!(
        result
            .stdout
            .starts_with("function\nTypeError fetch failed\n")
    );
    assert!(result.stdout.contains("network is not available"));
}

#[tokio::test]
async fn js_fetch_double_body_read_matches_undici_message() {
    // Response body helpers consume exactly once and reject with undici's
    // TypeError message on a second read.
    let sandbox = Sandbox::builder()
        .fetch(|_request| async {
            Ok(FetchResponse {
                status: 200,
                headers: Vec::new(),
                body: b"hello".to_vec(),
            })
        })
        .build();
    let script = r#"
(async () => {
  const res = await fetch('https://example.test/body')
  console.log(await res.text())
  try {
    await res.text()
  } catch (err) {
    console.log(err.name, err.message)
  }
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "hello\nTypeError Body is unusable: Body has already been read\n"
    );
}

#[tokio::test]
async fn js_fetch_headers_are_case_insensitive_and_iterable() {
    // Duplicate names combine with comma-space, lookup is case-insensitive, and
    // iteration exposes normalized header names.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const headers = new Headers([
  ['X-Test', 'one'],
  ['x-test', 'two'],
  ['Content-Type', 'text/plain']
])
console.log(headers.get('X-TEST'))
console.log(headers.has('content-type'))
const forEach = []
headers.forEach((value, name) => forEach.push(`${name}=${value}`))
console.log(forEach.join('|'))
console.log(Array.from(headers.entries()).map(([name, value]) => `${name}:${value}`).join('|'))
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "one, two\ntrue\ncontent-type=text/plain|x-test=one, two\ncontent-type:text/plain|x-test:one, two\n"
    );
}

#[tokio::test]
async fn js_fetch_signal_is_loudly_unsupported() {
    // AbortController is outside this phase's subset, so passing a signal
    // rejects clearly instead of pretending cancellation works.
    let sandbox = Sandbox::builder().build();
    let script = r#"
(async () => {
  try {
    await fetch('https://example.test/', { signal: {} })
  } catch (err) {
    console.log(err.name)
    console.log(err.message)
  }
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "TypeError\nAbortSignal is not supported in tinysandbox fetch\n"
    );
}

#[tokio::test]
async fn js_fetch_response_size_cap_rejects_with_custom_limit() {
    // The host enforces the configured response cap before base64 response
    // bytes are returned to the guest.
    let sandbox = Sandbox::builder()
        .limits(Limits::default().with_fetch_response_bytes(3))
        .fetch(|_request| async {
            Ok(FetchResponse {
                status: 200,
                headers: Vec::new(),
                body: vec![1, 2, 3, 4],
            })
        })
        .build();
    let script = r#"
(async () => {
  try {
    await fetch('https://example.test/too-large')
  } catch (err) {
    console.log(err.name, err.message)
    console.log(err.cause && err.cause.message)
  }
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "TypeError fetch failed\nfetch response body exceeded limit of 3 bytes\n"
    );
}

#[tokio::test]
async fn js_microtasks_are_drained_without_fetch() {
    // Already-settled promise callbacks must run before the JS command exits.
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec("js -e 'Promise.resolve().then(() => console.log(\"drained\"))'")
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "drained\n");
}

#[tokio::test]
async fn js_unhandled_top_level_rejection_exits_nonzero() {
    // A rejected promise that reaches the drain unhandled is reported like an
    // uncaught error.
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec("js -e 'Promise.reject(new Error(\"async boom\"))'")
        .await;

    assert_ne!(result.exit_code, 0);
    assert_eq!(result.stdout, "");
    assert!(result.stderr.starts_with("Error: async boom\n"));
}

#[tokio::test]
async fn js_unhandled_rejection_tracker_keeps_unhandled_first_reason() {
    // Handling a later rejection must not clear an earlier unhandled promise.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const a = Promise.reject(new Error("A"))
const b = Promise.reject(new Error("B"))
b.catch(() => {})
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_ne!(result.exit_code, 0);
    assert_eq!(result.stdout, "");
    assert!(result.stderr.starts_with("Error: A\n"));
}

#[tokio::test]
async fn js_unhandled_rejection_tracker_reports_second_if_first_later_handled() {
    // A second rejected promise remains reportable even if the earlier one is
    // handled before the drain completes.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const first = Promise.reject(new Error("first"))
const second = Promise.reject(new Error("second"))
first.catch(() => {})
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_ne!(result.exit_code, 0);
    assert_eq!(result.stdout, "");
    assert!(result.stderr.starts_with("Error: second\n"));
}

#[tokio::test]
async fn js_unhandled_rejection_tracker_clears_every_eventually_handled_promise() {
    // Rejections handled from a later microtask should leave no stale entries at
    // the final drain.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const a = Promise.reject(new Error("A"))
const b = Promise.reject(new Error("B"))
Promise.resolve().then(() => {
  a.catch(() => console.log("A handled"))
  b.catch(() => console.log("B handled"))
})
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "A handled\nB handled\n");
}

#[tokio::test]
async fn js_internal_host_globals_are_hidden_from_guest() {
    // Bound globals are visible, but the raw host ABI and config object are not
    // guest capabilities.
    let sandbox = Sandbox::builder()
        .js_global("known", |_args| async { Ok(Value::Null) })
        .build();
    let script = r#"
console.log(typeof known)
console.log([
  '__tinysandbox_host_call',
  '__tinysandbox_stdout',
  '__tinysandbox_stderr',
  '__tinysandbox_exit',
  '__tinysandbox_eval_module',
  '__tinysandboxConfig'
].map(name => typeof globalThis[name]).join(','))
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "function\nundefined,undefined,undefined,undefined,undefined,undefined\n"
    );
}

#[tokio::test]
async fn js_without_globals_leaves_global_scope_unchanged() {
    // Keeps the baseline guest global surface unchanged when the embedder did
    // not bind any host globals.
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec("js -e 'console.log(typeof search, typeof tools)'")
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "undefined undefined\n");
}

#[tokio::test]
async fn js_prelude_defines_global_visible_to_script() {
    // The prelude runs before user code in global scope.
    let sandbox = Sandbox::builder()
        .js_prelude("globalThis.answer = 42")
        .build();
    let result = sandbox.exec("js -e 'console.log(answer)'").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "42\n");
}

#[tokio::test]
async fn js_prelude_can_wrap_and_delete_host_global() {
    // A prelude can expose a narrower wrapper, remove the bound global, and
    // still leave the raw host boundary hidden from the script.
    let sandbox = Sandbox::builder()
        .js_global("secret", |args| async move { Ok(json!({ "value": args["value"].clone() })) })
        .js_prelude(
            "const bound = globalThis.secret; globalThis.callSecret = async value => (await bound({ value })).value; delete globalThis.secret",
        )
        .build();
    let result = sandbox
        .exec("js -e '(async () => console.log(await callSecret(\"ok\"), typeof secret, typeof __tinysandbox_host_call, typeof __tinysandboxConfig))()'")
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "ok undefined undefined undefined\n");
}

#[tokio::test]
async fn js_prelude_throw_aborts_with_prelude_stack() {
    // Prelude failures abort before the script and attribute the stack to
    // `<prelude>`.
    let sandbox = Sandbox::builder()
        .js_prelude("throw new Error('prelude failed')")
        .build();
    let result = sandbox.exec("js -e 'console.log(\"script ran\")'").await;

    assert_ne!(result.exit_code, 0);
    assert_eq!(result.stdout, "");
    assert!(result.stderr.contains("prelude failed"));
    assert!(result.stderr.contains("<prelude>"), "{}", result.stderr);
}

#[test]
fn js_global_names_are_validated_at_build() {
    // Registry names become JavaScript global paths generated by the host.
    for name in ["", "1bad", "bad-name", "a..b", "a.", ".a"] {
        let result = std::panic::catch_unwind(|| {
            Sandbox::builder()
                .js_global(name, |_args| async { Ok(Value::Null) })
                .build()
        });
        assert!(result.is_err(), "{name:?} should be invalid");
    }

    let duplicate = std::panic::catch_unwind(|| {
        Sandbox::builder()
            .js_global("dup", |_args| async { Ok(Value::Null) })
            .js_global("dup", |_args| async { Ok(Value::Null) })
            .build()
    });
    assert!(duplicate.is_err(), "duplicate global names should panic");

    for name in ["fetch", "console", "process", "require", "setTimeout"] {
        let reserved = std::panic::catch_unwind(|| {
            Sandbox::builder()
                .js_global(name, |_args| async { Ok(Value::Null) })
                .build()
        });
        assert!(reserved.is_err(), "reserved name {name:?} should panic");
    }

    let reserved_namespace = std::panic::catch_unwind(|| {
        Sandbox::builder()
            .js_global("console.log", |_args| async { Ok(Value::Null) })
            .build()
    });
    assert!(
        reserved_namespace.is_err(),
        "a reserved root segment should panic"
    );

    let conflict = std::panic::catch_unwind(|| {
        Sandbox::builder()
            .js_global("tools", |_args| async { Ok(Value::Null) })
            .js_global("tools.search", |_args| async { Ok(Value::Null) })
            .build()
    });
    assert!(
        conflict.is_err(),
        "a name that is also a namespace should panic"
    );
}

#[tokio::test]
async fn js_globals_bind_bare_names_and_namespaces() {
    // A bare name binds one global; dotted names share a generated namespace
    // object that scripts can enumerate.
    let sandbox = Sandbox::builder()
        .js_global("search", |_args| async { Ok(json!("top-level")) })
        .js_global("tools.a", |_args| async { Ok(json!("a")) })
        .js_global("tools.b", |_args| async { Ok(json!("b")) })
        .build();
    let script = r#"
(async () => {
  console.log(await search())
  console.log(await tools.a(), await tools.b())
  console.log(Object.keys(tools).join(','))
})()
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "top-level
a b
a,b
"
    );
}

#[tokio::test]
async fn js_global_colliding_with_runtime_global_fails_the_run() {
    // Names the host cannot know are reserved, such as JavaScript intrinsics,
    // are refused by the guest instead of silently shadowing them.
    let sandbox = Sandbox::builder()
        .js_global("JSON.rewrite", |_args| async { Ok(Value::Null) })
        .build();
    let result = sandbox.exec("js -e 'console.log(1)'").await;

    assert_ne!(result.exit_code, 0);
    assert_eq!(result.stdout, "");
    assert!(
        result
            .stderr
            .contains("collides with existing global 'JSON'"),
        "stderr: {}",
        result.stderr
    );
}

#[tokio::test]
async fn js_eval_commonjs_entry_matches_node() {
    // Node v24.15.0 eval entries have no require.main, keep module.id as
    // [eval], and do not bind top-level this to module.exports.
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec("js -e 'console.log(require.main === undefined, require.main === module, module.id, this === module.exports)'")
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "true false [eval] false\n");
}

#[tokio::test]
async fn js_config_json_is_stable_across_allocator_alignment() {
    // Varies script length across and beyond a mod-16 allocator window so the
    // QuickJS JSON parser must rely on tinysandbox's explicit NUL sentinel.
    let sandbox = Sandbox::builder().env("TOKEN", "abc").build();

    for filler_len in 0..32 {
        let script = format!(
            "/*{}*/\nconsole.log(process.env.TOKEN)",
            "x".repeat(filler_len)
        );
        let result = sandbox
            .exec(&format!("js -e '{}'", shell_single_quote(&script)))
            .await;

        assert_eq!(
            result.exit_code, 0,
            "filler length {filler_len} failed with stderr: {}",
            result.stderr
        );
        assert_eq!(result.stdout, "abc\n");
        assert!(!result.stderr.contains("<tinysandbox-config>"));
    }
}

#[tokio::test]
async fn js_uncaught_errors_print_node_shaped_stacks() {
    // Node prints a type/message header followed by stack frames for uncaught
    // Error objects. QuickJS supplies frames separately, so tinysandbox composes the
    // same header shape before appending them.
    let sandbox = Sandbox::builder().build();

    let short = sandbox.exec("js -e 'throw new Error(\"x\")'").await;
    assert_eq!(short.exit_code, 1);
    assert!(short.stderr.starts_with("Error: x\n"));
    assert!(short.stderr.contains("    at "));

    let long = sandbox
        .exec("js -e 'throw new Error(\"boom boom boom boom\")'")
        .await;
    assert_eq!(long.exit_code, 1);
    assert!(long.stderr.starts_with("Error: boom boom boom boom\n"));
    assert!(long.stderr.contains("    at "));

    let type_error = sandbox.exec("js -e 'const f = undefined; f()'").await;
    assert_eq!(type_error.exit_code, 1);
    assert!(type_error.stderr.starts_with("TypeError:"));
    assert!(type_error.stderr.contains("not a function"));
    assert!(type_error.stderr.contains("    at "));
}

#[tokio::test]
async fn js_recursion_uses_catchable_quickjs_stack_limit() {
    // A deep but finite call chain should run, while unbounded recursion should
    // become a JavaScript exception rather than a wasmtime stack trap.
    let sandbox = Sandbox::builder().build();
    let legal_depth = r#"
function f(n) { return n === 0 ? 42 : f(n - 1) }
console.log(f(2000))
"#;
    let legal = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(legal_depth)))
        .await;
    assert_eq!(legal.exit_code, 0, "stderr: {}", legal.stderr);
    assert_eq!(legal.stdout, "42\n");

    let unbounded = sandbox
        .exec("js -e 'function f() { return f() }; f()'")
        .await;
    assert_eq!(unbounded.exit_code, 1);
    assert!(
        unbounded.stderr.contains("stack") || unbounded.stderr.contains("call stack"),
        "stderr: {}",
        unbounded.stderr
    );
    assert!(!unbounded.stderr.contains("wasm trap"));
    assert!(!unbounded.stderr.contains("wasm backtrace"));

    let caught = sandbox
        .exec("js -e 'function f() { return f() }; try { f() } catch (err) { console.log(\"caught\", /stack|call stack/i.test(String(err && err.message))) }'")
        .await;
    assert_eq!(caught.exit_code, 0, "stderr: {}", caught.stderr);
    assert_eq!(caught.stdout, "caught true\n");

    // Recursion through a builtin uses more native stack per guest byte than a
    // plain call, so the guest's limit has to be the first one it reaches.
    for (shape, script) in [
        ("map", "function f() { [1].map(f) } probe(f)"),
        ("sort", "function f() { [2, 1].sort(f); return 0 } probe(f)"),
        (
            "replace",
            "function f() { return 'a'.replace(/a/g, f) } probe(f)",
        ),
        ("eval", "globalThis.f = () => (0, eval)('f()'); probe(f)"),
        (
            "reviver",
            "function f() { return JSON.parse('[1]', f) } probe(f)",
        ),
        (
            "toString",
            "const o = { toString() { return String(o) } }; probe(() => String(o))",
        ),
        (
            "getter",
            "const o = { get x() { return o.x } }; probe(() => o.x)",
        ),
        (
            "proxy",
            "const p = new Proxy({}, { get: (t, k, r) => r[k] }); probe(() => p.x)",
        ),
        (
            "join",
            "let a = []; for (let i = 0; i < 200000; i++) a = [a]; probe(() => String(a))",
        ),
    ] {
        let script = format!(
            "function probe(run) {{ try {{ run() }} catch (err) {{ console.log(err.name) }} }}\n{script}"
        );
        let result = sandbox
            .exec(&format!("js -e '{}'", shell_single_quote(&script)))
            .await;
        assert_eq!(result.exit_code, 0, "{shape}: {}", result.stderr);
        assert_eq!(result.stdout, "RangeError\n", "{shape}");
    }
}

#[tokio::test]
async fn js_process_exit_is_not_catchable() {
    // Node exits immediately here with the requested status and never reaches
    // catch, finally, or later statements.
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec("js -e 'try { process.exit(5) } catch (e) {} ; console.log(\"after\")'")
        .await;

    assert_eq!(result.exit_code, 5);
    assert_eq!(result.stdout, "");

    let finally = sandbox
        .exec("js -e 'try { process.exit(7) } finally { console.log(\"finally ran\") }'")
        .await;
    assert_eq!(finally.exit_code, 7);
    assert_eq!(finally.stdout, "");
}

#[tokio::test]
async fn js_fs_sync_surface_round_trips_text_binary_and_offsets() {
    // Exercises whole-file APIs and descriptor-position semantics. The final
    // file shape matches the same sequence under Node on a real filesystem.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
fs.mkdirSync('/workspace/work', { recursive: true })
fs.writeFileSync('/workspace/work/text.txt', 'hello')
fs.appendFileSync('/workspace/work/text.txt', ' world')
const fd = fs.openSync('/workspace/work/bin', 'w+')
fs.writeSync(fd, Buffer.from([1, 2, 3, 4]), 0, 4, 0)
fs.writeSync(fd, Buffer.from([9]), 0, 1, 2)
fs.ftruncateSync(fd, 3)
fs.closeSync(fd)
const input = Buffer.alloc(4)
const readFd = fs.openSync('/workspace/work/bin', 'r')
const n = fs.readSync(readFd, input, 1, 3, 0)
fs.closeSync(readFd)
console.log(fs.readFileSync('/workspace/work/text.txt', 'utf8'))
console.log(n, Array.from(input).join(','))
console.log(fs.readdirSync('/workspace/work').join(','))
const stat = fs.statSync('/workspace/work/bin')
console.log(stat.isFile(), stat.isDirectory(), stat.size)
"#;

    assert_eq!(
        sandbox
            .exec(&format!("js -e '{}'", shell_single_quote(script)))
            .await
            .stdout,
        "hello world\n3 0,1,2,9\nbin,text.txt\ntrue false 3\n"
    );
}

#[tokio::test]
async fn js_fs_read_lines_sync_iterates_text_lines() {
    // Covers the tinysandbox line helper's public contract: it is a sync
    // iterable, strips LF/CRLF separators, preserves blank lines, and does not
    // emit an extra line for a final newline.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
function dump(path, options) {
  console.log(JSON.stringify(Array.from(fs.readLinesSync(path, options))))
}
fs.writeFileSync('/workspace/normal', 'alpha\nbeta\n')
fs.writeFileSync('/workspace/mixed', 'a\r\nb\n\nc')
fs.writeFileSync('/workspace/unterminated', 'last')
fs.writeFileSync('/workspace/blank', '\n\nmiddle\n\n')
const iterator = fs.readLinesSync('/workspace/normal')
console.log(typeof iterator[Symbol.iterator], iterator === iterator[Symbol.iterator]())
const normal = []
for (const line of iterator) normal.push(line)
console.log(JSON.stringify(normal))
dump('/workspace/mixed', 'utf8')
dump('/workspace/unterminated', { encoding: 'utf-8' })
dump('/workspace/blank')
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "function true\n[\"alpha\",\"beta\"]\n[\"a\",\"b\",\"\",\"c\"]\n[\"last\"]\n[\"\",\"\",\"middle\",\"\"]\n"
    );
}

#[tokio::test]
async fn js_fs_read_lines_sync_closes_fd_after_iteration_stops() {
    // Unlinking a fully quota-sized file only frees its storage after the read
    // fd closes. The follow-up write would fail with ENOSPC if the iterator
    // leaked the descriptor on break, throw, or exhaustion.
    let sandbox = Sandbox::builder()
        .mount(
            "workspace",
            InMemoryVfs::new(VfsQuota {
                max_bytes: 4,
                max_files: 8,
                max_file_size: 4,
            }),
        )
        .build();
    let script = r#"
const fs = require('fs')
function releaseAfter(label, consume) {
  fs.writeFileSync('/workspace/input', 'a\nb\n')
  consume(fs.readLinesSync('/workspace/input'))
  fs.unlinkSync('/workspace/input')
  fs.writeFileSync(`/workspace/${label}`, 'x')
  console.log(label, fs.readFileSync(`/workspace/${label}`, 'utf8'))
  fs.unlinkSync(`/workspace/${label}`)
}
releaseAfter('break', iter => {
  for (const line of iter) {
    console.log('seen', line)
    break
  }
})
releaseAfter('throw', iter => {
  try {
    for (const line of iter) {
      console.log('throw-seen', line)
      throw new Error('stop')
    }
  } catch (err) {
    console.log('caught', err.message)
  }
})
releaseAfter('done', iter => {
  console.log('done-lines', Array.from(iter).join('|'))
})
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "seen a\nbreak x\nthrow-seen a\ncaught stop\nthrow x\ndone-lines a|b\ndone x\n"
    );
}

#[tokio::test]
async fn js_fs_write_buffer_two_arg_form_writes_all_bytes() {
    // Node returns 5 and writes the full Buffer for writeSync(fd, buffer).
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
fs.writeFileSync('/workspace/out', '')
const fd = fs.openSync('/workspace/out', 'r+')
const n = fs.writeSync(fd, Buffer.from('hello'))
fs.closeSync(fd)
console.log(n, fs.readFileSync('/workspace/out').toString())
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "5 hello\n");
}

#[tokio::test]
async fn js_fs_buffer_to_string_and_is_buffer_match_node() {
    // Node returns Buffer from readFileSync without encoding, decodes UTF-8 by
    // default, and does not treat a plain Uint8Array as a Buffer.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
fs.writeFileSync('/workspace/text', 'hello')
console.log(fs.readFileSync('/workspace/text').toString())
console.log(Buffer.from('hi').toString('utf8'))
console.log(Buffer.isBuffer(fs.readFileSync('/workspace/text')), Buffer.isBuffer(new Uint8Array()))
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "hello\nhi\ntrue false\n");
}

#[tokio::test]
async fn js_fs_large_binary_payloads_round_trip_under_memory_cap() {
    // Seeds data host-side so this test exercises the binary host-call ABI
    // directly: JS reads 8 MiB, verifies spot bytes, and writes it back.
    const SIZE: usize = 8 * 1024 * 1024;

    let vfs = Arc::new(InMemoryVfs::default());
    let input = (0..SIZE)
        .map(|index| (index.wrapping_mul(31).wrapping_add(7)) as u8)
        .collect::<Vec<_>>();
    write_vfs_file(vfs.as_ref(), "/big.bin", &input);

    let sandbox_vfs: Arc<dyn Vfs> = vfs.clone();
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();
    let spot_index = 1_234_567;
    let script = format!(
        r#"
const fs = require('fs')
const data = fs.readFileSync('/workspace/big.bin')
console.log(data.length, data[0], data[{spot_index}], data[data.length - 1])
fs.writeFileSync('/workspace/copy.bin', data)
fs.writeFileSync('/workspace/small', 'abc')
const fd = fs.openSync('/workspace/small', 'r')
const small = Buffer.alloc(16)
const n = fs.readSync(fd, small, 0, 20 * 1024 * 1024, 0)
fs.closeSync(fd)
console.log(n, small.toString('utf8').slice(0, n))
"#
    );

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(&script)))
        .await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        format!(
            "{SIZE} {} {} {}\n3 abc\n",
            input[0],
            input[spot_index],
            input[SIZE - 1]
        )
    );
    assert_eq!(read_vfs_file(vfs.as_ref(), "/copy.bin"), input);
    assert!(result.metrics.peak_wasm_memory_bytes.unwrap_or_default() <= 64 * 1024 * 1024);
}

#[tokio::test]
async fn js_fs_write_string_position_overload_matches_node() {
    // Node string overload is writeSync(fd, string[, position[, encoding]]).
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
fs.writeFileSync('/workspace/out', 'hello world')
const fd = fs.openSync('/workspace/out', 'r+')
const n = fs.writeSync(fd, 'XY', 0)
fs.closeSync(fd)
console.log(n, fs.readFileSync('/workspace/out', 'utf8'))
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "2 XYllo world\n");
}

#[tokio::test]
async fn js_console_formatting_matches_node_for_supported_shapes() {
    // Fixtures are direct Node output for arrays/objects, util.format
    // substitutions, -0, and default object depth.
    let sandbox = Sandbox::builder().build();
    let script = r#"
console.log(['a', 'b'])
console.log({ s: 'x' })
console.log('%d %i %f %s %j %o %O %%', 3.4, 3.8, 3.25, 'x', { a: 1 }, { b: 'y' }, { c: 'z' }, 'extra')
console.log(-0)
console.log({ a: { b: { c: 1 } } })
const circular = {}
circular.self = circular
console.log(circular)
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(
        result.stdout,
        "[ 'a', 'b' ]\n{ s: 'x' }\n3.4 3 3.25 x {\"a\":1} { b: 'y' } { c: 'z' } % extra\n-0\n{ a: { b: { c: 1 } } }\n<ref *1> { self: [Circular *1] }\n"
    );
}

#[tokio::test]
async fn js_fs_readdir_with_file_types_returns_dirents() {
    // Node Dirents expose name plus isFile/isDirectory methods for this case.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
fs.mkdirSync('/workspace/dir')
fs.writeFileSync('/workspace/dir/file', 'x')
fs.mkdirSync('/workspace/dir/sub')
const entries = fs.readdirSync('/workspace/dir', { withFileTypes: true })
  .sort((a, b) => a.name.localeCompare(b.name))
for (const entry of entries) console.log(entry.name, entry.isFile(), entry.isDirectory())
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "file true false\nsub false true\n");
}

#[tokio::test]
async fn js_fs_errors_use_libuv_errno_values() {
    // Node v24.15.0 reports ENOTEMPTY as -66 through libuv, unlike Linux errno.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const fs = require('fs')
fs.mkdirSync('/workspace/dir')
fs.writeFileSync('/workspace/dir/file', 'x')
try { fs.rmdirSync('/workspace/dir') } catch (err) { console.log(err.code, err.errno) }
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "ENOTEMPTY -66\n");
}

#[tokio::test]
async fn js_commonjs_does_not_expose_internal_host_globals() {
    // CommonJS setup should not reintroduce the raw ABI globals hidden by the
    // bootstrap glue.
    let sandbox = Sandbox::builder().build();
    let script = r#"
require('fs')
console.log([
  '__tinysandbox_host_call',
  '__tinysandbox_stdout',
  '__tinysandbox_stderr',
  '__tinysandbox_exit',
  '__tinysandbox_eval_module',
  '__tinysandboxConfig'
].map(name => typeof globalThis[name]).join(','))
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;

    assert_eq!(result.exit_code, 0);
    assert_eq!(
        result.stdout,
        "undefined,undefined,undefined,undefined,undefined,undefined\n"
    );
}

#[tokio::test]
async fn js_fs_errors_are_node_shaped_and_quota_errors_surface() {
    // JS catches errno-shaped errors from the VFS and sees the Node-style code
    // and message fields rather than a Rust/internal failure.
    let sandbox = Sandbox::builder()
        .mount(
            "workspace",
            InMemoryVfs::new(VfsQuota {
                max_bytes: 4,
                max_files: 8,
                max_file_size: 4,
            }),
        )
        .build();
    let script = r#"
const fs = require('fs')
try { fs.readFileSync('/workspace/missing') } catch (err) { console.log(err.code, err.message) }
try { fs.writeFileSync('/workspace/too-big', 'abcdef') } catch (err) { console.log(err.code, err.message) }
console.log(fs.existsSync('/workspace/missing'))
"#;

    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;
    assert_eq!(result.exit_code, 0);
    assert!(
        result
            .stdout
            .contains("ENOENT ENOENT: no such file or directory, open '/workspace/missing'")
    );
    assert!(
        result
            .stdout
            .contains("ENOSPC ENOSPC: no space left on device, open '/workspace/too-big'")
    );
    assert!(result.stdout.ends_with("false\n"));
}

#[tokio::test]
async fn js_commonjs_resolves_paths_and_sets_module_globals() {
    // These expectations mirror the same fixture tree under Node v24.15.0:
    // relative paths resolve from the requiring file, not process.cwd().
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app", "/app/sub", "/app/dir"],
        &[
            (
                "/app/main.js",
                r#"
const h = require('./helper.js')
console.log(h.fn())
console.log(require('./helper') === h)
console.log(require('./sub/child').value)
console.log(require('/workspace/app/dir'))
console.log(require('./data').name, require('./data.json').flag)
console.log(__filename)
console.log(__dirname)
console.log(require.main === module)
console.log(require('./sub/main-check'))
"#,
            ),
            (
                "/app/helper.js",
                "exports.fn = () => `help:${__dirname}:${__filename}`\n",
            ),
            (
                "/app/sub/child.js",
                "module.exports = { value: require('../helper').fn() }\n",
            ),
            (
                "/app/sub/main-check.js",
                "module.exports = require.main === module\n",
            ),
            ("/app/dir/index.js", "module.exports = 'indexed'\n"),
            ("/app/data.json", r#"{"name":"tinysandbox","flag":true}"#),
        ],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .cwd("/workspace/elsewhere")
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "help:/workspace/app:/workspace/app/helper.js\ntrue\nhelp:/workspace/app:/workspace/app/helper.js\nindexed\ntinysandbox true\n/workspace/app/main.js\n/workspace/app\ntrue\nfalse\n"
    );
}

#[tokio::test]
async fn js_commonjs_trailing_slash_uses_directory_resolution_only() {
    // Node v24.15.0 resolves trailing slash specifiers through directory
    // index.js only: it chooses dir/index.js over dir.js and rejects x/ even
    // when x.js exists.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app", "/app/dir"],
        &[
            (
                "/app/main.js",
                r#"
console.log(require('./dir/'))
try { require('./x/') } catch (err) {
  console.log(err.code)
  console.log(err.message === "Cannot find module './x/'\nRequire stack:\n- /workspace/app/main.js")
}
"#,
            ),
            ("/app/dir.js", "module.exports = 'file'\n"),
            ("/app/dir/index.js", "module.exports = 'index'\n"),
            ("/app/x.js", "module.exports = 'x-file'\n"),
        ],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "index\nMODULE_NOT_FOUND\ntrue\n");
}

#[tokio::test]
async fn js_commonjs_bare_dot_and_dotdot_are_directory_specifiers() {
    // Node v24.15.0 treats "." and ".." as relative directory requests:
    // require('.') loads the requiring directory's index.js, and require('..')
    // from a child loads the parent index.js.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app", "/app/sub"],
        &[
            (
                "/app/main.js",
                r#"
console.log(require('.'))
console.log(require('./sub/child'))
"#,
            ),
            ("/app/index.js", "module.exports = 'app-index'\n"),
            ("/app.js", "module.exports = 'app-file'\n"),
            ("/app/sub/child.js", "module.exports = require('..')\n"),
        ],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "app-index\napp-index\n");
}

#[tokio::test]
async fn js_commonjs_caches_modules_and_returns_partial_cycle_exports() {
    // Node inserts a module into the cache before executing it, so side effects
    // happen once and a cycle observes the other module's current exports.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app"],
        &[
            (
                "/app/main.js",
                r#"
const first = require('./counter')
const second = require('./counter')
console.log('same', first === second)
const a = require('./a')
const b = require('./b')
console.log('main', a.done, b.done)
"#,
            ),
            (
                "/app/counter.js",
                "console.log('counter loaded')\nmodule.exports = { marker: {} }\n",
            ),
            (
                "/app/a.js",
                r#"
exports.done = false
const b = require('./b')
console.log('in a, b.done =', b.done)
exports.done = true
"#,
            ),
            (
                "/app/b.js",
                r#"
exports.done = false
const a = require('./a')
console.log('in b, a.done =', a.done)
exports.done = true
"#,
            ),
        ],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "counter loaded\nsame true\nin b, a.done = false\nin a, b.done = true\nmain true true\n"
    );
}

#[tokio::test]
async fn js_commonjs_reports_module_not_found_and_bare_specifiers_loudly() {
    // The relative MODULE_NOT_FOUND shape follows Node's code/message/stack;
    // bare packages add tinysandbox's explicit no-node_modules reason.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app"],
        &[(
            "/app/main.js",
            r#"
try { require('./missing') } catch (err) {
  console.log(err.code)
  console.log(err.message === "Cannot find module './missing'\nRequire stack:\n- /workspace/app/main.js")
  console.log(err.requireStack.join('|'))
}
try { require('left-pad') } catch (err) {
  console.log(err.code)
  console.log(err.message.includes('no node_modules in tinysandbox'))
}
"#,
        )],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout,
        "MODULE_NOT_FOUND\ntrue\n/workspace/app/main.js\nMODULE_NOT_FOUND\ntrue\n"
    );
}

#[tokio::test]
async fn js_commonjs_json_and_exports_alias_match_node_semantics() {
    // JSON modules export the parsed value, while rebinding `exports` alone
    // does not replace `module.exports`.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app"],
        &[
            (
                "/app/main.js",
                r#"
console.log(JSON.stringify(require('./alias')))
console.log(require('./valid.json').nested.value)
try { require('./bad.json') } catch (err) {
  console.log(err.name)
  console.log(err.message.includes('/workspace/app/bad.json'))
  console.log(err.code === undefined)
}
"#,
            ),
            (
                "/app/alias.js",
                r#"
exports.a = 1
exports = { a: 2 }
module.exports.b = 3
module.exports = { c: 4 }
exports.d = 5
"#,
            ),
            ("/app/valid.json", r#"{"nested":{"value":7}}"#),
            ("/app/bad.json", "{ nope"),
        ],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "{\"c\":4}\n7\nSyntaxError\ntrue\ntrue\n");
}

#[tokio::test]
async fn js_commonjs_required_module_errors_keep_required_filename_in_stack() {
    // Required modules are evaled with their resolved filename so uncaught
    // stacks identify the throwing file, matching Node's debugging surface.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(
        vfs.as_ref(),
        &["/app"],
        &[
            ("/app/main.js", "require('./helper')\n"),
            (
                "/app/helper.js",
                r#"
function boom() {
  throw new Error('helper boom')
}
boom()
"#,
            ),
        ],
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let result = sandbox.exec("js /workspace/app/main.js").await;

    assert_eq!(result.exit_code, 1);
    assert!(result.stderr.starts_with("Error: helper boom\n"));
    assert!(
        result.stderr.contains("/workspace/app/helper.js"),
        "{}",
        result.stderr
    );
    assert!(!result.stderr.contains("wasm trap"));
}

#[tokio::test]
async fn js_commonjs_deep_require_chains_are_bounded_cleanly() {
    // A 200-module chain runs under the cap; a longer chain throws a catchable
    // JS error instead of reaching a wasm stack trap.
    let vfs = Arc::new(InMemoryVfs::default());
    seed_vfs(vfs.as_ref(), &["/chain", "/cap"], &[]);
    for index in 0..=200 {
        let source = if index == 200 {
            "module.exports = 200\n".to_owned()
        } else {
            format!("module.exports = require('./m{}')\n", index + 1)
        };
        write_vfs_file(
            vfs.as_ref(),
            &format!("/chain/m{index}.js"),
            source.as_bytes(),
        );
    }
    for index in 0..=260 {
        let source = if index == 260 {
            "module.exports = 260\n".to_owned()
        } else {
            format!("module.exports = require('./m{}')\n", index + 1)
        };
        write_vfs_file(
            vfs.as_ref(),
            &format!("/cap/m{index}.js"),
            source.as_bytes(),
        );
    }
    write_vfs_file(
        vfs.as_ref(),
        "/chain/main.js",
        b"console.log(require('./m0'))\n",
    );
    write_vfs_file(
        vfs.as_ref(),
        "/cap/main.js",
        b"try { require('./m0'); console.log('unexpected') } catch (err) { console.log(err.code); console.log(err.message.includes('256')) }\n",
    );
    let sandbox_vfs: Arc<dyn Vfs> = vfs;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", sandbox_vfs)
        .build();

    let successful = sandbox.exec("js /workspace/chain/main.js").await;
    assert_eq!(successful.exit_code, 0, "stderr: {}", successful.stderr);
    assert_eq!(successful.stdout, "200\n");

    let capped = sandbox.exec("js /workspace/cap/main.js").await;
    assert_eq!(capped.exit_code, 0, "stderr: {}", capped.stderr);
    assert_eq!(capped.stdout, "ERR_REQUIRE_DEPTH\ntrue\n");
    assert!(!capped.stderr.contains("wasm trap"));
}

#[tokio::test]
async fn js_pipeline_and_redirects_use_command_stdio() {
    // The JS phase does not expose stdin to scripts yet, but command stdout is
    // still ordinary pipeline/redirect data handled by the shell executor.
    let sandbox = Sandbox::builder().build();
    assert_eq!(
        sandbox
            .exec(
                "js -e 'console.log(\"alpha\"); console.log(\"beta\")' | grep beta > /workspace/out"
            )
            .await
            .exit_code,
        0
    );
    assert_eq!(sandbox.exec("cat /workspace/out").await.stdout, "beta\n");
}

#[tokio::test]
async fn js_runs_restore_clean_state_with_their_own_clock_and_random_seed() {
    let sandbox = Sandbox::builder().build();
    let polluted = sandbox
        .exec("js -e 'globalThis.leak = 1; Array.prototype.leak = 1; console.log = null; setTimeout = null; process.env.LEAK = 1'")
        .await;
    assert_eq!(polluted.exit_code, 0, "{}", polluted.stderr);
    let clean = sandbox
        .exec("js -e 'console.log(typeof leak, [].leak, typeof setTimeout, process.env.LEAK)'")
        .await;
    assert_eq!(clean.exit_code, 0, "{}", clean.stderr);
    assert_eq!(clean.stdout, "undefined undefined function undefined\n");

    // Boot sees a stopped clock, so a value it left behind would read as zero.
    let mut randoms = std::collections::BTreeSet::new();
    for _ in 0..8 {
        let result = sandbox
            .exec("js -e 'console.log(JSON.stringify([Math.random(), performance.timeOrigin, performance.now()]))'")
            .await;
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        let [random, origin, now]: [f64; 3] = serde_json::from_str(&result.stdout).unwrap();
        assert!(origin > 0.0, "stale time origin: {origin}");
        assert!((0.0..30_000.0).contains(&now), "stale clock: {now}");
        randoms.insert(random.to_bits());
    }
    assert_eq!(randoms.len(), 8, "runs repeated a Math.random() sequence");
}

#[tokio::test]
async fn js_cpu_and_memory_limits_fail_cleanly() {
    const INITIAL_WASM_MEMORY_BYTES: usize = 35 * 64 * 1024;
    const OOM_LIMIT_BYTES: usize = 4 * 1024 * 1024;

    // Epoch interruption should stop tight loops promptly with the same 124
    // timeout status used by the sandbox wall-clock guard.
    let sandbox = Sandbox::builder()
        .limits(Limits::default().with_wall_time(Duration::from_millis(30)))
        .build();
    let start = Instant::now();
    let result = sandbox.exec("js -e 'while (true) {}'").await;
    assert_eq!(result.exit_code, 124, "stderr: {}", result.stderr);
    assert!(start.elapsed() < Duration::from_secs(2));

    let oom = Sandbox::builder()
        .limits(Limits::default().with_wasm_memory_bytes(OOM_LIMIT_BYTES))
        .build()
        .exec("js -e 'const chunks = []; while (true) chunks.push(new ArrayBuffer(1024 * 1024))'")
        .await;
    assert_ne!(oom.exit_code, 0);
    assert_ne!(oom.exit_code, 124);
    assert!(oom.stderr.contains("wasm memory limit exceeded"));
    let peak = oom.metrics.peak_wasm_memory_bytes.unwrap_or_default();
    assert!(
        peak > INITIAL_WASM_MEMORY_BYTES,
        "the allocation bomb must grow past the 35-page module before reaching the limit; peak={peak}"
    );
    assert!(peak <= OOM_LIMIT_BYTES);

    let natural_ceiling = Sandbox::builder()
        .limits(Limits::default().with_wasm_memory_bytes(usize::MAX))
        .build()
        .exec("js -e 'console.log(\"large cap\")'")
        .await;
    assert_eq!(natural_ceiling.exit_code, 0, "{}", natural_ceiling.stderr);
    assert_eq!(natural_ceiling.stdout, "large cap\n");
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortableCorpusCase {
    name: String,
    code: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    cwd: Option<String>,
    exit_code: i32,
    stdout: String,
    stderr_prefix: String,
}

#[tokio::test]
async fn js_shared_portable_corpus_runs_under_wasmtime() {
    let cases: Vec<PortableCorpusCase> =
        serde_json::from_str(include_str!("fixtures/js_portable_corpus.json"))
            .expect("portable corpus is valid JSON");

    for case in cases {
        let mut builder = Sandbox::builder();
        if let Some(cwd) = &case.cwd {
            builder = builder.cwd(cwd);
        }
        for (name, value) in &case.env {
            builder = builder.env(name, value);
        }
        let mut command = format!("js -e '{}'", shell_single_quote(&case.code));
        for argument in case.argv.iter().skip(2) {
            command.push_str(" '");
            command.push_str(&shell_single_quote(argument));
            command.push('\'');
        }
        let result = builder.build().exec(&command).await;
        assert_eq!(result.exit_code, case.exit_code, "{}", case.name);
        assert_eq!(result.stdout, case.stdout, "{}", case.name);
        assert!(
            result.stderr.starts_with(&case.stderr_prefix),
            "{}: {}",
            case.name,
            result.stderr
        );
    }
}

#[tokio::test]
async fn js_wasmtime_bounds_source_global_responses_and_output_before_copy() {
    const INITIAL_BYTES: usize = 35 * 64 * 1024;

    let oversized_source = format!("js -e '{}'", "x".repeat(INITIAL_BYTES + 1));
    let source = Sandbox::builder()
        .limits(
            Limits::default()
                .with_wasm_memory_bytes(INITIAL_BYTES)
                .with_shell_input_bytes(2 * INITIAL_BYTES),
        )
        .build()
        .exec(&oversized_source)
        .await;
    assert_eq!(source.exit_code, 1);
    assert!(source.stderr.contains("script source exceeded limit"));

    const RESPONSE_CAP: usize = 4 * 1024 * 1024;
    let over = Sandbox::builder()
        .limits(Limits::default().with_wasm_memory_bytes(RESPONSE_CAP))
        .js_global("exact", |_args| async {
            Ok(json!("x".repeat(RESPONSE_CAP)))
        })
        .build()
        .exec("js -e '(async () => { try { await exact(null) } catch (err) { console.log(err.code) } })()'")
        .await;
    assert_eq!(over.exit_code, 0, "{}", over.stderr);
    assert_eq!(over.stdout, "E2BIG\n");

    let independent_fetch_cap = Sandbox::builder()
        .limits(Limits::default().with_fetch_response_bytes(0))
        .js_global("small", |_args| async { Ok(Value::Null) })
        .build()
        .exec("echo file > /workspace/a; js -e '(async () => console.log(await small(null), require(\"fs\").readFileSync(\"/workspace/a\", \"utf8\").trim()))()'")
        .await;
    assert_eq!(
        independent_fetch_cap.exit_code, 0,
        "{}",
        independent_fetch_cap.stderr
    );
    assert_eq!(independent_fetch_cap.stdout, "null file\n");

    let output = Sandbox::builder()
        .limits(
            Limits::default()
                .with_stdout_bytes(64)
                .with_stderr_bytes(64),
        )
        .build()
        .exec("js -e 'console.log(\"a\".repeat(1000)); console.error(\"b\".repeat(1000))'")
        .await;
    assert_eq!(output.exit_code, 0);
    assert!(output.metrics.stdout_truncated);
    assert!(output.metrics.stderr_truncated);
    assert_eq!(output.stdout.len(), 64);
    assert_eq!(output.stderr.len(), 64);
    assert!(output.stdout.contains("[tinysandbox: output truncated]"));
    assert!(output.stderr.contains("[tinysandbox: output truncated]"));

    let short_budget = Sandbox::builder()
        .limits(Limits::default().with_wall_time(Duration::from_millis(40)))
        .js_global("fast", |_args| async { Ok(json!("ok")) })
        .build()
        .exec("js -e '(async () => console.log(await fast(null)))()'")
        .await;
    assert_eq!(short_budget.exit_code, 0, "{}", short_budget.stderr);
    assert_eq!(short_budget.stdout, "ok\n");
}

fn shell_single_quote(input: &str) -> String {
    input.replace('\'', "'\\''")
}

fn seed_vfs(vfs: &dyn Vfs, dirs: &[&str], files: &[(&str, &str)]) {
    for dir in dirs {
        vfs.mkdir(dir).expect("create fixture directory");
    }
    for (path, data) in files {
        write_vfs_file(vfs, path, data.as_bytes());
    }
}

fn write_vfs_file(vfs: &dyn Vfs, path: &str, data: &[u8]) {
    let handle = vfs
        .open(path, OpenMode::write_only().create().truncate())
        .expect("open seeded file for writing");
    let mut written = 0;
    while written < data.len() {
        let n = vfs
            .write_at(
                handle,
                u64::try_from(written).expect("offset fits in u64"),
                &data[written..],
            )
            .expect("write seeded file");
        assert!(n > 0, "VFS write made no progress");
        written += n;
    }
    vfs.close(handle).expect("close seeded file");
}

fn read_vfs_file(vfs: &dyn Vfs, path: &str) -> Vec<u8> {
    let metadata = vfs.stat(path).expect("stat copied file");
    let handle = vfs
        .open(path, OpenMode::read_only())
        .expect("open copied file for reading");
    let mut out = vec![0; usize::try_from(metadata.len).expect("file length fits in usize")];
    let mut offset = 0;
    while offset < out.len() {
        let n = vfs
            .read_at(
                handle,
                u64::try_from(offset).expect("offset fits in u64"),
                &mut out[offset..],
            )
            .expect("read copied file");
        assert!(n > 0, "VFS read made no progress");
        offset += n;
    }
    vfs.close(handle).expect("close copied file");
    out
}

#[tokio::test]
async fn js_globals_change_between_commands() {
    // The registry is snapshotted per command, so mutations land on the next
    // one without rebuilding the sandbox.
    let sandbox = Sandbox::builder()
        .js_global("tools.a", |_args| async { Ok(json!("a")) })
        .build();
    let list = "js -e 'console.log(typeof tools === \"undefined\" ? \"none\" : Object.keys(tools).join(\",\"), typeof search)'";

    let before = sandbox.exec(list).await;
    assert_eq!(before.stdout, "a undefined\n");

    sandbox
        .set_js_global("tools.b", |_args| async { Ok(json!("b")) })
        .expect("set tools.b");
    let added = sandbox.exec(list).await;
    assert_eq!(added.stdout, "a,b undefined\n");

    assert!(sandbox.remove_js_global("tools.a"));
    assert!(!sandbox.remove_js_global("tools.a"));
    let removed = sandbox.exec(list).await;
    assert_eq!(removed.stdout, "b undefined\n");

    sandbox
        .replace_js_globals(JsGlobals::new().with("search", |_args| async { Ok(json!("hit")) }))
        .expect("replace globals");
    let replaced = sandbox.exec(list).await;
    assert_eq!(replaced.stdout, "none function\n");
    assert_eq!(sandbox.js_global_names(), vec!["search".to_owned()]);
}

#[tokio::test]
async fn js_global_mutations_validate_without_disturbing_the_live_set() {
    // The live API reports the same rules the builder panics on, and a rejected
    // set leaves the sandbox exactly as it was.
    let sandbox = Sandbox::builder()
        .js_global("tools.a", |_args| async { Ok(Value::Null) })
        .build();

    for name in ["", "bad-name", "a..b", "console", "process.exit"] {
        assert!(
            sandbox
                .set_js_global(name, |_args| async { Ok(Value::Null) })
                .is_err(),
            "{name:?} should be rejected"
        );
    }
    assert!(
        sandbox
            .set_js_global("tools", |_args| async { Ok(Value::Null) })
            .is_err(),
        "a namespace already in use should be rejected"
    );

    let rejected = sandbox.replace_js_globals(
        JsGlobals::new()
            .with("fine", |_args| async { Ok(Value::Null) })
            .with("console", |_args| async { Ok(Value::Null) }),
    );
    assert!(rejected.is_err());
    assert_eq!(sandbox.js_global_names(), vec!["tools.a".to_owned()]);

    // Setting an existing name replaces its handler rather than conflicting.
    sandbox
        .set_js_global("tools.a", |_args| async { Ok(json!("second")) })
        .expect("replace handler");
    let result = sandbox
        .exec("js -e '(async () => console.log(await tools.a()))()'")
        .await;
    assert_eq!(result.stdout, "second\n");
}

#[tokio::test]
async fn js_global_removal_does_not_disturb_a_running_command() {
    // A command holds the snapshot it started with: a global removed while a
    // script runs stays callable for the rest of that run.
    let sandbox = Arc::new(
        Sandbox::builder()
            .js_global("slow", |_args| async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(json!("ok"))
            })
            .build(),
    );

    let running = tokio::spawn({
        let sandbox = Arc::clone(&sandbox);
        async move {
            sandbox
                .exec("js -e '(async () => console.log(await slow(), await slow()))()'")
                .await
        }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(sandbox.remove_js_global("slow"));

    let result = running.await.expect("exec task");
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "ok ok\n");

    // The next command sees the removal.
    let after = sandbox.exec("js -e 'console.log(typeof slow)'").await;
    assert_eq!(after.stdout, "undefined\n");
}

#[tokio::test]
async fn js_globals_extend_adds_without_dropping_the_rest() {
    // extend merges onto the live surface; replace swaps it wholesale.
    let sandbox = Sandbox::builder()
        .js_global("whoami", |_args| async { Ok(json!("agent-1")) })
        .build();

    sandbox
        .extend_js_globals(
            JsGlobals::new()
                .with("tools.a", |_args| async { Ok(json!("a")) })
                .with("tools.b", |_args| async { Ok(json!("b")) }),
        )
        .expect("extend with turn tools");
    assert_eq!(
        sandbox.js_global_names(),
        vec![
            "tools.a".to_owned(),
            "tools.b".to_owned(),
            "whoami".to_owned()
        ]
    );
    let result = sandbox
        .exec(
            "js -e '(async () => console.log(await whoami(), await tools.a(), await tools.b()))()'",
        )
        .await;
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "agent-1 a b\n");

    // A conflict against a bound namespace leaves the live surface alone.
    let rejected = sandbox.extend_js_globals(
        JsGlobals::new()
            .with("fine", |_args| async { Ok(Value::Null) })
            .with("tools", |_args| async { Ok(Value::Null) }),
    );
    assert!(rejected.is_err());
    assert_eq!(
        sandbox.js_global_names(),
        vec![
            "tools.a".to_owned(),
            "tools.b".to_owned(),
            "whoami".to_owned()
        ]
    );

    // Repeating a name inside one set is an error, not a silent last-wins.
    assert!(
        sandbox
            .extend_js_globals(
                JsGlobals::new()
                    .with("dup", |_args| async { Ok(Value::Null) })
                    .with("dup", |_args| async { Ok(Value::Null) }),
            )
            .is_err()
    );

    // An exact name already bound is replaced by extend.
    sandbox
        .extend_js_globals(JsGlobals::new().with("whoami", |_args| async { Ok(json!("agent-2")) }))
        .expect("rebind whoami");
    let rebound = sandbox
        .exec("js -e '(async () => console.log(await whoami()))()'")
        .await;
    assert_eq!(rebound.stdout, "agent-2\n");

    // replace drops everything the set does not name, builder globals included.
    sandbox
        .replace_js_globals(JsGlobals::new().with("only", |_args| async { Ok(Value::Null) }))
        .expect("replace surface");
    assert_eq!(sandbox.js_global_names(), vec!["only".to_owned()]);
}

#[tokio::test]
async fn js_output_preserves_bytes_through_pipes_and_redirects() {
    let vfs = Arc::new(InMemoryVfs::default());
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", vfs.clone())
        .limits(
            Limits::default()
                .with_stdout_bytes(128)
                .with_stderr_bytes(128),
        )
        .build();
    let piped = sandbox
        .exec("js -e 'console.log(\"x\".repeat(4096))' | wc -c")
        .await;
    assert_eq!(piped.exit_code, 0, "{}", piped.stderr);
    assert_eq!(piped.stdout.trim(), "4097");
    let redirected = sandbox.exec("js -e 'console.log(\"x\".repeat(4096)); console.error(\"y\".repeat(4096))' > /workspace/out 2> /workspace/err").await;
    assert_eq!(redirected.exit_code, 0, "{}", redirected.stderr);
    for (path, byte) in [("/out", b'x'), ("/err", b'y')] {
        let data = read_vfs_file(vfs.as_ref(), path);
        assert_eq!(data.len(), 4097);
        assert!(data[..4096].iter().all(|value| *value == byte));
        assert_eq!(data[4096], b'\n');
    }
}

#[tokio::test]
async fn js_output_stops_when_the_downstream_reader_exits() {
    warm_js_runtime().await;
    let sandbox = Sandbox::builder()
        .limits(Limits::default().with_wall_time(Duration::from_secs(3)))
        .build();
    let started = Instant::now();
    let result = sandbox
        .exec("js -e 'while (true) console.log(\"x\".repeat(4096))' | head -n 1")
        .await;
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert_eq!(result.stdout, format!("{}\n", "x".repeat(4096)));
    assert!(result.stderr.is_empty(), "{}", result.stderr);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "producer waited for its wall deadline"
    );
}

#[tokio::test]
async fn js_open_descriptors_keep_identity_after_path_reuse() {
    for replace in [
        "fs.renameSync('/workspace/f', '/workspace/g')",
        "fs.unlinkSync('/workspace/f')",
    ] {
        let sandbox = Sandbox::builder().build();
        let script = format!(
            r#"
const fs = require('fs');
fs.writeFileSync('/workspace/f', 'abcdef');
const fd = fs.openSync('/workspace/f', 'r');
{replace};
fs.writeFileSync('/workspace/f', '');
const buffer = Buffer.alloc(10);
const n = fs.readSync(fd, buffer, 0, buffer.length, null);
console.log(n, buffer.toString('utf8').slice(0, n));
fs.closeSync(fd);
"#
        );
        let result = sandbox
            .exec(&format!("js -e '{}'", shell_single_quote(&script)))
            .await;
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        assert_eq!(result.stdout, "6 abcdef\n");
    }
}

#[tokio::test]
async fn js_releases_unclosed_files_on_success_errors_and_timeout() {
    warm_js_runtime().await;
    for (ending, expected) in [
        ("", 0),
        ("throw new Error('stop')", 1),
        ("process.exit(7)", 7),
        ("while (true) {}", 124),
    ] {
        let vfs = Arc::new(InMemoryVfs::new(VfsQuota {
            max_bytes: 4,
            ..VfsQuota::unlimited()
        }));
        write_vfs_file(vfs.as_ref(), "/file", b"data");
        let sandbox = Sandbox::builder()
            .mount_arc("workspace", vfs.clone())
            .limits(Limits::default().with_wall_time(Duration::from_millis(300)))
            .build();
        let script = format!(
            "const fs = require('fs'); fs.openSync('/workspace/file', 'r'); fs.unlinkSync('/workspace/file'); {ending}"
        );
        let result = sandbox
            .exec(&format!("js -e '{}'", shell_single_quote(&script)))
            .await;
        assert_eq!(result.exit_code, expected, "{ending}: {}", result.stderr);
        let started = Instant::now();
        while vfs.stats().unwrap().used_bytes != 0 && started.elapsed() < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            vfs.stats().unwrap().used_bytes,
            0,
            "{ending} leaked an unlinked open file"
        );
        write_vfs_file(vfs.as_ref(), "/replacement", b"full");
    }
}

#[tokio::test]
async fn js_host_file_reads_and_open_files_have_explicit_budgets() {
    let vfs = Arc::new(InMemoryVfs::default());
    write_vfs_file(vfs.as_ref(), "/exact", &[b'x'; 512]);
    write_vfs_file(vfs.as_ref(), "/over", &[b'x'; 513]);
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", vfs)
        .limits(
            Limits::default()
                .with_host_input_bytes(512)
                .with_max_open_files(2),
        )
        .build();
    let reads = sandbox.exec(r#"js -e 'const fs = require("fs"); console.log(fs.readFileSync("/workspace/exact").length); try { fs.readFileSync("/workspace/over") } catch (e) { console.log(e.code) }'"#).await;
    assert_eq!(reads.exit_code, 0, "{}", reads.stderr);
    assert_eq!(reads.stdout, "512\nEFBIG\n");
    let source = sandbox.exec("js /workspace/over").await;
    assert_eq!(source.exit_code, 1);
    assert!(
        source.stderr.contains("file too large"),
        "{}",
        source.stderr
    );
    let fds = sandbox.exec(r#"js -e 'const fs = require("fs"); const a = fs.openSync("/workspace/exact", "r"); fs.openSync("/workspace/exact", "r"); try { fs.openSync("/workspace/exact", "r") } catch (e) { console.log(e.code) } fs.closeSync(a); console.log(fs.openSync("/workspace/exact", "r") > a)'"#).await;
    assert_eq!(fds.exit_code, 0, "{}", fds.stderr);
    assert_eq!(fds.stdout, "ENOSPC\ntrue\n");
}

#[tokio::test]
async fn js_timer_waits_end_at_the_wall_clock_budget() {
    // A pending timer parks the guest while the host thread sleeps. The sleep
    // ends at the deadline with the same 124 status as a busy loop, and timers
    // that keep coming due cannot outrun the deadline either.
    warm_js_runtime().await;
    for script in [
        "setTimeout(() => console.log(\"never\"), 60000)",
        "setInterval(() => {}, 1)",
        "(function spin() { setImmediate(spin) })()",
    ] {
        let sandbox = Sandbox::builder()
            .limits(Limits::default().with_wall_time(Duration::from_millis(200)))
            .build();
        let start = Instant::now();
        let result = sandbox.exec(&format!("js -e '{script}'")).await;
        assert_eq!(result.exit_code, 124, "{script}: {}", result.stderr);
        assert_eq!(result.stdout, "", "{script}");
        assert!(start.elapsed() < Duration::from_secs(2), "{script}");
    }
}

#[tokio::test]
async fn js_dropping_an_exec_ends_its_timer_wait() {
    // A worker sleeping on a guest timer must notice that its exec was dropped
    // and release its permit, or the next exec could not start.
    use tinysandbox::sandbox::{PoolCapacity, Pools};
    warm_js_runtime().await;
    let sandbox = Sandbox::builder()
        .pools(Pools::new(PoolCapacity::default().with_js_workers(1)))
        .limits(Limits::default().with_wall_time(Duration::from_secs(60)))
        .build();
    let parked = tokio::time::timeout(
        Duration::from_millis(100),
        sandbox.exec("js -e 'setTimeout(() => {}, 60000)'"),
    )
    .await;
    assert!(
        parked.is_err(),
        "the exec should still be waiting on its timer"
    );
    let start = Instant::now();
    let result = sandbox
        .exec("js -e 'setTimeout(() => console.log(\"next\"), 1)'")
        .await;
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert_eq!(result.stdout, "next\n");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn js_does_not_start_a_filesystem_mutation_after_the_exec_deadline() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tinysandbox::sandbox::CommandResult;
    warm_js_runtime().await;
    let entered = Arc::new(AtomicBool::new(false));
    let vfs = Arc::new(InMemoryVfs::default());
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", vfs.clone())
        .limits(Limits::default().with_wall_time(Duration::from_millis(300)))
        .command("pause", |_| async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            CommandResult::success()
        })
        .js_global("slow", {
            let entered = entered.clone();
            move |_| {
                let entered = entered.clone();
                async move {
                    entered.store(true, Ordering::SeqCst);
                    // Deliberately non-cooperative embedder code. Its future
                    // cannot be interrupted mid-poll, but it must never grant
                    // the guest a fresh wall budget after returning.
                    std::thread::sleep(Duration::from_millis(250));
                    Ok(Value::Null)
                }
            }
        })
        .build();
    let result = sandbox
        .exec("pause; js -e 'await slow(); require(\"fs\").writeFileSync(\"/workspace/late\", \"bad\")'")
        .await;
    assert_eq!(result.exit_code, 124, "{}", result.stderr);
    assert!(entered.load(Ordering::SeqCst), "host callback did not run");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        vfs.stat("/late").is_err(),
        "timed-out JS wrote after exec returned"
    );
}

async fn warm_js_runtime() {
    let result = Sandbox::builder().build().exec("js -e ''").await;
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
}

/// Counts how each handle was released, so a run's durability decision is
/// visible without a backend that stages writes.
#[derive(Debug)]
struct ReleaseCountingVfs {
    inner: InMemoryVfs,
    closed: std::sync::atomic::AtomicUsize,
    aborted: std::sync::atomic::AtomicUsize,
}

impl ReleaseCountingVfs {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: InMemoryVfs::default(),
            closed: std::sync::atomic::AtomicUsize::new(0),
            aborted: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn counts(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        (
            self.closed.load(Ordering::SeqCst),
            self.aborted.load(Ordering::SeqCst),
        )
    }
}

impl Vfs for ReleaseCountingVfs {
    fn stat(&self, path: &str) -> tinysandbox::vfs::VfsResult<tinysandbox::vfs::Metadata> {
        self.inner.stat(path)
    }
    fn readdir(&self, path: &str) -> tinysandbox::vfs::VfsResult<Vec<tinysandbox::vfs::DirEntry>> {
        self.inner.readdir(path)
    }
    fn mkdir(&self, path: &str) -> tinysandbox::vfs::VfsResult<()> {
        self.inner.mkdir(path)
    }
    fn rename(&self, from: &str, to: &str) -> tinysandbox::vfs::VfsResult<()> {
        self.inner.rename(from, to)
    }
    fn unlink(&self, path: &str) -> tinysandbox::vfs::VfsResult<()> {
        self.inner.unlink(path)
    }
    fn rmdir(&self, path: &str) -> tinysandbox::vfs::VfsResult<()> {
        self.inner.rmdir(path)
    }
    fn open(
        &self,
        path: &str,
        mode: OpenMode,
    ) -> tinysandbox::vfs::VfsResult<tinysandbox::vfs::FileHandle> {
        self.inner.open(path, mode)
    }
    fn read_at(
        &self,
        handle: tinysandbox::vfs::FileHandle,
        offset: u64,
        buf: &mut [u8],
    ) -> tinysandbox::vfs::VfsResult<usize> {
        self.inner.read_at(handle, offset, buf)
    }
    fn write_at(
        &self,
        handle: tinysandbox::vfs::FileHandle,
        offset: u64,
        data: &[u8],
    ) -> tinysandbox::vfs::VfsResult<usize> {
        self.inner.write_at(handle, offset, data)
    }
    fn truncate(
        &self,
        handle: tinysandbox::vfs::FileHandle,
        len: u64,
    ) -> tinysandbox::vfs::VfsResult<()> {
        self.inner.truncate(handle, len)
    }
    fn close(&self, handle: tinysandbox::vfs::FileHandle) -> tinysandbox::vfs::VfsResult<()> {
        self.closed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.close(handle)
    }
    fn abort(&self, handle: tinysandbox::vfs::FileHandle) -> tinysandbox::vfs::VfsResult<()> {
        self.aborted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.abort(handle)
    }
}

#[tokio::test]
async fn js_teardown_finishes_the_runs_that_ended_and_aborts_the_ones_cut_short() {
    // A script picks its own exit status; reaching the end of it is what makes
    // the writes real, and a descriptor the script closed itself committed
    // regardless of that status. Rollback belongs to the runs the host stopped.
    // The portable runtime pins the same table.
    warm_js_runtime().await;
    for (ending, expected, commits) in [
        ("", 0, true),
        ("throw new Error('stop')", 1, true),
        ("process.exit(7)", 7, true),
        ("while (true) {}", 124, false),
    ] {
        let vfs = ReleaseCountingVfs::new();
        let sandbox = Sandbox::builder()
            .mount_arc("workspace", vfs.clone())
            .limits(Limits::default().with_wall_time(Duration::from_millis(300)))
            .build();
        let script = format!(
            "const fs = require('fs'); const fd = fs.openSync('/workspace/log.txt', 'w'); fs.writeSync(fd, 'important', 0); {ending}"
        );
        let result = sandbox
            .exec(&format!("js -e '{}'", shell_single_quote(&script)))
            .await;
        assert_eq!(result.exit_code, expected, "{ending}: {}", result.stderr);

        let started = Instant::now();
        while vfs.counts() == (0, 0) && started.elapsed() < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (closed, aborted) = vfs.counts();
        assert_eq!(
            (closed > 0, aborted > 0),
            (commits, !commits),
            "{ending} released the handle the wrong way: {closed} closed, {aborted} aborted"
        );
    }
}

#[tokio::test]
async fn js_read_write_supports_hex_and_base64_and_omits_question_mark_env() {
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec(
            r#"js -e '
const fs = require("fs");
fs.writeFileSync("/workspace/a.bin", "68656c6c6f", "hex");
fs.writeFileSync("/workspace/b.bin", "d29ybGQ=", { encoding: "base64" });
const out = {
  hex: fs.readFileSync("/workspace/a.bin", "hex"),
  b64: fs.readFileSync("/workspace/a.bin", { encoding: "base64" }),
  bText: fs.readFileSync("/workspace/b.bin", "utf8"),
  hasQuestion: Object.prototype.hasOwnProperty.call(process.env, "?"),
};
console.log(JSON.stringify(out));
'"#,
        )
        .await;
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout.trim(),
        r#"{"hex":"68656c6c6f","b64":"aGVsbG8=","bText":"world","hasQuestion":false}"#
    );
}

#[tokio::test]
async fn js_reports_peak_wasm_memory_on_timeout() {
    let mut limits = Limits::default();
    limits.wall_time = Duration::from_millis(50);
    let sandbox = Sandbox::builder().limits(limits).build();
    let result = sandbox.exec("js -e 'while (true) {}'").await;
    assert_eq!(result.exit_code, 124, "stderr: {}", result.stderr);
    assert!(
        result.metrics.peak_wasm_memory_bytes.unwrap_or(0) >= 35 * 64 * 1024,
        "expected non-zero peak_wasm_memory_bytes on timeout, got {:?}",
        result.metrics.peak_wasm_memory_bytes
    );
}

#[tokio::test]
async fn js_runs_concurrent_globals_fetch_and_fs_promises_in_parallel() {
    use tinysandbox::vfs::{
        AsyncVfs, DirEntry, FileHandle, Metadata, VfsContext, VfsFuture, VfsStats,
    };

    struct DelayedReadVfs {
        inner: InMemoryVfs,
        delay: Duration,
    }

    impl AsyncVfs for DelayedReadVfs {
        fn stat<'a>(&'a self, path: &'a str, _ctx: &'a VfsContext) -> VfsFuture<'a, Metadata> {
            Box::pin(async move { self.inner.stat(path) })
        }
        fn readdir<'a>(
            &'a self,
            path: &'a str,
            _ctx: &'a VfsContext,
        ) -> VfsFuture<'a, Vec<DirEntry>> {
            Box::pin(async move { self.inner.readdir(path) })
        }
        fn mkdir<'a>(&'a self, path: &'a str, _ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
            Box::pin(async move { self.inner.mkdir(path) })
        }
        fn rename<'a>(
            &'a self,
            from: &'a str,
            to: &'a str,
            _ctx: &'a VfsContext,
        ) -> VfsFuture<'a, ()> {
            Box::pin(async move { self.inner.rename(from, to) })
        }
        fn unlink<'a>(&'a self, path: &'a str, _ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
            Box::pin(async move { self.inner.unlink(path) })
        }
        fn rmdir<'a>(&'a self, path: &'a str, _ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
            Box::pin(async move { self.inner.rmdir(path) })
        }
        fn open<'a>(
            &'a self,
            path: &'a str,
            mode: OpenMode,
            _ctx: &'a VfsContext,
        ) -> VfsFuture<'a, FileHandle> {
            Box::pin(async move { self.inner.open(path, mode) })
        }
        fn read_at<'a>(
            &'a self,
            handle: FileHandle,
            offset: u64,
            buf: Vec<u8>,
            _ctx: &'a VfsContext,
        ) -> VfsFuture<'a, (Vec<u8>, usize)> {
            let delay = self.delay;
            Box::pin(async move {
                if offset == 0 {
                    tokio::time::sleep(delay).await;
                }
                let mut buf = buf;
                let n = self.inner.read_at(handle, offset, &mut buf)?;
                Ok((buf, n))
            })
        }
        fn write_at<'a>(
            &'a self,
            handle: FileHandle,
            offset: u64,
            data: Vec<u8>,
            _ctx: &'a VfsContext,
        ) -> VfsFuture<'a, usize> {
            Box::pin(async move { self.inner.write_at(handle, offset, &data) })
        }
        fn truncate<'a>(
            &'a self,
            handle: FileHandle,
            len: u64,
            _ctx: &'a VfsContext,
        ) -> VfsFuture<'a, ()> {
            Box::pin(async move { self.inner.truncate(handle, len) })
        }
        fn close<'a>(&'a self, handle: FileHandle, _ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
            Box::pin(async move { self.inner.close(handle) })
        }
        fn stats<'a>(&'a self, _ctx: &'a VfsContext) -> Option<VfsFuture<'a, VfsStats>> {
            Some(Box::pin(async move { self.inner.stats() }))
        }
    }

    warm_js_runtime().await;
    let inner = InMemoryVfs::default();
    write_vfs_file(&inner, "/f1", b"file-1");
    write_vfs_file(&inner, "/f2", b"file-2");
    let delayed = DelayedReadVfs {
        inner,
        delay: Duration::from_millis(120),
    };
    let sandbox = Sandbox::builder()
        .mount_async("delayed", delayed)
        .js_global("slow", |arg| async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(arg)
        })
        .js_global("fast", |arg| async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            Ok(arg)
        })
        .fetch(|req| async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(FetchResponse {
                status: 200,
                headers: Vec::new(),
                body: req.url.into_bytes(),
            })
        })
        .build();

    let script = r#"
const fsp = require('fs/promises')
const order = []
const tracked = (label, p) => p.then(v => { order.push(label); return v })
const results = await Promise.all([
  tracked('g1', slow('A')),
  tracked('g2', slow('B')),
  tracked('fast', fast('F')),
  tracked('u1', fetch('https://a.test/1').then(r => r.text())),
  tracked('u2', fetch('https://b.test/2').then(r => r.text())),
  tracked('f1', fsp.readFile('/delayed/f1', 'utf8')),
  tracked('f2', fsp.readFile('/delayed/f2', 'utf8')),
])
console.log(JSON.stringify({ results, first: order[0] }))
"#;

    let started = Instant::now();
    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;
    let elapsed = started.elapsed();

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    // 6 calls x 120ms would take >= 720ms sequentially; concurrently they overlap in ~120ms.
    assert!(
        elapsed < Duration::from_millis(500),
        "expected concurrent hostcalls (<500ms), took {elapsed:?}"
    );
    let parsed: Value = serde_json::from_str(result.stdout.trim()).expect("valid JSON");
    assert_eq!(parsed["first"], "fast");
    assert_eq!(
        parsed["results"],
        json!([
            "A",
            "B",
            "F",
            "https://a.test/1",
            "https://b.test/2",
            "file-1",
            "file-2",
        ])
    );
}

#[tokio::test]
async fn js_promise_race_with_timers_and_concurrent_limit_work_cleanly() {
    warm_js_runtime().await;
    let sandbox = Sandbox::builder()
        .js_global("slow", |_arg| async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(json!("slow"))
        })
        .js_global("brief", |arg| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(arg)
        })
        .fetch(|_req| async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(FetchResponse {
                status: 200,
                headers: Vec::new(),
                body: b"ok".to_vec(),
            })
        })
        .build();

    // 1. Promise.race with timers/promises + process.exit terminates early.
    let started = Instant::now();
    let race = sandbox
        .exec(
            r#"js -e '
const tp = require("timers/promises")
const winner = await Promise.race([slow(), tp.setTimeout(20, "timer")])
console.log(winner)
process.exit(0)
'"#,
        )
        .await;
    assert_eq!(race.exit_code, 0, "stderr: {}", race.stderr);
    assert_eq!(race.stdout, "timer\n");
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "Promise.race waited on slow global: {:?}",
        started.elapsed()
    );

    // 2. Interval ticks keep firing while awaiting a deferred host global.
    let ticks = sandbox
        .exec(
            r#"js -e '
let count = 0
const id = setInterval(() => count++, 5)
const out = await brief("done")
clearInterval(id)
console.log(out, count >= 1)
'"#,
        )
        .await;
    assert_eq!(ticks.exit_code, 0, "stderr: {}", ticks.stderr);
    assert_eq!(ticks.stdout, "done true\n");

    // 3. Exceeding 64 concurrent host calls fails extra calls cleanly instead of hanging.
    let overflow = sandbox
        .exec(
            r#"js -e '
const settled = await Promise.allSettled(
  Array.from({ length: 68 }, (_, i) => i % 2 === 0 ? brief(i) : fetch("https://example.test/" + i).then(r => r.text()))
)
const fulfilled = settled.filter(s => s.status === "fulfilled").length
const rejected = settled.filter(s => s.status === "rejected").length
console.log(fulfilled, rejected)
'"#,
        )
        .await;
    assert_eq!(overflow.exit_code, 0, "stderr: {}", overflow.stderr);
    assert_eq!(overflow.stdout, "64 4\n");
}

#[tokio::test]
async fn js_4mib_utf8_roundtrip_fits_inside_32mib_wasm_memory_cap() {
    let mut limits = Limits::default();
    limits.wasm_memory_bytes = 32 * 1024 * 1024;
    limits.host_input_bytes = 8 * 1024 * 1024;
    let sandbox = Sandbox::builder().limits(limits).build();
    let script = r#"
const fs = require('fs')
const text = 'abcdef01'.repeat(512 * 1024)
fs.writeFileSync('/workspace/big.txt', text, 'utf8')
const back = fs.readFileSync('/workspace/big.txt', 'utf8')
console.log(back.length, back === text)
"#;
    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "4194304 true\n");
    let peak = result.metrics.peak_wasm_memory_bytes.unwrap_or(0);
    assert!(
        peak > 0 && peak <= 32 * 1024 * 1024,
        "expected peak wasm memory <= 32 MiB, got {peak}"
    );
}

#[tokio::test]
async fn js_codecs_match_node_on_malformed_utf8_surrogates_and_invalid_hex_base64() {
    // Expected outputs verified against Node v24.
    let sandbox = Sandbox::builder().build();
    let script = r#"
const cases = [
  [0xe2, 0x82],
  [0xe2, 0x28, 0xa1],
  [0xf0, 0x9f, 0x98],
  [0xf0, 0x28, 0x8c, 0x28],
  [0xed, 0xa0, 0x80],
  [0xc0, 0xaf],
  [0xe0, 0x80, 0xaf],
  [0xf4, 0x90, 0x80, 0x80],
  [0x80, 0xbf, 0xfe, 0xff],
  [0xf0, 0x9f, 0x99, 0x82],
]
const decoded = cases.map(bytes =>
  Array.from(Buffer.from(bytes).toString('utf8')).map(ch => ch.codePointAt(0))
)
const unpairedHigh = Array.from(Buffer.from('\ud800', 'utf8'))
const unpairedLow = Array.from(Buffer.from('\udc00', 'utf8'))
const highAscii = Array.from(Buffer.from('\ud800A', 'utf8'))
const badB64 = ['AA=A', '====', 'AAA=AAAA', 'abc', '!!!!'].map(s => {
  try { Buffer.from(s, 'base64'); return false } catch (e) { return e instanceof TypeError }
})
const badHex = ['1g', '0', 'zz', '0x'].map(s => {
  try { Buffer.from(s, 'hex'); return false } catch (e) { return e instanceof TypeError }
})
const goodHex = Buffer.from('DeAdBeEf', 'hex').toString('hex')
console.log(JSON.stringify({ decoded, unpairedHigh, unpairedLow, highAscii, badB64, badHex, goodHex }))
"#;
    let result = sandbox
        .exec(&format!("js -e '{}'", shell_single_quote(script)))
        .await;
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    let parsed: Value = serde_json::from_str(result.stdout.trim()).expect("valid JSON");
    assert_eq!(
        parsed,
        json!({
            "decoded": [
                [0xFFFD],
                [0xFFFD, 0x0028, 0xFFFD],
                [0xFFFD],
                [0xFFFD, 0x0028, 0xFFFD, 0x0028],
                [0xFFFD, 0xFFFD, 0xFFFD],
                [0xFFFD, 0xFFFD],
                [0xFFFD, 0xFFFD, 0xFFFD],
                [0xFFFD, 0xFFFD, 0xFFFD, 0xFFFD],
                [0xFFFD, 0xFFFD, 0xFFFD, 0xFFFD],
                [0x1F642],
            ],
            "unpairedHigh": [0xEF, 0xBF, 0xBD],
            "unpairedLow": [0xEF, 0xBF, 0xBD],
            "highAscii": [0xEF, 0xBF, 0xBD, 0x41],
            "badB64": [true, true, true, true, true],
            "badHex": [true, true, true, true],
            "goodHex": "deadbeef",
        })
    );
}

#[tokio::test]
async fn js_copy_file_streams_multi_chunk_handles_same_path_and_enforces_limit() {
    let vfs = Arc::new(InMemoryVfs::default());
    let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
    write_vfs_file(vfs.as_ref(), "/src.bin", &payload);
    let mut limits = Limits::default();
    limits.host_input_bytes = 256 * 1024;
    let sandbox = Sandbox::builder()
        .mount_arc("workspace", vfs.clone())
        .limits(limits)
        .build();
    let result = sandbox
        .exec(
            r#"js -e '
const fs = require("fs")
fs.copyFileSync("/workspace/src.bin", "/workspace/dst1.bin")
await fs.promises.copyFile("/workspace/dst1.bin", "/workspace/dst2.bin")
fs.copyFileSync("/workspace/dst2.bin", "/workspace/dst2.bin")
console.log("ok")
'"#,
        )
        .await;
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "ok\n");
    assert_eq!(read_vfs_file(vfs.as_ref(), "/dst1.bin"), payload);
    assert_eq!(read_vfs_file(vfs.as_ref(), "/dst2.bin"), payload);

    // File larger than host_input_bytes must fail with EFBIG without truncating dest.
    let mut tight = Limits::default();
    tight.host_input_bytes = 64 * 1024;
    let tight_sandbox = Sandbox::builder()
        .mount_arc("workspace", vfs.clone())
        .limits(tight)
        .build();
    let over = tight_sandbox
        .exec(
            r#"js -e '
const fs = require("fs")
try { fs.copyFileSync("/workspace/src.bin", "/workspace/over.bin"); console.log("unexpected") }
catch (e) { console.log(e.code) }
'"#,
        )
        .await;
    assert_eq!(over.exit_code, 0, "stderr: {}", over.stderr);
    assert_eq!(over.stdout, "EFBIG\n");
    assert!(vfs.stat("/over.bin").is_err());
}

#[tokio::test]
async fn js_rm_recursive_handles_deep_directory_tree_iteratively() {
    let sandbox = Sandbox::builder().build();
    let result = sandbox
        .exec(
            r#"js -e '
const fs = require("fs")
let p = "/workspace/deep"
for (let i = 0; i < 60; i++) {
  p += "/d" + i
}
fs.mkdirSync(p, { recursive: true })
fs.writeFileSync(p + "/leaf.txt", "leaf")
fs.rmSync("/workspace/deep", { recursive: true })
console.log(fs.existsSync("/workspace/deep"))
await fs.promises.mkdir(p, { recursive: true })
await fs.promises.writeFile(p + "/leaf.txt", "leaf")
await fs.promises.rm("/workspace/deep", { recursive: true })
console.log(fs.existsSync("/workspace/deep"))
'"#,
        )
        .await;
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "false\nfalse\n");
}
