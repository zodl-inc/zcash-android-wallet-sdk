//! The OHTTP configuration the app installs once at startup.
//!
//! The library carries no OHTTP endpoint or key, neither in its sources nor from its build. The
//! app passes the configuration of mainnet and testnet in through
//! `cash.z.ecc.android.sdk.Ohttp.configure`, which reaches [`install`] through
//! `RustOhttpTool.nativeConfigure`. Every OHTTP path of the library reads it through
//! [`installed_networks`]: the key-configuration check and the relay and DNS lookups of the Kotlin
//! transport (`ohttp.rs`), the gateway classification of the Tor paths (`tor.rs`), each start of
//! the Slipstream engine and its restore anchor (`slipstream/`), the relay health exports
//! (`slipstream/health.rs`) and each voting session as it opens (`voting/`).
//!
//! The gateway host lists ([`installed_third_party_hosts`]) are kept with the configuration and are
//! built when it is installed, from the compiled bootstrap list (`ohttp_hosts.rs`).
//!
//! The configuration is set once per process: the first successful install wins, an identical
//! one later is accepted and changes nothing, a different one is refused. Until it is installed,
//! and for a network passed as null, OHTTP is off: no host is that network's gateway, so its
//! servers are plain servers.

use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use anyhow::anyhow;
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{JNI_FALSE, jboolean, jstring},
};
use zodl_ohttp_client::{
    Network, OhttpConfig, OhttpConfigParams, OhttpNetworks, RelayWeightsStatus,
};

use crate::ohttp_hosts::HostLists;
use crate::utils::{catch_unwind, exception::unwrap_exc_or, java_nullable_string_to_rust};

/// The installed configuration together with the gateway host lists that belong to it.
#[derive(Clone)]
struct Installed {
    networks: Arc<OhttpNetworks>,
    hosts: Arc<HostLists>,
}

impl Installed {
    /// The pair for `networks`, whose host lists start from the compiled bootstrap list.
    fn new(networks: OhttpNetworks) -> Self {
        let networks = Arc::new(networks);
        let hosts = Arc::new(HostLists::bootstrapped(Arc::clone(&networks)));
        Self { networks, hosts }
    }
}

/// The installed configuration and its host lists, `None` until [`install`] succeeds. Never edited
/// in place, so a reader that keeps an `Arc` keeps one complete configuration.
static INSTALLED: RwLock<Option<Installed>> = RwLock::new(None);

/// What the readers return while nothing is installed: both networks off.
static OFF: LazyLock<Installed> = LazyLock::new(|| Installed::new(OhttpNetworks::default()));

/// The configuration installed now; both networks are off until one is installed. A caller that
/// looks up more than one thing reads it once and keeps the `Arc`, so that its lookups agree.
pub(crate) fn installed_networks() -> Arc<OhttpNetworks> {
    read_installed().networks
}

/// The gateway host lists installed now, which belong to the configuration of
/// [`installed_networks`] (`networks()` of the lists is that very `Arc`). Both networks are off
/// until a configuration is installed. They are built when it is, so they start from the bootstrap
/// list.
pub(crate) fn installed_third_party_hosts() -> Arc<HostLists> {
    read_installed().hosts
}

fn read_installed() -> Installed {
    INSTALLED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map_or_else(|| OFF.clone(), Installed::clone)
}

/// Why [`install`] refused a configuration. Neither message carries a configured value.
#[derive(Debug)]
pub(crate) enum InstallError {
    /// A value breaks its rule, or the two networks share one: names the network, the field
    /// and the rule.
    Invalid(String),
    /// Another configuration is already installed; it stays.
    AlreadyInstalled,
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::Invalid(message) => f.write_str(message),
            InstallError::AlreadyInstalled => f.write_str(
                "OHTTP configuration: a different configuration is already installed; it is set once per process",
            ),
        }
    }
}

/// The configuration of one network as the app passed it: gateway host, relay URL, key DNS name,
/// signing key and relay weights key, or none (`None`, OHTTP off for that network). The first four
/// are required; the relay weights key may be empty (no key: no relay weights block is read).
pub(crate) type NetworkValues = Option<[String; 5]>;

/// Checks the values of both networks and installs them, once per process.
///
/// Each network has all four required values (and an optional relay weights key) or none,
/// every value is checked by `zodl-ohttp-client`'s rule for it, and the two networks share no value (ignoring ASCII case). Values are taken as
/// given (the relay URL is kept in its canonical form, which `OhttpConfig::relay_url` returns);
/// the Kotlin API trims them and lower-cases the host names before they get here.
/// Installing a configuration equal to the installed one succeeds and changes nothing.
pub(crate) fn install(mainnet: NetworkValues, testnet: NetworkValues) -> Result<(), InstallError> {
    let networks = networks_from(mainnet, testnet).map_err(InstallError::Invalid)?;
    let mut installed = INSTALLED.write().unwrap_or_else(PoisonError::into_inner);
    match installed.as_ref() {
        None => {
            *installed = Some(Installed::new(networks));
            Ok(())
        }
        Some(current) if *current.networks == networks => Ok(()),
        Some(_) => Err(InstallError::AlreadyInstalled),
    }
}

/// The validated configuration of both networks, or the message of the first value refused.
fn networks_from(mainnet: NetworkValues, testnet: NetworkValues) -> Result<OhttpNetworks, String> {
    let mainnet = network_config(Network::Mainnet, mainnet)?;
    let testnet = network_config(Network::Testnet, testnet)?;
    OhttpNetworks::new(mainnet, testnet).map_err(|error| error.to_string())
}

fn network_config(network: Network, values: NetworkValues) -> Result<Option<OhttpConfig>, String> {
    let Some(
        [
            gateway_host,
            relay_url,
            keys_dns_name,
            signing_pubkey,
            relay_weights_pubkey,
        ],
    ) = values
    else {
        return Ok(None);
    };
    let named = |error: &dyn std::fmt::Display| format!("{}: {error}", network.as_str());
    let config = OhttpConfig::new(OhttpConfigParams {
        gateway_host: &gateway_host,
        relay_url: &relay_url,
        keys_dns_name: &keys_dns_name,
        signing_pubkey: &signing_pubkey,
    })
    .map_err(|error| named(&error))?;
    // An empty key is none: the configuration is exactly as without one.
    config
        .with_relay_weights_key(&relay_weights_pubkey)
        .map(Some)
        .map_err(|error| named(&error))
}

/// The five values of one network from the JVM, `None` when the gateway host is null (OHTTP off
/// for the network). A null among the other three required ones, with a gateway host set, is an
/// empty value, which [`OhttpConfig::new`] refuses by name; a null relay weights key is none.
fn jni_network_values(env: &mut JNIEnv, values: [&JString; 5]) -> anyhow::Result<NetworkValues> {
    let [
        gateway_host,
        relay_url,
        keys_dns_name,
        signing_pubkey,
        relay_weights_pubkey,
    ] = values;
    let Some(gateway_host) = java_nullable_string_to_rust(env, gateway_host)? else {
        return Ok(None);
    };
    let relay_url = java_nullable_string_to_rust(env, relay_url)?.unwrap_or_default();
    let keys_dns_name = java_nullable_string_to_rust(env, keys_dns_name)?.unwrap_or_default();
    let signing_pubkey = java_nullable_string_to_rust(env, signing_pubkey)?.unwrap_or_default();
    let relay_weights_pubkey =
        java_nullable_string_to_rust(env, relay_weights_pubkey)?.unwrap_or_default();
    Ok(Some([
        gateway_host,
        relay_url,
        keys_dns_name,
        signing_pubkey,
        relay_weights_pubkey,
    ]))
}

/// Installs the OHTTP configuration of mainnet and testnet for the process (see [`install`]). A
/// null gateway host turns OHTTP off for that network. Throws `IllegalArgumentException` when a
/// value breaks its rule (the message names the network, the field and the rule, never the
/// value) and `IllegalStateException` when a different configuration is already installed; in
/// both cases nothing changes.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeConfigure<'local>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    mainnet_gateway_host: JString<'local>,
    mainnet_relay_url: JString<'local>,
    mainnet_keys_dns_name: JString<'local>,
    mainnet_signing_pubkey: JString<'local>,
    mainnet_relay_weights_pubkey: JString<'local>,
    testnet_gateway_host: JString<'local>,
    testnet_relay_url: JString<'local>,
    testnet_keys_dns_name: JString<'local>,
    testnet_signing_pubkey: JString<'local>,
    testnet_relay_weights_pubkey: JString<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let mainnet = jni_network_values(
            env,
            [
                &mainnet_gateway_host,
                &mainnet_relay_url,
                &mainnet_keys_dns_name,
                &mainnet_signing_pubkey,
                &mainnet_relay_weights_pubkey,
            ],
        )?;
        let testnet = jni_network_values(
            env,
            [
                &testnet_gateway_host,
                &testnet_relay_url,
                &testnet_keys_dns_name,
                &testnet_signing_pubkey,
                &testnet_relay_weights_pubkey,
            ],
        )?;
        install(mainnet, testnet).map_err(|error| {
            let class = match error {
                InstallError::Invalid(_) => "java/lang/IllegalArgumentException",
                InstallError::AlreadyInstalled => "java/lang/IllegalStateException",
            };
            let message = error.to_string();
            // A pending exception wins over the generic one `unwrap_exc_or` would throw.
            let _ = env.throw_new(class, &message);
            anyhow!(message)
        })
    });
    unwrap_exc_or(&mut env, res, ())
}

/// The id of the relay weights block in force for testnet (`is_testnet`) or mainnet, for a
/// diagnostics screen; empty when the relays have the app's own (equal) shares: no key, no valid
/// block held, or OHTTP off for the network.
pub(crate) fn relay_weights_block_id(is_testnet: bool) -> String {
    let network = if is_testnet {
        Network::Testnet
    } else {
        Network::Mainnet
    };
    match installed_networks()
        .get(network)
        .map(OhttpConfig::relay_weights)
    {
        Some(RelayWeightsStatus::Block(block)) => block.id(),
        _ => String::new(),
    }
}

/// [`relay_weights_block_id`] for the JVM: never null.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_RustOhttpTool_nativeRelayWeightsBlockId<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    is_testnet: jboolean,
) -> jstring {
    let res = catch_unwind(&mut env, |env| {
        Ok(env
            .new_string(relay_weights_block_id(is_testnet != JNI_FALSE))?
            .into_raw())
    });
    unwrap_exc_or(&mut env, res, std::ptr::null_mut())
}

/// Serializes the tests that install a configuration or read the installed one: it is
/// process-wide, and the test harness runs tests on parallel threads of one process. Every test
/// that touches it holds [`InstalledGuard`] for its whole body.
#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Exclusive use of the installed configuration for one test; the one installed before is put
/// back when the guard drops, also after a failed test.
#[cfg(test)]
pub(crate) struct InstalledGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous: Option<Installed>,
}

#[cfg(test)]
impl Drop for InstalledGuard {
    fn drop(&mut self) {
        *INSTALLED.write().unwrap_or_else(PoisonError::into_inner) = self.previous.take();
    }
}

#[cfg(test)]
impl InstalledGuard {
    /// Replaces the installed configuration for this test, bypassing set-once.
    pub(crate) fn set(&self, networks: Option<OhttpNetworks>) {
        *INSTALLED.write().unwrap_or_else(PoisonError::into_inner) = networks.map(Installed::new);
    }
}

/// Takes the installed configuration for the calling test, starting with none installed.
#[cfg(test)]
pub(crate) fn lock_installed() -> InstalledGuard {
    let lock = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = INSTALLED
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    InstalledGuard {
        _lock: lock,
        previous,
    }
}

/// The example configuration of the tests: RFC 2606 names, and the public keys of RFC 8032 §7.1
/// TEST 1 (mainnet) and TEST 2 (testnet) as signing keys.
#[cfg(test)]
pub(crate) mod example {
    use zodl_ohttp_client::{OhttpConfig, OhttpConfigParams, OhttpNetworks};

    pub(crate) const MAINNET: OhttpConfigParams<'static> = OhttpConfigParams {
        gateway_host: "ohttp-gateway.example",
        relay_url: "https://relay-mainnet.example/relay",
        keys_dns_name: "mainnet.ohttp-keys.example",
        signing_pubkey: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    };

    pub(crate) const TESTNET: OhttpConfigParams<'static> = OhttpConfigParams {
        gateway_host: "ohttp-gateway-testnet.example",
        relay_url: "https://relay-testnet.example/relay",
        keys_dns_name: "testnet.ohttp-keys.example",
        signing_pubkey: "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
    };

    pub(crate) fn config(params: OhttpConfigParams<'_>) -> OhttpConfig {
        OhttpConfig::new(params).expect("valid example values")
    }

    /// Both networks on, with the example values.
    pub(crate) fn networks() -> OhttpNetworks {
        OhttpNetworks::new(Some(config(MAINNET)), Some(config(TESTNET))).expect("example networks")
    }

    /// Example relay weights keys: the public keys of RFC 8032 §7.1 TEST 3 (mainnet) and
    /// TEST 1024 (testnet), distinct from the signing keys above.
    pub(crate) const MAINNET_WEIGHTS_KEY: &str =
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";
    pub(crate) const TESTNET_WEIGHTS_KEY: &str =
        "278117fc144c72340f67d0f2316e8386ceffbf2b2428c9c51fef7c597f1d426e";

    /// The values of `params` without a relay weights key, as [`super::install`] takes them.
    pub(crate) fn values(params: OhttpConfigParams<'_>) -> super::NetworkValues {
        values_with_weights_key(params, "")
    }

    /// The values of `params` with the relay weights key `key`.
    pub(crate) fn values_with_weights_key(
        params: OhttpConfigParams<'_>,
        key: &str,
    ) -> super::NetworkValues {
        Some([
            params.gateway_host.to_string(),
            params.relay_url.to_string(),
            params.keys_dns_name.to_string(),
            params.signing_pubkey.to_string(),
            key.to_string(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use example::{
        MAINNET, MAINNET_WEIGHTS_KEY, TESTNET, TESTNET_WEIGHTS_KEY, values, values_with_weights_key,
    };

    #[test]
    fn nothing_installed_means_ohttp_off() {
        let _guard = lock_installed();
        let networks = installed_networks();
        assert!(networks.get(Network::Mainnet).is_none());
        assert!(networks.get(Network::Testnet).is_none());
        assert_eq!(networks.relay_for(MAINNET.gateway_host), None);
    }

    #[test]
    fn a_valid_configuration_is_installed_and_read_back() {
        let _guard = lock_installed();
        install(values(MAINNET), None).unwrap();
        let networks = installed_networks();
        assert_eq!(
            networks.relay_for(MAINNET.gateway_host),
            Some(MAINNET.relay_url)
        );
        assert!(networks.get(Network::Testnet).is_none());
    }

    #[test]
    fn the_configuration_is_set_once() {
        let _guard = lock_installed();
        install(values(MAINNET), values(TESTNET)).unwrap();
        // The same configuration again: accepted, nothing changes.
        install(values(MAINNET), values(TESTNET)).unwrap();
        // A different one: refused, the first stays.
        assert!(matches!(
            install(values(MAINNET), None),
            Err(InstallError::AlreadyInstalled)
        ));
        assert_eq!(
            installed_networks().relay_for(TESTNET.gateway_host),
            Some(TESTNET.relay_url)
        );
    }

    #[test]
    fn both_networks_off_is_a_configuration_too() {
        let _guard = lock_installed();
        install(None, None).unwrap();
        assert!(matches!(
            install(values(MAINNET), None),
            Err(InstallError::AlreadyInstalled)
        ));
        assert_eq!(installed_networks().relay_for(MAINNET.gateway_host), None);
    }

    #[test]
    fn an_invalid_value_is_refused_by_name_without_the_value_and_installs_nothing() {
        let _guard = lock_installed();
        let upper = Some([
            "OHTTP-GATEWAY.example".to_string(),
            MAINNET.relay_url.to_string(),
            MAINNET.keys_dns_name.to_string(),
            MAINNET.signing_pubkey.to_string(),
            String::new(),
        ]);
        let Err(InstallError::Invalid(message)) = install(upper, None) else {
            panic!("an upper-case gateway host must be refused");
        };
        assert!(message.starts_with("mainnet: "), "{message}");
        assert!(!message.contains("OHTTP-GATEWAY"), "{message}");
        let padded = Some([
            MAINNET.gateway_host.to_string(),
            MAINNET.relay_url.to_string(),
            MAINNET.keys_dns_name.to_string(),
            format!("{}\n", MAINNET.signing_pubkey),
            String::new(),
        ]);
        assert!(matches!(
            install(padded, None),
            Err(InstallError::Invalid(_))
        ));
        let missing = Some([
            MAINNET.gateway_host.to_string(),
            String::new(),
            MAINNET.keys_dns_name.to_string(),
            MAINNET.signing_pubkey.to_string(),
            String::new(),
        ]);
        assert!(matches!(
            install(missing, None),
            Err(InstallError::Invalid(_))
        ));
        // Nothing was installed: a valid configuration still is.
        install(values(MAINNET), None).unwrap();
    }

    #[test]
    fn the_two_networks_must_not_share_a_value() {
        let _guard = lock_installed();
        let shared = Some([
            TESTNET.gateway_host.to_string(),
            TESTNET.relay_url.to_string(),
            TESTNET.keys_dns_name.to_string(),
            MAINNET.signing_pubkey.to_string(),
            String::new(),
        ]);
        assert!(matches!(
            install(values(MAINNET), shared),
            Err(InstallError::Invalid(_))
        ));
        assert!(installed_networks().get(Network::Mainnet).is_none());
    }

    #[test]
    fn no_relay_weights_key_is_off() {
        let _guard = lock_installed();
        install(values(MAINNET), values(TESTNET)).unwrap();
        let networks = installed_networks();
        let mainnet = networks.get(Network::Mainnet).unwrap();
        assert!(mainnet.relay_weights_key().is_none());
        assert!(matches!(
            mainnet.relay_weights(),
            RelayWeightsStatus::AppDefaults
        ));
        assert_eq!(*mainnet, example::config(MAINNET));
        assert_eq!(relay_weights_block_id(false), "");
        assert_eq!(relay_weights_block_id(true), "");
    }

    #[test]
    fn a_valid_relay_weights_key_is_set() {
        let _guard = lock_installed();
        install(
            values_with_weights_key(MAINNET, MAINNET_WEIGHTS_KEY),
            values_with_weights_key(TESTNET, TESTNET_WEIGHTS_KEY),
        )
        .unwrap();
        let networks = installed_networks();
        for network in [Network::Mainnet, Network::Testnet] {
            let config = networks.get(network).unwrap();
            assert!(config.relay_weights_key().is_some());
            // No block held yet: the app's shares.
            assert!(matches!(
                config.relay_weights(),
                RelayWeightsStatus::AppDefaults
            ));
        }
        assert_eq!(relay_weights_block_id(false), "");
        // The relays are those of the configuration without a key.
        assert_eq!(
            networks.relay_for(MAINNET.gateway_host),
            Some(MAINNET.relay_url)
        );
    }

    #[test]
    fn an_invalid_relay_weights_key_is_refused_by_name_without_the_value() {
        let _guard = lock_installed();
        let bad = "zz".repeat(32);
        let Err(InstallError::Invalid(message)) =
            install(None, values_with_weights_key(TESTNET, &bad))
        else {
            panic!("a malformed relay weights key must be refused");
        };
        assert!(message.starts_with("testnet: "), "{message}");
        assert!(message.contains("relay_weights_pubkey"), "{message}");
        assert!(!message.contains(&bad), "{message}");
        assert!(installed_networks().get(Network::Testnet).is_none());
    }

    #[test]
    fn a_relay_weights_key_equal_to_a_signing_key_is_refused() {
        let _guard = lock_installed();
        // The network's own signing key.
        let Err(InstallError::Invalid(message)) = install(
            values_with_weights_key(MAINNET, MAINNET.signing_pubkey),
            None,
        ) else {
            panic!("the signing key must not be the relay weights key");
        };
        assert!(message.starts_with("mainnet: "), "{message}");
        assert!(message.contains("relay_weights_pubkey"), "{message}");
        assert!(!message.contains(MAINNET.signing_pubkey), "{message}");
        // The other network's signing key: refused for the network whose relay weights key it
        // is, naming that key's field.
        let Err(InstallError::Invalid(message)) = install(
            values_with_weights_key(MAINNET, TESTNET.signing_pubkey),
            values(TESTNET),
        ) else {
            panic!("the other network's signing key must not be the relay weights key");
        };
        assert!(message.contains("mainnet"), "{message}");
        assert!(message.contains("relay_weights_pubkey"), "{message}");
        assert!(!message.contains(TESTNET.signing_pubkey), "{message}");
        assert!(installed_networks().get(Network::Mainnet).is_none());
    }
}
