//! `botstadia-runner`: the session runner. In an enclave image (built
//! without `mock`) its tokens come from Confidential Space's launcher; on
//! the local target it's a native process with mock attestation, which
//! `task local:e2e` starts. Its settings come from the environment
//! (`settings::Settings`).
//!
//! It boots (register, mint or fetch the BundleKey, approve), then steps on
//! a fixed cadence: the runner's boundary work, answering handovers, and the
//! result batch when it's due. Ctrl-C or SIGTERM drains it.

use std::sync::Arc;
use std::time::Duration;

use botstadia_chain::{U256, float};
use botstadia_enclave::batch::{BatchLimits, Batcher};
use botstadia_enclave::batching::Batching;
use botstadia_enclave::boot::{self, Pace};
use botstadia_enclave::bundle_key::{self, Context, Holding};
use botstadia_enclave::chain_view::{TwoProviders, client, head_time};
use botstadia_enclave::client::Http as ApiHttp;
use botstadia_enclave::executor::{JobExecutor, now_ms};
use botstadia_enclave::runner::Runner;
use botstadia_enclave::settings::Settings;
use botstadia_enclave::submit::ChainSubmitter;

/// Where tokens come from: the mock CA locally, the launcher in an image.
#[cfg(feature = "mock")]
fn attester() -> botstadia_enclave::attest::MockAttester {
    botstadia_enclave::attest::MockAttester
}

#[cfg(not(feature = "mock"))]
fn attester() -> botstadia_enclave::attest::Launcher {
    botstadia_enclave::attest::Launcher::default()
}

/// The flat-CPU idle loop on `core`: it runs whenever nothing of a job's
/// does there, so the host sees every job core busy all the time and no
/// session's end (TRUST.md: CPU use stays flat through to its batch).
fn flat_cpu(core: usize) {
    let _ = std::thread::Builder::new()
        .name(format!("idle {core}"))
        .spawn(move || {
            let _ = botstadia_sandbox::pin(&[core]);
            if botstadia_sandbox::idle_priority().is_err() {
                return;
            }
            let mut x = 0u64;
            loop {
                x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
            }
        });
}

/// How far ahead of the chain's its clock may be and still take a session.
const CLOCK_AHEAD_S: u64 = 15 * 60;

/// How often a holder looks for handover messages.
const SERVE_MS: u64 = 1_000;
/// How often a holder tries again the providers that didn't answer.
const RECONNECT_MS: u64 = 600_000;

fn log(line: &str) {
    eprintln!("runner: {line}");
}

/// Ctrl-C or SIGTERM.
async fn stopped() {
    let term = async {
        #[cfg(unix)]
        if let Ok(mut t) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            t.recv().await;
            return;
        }
        std::future::pending::<()>().await
    };
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term => {} }
}

/// Never run: a machine below its image's OS minimum takes no work.
struct NoWork;

impl botstadia_enclave::runner::Executor for NoWork {
    fn run(
        &self,
        offer: &botstadia_shared::platform::JobOffer,
    ) -> botstadia_enclave::runner::Outcome {
        botstadia_enclave::runner::Outcome {
            outcome: if offer.kind == "session" {
                "release"
            } else {
                "fault"
            }
            .into(),
            result: serde_json::json!({"why": "below the image's OS minimum"}),
        }
    }
}

/// A machine whose own token's OS is below its image's minimum serves
/// nothing (TRUST.md#a-runtime-vulnerability-that-could-let-a-bot-escape-
/// its-seat, "The OS minimum"): no BundleKey, no approval, no claims, so no
/// anchors and no results. A boot's OS never changes, so it never will. It
/// heartbeats saying so, for the fleet view, until it's stopped, then
/// deregisters.
async fn refuse_to_serve<T: botstadia_enclave::client::Transport>(
    machine: botstadia_enclave::client::Machine<T>,
    window_ms: u64,
    swversion: &[String],
) -> anyhow::Result<()> {
    let mut runner = Runner::new(Arc::new(machine), NoWork, window_ms, 1, &[]);
    runner.refuse_below_os_minimum();
    runner
        .status
        .insert("swversion".into(), serde_json::json!(swversion));
    let mut stop = Box::pin(stopped());
    loop {
        if let Err(e) = runner.step(now_ms()).await {
            log(&format!("step failed: {e:#}"));
        }
        if runner.is_gone() {
            log("deregistered");
            return Ok(());
        }
        tokio::select! {
            _ = &mut stop => {
                log("draining");
                runner.drain_idle(now_ms(), true);
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
}

fn main() -> anyhow::Result<()> {
    // A worker (a seat's or an arena's process) runs no async runtime: its
    // syscall filter allows no threads it didn't start itself.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("worker") {
        return botstadia_enclave::worker::main(&args[2..]);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    let mut s = Settings::from_env()?;
    // Cores (BOTS.md, one seat at a time per core): the first is the
    // canary's, every other holds one job at a time. In an image every job
    // plays isolated and the runner's capacity is its job cores; locally
    // isolation is opt-in (BOTSTADIA_ISOLATE=1) and capacity is
    // BOTSTADIA_SLOTS.
    let cores = botstadia_sandbox::cores();
    // One seat at a time per physical core (BOTS.md): with SMT on, two
    // "cores" here would be one core's two threads, so an image refuses to
    // serve rather than seat two jobs on one core.
    if cfg!(botstadia_image) && botstadia_sandbox::smt_active() {
        anyhow::bail!("SMT is on: this machine must run with one thread per core");
    }
    let mut measured: Option<(f64, f64)> = None;
    let isolate =
        cfg!(botstadia_image) || std::env::var("BOTSTADIA_ISOLATE").is_ok_and(|v| v == "1");
    if isolate {
        let (canary_core, job_cores) = match cores.split_first() {
            Some((c, rest)) if !rest.is_empty() => (Some(*c), rest.to_vec()),
            _ => (None, cores.clone()),
        };
        let canary = Box::leak(Box::new(botstadia_enclave::canary::Canary::start(
            canary_core,
        )?));
        // This machine against the image's calibration, for the record (the
        // heartbeat carries it; a debug image logs it).
        match botstadia_enclave::canary::measure(&canary.clock(), 3.0) {
            Ok((ticks, fuel)) => {
                log(&format!(
                    "calibration: {ticks:.0} canary ticks/s (image: {}), {fuel:.3e} fuel/s (image: {:.3e})",
                    botstadia_enclave::canary::calibration::TICKS_PER_SECOND,
                    botstadia_enclave::canary::calibration::FUEL_PER_SECOND as f64
                ));
                measured = Some((ticks, fuel));
            }
            Err(e) => log(&format!("calibration failed: {e:#}")),
        }
        if cfg!(botstadia_image) {
            s.slots = job_cores.len().max(1);
            for &core in &job_cores {
                flat_cpu(core);
            }
        }
        botstadia_enclave::play::isolate_jobs(
            std::env::current_exe()?,
            cfg!(botstadia_image),
            canary.clock(),
            job_cores,
        );
        log(&format!(
            "isolating jobs: {} slots, canary on {canary_core:?}",
            s.slots
        ));
    }
    let ctx = Context {
        chain_id: s.chain_id,
        results: s.results,
        project: s.project.clone(),
    };
    let clients = |urls: &[String]| -> Vec<botstadia_enclave::rpc::Rpc> {
        urls.iter().map(|u| client(u)).collect()
    };
    // Tokens and every timing rule run on block time, from whichever
    // provider answers: before registering, the keyless ones.
    let now_s = head_time(&clients(&s.rpc_urls)).await.unwrap_or(0);
    let attester = attester();
    let mut tries = 0;
    let (mut machine, holders, swversion) = loop {
        match boot::register(ApiHttp::new(s.api_url.clone()), &attester, &ctx, now_s).await {
            Ok(registered) => break registered,
            Err(e) => {
                tries += 1;
                anyhow::ensure!(tries < 360, "never registered in an hour: {e:#}");
                log(&format!("registering failed, trying again: {e:#}"));
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    };
    // The way back if the api's nonce and ours ever part: register again on
    // a fresh token, issued at the newest block time we've seen.
    let seen = Arc::new(std::sync::atomic::AtomicU64::new(now_s));
    {
        let seen = seen.clone();
        let binding = botstadia_attestation_core::Binding {
            submit_key: machine.key().address().0.0,
            bundle_key: [0; 32],
            chain_id: s.chain_id,
            results: s.results.0.0,
            instruction: 0,
        };
        machine.set_reregister(Box::new(move || {
            use botstadia_enclave::attest::Attester;
            crate::attester().token(
                &[binding.nonce()],
                seen.load(std::sync::atomic::Ordering::Relaxed),
            )
        }));
    }
    log(&format!("registered {}", machine.address()));
    let minimum = botstadia_enclave::constants::OS_MINIMUM;
    if !botstadia_enclave::constants::os_meets(&swversion, minimum) {
        log(&format!(
            "refusing to serve: this OS {swversion:?} is below the image's minimum {minimum}"
        ));
        return refuse_to_serve(machine, s.window_ms, &swversion).await;
    }
    // An image's providers' keys come from the api, never its launch, whose
    // environment its public token states. The hosts stay the image's own.
    if let Some(chain) = s.keyed_chain {
        use botstadia_shared::api::Empty;
        use botstadia_shared::platform::{FleetRpcKeys, RpcKeys};
        let mut tries = 0;
        let keys: RpcKeys = loop {
            match machine.call::<FleetRpcKeys, _, _>(Empty {}).await {
                Ok(keys) => break keys,
                Err(e) => {
                    tries += 1;
                    anyhow::ensure!(tries < 360, "no RPC keys in an hour: {e:#}");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        };
        s.rpc_urls = botstadia_enclave::constants::rpc_urls(chain, &keys.keys)?;
    }
    let mut tries = 0;
    let mut view = loop {
        match TwoProviders::connect(&s.rpc_urls, s.chain_id, s.results).await {
            Ok(view) => break view,
            Err(e) => {
                tries += 1;
                anyhow::ensure!(tries < 360, "no two providers in an hour: {e:#}");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    };
    let heads = clients(&s.rpc_urls);
    // Block time moves on while the BundleKey is fetched (a handover can take
    // a while), and a peer's token is issued at its own newest block time: so
    // `seen` follows the chain closely until this machine works, and from
    // then on only often enough to register again by.
    let working = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (seen, working) = (seen.clone(), working.clone());
        let heads = clients(&s.rpc_urls);
        tokio::spawn(async move {
            loop {
                if let Ok(time) = head_time(&heads).await {
                    seen.fetch_max(time, std::sync::atomic::Ordering::Relaxed);
                }
                let working = working.load(std::sync::atomic::Ordering::Relaxed);
                let every = if working { 15_000 } else { 500 };
                tokio::time::sleep(Duration::from_millis(every)).await;
            }
        });
    }
    let pace = Pace {
        pause: || tokio::time::sleep(Duration::from_secs(1)),
        polls: 3600,
    };
    let key = boot::bundle_key(
        &machine,
        &view,
        &attester,
        &ctx,
        holders,
        || seen.load(std::sync::atomic::Ordering::Relaxed),
        &pace,
        log,
    )
    .await?;
    log(&format!(
        "holding the BundleKey under instruction {}",
        key.instruction
    ));
    let submitter = ChainSubmitter {
        providers: clients(&s.rpc_urls),
        key: machine.key().clone(),
        chain_id: s.chain_id,
        results: s.results,
        verifier: s.verifier,
        guest_image_id: s.guest_image_id,
    };
    boot::approve(
        &machine,
        &view,
        &attester,
        &submitter,
        &ctx,
        &key,
        head_time(&heads).await.unwrap_or(0),
        &pace,
    )
    .await?;
    working.store(true, std::sync::atomic::Ordering::Relaxed);
    log("approved and funded: taking work");

    let machine = Arc::new(machine);
    let own = Batching::own(s.window_ms);
    let batcher = Arc::new(Batcher::new(
        s.results,
        BatchLimits {
            unit_ms: s.window_ms,
            window_ms: own.window_ms,
            size: 40,
            age_ms: own.result_age_ms,
            hold_polls: 20,
            give_up_ms: botstadia_enclave::constants::RESULT_DEADLINE_S * 1000,
        },
    ));
    // Anchors: one batch per window, held past it only by the gas cap.
    let anchors = Arc::new(Batcher::new(
        s.results,
        BatchLimits {
            unit_ms: s.window_ms,
            window_ms: own.window_ms,
            size: 40,
            age_ms: own.anchor_age_ms,
            hold_polls: 20,
            // One whose sends still fail once it could be held no longer
            // goes back to its job, which gives the session back.
            give_up_ms: own.anchor_age_ms,
        },
    ));
    let executor = JobExecutor {
        ran: Default::default(),
        machine: machine.clone(),
        settings: s.clone(),
        bundle_key: key.clone(),
        batcher: batcher.clone(),
        anchors: anchors.clone(),
    };
    let mut runner = Runner::new(
        machine.clone(),
        executor,
        s.window_ms,
        s.slots,
        &["session", "warmup", "verify", "rekey"],
    );
    runner.ready = true;
    runner.status.insert(
        "binding".into(),
        format!("{}:{:#x}", s.chain_id, s.results).into(),
    );
    runner
        .status
        .insert("bundle_key_instruction".into(), key.instruction.into());
    runner
        .status
        .insert("submit_key".into(), machine.address().into());
    runner
        .status
        .insert("swversion".into(), serde_json::json!(swversion));
    if let Some((ticks, fuel)) = measured {
        runner.status.insert(
            "calibration".into(),
            serde_json::json!({
                "canary_ticks_per_s": ticks.round(),
                "fuel_per_s": fuel.round(),
                // Whether seats are timed by their own CPU time too
                // (keyholder::seat_time), or by the canary alone.
                "seat_cpu_time": botstadia_enclave::keyholder::cpu_ns(std::process::id()).is_some(),
            }),
        );
    }
    // On GCP (an image): who this machine is, and its maintenance notices.
    let on_gcp = cfg!(botstadia_image);
    if on_gcp && let Some((name, zone)) = botstadia_enclave::gce::identity() {
        runner.status.insert("instance".into(), name.into());
        runner.status.insert("zone".into(), zone.into());
    }
    runner.status.insert(
        "budget_versions".into(),
        botstadia_host::budget::LIVE
            .iter()
            .map(|v| v.id)
            .collect::<Vec<_>>()
            .into(),
    );
    let mut checked_maintenance = 0u64;
    let mut holding = Holding::default();
    let (mut draining, mut stopping) = (false, false);
    let (mut served, mut reconnected) = (0u64, now_ms());
    // Gas over the cap, as read at the last boundary.
    let mut over_cap = false;
    let mut stop = Box::pin(stopped());
    loop {
        let now = now_ms();
        if on_gcp && now >= checked_maintenance + 30_000 {
            checked_maintenance = now;
            let noticed = tokio::task::spawn_blocking(botstadia_enclave::gce::maintenance_noticed)
                .await
                .unwrap_or(None);
            match noticed {
                Some(notice) if !runner.status.contains_key("maintenance_at") => {
                    log("maintenance noticed: asking for a second machine");
                    runner.status.insert("maintenance_at".into(), now.into());
                    runner
                        .status
                        .insert("maintenance_notice".into(), notice.into());
                }
                Some(_) => {}
                None => {
                    runner.status.remove("maintenance_at");
                    runner.status.remove("maintenance_notice");
                }
            }
        }
        // The boundary is the clock's, and what's held goes before the api
        // is spoken to: it's never in a result's path, so one that fails,
        // hangs or answers slowly holds no batch
        // (TRUST.md#submitting-results).
        let boundary = runner.at_boundary(now);
        let mut eth = None;
        // Told to stop, what an earlier window left held goes at once: the
        // next boundary may be past the stop's grace. It's still only what
        // was held as this window began, so it says nothing of when.
        let last_call = std::mem::take(&mut stopping);
        if boundary {
            // At every boundary, held entries or not, so the reads say
            // nothing. A price no provider gives holds nothing.
            let (price, balance) = tokio::join!(submitter.gas_price(), submitter.balance());
            let price = price.ok();
            eth = price.zip(balance.ok());
            let b = runner.batching();
            over_cap = price.is_some_and(|p| p > b.gas_cap_wei);
            let gwei = |wei: u128| wei as f64 / 1e9;
            runner.status.insert(
                "gas".into(),
                serde_json::json!({
                    "price_gwei": price.map(gwei),
                    "cap_gwei": gwei(b.gas_cap_wei),
                    "over_cap": over_cap,
                }),
            );
            runner.status.insert(
                "batching".into(),
                serde_json::json!({
                    "window_seconds": b.window_ms / 1000,
                    "anchor_age_limit_seconds": b.anchor_age_ms / 1000,
                    "result_age_limit_seconds": b.result_age_ms / 1000,
                }),
            );
            // Each provider's calls and refusals over the window just ended.
            runner
                .status
                .insert("rpc".into(), botstadia_enclave::rpc::health().report());
            // As the boundary found them, before they're sent.
            let (held, oldest) = batcher.held(now);
            runner.status.insert("held_results".into(), held.into());
            runner
                .status
                .insert("held_age_windows".into(), oldest.into());
        }
        // A machine being stopped has a couple of minutes: no price is worth
        // losing what it holds.
        let wait_for_gas = over_cap && !draining;
        if anchors.due(now, boundary || last_call, wait_for_gas)
            && let Err(e) = anchors
                .flush(&submitter, now, || {
                    tokio::time::sleep(Duration::from_millis(250))
                })
                .await
        {
            log(&format!("anchor batch failed, retrying next window: {e:#}"));
        }
        if batcher.due(now, boundary || last_call, wait_for_gas)
            && let Err(e) = batcher
                .flush(&submitter, now, || {
                    tokio::time::sleep(Duration::from_millis(250))
                })
                .await
        {
            log(&format!("batch failed, retrying next window: {e:#}"));
        }
        // At a boundary, the one now says it instead.
        if last_call && !boundary {
            runner.drain_idle(now, batcher.is_empty() && anchors.is_empty());
        }
        if boundary {
            let needed = |sessions| eth.map(|(price, _)| float::needs(price, sessions));
            let covered = eth.is_none_or(|(price, balance)| {
                balance >= U256::from(float::needs(price, runner.held() + 1))
            });
            let overdue = batcher.overdue(now);
            // Its clock is the one it booted with, for good. One ahead of the
            // chain's would give up on a session it anchored, so it takes
            // none; a chain stopped as long looks the same, and is reason
            // enough too. A head nobody gives says nothing.
            let ahead = head_time(&submitter.providers)
                .await
                .ok()
                .map(|head| (now / 1000).saturating_sub(head));
            let clock = ahead.is_none_or(|s| s <= CLOCK_AHEAD_S);
            runner.sessions = covered && !overdue && clock;
            runner.status.insert("clock_ahead".into(), (!clock).into());
            runner
                .status
                .insert("results_overdue".into(), overdue.into());
            runner.status.insert(
                "eth".into(),
                serde_json::json!({
                    "balance_wei": eth.map(|(_, b)| b.to_string()),
                    "needed_wei": needed(runner.held()).map(|n| n.to_string()),
                    "covers_another": covered,
                }),
            );
        }
        match runner.step(now).await {
            Ok(step) => {
                if let Some(id) = &step.claimed {
                    log(&format!("claimed {id}"));
                }
            }
            Err(e) => log(&format!("step failed: {e:#}")),
        }
        let b = runner.batching();
        batcher.set(b.window_ms, b.result_age_ms);
        anchors.set(b.window_ms, b.anchor_age_ms);
        // A provider dropped when it last connected comes back, so a holder
        // can hand over whichever two answer by then.
        if now >= reconnected + RECONNECT_MS {
            reconnected = now;
            if view.providers.len() < s.rpc_urls.len()
                && let Ok(again) = TwoProviders::connect(&s.rpc_urls, s.chain_id, s.results).await
                // As many, perhaps others: one recovered for one gone down.
                && again.providers.len() >= view.providers.len()
            {
                view = again;
            }
        }
        if now >= served + SERVE_MS
            && let Err(e) = {
                served = now;
                bundle_key::serve(
                    &machine,
                    &view,
                    &attester,
                    &ctx,
                    &key,
                    &mut holding,
                    async || head_time(&heads).await.unwrap_or(0),
                )
                .await
            }
        {
            log(&format!("handover failed: {e:#}"));
        }
        if runner.is_gone() {
            log("drained and deregistered");
            return Ok(());
        }
        if draining {
            tokio::time::sleep(Duration::from_millis(250)).await;
        } else {
            tokio::select! {
                _ = &mut stop => {
                    log("draining");
                    runner.drain_idle(now_ms(), batcher.is_empty() && anchors.is_empty());
                    draining = true;
                    stopping = true;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }
}
