// Copyright 2026 opendal-contrib authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use opendal_core::Buffer;
use opendal_core::EntryMode;
use opendal_core::Error;
use opendal_core::ErrorKind;
use opendal_core::HttpBody;
use opendal_core::HttpTransport;
use opendal_core::HttpTransporter;
use opendal_core::OperationContext;
use opendal_core::Operator;
use opendal_core::OperatorRegistry;
use opendal_core::Result;
use opendal_service_git::Git;
use opendal_service_git::register_git_service;

const USERNAME: &str = "fixture-user";
const PASSWORD: &str = "fixture-password";
const LFS_OID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct GitFixture {
    temp: tempfile::TempDir,
    source: PathBuf,
}

impl GitFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let config = temp.path().join("gitconfig");
        fs::write(
            &config,
            "[user]\n\tname = OpenDAL\n\temail = opendal@example.com\n[commit]\n\tgpgsign = false\n[tag]\n\tgpgsign = false\n",
        )
        .expect("write isolated git config");

        let source = temp.path().join("source");
        fs::create_dir(&source).expect("create source repository");
        git(&source, &config, &["init", "-q", "-b", "main"]);
        fs::create_dir(source.join("dir")).expect("create fixture subdirectory");
        fs::write(source.join("hello.txt"), b"hello from fixture\n").expect("write hello.txt");
        fs::write(source.join("dir/nested.txt"), b"nested on main\n").expect("write nested.txt");
        let pointer =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{LFS_OID}\nsize 4\n");
        fs::write(source.join("model.bin"), pointer).expect("write LFS pointer");
        git(&source, &config, &["add", "."]);
        git(&source, &config, &["commit", "-q", "-m", "initial"]);

        git(&source, &config, &["checkout", "-q", "-b", "release"]);
        fs::write(source.join("hello.txt"), b"hello from release\n").expect("update hello.txt");
        fs::write(source.join("dir/nested.txt"), b"nested on release\n")
            .expect("update nested.txt");
        git(&source, &config, &["add", "."]);
        git(&source, &config, &["commit", "-q", "-m", "release"]);

        git(&source, &config, &["checkout", "-q", "main"]);

        let bare = temp.path().join("repo.git");
        let source_arg = source.to_str().expect("UTF-8 source path");
        let bare_arg = bare.to_str().expect("UTF-8 bare path");
        git(
            temp.path(),
            &config,
            &["clone", "-q", "--bare", source_arg, bare_arg],
        );

        Self { temp, source }
    }

    fn file_url(path: &Path) -> String {
        url::Url::from_file_path(path)
            .expect("absolute fixture path")
            .to_string()
    }
}

fn git(dir: &Path, config: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .stdin(Stdio::null())
        .output()
        .expect("git must be installed for the Git service tests");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git stdout is UTF-8")
        .trim()
        .to_string()
}

struct Request {
    method: String,
    target: String,
    authorization_present: bool,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct GitHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl GitHttpServer {
    fn start(project_root: &Path, require_auth: bool) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback HTTP server");
        listener
            .set_nonblocking(true)
            .expect("make listener nonblocking");
        let addr = listener.local_addr().expect("read local address");
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = stop.clone();
        let log_thread = log.clone();
        let root = project_root.to_path_buf();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(err) = serve_connection(stream, &root, require_auth, &log_thread)
                        {
                            log_thread
                                .lock()
                                .expect("request log lock")
                                .push(format!("server error: {err}"));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(err) => {
                        log_thread
                            .lock()
                            .expect("request log lock")
                            .push(format!("accept error: {err}"));
                        break;
                    }
                }
            }
        });
        Self {
            addr,
            stop,
            log,
            handle: Some(handle),
        }
    }

    fn repository_url(&self, repository: &str) -> String {
        format!("http://{}/{repository}", self.addr)
    }

    fn requests(&self) -> Vec<String> {
        self.log.lock().expect("request log lock").clone()
    }
}

impl Drop for GitHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_connection(
    mut stream: TcpStream,
    project_root: &Path,
    require_auth: bool,
    log: &Mutex<Vec<String>>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    stream.set_write_timeout(Some(Duration::from_secs(20)))?;
    let Some(request) = read_request(&mut stream)? else {
        return Ok(());
    };
    log.lock().expect("request log lock").push(format!(
        "{} {} authorization_present={}",
        request.method, request.target, request.authorization_present
    ));

    if require_auth {
        return write_response(
            &mut stream,
            401,
            &[
                (
                    "WWW-Authenticate".to_string(),
                    "Basic realm=\"git fixture\"".to_string(),
                ),
                ("Content-Type".to_string(), "text/plain".to_string()),
            ],
            b"authentication required\n",
        );
    }

    if request.method != "GET" && request.method != "POST" {
        return write_response(
            &mut stream,
            405,
            &[("Content-Type".to_string(), "text/plain".to_string())],
            b"method not allowed\n",
        );
    }

    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    let mut command = Command::new("git");
    command.arg("http-backend");
    command
        .env("GIT_PROJECT_ROOT", project_root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", &request.method)
        .env(
            "CONTENT_TYPE",
            request
                .headers
                .get("content-type")
                .map(String::as_str)
                .unwrap_or(""),
        )
        .env("CONTENT_LENGTH", request.body.len().to_string())
        .env("REMOTE_ADDR", "127.0.0.1")
        .env("SERVER_PROTOCOL", "HTTP/1.1")
        .env("GATEWAY_INTERFACE", "CGI/1.1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", project_root.join("gitconfig"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR");
    for (name, value) in &request.headers {
        if name == "content-type" || name == "content-length" {
            continue;
        }
        let key = format!("HTTP_{}", name.to_ascii_uppercase().replace('-', "_"));
        command.env(key, value);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let write_result = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(&request.body),
        None => Ok(()),
    };
    let output = child.wait_with_output();
    write_result?;
    let output = output?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log.lock()
            .expect("request log lock")
            .push(format!("git http-backend failed: {stderr}"));
        return write_response(
            &mut stream,
            500,
            &[("Content-Type".to_string(), "text/plain".to_string())],
            stderr.as_bytes(),
        );
    }
    let (status, headers, body) = parse_cgi_response(&output.stdout)?;
    write_response(&mut stream, status, &headers, &body)
}

fn read_request(stream: &mut TcpStream) -> io::Result<Option<Request>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head_end, separator_len) = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before request headers",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break (pos, 4);
        }
        if buffer.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
    };
    let head = std::str::from_utf8(&buffer[..head_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "request headers are not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request target"))?
        .to_string();
    let mut headers = HashMap::new();
    let mut authorization_present = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            if name == "authorization" {
                authorization_present = true;
                continue;
            }
            headers.insert(name, value.trim().to_string());
        }
    }
    if headers
        .get("expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
    {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    let mut body = buffer[head_end + separator_len..].to_vec();
    if let Some(length) = headers.get("content-length") {
        let length = length
            .parse::<usize>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid content length"))?;
        while body.len() < length {
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before request body completed",
                ));
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(length);
    } else if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "chunked request bodies are not supported by the fixture",
        ));
    }
    Ok(Some(Request {
        method,
        target,
        authorization_present,
        headers,
        body,
    }))
}

type CgiResponse = (u16, Vec<(String, String)>, Vec<u8>);

fn parse_cgi_response(raw: &[u8]) -> io::Result<CgiResponse> {
    let (head_end, separator_len) = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| (pos, 4))
        .or_else(|| {
            raw.windows(2)
                .position(|window| window == b"\n\n")
                .map(|pos| (pos, 2))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "git http-backend response is missing a header terminator",
            )
        })?;
    let head = std::str::from_utf8(&raw[..head_end]).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "git http-backend response headers are not UTF-8",
        )
    })?;
    let body = raw[head_end + separator_len..].to_vec();
    let mut status = 200;
    let mut headers = Vec::new();
    for line in head.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "git http-backend returned a malformed header",
            )
        })?;
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            status = value
                .split_whitespace()
                .next()
                .and_then(|code| code.parse().ok())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "git http-backend returned a malformed status",
                    )
                })?;
        } else {
            headers.push((name.to_string(), value.to_string()));
        }
    }
    Ok((status, headers, body))
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    let mut has_content_length = false;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has_content_length {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

fn file_url(path: &Path) -> String {
    GitFixture::file_url(path)
}

#[tokio::test]
async fn local_fixture_reads_with_env_style_options() {
    let fixture = GitFixture::new();
    register_git_service(OperatorRegistry::get());
    let repository = file_url(&fixture.source);
    // OpenDAL's environment-driven harness strips `OPENDAL_GIT_` and lowercases keys.
    let options = [
        ("REPOSITORY".to_string(), repository),
        ("USERNAME".to_string(), USERNAME.to_string()),
        ("PASSWORD".to_string(), PASSWORD.to_string()),
        ("REFERENCE".to_string(), "release".to_string()),
        ("ROOT".to_string(), "/dir".to_string()),
        ("RESOLVE_LFS".to_string(), "false".to_string()),
    ];
    let op = Operator::via_iter("git", options).expect("build git operator from options");
    assert_eq!(op.info().scheme(), "git");
    assert_eq!(op.info().root(), "/dir/");
    let content = op
        .read("nested.txt")
        .await
        .expect("read nested.txt")
        .to_bytes();
    assert_eq!(&content[..], b"nested on release\n");
    let metadata = op.stat("nested.txt").await.expect("stat nested.txt");
    assert_eq!(metadata.content_length(), 18);
    assert_eq!(metadata.mode(), EntryMode::FILE);
}

#[tokio::test]
async fn local_path_reads_head_and_lfs_pointer_behavior() {
    let fixture = GitFixture::new();
    let repository = fixture.source.to_str().expect("UTF-8 source path");
    let op = Operator::new(Git::default().repository(repository).resolve_lfs(false))
        .expect("build git operator");
    let content = op
        .read("hello.txt")
        .await
        .expect("read hello.txt")
        .to_bytes();
    assert_eq!(&content[..], b"hello from fixture\n");
    let pointer = op.read("model.bin").await.expect("read pointer").to_bytes();
    assert!(pointer.starts_with(b"version https://git-lfs.github.com/spec/v1\n"));
    assert!(pointer.ends_with(format!("oid sha256:{LFS_OID}\nsize 4\n").as_bytes()));

    let file_repository = file_url(&fixture.source);
    let resolving = Operator::new(Git::default().repository(&file_repository))
        .expect("build git operator with default LFS resolution");
    let err = resolving
        .read("model.bin")
        .await
        .expect_err("file:// repository must reject LFS resolution");
    assert_eq!(err.kind(), ErrorKind::ConfigInvalid);
    assert_eq!(
        err.message(),
        "LFS resolution requires an https repository URL"
    );
}

#[tokio::test]
async fn loopback_http_reads_objects_without_opendal_transport() {
    let fixture = GitFixture::new();
    let server = GitHttpServer::start(fixture.temp.path(), false);
    let repository = server.repository_url("repo.git");
    let calls = Arc::new(AtomicUsize::new(0));

    struct CountingTransport {
        calls: Arc<AtomicUsize>,
    }

    impl HttpTransport for CountingTransport {
        async fn fetch(&self, _request: http::Request<Buffer>) -> Result<http::Response<HttpBody>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(Error::new(
                ErrorKind::Unexpected,
                "OpenDAL HTTP transport must not be used for Git fetch",
            ))
        }
    }

    let op = Operator::new(
        Git::default()
            .repository(&repository)
            .reference("release")
            .resolve_lfs(false),
    )
    .expect("build git operator")
    .with_context(
        OperationContext::new().with_http_transport(HttpTransporter::new(CountingTransport {
            calls: calls.clone(),
        })),
    );
    let content = op
        .read("hello.txt")
        .await
        .expect("read hello.txt over HTTP")
        .to_bytes();
    assert_eq!(&content[..], b"hello from release\n");
    let metadata = op
        .stat("hello.txt")
        .await
        .expect("stat hello.txt over HTTP");
    assert_eq!(metadata.content_length(), 19);
    let entries = op.list("/").await.expect("list repository over HTTP");
    assert!(entries.iter().any(|entry| entry.path() == "hello.txt"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let requests = server.requests();
    assert!(
        requests
            .iter()
            .any(|line| { line.starts_with("GET /repo.git/info/refs?service=git-upload-pack") }),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|line| line.starts_with("POST /repo.git/git-upload-pack")),
        "{requests:?}"
    );
}

#[tokio::test]
async fn loopback_http_refuses_credentials_in_clear_text() {
    let fixture = GitFixture::new();
    let server = GitHttpServer::start(fixture.temp.path(), true);
    let repository = server.repository_url("repo.git");
    let op = Operator::new(
        Git::default()
            .repository(&repository)
            .username(USERNAME)
            .password(PASSWORD)
            .resolve_lfs(false),
    )
    .expect("build git operator");
    let err = op
        .read("hello.txt")
        .await
        .expect_err("gix must reject credentials over plain HTTP");
    assert_eq!(err.kind(), ErrorKind::Unexpected);
    let requests = server.requests();
    let http_requests: Vec<_> = requests
        .iter()
        .filter(|line| line.starts_with("GET ") || line.starts_with("POST "))
        .collect();
    assert!(!http_requests.is_empty(), "{requests:?}");
    for request in http_requests {
        assert!(
            request.ends_with("authorization_present=false"),
            "credentials were sent over HTTP: {request}"
        );
    }
}

#[test]
fn loopback_fixture_records_only_authorization_presence() {
    let fixture = GitFixture::new();
    let server = GitHttpServer::start(fixture.temp.path(), false);
    let mut stream = TcpStream::connect(server.addr).expect("connect to fixture HTTP server");
    stream
        .write_all(
            b"GET /repo.git/info/refs?service=git-upload-pack HTTP/1.1\r\n\
              Host: 127.0.0.1\r\n\
              Authorization: Bearer synthetic-fixture-token\r\n\
              Connection: close\r\n\r\n",
        )
        .expect("write request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .expect("read fixture HTTP response");
    assert!(
        response.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "unexpected fixture response"
    );
    let requests = server.requests();
    assert!(
        requests.iter().any(|line| {
            line.starts_with("GET /repo.git/info/refs?service=git-upload-pack")
                && line.ends_with("authorization_present=true")
        }),
        "{requests:?}"
    );
    for line in requests {
        assert!(
            !line.contains("synthetic-fixture-token"),
            "authorization value leaked into fixture request log"
        );
    }
}
