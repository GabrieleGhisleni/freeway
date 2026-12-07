//! Cooldowns: which provider endpoints are currently not worth trying.

use crate::util::{now, truncate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    RateLimit,
    Auth,
    /// 402 / 403 / 404
    Unavailable,
    /// 5xx, timeouts, network, malformed answers
    Server,
    /// The request's fault, not the endpoint's.
    BadRequest,
}

impl FailKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailKind::RateLimit => "rate_limit",
            FailKind::Auth => "auth",
            FailKind::Unavailable => "unavailable",
            FailKind::Server => "server",
            FailKind::BadRequest => "bad_request",
        }
    }

    /// (base seconds, cap seconds, doubles on repeat, pauses the whole provider)
    fn policy(self) -> (f64, f64, bool, bool) {
        match self {
            FailKind::RateLimit => (60.0, 900.0, true, false),
            FailKind::Auth => (600.0, 600.0, false, true),
            FailKind::Unavailable => (1800.0, 1800.0, false, false),
            FailKind::Server => (20.0, 600.0, true, false),
            FailKind::BadRequest => (0.0, 0.0, false, false),
        }
    }
}

const MAX_RETRY_AFTER: f64 = 6.0 * 3600.0;
pub const WINDOW_SECONDS: u64 = 24 * 3600;
const BUCKET_SECONDS: f64 = 60.0;
/// Seconds between disk writes caused by successes alone (failures and pauses are written at once).
const SAVE_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Stat {
    pub ok: u64,
    pub failed: u64,
    pub strikes: u32, // consecutive failures
    pub last_error: Option<String>,
    pub last_latency: Option<f64>,
    /// Failures per kind (rate_limit, server, ...).
    #[serde(default)]
    pub by_kind: BTreeMap<String, u64>,
    #[serde(default)]
    pub last_ok_at: Option<f64>,
    #[serde(default)]
    pub last_failed_at: Option<f64>,
    #[serde(default)]
    pub last_failure_kind: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Counts {
    ok: u64,
    failed: u64,
    by_kind: BTreeMap<String, u64>,
}

#[derive(Default)]
struct History {
    latest: Stat,
    /// Minute buckets bound storage independently of request volume.
    minutes: BTreeMap<u64, Counts>,
}

fn minute(t: f64) -> u64 {
    (t / BUCKET_SECONDS) as u64
}

fn first_minute(t: f64) -> u64 {
    ((t - WINDOW_SECONDS as f64) / BUCKET_SECONDS).ceil() as u64
}

impl History {
    fn prune(&mut self, t: f64) {
        let first = first_minute(t);
        while self.minutes.first_key_value().is_some_and(|(&m, _)| m < first) {
            self.minutes.pop_first();
        }
    }

    fn current_counts(&mut self, t: f64) -> &mut Counts {
        self.prune(t);
        self.minutes.entry(minute(t)).or_default()
    }

    fn stat(&self, t: f64) -> Stat {
        let mut stat = Stat {
            strikes: self.latest.strikes,
            ..Default::default()
        };
        for (_, counts) in self.minutes.range(first_minute(t)..=minute(t)) {
            stat.ok += counts.ok;
            stat.failed += counts.failed;
            for (kind, n) in &counts.by_kind {
                *stat.by_kind.entry(kind.clone()).or_default() += n;
            }
        }
        if stat.ok > 0 {
            stat.last_ok_at = self.latest.last_ok_at;
            stat.last_latency = self.latest.last_latency;
        }
        if stat.failed > 0 {
            stat.last_failed_at = self.latest.last_failed_at;
            stat.last_failure_kind = self.latest.last_failure_kind.clone();
            stat.last_error = self.latest.last_error.clone();
        }
        stat
    }
}

/// Why an endpoint (or a whole provider) is paused.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pause {
    pub until: f64,
    pub kind: String,
    pub reason: String,
    pub since: f64,
}

/// One active pause, as shown by `/admin/info`.
#[derive(Debug, Clone, Serialize)]
pub struct PauseInfo {
    pub provider: String,
    /// None = the whole provider.
    pub endpoint: Option<String>,
    pub kind: String,
    pub reason: String,
    pub since: f64,
    pub until: f64,
    pub remaining_seconds: i64,
}

#[derive(Serialize, Deserialize)]
struct PauseRow {
    provider: String,
    endpoint: Option<String>,
    #[serde(flatten)]
    pause: Pause,
}

#[derive(Serialize, Deserialize)]
struct StatRow {
    provider: String,
    endpoint: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    minutes: BTreeMap<u64, Counts>,
    #[serde(flatten)]
    stat: Stat,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    saved_at: f64,
    #[serde(default)]
    pauses: Vec<PauseRow>,
    #[serde(default)]
    stats: Vec<StatRow>,
}

#[derive(Default)]
struct State {
    /// (provider, Some(endpoint)) or (provider, None) for the whole provider.
    until: HashMap<(String, Option<String>), Pause>,
    stats: HashMap<(String, String), History>,
    revision: u64,
    urgent_revision: u64,
}

impl State {
    fn snapshot(&self, t: f64) -> Saved {
        Saved {
            saved_at: t,
            pauses: self
                .until
                .iter()
                .filter(|(_, p)| p.until > t)
                .map(|((provider, endpoint), p)| PauseRow {
                    provider: provider.clone(),
                    endpoint: endpoint.clone(),
                    pause: p.clone(),
                })
                .collect(),
            stats: self
                .stats
                .iter()
                .map(|((provider, endpoint), h)| StatRow {
                    provider: provider.clone(),
                    endpoint: endpoint.clone(),
                    stat: h.stat(t),
                    minutes: h.minutes.range(first_minute(t)..=minute(t)).map(|(&m, c)| (m, c.clone())).collect(),
                })
                .collect(),
        }
    }
}

enum WriteRequest {
    Changed,
    Flush(mpsc::Sender<()>),
}

fn write_snapshot(path: &Path, snapshot: &Saved) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let mut writer = io::BufWriter::new(std::fs::File::create(&tmp)?);
    serde_json::to_writer(&mut writer, snapshot)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}

fn write_loop(state: Arc<Mutex<State>>, path: PathBuf, requests: mpsc::Receiver<WriteRequest>) {
    let mut saved_revision = 0;
    let mut last_attempt: Option<Instant> = None;
    let mut failed = false;
    let mut received = None;
    loop {
        // Check the channel before writing again so a flush cannot be starved by traffic.
        let flush = match received.take().or_else(|| requests.try_recv().ok()) {
            Some(WriteRequest::Flush(reply)) => Some(reply),
            _ => None,
        };
        let (revision, urgent) = {
            let st = state.lock().unwrap();
            (st.revision, st.urgent_revision > saved_revision)
        };
        let wait = last_attempt.map_or(Duration::ZERO, |last| SAVE_EVERY.saturating_sub(last.elapsed()));
        if flush.is_some() || (revision != saved_revision && (wait.is_zero() || (urgent && !failed))) {
            let (revision, snapshot) = {
                let st = state.lock().unwrap();
                (st.revision, st.snapshot(now()))
            };
            failed = match write_snapshot(&path, &snapshot) {
                Ok(()) => {
                    saved_revision = revision;
                    false
                }
                Err(e) => {
                    tracing::warn!("could not write {}: {e}", path.display());
                    true
                }
            };
            last_attempt = Some(Instant::now());
            if let Some(reply) = flush {
                let _ = reply.send(());
            }
        } else if revision == saved_revision {
            match requests.recv() {
                Ok(request) => received = Some(request),
                Err(_) => break,
            }
        } else {
            match requests.recv_timeout(wait) {
                Ok(request) => received = Some(request),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
}

/// Cooldowns and counters, optionally persisted to a JSON file so a restart does not forget them.
#[derive(Default)]
pub struct Health {
    state: Arc<Mutex<State>>,
    writes: Option<mpsc::SyncSender<WriteRequest>>,
}

impl Health {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the file when it exists (a missing or corrupt file means a clean start).
    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut state = State::default();
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Saved>(&text) {
                Ok(saved) => {
                    let t = now();
                    for r in saved.pauses.into_iter().filter(|r| r.pause.until > t) {
                        state.until.insert((r.provider, r.endpoint), r.pause);
                    }
                    for r in saved.stats {
                        let mut history = History {
                            latest: r.stat,
                            minutes: r.minutes,
                        };
                        history.prune(t);
                        state.stats.insert((r.provider, r.endpoint), history);
                    }
                }
                Err(e) => tracing::warn!("could not read {} ({e}): starting with empty health", path.display()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("could not read {} ({e}): starting with empty health", path.display()),
        }
        let state = Arc::new(Mutex::new(state));
        let (send, receive) = mpsc::sync_channel(1);
        let writer_state = state.clone();
        let writes = match std::thread::Builder::new()
            .name("freeway-health".into())
            .spawn(move || write_loop(writer_state, path, receive))
        {
            Ok(_) => Some(send),
            Err(e) => {
                tracing::warn!("could not start the health file writer: {e}");
                None
            }
        };
        Self { state, writes }
    }

    /// Blocks for the latest snapshot on graceful shutdown.
    pub fn save(&self) {
        let Some(writes) = &self.writes else { return };
        let (reply, result) = mpsc::channel();
        if writes.send(WriteRequest::Flush(reply)).is_ok() {
            let _ = result.recv();
        }
    }

    fn touch(&self, st: &mut State, urgent: bool) {
        let Some(writes) = &self.writes else { return };
        st.revision += 1;
        if urgent {
            st.urgent_revision = st.revision;
        }
        // The worker takes the latest state. An existing wake also covers this change.
        let _ = writes.try_send(WriteRequest::Changed);
    }

    /// Seconds until this endpoint may be tried again (0 = usable now).
    pub fn cooldown(&self, provider: &str, raw_id: &str) -> f64 {
        let st = self.state.lock().unwrap();
        let until = |e: Option<String>| st.until.get(&(provider.to_string(), e)).map_or(0.0, |p| p.until);
        (until(Some(raw_id.to_string())).max(until(None)) - now()).max(0.0)
    }

    /// Active pauses, soonest to expire first.
    pub fn pauses(&self) -> Vec<PauseInfo> {
        let t = now();
        let st = self.state.lock().unwrap();
        let mut rows: Vec<PauseInfo> = st
            .until
            .iter()
            .filter(|(_, p)| p.until > t)
            .map(|((provider, endpoint), p)| PauseInfo {
                provider: provider.clone(),
                endpoint: endpoint.clone(),
                kind: p.kind.clone(),
                reason: p.reason.clone(),
                since: p.since,
                until: p.until,
                remaining_seconds: (p.until - t).round() as i64,
            })
            .collect();
        rows.sort_by(|a, b| a.until.total_cmp(&b.until));
        rows
    }

    pub fn ok(&self, provider: &str, raw_id: &str, latency: f64) {
        let mut st = self.state.lock().unwrap();
        let t = now();
        let history = st.stats.entry((provider.to_string(), raw_id.to_string())).or_default();
        history.current_counts(t).ok += 1;
        let s = &mut history.latest;
        s.strikes = 0;
        s.last_latency = Some((latency * 1000.0).round() / 1000.0);
        s.last_ok_at = Some(t);
        let had_pause = st.until.remove(&(provider.to_string(), Some(raw_id.to_string()))).is_some();
        self.touch(&mut st, had_pause);
    }

    /// Pause every endpoint of a provider (its limit is on the account, not on one model).
    pub fn cool_provider(&self, provider: &str, seconds: f64) {
        if seconds > 0.0 {
            let mut st = self.state.lock().unwrap();
            let t = now();
            let slot = st.until.entry((provider.to_string(), None)).or_insert_with(|| Pause {
                until: 0.0,
                kind: "rate_limit".into(),
                reason: "rate limit hit on several models of this provider".into(),
                since: t,
            });
            slot.until = slot.until.max(t + seconds);
            self.touch(&mut st, true);
        }
    }

    /// Records a failure and returns the pause (seconds) it earned.
    pub fn fail(&self, provider: &str, raw_id: &str, kind: FailKind, error: &str, retry_after: Option<f64>) -> f64 {
        let mut st = self.state.lock().unwrap();
        let t = now();
        let strikes = {
            let history = st.stats.entry((provider.to_string(), raw_id.to_string())).or_default();
            let counts = history.current_counts(t);
            counts.failed += 1;
            *counts.by_kind.entry(kind.as_str().to_string()).or_default() += 1;
            let s = &mut history.latest;
            if kind != FailKind::BadRequest {
                s.strikes += 1;
            }
            s.last_error = Some(truncate(error, 300));
            s.last_failed_at = Some(t);
            s.last_failure_kind = Some(kind.as_str().into());
            s.strikes
        };
        let (base, cap, doubles, whole_provider) = kind.policy();
        let mut seconds = if doubles {
            cap.min(base * 2f64.powi(strikes.saturating_sub(1).min(30) as i32))
        } else {
            base
        };
        if let Some(ra) = retry_after.filter(|r| *r > 0.0 && kind != FailKind::BadRequest) {
            // The provider knows its own limits better than our backoff does.
            seconds = ra.clamp(1.0, MAX_RETRY_AFTER);
        }
        if seconds > 0.0 {
            let target = if whole_provider { None } else { Some(raw_id.to_string()) };
            let pause = Pause {
                until: t + seconds,
                kind: kind.as_str().into(),
                reason: truncate(error, 300),
                since: t,
            };
            st.until.insert((provider.to_string(), target), pause);
        }
        self.touch(&mut st, true);
        seconds
    }

    pub fn stat(&self, provider: &str, raw_id: &str) -> Option<Stat> {
        self.state
            .lock()
            .unwrap()
            .stats
            .get(&(provider.to_string(), raw_id.to_string()))
            .map(|h| h.stat(now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limits_double_and_reset_on_success() {
        let h = Health::new();
        assert_eq!(h.fail("p", "m", FailKind::RateLimit, "x", None), 60.0);
        assert_eq!(h.fail("p", "m", FailKind::RateLimit, "x", None), 120.0);
        assert!(h.cooldown("p", "m") > 100.0);
        assert_eq!(h.cooldown("p", "other"), 0.0);
        h.ok("p", "m", 0.5);
        assert_eq!(h.cooldown("p", "m"), 0.0);
        assert_eq!(h.fail("p", "m", FailKind::RateLimit, "x", None), 60.0);
    }

    #[test]
    fn retry_after_wins_but_is_capped() {
        let h = Health::new();
        assert_eq!(h.fail("p", "m", FailKind::RateLimit, "x", Some(30.0)), 30.0);
        assert_eq!(h.fail("p", "n", FailKind::RateLimit, "x", Some(10.0 * 3600.0)), MAX_RETRY_AFTER);
    }

    #[test]
    fn auth_pauses_the_whole_provider_and_bad_requests_nothing() {
        let h = Health::new();
        h.fail("p", "m", FailKind::Auth, "bad key", None);
        assert!(h.cooldown("p", "anything") > 500.0);
        assert_eq!(h.cooldown("q", "m"), 0.0);
        assert_eq!(h.fail("q", "m", FailKind::BadRequest, "nope", Some(30.0)), 0.0);
        assert_eq!(h.cooldown("q", "m"), 0.0);
        assert_eq!(h.stat("q", "m").unwrap().by_kind["bad_request"], 1);
        assert_eq!(h.fail("q", "m", FailKind::Server, "server error", None), 20.0);
    }

    #[test]
    fn cool_provider_never_shortens_a_longer_pause() {
        let h = Health::new();
        h.cool_provider("p", 500.0);
        h.cool_provider("p", 10.0);
        assert!(h.cooldown("p", "m") > 400.0);
    }

    #[test]
    fn counters_expire_without_new_requests() {
        let window = WINDOW_SECONDS as f64;
        let t = 2.0 * window;
        let mut history = History::default();
        history.current_counts(t - window - BUCKET_SECONDS).ok = 5;
        history.current_counts(t - BUCKET_SECONDS).ok = 1;
        let counts = history.current_counts(t);
        counts.failed = 3;
        counts.by_kind.insert("server".into(), 3);
        history.latest.last_ok_at = Some(t - BUCKET_SECONDS);
        history.latest.last_failed_at = Some(t);
        history.latest.last_failure_kind = Some("server".into());

        let today = history.stat(t);
        assert_eq!((today.ok, today.failed, today.by_kind["server"]), (1, 3, 3));
        assert_eq!(today.last_failure_kind.as_deref(), Some("server"));
        let tomorrow = history.stat(t + window + BUCKET_SECONDS);
        assert_eq!((tomorrow.ok, tomorrow.failed), (0, 0));
        assert!(tomorrow.by_kind.is_empty() && tomorrow.last_ok_at.is_none() && tomorrow.last_failure_kind.is_none());
    }

    #[test]
    fn legacy_file_preserves_pauses_but_starts_new_counters() {
        let path = std::env::temp_dir().join(format!("freeway-health-legacy-{}.json", std::process::id()));
        let t = now();
        std::fs::write(&path, serde_json::json!({
            "saved_at": t,
            "pauses": [{"provider": "p", "endpoint": "m", "kind": "rate_limit", "until": t + 300.0, "since": t, "reason": "slow down"}],
            "stats": [{"provider": "p", "endpoint": "m", "ok": 30, "failed": 20, "strikes": 2, "by_kind": {"bad_request": 20}, "last_failed_at": t}],
        }).to_string()).unwrap();
        let h = Health::with_file(&path);
        assert!(h.cooldown("p", "m") > 290.0);
        let stat = h.stat("p", "m").unwrap();
        assert_eq!((stat.ok, stat.failed, stat.strikes), (0, 0, 2));
        assert!(stat.by_kind.is_empty() && stat.last_failed_at.is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pauses_and_counters_survive_a_restart() {
        let path = std::env::temp_dir().join(format!("freeway-health-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let h = Health::with_file(&path);
        h.fail("p", "m1", FailKind::RateLimit, "slow down", Some(300.0));
        h.ok("p", "m2", 0.5);
        h.fail("p", "m2", FailKind::Server, "boom", None);
        h.save();
        drop(h);
        let again = Health::with_file(&path);
        assert!((again.cooldown("p", "m1") - 300.0).abs() < 5.0);
        let s = again.stat("p", "m2").unwrap();
        assert_eq!((s.ok, s.failed, s.by_kind.get("server").copied()), (1, 1, Some(1)));
        let pause = again.pauses().into_iter().find(|p| p.endpoint.as_deref() == Some("m1")).unwrap();
        assert_eq!(pause.kind, "rate_limit");

        again.ok("p", "m1", 0.1); // success clears the pause on disk as well
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let saved: Saved = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if saved.pauses.iter().all(|pause| pause.endpoint.as_deref() != Some("m1")) {
                break;
            }
            assert!(Instant::now() < deadline, "cleared pause was not saved promptly");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(again);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn flush_preserves_the_latest_snapshot_after_concurrent_changes() {
        let path = std::env::temp_dir().join(format!("freeway-health-concurrent-{}.json", std::process::id()));
        let h = Health::with_file(&path);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        h.fail("p", "m", FailKind::BadRequest, "invalid", None);
                    }
                });
            }
        });
        h.ok("p", "m", 0.1);
        h.save();
        drop(h);
        let stat = Health::with_file(&path).stat("p", "m").unwrap();
        assert_eq!((stat.ok, stat.failed, stat.by_kind["bad_request"]), (1, 400, 400));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn corrupt_file_is_ignored() {
        let path = std::env::temp_dir().join(format!("freeway-health-bad-{}.json", std::process::id()));
        std::fs::write(&path, "{not json").unwrap();
        assert!(Health::with_file(&path).pauses().is_empty());
        let _ = std::fs::remove_file(&path);
    }
}
