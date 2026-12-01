//! The third-party hosts an OHTTP gateway carries, and the lists that follow them.
//!
//! The gateway publishes the hosts it forwards to (vote servers, PIR endpoints) and refuses any
//! other with `403 unknown authority`. This module holds, for each configured network, a
//! [`ThirdPartyHosts`] of `zodl-ohttp-client`: the compiled [`BOOTSTRAP_THIRD_PARTY_HOSTS`] until the
//! gateway's own list was fetched, and that list after. It is the only place that compiles a host
//! list in; the Kotlin transport and the voting route both ask it.
//!
//! The lists belong to the installed configuration (`ohttp_config.rs`): they are built when it is
//! installed, so a list is only ever refreshed from the gateway of its own configuration.
//!
//! Nothing here sends anything. A refresh is sans-IO: the caller begins one, sends the request it
//! hands out over its own OHTTP transport, and ends it with the answer (or as failed). Nothing
//! refreshes by itself. A host that is not carried has no route: callers refuse it and never send
//! it another way. No function logs or returns a host list.

use std::ptr;
use std::sync::Arc;

use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JString},
    sys::{JNI_FALSE, jboolean, jint, jlong, jstring},
};
use zodl_ohttp_client::{
    HostListRefresh, Network, OhttpNetworks, RefreshOutcome, Response, ThirdPartyHosts,
    is_unknown_authority,
};

use crate::ohttp_config::installed_third_party_hosts;
use crate::utils::{
    catch_unwind, exception::unwrap_exc_or, java_bytes_to_rust, java_string_to_rust,
};

/// The third-party hosts a gateway is taken to carry until its own list was fetched: the vote
/// servers and PIR endpoints of the production voting configuration. Exact match only.
pub(crate) const BOOTSTRAP_THIRD_PARTY_HOSTS: &[&str] = &[
    // Vote servers
    "vote.zodl.com",
    "prod.vote-chain-primary.valargroup.org",
    "voting.valargroup.dev",
    "ru.zcash.space",
    // Two validators of the production vote chain that are reached by their sslip.io names: the
    // published dynamic voting config (`vote_servers`) lists them, the round driver sends to them.
    "147-182-192-212.sslip.io",
    "134-209-215-69.sslip.io",
    "mnval01.zcash.legends.sh",
    "zvote-1.stardust.rest",
    "zvote.zodl.com",
    "zvote.keplr.app",
    "zvote.zfnd.org",
    "v.ombie.cash",
    "svote.zcashlabs.com",
    "207-180-214-226.sslip.io",
    "vote.atlasstaking.com",
    "zvote.polkachu.com",
    "zvote.cros-nest.net",
    "vote.infra.cypherpunk.com",
    // PIR endpoints (delegation)
    "lb-pir-primary.valargroup.org",
    "lb-pir-backup.valargroup.org",
    "zpir-1.stardust.rest",
];

/// The host lists of the configured networks: one [`ThirdPartyHosts`] for each network that has an
/// OHTTP configuration, each built from the same bootstrap list and kept apart from the other.
///
/// The type holds no host name in its `Debug` output.
pub(crate) struct HostLists {
    networks: Arc<OhttpNetworks>,
    mainnet: Option<ThirdPartyHosts>,
    testnet: Option<ThirdPartyHosts>,
}

impl HostLists {
    /// A list from `bootstrap` for each network that `networks` configures.
    pub(crate) fn new(networks: Arc<OhttpNetworks>, bootstrap: &[&str]) -> Self {
        let build = |network: Network| {
            networks
                .get(network)
                .map(|_| ThirdPartyHosts::new(bootstrap.iter().copied()))
        };
        let mainnet = build(Network::Mainnet);
        let testnet = build(Network::Testnet);
        Self {
            networks,
            mainnet,
            testnet,
        }
    }

    /// The lists of the compiled bootstrap, for `networks`.
    pub(crate) fn bootstrapped(networks: Arc<OhttpNetworks>) -> Self {
        Self::new(networks, BOOTSTRAP_THIRD_PARTY_HOSTS)
    }

    /// The configuration these lists were built for.
    pub(crate) fn networks(&self) -> &Arc<OhttpNetworks> {
        &self.networks
    }

    /// The list of `network`, or `None` when the network has no OHTTP configuration (OHTTP is
    /// off for it, so no host is carried).
    pub(crate) fn hosts(&self, network: Network) -> Option<&ThirdPartyHosts> {
        match network {
            Network::Mainnet => self.mainnet.as_ref(),
            Network::Testnet => self.testnet.as_ref(),
        }
    }

    /// The gateway host of `network`, or `None` when the network has no OHTTP configuration. The
    /// gateway is reached through its OHTTP configuration; it is not part of the list.
    pub(crate) fn gateway_host(&self, network: Network) -> Option<&str> {
        self.networks
            .get(network)
            .map(|config| config.gateway_host())
    }

    /// The `:authority` to send a request for `host` with, in lower case, when the gateway of
    /// `network` carries `host`. `None` when it does not, and while OHTTP is off for the network.
    pub(crate) fn carried_authority(&self, network: Network, host: &str) -> Option<String> {
        self.hosts(network)?.carried_authority(host)
    }
}

impl std::fmt::Debug for HostLists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostLists")
            .field("mainnet", &self.mainnet.is_some())
            .field("testnet", &self.testnet.is_some())
            .finish()
    }
}

/// The network of the JNI `is_testnet` flag: `false` is mainnet.
fn network_of(is_testnet: jboolean) -> Network {
    if is_testnet == JNI_FALSE {
        Network::Mainnet
    } else {
        Network::Testnet
    }
}

/// A refresh updated the list held with the gateway's new one.
const REFRESH_UPDATED: jint = 0;
/// The gateway said its list is as the one held.
const REFRESH_NOT_MODIFIED: jint = 1;
/// The refresh failed or was refused, and the list held is kept.
const REFRESH_KEPT: jint = 2;
/// There was nothing to end: a null handle, or a refresh that another one superseded.
const REFRESH_SUPERSEDED: jint = 3;

/// The code `nativeThirdPartyFinishRefresh` and `nativeThirdPartyFailRefresh` answer. Mirrored by
/// `RustOhttpTool.kt`.
fn outcome_code(outcome: RefreshOutcome) -> jint {
    match outcome {
        RefreshOutcome::Updated => REFRESH_UPDATED,
        RefreshOutcome::NotModified => REFRESH_NOT_MODIFIED,
        RefreshOutcome::Kept(_) => REFRESH_KEPT,
        _ => REFRESH_SUPERSEDED,
    }
}

/// A refresh of one network's host list that is running: the request to send, and the means to end
/// it. Only an opaque `jlong` handle leaves Rust. It is ended by `finish` or `fail` (which take the
/// handle by value) or freed; a handle dropped while unfinished fails its refresh, so that the list
/// is free again.
///
/// It keeps the lists it began at, so a configuration installed meanwhile is not touched by it.
pub(crate) struct RefreshHandle {
    lists: Arc<HostLists>,
    network: Network,
    /// Taken when the refresh ends.
    refresh: Option<HostListRefresh>,
    authority: String,
    path: String,
    if_none_match: Option<String>,
}

impl RefreshHandle {
    /// Ends the refresh with the gateway's answer, or as failed when there is none.
    fn end(&mut self, response: Option<&Response>) -> RefreshOutcome {
        let Some(refresh) = self.refresh.take() else {
            return RefreshOutcome::Superseded;
        };
        let Some(hosts) = self.lists.hosts(self.network) else {
            return RefreshOutcome::Superseded;
        };
        match response {
            Some(response) => hosts.finish_refresh(refresh, Some(response)),
            None => hosts.fail_refresh(refresh, None),
        }
    }
}

impl Drop for RefreshHandle {
    fn drop(&mut self) {
        self.end(None);
    }
}

/// Begins a refresh of `network`'s list when one is due. `None` when none is due, when one is
/// running, or when OHTTP is off for the network.
fn begin_refresh(network: Network) -> Option<RefreshHandle> {
    let lists = installed_third_party_hosts();
    let hosts = lists.hosts(network)?;
    let gateway_host = lists.gateway_host(network)?.to_owned();
    let refresh = hosts.begin_refresh()?;
    let request = refresh.request(&gateway_host);
    let if_none_match = request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
        .map(|(_, value)| value.clone());
    Some(RefreshHandle {
        authority: request.authority,
        path: request.path,
        if_none_match,
        lists: Arc::clone(&lists),
        network,
        refresh: Some(refresh),
    })
}

fn refresh_handle(handle: RefreshHandle) -> jlong {
    Box::into_raw(Box::new(handle)).expose_provenance() as jlong
}

/// Reclaims the refresh behind `handle`, or `None` for the null handle.
///
/// # Safety
///
/// `handle` must be 0 or a handle returned by `nativeThirdPartyBeginRefresh` that has not been
/// ended or freed. The Kotlin wrapper guarantees it by swapping its handle field for 0 before every
/// call (`AtomicLong.getAndSet(0)`).
unsafe fn take_refresh(handle: jlong) -> Option<RefreshHandle> {
    let ptr = ptr::with_exposed_provenance_mut::<RefreshHandle>(handle as usize);
    if ptr.is_null() {
        None
    } else {
        // SAFETY: by the contract above, `ptr` came from `Box::into_raw` and is reclaimed once.
        Some(*unsafe { Box::from_raw(ptr) })
    }
}

/// Borrows the refresh behind `handle`, or `None` for the null handle.
///
/// # Safety
///
/// `handle` must be 0 or a live handle (see [`take_refresh`]) that is not ended or freed while the
/// reference is used.
unsafe fn borrow_refresh<'a>(handle: jlong) -> Option<&'a RefreshHandle> {
    let ptr = ptr::with_exposed_provenance::<RefreshHandle>(handle as usize);
    // SAFETY: by the contract above.
    unsafe { ptr.as_ref() }
}

/// The `:authority` to send a request for `host` with, in lower case, when the gateway of the
/// network carries `host`; null when it does not, or when OHTTP is off for the network.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyCarriedAuthority<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    is_testnet: jboolean,
    host: JString<'local>,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        let host = java_string_to_rust(env, &host)?;
        match installed_third_party_hosts().carried_authority(network_of(is_testnet), &host) {
            Some(authority) => Ok(env.new_string(authority)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Whether a refresh of the list is worth running before a host that is not carried is refused.
/// When true, begin a refresh and ask for the authority again before refusing. False when OHTTP is
/// off for the network.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyRefreshBeforeRefusing<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    is_testnet: jboolean,
) -> jboolean {
    let res = catch_unwind(&mut env, |_| {
        Ok(installed_third_party_hosts()
            .hosts(network_of(is_testnet))
            .is_some_and(ThirdPartyHosts::refresh_before_refusing))
    });
    jboolean::from(unwrap_exc_or(&mut env, res, false))
}

/// Whether a refresh of the list is running. A host that is not carried may be in the list it
/// brings, so a refusal while one runs is temporary. False when OHTTP is off for the network.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyIsRefreshing<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    is_testnet: jboolean,
) -> jboolean {
    let res = catch_unwind(&mut env, |_| {
        Ok(installed_third_party_hosts()
            .hosts(network_of(is_testnet))
            .is_some_and(ThirdPartyHosts::is_refreshing))
    });
    jboolean::from(unwrap_exc_or(&mut env, res, false))
}

/// Reports the gateway's answer to a request for `host`: `status` and `body` of the inner response.
/// Returns true when the answer is `403 unknown authority` for a host of the list held and a
/// refresh was asked for (begin one, and use another server of the service now). False otherwise,
/// and when OHTTP is off for the network.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyNoteAnswer<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    is_testnet: jboolean,
    host: JString<'local>,
    status: jint,
    body: JByteArray<'local>,
) -> jboolean {
    let res = catch_unwind(&mut env, |env| {
        let host = java_string_to_rust(env, &host)?;
        let body = java_bytes_to_rust(env, &body)?;
        let response = Response {
            status: u16::try_from(status).unwrap_or(0),
            headers: Vec::new(),
            body,
        };
        if !is_unknown_authority(&response) {
            return Ok(false);
        }
        Ok(installed_third_party_hosts()
            .hosts(network_of(is_testnet))
            .is_some_and(|hosts| hosts.report_unknown_authority(&host)))
    });
    jboolean::from(unwrap_exc_or(&mut env, res, false))
}

/// Begins a refresh of the list when one is due, and returns its handle: the request to send is
/// read with the `nativeThirdPartyRefresh*` accessors. 0 when none is due, when one is running, or
/// when OHTTP is off for the network. The handle is ended with `nativeThirdPartyFinishRefresh` or
/// `nativeThirdPartyFailRefresh`, or freed with `nativeThirdPartyFreeRefresh`.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyBeginRefresh<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    is_testnet: jboolean,
) -> jlong {
    let res = catch_unwind(&mut env, |_| {
        Ok(begin_refresh(network_of(is_testnet)).map_or(0, refresh_handle))
    });
    unwrap_exc_or(&mut env, res, 0)
}

/// The `:authority` of the refresh request: the gateway's own host. Null for the null handle.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyRefreshAuthority<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    refresh: jlong,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        // SAFETY: the Kotlin wrapper keeps the handle live while it reads the request.
        match unsafe { borrow_refresh(refresh) } {
            Some(refresh) => Ok(env.new_string(&refresh.authority)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// The path of the refresh request. Null for the null handle.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyRefreshPath<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    refresh: jlong,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        // SAFETY: the Kotlin wrapper keeps the handle live while it reads the request.
        match unsafe { borrow_refresh(refresh) } {
            Some(refresh) => Ok(env.new_string(&refresh.path)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// The `if-none-match` header value of the refresh request, quoted as it is sent. Null when the
/// request carries none, and for the null handle.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyRefreshIfNoneMatch<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    refresh: jlong,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        // SAFETY: the Kotlin wrapper keeps the handle live while it reads the request.
        match unsafe { borrow_refresh(refresh) }.and_then(|refresh| refresh.if_none_match.as_ref())
        {
            Some(value) => Ok(env.new_string(value)?.into_raw()),
            None => Ok(ptr::null_mut()),
        }
    });
    unwrap_exc_or(&mut env, res, ptr::null_mut())
}

/// Ends the refresh with the gateway's answer, `status` and `body` of the inner response, and
/// consumes the handle. Returns 0 when the list was replaced, 1 when the gateway confirmed the list
/// held, 2 when the list held was kept (and a backoff began), and 3 when nothing was changed (the
/// null handle, or a refresh that was superseded).
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyFinishRefresh<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    refresh: jlong,
    status: jint,
    body: JByteArray<'local>,
) -> jint {
    // Before anything else can fail: the handle is spent from here on.
    // SAFETY: the Kotlin wrapper passes each handle once (see `take_refresh`).
    let refresh = unsafe { take_refresh(refresh) };
    let res = catch_unwind(&mut env, |env| {
        let Some(mut refresh) = refresh else {
            return Ok(REFRESH_SUPERSEDED);
        };
        // A body that cannot be read fails the refresh, as an exchange that failed would.
        let response = java_bytes_to_rust(env, &body).ok().map(|body| Response {
            status: u16::try_from(status).unwrap_or(0),
            headers: Vec::new(),
            body,
        });
        Ok(outcome_code(refresh.end(response.as_ref())))
    });
    unwrap_exc_or(&mut env, res, REFRESH_SUPERSEDED)
}

/// Ends the refresh as failed (the exchange failed or was given up) and consumes the handle: the
/// list held is kept and a backoff begins. Returns 2, or 3 for the null handle or a refresh that
/// was superseded.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyFailRefresh<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    refresh: jlong,
) -> jint {
    // SAFETY: the Kotlin wrapper passes each handle once (see `take_refresh`).
    let refresh = unsafe { take_refresh(refresh) };
    let res = catch_unwind(&mut env, |_| {
        Ok(refresh.map_or(REFRESH_SUPERSEDED, |mut refresh| {
            outcome_code(refresh.end(None))
        }))
    });
    unwrap_exc_or(&mut env, res, REFRESH_SUPERSEDED)
}

/// Frees a refresh handle. A refresh that was not ended counts as failed. 0 is a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeThirdPartyFreeRefresh<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    refresh: jlong,
) {
    // SAFETY: the Kotlin wrapper passes each handle once (see `take_refresh`).
    let refresh = unsafe { take_refresh(refresh) };
    // Dropping a handle that was not ended ends it as failed, which takes the list's lock: a panic in there
    // must not unwind across the FFI boundary.
    let res = catch_unwind(&mut env, |_| {
        drop(refresh);
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ohttp_config::{example, installed_third_party_hosts, lock_installed};

    fn example_lists() -> HostLists {
        HostLists::bootstrapped(Arc::new(example::networks()))
    }

    #[test]
    fn the_bootstrap_is_the_21_production_hosts_without_duplicates() {
        let mut sorted = BOOTSTRAP_THIRD_PARTY_HOSTS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(BOOTSTRAP_THIRD_PARTY_HOSTS.len(), 21);
        assert_eq!(sorted.len(), 21, "a host is listed twice");
        for host in BOOTSTRAP_THIRD_PARTY_HOSTS {
            assert_eq!(*host, host.to_ascii_lowercase(), "{host} is not lower case");
        }
    }

    #[test]
    fn a_bootstrap_host_is_carried_exactly_and_case_insensitively_on_a_configured_network() {
        let lists = example_lists();
        for network in [Network::Mainnet, Network::Testnet] {
            assert_eq!(
                lists.carried_authority(network, "Vote.Zodl.com").as_deref(),
                Some("vote.zodl.com")
            );
            // Exact match only: no suffix, no sibling, no port the list does not carry.
            assert!(
                lists
                    .carried_authority(network, "unknown.zodl.com")
                    .is_none()
            );
            assert!(
                lists
                    .carried_authority(network, "evil-vote.zodl.com")
                    .is_none()
            );
            assert!(
                lists
                    .carried_authority(network, "pir.valargroup.org")
                    .is_none()
            );
        }
    }

    #[test]
    fn a_network_without_a_configuration_carries_nothing() {
        let lists = HostLists::bootstrapped(Arc::new(OhttpNetworks::default()));
        for network in [Network::Mainnet, Network::Testnet] {
            assert!(lists.hosts(network).is_none());
            assert!(lists.gateway_host(network).is_none());
            assert!(lists.carried_authority(network, "vote.zodl.com").is_none());
        }
    }

    #[test]
    fn the_two_networks_keep_their_own_lists() {
        let lists = example_lists();
        assert_eq!(
            lists.gateway_host(Network::Mainnet),
            Some(example::MAINNET.gateway_host)
        );
        assert_eq!(
            lists.gateway_host(Network::Testnet),
            Some(example::TESTNET.gateway_host)
        );
        let main = lists.hosts(Network::Mainnet).expect("configured");
        let test = lists.hosts(Network::Testnet).expect("configured");
        assert!(!std::ptr::eq(main, test));
        assert_eq!(main.bootstrap_len(), BOOTSTRAP_THIRD_PARTY_HOSTS.len());
    }

    #[test]
    fn debug_output_shows_no_host() {
        let text = format!("{:?}", example_lists());
        assert!(!text.contains("zodl.com"), "{text}");
        assert!(!text.contains("valargroup"), "{text}");
    }

    #[test]
    fn the_installed_lists_follow_the_installed_configuration() {
        let guard = lock_installed();
        let off = installed_third_party_hosts();
        assert!(off.hosts(Network::Mainnet).is_none());
        assert!(off.hosts(Network::Testnet).is_none());

        guard.set(Some(example::networks()));
        let lists = installed_third_party_hosts();
        assert!(Arc::ptr_eq(
            lists.networks(),
            &crate::ohttp_config::installed_networks()
        ));
        for network in [Network::Mainnet, Network::Testnet] {
            assert!(lists.hosts(network).is_some());
        }

        // Another configuration starts from the bootstrap list again, in new lists.
        guard.set(Some(example::networks()));
        assert!(!Arc::ptr_eq(&lists, &installed_third_party_hosts()));
    }

    /// A gateway answer carrying `hosts` (each with every route) as revision `revision`.
    fn list_body(revision: &str, hosts: &[&str]) -> Vec<u8> {
        let entries: Vec<String> = hosts
            .iter()
            .map(|host| format!(r#"{{"host":"{host}","routes":["*"]}}"#))
            .collect();
        format!(
            r#"{{"version":1,"revision":"{revision}","scope":"all","max_age_secs":3600,"hosts":[{}]}}"#,
            entries.join(",")
        )
        .into_bytes()
    }

    fn carried(network: Network, host: &str) -> bool {
        installed_third_party_hosts()
            .carried_authority(network, host)
            .is_some()
    }

    #[test]
    fn a_refresh_replaces_the_list_and_hands_out_the_gateways_request() {
        let guard = lock_installed();
        guard.set(Some(example::networks()));
        assert!(!carried(Network::Mainnet, "new-vote.example.org"));

        let mut handle = begin_refresh(Network::Mainnet).expect("a first refresh is due");
        assert_eq!(handle.authority, example::MAINNET.gateway_host);
        assert!(handle.path.starts_with('/'), "{}", handle.path);
        assert!(handle.if_none_match.is_none(), "nothing held yet");

        let body = list_body("r1", &["new-vote.example.org"]);
        let outcome = handle.end(Some(&Response {
            status: 200,
            headers: vec![("etag".into(), "\"r1\"".into())],
            body,
        }));
        assert_eq!(outcome_code(outcome), REFRESH_UPDATED);
        assert!(carried(Network::Mainnet, "new-vote.example.org"));
        // The list the gateway published replaces the bootstrap one.
        assert!(!carried(Network::Mainnet, "vote.zodl.com"));
        // The other network keeps its own list.
        assert!(carried(Network::Testnet, "vote.zodl.com"));
        assert!(!carried(Network::Testnet, "new-vote.example.org"));
    }

    #[test]
    fn a_second_refresh_does_not_start_while_one_runs_and_a_dropped_one_fails_at_once() {
        let guard = lock_installed();
        guard.set(Some(example::networks()));
        let handle = begin_refresh(Network::Mainnet).expect("due");
        assert!(
            installed_third_party_hosts()
                .hosts(Network::Mainnet)
                .expect("configured")
                .is_refreshing()
        );
        assert!(begin_refresh(Network::Mainnet).is_none(), "one is running");

        drop(handle);
        assert!(
            !installed_third_party_hosts()
                .hosts(Network::Mainnet)
                .expect("configured")
                .is_refreshing()
        );
        // The list held is kept, and the failure began a backoff: nothing is due now.
        assert!(carried(Network::Mainnet, "vote.zodl.com"));
        assert!(begin_refresh(Network::Mainnet).is_none(), "backing off");
    }

    #[test]
    fn a_failed_refresh_keeps_the_list_and_a_garbled_answer_does_too() {
        let guard = lock_installed();
        guard.set(Some(example::networks()));
        let mut handle = begin_refresh(Network::Mainnet).expect("due");
        let outcome = handle.end(Some(&Response {
            status: 200,
            headers: Vec::new(),
            body: b"not json".to_vec(),
        }));
        assert_eq!(outcome_code(outcome), REFRESH_KEPT);
        assert!(carried(Network::Mainnet, "vote.zodl.com"));
    }

    #[test]
    fn an_ended_handle_ends_once() {
        let guard = lock_installed();
        guard.set(Some(example::networks()));
        let mut handle = begin_refresh(Network::Mainnet).expect("due");
        assert_eq!(outcome_code(handle.end(None)), REFRESH_KEPT);
        assert_eq!(
            outcome_code(handle.end(None)),
            3,
            "a spent refresh changes nothing"
        );
    }

    #[test]
    fn nothing_begins_while_ohttp_is_off_for_the_network() {
        let guard = lock_installed();
        guard.set(None);
        assert!(begin_refresh(Network::Mainnet).is_none());
        assert!(begin_refresh(Network::Testnet).is_none());
    }

    #[test]
    fn a_refresh_that_began_before_a_new_configuration_does_not_touch_it() {
        let guard = lock_installed();
        guard.set(Some(example::networks()));
        let mut handle = begin_refresh(Network::Mainnet).expect("due");

        guard.set(Some(example::networks()));
        let outcome = handle.end(Some(&Response {
            status: 200,
            headers: Vec::new(),
            body: list_body("r1", &["old-config.example.org"]),
        }));
        assert_eq!(
            outcome_code(outcome),
            REFRESH_UPDATED,
            "its own lists took it"
        );
        assert!(!carried(Network::Mainnet, "old-config.example.org"));
        assert!(carried(Network::Mainnet, "vote.zodl.com"));
    }

    #[test]
    fn only_a_403_unknown_authority_for_a_fetched_host_asks_for_a_refresh() {
        let guard = lock_installed();
        guard.set(Some(example::networks()));
        let answer = |status: u16, body: &[u8]| Response {
            status,
            headers: Vec::new(),
            body: body.to_vec(),
        };
        assert!(!is_unknown_authority(&answer(403, b"policy denied")));
        assert!(!is_unknown_authority(&answer(404, b"unknown authority")));
        assert!(is_unknown_authority(&answer(403, b"unknown authority")));

        let lists = installed_third_party_hosts();
        let hosts = lists.hosts(Network::Mainnet).expect("configured");
        // A host only the bootstrap list names: nothing is asked, the list held does not name it.
        assert!(!hosts.report_unknown_authority("vote.zodl.com"));

        let mut handle = begin_refresh(Network::Mainnet).expect("due");
        handle.end(Some(&answer(
            200,
            &list_body("r1", &["new-vote.example.org"]),
        )));
        // A host of the fetched list: a replica has not learned it yet. Asked once, then at most
        // once every 30 s.
        assert!(hosts.report_unknown_authority("new-vote.example.org"));
        assert!(!hosts.report_unknown_authority("new-vote.example.org"));
    }
}
