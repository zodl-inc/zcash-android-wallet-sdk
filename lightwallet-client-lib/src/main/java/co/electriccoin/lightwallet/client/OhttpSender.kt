package co.electriccoin.lightwallet.client

import co.electriccoin.lightwallet.client.util.Disposable

/**
 * Transport abstraction for the OHTTP relay POST leg, supporting both direct sending (pooled OkHttp
 * connections, `DirectOhttpSender`) and Tor-backed sending. The Tor path is used when Tor is enabled
 * in the app and the target is a gateway-mapped external API (CMC, NEAR) — the relay leg goes over
 * Tor, hiding the app's IP from the relay, and the gateway injects the secret server-side.
 *
 * Lives in the top-level `co.electriccoin.lightwallet.client` package (not `.internal`) because
 * it appears on public API surface: [co.electriccoin.lightwallet.client.OhttpHttpClient.Companion.create]
 * takes one, and [cash.z.ecc.android.sdk.Synchronizer.ohttpSenderOverTor] returns one.
 *
 * Extends [Disposable]: a Tor-backed sender wraps an isolated native `TorClient` (see
 * `cash.z.ecc.android.sdk.internal.TorOhttpSender`) that must be released once the sender is
 * replaced or no longer needed (e.g. on a Tor-preference toggle or [OhttpHttpClient] teardown) --
 * without a dispose path on the interface itself, a caller holding only an [OhttpSender]/
 * [OhttpHttpClient] reference has no way to free that native resource at all.
 */
interface OhttpSender : Disposable {
    /** Whether this sender reaches the relay over Tor (the relay pause is kept apart per kind). */
    val viaTor: Boolean
        get() = false

    /**
     * POSTs [body] to [url] with the given [headers], returning the response body. [timeoutMs] bounds
     * the whole exchange, not only each read.
     * @throws OhttpException on failure (network, HTTP error, timeout); a 429 carries the relay's
     * `Retry-After` as [OhttpException.retryAfterSeconds].
     */
    suspend fun post(
        url: String,
        body: ByteArray,
        headers: List<Pair<String, String>>,
        timeoutMs: Int,
    ): ByteArray

    /**
     * POSTs like [post] but hands the body of a 200 to [read] as it arrives, within [timeoutMs], and
     * returns what [read] returns. A cancelled caller stops a blocked read. The default reads the whole
     * body with [post] first.
     * @throws OhttpException as [post] does, before [read] is called
     */
    suspend fun <T> postStreaming(
        url: String,
        body: ByteArray,
        headers: List<Pair<String, String>>,
        timeoutMs: Int,
        read: (java.io.InputStream) -> T,
    ): T = read(post(url, body, headers, timeoutMs).inputStream())

    /**
     * GETs [url] with the given [headers] and [timeoutMs], returning the response body.
     * Used for fetching the gateway key configuration. With Tor enabled, this ensures the key
     * config fetch also goes over Tor, preventing the client IP from being exposed to the gateway.
     * @throws OhttpException on failure (network, HTTP error, timeout).
     */
    suspend fun get(
        url: String,
        headers: List<Pair<String, String>>,
        timeoutMs: Int,
    ): ByteArray

    companion object {
        /**
         * The largest sealed response a sender reads: the gateway's 256 MiB backend body limit plus
         * 1 MiB of chunking overhead (per-chunk AEAD tags and length prefixes; for a maximal response
         * in the gateway's 16 KiB chunks, this is about 320 KiB). Mirrors
         * `GATEWAY_MAX_SEALED_RESPONSE_BYTES` of the native OHTTP core, which enforces it again on
         * the whole body before decrypting; a sender uses it to stop reading a hostile relay's
         * answer early. (`RustOhttpToolTest` checks that the two agree.)
         */
        const val MAX_SEALED_RESPONSE_BYTES: Int = 268_435_456 + 1024 * 1024

        /**
         * The largest key configuration document a sender reads (64 KiB). Mirrors `MAX_KEY_CONFIG_BYTES`
         * of the native OHTTP core, which enforces it again before parsing the envelope.
         */
        const val MAX_KEY_CONFIG_BYTES: Int = 64 * 1024

        /**
         * The `User-Agent` sent to the relay and to a resolver: fixed, the same for every installation, so a
         * platform default naming the device model or OS build never reaches them (ZIP "Outer request to the
         * Relay"). The native core's preset lists it on every request ([OhttpProfileInfo], which the transport
         * sends as it is); `DirectOhttpSender` also fills it in for a caller that passes none, so the HTTP layer's
         * own agent string is never sent.
         */
        const val FIXED_USER_AGENT: String = "zodl-ohttp/1"

        /**
         * What an exception says about the body of a refusal ([bytesRead] of it were read): `: <N bytes>`, or
         * nothing for an empty one. Never its text, which is whatever the relay sent and may name an address, a
         * URL or an identifier; the exception's message can therefore be logged.
         */
        fun refusalDetail(bytesRead: Int): String = if (bytesRead > 0) ": <$bytesRead bytes>" else ""

        /** A `Retry-After` value in the delay-seconds form, or null (absent, an HTTP date, malformed). */
        fun retryAfterSeconds(value: String?): Long? = value?.trim()?.toLongOrNull()?.takeIf { it >= 0 }
    }
}
