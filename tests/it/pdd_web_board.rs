//! PDD Layer 1 invariants for Milestone 3: the local web board.
//!
//! # API contract (all HTTP — no new Rust symbols are required to compile)
//!
//! Everything is mounted on the existing `swarm_runner::adapters::mcp::build_mcp_router(broker)`
//! (implementation may live in a new `adapters::web_ui` module and be `.merge()`d in):
//!
//! | Route                               | Contract |
//! |-------------------------------------|----------|
//! | `GET /`                             | 200, `content-type: text/html…`, fully self-contained (no external `src`/`href`, no CDN, no `@import`). |
//! | `GET /ws`                           | WebSocket upgrade (101). Each `BrokerEvent` is sent as one text frame of JSON with a snake_case `type` tag: `{"type":"post_created","post":<BoardPost>}`, `{"type":"worker_added","worker":{"name",…}}`, `{"type":"worker_killed","name"}`, `{"type":"model_switched","name","model"}`. `worker_added` MUST NOT include `auth_token`. |
//! | `POST /api/human/post`              | body `{"channel"?: str, "text": str}` → 200 JSON `BoardPost` (`seq`, `sender:"owner"`, …) created via `broker.post_message(owner, …)` so mentions are parsed and stopped members are woken. Empty / whitespace-only text → 400, no post created. |
//! | `POST /api/pdd/approve`             | body `{"spec_id": str, "approver"?: str}` → 200; records `SignOffMode::Interactive` sign-off, approver defaults to `"owner"`. Unknown `spec_id` → 404. |
//! | `GET /api/screenshot/{seq}/{idx}`   | Serves bytes of the `idx`-th `Screenshot: <abs_path> \| caption` flag in post `#seq` only if the path is absolute, has no `..` component, has an image extension (png/jpg/jpeg/gif/webp), and exists. `content-type: image/*`. Every other case → 404. Never reads a path not flagged in that exact post. |
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration and proptest assertions fail tests explicitly"
)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::pdd::SignOffMode;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, MemberState, RoleId, Seq, WorkspaceMode};

struct Harness {
    _tmp: TempDir,
    dir: PathBuf,
    broker: Arc<SwarmBroker>,
    addr: SocketAddr,
    client: reqwest::Client,
}

impl Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run = tmp.path().join("run");
        std::fs::create_dir_all(&repo).expect("repo dir");
        std::fs::create_dir_all(&run).expect("run dir");
        let (broker, _) =
            SwarmBroker::open_in_memory_with_models_config(repo, run, ModelsConfig::default())
                .expect("broker");
        let broker = Arc::new(broker);
        let app = build_mcp_router(Arc::clone(&broker));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let dir = tmp.path().to_path_buf();
        Self {
            _tmp: tmp,
            dir,
            broker,
            addr,
            client: reqwest::Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn all_posts(&self) -> Vec<swarm_runner::core::board::BoardPost> {
        self.broker
            .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 10_000)
            .expect("read board")
    }

    fn add_worker(&self, name: &str) {
        self.broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: name.to_owned(),
                    role: RoleId::Builder,
                    brief: "web board test worker".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add worker");
    }

    async fn human_post(&self, body: Value) -> reqwest::Response {
        self.client
            .post(self.url("/api/human/post"))
            .json(&body)
            .send()
            .await
            .expect("http")
    }

    async fn screenshot(&self, seq: &str, idx: &str) -> reqwest::Response {
        self.client
            .get(self.url(&format!("/api/screenshot/{seq}/{idx}")))
            .send()
            .await
            .expect("http")
    }
}

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nPDD-WEB-BOARD-FIXTURE";

// ---------------------------------------------------------------------------
// (1) GET / — self-contained HTML with all panels
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_w1_index_is_self_contained_html_with_all_panels() {
    let h = Harness::start().await;
    let resp = h.client.get(h.url("/")).send().await.expect("http");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(ct.starts_with("text/html"), "content-type was {ct:?}");
    let html = resp.text().await.expect("body");
    let lower = html.to_ascii_lowercase();

    for forbidden in [
        "src=\"http",
        "src='http",
        "src=\"//",
        "src='//",
        "href=\"http",
        "href='http",
        "href=\"//",
        "href='//",
        "@import",
        "cdn",
        "unpkg",
        "jsdelivr",
    ] {
        assert!(
            !lower.contains(forbidden),
            "index is not self-contained: found {forbidden:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// (2) GET /ws — streams BrokerEvent JSON with type tags
// ---------------------------------------------------------------------------

async fn ws_connect(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.expect("tcp connect");
    let req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.expect("write handshake");
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut b))
            .await
            .expect("handshake timeout")
            .expect("read handshake");
        assert!(n > 0, "connection closed during handshake");
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head);
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "expected 101 upgrade, got: {head}"
    );
    s
}

/// Reads server frames until a text frame arrives; returns it parsed as JSON.
async fn ws_next_json(s: &mut TcpStream) -> Value {
    loop {
        let mut hdr = [0u8; 2];
        s.read_exact(&mut hdr).await.expect("frame header");
        let opcode = hdr[0] & 0x0f;
        let mut len = u64::from(hdr[1] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            s.read_exact(&mut ext).await.expect("len16");
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            s.read_exact(&mut ext).await.expect("len64");
            len = u64::from_be_bytes(ext);
        }
        let mut payload = vec![0u8; usize::try_from(len).expect("len fits")];
        s.read_exact(&mut payload).await.expect("payload");
        match opcode {
            0x1 => return serde_json::from_slice(&payload).expect("text frame is JSON"),
            0x8 => panic!("server closed websocket"),
            _ => {} // ping/pong/binary: skip
        }
    }
}

async fn ws_expect_type(s: &mut TcpStream, ty: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let v = ws_next_json(s).await;
            if v["type"] == ty {
                return v;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {ty} event within 5s"))
}

#[tokio::test]
async fn inv_w2_ws_streams_tagged_broker_events() {
    let h = Harness::start().await;
    let mut ws = ws_connect(h.addr).await;
    // Give the server a moment to subscribe after the upgrade.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let post = h
        .broker
        .post_message(&MemberName::coordinator(), None, "hello from ws test")
        .expect("post");
    let ev = ws_expect_type(&mut ws, "post_created").await;
    assert_eq!(ev["post"]["seq"].as_u64(), Some(post.seq.as_u64()));
    assert_eq!(ev["post"]["text"], "hello from ws test");

    h.add_worker("wsw");
    let ev = ws_expect_type(&mut ws, "worker_added").await;
    assert_eq!(ev["worker"]["name"], "wsw");
    assert!(
        !ev.to_string().contains("auth_token"),
        "worker_added leaked auth_token over websocket: {ev}"
    );

    h.broker
        .set_member_state(
            &MemberName::parse_any("wsw").unwrap(),
            MemberState::Waiting,
            None,
        )
        .expect("park wsw before model switch");

    h.broker
        .switch_model(&MemberName::coordinator(), Some("wsw"), "model-x")
        .expect("switch");
    let ev = ws_expect_type(&mut ws, "model_switched").await;
    assert_eq!(ev["name"], "wsw");
    assert_eq!(ev["model"], "model-x");

    h.broker
        .kill_worker(&MemberName::coordinator(), "wsw")
        .expect("kill");
    let ev = ws_expect_type(&mut ws, "worker_killed").await;
    assert_eq!(ev["name"], "wsw");
}

// ---------------------------------------------------------------------------
// (3) POST /api/human/post
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_w3_human_post_is_owner_authored_monotonic_and_wakes_mentions() {
    let h = Harness::start().await;
    h.add_worker("sleepy");
    h.broker
        .set_member_state(
            &MemberName::parse_any("sleepy").unwrap(),
            MemberState::Stopped,
            None,
        )
        .expect("stop");

    let mut last = 0u64;
    for (text, want) in [
        ("first", "@coordinator first"),
        ("second @sleepy please look", "second @sleepy please look"),
        ("third", "@coordinator third"),
    ] {
        let resp = h.human_post(json!({ "text": text })).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "text={text}");
        let body: Value = resp.json().await.expect("json");
        assert_eq!(body["sender"], "owner");
        let seq = body["seq"].as_u64().expect("seq number");
        assert!(seq > last, "seq not strictly increasing: {seq} <= {last}");
        last = seq;
        let posts = h.all_posts();
        let stored = posts.iter().find(|p| p.seq.as_u64() == seq).expect("post");
        assert_eq!(
            (stored.sender.as_str(), stored.text.as_str()),
            ("owner", want)
        );
    }

    let posts = h.all_posts();
    let mentioned = posts
        .iter()
        .find(|p| p.text.contains("@sleepy"))
        .expect("mention post");
    assert!(
        mentioned
            .signals
            .member_mentions
            .iter()
            .any(|m| m == "sleepy")
    );
    let sleepy = h
        .broker
        .list_members()
        .unwrap()
        .into_iter()
        .find(|m| m.name.as_str() == "sleepy")
        .unwrap();
    assert_ne!(sleepy.state, MemberState::Stopped, "mention did not wake");

    // Explicit channel is honoured.
    h.broker
        .create_channel(&MemberName::coordinator(), "ops", "ops topic")
        .expect("channel");
    let resp = h
        .human_post(json!({ "channel": "ops", "text": "on ops" }))
        .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert!(body["seq"].as_u64().unwrap() > last);
    let ops = h.all_posts();
    let p = ops.iter().find(|p| p.text == "@coordinator on ops");
    assert_eq!(p.map(|x| x.channel.as_str()), Some("ops"));
}

#[tokio::test]
async fn inv_w3_empty_human_post_is_400_and_creates_nothing() {
    let h = Harness::start().await;
    // Positive control: route exists (a 404 stub must not pass this test).
    let ok = h.human_post(json!({ "text": "control" })).await;
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let before = h.all_posts().len();
    for text in ["", "   ", "\n\t "] {
        let resp = h.human_post(json!({ "text": text })).await;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "text={text:?}"
        );
    }
    assert_eq!(h.all_posts().len(), before, "rejected post was persisted");
}

// ---------------------------------------------------------------------------
// (4) POST /api/pdd/approve
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_w4_pdd_approve_records_interactive_signoff_and_404s_unknown() {
    let h = Harness::start().await;
    let author = MemberName::parse_any("spec-author-x").unwrap();
    for id in ["spec-a", "spec-b"] {
        h.broker
            .submit_pdd_spec(
                &author,
                id.to_owned(),
                vec!["law".into()],
                vec![],
                None,
                Some("false".into()),
                None,
            )
            .expect("submit");
    }

    let post = |body: Value| {
        let c = h.client.clone();
        let url = h.url("/api/pdd/approve");
        async move { c.post(url).json(&body).send().await.expect("http") }
    };

    let r = post(json!({ "spec_id": "spec-a" })).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let r = post(json!({ "spec_id": "spec-b", "approver": "ada" })).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);

    let specs = h.broker.list_pdd_specs().unwrap();
    let so = |id: &str| {
        specs
            .iter()
            .find(|s| s.spec_id == id)
            .and_then(|s| s.sign_off.clone())
            .unwrap_or_else(|| panic!("{id} has no sign-off"))
    };
    let a = so("spec-a");
    assert_eq!(a.mode, SignOffMode::Interactive);
    assert_eq!(a.approver, "owner");
    let b = so("spec-b");
    assert_eq!(b.mode, SignOffMode::Interactive);
    assert_eq!(b.approver, "ada");

    let r = post(json!({ "spec_id": "no-such-spec" })).await;
    assert_eq!(r.status(), reqwest::StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// (5) GET /api/screenshot/{seq}/{idx}
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_w5_screenshot_serves_only_flagged_image_paths() {
    let h = Harness::start().await;
    let png = h.dir.join("shot.png");
    std::fs::write(&png, PNG_BYTES).unwrap();
    let notes = h.dir.join("notes.txt");
    std::fs::write(&notes, b"secret").unwrap();
    let missing = h.dir.join("missing.png");
    let traversal = format!(
        "{}/../{}/shot.png",
        h.dir.display(),
        h.dir.file_name().unwrap().to_string_lossy()
    );

    let text = format!(
        "@coordinator visual QA\n\
         Screenshot: {} | good shot\n\
         Screenshot: {} | not an image\n\
         Screenshot: {} | does not exist\n\
         Screenshot: /etc/passwd | system file\n\
         Screenshot: {traversal} | dotdot\n\
         Screenshot: shot.png | relative",
        png.display(),
        notes.display(),
        missing.display()
    );
    let flagged = h
        .broker
        .post_message(&MemberName::coordinator(), None, &text)
        .unwrap();
    let other = h
        .broker
        .post_message(&MemberName::coordinator(), None, "no screenshots here")
        .unwrap();
    let s = flagged.seq.as_u64().to_string();

    // Positive control.
    let r = h.screenshot(&s, "0").await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let ct = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(ct.starts_with("image/"), "content-type {ct:?}");
    assert_eq!(r.bytes().await.unwrap().as_ref(), PNG_BYTES);

    // Non-image ext, missing file, /etc/passwd, `..`, relative, idx out of range.
    for idx in ["1", "2", "3", "4", "5", "6", "999"] {
        assert_eq!(
            h.screenshot(&s, idx).await.status(),
            reqwest::StatusCode::NOT_FOUND,
            "idx={idx}"
        );
    }
    // Flag belongs to a different post / unknown seq / junk params.
    let o = other.seq.as_u64().to_string();
    for (seq, idx) in [
        (o.as_str(), "0"),
        ("999999", "0"),
        ("0", "0"),
        ("abc", "0"),
        (s.as_str(), "-1"),
        (s.as_str(), "..%2F..%2Fetc%2Fpasswd"),
    ] {
        assert_eq!(
            h.screenshot(seq, idx).await.status(),
            reqwest::StatusCode::NOT_FOUND,
            "seq={seq} idx={idx}"
        );
    }
}

// Seeded proptest: random flagged path strings are served iff they are the
// one legitimate fixture; every other string (traversal, relative, system
// files, non-images, garbage) is a 404 and never leaks bytes.

struct Shared {
    rt: tokio::runtime::Runtime,
    h: Harness,
    good: String,
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let h = rt.block_on(Harness::start());
        let good = h.dir.join("good.png");
        std::fs::write(&good, PNG_BYTES).unwrap();
        std::fs::write(h.dir.join("secret.txt"), b"secret").unwrap();
        let good = good.to_string_lossy().into_owned();
        Shared { rt, h, good }
    })
}

fn arb_path() -> impl Strategy<Value = String> {
    let base = shared().h.dir.to_string_lossy().into_owned();
    prop_oneof![
        "[a-zA-Z0-9_./-]{1,40}",
        Just("/etc/passwd".to_owned()),
        Just("/etc/hosts".to_owned()),
        Just(format!("{base}/secret.txt")),
        Just(format!("{base}/../good.png")),
        Just(format!(
            "{base}/./../{}/good.png",
            PathBuf::from(&base).file_name().unwrap().to_string_lossy()
        )),
        "[a-z]{1,8}".prop_map(move |s| format!("{}/{s}.png", shared().h.dir.display())),
        "(\\.\\./){1,6}etc/passwd".prop_map(|s| s),
        Just("good.png".to_owned()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0EB0_0A2D),
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        .. ProptestConfig::default()
    })]

    #[test]
    fn inv_w5_prop_random_paths_never_served_unless_flagged_and_legit(
        path in arb_path(),
        include_good in any::<bool>(),
        idx_probe in 0usize..4,
    ) {
        let sh = shared();
        let mut lines = vec![format!("Screenshot: {path} | random")];
        if include_good {
            lines.push(format!("Screenshot: {} | legit", sh.good));
        }
        let post = sh.h.broker
            .post_message(&MemberName::coordinator(), None, &lines.join("\n"))
            .unwrap();
        let seq = post.seq.as_u64().to_string();
        let flags = post.signals.screenshots.clone();

        let (status, body) = sh.rt.block_on(async {
            let r = sh.h.screenshot(&seq, &idx_probe.to_string()).await;
            let st = r.status();
            (st, r.bytes().await.unwrap().to_vec())
        });

        let flagged = flags.get(idx_probe).map(|f| f.path.clone());
        let legit = flagged.as_deref() == Some(sh.good.as_str());
        if legit {
            prop_assert_eq!(status, reqwest::StatusCode::OK);
            prop_assert_eq!(body.as_slice(), PNG_BYTES);
        } else {
            prop_assert_eq!(status, reqwest::StatusCode::NOT_FOUND,
                "served unflagged/illegit path {:?} (idx {})", flagged, idx_probe);
            prop_assert_ne!(body.as_slice(), PNG_BYTES);
            prop_assert!(!body.windows(6).any(|w| w == b"secret"));
            prop_assert!(!String::from_utf8_lossy(&body).contains("root:"));
        }
    }
}
