//! Session lifecycle for `zcash_voting`'s `RoundExecutor`/`RoundDriver`.
//!
//! A "round session" binds one open [`VotingDbHandle`](super::db::VotingDbHandle)'s
//! wallet scope to one voting round: its proposal roster, hotkey, chain
//! endpoints, helper fleet, and vote-tree node fleet. `openRoundSessionNative`
//! constructs a [`voting::RoundExecutor`] wired to Task 1's [`ZodlVotingRoute`]
//! (via [`voting::HyperTransport`]) and registers it here under a `jlong`
//! handle, following `db.rs`'s `DB_REGISTRY`/`next_handle`/`db_from_handle`
//! pattern exactly. `runRoundNative` then drives that executor with a
//! [`voting::RoundDriver`] until the round is quiescent.
//!
//! Deliberately absent: an `access_mutex` like `VotingDbHandle`'s. The
//! executor and driver own their own per-bundle/per-round locking internally
//! (`RoundExecutor`'s doc comment: "Delegation steps lock per bundle so
//! bundles prove concurrently; chain and share steps lock per round."), so
//! wrapping every session JNI export in the legacy DB access lock would only
//! add contention, not correctness. See the `round_session_handles_are_send_and_sync`
//! test below.

use std::num::NonZeroUsize;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, Ordering};

use super::db::db_from_handle;
use super::helpers::*;
use super::route::{
    ServerKind, TorUse, ZodlOhttpRoute, ZodlVotingRoute, ohttp_on_for, retain_carried, rides_ohttp,
};
use super::*;
use crate::ohttp_config::installed_third_party_hosts;
use crate::ohttp_hosts::HostLists;

use super::wallet_access::AuthorizedVotingWalletOpener;
use tor_rtcompat::{PreferredRuntime, ToplevelBlockOn};
use zcash_client_backend::data_api::spend_authority::SpendAuthority;
use zcash_client_sqlite::AccountUuid;
use zeroize::Zeroizing;

type AuthorizedPipeline = Arc<voting::DelegationPipeline<AuthorizedVotingWalletOpener>>;

use voting::{
    BallotIntent, ChainAdvancePolicy, ChainSubmissionClientConfig, ChainSubmissionControl,
    DirectRoute, HelperClient, HelperHealth, HelperTransport, HyperTransport,
    NoopRoundDriveReporter, ProgressBaseline, ProposalRosterEntry, RoundBinding, RoundDriveEvent,
    RoundDrivePolicy, RoundDriveReporter, RoundDriveReporterBridge, RoundDriver, RoundExecutor,
    RoundHostContext, RoundHostSourceBridge, RouteFuture, RouteHttp, RouteRequest,
};

use crate::tor::TorRuntime;

/// Route a round session's transport picks per-open, based on Tor status and
/// server type:
/// - Tor ON: [`SessionRoute::Tor`] (ZodlVotingRoute via TorRuntime)
/// - Tor OFF + predefined server + OHTTP-eligible: [`SessionRoute::Ohttp`]
/// - Tor OFF + custom server: [`SessionRoute::Direct`] (clearnet)
///
/// OHTTP-eligible means the destination host appears in the gateway's BACKENDS
/// list (exact match, case-insensitive). The gateway allowlist includes predefined
/// vote servers and PIR endpoints. Custom user-added servers (pinnedSource field)
/// never route through OHTTP by design (user decision to use a custom endpoint
/// implies accepting direct routing).
///
/// Delegating [`RouteHttp`] through this enum -- rather than making
/// [`SessionTransport`] a trait object -- keeps it a concrete type, so the
/// crate's blanket `ChainTransport`/`HelperTransport`/PIR `Transport` impls
/// for `HyperTransport<R: RouteHttp>` apply without any further casting.
pub(super) enum SessionRoute {
    Tor(ZodlVotingRoute),
    Ohttp(ZodlOhttpRoute),
    Direct(DirectRoute),
}

impl RouteHttp for SessionRoute {
    fn execute<'a>(
        &'a self,
        request: RouteRequest<'a>,
        on_dispatch: &'a (dyn Fn() + Send + Sync),
    ) -> RouteFuture<'a> {
        match self {
            SessionRoute::Tor(route) => route.execute(request, on_dispatch),
            SessionRoute::Ohttp(route) => route.execute(request, on_dispatch),
            SessionRoute::Direct(route) => route.execute(request, on_dispatch),
        }
    }

    fn hook_precedes_connection_setup(&self) -> bool {
        match self {
            SessionRoute::Tor(route) => route.hook_precedes_connection_setup(),
            SessionRoute::Ohttp(route) => route.hook_precedes_connection_setup(),
            SessionRoute::Direct(route) => route.hook_precedes_connection_setup(),
        }
    }

    fn enforces_connect_timeout(&self) -> bool {
        match self {
            SessionRoute::Tor(route) => route.enforces_connect_timeout(),
            SessionRoute::Ohttp(route) => route.enforces_connect_timeout(),
            SessionRoute::Direct(route) => route.enforces_connect_timeout(),
        }
    }
}

/// Wired transport type every round session uses: Task 1's Tor-backed
/// [`ZodlVotingRoute`] under the crate's shared [`HyperTransport`] adapter,
/// wrapped in an `Arc` so the same transport instance backs both the chain
/// submission client (inside [`RoundExecutor`]) and the [`HelperClient`] built
/// alongside it. `HyperTransport<R>` implements `ChainTransport` and
/// `HelperTransport` directly (not `Arc<HyperTransport<R>>>`), but
/// `zcash_voting`'s `ChainTransport` has a blanket `impl<T: ChainTransport>
/// ChainTransport for Arc<T>`, so `RoundExecutor::with_transport` accepts the
/// shared `Arc` too -- that blanket impl is what makes sharing one transport
/// between the chain client and the helper client possible at all. This is
/// the task brief's one open question resolved by reading the crate: the
/// brief's code sketch types the field as `RoundExecutor<HyperTransport<
/// ZodlVotingRoute>>` (unwrapped), which cannot be shared with a
/// `HelperClient::new(transport: Arc<dyn HelperTransport>, ..)` at the same
/// time without either constructing two independent transports (defeating the
/// brief's "shared between the executor's chain transport and a HelperClient"
/// requirement) or this `Arc` wrapping.
// Tor-optional design (mirrors the pre-4.0 architecture's settings-based Tor
// behavior): the route picked at `openRoundSessionNative` time is real Tor
// (`ZodlVotingRoute`) whenever the caller had a live Tor runtime to hand in,
// and plain HTTP (`DirectRoute`) only as the explicit fallback when Tor is
// disabled/unavailable -- see `SessionRoute` above. Never a silent fallback
// while Tor is actually enabled: the choice is made once, explicitly, at
// session-open time from `resolve_tor_runtime`'s own result.
type SessionTransport = Arc<HyperTransport<SessionRoute>>;

/// One open round session: a bound [`RoundExecutor`] plus its cancellation/
/// operation-epoch control, plus the per-round host inputs
/// `runRoundNative` needs to build a fresh [`RoundHostContext`] on every call
/// (helper fleet, vote-tree node fleet, and ceremony/vote-end timing -- see
/// the doc comment on `openRoundSessionNative` for why these are captured
/// here rather than passed again on every `runRoundNative` call).
pub(super) struct RoundSessionHandle {
    executor: RoundExecutor<SessionTransport>,
    control: ChainSubmissionControl,
    configured_helper_urls: Vec<String>,
    vote_tree_node_urls: Vec<String>,
    ceremony_start_seconds: Option<u64>,
    vote_end_time_seconds: Option<u64>,
    // Task 6 additions, both captured once at session open rather than
    // re-derived per `runRoundNative` call:
    //
    // - `round_id`: `build_delegation_step_inputs` needs the round's
    //   persisted `VotingRoundParams`, which `runRoundNative`'s glue loads by
    //   round id; the session already binds one round for its lifetime (see
    //   `openRoundSessionNative`'s `RoundBinding`), so this mirrors that
    //   binding rather than asking the JNI caller to repeat it.
    // - `transport`: the same `Arc<HyperTransport<ZodlVotingRoute>>` already
    //   wired into `executor`/`helper_client`, reused unmodified as the PIR
    //   fleet's `Arc<dyn voting::Transport>` so delegation PIR traffic rides
    //   the same Tor-backed transport as everything else this session does,
    //   rather than opening a second one.
    round_id: String,
    transport: SessionTransport,
    // The gateway host lists the session opened under, when it rides the OHTTP route (Tor off, predefined
    // servers, OHTTP on for the network): the PIR endpoints of a delegation are reduced to the ones they
    // carry when `runRoundNative` receives them. `None` for every other route.
    ohttp_lists: Option<Arc<HostLists>>,
    network: voting::types::Network,
    // Cached so `getKeystoneSigningRequestsNative` (in `delegation.rs`) can
    // call `DelegationPipeline::keystone_request` on the *same* pipeline
    // instance a delegation-enabled `runRoundNative` pass already built,
    // instead of constructing (and re-validating against the wallet DB) a
    // redundant second one. Populated the first time `runRoundNative` is
    // called with non-null `delegation_inputs`; `None` until then.
    delegation_pipeline: Mutex<Option<(AuthorizedPipeline, SpendAuthority<AccountUuid>)>>,
}

static NEXT_SESSION_HANDLE: AtomicI64 = AtomicI64::new(1);
static SESSION_REGISTRY: OnceLock<Mutex<HashMap<jlong, Arc<RoundSessionHandle>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<jlong, Arc<RoundSessionHandle>>> {
    SESSION_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_session_handle() -> anyhow::Result<jlong> {
    NEXT_SESSION_HANDLE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| anyhow!("round session handle space exhausted"))
}

impl RoundSessionHandle {
    /// The [`voting::DelegationPipeline`] a prior delegation-enabled
    /// `runRoundNative` call cached, if any. Read by `delegation.rs`'s
    /// `getKeystoneSigningRequestsNative` -- see the field's own doc comment
    /// on why the same instance is reused rather than rebuilt.
    pub(super) fn cached_delegation_pipeline(
        &self,
        authority: &SpendAuthority<AccountUuid>,
    ) -> anyhow::Result<Option<AuthorizedPipeline>> {
        let mut cached = self
            .delegation_pipeline
            .lock()
            .map_err(|_| anyhow!("round session delegation pipeline mutex poisoned"))?;
        if cached
            .as_ref()
            .is_some_and(|(_, held)| held.accounts() != authority.accounts())
        {
            *cached = None;
        }
        Ok(cached.as_ref().map(|(pipeline, _)| Arc::clone(pipeline)))
    }
}

pub(super) fn session_from_handle(handle: jlong) -> anyhow::Result<Arc<RoundSessionHandle>> {
    if handle <= 0 {
        return Err(anyhow!(
            "Round session handle must be positive, got {handle}"
        ));
    }

    registry()
        .lock()
        .map_err(|_| anyhow!("round session registry mutex poisoned"))?
        .get(&handle)
        .cloned()
        .ok_or_else(|| anyhow!("Round session handle is closed or unknown: {handle}"))
}

/// Resolves a `tor_runtime: jlong` JNI parameter to the live [`TorRuntime`] it
/// points at.
///
/// Same pointer-resolution pattern `lib.rs`'s `TorClient_httpGet` and friends
/// use (`std::ptr::with_exposed_provenance_mut` + `as_mut`), factored out here
/// since this module needs it twice (`openRoundSessionNative` to build the
/// session's route, `runRoundNative` to drive the async round-driver run).
///
/// # Safety
///
/// `tor_runtime` must be a live pointer previously returned by
/// `TorClient_createTorRuntime` and not yet freed by `TorClient_freeTorRuntime`
/// for the whole duration the caller uses the returned reference.
pub(super) unsafe fn resolve_tor_runtime<'a>(
    tor_runtime: jlong,
) -> anyhow::Result<&'a mut TorRuntime> {
    let ptr = std::ptr::with_exposed_provenance_mut::<TorRuntime>(tor_runtime as usize);
    unsafe { ptr.as_mut() }.ok_or_else(|| anyhow!("A Tor runtime is required"))
}

/// Resolves the routing strategy for a voting session based on Tor availability,
/// server type (custom vs predefined), and OHTTP eligibility.
///
/// Routing logic:
/// - Tor ON (valid tor_runtime pointer): [`SessionRoute::Tor`]
/// - Tor OFF + custom server: [`SessionRoute::Direct`] (user decision to use
///   custom endpoint implies accepting direct routing)
/// - Tor OFF + predefined server + OHTTP off for the wallet's network (the app
///   installed no OHTTP configuration for it): [`SessionRoute::Direct`], as with
///   a library without OHTTP
/// - Tor OFF + predefined server + OHTTP-eligible: [`SessionRoute::Ohttp`]
/// - Tor OFF + predefined server + NOT OHTTP-eligible: fails with error
///
/// This matches the app's `VotingApiProvider.resolveVoteRoute` privacy policy:
/// predefined servers with Tor OFF must go through OHTTP (fail closed if the
/// gateway cannot handle them), while custom servers route direct by design.
///
/// `endpoint_url` is checked only when Tor is OFF and `is_custom_server` is
/// false, to determine OHTTP eligibility. For custom servers or when Tor is
/// ON, the URL is ignored.
///
/// Factored out so `delegation.rs`'s PIR-fetching exports
/// (`precomputePirProofsNative`/`precomputeSnapshotBundlesNative`) can apply
/// the same policy to their own `tor_runtime: jlong` parameters as
/// `openRoundSessionNative` applies to chain/helper traffic -- see
/// `connect_pir_client` in `delegation.rs`. PIR exports pass the caller's
/// `is_custom_server` value and an appropriate `endpoint_url` from their own
/// fleet configuration.
///
/// # Safety
///
/// Same contract as [`resolve_tor_runtime`]: the only value it is sound to
/// pass for `tor_runtime` without a live Tor runtime is `0`. Any other value
/// must be a live pointer previously returned by `TorClient_createTorRuntime`
/// and not yet freed by `TorClient_freeTorRuntime`.
pub(super) fn resolve_session_route(
    tor_runtime: jlong,
    is_custom_server: bool,
    endpoint_url: &str,
    network: voting::types::Network,
) -> anyhow::Result<SessionRoute> {
    resolve_session_route_with(
        &installed_third_party_hosts(),
        tor_runtime,
        is_custom_server,
        endpoint_url,
        network,
    )
}

/// [`resolve_session_route`] for the gateway host `lists` the caller already read: a caller that also keeps
/// the servers the lists carry ([`retain_carried`]) reads them once, so that the servers kept and the route
/// are decided by the same configuration and lists, whatever is installed meanwhile. The route keeps `lists`.
///
/// # Safety
///
/// Same contract as [`resolve_session_route`].
pub(super) fn resolve_session_route_with(
    lists: &Arc<HostLists>,
    tor_runtime: jlong,
    is_custom_server: bool,
    endpoint_url: &str,
    network: voting::types::Network,
) -> anyhow::Result<SessionRoute> {
    match unsafe { resolve_tor_runtime(tor_runtime) } {
        Ok(tor_runtime) => Ok(SessionRoute::Tor(ZodlVotingRoute::new(tor_runtime))),
        Err(_) => {
            // Tor is OFF
            if is_custom_server {
                // Custom servers always use direct routing (user decision)
                Ok(SessionRoute::Direct(DirectRoute::new()))
            } else {
                if !ohttp_on_for(lists.networks(), network) {
                    // OHTTP off for this network: predefined servers are plain servers.
                    return Ok(SessionRoute::Direct(DirectRoute::new()));
                }
                // Predefined servers: try OHTTP, fail closed if the gateway's list does not carry it
                match ZodlOhttpRoute::new(lists, endpoint_url, network) {
                    Ok(ohttp_route) => Ok(SessionRoute::Ohttp(ohttp_route)),
                    Err(e) => Err(anyhow!(
                        "Cannot reach predefined vote server at {} with Tor disabled: {}",
                        endpoint_url,
                        e
                    )),
                }
            }
        }
    }
}

// A Tor-independent async executor, built once and reused, for
// `runRoundNative` to drive the round-driver on when the caller has no live
// Tor runtime to hand in (Tor disabled — see `SubmitVotesUseCase.kt`'s
// `getVotingTorRuntimeHandle()` call site, which passes `0` in that case
// instead of failing). Mirrors the pre-4.0 architecture's own behavior: Tor
// is optional there too, never a hard requirement for voting to function.
// `PreferredRuntime::create()` always builds a fresh runtime (per its own doc
// comment), independent of any Tor bootstrap/circuit state — this is the same
// `tor_rtcompat` executor type `TorRuntime::runtime()` itself returns
// (`&PreferredRuntime`), just not backed by a live Tor client. Only ever
// drives the round-driver's own async control flow, never HTTP dispatch --
// `SessionRoute::Direct` (plain `DirectRoute`) is what actually carries
// traffic in that case.
static FALLBACK_RUNTIME: OnceLock<PreferredRuntime> = OnceLock::new();

pub(super) fn fallback_runtime() -> anyhow::Result<&'static PreferredRuntime> {
    if let Some(rt) = FALLBACK_RUNTIME.get() {
        return Ok(rt);
    }
    let rt = PreferredRuntime::create()
        .map_err(|e| anyhow!("failed to create fallback async runtime: {e}"))?;
    Ok(FALLBACK_RUNTIME.get_or_init(|| rt))
}

pub(super) fn unix_now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// `seconds < 0` decodes to `None`; otherwise `Some(seconds as u64)`. Used for
/// `openRoundSessionNative`'s nullable `ceremony_start_seconds`/
/// `vote_end_time_seconds` parameters: a `jlong` sentinel rather than a boxed
/// `Long` JNI object, since these are Unix timestamps that are never
/// negative, matching the lightweight-sentinel style already used elsewhere
/// in this module (`NETWORK_ID_TESTNET`/`NETWORK_ID_MAINNET`) rather than
/// adding a `java.lang.Long` round trip for this input direction.
pub(super) fn optional_seconds(seconds: jlong) -> anyhow::Result<Option<u64>> {
    if seconds < 0 {
        Ok(None)
    } else {
        Ok(Some(jlong_to_u64(seconds, "seconds")?))
    }
}

fn proposal_roster(
    env: &mut JNIEnv<'_>,
    proposal_ids: &JIntArray<'_>,
    proposal_option_counts: &JIntArray<'_>,
) -> anyhow::Result<Vec<ProposalRosterEntry>> {
    let ids = java_int_array(env, proposal_ids, "proposal_ids")?;
    let counts = java_int_array(env, proposal_option_counts, "proposal_option_counts")?;
    if ids.len() != counts.len() {
        return Err(anyhow!(
            "proposal_ids and proposal_option_counts must have the same length, got {} and {}",
            ids.len(),
            counts.len()
        ));
    }
    ids.into_iter()
        .zip(counts)
        .map(|(proposal_id, num_options)| {
            Ok(ProposalRosterEntry {
                proposal_id: jint_to_u32(proposal_id, "proposal_ids[]")?,
                num_options: jint_to_u32(num_options, "proposal_option_counts[]")?,
            })
        })
        .collect()
}

/// Bridges [`RoundDriveEvent`]s to a Kotlin `RoundDriveProgressListener`
/// callback (`onRoundDriveProgress(String, String)` in `VotingRustBackend.kt`),
/// so `runRoundNative`'s ~100-second round-drive run isn't silent from the
/// UI's perspective (see `SubmitVotesUseCase.kt`'s `onProgress`). Mirrors
/// `progress.rs`'s `JniProgressReporter`/`progress_reporter_from_callback`
/// pattern -- attach-per-call, since `RoundDriveReporter`'s own doc comment
/// says it is "called from several concurrent bundle tasks", so a captured
/// `JNIEnv` from the original call would be unsound -- just bridging this
/// crate's `RoundDriveReporter` trait instead of the proving-only
/// `ProgressReporter` that file bridges.
///
/// `null` decodes to [`NoopRoundDriveReporter`] (no listener wired) rather
/// than failing -- the progress parameter is a Kotlin-side nicety, never
/// required for the round-drive to run.
fn round_drive_reporter_from_callback(
    env: &mut JNIEnv<'_>,
    callback: &JObject<'_>,
) -> anyhow::Result<Box<dyn RoundDriveReporter>> {
    if callback.is_null() {
        return Ok(Box::new(NoopRoundDriveReporter {}));
    }
    let vm = env.get_java_vm()?;
    let callback = env.new_global_ref(callback)?;
    Ok(Box::new(RoundDriveReporterBridge::new(
        move |event: RoundDriveEvent| {
            let (step, detail) = round_drive_event_step_and_json(event);
            match vm.attach_current_thread() {
                Ok(mut guard) => {
                    let env: &mut JNIEnv = &mut guard;
                    let (step_jstr, detail_jstr) =
                        match (env.new_string(&step), env.new_string(&detail)) {
                            (Ok(s), Ok(d)) => (s, d),
                            _ => return,
                        };
                    if let Err(e) = env.call_method(
                        callback.as_obj(),
                        "onRoundDriveProgress",
                        "(Ljava/lang/String;Ljava/lang/String;)V",
                        &[JValue::Object(&step_jstr), JValue::Object(&detail_jstr)],
                    ) {
                        let _ = env.exception_clear();
                        tracing::warn!("round drive progress callback failed: {e}");
                    }
                }
                Err(e) => tracing::warn!(
                    "attach_current_thread for round drive progress callback failed: {e}"
                ),
            }
        },
    )))
}

/// Splits a [`RoundDriveEvent`] into the `(step, detail)` pair `onRoundDriveProgress` carries.
///
/// `step` is the event's [`voting::wire::RoundDriveEventKind`] Debug name (e.g.
/// `"StepProgress"`), a quick-glance label a UI (or a logcat line) can group on. `detail` is
/// [`voting::wire::RoundDriveEventView`] -- the crate's own flattened, `Serialize`-derived
/// host-boundary projection of the event (bundle_index, proposal_id, proof_progress, ...) --
/// JSON-encoded, so a Kotlin listener can parse real structured fields instead of matching
/// substrings out of a `{:?}` debug dump (which is not a stable format and was never meant to
/// be parsed). Falls back to the previous `{:?}` dump only if the crate's own conversion fails
/// (`RoundDriveEvent` is `#[non_exhaustive]`; a future variant this crate version's `TryFrom`
/// doesn't yet cover would land here).
fn round_drive_event_step_and_json(event: RoundDriveEvent) -> (String, String) {
    let debug = format!("{event:?}");
    match voting::wire::RoundDriveEventView::try_from(event) {
        Ok(view) => {
            let step = format!("{:?}", view.kind);
            let detail = serde_json::to_string(&view).unwrap_or(debug);
            (step, detail)
        }
        Err(e) => {
            tracing::warn!("RoundDriveEventView::try_from failed: {e}");
            ("Unknown".to_string(), debug)
        }
    }
}

/// Opens a round session: binds a [`RoundExecutor`] to `round_id`'s roster and
/// hotkey, wires its chain-submission and helper transports through the given
/// Tor runtime (Task 1's [`ZodlVotingRoute`]), and registers it.
///
/// Deviates from the brief's `openRoundSessionNative` parameter list in two
/// ways, both explained in the brief's own text even though its "Produces"
/// signature line did not list them:
///
/// 1. `tor_runtime: jlong` -- required per the brief's Step 3 ("resolved from
///    a `tor_runtime: jlong` parameter this export must take"), just omitted
///    from the signature shown in "Produces".
/// 2. `configured_helper_urls`, `vote_tree_node_urls`, `ceremony_start_seconds`,
///    `vote_end_time_seconds` -- the brief's `runRoundNative` sketch builds a
///    `RoundHostContext` template from these ("helper/tree-node URLs,
///    ceremony_start_seconds/vote_end_time_seconds from round config already
///    authenticated app-side") but `runRoundNative`'s own listed signature
///    (`session_handle`, `tor_runtime`, `delegation_inputs`) has nowhere to
///    receive them. Since this "round config already authenticated app-side"
///    is round-scoped and known at the same time as `round_id`/the proposal
///    roster/`chain_endpoints`, capturing it here -- once, at session open --
///    is the natural reading: it matches `RoundHostContext`'s own doc
///    ("recomputed... per dispatch, not a value captured once") by treating
///    only `now_seconds` as truly per-dispatch, with everything else fixed for
///    the session's lifetime.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_openRoundSessionNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
    tor_runtime: jlong,
    round_id: JString<'local>,
    proposal_ids: JIntArray<'local>,
    proposal_option_counts: JIntArray<'local>,
    hotkey_secret: JByteArray<'local>,
    chain_endpoints: JObjectArray<'local>,
    operation_epoch: jlong,
    configured_helper_urls: JObjectArray<'local>,
    vote_tree_node_urls: JObjectArray<'local>,
    ceremony_start_seconds: jlong,
    vote_end_time_seconds: jlong,
    is_custom_server: jboolean,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let network = db.network;

        let round_id = java_string_to_rust(env, &round_id)?;
        let proposals = proposal_roster(env, &proposal_ids, &proposal_option_counts)?;
        let hotkey_secret =
            crate::utils::java_nullable_bytes_to_rust(env, &hotkey_secret)?.map(Zeroizing::new);
        let mut chain_endpoints = java_string_array(env, &chain_endpoints, "chain_endpoints")?;
        let mut configured_helper_urls =
            java_string_array(env, &configured_helper_urls, "configured_helper_urls")?;
        let mut vote_tree_node_urls =
            java_string_array(env, &vote_tree_node_urls, "vote_tree_node_urls")?;
        let ceremony_start_seconds = optional_seconds(ceremony_start_seconds)?;
        let vote_end_time_seconds = optional_seconds(vote_end_time_seconds)?;
        let operation_epoch = jlong_to_u64(operation_epoch, "operation_epoch")?;

        // `db.scoped(&db.wallet_id())` -- rather than a nonexistent public
        // accessor for `VotingDbHandle`'s private `Arc<VotingDb>` field --
        // is the same technique `RoundExecutor::with_transport`'s own
        // `freeze_wallet_scope` uses internally, so the handle it produces is
        // re-scoped again there regardless; this call just needs to produce
        // *some* valid, currently-selected-wallet-scoped `Arc<VotingDb>` to
        // hand in.
        let voting_db = Arc::new(
            db.scoped(&db.wallet_id())
                .map_err(|e| anyhow!("VotingDb::scoped: {}", e))?,
        );

        // SAFETY: see `resolve_session_route`'s doc comment.
        // Route selection:
        // - Tor ON: use Tor routing (privacy via Tor)
        // - Tor OFF + custom server: use direct routing (user decision)
        // - Tor OFF + predefined server: use OHTTP routing (privacy via gateway)
        //
        // When Tor is OFF and the server is predefined, the gateway's host list of the wallet's network
        // decides which of the session's servers it keeps: a server the list does not carry is left out (it
        // is reached through the gateway or not at all), and the open fails only when a kind is left
        // without any. It reaches no network: it decides by the list as it is held. PIR hosts are
        // filtered where they arrive (`runRoundNative`, and per call in `connect_pir_client`).
        let is_custom = is_custom_server != 0;

        // Read once: the servers kept and the route are decided by the same configuration and host lists,
        // whatever is installed meanwhile.
        let lists = installed_third_party_hosts();
        let rides_ohttp = rides_ohttp(
            lists.networks(),
            TorUse::of_runtime(tor_runtime),
            ServerKind::of_flag(is_custom),
            network,
        );
        if rides_ohttp {
            retain_carried(&lists, network, &mut chain_endpoints, "vote")?;
            retain_carried(&lists, network, &mut configured_helper_urls, "helper")?;
            retain_carried(&lists, network, &mut vote_tree_node_urls, "vote tree node")?;
        }

        let endpoint_sample = chain_endpoints
            .first()
            .ok_or_else(|| anyhow!("At least one chain_endpoint is required"))?;
        let route =
            resolve_session_route_with(&lists, tor_runtime, is_custom, endpoint_sample, network)?;
        let transport: SessionTransport = Arc::new(HyperTransport::with_route(route));
        let helper_client = HelperClient::new(
            Arc::clone(&transport) as Arc<dyn HelperTransport>,
            HelperHealth::default(),
        );

        let chain_config = ChainSubmissionClientConfig::for_network(network, chain_endpoints);
        let binding = RoundBinding {
            round_id: round_id.clone(),
            network,
            proposals,
            hotkey_secret,
        };
        let executor = RoundExecutor::with_transport(
            voting_db,
            Arc::clone(&transport),
            chain_config,
            helper_client,
        )
        .map_err(|e| anyhow!("RoundExecutor::with_transport: {}", e))?
        .with_binding(binding)
        .map_err(|e| anyhow!("RoundExecutor::with_binding: {}", e))?
        .with_tree_transport(transport.clone());

        let session = Arc::new(RoundSessionHandle {
            executor,
            control: ChainSubmissionControl::new(operation_epoch),
            configured_helper_urls,
            vote_tree_node_urls,
            ceremony_start_seconds,
            vote_end_time_seconds,
            round_id,
            transport,
            ohttp_lists: rides_ohttp.then_some(lists),
            network,
            delegation_pipeline: Mutex::new(None),
        });

        let handle = next_session_handle()?;
        registry()
            .lock()
            .map_err(|_| anyhow!("round session registry mutex poisoned"))?
            .insert(handle, session);

        Ok(handle)
    });
    unwrap_exc_or(&mut env, res, 0)
}

/// Removes a round session from the registry. No implicit chain cancellation:
/// a caller with a `runRoundNative` call in flight must `cancelRoundSessionNative`
/// first if it wants that run to stop early.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_closeRoundSessionNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    session_handle: jlong,
) {
    let res = catch_unwind(&mut env, |_| {
        if session_handle > 0 {
            registry()
                .lock()
                .map_err(|_| anyhow!("round session registry mutex poisoned"))?
                .remove(&session_handle);
        }
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_cancelRoundSessionNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    session_handle: jlong,
) {
    let res = catch_unwind(&mut env, |_| {
        let session = session_from_handle(session_handle)?;
        session.control.cancel();
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_setOperationEpochNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    session_handle: jlong,
    operation_epoch: jlong,
) {
    let res = catch_unwind(&mut env, |_| {
        let session = session_from_handle(session_handle)?;
        let operation_epoch = jlong_to_u64(operation_epoch, "operation_epoch")?;
        session.control.set_operation_epoch(operation_epoch);
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_getRoundPlanNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    session_handle: jlong,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let session = session_from_handle(session_handle)?;
        let plan = session
            .executor
            .plan()
            .map_err(|e| anyhow!("RoundExecutor::plan: {}", e))?;
        Ok(encode_round_plan(env, &plan)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, JObject::null().into_raw())
}

/// Records ballot decisions and returns the refreshed plan.
///
/// The brief left this export's non-handle parameter shape as
/// "`intents_json_or_array: ...`" for this task to resolve. Two parallel
/// arrays (`proposal_ids`, `choices`) mirror `openRoundSessionNative`'s
/// existing zipped-array convention for `ProposalRosterEntry` rather than
/// introducing a JSON parsing path for a shape this simple: `choices[i] < 0`
/// decodes to `Decision::Skipped` for `proposal_ids[i]`, matching
/// `optional_seconds`'s sentinel convention above (a real vote choice is
/// never negative).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_setBallotIntentsNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    session_handle: jlong,
    proposal_ids: JIntArray<'local>,
    choices: JIntArray<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let session = session_from_handle(session_handle)?;
        let proposal_ids = java_int_array(env, &proposal_ids, "proposal_ids")?;
        let choices = java_int_array(env, &choices, "choices")?;
        if proposal_ids.len() != choices.len() {
            return Err(anyhow!(
                "proposal_ids and choices must have the same length, got {} and {}",
                proposal_ids.len(),
                choices.len()
            ));
        }
        let intents = proposal_ids
            .into_iter()
            .zip(choices)
            .map(|(proposal_id, choice)| {
                let proposal_id = jint_to_u32(proposal_id, "proposal_ids[]")?;
                let decision = if choice < 0 {
                    voting::session::Decision::Skipped
                } else {
                    voting::session::Decision::Choice(jint_to_u32(choice, "choices[]")?)
                };
                Ok(BallotIntent {
                    proposal_id,
                    decision,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let plan = session
            .executor
            .set_ballot_intents(&intents)
            .map_err(|e| anyhow!("RoundExecutor::set_ballot_intents: {}", e))?;
        Ok(encode_round_plan(env, &plan)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, JObject::null().into_raw())
}

/// Drives the bound round to quiescence with a [`RoundDriver`], per the
/// brief's Ruling: `max_bundle_concurrency: 2` on [`RoundDrivePolicy`] (so one
/// bundle's chain/helper I/O can overlap another bundle's proof) paired with
/// `max_proof_concurrency: 1` on the per-dispatch [`RoundHostContext`] (so at
/// most one Halo2 proof is resident at a time) -- matching iOS's D6 for the
/// same device-memory-pressure reason. Both field names had to be confirmed
/// against the crate rather than assumed: `max_proof_concurrency` turned out
/// to live on `RoundHostContext` (already correctly referenced that way in the
/// brief's own code sketch), not on `RoundDrivePolicy` as the Ruling's prose
/// suggested when read in isolation -- `RoundDrivePolicy` has no
/// `max_proof_concurrency` field at all, only `max_bundle_concurrency:
/// NonZeroUsize`, `pending_repoll`, `failure_isolation`, `max_dispatches`, and
/// `progress_baseline` (`round_drive/policy.rs`). This task did not find or
/// wire a process-wide proving-pool `configureVotingNative`-style entry point
/// mirroring iOS's `max_active_heavy_jobs`; see the task report for why that
/// is flagged as a concern rather than fixed here.
///
/// `progress_baseline: ProgressBaseline::SelectedChoices` (default is `Run`):
/// the app's `SubmitVotesUseCase.runRoundWithBundleFailureRetry` re-invokes
/// this same export when a round ends in isolated, transient bundle failures
/// (commit `134528bb9`) -- and under `Run`, each such call's report/live
/// tally counts progress only against what THAT call's own plan still owed,
/// not the round as a whole. A 37-proposal round where 36 already succeeded
/// before a retry, leaving 1 outstanding, reports "1 of 1" for the retry
/// call; the app takes the last call's report as the round's final
/// `submittedProposalCount`, so it persisted "voted on 1 of 37" for a round
/// that genuinely finished all 37. `docs/migrating-to-v5.md` names this exact
/// tradeoff and recommends `SelectedChoices` for it verbatim: "Use
/// `RoundDrivePolicy::progress_baseline = ProgressBaseline::SelectedChoices`
/// if UI progress counts all selected votes across restarts; the default
/// `Run` counts work relative to this run." Our retry is effectively an
/// additional restart of the same round, which is exactly that case. Note
/// this is not retry-only: it changes the denominator/numerator for every
/// `runRoundNative` call, including the live per-`PlanRefreshed`-event
/// `VotingRoundWorkTally` that feeds the app's real-time progress bar on a
/// normal, non-retried round too -- not just the final `VotingRoundRunReport`.
///
/// `delegation_inputs` is `null` for a signer-less precompute-only pass or a
/// share-tracking-only pass (every step other than `Delegate`/
/// `AdvanceDelegation` tolerates `None` per `RoundHostContext::delegation`'s
/// own doc comment); otherwise it decodes to a real `DelegationStepInputs`
/// via `delegation_driver::delegation_step_inputs_from_jni`, which also
/// returns the concrete `DelegationPipeline` this call caches on the session
/// for `getKeystoneSigningRequestsNative` to reuse later (see
/// `RoundSessionHandle::delegation_pipeline`'s doc comment).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_runRoundNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    session_handle: jlong,
    tor_runtime: jlong,
    delegation_inputs: JObject<'local>,
    progress_listener: JObject<'local>,
    authority: JObjectArray<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let authority = crate::spend_authority::from_jni(env, &authority)?;
        let session = session_from_handle(session_handle)?;
        // Drop a pipeline built under another declaration before any cached stage can be reused.
        session.cached_delegation_pipeline(&authority)?;
        let reporter = round_drive_reporter_from_callback(env, &progress_listener)?;

        let delegation = if delegation_inputs.is_null() {
            None
        } else {
            let transport = Arc::clone(&session.transport) as Arc<dyn voting::Transport>;
            let (step_inputs, pipeline) =
                super::delegation_driver::delegation_step_inputs_from_jni(
                    env,
                    &delegation_inputs,
                    &session.round_id,
                    transport,
                    session
                        .ohttp_lists
                        .as_deref()
                        .map(|lists| (lists, session.network)),
                    &authority,
                )?;
            *session
                .delegation_pipeline
                .lock()
                .map_err(|_| anyhow!("round session delegation pipeline mutex poisoned"))? =
                Some((pipeline, authority.clone()));
            Some(step_inputs)
        };

        let template = RoundHostContext {
            configured_helper_urls: session.configured_helper_urls.clone(),
            now_seconds: unix_now_seconds(),
            ceremony_start_seconds: session.ceremony_start_seconds,
            vote_end_time_seconds: session.vote_end_time_seconds,
            vote_tree_node_urls: session.vote_tree_node_urls.clone(),
            delegation,
            chain_policy: ChainAdvancePolicy::default(),
            max_proof_concurrency: 1,
        };
        let host = RoundHostSourceBridge::new(move || {
            let mut ctx = template.clone();
            ctx.now_seconds = unix_now_seconds();
            ctx
        });
        let policy = RoundDrivePolicy {
            max_bundle_concurrency: NonZeroUsize::new(2).expect("2 is not zero"),
            progress_baseline: ProgressBaseline::SelectedChoices,
            ..RoundDrivePolicy::default()
        };

        // SAFETY: see `resolve_tor_runtime`'s doc comment. Used only to drive
        // the async `RoundDriver::run` future synchronously from this JNI
        // call (never for HTTP dispatch -- the session's own `SessionRoute`,
        // picked once at `openRoundSessionNative` time, is what carries
        // traffic; this executor selection is independent of that choice).
        //
        // Falls back to a Tor-independent executor (`fallback_runtime`) when
        // the caller has no live Tor runtime handle to pass (Tor disabled),
        // instead of failing the whole round-drive — mirrors the pre-4.0
        // architecture, where Tor was always optional.
        let resolved_tor_runtime = unsafe { resolve_tor_runtime(tor_runtime) };
        let report = match resolved_tor_runtime {
            Ok(tor_runtime) => tor_runtime.runtime().block_on(async {
                RoundDriver::new(&session.executor)
                    .with_policy(policy)
                    .run(&host, &session.control, reporter.as_ref())
                    .await
            }),
            Err(_) => fallback_runtime()?.block_on(async {
                RoundDriver::new(&session.executor)
                    .with_policy(policy)
                    .run(&host, &session.control, reporter.as_ref())
                    .await
            }),
        };

        Ok(encode_round_run_report(env, &report)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, JObject::null().into_raw())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both OHTTP networks configured with the example values for the calling test.
    fn configured() -> crate::ohttp_config::InstalledGuard {
        let guard = crate::ohttp_config::lock_installed();
        guard.set(Some(crate::ohttp_config::example::networks()));
        guard
    }

    #[test]
    fn predefined_servers_are_reached_directly_while_ohttp_is_off_for_the_network() {
        use voting::types::Network;
        let guard = crate::ohttp_config::lock_installed();
        let route = resolve_session_route(
            0,
            false,
            "https://voting.valargroup.dev/api",
            Network::Mainnet,
        )
        .expect("no configuration: direct");
        assert!(matches!(route, SessionRoute::Direct(_)));
        // Only testnet configured: a mainnet session stays direct, a testnet one rides OHTTP.
        guard.set(Some(
            zodl_ohttp_client::OhttpNetworks::new(
                None,
                Some(crate::ohttp_config::example::config(
                    crate::ohttp_config::example::TESTNET,
                )),
            )
            .unwrap(),
        ));
        let route = resolve_session_route(
            0,
            false,
            "https://voting.valargroup.dev/api",
            Network::Mainnet,
        )
        .expect("mainnet off: direct");
        assert!(matches!(route, SessionRoute::Direct(_)));
        let route = resolve_session_route(
            0,
            false,
            "https://voting.valargroup.dev/api",
            Network::Testnet,
        )
        .expect("testnet on: OHTTP");
        assert!(matches!(route, SessionRoute::Ohttp(_)));
        // With OHTTP on, an unsupported predefined host still fails closed.
        assert!(
            resolve_session_route(
                0,
                false,
                "https://unsupported.example.com/api",
                Network::Testnet
            )
            .is_err()
        );
    }

    #[test]
    fn round_session_handles_are_send_and_sync() {
        // A RoundSessionHandle must not embed a borrowed lock guard or
        // anything else that would make it non-Send/Sync -- verified at the
        // type level, matching this task's Global Constraints note that no
        // access_mutex wraps this session type.
        fn _assert_send_sync<T: Send + Sync>() {}
        _assert_send_sync::<RoundSessionHandle>();
    }

    #[test]
    fn optional_seconds_decodes_negative_as_none() {
        assert_eq!(optional_seconds(-1).expect("decodes"), None);
        assert_eq!(optional_seconds(0).expect("decodes"), Some(0));
        assert_eq!(
            optional_seconds(1_700_000_000).expect("decodes"),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn session_from_handle_rejects_nonpositive_handles() {
        assert!(session_from_handle(0).is_err());
        assert!(session_from_handle(-1).is_err());
    }

    #[test]
    fn session_from_handle_rejects_unknown_handle() {
        // A handle that was never issued by next_session_handle() (which
        // starts at 1 and only increments) must not resolve.
        assert!(session_from_handle(jlong::MAX).is_err());
    }

    #[test]
    fn resolve_session_route_tor_off_custom_server_uses_direct() {
        let _ohttp = configured();
        use voting::types::Network;
        // Custom servers with Tor OFF use direct routing (user decision to use
        // a custom endpoint implies accepting direct routing)
        let route = resolve_session_route(
            0,    // Tor OFF
            true, // is_custom_server
            "https://custom.example.com/api/vote",
            Network::Mainnet,
        )
        .expect("should succeed for custom server");
        assert!(matches!(route, SessionRoute::Direct(_)));
    }

    #[test]
    fn resolve_session_route_tor_off_predefined_ohttp_eligible_uses_ohttp() {
        let _ohttp = configured();
        use voting::types::Network;
        // Predefined servers with Tor OFF that are OHTTP-eligible use OHTTP routing
        let route = resolve_session_route(
            0,     // Tor OFF
            false, // is_custom_server (predefined)
            "https://voting.valargroup.dev/api/vote",
            Network::Mainnet,
        )
        .expect("should succeed for OHTTP-eligible predefined server");
        assert!(matches!(route, SessionRoute::Ohttp(_)));
    }

    #[test]
    fn resolve_session_route_tor_off_predefined_not_ohttp_eligible_fails() {
        let _ohttp = configured();
        use voting::types::Network;
        // Predefined servers with Tor OFF that are NOT OHTTP-eligible fail closed
        let result = resolve_session_route(
            0,     // Tor OFF
            false, // is_custom_server (predefined)
            "https://unsupported.example.com/api/vote",
            Network::Mainnet,
        );
        assert!(result.is_err());
        let err_msg = result.err().unwrap().to_string();
        assert!(err_msg.contains("Cannot reach predefined vote server"));
    }

    #[test]
    fn resolve_session_route_case_insensitive_host_matching() {
        let _ohttp = configured();
        use voting::types::Network;
        // Host comparison should be case-insensitive
        let route = resolve_session_route(
            0,
            false,
            "https://VOTING.valargroup.dev/api/vote",
            Network::Mainnet,
        )
        .expect("should handle uppercase host");
        assert!(matches!(route, SessionRoute::Ohttp(_)));

        let route = resolve_session_route(0, false, "https://Zvote.Zodl.Com/api", Network::Mainnet)
            .expect("should handle mixed-case host");
        assert!(matches!(route, SessionRoute::Ohttp(_)));
    }

    #[test]
    fn resolve_session_route_testnet_vs_mainnet_gateway() {
        let _ohttp = configured();
        use voting::types::Network;
        // Network parameter should select the correct gateway
        let mainnet_route = resolve_session_route(
            0,
            false,
            "https://voting.valargroup.dev/api",
            Network::Mainnet,
        )
        .expect("mainnet route should succeed");

        let testnet_route = resolve_session_route(
            0,
            false,
            "https://voting.valargroup.dev/api",
            Network::Testnet,
        )
        .expect("testnet route should succeed");

        // Both should be OHTTP but with different gateways
        assert!(matches!(mainnet_route, SessionRoute::Ohttp(_)));
        assert!(matches!(testnet_route, SessionRoute::Ohttp(_)));
    }

    #[test]
    fn resolve_session_route_tor_off_pir_endpoints_use_ohttp() {
        let _ohttp = configured();
        use voting::types::Network;
        // PIR endpoints with Tor OFF must route through OHTTP, never Direct.
        // This is the privacy guarantee: Tor-off predefined-server delegation
        // traffic must not expose the user's IP to PIR servers.
        let pir_endpoints = vec![
            "https://lb-pir-primary.valargroup.org/root",
            "https://lb-pir-backup.valargroup.org/api",
            "https://zpir-1.stardust.rest/pir",
        ];

        for endpoint in pir_endpoints {
            let route = resolve_session_route(
                0,     // Tor OFF
                false, // is_custom_server (predefined PIR endpoint)
                endpoint,
                Network::Mainnet,
            )
            .unwrap_or_else(|e| panic!("PIR endpoint {} should resolve to OHTTP: {}", endpoint, e));

            // Must be OHTTP, never Direct
            assert!(
                matches!(route, SessionRoute::Ohttp(_)),
                "PIR endpoint {} with Tor OFF must use SessionRoute::Ohttp, got {}",
                endpoint,
                match route {
                    SessionRoute::Tor(_) => "Tor",
                    SessionRoute::Ohttp(_) => "Ohttp",
                    SessionRoute::Direct(_) => "Direct",
                }
            );
        }
    }

    #[test]
    fn resolve_session_route_tor_off_pir_with_trailing_slash() {
        let _ohttp = configured();
        use voting::types::Network;
        // Host parsing must tolerate trailing slashes in URLs
        let route = resolve_session_route(
            0,
            false,
            "https://lb-pir-primary.valargroup.org/",
            Network::Mainnet,
        )
        .expect("should handle trailing slash");
        assert!(matches!(route, SessionRoute::Ohttp(_)));
    }

    #[test]
    fn resolve_session_route_tor_off_custom_server_pir_not_in_list_uses_direct() {
        let _ohttp = configured();
        use voting::types::Network;
        // Custom voting configs can have PIR endpoints that the gateway's host list does not carry.
        // With Tor OFF + is_custom_server=true, these must route to Direct (user decision
        // to use custom server), not fail closed. This is the privacy/usability tradeoff
        // for custom servers: user accepts direct routing by choosing a custom endpoint.
        let custom_pir_url = "https://custom-pir.example.com/api/pir";
        let route = resolve_session_route(
            0,    // Tor OFF
            true, // is_custom_server (from custom voting config)
            custom_pir_url,
            Network::Mainnet,
        )
        .expect("custom server PIR endpoint should resolve to Direct when Tor OFF");

        assert!(
            matches!(route, SessionRoute::Direct(_)),
            "Custom server PIR endpoint with Tor OFF must use Direct, got {}",
            match route {
                SessionRoute::Tor(_) => "Tor",
                SessionRoute::Ohttp(_) => "Ohttp",
                SessionRoute::Direct(_) => "Direct",
            }
        );
    }
}
