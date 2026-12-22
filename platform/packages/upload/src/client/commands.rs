//! Talking to BotStadia: `login`, `key`, `upload`, `status`, `rekey`,
//! `confirm-wallet`, `retire` and `sign` (BOTS.md#builder-tooling), with
//! their arguments, shared by the CLI and the standalone tool.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use botstadia_chain::rpc::{Client, Http};
use botstadia_shared::api::Empty;
use botstadia_shared::platform::*;

use super::{Settings, api, config, program, when};
use crate::author::AuthorKey;
use crate::proof::{self, Expect};
use crate::seal::{self, Sealed};

#[derive(Debug, clap::Args)]
pub struct LoginArgs {
    /// An api key from the site's API keys page (testnet.botstadia.com's,
    /// with --testnet).
    #[arg(long)]
    pub key: String,
    /// Use the public testnet (testnet.botstadia.com: Base Sepolia, test
    /// USDC, no real money) instead of botstadia.com.
    #[arg(long, conflicts_with = "api")]
    pub testnet: bool,
    /// Another api to talk to, keeping every other setting (local work).
    #[arg(long)]
    pub api: Option<String>,
}

pub fn login(args: LoginArgs) -> Result<()> {
    let mut s = Settings::load()?;
    s.api_key = Some(args.key);
    if args.testnet {
        s.point_at(&config::TESTNET);
    } else if args.api.is_some() {
        s.api_url = args.api;
    } else {
        s.point_at_prod();
    }
    s.apply_env();
    s.save()?;
    let status: BuilderStatus = api::call::<BuilderStatusGet>(&s, &Empty {})?;
    let on = if args.testnet {
        " on the testnet (test USDC, no real money)"
    } else {
        ""
    };
    println!(
        "Signed in{on}: {} bot(s) on this account.",
        status.bots.len()
    );
    Ok(())
}

#[derive(Debug, clap::Subcommand)]
pub enum KeyCommand {
    /// Show the author key's recovery phrase, to write down.
    Phrase,
    /// Restore the author key from its recovery phrase on this machine.
    Restore {
        /// The 24 words (asked for if left out).
        #[arg(long)]
        phrase: Option<String>,
    },
    /// The author key's public address.
    Show,
}

pub fn key(command: KeyCommand) -> Result<()> {
    match command {
        KeyCommand::Phrase => {
            let key = config::author_key()?;
            println!("{}", key.phrase());
            let mut s = Settings::load()?;
            s.phrase_shown = Some(true);
            s.save()
        }
        KeyCommand::Restore { phrase } => {
            let phrase = match phrase {
                Some(p) => p,
                None => config::ask("Recovery phrase: ")?,
            };
            let key = AuthorKey::from_phrase(&phrase)?;
            if let Some(existing) = config::stored_key()?
                && existing.address() != key.address()
            {
                bail!(
                    "this machine already has a different author key ({}); move it aside first",
                    existing.address()
                );
            }
            config::save_key(&key)?;
            println!("Restored author key {}", key.address());
            Ok(())
        }
        KeyCommand::Show => {
            let key = config::stored_key()?
                .ok_or_else(|| anyhow!("no author key on this machine yet"))?;
            println!("{}", key.address());
            Ok(())
        }
    }
}

fn rpc_pair(s: &Settings) -> Result<(Client<Http>, Client<Http>)> {
    let urls = s
        .rpc_urls
        .clone()
        .or_else(|| {
            let t = s.built_in()?;
            Some(t.rpc_urls.iter().map(|u| u.to_string()).collect())
        })
        .ok_or_else(|| anyhow!("no RPC providers configured (BOTSTADIA_RPC_URLS)"))?;
    let a = urls
        .first()
        .ok_or_else(|| anyhow!("no RPC providers configured"))?
        .clone();
    let b = urls.get(1).cloned().unwrap_or_else(|| a.clone());
    if urls.len() < 2 && s.target.as_deref() != Some("local") {
        bail!("the BundleKey check needs two RPC providers that agree");
    }
    Ok((Client::new(Http::new(a)), Client::new(Http::new(b))))
}

fn expect(s: &Settings) -> Result<Expect> {
    let built_in = s.built_in();
    Ok(Expect {
        chain_id: s
            .chain_id
            .or(built_in.map(|t| t.chain_id))
            .ok_or_else(|| anyhow!("no chain id configured"))?,
        results: s
            .results
            .as_deref()
            .or(built_in.map(|t| t.results))
            .ok_or_else(|| anyhow!("no results contract configured"))?
            .parse()?,
        project: s
            .project
            .clone()
            .or(built_in.map(|t| t.project.to_string()))
            .ok_or_else(|| anyhow!("no project configured"))?,
    })
}

/// The BundleKey in force, checked against the chain ourselves.
fn bundle_key(s: &Settings) -> Result<proof::Checked> {
    let proofs: Vec<serde_json::Value> = api::call_public::<PublicBootProofs>(s, &Empty {})?;
    let pairs: Vec<(String, String)> = proofs
        .iter()
        .filter_map(|p| {
            Some((
                p["token"].as_str()?.to_string(),
                p["journal"].as_str()?.to_string(),
            ))
        })
        .collect();
    let (a, b) = rpc_pair(s)?;
    let expect = expect(s)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(proof::check_any((&a, &b), &expect, &pairs))
}

fn print_notices(notices: &[String]) {
    for n in notices {
        println!("! {}", when::notice(n));
    }
}

#[derive(Debug, clap::Args)]
pub struct UploadArgs {
    /// The bundle ZIP (`botstadia build` or `botstadia bundle` makes it).
    pub bundle: PathBuf,
    /// The bot's name on BotStadia.
    #[arg(long)]
    pub name: String,
}

pub fn upload(args: UploadArgs) -> Result<()> {
    let mut s = Settings::load()?;
    let zip = std::fs::read(&args.bundle)
        .with_context(|| format!("reading {}", args.bundle.display()))?;
    let manifest = super::bundle::read_manifest(&zip)?;
    let key = config::author_key()?;
    config::offer_phrase(&mut s, &key)?;
    let checked = bundle_key(&s)?;
    let sealed: Sealed = seal::seal_bundle(&zip, &checked.bundle_key, &key.x25519_public())?;
    let receipt: UploadReceipt = api::call::<BundlesUpload>(
        &s,
        &BundleUpload {
            name: args.name,
            arena_id: manifest.arena.clone(),
            payload_schema: manifest.payload_schema_version,
            kind: format!("{:?}", manifest.kind).to_lowercase(),
            digest: sealed.digest.clone(),
            author_address: key.address(),
            author_x25519: format!("0x{}", hex::encode(key.x25519_public())),
            bundle_key_pub: format!("0x{}", hex::encode(checked.bundle_key)),
            instruction: checked.instruction,
            wrapped_bundle_key: Sealed::b64(&sealed.wrapped_bundle_key),
            wrapped_author_key: Sealed::b64(&sealed.wrapped_author_key),
            ciphertext: Sealed::b64(&sealed.ciphertext),
        },
    )?;
    println!(
        "Uploaded {} as bot {}. Verification is queued ({} ahead).",
        sealed.digest, receipt.bot_id, receipt.queue_ahead
    );
    println!("Payout address: {}", receipt.payout_address);
    if !receipt.earning {
        println!(
            "This bot isn't earning: its wins pay you nothing until you opt in on the site (Start earning). \
             Builders in places where betting is barred can't earn the share."
        );
    }
    print_notices(&receipt.notices);
    Ok(())
}

pub fn status() -> Result<()> {
    let s = Settings::load()?;
    let st: BuilderStatus = api::call::<BuilderStatusGet>(&s, &Empty {})?;
    println!(
        "Payout address: {} ({})",
        st.payout_address,
        if st.earning { "earning" } else { "not earning" }
    );
    for b in &st.bots {
        let mut line = format!(
            "{}  {}  {}  {}  {}",
            b.name, b.id, b.arena_id, b.state, b.digest
        );
        if let Some(w) = &b.warmup {
            line.push_str(&format!("  warm-up: {w}"));
        }
        if let Some(n) = b.queue_ahead {
            line.push_str(&format!("  ({n} ahead)"));
        }
        if b.awaiting_rekey {
            line.push_str(&format!("  awaiting a rekey: run `{} rekey`", program()));
        }
        if let Some(at) = b.retiring_at {
            line.push_str(&format!("  retiring {}", when::local(at)));
        }
        println!("{line}");
    }
    print_notices(&st.notices);
    Ok(())
}

/// The author key already on this machine, never a new one: signing and
/// rekeying with a fresh key would prove nothing.
fn existing_key() -> Result<AuthorKey> {
    config::stored_key()?.ok_or_else(|| {
        anyhow!(
            "no author key on this machine: `{} key restore` it from your recovery phrase",
            program()
        )
    })
}

pub fn rekey() -> Result<()> {
    let s = Settings::load()?;
    let key = existing_key()?;
    let needed: Vec<RekeyNeeded> = api::call::<RekeyList>(&s, &Empty {})?;
    if needed.is_empty() {
        println!("Nothing awaits a rekey.");
        return Ok(());
    }
    let checked = bundle_key(&s)?;
    for n in needed {
        let wrapped = seal::from_b64(&n.wrapped_author_key)?;
        let rewrapped = seal::rekey(
            &key.x25519_secret(),
            &n.digest,
            &wrapped,
            &checked.bundle_key,
        )
        .with_context(|| {
            format!(
                "{}: this author key can't open its copy (is it the key you uploaded with?)",
                n.name
            )
        })?;
        api::call::<RekeySubmitPost>(
            &s,
            &RekeySubmit {
                bot_id: n.bot_id.clone(),
                wrapped_bundle_key: Sealed::b64(&rewrapped),
                bundle_key_pub: format!("0x{}", hex::encode(checked.bundle_key)),
                instruction: checked.instruction,
            },
        )?;
        println!(
            "Rekeyed {}: it plays again once an enclave has checked it.",
            n.name
        );
    }
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct ConfirmWalletArgs {
    /// The wallet address the site is binding.
    pub address: String,
    /// Don't ask before signing (for scripts that already showed the address).
    #[arg(long)]
    pub yes: bool,
}

pub fn confirm_wallet(args: ConfirmWalletArgs) -> Result<()> {
    let s = Settings::load()?;
    let address = args.address.to_lowercase();
    anyhow::ensure!(
        address.len() == 42 && address.starts_with("0x"),
        "a wallet address is 0x and 40 hex digits"
    );
    let st: BuilderStatus = api::call::<BuilderStatusGet>(&s, &Empty {})?;
    let key = existing_key()?;
    println!("Bind wallet {address} to your account at once.");
    println!("Don't go on if you didn't start this on the site yourself.");
    if !args.yes {
        if !config::interactive() {
            bail!("run it interactively, or pass --yes once you've checked the address");
        }
        if !config::ask("Sign? [y/N] ")?.eq_ignore_ascii_case("y") {
            bail!("not signed");
        }
    }
    let signature = key.sign(&confirm_wallet_message(&st.account, &address))?;
    match api::call_public::<WalletConfirmPost>(
        &s,
        &WalletConfirm {
            account: st.account,
            wallet: address,
            signature,
        },
    ) {
        Ok(_) => {
            println!("Done: the wallet binds now.");
            Ok(())
        }
        Err(e) if e.to_string().contains("oldest bot") => bail!(
            "{e}. This machine's author key isn't the one your oldest bot was uploaded with: \
             restore that one with `{} key restore` and try again",
            program()
        ),
        Err(e) => Err(e),
    }
}

#[derive(Debug, clap::Args)]
pub struct RetireArgs {
    /// The bot: its id, as `status` and the site's Your bots list it, or its
    /// name on this account.
    pub bot: String,
    /// Stop its waiting retirement instead: any, however it was started.
    #[arg(long)]
    pub stop: bool,
    /// Don't ask before signing (for scripts that already showed the text).
    #[arg(long)]
    pub yes: bool,
}

/// A fresh request id, so a retirement's signature is good once.
fn fresh_request() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no randomness: {e}"))?;
    Ok(hex::encode(bytes))
}

/// The author key's signed request to start (or stop) a bot's retirement,
/// over exactly the message the api checks
/// ([`botstadia_shared::platform::retirement_message`]).
pub fn retirement_request(
    key: &AuthorKey,
    bot_id: &str,
    stop: bool,
    request: &str,
) -> Result<(String, RetireSigned)> {
    let action = if stop { "stop" } else { "start" };
    let message = retirement_message(action, bot_id, request);
    let signature = key.sign(&message)?;
    Ok((
        message,
        RetireSigned {
            bot_id: bot_id.to_string(),
            request: request.to_string(),
            signature,
        },
    ))
}

/// Whether `bot` reads as a bot's id: 32 hex digits, in either case.
fn looks_like_id(bot: &str) -> bool {
    bot.len() == 32 && bot.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A bot named by its id or, where this machine is signed in, by its name on
/// the account. An id is taken as it stands, with no api call, so a builder
/// who has lost the account needs no api key. A name is looked for among the
/// bots it could apply to: one still playing to start a retirement
/// (verifying or active), any not retired to stop one.
fn bot_id_of(s: &Settings, bot: &str, stop: bool) -> Result<String> {
    if looks_like_id(bot) {
        // As the api makes them: lower-case hex.
        return Ok(bot.to_ascii_lowercase());
    }
    let Ok(status) = s
        .api_key()
        .and_then(|_| api::call::<BuilderStatusGet>(s, &Empty {}))
    else {
        return Ok(bot.to_string());
    };
    let named: Vec<&BotStatus> = status
        .bots
        .iter()
        .filter(|b| b.name == bot)
        .filter(|b| {
            if stop {
                b.state != "retired"
            } else {
                matches!(b.state.as_str(), "verifying" | "active")
            }
        })
        .collect();
    match named.as_slice() {
        [] => Ok(bot.to_string()),
        [one] => Ok(one.id.clone()),
        many => bail!(
            "{} bots on this account are called {bot}: name one by its id ({})",
            many.len(),
            many.iter()
                .map(|b| b.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Start or stop a bot's retirement with its author key
/// (MONEY.md#retiring-a-bot, TRUST.md#bundle-encryption), with or without the
/// account: the signature alone names the bot, so no api key is sent, and an
/// api key could never retire a bot anyway. It signs only that message,
/// which names the bot and a fresh request id, so its signature can't be
/// replayed or stand for anything else; it never signs text it's handed,
/// which a phisher could word as something else (a wallet bind, say).
pub fn retire(args: RetireArgs) -> Result<()> {
    let s = Settings::load()?;
    let key = existing_key()?;
    let bot = bot_id_of(&s, &args.bot, args.stop)?;
    let (message, signed) = retirement_request(&key, &bot, args.stop, &fresh_request()?)?;
    println!("Sign with author key {}:\n\n{message}\n", key.address());
    if args.stop {
        println!("This stops every retirement waiting on bot {bot}, however it was started.");
    } else {
        println!(
            "Bot {bot} keeps playing through the waiting period, then retires for good at the first field freeze after it \
             (a bot in a running week plays that week out). Only this author key can stop it."
        );
        println!("Don't go on if you didn't mean to retire it.");
    }
    if !args.yes {
        if !config::interactive() {
            bail!("run it interactively, or pass --yes once you've checked the text");
        }
        let ask = if args.stop {
            "Stop its retirement? [y/N] "
        } else {
            "Retire it? [y/N] "
        };
        if !config::ask(ask)?.eq_ignore_ascii_case("y") {
            bail!("not signed");
        }
    }
    let state: RetirementState = if args.stop {
        api::call_public::<RetireStopByAuthor>(&s, &signed)?
    } else {
        api::call_public::<RetireByAuthor>(&s, &signed)?
    };
    match (args.stop, state.state.as_str()) {
        (true, _) => println!("Stopped: {bot} keeps playing."),
        (false, "done") => println!("Done: {bot} is retired."),
        (false, _) => println!(
            "Started: {bot} retires at the first field freeze after {}, and plays out any week it's in. To stop it: `{} retire {bot} --stop`.",
            when::local(state.effective_at),
            program()
        ),
    }
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct SignArgs {
    /// `code-exposed`: mark the bot code-exposed because its author key
    /// leaked (sent at once). `start` and `stop` are `retire`'s, kept for
    /// those used to them.
    pub action: String,
    /// The bot's id, as `status` and the site list it.
    #[arg(long)]
    pub bot: String,
    /// Don't ask before signing (for scripts that already showed the text).
    #[arg(long)]
    pub yes: bool,
}

/// Sign with the author key and send it: marking a bot code-exposed, or
/// (as `retire`) starting or stopping its retirement.
pub fn sign(args: SignArgs) -> Result<()> {
    match args.action.as_str() {
        "code-exposed" => code_exposed(args),
        "start" | "stop" => retire(RetireArgs {
            stop: args.action == "stop",
            bot: args.bot,
            yes: args.yes,
        }),
        other => bail!("`{other}` isn't an action: code-exposed (or start or stop, as `retire`)"),
    }
}

/// Mark a bot code-exposed with its author key, because that key leaked
/// (TRUST.md#a-leaked-bundlekey-cant-be-taken-back): a label only, which
/// can't be undone, and its backers are told. It signs only that message.
fn code_exposed(args: SignArgs) -> Result<()> {
    let s = Settings::load()?;
    let message = botstadia_shared::platform::code_exposed_message(&args.bot);
    let key = existing_key()?;
    eprintln!("Sign with author key {}:\n\n{message}\n", key.address());
    eprintln!("Do this only if this bot's author key may have leaked: it can't be undone.");
    if !args.yes {
        if !config::interactive() {
            bail!("run it interactively, or pass --yes once you've checked the text");
        }
        if !config::ask("Mark it code-exposed? [y/N] ")?.eq_ignore_ascii_case("y") {
            bail!("not marked");
        }
    }
    let signature = key.sign(&message)?;
    api::call_public::<botstadia_shared::platform::BotCodeExposed>(
        &s,
        &botstadia_shared::platform::CodeExposedSigned {
            bot_id: args.bot.clone(),
            by: "author".into(),
            signature,
        },
    )?;
    println!("Done: {} is marked code-exposed.", args.bot);
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct BundleArgs {
    /// The bot's program: a component for the `agent` world.
    #[arg(long)]
    pub component: PathBuf,
    #[arg(long)]
    pub arena: String,
    /// The arena's payload schema version.
    #[arg(long)]
    pub schema: u32,
    /// `policy`, `rust` or `c`.
    #[arg(long)]
    pub kind: String,
    /// A model, as `name=path.onnx`, in order; repeat for more.
    #[arg(long = "model", value_name = "NAME=PATH")]
    pub models: Vec<String>,
    /// Makes the same files a new bot (BOTS.md#bundles).
    #[arg(long)]
    pub nonce: Option<String>,
    /// Where to write the ZIP.
    #[arg(long)]
    pub out: PathBuf,
}

/// The deterministic bundle ZIP from a component and any models, as
/// `botstadia bundle` makes it, but with no session host: models aren't
/// preflighted here (an enclave's verification does that on upload).
pub fn bundle(args: BundleArgs) -> Result<()> {
    use botstadia_interface::bundle::{BotKind, Manifest, ModelEntry};
    let kind = match args.kind.as_str() {
        "policy" => BotKind::Policy,
        "rust" => BotKind::Rust,
        "c" => BotKind::C,
        other => bail!("`{other}` isn't a kind: policy, rust or c"),
    };
    let mut manifest = Manifest::new(&args.arena, args.schema, kind);
    manifest.nonce = args.nonce;
    let mut models = Vec::new();
    for spec in &args.models {
        let (name, path) = spec.split_once('=').context("a model is NAME=PATH")?;
        manifest.models.push(ModelEntry {
            name: name.into(),
            path: format!("artifacts/{name}.onnx"),
        });
        models.push(std::fs::read(path).with_context(|| format!("reading {path}"))?);
    }
    let component = std::fs::read(&args.component)
        .with_context(|| format!("reading {}", args.component.display()))?;
    let zip = super::bundle::write(&manifest, &component, &models)?;
    if let Some(parent) = args.out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&args.out, &zip).with_context(|| format!("writing {}", args.out.display()))?;
    println!("{} · {}", args.out.display(), crate::digest(&zip));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `retire` posts is the author key's signature over exactly the
    /// message the api checks, naming the bot and the request.
    #[test]
    fn a_retirement_request_is_signed_over_the_api_s_message() {
        let key = AuthorKey::from_secret([7; 32]);
        for stop in [false, true] {
            let (message, signed) = retirement_request(&key, "bot-1", stop, "req-9").unwrap();
            let action = if stop { "stop" } else { "start" };
            assert_eq!(message, retirement_message(action, "bot-1", "req-9"));
            assert_eq!(
                (signed.bot_id.as_str(), signed.request.as_str()),
                ("bot-1", "req-9")
            );
            let signature: botstadia_chain::Bytes = signed.signature.parse().unwrap();
            let signer =
                botstadia_chain::sign::recover_low_s(message.as_bytes(), &signature).unwrap();
            assert_eq!(format!("{signer:#x}"), key.address().to_lowercase());
        }
    }

    /// An id is sent as it stands, with no api call; a name is looked up.
    #[test]
    fn a_bot_id_is_known_by_its_shape() {
        assert!(looks_like_id("0123456789abcdef0123456789ABCDEF"));
        assert!(!looks_like_id("Mantis"));
        assert!(!looks_like_id("0123456789abcdef0123456789abcde"));
        assert!(!looks_like_id("0123456789abcdef0123456789abcdeg"));
    }

    #[test]
    fn each_request_id_is_fresh() {
        let (a, b) = (fresh_request().unwrap(), fresh_request().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }
}
