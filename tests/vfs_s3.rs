#![cfg(feature = "s3")]

use std::env;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::primitives::ByteStream;
use tinysandbox::sandbox::Sandbox;
use tinysandbox::vfs::{AsyncVfs, Errno, FileType, OpenMode, S3Vfs, S3VfsConfig, VfsContext};

const ALPHA: &[u8] = b"alpha\n";
const NESTED: &[u8] = b"nested needle\nanother line\n";

struct TestConfig {
    endpoint: String,
    region: String,
    access_key: String,
    secret_key: String,
    bucket: String,
    prefix: String,
}

impl TestConfig {
    fn from_env() -> Self {
        let endpoint = required_env("TINYSANDBOX_S3_TEST_ENDPOINT");
        assert_loopback_endpoint(&endpoint);
        Self {
            endpoint,
            region: required_env("TINYSANDBOX_S3_TEST_REGION"),
            access_key: required_env("TINYSANDBOX_S3_TEST_ACCESS_KEY"),
            secret_key: required_env("TINYSANDBOX_S3_TEST_SECRET_KEY"),
            bucket: required_env("TINYSANDBOX_S3_TEST_BUCKET"),
            prefix: required_env("TINYSANDBOX_S3_TEST_PREFIX"),
        }
    }

    fn client(&self) -> Client {
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(self.region.clone()))
            .credentials_provider(Credentials::new(
                self.access_key.clone(),
                self.secret_key.clone(),
                None,
                None,
                "tinysandbox-s3-compat-test",
            ))
            .endpoint_url(self.endpoint.clone())
            .force_path_style(true)
            .build();
        Client::from_conf(config)
    }

    fn key(&self, relative: &str) -> String {
        format!("{}/{relative}", self.prefix.trim_matches('/'))
    }
}

fn required_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} must be set by scripts/test-s3-compat.sh"))
}

fn assert_loopback_endpoint(endpoint: &str) {
    assert!(
        is_allowed_loopback_endpoint(endpoint),
        "S3 compatibility endpoint must be exactly http://127.0.0.1:<port> or http://localhost:<port>"
    );
}

fn is_allowed_loopback_endpoint(endpoint: &str) -> bool {
    let Some(authority) = endpoint.strip_prefix("http://") else {
        return false;
    };
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    matches!(host, "127.0.0.1" | "localhost")
        && !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

async fn put(client: &Client, bucket: &str, key: String, data: &[u8]) {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(data.to_vec()))
        .send()
        .await
        .expect("seed local S3 object");
}

fn structured_object() -> Vec<u8> {
    let mut data = b"first record\n".to_vec();
    for index in 0..4096 {
        data.extend_from_slice(format!("record-{index:04} needle payload\n").as_bytes());
    }
    data
}

async fn seed_fixture(config: &TestConfig, client: &Client, large: &[u8]) {
    client
        .create_bucket()
        .bucket(&config.bucket)
        .send()
        .await
        .expect("create unique local S3 bucket");

    for (relative, data) in [
        ("alpha.txt", ALPHA),
        ("nested/data.txt", NESTED),
        ("empty-marker/", b""),
    ] {
        put(client, &config.bucket, config.key(relative), data).await;
    }
    put(client, &config.bucket, config.key("large.txt"), large).await;

    let root = config.prefix.trim_matches('/');
    let (parent, leaf) = root.rsplit_once('/').unwrap_or(("", root));
    let sibling = if parent.is_empty() {
        format!("{leaf}-secret.txt")
    } else {
        format!("{parent}/{leaf}-secret.txt")
    };
    put(client, &config.bucket, sibling, b"must remain invisible\n").await;
}

fn assert_errno<T: std::fmt::Debug>(result: Result<T, tinysandbox::vfs::VfsError>, errno: Errno) {
    assert_eq!(result.expect_err("operation must fail").errno(), errno);
}

async fn write_file(
    vfs: &S3Vfs,
    path: &str,
    data: &[u8],
) -> Result<(), tinysandbox::vfs::VfsError> {
    let ctx = VfsContext::unscoped();
    let handle = vfs
        .open(path, OpenMode::write_only().create().truncate(), &ctx)
        .await?;
    let mut written = 0;
    let result = loop {
        if written >= data.len() {
            break Ok(());
        }
        match vfs
            .write_at(handle, written as u64, data[written..].to_vec(), &ctx)
            .await
        {
            Ok(count) => written += count,
            Err(err) => break Err(err),
        }
    };
    result.and(vfs.close(handle, &ctx).await)
}

async fn read_file(vfs: &S3Vfs, path: &str) -> Result<Vec<u8>, tinysandbox::vfs::VfsError> {
    let ctx = VfsContext::unscoped();
    let handle = vfs.open(path, OpenMode::read_only(), &ctx).await?;
    let mut out = Vec::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        match vfs.read_at(handle, out.len() as u64, buf, &ctx).await {
            Ok((_, 0)) => break,
            Ok((returned, count)) => {
                out.extend_from_slice(&returned[..count]);
                buf = returned;
            }
            Err(err) => {
                vfs.close(handle, &ctx).await?;
                return Err(err);
            }
        }
    }
    vfs.close(handle, &ctx).await?;
    Ok(out)
}

#[test]
fn compatibility_endpoint_guard_is_strictly_loopback_only() {
    for endpoint in ["http://127.0.0.1:9000", "http://localhost:1"] {
        assert!(is_allowed_loopback_endpoint(endpoint), "{endpoint}");
    }
    for endpoint in [
        "https://127.0.0.1:9000",
        "http://127.0.0.1",
        "http://127.0.0.1:0",
        "http://127.0.0.1:9000/path",
        "http://localhost:+80",
        "http://localhost.evil:9000",
        "http://s3.amazonaws.com:80",
    ] {
        assert!(!is_allowed_loopback_endpoint(endpoint), "{endpoint}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires scripts/test-s3-compat.sh and its loopback-only s3proxy container"]
async fn s3_compatible_adapter_vfs_and_sandbox_end_to_end() {
    let config = TestConfig::from_env();
    let client = config.client();
    let large = structured_object();
    seed_fixture(&config, &client, &large).await;

    let vfs = S3Vfs::new(client.clone(), &config.bucket, Some(&config.prefix))
        .expect("construct prefix-rooted S3 VFS");
    let ctx = VfsContext::unscoped();

    let root = vfs.stat("/", &ctx).await.expect("stat virtual root");
    assert_eq!(root.file_type, FileType::Directory);
    assert_eq!(root.len, 0);
    let entries = vfs.readdir("/", &ctx).await.expect("list virtual root");
    let actual = entries
        .iter()
        .map(|entry| {
            (
                entry.name.as_str(),
                entry.metadata.file_type,
                entry.metadata.len,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        vec![
            ("alpha.txt", FileType::File, ALPHA.len() as u64),
            ("empty-marker", FileType::Directory, 0),
            ("large.txt", FileType::File, large.len() as u64),
            ("nested", FileType::Directory, 0),
        ]
    );

    assert_eq!(
        vfs.stat("/nested/data.txt", &ctx)
            .await
            .expect("stat nested file")
            .len,
        NESTED.len() as u64
    );
    assert_eq!(
        vfs.readdir("/nested", &ctx)
            .await
            .expect("list nested directory")
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        vec!["data.txt"]
    );
    assert!(
        vfs.readdir("/empty-marker", &ctx)
            .await
            .expect("list marker directory")
            .is_empty()
    );
    assert_errno(vfs.stat("/root-secret.txt", &ctx).await, Errno::ENOENT);
    let sibling_name = format!(
        "{}-secret.txt",
        config
            .prefix
            .trim_matches('/')
            .rsplit('/')
            .next()
            .expect("nonempty test prefix")
    );
    let traversal = format!("/../{sibling_name}");
    assert_errno(vfs.stat(&traversal, &ctx).await, Errno::ENOENT);
    assert_errno(
        vfs.open(&traversal, OpenMode::read_only(), &ctx).await,
        Errno::ENOENT,
    );
    assert!(
        vfs.readdir("/", &ctx)
            .await
            .expect("repeat root listing")
            .iter()
            .all(|entry| !entry.name.contains("secret"))
    );

    let handle = vfs
        .open("/large.txt", OpenMode::read_only(), &ctx)
        .await
        .expect("open structured object");
    let middle_offset = 65_537;
    let (middle, middle_len) = vfs
        .read_at(handle, middle_offset, vec![0; 4096], &ctx)
        .await
        .expect("middle range");
    assert_eq!(middle_len, 4096);
    assert_eq!(
        &middle[..],
        &large[middle_offset as usize..middle_offset as usize + 4096]
    );
    let tail_offset = large.len() as u64 - 7;
    let (tail, tail_len) = vfs
        .read_at(handle, tail_offset, vec![0; 64], &ctx)
        .await
        .expect("tail range");
    assert_eq!(tail_len, 7);
    assert_eq!(&tail[..7], &large[large.len() - 7..]);
    let (_, eof_len) = vfs
        .read_at(handle, large.len() as u64, vec![0; 64], &ctx)
        .await
        .expect("EOF fast path");
    assert_eq!(eof_len, 0);
    assert_errno(
        vfs.write_at(handle, 0, b"no".to_vec(), &ctx).await,
        Errno::EBADF,
    );
    assert_errno(vfs.truncate(handle, 0, &ctx).await, Errno::EINVAL);
    vfs.close(handle, &ctx)
        .await
        .expect("close structured object");
    assert_errno(
        vfs.read_at(handle, 0, vec![0; 64], &ctx).await,
        Errno::EBADF,
    );
    assert_errno(vfs.close(handle, &ctx).await, Errno::EBADF);

    // Writes: a new object lands with one put and reads back through the VFS.
    write_file(&vfs, "/created.txt", b"created payload\n")
        .await
        .expect("create object");
    assert_eq!(
        read_file(&vfs, "/created.txt")
            .await
            .expect("read created object"),
        b"created payload\n"
    );
    assert_eq!(
        vfs.stat("/created.txt", &ctx)
            .await
            .expect("stat created object")
            .len,
        16
    );

    // Exclusive creation is enforced when the object lands.
    assert_errno(
        vfs.open("/created.txt", OpenMode::write_only().create_new(), &ctx)
            .await,
        Errno::EEXIST,
    );

    // Editing reads, modifies, and writes back the whole object.
    let edit = vfs
        .open("/created.txt", OpenMode::read_write(), &ctx)
        .await
        .expect("open for editing");
    vfs.write_at(edit, 0, b"EDITED".to_vec(), &ctx)
        .await
        .expect("overwrite prefix");
    vfs.close(edit, &ctx).await.expect("write back edit");
    assert_eq!(
        read_file(&vfs, "/created.txt")
            .await
            .expect("read edited object"),
        b"EDITEDd payload\n"
    );

    // Appending extends the object.
    let append = vfs
        .open(
            "/created.txt",
            OpenMode::write_only().create().append(),
            &ctx,
        )
        .await
        .expect("open for append");
    vfs.write_at(append, 0, b"appended\n".to_vec(), &ctx)
        .await
        .expect("append");
    vfs.close(append, &ctx).await.expect("write back append");
    assert_eq!(
        read_file(&vfs, "/created.txt")
            .await
            .expect("read appended object"),
        b"EDITEDd payload\nappended\n"
    );

    // A touch of an existing object must not truncate it.
    let touched = vfs
        .open("/created.txt", OpenMode::write_only().create(), &ctx)
        .await
        .expect("touch existing object");
    vfs.close(touched, &ctx).await.expect("close touch");
    assert_eq!(
        read_file(&vfs, "/created.txt")
            .await
            .expect("read touched object"),
        b"EDITEDd payload\nappended\n"
    );

    // A forward-only write longer than the part size streams through a
    // multipart upload instead of staging the whole body.
    let streamed: Vec<u8> = (0..12 * 1024 * 1024)
        .map(|index| (index % 251) as u8)
        .collect();
    write_file(&vfs, "/streamed.bin", &streamed)
        .await
        .expect("stream large object");
    assert_eq!(
        vfs.stat("/streamed.bin", &ctx)
            .await
            .expect("stat streamed object")
            .len,
        streamed.len() as u64
    );
    assert_eq!(
        read_file(&vfs, "/streamed.bin")
            .await
            .expect("read streamed object"),
        streamed,
        "multipart parts reassemble in order"
    );

    // Directories are markers, and removing the last child keeps the directory.
    vfs.mkdir("/made-dir", &ctx).await.expect("mkdir");
    assert!(
        vfs.stat("/made-dir", &ctx)
            .await
            .expect("stat new directory")
            .is_dir()
    );
    assert_errno(vfs.mkdir("/made-dir", &ctx).await, Errno::EEXIST);
    write_file(&vfs, "/made-dir/child.txt", b"child\n")
        .await
        .expect("create nested object");
    assert_errno(vfs.rmdir("/made-dir", &ctx).await, Errno::ENOTEMPTY);
    vfs.unlink("/made-dir/child.txt", &ctx)
        .await
        .expect("unlink child");
    assert!(
        vfs.stat("/made-dir", &ctx)
            .await
            .expect("emptied directory survives")
            .is_dir()
    );
    assert!(
        vfs.readdir("/made-dir", &ctx)
            .await
            .expect("listing")
            .is_empty()
    );

    // Renaming moves a file, then a whole directory tree.
    write_file(&vfs, "/made-dir/moved.txt", b"moved\n")
        .await
        .expect("create for rename");
    vfs.rename("/made-dir/moved.txt", "/made-dir/renamed.txt", &ctx)
        .await
        .expect("rename file");
    assert_errno(vfs.stat("/made-dir/moved.txt", &ctx).await, Errno::ENOENT);
    assert_eq!(
        read_file(&vfs, "/made-dir/renamed.txt")
            .await
            .expect("read renamed object"),
        b"moved\n"
    );
    vfs.rename("/made-dir", "/moved-dir", &ctx)
        .await
        .expect("rename directory");
    assert_errno(vfs.stat("/made-dir", &ctx).await, Errno::ENOENT);
    assert_eq!(
        read_file(&vfs, "/moved-dir/renamed.txt")
            .await
            .expect("read moved tree"),
        b"moved\n"
    );

    // Cleanup leaves the fixture as the read assertions found it.
    vfs.unlink("/moved-dir/renamed.txt", &ctx)
        .await
        .expect("unlink moved");
    vfs.rmdir("/moved-dir", &ctx).await.expect("rmdir");
    assert_errno(vfs.stat("/moved-dir", &ctx).await, Errno::ENOENT);
    vfs.unlink("/streamed.bin", &ctx)
        .await
        .expect("unlink streamed object");
    vfs.unlink("/created.txt", &ctx)
        .await
        .expect("unlink created object");

    // A configured edit ceiling allows ranged reads on unwritten r+ handles
    // and rejects staging writes/truncates on longer objects with EFBIG.
    let capped = S3Vfs::with_config(
        config.client(),
        &config.bucket,
        Some(&config.prefix),
        S3VfsConfig {
            max_edit_bytes: 16,
            ..S3VfsConfig::default()
        },
    )
    .expect("construct edit-capped S3 VFS");
    let capped_handle = capped
        .open("/large.txt", OpenMode::read_write(), &ctx)
        .await
        .expect("open large object without staging it");
    let (prefix, n) = capped
        .read_at(capped_handle, 0, vec![0; 8], &ctx)
        .await
        .expect("unwritten r+ ranged read succeeds");
    assert_eq!(&prefix[..n], &large[..8]);
    assert_errno(
        capped.write_at(capped_handle, 0, b"x".to_vec(), &ctx).await,
        Errno::EFBIG,
    );
    capped
        .close(capped_handle, &ctx)
        .await
        .expect("close unstaged handle");
    assert_eq!(
        capped
            .stat("/large.txt", &ctx)
            .await
            .expect("large object untouched")
            .len,
        large.len() as u64
    );

    // A read-only mount refuses every mutation.
    let read_only = S3Vfs::with_config(
        config.client(),
        &config.bucket,
        Some(&config.prefix),
        S3VfsConfig::read_only(),
    )
    .expect("construct read-only S3 VFS");
    assert_errno(
        read_only
            .open("/alpha.txt", OpenMode::write_only(), &ctx)
            .await,
        Errno::EACCES,
    );
    assert_errno(
        read_only
            .open("/new", OpenMode::write_only().create(), &ctx)
            .await,
        Errno::EACCES,
    );
    assert_errno(read_only.mkdir("/new-dir", &ctx).await, Errno::EACCES);
    assert_errno(
        read_only.rename("/alpha.txt", "/renamed", &ctx).await,
        Errno::EACCES,
    );
    assert_errno(read_only.unlink("/alpha.txt", &ctx).await, Errno::EACCES);
    assert_errno(read_only.rmdir("/nested", &ctx).await, Errno::EACCES);
    assert_eq!(
        read_only
            .stat("/alpha.txt", &ctx)
            .await
            .expect("read-only mount still reads")
            .len,
        ALPHA.len() as u64
    );

    let sandbox_vfs =
        S3Vfs::new(client, &config.bucket, Some(&config.prefix)).expect("construct sandbox S3 VFS");
    let sandbox = Sandbox::builder()
        .mount_async("workspace", sandbox_vfs)
        .build();
    assert_eq!(
        sandbox
            .fs()
            .read_file("/workspace/nested/data.txt")
            .await
            .expect("Sandbox::fs read"),
        NESTED
    );
    let first_fs = sandbox.fs();
    let second_fs = sandbox.fs();
    let (first, second) = tokio::join!(
        first_fs.read_file("/workspace/alpha.txt"),
        second_fs.read_file("/workspace/nested/data.txt")
    );
    assert_eq!(first.expect("first simultaneous read"), ALPHA);
    assert_eq!(second.expect("second simultaneous read"), NESTED);

    let head = sandbox.exec("cat /workspace/large.txt | head -n 1").await;
    assert_eq!(head.exit_code, 0, "{}", head.stderr);
    assert_eq!(head.stdout, "first record\n");
    let grep = sandbox.exec("grep needle /workspace/nested/data.txt").await;
    assert_eq!(grep.exit_code, 0, "{}", grep.stderr);
    assert_eq!(grep.stdout, "nested needle\n");
    let wc = sandbox.exec("wc -c < /workspace/large.txt").await;
    assert_eq!(wc.exit_code, 0, "{}", wc.stderr);
    assert_eq!(wc.stdout.trim(), large.len().to_string());

    let redirect = sandbox.exec("echo written > /workspace/shell.txt").await;
    assert_eq!(redirect.exit_code, 0, "{}", redirect.stderr);
    assert_eq!(
        sandbox.exec("cat /workspace/shell.txt").await.stdout,
        "written\n"
    );
    let appended = sandbox.exec("echo more >> /workspace/shell.txt").await;
    assert_eq!(appended.exit_code, 0, "{}", appended.stderr);
    assert_eq!(
        sandbox.exec("cat /workspace/shell.txt").await.stdout,
        "written\nmore\n"
    );
    let removed = sandbox.exec("rm /workspace/shell.txt").await;
    assert_eq!(removed.exit_code, 0, "{}", removed.stderr);

    let read_only_sandbox = Sandbox::builder()
        .mount_async(
            "workspace",
            S3Vfs::with_config(
                config.client(),
                &config.bucket,
                Some(&config.prefix),
                S3VfsConfig::read_only(),
            )
            .expect("construct read-only sandbox S3 VFS"),
        )
        .build();
    let denied = read_only_sandbox
        .exec("echo forbidden > /workspace/new.txt")
        .await;
    assert_ne!(denied.exit_code, 0);
    assert!(
        denied.stderr.contains("Permission denied"),
        "{}",
        denied.stderr
    );
    let touch = read_only_sandbox.exec("touch /workspace/new.txt").await;
    assert_ne!(touch.exit_code, 0);
    assert!(
        touch.stderr.contains("Permission denied"),
        "{}",
        touch.stderr
    );

    #[cfg(feature = "js")]
    {
        let js = sandbox
            .exec(
                r#"js -e "const fs=require('fs'); console.log(fs.readFileSync('/workspace/alpha.txt','utf8').trim())""#,
            )
            .await;
        assert_eq!(js.exit_code, 0, "{}", js.stderr);
        assert_eq!(js.stdout, "alpha\n");
    }
}
