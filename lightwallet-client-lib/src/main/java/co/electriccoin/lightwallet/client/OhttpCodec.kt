package co.electriccoin.lightwallet.client

/**
 * The protocol half of an Oblivious HTTP (RFC 9458) exchange, as implemented by the shared
 * `zodl-ohttp-client` core (Rust) for the Android profile: key selection, the signed key
 * configuration envelope, Binary HTTP, HPKE, the classification of the relay's answer and the size
 * caps. The Kotlin transport keeps the I/O, the key cache, the relay loop and the relay tables.
 *
 * This module does not depend on the native library; `backend-lib` provides the implementation
 * (`RustOhttpTool`) and the SDK wires it (`cash.z.ecc.android.sdk.util.OhttpCodecFactory`).
 *
 * **One sealing per attempt.** The gateway answers a repeated nonce with 409, so [encapsulate] must
 * be called again for every attempt, a post moved to another relay before anything was sent included. The
 * [OhttpSealedRequest.opener] is single use: call its [OhttpResponseOpener.open] or
 * [OhttpResponseOpener.openStream] once, or [OhttpResponseOpener.close] it.
 *
 * Failures are [KeyConfigVerificationFailedException] (the signed key configuration was rejected)
 * or [OhttpException] (anything else). Their messages never contain request or response content.
 */
@Suppress("TooManyFunctions")
interface OhttpCodec {
    /** The preset's headers, size caps and key cache rules. Constant for the lifetime of the codec. */
    fun profileInfo(): OhttpProfileInfo

    /**
     * Returns the relay URL for a given gateway host, or null if the host is not the gateway of a
     * network the installed OHTTP configuration turns on (OHTTP unavailable for it). There are no
     * built-in values: the app installs them (`cash.z.ecc.android.sdk.Ohttp.configure`).
     */
    fun relayUrlFor(gatewayHost: String): String?

    /**
     * The relays of the gateway [gatewayHost] in configuration order, canonical; empty when OHTTP is
     * unavailable for it. A network's relay may be a list: the first one is [relayUrlFor] (the stable
     * relay: gateway checks, cache keys, health identity, the signed key configuration), the others are
     * where the key configuration is fetched when that fails. One relay by default.
     */
    fun relaysFor(gatewayHost: String): List<String> = listOfNotNull(relayUrlFor(gatewayHost))

    /**
     * The relay to post ONE request to [gatewayHost] through: with a relay list a fresh random choice on
     * every call, each relay an equal share, passed on while the relay drawn is held out after a failure
     * or paused by a `Retry-After`; with one relay (the default), [relayUrlFor]. Use the string for that
     * post, its pause check and its outcome report ([noteRelayFailure], [noteRelaySuccess]), never as a
     * cache or connection pool key.
     */
    fun chooseRelayFor(gatewayHost: String): String? = relayUrlFor(gatewayHost)

    /**
     * [chooseRelayFor] passing over the relays of [ineligible], which the caller cannot send to now (a pause
     * it keeps per relay, which the native selector does not see): such a relay is never returned and never
     * let through as the probe after its hold, so a choice the caller cannot use spends no probe. Null when
     * no eligible relay can take the request now (none is eligible, or every eligible one has its probe
     * out): the request then fails locally, nothing sent. An eligible relay paused by a `Retry-After` the
     * native table holds may still be returned; check the pause before sending.
     *
     * The choice comes with its [OhttpRelayChoice.probe]: keep it with the request and pass it back with every
     * report of that request ([noteRelayFailure], [noteRelaySuccess], [noteRelayAnswered]), so that only the
     * report of a relay's current probe ends that probe. Call this only for a request that will be sent: a
     * choice may make its request the relay's probe. The default draws with [chooseRelayFor], gives null for an
     * ineligible draw and never a probe.
     */
    fun chooseRelayWhere(
        gatewayHost: String,
        ineligible: Set<String>,
    ): OhttpRelayChoice? =
        chooseRelayFor(gatewayHost)
            ?.takeIf { it !in ineligible }
            ?.let { OhttpRelayChoice(it, OhttpRelayChoice.NO_PROBE) }

    /**
     * Reports that the post through [relayUrl], sent [sentNanosAgo] ns ago (measured with
     * [System.nanoTime]), failed at the relay: no connection, a broken exchange, an outer status for
     * which [relayStatusFailsOver] holds, an answer that is no sealed response or does not open. The
     * relay is then held out of the choice for a while (only where its list has another relay). [probe] is
     * the [OhttpRelayChoice.probe] of the request's choice. No-op by default.
     */
    fun noteRelayFailure(
        relayUrl: String,
        sentNanosAgo: Long,
        probe: ULong = OhttpRelayChoice.NO_PROBE,
    ) = Unit

    /**
     * Reports that the post through [relayUrl], with the [OhttpRelayChoice.probe] [probe] of its choice, got an
     * outer status about the request itself ([relayStatusAnswered]): the relay answered, which ends its current
     * probe after a hold, neither a success nor a failure. The request is still refused and never sent again.
     * No-op by default.
     */
    fun noteRelayAnswered(
        relayUrl: String,
        probe: ULong,
    ) = Unit

    /**
     * Whether an outer answer with [status] is a refusal about the request itself, reported with
     * [noteRelayAnswered]: 400, 409, 413, 415, 422, 426.
     */
    fun relayStatusAnswered(status: Int): Boolean = status in ANSWERED_STATUSES

    /**
     * Reports that the sealed answer to the post through [relayUrl], sent [sentNanosAgo] ns ago with the
     * [OhttpRelayChoice.probe] [probe] of its choice, completed.
     */
    fun noteRelaySuccess(
        relayUrl: String,
        sentNanosAgo: Long,
        probe: ULong = OhttpRelayChoice.NO_PROBE,
    ) = Unit

    /**
     * Whether an outer answer with [status] counts as its relay's failure ([noteRelayFailure]): 429, any
     * 5xx, a redirect, and 401, 403, 404, 405, 407, 421 (a relay that cannot deliver). Not 400, 409,
     * 413, 415 or 422, which concern the request or its key and are the same through any relay.
     */
    fun relayStatusFailsOver(status: Int): Boolean =
        status in REDIRECT_STATUSES || status in SERVER_ERROR_STATUSES || status in RELAY_REFUSAL_STATUSES

    /** The URL of the signed key configuration of the relay at [relayUrl]. */
    fun signedConfigUrl(relayUrl: String): String

    /**
     * Checks the signed envelope [envelopeJson] fetched for the gateway [gatewayHost] at
     * [nowSeconds] (Unix time) and returns the gateway key in it.
     *
     * @throws KeyConfigVerificationFailedException if the envelope or the key document is rejected
     */
    fun verifyKeyConfig(
        gatewayHost: String,
        envelopeJson: ByteArray,
        nowSeconds: Long,
    ): OhttpVerifiedKey

    /**
     * Seals [request] to [key] (an [OhttpVerifiedKey.key]).
     *
     * @throws OhttpException if the request cannot be encoded or sealed, or is larger than the cap
     */
    fun encapsulate(
        key: ByteArray,
        request: OhttpCodecRequest,
    ): OhttpSealedRequest

    /**
     * Records that the relay at [relayUrl] asked for [delayMs] before the next request (an outer
     * 429's `Retry-After`) where the native transports see it too. No-op by default.
     */
    fun noteRelayBackoff(
        relayUrl: String,
        delayMs: Long,
    ) = Unit

    /** What is left, in ms, of a pause the relay at [relayUrl] asked any native transport for; 0 if none. */
    fun relayBackoffRemainingMs(relayUrl: String): Long = 0

    /**
     * Returns the DNS name of the signed Key Configuration TXT record for [gatewayHost], from the installed
     * OHTTP configuration of its network. Used for DNS-over-HTTPS fallback when the relay fetch fails.
     * Throws [KeyConfigVerificationFailedException] when the host is not a configured gateway.
     */
    fun keyConfigDnsName(gatewayHost: String): String

    /**
     * Returns the DoH query URL (JSON API) for [resolver] and [gatewayHost]: the URL to GET
     * to fetch the TXT record as JSON.
     */
    fun dohQueryUrl(resolver: String, gatewayHost: String): String

    /**
     * Parses a DoH JSON response [dohBody] (the body of `GET dohQueryUrl(...)`) and extracts
     * the signed envelope, which can then be verified with [verifyKeyConfig].
     *
     * @throws OhttpException if the DoH response is malformed or the envelope cannot be parsed
     */
    fun envelopeFromDohJson(dohBody: ByteArray, gatewayHost: String): ByteArray

    /**
     * Returns the DNS-over-HTTPS resolvers tried in order: Cloudflare, then Google.
     */
    fun dohResolvers(): Array<String>

    /**
     * The `:authority` to send a request for [host] with, in lower case, when the gateway of the network
     * (testnet when [testnet], else mainnet) carries [host] as a third-party host: an exact, case-insensitive
     * match against the host list that gateway published (the compiled list until it was fetched). Null when
     * it does not, and while OHTTP is off for the network. Nothing is reached directly: a host that is not
     * carried has no route.
     */
    fun thirdPartyCarriedAuthority(
        testnet: Boolean,
        host: String,
    ): String? = null

    /**
     * Whether a refresh of the network's host list is worth running before a host that is not carried is
     * refused. When true, [thirdPartyBeginRefresh] and ask [thirdPartyCarriedAuthority] again before refusing.
     * False while OHTTP is off for the network.
     */
    fun thirdPartyRefreshBeforeRefusing(testnet: Boolean): Boolean = false

    /**
     * Whether a refresh of the network's host list is running. A host that is not carried may be in the list
     * it brings, so a refusal while one runs is temporary. False while OHTTP is off for the network.
     */
    fun thirdPartyIsRefreshing(testnet: Boolean): Boolean = false

    /**
     * Reports the gateway's answer to a request for [host] (the inner `status` and `body`). Returns true when
     * it is `403 unknown authority` for a host of the list held and a refresh was asked for: use another
     * server of the service now, and the list is fetched again at the next [thirdPartyBeginRefresh].
     */
    fun thirdPartyNoteAnswer(
        testnet: Boolean,
        host: String,
        status: Int,
        body: ByteArray,
    ): Boolean = false

    /**
     * Begins a refresh of the network's host list when one is due. Null when none is due, when one is
     * running, or while OHTTP is off for the network. The caller sends the request the handle describes over
     * its own OHTTP transport, and ends the handle with [OhttpHostListRefresh.finish] or
     * [OhttpHostListRefresh.fail] (a handle that is only [OhttpHostListRefresh.close]d fails).
     */
    fun thirdPartyBeginRefresh(testnet: Boolean): OhttpHostListRefresh? = null
}

// The outer statuses of the default [OhttpCodec.relayStatusFailsOver]. `relay_status_fails_over` of the native
// core is authoritative (the native codec asks it); this copy serves other codecs and is pinned by a unit test.
@Suppress("MagicNumber")
private val REDIRECT_STATUSES = 300..399

@Suppress("MagicNumber")
private val SERVER_ERROR_STATUSES = 500..599

@Suppress("MagicNumber")
private val RELAY_REFUSAL_STATUSES = setOf(401, 403, 404, 405, 407, 421, 429)

// The outer statuses of the default [OhttpCodec.relayStatusAnswered], as `relay_status_answered` of the native
// core (authoritative; this copy serves other codecs and is pinned by a unit test).
@Suppress("MagicNumber")
private val ANSWERED_STATUSES = setOf(400, 409, 413, 415, 422, 426)

/**
 * A relay choice ([OhttpCodec.chooseRelayWhere]): the relay [url] to post one request to, and [probe], the raw
 * bits of the native core's `RelayProbe` (opaque; [NO_PROBE] for a request that is no probe). Pass [probe]
 * back unchanged with the request's report; never make up a value.
 */
class OhttpRelayChoice(
    val url: String,
    val probe: ULong,
) {
    companion object {
        /** `RelayProbe::NONE`: the choice let no probe through. */
        const val NO_PROBE: ULong = 0uL
    }
}

/** The request of an [OhttpCodec.encapsulate]: what the gateway forwards to its backend. */
class OhttpCodecRequest(
    val method: String,
    val scheme: String,
    val authority: String,
    val path: String,
    val headers: List<Pair<String, String>>,
    val body: ByteArray,
)

/** The backend's response, opened. */
class OhttpCodecResponse(
    val status: Int,
    val headers: List<Pair<String, String>>,
    val trailers: List<Pair<String, String>>,
    val body: ByteArray,
) {
    /** Case-insensitive lookup across headers then trailers. */
    fun field(name: String): String? =
        (headers.asSequence() + trailers.asSequence())
            .firstOrNull { it.first.equals(name, ignoreCase = true) }
            ?.second
}

/**
 * The gateway key of a verified signed key configuration.
 *
 * @property key the 33 public bytes to pass to [OhttpCodec.encapsulate]
 * @property notAfter Unix time (seconds) up to which the key may be used
 * @property network `mainnet` or `testnet`
 */
class OhttpVerifiedKey(
    val key: ByteArray,
    val notAfter: Long,
    val network: String,
)

/**
 * Opens the relay's answer to an OHTTP sealed request. Single use: [open] or [openStream] consumes
 * the opener, [close] frees it if not consumed. [close] is idempotent and thread-safe; a second
 * [open] or [openStream] throws [IllegalStateException].
 *
 * The response secret never enters the JVM; implementations wrap an opaque native handle.
 */
interface OhttpResponseOpener : java.io.Closeable {
    /**
     * Classifies the relay's answer (its outer [outerStatus], [contentType] and [body]) and, if it
     * is a sealed response, opens it. [attempt] is 0 for the post of a request (a request is never
     * posted again after an [OhttpCompletion.RefetchKeyConfig]; 1 classifies an outer 400/422 as refused).
     *
     * The opener is consumed whatever happens, an exception included: never call [close] afterwards.
     *
     * @throws OhttpException if the answer does not open or is not a response
     * @throws IllegalStateException if the opener is already spent or freed
     */
    suspend fun open(
        outerStatus: Int,
        contentType: String?,
        body: ByteArray,
        attempt: Int,
    ): OhttpCompletion

    /**
     * Starts opening the sealed answer of an outer [outerStatus] (a 200) as it is read: feed the body
     * to [OhttpResponseDecoder.push] as it arrives. The opener is consumed whatever happens.
     *
     * @throws OhttpException if the outer response is not a sealed answer
     * @throws IllegalStateException if the opener is already spent or freed
     */
    fun openStream(
        outerStatus: Int,
        contentType: String?,
        attempt: Int,
    ): OhttpResponseDecoder

    /** Frees the opener if [open] or [openStream] has not consumed it. Idempotent. */
    override fun close()
}

/**
 * Opens a sealed answer chunk by chunk, as [OhttpResponseOpener.openStream] started it: every chunk
 * is decrypted as soon as it is complete and its Binary HTTP parsed as far as it goes. Calls are
 * serialised; [close] (idempotent) frees the native state and must follow the last call.
 */
interface OhttpResponseDecoder : java.io.Closeable {
    /**
     * More of the sealed body, counted against the size cap before it is buffered.
     *
     * @throws OhttpInternalException if a chunk does not open or the message is malformed
     * @throws OhttpException if the answer passes the size cap
     */
    fun push(bytes: ByteArray): OhttpResponseEvents

    /**
     * The sealed body has ended: opens the final chunk and checks the message is complete
     * ([OhttpResponseEvents.end] is then true).
     *
     * @throws OhttpException if the body ended before the final chunk (truncated)
     * @throws OhttpInternalException if the final chunk does not open or the message is incomplete
     */
    fun finish(): OhttpResponseEvents

    override fun close()
}

/**
 * What one [OhttpResponseDecoder.push] or [OhttpResponseDecoder.finish] completed, in this order: the
 * [head] (once per response), body bytes, the [trailers] (empty when the response has none), the [end].
 */
class OhttpResponseEvents(
    val head: OhttpResponseHead?,
    val body: ByteArray,
    val trailers: List<Pair<String, String>>?,
    val end: Boolean,
)

/** The inner status and header section of a streamed response. */
class OhttpResponseHead(
    val status: Int,
    val headers: List<Pair<String, String>>,
)

/**
 * A sealed request: [body] is what is posted to the relay; [opener] is what opens its answer.
 * Single use.
 */
class OhttpSealedRequest(
    val body: ByteArray,
    val opener: OhttpResponseOpener,
)

/** What the relay's answer came to: [OhttpResponseOpener.open]. */
sealed interface OhttpCompletion {
    /** The sealed answer opened: the backend's response. */
    class Response(
        val response: OhttpCodecResponse,
    ) : OhttpCompletion

    /**
     * An outer 400 or 422: the gateway could not open the request (a key rotation, among others). Drop the
     * kept key configuration, so that the next request fetches it afresh, and fail this request as
     * refused. Never send it again: an outer status, which anything between the client and the gateway
     * can write, does not prove that the request did not run. Never returned for
     * [OhttpResponseOpener.open] with an `attempt` of 1.
     */
    data object RefetchKeyConfig : OhttpCompletion

    /**
     * The relay or the gateway refused the request; [detail] is the size of its body, `<N bytes>` (empty
     * for none), never its text.
     */
    class Refused(
        val status: Int,
        val detail: String,
    ) : OhttpCompletion

    /**
     * A success status not labelled `message/ohttp-chunked-res`; [contentType] is a fixed media type
     * such as `text/html` (a wildcard subtype for an uncommon one) or `<not a media type>`, never the relay's own text.
     */
    class WrongMediaType(
        val contentType: String,
    ) : OhttpCompletion
}

/**
 * The preset of an [OhttpCodec].
 *
 * @property postHeaders the headers of the post to the relay, without `X-Client-Trace-Id`
 * @property keyFetchHeaders the headers of the key configuration fetch, without `X-Client-Trace-Id`
 * @property maxSealedResponseBytes the largest sealed response accepted, -1 for none
 * @property maxKeyConfigBytes the largest key configuration document accepted, -1 for none
 * @property cacheRefreshMarginSecs how many seconds before `notAfter` a key is no longer used
 * @property dropBeforeRefetch whether the cached key is discarded before the fetch that replaces it
 * @property traceOnKeyFetch whether the key fetch carries `X-Client-Trace-Id` too
 * @property bodyWindow how many bytes of a refusal body are read for [OhttpCompletion.Refused], -1 for all (its
 *   detail gives their count only)
 */
@Suppress("LongParameterList")
class OhttpProfileInfo(
    val postHeaders: List<Pair<String, String>>,
    val keyFetchHeaders: List<Pair<String, String>>,
    val maxSealedResponseBytes: Long,
    val maxKeyConfigBytes: Long,
    val cacheRefreshMarginSecs: Long,
    val dropBeforeRefetch: Boolean,
    val traceOnKeyFetch: Boolean,
    val bodyWindow: Int,
)

/**
 * A refresh of one network's third-party host list that is running: the request to send (a `GET` to the
 * gateway's own host), and the means to end it. Always end it: [finish] with the gateway's answer, [fail]
 * when the exchange failed or was given up, or [close], which counts as failed when it was not ended. The
 * list held stays in use whatever the outcome.
 */
interface OhttpHostListRefresh : java.io.Closeable {
    /** The `:authority` of the request: the gateway's own host. */
    val authority: String

    /** The path of the request. */
    val path: String

    /** The `if-none-match` header value of the request, quoted as it is sent; null when it carries none. */
    val ifNoneMatch: String?

    /** Ends the refresh with the inner [status] and [body] of the gateway's answer. */
    fun finish(
        status: Int,
        body: ByteArray,
    ): OhttpHostListRefreshOutcome

    /** Ends the refresh as failed: the list held is kept and a backoff begins. */
    fun fail(): OhttpHostListRefreshOutcome

    override fun close()
}

/** How a refresh of a host list ended. */
enum class OhttpHostListRefreshOutcome {
    /** The list was replaced by the one the gateway published. */
    UPDATED,

    /** The gateway confirmed the list held (`304`). */
    NOT_MODIFIED,

    /** The list held was kept, and a backoff began. */
    KEPT,

    /** Nothing was changed: the refresh was already ended or superseded. */
    UNCHANGED,
}
