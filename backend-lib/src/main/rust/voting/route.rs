use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jni::sys::jlong;
use zcash_client_backend::tor::Error as TorError;
use zcash_voting::{RouteError, RouteFuture, RouteHttp, RouteRequest, RouteResponse};

use zodl_ohttp_client::{OhttpNetworks, ThirdPartyHosts};

use crate::ohttp_hosts::HostLists;
use crate::tor::TorRuntime;

#[cfg(feature = "slipstream")]
use slipstream_core::ohttp::{Dialer, HttpRoundTripError, http_round_trip_with_dispatch};

/// The OHTTP gateway host of `network` for voting traffic in the installed configuration
/// (`networks`, see `ohttp_config.rs`), and the network the engine checks it against. Regtest
/// uses the testnet gateway. `None` when OHTTP is off for the network: no configuration was
/// installed for it.
pub(super) fn select_gateway(
    networks: &OhttpNetworks,
    network: zcash_voting::types::Network,
) -> Option<(&str, zcash_protocol::consensus::NetworkType)> {
    use zcash_protocol::consensus::NetworkType;
    let (ohttp_network, network_type) = match network {
        zcash_voting::types::Network::Mainnet => {
            (zodl_ohttp_client::Network::Mainnet, NetworkType::Main)
        }
        zcash_voting::types::Network::Testnet | zcash_voting::types::Network::Regtest => {
            (zodl_ohttp_client::Network::Testnet, NetworkType::Test)
        }
    };
    networks
        .get(ohttp_network)
        .map(|config| (config.gateway_host(), network_type))
}

/// Whether the installed configuration turns OHTTP on for `network`. With it off, predefined
/// servers are reached like custom ones (directly with Tor off), as in a library without OHTTP.
pub(super) fn ohttp_on_for(
    networks: &OhttpNetworks,
    network: zcash_voting::types::Network,
) -> bool {
    select_gateway(networks, network).is_some()
}

/// The host of a vote or PIR server URL that may go through the gateway: an absolute `https`
/// URL on the default port, without userinfo. It is parsed with [`http::Uri`], as the OHTTP
/// transport parses it again, so the host checked here is the host the request goes to (a
/// `https://allowed.example:x@other.example/` form is refused, not read as `allowed.example`).
fn ohttp_target_host(url: &str) -> Result<String, RouteError> {
    let invalid = |why: &str| RouteError::before_dispatch(format!("OHTTP vote route: {why}"));
    let uri: http::Uri = url.parse().map_err(|_| invalid("not a valid URL"))?;
    if uri.scheme() != Some(&http::uri::Scheme::HTTPS) {
        return Err(invalid("the URL must use https"));
    }
    let authority = uri
        .authority()
        .ok_or_else(|| invalid("the URL has no host"))?;
    if authority.as_str().contains('@') {
        return Err(invalid("the URL must not carry userinfo"));
    }
    if authority.port_u16().is_some_and(|port| port != 443) {
        return Err(invalid("the URL must use the default https port"));
    }
    Ok(authority.host().to_string())
}

/// What a refusal adds while the host list it was decided by is being refreshed: the server may be in
/// the list that refresh brings.
const REFRESHING_SUFFIX: &str = "; its host list is being refreshed, try again shortly";

/// 64 MiB response cap for voting requests (well below the SDK's 256 MiB sealed-response cap).
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// [`RouteHttp`] executor that routes every voting chain-submission HTTP
/// request through this session's Tor client, reusing the same
/// [`TorRuntime`] the SDK already uses for lightwalletd and the
/// exchange-rate/HTTP JNI exports in `lib.rs`. Fails closed: there is no
/// direct-HTTP fallback branch, matching the crate's "never fall back to a
/// direct connection" contract (`http_transport.rs:271-302`).
///
/// Holds its OWN isolated `TorRuntime` (via `TorRuntime::isolated_client`,
/// `pub(crate)` in `tor.rs` — accessible here since this module tree is
/// inside the same crate), not a borrow of the caller's — `RouteHttp:
/// Send + Sync + 'static` rules out storing a borrowed `&TorRuntime` across
/// calls, and `TorRuntime` has no `Clone`, so `new` takes `&TorRuntime` and
/// builds its own owned, circuit-isolated copy once at construction.
pub(super) struct ZodlVotingRoute {
    tor: Arc<TorRuntime>,
}

impl ZodlVotingRoute {
    pub(super) fn new(tor_runtime: &TorRuntime) -> Self {
        Self {
            tor: Arc::new(tor_runtime.isolated_client()),
        }
    }
}

impl RouteHttp for ZodlVotingRoute {
    fn execute<'a>(
        &'a self,
        request: RouteRequest<'a>,
        on_dispatch: &'a (dyn Fn() + Send + Sync),
    ) -> RouteFuture<'a> {
        Box::pin(async move {
            let headers: Vec<(String, String)> = request.headers.to_vec();
            let method = request.method.clone();
            // The caller's cap, never above this route's own, as on the OHTTP route below.
            let max_response_bytes = request.max_response_bytes.min(MAX_RESPONSE_BYTES);
            let url = request
                .url
                .try_into()
                .map_err(|e| RouteError::before_dispatch(format!("invalid URL: {e}")))?;

            on_dispatch();
            let outcome = if method == http::Method::GET {
                self.tor
                    .client()
                    .http_get(
                        url,
                        |builder| headers.iter().fold(builder, |b, (k, v)| b.header(k, v)),
                        |body| async move {
                            use http_body_util::{BodyExt, Limited};
                            Limited::new(body, max_response_bytes)
                                .collect()
                                .await
                                .map(|agg| agg.to_bytes())
                                .map_err(|e| TorError::from(io::Error::other(e)))
                        },
                        0,
                        |_res| None,
                    )
                    .await
            } else {
                self.tor
                    .client()
                    .http_post(
                        url,
                        |builder| headers.iter().fold(builder, |b, (k, v)| b.header(k, v)),
                        http_body_util::Full::new(bytes::Bytes::from(request.body.clone())),
                        |body| async move {
                            use http_body_util::{BodyExt, Limited};
                            Limited::new(body, max_response_bytes)
                                .collect()
                                .await
                                .map(|agg| agg.to_bytes())
                                .map_err(|e| TorError::from(io::Error::other(e)))
                        },
                        0,
                        |_res| None,
                    )
                    .await
            };

            let response: http::Response<bytes::Bytes> =
                outcome.map_err(|e| RouteError::after_dispatch(e.to_string()))?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|v| (name.as_str().to_string(), v.to_string()))
                })
                .collect();
            let body = response.body().to_vec();
            Ok(RouteResponse {
                status,
                headers,
                body,
            })
        })
    }
}

/// The `:authority` the gateway carries the server at `url` as, when `hosts` carries it.
///
/// Only a plain `https` URL on the default port, without userinfo, can be carried
/// ([`ohttp_target_host`]): the OHTTP round trip sends the host alone, so a server on another port would
/// reach the same name on 443. The match is exact and case-insensitive ([`ThirdPartyHosts::carried_authority`]),
/// never a suffix.
fn carried_host(hosts: &ThirdPartyHosts, url: &str) -> Option<String> {
    let host = ohttp_target_host(url).ok()?;
    hosts
        .carried_authority(&host)
        .filter(|authority| !authority.contains(':'))
}

/// The shared crate's network whose gateway serves the wallet's `network` (regtest uses the testnet
/// gateway, as [`select_gateway`] does).
fn ohttp_network_of(network: zcash_voting::types::Network) -> zodl_ohttp_client::Network {
    match network {
        zcash_voting::types::Network::Mainnet => zodl_ohttp_client::Network::Mainnet,
        zcash_voting::types::Network::Testnet | zcash_voting::types::Network::Regtest => {
            zodl_ohttp_client::Network::Testnet
        }
    }
}

/// The host list `lists` holds for the wallet's `network`; `None` when OHTTP is off for the network.
fn hosts_for(lists: &HostLists, network: zcash_voting::types::Network) -> Option<&ThirdPartyHosts> {
    lists.hosts(ohttp_network_of(network))
}

/// Whether the session's Tor runtime is in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TorUse {
    On,
    Off,
}

impl TorUse {
    /// `On` for a non-zero Tor runtime handle, as Kotlin passes it (`0` is no runtime).
    pub(super) fn of_runtime(tor_runtime: jlong) -> Self {
        if tor_runtime != 0 {
            Self::On
        } else {
            Self::Off
        }
    }
}

/// Whether the voting servers are the predefined ones or a custom one the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ServerKind {
    Predefined,
    Custom,
}

impl ServerKind {
    /// `Custom` when Kotlin's `isCustomServer` flag is set.
    pub(super) fn of_flag(is_custom_server: bool) -> Self {
        if is_custom_server {
            Self::Custom
        } else {
            Self::Predefined
        }
    }
}

/// Whether a session rides the OHTTP route: Tor off, a predefined server and a gateway for the wallet's
/// `network` in `networks`. Only then does the gateway's host list decide which of the session's servers it
/// keeps ([`retain_carried`]).
pub(super) fn rides_ohttp(
    networks: &OhttpNetworks,
    tor: TorUse,
    servers: ServerKind,
    network: zcash_voting::types::Network,
) -> bool {
    tor == TorUse::Off && servers == ServerKind::Predefined && ohttp_on_for(networks, network)
}

/// Keeps the `endpoints` of one kind (`what`, as the message names it) that the gateway's host list for the
/// wallet's `network` carries ([`carried_host`]), in their order, and leaves the others out: with Tor off a
/// predefined server is reached through the gateway or not at all.
///
/// Fails when the kind listed servers and none of them is carried. While the list is being refreshed the
/// message says to try again shortly, because the refresh may bring them. An empty `endpoints` is left alone.
/// The message names no host. It reaches no network: it decides by the list as it is held.
pub(super) fn retain_carried(
    lists: &HostLists,
    network: zcash_voting::types::Network,
    endpoints: &mut Vec<String>,
    what: &str,
) -> anyhow::Result<()> {
    let listed = endpoints.len();
    if listed == 0 {
        return Ok(());
    }
    let hosts = hosts_for(lists, network);
    endpoints.retain(|url| hosts.is_some_and(|hosts| carried_host(hosts, url).is_some()));
    if endpoints.is_empty() {
        let refreshing = if hosts.is_some_and(ThirdPartyHosts::is_refreshing) {
            REFRESHING_SUFFIX
        } else {
            ""
        };
        return Err(anyhow::anyhow!(
            "the OHTTP gateway carries none of the {listed} predefined {what} servers, and with Tor disabled they are not reached any other way{refreshing}"
        ));
    }
    Ok(())
}

/// [`RouteHttp`] executor that routes voting HTTP requests through the OHTTP
/// gateway when Tor is OFF and the destination is a predefined vote server
/// (not a custom user-added server). Encapsulates requests with OHTTP (BHTTP
/// encoding + HPKE encryption) and sends them via the relay to the gateway,
/// which decapsulates and forwards them to the real vote/helper servers.
///
/// Which servers it reaches is the gateway's host list of the wallet's network,
/// which starts from the SDK's compiled list (`ohttp_hosts.rs`) until the
/// gateway's own list was fetched.
///
/// Fails closed: if OHTTP encapsulation or transport fails, or the gateway's
/// host list does not carry the server, the request fails rather than falling
/// back to direct HTTP, matching the privacy-preserving contract that
/// Tor-off predefined-server traffic must not expose the user's IP to vote
/// servers.
///
/// Uses the same OHTTP stack as the lightwalletd gRPC path: signed HPKE key
/// configs, the relay of the gateway in the installed configuration, 64 MiB response cap
/// ([`MAX_RESPONSE_BYTES`]), client trace prefix.
pub(super) struct ZodlOhttpRoute {
    /// The OHTTP configuration and the gateway host lists the session opened under; every request of the
    /// session uses them.
    #[cfg_attr(not(feature = "slipstream"), allow(dead_code))]
    lists: Arc<HostLists>,
    gateway_host: String,
    /// The wallet's network, whose host list decides the servers this route reaches.
    #[cfg_attr(not(feature = "slipstream"), allow(dead_code))]
    network: zcash_voting::types::Network,
    /// The network of `gateway_host`; the transport refuses a gateway of another network.
    #[cfg_attr(not(feature = "slipstream"), allow(dead_code))]
    gateway_network: zcash_protocol::consensus::NetworkType,
}

impl ZodlOhttpRoute {
    /// Creates a new OHTTP route for voting traffic through the gateway `lists` configures for `network`
    /// (mainnet or testnet). `url` is the target vote/helper server URL to check against the gateway's host
    /// list. A pre-dispatch error when the list does not carry that server ([`carried_host`]) or OHTTP is off
    /// for the network. Decided by the list as it is: this never refreshes it.
    pub(super) fn new(
        lists: &Arc<HostLists>,
        url: &str,
        network: zcash_voting::types::Network,
    ) -> Result<Self, RouteError> {
        let no_gateway = || {
            RouteError::before_dispatch(
                "OHTTP unavailable: no gateway configured for this network".to_string(),
            )
        };
        // Select the gateway of the network (installed configuration; none = unavailable).
        let (gateway_host, gateway_network) =
            select_gateway(lists.networks(), network).ok_or_else(no_gateway)?;
        let hosts = hosts_for(lists, network).ok_or_else(no_gateway)?;
        // Only servers the gateway carries, checked on the host the request goes to.
        ohttp_target_host(url)?;
        if carried_host(hosts, url).is_none() {
            return Err(RouteError::before_dispatch(
                "host not carried by the OHTTP gateway".to_string(),
            ));
        }
        let gateway_host = gateway_host.to_string();

        Ok(Self {
            lists: Arc::clone(lists),
            gateway_host,
            network,
            gateway_network,
        })
    }

    /// Admits `url` or refuses it before dispatch; runs `refresh` at most once, only before refusing.
    ///
    /// `Ok` is the `:authority` the gateway carries the server as ([`carried_host`]). A server the list does
    /// not carry gets one refresh first when the list is worth refreshing
    /// ([`ThirdPartyHosts::refresh_before_refusing`]), since a server added to the gateway after the list was
    /// fetched is in the next one. The refusal says to try again shortly while a refresh is still running. No
    /// lock is held while `refresh` runs.
    #[cfg_attr(not(feature = "slipstream"), allow(dead_code))]
    async fn admit<R, Fut>(&self, url: &str, refresh: R) -> Result<String, RouteError>
    where
        R: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        let hosts = hosts_for(&self.lists, self.network).ok_or_else(|| {
            RouteError::before_dispatch("no OHTTP gateway for this network".to_string())
        })?;
        ohttp_target_host(url)?;
        if let Some(authority) = carried_host(hosts, url) {
            return Ok(authority);
        }
        if hosts.refresh_before_refusing() {
            refresh().await;
            if let Some(authority) = carried_host(hosts, url) {
                return Ok(authority);
            }
        }
        let refreshing = if hosts.is_refreshing() {
            REFRESHING_SUFFIX
        } else {
            ""
        };
        Err(RouteError::before_dispatch(format!(
            "host not carried by the OHTTP gateway{refreshing}"
        )))
    }
}

/// How long one refresh of a host list may take before it is given up (the exchange, the relay included).
#[cfg(feature = "slipstream")]
const HOST_LIST_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Ends a refresh as failed when it is dropped without having been ended, so that the list is free again
/// after a request that was cancelled mid-exchange.
#[cfg(feature = "slipstream")]
struct FailOnDrop<'a> {
    hosts: &'a ThirdPartyHosts,
    refresh: Option<zodl_ohttp_client::HostListRefresh>,
}

#[cfg(feature = "slipstream")]
impl Drop for FailOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(refresh) = self.refresh.take() {
            self.hosts.fail_refresh(refresh, None);
        }
    }
}

/// Runs one refresh of the list of the wallet's `network` when one is due, over the OHTTP round trip of the
/// route (`dialer`): through the relay and gateway of the network, within [`HOST_LIST_REFRESH_TIMEOUT`].
/// Nothing calls this by itself. A failure keeps the list held; a dropped future fails the refresh at once.
#[cfg(feature = "slipstream")]
async fn refresh_over_ohttp(
    lists: &HostLists,
    network: zcash_voting::types::Network,
    dialer: Dialer,
) {
    let Some((gateway_host, gateway_network)) = select_gateway(lists.networks(), network) else {
        return;
    };
    let Some(hosts) = hosts_for(lists, network) else {
        return;
    };
    let Some(refresh) = hosts.begin_refresh() else {
        return;
    };
    let request = refresh.request(gateway_host);
    let mut guard = FailOnDrop {
        hosts,
        refresh: Some(refresh),
    };
    let url = format!("https://{}{}", request.authority, request.path);
    let exchange = http_round_trip_with_dispatch(
        lists.networks(),
        gateway_host,
        gateway_network,
        dialer,
        request.method.as_str(),
        &url,
        &request.headers,
        &request.body,
        zodl_ohttp_client::MAX_THIRD_PARTY_HOSTS_BYTES,
        || {},
    );
    let answer = tokio::time::timeout(HOST_LIST_REFRESH_TIMEOUT, exchange).await;
    let Some(refresh) = guard.refresh.take() else {
        return;
    };
    match answer {
        Ok(Ok((status, headers, body))) => {
            let response = zodl_ohttp_client::Response {
                status,
                headers,
                body,
            };
            hosts.finish_refresh(refresh, Some(&response));
        }
        Ok(Err(HttpRoundTripError::ResponseTooLarge(_))) => {
            hosts.fail_refresh(refresh, Some(zodl_ohttp_client::NoHostList::TooLarge));
        }
        Ok(Err(_)) | Err(_) => {
            hosts.fail_refresh(refresh, None);
        }
    }
}

impl RouteHttp for ZodlOhttpRoute {
    fn execute<'a>(
        &'a self,
        request: RouteRequest<'a>,
        on_dispatch: &'a (dyn Fn() + Send + Sync),
    ) -> RouteFuture<'a> {
        #[cfg(not(feature = "slipstream"))]
        {
            let _ = (request, on_dispatch);
            Box::pin(async move {
                Err(RouteError::before_dispatch(
                    "OHTTP route requires slipstream feature".to_string(),
                ))
            })
        }

        #[cfg(feature = "slipstream")]
        Box::pin(async move {
            let headers: Vec<(String, String)> = request.headers.to_vec();
            let method = request.method.as_str().to_string();
            let url = request.url.to_string();
            let body = request.body.to_vec();
            let max_response_bytes = request.max_response_bytes.min(MAX_RESPONSE_BYTES);

            // The session's lists decided its servers when it opened, and the gateway's list can change
            // meanwhile: refuse a server the list does not carry, after at most one refresh, before
            // anything leaves the device. The refresh rides the session's own route to the relay; a failed
            // one keeps the list held, which then decides.
            let authority = self
                .admit(&url, || async {
                    refresh_over_ohttp(&self.lists, self.network, Dialer::Direct).await;
                })
                .await?;

            let gateway_host = self.gateway_host.clone();
            let gateway_network = self.gateway_network;

            // Track whether the request has been dispatched (on_dispatch was called).
            // Errors before dispatch (key-config fetch, encapsulation) map to
            // RouteError::before_dispatch; errors after (relay POST, decapsulation)
            // map to RouteError::after_dispatch.
            let dispatched = Arc::new(AtomicBool::new(false));
            let dispatched_clone = dispatched.clone();
            let on_dispatch_wrapper = move || {
                dispatched_clone.store(true, Ordering::SeqCst);
                on_dispatch();
            };

            // Send via OHTTP using direct dialer (clearnet)
            // The relay sees the device IP, the gateway does not
            let dialer = Dialer::Direct;

            let result = http_round_trip_with_dispatch(
                self.lists.networks(),
                &gateway_host,
                gateway_network,
                dialer,
                &method,
                &url,
                &headers,
                &body,
                max_response_bytes,
                &on_dispatch_wrapper,
            )
            .await;

            match result {
                Ok((status, response_headers, response_body)) => {
                    // The core stops reading at the cap; this is the exact check once more.
                    if response_body.len() > max_response_bytes {
                        return Err(RouteError::after_dispatch(format!(
                            "response body too large: {} > {} bytes",
                            response_body.len(),
                            max_response_bytes
                        )));
                    }

                    let response = zodl_ohttp_client::Response {
                        status,
                        headers: response_headers,
                        body: response_body,
                    };
                    // The gateway refused a server its list names: the replica that answered has not
                    // learned it yet, so the list is fetched again at the next refresh. The answer itself
                    // reaches the crate unchanged.
                    if zodl_ohttp_client::is_unknown_authority(&response)
                        && let Some(hosts) = hosts_for(&self.lists, self.network)
                    {
                        hosts.report_unknown_authority(&authority);
                    }
                    Ok(RouteResponse {
                        status: response.status,
                        headers: response.headers,
                        body: response.body,
                    })
                }
                Err(e) => {
                    let is_dispatched = dispatched.load(Ordering::SeqCst);
                    if is_dispatched {
                        Err(RouteError::after_dispatch(format!(
                            "OHTTP transport: {}",
                            e
                        )))
                    } else {
                        Err(RouteError::before_dispatch(format!(
                            "OHTTP transport: {}",
                            e
                        )))
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both networks configured with the example values (RFC 2606 names).
    fn examples() -> Arc<OhttpNetworks> {
        Arc::new(crate::ohttp_config::example::networks())
    }

    /// Lists for the example configuration, starting from the SDK's compiled bootstrap list.
    fn lists() -> Arc<HostLists> {
        Arc::new(HostLists::bootstrapped(examples()))
    }

    /// Whether the mainnet list of the example configuration carries `host`, as a bare name.
    fn can_handle_ohttp(host: &str) -> bool {
        let lists = lists();
        hosts_for(&lists, zcash_voting::types::Network::Mainnet)
            .is_some_and(|hosts| carried_host(hosts, &format!("https://{host}/")).is_some())
    }

    /// Makes the mainnet list of `lists` hold a list just fetched from the gateway (scope `all`).
    fn install_list(lists: &HostLists, hosts: &[&str]) {
        let holder = lists
            .hosts(zodl_ohttp_client::Network::Mainnet)
            .expect("configured");
        let refresh = holder.begin_refresh().expect("due");
        let entries: Vec<String> = hosts
            .iter()
            .map(|host| format!(r#"{{"host":"{host}","routes":["*"]}}"#))
            .collect();
        let body = format!(
            r#"{{"version":1,"revision":"test","scope":"all","max_age_secs":300,"hosts":[{}]}}"#,
            entries.join(",")
        );
        let response = zodl_ohttp_client::Response {
            status: 200,
            headers: Vec::new(),
            body: body.into_bytes(),
        };
        assert_eq!(
            holder.finish_refresh(refresh, Some(&response)),
            zodl_ohttp_client::RefreshOutcome::Updated
        );
    }

    #[test]
    fn route_requires_a_tor_runtime_to_construct() {
        // Compile-time check: `ZodlVotingRoute::new` takes `&TorRuntime`,
        // not `Option<&TorRuntime>` — there is no direct-HTTP fallback path
        // to accidentally construct. Regressing this signature to an
        // `Option` should fail a code review, not just a docs read.
        fn _assert_signature(tor: &TorRuntime) -> ZodlVotingRoute {
            ZodlVotingRoute::new(tor)
        }
    }

    #[test]
    fn ohttp_host_checking_exact_match_only() {
        // Exact matches in BOOTSTRAP_THIRD_PARTY_HOSTS
        assert!(can_handle_ohttp("voting.valargroup.dev"));
        assert!(can_handle_ohttp("vote.zodl.com"));
        assert!(can_handle_ohttp("prod.vote-chain-primary.valargroup.org"));
        assert!(can_handle_ohttp("ru.zcash.space"));
        assert!(can_handle_ohttp("zvote-1.stardust.rest"));

        // Not in list (even with matching suffixes)
        assert!(!can_handle_ohttp("unknown.valargroup.org"));
        assert!(!can_handle_ohttp("custom.example.com"));
        assert!(!can_handle_ohttp("pir.valargroup.org"));
    }

    #[test]
    fn ohttp_route_rejects_unsupported_hosts() {
        use zcash_voting::types::Network;

        let result = ZodlOhttpRoute::new(
            &lists(),
            "https://custom.example.com/api/vote",
            Network::Mainnet,
        );
        assert!(result.is_err());

        let result =
            ZodlOhttpRoute::new(&lists(), "https://pir.valargroup.org/api", Network::Mainnet);
        assert!(result.is_err());
    }

    #[test]
    fn ohttp_route_checks_the_host_the_request_goes_to() {
        use zcash_voting::types::Network;

        // Userinfo that names an allowed host: `http::Uri` (and so the transport) targets the
        // host after the `@`.
        for url in [
            "https://vote.zodl.com:x@evil.example/",
            "https://vote.zodl.com@evil.example/",
            "https://user:pass@vote.zodl.com/",
            "https://vote.zodl.com:x@vote.zodl.com/",
        ] {
            assert!(
                ZodlOhttpRoute::new(&lists(), url, Network::Mainnet).is_err(),
                "{url}"
            );
        }
        // Not https, another port, not absolute, not a URL.
        for url in [
            "http://vote.zodl.com/",
            "https://vote.zodl.com:8443/",
            "https://vote.zodl.com:0/",
            "//vote.zodl.com/",
            "vote.zodl.com/api",
            "/api",
            "https://vote.zodl.com /",
            "",
        ] {
            assert!(
                ZodlOhttpRoute::new(&lists(), url, Network::Mainnet).is_err(),
                "{url:?}"
            );
        }
        // A trailing dot or a lookalike is another host.
        for url in [
            "https://vote.zodl.com./",
            "https://vote.zodl.com.evil.example/",
            "https://evil.example/vote.zodl.com",
            "https://evil.example/?h=vote.zodl.com",
        ] {
            assert!(
                ZodlOhttpRoute::new(&lists(), url, Network::Mainnet).is_err(),
                "{url}"
            );
        }
        // The default port written out, a path, a query.
        for url in [
            "https://vote.zodl.com",
            "https://vote.zodl.com:443/api/v1/round",
            "https://VOTE.zodl.com/api?x=1",
        ] {
            assert!(
                ZodlOhttpRoute::new(&lists(), url, Network::Mainnet).is_ok(),
                "{url}"
            );
        }
    }

    #[test]
    fn ohttp_route_accepts_supported_hosts() {
        use zcash_voting::types::Network;

        // Vote servers
        let result = ZodlOhttpRoute::new(
            &lists(),
            "https://voting.valargroup.dev/api/vote",
            Network::Mainnet,
        );
        assert!(result.is_ok());

        let result = ZodlOhttpRoute::new(
            &lists(),
            "https://prod.vote-chain-primary.valargroup.org/submit",
            Network::Mainnet,
        );
        assert!(result.is_ok());

        let result = ZodlOhttpRoute::new(
            &lists(),
            "https://zvote.zodl.com/api/v1/round",
            Network::Mainnet,
        );
        assert!(result.is_ok());

        // PIR endpoints
        let result = ZodlOhttpRoute::new(
            &lists(),
            "https://lb-pir-primary.valargroup.org/root",
            Network::Mainnet,
        );
        assert!(result.is_ok());

        let result = ZodlOhttpRoute::new(
            &lists(),
            "https://zpir-1.stardust.rest/api/pir",
            Network::Mainnet,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn ohttp_route_selects_gateway_by_network() {
        use zcash_protocol::consensus::NetworkType;
        use zcash_voting::types::Network;

        let mainnet_route = ZodlOhttpRoute::new(
            &lists(),
            "https://voting.valargroup.dev/api",
            Network::Mainnet,
        )
        .expect("mainnet route should succeed");
        assert_eq!(mainnet_route.gateway_host, "ohttp-gateway.example");
        assert_eq!(mainnet_route.gateway_network, NetworkType::Main);

        let testnet_route = ZodlOhttpRoute::new(
            &lists(),
            "https://voting.valargroup.dev/api",
            Network::Testnet,
        )
        .expect("testnet route should succeed");
        assert_eq!(testnet_route.gateway_host, "ohttp-gateway-testnet.example");
        assert_eq!(testnet_route.gateway_network, NetworkType::Test);

        let regtest_route = ZodlOhttpRoute::new(
            &lists(),
            "https://voting.valargroup.dev/api",
            Network::Regtest,
        )
        .expect("regtest route should succeed");
        assert_eq!(regtest_route.gateway_host, "ohttp-gateway-testnet.example");
        assert_eq!(regtest_route.gateway_network, NetworkType::Test);
    }

    #[test]
    fn a_network_without_a_configured_gateway_is_unavailable_not_a_panic() {
        use crate::ohttp_config::example;
        use zcash_protocol::consensus::NetworkType;
        use zcash_voting::types::Network;

        let only_testnet =
            OhttpNetworks::new(None, Some(example::config(example::TESTNET))).unwrap();
        assert!(select_gateway(&only_testnet, Network::Mainnet).is_none());
        assert!(!ohttp_on_for(&only_testnet, Network::Mainnet));
        assert_eq!(
            select_gateway(&only_testnet, Network::Regtest).unwrap(),
            ("ohttp-gateway-testnet.example", NetworkType::Test)
        );
        let only_mainnet =
            OhttpNetworks::new(Some(example::config(example::MAINNET)), None).unwrap();
        assert!(select_gateway(&only_mainnet, Network::Testnet).is_none());
        let off = OhttpNetworks::default();
        for network in [Network::Mainnet, Network::Testnet, Network::Regtest] {
            assert!(select_gateway(&off, network).is_none());
            assert!(!ohttp_on_for(&off, network));
        }
        assert!(
            ZodlOhttpRoute::new(
                &Arc::new(HostLists::bootstrapped(Arc::new(off))),
                "https://voting.valargroup.dev/api",
                Network::Mainnet
            )
            .is_err()
        );
    }

    #[test]
    fn ohttp_host_checking_is_case_insensitive() {
        // Exact case matches
        assert!(can_handle_ohttp("voting.valargroup.dev"));
        assert!(can_handle_ohttp("zvote.zodl.com"));

        // Case variations
        assert!(can_handle_ohttp("VOTING.valargroup.dev"));
        assert!(can_handle_ohttp("Zvote.Zodl.Com"));
        assert!(can_handle_ohttp("ZVOTE.ZODL.COM"));
    }

    #[test]
    fn bootstrap_third_party_hosts_match_gateway_backends() {
        // This test verifies BOOTSTRAP_THIRD_PARTY_HOSTS matches the gateway's BACKENDS
        // (infra repo, kubernetes/apps/ohttp-gateway/deployment.yaml).
        // Source of truth: BACKENDS env var in mainnet and testnet gateway pods.
        //
        // Expected: 18 vote servers + 3 PIR endpoints (as of 2026-11-16).
        let expected_hosts = vec![
            // Vote servers (predefined endpoints)
            "vote.zodl.com",
            "prod.vote-chain-primary.valargroup.org",
            "voting.valargroup.dev",
            "ru.zcash.space",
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
            // PIR endpoints (delegation hosts)
            "lb-pir-primary.valargroup.org",
            "lb-pir-backup.valargroup.org",
            "zpir-1.stardust.rest",
        ];

        assert_eq!(
            crate::ohttp_hosts::BOOTSTRAP_THIRD_PARTY_HOSTS.len(),
            expected_hosts.len(),
            "BOOTSTRAP_THIRD_PARTY_HOSTS length mismatch with expected gateway BACKENDS"
        );

        for host in &expected_hosts {
            assert!(
                crate::ohttp_hosts::BOOTSTRAP_THIRD_PARTY_HOSTS.contains(host),
                "Expected host {} not in BOOTSTRAP_THIRD_PARTY_HOSTS",
                host
            );
        }

        for host in crate::ohttp_hosts::BOOTSTRAP_THIRD_PARTY_HOSTS {
            assert!(
                expected_hosts.contains(host),
                "BOOTSTRAP_THIRD_PARTY_HOSTS contains unexpected host {}",
                host
            );
        }
    }

    #[test]
    fn a_session_rides_ohttp_only_with_tor_off_a_predefined_server_and_a_gateway() {
        use zcash_voting::types::Network;
        let networks = examples();
        assert!(rides_ohttp(
            &networks,
            TorUse::Off,
            ServerKind::Predefined,
            Network::Mainnet
        ));
        assert!(
            !rides_ohttp(
                &networks,
                TorUse::On,
                ServerKind::Predefined,
                Network::Mainnet
            ),
            "Tor on"
        );
        assert!(
            !rides_ohttp(&networks, TorUse::Off, ServerKind::Custom, Network::Mainnet),
            "custom server"
        );
        assert!(!rides_ohttp(
            &OhttpNetworks::default(),
            TorUse::Off,
            ServerKind::Predefined,
            Network::Mainnet
        ));
    }

    #[test]
    fn retain_carried_keeps_the_carried_servers_in_order_and_names_no_host() {
        use zcash_voting::types::Network;
        let lists = lists();
        let mut endpoints = vec![
            "https://uncarried.example.org".to_string(),
            "https://zvote.zfnd.org".to_string(),
            "http://vote.zodl.com".to_string(),
            "https://vote.zodl.com:8443".to_string(),
            "https://vote.zodl.com".to_string(),
        ];
        retain_carried(&lists, Network::Mainnet, &mut endpoints, "vote").expect("some are carried");
        assert_eq!(
            endpoints,
            ["https://zvote.zfnd.org", "https://vote.zodl.com"],
            "an https server on 443 only, in order"
        );

        let mut none = vec![
            "https://uncarried.example.org".to_string(),
            "https://other.example.org".to_string(),
        ];
        let error = retain_carried(&lists, Network::Mainnet, &mut none, "PIR").unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("none of the 2 predefined PIR servers"),
            "{message}"
        );
        assert!(!message.contains("example.org"), "{message}");
        assert!(!message.contains("refreshed"), "no refresh runs: {message}");

        let mut empty = Vec::new();
        retain_carried(&lists, Network::Mainnet, &mut empty, "vote").expect("nothing listed");
    }

    #[test]
    fn retain_carried_follows_the_list_the_gateway_published() {
        use zcash_voting::types::Network;
        let lists = lists();
        install_list(&lists, &["new-vote.example.org"]);
        let mut endpoints = vec![
            "https://zvote.zfnd.org".to_string(),
            "https://new-vote.example.org".to_string(),
        ];
        retain_carried(&lists, Network::Mainnet, &mut endpoints, "vote").expect("one is carried");
        assert_eq!(endpoints, ["https://new-vote.example.org"]);
    }

    #[test]
    fn retain_carried_says_to_try_again_while_the_list_is_being_refreshed() {
        use zcash_voting::types::Network;
        let lists = lists();
        let hosts = lists
            .hosts(zodl_ohttp_client::Network::Mainnet)
            .expect("configured");
        let _running = hosts.begin_refresh().expect("due");
        let mut endpoints = vec!["https://uncarried.example.org".to_string()];
        let message = retain_carried(&lists, Network::Mainnet, &mut endpoints, "vote")
            .unwrap_err()
            .to_string();
        assert!(message.ends_with(REFRESHING_SUFFIX), "{message}");
    }

    #[test]
    fn the_route_is_decided_by_the_list_as_it_is_and_refuses_a_server_it_does_not_carry() {
        use zcash_voting::types::Network;
        let lists = lists();
        install_list(&lists, &["new-vote.example.org"]);
        assert!(
            ZodlOhttpRoute::new(&lists, "https://new-vote.example.org/x", Network::Mainnet).is_ok()
        );
        let refused = ZodlOhttpRoute::new(&lists, "https://zvote.zfnd.org/x", Network::Mainnet);
        assert!(
            refused.is_err(),
            "the published list replaced the bootstrap one"
        );
    }

    #[test]
    fn admit_passes_a_carried_server_without_a_refresh() {
        use zcash_voting::types::Network;
        let lists = lists();
        let route = ZodlOhttpRoute::new(&lists, "https://zvote.zfnd.org/x", Network::Mainnet)
            .expect("carried");
        let ran = std::sync::atomic::AtomicBool::new(false);
        let authority =
            futures_executor_block_on(route.admit("https://ZVote.Zfnd.org/y", || async {
                ran.store(true, Ordering::SeqCst);
            }))
            .expect("carried");
        assert_eq!(authority, "zvote.zfnd.org");
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn admit_refreshes_once_before_refusing_and_passes_what_the_refresh_brings() {
        use zcash_voting::types::Network;
        let lists = lists();
        let route = ZodlOhttpRoute::new(&lists, "https://zvote.zfnd.org/x", Network::Mainnet)
            .expect("carried");
        let refreshed = std::sync::atomic::AtomicUsize::new(0);
        // No list was fetched yet, so a refresh is worth running before a refusal.
        let authority =
            futures_executor_block_on(route.admit("https://new-vote.example.org/y", || async {
                refreshed.fetch_add(1, Ordering::SeqCst);
                install_list(&lists, &["new-vote.example.org"]);
            }))
            .expect("the refresh brought it");
        assert_eq!(authority, "new-vote.example.org");
        assert_eq!(refreshed.load(Ordering::SeqCst), 1);

        // A server no list carries is refused after that one refresh; none runs for a carried one.
        let refreshed = std::sync::atomic::AtomicUsize::new(0);
        let refused =
            futures_executor_block_on(route.admit("https://nope.example.org/y", || async {
                refreshed.fetch_add(1, Ordering::SeqCst);
            }));
        assert!(refused.is_err());
        assert!(refused.unwrap_err().to_string().contains("not carried"));
    }

    #[test]
    fn admit_refuses_what_is_not_a_plain_https_server_before_asking_the_list() {
        use zcash_voting::types::Network;
        let lists = lists();
        let route = ZodlOhttpRoute::new(&lists, "https://zvote.zfnd.org/x", Network::Mainnet)
            .expect("carried");
        for url in [
            "http://zvote.zfnd.org/",
            "https://zvote.zfnd.org:8443/",
            "https://u@zvote.zfnd.org/",
        ] {
            let refused = futures_executor_block_on(
                route.admit(url, || async { panic!("no refresh for {url}") }),
            );
            assert!(refused.is_err(), "{url}");
        }
    }

    /// Drives a future that never waits on anything but ready futures.
    fn futures_executor_block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(future)
    }
}
