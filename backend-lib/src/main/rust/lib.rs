// arti 0.43 (on the NU7 crates) and the OHTTP-over-Tor futures in tor.rs need a deeper query
// limit than the default 128 to lay out an async block.
#![recursion_limit = "256"]
use std::convert::{Infallible, TryFrom, TryInto};
use std::error::Error;
use std::io;
use std::num::{NonZeroU32, NonZeroUsize};
use std::panic;
use std::path::PathBuf;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use bitflags::bitflags;
use bytes::Bytes;
use http_body_util::BodyExt;
use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JLongArray, JObject, JObjectArray, JString, JValue},
    sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jint, jlong, jobject, jobjectArray, jstring},
};
use nonempty::NonEmpty;
use prost::Message;
use rand::CryptoRng;
use secrecy::{ExposeSecret, SecretVec};
use tor_rtcompat::ToplevelBlockOn;
use tracing::{debug, error};
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload;
use uuid::Uuid;

use pczt::{
    Pczt,
    roles::{combiner::Combiner, prover::Prover},
};
use transparent::{
    address::{Script, TransparentAddress},
    bundle::{OutPoint, TxOut},
};
use zcash_address::{
    ToAddress, ZcashAddress,
    unified::{self, Container, Encoding, Item as _},
};
use zcash_client_backend::{
    address::{Address, UnifiedAddress},
    data_api::{
        Account, AccountBalance, AccountBirthday, AccountSource, BirthdayError, CoinbaseFilter,
        InputSource, OutputStatusFilter, SeedRelevance, TransactionDataRequest, TransactionStatus,
        TransactionStatusFilter, TransparentKeyOrigin, WalletCommitmentTrees, WalletRead,
        WalletSummary, WalletWrite, Zip32Derivation,
        anchor_retention::AnchorRetentionInterval,
        chain::{CommitmentTreeRoot, ScanSummary, scan_cached_blocks},
        error::Error as DataApiError,
        scanning::{ScanPriority, ScanRange},
        spend_authority::SpendAuthority,
        wallet::{
            self, SignerView, create_pczt_from_proposal, create_proposed_transactions,
            decrypt_and_store_transaction, extract_and_store_transaction_from_pczt,
            input_selection::{GreedyInputSelector, SpendPolicy},
            propose_shielding, propose_transfer, redact_pczt_for_signer,
        },
    },
    encoding::AddressCodec,
    fees::{DustOutputPolicy, SplitPolicy, StandardFeeRule, zip317::MultiOutputChangeStrategy},
    keys::{
        DecodingError, Era, ReceiverRequirement, ReceiverRequirementError, UnifiedAddressRequest,
        UnifiedFullViewingKey, UnifiedIncomingViewingKey, UnifiedSpendingKey,
    },
    proposal::ProposalError,
    proto::{proposal::Proposal, service::TreeState},
    tor::{
        DormantMode,
        http::{HttpError, cryptex},
    },
    wallet::{Exposure, GapMetadata, NoteId, OvkPolicy, WalletTransparentOutput},
    zip321::{Payment, TransactionRequest},
};
use zcash_client_sqlite::{
    AccountUuid, FsBlockDb, WalletDb,
    chain::{BlockMeta, init::init_blockmeta_db},
    error::SqliteClientError,
    util::SystemClock,
    wallet::init::{WalletMigrationError, init_wallet_db},
};
use zcash_keys::keys::transparent::TransparentKeyScope;
use zcash_primitives::{
    block::BlockHash,
    merkle_tree::HashSer,
    transaction::{
        Transaction, TxId,
        builder::{BundlePadding, cached_orchard_proving_key},
        components::orchard::bundle_version_for_branch,
    },
};
use zcash_proofs::prover::LocalTxProver;
use zcash_protocol::{
    ShieldedPool,
    consensus::{
        BlockHeight, BranchId, Network,
        Network::{MainNetwork, TestNetwork},
        NetworkConstants, NetworkType, Parameters,
    },
    memo::{Memo, MemoBytes},
    value::{ZatBalance, Zatoshis},
};
use zcash_script::script;
use zip32::{
    ChainCode, ChildIndex, DiversifierIndex, fingerprint::SeedFingerprint, registered::PathElement,
};

use crate::proposal_error::{
    ProposalRejection, classify, classify_payment_error, classify_zip321_error,
};
use crate::size_bound::TransactionSizeBound;
use crate::utils::{
    catch_unwind, exception::unwrap_exc_or, java_nullable_string_to_rust, java_string_to_rust,
};

// `liberated_payment` is shared verbatim with the other wallet backends and the payment-minting
// tooling, so it is neither edited nor reformatted here; the minting helpers it carries are
// unused by this crate, which only reads links.
#[allow(dead_code)]
#[rustfmt::skip]
mod liberated_payment;
mod gift_card;
mod ledger;
mod migration;
mod migration_engine;
mod migration_gate;
mod migration_keystone;
mod migration_plan_cache;
mod migration_send_max;
mod ohttp;
mod ohttp_config;
mod ohttp_hosts;
mod payment_uri;
mod pczt_txid;
mod proposal_error;
mod proving;
mod send_max;
mod signer_budget;
mod size_bound;
mod spend_authority;
mod tor;
mod tor_http;
#[cfg(test)]
mod unified_r0;
mod utils;
mod voting;
mod zip317_fee;

/// The Slipstream sync engine's JNI binding, folded in as a module so its
/// `Java_com_zodl_slipstream_*` `#[unsafe(no_mangle)]` exports link directly into this cdylib
/// (no dependency-GC concern, unlike the former re-exported crate). Gated behind the
/// off-by-default `slipstream` feature, which also pulls in the `slipstream-core` engine
/// dependency and its `tokio` runtime (see backend-lib/Cargo.toml).
#[cfg(feature = "slipstream")]
mod slipstream;

#[cfg(debug_assertions)]
fn print_debug_state() {
    debug!("WARNING! Debugging enabled! This will likely slow things down 10X!");
}

#[cfg(not(debug_assertions))]
fn print_debug_state() {
    debug!("Release enabled (congrats, this is NOT a debug build).");
}

/// The spacing, in blocks, of the durable anchor checkpoints a wallet on a test network retains.
///
/// Short enough that a pool migration can be driven end to end in a test session: a migration
/// transfer may only anchor to a boundary of this grid, so ZIP 318's 144-block spacing would make
/// each transfer wait hours for a usable anchor. The anonymity-set argument that fixes the grid on
/// mainnet — a wallet anchoring off-grid is distinguishable from its peers — does not apply to a
/// test network.
const TESTNET_ANCHOR_RETENTION_INTERVAL: NonZeroU32 =
    NonZeroU32::new(12).expect("12 is nonzero, so it is a valid interval modulus");

/// The grid of block heights on which a wallet on `network` retains note commitment tree
/// checkpoints as durable anchors.
///
/// Every `WalletDb` this crate opens over the same wallet must be configured with this interval:
/// a pool migration draws its transfers' anchors from the grid the wallet reports (see
/// `migration_engine::Backend`'s `scheduling_params`), and a transfer anchored to a boundary whose
/// checkpoint was never retained can no longer be proved once ordinary pruning has passed it.
fn anchor_retention_interval(network: NetworkType) -> AnchorRetentionInterval {
    match network {
        NetworkType::Main => AnchorRetentionInterval::ZIP_318,
        NetworkType::Test | NetworkType::Regtest => {
            AnchorRetentionInterval::custom(TESTNET_ANCHOR_RETENTION_INTERVAL)
        }
    }
}

/// The system RNG's type, in the form the NU7 crates' APIs accept. The wallet type aliases name
/// it; everything else is generic over its RNG.
pub(crate) type SystemRng = rand::rand_core::UnwrapErr<rand::rngs::SysRng>;

/// The system RNG.
///
/// Functions below the JNI layer take their RNG as an argument, so the entry points are where
/// it comes into being and where a caller can see that randomness is involved.
pub(crate) fn system_rng() -> SystemRng {
    rand::rand_core::UnwrapErr(rand::rngs::SysRng)
}

/// Contention settings for the wallet connection that JNI entry points open per call.
///
/// `busy_timeout` makes a statement wait for a transient write lock instead of failing at once.
/// It does not help a *deferred* transaction (rusqlite's default for `transaction()`, which is
/// what `WalletDb::transactionally` uses): such a transaction reads first and upgrades to a
/// write later, and if another connection (the synchronizer engine) committed in between, SQLite
/// fails the upgrade immediately with "database is locked" and never calls the busy handler. A
/// connection that creates and stores a transaction is therefore opened with
/// [`rusqlite::TransactionBehavior::Immediate`]: it takes the write lock up front, and
/// `busy_timeout` then applies — see PRO-502. Read-only entry points keep `Deferred`, so they run
/// concurrently with a WAL writer instead of waiting for the write slot.
fn configure_wallet_connection(
    conn: &mut rusqlite::Connection,
    behavior: rusqlite::TransactionBehavior,
) -> anyhow::Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(15))
        .map_err(|e| anyhow!("Error setting wallet busy_timeout: {}", e))?;
    conn.set_transaction_behavior(behavior);
    Ok(())
}

fn wallet_db<P: Parameters, R: CryptoRng>(
    rng: R,
    env: &mut JNIEnv,
    params: P,
    db_data: JString,
) -> anyhow::Result<WalletDb<rusqlite::Connection, P, SystemClock, R>> {
    wallet_db_with_behavior(
        rng,
        env,
        params,
        db_data,
        rusqlite::TransactionBehavior::Deferred,
    )
}

/// Like [`wallet_db`], for the entry points that create and store a transaction: their wallet
/// transactions start `IMMEDIATE`, see [`configure_wallet_connection`].
fn wallet_db_for_write<P: Parameters, R: CryptoRng>(
    rng: R,
    env: &mut JNIEnv,
    params: P,
    db_data: JString,
) -> anyhow::Result<WalletDb<rusqlite::Connection, P, SystemClock, R>> {
    wallet_db_with_behavior(
        rng,
        env,
        params,
        db_data,
        rusqlite::TransactionBehavior::Immediate,
    )
}

fn wallet_db_with_behavior<P: Parameters, R: CryptoRng>(
    rng: R,
    env: &mut JNIEnv,
    params: P,
    db_data: JString,
    behavior: rusqlite::TransactionBehavior,
) -> anyhow::Result<WalletDb<rusqlite::Connection, P, SystemClock, R>> {
    let retention_interval = anchor_retention_interval(params.network_type());
    let db_path = path_from_jni(env, db_data)?;
    // busy_timeout: this connection races the synchronizer engine's block-write bursts on the
    // same SQLite file from every ordinary send (createProposedTransactions and friends), and
    // rusqlite's default (0) turns a transient write lock into an instant "database is locked"
    // crash instead of a short wait — see MOB-1743. `WalletDb::for_path` opens its own
    // connection with no way to reach it afterwards, so this replicates its internals (open +
    // load the array vtab module) by hand instead, matching the established pattern in
    // `migration.rs`'s `open_at`.
    let mut conn = rusqlite::Connection::open(&db_path)
        .map_err(|e| anyhow!("Error opening wallet database connection: {}", e))?;
    rusqlite::vtab::array::load_module(&conn)
        .map_err(|e| anyhow!("Error loading SQLite array module: {}", e))?;
    configure_wallet_connection(&mut conn, behavior)?;
    Ok(WalletDb::from_connection(conn, params, SystemClock, rng)
        .with_anchor_retention_interval(retention_interval))
}

fn block_db(env: &mut JNIEnv, fsblockdb_root: JString) -> anyhow::Result<FsBlockDb> {
    FsBlockDb::for_path(path_from_jni(env, fsblockdb_root)?)
        .map_err(|e| anyhow!("Error opening block source database connection: {:?}", e))
}

/// Initializes global Rust state, such as the logging infrastructure and threadpools.
///
/// When `log_level` defines how the Rust layer logs its events. These values are supported:
/// `trace` - Logs very low priority, often extremely verbose, information
/// `debug` - Logs lower priority information
/// `off` - The logs are completely disabled
///
/// # Panics
///
/// This method panics if called more than once.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_initOnLoad<'local>(
    mut _env: JNIEnv<'local>,
    _: JClass<'local>,
    _log_level: JString<'local>,
) {
    // Set up the Android tracing layer.
    #[cfg(target_os = "android")]
    let android_layer = {
        let log_filter = _env
            .get_string(&_log_level)
            .ok()
            .as_ref()
            .and_then(|s| s.to_str().ok())
            .unwrap_or_else(|| {
                eprintln!("log_level not UTF-8, falling back on 'debug' level");
                "debug"
            })
            .parse()
            .unwrap_or_else(|_| {
                eprintln!("log_level not a valid level, falling back on 'debug' level");
                tracing::level_filters::LevelFilter::DEBUG
            });

        // The HTTP/2, TLS and tower internals log every frame at debug: thousands of lines a second
        // during a sync, so logcat drops the wallet's own lines. Cap them at info.
        let noisy = std::cmp::min(log_filter, tracing::level_filters::LevelFilter::INFO);
        let targets = tracing_subscriber::filter::Targets::new()
            .with_default(log_filter)
            .with_targets(
                [
                    "h2",
                    "hyper",
                    "hyper_util",
                    "rustls",
                    "tokio_rustls",
                    "tower",
                ]
                .map(|t| (t, noisy)),
            )
            // The OHTTP transport names the relay host in its debug lines: cap it at info so those
            // lines never reach logcat, in any build.
            .with_target(
                "zodl_slipstream::ohttp",
                std::cmp::min(log_filter, tracing::level_filters::LevelFilter::INFO),
            );

        paranoid_android::layer("cash.z.rust.logs")
            .with_ansi(false)
            .with_filter(targets)
    };

    // Generate Android trace events from `tracing` spans.
    let (trace_event_layer, reload_handle) = reload::Layer::new(utils::trace::Layer::new(None));

    // Install the `tracing` subscriber.
    let registry = tracing_subscriber::registry();
    #[cfg(target_os = "android")]
    let registry = registry.with(android_layer);
    registry.with(trace_event_layer).init();

    // Log panics instead of writing them to stderr.
    log_panics::init();

    // Load optional NDK APIs. We do this via a reload so that we can capture any errors
    // that occur while trying to dynamically load the NDK.
    if let Err(e) = reload_handle.modify(|layer| match utils::target_ndk::load() {
        Ok(api) => *layer = utils::trace::Layer::new(Some(api)),
        Err(e) => error!("Could not open NDK library or load symbols: {}", e),
    }) {
        error!("Failed to reload tracing subscriber with NDK APIs: {}", e);
    }

    // Manually build the Rayon thread pool, so we can name the threads.
    rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("zc-rayon-{}", i))
        .build_global()
        .expect("Only initialized once");

    debug!("Rust backend has been initialized successfully");
    print_debug_state();
}

/// Sets up the internal structure of the blockmeta database.
///
/// Returns 0 if successful, or -1 otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_initBlockMetaDb<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let mut db_meta = block_db(env, fsblockdb_root)?;

        match init_blockmeta_db(&mut db_meta) {
            Ok(()) => Ok(0),
            Err(e) => Err(anyhow!("Error while initializing block metadata DB: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Sets up the internal structure of the data database.
///
/// If `seed` is `null`, database migrations will be attempted without it.
///
/// Returns:
/// - 0 if successful.
/// - 1 if the seed must be provided in order to execute the requested migrations.
/// - 2 if the provided seed is not relevant to any of the derived accounts in the wallet.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_initDataDb<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    seed: JByteArray<'local>,
    network_id: jint,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)
            .map_err(|e| anyhow!("Error while opening data DB: {}", e))?;

        let seed = utils::java_nullable_bytes_to_rust(env, &seed)?.map(SecretVec::new);

        match init_wallet_db(&mut db_data, seed) {
            Ok(()) => Ok(0),
            Err(e)
                if matches!(
                    e.source().and_then(|e| e.downcast_ref()),
                    Some(&WalletMigrationError::SeedRequired)
                ) =>
            {
                Ok(1)
            }
            Err(e)
                if matches!(
                    e.source().and_then(|e| e.downcast_ref()),
                    Some(&WalletMigrationError::SeedNotRelevant)
                ) =>
            {
                Ok(2)
            }
            Err(e) => Err(anyhow!("Error while initializing data DB: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

const JNI_ACCOUNT: &str = "cash/z/ecc/android/sdk/internal/model/JniAccount";

/// An account with its viewing keys encoded as strings for Kotlin.
struct EncodedAccount {
    account: zcash_client_sqlite::wallet::Account,
    ufvk: Option<String>,
    uivk: Option<String>,
}

/// Encodes the viewing keys of `account` for the given network.
fn encoded_account<P: Parameters>(
    network: &P,
    account: zcash_client_sqlite::wallet::Account,
) -> anyhow::Result<EncodedAccount> {
    let ufvk = account
        .ufvk()
        .map(|ufvk| encode_ufvk(ufvk, network))
        .transpose()?;
    let uivk = account
        .ufvk()
        .map(|ufvk| encode_uivk(&ufvk.to_unified_incoming_viewing_key(), network))
        .transpose()?;
    Ok(EncodedAccount {
        account,
        ufvk,
        uivk,
    })
}

/// Returns the ZIP 316 string encoding of a unified full viewing key. The encoding uses
/// revision 0 if revision 0 can represent the key, and revision 2 otherwise.
fn encode_ufvk<P: Parameters>(ufvk: &UnifiedFullViewingKey, network: &P) -> anyhow::Result<String> {
    ufvk.encode(network)
        .map_err(|e| anyhow!("Error encoding a unified full viewing key: {e}"))
}

/// Returns the ZIP 316 string encoding of a unified incoming viewing key. The encoding uses
/// revision 0 if revision 0 can represent the key, and revision 2 otherwise.
fn encode_uivk<P: Parameters>(
    uivk: &UnifiedIncomingViewingKey,
    network: &P,
) -> anyhow::Result<String> {
    uivk.encode(network)
        .map_err(|e| anyhow!("Error encoding a unified incoming viewing key: {e}"))
}

fn encode_account<'a>(
    env: &mut JNIEnv<'a>,
    encoded: EncodedAccount,
) -> jni::errors::Result<JObject<'a>> {
    let EncodedAccount {
        account,
        ufvk,
        uivk,
    } = encoded;
    let ufvk = match ufvk {
        Some(ufvk) => env.new_string(ufvk)?.into(),
        None => JObject::null(),
    };

    let uivk = match uivk {
        Some(uivk) => env.new_string(uivk)?.into(),
        None => JObject::null(),
    };

    let account_name = match account.name() {
        Some(name) => env.new_string(name)?.into(),
        None => JObject::null(),
    };

    let key_source = match account.source().key_source() {
        Some(source) => env.new_string(source)?.into(),
        None => JObject::null(),
    };

    let seed_fingerprint = match account.source().key_derivation() {
        Some(d) => env
            .byte_array_from_slice(&d.seed_fingerprint().to_bytes()[..])?
            .into(),
        None => JObject::null(),
    };

    let hd_account_index = match account.source().key_derivation() {
        Some(d) => JValue::Long(i64::from(u32::from(d.account_index()))),
        // Use -1 to return null across the FFI.
        None => JValue::Long(-1),
    };

    env.new_object(
        JNI_ACCOUNT,
        "(Ljava/lang/String;[BJLjava/lang/String;[BLjava/lang/String;Ljava/lang/String;)V",
        &[
            (&account_name).into(),
            (&env.byte_array_from_slice(account.id().expose_uuid().as_bytes())?).into(),
            hd_account_index,
            (&key_source).into(),
            (&seed_fingerprint).into(),
            (&ufvk).into(),
            (&uivk).into(),
        ],
    )
}

/// Fetches the accounts in the given wallet.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getAccounts<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        let accounts = db_data
            .get_account_ids()?
            .into_iter()
            .map(|account_id| {
                db_data
                    .get_account(account_id)
                    .transpose()
                    .expect("account_id exists")
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|account| encoded_account(&network, account))
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok(utils::rust_vec_to_java(env, accounts, JNI_ACCOUNT, encode_account)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getAccountForUfvk<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    ufvk_string: JString<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;
        let ufvk = parse_ufvk(env, ufvk_string, &network)?;

        let account = db_data.get_account_for_ufvk(&ufvk)?;

        if let Some(account) = account {
            Ok(encode_account(env, encoded_account(&network, account)?)?.into_raw())
        } else {
            Ok(ptr::null_mut())
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

const JNI_ACCOUNT_KEY_OVERLAP: &str = "cash/z/ecc/android/sdk/internal/model/JniAccountKeyOverlap";

/// What importing a UFVK would do to the existing account that shares at least one incoming
/// viewing key item (Orchard, Sapling or transparent P2PKH) with it.
///
/// The three outcomes are the ones `zcash_client_sqlite`'s `add_account` produces for a full
/// viewing key that collides with an existing account: it hands the collision to
/// `upgrade_account_ufvk`, which either replaces the existing account's viewing key in place or
/// fails with [`SqliteClientError::AccountCollision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccountKeyOverlap {
    /// The existing account's UFVK already covers every item of the candidate, so the candidate
    /// adds nothing: an identical key, or one with a subset of the account's items. The import
    /// fails with [`SqliteClientError::AccountCollision`].
    AlreadyImported,
    /// The candidate carries every incoming viewing key item of the existing account and
    /// something the existing UFVK does not cover: an additional item, or an item whose
    /// outgoing viewing key differs. The import replaces the existing account's viewing key in
    /// place instead of adding an account.
    WouldUpgrade,
    /// The candidate shares at least one item with the existing account but lacks or changes
    /// another one. The import fails with [`SqliteClientError::AccountCollision`].
    Conflicting,
}

impl AccountKeyOverlap {
    /// The value this outcome crosses the JNI boundary as. Must match the
    /// `JNI_ACCOUNT_KEY_OVERLAP_*` constants in `JniConstants.kt`.
    fn jni_code(self) -> jint {
        match self {
            AccountKeyOverlap::AlreadyImported => 0,
            AccountKeyOverlap::WouldUpgrade => 1,
            AccountKeyOverlap::Conflicting => 2,
        }
    }
}

/// Classifies how `candidate` relates to `existing`, an account the wallet matched to it on at
/// least one incoming viewing key item, with the predicates `upgrade_account_ufvk` in
/// `zcash_client_sqlite` applies to the same pair.
///
/// `upgrade_account_ufvk` upgrades exactly when `candidate` subsumes the existing account's
/// incoming viewing key items and the existing UFVK does not subsume `candidate`; every other
/// pair is an [`SqliteClientError::AccountCollision`]. The collisions are split here into a
/// candidate the existing UFVK already covers and one it does not.
fn classify_account_key_overlap<A: Account>(
    existing: &A,
    candidate: &UnifiedFullViewingKey,
) -> AccountKeyOverlap {
    if existing
        .ufvk()
        .is_some_and(|existing_ufvk| existing_ufvk.subsumes_ufvk(candidate))
    {
        AccountKeyOverlap::AlreadyImported
    } else if candidate.subsumes_uivk(&existing.uivk()) {
        AccountKeyOverlap::WouldUpgrade
    } else {
        AccountKeyOverlap::Conflicting
    }
}

/// Returns the account that shares at least one incoming viewing key item with `candidate`,
/// with what importing `candidate` would do to it, or `None` when importing it would add a new
/// account.
///
/// The match is [`WalletRead::get_account_for_ufvk`], which compares the Orchard, Sapling and
/// P2PKH incoming viewing key items, the same lookup `import_account_ufvk` runs first. It fails
/// when the items match more than one account, exactly as that import does; the JNI export maps
/// that failure to the import's collision error with [`map_account_key_overlap_error`].
fn find_account_key_overlap<W: WalletRead>(
    wallet: &W,
    candidate: &UnifiedFullViewingKey,
) -> Result<Option<(W::Account, AccountKeyOverlap)>, W::Error> {
    Ok(wallet.get_account_for_ufvk(candidate)?.map(|account| {
        let overlap = classify_account_key_overlap(&account, candidate);
        (account, overlap)
    }))
}

/// Returns the account that shares an incoming viewing key item with the given UFVK as a
/// `JniAccountKeyOverlap`, or null when importing the UFVK would add a new account. A UFVK whose
/// items match more than one account fails with the error tagged with
/// [`IMPORT_ACCOUNT_COLLISION_MARKER`], as its import would. The UFVK is never logged or
/// included in an error.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_findAccountKeyOverlap<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    ufvk_string: JString<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;
        let ufvk = parse_ufvk(env, ufvk_string, &network)?;

        match find_account_key_overlap(&db_data, &ufvk).map_err(map_account_key_overlap_error)? {
            Some((account, overlap)) => {
                let account = encode_account(env, encoded_account(&network, account)?)?;
                Ok(env
                    .new_object(
                        JNI_ACCOUNT_KEY_OVERLAP,
                        format!("(L{JNI_ACCOUNT};I)V"),
                        &[(&account).into(), JValue::Int(overlap.jni_code())],
                    )?
                    .into_raw())
            }
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_usk<'a>(
    env: &mut JNIEnv<'a>,
    account_uuid: AccountUuid,
    usk: UnifiedSpendingKey,
) -> jni::errors::Result<JObject<'a>> {
    let encoded = usk.to_bytes(Era::Orchard);
    let bytes = env.byte_array_from_slice(encoded.expose_secret())?;
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniAccountUsk",
        "([B[B)V",
        &[
            (&env.byte_array_from_slice(account_uuid.expose_uuid().as_bytes())?).into(),
            (&bytes).into(),
        ],
    )
}

fn encode_transaction<'a>(
    env: &mut JNIEnv<'a>,
    height: u64,
    txid_bytes: Vec<u8>,
) -> jni::errors::Result<JObject<'a>> {
    let java_byte_array = env.byte_array_from_slice(&txid_bytes)?;
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniTransaction",
        "(J[B)V",
        &[JValue::Long(height as jlong), (&java_byte_array).into()],
    )
}

fn decode_usk(env: &JNIEnv, usk: JByteArray) -> anyhow::Result<UnifiedSpendingKey> {
    let usk_bytes = secret_from_jni(env, usk)?;

    // The remainder of the function is safe.
    UnifiedSpendingKey::from_bytes(Era::Orchard, usk_bytes.expose_secret()).map_err(|e| match e {
        DecodingError::EraMismatch(era) => anyhow!(
            "Spending key was from era {:?}, but {:?} was expected.",
            era,
            Era::Orchard
        ),
        e => anyhow!(
            "An error occurred decoding the provided unified spending key: {:?}",
            e
        ),
    })
}

/// Adds the next available account-level spend authority, given the current set of
/// [ZIP 316] account identifiers known, to the wallet database.
///
/// Returns the newly created [ZIP 316] account identifier, along with the binary encoding
/// of the [`UnifiedSpendingKey`] for the newly created account. The caller should store
/// the returned spending key in a secure fashion.
///
/// If `seed` was imported from a backup and this method is being used to restore a
/// previous wallet state, you should use this method to add all of the desired
/// accounts before scanning the chain from the seed's birthday height.
///
/// By convention, wallets should only allow a new account to be generated after funds
/// have been received by the currently-available account (in order to enable
/// automated account recovery).
///
/// [ZIP 316]: https://zips.z.cash/zip-0316
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_createAccount<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    account_name: JString<'local>,
    key_source: JString<'local>,
    seed: JByteArray<'local>,
    treestate: JByteArray<'local>,
    recover_until: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let seed = secret_from_jni(env, seed)?;
        let treestate = parse_treestate(env, treestate)?;
        let recover_until = recover_until.try_into().ok();

        let birthday =
            AccountBirthday::from_treestate(treestate, recover_until).map_err(|e| match e {
                BirthdayError::HeightInvalid(e) => {
                    anyhow!("Invalid TreeState: Invalid height: {}", e)
                }
                BirthdayError::Decode(e) => {
                    anyhow!("Invalid TreeState: Invalid frontier encoding: {}", e)
                }
                // `BirthdayError` is `#[non_exhaustive]`; this arm is unreachable
                // against enum versions that expose only the variants above.
                #[allow(unreachable_patterns)]
                _ => anyhow!("Invalid TreeState: unrecognized birthday error"),
            })?;

        let account_name = java_string_to_rust(env, &account_name)?;
        let key_source = java_nullable_string_to_rust(env, &key_source)?;

        let (account_uuid, usk) = db_data
            .create_account(
                &account_name,
                &seed,
                &birthday,
                key_source.as_ref().map(|s| s.as_ref()),
            )
            .map_err(|e| anyhow!("Error while initializing accounts: {}", e))?;

        Ok(encode_usk(env, account_uuid, usk)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Marker prefix for an `import_account_ufvk` failure caused by
/// [`SqliteClientError::CorruptedData`] cross-pool checkpoint-parity errors raised by
/// `rewind_to_chain_state` (`zcash_client_sqlite::wallet::rewind_to_chain_state`), which are
/// transient rather than genuine database corruption: parity across pools is restored the next
/// time blocks are scanned. Mirrors `ImportAccountErrors` on the Kotlin side, which matches on
/// this exact string via `isCheckpointsNotReady`.
const IMPORT_CHECKPOINTS_NOT_READY_MARKER: &str = "ImportAccountCheckpointsNotReady";

/// Marker prefix for an `import_account_ufvk` failure caused by the UFVK sharing an incoming
/// viewing key item with an existing account without upgrading it (see [`AccountKeyOverlap`]).
/// Mirrors `ImportAccountErrors` on the Kotlin side, which matches on this exact string via
/// `isAccountCollision`.
const IMPORT_ACCOUNT_COLLISION_MARKER: &str = "ImportAccountCollision";

/// The fixed `CorruptedData` message `zcash_client_sqlite`'s `get_account_for_uivk` fails with
/// when the incoming viewing key items of a UFVK being imported match more than one account.
/// If `account_key_overlap_with_two_accounts_fails_like_the_import` fails, librustzcash has
/// reworded this message.
const MULTIPLE_ACCOUNTS_MATCHED_UIVK: &str = "Multiple account records matched the provided UIVK";

/// The error a UFVK whose incoming viewing key items match more than one account maps to, in
/// both the import and the lookup, tagged with [`IMPORT_ACCOUNT_COLLISION_MARKER`].
fn multiple_accounts_matched_error() -> anyhow::Error {
    anyhow!(
        "{}: the provided key shares viewing key components with more than one account in the \
         wallet",
        IMPORT_ACCOUNT_COLLISION_MARKER
    )
}

/// Maps a [`find_account_key_overlap`] failure to the JNI-level error. A key whose items match
/// more than one account maps to the error the import fails with for it, so the Kotlin side
/// reports both as a collision; every other error passes through.
fn map_account_key_overlap_error(e: SqliteClientError) -> anyhow::Error {
    match &e {
        SqliteClientError::CorruptedData(msg) if msg == MULTIPLE_ACCOUNTS_MATCHED_UIVK => {
            multiple_accounts_matched_error()
        }
        _ => e.into(),
    }
}

/// Maps an `import_account_ufvk` failure to the JNI-level error.
///
/// The cross-pool checkpoint-parity `CorruptedData` errors raised by `rewind_to_chain_state`
/// are tagged with [`IMPORT_CHECKPOINTS_NOT_READY_MARKER`] so the Kotlin side can distinguish
/// this transient, retryable condition from other, genuinely fatal, import failures. A key that
/// collides with existing accounts, whether one ([`SqliteClientError::AccountCollision`]) or
/// several, is tagged with [`IMPORT_ACCOUNT_COLLISION_MARKER`] under a fixed message. All other
/// errors keep the legacy `"Error while initializing accounts: {}"` wrapping.
fn map_import_account_error(e: SqliteClientError) -> anyhow::Error {
    match &e {
        SqliteClientError::AccountCollision(_) => anyhow!(
            "{}: an account sharing a viewing key component with the provided key already exists \
             in the wallet",
            IMPORT_ACCOUNT_COLLISION_MARKER
        ),
        SqliteClientError::CorruptedData(msg) if msg == MULTIPLE_ACCOUNTS_MATCHED_UIVK => {
            multiple_accounts_matched_error()
        }
        SqliteClientError::CorruptedData(msg)
            if msg.ends_with("should have the same checkpoints") =>
        {
            anyhow!(
                "{}: the wallet's checkpoints are not yet in sync across shielded pools; this \
                 can happen transiently on newly-imported or recently-upgraded wallets and \
                 typically resolves once more blocks are scanned. Underlying error: {}",
                IMPORT_CHECKPOINTS_NOT_READY_MARKER,
                e
            )
        }
        _ => anyhow!("Error while initializing accounts: {}", e),
    }
}

/// Tells the wallet to track an account using a unified full viewing key.
///
/// Returns details about the imported account, including the unique account identifier for
/// the newly-created wallet database entry. Unlike the other account creation APIs
/// ([`Self::create_account`] and [`Self::import_account_hd`]), no spending key is returned
/// because the wallet has no information about how the UFVK was derived.
///
/// Certain optimizations are possible for accounts which will never be used to spend funds.
/// If `purpose` is 1 (ViewOnly), the wallet may choose to optimize for this case, in which
/// case any attempt to spend funds from the account will result in an error.
///
/// The [`WalletWrite`] trait documentation has more details about account creation and import.
///
/// # Arguments
/// - `account_name`: A human-readable name for the account.
/// - `key_source`: A string identifier or other metadata describing the source of the seed.
///   This is treated as opaque metadata by the wallet backend; it is provided for use by
///   applications which need to track additional identifying information for an account.
/// - `ufvk_str`: The UFVK used to detect transactions involving the account.
/// - `treestate`: The tree state corresponding to the last block prior to the wallet's
///   birthday height.
/// - `recover_until`: An optional height at which the wallet should exit "recovery mode". In
///   order to avoid confusing shifts in wallet balance and spendability that may temporarily be
///   visible to a user during the process of recovering from seed, wallets may optionally set a
///   "recover until" height. The wallet is considered to be in "recovery mode" until there
///   exist no unscanned ranges between the wallet's birthday height and the provided
///   `recover_until` height, exclusive.
/// - `purpose`: Ignored legacy metadata; spend authority is supplied per operation.
/// - `seed_fingerprint_bytes`: The optional [seed fingerprint], paired with an account index.
/// - `hd_account_index_raw`: The ZIP 32 account index, or -1 when derivation is unknown.
///
/// [seed fingerprint]: https://zips.z.cash/zip-0032#seed-fingerprints
///
/// # Panics
///
/// Panics if the length of the seed is not between 32 and 252 bytes inclusive.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_importAccountUfvk<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    account_name: JString<'local>,
    key_source: JString<'local>,
    ufvk_str: JString<'local>,
    treestate: JByteArray<'local>,
    recover_until: jlong,
    _purpose: jint,
    seed_fingerprint_bytes: JByteArray<'local>,
    hd_account_index_raw: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let ufvk = parse_ufvk(env, ufvk_str, &network)?;
        let treestate = parse_treestate(env, treestate)?;
        let recover_until = recover_until.try_into().ok();

        let birthday =
            AccountBirthday::from_treestate(treestate, recover_until).map_err(|e| match e {
                BirthdayError::HeightInvalid(e) => {
                    anyhow!("Invalid TreeState: Invalid height: {}", e)
                }
                BirthdayError::Decode(e) => {
                    anyhow!("Invalid TreeState: Invalid frontier encoding: {}", e)
                }
                // `BirthdayError` is `#[non_exhaustive]`; this arm is unreachable
                // against enum versions that expose only the variants above.
                #[allow(unreachable_patterns)]
                _ => anyhow!("Invalid TreeState: unrecognized birthday error"),
            })?;

        let account_name = java_string_to_rust(env, &account_name)?;
        let key_source = java_nullable_string_to_rust(env, &key_source)?;

        let fingerprint = utils::java_nullable_bytes_to_rust(env, &seed_fingerprint_bytes)?
            .map(|bytes| {
                bytes
                    .as_slice()
                    .try_into()
                    .map(SeedFingerprint::from_bytes)
                    .map_err(|_| anyhow!("Invalid seed fingerprint length"))
            })
            .transpose()?;
        let derivation = match (fingerprint, hd_account_index_raw) {
            (None, -1) => None,
            (Some(fingerprint), index) if index >= 0 => Some(Zip32Derivation::new(
                fingerprint,
                zip32_account_index_from_jlong(index)?,
            )),
            _ => {
                return Err(anyhow!(
                    "Seed fingerprint and account index must be supplied together"
                ));
            }
        };

        let account = db_data
            .import_account_ufvk(
                &account_name,
                &ufvk,
                &birthday,
                derivation,
                key_source.as_ref().map(|s| s.as_ref()),
            )
            .map_err(map_import_account_error)?;

        Ok(encode_account(env, encoded_account(&network, account)?)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Checks whether the given seed is relevant to any of the derived accounts in the wallet.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isSeedRelevantToAnyDerivedAccounts<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    seed: JByteArray<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;
        let seed = secret_from_jni(env, seed)?;

        // Replicate the logic from `initWalletDb`.
        Ok(match db_data.seed_relevance_to_derived_accounts(&seed)? {
            SeedRelevance::Relevant { .. } | SeedRelevance::NoAccounts => JNI_TRUE,
            SeedRelevance::NotRelevant | SeedRelevance::NoDerivedAccounts => JNI_FALSE,
        })
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

/// Deletes the specified account, and all transactions that exclusively involve it, from the
/// wallet database.
///
/// WARNING: This is a destructive operation and may result in the permanent loss of
/// potentially important information that is not recoverable from chain data.
///
/// Returns `true` on success, or `false` if an error is raised.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_deleteAccount<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        db_data.delete_account(account_uuid)?;

        Ok(JNI_TRUE)
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

/// Sets the human-readable name of the specified account, leaving its keys and all other state
/// unchanged.
///
/// Throws a Java exception if an error is raised (including when no account with the given UUID
/// exists).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_setAccountName<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    name: JString<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let name = java_string_to_rust(env, &name)?;

        db_data.set_account_name(account_uuid, &name)?;

        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getCurrentAddress<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getCurrentAddress").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        match db_data.get_last_generated_address_matching(
            account_uuid,
            UnifiedAddressRequest::AllAvailableKeys,
        ) {
            Ok(Some(addr)) => {
                let addr_str = addr.encode(&network);
                let output = env
                    .new_string(addr_str)
                    .expect("Couldn't create Java string!");
                Ok(output.into_raw())
            }
            Ok(None) => Err(anyhow!("{:?} is not known to the wallet", account_uuid)),
            Err(e) => Err(anyhow!("Error while fetching address: {}", e)),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_single_use_taddr<'a>(
    env: &mut JNIEnv<'a>,
    network: &Network,
    address: &TransparentAddress,
    gap_position: u32,
    gap_limit: u32,
) -> jni::errors::Result<JObject<'a>> {
    let address_str = address.encode(&network);
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniSingleUseTransparentAddress",
        "(Ljava/lang/String;II)V",
        &[
            (&env.new_string(address_str)?).into(),
            JValue::Int(i32::try_from(gap_position).expect("child index fits in u31")),
            JValue::Int(i32::try_from(gap_limit).expect("child index fits in u31")),
        ],
    )
}

/// Generates and returns an ephemeral address for one-time use, such as when receiving a swap from
/// a decentralized exchange.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getSingleUseTaddr<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
    account_uuid: JByteArray<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getSingleUseTaddr").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        match db_data.reserve_next_n_ephemeral_addresses(account_uuid, 1) {
            Ok(addrs) => {
                if let Some((addr, meta)) = addrs.first() {
                    match meta.exposure() {
                        Exposure::Exposed {
                            gap_metadata:
                                GapMetadata::InGap {
                                    gap_position,
                                    gap_limit,
                                },
                            ..
                        } => Ok(encode_single_use_taddr(
                            env,
                            &network,
                            addr,
                            gap_position,
                            gap_limit,
                        )?
                        .into_raw()),
                        _ => Err(anyhow!(
                            "Exposure metadata invalid for a newly generated address."
                        )),
                    }
                } else {
                    Err(anyhow!("Unable to reserve a new one-time-use address"))
                }
            }
            Err(e) => Err(anyhow!(
                "Error while generating one-time-use address: {}",
                e
            )),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

bitflags! {
    /// A set of bitflags used to specify the types of receivers a unified address can contain.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ReceiverFlags: u32 {
        /// The requested address can receive transparent p2pkh outputs.
        const P2PKH = 0b00000001;
        /// The requested address can receive Sapling outputs.
        const SAPLING = 0b00000100;
        /// The requested address can receive Orchard outputs.
        const ORCHARD = 0b00001000;
    }
}

impl ReceiverFlags {
    fn address_request(&self) -> Result<UnifiedAddressRequest, ReceiverRequirementError> {
        UnifiedAddressRequest::custom(
            if self.contains(ReceiverFlags::ORCHARD) {
                ReceiverRequirement::Require
            } else {
                ReceiverRequirement::Omit
            },
            if self.contains(ReceiverFlags::SAPLING) {
                ReceiverRequirement::Require
            } else {
                ReceiverRequirement::Omit
            },
            if self.contains(ReceiverFlags::P2PKH) {
                ReceiverRequirement::Require
            } else {
                ReceiverRequirement::Omit
            },
        )
    }
}

/// Returns a newly-generated unified payment address for the specified account, with the next
/// available diversifier and the specified set of receivers.
///
/// The set of receivers to include in the generated address is specified by a byte which may have
/// any of the following bits set:
/// * P2PKH = 0b00000001
/// * SAPLING = 0b00000100
/// * ORCHARD = 0b00001000
///
/// Note that at present, p2pkh-only unified addresses are not supported.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getNextAvailableAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    receiver_flags: jint,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getNextAvailableAddress").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        let receiver_flags = <u32>::try_from(receiver_flags)
            .ok()
            .and_then(ReceiverFlags::from_bits)
            .ok_or_else(|| anyhow!("Invalid unified address receiver flags {}", receiver_flags))?;
        let address_request = receiver_flags.address_request().map_err(|_| {
            anyhow!(
                "Could not generate a valid unified address for flags {}",
                receiver_flags.bits()
            )
        })?;

        match db_data.get_next_available_address(account_uuid, address_request) {
            Ok(Some((ua, _))) => {
                let addr_str = ua.encode(&network);
                let output = env
                    .new_string(addr_str)
                    .expect("Couldn't create Java string!");
                Ok(output.into_raw())
            }
            Ok(None) => Err(anyhow!(
                "No payment address was available for account {:?}",
                account_uuid
            )),
            Err(e) => Err(anyhow!("Error while fetching address: {}", e)),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns the transparent receiver within the given Unified Address, if any.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getTransparentReceiverForUnifiedAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ua: JString<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustBackend.getTransparentReceiverForUnifiedAddress").entered();
        let (network, ua) = parse_ua(env, ua)?;

        if let Some(taddr) = ua.transparent() {
            let taddr = match taddr {
                TransparentAddress::PublicKeyHash(data) => {
                    ZcashAddress::from_transparent_p2pkh(network, *data)
                }
                TransparentAddress::ScriptHash(data) => {
                    ZcashAddress::from_transparent_p2sh(network, *data)
                }
            };

            let output = env
                .new_string(taddr.encode())
                .expect("Couldn't create Java string!");
            Ok(output.into_raw())
        } else {
            Err(anyhow!(
                "Unified Address doesn't contain a transparent receiver"
            ))
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns the Sapling receiver within the given Unified Address, if any.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getSaplingReceiverForUnifiedAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ua: JString<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustBackend.getSaplingReceiverForUnifiedAddress").entered();
        let (network, ua) = parse_ua(env, ua)?;

        if let Some(addr) = ua.sapling() {
            let output = env
                .new_string(ZcashAddress::from_sapling(network, addr.to_bytes()).encode())
                .expect("Couldn't create Java string!");
            Ok(output.into_raw())
        } else {
            Err(anyhow!(
                "Unified Address doesn't contain a Sapling receiver"
            ))
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns a list of the transparent receivers for the diversified unified addresses that have
/// been allocated for the provided account.
///
/// # Safety
///
/// - `db_data` must be non-null and valid for reads for `db_data_len` bytes, and it must have an
///   alignment of `1`. Its contents must be a string representing a valid system path in the
///   operating system's preferred representation.
/// - The memory referenced by `db_data` must not be mutated for the duration of the function call.
/// - The total size `db_data_len` must be no larger than `isize::MAX`. See the safety
///   documentation of pointer::offset.
/// - Call [`zcashlc_free_keys`] to free the memory associated with the returned pointer
///   when done using it.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_listTransparentReceivers<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.listTransparentReceivers").entered();
        let network = parse_network(network_id)?;
        let zcash_network = network.network_type();
        let db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account = account_id_from_jni(env, account_uuid)?;

        // Zashi does not support standalone keys, so we do not request standalone receivers.
        match db_data.get_transparent_receivers(account, true, false) {
            Ok(receivers) => {
                let transparent_receivers = receivers
                    .keys()
                    .map(|taddr| {
                        let taddr = match taddr {
                            TransparentAddress::PublicKeyHash(data) => {
                                ZcashAddress::from_transparent_p2pkh(zcash_network, *data)
                            }
                            TransparentAddress::ScriptHash(data) => {
                                ZcashAddress::from_transparent_p2sh(zcash_network, *data)
                            }
                        };
                        taddr.encode()
                    })
                    .collect::<Vec<_>>();

                Ok(utils::rust_vec_to_java(
                    env,
                    transparent_receivers,
                    "java/lang/String",
                    |env, taddr| env.new_string(taddr),
                )?
                .into_raw())
            }
            Err(e) => Err(anyhow!("Error while fetching address: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidSpendingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    usk: JByteArray<'local>,
) -> jboolean {
    let res = panic::catch_unwind(|| {
        let _span = tracing::info_span!("RustBackend.isValidSpendingKey").entered();
        let _usk = decode_usk(&env, usk)?;
        Ok(JNI_TRUE)
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidSaplingAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidSaplingAddress").entered();
        let network = parse_network(network_id)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Sapling(_) => Ok(JNI_TRUE),
                Address::Transparent(_) | Address::Unified(_) | Address::Tex(_) => Ok(JNI_FALSE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidTransparentAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidTransparentAddress").entered();
        let network = parse_network(network_id)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => Ok(JNI_FALSE),
                Address::Transparent(_) => Ok(JNI_TRUE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidUnifiedAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidUnifiedAddress").entered();
        let network = parse_network(network_id)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Unified(_) => Ok(JNI_TRUE),
                Address::Sapling(_) | Address::Transparent(_) | Address::Tex(_) => Ok(JNI_FALSE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_isValidTexAddress<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    addr: JString<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.isValidTexAddress").entered();
        let network = parse_network(network_id)?;
        let addr = utils::java_string_to_rust(env, &addr)?;

        match Address::decode(&network, &addr) {
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Transparent(_) | Address::Unified(_) => {
                    Ok(JNI_FALSE)
                }
                Address::Tex(_) => Ok(JNI_TRUE),
            },
            None => Err(anyhow!("Address is for the wrong network")),
        }
    });
    unwrap_exc_or(&mut env, res, JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getTotalTransparentBalance<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    address: JString<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getTotalTransparentBalance").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;
        let addr = utils::java_string_to_rust(env, &address)?;
        let taddr = TransparentAddress::decode(&network, &addr)?;
        let authority = spend_authority::from_jni(env, &authority)?;

        let min_confirmations = NonZeroU32::MIN;

        let (target, _) = db_data
            .get_target_and_anchor_heights(min_confirmations)
            .map_err(|e| anyhow!("Error while fetching target height: {}", e))?
            .context("Target height not available; scan required.")?;

        let amount =
            match db_data.find_account_for_address(&network, &Address::Transparent(taddr))? {
                Some(account) => db_data
                    .get_transparent_balances(
                        account,
                        target,
                        wallet::ConfirmationsPolicy::MIN,
                        &authority,
                    )?
                    .get(&taddr)
                    .map_or(Zatoshis::ZERO, |(_, balance)| balance.total()),
                None => Zatoshis::ZERO,
            };

        Ok(ZatBalance::from(amount).into())
    });

    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getMemoAsUtf8<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    pool_type: jint,
    output_index: jint,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getMemoAsUtf8").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        let txid = parse_txid(env, txid_bytes)?;
        let protocol = parse_protocol(pool_type)?;
        let output_index = u16::try_from(output_index)?;

        let memo = db_data
            .get_memo(NoteId::new(txid, protocol, output_index))
            .map_err(|e| anyhow!("An error occurred retrieving the memo, {}", e))
            .and_then(|memo| match memo {
                Some(Memo::Empty) => Ok("".to_string()),
                Some(Memo::Text(memo)) => Ok(memo.into()),
                None => Err(anyhow!("Memo not available")),
                _ => Err(anyhow!("This memo does not contain UTF-8 text")),
            })?;

        let output = env.new_string(memo).expect("Couldn't create Java string!");
        Ok(output.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_blockmeta<'a>(env: &mut JNIEnv<'a>, meta: BlockMeta) -> jni::errors::Result<JObject<'a>> {
    let block_hash = env.byte_array_from_slice(&meta.block_hash.0)?;
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniBlockMeta",
        "(J[BJJJ)V",
        &[
            JValue::Long(i64::from(u32::from(meta.height))),
            (&block_hash).into(),
            JValue::Long(i64::from(meta.block_time)),
            JValue::Long(i64::from(meta.sapling_outputs_count)),
            JValue::Long(i64::from(meta.orchard_actions_count)),
        ],
    )
}

fn decode_blockmeta(env: &mut JNIEnv, obj: JObject) -> anyhow::Result<BlockMeta> {
    fn long_as_u32(env: &mut JNIEnv, obj: &JObject, name: &str) -> anyhow::Result<u32> {
        Ok(u32::try_from(env.get_field(obj, name, "J")?.j()?)?)
    }

    fn byte_array<const N: usize>(
        env: &mut JNIEnv,
        obj: &JObject,
        name: &str,
    ) -> anyhow::Result<[u8; N]> {
        let field = JByteArray::from(env.get_field(obj, name, "[B")?.l()?);
        Ok(utils::java_bytes_to_rust(env, &field)?[..].try_into()?)
    }

    Ok(BlockMeta {
        height: BlockHeight::from_u32(long_as_u32(env, &obj, "height")?),
        block_hash: BlockHash(byte_array(env, &obj, "hash")?),
        block_time: long_as_u32(env, &obj, "time")?,
        sapling_outputs_count: long_as_u32(env, &obj, "saplingOutputsCount")?,
        orchard_actions_count: long_as_u32(env, &obj, "orchardOutputsCount")?,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_writeBlockMetadata<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_cache: JString<'local>,
    block_meta: JObjectArray<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.writeBlockMetadata").entered();
        let block_db = block_db(env, db_cache)?;

        let block_meta = {
            let count = env.get_array_length(&block_meta)?;
            (0..count)
                .scan(env, |env, i| {
                    Some(
                        env.get_object_array_element(&block_meta, i)
                            .map_err(|e| e.into())
                            .and_then(|jobj| decode_blockmeta(env, jobj)),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?
        };

        block_db
            .write_block_metadata(&block_meta)
            .map_err(|e| anyhow!("Failed to write block metadata to FsBlockDb: {:?}", e))
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getLatestCacheHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getLatestCacheHeight").entered();
        let block_db = block_db(env, fsblockdb_root)?;

        match block_db.get_max_cached_height() {
            Ok(Some(block_height)) => Ok(i64::from(u32::from(block_height))),
            // Use -1 to return null across the FFI.
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from FsBlockDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_findBlockMetadata<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
    height: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.findBlockMetadata").entered();
        let block_db = block_db(env, fsblockdb_root)?;
        let height = BlockHeight::try_from(height)?;

        match block_db.find_block(height) {
            Ok(Some(meta)) => Ok(encode_blockmeta(env, meta)?.into_raw()),
            Ok(None) => Ok(ptr::null_mut()),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from FsBlockDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_rewindBlockMetadataToHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    fsblockdb_root: JString<'local>,
    height: jlong,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.rewindBlockMetadataToHeight").entered();
        let block_db = block_db(env, fsblockdb_root)?;
        let height = BlockHeight::try_from(height)?;

        block_db.truncate_to_height(height).map_err(|e| {
            anyhow!(
                "Error while rewinding block metadata DB to height {}: {}",
                height,
                e
            )
        })
    });

    unwrap_exc_or(&mut env, res, ())
}

fn encode_rewind_result<'a>(
    env: &mut JNIEnv<'a>,
    requested_height: BlockHeight,
    rewind_result: Result<BlockHeight, SqliteClientError>,
) -> anyhow::Result<JObject<'a>> {
    match rewind_result {
        Ok(height) => Ok(env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniRewindResult$Success",
            "(J)V",
            &[JValue::Long(u32::from(height).into())],
        )?),
        Err(SqliteClientError::RequestedRewindInvalid {
            safe_rewind_height: Some(safe_rewind_height),
            ..
        }) => Ok(env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniRewindResult$Invalid",
            "(JJ)V",
            &[
                JValue::Long(u32::from(safe_rewind_height).into()),
                JValue::Long(u32::from(requested_height).into()),
            ],
        )?),
        Err(e) => Err(anyhow!(
            "Error while rewinding data DB to height {}: {}",
            requested_height,
            e,
        )),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_rewindToHeight<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    height: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.rewindToHeight").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;

        let height = BlockHeight::try_from(height)?;
        let rewind_result = db_data.truncate_to_height(height);

        Ok(encode_rewind_result(env, height, rewind_result)?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Truncates the data database to the specified chain state.
///
/// In contrast to `rewindToHeight`, this function allows the caller to truncate the wallet
/// database to a precise height by providing additional chain state information needed for
/// note commitment tree maintenance after the truncation.
///
/// The `chain_state` parameter is a protobuf-encoded `TreeState` value representing the chain
/// state at the height to which the database should be truncated.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_truncateToChainState<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    chain_state: JByteArray<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.truncateToChainState").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let chain_state = parse_treestate(env, chain_state)?.to_chain_state()?;

        db_data
            .truncate_to_chain_state(chain_state)
            .map_err(|e| anyhow!("Error while truncating to chain state: {}", e))?;

        Ok(())
    });

    unwrap_exc_or(&mut env, res, ())
}

fn decode_subtree_root<H>(
    env: &mut JNIEnv,
    obj: JObject,
    node_parser: impl FnOnce(&[u8]) -> std::io::Result<H>,
) -> anyhow::Result<CommitmentTreeRoot<H>> {
    fn long_as_u32(env: &mut JNIEnv, obj: &JObject, name: &str) -> anyhow::Result<u32> {
        Ok(u32::try_from(env.get_field(obj, name, "J")?.j()?)?)
    }

    fn byte_array(env: &mut JNIEnv, obj: &JObject, name: &str) -> anyhow::Result<Vec<u8>> {
        let field = JByteArray::from(env.get_field(obj, name, "[B")?.l()?);
        utils::java_bytes_to_rust(env, &field)
    }

    Ok(CommitmentTreeRoot::from_parts(
        BlockHeight::from_u32(long_as_u32(env, &obj, "completingBlockHeight")?),
        node_parser(&byte_array(env, &obj, "rootHash")?[..])?,
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_putSubtreeRoots<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    sapling_start_index: jlong,
    sapling_roots: JObjectArray<'local>,
    orchard_start_index: jlong,
    orchard_roots: JObjectArray<'local>,
    ironwood_start_index: jlong,
    ironwood_roots: JObjectArray<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.putSubtreeRoots").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;

        fn parse_roots<H>(
            env: &mut JNIEnv,
            roots: JObjectArray,
            node_parser: impl Fn(&[u8]) -> std::io::Result<H>,
        ) -> anyhow::Result<Vec<CommitmentTreeRoot<H>>> {
            let count = env.get_array_length(&roots)?;
            (0..count)
                .scan(env, |env, i| {
                    Some(
                        env.get_object_array_element(&roots, i)
                            .map_err(|e| e.into())
                            .and_then(|jobj| decode_subtree_root(env, jobj, &node_parser)),
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        }

        let sapling_start_index = u64::try_from(sapling_start_index)
            .map_err(|_| anyhow!("Sapling start index must be nonnegative."))?;
        let sapling_roots = parse_roots(env, sapling_roots, |n| sapling::Node::read(n))?;

        let orchard_start_index = u64::try_from(orchard_start_index)
            .map_err(|_| anyhow!("Orchard start index must be nonnegative."))?;
        let orchard_roots = parse_roots(env, orchard_roots, |n| {
            orchard::tree::MerkleHashOrchard::read(n)
        })?;

        // Ironwood is Orchard note-version V3 and shares Orchard's commitment-tree machinery, so
        // its subtree roots are Orchard-shaped too — reuse the same hash type/parser.
        let ironwood_start_index = u64::try_from(ironwood_start_index)
            .map_err(|_| anyhow!("Ironwood start index must be nonnegative."))?;
        let ironwood_roots = parse_roots(env, ironwood_roots, |n| {
            orchard::tree::MerkleHashOrchard::read(n)
        })?;

        db_data
            .put_sapling_subtree_roots(sapling_start_index, &sapling_roots)
            .map_err(|e| anyhow!("Error while storing Sapling subtree roots: {}", e))?;

        db_data
            .put_orchard_subtree_roots(orchard_start_index, &orchard_roots)
            .map_err(|e| anyhow!("Error while storing Orchard subtree roots: {}", e))?;

        db_data
            .put_ironwood_subtree_roots(ironwood_start_index, &ironwood_roots)
            .map_err(|e| anyhow!("Error while storing Ironwood subtree roots: {}", e))?;

        Ok(())
    });

    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_updateChainTip<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    height: jlong,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.updateChainTip").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let height = BlockHeight::try_from(height)?;

        db_data
            .update_chain_tip(height)
            .map_err(|e| anyhow!("Error while updating chain tip to height {}: {}", height, e))
    });

    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getFullyScannedHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getFullyScannedHeight").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        match db_data.block_fully_scanned() {
            Ok(Some(metadata)) => Ok(i64::from(u32::from(metadata.block_height()))),
            // Use -1 to return null across the FFI.
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from WalletDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getMaxScannedHeight<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getMaxScannedHeight").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        match db_data.block_max_scanned() {
            Ok(Some(metadata)) => Ok(i64::from(u32::from(metadata.block_height()))),
            // Use -1 to return null across the FFI.
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read block metadata from WalletDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// The chain tip the wallet itself knows (`WalletRead::chain_height`): the end of its scan queue, which the
/// synchronizer updates from the server it syncs with. It can be ahead of the highest scanned block. Returns -1 to
/// signal "no chain tip known yet" across the FFI.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getChainTipHeight<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getChainTipHeight").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        match db_data.chain_height() {
            Ok(Some(height)) => Ok(i64::from(u32::from(height))),
            Ok(None) => Ok(-1),
            Err(e) => Err(anyhow!(
                "Failed to read the chain tip from WalletDb: {:?}",
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, -1)
}

const JNI_ACCOUNT_BALANCE: &str = "cash/z/ecc/android/sdk/internal/model/JniAccountBalance";
const JNI_POOL_BALANCE: &str = "cash/z/ecc/android/sdk/internal/model/JniPoolBalance";
const JNI_SCRIPT_BALANCE: &str = "cash/z/ecc/android/sdk/internal/model/JniScriptBalance";

fn balance_component(value: Zatoshis) -> jlong {
    i64::from(ZatBalance::from(value))
}

fn encode_pool_balance<'a>(
    env: &mut JNIEnv<'a>,
    balance: &zcash_client_backend::data_api::Balance,
) -> jni::errors::Result<JObject<'a>> {
    env.new_object(
        JNI_POOL_BALANCE,
        "(JJJJJ)V",
        &[
            JValue::Long(balance_component(balance.spendable_value())),
            JValue::Long(balance_component(balance.change_pending_confirmation())),
            JValue::Long(balance_component(balance.value_pending_spendability())),
            JValue::Long(balance_component(balance.locked_value())),
            JValue::Long(balance_component(balance.watch_only_value())),
        ],
    )
}

fn transparent_total(balance: &AccountBalance) -> Zatoshis {
    // The account invariant bounds the sum of all pools and scripts by MAX_MONEY.
    balance
        .script_balances()
        .values()
        .fold(balance.unshielded_balance().total(), |total, script| {
            (total + script.total()).expect("Account balance cannot exceed MAX_MONEY")
        })
}

#[cfg(test)]
mod authority_balance_tests {
    use super::*;

    #[test]
    fn transparent_aggregate_includes_each_script_once_with_watch_only_and_locked_value() {
        let mut balance = AccountBalance::ZERO;
        balance
            .with_unshielded_regular_balance_mut(|pool| {
                pool.add_spendable_value(Zatoshis::const_from_u64(2))?;
                pool.add_locked_value(Zatoshis::const_from_u64(1))?;
                pool.add_watch_only_value(Zatoshis::const_from_u64(7))
            })
            .unwrap();
        balance
            .with_script_balance_mut(TransparentAddress::ScriptHash([1; 20]), |pool| {
                pool.add_spendable_value(Zatoshis::const_from_u64(3))?;
                pool.add_locked_value(Zatoshis::const_from_u64(2))?;
                pool.add_watch_only_value(Zatoshis::const_from_u64(15))
            })
            .unwrap();
        assert_eq!(
            balance.unshielded_balance().total(),
            Zatoshis::const_from_u64(10)
        );
        assert_eq!(
            balance.script_balances().values().next().unwrap().total(),
            Zatoshis::const_from_u64(20)
        );
        assert_eq!(transparent_total(&balance), Zatoshis::const_from_u64(30));
    }
}

fn encode_script_balances<'a>(
    env: &mut JNIEnv<'a>,
    balance: &AccountBalance,
    network: &Network,
) -> jni::errors::Result<JObjectArray<'a>> {
    let script_count = i32::try_from(balance.script_balances().len())
        .map_err(|_| jni::errors::Error::WrongJValueType("jsize", "usize"))?;
    let scripts = env.new_object_array(script_count, JNI_SCRIPT_BALANCE, JObject::null())?;
    for (index, (address, balance)) in balance.script_balances().iter().enumerate() {
        env.with_local_frame(8, |env| -> jni::errors::Result<()> {
            let address = env.new_string(address.encode(network))?;
            let balance = encode_pool_balance(env, balance)?;
            let script = env.new_object(
                JNI_SCRIPT_BALANCE,
                "(Ljava/lang/String;Lcash/z/ecc/android/sdk/internal/model/JniPoolBalance;)V",
                &[JValue::Object(&address), JValue::Object(&balance)],
            )?;
            env.set_object_array_element(&scripts, index as i32, script)
        })?;
    }
    Ok(scripts)
}

fn encode_account_balance<'a>(
    env: &mut JNIEnv<'a>,
    account_uuid: &AccountUuid,
    balance: &AccountBalance,
    network: &Network,
) -> jni::errors::Result<JObject<'a>> {
    let sapling_verified_balance = ZatBalance::from(balance.sapling_balance().spendable_value());
    let sapling_change_pending =
        ZatBalance::from(balance.sapling_balance().change_pending_confirmation());
    let sapling_value_pending =
        ZatBalance::from(balance.sapling_balance().value_pending_spendability());
    // Value the wallet sees as committed to a transaction proposal or PCZT (e.g. a migration
    // transfer's Orchard input notes from the moment it's proved) — was never plumbed through
    // this JNI boundary before, so the Kotlin side had no way to know this value existed at all,
    // and every *.total on the Kotlin WalletBalance silently omitted it (confirmed live
    // 2026-08-06 — the migration Balance Breakdown's whole "funds vanish" investigation).
    let sapling_locked = ZatBalance::from(balance.sapling_balance().locked_value());

    let orchard_verified_balance = ZatBalance::from(balance.orchard_balance().spendable_value());
    let orchard_change_pending =
        ZatBalance::from(balance.orchard_balance().change_pending_confirmation());
    let orchard_value_pending =
        ZatBalance::from(balance.orchard_balance().value_pending_spendability());
    let orchard_locked = ZatBalance::from(balance.orchard_balance().locked_value());

    let ironwood_verified_balance = ZatBalance::from(balance.ironwood_balance().spendable_value());
    let ironwood_change_pending =
        ZatBalance::from(balance.ironwood_balance().change_pending_confirmation());
    let ironwood_value_pending =
        ZatBalance::from(balance.ironwood_balance().value_pending_spendability());
    let ironwood_locked = ZatBalance::from(balance.ironwood_balance().locked_value());

    let unshielded = ZatBalance::from(transparent_total(balance));
    let unshielded_pool = encode_pool_balance(env, &balance.unshielded_balance())?;
    let scripts = encode_script_balances(env, balance, network)?;

    env.new_object(
        JNI_ACCOUNT_BALANCE,
        "([BJJJJJJJJJJJJJJJJLcash/z/ecc/android/sdk/internal/model/JniPoolBalance;[Lcash/z/ecc/android/sdk/internal/model/JniScriptBalance;)V",
        &[
            (&env.byte_array_from_slice(account_uuid.expose_uuid().as_bytes())?).into(),
            JValue::Long(sapling_verified_balance.into()),
            JValue::Long(sapling_change_pending.into()),
            JValue::Long(sapling_value_pending.into()),
            JValue::Long(sapling_locked.into()),
            JValue::Long(orchard_verified_balance.into()),
            JValue::Long(orchard_change_pending.into()),
            JValue::Long(orchard_value_pending.into()),
            JValue::Long(orchard_locked.into()),
            JValue::Long(ironwood_verified_balance.into()),
            JValue::Long(ironwood_change_pending.into()),
            JValue::Long(ironwood_value_pending.into()),
            JValue::Long(ironwood_locked.into()),
            JValue::Long(unshielded.into()),
            JValue::Long(balance_component(balance.sapling_balance().watch_only_value())),
            JValue::Long(balance_component(balance.orchard_balance().watch_only_value())),
            JValue::Long(balance_component(balance.ironwood_balance().watch_only_value())),
            JValue::Object(&unshielded_pool),
            JValue::Object(&scripts),
        ],
    )
}

/// Returns a `JniWalletSummary` object, provided that `progress_numerator` is
/// nonnegative, `progress_denominator` is positive, and the represented ratio is in the
/// range 0.0 to 1.0 inclusive.
///
/// If these conditions are not met, this fails and leaves an `IllegalArgumentException`
/// pending.
fn encode_wallet_summary<'a>(
    env: &mut JNIEnv<'a>,
    summary: WalletSummary<AccountUuid>,
    network: &Network,
) -> anyhow::Result<JObject<'a>> {
    let account_balances = summary.account_balances().iter().collect::<Vec<_>>();

    let account_balances = utils::rust_vec_to_java(
        env,
        account_balances,
        JNI_ACCOUNT_BALANCE,
        |env, (account_uuid, balance)| encode_account_balance(env, account_uuid, balance, network),
    )?;

    let (recovery_progress_numerator, recovery_progress_denominator) =
        if let Some(recovery_progress) = summary.progress().recovery() {
            (
                env.new_object(
                    "java/lang/Long",
                    "(J)V",
                    &[JValue::Long(*recovery_progress.numerator() as i64)],
                )?,
                env.new_object(
                    "java/lang/Long",
                    "(J)V",
                    &[JValue::Long(*recovery_progress.denominator() as i64)],
                )?,
            )
        } else {
            (JObject::null(), JObject::null())
        };

    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniWalletSummary",
        format!(
            "([L{};JJJJLjava/lang/Long;Ljava/lang/Long;JJJ)V",
            JNI_ACCOUNT_BALANCE
        ),
        &[
            (&account_balances).into(),
            JValue::Long(i64::from(u32::from(summary.chain_tip_height()))),
            JValue::Long(i64::from(u32::from(summary.fully_scanned_height()))),
            JValue::Long(*summary.progress().scan().numerator() as i64),
            JValue::Long(*summary.progress().scan().denominator() as i64),
            JValue::Object(&recovery_progress_numerator),
            JValue::Object(&recovery_progress_denominator),
            JValue::Long(summary.next_sapling_subtree_index() as i64),
            JValue::Long(summary.next_orchard_subtree_index() as i64),
            JValue::Long(summary.next_ironwood_subtree_index() as i64),
        ],
    )?)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_getWalletSummary<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.getWalletSummary").entered();
        let authority = spend_authority::from_jni(env, &authority)?;
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        match db_data
            .get_wallet_summary(wallet::ConfirmationsPolicy::default(), &authority)
            .map_err(|e| anyhow!("Error while fetching scan progress: {}", e))?
        {
            Some(summary) => Ok(encode_wallet_summary(env, summary, &network)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_scan_range<'a>(
    env: &mut JNIEnv<'a>,
    scan_range: ScanRange,
) -> jni::errors::Result<JObject<'a>> {
    let priority = match scan_range.priority() {
        ScanPriority::Ignored => 0,
        ScanPriority::Scanned => 10,
        ScanPriority::Historic => 20,
        ScanPriority::OpenAdjacent => 30,
        ScanPriority::FoundNote => 40,
        ScanPriority::ChainTip => 50,
        ScanPriority::Anchor => 55,
        ScanPriority::Verify => 60,
    };
    env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniScanRange",
        "(JJJ)V",
        &[
            JValue::Long(i64::from(u32::from(scan_range.block_range().start))),
            JValue::Long(i64::from(u32::from(scan_range.block_range().end))),
            JValue::Long(priority),
        ],
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_suggestScanRanges<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.suggestScanRanges").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        let ranges = db_data
            .suggest_scan_ranges()
            .map_err(|e| anyhow!("Error while fetching suggested scan ranges: {}", e))?;

        Ok(utils::rust_vec_to_java(
            env,
            ranges,
            "cash/z/ecc/android/sdk/internal/model/JniScanRange",
            |env, scan_range| encode_scan_range(env, scan_range),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_scan_summary<'a>(
    env: &mut JNIEnv<'a>,
    scan_summary: ScanSummary,
) -> anyhow::Result<JObject<'a>> {
    let scanned_range = scan_summary.scanned_range();
    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniScanSummary",
        "(JJJJ)V",
        &[
            i64::from(u32::from(scanned_range.start)).into(),
            i64::from(u32::from(scanned_range.end)).into(),
            i64::try_from(scan_summary.spent_sapling_note_count())?.into(),
            i64::try_from(scan_summary.received_sapling_note_count())?.into(),
        ],
    )?)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_scanBlocks<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_cache: JString<'local>,
    db_data: JString<'local>,
    from_height: jlong,
    from_state: JByteArray<'local>,
    limit: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.scanBlocks").entered();
        let network = parse_network(network_id)?;
        let db_cache = block_db(env, db_cache)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let from_height = BlockHeight::try_from(from_height)?;
        let from_state = parse_treestate(env, from_state)?.to_chain_state()?;
        let limit = usize::try_from(limit)?;

        match scan_cached_blocks(
            &network,
            &db_cache,
            &mut db_data,
            from_height,
            &from_state,
            limit,
        ) {
            Ok(scan_summary) => Ok(encode_scan_summary(env, scan_summary)?.into_raw()),
            Err(e) => Err(anyhow!(
                "Rust error while scanning blocks (limit {:?}): {}",
                limit,
                e
            )),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

const TRANSACTION_STATUS_FILTER: &str =
    "cash/z/ecc/android/sdk/internal/model/JniTransactionStatusFilter";
const OUTPUT_STATUS_FILTER: &str = "cash/z/ecc/android/sdk/internal/model/JniOutputStatusFilter";

fn encode_transaction_data_request<'a>(
    env: &mut JNIEnv<'a>,
    net: NetworkType,
    transaction_data_request: TransactionDataRequest,
) -> jni::errors::Result<JObject<'a>> {
    match transaction_data_request {
        TransactionDataRequest::GetStatus(txid) => env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest$GetStatus",
            "([B)V",
            &[(&env.byte_array_from_slice(txid.as_ref())?).into()],
        ),
        TransactionDataRequest::Enhancement(txid) => env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest$Enhancement",
            "([B)V",
            &[(&env.byte_array_from_slice(txid.as_ref())?).into()],
        ),
        TransactionDataRequest::TransactionsInvolvingAddress(txs) => {
            let address = txs.address();
            let block_range_start = txs.block_range_start();
            let block_range_end = txs.block_range_end();
            let request_at = txs.request_at();
            let tx_status_filter = txs.tx_status_filter();
            let output_status_filter = txs.output_status_filter();

            let taddr = match address {
                TransparentAddress::PublicKeyHash(data) => {
                    ZcashAddress::from_transparent_p2pkh(net, data)
                }
                TransparentAddress::ScriptHash(data) => {
                    ZcashAddress::from_transparent_p2sh(net, data)
                }
            };

            let request_at = request_at.map_or(-1, |t| {
                t.duration_since(UNIX_EPOCH)
                    .expect("SystemTime should never be before the epoch")
                    .as_secs()
                    .try_into()
                    .expect("we have time before a SystemTime overflows i64")
            });

            let tx_status_filter = env.new_object(
                format!(
                    "{TRANSACTION_STATUS_FILTER}${}",
                    match tx_status_filter {
                        TransactionStatusFilter::Mined => {
                            "Mined"
                        }
                        TransactionStatusFilter::Mempool => {
                            "Mempool"
                        }
                        TransactionStatusFilter::All => {
                            "All"
                        }
                    }
                ),
                "()V",
                &[],
            )?;

            let output_status_filter = env.new_object(
                format!(
                    "{OUTPUT_STATUS_FILTER}${}",
                    match output_status_filter {
                        OutputStatusFilter::Unspent => {
                            "Unspent"
                        }
                        OutputStatusFilter::All => {
                            "All"
                        }
                    }
                ),
                "()V",
                &[],
            )?;

            env.new_object(
                "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest$TransactionsInvolvingAddress",
                format!(
                    "(Ljava/lang/String;JJJL{TRANSACTION_STATUS_FILTER};L{OUTPUT_STATUS_FILTER};)V"
                ),
                &[
                    (&env.new_string(taddr.encode())?).into(),
                    JValue::Long(i64::from(u32::from(block_range_start))),
                    JValue::Long(block_range_end.map(u32::from).map(i64::from).unwrap_or(-1)),
                    JValue::Long(request_at),
                    JValue::Object(&tx_status_filter),
                    JValue::Object(&output_status_filter),
                ],
            )
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_transactionDataRequests<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.transactionDataRequests").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        let ranges = db_data
            .transaction_data_requests()
            .map_err(|e| anyhow!("Error while fetching transaction data requests: {}", e))?;

        let net = network.network_type();

        Ok(utils::rust_vec_to_java(
            env,
            ranges,
            "cash/z/ecc/android/sdk/internal/model/JniTransactionDataRequest",
            |env, request| encode_transaction_data_request(env, net, request),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_fixWitnesses<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;

        let corrupt_ranges = db_data.check_witnesses()?;
        if let Some(nel_ranges) = NonEmpty::from_vec(corrupt_ranges) {
            db_data.queue_rescans(nel_ranges, ScanPriority::FoundNote)?;
        }

        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_putUtxo<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    index: jint,
    script: JByteArray<'local>,
    value: jlong,
    height: jlong,
    network_id: jint,
) {
    // debug!("For height {} found consensus branch {:?}", height, branch);
    debug!("preparing to store UTXO in db_data");
    #[allow(deprecated)]
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.putUtxo").entered();
        let network = parse_network(network_id)?;
        let txid = parse_txid(env, txid_bytes)?;
        let index =
            u32::try_from(index).map_err(|_| anyhow!("Invalid UTXO output index: {}", index))?;

        let script_pubkey = Script(script::Code(utils::java_bytes_to_rust(env, &script)?));
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;

        let output = WalletTransparentOutput::from_parts(
            OutPoint::new(*txid.as_ref(), index),
            TxOut {
                value: Zatoshis::from_nonnegative_i64(value)
                    .map_err(|_| anyhow!("Invalid UTXO value"))?,
                script_pubkey,
            },
            Some(
                BlockHeight::try_from(height)
                    .map_err(|_| anyhow!("Invalid block height: {}", height))?,
            ),
            // This JNI entry point has no account context to attribute the UTXO to.
            None,
            None,
            None,
        )
        .ok_or_else(|| anyhow!("UTXO is not P2PKH or P2SH"))?;

        debug!("Storing UTXO in db_data");
        match db_data.put_received_transparent_utxo(&output) {
            Ok(_) => Ok(()),
            Err(e) => Err(anyhow!("Error while inserting UTXO: {}", e)),
        }
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_decryptAndStoreTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    tx: JByteArray<'local>,
    mined_height: jlong,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.decryptAndStoreTransaction").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let tx_bytes = utils::java_bytes_to_rust(env, &tx)?;
        // The consensus branch ID passed in here does not matter:
        // - v4 and below cache it internally, but all we do with this transaction while
        //   it is in memory is decryption and serialization, neither of which use the
        //   consensus branch ID.
        // - v5 and above transactions ignore the argument, and parse the correct value
        //   from their encoding.
        let tx = Transaction::read(&tx_bytes[..], BranchId::Sapling)?;
        let mined_height = BlockHeight::try_from(mined_height).ok();

        decrypt_and_store_transaction(&network, &mut db_data, &tx, mined_height)
            .map_err(|e| anyhow!("Error while decrypting transaction: {}", e))?;

        Ok(utils::rust_bytes_to_java(env, tx.txid().as_ref())?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_setTransactionStatus<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    status: jlong,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.setTransactionStatus").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let txid = parse_txid(env, txid_bytes)?;
        let status = match status {
            -2 => TransactionStatus::TxidNotRecognized,
            -1 => TransactionStatus::NotInMainChain,
            height => TransactionStatus::Mined(BlockHeight::try_from(height)?),
        };

        db_data
            .set_transaction_status(txid, status)
            .map_err(|e| anyhow!("Error while setting transaction status: {}", e))
    });

    unwrap_exc_or(&mut env, res, ())
}

/// The `key_source` value (compared ignoring ASCII case) the app stamps on a Ledger-imported
/// account.
pub(crate) const LEDGER_KEY_SOURCE: &str = "ledger";

/// Whether an account with the given source is tagged as Ledger-imported: its key source is
/// [`LEDGER_KEY_SOURCE`], compared ignoring ASCII case.
///
/// This one predicate decides both which change split policy the account's proposals get
/// ([`change_split_policy`]) and whether a Ledger signing session may be built for it
/// (`ledger::session::new_sign_session`), so an account the device may sign for always gets the
/// single change output the device can sign.
pub(crate) fn is_ledger_key_source(source: &AccountSource) -> bool {
    source
        .key_source()
        .is_some_and(|tag| tag.eq_ignore_ascii_case(LEDGER_KEY_SOURCE))
}

/// Returns the change split policy for proposals built for an account with the given source.
///
/// The Ledger Zcash app signs exactly one change output per transaction, and `pczt-ledger`
/// refuses a second one before the first command goes out. A Ledger-tagged account
/// ([`is_ledger_key_source`]) therefore gets [`SplitPolicy::single_output`]; every other account
/// keeps splitting change into up to four outputs of at least 0.1 ZEC.
pub(crate) fn change_split_policy(source: Option<&AccountSource>) -> SplitPolicy {
    if source.is_some_and(is_ledger_key_source) {
        SplitPolicy::single_output()
    } else {
        SplitPolicy::with_min_output_value(
            NonZeroUsize::new(4).expect("4 is nonzero"),
            Zatoshis::const_from_u64(1000_0000),
        )
    }
}
/// Marks a transaction the wallet knows about as trusted or untrusted (ZIP 315).
///
/// The outputs of a trusted transaction become spendable after the policy's `trusted` number of
/// confirmations (3 by default) instead of its `untrusted` one (10 by default), even when the
/// transaction was not created by this wallet. This only updates an existing `transactions` row:
/// store the transaction first, e.g. with `decryptAndStoreTransaction`, which stores nothing for a
/// transaction that does not involve this wallet. A transaction not found among the wallet's
/// stored transactions throws rather than succeeding with nothing recorded, so a normal return
/// always means the status was set; see `set_trust_of_stored_transaction` for what "found" covers.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_setTransactionTrust<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    txid_bytes: JByteArray<'local>,
    trusted: jboolean,
    network_id: jint,
) {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.setTransactionTrust").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let txid = parse_txid(env, txid_bytes)?;

        set_trust_of_stored_transaction(&mut db_data, txid, trusted != JNI_FALSE)
    });

    unwrap_exc_or(&mut env, res, ())
}

/// Sets the trust status of a transaction this wallet has stored, failing when it has not.
///
/// `WalletWrite::set_tx_trust` is an update that succeeds without touching a row when the
/// transaction is unknown, and `decrypt_and_store_transaction` stores nothing for a transaction
/// that does not involve the wallet. Checking first is what lets a caller tell "trusted" apart from
/// "there was nothing to trust".
///
/// The check is `WalletRead::get_transaction`, which `WalletRead` offers as the only lookup of a
/// `transactions` row by txid that also covers unmined transactions (`get_tx_height` answers `None`
/// for those as well as for unknown ones). It reads more than whether the row exists, so it is
/// narrower than "the row exists" in two cases, both of which fail here although `set_tx_trust`
/// would have updated the row:
///
/// - a row whose raw transaction bytes were never stored, such as a mined transaction found by
///   block scanning and not yet enhanced, is reported as not found;
/// - an unmined row whose expiry height is 0 cannot be parsed, because no consensus branch can be
///   chosen for it, and the lookup errors.
///
/// Neither arises after `decrypt_and_store_transaction`, which writes the raw bytes and the
/// transaction's own expiry height, for a transaction this SDK builds, whose expiry height is
/// never 0; that store-then-trust sequence is how `recordTrustedTransaction` calls this.
fn set_trust_of_stored_transaction<W>(
    db_data: &mut W,
    txid: TxId,
    trusted: bool,
) -> anyhow::Result<()>
where
    W: WalletRead + WalletWrite,
    <W as WalletRead>::Error: std::fmt::Display,
{
    let stored = db_data
        .get_transaction(txid)
        .map_err(|e| anyhow!("Error looking up txid {}: {}", txid, e))?
        .is_some();
    if !stored {
        return Err(anyhow!(
            "Transaction {} was not found in this wallet's stored transactions; its trust status \
             was not set",
            txid
        ));
    }

    db_data
        .set_tx_trust(txid, trusted)
        .map_err(|e| anyhow!("Error setting the trust status of txid {}: {}", txid, e))
}

fn zip317_helper<DbT>(
    change_memo: Option<MemoBytes>,
    split_policy: SplitPolicy,
) -> (
    MultiOutputChangeStrategy<StandardFeeRule, DbT>,
    GreedyInputSelector<DbT>,
) {
    (
        MultiOutputChangeStrategy::new(
            StandardFeeRule::Zip317,
            change_memo,
            ShieldedPool::Orchard,
            DustOutputPolicy::default(),
            split_policy,
        ),
        GreedyInputSelector::new(),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeTransferFromUri<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    payment_uri: JString<'local>,
    size_bound: JLongArray<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeTransfer").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let payment_uri = utils::java_string_to_rust(env, &payment_uri)?;
        let bound = size_bound_from_jni(env, &size_bound)?;
        let authority = spend_authority::from_jni(env, &authority)?;

        let proposal = propose_transfer_from_uri_inner(
            &mut db_data,
            &network,
            account_uuid,
            &payment_uri,
            &bound,
            &authority,
        )
        .inspect_err(|e| throw_if_proposal_rejection(env, e))?;

        Ok(utils::rust_bytes_to_java(env, proposal.encode_to_vec().as_ref())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Proposes a ZIP 317 transfer fulfilling the ZIP 321 `payment_uri` from `account_uuid`,
/// splitting change by the policy [`change_split_policy`] selects for the account's source.
///
/// This is the whole database-level body of `proposeTransferFromUri`; the JNI entry point only
/// decodes its arguments, opens the wallet, and encodes the returned proposal. A proposal that
/// exceeds `bound` is refused (see [`size_bound::check_within`]).
pub(crate) fn propose_transfer_from_uri_inner<DbT, P>(
    db_data: &mut DbT,
    network: &P,
    account_uuid: AccountUuid,
    payment_uri: &str,
    bound: &TransactionSizeBound,
    authority: &SpendAuthority<AccountUuid>,
) -> anyhow::Result<Proposal>
where
    DbT: WalletRead<AccountId = AccountUuid>
        + WalletWrite
        + InputSource<AccountId = AccountUuid, Error = <DbT as WalletRead>::Error>,
    <DbT as WalletRead>::Error: std::error::Error + Send + Sync + 'static,
    <DbT as InputSource>::NoteRef: Copy + Eq + Ord + std::fmt::Display,
    P: Parameters + Clone,
{
    let account = db_data
        .get_account(account_uuid)?
        .ok_or_else(|| anyhow!("Unknown account."))?;

    let (change_strategy, input_selector) =
        zip317_helper(None, change_split_policy(Some(account.source())));

    let request = TransactionRequest::from_uri(payment_uri).map_err(|e| {
        rejection_error(
            "Error creating transaction request",
            classify_zip321_error(e),
        )
    })?;

    let proposal = propose_transfer::<_, _, _, _, Infallible>(
        db_data,
        network,
        account_uuid,
        &input_selector,
        &change_strategy,
        request,
        wallet::ConfirmationsPolicy::default(),
        &SpendPolicy::default(),
        None,
        None,
        authority,
    )
    .map_err(|e| rejection_error("Error creating transaction proposal", classify(e)))?;
    size_bound::check_within(&proposal, network, bound)
        .map_err(|e| rejection_error("Error creating transaction proposal", e))?;

    Ok(Proposal::from_standard_proposal(&proposal))
}

/// Proposes a ZIP 317 transfer of `value` to `to` (with an optional `memo`) from `account_uuid`,
/// splitting change by the policy [`change_split_policy`] selects for the account's source.
///
/// This is the whole database-level body of `proposeTransfer`; the JNI entry point only decodes
/// its arguments, opens the wallet, and encodes the returned proposal. A proposal that exceeds
/// `bound` is refused (see [`size_bound::check_within`]).
pub(crate) fn propose_transfer_inner<DbT, P>(
    db_data: &mut DbT,
    network: &P,
    account_uuid: AccountUuid,
    to: ZcashAddress,
    value: Zatoshis,
    memo: Option<MemoBytes>,
    bound: &TransactionSizeBound,
    authority: &SpendAuthority<AccountUuid>,
) -> anyhow::Result<Proposal>
where
    DbT: WalletRead<AccountId = AccountUuid>
        + WalletWrite
        + InputSource<AccountId = AccountUuid, Error = <DbT as WalletRead>::Error>,
    <DbT as WalletRead>::Error: std::error::Error + Send + Sync + 'static,
    <DbT as InputSource>::NoteRef: Copy + Eq + Ord + std::fmt::Display,
    P: Parameters + Clone,
{
    let account = db_data
        .get_account(account_uuid)?
        .ok_or_else(|| anyhow!("Unknown account."))?;

    // Always use ZIP 317 fees
    let (change_strategy, input_selector) =
        zip317_helper(None, change_split_policy(Some(account.source())));

    let request = TransactionRequest::new(vec![
        Payment::new(to, Some(value), memo, None, None, vec![]).map_err(|e| {
            rejection_error("Unable to construct payment", classify_payment_error(e))
        })?,
    ])
    .map_err(|e| anyhow!("Error creating transaction request: {:?}", e))?;

    let proposal = propose_transfer::<_, _, _, _, Infallible>(
        db_data,
        network,
        account_uuid,
        &input_selector,
        &change_strategy,
        request,
        wallet::ConfirmationsPolicy::default(),
        &SpendPolicy::default(),
        None,
        None,
        authority,
    )
    .map_err(|e| rejection_error("Error creating transaction proposal", classify(e)))?;
    size_bound::check_within(&proposal, network, bound)
        .map_err(|e| rejection_error("Error creating transaction proposal", e))?;

    Ok(Proposal::from_standard_proposal(&proposal))
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeTransfer<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    to: JString<'local>,
    value: jlong,
    memo: JByteArray<'local>,
    size_bound: JLongArray<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeTransfer").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let to = utils::java_string_to_rust(env, &to)?;
        let value = Zatoshis::from_nonnegative_i64(value)
            .map_err(|_| anyhow!("Invalid amount, out of range"))?;

        let to = to
            .parse()
            .map_err(|e| anyhow!("Can't parse recipient address: {}", e))?;

        let memo = utils::java_nullable_bytes_to_rust(env, &memo)?
            .as_deref()
            .map(MemoBytes::from_bytes)
            .transpose()
            .map_err(|e| anyhow!("Invalid MemoBytes: {}", e))?;

        let bound = size_bound_from_jni(env, &size_bound)?;
        let authority = spend_authority::from_jni(env, &authority)?;

        let proposal = propose_transfer_inner(
            &mut db_data,
            &network,
            account_uuid,
            to,
            value,
            memo,
            &bound,
            &authority,
        )
        .inspect_err(|e| throw_if_proposal_rejection(env, e))?;

        Ok(utils::rust_bytes_to_java(env, proposal.encode_to_vec().as_ref())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeShielding<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    shielding_threshold: jlong,
    memo: JByteArray<'local>,
    transparent_receiver: JString<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeShielding").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let shielding_threshold = Zatoshis::from_nonnegative_i64(shielding_threshold)
            .map_err(|_| anyhow!("Invalid shielding threshold, out of range"))?;
        let transparent_receiver = utils::java_nullable_string_to_rust(env, &transparent_receiver)?;
        let memo = utils::java_nullable_bytes_to_rust(env, &memo)?;
        let authority = spend_authority::from_jni(env, &authority)?;

        match propose_shielding_inner(
            &mut db_data,
            &network,
            account_uuid,
            shielding_threshold,
            memo.as_deref(),
            transparent_receiver.as_deref(),
            &authority,
        )
        .inspect_err(|e| throw_if_proposal_rejection(env, e))?
        {
            Some(proposal) => {
                Ok(utils::rust_bytes_to_java(env, proposal.encode_to_vec().as_ref())?.into_raw())
            }
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Proposes shielding `account_uuid`'s transparent funds into a ZIP 317 transaction with an
/// optional `memo` (raw memo bytes), splitting change by the policy [`change_split_policy`]
/// selects for the account's source. Returns `None`, and creates no proposal, when there are no
/// transparent funds to shield.
///
/// Funds count once they reach `shielding_threshold` at an address, unconfirmed funds included.
/// When `transparent_receiver` is given it must be one of the account's own transparent
/// receivers, standalone keys excepted (the wallet does not support them), and only its funds are
/// shielded. Otherwise the funds of every non-ephemeral address are shielded together (see the
/// privacy warnings on `transparentReceiver` in `Synchronizer.proposeShielding`'s documentation),
/// or, when only ephemeral addresses hold funds, those of exactly one of them.
///
/// This is the whole database-level body of `proposeShielding`; the JNI entry point only decodes
/// its arguments, opens the wallet, and encodes the returned proposal.
pub(crate) fn propose_shielding_inner<DbT, P>(
    db_data: &mut DbT,
    network: &P,
    account_uuid: AccountUuid,
    shielding_threshold: Zatoshis,
    memo: Option<&[u8]>,
    transparent_receiver: Option<&str>,
    authority: &SpendAuthority<AccountUuid>,
) -> anyhow::Result<Option<Proposal>>
where
    DbT: WalletRead<AccountId = AccountUuid>
        + WalletWrite
        + InputSource<AccountId = AccountUuid, Error = <DbT as WalletRead>::Error>,
    <DbT as WalletRead>::Error: std::error::Error + Send + Sync + 'static,
    <DbT as InputSource>::NoteRef: Copy + Eq + Ord + std::fmt::Display,
    P: Parameters + Clone,
{
    let confirmations_policy = wallet::ConfirmationsPolicy::MIN;
    let transparent_receiver = match transparent_receiver {
        None => Ok(None),
        Some(addr) => match Address::decode(network, addr) {
            None => Err(anyhow!("Transparent receiver is for the wrong network")),
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => {
                    Err(anyhow!("Transparent receiver is not a transparent address"))
                }
                Address::Transparent(addr) => {
                    if db_data
                        .get_transparent_receivers(account_uuid, true, false)?
                        .contains_key(&addr)
                    {
                        Ok(Some(addr))
                    } else {
                        Err(anyhow!("Transparent receiver does not belong to account"))
                    }
                }
            },
        },
    }?;

    let account_receivers = db_data
        .get_target_and_anchor_heights(NonZeroU32::MIN)
        .map_err(|e| anyhow!("Error while fetching anchor height: {}", e))
        .and_then(|opt| {
            opt.map(|(target, _)| target)
                .ok_or_else(|| anyhow!("height not available; scan required."))
        })
        .and_then(|target_height| {
            db_data
                .get_transparent_balances(
                    account_uuid,
                    target_height,
                    confirmations_policy,
                    authority,
                )
                .map_err(|e| {
                    anyhow!(
                        "Error while fetching transparent balances for {:?}: {}",
                        account_uuid,
                        e,
                    )
                })
        })?;

    let from_addrs: Vec<TransparentAddress> = match transparent_receiver {
        Some(addr) => account_receivers
            .get(&addr)
            .and_then(|(_, balance)| {
                (balance.spendable_value() >= shielding_threshold).then_some(addr)
            })
            .into_iter()
            .collect(),
        None => {
            let (ephemeral, non_ephemeral): (Vec<_>, Vec<_>) = account_receivers
                .into_iter()
                .filter(|(_, (_, balance))| balance.spendable_value() >= shielding_threshold)
                .partition(|(_, (origin, _))| matches!(origin, TransparentKeyOrigin::Derived { scope } if *scope == TransparentKeyScope::EPHEMERAL));

            if non_ephemeral.is_empty() {
                ephemeral
                    .into_iter()
                    .take(1)
                    .map(|(addr, _)| addr)
                    .collect()
            } else {
                non_ephemeral.into_iter().map(|(addr, _)| addr).collect()
            }
        }
    };

    if from_addrs.is_empty() {
        return Ok(None);
    };

    let memo = memo
        .map(MemoBytes::from_bytes)
        .transpose()
        .map_err(|e| anyhow!("Invalid MemoBytes: {}", e))?;

    let account = db_data
        .get_account(account_uuid)?
        .ok_or_else(|| anyhow!("Unknown account."))?;

    let (change_strategy, input_selector) =
        zip317_helper(memo, change_split_policy(Some(account.source())));

    let proposal = propose_shielding::<_, _, _, _, Infallible>(
        db_data,
        network,
        &input_selector,
        &change_strategy,
        shielding_threshold,
        &from_addrs,
        account_uuid,
        confirmations_policy,
        CoinbaseFilter::AllTransparentOutputs,
        None,
        authority,
    )
    .map_err(|e| rejection_error("Error while shielding transaction", classify(e)))?;

    Ok(Some(Proposal::from_standard_proposal(&proposal)))
}

/// The JVM class thrown when creating transactions from a proposal fails with
/// [`ProposalError::AnchorNotFound`]. The `(String, long)` constructor signature is part of
/// the JNI contract with the Kotlin class.
const ANCHOR_NOT_FOUND_EXCEPTION_CLASS: &str =
    "cash/z/ecc/android/sdk/internal/jni/ProposalAnchorNotFoundException";

/// Converts a failure from building transactions (or a PCZT) out of a proposal into the
/// `anyhow` error reported through the generic exception path, first raising a typed
/// `ProposalAnchorNotFoundException` on the JVM when the failure is
/// [`ProposalError::AnchorNotFound`], so that callers can react to it without matching
/// message text. `utils::exception::throw_object` owns the pending-exception contract: the
/// typed throw wins when it succeeds and the generic `RuntimeException` remains the fallback
/// when it does not.
///
/// A [`ProposalError::TransactionTooLarge`] failure is thrown as exactly the generic
/// `RuntimeException`, with exactly the message, that every other failure gets, so no caller
/// sees a different exception; the `transaction_too_large` `ProposalRejectedException` is
/// attached to it only as a suppressed exception (see [`throw_with_suppressed_rejection`]).
fn map_proposal_error<DE, TE, SE, FE, CE, N>(
    env: &mut JNIEnv,
    context: &str,
    e: DataApiError<DE, TE, SE, FE, CE, N>,
) -> anyhow::Error
where
    DataApiError<DE, TE, SE, FE, CE, N>: std::fmt::Display,
{
    if let DataApiError::Proposal(ProposalError::AnchorNotFound(anchor_height)) = &e {
        let description = format!(
            "{}: no anchor is computable at height {}",
            context, anchor_height
        );
        utils::exception::throw_object(env, ANCHOR_NOT_FOUND_EXCEPTION_CLASS, |env| {
            let message = env.new_string(&description)?;
            env.new_object(
                ANCHOR_NOT_FOUND_EXCEPTION_CLASS,
                "(Ljava/lang/String;J)V",
                &[
                    JValue::Object(&message),
                    JValue::Long(u32::from(*anchor_height) as jlong),
                ],
            )
        });
    }
    let error = anyhow!("{}: {}", context, e);
    if let DataApiError::Proposal(ProposalError::TransactionTooLarge { .. }) = &e {
        throw_with_suppressed_rejection(
            env,
            &error.to_string(),
            &ProposalRejection::TransactionTooLarge,
        );
    }
    error
}

/// Throws the generic `java.lang.RuntimeException(message)` that `unwrap_exc_or` would throw for
/// this failure, with the `ProposalRejectedException` for `rejection` added to it as a suppressed
/// exception (`Throwable.addSuppressed`). The exception's class, message and cause are therefore
/// those of the generic path; only `getSuppressed()` carries the typed reason. If anything here
/// fails, nothing is left pending and the generic path throws the same exception without it.
fn throw_with_suppressed_rejection(env: &mut JNIEnv, message: &str, rejection: &ProposalRejection) {
    if !has_typed_exception(rejection) {
        return;
    }
    utils::exception::throw_object(env, "java/lang/RuntimeException", |env| {
        let message = env.new_string(message)?;
        let exception = env.new_object(
            "java/lang/RuntimeException",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&message)],
        )?;
        let suppressed = new_rejection_exception(env, rejection)?;
        env.call_method(
            &exception,
            "addSuppressed",
            "(Ljava/lang/Throwable;)V",
            &[JValue::Object(&suppressed)],
        )?;
        Ok(exception)
    });
}

/// Returns the [`OvkPolicy`] selected over JNI: the account's OVK, or none at all.
fn ovk_policy_from_jni(discard_ovk: jboolean) -> OvkPolicy {
    if discard_ovk == JNI_FALSE {
        OvkPolicy::Sender
    } else {
        OvkPolicy::Discard
    }
}

/// Builds the transactions of `proposal`, loading the Sapling parameters only when the
/// proposal has a Sapling component (see [`proving::proposal_requires_sapling_proofs`]).
#[allow(clippy::too_many_arguments)]
fn create_transactions_for_proposal(
    env: &mut JNIEnv,
    db_data: &mut WalletDb<rusqlite::Connection, Network, SystemClock, SystemRng>,
    network: &Network,
    proposal: &zcash_client_backend::proposal::Proposal<
        StandardFeeRule,
        zcash_client_sqlite::ReceivedNoteId,
    >,
    usk: UnifiedSpendingKey,
    ovk_policy: OvkPolicy,
    spend_params: JString,
    output_params: JString,
) -> anyhow::Result<NonEmpty<TxId>> {
    let spending_keys = wallet::SpendingKeys::from_unified_spending_key(usk);
    let txids = if proving::proposal_requires_sapling_proofs(proposal) {
        let spend_params = path_from_jni(env, spend_params)?;
        let output_params = path_from_jni(env, output_params)?;
        let prover = LocalTxProver::new(&spend_params, &output_params);
        create_proposed_transactions::<_, _, Infallible, _, Infallible, _>(
            db_data,
            network,
            &SystemClock,
            &mut system_rng(),
            &prover,
            &prover,
            &spending_keys,
            ovk_policy,
            proposal,
            None,
        )
    } else {
        let prover = proving::NoSaplingProver;
        create_proposed_transactions::<_, _, Infallible, _, Infallible, _>(
            db_data,
            network,
            &SystemClock,
            &mut system_rng(),
            &prover,
            &prover,
            &spending_keys,
            ovk_policy,
            proposal,
            None,
        )
    };
    txids.map_err(|e| map_proposal_error(env, "Error while creating transactions", e))
}

/// Creates the transactions of the given proposal and stores them in the wallet.
///
/// `discard_ovk` selects [`OvkPolicy::Discard`] instead of [`OvkPolicy::Sender`]: the outputs
/// are then not recoverable with the account's outgoing viewing key, so nobody holding the
/// spending key can later learn their recipients. The Sapling parameter paths are read only
/// when the proposal spends or creates a Sapling note.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_createProposedTransactions<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    proposal: JByteArray<'local>,
    usk: JByteArray<'local>,
    spend_params: JString<'local>,
    output_params: JString<'local>,
    discard_ovk: jboolean,
    size_bound: JLongArray<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.createProposedTransaction").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db_for_write(system_rng(), env, network, db_data)?;
        let usk = decode_usk(env, usk)?;
        let bound = size_bound_from_jni(env, &size_bound)?;

        let proposal = Proposal::decode(utils::java_bytes_to_rust(env, &proposal)?.as_slice())
            .map_err(|e| anyhow!("Invalid proposal: {}", e))?
            .try_into_standard_proposal(&network, &db_data)?;
        let authority = spend_authority::from_jni(env, &authority)?;
        spend_authority::require_proposal_for_usk(&proposal, &usk, &authority, &db_data)?;
        check_bound_before_creating(
            env,
            "Error while creating transactions",
            &proposal,
            &network,
            &bound,
        )?;

        let txids = create_transactions_for_proposal(
            env,
            &mut db_data,
            &network,
            &proposal,
            usk,
            ovk_policy_from_jni(discard_ovk),
            spend_params,
            output_params,
        )?;

        Ok(
            utils::rust_vec_to_java(env, txids.into(), "[B", |env, txid| {
                utils::rust_bytes_to_java(env, txid.as_ref())
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns `true` if creating the transactions of the given proposal needs the Sapling
/// parameter files, which is the case only when it spends or creates a Sapling note.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposalRequiresSaplingProofs<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    proposal: JByteArray<'local>,
    network_id: jint,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposalRequiresSaplingProofs").entered();
        let network = parse_network(network_id)?;
        let db_data = wallet_db(system_rng(), env, network, db_data)?;

        let proposal = Proposal::decode(utils::java_bytes_to_rust(env, &proposal)?.as_slice())
            .map_err(|e| anyhow!("Invalid proposal: {}", e))?
            .try_into_standard_proposal(&network, &db_data)?;

        Ok(if proving::proposal_requires_sapling_proofs(&proposal) {
            JNI_TRUE
        } else {
            JNI_FALSE
        })
    });
    unwrap_exc_or(&mut env, res, JNI_TRUE)
}

/// The JVM class thrown when a proposal fails because the account cannot cover it. The
/// `(String)` constructor signature is part of the JNI contract with the Kotlin class.
const INSUFFICIENT_FUNDS_EXCEPTION_CLASS: &str =
    "cash/z/ecc/android/sdk/internal/jni/ProposalInsufficientFundsException";

/// The JVM class thrown when a proposal is rejected for a reason other than insufficient funds.
/// Its `(String)` constructor, taking one of the [`ProposalRejection::rejection_reason`]
/// categories, is part of the JNI contract with the Kotlin class.
const PROPOSAL_REJECTED_EXCEPTION_CLASS: &str =
    "cash/z/ecc/android/sdk/internal/jni/ProposalRejectedException";

/// The JVM class thrown when a proposal exceeds a count limit of the size bound its caller asked
/// for. Its `(String, String, long, long)` constructor, taking the
/// [`size_bound::SizeBoundViolation::dimension`], the pool name (or null), the count and the
/// limit, is part of the JNI contract with the Kotlin class.
const PROPOSAL_SIZE_BOUND_EXCEPTION_CLASS: &str =
    "cash/z/ecc/android/sdk/internal/jni/ProposalSizeBoundException";

/// Whether `rejection` is reported as a typed JVM exception (see [`new_rejection_exception`]).
fn has_typed_exception(rejection: &ProposalRejection) -> bool {
    matches!(
        rejection,
        ProposalRejection::InsufficientFunds { .. } | ProposalRejection::ExceedsSizeBound { .. }
    ) || rejection.rejection_reason().is_some()
}

/// Constructs the typed JVM exception for a classified proposal failure: insufficient funds as
/// `ProposalInsufficientFundsException`, an exceeded size bound as `ProposalSizeBoundException`,
/// and every other category as `ProposalRejectedException`. Must only be called when
/// [`has_typed_exception`] holds.
///
/// None of them carries the recipient or the memo: the insufficient-funds message states only
/// amounts, a size bound only the exceeded limit, and a rejection only its category.
fn new_rejection_exception<'local>(
    env: &mut JNIEnv<'local>,
    rejection: &ProposalRejection,
) -> jni::errors::Result<JObject<'local>> {
    match rejection {
        ProposalRejection::InsufficientFunds { .. } => {
            let message = env.new_string(rejection.to_string())?;
            env.new_object(
                INSUFFICIENT_FUNDS_EXCEPTION_CLASS,
                "(Ljava/lang/String;)V",
                &[JValue::Object(&message)],
            )
        }
        ProposalRejection::ExceedsSizeBound { violation, .. } => {
            let dimension = env.new_string(violation.dimension())?;
            let pool = match violation.pool() {
                Some(pool) => JObject::from(env.new_string(shielded_pool_name(pool))?),
                None => JObject::null(),
            };
            let (count, limit) = violation.count_and_limit();
            env.new_object(
                PROPOSAL_SIZE_BOUND_EXCEPTION_CLASS,
                "(Ljava/lang/String;Ljava/lang/String;JJ)V",
                &[
                    JValue::Object(&dimension),
                    JValue::Object(&pool),
                    JValue::Long(count as jlong),
                    JValue::Long(limit as jlong),
                ],
            )
        }
        _ => {
            let reason = env.new_string(rejection.rejection_reason().unwrap_or_default())?;
            env.new_object(
                PROPOSAL_REJECTED_EXCEPTION_CLASS,
                "(Ljava/lang/String;)V",
                &[JValue::Object(&reason)],
            )
        }
    }
}

/// The name a [`ShieldedPool`] crosses JNI as, matching the Kotlin `TransactionPool` constants.
fn shielded_pool_name(pool: ShieldedPool) -> &'static str {
    match pool {
        ShieldedPool::Sapling => "SAPLING",
        ShieldedPool::Orchard => "ORCHARD",
        ShieldedPool::Ironwood => "IRONWOOD",
    }
}

/// Throws the typed JVM exception for a classified proposal failure (see
/// [`new_rejection_exception`]). [`ProposalRejection::Other`] throws nothing here, so it reaches
/// the JVM as the generic `RuntimeException` `unwrap_exc_or` raises.
pub(crate) fn throw_proposal_rejection(env: &mut JNIEnv, error: &ProposalRejection) {
    if !has_typed_exception(error) {
        return;
    }
    utils::exception::throw_object(env, "typed proposal rejection", |env| {
        new_rejection_exception(env, error)
    });
}

/// Reads the size bound the Kotlin `TransactionSizeBound` sends over JNI (see
/// [`TransactionSizeBound::decode`]): a null array is consensus alone.
fn size_bound_from_jni(
    env: &mut JNIEnv,
    encoded: &JLongArray,
) -> anyhow::Result<TransactionSizeBound> {
    if encoded.is_null() {
        return TransactionSizeBound::decode(None);
    }
    let len = usize::try_from(env.get_array_length(encoded)?)?;
    let mut values = vec![0i64; len];
    env.get_long_array_region(encoded, 0, &mut values)?;
    TransactionSizeBound::decode(Some(&values))
}

/// Refuses to create the transactions (or PCZT) of a proposal that exceeds `bound`, before any
/// of them is built. The failure is thrown exactly as a proposal too large for a block is when it
/// is created: as the generic `RuntimeException` described by `context`, with the typed exception
/// attached only as a suppressed exception (see [`throw_with_suppressed_rejection`]).
///
/// Consensus alone ([`TransactionSizeBound::CONSENSUS`]) is not checked here, so creating a
/// proposal without a bound fails exactly as it always has.
fn check_bound_before_creating<P: Parameters>(
    env: &mut JNIEnv,
    context: &str,
    proposal: &zcash_client_backend::proposal::Proposal<
        StandardFeeRule,
        zcash_client_sqlite::ReceivedNoteId,
    >,
    network: &P,
    bound: &TransactionSizeBound,
) -> anyhow::Result<()> {
    if *bound == TransactionSizeBound::CONSENSUS {
        return Ok(());
    }
    size_bound::check_within(proposal, network, bound).map_err(|rejection| {
        let error = anyhow!("{}: {}", context, rejection);
        throw_with_suppressed_rejection(env, &error.to_string(), &rejection);
        error
    })
}

/// Reports a classified failure of a proposing function as the `anyhow` error it returns: a
/// [`ProposalRejection::Other`] is described in `context`, as the entry point always has, and
/// every other category is carried as the [`ProposalRejection`] itself, so that the JNI entry
/// point can throw its typed exception (see [`throw_if_proposal_rejection`]).
fn rejection_error(context: &str, rejection: ProposalRejection) -> anyhow::Error {
    match rejection {
        ProposalRejection::Other(description) => anyhow!("{}: {}", context, description),
        rejection => rejection.into(),
    }
}

/// Throws the typed JVM exception (see [`throw_proposal_rejection`]) when `error` carries a
/// classified [`ProposalRejection`]; any other error is left to the generic exception path.
fn throw_if_proposal_rejection(env: &mut JNIEnv, error: &anyhow::Error) {
    if let Some(rejection) = error.downcast_ref::<ProposalRejection>() {
        throw_proposal_rejection(env, rejection);
    }
}

/// Proposes sending the account's entire currently spendable shielded balance to `to`, with
/// the ZIP 317 fee deducted from it (see [`send_max::SendMaxRequest::spendable_to`]). A
/// classified failure is thrown as a typed exception (see [`throw_proposal_rejection`]), so callers
/// can tell it apart without matching message text.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeSendMaxTransfer<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    to: JString<'local>,
    memo: JByteArray<'local>,
    size_bound: JLongArray<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeSendMaxTransfer").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let to = utils::java_string_to_rust(env, &to)?;
        let to = to
            .parse::<ZcashAddress>()
            .map_err(|e| anyhow!("Can't parse recipient address: {}", e))?;

        let memo = utils::java_nullable_bytes_to_rust(env, &memo)?
            .as_deref()
            .map(MemoBytes::from_bytes)
            .transpose()
            .map_err(|e| anyhow!("Invalid MemoBytes: {}", e))?;

        let bound = size_bound_from_jni(env, &size_bound)?;
        let request = send_max::SendMaxRequest::spendable_to(to, memo).within(bound);
        let authority = spend_authority::from_jni(env, &authority)?;
        let proposal = send_max::propose(&mut db_data, &network, account_uuid, request, &authority)
            .inspect_err(|e| throw_proposal_rejection(env, e))?;

        Ok(utils::rust_bytes_to_java(
            env,
            Proposal::from_standard_proposal(&proposal)
                .encode_to_vec()
                .as_ref(),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Creates a partially-created (unsigned without proofs) transaction from the given proposal.
///
/// Returns the partially created transaction in its serialized format.
///
/// Do not call this multiple times in parallel, or you will generate PCZT instances that, if
/// finalized, would double-spend the same notes.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_createPcztFromProposal<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    proposal: JByteArray<'local>,
    size_bound: JLongArray<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.createPcztFromProposal").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_id = account_id_from_jni(env, account_uuid)?;
        let bound = size_bound_from_jni(env, &size_bound)?;

        let proposal = Proposal::decode(utils::java_bytes_to_rust(env, &proposal)?.as_slice())
            .map_err(|e| anyhow!("Invalid proposal: {}", e))?
            .try_into_standard_proposal(&network, &db_data)?;
        let authority = spend_authority::from_jni(env, &authority)?;
        spend_authority::require_proposal(&proposal, account_id, &authority, &db_data)?;
        check_bound_before_creating(
            env,
            "Error creating PCZT from single-step proposal",
            &proposal,
            &network,
            &bound,
        )?;

        if proposal.steps().len() == 1 {
            let pczt = create_pczt_from_proposal::<_, _, Infallible, _, Infallible, _>(
                &mut db_data,
                &network,
                &SystemClock,
                &mut system_rng(),
                account_id,
                OvkPolicy::Sender,
                &proposal,
                None,
                BundlePadding::DEFAULT,
            )
            .map_err(|e| {
                map_proposal_error(env, "Error creating PCZT from single-step proposal", e)
            })?;

            Ok(utils::rust_bytes_to_java(
                env,
                &pczt
                    .serialize()
                    .map_err(|e| anyhow!("PCZT encoding error: {:?}", e))?,
            )?
            .into_raw())
        } else {
            Err(anyhow!(
                "Multi-step proposals are not yet supported for PCZT generation."
            ))
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Redacts information from the given PCZT that is unnecessary for the Signer role.
///
/// Returns the updated PCZT in its serialized format.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_redactPcztForSignerRole<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    pczt: JByteArray<'local>,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.redactPcztForSignerRole").entered();

        let pczt = parse_pczt(env, pczt)?;

        // Keystone's ordinary send flow signs the full (non-compacted) signer
        // view: deployed firmware predates the compact view and, for v5
        // transactions, the v2 PCZT encoding (which `Pczt::serialize` only
        // selects when the content requires it). Do not switch this to
        // `SignerView::Compact` without confirming the target signer supports
        // it — the compact view caused missing-signature failures at
        // extraction in zcash-swift-wallet-sdk#1863, which this mirrors.
        let pczt_with_proofs = redact_pczt_for_signer(&pczt, SignerView::Full);

        Ok(utils::rust_bytes_to_java(
            env,
            &pczt_with_proofs
                .serialize()
                .map_err(|e| anyhow!("PCZT encoding error: {:?}", e))?,
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns `true` if this PCZT requires Sapling proofs (and thus the caller needs to have
/// downloaded them).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_requiresSaplingProofs<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    pczt: JByteArray<'local>,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.pcztRequiresSaplingProofs").entered();

        let pczt = parse_pczt(env, pczt)?;

        let prover = Prover::new(pczt);

        Ok(if prover.requires_sapling_proofs() {
            JNI_TRUE
        } else {
            JNI_FALSE
        })
    });
    unwrap_exc_or(&mut env, res, JNI_TRUE)
}

/// Adds proofs to the given PCZT.
///
/// Returns the updated PCZT in its serialized format.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_addProofsToPczt<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    pczt: JByteArray<'local>,
    spend_params: JString<'local>,
    output_params: JString<'local>,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.addProofsToPczt").entered();

        let pczt = parse_pczt(env, pczt)?;

        // The Orchard-family circuit versions are fixed by the consensus branch under
        // which the transaction will be mined; derive them from the branch id carried by
        // the PCZT, per value pool.
        //
        // `BundleVersion::circuit_version` is documented as many-to-one, deriving only
        // from the `ProtocolVersion`, so under NU6.3 the Orchard and Ironwood pools share
        // the post-NU6.3 circuit. Each proof still derives its circuit from its own pool:
        // `bundle_version_for_branch(_, ValuePool::Ironwood)` is `None` before NU6.3, but
        // an Ironwood proof is only required post-NU6.3, so the per-pool lookup is total
        // on the branches that can actually require that proof.
        let consensus_branch_id = BranchId::try_from(*pczt.global().consensus_branch_id()).ok();
        let circuit_version_for = |pool: orchard::ValuePool| {
            consensus_branch_id
                .and_then(|branch_id| bundle_version_for_branch(branch_id, pool))
                .map(|bundle_version| bundle_version.circuit_version())
        };

        let mut prover = Prover::new(pczt);

        if prover.requires_orchard_proof() {
            let circuit_version = circuit_version_for(orchard::ValuePool::Orchard).ok_or_else(|| {
                anyhow!("PCZT requires an Orchard proof but its consensus branch does not support Orchard")
            })?;
            // `cached_orchard_proving_key` is a process-wide cache keyed on the circuit
            // version: building a proving key is expensive, and this entry point runs on
            // every ordinary shielded send, not only on migrations.
            prover = prover
                .create_orchard_proof(system_rng(), cached_orchard_proving_key(circuit_version))
                .map_err(|e| anyhow!("Failed to create Orchard proof for PCZT: {:?}", e))?;
        }
        assert!(!prover.requires_orchard_proof());

        if prover.requires_ironwood_proof() {
            let circuit_version = circuit_version_for(orchard::ValuePool::Ironwood).ok_or_else(|| {
                anyhow!("PCZT requires an Ironwood proof but its consensus branch does not support Ironwood")
            })?;
            prover = prover
                .create_ironwood_proof(system_rng(), cached_orchard_proving_key(circuit_version))
                .map_err(|e| anyhow!("Failed to create Ironwood proof for PCZT: {:?}", e))?;
        }
        assert!(!prover.requires_ironwood_proof());

        if prover.requires_sapling_proofs() {
            let spend_params = path_from_jni(env, spend_params)?;
            let output_params = path_from_jni(env, output_params)?;
            let local_prover = LocalTxProver::new(&spend_params, &output_params);

            prover = prover
                .create_sapling_proofs(system_rng(), &local_prover, &local_prover)
                .map_err(|e| anyhow!("Failed to create Sapling proofs for PCZT: {:?}", e))?;
        }
        assert!(!prover.requires_sapling_proofs());

        let pczt_with_proofs = prover.finish();

        Ok(utils::rust_bytes_to_java(
            env,
            &pczt_with_proofs
                .serialize()
                .map_err(|e| anyhow!("PCZT encoding error: {:?}", e))?,
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Takes a PCZT that has been separately proven and signed, finalizes it, and stores it
/// in the wallet.
///
/// Returns the txid of the completed transaction.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_extractAndStoreTxFromPczt<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    pczt_with_proofs: JByteArray<'local>,
    pczt_with_signatures: JByteArray<'local>,
    spend_params: JString<'local>,
    output_params: JString<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.extractAndStoreTxFromPczt").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db_for_write(system_rng(), env, network, db_data)?;

        let pczt_with_proofs = parse_pczt(env, pczt_with_proofs)
            .map_err(|e| anyhow!("Invalid PCZT-with-proofs: {:?}", e))?;

        let pczt_with_signatures = parse_pczt(env, pczt_with_signatures)
            .map_err(|e| anyhow!("Invalid PCZT-with-signatures: {:?}", e))?;

        let spend_params = path_from_jni(env, spend_params)?;
        let output_params = path_from_jni(env, output_params)?;
        let prover = LocalTxProver::new(&spend_params, &output_params);
        let (spend_vk, output_vk) = prover.verifying_keys();

        let pczt = Combiner::new(vec![pczt_with_proofs, pczt_with_signatures])
            .combine()
            .map_err(|e| anyhow!("Failed to combine PCZTs: {:?}", e))?;

        let txid = extract_and_store_transaction_from_pczt::<_, ()>(
            &mut db_data,
            &SystemClock,
            &mut system_rng(),
            pczt,
            Some((&spend_vk, &output_vk)),
            Some(&orchard::circuit::VerifyingKey::build(
                orchard::circuit::OrchardCircuitVersion::PostNu6_3,
            )),
        )
        .map_err(|e| anyhow!("Failed to extract transaction from PCZT: {:?}", e))?;

        Ok(utils::rust_bytes_to_java(env, txid.as_ref())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_branchIdForHeight<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    height: jlong,
    network_id: jint,
) -> jlong {
    let res = panic::catch_unwind(|| {
        let _span = tracing::info_span!("RustBackend.branchIdForHeight").entered();
        let network = parse_network(network_id)?;
        let height = BlockHeight::try_from(height)
            .map_err(|_| anyhow!("Invalid block height: {}", height))?;
        let branch: BranchId = BranchId::for_height(&network, height);
        let branch_id: u32 = u32::from(branch);
        debug!(
            "For height {} found consensus branch {:?} with id {}",
            height, branch, branch_id
        );
        Ok(branch_id.into())
    });
    unwrap_exc_or(&mut env, res, -1)
}

//
// Derivation tool
//

/// Derives and returns a unified spending key from the given seed for the given account ID.
///
/// Returns the newly created [ZIP 316] account identifier, along with the binary encoding
/// of the [`UnifiedSpendingKey`] for the newly created account. The caller should store
/// the returned spending key in a secure fashion.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveSpendingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustDerivationTool.deriveSpendingKey").entered();
        let network = parse_network(network_id)?;
        let seed = secret_from_jni(env, seed)?;
        let account = zip32_account_index_from_jlong(account_index)?;

        let usk = UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), account)
            .map_err(|e| anyhow!("error generating unified spending key from seed: {:?}", e))?;

        let encoded = usk.to_bytes(Era::Orchard);
        Ok(utils::rust_bytes_to_java(env, encoded.expose_secret())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedFullViewingKeysFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    accounts: jint,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustDerivationTool.deriveUnifiedFullViewingKeysFromSeed")
            .entered();
        let network = parse_network(network_id)?;
        let seed = secret_from_jni(env, seed)?;
        let accounts = if accounts > 0 {
            accounts as u32
        } else {
            return Err(anyhow!("accounts argument must be greater than zero"));
        };

        let ufvks: Vec<_> = (0..accounts)
            .map(|account| {
                let account_id = zip32::AccountId::try_from(account)
                    .map_err(|_| anyhow!("Invalid account ID"))?;
                UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), account_id)
                    .map_err(|e| {
                        anyhow!("error generating unified spending key from seed: {:?}", e)
                    })
                    .and_then(|usk| encode_ufvk(&usk.to_unified_full_viewing_key(), &network))
            })
            .collect::<Result<_, _>>()?;

        Ok(
            utils::rust_vec_to_java(env, ufvks, "java/lang/String", |env, ufvk| {
                env.new_string(ufvk)
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedAddressFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jstring {
    let res = panic::catch_unwind(|| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveUnifiedAddressFromSeed").entered();
        let network = parse_network(network_id)?;
        let seed = secret_from_jni(&env, seed)?;
        let account_id = zip32_account_index_from_jlong(account_index)?;

        let ufvk = UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), account_id)
            .map_err(|e| anyhow!("error generating unified spending key from seed: {:?}", e))
            .map(|usk| usk.to_unified_full_viewing_key())?;

        let (ua, _) = ufvk
            .find_address(
                DiversifierIndex::new(),
                UnifiedAddressRequest::AllAvailableKeys,
            )
            .expect("At least one Unified Address should be derivable");
        let address_str = ua.encode(&network);
        let output = env
            .new_string(address_str)
            .expect("Couldn't create Java string!");
        Ok(output.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedAddressFromViewingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ufvk_string: JString<'local>,
    network_id: jint,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveUnifiedAddressFromViewingKey").entered();
        let network = parse_network(network_id)?;
        let ufvk = parse_ufvk(env, ufvk_string, &network)?;

        // Derive the default Unified Address (containing the default Sapling payment
        // address that older SDKs used).
        let (ua, _) = ufvk.default_address(UnifiedAddressRequest::AllAvailableKeys)?;
        let address_str = ua.encode(&network);
        let output = env
            .new_string(address_str)
            .expect("Couldn't create Java string!");
        Ok(output.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

bitflags! {
    /// A set of bitflags describing the components of a unified full viewing key, as returned by
    /// `RustDerivationTool.describeUnifiedFullViewingKeyFromString`. The bit values are part of
    /// the JNI contract and must match `JniConstants.kt`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct UfvkComponentFlags: u32 {
        /// The key has a transparent P2PKH component.
        const P2PKH = 0b00000001;
        /// The key has a transparent P2SH viewing key item.
        const P2SH = 0b00000010;
        /// The key has a Sapling component.
        const SAPLING = 0b00000100;
        /// The key has an Orchard component.
        const ORCHARD = 0b00001000;
        /// The key has at least one data item of a typecode this library does not recognize.
        const UNKNOWN = 0b00010000;
    }
}

/// The value `describe_ufvk` returns when its input is not a valid UFVK for the network.
const UFVK_DESCRIPTION_INVALID: jint = -1;

/// Describes the components of the given UFVK encoding, as a bitmask of [`UfvkComponentFlags`],
/// or returns [`UFVK_DESCRIPTION_INVALID`] if the encoding is not a valid UFVK for `network`.
///
/// Leading and trailing whitespace is ignored, exactly as [`decode_ufvk`] ignores it, so a key
/// this reports as valid is one the calls that take a UFVK accept. The encoding is never logged
/// or included in an error: a decoding failure is reported only through the return value.
fn describe_ufvk(network: &Network, encoding: &str) -> jint {
    // The same steps as `UnifiedFullViewingKey::decode`, which `decode_ufvk` calls, taken one by
    // one so that the container decoded here also yields the unknown items, which
    // `UnifiedFullViewingKey` does not expose.
    let Ok((network_type, _, container)) = unified::Ufvk::decode(encoding.trim()) else {
        return UFVK_DESCRIPTION_INVALID;
    };
    if network_type != network.network_type() {
        return UFVK_DESCRIPTION_INVALID;
    }
    let Ok(ufvk) = UnifiedFullViewingKey::parse(&container) else {
        return UFVK_DESCRIPTION_INVALID;
    };

    let mut flags = UfvkComponentFlags::empty();
    flags.set(UfvkComponentFlags::P2PKH, ufvk.p2pkh().is_some());
    flags.set(UfvkComponentFlags::P2SH, ufvk.p2sh().is_some());
    flags.set(UfvkComponentFlags::SAPLING, ufvk.has_sapling());
    flags.set(UfvkComponentFlags::ORCHARD, ufvk.has_orchard());
    flags.set(
        UfvkComponentFlags::UNKNOWN,
        container
            .items_as_parsed()
            .iter()
            .any(|item| matches!(item, unified::Uitem::Data(unified::Fvk::Unknown { .. }))),
    );

    flags.bits() as jint
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_describeUnifiedFullViewingKeyFromString<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    ufvk_string: JString<'local>,
    network_id: jint,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustDerivationTool.describeUnifiedFullViewingKeyFromString")
                .entered();
        let network = parse_network(network_id)?;
        let ufvk_string = utils::java_string_to_rust(env, &ufvk_string)?;
        Ok(describe_ufvk(&network, &ufvk_string))
    });
    unwrap_exc_or(&mut env, res, UFVK_DESCRIPTION_INVALID)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveUnifiedFullViewingKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    usk: JByteArray<'local>,
    network_id: jint,
) -> jstring {
    let res = panic::catch_unwind(|| {
        let _span = tracing::info_span!("RustDerivationTool.deriveUnifiedFullViewingKey").entered();
        let usk = decode_usk(&env, usk)?;
        let network = parse_network(network_id)?;

        let ufvk = usk.to_unified_full_viewing_key();

        let output = env
            .new_string(encode_ufvk(&ufvk, &network)?)
            .expect("Couldn't create Java string!");

        Ok(output.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_metadata_key<'a>(
    env: &mut JNIEnv<'a>,
    key: zip32::registered::SecretKey,
) -> anyhow::Result<JObject<'a>> {
    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniMetadataKey",
        "([B[B)V",
        &[
            (&env.byte_array_from_slice(key.data())?).into(),
            (&env.byte_array_from_slice(key.chain_code().as_bytes())?).into(),
        ],
    )?)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveAccountMetadataKeyFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveAccountMetadataKeyFromSeed").entered();
        let network = parse_network(network_id)?;
        let seed = secret_from_jni(env, seed)?;
        let account = zip32_account_index_from_jlong(account_index)?;

        let key = zip32::registered::SecretKey::from_subpath(
            b"MetadataKeys",
            seed.expose_secret(),
            // TODO: Change this to whatever ZIP number is assigned to the metadata key ZIP draft.
            325,
            &[
                PathElement::new(ChildIndex::hardened(network.coin_type()), &[]),
                PathElement::new(ChildIndex::hardened(account.into()), &[]),
            ],
        )?;

        Ok(encode_metadata_key(env, key)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_derivePrivateUseMetadataKey<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    account_metadata_key_sk: JByteArray<'local>,
    account_metadata_key_c: JByteArray<'local>,
    ufvk_string: JString<'local>,
    private_use_subject: JByteArray<'local>,
    network_id: jint,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustDerivationTool.derivePrivateUseMetadataKey").entered();
        let account_metadata_key_sk = secret_from_jni(env, account_metadata_key_sk)?;
        let account_metadata_key_c = secret_from_jni(env, account_metadata_key_c)?;
        let ufvk_string = utils::java_nullable_string_to_rust(env, &ufvk_string)?;
        let private_use_subject = utils::java_bytes_to_rust(env, &private_use_subject)?;
        let network = parse_network(network_id)?;

        let account_metadata_key = {
            let sk = account_metadata_key_sk
                .expose_secret()
                .as_slice()
                .try_into()
                .map_err(|_| anyhow!("Incorrect length for account_metadata_key_sk"))?;

            let chain_code = ChainCode::new(
                account_metadata_key_c
                    .expose_secret()
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow!("Incorrect length for account_metadata_key_c"))?,
            );

            zip32::registered::SecretKey::from_parts(sk, chain_code)
        };

        let private_use_keys = match ufvk_string {
            // For the inherent subtree, there is only ever one key.
            None => vec![
                account_metadata_key
                    .derive_child_with_tag(ChildIndex::hardened(0), &[])
                    .derive_child_with_tag(ChildIndex::PRIVATE_USE, &private_use_subject),
            ],
            // For the external subtree, we derive keys from the UFVK's items.
            Some(ufvk_string) => {
                let (net, _, ufvk) =
                    unified::Ufvk::decode(&ufvk_string).map_err(|e| anyhow!("{e}"))?;
                let expected_net = network.network_type();
                if net != expected_net {
                    return Err(anyhow!(
                        "UFVK is for network {:?} but we expected {:?}",
                        net,
                        expected_net,
                    ));
                }

                // Any metadata should always be associated with the key derived from the
                // most preferred FVK item. However, we don't know which FVK items the
                // UFVK contained the last time we were asked to derive keys. So we derive
                // every key and return them to the caller in preference order. If the
                // caller finds data associated with an older FVK item, they will migrate
                // it to the first key we return.
                ufvk.items()
                    .into_iter()
                    .map(|fvk_item| {
                        account_metadata_key
                            .derive_child_with_tag(ChildIndex::hardened(1), &[])
                            .derive_child_with_tag(
                                ChildIndex::hardened(0),
                                &fvk_item.typed_encoding(),
                            )
                            .derive_child_with_tag(ChildIndex::PRIVATE_USE, &private_use_subject)
                    })
                    .collect()
            }
        };

        Ok(
            utils::rust_vec_to_java(env, private_use_keys, "[B", |env, key| {
                utils::rust_bytes_to_java(env, key.data())
            })?
            .into_raw(),
        )
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveArbitraryWalletKeyFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    context_string: JByteArray<'local>,
    seed: JByteArray<'local>,
) -> jbyteArray {
    let res = panic::catch_unwind(|| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveArbitraryWalletKeyFromSeed").entered();
        let context_string = utils::java_bytes_to_rust(&env, &context_string)?;
        let seed = secret_from_jni(&env, seed)?;

        let key =
            zip32::arbitrary::SecretKey::from_path(&context_string, seed.expose_secret(), &[]);

        Ok(utils::rust_bytes_to_java(&env, key.data())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustDerivationTool_deriveArbitraryAccountKeyFromSeed<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    context_string: JByteArray<'local>,
    seed: JByteArray<'local>,
    account_index: jlong,
    network_id: jint,
) -> jbyteArray {
    let res = panic::catch_unwind(|| {
        let _span =
            tracing::info_span!("RustDerivationTool.deriveArbitraryAccountKeyFromSeed").entered();
        let network = parse_network(network_id)?;
        let context_string = utils::java_bytes_to_rust(&env, &context_string)?;
        let seed = secret_from_jni(&env, seed)?;
        let account = zip32_account_index_from_jlong(account_index)?;

        let key = zip32::arbitrary::SecretKey::from_path(
            &context_string,
            seed.expose_secret(),
            &[
                ChildIndex::hardened(32),
                ChildIndex::hardened(network.coin_type()),
                ChildIndex::hardened(account.into()),
            ],
        );

        Ok(utils::rust_bytes_to_java(&env, key.data())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

//
// Tor support
//

/// Creates a Tor runtime
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_createTorRuntime<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_dir: JString<'local>,
    client_trace_prefix: JString<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let tor_dir = path_from_jni(env, tor_dir)?;
        let client_trace_prefix =
            crate::ohttp::gated_trace_prefix(if client_trace_prefix.is_null() {
                None
            } else {
                Some(env.get_string(&client_trace_prefix)?.to_str()?.to_string())
            });

        #[cfg(feature = "slipstream")]
        slipstream_core::ohttp::set_default_client_trace_prefix(client_trace_prefix.clone());
        let tor = crate::tor::TorRuntime::create(&tor_dir, client_trace_prefix)?;

        Ok(Box::into_raw(Box::new(tor)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Frees a Tor runtime.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_freeTorRuntime<'local>(
    _: JNIEnv<'local>,
    _: JClass<'local>,
    ptr: jlong,
) {
    let ptr = std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(ptr as usize);
    if !ptr.is_null() {
        let s = unsafe { Box::from_raw(ptr) };
        drop(s);
    }
}

/// Raises the typed Kotlin exception matching `e` (`TorHttpTimeoutException` /
/// `TorHttpTransportException`) and returns the `anyhow` error for the generic path. As with
/// `map_proposal_error`, the typed throw wins when it succeeds and the generic
/// `RuntimeException` remains the fallback when it does not (or for non-retryable failures).
fn throw_tor_http_error(env: &mut JNIEnv, e: crate::tor_http::TorHttpError) -> anyhow::Error {
    if let Some(class) = e.exception_class() {
        let message = e.message().to_owned();
        utils::exception::throw_object(env, class, |env| {
            let message = env.new_string(&message)?;
            env.new_object(class, "(Ljava/lang/String;)V", &[JValue::Object(&message)])
        });
    }
    e.into_anyhow()
}

/// Returns a new isolated `TorClient` handle.
///
/// The two `TorClient`s will share internal state and configuration, but their streams
/// will never share circuits with one another.
///
/// Use this method when you want separate parts of your program to each have a
/// `TorClient` handle, but where you don't want their activities to be linkable to one
/// another over the Tor network.
///
/// Calling this method is usually preferable to creating a completely separate
/// `TorClient` instance, since it can share its internals with the existing `TorClient`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_isolatedClient<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
) -> jlong {
    let res = panic::catch_unwind(|| {
        let tor_runtime =
            ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let isolated_client = tor_runtime.isolated_client();

        Ok(Box::into_raw(Box::new(isolated_client)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Changes the client's current dormant mode, putting background tasks to sleep or waking
/// them up as appropriate.
///
/// This can be used to conserve CPU usage if you aren’t planning on using the client for
/// a while, especially on mobile platforms.
///
/// The `mode` argument specifies what level of sleep to put a Tor client into:
/// - 0: Normal - The client functions as normal, and background tasks run periodically.
/// - 1: Soft - Background tasks are suspended, conserving CPU usage. Attempts to use the
///   client will wake it back up again.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_setDormant<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    mode: jint,
) {
    let res = panic::catch_unwind(|| {
        let tor_runtime =
            ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;
        let mode = parse_tor_dormant_mode(mode)?;

        tor_runtime.set_dormant(mode);

        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

const JNI_HTTP_HEADER: &str = "cash/z/ecc/android/sdk/internal/model/JniHttpHeader";

/// Reads an HTTP response body into memory, counting bytes as frames arrive.
///
/// Returns `Ok(None)` as soon as the body exceeds `max_bytes`, without reading the rest, so a
/// hostile relay or server cannot make the device buffer an unbounded response.
async fn collect_body_limited<B, E>(mut body: B, max_bytes: usize) -> Result<Option<Bytes>, E>
where
    B: BodyExt<Data = Bytes, Error = E> + Unpin,
{
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame?;
        if let Some(data) = frame.data_ref() {
            if data.len() > max_bytes - out.len() {
                return Ok(None);
            }
            out.extend_from_slice(data);
        }
    }
    Ok(Some(Bytes::from(out)))
}

/// Fails the call when [`collect_body_limited`] stopped at the caller-supplied size limit.
fn within_response_limit_custom(
    response: http::Response<Option<Bytes>>,
    max_bytes: usize,
) -> anyhow::Result<http::Response<Bytes>> {
    let (parts, body) = response.into_parts();
    let body = body.ok_or_else(|| anyhow!("Tor HTTP response body exceeds {max_bytes} bytes"))?;
    Ok(http::Response::from_parts(parts, body))
}

fn encode_http_header<'a>(
    env: &mut JNIEnv<'a>,
    name: &http::HeaderName,
    value: &str,
) -> jni::errors::Result<JObject<'a>> {
    let name = JObject::from(env.new_string(name.as_str())?);
    let value = JObject::from(env.new_string(value)?);

    env.new_object(
        JNI_HTTP_HEADER,
        "(Ljava/lang/String;Ljava/lang/String;)V",
        &[(&name).into(), (&value).into()],
    )
}

fn encode_http_headers<'a>(
    env: &mut JNIEnv<'a>,
    headers: &http::HeaderMap,
) -> anyhow::Result<JObjectArray<'a>> {
    let headers = headers
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .map_err(|e| anyhow!(e))
                .map(|value| (name, value))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(utils::rust_vec_to_java(
        env,
        headers,
        JNI_HTTP_HEADER,
        |env, (name, value)| encode_http_header(env, name, value),
    )?)
}

fn encode_http_response_bytes<'a>(
    env: &mut JNIEnv<'a>,
    response: http::Response<Bytes>,
) -> anyhow::Result<JObject<'a>> {
    let (parts, body) = response.into_parts();

    let version = JObject::from(env.new_string(format!("{:?}", parts.version))?);

    let headers = encode_http_headers(env, &parts.headers)?;

    Ok(env.new_object(
        "cash/z/ecc/android/sdk/internal/model/JniHttpResponseBytes",
        format!("(ILjava/lang/String;[L{};[B)V", JNI_HTTP_HEADER),
        &[
            JValue::Int(parts.status.as_u16().into()),
            (&version).into(),
            (&headers).into(),
            (&env.byte_array_from_slice(&body)?).into(),
        ],
    )?)
}

/// Makes an HTTP GET request over Tor.
///
/// `retry_limit` is the maximum number of times that a failed request should be retried.
/// You can disable retries by setting this to 0.
///
/// `max_response_bytes` is the maximum body size the caller will accept, enforced while reading
/// the stream. The call fails with "Tor HTTP response body exceeds <limit> bytes" if the body
/// is larger than this limit.
///
/// `timeout_ms` is an overall deadline for the whole call, retries included; `<= 0` means no
/// caller-supplied deadline (the client's own per-phase timeouts still apply). On expiry a
/// `TorHttpTimeoutException` is thrown; network/transport failures throw
/// `TorHttpTransportException`; anything else throws a plain `RuntimeException`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpGet<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    url: JString<'local>,
    headers: JObjectArray<'local>,
    retry_limit: jint,
    max_response_bytes: jint,
    timeout_ms: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let url = utils::java_string_to_rust(env, &url)?
            .try_into()
            .map_err(|e| anyhow!("Invalid URL: {e}"))?;
        let headers = parse_http_headers(env, headers)?;
        let retry_limit =
            u8::try_from(retry_limit).map_err(|e| anyhow!("retryLimit is too large: {e}"))?;
        let max_response_bytes = usize::try_from(max_response_bytes)
            .map_err(|e| anyhow!("maxResponseBytes is negative: {e}"))?;

        let runtime = tor_runtime.runtime();
        let response = runtime
            .block_on(crate::tor_http::with_deadline(
                runtime,
                timeout_ms,
                tor_runtime.client().http_get(
                    url,
                    |builder| {
                        headers
                            .iter()
                            .fold(builder, |builder, (key, value)| builder.header(key, value))
                    },
                    |body| async {
                        Ok(collect_body_limited(body, max_response_bytes)
                            .await
                            .map_err(HttpError::from)?)
                    },
                    retry_limit,
                    |res| {
                        res.is_err()
                            .then_some(zcash_client_backend::tor::http::Retry::Same)
                    },
                ),
            ))
            .map_err(|e| throw_tor_http_error(env, e))?;
        let response = within_response_limit_custom(response, max_response_bytes)?;

        Ok(encode_http_response_bytes(env, response)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Makes an HTTP POST request over Tor.
///
/// `retry_limit` is the maximum number of times that a failed request should be retried.
/// You can disable retries by setting this to 0.
///
/// `max_response_bytes` is the maximum body size the caller will accept, enforced while reading
/// the stream. The call fails with "Tor HTTP response body exceeds <limit> bytes" if the body
/// is larger than this limit.
///
/// `timeout_ms` is an overall deadline for the whole call, retries included; `<= 0` means no
/// caller-supplied deadline (the client's own per-phase timeouts still apply). On expiry a
/// `TorHttpTimeoutException` is thrown; network/transport failures throw
/// `TorHttpTransportException`; anything else throws a plain `RuntimeException`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpPost<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    url: JString<'local>,
    headers: JObjectArray<'local>,
    body: JByteArray<'local>,
    retry_limit: jint,
    max_response_bytes: jint,
    timeout_ms: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let url = utils::java_string_to_rust(env, &url)?
            .try_into()
            .map_err(|e| anyhow!("Invalid URL: {e}"))?;
        let headers = parse_http_headers(env, headers)?;
        let body = utils::java_bytes_to_rust(env, &body)?;
        let retry_limit =
            u8::try_from(retry_limit).map_err(|e| anyhow!("retryLimit is too large: {e}"))?;
        let max_response_bytes = usize::try_from(max_response_bytes)
            .map_err(|e| anyhow!("maxResponseBytes is negative: {e}"))?;

        let runtime = tor_runtime.runtime();
        let response = runtime
            .block_on(crate::tor_http::with_deadline(
                runtime,
                timeout_ms,
                tor_runtime.client().http_post(
                    url,
                    |builder| {
                        headers
                            .iter()
                            .fold(builder, |builder, (key, value)| builder.header(key, value))
                    },
                    http_body_util::Full::new(io::Cursor::new(body)),
                    |body| async {
                        Ok(collect_body_limited(body, max_response_bytes)
                            .await
                            .map_err(HttpError::from)?)
                    },
                    retry_limit,
                    |res| {
                        res.is_err()
                            .then_some(zcash_client_backend::tor::http::Retry::Same)
                    },
                ),
            ))
            .map_err(|e| throw_tor_http_error(env, e))?;
        let response = within_response_limit_custom(response, max_response_bytes)?;

        Ok(encode_http_response_bytes(env, response)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// A new cancel signal for `httpPostStream`: set with `httpCancelSignalSet` (from any thread),
/// freed with `httpCancelSignalFree` once the exchange is over.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpCancelSignalNew<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |_| {
        let signal = crate::tor_http::CancelSignal::default();
        Ok(std::sync::Arc::into_raw(signal).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, 0)
}

/// The signal behind a handle of `httpCancelSignalNew`, as a new reference.
///
/// # Safety
///
/// `handle` must be a handle of `httpCancelSignalNew` that `httpCancelSignalFree` has not freed.
unsafe fn cancel_signal(handle: jlong) -> anyhow::Result<crate::tor_http::CancelSignal> {
    let ptr = ptr::with_exposed_provenance::<std::sync::atomic::AtomicBool>(handle as usize);
    if ptr.is_null() {
        return Err(anyhow!("The cancel signal is freed"));
    }
    // SAFETY: by the contract above, `ptr` came from `Arc::into_raw` and its count is live.
    unsafe {
        std::sync::Arc::increment_strong_count(ptr);
        Ok(std::sync::Arc::from_raw(ptr))
    }
}

/// Sets a cancel signal: the exchange that uses it fails within 100 ms, whether it is waiting
/// for the response head or reading the body.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpCancelSignalSet<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    signal: jlong,
) {
    let res = catch_unwind(&mut env, |_| {
        // SAFETY: the Kotlin wrapper frees the signal only after its last use.
        unsafe { cancel_signal(signal) }?.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

/// Frees a cancel signal (a body that shares it keeps its own reference). 0 is a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpCancelSignalFree<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    signal: jlong,
) {
    let res = catch_unwind(&mut env, |_| {
        let ptr = ptr::with_exposed_provenance::<std::sync::atomic::AtomicBool>(signal as usize);
        if !ptr.is_null() {
            // SAFETY: the Kotlin wrapper frees each signal once, after its last use.
            drop(unsafe { std::sync::Arc::from_raw(ptr) });
        }
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

/// Makes an HTTP POST request over Tor and returns as soon as the response head has arrived:
/// `JniHttpStreamResponse(status, headers, body)`, where `body` is the handle of a
/// `TorHttpBody` that the JVM reads with `httpBodyRead` as it arrives and frees with
/// `httpBodyFree`.
///
/// `timeout_ms` is an overall deadline for the whole exchange, the body reads included; setting
/// `cancel` (a handle of `httpCancelSignalNew`) ends it at any point, the wait for the head
/// included. The exceptions are those of `httpPost`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpPostStream<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    url: JString<'local>,
    headers: JObjectArray<'local>,
    body: JByteArray<'local>,
    retry_limit: jint,
    timeout_ms: jlong,
    cancel: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let started = std::time::Instant::now();
        // SAFETY: the Kotlin wrapper frees the signal only after this call has returned.
        let cancel = unsafe { cancel_signal(cancel) }?;
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let url = utils::java_string_to_rust(env, &url)?
            .try_into()
            .map_err(|e| anyhow!("Invalid URL: {e}"))?;
        let headers = parse_http_headers(env, headers)?;
        let body = utils::java_bytes_to_rust(env, &body)?;
        let retry_limit =
            u8::try_from(retry_limit).map_err(|e| anyhow!("retryLimit is too large: {e}"))?;

        let runtime = tor_runtime.runtime();
        let response = crate::tor_http::block_on_unless_cancelled(
            runtime,
            &cancel,
            crate::tor_http::with_deadline(
                runtime,
                timeout_ms,
                tor_runtime.client().http_post(
                    url,
                    |builder| {
                        headers
                            .iter()
                            .fold(builder, |builder, (key, value)| builder.header(key, value))
                    },
                    http_body_util::Full::new(io::Cursor::new(body)),
                    |body| async move {
                        Ok::<_, zcash_client_backend::tor::Error>(crate::tor_http::boxed_body(body))
                    },
                    retry_limit,
                    |res| {
                        res.is_err()
                            .then_some(zcash_client_backend::tor::http::Retry::Same)
                    },
                ),
            ),
        )
        .map_err(|e| throw_tor_http_error(env, e))?;
        let (parts, body) = response.into_parts();
        let headers = encode_http_headers(env, &parts.headers)?;
        let body =
            crate::tor_http::TorHttpBody::new(runtime.clone(), body, cancel, timeout_ms, started);
        let handle = Box::into_raw(Box::new(body)).expose_provenance() as jlong;
        match env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniHttpStreamResponse",
            format!("(I[L{};J)V", JNI_HTTP_HEADER),
            &[
                JValue::Int(parts.status.as_u16().into()),
                (&headers).into(),
                JValue::Long(handle),
            ],
        ) {
            Ok(object) => Ok(object.into_raw()),
            Err(e) => {
                // SAFETY: `handle` was created above and has not left this function.
                drop(unsafe { take_tor_http_body(handle) });
                Err(e.into())
            }
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Reclaims the body behind a handle of `httpPostStream`, or `None` for 0.
///
/// # Safety
///
/// `handle` must be 0 or a live handle of `httpPostStream`, used by no other call at the same
/// time and not used again.
unsafe fn take_tor_http_body(handle: jlong) -> Option<Box<crate::tor_http::TorHttpBody>> {
    let ptr = ptr::with_exposed_provenance_mut::<crate::tor_http::TorHttpBody>(handle as usize);
    // SAFETY: by the contract above, `ptr` is null or came from `Box::into_raw` and is
    // reclaimed once.
    (!ptr.is_null()).then(|| unsafe { Box::from_raw(ptr) })
}

/// The body behind a live handle of `httpPostStream`.
///
/// # Safety
///
/// `handle` must be a handle of `httpPostStream` that `httpBodyFree` has not freed and will not
/// free during the borrow.
unsafe fn tor_http_body<'a>(handle: jlong) -> anyhow::Result<&'a crate::tor_http::TorHttpBody> {
    let ptr = ptr::with_exposed_provenance::<crate::tor_http::TorHttpBody>(handle as usize);
    // SAFETY: by the contract above.
    unsafe { ptr.as_ref() }.ok_or_else(|| anyhow!("The response body is closed"))
}

/// The next bytes of a response body over Tor, or null once it has ended. Fails like
/// `httpPost` (`TorHttpTimeoutException` past the request's deadline, `TorHttpTransportException`
/// on a broken connection or once the exchange's cancel signal is set).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpBodyRead<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    body: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        // SAFETY: the Kotlin wrapper frees the handle only after its last read.
        let body = unsafe { tor_http_body(body) }?;
        match body.read().map_err(|e| throw_tor_http_error(env, e))? {
            Some(bytes) => Ok(env.byte_array_from_slice(&bytes)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Frees a response body of `httpPostStream` (read to its end or not). 0 is a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_httpBodyFree<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    body: jlong,
) {
    let res = catch_unwind(&mut env, |_| {
        // SAFETY: the Kotlin wrapper frees each handle once, after its last read.
        drop(unsafe { take_tor_http_body(body) });
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

/// Fetches the current ZEC-USD exchange rate over Tor.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_getExchangeRateUsd<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            std::ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let exchanges = cryptex::Exchanges::builder(cryptex::exchanges::Gemini::unauthenticated())
            .with(cryptex::exchanges::Binance::unauthenticated())
            .with(cryptex::exchanges::Coinbase::unauthenticated())
            .with(cryptex::exchanges::Kraken::unauthenticated())
            .with(cryptex::exchanges::KuCoin::unauthenticated())
            .with(cryptex::exchanges::Mexc::unauthenticated())
            .build();

        let rate = tor_runtime.runtime().block_on(async {
            tor_runtime
                .client()
                .get_latest_zec_to_usd_rate(&mut system_rng(), &exchanges)
                .await
        })?;

        let mantissa = env.byte_array_from_slice(&rate.mantissa().to_be_bytes())?;
        let unscaled_val =
            env.new_object("java/math/BigInteger", "([B)V", &[(&mantissa).into()])?;

        Ok(env
            .new_object(
                "java/math/BigDecimal",
                "(Ljava/math/BigInteger;I)V",
                &[
                    JValue::Object(&unscaled_val),
                    JValue::Int(rate.scale() as i32),
                ],
            )?
            .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Connects to the lightwalletd server at the given endpoint.
///
/// Each connection returned by this method is isolated from any other Tor usage.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorClient_connectToLightwalletd<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    tor_runtime: jlong,
    endpoint: JString<'local>,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let tor_runtime =
            ptr::with_exposed_provenance_mut::<crate::tor::TorRuntime>(tor_runtime as usize);
        let tor_runtime =
            unsafe { tor_runtime.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))?;

        let endpoint = utils::java_string_to_rust(env, &endpoint)?;
        let lwd_conn = tor_runtime.connect_to_lightwalletd(
            endpoint
                .try_into()
                .map_err(|e| anyhow!("Invalid lightwalletd endpoint: {e}"))?,
        )?;

        Ok(Box::into_raw(Box::new(lwd_conn)).expose_provenance() as jlong)
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Frees a lightwalletd connection.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_freeLightwalletdConnection<
    'local,
>(
    _: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
) {
    let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
    if !lwd_conn.is_null() {
        let s = unsafe { Box::from_raw(lwd_conn) };
        drop(s);
    }
}

/// Returns information about this lightwalletd instance and the blockchain.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_getServerInfo<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let info = lwd_conn.get_lightd_info()?;

        Ok(utils::rust_bytes_to_java(env, &info.encode_to_vec())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Returns information about this lightwalletd instance and the blockchain.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_getLatestBlock<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let block_id = lwd_conn.get_latest_block()?;

        Ok(utils::rust_bytes_to_java(env, &block_id.encode_to_vec())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Fetches the transaction with the given ID.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_fetchTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    txid_bytes: JByteArray<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        // This means we have to serialize back into a `Vec<u8>` next, but it is cheap and
        // we may as well confirm we were actually passed something shaped correctly.
        let txid = parse_txid(env, txid_bytes)?;

        let (tx, height) = lwd_conn.get_transaction(txid)?;

        Ok(encode_transaction(env, height, tx)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Submits a transaction to the Zcash network via the given lightwalletd connection.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_submitTransaction<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    tx_bytes: JByteArray<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let tx_bytes = utils::java_bytes_to_rust(env, &tx_bytes)?;

        lwd_conn.send_transaction(tx_bytes)
    });
    unwrap_exc_or(&mut env, res, ())
}

/// Fetches the note commitment tree state corresponding to the given block height.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_getTreeState<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    height: jlong,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let height = BlockHeight::try_from(height)?;

        let treestate = lwd_conn.get_tree_state(height)?;

        Ok(utils::rust_bytes_to_java(env, &treestate.encode_to_vec())?.into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Checks to find any single-use ephemeral addresses exposed in the past day that have not yet
/// received funds, excluding any whose next check time is in the future. This will then choose the
/// address that is most overdue for checking, retrieve any UTXOs for that address over Tor, and
/// add them to the wallet database. If no such UTXOs are found, the check will be rescheduled
/// following an expoential-backoff-with-jitter algorithm.
///
/// Returns the address for which UTXOs were added to the wallet, or `null` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_checkSingleUseTaddr<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    db_data: JString<'local>,
    network_id: jint,
    account_uuid: JByteArray<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.checkSingleUseTaddr").entered();
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let cur_height = db_data
            .chain_height()?
            .ok_or(SqliteClientError::ChainHeightUnknown)?;
        // The target spacing of the next block: 75 s before NU7 and 25 s from NU7 (ZIP 218).
        let block_spacing_secs =
            zcash_protocol::consensus::pow_target_spacing(&network, cur_height + 1).as_secs();

        // one day's worth of blocks at the current target spacing: 1,152 before NU7, 3,456 from it.
        let max_exposure_depth = u32::try_from((24 * 60 * 60) / block_spacing_secs)?;
        let addrs =
            db_data.get_ephemeral_transparent_receivers(account_uuid, max_exposure_depth, true)?;

        // pick the address with the minimum check time that is less than or equal to now (or
        // absent)
        let now = SystemTime::now();
        let selected_addr_meta = addrs
            .into_iter()
            .filter(|(_, meta)| {
                meta.next_check_time().iter().all(|t| t <= &now)
                    && matches!(meta.exposure(), Exposure::Exposed { .. })
            })
            .min_by_key(|(_, meta)| meta.next_check_time());

        let mut found = None;
        if let Some((addr, meta)) = selected_addr_meta {
            lwd_conn.with_taddress_transactions(
                &network,
                addr,
                match meta.exposure() {
                    Exposure::Exposed { at_height, .. } => at_height,
                    Exposure::Unknown | Exposure::CannotKnow => {
                        panic!("unexposed addresses should have already been filtered out");
                    }
                },
                Some(cur_height + 1),
                |tx_data, mined_height| {
                    found = Some(addr);
                    let consensus_branch_id =
                        BranchId::for_height(&network, mined_height.unwrap_or(cur_height + 1));

                    let tx = Transaction::read(&tx_data[..], consensus_branch_id)?;
                    decrypt_and_store_transaction(&network, &mut db_data, &tx, mined_height)?;

                    Ok(())
                },
            )?;

            if found.is_none() {
                let blocks_since_exposure = match meta.exposure() {
                    Exposure::Exposed { at_height, .. } => {
                        f64::from(std::cmp::max(cur_height - at_height, 1))
                    }
                    Exposure::Unknown => 1.0,
                    Exposure::CannotKnow => 1.0,
                };

                // We will schedule the next check to occur after approximately
                // log2(blocks_since_exposure) additional blocks.
                let offset_blocks = blocks_since_exposure.log2();
                // Convert the offset in blocks to an offset in seconds; this will always fit in a
                // u32.
                let offset_seconds = (offset_blocks * block_spacing_secs as f64).round() as u32;
                db_data.schedule_next_check(&addr, offset_seconds)?;
            }
        }

        match found {
            Some(address) => {
                let address_str = address.encode(&network);
                Ok(env.new_string(address_str)?.into_raw())
            }
            None => Ok(ptr::null_mut()),
        }
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

fn encode_address_check_result<'a, P: Parameters>(
    env: &mut JNIEnv<'a>,
    network: &P,
    found: Option<TransparentAddress>,
) -> jni::errors::Result<JObject<'a>> {
    match found {
        None => {
            let nf_class = env.find_class(
                "cash/z/ecc/android/sdk/internal/model/JniAddressCheckResult$NotFound",
            )?;

            let instance_sig =
                "Lcash/z/ecc/android/sdk/internal/model/JniAddressCheckResult$NotFound;";

            let value = env.get_static_field(nf_class, "INSTANCE", instance_sig)?;
            value.l()
        }
        Some(address) => env.new_object(
            "cash/z/ecc/android/sdk/internal/model/JniAddressCheckResult$Found",
            "(Ljava/lang/String;)V",
            &[(&env.new_string(address.encode(network))?).into()],
        ),
    }
}

/// Retrieves transactions corresponding to the given t-address from the light wallet server that
/// were mined within the given block range, and adds them to the wallet using
/// [`decrypt_and_store_transaction`].
///
/// The start height must be in the range of a valid u32.
///
/// The end height is optional; to omit the end height for the query range use the sentinel value
/// `-1`. If any other value is specified, it must be in the range of a valid u32. Note that older
/// versions of `lightwalletd` will return an error if the end height is not specified.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_updateTransparentAddressTransactions<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    db_data: JString<'local>,
    address: JString<'local>,
    start: jlong,
    end: jlong,
    network_id: jint,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)
            .map_err(|e| anyhow!("Error while opening data DB: {}", e))?;

        let address = match Address::decode(&network, &utils::java_string_to_rust(env, &address)?) {
            None => Err(anyhow!("Address is for the wrong network")),
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => {
                    Err(anyhow!("Address is not a transparent address"))
                }
                Address::Transparent(addr) => Ok(addr),
            },
        }?;
        let start = parse_optional_height(start)?
            .ok_or_else(|| anyhow!("Start height for address queries is non-optional."))?;
        let end = parse_optional_height(end)?;

        let mut found = None;
        lwd_conn.with_taddress_transactions(
            &network,
            address,
            start,
            end,
            |tx_bytes, mined_height| {
                // The consensus branch ID passed in here does not matter:
                // - v4 and below cache it internally, but all we do with this transaction
                //   while it is in memory is decryption and serialization, neither of
                //   which use the consensus branch ID.
                // - v5 and above transactions ignore the argument, and parse the correct
                //   value from their encoding.
                let tx = Transaction::read(&tx_bytes[..], BranchId::Sapling)?;
                found = Some(address);

                decrypt_and_store_transaction(&network, &mut db_data, &tx, mined_height)
                    .map_err(|e| anyhow!("Error while decrypting transaction: {}", e))
            },
        )?;

        Ok(encode_address_check_result(env, &network, found)?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Queries the light wallet server to find any UTXOs associated with the given transparent
/// address, and adds any UTXOs discovered to the wallet.
///
/// This check will cover the block range starting at the exposure height for that address, if
/// known, or otherwise at the birthday height of the specified account.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_model_TorWalletClient_fetchUtxosByAddress<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    lwd_conn: jlong,
    db_data: JString<'local>,
    network_id: jint,
    account_uuid: JByteArray<'local>,
    address: JString<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let lwd_conn = ptr::with_exposed_provenance_mut::<crate::tor::LwdConn>(lwd_conn as usize);
        let lwd_conn = unsafe { lwd_conn.as_mut() }
            .ok_or_else(|| anyhow!("A Tor lightwalletd connection is required"))?;

        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)
            .map_err(|e| anyhow!("Error while opening data DB: {}", e))?;

        let account_uuid = account_id_from_jni(env, account_uuid)?;
        let address = match Address::decode(&network, &utils::java_string_to_rust(env, &address)?) {
            None => Err(anyhow!("Address is for the wrong network")),
            Some(addr) => match addr {
                Address::Sapling(_) | Address::Unified(_) | Address::Tex(_) => {
                    Err(anyhow!("Address is not a transparent address"))
                }
                Address::Transparent(addr) => Ok(addr),
            },
        }?;

        let mut found = None;
        if let Some(meta) = db_data.get_transparent_address_metadata(account_uuid, &address)? {
            lwd_conn.with_taddress_utxos(
                &network,
                address,
                match meta.exposure() {
                    Exposure::Exposed { at_height, .. } => Some(at_height),
                    Exposure::Unknown | Exposure::CannotKnow => {
                        Some(db_data.get_account_birthday(account_uuid)?)
                    }
                },
                None,
                |output| {
                    found = Some(address);
                    db_data.put_received_transparent_utxo(&output)?;
                    Ok(())
                },
            )?;
        }

        Ok(encode_address_check_result(env, &network, found)?.into_raw())
    });

    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

//
// Utility functions
//

fn parse_protocol(code: i32) -> anyhow::Result<ShieldedPool> {
    match code {
        2 => Ok(ShieldedPool::Sapling),
        3 => Ok(ShieldedPool::Orchard),
        // Must match ZcashProtocol.kt's poolCode and zcash_client_sqlite's own pool-type
        // encoding (wallet/encoding.rs) exactly.
        4 => Ok(ShieldedPool::Ironwood),
        _ => Err(anyhow!("Shielded protocol not recognized: {code}")),
    }
}

fn parse_network(value: i32) -> anyhow::Result<Network> {
    let value = u32::try_from(value).map_err(|_| anyhow!("Invalid network type: {}", value))?;
    match value {
        0 => Ok(TestNetwork),
        1 => Ok(MainNetwork),
        _ => Err(anyhow!(
            "Invalid network type: {}. Expected either 0 or 1 for Testnet or Mainnet, respectively.",
            value
        )),
    }
}

fn parse_optional_height(value: i64) -> anyhow::Result<Option<BlockHeight>> {
    Ok(match value {
        -1 => None,
        _ => Some(BlockHeight::try_from(value)?),
    })
}

fn path_from_jni(env: &mut JNIEnv, path: JString) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(env.get_string(&path)?.to_str()?))
}

fn secret_from_jni(env: &JNIEnv, secret_bytes: JByteArray) -> anyhow::Result<SecretVec<u8>> {
    Ok(SecretVec::new(utils::java_bytes_to_rust(
        env,
        &secret_bytes,
    )?))
}

fn zip32_account_index_from_jlong(account_index: jlong) -> anyhow::Result<zip32::AccountId> {
    u32::try_from(account_index)
        .map_err(|_| ())
        .and_then(|id| zip32::AccountId::try_from(id).map_err(|_| ()))
        .map_err(|_| anyhow!("Invalid account ID"))
}

fn account_id_from_jni(env: &JNIEnv, account_uuid: JByteArray) -> anyhow::Result<AccountUuid> {
    Ok(AccountUuid::from_uuid(Uuid::from_slice(
        &utils::java_bytes_to_rust(env, &account_uuid)?,
    )?))
}

fn parse_txid(env: &JNIEnv, txid_bytes: JByteArray) -> anyhow::Result<TxId> {
    let txid_bytes = utils::java_bytes_to_rust(env, &txid_bytes)?;
    Ok(TxId::read(&txid_bytes[..])?)
}

fn parse_treestate(env: &JNIEnv, treestate: JByteArray) -> anyhow::Result<TreeState> {
    TreeState::decode(utils::java_bytes_to_rust(env, &treestate)?.as_slice())
        .map_err(|e| anyhow!("Invalid TreeState: {}", e))
}

fn parse_pczt(env: &JNIEnv, pczt: JByteArray) -> anyhow::Result<Pczt> {
    Pczt::parse(&utils::java_bytes_to_rust(env, &pczt)?)
        .map_err(|e| anyhow!("Invalid PCZT: {:?}", e))
}

fn parse_ufvk(
    env: &mut JNIEnv,
    ufvk_string: JString,
    network: &Network,
) -> anyhow::Result<UnifiedFullViewingKey> {
    let ufvk_string = utils::java_string_to_rust(env, &ufvk_string)?;
    decode_ufvk(network, &ufvk_string)
}

/// Decodes a UFVK for `network`, ignoring leading and trailing whitespace as [`describe_ufvk`]
/// does. The error never includes the input, which is key material.
fn decode_ufvk(network: &Network, ufvk_string: &str) -> anyhow::Result<UnifiedFullViewingKey> {
    UnifiedFullViewingKey::decode(network, ufvk_string.trim())
        .map_err(|e| anyhow!("Value did not decode as a valid UFVK: {e}"))
}

struct UnifiedAddressParser((NetworkType, UnifiedAddress));

impl zcash_address::TryFromAddress for UnifiedAddressParser {
    type Error = anyhow::Error;

    fn try_from_unified(
        net: NetworkType,
        data: zcash_address::unified::Address,
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        data.try_into()
            .map(|ua| (net, ua))
            .map(UnifiedAddressParser)
            .map_err(|e| anyhow!("Invalid Unified Address: {}", e).into())
    }
}

fn parse_ua(env: &mut JNIEnv, ua: JString) -> anyhow::Result<(NetworkType, UnifiedAddress)> {
    let ua_str = utils::java_string_to_rust(env, &ua)?;
    match ZcashAddress::try_from_encoded(&ua_str) {
        Ok(addr) => addr
            .convert::<UnifiedAddressParser>()
            .map_err(|e| anyhow!("Not a Unified Address: {}", e))
            .map(|ua| ua.0),
        Err(e) => Err(anyhow!("Invalid Zcash address: {}", e)),
    }
}

fn parse_tor_dormant_mode(value: i32) -> anyhow::Result<DormantMode> {
    let value = u32::try_from(value).map_err(|_| anyhow!("Invalid Tor dormant mode: {}", value))?;
    match value {
        0 => Ok(DormantMode::Normal),
        1 => Ok(DormantMode::Soft),
        _ => Err(anyhow!(
            "Invalid Tor dormant mode: {value}. Expected either 0 for Normal or 1 for Soft."
        )),
    }
}

fn parse_http_headers(
    env: &mut JNIEnv,
    headers: JObjectArray,
) -> anyhow::Result<Vec<(String, String)>> {
    let count = env.get_array_length(&headers)?;
    (0..count)
        .scan(env, |env, i| {
            Some(
                env.get_object_array_element(&headers, i)
                    .map_err(|e| e.into())
                    .and_then(|obj| {
                        let key = {
                            let jkey = JString::from(
                                env.get_field(&obj, "key", "Ljava/lang/String;")?.l()?,
                            );
                            utils::java_string_to_rust(env, &jkey)?
                        };

                        let value = {
                            let jvalue = JString::from(
                                env.get_field(&obj, "value", "Ljava/lang/String;")?.l()?,
                            );
                            utils::java_string_to_rust(env, &jvalue)?
                        };

                        Ok((key, value))
                    }),
            )
        })
        .collect()
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustBackend_proposeOrchardToIronwoodMigration<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_data: JString<'local>,
    account_uuid: JByteArray<'local>,
    authority: JObjectArray<'local>,
    network_id: jint,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let _span = tracing::info_span!("RustBackend.proposeOrchardToIronwoodMigration").entered();
        let authority = spend_authority::from_jni(env, &authority)?;
        let network = parse_network(network_id)?;
        let mut db_data = wallet_db(system_rng(), env, network, db_data)?;
        let account_uuid = account_id_from_jni(env, account_uuid)?;

        let proposal = crate::migration_send_max::propose_orchard_to_ironwood(
            &mut db_data,
            &network,
            account_uuid,
            &authority,
        )?;

        Ok(utils::rust_bytes_to_java(
            env,
            Proposal::from_standard_proposal(&proposal)
                .encode_to_vec()
                .as_ref(),
        )?
        .into_raw())
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

#[cfg(test)]
mod tests {
    /// Removes a test directory when dropped, also if the test panics.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        /// A directory no other test or earlier run shares: `create_dir` fails if it exists.
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Set by the engine connection's busy handler: its commit found the write slot taken.
    static ENGINE_COMMIT_BLOCKED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// The busy handler is a plain function, so the flag above is shared: the tests that use it
    /// take this lock and so never run at the same time.
    static ENGINE_COMMIT_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn engine_busy_handler(_attempts: i32) -> bool {
        ENGINE_COMMIT_BLOCKED.store(true, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(5));
        true
    }

    /// Runs the PRO-502 race. The wallet connection opens a transaction and reads, then the
    /// "engine" connection tries to commit a write, and only once that commit has either gone
    /// through or found the write slot taken (observed through the engine's busy handler, not
    /// guessed with a sleep) does the wallet write. Returns the wallet's write result.
    fn wallet_write_after_engine_commit(
        behavior: rusqlite::TransactionBehavior,
    ) -> rusqlite::Result<usize> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        let _serial = ENGINE_COMMIT_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ENGINE_COMMIT_BLOCKED.store(false, Ordering::SeqCst);
        let dir = TempDir::new("wallet-conn");
        let path = dir.0.join("wallet.db");
        {
            let setup = rusqlite::Connection::open(&path).unwrap();
            setup.pragma_update(None, "journal_mode", "WAL").unwrap();
            setup
                .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
                .unwrap();
        }

        let mut wallet = rusqlite::Connection::open(&path).unwrap();
        super::configure_wallet_connection(&mut wallet, behavior).unwrap();
        let tx = wallet.transaction().unwrap();
        let _: i64 = tx
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();

        // The wallet has read inside its transaction; now the engine commits.
        let (read_done, engine_may_start) = mpsc::channel::<()>();
        let engine_committed = Arc::new(AtomicBool::new(false));
        let engine_flag = Arc::clone(&engine_committed);
        let engine_path = path.clone();
        let engine = std::thread::spawn(move || {
            engine_may_start.recv().unwrap();
            let c = rusqlite::Connection::open(&engine_path).unwrap();
            c.busy_handler(Some(engine_busy_handler)).unwrap();
            c.execute("INSERT INTO t VALUES (2)", []).unwrap();
            engine_flag.store(true, Ordering::SeqCst);
        });
        read_done.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while !engine_committed.load(Ordering::SeqCst)
            && !ENGINE_COMMIT_BLOCKED.load(Ordering::SeqCst)
        {
            assert!(
                Instant::now() < deadline,
                "the engine commit neither finished nor blocked"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let written = tx.execute("INSERT INTO t VALUES (3)", []);
        if written.is_ok() {
            tx.commit().unwrap();
        } else {
            drop(tx);
        }
        engine.join().unwrap();
        written
    }

    /// An `IMMEDIATE` wallet transaction holds the write slot from its start, so a concurrent
    /// engine commit waits for it and the wallet's own write goes through.
    #[test]
    fn immediate_wallet_transaction_survives_a_concurrent_commit() {
        let written = wallet_write_after_engine_commit(rusqlite::TransactionBehavior::Immediate);
        assert!(
            written.is_ok(),
            "the wallet write must not fail: {written:?}"
        );
    }

    /// Pins the failure the `Immediate` behavior avoids: a deferred transaction that read, then
    /// loses the race to the engine's commit, cannot upgrade to a write and fails at once with
    /// "database is locked" whatever the busy timeout is. It also shows the test above would
    /// fail if the wallet connection stayed deferred.
    #[test]
    fn deferred_wallet_transaction_fails_after_a_concurrent_commit() {
        let written = wallet_write_after_engine_commit(rusqlite::TransactionBehavior::Deferred);
        assert!(
            written.is_err(),
            "a deferred read-then-write must lose the race"
        );
    }

    /// Read-only entry points keep deferred transactions so they run next to a WAL writer: a
    /// deferred reader neither takes nor waits for the write slot.
    #[test]
    fn deferred_wallet_read_runs_while_another_connection_holds_the_write_slot() {
        let dir = TempDir::new("wallet-read");
        let path = dir.0.join("wallet.db");
        {
            let setup = rusqlite::Connection::open(&path).unwrap();
            setup.pragma_update(None, "journal_mode", "WAL").unwrap();
            setup
                .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
                .unwrap();
        }
        let mut writer = rusqlite::Connection::open(&path).unwrap();
        let write_tx = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        write_tx.execute("INSERT INTO t VALUES (2)", []).unwrap();

        let mut reader = rusqlite::Connection::open(&path).unwrap();
        super::configure_wallet_connection(&mut reader, rusqlite::TransactionBehavior::Deferred)
            .unwrap();
        // With the busy timeout out of the way, a read that needed the write slot would fail.
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let read_tx = reader.transaction().unwrap();
        let count: i64 = read_tx
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "the reader sees the committed snapshot");
        write_tx.commit().unwrap();
    }

    #[test]
    fn tor_http_body_within_the_limit_is_returned_whole() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let body = http_body_util::Full::new(super::Bytes::from_static(b"0123456789"));
        let out = rt
            .block_on(super::collect_body_limited(body, 10))
            .unwrap()
            .expect("exactly at the limit");
        assert_eq!(&out[..], b"0123456789");
    }

    #[test]
    fn tor_http_body_over_the_limit_is_refused() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let body = http_body_util::Full::new(super::Bytes::from_static(b"0123456789"));
        let out = rt.block_on(super::collect_body_limited(body, 9)).unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn tor_http_body_65kib_fails_with_64kib_limit() {
        use futures_util::stream;
        use http_body_util::StreamBody;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        // Create a 65 KiB body split into multiple 16 KiB frames to verify that
        // collect_body_limited stops early (before consuming all frames) once the limit is exceeded.
        let chunk_size = 16 * 1024;
        let total_size = 65 * 1024;
        // Frames come from `Full::frame()`: `http_body::Frame` is not a direct dependency.
        let chunks: Vec<_> = rt.block_on(async {
            let mut chunks = Vec::new();
            for offset in (0..total_size).step_by(chunk_size) {
                let end = (offset + chunk_size).min(total_size);
                let frame = http_body_util::Full::new(super::Bytes::from(vec![0u8; end - offset]))
                    .frame()
                    .await
                    .expect("one frame")
                    .expect("infallible");
                chunks.push(Ok::<_, std::convert::Infallible>(frame));
            }
            chunks
        });

        let body = StreamBody::new(stream::iter(chunks));
        let out = rt
            .block_on(super::collect_body_limited(body, 64 * 1024))
            .unwrap();
        assert!(
            out.is_none(),
            "A 65 KiB body should be refused with a 64 KiB limit"
        );
    }

    use zcash_client_backend::data_api::{
        testing::{TestBuilder, TestState},
        wallet::{SpendingKeys, create_proposed_transactions},
    };
    use zcash_client_backend::wallet::OvkPolicy;
    use zcash_client_sqlite::testing::{
        BlockCache,
        db::{TestDb, TestDbFactory},
    };
    use zcash_keys::address::{Address, UnifiedAddress};
    use zcash_primitives::block::BlockHash;

    use super::*;

    #[test]
    fn map_import_account_error_tags_checkpoint_parity_failures() {
        for msg in [
            "Sapling and Orchard should have the same checkpoints",
            "Sapling and Ironwood should have the same checkpoints",
        ] {
            let mapped =
                map_import_account_error(SqliteClientError::CorruptedData(msg.to_string()));
            let mapped_msg = mapped.to_string();
            assert!(
                mapped_msg.starts_with(IMPORT_CHECKPOINTS_NOT_READY_MARKER),
                "expected marker prefix for {msg:?}, got {mapped_msg:?}"
            );
            assert!(
                mapped_msg.contains(msg),
                "expected the original error message to be preserved for {msg:?}, got {mapped_msg:?}"
            );
        }
    }

    #[test]
    fn map_import_account_error_passes_through_other_corrupted_data() {
        let mapped = map_import_account_error(SqliteClientError::CorruptedData(
            "some other database corruption".to_string(),
        ));
        let mapped_msg = mapped.to_string();
        assert!(
            !mapped_msg.starts_with(IMPORT_CHECKPOINTS_NOT_READY_MARKER),
            "did not expect the marker prefix, got {mapped_msg:?}"
        );
        assert!(mapped_msg.starts_with("Error while initializing accounts: "));
    }

    #[test]
    fn map_import_account_error_passes_through_non_corrupted_data_errors() {
        let mapped = map_import_account_error(SqliteClientError::AccountUnknown);
        let mapped_msg = mapped.to_string();
        assert!(
            !mapped_msg.starts_with(IMPORT_CHECKPOINTS_NOT_READY_MARKER),
            "did not expect the marker prefix, got {mapped_msg:?}"
        );
        assert!(mapped_msg.starts_with("Error while initializing accounts: "));
    }

    fn view_only_source(key_source: Option<&str>) -> AccountSource {
        AccountSource::Imported {
            derivation: None,
            key_source: key_source.map(str::to_owned),
        }
    }

    #[test]
    fn a_ledger_tag_selects_a_single_change_output() {
        for tag in ["ledger", "Ledger", "LEDGER"] {
            let source = view_only_source(Some(tag));
            let policy = change_split_policy(Some(&source));
            assert_eq!(policy.target_output_count().get(), 1, "tag {tag:?}");
            assert_eq!(policy.min_split_output_value(), None, "tag {tag:?}");
        }
    }

    #[test]
    fn every_other_account_keeps_the_note_splitting_policy() {
        let mut sources = vec![None, Some(view_only_source(None))];
        for tag in [
            "zashi",
            "keystone",
            " ledger",
            "ledger ",
            "ledgers",
            "Ledger Nano",
        ] {
            sources.push(Some(view_only_source(Some(tag))));
        }
        for source in &sources {
            let policy = change_split_policy(source.as_ref());
            assert_eq!(policy.target_output_count().get(), 4, "source {source:?}");
            assert_eq!(
                policy.min_split_output_value(),
                Some(Zatoshis::const_from_u64(1000_0000)),
                "source {source:?}"
            );
        }
    }

    /// The Ledger signing session and the change split policy read one predicate, so every
    /// account a Ledger may sign for gets the single change output the device can sign, and no
    /// other account does.
    #[test]
    fn the_ledger_signing_check_and_the_change_policy_agree() {
        let mut sources = vec![view_only_source(None)];
        for tag in [
            "ledger",
            "Ledger",
            "LEDGER",
            "zashi",
            "keystone",
            " ledger",
            "ledgers",
            "Ledger Nano",
        ] {
            sources.push(view_only_source(Some(tag)));
        }
        for source in &sources {
            let single_output = change_split_policy(Some(source))
                .target_output_count()
                .get()
                == 1;
            assert_eq!(
                is_ledger_key_source(source),
                single_output,
                "source {source:?}"
            );
        }
        assert!(is_ledger_key_source(&view_only_source(Some("Ledger"))));
        assert!(!is_ledger_key_source(&view_only_source(Some(
            "Ledger Nano"
        ))));
    }

    /// The wallet the end-to-end change-output tests propose from. A Ledger-tagged account signs
    /// one change output: `change_split_policy`'s own unit coverage, constructing `AccountSource`
    /// values directly, is the two tests above, and the tests below exercise it end to end over
    /// [`propose_transfer_inner`], [`propose_transfer_from_uri_inner`] and
    /// [`propose_shielding_inner`], the whole database-level bodies of the `proposeTransfer`,
    /// `proposeTransferFromUri` and `proposeShielding` JNI entry points. Their shared harness is
    /// [`stably_funded_fixture`]: one account, tagged `key_source`, funded with a single Orchard
    /// note whose witness is stabilised.
    type ProposalTestWallet = zcash_client_backend::data_api::testing::TestState<
        zcash_client_sqlite::testing::BlockCache,
        zcash_client_sqlite::testing::db::TestDb,
        zcash_protocol::local_consensus::LocalNetwork,
    >;

    /// A real unified address of a throwaway key on `network` — used only as
    /// [`proposed_change_output_count`]'s recipient, never a real user's address.
    fn fixture_recipient_address(network: &impl Parameters) -> String {
        UnifiedSpendingKey::from_seed(network, &[9; 32], zip32::AccountId::ZERO)
            .expect("the recipient fixture key derives")
            .to_unified_full_viewing_key()
            .default_address(UnifiedAddressRequest::AllAvailableKeys)
            .expect("the recipient fixture key has a default address")
            .0
            .to_zcash_address(network.network_type())
            .encode()
    }

    /// A fixture wallet with one account tagged `key_source`, funded with a single `value_zat`
    /// Orchard note that is spendable through the generic
    /// `zcash_client_backend::data_api::wallet::propose_transfer` path under the default ZIP 315
    /// confirmations policy [`propose_transfer_inner`] proposes with.
    fn stably_funded_fixture(
        key_source: Option<&str>,
        value_zat: u64,
    ) -> (ProposalTestWallet, AccountUuid) {
        use incrementalmerkletree::frontier::Frontier;
        use zcash_client_backend::data_api::{
            chain::ChainState,
            testing::{AddressType, InitialChainState, TestBuilder},
        };
        use zcash_client_sqlite::testing::{BlockCache, db::TestDbFactory};
        use zcash_primitives::block::BlockHash;
        use zcash_protocol::consensus::{NetworkUpgrade, ZIP212_GRACE_PERIOD};

        const EXTRA_BLOCKS: u32 = 110;

        // Past Canopy's ZIP 212 grace period and NU5, so Orchard notes can be received; the same
        // chain start `ledger::tests::ledger_wallet` uses.
        let mut chain_state = None;
        let mut st = TestBuilder::new()
            .with_data_store_factory(TestDbFactory::default())
            .with_block_cache(BlockCache::new())
            .with_initial_chain_state(|_, network| {
                let birthday_height = std::cmp::max(
                    network
                        .activation_height(NetworkUpgrade::Nu5)
                        .expect("NU5 is active"),
                    network
                        .activation_height(NetworkUpgrade::Canopy)
                        .expect("Canopy is active")
                        + ZIP212_GRACE_PERIOD,
                );
                let state = ChainState::new(
                    birthday_height - 1,
                    BlockHash([5; 32]),
                    Frontier::empty(),
                    Frontier::empty(),
                    Frontier::empty(),
                );
                chain_state = Some(state.clone());
                InitialChainState {
                    chain_state: state,
                    prior_sapling_roots: vec![],
                    prior_orchard_roots: vec![],
                }
            })
            .build();
        let usk = UnifiedSpendingKey::from_seed(st.network(), &[7; 32], zip32::AccountId::ZERO)
            .expect("the fixture spending key derives");
        let ufvk = usk.to_unified_full_viewing_key();
        let birthday =
            AccountBirthday::from_parts(chain_state.expect("the chain state was built"), None);
        let account = st
            .wallet_mut()
            .import_account_ufvk("Fixture", &ufvk, &birthday, None, key_source)
            .expect("the fixture UFVK imports");
        let account = Account::id(&account);

        let fvk = ufvk.orchard().cloned().expect("an Orchard key");
        let (funding_height, _, _) = st.generate_next_block(
            &fvk,
            AddressType::DefaultExternal,
            Zatoshis::const_from_u64(value_zat),
        );
        for _ in 0..EXTRA_BLOCKS {
            st.generate_empty_block();
        }

        let summary = st.scan_cached_blocks(funding_height, 1 + EXTRA_BLOCKS as usize);
        assert_eq!(
            summary.received_orchard_note_count(),
            1,
            "the funding output must be detected as belonging to this wallet"
        );
        let balances = st
            .wallet()
            .get_wallet_summary(
                wallet::ConfirmationsPolicy::default(),
                &spend_authority::all_derived_pools(account),
            )
            .expect("the funding balance can be queried")
            .expect("the wallet has a chain tip");
        assert_eq!(
            balances.account_balances()[&account]
                .orchard_balance()
                .spendable_value(),
            Zatoshis::const_from_u64(value_zat),
            "the entire funding note must be spendable under the declared authority"
        );

        (st, account)
    }

    /// Proposes a transfer of `value_zat` from `account` to `to_address` via
    /// [`propose_transfer_inner`] and returns [`first_step_change_output_count`] of it.
    ///
    /// Callers must fund the wallet through [`stably_funded_fixture`]; see its doc comment.
    fn proposed_change_output_count(
        st: &mut ProposalTestWallet,
        account: AccountUuid,
        to_address: &str,
        value_zat: i64,
    ) -> usize {
        let network = *st.network();
        let to = to_address
            .parse()
            .expect("the fixture address parses the way `proposeTransfer` parses it");
        let value =
            Zatoshis::from_nonnegative_i64(value_zat).expect("the fixture amount is in range");
        let proposal = propose_transfer_inner(
            st.wallet_mut(),
            &network,
            account,
            to,
            value,
            None,
            &TransactionSizeBound::CONSENSUS,
            &spend_authority::all_derived_pools(account),
        )
        .unwrap_or_else(|e| panic!("the transfer must propose: {e:#}"));
        first_step_change_output_count(&proposal)
    }

    /// Round-trips `proposal` through the protobuf encoding the JNI entry points hand Kotlin, and
    /// returns the number of proposed change outputs on its first step's balance.
    fn first_step_change_output_count(proposal: &Proposal) -> usize {
        let proposal =
            Proposal::decode(proposal.encode_to_vec().as_slice()).expect("the proposal decodes");
        proposal
            .steps
            .first()
            .expect("a proposal always has at least one step")
            .balance
            .as_ref()
            .expect("a proposal step always carries a balance")
            .proposed_change
            .len()
    }

    /// Proposes paying `zcash:<to_address>?amount=0.1` from `account` via
    /// [`propose_transfer_from_uri_inner`] and returns [`first_step_change_output_count`] of it.
    ///
    /// Callers must fund the wallet through [`stably_funded_fixture`]; see its doc comment.
    fn proposed_uri_change_output_count(
        st: &mut ProposalTestWallet,
        account: AccountUuid,
        to_address: &str,
    ) -> usize {
        let network = *st.network();
        let uri = format!("zcash:{to_address}?amount=0.1");
        let proposal = propose_transfer_from_uri_inner(
            st.wallet_mut(),
            &network,
            account,
            &uri,
            &TransactionSizeBound::CONSENSUS,
            &spend_authority::all_derived_pools(account),
        )
        .unwrap_or_else(|e| panic!("the payment URI must propose: {e:#}"));
        first_step_change_output_count(&proposal)
    }

    /// Gives `account` a `value_zat` transparent output at its default address's transparent
    /// receiver, mined in the wallet's last scanned block.
    fn receive_transparent_funds(
        st: &mut ProposalTestWallet,
        account: AccountUuid,
        value_zat: u64,
    ) {
        let address = st
            .wallet()
            .get_last_generated_address_matching(account, UnifiedAddressRequest::AllAvailableKeys)
            .expect("the account's addresses are readable")
            .expect("the account has a default address");
        let taddr = *address
            .transparent()
            .expect("the fixture account has a transparent receiver");
        let height = st
            .wallet()
            .chain_height()
            .expect("the chain height is readable")
            .expect("the fixture has scanned blocks");
        let utxo = WalletTransparentOutput::from_parts(
            OutPoint::new([1; 32], 0),
            TxOut::new(Zatoshis::const_from_u64(value_zat), taddr.script().into()),
            Some(height),
            Some(account),
            Some(TransparentKeyScope::EXTERNAL),
            None,
        )
        .expect("a transparent receiver's script has an address");
        st.wallet_mut()
            .put_received_transparent_utxo(&utxo)
            .expect("the transparent output stores");
    }

    /// Proposes shielding all of `account`'s transparent funds via [`propose_shielding_inner`] and
    /// returns [`first_step_change_output_count`] of it: a shielding transaction's shielded
    /// outputs are all change.
    ///
    /// Callers must fund the wallet through [`stably_funded_fixture`] and
    /// [`receive_transparent_funds`].
    fn proposed_shielding_change_output_count(
        st: &mut ProposalTestWallet,
        account: AccountUuid,
    ) -> usize {
        let network = *st.network();
        let proposal = propose_shielding_inner(
            st.wallet_mut(),
            &network,
            account,
            Zatoshis::const_from_u64(100_000),
            None,
            None,
            &spend_authority::all_derived_pools(account),
        )
        .unwrap_or_else(|e| panic!("the shielding must propose: {e:#}"))
        .expect("the wallet holds transparent funds to shield");
        first_step_change_output_count(&proposal)
    }

    /// The Ledger Zcash app signs exactly one change output per transaction: a `"ledger"`-tagged
    /// account's proposal must carry exactly one, however many notes the default policy would
    /// otherwise split it into (see `an_untagged_account_still_splits_its_change`, its control).
    #[test]
    fn a_ledger_tagged_account_proposes_a_single_change_output() {
        let (mut st, account) = stably_funded_fixture(Some("ledger"), 100_000_000);
        let to = fixture_recipient_address(st.network());
        let change_outputs = proposed_change_output_count(&mut st, account, &to, 10_000_000);
        assert_eq!(
            change_outputs, 1,
            "a Ledger-tagged account's proposal must carry exactly one change output"
        );
    }

    /// Every account without the exact `ledger` tag keeps today's note-splitting change policy —
    /// the untagged control for [`a_ledger_tagged_account_proposes_a_single_change_output`].
    #[test]
    fn an_untagged_account_still_splits_its_change() {
        let (mut st, account) = stably_funded_fixture(None, 100_000_000);
        let to = fixture_recipient_address(st.network());
        let change_outputs = proposed_change_output_count(&mut st, account, &to, 10_000_000);
        assert!(
            change_outputs > 1,
            "an untagged account's proposal must still split change into multiple notes; got \
             {change_outputs}"
        );
    }

    /// A payment URI goes through its own entry point, `proposeTransferFromUri`, which must
    /// apply the same single-change-output policy to a `"ledger"`-tagged account.
    #[test]
    fn a_ledger_tagged_account_proposes_a_single_change_output_for_a_payment_uri() {
        let (mut st, account) = stably_funded_fixture(Some("ledger"), 100_000_000);
        let to = fixture_recipient_address(st.network());
        let change_outputs = proposed_uri_change_output_count(&mut st, account, &to);
        assert_eq!(
            change_outputs, 1,
            "a Ledger-tagged account's payment URI proposal must carry exactly one change output"
        );
    }

    /// The untagged control for
    /// [`a_ledger_tagged_account_proposes_a_single_change_output_for_a_payment_uri`].
    #[test]
    fn an_untagged_account_still_splits_its_change_for_a_payment_uri() {
        let (mut st, account) = stably_funded_fixture(None, 100_000_000);
        let to = fixture_recipient_address(st.network());
        let change_outputs = proposed_uri_change_output_count(&mut st, account, &to);
        assert!(
            change_outputs > 1,
            "an untagged account's payment URI proposal must still split change into multiple \
             notes; got {change_outputs}"
        );
    }

    /// Shielding goes through `proposeShielding`, where every shielded output is change: a
    /// `"ledger"`-tagged account's shielding proposal must carry exactly one.
    #[test]
    fn a_ledger_tagged_account_proposes_a_single_change_output_when_shielding() {
        let (mut st, account) = stably_funded_fixture(Some("ledger"), 100_000_000);
        receive_transparent_funds(&mut st, account, 100_000_000);
        let change_outputs = proposed_shielding_change_output_count(&mut st, account);
        assert_eq!(
            change_outputs, 1,
            "a Ledger-tagged account's shielding proposal must carry exactly one change output"
        );
    }

    /// The untagged control for
    /// [`a_ledger_tagged_account_proposes_a_single_change_output_when_shielding`].
    #[test]
    fn an_untagged_account_still_splits_its_change_when_shielding() {
        let (mut st, account) = stably_funded_fixture(None, 100_000_000);
        receive_transparent_funds(&mut st, account, 100_000_000);
        let change_outputs = proposed_shielding_change_output_count(&mut st, account);
        assert!(
            change_outputs > 1,
            "an untagged account's shielding proposal must still split change into multiple \
             notes; got {change_outputs}"
        );
    }

    /// A transaction the wallet never stored, such as one `decrypt_and_store_transaction` skipped
    /// because it does not involve the wallet, must not report its trust as set: the update
    /// underneath would succeed on zero rows.
    ///
    /// The wallet lives in memory, so a failing assertion leaves no database file behind.
    #[test]
    fn trusting_a_transaction_the_wallet_did_not_store_fails() {
        let conn = rusqlite::Connection::open_in_memory().expect("opens an in-memory database");
        rusqlite::vtab::array::load_module(&conn).expect("loads the SQLite array module");
        let mut db = WalletDb::from_connection(conn, TestNetwork, SystemClock, system_rng());
        init_wallet_db(&mut db, None).expect("initializes the wallet schema");

        let txid = TxId::from_bytes([0x5a; 32]);
        let error = set_trust_of_stored_transaction(&mut db, txid, true)
            .expect_err("an unknown transaction cannot be trusted")
            .to_string();

        assert!(
            error.contains("was not found in this wallet's stored transactions"),
            "unexpected error: {error}"
        );
        assert!(db.get_transaction(txid).unwrap().is_none());
    }

    /// Trust on a stored, unmined transaction that involves the wallet, the way
    /// `recordTrustedTransaction` sets it: `decrypt_and_store_transaction` with no mined height,
    /// then `set_trust_of_stored_transaction`.
    ///
    /// Two synthetic in-memory wallets share the test seed under different ZIP 32 accounts. The
    /// sender, standing in for a gift card's wallet, holds a scanned Orchard note and sends all of
    /// it to the receiver's Orchard address. The receiver, standing in for the redemption's
    /// destination, has scanned only an empty block of its own, which gives it the chain tip that
    /// storing an unmined transaction needs, so it learns about the transaction only from its raw
    /// bytes.
    #[test]
    fn trusting_a_stored_unmined_transaction_that_involves_the_wallet_sets_its_trust() {
        let mut receiver = TestBuilder::new()
            .with_data_store_factory(TestDbFactory::default())
            .with_block_cache(BlockCache::new())
            .with_account_from_sapling_activation(BlockHash([0; 32]))
            .set_account_index(zip32::AccountId::const_from_u32(1))
            .build();
        let receiver_address = {
            let fvk = orchard::keys::FullViewingKey::from(
                receiver.test_account().unwrap().usk().orchard().unwrap(),
            );
            Address::from(
                UnifiedAddress::from_receivers(
                    Some(fvk.address_at(0u32, orchard::keys::Scope::External)),
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap(),
            )
            .to_zcash_address(receiver.network())
        };
        let (receiver_tip, _) = receiver.generate_empty_block();
        receiver.scan_cached_blocks(receiver_tip, 1);

        let mut sender = send_max::tests::funded_wallet(send_max::tests::Received::Orchard);

        let network = *sender.network();
        let proposal = send_max::tests::propose_max_to(&mut sender, receiver_address);
        let usk = sender.test_account().unwrap().usk().clone();
        let clock = sender.clock().clone();
        let txids = create_proposed_transactions::<
            _,
            _,
            std::convert::Infallible,
            _,
            std::convert::Infallible,
            _,
        >(
            sender.wallet_mut(),
            &network,
            &clock,
            &mut system_rng(),
            &proving::NoSaplingProver,
            &proving::NoSaplingProver,
            &SpendingKeys::from_unified_spending_key(usk),
            OvkPolicy::Sender,
            &proposal,
            None,
        )
        .expect("builds the Orchard-only transaction");
        assert_eq!(txids.len(), 1);
        let txid = *txids.first();

        let mut raw = vec![];
        sender
            .wallet()
            .get_transaction(txid)
            .unwrap()
            .expect("the sender stored the transaction it created")
            .write(&mut raw)
            .unwrap();
        let tx = Transaction::read(&raw[..], BranchId::Sapling).expect("parses as the JNI does");

        assert!(receiver.wallet().get_transaction(txid).unwrap().is_none());
        decrypt_and_store_transaction(&network, receiver.wallet_mut().db_mut(), &tx, None)
            .expect("stores the transaction it can decrypt");

        let row = |receiver: &TestState<_, TestDb, _>| -> (Option<u32>, Option<i64>) {
            receiver
                .wallet()
                .conn()
                .query_row(
                    "SELECT mined_height, trust_status FROM transactions WHERE txid = ?",
                    [txid.as_ref()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("the receiver stored the transaction")
        };
        assert_eq!(
            row(&receiver),
            (None, None),
            "stored unmined, with no trust status"
        );

        set_trust_of_stored_transaction(receiver.wallet_mut().db_mut(), txid, true)
            .expect("trusts the stored transaction");

        assert_eq!(
            row(&receiver),
            (None, Some(1)),
            "trusted, and still unmined"
        );
    }

    /// A throwaway seed for the UFVK description tests; it holds no funds.
    const DESCRIBE_UFVK_SEED: [u8; 32] = [7; 32];

    /// A Revision 2 mainnet UFVK with a P2SH viewing key item and an Orchard component, from
    /// the public `zcash-test-vectors` `unified_viewing_keys_r2` set (also vendored by
    /// `zcash_keys`).
    const P2SH_ORCHARD_UFVK_VECTOR: &str = "uvf1td5cvtvcvlmxqgaxus3m2m745ykzk5gncx4z7x5zrk9l256qjfmfg6n8efrg0htq5sac4kg54aejsepkcl6hgaqyk6dlstk4fpnkmxjcvl72zh97r3fz7wa02wt4mmcayn6ukzck9d96tcqmkk2j5rzdr44f6haa9v7qzqsserruscf6lqum38xr8k84yesq8ecxa25aqg04uh3gweg8d25055v9z5u4c75mtt06g57eu8mq8eldg2gn9su23hkv0jrq7asc6tad5kaxs4r330uyf8qmydxkhe0nmtx26nux84sftau7072hp72qhfdzyhwu3ndhdq4glu8zjxp7srdaep9nn96swfl8td478n3jey0r73x5du50gjqr37ta39dpg25vkqw0q59pvfxp4xhl8392keskzl202njjeh677tphgcuayn09kl9vkxqkcy2pq7tar8vcjgewvem8hptycrd7v659lgzsnr85udpx7kv785m4a4259wr0snunfndya9x44m0zqt3py4x9md4vcdrj628qxmam6t836dp5zwsv744ay";

    fn describe_test_usk(network: &Network) -> UnifiedSpendingKey {
        UnifiedSpendingKey::from_seed(network, &DESCRIBE_UFVK_SEED, zip32::AccountId::ZERO)
            .expect("derives a spending key from the test seed")
    }

    fn describe_test_ufvk(network: &Network) -> String {
        encode_ufvk(
            &describe_test_usk(network).to_unified_full_viewing_key(),
            network,
        )
        .expect("encodes the test UFVK")
    }

    /// Re-encodes `encoding` keeping only the items `keep` accepts, followed by `extra`.
    fn rebuild_ufvk(
        encoding: &str,
        keep: impl Fn(&unified::Uitem<unified::Fvk>) -> bool,
        extra: Vec<unified::Uitem<unified::Fvk>>,
    ) -> String {
        let (network, revision, ufvk) = unified::Ufvk::decode(encoding).expect("decodes the UFVK");
        let items = ufvk
            .items_as_parsed()
            .iter()
            .filter(|item| keep(item))
            .cloned()
            .chain(extra)
            .collect();
        unified::Ufvk::try_from_items(revision, items)
            .expect("builds the UFVK container")
            .encode(&network)
    }

    fn is_orchard(item: &unified::Uitem<unified::Fvk>) -> bool {
        matches!(item, unified::Uitem::Data(unified::Fvk::Orchard(_)))
    }

    fn is_p2pkh(item: &unified::Uitem<unified::Fvk>) -> bool {
        matches!(item, unified::Uitem::Data(unified::Fvk::P2pkh(_)))
    }

    fn is_sapling(item: &unified::Uitem<unified::Fvk>) -> bool {
        matches!(item, unified::Uitem::Data(unified::Fvk::Sapling(_)))
    }

    fn flags(flags: UfvkComponentFlags) -> jint {
        flags.bits() as jint
    }

    #[test]
    fn describe_ufvk_reports_every_component_of_a_derived_key() {
        for network in [MainNetwork, TestNetwork] {
            let ufvk = describe_test_ufvk(&network);
            assert_eq!(
                describe_ufvk(&network, &ufvk),
                flags(
                    UfvkComponentFlags::P2PKH
                        | UfvkComponentFlags::SAPLING
                        | UfvkComponentFlags::ORCHARD
                ),
                "{network:?}"
            );
        }
    }

    #[test]
    fn describe_ufvk_bit_values_match_the_jni_contract() {
        assert_eq!(flags(UfvkComponentFlags::P2PKH), 1);
        assert_eq!(flags(UfvkComponentFlags::P2SH), 2);
        assert_eq!(flags(UfvkComponentFlags::SAPLING), 4);
        assert_eq!(flags(UfvkComponentFlags::ORCHARD), 8);
        assert_eq!(flags(UfvkComponentFlags::UNKNOWN), 16);
        assert_eq!(UFVK_DESCRIPTION_INVALID, -1);
    }

    #[test]
    fn describe_ufvk_reports_a_key_without_orchard() {
        let ufvk = rebuild_ufvk(
            &describe_test_ufvk(&MainNetwork),
            |i| !is_orchard(i),
            vec![],
        );
        assert_eq!(
            describe_ufvk(&MainNetwork, &ufvk),
            flags(UfvkComponentFlags::P2PKH | UfvkComponentFlags::SAPLING)
        );
    }

    #[test]
    fn describe_ufvk_reports_a_key_without_transparent() {
        let ufvk = rebuild_ufvk(&describe_test_ufvk(&MainNetwork), |i| !is_p2pkh(i), vec![]);
        assert_eq!(
            describe_ufvk(&MainNetwork, &ufvk),
            flags(UfvkComponentFlags::SAPLING | UfvkComponentFlags::ORCHARD)
        );
    }

    #[test]
    fn describe_ufvk_reports_an_orchard_only_key() {
        let ufvk = rebuild_ufvk(&describe_test_ufvk(&MainNetwork), is_orchard, vec![]);
        assert_eq!(
            describe_ufvk(&MainNetwork, &ufvk),
            flags(UfvkComponentFlags::ORCHARD)
        );
    }

    #[test]
    fn describe_ufvk_reports_a_sapling_only_key() {
        let ufvk = rebuild_ufvk(&describe_test_ufvk(&TestNetwork), is_sapling, vec![]);
        assert_eq!(
            describe_ufvk(&TestNetwork, &ufvk),
            flags(UfvkComponentFlags::SAPLING)
        );
    }

    #[test]
    fn describe_ufvk_reports_a_p2sh_key_apart_from_p2pkh() {
        assert_eq!(
            describe_ufvk(&MainNetwork, P2SH_ORCHARD_UFVK_VECTOR),
            flags(UfvkComponentFlags::P2SH | UfvkComponentFlags::ORCHARD)
        );
    }

    #[test]
    fn describe_ufvk_reports_unknown_items() {
        let ufvk = rebuild_ufvk(
            &describe_test_ufvk(&MainNetwork),
            |_| true,
            vec![unified::Uitem::Data(unified::Fvk::Unknown {
                typecode: 0x10,
                data: vec![0x2a; 32],
            })],
        );
        assert_eq!(
            describe_ufvk(&MainNetwork, &ufvk),
            flags(
                UfvkComponentFlags::P2PKH
                    | UfvkComponentFlags::SAPLING
                    | UfvkComponentFlags::ORCHARD
                    | UfvkComponentFlags::UNKNOWN
            )
        );
    }

    #[test]
    fn describe_ufvk_rejects_a_key_for_the_other_network() {
        assert_eq!(
            describe_ufvk(&TestNetwork, &describe_test_ufvk(&MainNetwork)),
            UFVK_DESCRIPTION_INVALID
        );
        assert_eq!(
            describe_ufvk(&MainNetwork, &describe_test_ufvk(&TestNetwork)),
            UFVK_DESCRIPTION_INVALID
        );
        assert_eq!(
            describe_ufvk(&TestNetwork, P2SH_ORCHARD_UFVK_VECTOR),
            UFVK_DESCRIPTION_INVALID
        );
    }

    /// Inputs that are not a valid mainnet UFVK, each built from the test key.
    fn invalid_ufvk_inputs() -> Vec<String> {
        let ufvk = describe_test_ufvk(&MainNetwork);

        let mut bad_checksum = ufvk.clone();
        let last = bad_checksum.pop().expect("the UFVK is not empty");
        bad_checksum.push(if last == 'q' { 'p' } else { 'q' });

        let (hrp, data) = ufvk.split_at(ufvk.find('1').expect("has a separator") + 1);
        let mixed_case = format!("{hrp}{}{}", data[..8].to_uppercase(), &data[8..]);

        let truncated = ufvk[..ufvk.len() - 10].to_string();

        let uivk = encode_uivk(
            &describe_test_usk(&MainNetwork)
                .to_unified_full_viewing_key()
                .to_unified_incoming_viewing_key(),
            &MainNetwork,
        )
        .expect("encodes the test UIVK");

        vec![
            String::new(),
            "   ".to_string(),
            "not a viewing key".to_string(),
            bad_checksum,
            mixed_case,
            truncated,
            uivk,
        ]
    }

    #[test]
    fn decode_ufvk_and_describe_ufvk_reject_invalid_input() {
        for input in invalid_ufvk_inputs() {
            assert!(
                decode_ufvk(&MainNetwork, &input).is_err(),
                "input of length {}",
                input.len()
            );
            assert_eq!(
                describe_ufvk(&MainNetwork, &input),
                UFVK_DESCRIPTION_INVALID,
                "input of length {}",
                input.len()
            );
        }
    }

    /// The length of the payload slices `decode_ufvk_errors_never_contain_the_input` looks for in
    /// an error message.
    const ECHO_WINDOW: usize = 16;

    /// Inputs that are not a valid mainnet UFVK and whose data part, after the first `1`
    /// separator, is long enough to hold at least one [`ECHO_WINDOW`]-character slice.
    fn invalid_ufvk_inputs_with_payload() -> Vec<String> {
        let ufvk = describe_test_ufvk(&MainNetwork);
        let (hrp, data) = ufvk.split_at(ufvk.find('1').expect("has a separator") + 1);

        let flip = |c: char| if c == 'q' { 'p' } else { 'q' };
        let with_char_at = |index: usize| {
            let mut chars: Vec<char> = data.chars().collect();
            chars[index] = flip(chars[index]);
            format!("{hrp}{}", chars.into_iter().collect::<String>())
        };
        let mut swapped: Vec<char> = data.chars().collect();
        let middle = swapped.len() / 2;
        let swap_at = (middle..swapped.len() - 1)
            .find(|&i| swapped[i] != swapped[i + 1])
            .expect("the data part has two adjacent distinct characters");
        swapped.swap(swap_at, swap_at + 1);

        let mut inputs = invalid_ufvk_inputs();
        inputs.extend([
            format!("{hrp}{}", "thisisnotbech32payloadbio".repeat(4)),
            format!("{hrp}{}", &data[..data.len() / 2]),
            with_char_at(0),
            with_char_at(data.len() / 2),
            format!("{hrp}{}", swapped.into_iter().collect::<String>()),
            format!("uviewtest1{data}"),
            describe_test_ufvk(&TestNetwork),
            P2SH_ORCHARD_UFVK_VECTOR.replace("uvf1", "uviewtest1"),
        ]);
        inputs
            .into_iter()
            .filter(|input| {
                input
                    .split_once('1')
                    .is_some_and(|(_, data)| data.len() >= ECHO_WINDOW)
            })
            .collect()
    }

    #[test]
    fn decode_ufvk_errors_never_contain_the_input() {
        let inputs = invalid_ufvk_inputs_with_payload();
        assert!(inputs.len() >= 10, "only {} inputs to check", inputs.len());
        for input in inputs {
            let message = format!(
                "{:?}",
                decode_ufvk(&MainNetwork, &input).expect_err("the input is not a mainnet UFVK")
            );
            assert!(
                !message.contains(&input),
                "the error for an input of length {} echoes the input",
                input.len()
            );
            let lowercase_message = message.to_lowercase();
            let (_, data) = input.split_once('1').expect("has a separator");
            let data = data.to_lowercase();
            for start in 0..=data.len() - ECHO_WINDOW {
                assert!(
                    !lowercase_message.contains(&data[start..start + ECHO_WINDOW]),
                    "the error for an input of length {} echoes its payload at offset {start}",
                    input.len()
                );
            }
            assert!(message.starts_with("Value did not decode as a valid UFVK: "));
        }
    }

    #[test]
    fn decode_ufvk_and_describe_ufvk_treat_surrounding_whitespace_alike() {
        for network in [MainNetwork, TestNetwork] {
            let ufvk = describe_test_ufvk(&network);
            let expected = describe_ufvk(&network, &ufvk);
            for padded in [
                format!(" {ufvk}"),
                format!("{ufvk}\n"),
                format!("\t {ufvk} \r\n"),
            ] {
                let decoded = decode_ufvk(&network, &padded)
                    .expect("a padded valid key decodes like the unpadded one");
                assert_eq!(
                    encode_ufvk(&decoded, &network).expect("encodes the decoded UFVK"),
                    ufvk,
                    "{network:?}"
                );
                assert_eq!(describe_ufvk(&network, &padded), expected, "{network:?}");
            }

            let other = match network {
                MainNetwork => TestNetwork,
                TestNetwork => MainNetwork,
            };
            let padded_other = format!("  {}\n", describe_test_ufvk(&other));
            assert!(decode_ufvk(&network, &padded_other).is_err(), "{network:?}");
            assert_eq!(
                describe_ufvk(&network, &padded_other),
                UFVK_DESCRIPTION_INVALID,
                "{network:?}"
            );
        }
    }

    /// A second throwaway seed for the account key overlap tests, unrelated to
    /// [`DESCRIBE_UFVK_SEED`]; it holds no funds.
    const OTHER_UFVK_SEED: [u8; 32] = [9; 32];

    /// The UFVK the account key overlap tests import first: P2PKH, Sapling and Orchard, derived
    /// on testnet from [`DESCRIBE_UFVK_SEED`].
    fn overlap_base_ufvk() -> String {
        describe_test_ufvk(&TestNetwork)
    }

    /// A UFVK with all three items, derived on testnet from [`OTHER_UFVK_SEED`].
    fn overlap_other_ufvk() -> String {
        encode_ufvk(
            &UnifiedSpendingKey::from_seed(&TestNetwork, &OTHER_UFVK_SEED, zip32::AccountId::ZERO)
                .expect("derives a spending key from the other seed")
                .to_unified_full_viewing_key(),
            &TestNetwork,
        )
        .expect("encodes the other UFVK")
    }

    /// The items of `encoding` that `keep` accepts.
    fn ufvk_items(
        encoding: &str,
        keep: impl Fn(&unified::Uitem<unified::Fvk>) -> bool,
    ) -> Vec<unified::Uitem<unified::Fvk>> {
        let (_, _, ufvk) = unified::Ufvk::decode(encoding).expect("decodes the UFVK");
        ufvk.items_as_parsed()
            .iter()
            .filter(|item| keep(item))
            .cloned()
            .collect()
    }

    /// An empty in-memory testnet wallet; a failing assertion leaves no database file behind.
    fn overlap_wallet() -> WalletDb<rusqlite::Connection, Network, SystemClock, SystemRng> {
        let conn = rusqlite::Connection::open_in_memory().expect("opens an in-memory database");
        rusqlite::vtab::array::load_module(&conn).expect("loads the SQLite array module");
        let mut db = WalletDb::from_connection(conn, TestNetwork, SystemClock, system_rng());
        init_wallet_db(&mut db, None).expect("initializes the wallet schema");
        db
    }

    fn overlap_birthday() -> AccountBirthday {
        let nu5 = TestNetwork
            .activation_height(zcash_protocol::consensus::NetworkUpgrade::Nu5)
            .expect("NU5 is active on testnet");
        AccountBirthday::from_parts(
            zcash_client_backend::data_api::chain::ChainState::empty(nu5 - 1, BlockHash([0; 32])),
            None,
        )
    }

    fn import_view_only(
        db: &mut WalletDb<rusqlite::Connection, Network, SystemClock, SystemRng>,
        encoding: &str,
    ) -> Result<zcash_client_sqlite::wallet::Account, SqliteClientError> {
        let ufvk = decode_ufvk(&TestNetwork, encoding).expect("the test UFVK decodes");
        db.import_account_ufvk("Overlap", &ufvk, &overlap_birthday(), None, None)
    }

    /// Imports `existing` into a fresh wallet, classifies `candidate` against it, then imports
    /// `candidate` and asserts the import does what the classification said it would: the
    /// classification is checked against `zcash_client_sqlite` itself, not only against the
    /// predicates it mirrors. Returns the classification.
    fn overlap_of(existing: &str, candidate: &str) -> Option<AccountKeyOverlap> {
        let mut db = overlap_wallet();
        let existing_account =
            import_view_only(&mut db, existing).expect("imports the existing key");
        let existing_id = existing_account.id();

        let candidate_ufvk = decode_ufvk(&TestNetwork, candidate).expect("the candidate decodes");
        let found = find_account_key_overlap(&db, &candidate_ufvk).expect("the lookup succeeds");
        if let Some((account, _)) = &found {
            assert_eq!(account.id(), existing_id, "matched the wrong account");
        }
        let overlap = found.map(|(_, overlap)| overlap);

        let imported = import_view_only(&mut db, candidate);
        match overlap {
            None => {
                let account = imported.expect("a key sharing no item imports as a new account");
                assert_ne!(account.id(), existing_id);
            }
            Some(AccountKeyOverlap::WouldUpgrade) => {
                let account = imported.expect("an upgrading key imports");
                assert_eq!(
                    account.id(),
                    existing_id,
                    "the upgrade must reuse the account"
                );
                assert_eq!(
                    encode_ufvk(
                        account.ufvk().expect("the account has a UFVK"),
                        &TestNetwork
                    )
                    .expect("encodes the upgraded UFVK"),
                    encode_ufvk(&candidate_ufvk, &TestNetwork).expect("encodes the candidate"),
                    "the upgrade must replace the account's viewing key with the candidate"
                );
                assert_eq!(db.get_account_ids().expect("lists the accounts").len(), 1);
            }
            Some(AccountKeyOverlap::AlreadyImported | AccountKeyOverlap::Conflicting) => {
                assert!(
                    matches!(
                        imported,
                        Err(SqliteClientError::AccountCollision(id)) if id == existing_id
                    ),
                    "expected an AccountCollision on the existing account for {overlap:?}"
                );
            }
        }
        overlap
    }

    #[test]
    fn account_key_overlap_of_an_identical_key_is_already_imported() {
        let base = overlap_base_ufvk();
        assert_eq!(
            overlap_of(&base, &base),
            Some(AccountKeyOverlap::AlreadyImported)
        );
    }

    #[test]
    fn account_key_overlap_of_a_superset_key_would_upgrade() {
        let base = overlap_base_ufvk();
        let without_p2pkh = rebuild_ufvk(&base, |item| !is_p2pkh(item), vec![]);
        assert_eq!(
            overlap_of(&without_p2pkh, &base),
            Some(AccountKeyOverlap::WouldUpgrade)
        );
    }

    #[test]
    fn account_key_overlap_of_a_subset_key_is_already_imported() {
        let base = overlap_base_ufvk();
        let orchard_only = rebuild_ufvk(&base, is_orchard, vec![]);
        assert_eq!(
            overlap_of(&base, &orchard_only),
            Some(AccountKeyOverlap::AlreadyImported)
        );
    }

    /// Asserts that a candidate sharing only the base key's `shared` item, with the other items
    /// taken from an unrelated key, conflicts with the base account.
    fn assert_conflicts_on_alone(shared: fn(&unified::Uitem<unified::Fvk>) -> bool) {
        let base = overlap_base_ufvk();
        let candidate = rebuild_ufvk(
            &base,
            shared,
            ufvk_items(&overlap_other_ufvk(), |item| !shared(item)),
        );
        assert_eq!(
            overlap_of(&base, &candidate),
            Some(AccountKeyOverlap::Conflicting)
        );
    }

    #[test]
    fn account_key_overlap_on_orchard_alone_conflicts() {
        assert_conflicts_on_alone(is_orchard);
    }

    #[test]
    fn account_key_overlap_on_p2pkh_alone_conflicts() {
        assert_conflicts_on_alone(is_p2pkh);
    }

    #[test]
    fn account_key_overlap_on_sapling_alone_conflicts() {
        assert_conflicts_on_alone(is_sapling);
    }

    /// The Sapling incoming viewing key item is the diversifier key and `ivk`, so a key whose
    /// Sapling item differs only in its outgoing viewing key matches the same account. The
    /// existing UFVK does not cover the changed outgoing viewing key, so the import replaces it.
    #[test]
    fn account_key_overlap_of_a_key_differing_only_in_the_sapling_ovk_would_upgrade() {
        let base = overlap_base_ufvk();
        let changed_sapling = ufvk_items(&base, is_sapling)
            .into_iter()
            .map(|item| match item {
                unified::Uitem::Data(unified::Fvk::Sapling(mut bytes)) => {
                    for byte in &mut bytes[64..96] {
                        *byte ^= 0xff;
                    }
                    unified::Uitem::Data(unified::Fvk::Sapling(bytes))
                }
                other => other,
            })
            .collect();
        let candidate = rebuild_ufvk(&base, |item| !is_sapling(item), changed_sapling);
        assert_ne!(candidate, base);
        assert_eq!(
            overlap_of(&base, &candidate),
            Some(AccountKeyOverlap::WouldUpgrade)
        );
    }

    #[test]
    fn account_key_overlap_of_an_unrelated_key_is_none() {
        assert_eq!(
            overlap_of(&overlap_base_ufvk(), &overlap_other_ufvk()),
            None
        );
    }

    /// A key encoded for another network does not decode, so it never reaches the lookup; the
    /// same seed derived for another network shares no item with the testnet account.
    #[test]
    fn account_key_overlap_ignores_keys_of_another_network() {
        let mut db = overlap_wallet();
        import_view_only(&mut db, &overlap_base_ufvk()).expect("imports the existing key");

        let mainnet_encoding = describe_test_ufvk(&MainNetwork);
        assert!(decode_ufvk(&TestNetwork, &mainnet_encoding).is_err());

        let mainnet_ufvk =
            decode_ufvk(&MainNetwork, &mainnet_encoding).expect("decodes on mainnet");
        assert!(
            find_account_key_overlap(&db, &mainnet_ufvk)
                .expect("the lookup succeeds")
                .is_none()
        );
    }

    /// A key whose items match two different accounts fails the lookup the same way it fails
    /// the import, and the import failure maps to the collision marker without the key.
    #[test]
    fn account_key_overlap_with_two_accounts_fails_like_the_import() {
        let base = overlap_base_ufvk();
        let other = overlap_other_ufvk();
        let mut db = overlap_wallet();
        import_view_only(&mut db, &base).expect("imports the first key");
        import_view_only(&mut db, &other).expect("imports the second key");

        let candidate = rebuild_ufvk(&base, is_orchard, ufvk_items(&other, is_sapling));
        let candidate_ufvk = decode_ufvk(&TestNetwork, &candidate).expect("the candidate decodes");
        let lookup_error =
            find_account_key_overlap(&db, &candidate_ufvk).expect_err("the lookup fails");
        assert!(
            matches!(&lookup_error, SqliteClientError::CorruptedData(msg) if msg == MULTIPLE_ACCOUNTS_MATCHED_UIVK)
        );

        let error = import_view_only(&mut db, &candidate).expect_err("the import fails");
        assert!(
            matches!(&error, SqliteClientError::CorruptedData(msg) if msg == MULTIPLE_ACCOUNTS_MATCHED_UIVK)
        );
        let mapped = map_import_account_error(error).to_string();
        assert!(
            mapped.starts_with(IMPORT_ACCOUNT_COLLISION_MARKER),
            "{mapped}"
        );
        assert!(!mapped.contains(&candidate));
        assert_eq!(
            map_account_key_overlap_error(lookup_error).to_string(),
            mapped,
            "the lookup must fail with the import's collision error"
        );
    }

    #[test]
    fn map_account_key_overlap_error_passes_through_other_errors() {
        let mapped = map_account_key_overlap_error(SqliteClientError::CorruptedData(
            "some other corruption".to_string(),
        ))
        .to_string();
        assert!(
            !mapped.starts_with(IMPORT_ACCOUNT_COLLISION_MARKER),
            "{mapped}"
        );
        assert!(mapped.contains("some other corruption"), "{mapped}");
    }

    #[test]
    fn map_import_account_error_tags_account_collisions_without_the_key() {
        let base = overlap_base_ufvk();
        let mut db = overlap_wallet();
        import_view_only(&mut db, &base).expect("imports the key");
        let error = import_view_only(&mut db, &base).expect_err("a second import collides");
        assert!(matches!(error, SqliteClientError::AccountCollision(_)));

        let mapped = map_import_account_error(error).to_string();
        assert_eq!(
            mapped,
            "ImportAccountCollision: an account sharing a viewing key component with the \
             provided key already exists in the wallet"
        );
        assert!(!mapped.contains(&base));
    }

    #[test]
    fn account_key_overlap_jni_codes_are_stable() {
        assert_eq!(AccountKeyOverlap::AlreadyImported.jni_code(), 0);
        assert_eq!(AccountKeyOverlap::WouldUpgrade.jni_code(), 1);
        assert_eq!(AccountKeyOverlap::Conflicting.jni_code(), 2);
    }
}
