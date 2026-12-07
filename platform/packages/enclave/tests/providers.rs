//! One provider out of allowance or down never stops the runner
//! (TRUST.md#how-the-enclave-talks-to-the-chain): every read and wait goes on
//! to the next, and what needs two still needs two.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use botstadia_chain::sign::Key;
use botstadia_chain::{Address, B256, U256};
use botstadia_enclave::anchor::past_close;
use botstadia_enclave::chain_view::{ChainView, TwoProviders, client};
use botstadia_enclave::rpc::{Budget, Rpc, health};
use botstadia_enclave::submit::{ChainSubmitter, ChainTx};

const CHAIN: u64 = 84532;
const HEAD: u64 = 1_795_370_000;
const FINAL: u64 = 100_000;

/// How a simulated provider behaves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Working,
    /// Out of its allowance: 429 to everything.
    Limited,
    /// A free plan that times out reads at the `finalized` tag (dRPC's
    /// 408), and answers the rest.
    NoTag,
}

/// A provider that answers, or one out of its monthly allowance.
fn provider(working: bool) -> String {
    at_head(working, 0)
}

/// A provider `behind` blocks and seconds behind the others.
fn at_head(working: bool, behind: u64) -> String {
    let mode = if working {
        Mode::Working
    } else {
        Mode::Limited
    };
    fake(mode, behind).0
}

/// A provider nobody answers at: a port never listened on, so no later
/// fake can take it over (and its cooldown).
fn down() -> String {
    "http://127.0.0.1:1".into()
}

/// A simulated provider and how many requests reached it.
fn fake(mode: Mode, behind: u64) -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked_count = Arc::new(AtomicUsize::new(0));
    let counter = asked_count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut seen = Vec::new();
            let mut buf = [0u8; 8192];
            let body = loop {
                let Ok(n) = stream.read(&mut buf) else {
                    break Vec::new();
                };
                if n == 0 {
                    break Vec::new();
                }
                seen.extend_from_slice(&buf[..n]);
                let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&seen[..at]).to_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if seen.len() >= at + 4 + len {
                    break seen[at + 4..at + 4 + len].to_vec();
                }
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let asked: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let tagged = asked["params"]
                .as_array()
                .is_some_and(|ps| ps.iter().any(|p| p == "finalized" || p == "safe"));
            let result = match asked["method"].as_str().unwrap_or_default() {
                "eth_chainId" => serde_json::json!(format!("{CHAIN:#x}")),
                "eth_getTransactionCount" => serde_json::json!("0x7"),
                "eth_getBalance" => serde_json::json!(if behind > 1_000 { "0x0" } else { "0x64" }),
                // `predecessors()`: none (two empty lists).
                "eth_call"
                    if asked["params"][0]["data"]
                        .as_str()
                        .is_some_and(|d| d.starts_with("0x5f6b8d05")) =>
                {
                    serde_json::json!(format!("0x{:064x}{:064x}{:064x}{:064x}", 0x40, 0x60, 0, 0))
                }
                "eth_call" => serde_json::json!(format!("0x{:064x}", 1)),
                "eth_getBlockByNumber" => serde_json::json!({
                    "number": format!("{:#x}", FINAL - behind),
                    "hash": format!("{:#x}", B256::repeat_byte(1)),
                    "timestamp": format!("{:#x}", HEAD - behind),
                }),
                _ => serde_json::Value::Null,
            };
            let (status, answer) = match mode {
                Mode::Limited => (
                    "429 Too Many Requests",
                    serde_json::json!({"jsonrpc": "2.0", "id": asked["id"], "error": {"code": 429, "message": "Monthly capacity limit exceeded"}}),
                ),
                Mode::NoTag if tagged => (
                    "200 OK",
                    serde_json::json!({"jsonrpc": "2.0", "id": asked["id"], "error": {"code": 408, "message": "Request timeout on the free plan"}}),
                ),
                _ => (
                    "200 OK",
                    serde_json::json!({"jsonrpc": "2.0", "id": asked["id"], "result": result}),
                ),
            };
            let answer = answer.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (url, asked_count)
}

fn clients(urls: &[String]) -> Vec<Rpc> {
    urls.iter().map(|u| client(u)).collect()
}

fn submitter(urls: &[String]) -> ChainSubmitter {
    ChainSubmitter {
        providers: clients(urls),
        key: Key::from_bytes(&[7; 32]).unwrap(),
        chain_id: CHAIN,
        results: Address::repeat_byte(5),
        verifier: Address::repeat_byte(6),
        guest_image_id: B256::ZERO,
    }
}

#[tokio::test]
async fn the_first_provider_down_stops_no_anchor_and_no_result() {
    let urls = [provider(false), provider(true), provider(true)];
    let sub = submitter(&urls);
    assert_eq!(sub.next_nonce().await.unwrap(), 7);
    assert!(past_close(&sub, HEAD - 3_600).await.unwrap());
    assert!(!past_close(&sub, HEAD).await.unwrap());
}

#[tokio::test]
async fn what_two_must_answer_takes_any_two() {
    let view = TwoProviders::new(
        clients(&[provider(true), provider(false), provider(true)]),
        Address::repeat_byte(5),
    );
    assert_eq!(view.head_times().await.unwrap(), (HEAD, HEAD));
    assert_eq!(view.balance(Address::ZERO).await.unwrap(), U256::from(100));
    assert!(view.key_active(Address::ZERO).await.unwrap());
}

#[tokio::test]
async fn one_answering_of_several_is_never_two() {
    let urls = [provider(true), provider(false), provider(false)];
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    assert!(view.head_times().await.is_err());
    assert!(
        view.finalized().await.is_err(),
        "finality is never one's word"
    );
    assert!(view.key_active(Address::ZERO).await.is_err());
    assert!(
        TwoProviders::connect(&urls, CHAIN, Address::repeat_byte(5))
            .await
            .is_err(),
        "connecting to one would answer for both from then on"
    );
}

#[tokio::test]
async fn a_stuck_provider_holds_nothing_back_and_one_ahead_moves_nothing() {
    let stuck = at_head(true, 5_000);
    let urls = [stuck.clone(), provider(true), at_head(true, 2)];
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    // The highest two have both reached: the healthy third is asked.
    assert_eq!(view.finalized().await.unwrap(), FINAL - 2);
    assert_eq!(view.head_times().await.unwrap(), (HEAD - 2, HEAD - 2));

    let urls = [provider(true), at_head(true, 4_000), at_head(true, 4_001)];
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    assert!(
        view.finalized().await.unwrap() <= FINAL - 4_000,
        "one ahead alone moves nothing"
    );
    assert!(
        !past_close(&submitter(&urls), HEAD - 3_600).await.unwrap(),
        "nor the close"
    );
}

#[tokio::test]
async fn a_stuck_first_provider_never_hides_the_float() {
    let urls = [at_head(true, 5_000), provider(true), provider(true)];
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    assert_eq!(view.balance(Address::ZERO).await.unwrap(), U256::from(100));
}

/// The free tiers as the live testnet met them (3b-FREE-RPC): one provider
/// out of its allowance, one timing out on the `finalized` tag, one down.
/// While two answer, every read the runner acts on is answered.
#[tokio::test]
async fn free_tier_limits_give_nothing_back_while_two_answer() {
    let (no_tag, no_tag_asked) = fake(Mode::NoTag, 0);
    let (limited, limited_asked) = fake(Mode::Limited, 0);
    let urls = [
        no_tag.clone(),
        limited.clone(),
        down(),
        provider(true),
        provider(true),
    ];
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    let sub = submitter(&urls);
    for round in 0..20u64 {
        assert_eq!(view.finalized().await.unwrap(), FINAL, "round {round}");
        assert_eq!(view.head_times().await.unwrap(), (HEAD, HEAD));
        // Getters read at the finalized number, which the tagless plan serves.
        assert!(view.seed_bot(B256::repeat_byte(round as u8)).await.unwrap());
        assert!(
            view.key_active(Address::repeat_byte(round as u8))
                .await
                .unwrap()
        );
        assert_eq!(view.balance(Address::ZERO).await.unwrap(), U256::from(100));
        assert!(past_close(&sub, HEAD - 3_600).await.unwrap());
        assert_eq!(sub.next_nonce().await.unwrap(), 7);
    }
    // A 429 cools the provider: it's asked once, then skipped.
    assert!(health().cooling(&limited));
    assert_eq!(
        limited_asked.load(Ordering::SeqCst),
        1,
        "skipped while cooling"
    );
    // A tag timeout cools only its tag reads; it still answers at a number.
    assert!(!health().cooling(&no_tag));
    let tag_reads_and_more = no_tag_asked.load(Ordering::SeqCst);
    assert!(tag_reads_and_more > 1, "still asked at a number");
}

/// A provider over its budget is skipped, never asked past it, and the read
/// goes on to the others.
#[tokio::test]
async fn a_provider_is_never_asked_past_its_budget() {
    let (metered, metered_asked) = fake(Mode::Working, 0);
    let urls = [metered.clone(), provider(true), provider(true)];
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    health().set_budget(
        &metered,
        Some(Budget {
            per_min: 1,
            burst: 3,
        }),
    );
    for i in 0..30u8 {
        // Latest reads, never kept: each one asks.
        assert!(view.key_active(Address::repeat_byte(i)).await.unwrap());
    }
    assert!(
        metered_asked.load(Ordering::SeqCst) <= 4,
        "three, and perhaps one refilled: {}",
        metered_asked.load(Ordering::SeqCst)
    );
}

/// Every read starts further along the list: the first provider no longer
/// takes every ask.
#[tokio::test]
async fn reads_spread_across_every_provider() {
    let fakes: Vec<_> = (0..4).map(|_| fake(Mode::Working, 0)).collect();
    let urls: Vec<String> = fakes.iter().map(|(u, _)| u.clone()).collect();
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    for i in 0..40u8 {
        assert!(view.key_active(Address::repeat_byte(i)).await.unwrap());
    }
    for (_, asked) in &fakes {
        assert!(asked.load(Ordering::SeqCst) >= 10, "each takes a share");
    }
}

/// What two providers agreed on at a block number is kept: asking again
/// costs nothing.
#[tokio::test]
async fn an_answer_at_a_block_is_asked_once() {
    let fakes: Vec<_> = (0..2).map(|_| fake(Mode::Working, 0)).collect();
    let urls: Vec<String> = fakes.iter().map(|(u, _)| u.clone()).collect();
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    assert_eq!(view.ladder_count(B256::ZERO).await.unwrap(), 1);
    let after_one: usize = fakes.iter().map(|(_, a)| a.load(Ordering::SeqCst)).sum();
    for _ in 0..10 {
        assert_eq!(view.ladder_count(B256::ZERO).await.unwrap(), 1);
    }
    let after_eleven: usize = fakes.iter().map(|(_, a)| a.load(Ordering::SeqCst)).sum();
    assert_eq!(
        after_one, after_eleven,
        "kept, and finality within its cadence"
    );
}

/// The image's budgets, several jobs holding at once: a busy moment waits
/// for tokens, never fails a read, while the keyless pair is up.
#[tokio::test]
async fn busy_moments_wait_for_budget_never_fail() {
    let fakes: Vec<_> = (0..5).map(|_| fake(Mode::Working, 0)).collect();
    let urls: Vec<String> = fakes.iter().map(|(u, _)| u.clone()).collect();
    let view = TwoProviders::new(clients(&urls), Address::repeat_byte(5));
    // Base, PublicNode, dRPC, Infura, Alchemy: as constants.rs has them.
    for (u, (per_min, burst)) in urls
        .iter()
        .zip([(300, 30), (300, 30), (17, 10), (8, 4), (8, 5)])
    {
        health().set_budget(u, Some(Budget { per_min, burst }));
    }
    let job = |n: u8| {
        let view = &view;
        async move {
            for i in 0..8u8 {
                // Distinct getters at a block: nothing kept answers them.
                let ladder = B256::repeat_byte(n.wrapping_mul(31).wrapping_add(i));
                view.ladder_count(ladder).await.unwrap();
                assert!(view.key_active(Address::repeat_byte(i)).await.unwrap());
            }
        }
    };
    let began = std::time::Instant::now();
    tokio::join!(job(1), job(2), job(3), job(4));
    // The keyed ones were never asked past their burst, their refill and
    // the few seconds a read may owe.
    let secs = began.elapsed().as_secs_f64() + 3.0;
    for ((_, asked), (per_min, burst)) in
        fakes[2..]
            .iter()
            .zip([(17.0, 10.0), (8.0, 4.0), (8.0, 5.0)])
    {
        let allowed = burst + per_min * secs / 60.0 + 1.0;
        let n = asked.load(Ordering::SeqCst) as f64;
        assert!(n <= allowed, "{n} asks against {allowed:.1}");
    }
}

/// A provider's URL holds its key: no error text ever carries it.
#[tokio::test]
async fn no_error_names_a_providers_url() {
    let keyed = client("http://127.0.0.1:1/v2/very-secret-key");
    let e = keyed.chain_id().await.unwrap_err();
    assert!(!format!("{e:#}").contains("very-secret-key"), "{e:#}");
    let e = keyed.chain_id().await.unwrap_err();
    assert!(!format!("{e:#}").contains("very-secret-key"), "{e:#}");
}
