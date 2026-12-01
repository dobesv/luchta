//! Regression tests for dobesv/luchta#1195: exact-key `stat` probes must not
//! make rclone list the parent prefix on a miss.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;

use super::tests::should_run_rclone_test;
use super::{stat_params, RcloneRcd};

const BUCKET: &str = "cache-bucket";
const PREFIX: &str = "blobs";
const EXISTING_FILE: &str = "present.tar.zst";
const MISSING_FILE: &str = "missing.tar.zst";
const EXISTING_BODY_LEN: usize = 5;

#[test]
fn stat_params_request_files_only() {
    assert_eq!(
        stat_params("remote:bucket/blobs", "abc.tar.zst"),
        json!({
            "fs": "remote:bucket/blobs",
            "remote": "abc.tar.zst",
            "opt": { "filesOnly": true },
        })
    );
}

#[test]
fn stat_on_s3_heads_exact_key_without_listing_prefix() {
    if !should_run_rclone_test() {
        eprintln!(
            "skipping rclone S3 stat test; rclone not on PATH or LUCHTA_TEST_RCLONE disabled"
        );
        return;
    }

    let server_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let s3 = FakeS3::start(&server_runtime);
    let timeout = Duration::from_secs(10);
    let rclone = RcloneRcd::new(timeout).unwrap();
    let fs = s3.fs();

    let hit = rclone
        .stat(&fs, EXISTING_FILE, timeout)
        .unwrap()
        .expect("existing key should stat as Some");
    assert_eq!(hit.path, EXISTING_FILE);
    assert_eq!(hit.size, EXISTING_BODY_LEN as i64);
    assert!(!hit.is_dir);

    let miss = rclone.stat(&fs, MISSING_FILE, timeout).unwrap();
    assert!(miss.is_none(), "missing key should stat as None: {miss:?}");

    let requests = s3.requests();
    let missing_head = format!("HEAD /{BUCKET}/{PREFIX}/{MISSING_FILE}");
    assert!(
        requests.iter().any(|line| line.starts_with(&missing_head)),
        "expected a HEAD for the missing key; requests: {requests:#?}"
    );
    // stat only ever needs HEAD. Any GET here is a ListObjects call on the
    // prefix (`?list-type=2` or the v1 equivalent).
    let lists: Vec<&String> = requests
        .iter()
        .filter(|line| !line.starts_with("HEAD "))
        .collect();
    assert!(
        lists.is_empty(),
        "stat must not list the prefix; list requests: {lists:#?}"
    );
}

/// Just enough of S3 for rclone's exact-key lookups: HEAD on the one existing
/// object returns 200, other HEADs return 404, and GETs (listings) return an
/// empty `ListBucketResult`. Every request line is recorded.
struct FakeS3 {
    endpoint: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeS3 {
    fn start(runtime: &Runtime) -> Self {
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&log)));
            }
        });
        Self { endpoint, requests }
    }

    /// Connection-string remote, so the test needs no rclone config file or
    /// process env changes. The endpoint is quoted because it contains `:`.
    fn fs(&self) -> String {
        format!(
            ":s3,provider=Other,env_auth=false,access_key_id=test,secret_access_key=test,\
             region=us-east-1,force_path_style=true,endpoint='{}':{BUCKET}/{PREFIX}",
            self.endpoint
        )
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn serve(mut stream: TcpStream, log: Arc<Mutex<Vec<String>>>) {
    let Some(request_line) = read_request_line(&mut stream).await else {
        return;
    };
    log.lock().unwrap().push(request_line.clone());
    let _ = stream
        .write_all(fake_s3_response(&request_line).as_bytes())
        .await;
    let _ = stream.shutdown().await;
}

async fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .map(str::to_string)
}

fn fake_s3_response(request_line: &str) -> String {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    let existing_path = format!("/{BUCKET}/{PREFIX}/{EXISTING_FILE}");
    match method {
        "HEAD" if path == existing_path => format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {EXISTING_BODY_LEN}\r\n\
             Content-Type: application/octet-stream\r\n\
             Last-Modified: Wed, 01 Jan 2025 00:00:00 GMT\r\n\
             ETag: \"5d41402abc4b2a76b9719d911017c592\"\r\nConnection: close\r\n\r\n"
        ),
        "GET" => {
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <Name>{BUCKET}</Name><KeyCount>0</KeyCount><MaxKeys>1000</MaxKeys>\
                 <IsTruncated>false</IsTruncated></ListBucketResult>"
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
    }
}
