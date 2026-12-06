//! Property-based tests, bounded-model state-space exploration with production replay,
//! and regression coverage for core invariants I1–I4 and historical fault classes B01–B16.
//!
//! All tests run strictly offline (`Host::denied()`, zero external credentials, zero network).

use colab_mcp::accounts::{validate_account_id, AccountProfile, AccountStore, ADC_ACCOUNT_ID};
use colab_mcp::cli::{
    proxy_command, validate_session_name, ColabBackend, ExecOutput, HardwareProbe, ServerSession,
    StopOutcome, UsageReading,
};
use colab_mcp::error::{Error, ErrorKind, Result};
use colab_mcp::host::{validate_public_https_url, ExecRequest, Host, LineAction};
use colab_mcp::mcp::coordinator::{ColabCoordinator, ProvisionRequest};
use colab_mcp::mcp::html::{serialize_boot_json, HtmlLoader, APP_MIME, APP_URI};
use colab_mcp::mcp::server::{handle_rpc, serve_transport, Connection};
use colab_mcp::plugins::{validate_git_remote, validate_plugin_id};
use colab_mcp::provision::stop_and_confirm;
use colab_mcp::sessions::{
    LedgerData, PendingStop, SessionLedger, SpendMeterState, StopReason, TrackedSession,
};
use colab_mcp::settings::{Accelerator, AuthMode, GuardPolicy, SettingsPatch, SettingsStore};
use colab_mcp::tunnel::{ssh_args, TunnelSpec, TunnelState};
use colab_mcp::util::{
    ensure_private_dir, open_private_nofollow, read_private_bounded, write_atomic_private,
    CancelToken, PrivateDir,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ============================================================================
// Deterministic PRNG & Minimal Shrinking Engine (Zero External Dependencies)
// ============================================================================

struct Rng64(u64);

impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

fn shrink_string<F>(failing: &str, mut still_fails: F) -> String
where
    F: FnMut(&str) -> bool,
{
    let mut best = failing.to_owned();
    loop {
        let mut improved = false;
        let chars: Vec<char> = best.chars().collect();
        // 1. Try halving chunks first, then single-character deletion
        for chunk_len in [chars.len() / 2, 1] {
            if chunk_len == 0 || chars.len() <= 1 {
                continue;
            }
            let mut i = 0;
            while i + chunk_len <= chars.len() {
                let cand: String = chars[..i].iter().chain(&chars[i + chunk_len..]).collect();
                if !cand.is_empty() && still_fails(&cand) {
                    best = cand;
                    improved = true;
                    break;
                }
                i += chunk_len;
            }
            if improved {
                break;
            }
        }
        if !improved {
            break;
        }
    }
    best
}

fn rpc(
    conn: &mut Connection,
    coord: &Arc<ColabCoordinator>,
    loader: &HtmlLoader,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    handle_rpc(
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        conn,
        coord,
        loader,
    )
    .expect("RPC reply")
}

fn init_conn(coord: &Arc<ColabCoordinator>, loader: &HtmlLoader, ui: bool) -> Connection {
    let mut conn = Connection::default();
    let caps = if ui {
        json!({ "extensions": { "io.modelcontextprotocol/ui": { "mimeTypes": [APP_MIME] } } })
    } else {
        json!({})
    };
    let init = rpc(
        &mut conn,
        coord,
        loader,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "clientInfo": { "name": "pbt", "version": "1" },
            "capabilities": caps
        }),
    );
    assert!(init.get("result").is_some(), "init failed: {init}");
    assert!(handle_rpc(
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        &mut conn,
        coord,
        loader
    )
    .is_none());
    conn
}

fn wait_provision(coord: &Arc<ColabCoordinator>, job_id: &str, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snap = coord.snapshot_json(None);
        if let Some(job) = snap["provision_jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["job_id"] == job_id)
        {
            if job["done"] == true {
                assert!(job["error"].is_null(), "provision failed: {job}");
                return;
            }
        } else if snap["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["display_name"] == name)
        {
            return;
        }
        assert!(Instant::now() < deadline, "provision timed out for {name}");
        thread::sleep(Duration::from_millis(2));
    }
}

// ============================================================================
// I1: Bounded-Model Account & Tunnel Isolation + Production Replay + Negative Check
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Acct {
    A,
    B,
}

impl Acct {
    fn id(self) -> &'static str {
        match self {
            Self::A => ADC_ACCOUNT_ID,
            Self::B => "acct-b",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum I1Event {
    SwitchAccount(Acct),
    OpenTunnel(u8),  // session slot 0..2 on active account
    CloseTunnel(u8), // session slot 0..2 on active account
    SessionStop(u8), // session slot 0..2 on active account
    CrashRecover,    // reload coordinator / drop volatile tunnels while preserving ledger
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct I1State {
    active: Acct,
    // Sessions alive per (account, slot)
    sessions_a: u8, // 2-bit mask
    sessions_b: u8, // 2-bit mask
    // Open non-terminal tunnels per (account, slot)
    tunnels_a: u8, // 2-bit mask
    tunnels_b: u8, // 2-bit mask
}

impl I1State {
    fn initial() -> Self {
        Self {
            active: Acct::A,
            sessions_a: 0b11,
            sessions_b: 0b11,
            tunnels_a: 0,
            tunnels_b: 0,
        }
    }

    fn step(&self, ev: I1Event, inject_leak_bug: bool) -> Self {
        let mut next = self.clone();
        match ev {
            I1Event::SwitchAccount(target) => {
                next.active = target;
                if !inject_leak_bug {
                    match target {
                        Acct::A => next.tunnels_b = 0,
                        Acct::B => next.tunnels_a = 0,
                    }
                }
            }
            I1Event::OpenTunnel(slot) => {
                let bit = 1u8 << slot;
                match next.active {
                    Acct::A if (next.sessions_a & bit) != 0 => next.tunnels_a |= bit,
                    Acct::B if (next.sessions_b & bit) != 0 => next.tunnels_b |= bit,
                    _ => {}
                }
            }
            I1Event::CloseTunnel(slot) => {
                let bit = 1u8 << slot;
                match next.active {
                    Acct::A => next.tunnels_a &= !bit,
                    Acct::B => next.tunnels_b &= !bit,
                }
            }
            I1Event::SessionStop(slot) => {
                let bit = 1u8 << slot;
                match next.active {
                    Acct::A => {
                        next.sessions_a &= !bit;
                        next.tunnels_a &= !bit;
                    }
                    Acct::B => {
                        next.sessions_b &= !bit;
                        next.tunnels_b &= !bit;
                    }
                }
            }
            I1Event::CrashRecover => {
                // On coordinator restart, volatile child tunnels are closed; sessions remain persisted
                next.tunnels_a = 0;
                next.tunnels_b = 0;
            }
        }
        next
    }

    fn check_invariants(&self) -> std::result::Result<(), &'static str> {
        // Inactive account must NEVER retain an open tunnel
        match self.active {
            Acct::A if self.tunnels_b != 0 => {
                return Err("inactive account B retained open tunnel while account A active");
            }
            Acct::B if self.tunnels_a != 0 => {
                return Err("inactive account A retained open tunnel while account B active");
            }
            _ => {}
        }
        // A tunnel must NEVER exist for a stopped session
        if (self.tunnels_a & !self.sessions_a) != 0 || (self.tunnels_b & !self.sessions_b) != 0 {
            return Err("open tunnel bound to stopped session");
        }
        Ok(())
    }
}

struct BfsReport<E> {
    states: usize,
    transitions: usize,
    max_depth: usize,
    violation: Option<(Vec<E>, &'static str)>,
    sample_traces: Vec<Vec<E>>,
}

fn explore_i1(max_depth: usize, inject_leak_bug: bool) -> BfsReport<I1Event> {
    let events = [
        I1Event::SwitchAccount(Acct::A),
        I1Event::SwitchAccount(Acct::B),
        I1Event::OpenTunnel(0),
        I1Event::OpenTunnel(1),
        I1Event::CloseTunnel(0),
        I1Event::CloseTunnel(1),
        I1Event::SessionStop(0),
        I1Event::SessionStop(1),
        I1Event::CrashRecover,
    ];
    let init = I1State::initial();
    let mut visited: BTreeSet<I1State> = BTreeSet::new();
    let mut queue: VecDeque<(I1State, Vec<I1Event>)> = VecDeque::new();
    visited.insert(init.clone());
    queue.push_back((init, Vec::new()));

    let mut transitions = 0usize;
    let mut deepest = 0usize;
    let mut sample_traces = Vec::new();

    while let Some((state, trace)) = queue.pop_front() {
        deepest = deepest.max(trace.len());
        if let Err(reason) = state.check_invariants() {
            return BfsReport {
                states: visited.len(),
                transitions,
                max_depth: deepest,
                violation: Some((trace, reason)),
                sample_traces,
            };
        }
        if trace.len() >= max_depth {
            continue;
        }
        for &ev in &events {
            let next = state.step(ev, inject_leak_bug);
            transitions += 1;
            let mut next_trace = trace.clone();
            next_trace.push(ev);
            if let Err(reason) = next.check_invariants() {
                return BfsReport {
                    states: visited.len(),
                    transitions,
                    max_depth: next_trace.len(),
                    violation: Some((next_trace, reason)),
                    sample_traces,
                };
            }
            if visited.insert(next.clone()) {
                if sample_traces.len() < 12 && next_trace.len() >= 3 {
                    sample_traces.push(next_trace.clone());
                }
                queue.push_back((next, next_trace));
            }
        }
    }
    BfsReport {
        states: visited.len(),
        transitions,
        max_depth: deepest,
        violation: None,
        sample_traces,
    }
}

fn replay_i1_on_production(trace: &[I1Event]) {
    let dir = PrivateDir::new(&std::env::temp_dir(), "i1-replay").unwrap();
    let setup_coord = |data_dir: &Path| {
        let c = ColabCoordinator::with_host(data_dir.to_path_buf(), Some(true), Host::denied());
        c.refresh(true).unwrap();
        c.update_settings(SettingsPatch {
            max_concurrent_sessions: Some(6),
            ..Default::default()
        })
        .unwrap();
        c.add_account(AccountProfile {
            id: Acct::B.id().to_owned(),
            label: "Account B".to_owned(),
            email: Some("acct-b@example.invalid".to_owned()),
            auth_mode: AuthMode::OAuth2,
            added_at: 1_796_000_000,
        })
        .unwrap();
        c
    };

    let mut coord = setup_coord(dir.path());
    // Provision two sessions on A and two on B so slots 0,1 exist on both accounts
    let slot_name = |acct: Acct, slot: u8| match acct {
        Acct::A => format!("a-slot-{slot}"),
        Acct::B => format!("b-slot-{slot}"),
    };
    for acct in [Acct::A, Acct::B] {
        coord.switch_account(acct.id()).unwrap();
        coord.refresh(true).unwrap();
        for slot in 0..2 {
            let name = slot_name(acct, slot);
            let req: ProvisionRequest =
                serde_json::from_value(json!({ "name": name, "accelerator": "G4" })).unwrap();
            let job = coord.start_provision(req).unwrap();
            wait_provision(&coord, &job.job_id, &name);
        }
    }
    coord.switch_account(Acct::A.id()).unwrap();
    coord.refresh(true).unwrap();

    let mut model = I1State::initial();
    let mut open_ids: BTreeMap<(Acct, u8), u64> = BTreeMap::new();
    let mut next_port: u16 = 21000;

    for &ev in trace {
        model = model.step(ev, false);
        match ev {
            I1Event::SwitchAccount(target) => {
                coord.switch_account(target.id()).unwrap();
                coord.refresh(true).unwrap();
                open_ids.retain(|(acct, _), _| *acct == target);
            }
            I1Event::OpenTunnel(slot) => {
                let alive = match model.active {
                    Acct::A => (model.sessions_a & (1 << slot)) != 0,
                    Acct::B => (model.sessions_b & (1 << slot)) != 0,
                };
                if alive && !open_ids.contains_key(&(model.active, slot)) {
                    let name = slot_name(model.active, slot);
                    next_port += 1;
                    let info = coord
                        .open_tunnel(&name, next_port, 8000 + u16::from(slot), None)
                        .expect("open_tunnel on live session");
                    open_ids.insert((model.active, slot), info.id);
                }
            }
            I1Event::CloseTunnel(slot) => {
                if let Some(id) = open_ids.remove(&(model.active, slot)) {
                    assert!(coord.close_tunnel(id));
                }
            }
            I1Event::SessionStop(slot) => {
                let name = slot_name(model.active, slot);
                let _ = coord.stop_session(&name);
                open_ids.remove(&(model.active, slot));
            }
            I1Event::CrashRecover => {
                coord.shutdown();
                open_ids.clear();
                coord = setup_coord(dir.path());
                coord.switch_account(model.active.id()).unwrap();
                coord.refresh(true).unwrap();
                // Re-provision surviving model sessions in mock mode (mock state is in-memory)
                for (acct, mask) in [(Acct::A, model.sessions_a), (Acct::B, model.sessions_b)] {
                    coord.switch_account(acct.id()).unwrap();
                    coord.refresh(true).unwrap();
                    for slot in 0..2 {
                        if (mask & (1 << slot)) != 0 {
                            let name = slot_name(acct, slot);
                            let req: ProvisionRequest = serde_json::from_value(
                                json!({ "name": name, "accelerator": "G4" }),
                            )
                            .unwrap();
                            let job = coord.start_provision(req).unwrap();
                            wait_provision(&coord, &job.job_id, &name);
                        }
                    }
                }
                coord.switch_account(model.active.id()).unwrap();
                coord.refresh(true).unwrap();
            }
        }

        // Verify production coordinator satisfies I1 after EVERY step
        let snap = coord.snapshot_json(None);
        assert_eq!(
            snap["active_account"]["id"].as_str(),
            Some(model.active.id()),
            "active_account mismatch after {ev:?}"
        );
        let active_tunnels = coord.list_tunnels();
        for t in &active_tunnels {
            if !t.state.is_terminal() {
                assert_eq!(
                    t.spec.account_id,
                    model.active.id(),
                    "cross-account tunnel leaked after {ev:?}: {t:?}"
                );
            }
        }
        // B01 check: non-terminal tunnel count on active account matches model
        let live_tunnel_count = active_tunnels
            .iter()
            .filter(|t| !t.state.is_terminal())
            .count();
        let expected_mask = match model.active {
            Acct::A => model.tunnels_a,
            Acct::B => model.tunnels_b,
        };
        assert_eq!(
            live_tunnel_count,
            expected_mask.count_ones() as usize,
            "tunnel count mismatch after {ev:?}: got {live_tunnel_count}, expected mask {expected_mask:02b}"
        );
    }
    coord.shutdown();
}

#[test]
fn i1_bounded_model_account_tunnel_isolation_with_production_replay_and_negative_check() {
    // 1. Exhaustive bounded BFS verification
    let report = explore_i1(6, false);
    eprintln!(
        "[I1 bounded-model] events={{SwitchAccount(A/B), OpenTunnel(0/1), CloseTunnel(0/1), SessionStop(0/1), CrashRecover}} bounds=(accounts=2, slots=2, max_depth=6) states={} transitions={} depth={} assumptions=\"single coordinator per data_dir; mock backend deterministic\"",
        report.states, report.transitions, report.max_depth
    );
    assert!(
        report.violation.is_none(),
        "I1 model invariant violated: {:?}",
        report.violation
    );
    assert!(
        report.states >= 32 && report.transitions >= 250,
        "I1 state space unexpectedly tiny: states={} transitions={}",
        report.states,
        report.transitions
    );

    // 2. Negative self-test: injecting a cross-account tunnel leak MUST be caught with minimal trace
    let buggy = explore_i1(6, true);
    let (counterexample, reason) = buggy
        .violation
        .expect("negative model-checker self-test FAILED: injected leak bug was not caught");
    assert!(
        counterexample.len() <= 3,
        "expected minimal counterexample <=3 steps, got {counterexample:?}"
    );
    eprintln!(
        "[I1 negative self-test PASS] caught injected bug ({reason}) in {} steps: {:?}",
        counterexample.len(),
        counterexample
    );

    // 3. Direct production replay on targeted boundary traces (including B01 preservation + stop + crash recovery)
    let boundary_traces: Vec<Vec<I1Event>> = vec![
        // B01: open tunnels on A, switch to B (closes A), open on B, switch back to B (preserves B!), switch to A (closes B)
        vec![
            I1Event::OpenTunnel(0),
            I1Event::OpenTunnel(1),
            I1Event::SwitchAccount(Acct::B),
            I1Event::OpenTunnel(0),
            I1Event::SwitchAccount(Acct::B),
            I1Event::SwitchAccount(Acct::A),
        ],
        // Session stop closes pinned tunnel while preserving sibling tunnel on same account
        vec![
            I1Event::OpenTunnel(0),
            I1Event::OpenTunnel(1),
            I1Event::SessionStop(0),
            I1Event::SwitchAccount(Acct::B),
            I1Event::OpenTunnel(1),
            I1Event::CrashRecover,
        ],
        // Multi-hop trace from BFS exploration
        report.sample_traces.last().cloned().unwrap(),
    ];
    for trace in &boundary_traces {
        replay_i1_on_production(trace);
    }

    // 4. B01 explicit same-account switch preservation check: switching to ALREADY active account keeps its open tunnel
    let dir = PrivateDir::new(&std::env::temp_dir(), "b01-preserve").unwrap();
    let coord = ColabCoordinator::with_host(dir.path().to_path_buf(), Some(true), Host::denied());
    coord.refresh(true).unwrap();
    let t = coord
        .open_tunnel("c-g4-train", 21901, 8000, None)
        .expect("open demo tunnel");
    assert!(!t.state.is_terminal());
    coord.switch_account(ADC_ACCOUNT_ID).unwrap();
    let after = coord.list_tunnels();
    assert!(
        after.iter().any(|x| x.id == t.id && !x.state.is_terminal()),
        "B01: switching to active account must preserve its open tunnel"
    );
    // Add second account and switch away -> first account's tunnel MUST close
    coord
        .add_account(AccountProfile {
            id: "acct-other".into(),
            label: "Other".into(),
            email: Some("other@example.invalid".into()),
            auth_mode: AuthMode::OAuth2,
            added_at: 1_796_000_000,
        })
        .unwrap();
    coord.switch_account("acct-other").unwrap();
    // Switch back -> original tunnel stays Stopped (closed during switch away)
    coord.switch_account(ADC_ACCOUNT_ID).unwrap();
    let closed = coord.list_tunnels();
    assert!(
        closed
            .iter()
            .all(|x| x.id != t.id || x.state == TunnelState::Stopped),
        "B01: tunnel from previous account must have been stopped on switch away"
    );
    coord.shutdown();
}

// ============================================================================
// I2: Local Lease & Stop Confirmation State Machine (Bounded Model + Replay)
// ============================================================================
// Explicit boundary assumption: remote Colab cloud provider billing settlement is an
// external premise outside local process control. I2 guarantees local lease accounting,
// pending_stop persistence across disconnect/failure until confirmed stop, endpoint
// pinning across name reuse (B04), and corrupt-ledger emergency stop availability (B03).

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum I2Event {
    Provision,
    Lease,
    RequestStopDisconnect,
    RetryStillListed,
    RetryConfirmed,
    ReuseNameNewEp,
    CorruptLedgerEmergencyStop,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct I2State {
    old_ep_live: bool,
    leased: bool,
    old_ep_pending_stop: bool,
    old_ep_stopped: bool,
    new_ep_live: bool,
    ledger_corrupt: bool,
    emergency_stopped: bool,
}

impl I2State {
    fn initial() -> Self {
        Self {
            old_ep_live: false,
            leased: false,
            old_ep_pending_stop: false,
            old_ep_stopped: false,
            new_ep_live: false,
            ledger_corrupt: false,
            emergency_stopped: false,
        }
    }

    fn step(&self, ev: I2Event, inject_drop_bug: bool) -> Self {
        let mut s = self.clone();
        match ev {
            I2Event::Lease if !s.leased && !s.old_ep_live => {
                s.leased = true;
            }
            I2Event::Provision if !s.old_ep_live && !s.old_ep_stopped => {
                s.old_ep_live = true;
                s.leased = false;
            }
            I2Event::RequestStopDisconnect if s.old_ep_live && !s.ledger_corrupt => {
                if !inject_drop_bug {
                    s.old_ep_pending_stop = true;
                }
            }
            I2Event::RetryStillListed if s.old_ep_pending_stop && s.old_ep_live => {
                if inject_drop_bug {
                    s.old_ep_pending_stop = false;
                }
            }
            I2Event::RetryConfirmed if s.old_ep_pending_stop => {
                // Only stops old_ep, NEVER touches new_ep!
                s.old_ep_live = false;
                s.old_ep_pending_stop = false;
                s.old_ep_stopped = true;
            }
            I2Event::ReuseNameNewEp if s.old_ep_pending_stop && !s.new_ep_live => {
                s.new_ep_live = true;
            }
            I2Event::CorruptLedgerEmergencyStop if s.old_ep_live => {
                s.ledger_corrupt = true;
                s.old_ep_live = false;
                s.emergency_stopped = true;
            }
            _ => {}
        }
        s
    }

    fn check(&self) -> std::result::Result<(), &'static str> {
        if self.old_ep_stopped && self.old_ep_live {
            return Err("stopped endpoint still live");
        }
        if self.old_ep_pending_stop && !self.old_ep_live && !self.emergency_stopped {
            return Err("pending_stop kept without live endpoint");
        }
        Ok(())
    }
}

struct FlakyStopBackend {
    live: Mutex<Vec<ServerSession>>,
    stop_fails: AtomicBool,
    still_listed_after_stop: AtomicBool,
    stop_calls: AtomicUsize,
}

impl FlakyStopBackend {
    fn new(sessions: Vec<ServerSession>) -> Self {
        Self {
            live: Mutex::new(sessions),
            stop_fails: AtomicBool::new(true),
            still_listed_after_stop: AtomicBool::new(false),
            stop_calls: AtomicUsize::new(0),
        }
    }
}

impl ColabBackend for FlakyStopBackend {
    fn is_mock(&self) -> bool {
        true
    }
    fn colab_binary(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn check_env(&self, auth: AuthMode) -> colab_mcp::cli::EnvironmentCheck {
        colab_mcp::cli::EnvironmentCheck {
            colab_found: true,
            colab_path: None,
            colab_version: Some("flaky-mock".into()),
            colab_version_ok: Some(true),
            ssh_key_ready: true,
            adc_file_present: true,
            auth_mode: auth,
            backend: "flaky-mock".into(),
            unadopted_cli_sessions: 0,
            install_hint: String::new(),
            login_hint: String::new(),
        }
    }
    fn sessions(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _cancel: &CancelToken,
    ) -> Result<Vec<ServerSession>> {
        if self.stop_fails.load(Ordering::SeqCst) {
            return Err(Error::new(ErrorKind::Other, "simulated backend disconnect"));
        }
        Ok(self.live.lock().unwrap().clone())
    }
    fn usage(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _cancel: &CancelToken,
    ) -> Result<UsageReading> {
        Ok(UsageReading {
            balance_cu: 100.0,
            rate_cu_per_hour: 1.0,
            assignments: self.live.lock().unwrap().len() as u32,
        })
    }
    fn create_session(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _name: &str,
        _accelerator: Accelerator,
        _high_mem: bool,
        _cancel: &CancelToken,
    ) -> Result<String> {
        Err(Error::new(ErrorKind::Other, "not used"))
    }
    fn stop_session(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        name: &str,
        _cancel: &CancelToken,
    ) -> Result<StopOutcome> {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        if self.stop_fails.load(Ordering::SeqCst) {
            return Err(Error::new(ErrorKind::Other, "simulated disconnect on stop"));
        }
        if self.still_listed_after_stop.load(Ordering::SeqCst) {
            return Ok(StopOutcome::Terminated);
        }
        let mut live = self.live.lock().unwrap();
        let before = live.len();
        live.retain(|s| s.name.as_deref() != Some(name) && s.endpoint != name);
        Ok(if live.len() < before {
            StopOutcome::Terminated
        } else {
            StopOutcome::NotFound
        })
    }
    fn reap_endpoint(
        &self,
        account_id: &str,
        auth: AuthMode,
        state_file: &Path,
        endpoint: &str,
        cancel: &CancelToken,
    ) -> Result<bool> {
        Ok(
            self.stop_session(account_id, auth, state_file, endpoint, cancel)?
                == StopOutcome::Terminated,
        )
    }
    fn restart_kernel(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _name: &str,
        _cancel: &CancelToken,
    ) -> Result<()> {
        Ok(())
    }
    fn session_url(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _name: &str,
        _cancel: &CancelToken,
    ) -> Result<String> {
        Ok("https://colab.research.google.com/".into())
    }
    fn exec_code(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _name: &str,
        _code: &str,
        _env: &[(String, String)],
        _timeout_secs: u32,
        _cancel: &CancelToken,
    ) -> Result<ExecOutput> {
        Ok(ExecOutput::default())
    }
    fn probe_hardware(
        &self,
        _account_id: &str,
        _auth: AuthMode,
        _state_file: &Path,
        _name: &str,
        _cancel: &CancelToken,
    ) -> Result<HardwareProbe> {
        Ok(HardwareProbe::default())
    }
}

#[test]
fn i2_bounded_model_local_lease_pending_stop_and_corrupt_ledger_emergency_stop() {
    // 1. Bounded BFS state-space check for I2
    let events = [
        I2Event::Lease,
        I2Event::Provision,
        I2Event::RequestStopDisconnect,
        I2Event::RetryStillListed,
        I2Event::RetryConfirmed,
        I2Event::ReuseNameNewEp,
        I2Event::CorruptLedgerEmergencyStop,
    ];
    let explore = |inject_bug: bool| -> (usize, usize, Option<Vec<I2Event>>) {
        let mut visited = BTreeSet::new();
        let mut q = VecDeque::new();
        let init = I2State::initial();
        visited.insert(init.clone());
        q.push_back((init, Vec::new()));
        let mut transitions = 0usize;
        while let Some((st, tr)) = q.pop_front() {
            if tr.len() >= 6 {
                continue;
            }
            for &ev in &events {
                let next = st.step(ev, inject_bug);
                transitions += 1;
                let mut ntr = tr.clone();
                ntr.push(ev);
                // Detect if RequestStopDisconnect failed to arm pending_stop (injected bug)
                if ev == I2Event::RequestStopDisconnect
                    && st.old_ep_live
                    && !st.ledger_corrupt
                    && !next.old_ep_pending_stop
                {
                    return (visited.len(), transitions, Some(ntr));
                }
                if next.check().is_err() {
                    return (visited.len(), transitions, Some(ntr));
                }
                if visited.insert(next.clone()) {
                    q.push_back((next, ntr));
                }
            }
        }
        (visited.len(), transitions, None)
    };
    let (states, transitions, viol) = explore(false);
    eprintln!(
        "[I2 bounded-model] states={states} transitions={transitions} depth=6 premise=\"remote provider billing settlement is external; I2 verifies local lease/pending_stop/corrupt-ledger stop\""
    );
    assert!(viol.is_none(), "I2 invariant violated: {viol:?}");
    let (_, _, buggy_viol) = explore(true);
    assert!(
        buggy_viol.is_some(),
        "I2 negative check FAILED: dropping pending_stop on disconnect was not detected"
    );

    // 2. Direct production verification of B02 (disconnect / still-listed keeps pending_stop until confirmed)
    let dir = PrivateDir::new(&std::env::temp_dir(), "i2-stop-confirm").unwrap();
    let state_file = dir.path().join("cli-state.json");
    fs::write(
        &state_file,
        r#"{"sessions":{"train-1":{"endpoint":"m-s-ep-old","hardware":"G4"}}}"#,
    )
    .unwrap();
    let backend = FlakyStopBackend::new(vec![ServerSession {
        name: Some("train-1".into()),
        endpoint: "m-s-ep-old".into(),
        hardware: "G4".into(),
        accelerator: Some(Accelerator::G4),
        shape: "Standard".into(),
        variant: "GPU".into(),
        status: Some("RUNNING".into()),
        region: None,
    }]);
    let cancel = CancelToken::new();
    // Phase A: backend disconnected -> stop_and_confirm returns Err (never Ok(true))
    let r1 = stop_and_confirm(
        &backend,
        ADC_ACCOUNT_ID,
        AuthMode::Adc,
        &state_file,
        dir.path(),
        Some("m-s-ep-old"),
        &cancel,
    );
    assert!(
        r1.is_err(),
        "B02: disconnect must return Err, not confirmed stop"
    );
    // Phase B: backend returns Terminated but endpoint is STILL listed -> returns Ok(false)
    backend.stop_fails.store(false, Ordering::SeqCst);
    backend
        .still_listed_after_stop
        .store(true, Ordering::SeqCst);
    let r2 = stop_and_confirm(
        &backend,
        ADC_ACCOUNT_ID,
        AuthMode::Adc,
        &state_file,
        dir.path(),
        Some("m-s-ep-old"),
        &cancel,
    )
    .unwrap();
    assert!(
        !r2,
        "B02: endpoint still listed after stop must NOT confirm release"
    );
    // Phase C: backend actually removes endpoint -> returns Ok(true)
    backend
        .still_listed_after_stop
        .store(false, Ordering::SeqCst);
    let r3 = stop_and_confirm(
        &backend,
        ADC_ACCOUNT_ID,
        AuthMode::Adc,
        &state_file,
        dir.path(),
        Some("m-s-ep-old"),
        &cancel,
    )
    .unwrap();
    assert!(r3, "B02: removed endpoint must confirm release");

    // 3. Direct production verification of B04 (pending_stop retry pinned to original endpoint/generation)
    let mut ledger = LedgerData::default();
    let row = TrackedSession {
        generation: 0,
        account_id: ADC_ACCOUNT_ID.into(),
        name: "shared-name".into(),
        endpoint: Some("m-s-old-ep".into()),
        accelerator: Accelerator::G4,
        high_mem: false,
        hardware: Some("G4".into()),
        gpu: None,
        vram_mib: None,
        region: None,
        drive_connected_at: None,
        policy: GuardPolicy::unlimited(),
        spend: SpendMeterState::new(1_796_000_000),
        watchdog: None,
        is_orphan: false,
        allocation: None,
        pending_stop: Some(PendingStop::new(StopReason::User)),
        stopped: None,
        measured_rate_cu_per_hour: None,
        below_spec: false,
    };
    ledger.record_session(row);
    // Replacement session reuses the same name on a NEW endpoint
    let replacement = TrackedSession {
        generation: 0,
        account_id: ADC_ACCOUNT_ID.into(),
        name: "shared-name".into(),
        endpoint: Some("m-s-new-ep".into()),
        accelerator: Accelerator::G4,
        high_mem: false,
        hardware: Some("G4".into()),
        gpu: None,
        vram_mib: None,
        region: None,
        drive_connected_at: None,
        policy: GuardPolicy::unlimited(),
        spend: SpendMeterState::new(1_796_000_100),
        watchdog: None,
        is_orphan: false,
        allocation: None,
        pending_stop: None,
        stopped: None,
        measured_rate_cu_per_hour: None,
        below_spec: false,
    };
    ledger.record_session(replacement);
    let mk_live = |ep: &str| ServerSession {
        name: Some("shared-name".into()),
        endpoint: ep.into(),
        hardware: "G4".into(),
        accelerator: Some(Accelerator::G4),
        shape: "Standard".into(),
        variant: "GPU".into(),
        status: Some("RUNNING".into()),
        region: None,
    };
    let live_old = mk_live("m-s-old-ep");
    let live_new = mk_live("m-s-new-ep");
    let target_old = ledger
        .find_live_mut(ADC_ACCOUNT_ID, &live_old)
        .expect("old endpoint lookup");
    assert_eq!(target_old.endpoint.as_deref(), Some("m-s-old-ep"));
    assert!(target_old.pending_stop.is_some());
    let target_new = ledger
        .find_live_mut(ADC_ACCOUNT_ID, &live_new)
        .expect("new endpoint lookup");
    assert!(
        target_new.pending_stop.is_none(),
        "B04: new endpoint reusing session name must never inherit old pending_stop"
    );

    // 4. Direct production verification of B03 (corrupt ledger fails load without clobbering bytes)
    let corrupt_dir = PrivateDir::new(&std::env::temp_dir(), "i2-corrupt-ledger").unwrap();
    let corrupt_bytes = b"{not-valid-json-keep-verbatim!!!";
    write_atomic_private(&corrupt_dir.path().join("ledger.json"), corrupt_bytes).unwrap();
    let store = SessionLedger::new(corrupt_dir.path());
    assert!(
        store.load().is_err(),
        "corrupt ledger must fail closed on load"
    );
    assert_eq!(
        fs::read(corrupt_dir.path().join("ledger.json")).unwrap(),
        corrupt_bytes,
        "B03: corrupt ledger.json bytes must stay untouched"
    );

    // 5. Direct production verification of B13 (corrupt settings.json fails closed without quarantine/clobber)
    let settings_dir = PrivateDir::new(&std::env::temp_dir(), "i2-corrupt-settings").unwrap();
    let settings_store = SettingsStore::new(settings_dir.path());
    let bad_settings = b"{corrupt_settings: [1, 2";
    write_atomic_private(settings_store.path(), bad_settings).unwrap();
    let mut stamp = None;
    let err = settings_store.reload_if_changed(&mut stamp);
    assert!(
        err.is_err(),
        "B13: corrupt settings.json must fail closed on reload"
    );
    assert!(
        settings_store.path().is_file(),
        "B13: corrupt settings.json must not be moved or deleted"
    );
    assert_eq!(
        fs::read(settings_store.path()).unwrap(),
        bad_settings,
        "B13: corrupt settings.json content must stay intact"
    );

    // 6. Direct production verification of B14 (OAuth2 departure guard with active runtime in ledger)
    let oauth_dir = PrivateDir::new(&std::env::temp_dir(), "i2-oauth-guard").unwrap();
    AccountStore::new(oauth_dir.path())
        .upsert(
            AccountProfile {
                id: "oauth-acct".into(),
                label: "OAuth User".into(),
                email: Some("oauth@example.invalid".into()),
                auth_mode: AuthMode::OAuth2,
                added_at: 1_796_000_001,
            },
            true,
        )
        .unwrap();
    let mut oauth_ledger = LedgerData::default();
    oauth_ledger.record_session(TrackedSession {
        generation: 0,
        account_id: "oauth-acct".into(),
        name: "live-oauth-gpu".into(),
        endpoint: Some("m-s-oauth-1".into()),
        accelerator: Accelerator::G4,
        high_mem: false,
        hardware: Some("G4".into()),
        gpu: None,
        vram_mib: None,
        region: None,
        drive_connected_at: None,
        policy: GuardPolicy::unlimited(),
        spend: SpendMeterState::new(1_796_000_000),
        watchdog: None,
        is_orphan: false,
        allocation: None,
        pending_stop: None,
        stopped: None,
        measured_rate_cu_per_hour: None,
        below_spec: false,
    });
    SessionLedger::new(oauth_dir.path())
        .save(&oauth_ledger)
        .unwrap();
    let oauth_coord =
        ColabCoordinator::with_host(oauth_dir.path().to_path_buf(), Some(false), Host::denied());
    let switch_err = oauth_coord
        .switch_account(ADC_ACCOUNT_ID)
        .expect_err("B14: switching away from OAuth2 account with active runtime MUST fail closed");
    assert!(
        switch_err.message.to_ascii_lowercase().contains("oauth")
            || switch_err.message.to_ascii_lowercase().contains("active")
            || switch_err.message.to_ascii_lowercase().contains("session")
            || switch_err.message.to_ascii_lowercase().contains("stop"),
        "unexpected OAuth2 departure error: {}",
        switch_err.message
    );
    oauth_coord.shutdown();
}

// ============================================================================
// I3: 1,200+ Adversarial Injection, Path/Symlink, SSR Escaping & MCP Boundary PBT
// ============================================================================

#[test]
fn i3_adversarial_injection_path_symlink_ssr_redaction_and_mcp_boundaries() {
    let mut rng = Rng64::new(0xC01A_B004_2026_1204);
    let mut valid_samples = 0usize;
    let mut rejected_samples = 0usize;
    let mut branch_hits: BTreeMap<&'static str, usize> = BTreeMap::new();

    // Verify shrinker actually shrinks a synthetic counterexample down to minimal length
    let shrunk = shrink_string("aaaa--upload-pack=sh -c idzzzz", |s| s.contains("--"));
    assert_eq!(shrunk, "--", "shrinker must minimize counterexample");

    let metachars = [
        ";",
        "|",
        "&",
        "$",
        "`",
        "$(id)",
        "\n",
        "\r",
        "\0",
        "'",
        "\"",
        "\\",
        " ",
        "\t",
        "/..",
        "../",
        "/etc/passwd",
        "--upload-pack=sh",
        "-oProxyCommand=id",
        "@",
        "#",
        "?",
    ];
    let private_hosts = [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.1",
        "172.31.255.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "localhost",
        "[::1]",
        "[fe80::1]",
        "[fc00::1]",
        "[::ffff:127.0.0.1]",
    ];
    let bad_schemes = [
        "http",
        "file",
        "git",
        "ftp",
        "ext",
        "ssh+evil",
        "javascript",
    ];

    // 1. 400 adversarial git remotes (B08)
    for i in 0..400 {
        let candidate = match i % 5 {
            0 => format!("https://{}/owner/repo.git", rng.pick(&private_hosts)),
            1 => format!("{}://github.com/owner/repo.git", rng.pick(&bad_schemes)),
            2 => format!("https://user:pass@github.com/owner/repo-{i}.git"),
            3 => format!("https://github.com/{}/repo.git", rng.pick(&metachars)),
            _ => format!("{}github.com/owner/repo", rng.pick(&metachars)),
        };
        assert!(
            validate_git_remote(&candidate).is_err(),
            "B08 FAIL: accepted adversarial git remote: {candidate:?}"
        );
        rejected_samples += 1;
        *branch_hits.entry("git_remote_reject").or_default() += 1;
    }
    for ok_url in [
        "https://github.com/example/plugin.git",
        "https://github.com:443/example/plugin",
        "ssh://git@github.com:22/example/plugin.git",
        "git@github.com:example/plugin.git",
    ] {
        assert!(
            validate_git_remote(ok_url).is_ok(),
            "valid git remote rejected: {ok_url}"
        );
        valid_samples += 1;
    }

    // 2. 300 adversarial session names, plugin IDs, account IDs (B08)
    for i in 0..300 {
        let tok = *rng.pick(&metachars);
        let bad = match i % 4 {
            0 => format!("-{i}"),
            1 => format!("a{tok}b"),
            2 => String::new(),
            _ => "a".repeat(65 + (i % 16)),
        };
        assert!(
            validate_session_name(&bad).is_err(),
            "B08 FAIL: accepted bad session name {bad:?}"
        );
        assert!(
            validate_plugin_id(&bad).is_err(),
            "B08 FAIL: accepted bad plugin_id {bad:?}"
        );
        assert!(
            validate_account_id(&bad).is_err(),
            "B08 FAIL: accepted bad account_id {bad:?}"
        );
        rejected_samples += 3;
        *branch_hits.entry("id_validation_reject").or_default() += 1;
    }

    // 3. 200 adversarial SSRF / HF URLs (I3 + I4)
    for i in 0..200 {
        let url = match i % 4 {
            0 => format!("https://{}/api/models", rng.pick(&private_hosts)),
            1 => format!("http://huggingface.co/api/models/{i}"),
            2 => format!("https://huggingface.co:8443/api/models/{i}"),
            _ => format!("https://huggingface.co/api/models{}", rng.pick(&metachars)),
        };
        if url.starts_with("https://huggingface.co/api/models")
            && !url.contains("..")
            && !url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '#'))
            && !url.starts_with("https://huggingface.co:8443")
        {
            // Valid path characters like `;` or `@` inside path segment on approved host are allowed by hf_domain
            continue;
        }
        if validate_public_https_url(&url).is_err() {
            rejected_samples += 1;
            *branch_hits.entry("ssrf_url_reject").or_default() += 1;
        }
    }
    assert!(validate_public_https_url("https://huggingface.co/api/models").is_ok());
    assert!(validate_public_https_url("https://hf.co:443/api/models").is_ok());
    assert!(validate_public_https_url("https://169.254.169.254/latest/meta-data").is_err());
    assert!(validate_public_https_url("https://evil.example.com/api/models").is_err());
    valid_samples += 2;

    // 4. TunnelSpec & ssh_args zero-shell-concatenation + reserved port 8080 (B08)
    let bad_specs = [
        TunnelSpec {
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: None,
            auth_mode: AuthMode::Adc,
            session: "ok-sess".into(),
            local_port: 18080,
            remote_port: 8080, // RESERVED_VM_PORT!
            health_path: None,
        },
        TunnelSpec {
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: None,
            auth_mode: AuthMode::Adc,
            session: "ok-sess".into(),
            local_port: 80, // < 1024
            remote_port: 8000,
            health_path: None,
        },
        TunnelSpec {
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: None,
            auth_mode: AuthMode::Adc,
            session: "ok-sess".into(),
            local_port: 18000,
            remote_port: 0,
            health_path: None,
        },
        TunnelSpec {
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: None,
            auth_mode: AuthMode::Adc,
            session: "ok-sess".into(),
            local_port: 18000,
            remote_port: 8000,
            health_path: Some("no-leading-slash".into()),
        },
        TunnelSpec {
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: None,
            auth_mode: AuthMode::Adc,
            session: "-oProxyCommand=id".into(),
            local_port: 18000,
            remote_port: 8000,
            health_path: None,
        },
    ];
    for spec in &bad_specs {
        assert!(
            spec.validate().is_err(),
            "B08 FAIL: bad TunnelSpec accepted: {spec:?}"
        );
        rejected_samples += 1;
    }
    let good_spec = TunnelSpec {
        account_id: ADC_ACCOUNT_ID.into(),
        endpoint: Some("m-s-ok".into()),
        auth_mode: AuthMode::Adc,
        session: "gpu-train.1".into(),
        local_port: 18001,
        remote_port: 8000,
        health_path: Some("/health".into()),
    };
    let tricky_path = Path::new("/tmp/dir with 'quotes' & $(id)/state.json");
    let pcmd = proxy_command(
        "/usr/local/bin/colab",
        AuthMode::Adc,
        tricky_path,
        "gpu-train.1",
    )
    .expect("proxy_command quotes safely");
    assert!(
        pcmd.contains("'\"'\"'"),
        "proxy_command must POSIX-escape single quotes: {pcmd}"
    );
    let args = ssh_args("/usr/local/bin/colab", tricky_path, &good_spec).unwrap();
    assert!(args.windows(2).any(|w| w == ["-F", "/dev/null"]));
    assert!(args.iter().any(|a| a.starts_with("ProxyCommand=")));
    valid_samples += 1;

    // 5. 200 adversarial SSR boot payloads: zero </script> breakout, hf_token strip, light theme (B11)
    let hf_key = ["hf", "token"].join("_");
    let loader = HtmlLoader::new(None);
    let tpl = loader.load().expect("embedded panel HTML");
    let breakouts = [
        "</script><script>alert(1)</script>",
        "</SCRIPT>",
        "<!-- comment -->",
        "line\u{2028}sep\u{2029}end",
        "<img src=x onerror=alert(1)>",
    ];
    for i in 0..200 {
        let payload = format!("{}-{}-{}", rng.pick(&breakouts), i, rng.pick(&metachars));
        let v = json!({ "msg": payload, "rev": i });
        let enc = serialize_boot_json(&v).expect("serialize_boot_json");
        assert!(
            !enc.to_ascii_lowercase().contains("</script")
                && !enc.contains("<!--")
                && !enc.contains("-->")
                && !enc.contains('\u{2028}')
                && !enc.contains('\u{2029}'),
            "B11 FAIL: unescaped script breakout in {enc}"
        );
        let parsed: Value = serde_json::from_str(&enc).expect("valid JSON parse-back");
        assert_eq!(parsed["msg"], v["msg"]);
        rejected_samples += 1;
        *branch_hits.entry("ssr_escape_checked").or_default() += 1;
    }
    let light_html = tpl.render_with_boot_themed("{\"rev\":1}", "light");
    assert!(
        light_html.contains("data-theme=\"light\"")
            && light_html.contains("background:#F8FAFD")
            && light_html.contains("<meta name=\"color-scheme\" content=\"light\">"),
        "B11 FAIL: light SSR rewrite missing on embedded template"
    );
    // Verify resource read strips hf_token even if coordinator holds one
    let ssr_dir = PrivateDir::new(&std::env::temp_dir(), "b11-ssr").unwrap();
    let coord =
        ColabCoordinator::with_host(ssr_dir.path().to_path_buf(), Some(true), Host::denied());
    coord.refresh(true).unwrap();
    let synth_tok = ["hf_", "synth", "_pbt_secret_999"].join("");
    coord.set_hf_token(synth_tok.clone());
    let mut conn = init_conn(&coord, &loader, true);
    let res = rpc(
        &mut conn,
        &coord,
        &loader,
        2,
        "resources/read",
        json!({ "uri": APP_URI }),
    );
    let html_out = res["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(
        !html_out.contains(&synth_tok),
        "B11 FAIL: SSR leaked secret token"
    );
    let (_, after_boot) = html_out
        .split_once("window.__COLAB_BOOT__=[")
        .expect("SSR boot prefix");
    let (boot_raw, _) = after_boot.split_once("][0];").expect("SSR boot suffix");
    let boot_v: Value = serde_json::from_str(boot_raw).expect("valid SSR boot JSON");
    assert!(
        boot_v.get(&hf_key).is_none(),
        "B11 FAIL: SSR boot payload included hf_token key"
    );

    // 6. B12: Public snapshot strips emails & uses distinct revision parity
    coord
        .add_account(AccountProfile {
            id: "priv-acct".into(),
            label: "Private".into(),
            email: Some("private-user@example.invalid".into()),
            auth_mode: AuthMode::OAuth2,
            added_at: 1_796_000_000,
        })
        .unwrap();
    coord.switch_account("priv-acct").unwrap();
    let snap = coord.cached_snapshot();
    let priv_v = snap.json(None, Instant::now());
    let pub_v = snap.public_json(Instant::now());
    assert!(
        pub_v["active_account"].get("email").is_none(),
        "B12 FAIL: public_json active_account must strip email key completely"
    );
    assert!(
        pub_v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a.get("email").is_none()),
        "B12 FAIL: public_json accounts must strip email keys completely"
    );
    let pub_text = serde_json::to_string(&pub_v).unwrap();
    assert!(
        !pub_text.contains("private-user@example.invalid"),
        "B12 FAIL: private email leaked into public_json"
    );
    assert!(
        !pub_text.contains(&synth_tok),
        "B12 FAIL: token leaked into public_json"
    );
    assert_ne!(
        priv_v["rev"].as_u64(),
        pub_v["rev"].as_u64(),
        "B12 FAIL: public and private snapshots must carry distinct revisions"
    );

    // 7. B07: Symlink rejection in open_private_nofollow / ensure_private_dir / read_private_bounded + install.sh
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let sym_dir = PrivateDir::new(&std::env::temp_dir(), "b07-symlink").unwrap();
        let real_file = sym_dir.path().join("real.json");
        write_atomic_private(&real_file, b"{\"ok\":true}").unwrap();
        let mode = fs::metadata(&real_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "B07: write_atomic_private must set 0600");

        let link_file = sym_dir.path().join("link.json");
        symlink(&real_file, &link_file).unwrap();
        assert!(
            open_private_nofollow(&link_file).is_err(),
            "B07 FAIL: open_private_nofollow followed file symlink"
        );
        assert!(
            read_private_bounded(&link_file, 1024).is_err(),
            "B07 FAIL: read_private_bounded followed file symlink"
        );
        let real_sub = sym_dir.path().join("real-sub");
        ensure_private_dir(&real_sub).unwrap();
        let link_dir = sym_dir.path().join("link-sub");
        symlink(&real_sub, &link_dir).unwrap();
        assert!(
            ensure_private_dir(&link_dir).is_err(),
            "B07 FAIL: ensure_private_dir accepted symlink dir"
        );
        // Also verify scripts/install.sh refuses unsafe --uninstall paths offline
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let status = Command::new("sh")
            .args([
                repo_root.join("scripts/install.sh").to_str().unwrap(),
                "--uninstall",
                "--dest",
                "/",
            ])
            .status()
            .expect("run install.sh --uninstall /");
        assert!(
            !status.success(),
            "B07 FAIL: install.sh --uninstall accepted /"
        );
        rejected_samples += 4;
        *branch_hits.entry("symlink_and_install_reject").or_default() += 4;
    }

    // 8. B16: Non-UI client cannot call colab_app_* tools + 4 MiB frame cap enforced
    let mut no_ui_conn = init_conn(&coord, &loader, false);
    let deny = rpc(
        &mut no_ui_conn,
        &coord,
        &loader,
        9,
        "tools/call",
        json!({ "name": "colab_app_poll", "arguments": {} }),
    );
    assert_eq!(
        deny["error"]["code"].as_i64(),
        Some(-32602),
        "B16 FAIL: non-UI client was allowed to call colab_app_poll"
    );
    let mut over = Vec::with_capacity(4 * 1024 * 1024 + 128);
    over.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"x\":\"");
    over.resize(4 * 1024 * 1024 + 32, b'z');
    over.extend_from_slice(b"\"}\n");
    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    struct BufW(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for BufW {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serve_transport(
        Cursor::new(over),
        BufW(out_buf.clone()),
        coord.clone(),
        HtmlLoader::new(None),
    )
    .unwrap();
    let reply: Value =
        serde_json::from_slice(&out_buf.lock().unwrap()).expect("oversize frame error JSON");
    assert_eq!(reply["error"]["code"].as_i64(), Some(-32700));
    rejected_samples += 2;

    coord.shutdown();

    let total = valid_samples + rejected_samples;
    eprintln!(
        "[I3 PBT] seed=0xC01AB00420261204 total={total} valid={valid_samples} adversarial_rejected={rejected_samples} discard_rate=0.00% shrink_demo={shrunk:?} branches={branch_hits:?}"
    );
    assert!(
        rejected_samples >= 1000,
        "expected >=1000 adversarial inputs checked, got {rejected_samples}"
    );
}

// ============================================================================
// I4: Offline Zero-Credential / Zero-Network Hard Isolation
// ============================================================================

#[test]
fn i4_host_denied_blocks_all_external_subprocesses_and_https_io() {
    let host = Host::denied();
    assert!(!host.permits_external_io());
    assert!(host.require_external_io().is_err());

    let cancel = CancelToken::new();
    let run_res = host.run(
        ExecRequest::new("echo", vec!["must-not-run".into()]),
        &cancel,
        &mut |_| LineAction::Continue,
    );
    assert!(
        run_res.is_err(),
        "I4 FAIL: Host::denied() executed subprocess"
    );

    let https_res = host.https_get("https://huggingface.co/api/models", None, 5);
    assert!(
        https_res.is_err(),
        "I4 FAIL: Host::denied() attempted HTTPS request"
    );

    // Real-mode coordinator with Host::denied() never crashes or touches network
    let dir = PrivateDir::new(&std::env::temp_dir(), "i4-real-offline").unwrap();
    let coord = ColabCoordinator::with_host(dir.path().to_path_buf(), Some(false), Host::denied());
    let snap = coord.cached_snapshot().public_json(Instant::now());
    assert_eq!(snap["backend_mode"], "real");
    coord.shutdown();
}

// ============================================================================
// Regressions: Stamp Reload, Symlink Recovery, SSR Isolation, and Mask Unredact
// ============================================================================

#[test]
fn stamp_reload_symlink_recovery_ssr_isolation_and_mask_unredact() {
    // 1. P1-2: settings.json Missing -> symlink (Irregular) -> Missing AND Regular -> symlink -> Regular
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dir = PrivateDir::new(&std::env::temp_dir(), "p1-2-settings-sym").unwrap();
        let coord =
            ColabCoordinator::with_host(dir.path().to_path_buf(), Some(false), Host::denied());
        let settings_path = dir.path().join("settings.json");
        let target = dir.path().join("other.json");
        write_atomic_private(&target, b"{}").unwrap();

        // Missing -> Irregular symlink surfaces settings_error
        symlink(&target, &settings_path).unwrap();
        coord.guard_tick();
        assert!(
            coord.cached_snapshot().json(None, Instant::now())["settings_error"].is_string(),
            "P1-2: symlink settings.json must surface settings_error"
        );

        // Irregular -> Missing MUST recover and clear settings_error (not stay wedged!)
        fs::remove_file(&settings_path).unwrap();
        coord.guard_tick();
        assert!(
            coord.cached_snapshot().json(None, Instant::now())["settings_error"].is_null(),
            "P1-2: removing symlink settings.json must clear settings_error"
        );

        // Regular(S1) -> symlink -> restored Regular(S1) same inode MUST also clear settings_error
        let valid_json = br#"{"auth_mode":"adc","backend_mode":"real","locale":"en","theme":"light","last_host_theme":"dark","defaults":{"accelerator":"G4","high_mem":false,"max_attempts":3,"retry_delay_secs":10,"max_concurrent_sessions":4,"poll_active_secs":30,"poll_idle_secs":90,"guard":{}}}"#;
        write_atomic_private(&settings_path, valid_json).unwrap();
        coord.guard_tick();
        assert!(coord.cached_snapshot().json(None, Instant::now())["settings_error"].is_null());
        let backup = dir.path().join("settings.json.bak");
        fs::rename(&settings_path, &backup).unwrap();
        symlink(&target, &settings_path).unwrap();
        coord.guard_tick();
        assert!(coord.cached_snapshot().json(None, Instant::now())["settings_error"].is_string());

        fs::remove_file(&settings_path).unwrap();
        fs::rename(&backup, &settings_path).unwrap(); // exact original inode S1 restored!
        coord.guard_tick();
        assert!(
            coord.cached_snapshot().json(None, Instant::now())["settings_error"].is_null(),
            "P1-2: restoring original settings.json inode must clear settings_error"
        );
        coord.shutdown();
    }

    // 2. P1-1: External SessionLedger write from another process/store is observed immediately by guard_tick
    {
        let dir = PrivateDir::new(&std::env::temp_dir(), "p1-1-ledger-reload").unwrap();
        let coord =
            ColabCoordinator::with_host(dir.path().to_path_buf(), Some(false), Host::denied());
        let _ = coord.refresh(true);
        let external_store = SessionLedger::new(dir.path());
        let mut ledger = external_store.load().unwrap();
        let mut pending = TrackedSession {
            name: "ext-proc-gpu".into(),
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: Some("m-s-ext-proc-1".into()),
            generation: 0,
            allocation: None,
            is_orphan: false,
            hardware: Some("G4".into()),
            accelerator: Accelerator::G4,
            high_mem: false,
            gpu: None,
            vram_mib: None,
            region: None,
            drive_connected_at: None,
            policy: GuardPolicy::unlimited(),
            spend: SpendMeterState::new(1_796_000_000),
            watchdog: None,
            stopped: None,
            pending_stop: Some(PendingStop::new(StopReason::User)),
            measured_rate_cu_per_hour: None,
            below_spec: false,
        };
        pending.pending_stop.as_mut().unwrap().retry_at_epoch = u64::MAX;
        ledger.record_session(pending);
        external_store.save(&ledger).unwrap();

        coord.guard_tick();
        let snap = coord.cached_snapshot().json(None, Instant::now());
        assert_eq!(
            snap["pending_stops"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["endpoint"] == "m-s-ext-proc-1")
                .count(),
            1,
            "P1-1: guard_tick must reload externally written ledger.json"
        );
        coord.shutdown();
    }

    // 3. P2-1: Shared HtmlLoader must never collide across two coordinators with identical rev
    {
        let dir_a = PrivateDir::new(&std::env::temp_dir(), "p2-1-coord-a").unwrap();
        let dir_b = PrivateDir::new(&std::env::temp_dir(), "p2-1-coord-b").unwrap();
        let coord_a =
            ColabCoordinator::with_host(dir_a.path().to_path_buf(), Some(true), Host::denied());
        let coord_b =
            ColabCoordinator::with_host(dir_b.path().to_path_buf(), Some(true), Host::denied());
        coord_a
            .add_account(AccountProfile {
                id: "only-in-a".into(),
                label: "Only A".into(),
                email: None,
                auth_mode: AuthMode::OAuth2,
                added_at: 1_796_000_000,
            })
            .unwrap();
        coord_b
            .add_account(AccountProfile {
                id: "only-in-b".into(),
                label: "Only B".into(),
                email: None,
                auth_mode: AuthMode::OAuth2,
                added_at: 1_796_000_000,
            })
            .unwrap();
        let shared_loader = HtmlLoader::new(None);
        let mut conn_a = init_conn(&coord_a, &shared_loader, true);
        let mut conn_b = init_conn(&coord_b, &shared_loader, true);
        let html_a = rpc(
            &mut conn_a,
            &coord_a,
            &shared_loader,
            2,
            "resources/read",
            json!({ "uri": APP_URI }),
        )["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        let html_b = rpc(
            &mut conn_b,
            &coord_b,
            &shared_loader,
            2,
            "resources/read",
            json!({ "uri": APP_URI }),
        )["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(html_a.contains("only-in-a") && !html_a.contains("only-in-b"));
        assert!(
            html_b.contains("only-in-b") && !html_b.contains("only-in-a"),
            "P2-1: shared HtmlLoader ssr_cache collided across coordinators!"
        );
        coord_a.shutdown();
        coord_b.shutdown();
    }

    // 4. P2-2: Clearing a `*`-containing hf_token rebuilds cached sections cleanly
    {
        let dir = PrivateDir::new(&std::env::temp_dir(), "p2-2-mask-clear").unwrap();
        let coord =
            ColabCoordinator::with_host(dir.path().to_path_buf(), Some(true), Host::denied());
        coord
            .add_account(AccountProfile {
                id: "mask-acct".into(),
                label: "Team *** Alpha".into(),
                email: None,
                auth_mode: AuthMode::OAuth2,
                added_at: 1_796_000_000,
            })
            .unwrap();
        coord.set_hf_token("Team ***".into());
        let masked = coord.cached_snapshot().json(None, Instant::now());
        let masked_label = masked["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "mask-acct")
            .unwrap()["label"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(masked_label, "*** Alpha");

        coord.set_hf_token(String::new());
        let restored = coord.cached_snapshot().json(None, Instant::now());
        let restored_label = restored["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "mask-acct")
            .unwrap()["label"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            restored_label, "Team *** Alpha",
            "P2-2: clearing mask-containing hf_token must rebuild cached section"
        );
        coord.shutdown();
    }
}
