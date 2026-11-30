package co.electriccoin.lightwallet.client

import android.util.Log
import co.electriccoin.lightwallet.client.health.withOhttpDecisiveCall
import co.electriccoin.lightwallet.client.internal.Constants
import co.electriccoin.lightwallet.client.internal.DirectOhttpSender
import co.electriccoin.lightwallet.client.internal.OhttpDebugFlags
import co.electriccoin.lightwallet.client.internal.OhttpEndpoints
import co.electriccoin.lightwallet.client.internal.OhttpResponseSink
import co.electriccoin.lightwallet.client.internal.OhttpThirdPartyHosts
import co.electriccoin.lightwallet.client.internal.OhttpTransport
import co.electriccoin.lightwallet.client.internal.proxyGatewayHostFor
import co.electriccoin.lightwallet.client.internal.stripSecretsForGateway
import co.electriccoin.lightwallet.client.util.Disposable
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.net.URI

class OhttpHttpClient private constructor(
    private val codec: OhttpCodec,
    private val sender: OhttpSender,
    /**
     * Optional client trace ID prefix. When set, every outer OHTTP POST to the relay carries
     * `X-Client-Trace-Id: <prefix>-<sessionUuid>-<seq>`. See OhttpTransport.ohttpClientTraceIdPrefix
     * for details.
     */
    private val ohttpClientTraceIdPrefix: String? = null,
    /** The gateway of the client's network; null when OHTTP is off for it. */
    gatewayHost: String?,
    private val networkName: String,
    /** The network's gateway is the testnet one; its host list is the testnet list. */
    private val testnet: Boolean,
) : Disposable {
    // F-07 fix: Reuse OhttpTransport instance to share key cache across requests. Null when the installed OHTTP
    // configuration has no gateway or relay for the network: every call then fails before anything is sent.
    private val transport: OhttpTransport? =
        gatewayHost?.let { host ->
            codec.relayUrlFor(host)?.let { relayUrl ->
                OhttpTransport(
                    relayUrl = relayUrl,
                    gatewayHost = host,
                    codec = codec,
                    sender = sender,
                    ohttpClientTraceIdPrefix = ohttpClientTraceIdPrefix,
                )
            }
        }

    /**
     * False when the installed OHTTP configuration has no gateway or relay for the client's network (or none
     * is installed, see `cash.z.ecc.android.sdk.Ohttp.configure`): every call then fails with an
     * [OhttpException] before anything is sent, never by going direct.
     */
    val isConfigured: Boolean get() = transport != null

    private fun configuredTransport(): OhttpTransport =
        transport ?: throw OhttpException("OHTTP unavailable: no $networkName gateway configured")

    data class Request(
        val url: String,
        val method: String = "GET",
        val headers: List<Pair<String, String>> = emptyList(),
        val body: ByteArray = ByteArray(0),
    )

    data class Response(
        val status: Int,
        val body: ByteArray,
        val headers: List<Pair<String, String>> = emptyList(),
    )

    /**
     * Receives the inner response of [executeStreaming] as it is opened: [onHead] once, [onData] for
     * the body bytes of each chunk as soon as it is decrypted, [onEnd] once the response is complete
     * and authenticated. Called on the reading thread; a listener that throws stops the read.
     */
    interface ResponseListener {
        fun onHead(
            status: Int,
            headers: List<Pair<String, String>>,
        )

        fun onData(bytes: ByteArray)

        fun onEnd()
    }

    companion object {
        const val DEFAULT_TIMEOUT_MS = 30_000
        private const val FORBIDDEN = 403

        /**
         * Creates an OHTTP client for external API requests (NEAR, CMC, voting).
         *
         * Privacy routing:
         * - [sender] = DirectOhttpSender() (default, Tor OFF): direct OHTTP on pooled relay connections. The relay sees
         *   the app's clearnet IP; the gateway (which injects secrets) does not.
         * - [sender] = TorOhttpSender (Tor ON): OHTTP relay leg goes over an isolated Tor stream. The
         *   relay sees only a Tor exit; the gateway still injects secrets server-side. The app MUST
         *   NOT send secrets in either mode (they are stripped with a warning if present).
         *
         * The returned client takes ownership of [sender]: [dispose] disposes it, so do not share one
         * sender between two clients.
         *
         * @param codec the native OHTTP protocol implementation; in an app that uses the SDK, get it from
         *   `cash.z.ecc.android.sdk.util.OhttpCodecFactory`.
         * @param ohttpClientTraceIdPrefix Optional client trace ID prefix for end-to-end tracing.
         * @param testnet seal to the testnet gateway (through its relay) instead of the mainnet one: the
         *   gateway must match the wallet's network, as the SDK's own voting route does. When the installed
         *   OHTTP configuration has no gateway for that network (or none is installed), the client is created
         *   but every call fails with an [OhttpException] ([isConfigured] is false).
         */
        fun create(
            codec: OhttpCodec,
            sender: OhttpSender = DirectOhttpSender(),
            ohttpClientTraceIdPrefix: String? = null,
            testnet: Boolean = false,
        ): OhttpHttpClient =
            OhttpHttpClient(
                codec,
                sender,
                ohttpClientTraceIdPrefix,
                gatewayHost = OhttpEndpoints.gatewayHosts.forNetwork(testnet),
                networkName = if (testnet) "testnet" else "mainnet",
                testnet = testnet,
            )
    }

    /**
     * Returns true if [url] can be routed through the OHTTP gateway right now: the host is a fixed destination
     * (a static proxy mapping such as near.zodl.com or vote.zodl.com, or the voting config mirror), or the
     * gateway's host list carries it (exact, case-insensitive match; the compiled list until the gateway's own
     * was fetched), and for such a host the URL is `https` on port 443, the only form [execute] admits. It asks
     * the list as it is and fetches nothing: [execute] and [executeStreaming] refresh it
     * when that is worthwhile and refuse a host it does not carry with [OhttpUnsupportedHostException].
     */
    fun canHandle(url: String): Boolean {
        val uri = runCatching { URI.create(url) }.getOrNull()
        val host = uri?.host
        if (uri == null || host == null) {
            if (OhttpDebugFlags.logRequests) Log.w(Constants.LOG_TAG, "OHTTP canHandle: no host in $url")
            return false
        }
        val fixed = OhttpThirdPartyHosts.isFixedDestination(host)
        val carried =
            !fixed &&
                OhttpThirdPartyHosts.isRoutableForm(uri.scheme, uri.port) &&
                OhttpThirdPartyHosts.isCarried(codec, testnet, host)
        if (OhttpDebugFlags.logRequests) {
            Log.d(Constants.LOG_TAG, "OHTTP canHandle host=$host fixed=$fixed carried=$carried")
        }
        return fixed || carried
    }

    /**
     * Runs one refresh of the gateway's third-party host list of this client's network when one is due, over
     * this client's own transport (and so over Tor when its sender is Tor-backed), within [timeoutMs]. Nothing
     * refreshes by itself: a caller that is about to open a voting session calls this first, so that the
     * servers the session keeps are decided by a current list. A failure keeps the list held and never throws
     * (a cancellation excepted). Null when no refresh was due, and when OHTTP is off for the network.
     */
    suspend fun refreshThirdPartyHosts(
        timeoutMs: Int = OhttpThirdPartyHosts.SESSION_REFRESH_TIMEOUT_MS,
    ): OhttpHostListRefreshOutcome? {
        val transport = transport ?: return null
        return OhttpThirdPartyHosts.refresh(codec, testnet) { refresh ->
            withContext(Dispatchers.IO) { transport.roundTrip(refresh, timeoutMs) }
        }
    }

    /** Sends [request] through the gateway and returns the whole inner response, within 30 s. */
    suspend fun execute(request: Request): Response = execute(request, DEFAULT_TIMEOUT_MS)

    /** Sends [request] through the gateway and returns the whole inner response, within [timeoutMs]. */
    suspend fun execute(
        request: Request,
        timeoutMs: Int,
    ): Response {
        val transport = configuredTransport()
        val uri = admit(request, transport)
        val bReq = codecRequest(request)
        // The one request of a call decides the user operation it belongs to (a swap quote, a rate refresh).
        val bRes = withOhttpDecisiveCall { withContext(Dispatchers.IO) { transport.roundTrip(bReq, timeoutMs) } }
        noteAnswer(uri, bRes.status, bRes.body)
        if (OhttpDebugFlags.logRequests) {
            Log.d(
                Constants.LOG_TAG,
                "OHTTP proxy ${request.method} host=${bReq.authority} -> http=${bRes.status} " +
                    "(${bRes.body.size} bytes)",
            )
        }
        return Response(status = bRes.status, body = bRes.body, headers = bRes.headers)
    }

    /**
     * Sends [request] like [execute], but hands the inner response to [listener] as its chunks arrive
     * (e.g. a `text/event-stream`), within [timeoutMs] for the whole exchange. Returns once the response
     * is complete; a failure after the head (truncation, a chunk that does not open, the deadline) is
     * thrown after whatever [listener] already got. Cancelling the caller stops a blocked read.
     */
    suspend fun executeStreaming(
        request: Request,
        timeoutMs: Int,
        listener: ResponseListener,
    ) {
        val transport = configuredTransport()
        val uri = admit(request, transport)
        val bReq = codecRequest(request)
        val watch =
            uri.host
                ?.takeUnless { OhttpThirdPartyHosts.isFixedDestination(it) }
                ?.let { OhttpThirdPartyHosts.UnknownAuthorityWatch(codec, testnet, it) }
        withContext(Dispatchers.IO) {
            transport.stream(
                bReq,
                timeoutMs,
                object : OhttpResponseSink {
                    // A `403` for a host the list carries may be the gateway's `unknown authority`: its body is
                    // read through, as it comes, and reported to the list once it ends.
                    private var watching: OhttpThirdPartyHosts.UnknownAuthorityWatch? = null

                    override fun onHead(
                        status: Int,
                        headers: List<Pair<String, String>>,
                    ) {
                        watching = watch?.takeIf { status == FORBIDDEN }
                        listener.onHead(status, headers)
                    }

                    override fun onData(bytes: ByteArray) {
                        watching?.onData(bytes)
                        listener.onData(bytes)
                    }

                    override fun onTrailers(trailers: List<Pair<String, String>>) = Unit

                    override fun onEnd() {
                        watching?.onEnd()
                        listener.onEnd()
                    }
                },
            )
        }
    }

    /**
     * Admits the host of [request] by the gateway's host list before anything is sent for it: a fixed destination
     * passes, any other host must be carried, and the list is fetched, over this client's own transport (and so
     * over Tor when its sender is Tor-backed), when that is worthwhile. Returns the parsed URL.
     *
     * @throws OhttpUnsupportedHostException when the gateway does not carry the host; nothing was sent
     */
    private suspend fun admit(
        request: Request,
        transport: OhttpTransport,
    ): URI {
        val uri = URI.create(request.url)
        val host = uri.host ?: error("No host in URL: ${request.url}")
        OhttpThirdPartyHosts.admit(
            codec = codec,
            testnet = testnet,
            scheme = uri.scheme,
            host = host,
            port = uri.port,
        ) { refresh ->
            withContext(Dispatchers.IO) {
                transport.roundTrip(refresh, OhttpThirdPartyHosts.ADMISSION_REFRESH_TIMEOUT_MS)
            }
        }
        return uri
    }

    /** Reports a `403` answer for a host of the list to it (see [OhttpThirdPartyHosts.noteAnswer]). */
    private fun noteAnswer(
        uri: URI,
        status: Int,
        body: ByteArray,
    ) {
        val host = uri.host ?: return
        if (status == FORBIDDEN && !OhttpThirdPartyHosts.isFixedDestination(host)) {
            OhttpThirdPartyHosts.noteAnswer(codec, testnet, host, status, body)
        }
    }

    private fun codecRequest(request: Request): OhttpCodecRequest {
        val uri = URI.create(request.url)
        val originalHost = uri.host ?: error("No host in URL: ${request.url}")
        // The gateway proxies its allowlisted hosts directly (the inner request's
        // :authority is NOT rewritten). Static proxy mappings (near.zodl.com, vote.zodl.com)
        // still get rewritten for backward compatibility.
        val proxyHost = proxyGatewayHostFor(originalHost)
        val innerAuthority =
            when {
                proxyHost != null -> {
                    proxyHost
                }

                // A fixed destination keeps its host; any other host was admitted by the gateway's list and
                // is sent under the authority that list carries it as.
                OhttpThirdPartyHosts.isFixedDestination(originalHost) -> {
                    originalHost.lowercase()
                }

                else -> {
                    codec.thirdPartyCarriedAuthority(testnet, originalHost)
                        ?: throw OhttpUnsupportedHostException(originalHost)
                }
            }
        // Strip secrets for gateway-mapped hosts (cmc.zodl.com, near.zodl.com) — the gateway
        // injects them server-side. The app should not send these at all; log a warning if present.
        val filteredHeaders =
            stripSecretsForGateway(innerAuthority, request.headers) { msg ->
                if (OhttpDebugFlags.logRequests) Log.w(Constants.LOG_TAG, msg)
            }
        val pathQ =
            uri.rawPath
                .let { p ->
                    uri.rawQuery?.let { q -> "$p?$q" } ?: p
                }.ifEmpty { "/" }
        val bReq =
            OhttpCodecRequest(
                method = request.method,
                scheme = uri.scheme ?: "https",
                authority = innerAuthority,
                path = pathQ,
                headers = filteredHeaders,
                body = request.body,
            )
        if (OhttpDebugFlags.logRequests) {
            val mode = if (proxyHost != null) "mapped" else "allowlist"
            val senderType = if (sender is DirectOhttpSender) "direct" else "Tor"
            Log.d(
                Constants.LOG_TAG,
                "OHTTP proxy ${request.method} host=$originalHost authority=$innerAuthority " +
                    "mode=$mode sender=$senderType",
            )
        }
        return bReq
    }

    /**
     * Releases the underlying [sender] (e.g. a Tor-backed sender's isolated native `TorClient`).
     * Callers that cache an [OhttpHttpClient] and rebuild it on a Tor-preference change (see
     * `HttpClientProviderImpl.createOhttp` in the app) must dispose the outgoing instance before
     * dropping their reference, or the previous sender's native resources leak.
     */
    override suspend fun dispose() = sender.dispose()
}
