package co.electriccoin.lightwallet.client.internal

import co.electriccoin.lightwallet.client.OhttpCodec
import co.electriccoin.lightwallet.client.OhttpCodecRequest
import co.electriccoin.lightwallet.client.OhttpCodecResponse
import co.electriccoin.lightwallet.client.OhttpHostListRefresh
import co.electriccoin.lightwallet.client.OhttpHostListRefreshOutcome
import co.electriccoin.lightwallet.client.OhttpUnsupportedHostException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlin.coroutines.coroutineContext

/**
 * The third-party hosts the gateway carries, as the HTTP request paths use them: a host that is not a fixed
 * destination is admitted by the gateway's own list, and the gateway's `403 unknown authority` answers are
 * reported back to that list.
 *
 * The list is refreshed over the exchange the caller hands in: the request's own transport, so a request that
 * rides Tor has its refresh ride Tor as well, and no refresh is ever sent from the device's own address on its
 * behalf. Everything here runs inside the caller's own coroutine, waits included: nothing is launched, and
 * nothing outlives the call that started it. The list is never logged, since its hosts identify the deployment.
 */
internal object OhttpThirdPartyHosts {
    /** One request to the gateway and its answer: the means a refresh is carried by. */
    fun interface Exchange {
        suspend fun send(request: OhttpCodecRequest): OhttpCodecResponse
    }

    /** The relay timeout of the refresh run before a voting session opens. */
    const val SESSION_REFRESH_TIMEOUT_MS = 15_000

    /** The relay timeout of a refresh run while a request is admitted. */
    const val ADMISSION_REFRESH_TIMEOUT_MS = 10_000

    /**
     * The longest wait for another caller's running refresh before a host that is not carried is refused: the
     * list that refresh brings may carry it.
     */
    const val RUNNING_REFRESH_WAIT_MS = 10_000L

    /**
     * The longest body that can be the gateway's `unknown authority` answer. Longer bodies are not reported,
     * so a large answer is never held for it.
     */
    const val UNKNOWN_AUTHORITY_MAX_BYTES = 64

    private const val RUNNING_REFRESH_POLL_MS = 200L
    private const val HTTPS_PORT = 443
    private const val FORBIDDEN = 403

    /**
     * Runs one refresh of the network's list if one is due. Null when none was due, and when the caller is
     * already cancelled: a refresh begun only to fail would start the list's backoff for every caller.
     *
     * The refresh ends in every case: with the gateway's answer, or as failed when [exchange] throws, a
     * cancellation included, so the list held stays in use and the next refresh is not blocked.
     */
    suspend fun refresh(
        codec: OhttpCodec,
        testnet: Boolean,
        exchange: Exchange,
    ): OhttpHostListRefreshOutcome? {
        coroutineContext.ensureActive()
        val refresh = codec.thirdPartyBeginRefresh(testnet) ?: return null
        return refresh.use { send(refresh, exchange) }
    }

    /** Sends the request of [refresh] and ends it: with the answer, or as failed when the exchange threw. */
    @Suppress("SwallowedException")
    private suspend fun send(
        refresh: OhttpHostListRefresh,
        exchange: Exchange,
    ): OhttpHostListRefreshOutcome {
        val request =
            OhttpCodecRequest(
                method = "GET",
                scheme = "https",
                authority = refresh.authority,
                path = refresh.path,
                headers = refresh.ifNoneMatch?.let { listOf("if-none-match" to it) } ?: emptyList(),
                body = ByteArray(0),
            )
        return try {
            val response = exchange.send(request)
            refresh.finish(response.status, response.body)
        } catch (e: CancellationException) {
            refresh.fail()
            throw e
        } catch (
            @Suppress("TooGenericExceptionCaught") e: Exception
        ) {
            // Any other failure of the exchange (an unreachable relay, a timeout) only means the list held
            // stays in use: the refresh ends as failed and its backoff begins.
            refresh.fail()
        }
    }

    /**
     * A destination that does not depend on the list: an alias host the gateway maps (credentials it injects
     * itself), or the path-restricted voting-config mirror host.
     */
    fun isFixedDestination(host: String): Boolean =
        proxyGatewayHostFor(host) != null || host.lowercase() in OHTTP_FIXED_DESTINATION_HOSTS

    /**
     * Returns, or throws [OhttpUnsupportedHostException] before anything is sent to [host].
     *
     * A fixed destination passes without the list. Any other host needs an `https` URL and no port but 443,
     * since the request is sent under the host alone. A refresh that is due runs first, over [exchange]; a
     * host the list does not carry then gets one more refresh when the list is worth asking again, and waits
     * up to [runningRefreshWaitMs] for a refresh another caller is running, before it is refused. Every wait
     * happens in the caller's coroutine, and a cancelled caller stops waiting.
     */
    @Suppress("LongParameterList")
    suspend fun admit(
        codec: OhttpCodec,
        testnet: Boolean,
        scheme: String?,
        host: String,
        port: Int,
        runningRefreshWaitMs: Long = RUNNING_REFRESH_WAIT_MS,
        exchange: Exchange,
    ) {
        if (isFixedDestination(host)) return
        if (!isRoutableForm(scheme, port)) throw OhttpUnsupportedHostException(host)

        refresh(codec, testnet, exchange)
        if (isCarried(codec, testnet, host)) return

        if (codec.thirdPartyRefreshBeforeRefusing(testnet)) {
            refresh(codec, testnet, exchange)
        }
        var waited = 0L
        while (codec.thirdPartyIsRefreshing(testnet) && waited < runningRefreshWaitMs) {
            delay(RUNNING_REFRESH_POLL_MS)
            waited += RUNNING_REFRESH_POLL_MS
        }
        coroutineContext.ensureActive()

        if (!isCarried(codec, testnet, host)) throw OhttpUnsupportedHostException(host)
    }

    /**
     * Whether a URL with [scheme] and [port] has the form a third-party host can be routed in: `https` on port 443
     * (or no port), since the request is sent under the host alone.
     */
    fun isRoutableForm(
        scheme: String?,
        port: Int,
    ): Boolean = scheme.equals("https", ignoreCase = true) && (port == -1 || port == HTTPS_PORT)

    /** Whether the gateway of the network carries [host] as a third-party host now. */
    fun isCarried(
        codec: OhttpCodec,
        testnet: Boolean,
        host: String,
    ): Boolean = codec.thirdPartyCarriedAuthority(testnet, host) != null

    /**
     * Reports the gateway's answer to a request for [host] to the list of the network: a `403 unknown
     * authority` for a host the list names asks for a refresh. Other statuses, and bodies longer than the
     * answer can be, are not reported.
     */
    fun noteAnswer(
        codec: OhttpCodec,
        testnet: Boolean,
        host: String,
        status: Int,
        body: ByteArray,
    ) {
        if (status != FORBIDDEN || body.size > UNKNOWN_AUTHORITY_MAX_BYTES) return
        codec.thirdPartyNoteAnswer(testnet, host, status, body)
    }

    /**
     * Collects the first bytes of a streamed `403` answer, as it comes, until it is longer than the answer can
     * be; [onEnd] then reports it. A body that fails is not reported.
     */
    class UnknownAuthorityWatch(
        private val codec: OhttpCodec,
        private val testnet: Boolean,
        private val host: String,
    ) {
        private var head: java.io.ByteArrayOutputStream? = java.io.ByteArrayOutputStream()

        fun onData(bytes: ByteArray) {
            val held = head ?: return
            if (held.size() + bytes.size > UNKNOWN_AUTHORITY_MAX_BYTES) {
                head = null
            } else {
                held.write(bytes)
            }
        }

        fun onEnd() {
            val held = head ?: return
            head = null
            noteAnswer(codec, testnet, host, FORBIDDEN, held.toByteArray())
        }
    }
}
