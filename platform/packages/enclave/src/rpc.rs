//! Each allowlisted provider's free-tier budget and health
//! (TRUST.md#how-the-enclave-talks-to-the-chain, OPERATIONS.md#rpc-providers).
//!
//! Every chain read and send goes through [`Guarded`], which keeps, per
//! provider and for the whole process (the runner holds several lists of
//! the same providers):
//!
//! - a rate budget set below its free tier, so no allowance is spent before
//!   its month or day is out;
//! - a cooldown after a refusal (a 429, a 408, a 5xx, no answer), backing off
//!   while it lasts, so a limited provider is skipped and the read goes to
//!   the next. A timeout on a `finalized` or `safe` read cools only that
//!   provider's tag reads: a free plan that refuses the tag still serves
//!   reads at a block number;
//! - its calls, refusals and skips, reported in the heartbeat each batch
//!   window, by name, never by URL (a URL holds its key).
//!
//! Skipping never weakens agreement: what needs two providers still needs
//! two, from those that answer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use botstadia_chain::rpc::{Client, Http, HttpStatus, Transport};
use serde_json::{Value, json};

/// A provider's client, through its budget and health.
pub type Rpc = Client<Guarded>;

/// One provider's rate budget: a sustained rate and the burst it may spend
/// at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub per_min: u32,
    pub burst: u32,
}

/// A transport that asks a provider only while it's healthy and within its
/// budget, and records how it answered.
pub struct Guarded {
    url: String,
    inner: Http,
}

impl Guarded {
    pub fn new(url: &str, timeout: Duration) -> Self {
        let (name, budget) = match crate::constants::provider_of(url) {
            Some(p) => (p.name.to_string(), p.budget),
            None => (host_of(url), None),
        };
        health().register(url, &name, budget);
        Self {
            url: url.to_string(),
            inner: Http::with_timeout(url, timeout),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Transport for Guarded {
    async fn post(&self, body: String) -> anyhow::Result<String> {
        let tag = asks_a_tag(&body);
        let max_wait = if reads_old_state(&body) {
            ARCHIVE_MAX_WAIT
        } else {
            MAX_WAIT
        };
        match health().admit_within(&self.url, tag, max_wait, Instant::now()) {
            Admit::Go => {}
            // Its next token is seconds away: waited for, so a busy moment
            // slows a read rather than failing it.
            Admit::Wait(d) => tokio::time::sleep(d).await,
            Admit::Skip(why) => return Err(Skipped(why).into()),
        }
        let answer = self.inner.post(body).await;
        health().record(&self.url, tag, classify(&answer), Instant::now());
        answer
    }
}

/// A provider not asked: cooling down or over its budget.
#[derive(Debug)]
pub struct Skipped(&'static str);

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "provider skipped: {}", self.0)
    }
}

impl std::error::Error for Skipped {}

/// The providers in the order to ask them: rotated ([`rotated`]), then
/// those ready now ahead of those over their budget, and those cooling down
/// last, so a read goes first where it costs no wait.
pub fn in_turn(providers: &[Rpc]) -> Vec<&Rpc> {
    let now = Instant::now();
    let mut order: Vec<&Rpc> = rotated(providers).collect();
    order.sort_by_key(|p| health().rank(p.transport().url(), now));
    order
}

/// The items in turn: each call starts one further along, so no provider
/// takes every first ask and the load spreads across all of them.
pub fn rotated<T>(items: &[T]) -> impl Iterator<Item = &T> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let start = match items.len() {
        0 => 0,
        n => NEXT.fetch_add(1, Ordering::Relaxed) % n,
    };
    items[start..].iter().chain(items[..start].iter())
}

/// How a provider answered one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// It answered, perhaps with the node's own error (a revert).
    Answered,
    /// A rate or allowance limit: HTTP 429, or a JSON-RPC limit error.
    Limited,
    /// A timeout: HTTP 408, a JSON-RPC timeout, or no answer in time.
    TimedOut,
    /// Unreachable, a 5xx, or refused otherwise.
    Down,
}

pub fn classify(answer: &anyhow::Result<String>) -> Answer {
    match answer {
        Ok(text) => classify_body(text),
        Err(e) => match e.downcast_ref::<HttpStatus>().map(|s| s.status) {
            Some(429) => Answer::Limited,
            Some(408) => Answer::TimedOut,
            // A request it refused as malformed: it's up.
            Some(400) => Answer::Answered,
            Some(_) => Answer::Down,
            // No connection is down, whatever was asked; a slow answer may be
            // the question (a tag the plan won't serve in time).
            None if botstadia_chain::rpc::connect_failed(e) => Answer::Down,
            None if botstadia_chain::rpc::timed_out(e) => Answer::TimedOut,
            None => Answer::Down,
        },
    }
}

/// Whether a provider may be asked now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Admit {
    Go,
    /// Within its budget once this has passed.
    Wait(Duration),
    Skip(&'static str),
}

/// The longest a read waits for a provider's next token before going on to
/// the next provider.
const MAX_WAIT: Duration = Duration::from_secs(3);

/// The same for a read of state at a numbered block, such as a hold's
/// ratings at its post's block: few providers serve old state (PublicNode
/// prunes it), so waiting for a keyed one's token beats giving the job back.
/// Found on the testnet 2026-12-02: a busy minute gave a four-bot race back.
const ARCHIVE_MAX_WAIT: Duration = Duration::from_secs(20);

/// Whether a request reads state at a numbered block (an `eth_call` and the
/// like whose block parameter is a number, not a tag), in a batch or alone.
fn reads_old_state(body: &str) -> bool {
    fn one(req: &Value) -> bool {
        let state_read = matches!(
            req["method"].as_str(),
            Some(
                "eth_call"
                    | "eth_getBalance"
                    | "eth_getStorageAt"
                    | "eth_getCode"
                    | "eth_getTransactionCount"
            )
        );
        let numbered = req["params"]
            .as_array()
            .and_then(|p| p.last())
            .and_then(|b| b.as_str().or_else(|| b["blockNumber"].as_str()))
            .is_some_and(|b| b.starts_with("0x"));
        state_read && numbered
    }
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Array(reqs)) => reqs.iter().any(one),
        Ok(req) => one(&req),
        Err(_) => false,
    }
}

/// A 200 whose JSON-RPC error is the provider's limit, not the node's.
fn classify_body(text: &str) -> Answer {
    if !text.contains("\"error\"") {
        return Answer::Answered;
    }
    let Ok(reply) = serde_json::from_str::<Value>(text) else {
        return Answer::Answered;
    };
    let error = &reply["error"];
    if error.is_null() {
        return Answer::Answered;
    }
    let code = error["code"].as_i64().unwrap_or(0);
    let message = error["message"].as_str().unwrap_or("").to_lowercase();
    if message.contains("revert") {
        return Answer::Answered;
    }
    if code == 429
        || code == -32005
        || message.contains("rate limit")
        || message.contains("too many requests")
        || message.contains("capacity")
        || message.contains("exceeded")
    {
        Answer::Limited
    } else if code == 408 || message.contains("timeout") || message.contains("timed out") {
        Answer::TimedOut
    } else {
        Answer::Answered
    }
}

fn asks_a_tag(body: &str) -> bool {
    body.contains("\"finalized\"") || body.contains("\"safe\"")
}

fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?'])
        .next()
        .unwrap_or("")
        .to_string()
}

/// The first cooldown and the longest, by what refused.
const LIMITED_COOL: (Duration, Duration) = (Duration::from_secs(30), Duration::from_secs(900));
const DOWN_COOL: (Duration, Duration) = (Duration::from_secs(10), Duration::from_secs(300));
const TAG_COOL: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(3_600));

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    calls: u64,
    limited: u64,
    timed_out: u64,
    down: u64,
    skipped: u64,
}

#[derive(Debug)]
struct State {
    name: String,
    budget: Option<Budget>,
    tokens: f64,
    refilled: Option<Instant>,
    cool_until: Option<Instant>,
    backoff: u32,
    tag_cool_until: Option<Instant>,
    tag_backoff: u32,
    counts: Counts,
}

impl State {
    fn cooling(&self, now: Instant) -> bool {
        self.cool_until.is_some_and(|t| now < t)
    }

    fn tag_cooling(&self, now: Instant) -> bool {
        self.tag_cool_until.is_some_and(|t| now < t)
    }

    fn refill(&mut self, b: Budget, now: Instant) {
        let since = self
            .refilled
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        self.refilled = Some(now);
        self.tokens = (self.tokens + since.as_secs_f64() * f64::from(b.per_min) / 60.0)
            .min(f64::from(b.burst));
    }
}

/// Every provider's state in this process, by URL.
#[derive(Default)]
pub struct Health {
    by_url: Mutex<HashMap<String, State>>,
}

pub fn health() -> &'static Health {
    static HEALTH: OnceLock<Health> = OnceLock::new();
    HEALTH.get_or_init(Health::default)
}

fn cooldown(level: u32, (first, longest): (Duration, Duration)) -> Duration {
    first
        .saturating_mul(1u32.checked_shl(level.min(16)).unwrap_or(u32::MAX))
        .min(longest)
}

impl Health {
    fn register(&self, url: &str, name: &str, budget: Option<Budget>) {
        let mut all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        all.entry(url.to_string()).or_insert_with(|| State {
            name: name.to_string(),
            budget,
            tokens: budget.map_or(0.0, |b| f64::from(b.burst)),
            refilled: None,
            cool_until: None,
            backoff: 0,
            tag_cool_until: None,
            tag_backoff: 0,
            counts: Counts::default(),
        });
    }

    /// Sets a provider's budget: for tests, which simulate a free tier.
    pub fn set_budget(&self, url: &str, budget: Option<Budget>) {
        let mut all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = all.get_mut(url) {
            s.budget = budget;
            s.tokens = budget.map_or(0.0, |b| f64::from(b.burst));
            s.refilled = None;
        }
    }

    /// Whether a provider may be asked now, spending (or owing) a token if
    /// it may.
    pub fn admit(&self, url: &str, tag: bool, now: Instant) -> Admit {
        self.admit_within(url, tag, MAX_WAIT, now)
    }

    /// As [`Health::admit`], waiting up to `max_wait` for a token.
    pub fn admit_within(&self, url: &str, tag: bool, max_wait: Duration, now: Instant) -> Admit {
        let mut all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = all.get_mut(url) else {
            return Admit::Go;
        };
        let admit = if s.cooling(now) {
            Admit::Skip("cooling down after a refusal")
        } else if tag && s.tag_cooling(now) {
            Admit::Skip("not serving the finalized tag now")
        } else if let Some(b) = s.budget {
            s.refill(b, now);
            let per_s = f64::from(b.per_min.max(1)) / 60.0;
            let wait = Duration::from_secs_f64(((1.0 - s.tokens) / per_s).max(0.0));
            if s.tokens >= 1.0 {
                s.tokens -= 1.0;
                Admit::Go
            } else if wait <= max_wait {
                // Owed: the next caller waits behind it.
                s.tokens -= 1.0;
                Admit::Wait(wait)
            } else {
                Admit::Skip("over its budget")
            }
        } else {
            Admit::Go
        };
        if matches!(admit, Admit::Skip(_)) {
            s.counts.skipped += 1;
        }
        admit
    }

    /// The order to ask in: 0 ready now, 1 over its budget, 2 cooling down.
    pub fn rank(&self, url: &str, now: Instant) -> u8 {
        let all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = all.get(url) else { return 0 };
        if s.cooling(now) {
            return 2;
        }
        match s.budget {
            Some(b) => {
                let since = s
                    .refilled
                    .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
                let tokens = (s.tokens + since.as_secs_f64() * f64::from(b.per_min) / 60.0)
                    .min(f64::from(b.burst));
                u8::from(tokens < 1.0)
            }
            None => 0,
        }
    }

    pub fn record(&self, url: &str, tag: bool, answer: Answer, now: Instant) {
        let mut all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = all.get_mut(url) else { return };
        s.counts.calls += 1;
        match answer {
            Answer::Answered => {
                s.backoff = 0;
                if tag {
                    s.tag_backoff = 0;
                }
            }
            Answer::Limited => {
                s.counts.limited += 1;
                s.cool_until = Some(now + cooldown(s.backoff, LIMITED_COOL));
                s.backoff += 1;
            }
            // A free plan that won't serve the tag in time still serves
            // reads at a number: only its tag reads wait.
            Answer::TimedOut if tag => {
                s.counts.timed_out += 1;
                s.tag_cool_until = Some(now + cooldown(s.tag_backoff, TAG_COOL));
                s.tag_backoff += 1;
            }
            Answer::TimedOut => {
                s.counts.timed_out += 1;
                s.cool_until = Some(now + cooldown(s.backoff, DOWN_COOL));
                s.backoff += 1;
            }
            Answer::Down => {
                s.counts.down += 1;
                s.cool_until = Some(now + cooldown(s.backoff, DOWN_COOL));
                s.backoff += 1;
            }
        }
    }

    /// Whether a provider is skipped now (cooling down): for tests.
    pub fn cooling(&self, url: &str) -> bool {
        let all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        all.get(url).is_some_and(|s| s.cooling(Instant::now()))
    }

    /// Each provider's counts since the last report, then cleared: the
    /// heartbeat's "each RPC provider's health", taken at a batch-window
    /// boundary like the rest of what changes with work. By name only.
    pub fn report(&self) -> Value {
        let now = Instant::now();
        let mut all = self.by_url.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = serde_json::Map::new();
        for s in all.values_mut() {
            let c = std::mem::take(&mut s.counts);
            // Two URLs of one provider (never in an image) add up.
            let entry = out.entry(s.name.clone()).or_insert_with(|| {
                json!({
                    "calls": 0, "limited": 0, "timed_out": 0, "down": 0, "skipped": 0,
                    "cooling": false, "tag_cooling": false,
                    // Refusals in a row with no answer between: a provider
                    // out of its allowance climbs, though its backed-off
                    // tries land in few windows.
                    "backoff": 0,
                    "budget_per_min": s.budget.map(|b| b.per_min),
                })
            });
            for (k, v) in [
                ("calls", c.calls),
                ("limited", c.limited),
                ("timed_out", c.timed_out),
                ("down", c.down),
                ("skipped", c.skipped),
            ] {
                entry[k] = json!(entry[k].as_u64().unwrap_or(0) + v);
            }
            if s.cooling(now) {
                entry["cooling"] = json!(true);
            }
            entry["backoff"] = json!(
                entry["backoff"]
                    .as_u64()
                    .unwrap_or(0)
                    .max(u64::from(s.backoff))
            );
            if s.tag_cooling(now) {
                entry["tag_cooling"] = json!(true);
            }
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(n: u32) -> String {
        format!("http://unit-{n}.invalid/v2/secret")
    }

    #[test]
    fn a_budget_refills_at_its_rate_and_never_past_its_burst() {
        let h = Health::default();
        let u = url(1);
        h.register(
            &u,
            "p",
            Some(Budget {
                per_min: 60,
                burst: 2,
            }),
        );
        let t = Instant::now();
        let s = Duration::from_secs;
        assert_eq!(h.admit(&u, false, t), Admit::Go);
        assert_eq!(h.admit(&u, false, t), Admit::Go);
        // One a second: the next ones wait their turn, up to MAX_WAIT.
        assert_eq!(h.admit(&u, false, t), Admit::Wait(s(1)));
        assert_eq!(h.admit(&u, false, t), Admit::Wait(s(2)));
        assert_eq!(h.admit(&u, false, t), Admit::Wait(s(3)));
        assert_eq!(h.admit(&u, false, t), Admit::Skip("over its budget"));
        assert_eq!(h.rank(&u, t), 1, "over its budget: asked after the ready");
        // A long rest refills only to the burst.
        let later = t + s(3_600);
        assert_eq!(h.rank(&u, later), 0);
        assert_eq!(h.admit(&u, false, later), Admit::Go);
        assert_eq!(h.admit(&u, false, later), Admit::Go);
        assert_eq!(h.admit(&u, false, later), Admit::Wait(s(1)));
    }

    #[test]
    fn a_read_of_old_state_waits_longer_for_a_token() {
        let at = |method: &str, block: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":[{{"to":"0x1"}},"{block}"]}}"#
            )
        };
        assert!(reads_old_state(&at("eth_call", "0x41b5a3e")));
        assert!(!reads_old_state(&at("eth_call", "latest")));
        assert!(!reads_old_state(&at("eth_call", "finalized")));
        assert!(!reads_old_state(
            r#"{"method":"eth_getBlockByNumber","params":["0x41b5a3e",false]}"#
        ));
        assert!(reads_old_state(&format!(
            "[{},{}]",
            at("eth_chainId", "latest"),
            at("eth_getBalance", "0x10")
        )));
        assert!(!reads_old_state("not json"));

        let h = Health::default();
        let u = url(9);
        h.register(
            &u,
            "p",
            Some(Budget {
                per_min: 60,
                burst: 1,
            }),
        );
        let t = Instant::now();
        let s = Duration::from_secs;
        assert_eq!(h.admit(&u, false, t), Admit::Go);
        for owed in 1..=3 {
            assert_eq!(h.admit(&u, false, t), Admit::Wait(s(owed)));
        }
        assert_eq!(h.admit(&u, false, t), Admit::Skip("over its budget"));
        assert_eq!(
            h.admit_within(&u, false, ARCHIVE_MAX_WAIT, t),
            Admit::Wait(s(4))
        );
    }

    #[test]
    fn a_limit_cools_the_provider_backing_off_and_an_answer_resets_it() {
        let h = Health::default();
        let u = url(2);
        h.register(&u, "p", None);
        let t = Instant::now();
        let cooling = Admit::Skip("cooling down after a refusal");
        h.record(&u, false, Answer::Limited, t);
        assert_eq!(h.admit(&u, false, t + Duration::from_secs(29)), cooling);
        assert_eq!(h.rank(&u, t + Duration::from_secs(29)), 2, "asked last");
        assert_eq!(h.admit(&u, false, t + Duration::from_secs(31)), Admit::Go);
        // Again: twice as long.
        let t2 = t + Duration::from_secs(31);
        h.record(&u, false, Answer::Limited, t2);
        assert_eq!(h.admit(&u, false, t2 + Duration::from_secs(59)), cooling);
        assert_eq!(h.admit(&u, false, t2 + Duration::from_secs(61)), Admit::Go);
        h.record(&u, false, Answer::Answered, t2 + Duration::from_secs(61));
        let t3 = t2 + Duration::from_secs(62);
        h.record(&u, false, Answer::Limited, t3);
        assert_eq!(
            h.admit(&u, false, t3 + Duration::from_secs(31)),
            Admit::Go,
            "back to the first cooldown"
        );
    }

    #[test]
    fn a_timeout_on_the_tag_cools_only_tag_reads() {
        let h = Health::default();
        let u = url(3);
        h.register(&u, "drpc", None);
        let t = Instant::now();
        h.record(&u, true, Answer::TimedOut, t);
        assert_eq!(
            h.admit(&u, true, t + Duration::from_secs(1)),
            Admit::Skip("not serving the finalized tag now")
        );
        assert_eq!(h.admit(&u, false, t + Duration::from_secs(1)), Admit::Go);
    }

    #[test]
    fn cooldowns_stop_at_their_longest() {
        assert_eq!(cooldown(0, LIMITED_COOL), Duration::from_secs(30));
        assert_eq!(cooldown(1, LIMITED_COOL), Duration::from_secs(60));
        assert_eq!(cooldown(40, LIMITED_COOL), Duration::from_secs(900));
        assert_eq!(cooldown(40, TAG_COOL), Duration::from_secs(3_600));
    }

    #[test]
    fn the_report_names_providers_never_urls_and_clears() {
        let h = Health::default();
        let u = url(4);
        h.register(
            &u,
            "alchemy",
            Some(Budget {
                per_min: 10,
                burst: 1,
            }),
        );
        let t = Instant::now();
        assert_eq!(h.admit(&u, false, t), Admit::Go);
        h.record(&u, false, Answer::Limited, t);
        assert!(matches!(h.admit(&u, false, t), Admit::Skip(_)));
        let r = h.report();
        assert!(!r.to_string().contains("secret"), "no URL, so no key");
        assert_eq!(r["alchemy"]["calls"], 1);
        assert_eq!(r["alchemy"]["limited"], 1);
        assert_eq!(r["alchemy"]["skipped"], 1);
        assert_eq!(r["alchemy"]["cooling"], true);
        assert_eq!(r["alchemy"]["budget_per_min"], 10);
        assert_eq!(r["alchemy"]["backoff"], 1);
        assert_eq!(h.report()["alchemy"]["calls"], 0, "cleared");
    }

    #[test]
    fn limits_and_timeouts_are_told_apart_from_answers() {
        let ok = |t: &str| classify(&Ok(t.to_string()));
        assert_eq!(
            ok(r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#),
            Answer::Answered
        );
        assert_eq!(
            ok(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"execution reverted: limit exceeded"}}"#
            ),
            Answer::Answered,
            "a revert is the node's answer"
        );
        assert_eq!(
            ok(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":429,"message":"Monthly capacity limit exceeded"}}"#
            ),
            Answer::Limited
        );
        assert_eq!(
            ok(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"daily request count exceeded"}}"#
            ),
            Answer::Limited
        );
        assert_eq!(
            ok(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":408,"message":"Request timeout on the free plan"}}"#
            ),
            Answer::TimedOut
        );
        let status = |s: u16| classify(&Err(HttpStatus { status: s }.into()));
        assert_eq!(status(400), Answer::Answered, "up, refusing the request");
        assert_eq!(status(429), Answer::Limited);
        assert_eq!(status(408), Answer::TimedOut);
        assert_eq!(status(503), Answer::Down);
    }

    #[test]
    fn rotation_starts_each_read_further_along() {
        let items = [1, 2, 3];
        let firsts: std::collections::HashSet<i32> =
            (0..6).map(|_| *rotated(&items).next().unwrap()).collect();
        assert_eq!(firsts.len(), 3);
        assert_eq!(rotated(&items).count(), 3);
        assert_eq!(rotated::<i32>(&[]).count(), 0);
    }

    #[test]
    fn hosts_only() {
        assert_eq!(host_of("http://127.0.0.1:8545"), "127.0.0.1:8545");
        assert_eq!(
            host_of("https://lb.drpc.org/ogrpc?network=x&dkey=k"),
            "lb.drpc.org"
        );
    }
}
