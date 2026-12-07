//! What the runner reads from the chain (TRUST.md#how-the-enclave-talks-to-
//! the-chain): contract getters at a finalized block, acted on only when two
//! allowlisted providers agree. Never through the api.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use botstadia_chain::abi::Results;
use botstadia_chain::rpc::{BlockTag, Client};
use botstadia_chain::{Address, B256, Bytes, U256};

use crate::rpc::{Guarded, Rpc, in_turn};

#[allow(async_fn_in_trait)]
pub trait ChainView {
    /// The newest new-key instruction in effect, with the BundleKey the
    /// chain holds for it (zero until filled).
    async fn newest_instruction(&self) -> anyhow::Result<Option<(u64, B256)>>;
    /// The BundleKey the chain holds for an instruction (zero if unfilled).
    async fn held_key(&self, instruction: u64) -> anyhow::Result<B256>;
    /// An image digest approved and neither retired nor revoked.
    async fn image_usable(&self, digest: B256) -> anyhow::Result<bool>;
    /// A GoogleRootCert hash approved and neither retired nor revoked.
    async fn root_usable(&self, root: B256) -> anyhow::Result<bool>;
    /// A SubmitKey approved and not revoked by any route.
    async fn key_active(&self, key: Address) -> anyhow::Result<bool>;
    /// An address's ETH (latest: a float is spent on inclusion).
    async fn balance(&self, address: Address) -> anyhow::Result<U256>;
    /// A post's root and block time (zero root if no such post).
    async fn post(&self, number: u64) -> anyhow::Result<(B256, u64)>;
    /// Whether a bundle digest has a final rating, or was named a seed bot.
    async fn rated_or_seed(&self, digest: B256) -> anyhow::Result<bool>;
    /// The same, as of the block that recorded post `post`
    /// (TRUST.md#only-rated-bots-play-bettable-sessions).
    async fn rated_or_seed_by_post(&self, digest: B256, post: u64) -> anyhow::Result<bool>;
    /// The latest and the finalized blocks' times: the finality lag.
    async fn head_times(&self) -> anyhow::Result<(u64, u64)>;
    /// Whether a bundle digest was named a seed bot (seated from the CDN).
    async fn seed_bot(&self, digest: B256) -> anyhow::Result<bool>;
    /// The finalized block's number.
    async fn finalized(&self) -> anyhow::Result<u64>;
    /// A ladder's count of rated and seed bots, which the contract keeps.
    async fn ladder_count(&self, ladder: B256) -> anyhow::Result<u64>;
    /// A session's accepted result, if any: whether it voided, its first
    /// places (bit i: the spec's entrant i) and its archive hash.
    async fn result(&self, session: B256) -> anyhow::Result<Option<OnChainResult>>;
    /// The SubmitKey a session is bound to (zero if unanchored).
    async fn bound_key(&self, session: B256) -> anyhow::Result<Address>;
    /// Whether a week is called off, and the final bound to it (zero if none).
    async fn week_state(&self, week: B256) -> anyhow::Result<(bool, B256)>;
    /// A week's field entry hash and the post that first listed it (zero
    /// hash if none): the one field entry the week runs on.
    async fn week_field(&self, week: B256) -> anyhow::Result<(B256, u64)>;
    /// How many posts there are.
    async fn post_count(&self) -> anyhow::Result<u64>;
}

/// A session's accepted result, as the results contract keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnChainResult {
    pub voided: bool,
    pub first_mask: U256,
    pub archive_hash: B256,
}

/// The first provider to answer `$read`: one out of allowance or down never
/// stops what any one may answer (TRUST.md#how-the-enclave-talks-to-the-chain,
/// "Retries happen in the enclave, across the allowlisted providers").
macro_rules! first_answer {
    ($providers:expr, $p:ident => $read:expr) => {{
        let mut last = anyhow::anyhow!("no provider");
        let mut answer = None;
        for $p in $crate::rpc::in_turn(&$providers[..]) {
            match $read {
                Ok(v) => {
                    answer = Some(v);
                    break;
                }
                Err(e) => last = e.into(),
            }
        }
        answer.ok_or(last)
    }};
}
pub(crate) use first_answer;

/// The highest `$read` two providers have both reached: a stuck or lagging
/// one never holds it back, and one alone never moves it. The first two
/// decide while they're within `$spread`; past that, every one is asked.
macro_rules! reached_by_two {
    ($providers:expr, $spread:expr, $p:ident => $read:expr) => {{
        let mut answers: Vec<u64> = Vec::new();
        let mut last = anyhow::anyhow!("no two providers answered");
        for $p in $crate::rpc::in_turn(&$providers[..]) {
            match $read {
                Ok(v) => answers.push(v),
                Err(e) => last = e.into(),
            }
            if answers.len() == 2 && answers[0].abs_diff(answers[1]) <= $spread {
                break;
            }
        }
        reached(answers, $providers.len()).ok_or(last)
    }};
}

/// The second highest, or the one's when one is configured (locally).
fn reached(mut answers: Vec<u64>, configured: usize) -> Option<u64> {
    if configured == 1 {
        return answers.first().copied();
    }
    answers.sort_unstable_by(|a, b| b.cmp(a));
    answers.get(1).copied()
}

/// How far two providers' heads may sit apart before the rest are asked.
const HEAD_SPREAD_S: u64 = 15;
/// And their finalized blocks: about three minutes of blocks.
const FINAL_SPREAD_BLOCKS: u64 = 900;
const FINAL_SPREAD_S: u64 = 180;

/// A provider's client, through its budget and health (crate::rpc). Short
/// timeouts: one that hangs is left for the next.
pub fn client(url: &str) -> Rpc {
    Client::new(Guarded::new(url, Duration::from_secs(10)))
}

// Reads shared by every view of the same providers in this process: the
// runner's loops and each job ask the same questions, and each answer
// holds for a while (TRUST.md#how-the-enclave-talks-to-the-chain, "Its
// chain reads run on a fixed cadence").

/// Block time moves on in seconds, and nothing waits on less: the anchor's
/// margin is seconds, its batch window minutes.
const HEAD_TTL: Duration = Duration::from_secs(2);
/// Finality moves on in minutes.
const FINAL_TTL: Duration = Duration::from_secs(10);
/// Answers at a block number never change: kept, up to this many.
const ANSWERS_KEPT: usize = 4_096;

type Recent = Mutex<HashMap<String, (Instant, u64)>>;

fn heads() -> &'static Recent {
    static M: OnceLock<Recent> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn finals() -> &'static Recent {
    static M: OnceLock<Recent> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn final_times() -> &'static Recent {
    static M: OnceLock<Recent> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn answers() -> &'static Mutex<HashMap<String, Bytes>> {
    static M: OnceLock<Mutex<HashMap<String, Bytes>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// The block that recorded each post: fixed once final.
fn post_blocks() -> &'static Mutex<HashMap<String, u64>> {
    static M: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Whether a view reads from two or more distinct providers.
fn distinct(providers: &[Rpc]) -> bool {
    providers
        .iter()
        .any(|p| p.transport().url() != providers[0].transport().url())
}

/// Which providers a view reads from: what its shared reads are kept under.
fn key_of(providers: &[Rpc]) -> String {
    providers
        .iter()
        .map(|p| p.transport().url())
        .collect::<Vec<_>>()
        .join("\n")
}

fn recent(map: &Recent, key: &str, ttl: Duration) -> Option<u64> {
    let m = map.lock().unwrap_or_else(|e| e.into_inner());
    m.get(key)
        .filter(|(at, _)| at.elapsed() < ttl)
        .map(|(_, v)| *v)
}

/// Keeps the newest: a head or finality two providers reached never goes
/// back because another two answer next.
fn remember(map: &Recent, key: &str, v: u64) -> u64 {
    let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
    let kept = m.get(key).map_or(v, |(_, old)| v.max(*old));
    m.insert(key.to_string(), (Instant::now(), kept));
    kept
}

/// A read two providers have reached, at most `ttl` old. Kept only where
/// two or more distinct providers are configured, as in every image
/// (`serving` needs two): one, perhaps listed twice, is a local chain, whose
/// tests move time and blocks at will.
async fn shared(
    map: &'static Recent,
    providers: &[Rpc],
    key: &str,
    ttl: Duration,
    read: impl std::future::Future<Output = anyhow::Result<u64>>,
) -> anyhow::Result<u64> {
    if !distinct(providers) {
        return read.await;
    }
    if let Some(v) = recent(map, key, ttl) {
        return Ok(v);
    }
    Ok(remember(map, key, read.await?))
}

/// Those of `urls` serving the binding's chain, in their order: the runner
/// acts on a provider only once it does. Never one left of several, which
/// would answer for both from then on. A provider this process has seen
/// serve the chain isn't asked again for each job: its host is pinned, and
/// one cooling down when a job starts stays in that job's view, its reads
/// skipped only while it cools. Boot and every reconnect ask them all
/// ([`TwoProviders::connect`]): one answering another chain is dropped
/// until it serves ours again, and one not answering keeps what it last
/// showed.
pub async fn serving(urls: &[String], chain_id: u64) -> anyhow::Result<Vec<String>> {
    serving_of(urls, chain_id, false).await
}

fn verified() -> &'static Mutex<std::collections::HashSet<(String, u64)>> {
    static M: OnceLock<Mutex<std::collections::HashSet<(String, u64)>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

async fn serving_of(urls: &[String], chain_id: u64, ask_all: bool) -> anyhow::Result<Vec<String>> {
    let mut serving = Vec::new();
    for url in urls {
        let seen = !ask_all
            && verified()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&(url.clone(), chain_id));
        let ok = seen || {
            let answer = client(url).chain_id().await;
            let mut v = verified().lock().unwrap_or_else(|e| e.into_inner());
            match answer {
                Ok(id) if id == chain_id => {
                    v.insert((url.clone(), chain_id));
                    true
                }
                // Another chain: never acted on again until it serves ours.
                Ok(_) => {
                    v.remove(&(url.clone(), chain_id));
                    false
                }
                Err(_) => v.contains(&(url.clone(), chain_id)),
            }
        };
        if ok {
            serving.push(url.clone());
        }
    }
    anyhow::ensure!(
        !serving.is_empty() && serving.len() >= urls.len().min(2),
        "fewer than two allowlisted providers serve chain {chain_id}"
    );
    Ok(serving)
}

/// The newest block time two providers have reached, at most `HEAD_TTL`
/// old.
pub async fn head_time(providers: &[Rpc]) -> anyhow::Result<u64> {
    shared(heads(), providers, &key_of(providers), HEAD_TTL, async {
        reached_by_two!(providers, HEAD_SPREAD_S, p => p.block(BlockTag::Latest).await.map(|b| b.timestamp))
    })
    .await
}

/// The allowlisted providers. Locally both are Anvil; in an image they're
/// pinned hostnames, each checked to serve the binding's chain id.
pub struct TwoProviders {
    pub providers: Vec<Rpc>,
    pub results: Address,
    /// What its shared reads are kept under.
    key: String,
    /// The highest finalized block this view has seen: finality never goes
    /// back, so a provider a step behind never looks like a rollback.
    finalized: std::sync::atomic::AtomicU64,
    /// The results contract's predecessors and cut-offs, once read: its
    /// constructor fixed them for good.
    predecessors: std::sync::OnceLock<Vec<(Address, u64)>>,
}

impl TwoProviders {
    pub fn new(providers: Vec<Rpc>, results: Address) -> Self {
        Self {
            key: format!("{}|{results:#x}", key_of(&providers)),
            providers,
            results,
            finalized: Default::default(),
            predecessors: Default::default(),
        }
    }

    /// Each predecessor results contract with its cut-off block
    /// (TRUST.md#redeploying-a-results-contract): final ratings and
    /// seed-bot namings on it up to its cut-off count as if on this one.
    pub async fn predecessors(&self) -> anyhow::Result<Vec<(Address, u64)>> {
        if let Some(p) = self.predecessors.get() {
            return Ok(p.clone());
        }
        let r = self.agreed(&Results::predecessorsCall {}).await?;
        anyhow::ensure!(r._0.len() == r._1.len(), "a cut-off per predecessor");
        let list: Vec<(Address, u64)> =
            r._0.iter()
                .zip(r._1.iter())
                .map(|(a, c)| (*a, u64::try_from(*c).unwrap_or(u64::MAX)))
                .collect();
        let _ = self.predecessors.set(list.clone());
        Ok(list)
    }

    /// Whether any predecessor rated or named `digest` by its cut-off.
    async fn rated_or_seed_before(&self, digest: B256) -> anyhow::Result<bool> {
        for (p, cutoff) in self.predecessors().await? {
            if self
                .agreed_on(p, &Results::ratingsCall(digest), cutoff)
                .await?
                .set
                || self
                    .agreed_on(p, &Results::seedBotsCall(digest), cutoff)
                    .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A getter on another contract (a predecessor), agreed at `block`.
    async fn agreed_on<C>(&self, to: Address, call: &C, block: u64) -> anyhow::Result<C::Return>
    where
        C: alloy_sol_types::SolCall,
    {
        let raw = self.agreed_raw_on(to, &call.abi_encode(), block).await?;
        Ok(C::abi_decode_returns(&raw)?)
    }

    pub async fn connect(urls: &[String], chain_id: u64, results: Address) -> anyhow::Result<Self> {
        let urls = serving_of(urls, chain_id, true).await?;
        Ok(Self::new(urls.iter().map(|u| client(u)).collect(), results))
    }

    /// A session's binding as included, by two providers: its key and the
    /// anchoring block's time.
    pub async fn anchor_included(&self, session: B256) -> anyhow::Result<(Address, u64)> {
        let call = Results::anchorsCall(session);
        let mut seen: Vec<(Address, u64)> = Vec::new();
        let mut last = anyhow::anyhow!("the providers disagree on the anchor yet");
        for p in in_turn(&self.providers) {
            let read = p.call_typed(self.results, &call, BlockTag::Latest).await;
            match read.map(|r| (r.key, r.time.to::<u64>())) {
                // A binding two see is one: an answer of none may be behind.
                Ok(at) if at.0 != Address::ZERO && seen.contains(&at) => return Ok(at),
                Ok(at) => seen.push(at),
                Err(e) => last = e,
            }
        }
        match seen[..] {
            [only] if self.providers.len() == 1 => Ok(only),
            _ if seen.iter().filter(|at| at.0 == Address::ZERO).count() >= 2 => {
                Ok((Address::ZERO, 0))
            }
            _ => Err(last),
        }
    }

    /// Whether a session's result is accepted, as included, by two.
    pub async fn result_included(&self, session: B256) -> anyhow::Result<bool> {
        let call = Results::resultsCall(session);
        let yes = reached_by_two!(self.providers, 0, p => p
            .call_typed(self.results, &call, BlockTag::Latest)
            .await
            .map(|r| u64::from(r.accepted)))?;
        Ok(yes == 1)
    }

    /// A finalized anchor's block time, which the minimum age runs from.
    pub async fn anchor_time(&self, session: B256) -> anyhow::Result<u64> {
        let a = self.agreed(&Results::anchorsCall(session)).await?;
        anyhow::ensure!(a.key != Address::ZERO, "no final anchor yet");
        Ok(a.time.to::<u64>())
    }

    /// The hash and block of an anchor whose batch's receipt was lost. The
    /// contract keeps a commitment to both, which two providers give, so a
    /// block any provider offers is proven by it.
    pub async fn lost_anchor(
        &self,
        session: B256,
        time: u64,
        spec_hash: B256,
    ) -> anyhow::Result<(B256, u64)> {
        let call = Results::anchorCommitCall(session);
        // Any two alike, so a stuck first hides nothing.
        let mut answers: Vec<B256> = Vec::new();
        for p in in_turn(&self.providers) {
            if let Ok(c) = p.call_typed(self.results, &call, BlockTag::Latest).await
                && c != B256::ZERO
            {
                answers.push(c);
                if self.providers.len() == 1 || answers.iter().filter(|x| **x == c).count() == 2 {
                    break;
                }
            }
        }
        let a = answers
            .last()
            .copied()
            .filter(|c| {
                self.providers.len() == 1 || answers.iter().filter(|x| *x == c).count() >= 2
            })
            .ok_or_else(|| anyhow::anyhow!("no commitment agreed yet"))?;
        let head = reached_by_two!(self.providers, FINAL_SPREAD_BLOCKS, p => p
            .block(BlockTag::Latest)
            .await
            .map(|b| b.number))?;
        let mut lo = head.saturating_sub(700_000);
        let mut hi = head;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let block = first_answer!(self.providers, p => p.block(BlockTag::Number(mid)).await)?;
            if block.timestamp >= time {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        // Several blocks share a second.
        while lo > 0 && lo <= head {
            let block = first_answer!(self.providers, p => p.block(BlockTag::Number(lo)).await)?;
            if block.timestamp != time {
                break;
            }
            let before =
                first_answer!(self.providers, p => p.block(BlockTag::Number(lo - 1)).await)?;
            if commitment(before.hash, before.number, spec_hash) == a {
                return Ok((before.hash, before.number));
            }
            lo += 1;
        }
        anyhow::bail!("no block matches the anchor's commitment")
    }

    async fn agreed<C>(&self, call: &C) -> anyhow::Result<C::Return>
    where
        C: alloy_sol_types::SolCall,
    {
        let block = self.finalized_block().await?;
        self.agreed_at(call, block).await
    }

    /// The highest finalized block two providers have reached, never less
    /// than this view has already seen, at most `FINAL_TTL` old. Asked
    /// once a cadence: every getter then reads at that number, which a
    /// free plan that refuses the tag still serves.
    async fn finalized_block(&self) -> anyhow::Result<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let now = shared(finals(), &self.providers, &self.key, FINAL_TTL, async {
            reached_by_two!(self.providers, FINAL_SPREAD_BLOCKS, p => p
                .block(BlockTag::SETTLED)
                .await
                .map(|b| b.number))
        })
        .await?;
        Ok(self.finalized.fetch_max(now, Relaxed).max(now))
    }

    /// A getter two providers agree on, at `block`: the first two that
    /// answer, so one provider out of allowance or down never stops a read
    /// (one provider answers twice when only one is configured, as locally).
    async fn agreed_at<C>(&self, call: &C, block: u64) -> anyhow::Result<C::Return>
    where
        C: alloy_sol_types::SolCall,
    {
        let raw = self.agreed_raw(&call.abi_encode(), block).await?;
        Ok(C::abi_decode_returns(&raw)?)
    }

    /// The raw answer two providers agree on at `block`, kept: an answer
    /// at a block number never changes.
    async fn agreed_raw(&self, data: &[u8], block: u64) -> anyhow::Result<Bytes> {
        self.agreed_raw_on(self.results, data, block).await
    }

    /// [`Self::agreed_raw`] on contract `to`.
    async fn agreed_raw_on(&self, to: Address, data: &[u8], block: u64) -> anyhow::Result<Bytes> {
        let kept = if to == self.results {
            format!("{}|{}|{block}", self.key, hex::encode(data))
        } else {
            format!("{}|{to:#x}|{}|{block}", self.key, hex::encode(data))
        };
        let keeps = distinct(&self.providers);
        if keeps
            && let Some(a) = answers()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&kept)
        {
            return Ok(a.clone());
        }
        let mut answers = Vec::with_capacity(2);
        let mut last_error = None;
        for p in in_turn(&self.providers) {
            match p.call(to, data, BlockTag::Number(block)).await {
                Ok(v) => answers.push(v),
                Err(e) => last_error = Some(e),
            }
            if answers.len() == 2 {
                break;
            }
        }
        if self.providers.len() == 1 && answers.len() == 1 {
            let again = self.providers[0]
                .call(to, data, BlockTag::Number(block))
                .await?;
            answers.push(again);
        }
        let (Some(y), Some(x)) = (answers.pop(), answers.pop()) else {
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no two providers answered")));
        };
        anyhow::ensure!(x == y, "the providers disagree");
        if keeps {
            let mut all = answers_lock();
            if all.len() >= ANSWERS_KEPT {
                all.clear();
            }
            all.insert(kept, x.clone());
        }
        Ok(x)
    }

    /// The post count at `block`, agreed: zero before the contract existed,
    /// where a call answers with no data at all (found on the testnet: the
    /// bisection below asked blocks from before the deploy, and every
    /// session's hold failed decoding the empty answer).
    async fn post_count_at(&self, block: u64) -> anyhow::Result<u64> {
        use alloy_sol_types::SolCall;
        let raw = self
            .agreed_raw(&Results::postCountCall {}.abi_encode(), block)
            .await?;
        post_count_of(&raw)
    }

    /// The block that recorded post `number`: the first whose post count
    /// reaches it, found by bisection at finalized blocks, and kept.
    async fn post_block(&self, number: u64) -> anyhow::Result<u64> {
        let kept = format!("{}|{number}", self.key);
        let keeps = distinct(&self.providers);
        if keeps
            && let Some(b) = post_blocks()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&kept)
        {
            return Ok(*b);
        }
        let mut hi = self.finalized_block().await?;
        anyhow::ensure!(
            self.post_count_at(hi).await? >= number,
            "post {number} isn't final"
        );
        let mut lo = 0u64;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.post_count_at(mid).await? >= number {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        if keeps {
            post_blocks()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(kept, lo);
        }
        Ok(lo)
    }
}

fn answers_lock() -> std::sync::MutexGuard<'static, HashMap<String, Bytes>> {
    answers().lock().unwrap_or_else(|e| e.into_inner())
}

impl ChainView for TwoProviders {
    async fn newest_instruction(&self) -> anyhow::Result<Option<(u64, B256)>> {
        let count = self.agreed(&Results::instructionCountCall {}).await?;
        for n in (1..=count).rev() {
            if self
                .agreed(&Results::instructionInEffectCall { number: n })
                .await?
            {
                return Ok(Some((n, self.held_key(n).await?)));
            }
        }
        Ok(None)
    }

    async fn held_key(&self, instruction: u64) -> anyhow::Result<B256> {
        Ok(self
            .agreed(&Results::instructionsCall(instruction))
            .await?
            .bundleKey)
    }

    async fn image_usable(&self, digest: B256) -> anyhow::Result<bool> {
        let gate = self.agreed(&Results::imagesCall(digest)).await?;
        Ok(self.agreed(&Results::imageApprovedCall { digest }).await?
            && !gate.retired
            && !gate.revoked)
    }

    async fn root_usable(&self, root: B256) -> anyhow::Result<bool> {
        let gate = self.agreed(&Results::rootsCall(root)).await?;
        Ok(self
            .agreed(&Results::rootApprovedCall { rootHash: root })
            .await?
            && !gate.retired
            && !gate.revoked)
    }

    async fn key_active(&self, key: Address) -> anyhow::Result<bool> {
        // Approval acts on inclusion: the key needs nothing final to start.
        let call = Results::keyActiveCall { key };
        let yes = reached_by_two!(self.providers, 0, p => p
            .call_typed(self.results, &call, BlockTag::Latest)
            .await
            .map(u64::from))?;
        Ok(yes == 1)
    }

    async fn balance(&self, address: Address) -> anyhow::Result<U256> {
        let reached = reached_by_two!(self.providers, 0, p => p
            .balance(address, BlockTag::Latest)
            .await
            .map(|b| u64::try_from(b).unwrap_or(u64::MAX)))?;
        Ok(U256::from(reached))
    }

    async fn post(&self, number: u64) -> anyhow::Result<(B256, u64)> {
        let p = self.agreed(&Results::postsCall(number)).await?;
        Ok((p.root, p.time))
    }

    /// Rated or named here, or on a predecessor by its cut-off: a bot rated
    /// up to a cut-off counts as rated and can't warm up again
    /// (TRUST.md#redeploying-a-results-contract).
    async fn rated_or_seed(&self, digest: B256) -> anyhow::Result<bool> {
        Ok(self.agreed(&Results::ratingsCall(digest)).await?.set
            || self.agreed(&Results::seedBotsCall(digest)).await?
            || self.rated_or_seed_before(digest).await?)
    }

    async fn seed_bot(&self, digest: B256) -> anyhow::Result<bool> {
        if self.agreed(&Results::seedBotsCall(digest)).await? {
            return Ok(true);
        }
        for (p, cutoff) in self.predecessors().await? {
            if self
                .agreed_on(p, &Results::seedBotsCall(digest), cutoff)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every cut-off is before this contract's first post, so a
    /// predecessor's rating counts at any post.
    async fn rated_or_seed_by_post(&self, digest: B256, post: u64) -> anyhow::Result<bool> {
        let block = self.post_block(post).await?;
        Ok(self
            .agreed_at(&Results::ratingsCall(digest), block)
            .await?
            .set
            || self
                .agreed_at(&Results::seedBotsCall(digest), block)
                .await?
            || self.rated_or_seed_before(digest).await?)
    }

    async fn head_times(&self) -> anyhow::Result<(u64, u64)> {
        let latest = head_time(&self.providers).await?;
        let finalized = shared(
            final_times(),
            &self.providers,
            &self.key,
            FINAL_TTL,
            async {
                reached_by_two!(self.providers, FINAL_SPREAD_S, p => p
                .block(BlockTag::SETTLED)
                .await
                .map(|b| b.timestamp))
            },
        )
        .await?;
        Ok((latest, finalized))
    }

    async fn finalized(&self) -> anyhow::Result<u64> {
        self.finalized_block().await
    }

    /// The contract's own count and each predecessor's at its cut-off, read
    /// at that past block (TRUST.md#what-the-enclave-checks-itself).
    async fn ladder_count(&self, ladder: B256) -> anyhow::Result<u64> {
        let mut count: u64 = self
            .agreed(&Results::ladderCountCall(ladder))
            .await?
            .try_into()
            .unwrap_or(u64::MAX);
        for (p, cutoff) in self.predecessors().await? {
            let theirs: u64 = self
                .agreed_on(p, &Results::ladderCountCall(ladder), cutoff)
                .await?
                .try_into()
                .unwrap_or(u64::MAX);
            count = count.saturating_add(theirs);
        }
        Ok(count)
    }

    async fn result(&self, session: B256) -> anyhow::Result<Option<OnChainResult>> {
        let r = self.agreed(&Results::resultsCall(session)).await?;
        Ok(r.accepted.then(|| OnChainResult {
            voided: r.voided,
            first_mask: U256::from(r.firstMask),
            archive_hash: r.archiveHash,
        }))
    }

    async fn bound_key(&self, session: B256) -> anyhow::Result<Address> {
        Ok(self.agreed(&Results::anchorsCall(session)).await?.key)
    }

    async fn week_state(&self, week: B256) -> anyhow::Result<(bool, B256)> {
        let w = self.agreed(&Results::weekStateCall { week }).await?;
        Ok((w.isCancelled, w.finalSession))
    }

    async fn week_field(&self, week: B256) -> anyhow::Result<(B256, u64)> {
        let f = self.agreed(&Results::weekFieldsCall(week)).await?;
        Ok((f.entryHash, f.post))
    }

    async fn post_count(&self) -> anyhow::Result<u64> {
        self.agreed(&Results::postCountCall {}).await
    }
}

/// What the contract keeps of an anchor: `keccak256(abi.encode(hash, block,
/// spec hash))`.
fn commitment(hash: B256, block: u64, spec_hash: B256) -> B256 {
    use alloy_sol_types::SolValue;
    botstadia_chain::keccak256((hash, U256::from(block), spec_hash).abi_encode())
}

/// A chain in memory, for tests (feature `testing`).
#[cfg(feature = "fake-chain")]
#[derive(Default)]
pub struct FakeChain {
    /// (number, held key) of the newest instruction in effect.
    pub instruction: std::cell::Cell<Option<(u64, B256)>>,
    pub approved: std::cell::RefCell<std::collections::HashSet<Address>>,
    pub balances: std::cell::RefCell<std::collections::HashMap<Address, U256>>,
    pub images_ok: std::cell::Cell<bool>,
    pub posts: std::cell::RefCell<std::collections::HashMap<u64, (B256, u64)>>,
    pub rated: std::cell::RefCell<std::collections::HashSet<B256>>,
    /// The post from which a rated bot counts (absent: since forever).
    pub rated_from: std::cell::RefCell<std::collections::HashMap<B256, u64>>,
    /// The latest and finalized blocks' times.
    pub head_times: std::cell::Cell<(u64, u64)>,
    pub seeds: std::cell::RefCell<std::collections::HashSet<B256>>,
    pub finalized: std::cell::Cell<u64>,
    pub ladder_count: std::cell::Cell<u64>,
    pub results: std::cell::RefCell<std::collections::HashMap<B256, OnChainResult>>,
    pub bound: std::cell::RefCell<std::collections::HashMap<B256, Address>>,
    pub weeks: std::cell::RefCell<std::collections::HashMap<B256, (bool, B256)>>,
    pub week_fields: std::cell::RefCell<std::collections::HashMap<B256, (B256, u64)>>,
}

#[cfg(feature = "fake-chain")]
impl FakeChain {
    pub fn genesis() -> Self {
        let f = Self::default();
        f.instruction.set(Some((1, B256::ZERO)));
        f.images_ok.set(true);
        f
    }
}

#[cfg(feature = "fake-chain")]
impl ChainView for FakeChain {
    async fn newest_instruction(&self) -> anyhow::Result<Option<(u64, B256)>> {
        Ok(self.instruction.get())
    }
    async fn held_key(&self, instruction: u64) -> anyhow::Result<B256> {
        Ok(match self.instruction.get() {
            Some((n, k)) if n == instruction => k,
            _ => B256::ZERO,
        })
    }
    async fn image_usable(&self, _digest: B256) -> anyhow::Result<bool> {
        Ok(self.images_ok.get())
    }
    async fn root_usable(&self, _root: B256) -> anyhow::Result<bool> {
        Ok(self.images_ok.get())
    }
    async fn key_active(&self, key: Address) -> anyhow::Result<bool> {
        Ok(self.approved.borrow().contains(&key))
    }
    async fn balance(&self, address: Address) -> anyhow::Result<U256> {
        Ok(self
            .balances
            .borrow()
            .get(&address)
            .copied()
            .unwrap_or_default())
    }
    async fn post(&self, number: u64) -> anyhow::Result<(B256, u64)> {
        Ok(self
            .posts
            .borrow()
            .get(&number)
            .copied()
            .unwrap_or_default())
    }
    async fn rated_or_seed(&self, digest: B256) -> anyhow::Result<bool> {
        Ok(self.rated.borrow().contains(&digest) || self.seeds.borrow().contains(&digest))
    }
    async fn seed_bot(&self, digest: B256) -> anyhow::Result<bool> {
        Ok(self.seeds.borrow().contains(&digest))
    }
    async fn rated_or_seed_by_post(&self, digest: B256, post: u64) -> anyhow::Result<bool> {
        let from = self.rated_from.borrow().get(&digest).copied().unwrap_or(0);
        Ok(self.rated_or_seed(digest).await? && from <= post)
    }
    async fn head_times(&self) -> anyhow::Result<(u64, u64)> {
        Ok(self.head_times.get())
    }
    async fn finalized(&self) -> anyhow::Result<u64> {
        Ok(self.finalized.get())
    }
    async fn ladder_count(&self, _ladder: B256) -> anyhow::Result<u64> {
        Ok(self.ladder_count.get())
    }
    async fn result(&self, session: B256) -> anyhow::Result<Option<OnChainResult>> {
        Ok(self.results.borrow().get(&session).copied())
    }
    async fn bound_key(&self, session: B256) -> anyhow::Result<Address> {
        Ok(self
            .bound
            .borrow()
            .get(&session)
            .copied()
            .unwrap_or_default())
    }
    async fn week_state(&self, week: B256) -> anyhow::Result<(bool, B256)> {
        Ok(self.weeks.borrow().get(&week).copied().unwrap_or_default())
    }
    async fn week_field(&self, week: B256) -> anyhow::Result<(B256, u64)> {
        Ok(self
            .week_fields
            .borrow()
            .get(&week)
            .copied()
            .unwrap_or_default())
    }
    async fn post_count(&self) -> anyhow::Result<u64> {
        Ok(self.posts.borrow().keys().copied().max().unwrap_or(0))
    }
}

/// A `postCount()` answer: no data is no contract yet, so no posts.
fn post_count_of(answer: &[u8]) -> anyhow::Result<u64> {
    use alloy_sol_types::SolCall;
    if answer.is_empty() {
        return Ok(0);
    }
    Ok(Results::postCountCall::abi_decode_returns(answer)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_contract_yet_is_no_posts() {
        assert_eq!(super::post_count_of(&[]).unwrap(), 0);
        let mut seven = [0u8; 32];
        seven[31] = 7;
        assert_eq!(super::post_count_of(&seven).unwrap(), 7);
        assert!(super::post_count_of(&[1, 2, 3]).is_err());
    }
}
