//! PDD Layer 1 invariants for Dogfood Move #2: the Web Command Center.
//!
//! # Contract (verified exclusively via existing public APIs + HTTP/WS/MCP)
//!
//! Everything is mounted on `swarm_runner::adapters::mcp::build_mcp_router(broker)`:
//!
//! | Surface | Contract |
//! |---|---|
//! | `POST /mcp` (`tools/list`, `tools/call`) | `swarm` tool schema includes `"plan"` in `action.enum` and a `plan` object schema describing `goal`, `tasks`, `threads`. Coordinator calling `swarm{action:"plan", plan}` succeeds (`isError:false`), writes `<run_dir>/plan.json`, updates `GET /api/plan`, and broadcasts `{"type":"plan_updated","plan":...}` on `/ws`. Non-coordinator or malformed/missing `plan` returns `isError:true` and preserves existing `<run_dir>/plan.json`. |
//! | `POST /api/workers/kill` | `{"name":"<worker>"}` -> `200`, marks worker `killed` in `GET /board`, emits `{"type":"worker_killed","name":"<worker>"}` on `/ws`. Unknown member -> `404`. `"coordinator"`, already-killed worker, or invalid/empty name -> `400`. |
//! | `POST /api/workers/model` | `{"name":"<waiting-worker>","model":"<new-model>"}` -> `200`, updates model in `GET /board`, emits `{"type":"model_switched","name":...,"model":...}` on `/ws`. Unknown member -> `404`. Busy (`working`) worker -> `409`. Killed worker, invalid name, or empty/whitespace `model` -> `400`. |
//! | `broker.emit_activity` + `GET /board` + `GET /ws` | `GET /board` includes `"activity"` keyed by member name (`[{kind, summary, timestamp_utc}]`), bounded to at most 50 entries per member in chronological FIFO order (evicting oldest), strictly isolated per member; `/ws` streams `{"type":"worker_activity","member":...,"kind":...,"summary":...}`. |
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration and proptest assertions fail tests explicitly"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use swarm_runner::adapters::broker::{AddWorkerParams, AddedWorker, SwarmBroker};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    MemberName, MemberState, PlanGoal, PlanThread, RoleId, SwarmPlan, WorkspaceMode,
};

struct Harness {
    _tmp: TempDir,
    run_dir: PathBuf,
    broker: Arc<SwarmBroker>,
    coord_token: String,
    addr: SocketAddr,
    client: reqwest::Client,
}

impl Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        std::fs::create_dir_all(&repo).expect("repo dir");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
            repo,
            run_dir.clone(),
            ModelsConfig::default(),
        )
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
        Self {
            _tmp: tmp,
            run_dir,
            broker,
            coord_token,
            addr,
            client: reqwest::Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn add_worker(&self, name: &str, role: RoleId) -> AddedWorker {
        self.broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("command center test worker {name}"),
                    model: Some("initial-model".to_owned()),
                    workspace: WorkspaceMode::Inherit,
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add worker")
    }

    fn park_worker(&self, name: &str) {
        self.broker
            .set_member_state(
                &MemberName::parse_any(name).expect("valid member"),
                MemberState::Waiting,
                None,
            )
            .expect("park worker");
    }

    async fn mcp_rpc(&self, token: &str, method: &str, params: Value) -> Value {
        let resp = self
            .client
            .post(self.url("/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            }))
            .send()
            .await
            .expect("mcp http");
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.expect("mcp json")
    }

    async fn mcp_call(&self, token: &str, tool: &str, arguments: Value) -> Value {
        self.mcp_rpc(
            token,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
        .await
    }

    async fn get_board(&self) -> Value {
        let resp = self
            .client
            .get(self.url("/board"))
            .send()
            .await
            .expect("board http");
        assert_eq!(resp.status(), StatusCode::OK);
        resp.json().await.expect("board json")
    }

    async fn get_plan(&self) -> (StatusCode, Value) {
        let resp = self
            .client
            .get(self.url("/api/plan"))
            .send()
            .await
            .expect("plan http");
        let status = resp.status();
        let body = resp.json().await.expect("plan json");
        (status, body)
    }

    async fn post_kill(&self, body: Value) -> reqwest::Response {
        self.client
            .post(self.url("/api/workers/kill"))
            .json(&body)
            .send()
            .await
            .expect("kill http")
    }

    async fn post_model(&self, body: Value) -> reqwest::Response {
        self.client
            .post(self.url("/api/workers/model"))
            .json(&body)
            .send()
            .await
            .expect("model http")
    }

    fn read_disk_plan(&self) -> SwarmPlan {
        let raw = std::fs::read(self.run_dir.join("plan.json")).expect("plan.json must exist");
        serde_json::from_slice(&raw).expect("plan.json must be valid SwarmPlan JSON")
    }
}

fn find_member<'a>(board: &'a Value, name: &str) -> &'a Value {
    board["members"]
        .as_array()
        .expect("members array")
        .iter()
        .find(|m| m["name"] == name)
        .unwrap_or_else(|| panic!("member '{name}' missing from /board"))
}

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
            _ => {}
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
    .unwrap_or_else(|_| panic!("no '{ty}' event within 5s"))
}

fn sample_plan(tag: &str) -> SwarmPlan {
    let mut tasks = BTreeMap::new();
    tasks.insert("t1".to_owned(), format!("Spec invariants ({tag})"));
    tasks.insert("t2".to_owned(), format!("Implement routes ({tag})"));
    SwarmPlan {
        goal: PlanGoal {
            title: format!("Command Center {tag}"),
            line: format!("Ship {tag} with zero vacuity"),
        },
        tasks,
        threads: vec![PlanThread {
            id: format!("thread-{tag}"),
            title: format!("Core Thread {tag}"),
            goal: format!("Deliver {tag}"),
            tasks: vec!["t1".to_owned(), "t2".to_owned()],
        }],
        tracks: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// (R1) Coordinator-only MCP `swarm{action:"plan", plan:{...}}`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_cc1_mcp_schema_exposes_plan_action_and_fields() {
    let h = Harness::start().await;
    let listed = h.mcp_rpc(&h.coord_token, "tools/list", json!({})).await;
    let tools = listed["result"]["tools"]
        .as_array()
        .expect("tools/list returns tools array");
    let swarm_tool = tools
        .iter()
        .find(|t| t["name"] == "swarm")
        .expect("swarm tool present");

    let props = &swarm_tool["inputSchema"]["properties"];
    let actions = props["action"]["enum"]
        .as_array()
        .expect("swarm.action.enum array");
    assert!(
        actions.iter().any(|v| v == "plan"),
        "swarm.inputSchema.properties.action.enum missing 'plan': {actions:?}"
    );

    let plan_schema = props
        .get("plan")
        .expect("swarm.inputSchema.properties missing 'plan'");
    assert_eq!(
        plan_schema["type"], "object",
        "plan schema must declare type 'object': {plan_schema}"
    );
    let plan_props = plan_schema
        .get("properties")
        .expect("plan schema missing 'properties'");
    for key in ["goal", "tasks", "threads"] {
        assert!(
            plan_props.get(key).is_some(),
            "plan schema properties missing '{key}': {plan_props}"
        );
    }
}

#[tokio::test]
async fn inv_cc1_coordinator_plan_persists_serves_and_broadcasts_ws() {
    let h = Harness::start().await;
    let mut ws = ws_connect(h.addr).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    for tag in ["alpha", "beta"] {
        let plan = sample_plan(tag);
        let resp = h
            .mcp_call(
                &h.coord_token,
                "swarm",
                json!({ "action": "plan", "plan": plan }),
            )
            .await;
        assert_eq!(
            resp["result"]["isError"], false,
            "coordinator swarm plan failed: {resp}"
        );

        let disk_plan = h.read_disk_plan();
        assert_eq!(disk_plan, plan, "plan.json mismatch for {tag}");

        let (status, api_val) = h.get_plan().await;
        assert_eq!(status, StatusCode::OK);
        let api_plan: SwarmPlan =
            serde_json::from_value(api_val).expect("GET /api/plan must return valid SwarmPlan");
        assert_eq!(api_plan, plan, "GET /api/plan mismatch for {tag}");

        let ev = ws_expect_type(&mut ws, "plan_updated").await;
        let ws_plan: SwarmPlan = serde_json::from_value(ev["plan"].clone())
            .expect("ws plan_updated.plan must deserialize to SwarmPlan");
        assert_eq!(ws_plan, plan, "ws plan_updated mismatch for {tag}");
    }
}

#[tokio::test]
async fn inv_cc1_non_coordinator_plan_rejected_and_preserves_existing() {
    let h = Harness::start().await;
    let initial = sample_plan("initial");
    // Positive control: coordinator establishes initial plan.
    let ok = h
        .mcp_call(
            &h.coord_token,
            "swarm",
            json!({ "action": "plan", "plan": initial }),
        )
        .await;
    assert_eq!(ok["result"]["isError"], false, "positive control failed");

    let worker = h.add_worker("builder-1", RoleId::Builder);
    let rogue = sample_plan("hijacked");
    let denied = h
        .mcp_call(
            &worker.auth_token,
            "swarm",
            json!({ "action": "plan", "plan": rogue }),
        )
        .await;
    assert_eq!(
        denied["result"]["isError"], true,
        "non-coordinator swarm plan must be rejected: {denied}"
    );

    assert_eq!(h.read_disk_plan(), initial, "disk plan.json was mutated");
    let (status, api_val) = h.get_plan().await;
    assert_eq!(status, StatusCode::OK);
    let api_plan: SwarmPlan = serde_json::from_value(api_val).expect("valid plan");
    assert_eq!(api_plan, initial, "GET /api/plan was mutated");
}

#[tokio::test]
async fn inv_cc1_malformed_plan_rejected_and_preserves_existing() {
    let h = Harness::start().await;
    let initial = sample_plan("baseline");
    // Positive control: valid coordinator plan succeeds first.
    let ok = h
        .mcp_call(
            &h.coord_token,
            "swarm",
            json!({ "action": "plan", "plan": initial }),
        )
        .await;
    assert_eq!(ok["result"]["isError"], false, "positive control failed");

    let malformed_payloads = [
        json!({ "action": "plan" }),
        json!({ "action": "plan", "plan": null }),
        json!({ "action": "plan", "plan": "not-an-object" }),
        json!({ "action": "plan", "plan": {} }),
        json!({ "action": "plan", "plan": { "goal": { "title": "missing line" }, "tasks": {}, "threads": [] } }),
        json!({ "action": "plan", "plan": { "goal": { "title": "t", "line": "l" }, "tasks": ["bad"], "threads": [] } }),
        json!({ "action": "plan", "plan": { "goal": { "title": "t", "line": "l" }, "tasks": {}, "threads": [{ "id": "only-id" }] } }),
    ];

    for payload in malformed_payloads {
        let resp = h.mcp_call(&h.coord_token, "swarm", payload.clone()).await;
        assert_eq!(
            resp["result"]["isError"], true,
            "malformed plan must be rejected for payload={payload}: {resp}"
        );
        assert_eq!(
            h.read_disk_plan(),
            initial,
            "malformed payload corrupted plan.json: {payload}"
        );
        let (_, api_val) = h.get_plan().await;
        let api_plan: SwarmPlan = serde_json::from_value(api_val).expect("plan intact");
        assert_eq!(api_plan, initial);
    }
}

// ---------------------------------------------------------------------------
// (R2) `POST /api/workers/kill` & `POST /api/workers/model`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inv_cc2_kill_worker_updates_board_emits_ws_and_enforces_status_codes() {
    let h = Harness::start().await;
    let _w = h.add_worker("kill-target", RoleId::Builder);
    let mut ws = ws_connect(h.addr).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Positive control: killing an existing worker returns 200, updates /board, emits WS.
    let ok = h.post_kill(json!({ "name": "kill-target" })).await;
    assert_eq!(ok.status(), StatusCode::OK);

    let board = h.get_board().await;
    assert_eq!(find_member(&board, "kill-target")["state"], "killed");

    let ev = ws_expect_type(&mut ws, "worker_killed").await;
    assert_eq!(ev["name"], "kill-target");

    // Already-killed worker -> 400.
    let repeat = h.post_kill(json!({ "name": "kill-target" })).await;
    assert_eq!(repeat.status(), StatusCode::BAD_REQUEST);

    // Coordinator cannot be killed -> 400 and remains non-killed.
    let coord = h.post_kill(json!({ "name": "coordinator" })).await;
    assert_eq!(coord.status(), StatusCode::BAD_REQUEST);
    let board = h.get_board().await;
    assert_ne!(find_member(&board, "coordinator")["state"], "killed");

    // Unknown valid worker -> 404.
    let unknown = h.post_kill(json!({ "name": "ghost-worker" })).await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // Invalid / empty names -> 400.
    for bad in ["", "   ", "UPPER", "bad name!", "all", "-leading-dash"] {
        let r = h.post_kill(json!({ "name": bad })).await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid kill name {bad:?}"
        );
    }
}

#[tokio::test]
async fn inv_cc2_switch_model_updates_board_emits_ws_and_enforces_status_codes() {
    let h = Harness::start().await;
    let _w = h.add_worker("model-worker", RoleId::Tester);
    let mut ws = ws_connect(h.addr).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Worker starts in `working` state -> 409 Conflict and model unchanged.
    let busy = h
        .post_model(json!({ "name": "model-worker", "model": "blocked-model" }))
        .await;
    assert_eq!(busy.status(), StatusCode::CONFLICT);
    let board = h.get_board().await;
    assert_eq!(
        find_member(&board, "model-worker")["model"],
        "initial-model"
    );

    // Park worker to `waiting` -> empty/whitespace model returns 400 without mutating.
    h.park_worker("model-worker");
    for blank in ["", "   ", "\t\n"] {
        let r = h
            .post_model(json!({ "name": "model-worker", "model": blank }))
            .await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for blank model {blank:?}"
        );
    }
    let board = h.get_board().await;
    assert_eq!(
        find_member(&board, "model-worker")["model"],
        "initial-model"
    );

    // Valid switches update /board and emit `model_switched` on /ws (two distinct models defeat constant stubs).
    for target_model in ["gemini-2.5-pro", "claude-opus-4-6"] {
        let ok = h
            .post_model(json!({ "name": "model-worker", "model": target_model }))
            .await;
        assert_eq!(ok.status(), StatusCode::OK);

        let board = h.get_board().await;
        assert_eq!(find_member(&board, "model-worker")["model"], target_model);

        let ev = ws_expect_type(&mut ws, "model_switched").await;
        assert_eq!(ev["name"], "model-worker");
        assert_eq!(ev["model"], target_model);
    }

    // Killed worker -> 400 and model/state untouched.
    let kill = h.post_kill(json!({ "name": "model-worker" })).await;
    assert_eq!(kill.status(), StatusCode::OK);
    let after_kill = h
        .post_model(json!({ "name": "model-worker", "model": "post-kill-model" }))
        .await;
    assert_eq!(after_kill.status(), StatusCode::BAD_REQUEST);
    let board = h.get_board().await;
    assert_eq!(find_member(&board, "model-worker")["state"], "killed");
    assert_eq!(
        find_member(&board, "model-worker")["model"],
        "claude-opus-4-6"
    );

    // Unknown valid worker -> 404.
    let unknown = h
        .post_model(json!({ "name": "unknown-member", "model": "m-1" }))
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // Invalid names -> 400.
    for bad in ["", "  ", "BAD_NAME", "all", "has space"] {
        let r = h
            .post_model(json!({ "name": bad, "model": "valid-model" }))
            .await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid model target name {bad:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// (R3) Bounded per-member activity ring buffer (max 50) + WS streaming
// ---------------------------------------------------------------------------

fn assert_activity_entry(entry: &Value, expected_kind: &str, expected_summary: &str) {
    assert_eq!(entry["kind"], expected_kind);
    assert_eq!(entry["summary"], expected_summary);
    let ts = entry["timestamp_utc"]
        .as_str()
        .expect("activity entry missing string timestamp_utc");
    assert!(
        chrono::DateTime::parse_from_rfc3339(ts).is_ok(),
        "activity timestamp_utc is not valid RFC3339: {ts:?}"
    );
}

#[tokio::test]
async fn inv_cc3_activity_ring_buffer_boundaries_and_ws_stream() {
    let h = Harness::start().await;
    let alice = MemberName::parse_any("act-alice").unwrap();
    let bob = MemberName::parse_any("act-bob").unwrap();
    let mut ws = ws_connect(h.addr).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 1. Single emission streams over WS and appears in GET /board["activity"].
    h.broker
        .emit_activity(alice.clone(), "tool".to_owned(), "ev-0".to_owned());
    let ev = ws_expect_type(&mut ws, "worker_activity").await;
    assert_eq!(ev["member"], "act-alice");
    assert_eq!(ev["kind"], "tool");
    assert_eq!(ev["summary"], "ev-0");

    h.broker
        .emit_activity(bob.clone(), "shell".to_owned(), "bob-0".to_owned());
    let ev_b = ws_expect_type(&mut ws, "worker_activity").await;
    assert_eq!(ev_b["member"], "act-bob");
    assert_eq!(ev_b["kind"], "shell");
    assert_eq!(ev_b["summary"], "bob-0");

    // Close WS before high-volume ring-buffer fill so we don't care about broadcast lag.
    drop(ws);

    // 2. Fill alice up to exact capacity (50 total: ev-0..ev-49).
    for i in 1..50 {
        h.broker
            .emit_activity(alice.clone(), "tool".to_owned(), format!("ev-{i}"));
    }
    let board = h.get_board().await;
    let alice_log = board["activity"]["act-alice"]
        .as_array()
        .expect("board.activity['act-alice'] array");
    assert_eq!(alice_log.len(), 50);
    assert_activity_entry(&alice_log[0], "tool", "ev-0");
    assert_activity_entry(&alice_log[49], "tool", "ev-49");

    // 3. Emit 51st event -> oldest (ev-0) evicted, exact ev-1..ev-50 retained in FIFO order.
    h.broker
        .emit_activity(alice.clone(), "tool".to_owned(), "ev-50".to_owned());
    let board = h.get_board().await;
    let alice_log = board["activity"]["act-alice"]
        .as_array()
        .expect("alice activity");
    assert_eq!(alice_log.len(), 50);
    assert_activity_entry(&alice_log[0], "tool", "ev-1");
    assert_activity_entry(&alice_log[49], "tool", "ev-50");

    // 4. Emit up to 120 events total -> exact ev-70..ev-119 retained; bob remains isolated.
    for i in 51..120 {
        h.broker
            .emit_activity(alice.clone(), "edit".to_owned(), format!("ev-{i}"));
    }
    let board = h.get_board().await;
    let alice_log = board["activity"]["act-alice"]
        .as_array()
        .expect("alice activity");
    assert_eq!(alice_log.len(), 50);
    for (offset, entry) in alice_log.iter().enumerate() {
        let idx = 70 + offset;
        assert_activity_entry(entry, "edit", &format!("ev-{idx}"));
    }

    let bob_log = board["activity"]["act-bob"]
        .as_array()
        .expect("bob activity");
    assert_eq!(bob_log.len(), 1, "bob activity was contaminated by alice");
    assert_activity_entry(&bob_log[0], "shell", "bob-0");
}

// ---------------------------------------------------------------------------
// Seeded Proptests (R1, R2, R3)
// ---------------------------------------------------------------------------

struct SharedHarness {
    rt: tokio::runtime::Runtime,
    h: Harness,
    worker_token: String,
    counter: AtomicU64,
}

fn shared() -> &'static SharedHarness {
    static S: OnceLock<SharedHarness> = OnceLock::new();
    S.get_or_init(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let h = rt.block_on(Harness::start());
        let w = h.add_worker("prop-worker", RoleId::Builder);
        SharedHarness {
            rt,
            h,
            worker_token: w.auth_token,
            counter: AtomicU64::new(1),
        }
    })
}

fn arb_plan_thread() -> impl Strategy<Value = PlanThread> {
    (
        "[a-z][a-z0-9-]{1,10}",
        "[A-Za-z0-9][A-Za-z0-9 _-]{0,23}",
        "[A-Za-z0-9][A-Za-z0-9 .,_-]{0,35}",
        prop::collection::vec("t[0-9]{1,3}", 0..=4),
    )
        .prop_map(|(id, title, goal, tasks)| PlanThread {
            id,
            title,
            goal,
            tasks,
        })
}

fn arb_swarm_plan() -> impl Strategy<Value = SwarmPlan> {
    (
        "[A-Za-z0-9][A-Za-z0-9 _-]{0,27}",
        "[A-Za-z0-9][A-Za-z0-9 .,_-]{0,47}",
        prop::collection::btree_map("t[0-9]{1,3}", "[A-Za-z0-9][A-Za-z0-9 .,_-]{0,31}", 0..=6),
        prop::collection::vec(arb_plan_thread(), 0..=4),
    )
        .prop_map(|(title, line, tasks, threads)| SwarmPlan {
            goal: PlanGoal { title, line },
            tasks,
            threads,
            tracks: Vec::new(),
        })
}

fn arb_invalid_member_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        "[ \t\n]{1,5}",
        Just("all".to_owned()),
        "[A-Z][A-Za-z0-9]{1,10}",
        "-[a-z0-9]{1,8}",
        "_[a-z0-9]{1,8}",
        "[a-z]{1,6} [a-z]{1,6}",
        "[a-z]{25,32}",
    ]
}

fn arb_valid_model() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9._:/-]{2,20}"
}

fn arb_blank_model() -> impl Strategy<Value = String> {
    prop_oneof![Just(String::new()), "[ \t\r\n]{1,6}"]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        rng_seed: RngSeed::Fixed(0x5EED_0004_CC01_0001),
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        .. ProptestConfig::default()
    })]

    #[test]
    fn inv_cc1_prop_arbitrary_valid_plans_roundtrip_and_reject_workers(
        coord_plan in arb_swarm_plan(),
        worker_plan in arb_swarm_plan(),
    ) {
        let sh = shared();
        sh.rt.block_on(async {
            let res = sh.h.mcp_call(
                &sh.h.coord_token,
                "swarm",
                json!({ "action": "plan", "plan": coord_plan }),
            ).await;
            prop_assert_eq!(&res["result"]["isError"], &json!(false));

            let disk = sh.h.read_disk_plan();
            prop_assert_eq!(&disk, &coord_plan);

            let (status, api_val) = sh.h.get_plan().await;
            prop_assert_eq!(status, StatusCode::OK);
            let api_plan: SwarmPlan = serde_json::from_value(api_val).expect("SwarmPlan");
            prop_assert_eq!(&api_plan, &coord_plan);

            // Non-coordinator attempt MUST fail and leave plan.json intact.
            let denied = sh.h.mcp_call(
                &sh.worker_token,
                "swarm",
                json!({ "action": "plan", "plan": worker_plan }),
            ).await;
            prop_assert_eq!(&denied["result"]["isError"], &json!(true));
            prop_assert_eq!(sh.h.read_disk_plan(), coord_plan);
            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 40,
        rng_seed: RngSeed::Fixed(0x5EED_0004_CC02_0002),
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        .. ProptestConfig::default()
    })]

    #[test]
    fn inv_cc2_prop_worker_control_status_contract(
        bad_name in arb_invalid_member_name(),
        unknown_suffix in "[a-z0-9]{4,10}",
        new_model in arb_valid_model(),
        blank_model in arb_blank_model(),
    ) {
        let sh = shared();
        let seq = sh.counter.fetch_add(1, Ordering::Relaxed);
        let wname = format!("pw-{seq}");
        let unknown_name = format!("unk-{unknown_suffix}");

        sh.rt.block_on(async {
            // Invalid names -> 400 on both endpoints.
            prop_assert_eq!(
                sh.h.post_kill(json!({ "name": bad_name })).await.status(),
                StatusCode::BAD_REQUEST
            );
            prop_assert_eq!(
                sh.h.post_model(json!({ "name": bad_name, "model": new_model })).await.status(),
                StatusCode::BAD_REQUEST
            );

            // Unknown valid names -> 404 on both endpoints.
            prop_assert_eq!(
                sh.h.post_kill(json!({ "name": unknown_name })).await.status(),
                StatusCode::NOT_FOUND
            );
            prop_assert_eq!(
                sh.h.post_model(json!({ "name": unknown_name, "model": new_model })).await.status(),
                StatusCode::NOT_FOUND
            );

            // Coordinator kill -> 400.
            prop_assert_eq!(
                sh.h.post_kill(json!({ "name": "coordinator" })).await.status(),
                StatusCode::BAD_REQUEST
            );

            // Spawn fresh worker (starts `working`): model switch -> 409 Conflict.
            let _ = sh.h.add_worker(&wname, RoleId::Builder);
            prop_assert_eq!(
                sh.h.post_model(json!({ "name": wname, "model": new_model })).await.status(),
                StatusCode::CONFLICT
            );

            // Park to `waiting`: blank model -> 400, valid model -> 200 and reflected on /board.
            sh.h.park_worker(&wname);
            prop_assert_eq!(
                sh.h.post_model(json!({ "name": wname, "model": blank_model })).await.status(),
                StatusCode::BAD_REQUEST
            );
            prop_assert_eq!(
                sh.h.post_model(json!({ "name": wname, "model": new_model })).await.status(),
                StatusCode::OK
            );
            let board = sh.h.get_board().await;
            prop_assert_eq!(find_member(&board, &wname)["model"].as_str(), Some(new_model.as_str()));

            // Kill -> 200 & board `killed`; subsequent kill and model switch -> 400.
            prop_assert_eq!(
                sh.h.post_kill(json!({ "name": wname })).await.status(),
                StatusCode::OK
            );
            let board = sh.h.get_board().await;
            prop_assert_eq!(find_member(&board, &wname)["state"].as_str(), Some("killed"));
            prop_assert_eq!(
                sh.h.post_kill(json!({ "name": wname })).await.status(),
                StatusCode::BAD_REQUEST
            );
            prop_assert_eq!(
                sh.h.post_model(json!({ "name": wname, "model": "after-kill" })).await.status(),
                StatusCode::BAD_REQUEST
            );
            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        rng_seed: RngSeed::Fixed(0x5EED_0004_CC03_0003),
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        .. ProptestConfig::default()
    })]

    #[test]
    fn inv_cc3_prop_activity_ring_buffer_bounded_fifo_and_isolated(
        n_a in 0usize..=140,
        n_b in 0usize..=140,
        n_c in 0usize..=140,
        kind_tag in prop_oneof!["tool", "shell", "edit", "thought", "rpc"],
    ) {
        let sh = shared();
        let run_id = sh.counter.fetch_add(1, Ordering::Relaxed);
        let members = [
            (MemberName::parse_any(&format!("ra-{run_id}")).unwrap(), n_a),
            (MemberName::parse_any(&format!("rb-{run_id}")).unwrap(), n_b),
            (MemberName::parse_any(&format!("rc-{run_id}")).unwrap(), n_c),
        ];

        // Interleave emissions across all three members to test strict isolation.
        let max_n = n_a.max(n_b).max(n_c);
        let mut expected: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (m, _) in &members {
            expected.insert(m.as_str().to_owned(), Vec::new());
        }

        for step in 0..max_n {
            for (m, count) in &members {
                if step < *count {
                    let kind = format!("{kind_tag}-{}", step % 3);
                    let summary = format!("{}-step-{step}", m.as_str());
                    sh.h.broker.emit_activity(m.clone(), kind.clone(), summary.clone());
                    expected
                        .get_mut(m.as_str())
                        .expect("member bucket")
                        .push((kind, summary));
                }
            }
        }

        let board = sh.rt.block_on(sh.h.get_board());
        let activity = board["activity"]
            .as_object()
            .expect("GET /board must include top-level 'activity' object");

        for (m, count) in &members {
            let name = m.as_str();
            let full = &expected[name];
            let keep = (*count).min(50);
            let tail = &full[full.len() - keep..];

            if *count == 0 {
                let len = activity
                    .get(name)
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                prop_assert_eq!(len, 0, "member {} with 0 emissions must have 0 entries", name);
                continue;
            }

            let arr = activity
                .get(name)
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("missing activity array for {name}"));
            prop_assert_eq!(
                arr.len(),
                keep,
                "member {} length mismatch (emitted {}, expected {})",
                name,
                count,
                keep
            );

            for (entry, (exp_kind, exp_summary)) in arr.iter().zip(tail.iter()) {
                prop_assert_eq!(entry["kind"].as_str(), Some(exp_kind.as_str()));
                prop_assert_eq!(entry["summary"].as_str(), Some(exp_summary.as_str()));
                let ts = entry["timestamp_utc"].as_str().unwrap_or_default();
                prop_assert!(
                    chrono::DateTime::parse_from_rfc3339(ts).is_ok(),
                    "invalid RFC3339 timestamp_utc: {:?}",
                    ts
                );
            }
        }
    }
}
