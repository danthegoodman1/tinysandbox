use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tinysandbox::sandbox::{CommandResult, Limits, Sandbox};
use tinysandbox::vfs::{
    DirEntry, FileHandle, InMemoryVfs, Metadata, OpenMode, Vfs, VfsQuota, VfsResult,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn pipelines_redirects_and_session_state_run_through_sandbox() {
    // Exercises the shell executor surface: buffered pipes, redirect writes,
    // `&&`/`||`, and the opt-in persistent shell session mode.
    let sandbox = Sandbox::builder().persist_session(true).build();

    assert_eq!(sandbox.exec("mkdir -p /workspace").await.exit_code, 0);
    assert_eq!(sandbox.exec("cd /workspace").await.exit_code, 0);
    assert_eq!(sandbox.exec("pwd").await.stdout, "/workspace\n");

    assert_eq!(
        sandbox
            .exec("echo TODO one > notes.txt; echo done >> notes.txt; echo TODO two >> notes.txt")
            .await
            .exit_code,
        0
    );
    let result = sandbox.exec("cat notes.txt | grep TODO | wc -l").await;
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout.trim(), "2");
    assert_eq!(result.metrics.pipe_bytes.len(), 2);

    assert_eq!(sandbox.exec("NAME=tinysandbox").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo $NAME").await.stdout, "tinysandbox\n");
    assert_eq!(
        sandbox.exec("false && echo no || echo yes").await.stdout,
        "yes\n"
    );
    assert_eq!(sandbox.exec("echo status=$?").await.stdout, "status=0\n");
}

#[tokio::test]
async fn custom_commands_use_same_registry_and_pipelines_as_builtins() {
    // Confirms third-party commands receive stream-shaped stdio and are visible
    // through the synthesized `/bin` registry.
    let sandbox = Sandbox::builder()
        .command("upper", |mut ctx| async move {
            let mut input = Vec::new();
            ctx.stdin.read_to_end(&mut input).await.expect("read stdin");
            let upper = String::from_utf8_lossy(&input).to_uppercase();
            ctx.stdout
                .write_all(upper.as_bytes())
                .await
                .expect("write stdout");
            CommandResult::success()
        })
        .build();

    let result = sandbox.exec("echo hello | upper").await;
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "HELLO\n");

    let bin = sandbox.exec("ls /bin | grep upper").await;
    assert_eq!(bin.exit_code, 0);
    assert_eq!(bin.stdout, "upper\n");
}

#[tokio::test]
async fn removing_commands_disables_lookup_and_bin_without_session_effects() {
    for (name, invocation) in [
        ("cd", "cd /"),
        ("export", "export FOO=changed"),
        ("unset", "unset FOO"),
        ("cat", "cat"),
    ] {
        let sandbox = Sandbox::builder()
            .env("FOO", "original")
            .persist_session(true)
            .without_command(name)
            .build();
        assert!(
            sandbox
                .fs()
                .readdir("/bin")
                .await
                .expect("list commands")
                .iter()
                .all(|entry| entry.name != name)
        );

        for input in [invocation.to_owned(), format!("echo input | {invocation}")] {
            let result = sandbox.exec(&input).await;
            assert_eq!(result.exit_code, 127, "{input}");
            assert_eq!(result.stderr, format!("{name}: command not found\n"));
        }
        assert_eq!(
            sandbox.exec("pwd; echo $FOO").await.stdout,
            "/workspace\noriginal\n",
            "disabled {name} must not affect the stored session"
        );
    }
}

#[tokio::test]
async fn builtin_text_tools_match_supported_gnu_shapes() {
    // Covers representative supported flags for text builtins without relying
    // on host BSD/GNU tool availability.
    let sandbox = Sandbox::builder().build();
    let unsupported = sandbox.exec("printf unsupported").await;
    assert_eq!(unsupported.exit_code, 127);
    assert!(unsupported.stderr.contains("command not found"));

    assert_eq!(sandbox.exec("echo -n hi").await.stdout, "hi");
    assert_eq!(
        sandbox.exec("echo -e 'a\\nb' | grep -n b").await.stdout,
        "2:b\n"
    );
    assert_eq!(
        sandbox
            .exec("echo -e '3\\n1\\n2\\n2' | sort -n -u")
            .await
            .stdout,
        "1\n2\n3\n"
    );
    assert_eq!(
        sandbox.exec("echo -e 'a\\na\\nb' | uniq -c").await.stdout,
        "      2 a\n      1 b\n"
    );
    assert_eq!(
        sandbox.exec("echo cat | sed 's/c/C/'").await.stdout,
        "Cat\n"
    );
    assert_eq!(
        sandbox.exec("echo -e 'a\\nb\\nc' | tail -n 2").await.stdout,
        "b\nc\n"
    );
    assert_eq!(
        sandbox.exec("echo -e 'a\\nb\\nc' | head -n 1").await.stdout,
        "a\n"
    );
    let exotic = sandbox
        .exec(r"echo -e '\0101|\x41|\u03bb|\U0001f642|\a|\cignored'")
        .await;
    assert_eq!(
        exotic.stdout,
        format!(
            "A|A|{}|{}|\u{0007}|",
            '\u{03bb}',
            char::from_u32(0x1f642).expect("valid scalar")
        )
    );
    assert_eq!(
        sandbox.exec(r"echo -e 'pre\0post|\x|\u|\U'").await.stdout,
        "pre\0post|\\x|\\u|\\U\n"
    );
    assert_eq!(
        sandbox
            .exec(r"echo -e '\r|\b|\e|\E|\f|\v|\\|\z'")
            .await
            .stdout,
        "\r|\u{0008}|\u{001b}|\u{001b}|\u{000c}|\u{000b}|\\|\\z\n"
    );
    assert_eq!(sandbox.exec("stat").await.stderr, "stat: missing operand\n");
    assert_eq!(sandbox.exec("grep -z x").await.exit_code, 2);
    assert_eq!(sandbox.exec("sort -z").await.exit_code, 2);
}

#[tokio::test]
async fn jq_builtin_matches_supported_cli_surface() {
    // Runs jq through shell pipes, files, and flags so the command registration
    // path is covered in addition to the jaq engine wrapper.
    let sandbox = Sandbox::builder().build();

    let pretty = sandbox.exec(r#"echo '{"b":2,"a":1}' | jq '.'"#).await;
    assert_eq!(pretty.exit_code, 0, "{}", pretty.stderr);
    assert_eq!(pretty.stdout, "{\n  \"b\": 2,\n  \"a\": 1\n}\n");

    assert_eq!(
        sandbox
            .exec(r#"echo '{"b":2,"a":1}' | jq -S --indent 0 '.'"#)
            .await
            .stdout,
        "{\"a\":1,\"b\":2}\n"
    );
    assert_eq!(
        sandbox
            .exec(r#"echo '{"items":[{"name":"Ada"},{"name":"Grace"}]}' | jq -r '.items[].name'"#)
            .await
            .stdout,
        "Ada\nGrace\n"
    );
    assert_eq!(
        sandbox
            .exec(r#"echo '{"items":[{"name":"Ada"},{"name":"Grace"}]}' | jq -j '.items[].name'"#)
            .await
            .stdout,
        "AdaGrace"
    );
    assert_eq!(
        sandbox
            .exec(r#"echo -e '{"x":1}\n{"x":2}' | jq -c -s 'map(.x)'"#)
            .await
            .stdout,
        "[1,2]\n"
    );
    assert_eq!(
        sandbox
            .exec(r#"jq -c -n --arg name Ada --argjson count 2 '{name: $name, count: $count + 1}'"#)
            .await
            .stdout,
        "{\"name\":\"Ada\",\"count\":3}\n"
    );

    assert_eq!(
        sandbox
            .exec(r#"echo '{"x":1}' > /workspace/a; echo '{"x":2}' > /workspace/b; jq -r '.x' /workspace/a /workspace/b"#)
            .await
            .stdout,
        "1\n2\n"
    );

    let fs = sandbox.fs();
    fs.write_file("/workspace/jq-one", b"1", false)
        .await
        .expect("write jq-one");
    fs.write_file("/workspace/jq-three", b"3", false)
        .await
        .expect("write jq-three");
    assert_eq!(
        sandbox
            .exec("jq -r '.' /workspace/jq-one /workspace/jq-three")
            .await
            .stdout,
        "1\n3\n"
    );
    assert_eq!(
        sandbox
            .exec("echo -n 2 | jq -r '.' /workspace/jq-one - /workspace/jq-three")
            .await
            .stdout,
        "1\n2\n3\n"
    );
}

#[tokio::test]
async fn jq_builtin_reports_status_errors_and_limits() {
    let sandbox = Sandbox::builder().build();

    assert_eq!(sandbox.exec("echo true | jq -e '.'").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo false | jq -e '.'").await.exit_code, 1);
    assert_eq!(sandbox.exec("echo '[]' | jq -e '.[]'").await.exit_code, 4);

    let unsupported = sandbox.exec("jq --color-output '.'").await;
    assert_eq!(unsupported.exit_code, 2);
    assert!(unsupported.stderr.contains("unsupported option"));

    let parse_error = sandbox.exec("echo '{' | jq '.'").await;
    assert_eq!(parse_error.exit_code, 5);
    assert!(parse_error.stderr.contains("parse error"));

    let limited = Sandbox::builder()
        .limits(Limits::default().with_jq_input_bytes(3))
        .build();
    let over_limit = limited.exec("echo 1234 | jq '.'").await;
    assert_eq!(over_limit.exit_code, 2);
    assert!(over_limit.stderr.contains("input too large"));

    let recursive_filter = sandbox.exec("jq -n 'def f: f + 1; f'").await;
    assert_eq!(recursive_filter.exit_code, 3);
    assert!(
        recursive_filter
            .stderr
            .contains("user-defined jq functions are not supported")
    );

    let deep_filter = format!("jq -n '{}0{}'", "[".repeat(3500), "]".repeat(3500));
    let deep_filter = sandbox.exec(&deep_filter).await;
    assert_eq!(deep_filter.exit_code, 3);
    assert!(deep_filter.stderr.contains("jq filter nesting exceeds"));

    for (name, filter) in [
        ("unary minus", format!("{}0", "-".repeat(1100))),
        ("try", format!("{}0", "try ".repeat(1100))),
        ("alt", format!("1{}", "//1".repeat(1100))),
        ("pipe", vec!["."; 1100].join("|")),
    ] {
        // These sources drive recursive jaq parse paths without deep delimiter
        // nesting, so they must fail during tinysandbox's source preflight.
        let command = format!("jq -n -- '{}'", shell_single_quote(&filter));
        let result = sandbox.exec(&command).await;
        assert_eq!(result.exit_code, 3, "{name}: {}", result.stderr);
        assert!(
            result.stderr.contains("jq filter complexity exceeds"),
            "{name}: {}",
            result.stderr
        );
    }

    let deep_json = format!("{}0{}", "[".repeat(1100), "]".repeat(1100));
    sandbox
        .fs()
        .write_file("/workspace/deep.json", deep_json.as_bytes(), false)
        .await
        .expect("write deep jq input");
    let deep_input = sandbox.exec("jq -c '.' /workspace/deep.json").await;
    assert_eq!(deep_input.exit_code, 2);
    assert!(deep_input.stderr.contains("JSON nesting exceeds"));

    let deep_argjson = sandbox
        .exec(&format!("jq -n --argjson x '{}' '$x'", deep_json))
        .await;
    assert_eq!(deep_argjson.exit_code, 2);
    assert!(deep_argjson.stderr.contains("JSON nesting exceeds"));
}

fn shell_single_quote(input: &str) -> String {
    input.replace('\'', "'\\''")
}

#[test]
fn reserved_shell_builtins_cannot_be_shadowed() {
    for name in ["cd", "export", "unset"] {
        let result = std::panic::catch_unwind(|| {
            Sandbox::builder().command(name, |_ctx| async { CommandResult::success() })
        });
        assert!(result.is_err(), "{name} should be reserved");
    }
}

#[tokio::test]
async fn builtin_golden_fixture_matches_gnu_verified_shapes() {
    for case in parse_golden_fixture(include_str!("fixtures/sandbox_builtins_golden.txt")) {
        let sandbox = Sandbox::builder().build();
        let result = sandbox.exec(&case.command).await;
        assert_eq!(
            result.exit_code, case.exit_code,
            "exit mismatch in {}",
            case.name
        );
        assert_eq!(
            result.stdout, case.stdout,
            "stdout mismatch in {}",
            case.name
        );
        assert_eq!(
            result.stderr, case.stderr,
            "stderr mismatch in {}",
            case.name
        );
    }
}

#[tokio::test]
async fn bin_is_synthesized_and_read_only() {
    // `/bin` is registry-backed, not stored in the raw VFS, but shell-visible
    // probes should behave like normal files and reject writes.
    let sandbox = Sandbox::builder().build();

    let listing = sandbox.exec("ls /bin").await;
    assert_eq!(listing.exit_code, 0);
    assert!(listing.stdout.lines().any(|line| line == "cat"));

    assert_eq!(sandbox.exec("stat /bin/cat").await.exit_code, 0);
    let denied = sandbox.exec("echo x > /bin/cat").await;
    assert_ne!(denied.exit_code, 0);
    assert!(denied.stderr.contains("Permission denied"));

    assert_eq!(sandbox.exec("ls /").await.stdout, "bin\nworkspace\n");
}

#[tokio::test]
async fn multiple_mounts_are_listed_routed_and_cross_copied() {
    let sandbox = Sandbox::builder()
        .clear_mounts()
        .mount("input", InMemoryVfs::default())
        .mount("output", InMemoryVfs::default())
        .cwd("/input")
        .build();

    assert_eq!(sandbox.exec("ls /").await.stdout, "bin\ninput\noutput\n");
    assert_eq!(
        sandbox
            .exec("echo mounted > /input/source; cp /input/source /output/copied")
            .await
            .exit_code,
        0
    );
    assert_eq!(sandbox.exec("cat /output/copied").await.stdout, "mounted\n");

    let rename = sandbox.exec("mv /input/source /output/moved").await;
    assert_eq!(rename.exit_code, 1);
    assert!(rename.stderr.contains("Invalid cross-device link"));
}

#[tokio::test]
async fn file_basenames_are_used_for_ls_cp_and_mv_directory_targets() {
    // File-display and directory-target naming both flow through basename,
    // including paths with trailing slashes after normalization.
    let sandbox = Sandbox::builder().build();

    assert_eq!(
        sandbox
            .exec("mkdir /workspace/dir; touch /workspace/leaf")
            .await
            .exit_code,
        0
    );
    assert_eq!(sandbox.exec("ls /workspace/leaf///").await.stdout, "leaf\n");
    assert_eq!(
        sandbox
            .exec("cp /workspace/leaf/// /workspace/dir")
            .await
            .exit_code,
        0
    );
    assert_eq!(
        sandbox
            .exec("mv /workspace/dir/leaf/// /workspace/dir/moved")
            .await
            .exit_code,
        0
    );
    assert_eq!(sandbox.exec("ls /workspace/dir").await.stdout, "moved\n");
}

#[tokio::test]
async fn limits_truncate_output_and_surface_vfs_quota_errors() {
    // Verifies sandbox-level output capping and that ENOSPC from the VFS
    // reaches stderr as an errno-shaped command failure.
    let limits = Limits::default().with_stdout_bytes(24);
    let sandbox = Sandbox::builder().limits(limits).build();
    let result = sandbox.exec("echo 123456789012345678901234567890").await;
    assert!(result.metrics.stdout_truncated);
    assert!(result.stdout.contains("output truncated"));

    let tiny = Sandbox::builder()
        .mount(
            "workspace",
            InMemoryVfs::new(VfsQuota {
                max_bytes: 3,
                max_files: 4,
                max_file_size: 3,
            }),
        )
        .build();
    let quota = tiny.exec("echo abcdef > /workspace/file").await;
    assert_ne!(quota.exit_code, 0);
    assert!(quota.stderr.contains("No space left on device"));
}

#[tokio::test]
async fn limits_stats_and_metrics_are_reported() {
    let limited = Sandbox::builder()
        .limits(Limits::default().with_max_commands(1))
        .build();
    let limit = limited.exec("true; true").await;
    assert_eq!(limit.exit_code, 125);
    assert!(limit.stderr.contains("maximum command count exceeded"));

    let sandbox = Sandbox::builder().build();
    let result = sandbox.exec("echo one; echo two").await;
    assert_eq!(result.exit_code, 0);
    assert!(result.metrics.wall_time > Duration::ZERO);
    assert_eq!(result.metrics.commands.len(), 2);
    assert!(
        result
            .metrics
            .commands
            .iter()
            .all(|timing| !timing.name.is_empty())
    );
    assert_eq!(sandbox.stats().commands_run, 2);
    assert!(sandbox.stats().vfs.is_some());
}

#[tokio::test]
async fn redirects_follow_bash_fd_order_and_preflight_timing() {
    let sandbox = Sandbox::builder()
        .command("both", |mut ctx| async move {
            ctx.stdout.write_all(b"out\n").await.expect("write stdout");
            ctx.stderr.write_all(b"err\n").await.expect("write stderr");
            CommandResult::success()
        })
        .build();

    let split = sandbox.exec("both 2>&1 > /workspace/out").await;
    assert_eq!(split.exit_code, 0);
    assert_eq!(split.stdout, "err\n");
    assert_eq!(sandbox.exec("cat /workspace/out").await.stdout, "out\n");

    let joined = sandbox.exec("both > /workspace/joined 2>&1").await;
    assert_eq!(joined.exit_code, 0);
    assert_eq!(joined.stdout, "");
    assert_eq!(
        sandbox.exec("cat /workspace/joined").await.stdout,
        "out\nerr\n"
    );

    assert_eq!(sandbox.exec("both 2> /workspace/err").await.exit_code, 0);
    assert_eq!(sandbox.exec("both 2>> /workspace/err").await.exit_code, 0);
    assert_eq!(
        sandbox.exec("cat /workspace/err").await.stdout,
        "err\nerr\n"
    );

    let unsupported_fd = sandbox.exec("both 3> /workspace/bad").await;
    assert_eq!(unsupported_fd.exit_code, 1);
    assert!(unsupported_fd.stderr.contains("Invalid argument"));

    let missing_input = sandbox
        .exec("echo ran > /workspace/preflight < /workspace/missing")
        .await;
    assert_eq!(missing_input.exit_code, 1);
    assert!(missing_input.stderr.contains("No such file or directory"));
    assert_eq!(sandbox.exec("cat /workspace/preflight").await.stdout, "");
}

#[tokio::test]
async fn redirect_setup_failures_close_opened_handles() {
    // A later redirect failure must clean up earlier input handles and output sinks.
    let input_vfs = Arc::new(TrackingVfs::default());
    input_vfs.write_seed("/input", b"hello\n");
    let input_sandbox = Sandbox::builder()
        .mount_arc("workspace", input_vfs.clone())
        .build();

    let input_failure = input_sandbox
        .exec("cat < /workspace/input > /workspace/missing/out")
        .await;
    assert_ne!(input_failure.exit_code, 0);
    assert_eq!(input_vfs.live_handles(), 0);

    let output_vfs = Arc::new(TrackingVfs::default());
    output_vfs.fail_open_for("/stderr");
    let output_sandbox = Sandbox::builder()
        .mount_arc("workspace", output_vfs.clone())
        .command("both", |mut ctx| async move {
            ctx.stdout.write_all(b"out\n").await.expect("write stdout");
            ctx.stderr.write_all(b"err\n").await.expect("write stderr");
            CommandResult::success()
        })
        .build();

    let output_failure = output_sandbox
        .exec("both > /workspace/stdout 2> /workspace/stderr")
        .await;
    assert_ne!(output_failure.exit_code, 0);
    assert_eq!(output_vfs.live_handles(), 0);
}

#[tokio::test]
async fn shell_field_splitting_redirect_expansion_and_env_persist() {
    // This test intentionally enables legacy session persistence to verify
    // values stored by one exec are available to the next exec.
    let sandbox = Sandbox::builder().persist_session(true).build();

    assert_eq!(sandbox.exec("X=' '").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo \"1\"$X\"2\"").await.stdout, "1 2\n");

    assert_eq!(sandbox.exec("OUT=/workspace/var-target").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo redirected > $OUT").await.exit_code, 0);
    assert_eq!(
        sandbox.exec("cat /workspace/var-target").await.stdout,
        "redirected\n"
    );

    assert_eq!(sandbox.exec("export KEEP=1").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo $KEEP").await.stdout, "1\n");
    assert!(
        sandbox
            .exec("export")
            .await
            .stdout
            .contains("declare -x KEEP=\"1\"")
    );
    assert_eq!(sandbox.exec("unset KEEP").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo x$KEEP").await.stdout, "x\n");
}

#[tokio::test]
async fn cd_updates_session_pwd_and_uses_home() {
    // Persistent mode keeps cwd/PWD updates between exec calls.
    let sandbox = Sandbox::builder()
        .env("HOME", "/workspace/home")
        .persist_session(true)
        .build();

    assert_eq!(
        sandbox
            .exec("mkdir -p /workspace/home /workspace/tmp")
            .await
            .exit_code,
        0
    );
    assert_eq!(sandbox.exec("cd /workspace/tmp").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo $PWD").await.stdout, "/workspace/tmp\n");
    assert_eq!(sandbox.exec("cd").await.exit_code, 0);
    assert_eq!(
        sandbox.exec("pwd; echo $PWD").await.stdout,
        "/workspace/home\n/workspace/home\n"
    );

    let no_home = Sandbox::builder().build();
    let result = no_home.exec("cd").await;
    assert_eq!(result.exit_code, 1);
    assert_eq!(result.stderr, "cd: HOME not set\n");

    let after_failed_cd = sandbox.exec("cd /missing; pwd; echo $PWD").await;
    assert_eq!(after_failed_cd.exit_code, 0);
    assert_eq!(after_failed_cd.stdout, "/workspace/home\n/workspace/home\n");
}

#[tokio::test]
async fn default_execs_discard_session_mutations_but_keep_vfs_changes() {
    // Default sandboxes isolate cwd/env/status per exec, while VFS writes remain
    // shared so files created by one exec are visible to later execs.
    let sandbox = Sandbox::builder().build();

    assert_eq!(sandbox.exec("mkdir /workspace/work").await.exit_code, 0);
    assert_eq!(sandbox.exec("cd /workspace/work").await.exit_code, 0);
    assert_eq!(
        sandbox.exec("pwd; echo $PWD").await.stdout,
        "/workspace\n/workspace\n"
    );

    assert_eq!(sandbox.exec("export FOO=bar").await.exit_code, 0);
    assert_eq!(sandbox.exec("FOO=baz").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo x$FOO").await.stdout, "x\n");

    assert_eq!(sandbox.exec("false").await.exit_code, 1);
    assert_eq!(sandbox.exec("echo status=$?").await.stdout, "status=0\n");

    assert_eq!(
        sandbox
            .exec("echo persisted > /workspace/file")
            .await
            .exit_code,
        0
    );
    assert_eq!(
        sandbox.exec("cat /workspace/file").await.stdout,
        "persisted\n"
    );
}

#[tokio::test]
async fn persist_session_opt_in_keeps_cwd_env_and_status() {
    // Opt-in persistence restores the pre-0.3 session behavior for callers that
    // want one logical shell across multiple exec calls.
    let sandbox = Sandbox::builder().persist_session(true).build();

    assert_eq!(
        sandbox
            .exec("mkdir /workspace/work && cd /workspace/work")
            .await
            .exit_code,
        0
    );
    assert_eq!(sandbox.exec("pwd").await.stdout, "/workspace/work\n");
    assert_eq!(sandbox.exec("export FOO=bar").await.exit_code, 0);
    assert_eq!(sandbox.exec("echo $FOO").await.stdout, "bar\n");
    assert_eq!(sandbox.exec("false").await.exit_code, 1);
    assert_eq!(sandbox.exec("echo status=$?").await.stdout, "status=1\n");
}

#[tokio::test]
async fn wall_clock_timeout_exits_124() {
    // Custom commands participate in the exec-wide timeout budget.
    let limits = Limits::default().with_wall_time(Duration::from_millis(25));
    let sandbox = Sandbox::builder()
        .limits(limits)
        .command("nap", |_ctx| async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            CommandResult::success()
        })
        .build();

    let result = sandbox.exec("nap").await;
    assert_eq!(result.exit_code, 124);
}

#[tokio::test(flavor = "current_thread")]
async fn slow_vfs_dispatch_uses_blocking_threads() {
    // On a current-thread runtime, inline sleeping VFS calls would serialize
    // concurrent execs; spawn_blocking lets both touch operations overlap.
    let vfs = Arc::new(SleepingVfs::new(Duration::from_millis(75)));
    let sandbox = Arc::new(Sandbox::builder().mount_arc("workspace", vfs).build());

    let start = Instant::now();
    let tasks: Vec<_> = [
        "/workspace/a",
        "/workspace/b",
        "/workspace/c",
        "/workspace/d",
    ]
    .into_iter()
    .map(|path| {
        let sandbox = Arc::clone(&sandbox);
        tokio::spawn(async move { sandbox.exec(&format!("touch {path}")).await })
    })
    .collect();
    for task in tasks {
        assert_eq!(task.await.expect("touch task").exit_code, 0);
    }

    assert!(start.elapsed() < Duration::from_millis(350));
}

#[derive(Debug)]
struct GoldenCase {
    name: String,
    command: String,
    exit_code: i32,
    stdout: String,
    stderr: String,
}

fn parse_golden_fixture(input: &str) -> Vec<GoldenCase> {
    let lines: Vec<_> = input.lines().collect();
    let mut cases = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let name = line
            .strip_prefix("CASE ")
            .unwrap_or_else(|| panic!("expected CASE, got {line}"))
            .to_owned();
        expect_line(&lines, &mut index, "COMMAND");
        let command = read_block(&lines, &mut index, "END_COMMAND");
        let exit_line = lines[index];
        index += 1;
        let exit_code = exit_line
            .strip_prefix("EXIT ")
            .unwrap_or_else(|| panic!("expected EXIT, got {exit_line}"))
            .parse()
            .expect("valid exit code");
        expect_line(&lines, &mut index, "STDOUT");
        let stdout = read_block(&lines, &mut index, "END_STDOUT");
        expect_line(&lines, &mut index, "STDERR");
        let stderr = read_block(&lines, &mut index, "END_STDERR");
        expect_line(&lines, &mut index, "END");
        cases.push(GoldenCase {
            name,
            command,
            exit_code,
            stdout,
            stderr,
        });
    }
    cases
}

fn expect_line(lines: &[&str], index: &mut usize, expected: &str) {
    let actual = lines
        .get(*index)
        .unwrap_or_else(|| panic!("expected {expected}, got eof"));
    assert_eq!(*actual, expected);
    *index += 1;
}

fn read_block(lines: &[&str], index: &mut usize, terminator: &str) -> String {
    let mut out = String::new();
    while let Some(line) = lines.get(*index) {
        *index += 1;
        if *line == terminator {
            return out;
        }
        out.push_str(line);
        out.push('\n');
    }
    panic!("unterminated block {terminator}");
}

#[derive(Debug, Default)]
struct TrackingVfs {
    inner: InMemoryVfs,
    live_handles: Mutex<BTreeSet<FileHandle>>,
    opens_by_path: Mutex<BTreeMap<String, usize>>,
    fail_open_path: Mutex<Option<String>>,
}

impl TrackingVfs {
    fn write_seed(&self, path: &str, data: &[u8]) {
        let handle = self
            .inner
            .open(path, OpenMode::write_only().create_new())
            .expect("create seed file");
        self.inner
            .write_at(handle, 0, data)
            .expect("write seed file");
        self.inner.close(handle).expect("close seed file");
    }

    fn fail_open_for(&self, path: &str) {
        *self
            .fail_open_path
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(path.to_owned());
    }

    fn live_handles(&self) -> usize {
        self.live_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl Vfs for TrackingVfs {
    fn stat(&self, path: &str) -> VfsResult<Metadata> {
        self.inner.stat(path)
    }

    fn readdir(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        self.inner.readdir(path)
    }

    fn mkdir(&self, path: &str) -> VfsResult<()> {
        self.inner.mkdir(path)
    }

    fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        self.inner.rename(from, to)
    }

    fn unlink(&self, path: &str) -> VfsResult<()> {
        self.inner.unlink(path)
    }

    fn rmdir(&self, path: &str) -> VfsResult<()> {
        self.inner.rmdir(path)
    }

    fn open(&self, path: &str, mode: OpenMode) -> VfsResult<FileHandle> {
        {
            let mut opens = self
                .opens_by_path
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let count = opens.entry(path.to_owned()).or_default();
            *count += 1;
        };
        let fail_path = self
            .fail_open_path
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if fail_path.as_deref() == Some(path) {
            return Err(tinysandbox::vfs::VfsError::new(
                tinysandbox::vfs::Errno::EACCES,
            ));
        }

        let handle = self.inner.open(path, mode)?;
        self.live_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(handle);
        Ok(handle)
    }

    fn read_at(&self, handle: FileHandle, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        self.inner.read_at(handle, offset, buf)
    }

    fn write_at(&self, handle: FileHandle, offset: u64, data: &[u8]) -> VfsResult<usize> {
        self.inner.write_at(handle, offset, data)
    }

    fn truncate(&self, handle: FileHandle, len: u64) -> VfsResult<()> {
        self.inner.truncate(handle, len)
    }

    fn close(&self, handle: FileHandle) -> VfsResult<()> {
        let result = self.inner.close(handle);
        if result.is_ok() {
            self.live_handles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&handle);
        }
        result
    }

    fn stats(&self) -> Option<VfsResult<tinysandbox::vfs::VfsStats>> {
        Some(self.inner.stats())
    }
}

#[derive(Debug)]
struct SleepingVfs {
    inner: InMemoryVfs,
    delay: Duration,
}

impl SleepingVfs {
    fn new(delay: Duration) -> Self {
        Self {
            inner: InMemoryVfs::default(),
            delay,
        }
    }

    fn sleep(&self) {
        std::thread::sleep(self.delay);
    }
}

impl Vfs for SleepingVfs {
    fn stat(&self, path: &str) -> VfsResult<Metadata> {
        self.sleep();
        self.inner.stat(path)
    }

    fn readdir(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        self.sleep();
        self.inner.readdir(path)
    }

    fn mkdir(&self, path: &str) -> VfsResult<()> {
        self.sleep();
        self.inner.mkdir(path)
    }

    fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        self.sleep();
        self.inner.rename(from, to)
    }

    fn unlink(&self, path: &str) -> VfsResult<()> {
        self.sleep();
        self.inner.unlink(path)
    }

    fn rmdir(&self, path: &str) -> VfsResult<()> {
        self.sleep();
        self.inner.rmdir(path)
    }

    fn open(&self, path: &str, mode: OpenMode) -> VfsResult<FileHandle> {
        self.sleep();
        self.inner.open(path, mode)
    }

    fn read_at(&self, handle: FileHandle, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        self.sleep();
        self.inner.read_at(handle, offset, buf)
    }

    fn write_at(&self, handle: FileHandle, offset: u64, data: &[u8]) -> VfsResult<usize> {
        self.sleep();
        self.inner.write_at(handle, offset, data)
    }

    fn truncate(&self, handle: FileHandle, len: u64) -> VfsResult<()> {
        self.sleep();
        self.inner.truncate(handle, len)
    }

    fn close(&self, handle: FileHandle) -> VfsResult<()> {
        self.sleep();
        self.inner.close(handle)
    }

    fn stats(&self) -> Option<VfsResult<tinysandbox::vfs::VfsStats>> {
        Some(self.inner.stats())
    }
}

#[tokio::test]
async fn builtins_support_end_of_options_marker_for_dash_operands() {
    let sandbox = Sandbox::builder().build();

    assert_eq!(sandbox.exec("mkdir -- -dir").await.exit_code, 0);
    assert_eq!(sandbox.exec("touch -- -file").await.exit_code, 0);
    assert_eq!(sandbox.exec("ls -- -file").await.stdout, "-file\n");
    assert_eq!(sandbox.exec("stat -- -file").await.exit_code, 0);

    sandbox
        .fs()
        .write_file("/workspace/-file", b"-alpha\n-beta\n-alpha\n", false)
        .await
        .expect("write -file");

    assert_eq!(
        sandbox.exec("cat -- -file").await.stdout,
        "-alpha\n-beta\n-alpha\n"
    );
    assert_eq!(sandbox.exec("grep -- -beta -file").await.stdout, "-beta\n");
    assert_eq!(
        sandbox.exec("sort -- -file").await.stdout,
        "-alpha\n-alpha\n-beta\n"
    );
    assert_eq!(
        sandbox.exec("sort -- -file | uniq --").await.stdout,
        "-alpha\n-beta\n"
    );
    assert_eq!(
        sandbox.exec("uniq -- -file").await.stdout,
        "-alpha\n-beta\n-alpha\n"
    );
    assert_eq!(
        sandbox.exec("wc -l -- -file").await.stdout.trim(),
        "3 -file"
    );
    assert_eq!(sandbox.exec("head -n 1 -- -file").await.stdout, "-alpha\n");
    assert_eq!(sandbox.exec("tail -n 1 -- -file").await.stdout, "-alpha\n");
    assert_eq!(
        sandbox.exec("sed -- 's/-alpha/ok/' -file").await.stdout,
        "ok\n-beta\nok\n"
    );
    assert_eq!(sandbox.exec("pwd --").await.stdout, "/workspace\n");

    assert_eq!(sandbox.exec("cp -- -file -copy").await.exit_code, 0);
    assert_eq!(sandbox.exec("mv -- -copy -moved").await.exit_code, 0);
    assert_eq!(
        sandbox.exec("cat -- -moved").await.stdout,
        "-alpha\n-beta\n-alpha\n"
    );
    assert_eq!(sandbox.exec("rm -- -file -moved").await.exit_code, 0);
    assert_eq!(sandbox.exec("rm -r -- -dir").await.exit_code, 0);
    assert_eq!(sandbox.exec("ls").await.stdout, "");

    // Long options before `--` fail cleanly with the full option name.
    let bad = sandbox.exec("cat --unknown").await;
    assert_eq!(bad.exit_code, 1);
    assert!(bad.stderr.contains("unsupported option '--unknown'"));
}

#[tokio::test]
async fn head_and_tail_continue_after_missing_files_matching_gnu() {
    let sandbox = Sandbox::builder().build();
    sandbox
        .fs()
        .write_file("/workspace/a", b"a1\na2\n", false)
        .await
        .expect("write a");
    sandbox
        .fs()
        .write_file("/workspace/b", b"b1\nb2\n", false)
        .await
        .expect("write b");

    // Missing first file: no spurious blank line before first printed header.
    let head_first_missing = sandbox
        .exec("head -n 1 /workspace/missing /workspace/a")
        .await;
    assert_eq!(head_first_missing.exit_code, 1);
    assert_eq!(head_first_missing.stdout, "==> /workspace/a <==\na1\n");
    assert!(head_first_missing.stderr.contains("/workspace/missing"));

    let tail_first_missing = sandbox
        .exec("tail -n 1 /workspace/missing /workspace/a")
        .await;
    assert_eq!(tail_first_missing.exit_code, 1);
    assert_eq!(tail_first_missing.stdout, "==> /workspace/a <==\na2\n");
    assert!(tail_first_missing.stderr.contains("/workspace/missing"));

    // Missing middle file: separator appears between printed files.
    let head_middle_missing = sandbox
        .exec("head -n 1 /workspace/a /workspace/missing /workspace/b")
        .await;
    assert_eq!(head_middle_missing.exit_code, 1);
    assert_eq!(
        head_middle_missing.stdout,
        "==> /workspace/a <==\na1\n\n==> /workspace/b <==\nb1\n"
    );
    assert!(head_middle_missing.stderr.contains("/workspace/missing"));

    let tail_middle_missing = sandbox
        .exec("tail -n 1 /workspace/a /workspace/missing /workspace/b")
        .await;
    assert_eq!(tail_middle_missing.exit_code, 1);
    assert_eq!(
        tail_middle_missing.stdout,
        "==> /workspace/a <==\na2\n\n==> /workspace/b <==\nb2\n"
    );
    assert!(tail_middle_missing.stderr.contains("/workspace/missing"));
}

#[tokio::test]
async fn grep_uniq_and_sort_numeric_match_gnu_edge_cases() {
    let sandbox = Sandbox::builder().build();

    // CRLF preservation in grep and uniq matches GNU byte-for-byte.
    sandbox
        .fs()
        .write_file("/workspace/crlf", b"foo\r\nfoo\nbar\r\n", false)
        .await
        .expect("write crlf");
    let grep_match = sandbox.exec("grep foo /workspace/crlf").await;
    assert_eq!(grep_match.exit_code, 0);
    assert_eq!(grep_match.stdout, "foo\r\nfoo\n");

    let grep_anchor = sandbox.exec("grep '^bar$' /workspace/crlf").await;
    assert_eq!(grep_anchor.exit_code, 1, "CR before LF is part of the line");
    assert_eq!(grep_anchor.stdout, "");

    let uniq_crlf = sandbox.exec("uniq -c /workspace/crlf").await;
    assert_eq!(uniq_crlf.exit_code, 0);
    assert_eq!(
        uniq_crlf.stdout,
        "      1 foo\r\n      1 foo\n      1 bar\r\n"
    );

    // Leading-dot decimals and signs in sort -n match LC_ALL=C GNU sort -n.
    sandbox
        .fs()
        .write_file("/workspace/nums", b"1\n.5\n0\n-0\n+2\n-.5\n-1\n.\n", false)
        .await
        .expect("write nums");
    let sorted = sandbox.exec("sort -n /workspace/nums").await;
    assert_eq!(sorted.exit_code, 0);
    assert_eq!(sorted.stdout, "-1\n-.5\n+2\n-0\n.\n0\n.5\n1\n");

    #[cfg(target_os = "linux")]
    if std::path::Path::new("/usr/bin/sort").exists() {
        let mut child = std::process::Command::new("/usr/bin/sort")
            .arg("-n")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn GNU sort");
        use std::io::Write as _;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"1\n.5\n0\n-0\n+2\n-.5\n-1\n.\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(sorted.stdout.as_bytes(), output.stdout.as_slice());
    }
}

#[tokio::test]
async fn bin_read_file_and_open_report_consistent_errors() {
    use tinysandbox::vfs::Errno;
    // Also registers a custom command named `bin` to catch strip_prefix vs
    // trim_start_matches("/bin/") bugs on `/bin/bin`.
    let sandbox = Sandbox::builder()
        .command("bin", |_| async { CommandResult::success() })
        .build();
    let fs = sandbox.fs();

    assert_eq!(
        fs.read_file("/bin").await.expect_err("read /bin").errno(),
        Errno::EISDIR
    );
    assert_eq!(
        fs.open("/bin", OpenMode::read_only())
            .await
            .expect_err("open /bin")
            .errno(),
        Errno::EISDIR
    );

    for existing in ["/bin/cat", "/bin/bin"] {
        assert_eq!(
            fs.read_file(existing).await.expect_err(existing).errno(),
            Errno::EACCES
        );
        assert_eq!(
            fs.open(existing, OpenMode::read_only())
                .await
                .expect_err(existing)
                .errno(),
            Errno::EACCES
        );
    }

    for missing in ["/bin/missing", "/bin/cat/extra"] {
        assert_eq!(
            fs.read_file(missing).await.expect_err(missing).errno(),
            Errno::ENOENT
        );
        assert_eq!(
            fs.open(missing, OpenMode::read_only())
                .await
                .expect_err(missing)
                .errno(),
            Errno::ENOENT
        );
    }
}
