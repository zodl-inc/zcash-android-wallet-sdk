//! `walletSummary` object construction — the phase-resolving balance read (HOSTING.md §7.2),
//! bound to the `SlipstreamWalletSummary` / `SlipstreamAccountBalance` / `SlipstreamPoolBalance`
//! / `SlipstreamScanProgress` Kotlin models (the JNI binding contract §4.2/§4.5). The models
//! live in the `com.zodl.slipstream.model` package, so every descriptor below carries the
//! `model/` segment.
//!
//! The `WalletSummary` → Kotlin getter usage below mirrors the published Android SDK's own
//! summary JNI verbatim (`zcash-android-wallet-sdk@f386369e:backend-lib/src/main/rust/
//! lib.rs:1565-1655`), so the API is verified against the same librustzcash family the AAR
//! links (`zcash_client_backend 0.23`).
//!
//! **E-1 rationing IS ported (mirrors the iOS/macOS reference).** The expensive
//! `get_wallet_summary` walk is served from a handle-owned cache ([`SummaryCacheEntry`]) and
//! re-run only on a range boundary / state change / 2 s idle TTL (never between boundaries
//! while scanning), so hosts may call `walletSummary` every tick. The recovery-balance
//! replacement is intentionally NOT cached — it re-reads the cheap view every call so a
//! recovering host sees the per-tick climb.
//!
//! **Ironwood forward fields** (`SlipstreamAccountBalance.ironwood`,
//! `SlipstreamWalletSummary.nextIronwoodSubtreeIndex`) are wired from the linked
//! `zcash_client_backend` summary via `balance.ironwood_balance()` /
//! `summary.next_ironwood_subtree_index()` — the same accessors the mainline
//! `encode_account_balance` (`lib.rs:1647`) / `encode_wallet_summary` (`lib.rs:1727`) use.
//! Those accessors landed with the Ironwood balance plumbing in the linked librustzcash, so
//! the migrated Orchard→Ironwood funds recorded in the wallet DB surface in the reported
//! balance without an "ironwood engine tag" AAR — the balance read walks the wallet DB
//! directly, independent of the `slipstream-core` scan engine. During recovery the ironwood
//! pool is reported as zero (not the real balance): the collapsed recovery net is pool-agnostic
//! and already folds in ironwood value, so surfacing it again as a pool would double-count it
//! (marked inline).

use anyhow::anyhow;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use jni::JNIEnv;
use jni::objects::{JObject, JValue};
use jni::sys::jobject;

use rand::CryptoRng;
use zcash_client_backend::data_api::WalletRead;
use zcash_client_backend::data_api::WalletSummary;
use zcash_client_backend::data_api::spend_authority::SpendAuthority;
use zcash_client_backend::data_api::wallet::ConfirmationsPolicy;
use zcash_client_sqlite::AccountUuid;
use zcash_client_sqlite::WalletDb;
use zcash_client_sqlite::util::SystemClock;
use zcash_protocol::value::ZatBalance;

use super::JniSlipstreamHandle;

const JNI_POOL_BALANCE: &str = "com/zodl/slipstream/model/SlipstreamPoolBalance";
const JNI_ACCOUNT_BALANCE: &str = "com/zodl/slipstream/model/SlipstreamAccountBalance";
const JNI_SCAN_PROGRESS: &str = "com/zodl/slipstream/model/SlipstreamScanProgress";
const JNI_WALLET_SUMMARY: &str = "com/zodl/slipstream/model/SlipstreamWalletSummary";

const POOL_BALANCE_CTOR: &str = "(JJJJJ)V";
const ACCOUNT_BALANCE_CTOR: &str = "([BLcom/zodl/slipstream/model/SlipstreamPoolBalance;Lcom/zodl/slipstream/model/SlipstreamPoolBalance;Lcom/zodl/slipstream/model/SlipstreamPoolBalance;JLcash/z/ecc/android/sdk/internal/model/JniPoolBalance;[Lcash/z/ecc/android/sdk/internal/model/JniScriptBalance;)V";
const SCAN_PROGRESS_CTOR: &str = "(JJ)V";
const WALLET_SUMMARY_CTOR: &str = "([Lcom/zodl/slipstream/model/SlipstreamAccountBalance;JJLcom/zodl/slipstream/model/SlipstreamScanProgress;Lcom/zodl/slipstream/model/SlipstreamScanProgress;JJJ)V";

/// [E-1] One cached upstream wallet summary + the engine facts it was captured under. Refresh
/// triggers: a changed authority declaration, a range boundary, a state change, or — outside
/// a scan — the 2 s idle TTL. While syncing between boundaries, an unchanged declaration
/// serves the cache without another walk.
#[derive(Clone)]
pub(crate) struct SummaryCacheEntry {
    captured_at: Instant,
    ranges_completed: u64,
    state: u8,
    summary: WalletSummary<AccountUuid>,
    authority: SpendAuthority<AccountUuid>,
}

impl SummaryCacheEntry {
    fn for_authority(&self, authority: &SpendAuthority<AccountUuid>) -> Option<Self> {
        (self.authority.accounts() == authority.accounts()).then(|| self.clone())
    }
}

/// [E-1] Idle refresh TTL — matches the iOS/macOS reference idle/error refetch cadence.
const SUMMARY_IDLE_TTL: Duration = Duration::from_secs(2);

/// Builds a `SlipstreamWalletSummary` jobject, or a null jobject for the C "no balance data
/// yet" sentinel (Kotlin callers see `null`, never `-1`). Called from the `walletSummary`
/// export inside its `catch_unwind`; errors propagate as a thrown `RuntimeException`.
pub(crate) fn wallet_summary_object<'local>(
    env: &mut JNIEnv<'local>,
    handle: &JniSlipstreamHandle,
    trusted: u32,
    untrusted: u32,
    allow_zero_conf_shielding: bool,
    authority: &SpendAuthority<AccountUuid>,
) -> anyhow::Result<jobject> {
    let db_path = &handle.inner.wallet_db_path;
    let network = handle.inner.network;
    let snap = handle.inner.snapshot();

    let thread_db_path = db_path.clone();
    let thread_authority = authority.clone();
    let summary = match cached_summary(
        handle,
        snap.ranges_completed,
        snap.state,
        authority,
        move || {
            walk_summary(
                crate::system_rng(),
                &thread_db_path,
                network,
                trusted,
                untrusted,
                allow_zero_conf_shielding,
                &thread_authority,
            )
        },
    )? {
        Some(summary) => summary,
        None => return Ok(std::ptr::null_mut()),
    };

    // Phase resolution keyed on the engine's `is_recovering` (its fail-safe latch already
    // applied — terminal states force NOT-recovering).
    let is_recovering = snap.is_recovering == 1;
    let recovery_nets = if is_recovering {
        read_recovery_nets(&handle.inner.wallet_db_path)?
    } else {
        std::collections::HashMap::new()
    };

    // ── per-account balances ────────────────────────────────────────────────────────────
    let balances: Vec<_> = summary.account_balances().iter().collect();
    let acc_array =
        env.new_object_array(balances.len() as i32, JNI_ACCOUNT_BALANCE, JObject::null())?;

    for (i, (account_uuid, balance)) in balances.into_iter().enumerate() {
        env.with_local_frame(16, |env| -> anyhow::Result<()> {
            let uuid = account_uuid.expose_uuid();
            let uuid_bytes = uuid.as_bytes();

            let obj = if is_recovering {
                // The pool-agnostic recovery net cannot establish a pool's spendable balance.
                // Report it as watch-only value in the collapsed Orchard bucket; `total()` == net.
                // ironwood is reported as a zero pool here deliberately (not a forward-field gap):
                // the recovery net comes from `ext_slipstream_v_recovery_balance`
                // (core/src/reconcile.rs:96-103), which sums pool-agnostic
                // `v_transactions.account_balance_delta` — ironwood value is already folded into that
                // single collapsed net, so surfacing it again as a pool object would double-count it.
                let net = recovery_nets.get(uuid_bytes).copied().unwrap_or(0);
                let sapling = pool_balance(env, 0, 0, 0, 0, 0)?;
                // A pool-agnostic recovery net cannot establish authority for its individual outputs.
                let orchard = pool_balance(env, 0, 0, 0, 0, net.max(0))?;
                let ironwood = pool_balance(env, 0, 0, 0, 0, 0)?;
                let transparent = crate::encode_pool_balance(
                    env,
                    &zcash_client_backend::data_api::Balance::ZERO,
                )?;
                let scripts =
                    env.new_object_array(0, crate::JNI_SCRIPT_BALANCE, JObject::null())?;
                account_balance(
                    env,
                    uuid_bytes,
                    &sapling,
                    &orchard,
                    &ironwood,
                    0,
                    &transparent,
                    &scripts,
                )?
            } else {
                let sapling = pool_balance(
                    env,
                    zat(balance.sapling_balance().spendable_value()),
                    zat(balance.sapling_balance().change_pending_confirmation()),
                    zat(balance.sapling_balance().value_pending_spendability()),
                    zat(balance.sapling_balance().locked_value()),
                    zat(balance.sapling_balance().watch_only_value()),
                )?;
                let orchard = pool_balance(
                    env,
                    zat(balance.orchard_balance().spendable_value()),
                    zat(balance.orchard_balance().change_pending_confirmation()),
                    zat(balance.orchard_balance().value_pending_spendability()),
                    zat(balance.orchard_balance().locked_value()),
                    zat(balance.orchard_balance().watch_only_value()),
                )?;
                // Ironwood is read with the same `zcash_client_backend` accessors the mainline
                // `encode_account_balance` uses (`balance.ironwood_balance()`, lib.rs:1647-1651), so
                // the migrated Orchard→Ironwood funds recorded in the wallet DB surface here.
                let ironwood = pool_balance(
                    env,
                    zat(balance.ironwood_balance().spendable_value()),
                    zat(balance.ironwood_balance().change_pending_confirmation()),
                    zat(balance.ironwood_balance().value_pending_spendability()),
                    zat(balance.ironwood_balance().locked_value()),
                    zat(balance.ironwood_balance().watch_only_value()),
                )?;
                let unshielded = zat(crate::transparent_total(balance));
                let transparent = crate::encode_pool_balance(env, &balance.unshielded_balance())?;
                let scripts = crate::encode_script_balances(env, balance, &network)?;
                account_balance(
                    env,
                    uuid_bytes,
                    &sapling,
                    &orchard,
                    &ironwood,
                    unshielded,
                    &transparent,
                    &scripts,
                )?
            };
            env.set_object_array_element(&acc_array, i as i32, &obj)?;
            Ok(())
        })?;
    }

    // ── scan / recovery progress ────────────────────────────────────────────────────────
    // Diagnostics only — the blessed UI progress is snapshot.progressPermille.
    let scan = summary.progress().scan();
    let scan_obj = scan_progress(env, *scan.numerator(), *scan.denominator())?;
    let recovery_obj = match summary.progress().recovery() {
        Some(r) => scan_progress(env, *r.numerator(), *r.denominator())?,
        None => JObject::null(),
    };

    // ── heights + subtree indices ───────────────────────────────────────────────────────
    let chain_tip = i64::from(u32::from(summary.chain_tip_height()));
    let fully_scanned = i64::from(u32::from(summary.fully_scanned_height()));
    let next_sapling = summary.next_sapling_subtree_index() as i64;
    let next_orchard = summary.next_orchard_subtree_index() as i64;
    // `next_ironwood_subtree_index()` is present in the linked summary type (the mainline
    // `encode_wallet_summary` reads it, lib.rs:1727), reported as a plain long like sapling/orchard.
    let next_ironwood = summary.next_ironwood_subtree_index() as i64;

    let summary_obj = env.new_object(
        JNI_WALLET_SUMMARY,
        WALLET_SUMMARY_CTOR,
        &[
            // `(&array).into()` (not `JValue::Object`) matches the upstream backend-lib's
            // proven form for the newtype array/byte-array wrappers (lib.rs:1588,1644).
            (&acc_array).into(),
            JValue::Long(chain_tip),
            JValue::Long(fully_scanned),
            JValue::Object(&scan_obj),
            JValue::Object(&recovery_obj),
            JValue::Long(next_sapling),
            JValue::Long(next_orchard),
            JValue::Long(next_ironwood),
        ],
    )?;
    Ok(summary_obj.into_raw())
}

/// Primes synchronously; otherwise serves the authority-scoped cache and schedules at most one
/// detached refresh at a boundary or idle TTL. The read must never create a missing wallet file.
fn cached_summary(
    handle: &JniSlipstreamHandle,
    ranges_completed: u64,
    state: u8,
    authority: &SpendAuthority<AccountUuid>,
    walk: impl FnOnce() -> anyhow::Result<Option<WalletSummary<AccountUuid>>> + Send + 'static,
) -> anyhow::Result<Option<WalletSummary<AccountUuid>>> {
    let cached = handle
        .summary_cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|entry| entry.for_authority(authority));
    match cached {
        None => {
            let walked = walk()?;
            if let Some(ref summary) = walked {
                *handle
                    .summary_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(SummaryCacheEntry {
                    captured_at: Instant::now(),
                    ranges_completed,
                    state,
                    summary: summary.clone(),
                    authority: authority.clone(),
                });
            }
            Ok(walked)
        }
        Some(entry) => {
            let boundary_crossed =
                ranges_completed != entry.ranges_completed || state != entry.state;
            let idle_ttl_due = state != 1 && entry.captured_at.elapsed() >= SUMMARY_IDLE_TTL;
            if (boundary_crossed || idle_ttl_due)
                && !handle.summary_refresh_inflight.swap(true, Ordering::SeqCst)
            {
                let cache = Arc::clone(&handle.summary_cache);
                let inflight = Arc::clone(&handle.summary_refresh_inflight);
                let authority = authority.clone();
                std::thread::spawn(move || {
                    if let Ok(Some(summary)) = walk() {
                        *cache.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(SummaryCacheEntry {
                                captured_at: Instant::now(),
                                ranges_completed,
                                state,
                                summary,
                                authority,
                            });
                    }
                    inflight.store(false, Ordering::SeqCst);
                });
            }
            Ok(Some(entry.summary))
        }
    }
}

/// Builds the ZIP-315 confirmations policy from the three flattened scalars (the JNI binding
/// contract §3.9): `(0, 0, _)` selects the defaults `{3, 10, true}`; `trusted == 0 &&
/// untrusted != 0` is a validation error; otherwise `trusted` must be `<= untrusted`.
fn build_policy(
    trusted: u32,
    untrusted: u32,
    allow_zero_conf_shielding: bool,
) -> anyhow::Result<ConfirmationsPolicy> {
    if trusted == 0 && untrusted == 0 {
        Ok(ConfirmationsPolicy::default())
    } else {
        let t = NonZeroU32::new(trusted).ok_or_else(|| {
            anyhow!(
                "trustedConfirmations must be nonzero unless both confirmations are zero (defaults)"
            )
        })?;
        let u = NonZeroU32::new(untrusted)
            .ok_or_else(|| anyhow!("untrustedConfirmations must be nonzero"))?;
        ConfirmationsPolicy::new(t, u, allow_zero_conf_shielding)
            .map_err(|_| anyhow!("trustedConfirmations must be <= untrustedConfirmations"))
    }
}

/// One upstream `get_wallet_summary` walk — the expensive read the E-1 cache rations. Opens a
/// read-only `WalletDb` over the caller's `rng`, without creating a missing wallet,
/// and returns the summary, or `None` for "no balance data yet". Takes
/// the raw confirmations scalars (all `Copy`) so it is callable both synchronously and from the
/// background refresh thread.
fn walk_summary(
    rng: impl CryptoRng,
    db_path: &Path,
    network: impl zcash_protocol::consensus::Parameters,
    trusted: u32,
    untrusted: u32,
    allow_zero_conf_shielding: bool,
    authority: &SpendAuthority<AccountUuid>,
) -> anyhow::Result<Option<WalletSummary<AccountUuid>>> {
    let policy = build_policy(trusted, untrusted, allow_zero_conf_shielding)?;
    let conn = open_summary_connection(db_path)?;
    rusqlite::vtab::array::load_module(&conn)?;
    let db = WalletDb::from_connection(conn, network, SystemClock, rng);
    db.get_wallet_summary(policy, authority)
        .map_err(|e| anyhow!("get_wallet_summary: {e}"))
}

fn open_summary_connection(db_path: &Path) -> anyhow::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| anyhow!("open wallet summary db: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// A signed zatoshi i64 from any balance component (mirrors backend-lib:
/// `ZatBalance::from(<Zatoshis>).into()`).
fn zat<T>(v: T) -> i64
where
    ZatBalance: From<T>,
{
    i64::from(ZatBalance::from(v))
}

fn pool_balance<'local>(
    env: &mut JNIEnv<'local>,
    spendable: i64,
    change_pending: i64,
    value_pending: i64,
    locked: i64,
    watch_only: i64,
) -> anyhow::Result<JObject<'local>> {
    Ok(env.new_object(
        JNI_POOL_BALANCE,
        POOL_BALANCE_CTOR,
        &[
            JValue::Long(spendable),
            JValue::Long(change_pending),
            JValue::Long(value_pending),
            JValue::Long(locked),
            JValue::Long(watch_only),
        ],
    )?)
}

fn account_balance<'local>(
    env: &mut JNIEnv<'local>,
    uuid: &[u8; 16],
    sapling: &JObject,
    orchard: &JObject,
    ironwood: &JObject,
    unshielded: i64,
    transparent: &JObject,
    scripts: &JObject,
) -> anyhow::Result<JObject<'local>> {
    let uuid_arr = env.byte_array_from_slice(uuid)?;
    Ok(env.new_object(
        JNI_ACCOUNT_BALANCE,
        ACCOUNT_BALANCE_CTOR,
        &[
            // `(&byte_array).into()` — the backend-lib-proven form (lib.rs:1588).
            (&uuid_arr).into(),
            JValue::Object(sapling),
            JValue::Object(orchard),
            JValue::Object(ironwood),
            JValue::Long(unshielded),
            JValue::Object(transparent),
            JValue::Object(scripts),
        ],
    )?)
}

fn scan_progress<'local>(
    env: &mut JNIEnv<'local>,
    numerator: u64,
    denominator: u64,
) -> anyhow::Result<JObject<'local>> {
    Ok(env.new_object(
        JNI_SCAN_PROGRESS,
        SCAN_PROGRESS_CTOR,
        &[
            JValue::Long(numerator as i64),
            JValue::Long(denominator as i64),
        ],
    )?)
}

/// Reads the engine-owned `ext_slipstream_v_recovery_balance` view into a per-account net map
/// (`account_uuid` blob → Σ fully-reconciled tx deltas), via `slipstream_core::reconcile`'s
/// own accessor rather than a locally hand-rolled query — the view name is an implementation
/// detail of the pinned engine crate, not a contract this crate should duplicate. Its own
/// read-only rusqlite connection with `busy_timeout` 5 s (concurrent with the engine writer;
/// HOSTING.md §7.3). Verbatim in behavior from the C-ABI recovery branch (rust/src/lib.rs:5465).
fn read_recovery_nets(
    db_path: &std::path::Path,
) -> anyhow::Result<std::collections::HashMap<[u8; 16], i64>> {
    let conn = open_summary_connection(db_path)?;
    let rows = slipstream_core::reconcile::recovery_balances(&conn)
        .map_err(|e| anyhow!("recovery balance query: {e}"))?;
    let mut nets: std::collections::HashMap<[u8; 16], i64> = std::collections::HashMap::new();
    for (uuid, net) in rows {
        if let Ok(uuid16) = <[u8; 16]>::try_from(uuid.as_slice()) {
            nets.insert(uuid16, net);
        }
    }
    Ok(nets)
}

// Hermetic host tests for policy validation and authority-scoped caching.
#[cfg(test)]
mod tests {
    use super::*;

    struct SummaryTestDir(std::path::PathBuf);

    impl SummaryTestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "slipstream-summary-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn db_path(&self) -> std::path::PathBuf {
            self.0.join("data.db")
        }

        fn files(&self) -> Vec<std::path::PathBuf> {
            ["data.db", "data.db-wal", "data.db-shm", "data.db-journal"]
                .map(|name| self.0.join(name))
                .to_vec()
        }
    }

    impl Drop for SummaryTestDir {
        fn drop(&mut self) {
            for file in self.files() {
                let _ = std::fs::remove_file(file);
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn summary_connection_reads_funded_wallet_without_write_access() {
        use crate::send_max::tests::{NOTE_VALUE, Received, ironwood_active_network, wallet_with};
        use zcash_client_backend::data_api::Account;

        let wallet = wallet_with(ironwood_active_network(), &[Received::Orchard(NOTE_VALUE)]);
        let account = wallet.test_account().unwrap().id();
        let dir = SummaryTestDir::new();
        let path = dir.db_path();
        wallet
            .wallet()
            .conn()
            .execute("VACUUM INTO ?1", [&path.to_str().unwrap()])
            .unwrap();
        let conn = open_summary_connection(&path).unwrap();
        assert!(conn.is_readonly("main").unwrap());
        assert!(
            conn.execute_batch("CREATE TABLE summary_must_not_write (id INTEGER)")
                .is_err()
        );
        drop(conn);
        let summary = walk_summary(
            crate::system_rng(),
            &path,
            *wallet.network(),
            0,
            0,
            true,
            &crate::spend_authority::all_derived_pools(account),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            summary.account_balances()[&account]
                .orchard_balance()
                .spendable_value(),
            zcash_protocol::value::Zatoshis::const_from_u64(NOTE_VALUE),
        );
    }

    #[test]
    fn detached_idle_refresh_cannot_recreate_wallet_after_close_and_delete() {
        use crate::send_max::tests::{NOTE_VALUE, Received, ironwood_active_network, wallet_with};
        use std::sync::{Barrier, mpsc};
        use zcash_client_backend::data_api::Account;

        let wallet = wallet_with(ironwood_active_network(), &[Received::Orchard(NOTE_VALUE)]);
        let account = wallet.test_account().unwrap().id();
        let authority = crate::spend_authority::all_derived_pools(account);
        let summary = wallet
            .wallet()
            .get_wallet_summary(ConfirmationsPolicy::default(), &authority)
            .unwrap()
            .unwrap();
        let dir = SummaryTestDir::new();
        let path = dir.db_path();
        wallet
            .wallet()
            .conn()
            .execute("VACUUM INTO ?1", [&path.to_str().unwrap()])
            .unwrap();
        let mut handle =
            super::super::tests::handle_in(slipstream_core::ffi_handle::SyncState::Idle);
        handle.inner.wallet_db_path = path.clone();
        *handle.summary_cache.lock().unwrap() = Some(SummaryCacheEntry {
            captured_at: Instant::now() - SUMMARY_IDLE_TTL,
            ranges_completed: 0,
            state: 0,
            summary,
            authority,
        });
        let release = Arc::new(Barrier::new(2));
        let worker_release = Arc::clone(&release);
        let (arrived, before_open) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let network = *wallet.network();
        let query_path = path.clone();
        let equivalent = crate::spend_authority::all_derived_pools(account);
        let query_authority = equivalent.clone();
        assert!(
            cached_summary(&handle, 0, 0, &equivalent, move || {
                arrived.send(()).unwrap();
                worker_release.wait();
                let walked = walk_summary(
                    crate::system_rng(),
                    &query_path,
                    network,
                    0,
                    0,
                    true,
                    &query_authority,
                );
                finished.send(walked.is_err()).unwrap();
                walked
            })
            .unwrap()
            .is_some()
        );
        before_open.recv_timeout(Duration::from_secs(10)).unwrap();
        // The stopped handle has no runtime task; free drops this same native owner.
        drop(handle);
        for file in dir.files() {
            if file.exists() {
                std::fs::remove_file(file).unwrap();
            }
        }
        release.wait();
        assert!(result.recv_timeout(Duration::from_secs(10)).unwrap());
        for file in dir.files() {
            assert!(
                !file.exists(),
                "detached summary recreated {}",
                file.display()
            );
        }
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn cached_balances_cannot_be_reused_under_a_changed_authority() {
        use crate::send_max::tests::{NOTE_VALUE, Received, ironwood_active_network, wallet_with};
        use zcash_client_backend::data_api::Account as _;

        let wallet = wallet_with(ironwood_active_network(), &[Received::Orchard(NOTE_VALUE)]);
        let account = wallet.test_account().unwrap().id();
        let held = crate::spend_authority::all_derived_pools(account);
        let revoked = SpendAuthority::none();
        let summary = |authority: &SpendAuthority<AccountUuid>| {
            wallet
                .wallet()
                .get_wallet_summary(ConfirmationsPolicy::default(), authority)
                .unwrap()
                .unwrap()
        };
        let cache = SummaryCacheEntry {
            captured_at: Instant::now(),
            ranges_completed: 1,
            state: 3,
            summary: summary(&held),
            authority: held.clone(),
        };
        assert!(
            cache
                .for_authority(&crate::spend_authority::all_derived_pools(account))
                .is_some()
        );
        assert!(cache.for_authority(&revoked).is_none());
        let watch_only = SummaryCacheEntry {
            summary: summary(&revoked),
            authority: revoked.clone(),
            ..cache
        };
        let current = watch_only.for_authority(&revoked).unwrap();
        let orchard = current.summary.account_balances()[&account].orchard_balance();
        assert_eq!(
            orchard.spendable_value(),
            zcash_protocol::value::Zatoshis::ZERO
        );
        assert_eq!(
            orchard.watch_only_value(),
            zcash_protocol::value::Zatoshis::const_from_u64(NOTE_VALUE)
        );
        assert!(watch_only.for_authority(&held).is_none());
    }

    #[test]
    fn build_policy_both_zero_uses_the_zip_315_defaults() {
        let policy = build_policy(0, 0, true).expect("both-zero must succeed with defaults");
        assert_eq!(policy, ConfirmationsPolicy::default());
    }

    #[test]
    fn build_policy_trusted_zero_untrusted_nonzero_is_an_error() {
        assert!(build_policy(0, 5, true).is_err());
    }

    #[test]
    fn build_policy_trusted_above_untrusted_is_an_error() {
        assert!(build_policy(10, 3, true).is_err());
    }
}
