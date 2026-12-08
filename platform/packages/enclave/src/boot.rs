//! A boot, from a fresh SubmitKey to taking work
//! (TRUST.md#bootstrap-and-handover, TRUST.md#submitkey-lifecycle):
//!
//! 1. register on a token binding the key and the chain binding;
//! 2. mint the BundleKey under an unfilled instruction, or fetch it from a
//!    holder by attested exchange;
//! 3. tell the api it holds it, and post a fresh token binding the key, the
//!    BundleKey's public half and the instruction, for the prover;
//! 4. once the proof is published and the float has arrived, send
//!    `approveKey` itself;
//! 5. ready once the chain shows the key active.

use botstadia_attestation_core::Binding;
use botstadia_shared::api::Empty;
use botstadia_shared::platform::{
    BootProof, BootToken, FleetBootProof, FleetBootToken, FleetHolders, Holder,
};

use crate::attest::Attester;
use crate::bundle_key::{self, BundleKey, Context, Plan};
use crate::chain_view::ChainView;
use crate::client::{Machine, Transport};
use crate::submit::Submitter;

/// Polls between sends of an approval not yet seen active.
const APPROVE_AGAIN_POLLS: usize = 30;

/// How long to wait, and how often to look.
pub struct Pace<F> {
    pub pause: F,
    pub polls: usize,
}

/// Register a fresh key on its token. Returns the client, the api's hint of
/// the holders, and the OS versions (`swversion`) the token states, for the
/// image's OS minimum: a boot's OS never changes, so its first token says it
/// for the whole boot.
pub async fn register<T: Transport>(
    transport: T,
    attester: &impl Attester,
    ctx: &Context,
    now_s: u64,
) -> anyhow::Result<(Machine<T>, Vec<Holder>, Vec<String>)> {
    let key = crate::client::fresh_key()?;
    let binding = Binding {
        submit_key: key.address().0.0,
        bundle_key: [0; 32],
        chain_id: ctx.chain_id,
        results: ctx.results.0.0,
        instruction: 0,
    };
    let token = attester.token(&[binding.nonce()], now_s)?;
    let swversion = crate::attest::swversion(&token)?;
    let (m, registered) = Machine::register(
        transport,
        key,
        token,
        ctx.chain_id,
        &format!("{:#x}", ctx.results),
    )
    .await?;
    Ok((m, registered.holders, swversion))
}

/// Mint or fetch the BundleKey, retrying while there's nothing to do.
#[allow(clippy::too_many_arguments)]
pub async fn bundle_key<T: Transport, Fut: std::future::Future<Output = ()>>(
    machine: &Machine<T>,
    view: &impl ChainView,
    attester: &impl Attester,
    ctx: &Context,
    mut holders: Vec<Holder>,
    now_s: impl Fn() -> u64 + Copy,
    pace: &Pace<impl Fn() -> Fut + Copy>,
    on_wait: impl Fn(&str),
) -> anyhow::Result<BundleKey> {
    // Nothing here ends on one failed read: the launch never restarts a
    // container that exits.
    for _ in 0..pace.polls {
        match bundle_key::plan(view, &holders).await {
            Ok(Plan::Mint(n)) => match bundle_key::mint(machine, n).await {
                Ok(Some(key)) => {
                    report(machine, &key, pace).await?;
                    return Ok(key);
                }
                Ok(None) => {}
                Err(e) => on_wait(&format!("mint: {e:#}")),
            },
            Ok(Plan::Fetch(n, list)) => {
                for h in &list {
                    // Ten minutes each: a holder that died is still listed,
                    // and an older one checking us through a provider that
                    // hangs takes minutes. A shorter wait throws away its
                    // late reply, every time.
                    let polls = pace.polls.min(600);
                    match bundle_key::fetch(
                        machine, view, attester, ctx, h, n, now_s, pace.pause, polls,
                    )
                    .await
                    {
                        Ok(key) => {
                            report(machine, &key, pace).await?;
                            return Ok(key);
                        }
                        Err(e) => on_wait(&format!("fetch from {} failed: {e:#}", h.address)),
                    }
                }
            }
            Ok(Plan::Wait(why)) => on_wait(&why),
            Err(e) => on_wait(&format!("the plan: {e:#}")),
        }
        (pace.pause)().await;
        match machine.call::<FleetHolders, _, _>(Empty {}).await {
            Ok(listed) => holders = listed,
            Err(e) => on_wait(&format!("the holders: {e:#}")),
        }
    }
    anyhow::bail!("no BundleKey after {} tries", pace.polls)
}

/// Tell the api, until it hears.
async fn report<T: Transport, Fut: std::future::Future<Output = ()>>(
    machine: &Machine<T>,
    key: &BundleKey,
    pace: &Pace<impl Fn() -> Fut + Copy>,
) -> anyhow::Result<()> {
    let mut tries = 0;
    while let Err(e) = bundle_key::report_holding(machine, key).await {
        tries += 1;
        anyhow::ensure!(tries < pace.polls, "never reported holding: {e:#}");
        (pace.pause)().await;
    }
    Ok(())
}

/// Prove and approve the key; returns once it's active on-chain.
///
/// A minter, whose key would be its instruction's first, must land its
/// approval inside the minting window of its token's issue time. When the
/// finalized head nears the window's end before the key is active, the
/// minter takes a fresh token and proves again, keeping its key, however often: a slow or
/// stopped prover delays a mint and never loses one. It gives up only when it
/// can never be approved (its image retired or revoked) or another key filled
/// the instruction (TRUST.md#minting-a-bundlekey). Any other key waits its
/// polls, as before: it holds a copy of a key another machine holds.
#[allow(clippy::too_many_arguments)]
pub async fn approve<T: Transport, Fut: std::future::Future<Output = ()>>(
    machine: &Machine<T>,
    view: &impl ChainView,
    attester: &impl Attester,
    submitter: &impl Submitter,
    ctx: &Context,
    key: &BundleKey,
    now_s: u64,
    pace: &Pace<impl Fn() -> Fut + Copy>,
) -> anyhow::Result<()> {
    let address = machine.key().address();
    let binding = Binding {
        submit_key: address.0.0,
        bundle_key: key.public,
        chain_id: ctx.chain_id,
        results: ctx.results.0.0,
        instruction: key.instruction,
    };
    let mut now_s = now_s;
    loop {
        let minting = minting(view, key, pace).await?;
        let token = take_token(machine, attester, &binding, now_s, pace).await?;
        let (issued, image) = crate::attest::issued_and_image(&token)?;
        // Near the window's end, by the finalized head (the chain's own view,
        // even across a sequencer halt), a minter takes a fresh token: before
        // the keeper, which releases a minter only past it, could take it for
        // dead.
        let aged = async || {
            minting
                && matches!(view.head_times().await,
                    Ok((_, finalized)) if finalized + REFRESH_BEFORE_S > issued + crate::constants::MINTING_WINDOW_S)
        };
        match prove_and_send(machine, view, submitter, address, key, pace, minting, &aged).await? {
            Sent::Active => return Ok(()),
            Sent::Aged => {}
        }
        // A fresh token, unless none could ever be approved.
        anyhow::ensure!(
            matches!(view.image_usable(image).await, Ok(true) | Err(_)),
            "its image is retired or revoked: the key can never be approved"
        );
        now_s = match view.head_times().await {
            Ok((latest, _)) => latest.max(now_s),
            Err(_) => now_s,
        };
    }
}

/// Whether the key would be its instruction's first: none filled yet. A key
/// another one filled stops the minter (it fetches on its next boot).
async fn minting<Fut: std::future::Future<Output = ()>>(
    view: &impl ChainView,
    key: &BundleKey,
    pace: &Pace<impl Fn() -> Fut + Copy>,
) -> anyhow::Result<bool> {
    let mut tries = 0;
    let held = loop {
        match view.held_key(key.instruction).await {
            Ok(held) => break held,
            Err(e) => {
                tries += 1;
                anyhow::ensure!(tries < pace.polls, "the instruction's key: {e:#}");
                (pace.pause)().await;
            }
        }
    };
    Ok(held.is_zero())
}

/// A fresh token binding the key, published for the prover.
async fn take_token<T: Transport, Fut: std::future::Future<Output = ()>>(
    machine: &Machine<T>,
    attester: &impl Attester,
    binding: &Binding,
    now_s: u64,
    pace: &Pace<impl Fn() -> Fut + Copy>,
) -> anyhow::Result<String> {
    let mut tries = 0;
    let token = loop {
        match attester.token(&[binding.nonce()], now_s) {
            Ok(token) => break token,
            Err(e) => {
                tries += 1;
                anyhow::ensure!(tries < pace.polls, "no boot token: {e:#}");
                (pace.pause)().await;
            }
        }
    };
    let mut tries = 0;
    while let Err(e) = machine
        .call::<FleetBootToken, _, _>(BootToken {
            token: token.clone(),
        })
        .await
    {
        tries += 1;
        anyhow::ensure!(
            tries < pace.polls,
            "the boot token never reached the api: {e:#}"
        );
        (pace.pause)().await;
    }
    Ok(token)
}

/// How one token's proof ended.
enum Sent {
    Active,
    /// A minter's token aged past the minting window first.
    Aged,
}

/// How long before its token's window ends a minter takes a fresh one: well
/// over its look's interval and the finality lag, so its fresh token reaches
/// the api before the keeper would release it.
const REFRESH_BEFORE_S: u64 = 30 * 60;

/// Polls between a minter's looks at the chain: its window and its
/// instruction.
const MINTER_LOOK_POLLS: usize = 60;

/// Wait for the token's proof and the float, then send the approval until
/// the key is active. A minter waits for as long as its token is inside the
/// window; any other key, its polls.
#[allow(clippy::too_many_arguments)]
async fn prove_and_send<T: Transport, Fut: std::future::Future<Output = ()>>(
    machine: &Machine<T>,
    view: &impl ChainView,
    submitter: &impl Submitter,
    address: botstadia_chain::Address,
    key: &BundleKey,
    pace: &Pace<impl Fn() -> Fut + Copy>,
    minting: bool,
    aged: &impl AsyncFn() -> bool,
) -> anyhow::Result<Sent> {
    // A look every so often: whether a minter's token aged out, or another
    // key filled its instruction.
    let look = async |i: usize| -> anyhow::Result<Option<Sent>> {
        if !minting {
            anyhow::ensure!(i < pace.polls, "gave up after {} polls", pace.polls);
            return Ok(None);
        }
        if !i.is_multiple_of(MINTER_LOOK_POLLS) {
            return Ok(None);
        }
        if let Ok(held) = view.held_key(key.instruction).await {
            anyhow::ensure!(
                held.is_zero() || held.0 == key.public,
                "another key filled instruction {}",
                key.instruction
            );
        }
        Ok(aged().await.then_some(Sent::Aged))
    };
    let mut proof = None;
    let mut i = 0;
    while proof.is_none() {
        if let Ok(BootProof {
            journal: Some(j),
            seal: Some(s),
            ..
        }) = machine.call::<FleetBootProof, _, _>(Empty {}).await
        {
            proof = Some((
                hex::decode(j.trim_start_matches("0x"))?,
                hex::decode(s.trim_start_matches("0x"))?,
            ));
            break;
        }
        if let Some(end) = look(i)
            .await
            .map_err(|e| anyhow::anyhow!("the prover never published a proof: {e:#}"))?
        {
            return Ok(end);
        }
        i += 1;
        (pace.pause)().await;
    }
    let (journal, seal) = proof.expect("a proof");
    // Seen once is arrived: asking again could meet a backend a block behind.
    let mut i = 0;
    loop {
        if matches!(view.balance(address).await, Ok(float) if !float.is_zero()) {
            break;
        }
        if let Some(end) = look(i)
            .await
            .map_err(|e| anyhow::anyhow!("the float never arrived: {e:#}"))?
        {
            return Ok(end);
        }
        i += 1;
        (pace.pause)().await;
    }
    // The chain says whether it landed, never the send's answer: sent again
    // until the key is active, and a send that had landed only fails to
    // estimate ("key known").
    let mut last = None;
    let mut i = 0;
    loop {
        if i % APPROVE_AGAIN_POLLS == 0
            && let Err(e) = submitter.approve_key(&journal, &seal).await
        {
            last = Some(e);
        }
        if matches!(view.key_active(address).await, Ok(true)) {
            return Ok(Sent::Active);
        }
        if let Some(end) = look(i).await.map_err(|e| {
            anyhow::anyhow!(
                "the key isn't active on-chain after its approval (last send: {last:?}): {e:#}"
            )
        })? {
            return Ok(end);
        }
        i += 1;
        (pace.pause)().await;
    }
}
