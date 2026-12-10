//! End-to-end verification of structured Chinese `tracing` logs and credential redaction.

use std::fs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::get;
use rugeo::{AppState, GeoEngine, MmdbConfig, MmdbStore, MmdbUpdater, UpdateMode, build_router};
use tokio::net::TcpListener;
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

struct BufferGuard(Arc<Mutex<Vec<u8>>>);

impl io::Write for BufferGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer lock poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedBuffer {
    type Writer = BufferGuard;

    fn make_writer(&'a self) -> Self::Writer {
        BufferGuard(Arc::clone(&self.0))
    }
}

impl SharedBuffer {
    fn contents(&self) -> String {
        let bytes = self.0.lock().expect("log buffer lock poisoned");
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rugeo-{prefix}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn tracing_emits_chinese_logs_across_modules_and_redacts_secrets() {
    let buffer = SharedBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(buffer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("install global test subscriber");

    // 1. GeoEngine initialization logs.
    let geo_engine = Arc::new(GeoEngine::new().expect("init geo engine"));

    // 2. MMDB remote download, validation, atomic persist, and URL secret redaction logs.
    let dir = TempDir::new("logging-test");
    let db_path = dir.file("GeoLite2-City.mmdb");
    let mmdb_bytes = sample_mmdb();
    let body_bytes = mmdb_bytes.clone();

    let mock_app = Router::new().route(
        "/secret/db.mmdb",
        get(move || {
            let body = body_bytes.clone();
            async move { (StatusCode::OK, body) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let mock_addr = listener.local_addr().expect("mock local addr");
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let mut mmdb_cfg = MmdbConfig {
        path: db_path,
        ..MmdbConfig::default()
    };
    mmdb_cfg.update.custom_url = Some(format!(
        "http://log_user:log_secret_pw@{mock_addr}/secret/db.mmdb?token=log_query_secret"
    ));

    let store = MmdbStore::new(UpdateMode::CustomUrl);
    let updater = MmdbUpdater::new(Duration::from_secs(5)).expect("create updater");
    updater
        .update_once(&store, &mmdb_cfg)
        .await
        .expect("remote update must succeed");
    mock_handle.abort();

    // Local reload log.
    store
        .reload_from_bytes(mmdb_bytes)
        .expect("reload must succeed");

    // 3. HTTP tracing middleware + handler + error logs.
    let loaded_app = build_router(AppState::new(Arc::clone(&geo_engine), store));
    let unloaded_app = build_router(AppState::new(
        geo_engine,
        MmdbStore::new(UpdateMode::CustomUrl),
    ));

    let resp = send_get(&loaded_app, "/v1/ip?ip=2400%3A3200%3A%3A1").await;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = send_get(&loaded_app, "/v1/geo?lat=39.9289&lon=116.3883").await;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = send_get(&loaded_app, "/v1/ip?ip=not-an-ip").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = send_get(&unloaded_app, "/health").await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    let logs = buffer.contents();
    for expected in [
        "开始加载离线国家边界与时区引擎",
        "离线国家边界与时区引擎加载完成",
        "开始下载远程 MMDB 文件",
        "远程 MMDB 文件下载完成",
        "MMDB 内存结构与抽样校验通过",
        "新版本 MMDB 已原子写入本地磁盘",
        "MMDB 数据库已完成内存热切换",
        "收到 HTTP 请求",
        "MMDB 记录缺少时区，已通过离线引擎补齐",
        "IP 地理信息查询成功",
        "经纬度地理信息反查成功",
        "请求返回客户端错误",
        "健康检查返回降级状态：MMDB 数据库尚未加载",
        "HTTP 请求处理完成",
        "HTTP 请求处理失败",
        "[REDACTED]",
    ] {
        assert!(
            logs.contains(expected),
            "expected log message '{expected}' not found in:\n{logs}"
        );
    }

    for secret in ["log_user", "log_secret_pw", "log_query_secret"] {
        assert!(
            !logs.contains(secret),
            "secret '{secret}' leaked in tracing logs:\n{logs}"
        );
    }
}

async fn send_get(app: &Router, uri: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("service call")
}

fn sample_mmdb() -> Vec<u8> {
    const SEP_SIZE: usize = 16;
    const MARKER: &[u8] = b"\xab\xcd\xefMaxMind.com";
    const TYPE_STRING: u8 = 2;
    const TYPE_DOUBLE: u8 = 3;
    const TYPE_UINT16: u8 = 5;
    const TYPE_UINT32: u8 = 6;
    const TYPE_MAP: u8 = 7;
    const TYPE_UINT64: u8 = 9;
    const TYPE_ARRAY: u8 = 11;

    #[derive(Clone, Copy)]
    enum Child {
        Empty,
        Node(usize),
        Data(usize),
    }

    enum Val<'a> {
        Str(&'a str),
        Double(f64),
        U16(u16),
        U32(u32),
        U64(u64),
        Arr(Vec<Val<'a>>),
        Map(Vec<(&'a str, Val<'a>)>),
    }

    fn ctrl(out: &mut Vec<u8>, ty: u8, size: usize) {
        let size_bits = if size < 29 { size as u8 } else { 29 };
        if ty >= 8 {
            out.push(size_bits);
            out.push(ty - TYPE_MAP);
        } else {
            out.push((ty << 5) | size_bits);
        }
        if size >= 29 {
            out.push((size - 29) as u8);
        }
    }

    fn enc_uint(out: &mut Vec<u8>, ty: u8, be: &[u8]) {
        let idx = be.iter().position(|&b| b != 0).unwrap_or(be.len());
        let trimmed = &be[idx..];
        ctrl(out, ty, trimmed.len());
        out.extend_from_slice(trimmed);
    }

    fn enc(out: &mut Vec<u8>, v: &Val<'_>) {
        match v {
            Val::Str(s) => {
                ctrl(out, TYPE_STRING, s.len());
                out.extend_from_slice(s.as_bytes());
            }
            Val::Double(d) => {
                ctrl(out, TYPE_DOUBLE, 8);
                out.extend_from_slice(&d.to_be_bytes());
            }
            Val::U16(n) => enc_uint(out, TYPE_UINT16, &n.to_be_bytes()),
            Val::U32(n) => enc_uint(out, TYPE_UINT32, &n.to_be_bytes()),
            Val::U64(n) => enc_uint(out, TYPE_UINT64, &n.to_be_bytes()),
            Val::Arr(items) => {
                ctrl(out, TYPE_ARRAY, items.len());
                for item in items {
                    enc(out, item);
                }
            }
            Val::Map(entries) => {
                ctrl(out, TYPE_MAP, entries.len());
                for (k, val) in entries {
                    ctrl(out, TYPE_STRING, k.len());
                    out.extend_from_slice(k.as_bytes());
                    enc(out, val);
                }
            }
        }
    }

    fn insert(nodes: &mut Vec<[Child; 2]>, bits: u128, prefix: u8, offset: usize) {
        let mut idx = 0usize;
        for depth in 0..usize::from(prefix) {
            let bit = ((bits >> (127 - depth)) & 1) as usize;
            if depth + 1 == usize::from(prefix) {
                nodes[idx][bit] = Child::Data(offset);
            } else {
                match nodes[idx][bit] {
                    Child::Node(next) => idx = next,
                    Child::Empty => {
                        let next = nodes.len();
                        nodes.push([Child::Empty, Child::Empty]);
                        nodes[idx][bit] = Child::Node(next);
                        idx = next;
                    }
                    Child::Data(existing) => {
                        let next = nodes.len();
                        nodes.push([Child::Data(existing), Child::Data(existing)]);
                        nodes[idx][bit] = Child::Node(next);
                        idx = next;
                    }
                }
            }
        }
    }

    let mut nodes = vec![[Child::Empty, Child::Empty]];
    let mut data = Vec::new();

    // 8.8.8.8 -> US
    let us_offset = data.len();
    enc(
        &mut data,
        &Val::Map(vec![
            (
                "country",
                Val::Map(vec![
                    ("iso_code", Val::Str("US")),
                    (
                        "names",
                        Val::Map(vec![
                            ("en", Val::Str("United States")),
                            ("zh-CN", Val::Str("美国")),
                        ]),
                    ),
                ]),
            ),
            (
                "location",
                Val::Map(vec![
                    ("latitude", Val::Double(37.751)),
                    ("longitude", Val::Double(-97.822)),
                    ("time_zone", Val::Str("America/Chicago")),
                ]),
            ),
        ]),
    );
    insert(
        &mut nodes,
        u128::from(u32::from(Ipv4Addr::new(8, 8, 8, 8))),
        128,
        us_offset,
    );

    // 2400:3200::1 -> CN without time_zone (for GeoEngine enrichment log)
    let cn_offset = data.len();
    enc(
        &mut data,
        &Val::Map(vec![
            (
                "country",
                Val::Map(vec![
                    ("iso_code", Val::Str("CN")),
                    (
                        "names",
                        Val::Map(vec![("en", Val::Str("China")), ("zh-CN", Val::Str("中国"))]),
                    ),
                ]),
            ),
            (
                "location",
                Val::Map(vec![
                    ("latitude", Val::Double(39.9289)),
                    ("longitude", Val::Double(116.3883)),
                ]),
            ),
        ]),
    );
    let v6: Ipv6Addr = "2400:3200::1".parse().expect("valid ipv6");
    insert(&mut nodes, u128::from(v6), 128, cn_offset);

    let node_count = nodes.len();
    let enc_child = |c: Child| -> u32 {
        match c {
            Child::Empty => node_count as u32,
            Child::Node(n) => n as u32,
            Child::Data(o) => (node_count + SEP_SIZE + o) as u32,
        }
    };

    let mut out = Vec::new();
    for [l, r] in &nodes {
        out.extend_from_slice(&enc_child(*l).to_be_bytes()[1..4]);
        out.extend_from_slice(&enc_child(*r).to_be_bytes()[1..4]);
    }
    out.extend_from_slice(&[0u8; SEP_SIZE]);
    out.extend_from_slice(&data);
    out.extend_from_slice(MARKER);

    let meta = Val::Map(vec![
        ("binary_format_major_version", Val::U16(2)),
        ("binary_format_minor_version", Val::U16(0)),
        ("build_epoch", Val::U64(1_700_000_000)),
        ("database_type", Val::Str("GeoLite2-City")),
        (
            "description",
            Val::Map(vec![("en", Val::Str("rugeo logging test MMDB"))]),
        ),
        ("ip_version", Val::U16(6)),
        (
            "languages",
            Val::Arr(vec![Val::Str("en"), Val::Str("zh-CN")]),
        ),
        ("node_count", Val::U32(node_count as u32)),
        ("record_size", Val::U16(24)),
    ]);
    enc(&mut out, &meta);
    out
}
