//! Result batches (TRUST.md#submitting-results): one transaction per window
//! carrying every result and final rating the enclave holds.
//!
//! - A batch goes when its window ends, when it reaches the size limit, or
//!   when its oldest entry reaches the age limit. Gas over the cap holds one
//!   whose window ends, never one at its size or its age.
//! - A batch, and every count of what's held, takes only what was queued
//!   before the image's window it's cut in, however late in it that is. So
//!   nothing that delays the loop, an api that answers slowly included,
//!   chooses a moment that says when a session ended.
//! - One not included soon after a send priced to land is replaced at the
//!   same nonce by a smaller one, the rest following in the next, down to
//!   one entry.
//! - The contract skips an entry it won't take with a rejection event; the
//!   rest land, and each entry's job learns which.
//! - A job waits for its entry's inclusion: a session uploads its archive
//!   only then, a warm-up finishes only then.
//! - A send no provider takes, or that reverts, keeps its batch at the front
//!   for the next window, until its entries could no longer land.

use std::sync::{Mutex, mpsc};

use alloy_sol_types::SolCall;
use botstadia_chain::abi::Results;
use botstadia_chain::events::{Contracts, Event, decode};
use botstadia_chain::{Address, B256};

use crate::submit::ChainTx;

pub enum Entry {
    Result(Results::ResultItem),
    Rating(Results::RatingItem),
    /// A session's anchor, in an anchor batch of its own (one per enclave
    /// per window, TRUST.md#how-the-enclave-talks-to-the-chain). An anchor
    /// batcher is fed nothing else.
    Anchor {
        session: B256,
        item: Results::AnchorItem,
    },
}

impl Entry {
    /// What a rejection names: a session id or a bot digest.
    fn id(&self) -> B256 {
        match self {
            Self::Result(r) => r.session,
            Self::Rating(r) => r.bot,
            Self::Anchor { session, .. } => *session,
        }
    }
}

/// An entry's fate: included in a block, or skipped with a reason.
pub type Landed = Result<u64, String>;

struct Pending {
    entry: Entry,
    queued_at: u64,
    done: mpsc::Sender<Landed>,
}

#[derive(Debug, Clone, Copy)]
pub struct BatchLimits {
    /// The image's own window, the grid ages are told on
    /// ([`crate::batching`]).
    pub unit_ms: u64,
    pub window_ms: u64,
    pub size: usize,
    pub age_ms: u64,
    /// Receipt polls before a send counts as held.
    pub hold_polls: usize,
    /// How long an entry whose sends fail outright is kept trying: the
    /// result deadline, past which the contract can't take it anyway. A key
    /// the contract no longer takes fails every send, so its jobs end then.
    pub give_up_ms: u64,
}

pub struct Batcher {
    queue: Mutex<Vec<Pending>>,
    limits: Mutex<BatchLimits>,
    pub results: Address,
    /// Each anchored session's anchor hash and block, from its batch's
    /// `Anchored` event (an anchor batcher only).
    anchored: Mutex<std::collections::HashMap<B256, (B256, u64)>>,
    /// The last flush failed: the next waits for its window, or a failure
    /// would be sent again on every turn of the runner's loop.
    /// Which of the image's windows, plus one; zero for none.
    failed: std::sync::atomic::AtomicU64,
}

/// Replacements at one nonce before a batch waits for its next window: about
/// a minute, and fourteen times the first fee.
const MAX_LEVELS: u32 = 12;

impl Batcher {
    /// A batcher of results and ratings, or (fed only [`Entry::Anchor`]) of
    /// anchors.
    pub fn new(results: Address, limits: BatchLimits) -> Self {
        Self {
            queue: Mutex::new(Vec::new()),
            limits: Mutex::new(limits),
            results,
            anchored: Mutex::new(Default::default()),
            failed: Default::default(),
        }
    }

    fn limits(&self) -> BatchLimits {
        *self.limits.lock().expect("batch limits")
    }

    /// The window and the age limit in force, from the next check on.
    pub fn set(&self, window_ms: u64, age_ms: u64) {
        let mut l = self.limits.lock().expect("batch limits");
        l.window_ms = window_ms;
        l.age_ms = age_ms;
    }

    /// The anchor a landed anchor batch gave `session`: its hash and block.
    pub fn anchor_of(&self, session: B256) -> Option<(B256, u64)> {
        self.anchored
            .lock()
            .expect("anchors")
            .get(&session)
            .copied()
    }

    /// Hold an entry for the next batch; the receiver says how it landed.
    pub fn queue(&self, entry: Entry, now: u64) -> mpsc::Receiver<Landed> {
        let (tx, rx) = mpsc::channel();
        self.queue.lock().expect("batch queue").push(Pending {
            entry,
            queued_at: now,
            done: tx,
        });
        rx
    }

    /// For the heartbeat: how many were held as the image's window `now` is
    /// in began, and the oldest's age in whole windows of the image's (never
    /// anything about what they say).
    pub fn held(&self, now: u64) -> (usize, u64) {
        let unit = self.limits().unit_ms.max(1);
        let q = self.queue.lock().expect("batch queue");
        let cut = q.iter().filter(|p| before(p.queued_at, now, unit));
        let oldest = cut.clone().map(|p| p.queued_at).min().unwrap_or(now);
        (cut.count(), (now / unit).saturating_sub(oldest / unit))
    }

    /// Nothing at all waits for a batch.
    pub fn is_empty(&self) -> bool {
        self.queue.lock().expect("batch queue").is_empty()
    }

    /// Whether an entry is older than its window: a boundary has already
    /// passed without it landing. An enclave takes no new session then
    /// (TRUST.md#submitting-results).
    pub fn overdue(&self, now: u64) -> bool {
        let window = self.limits().window_ms.max(1);
        let last = (now / window).saturating_sub(1) * window;
        let q = self.queue.lock().expect("batch queue");
        q.iter().any(|p| p.queued_at < last)
    }

    /// Whether a batch is due now. With gas over the cap, a window's end
    /// sends only what the next one would find past its age limit, so a held
    /// batch still goes at a boundary and never past its limit.
    pub fn due(&self, now: u64, boundary: bool, over_cap: bool) -> bool {
        let l = self.limits();
        let (unit, window) = (l.unit_ms.max(1), l.window_ms.max(1));
        let q = self.queue.lock().expect("batch queue");
        let cut: Vec<u64> = q
            .iter()
            .map(|p| p.queued_at)
            .filter(|at| before(*at, now, unit))
            .collect();
        let failed = self.failed.load(std::sync::atomic::Ordering::Relaxed);
        // Never on the api's word alone: a failing heartbeat eats the
        // boundary, and the next window still sends.
        let may = failed == 0 || now / unit + 1 > failed;
        // Whether one would be past its age limit when the next `step` ends:
        // off a boundary too, a batch goes as one of the image's windows
        // begins, never at the moment an entry turns a given age.
        let ages = |step: u64| {
            let next = (now / step + 1) * step;
            cut.iter().any(|at| next.saturating_sub(*at) > l.age_ms)
        };
        !cut.is_empty()
            && ((boundary && (!over_cap || ages(window)))
                || (may && (cut.len() >= l.size || ages(unit))))
    }

    /// Send what's held, replacing a held send at the same nonce with a
    /// smaller one until everything has landed. Returns entries landed.
    pub async fn flush<F: std::future::Future<Output = ()>>(
        &self,
        tx: &impl ChainTx,
        now: u64,
        pause: impl Fn() -> F,
    ) -> anyhow::Result<usize> {
        let limits = self.limits();
        let mut landed = 0;
        self.failed.store(0, std::sync::atomic::Ordering::Relaxed);
        loop {
            let mut batch: Vec<Pending> = {
                let mut q = self.queue.lock().expect("batch queue");
                let unit = limits.unit_ms.max(1);
                let (cut, rest): (Vec<_>, Vec<_>) =
                    q.drain(..).partition(|p| before(p.queued_at, now, unit));
                let mut cut = cut.into_iter();
                let batch = cut.by_ref().take(limits.size).collect();
                q.extend(cut.chain(rest));
                batch
            };
            if batch.is_empty() {
                return Ok(landed);
            }
            let receipt = match self.send(tx, &mut batch, &pause).await {
                Ok(r) => r,
                Err(e) => {
                    // Never dropped: back at the front for the next window,
                    // until it could no longer land (TRUST.md#submitting-
                    // results: retried until the batch lands).
                    let mut q = self.queue.lock().expect("batch queue");
                    let mut back = Vec::new();
                    for p in batch {
                        if now.saturating_sub(p.queued_at) >= limits.give_up_ms {
                            let _ = p.done.send(Err(format!("not sent: {e:#}")));
                        } else {
                            back.push(p);
                        }
                    }
                    q.splice(0..0, back);
                    self.failed.store(
                        now / limits.unit_ms.max(1) + 1,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    return Err(e);
                }
            };
            let contracts = Contracts {
                results: self.results,
                settlement: Address::ZERO,
                standing_orders: Address::ZERO,
            };
            let mut rejected: Vec<(B256, String)> = Vec::new();
            for l in &receipt.logs {
                match decode(&contracts, l) {
                    Some(Event::ResultsRejected(r)) => rejected.push((r.id, r.reason)),
                    Some(Event::Anchored(a)) => {
                        self.anchored
                            .lock()
                            .expect("anchors")
                            .insert(a.session, (a.anchor, a.blockNumber));
                    }
                    _ => {}
                }
            }
            for p in batch {
                let anchor_missing = matches!(p.entry, Entry::Anchor { session, .. } if self.anchor_of(session).is_none());
                let fate = match rejected.iter().find(|(id, _)| *id == p.entry.id()) {
                    Some((_, why)) => Err(why.clone()),
                    None if anchor_missing => Err("no anchor in its batch".into()),
                    None => Ok(receipt.block_number),
                };
                let _ = p.done.send(fate);
                landed += 1;
            }
        }
    }

    /// One batch to a receipt: replaced at the same nonce by a smaller one
    /// while held, the rest back in the queue. Errs if no provider takes it
    /// or it reverts.
    async fn send<F: std::future::Future<Output = ()>>(
        &self,
        tx: &impl ChainTx,
        batch: &mut Vec<Pending>,
        pause: &impl Fn() -> F,
    ) -> anyhow::Result<botstadia_chain::rpc::Receipt> {
        let hold_polls = self.limits().hold_polls;
        let nonce = tx.next_nonce().await?;
        let mut level = 0;
        loop {
            let data = encode(batch);
            let hash = tx.send_at(nonce, self.results, data, level).await?;
            for _ in 0..hold_polls {
                if let Some(r) = tx.receipt(hash).await? {
                    anyhow::ensure!(r.succeeded(), "a batch reverted");
                    return Ok(r);
                }
                pause().await;
            }
            // Held: a smaller batch at the same nonce, the rest next.
            anyhow::ensure!(level < MAX_LEVELS, "held through every replacement");
            level += 1;
            if batch.len() > 1 {
                let rest = batch.split_off(batch.len().div_ceil(2));
                let mut q = self.queue.lock().expect("batch queue");
                for (i, p) in rest.into_iter().enumerate() {
                    q.insert(i, p);
                }
            }
        }
    }
}

/// Whether an entry queued at `at` was held as the image's window `now` is in
/// began. `now` is when the loop's turn began, so an entry ahead of it came
/// since, and waits.
fn before(at: u64, now: u64, unit: u64) -> bool {
    at < now / unit * unit
}

fn encode(batch: &[Pending]) -> Vec<u8> {
    let mut items = Vec::new();
    let mut ratings = Vec::new();
    let mut anchors = Vec::new();
    for p in batch {
        match &p.entry {
            Entry::Result(r) => items.push(r.clone()),
            Entry::Rating(r) => ratings.push(r.clone()),
            Entry::Anchor { item, .. } => anchors.push(item.clone()),
        }
    }
    if !anchors.is_empty() {
        return Results::anchorCall { items: anchors }.abi_encode();
    }
    Results::submitCall {
        items,
        ratingItems: ratings,
    }
    .abi_encode()
}
