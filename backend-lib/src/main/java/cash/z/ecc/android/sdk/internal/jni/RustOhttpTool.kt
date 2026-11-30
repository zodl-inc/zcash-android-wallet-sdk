package cash.z.ecc.android.sdk.internal.jni

import cash.z.ecc.android.sdk.internal.model.JniOhttpException
import cash.z.ecc.android.sdk.internal.model.JniOhttpKey
import cash.z.ecc.android.sdk.internal.model.JniOhttpOutcome
import cash.z.ecc.android.sdk.internal.model.JniOhttpProfile
import cash.z.ecc.android.sdk.internal.model.JniOhttpSealed
import cash.z.ecc.android.sdk.internal.model.JniOhttpStreamEvents
import cash.z.ecc.android.sdk.internal.model.JniRelayChoice
import co.electriccoin.lightwallet.client.KeyConfigVerificationFailedException
import co.electriccoin.lightwallet.client.OhttpCodec
import co.electriccoin.lightwallet.client.OhttpCodecRequest
import co.electriccoin.lightwallet.client.OhttpCodecResponse
import co.electriccoin.lightwallet.client.OhttpCompletion
import co.electriccoin.lightwallet.client.OhttpException
import co.electriccoin.lightwallet.client.OhttpHostListRefresh
import co.electriccoin.lightwallet.client.OhttpHostListRefreshOutcome
import co.electriccoin.lightwallet.client.OhttpInternalException
import co.electriccoin.lightwallet.client.OhttpProfileInfo
import co.electriccoin.lightwallet.client.OhttpRelayChoice
import co.electriccoin.lightwallet.client.OhttpRequestTooLargeException
import co.electriccoin.lightwallet.client.OhttpResponseDecoder
import co.electriccoin.lightwallet.client.OhttpResponseEvents
import co.electriccoin.lightwallet.client.OhttpResponseHead
import co.electriccoin.lightwallet.client.OhttpResponseOpener
import co.electriccoin.lightwallet.client.OhttpResponseTooLargeException
import co.electriccoin.lightwallet.client.OhttpSealedRequest
import co.electriccoin.lightwallet.client.OhttpVerifiedKey
import java.util.concurrent.atomic.AtomicLong

/**
 * [OhttpCodec] over the shared `zodl-ohttp-client` core, Android profile (`ohttp.rs`).
 *
 * The response opener (the secret that opens the gateway's answer) never enters the JVM: `encapsulate`
 * returns an [OhttpResponseOpener] wrapping an opaque native handle. The opener swaps the handle for 0
 * before using it, so each one is used once; [OhttpResponseOpener.openStream] turns it into the native
 * handle of a stream, which an [OhttpResponseDecoder] holds until it is closed.
 */
@Suppress("TooManyFunctions")
class RustOhttpTool private constructor() : OhttpCodec {
    /**
     * Implementation of [OhttpResponseOpener] wrapping a native handle. The handle is swapped for 0
     * before it is used, so it is spent or freed exactly once even if a coroutine is cancelled
     * between sealing and opening.
     */
    private inner class ResponseOpenerImpl(
        opener: Long,
    ) : OhttpResponseOpener {
        private val handle = AtomicLong(opener)

        override suspend fun open(
            outerStatus: Int,
            contentType: String?,
            body: ByteArray,
            attempt: Int,
        ): OhttpCompletion {
            val spent = handle.getAndSet(0)
            check(spent != 0L) { "The OHTTP response opener is already spent" }
            return this@RustOhttpTool.complete(spent, outerStatus, contentType, body, attempt)
        }

        override fun openStream(
            outerStatus: Int,
            contentType: String?,
            attempt: Int,
        ): OhttpResponseDecoder {
            val spent = handle.getAndSet(0)
            check(spent != 0L) { "The OHTTP response opener is already spent" }
            return ResponseDecoderImpl(
                translating { Companion.streamOpen(PROFILE_ANDROID, spent, outerStatus, contentType, attempt) }
            )
        }

        override fun close() {
            val abandoned = handle.getAndSet(0)
            if (abandoned != 0L) this@RustOhttpTool.freeOpener(abandoned)
        }
    }

    /**
     * Implementation of [OhttpResponseDecoder] wrapping the native handle of a stream. Every call holds
     * [lock], so the native state is never used by two threads or after it is freed.
     */
    private inner class ResponseDecoderImpl(
        stream: Long,
    ) : OhttpResponseDecoder {
        private val lock = Any()
        private var handle = stream

        override fun push(bytes: ByteArray): OhttpResponseEvents =
            synchronized(lock) { events(translating { Companion.streamPush(live(), bytes) }) }

        override fun finish(): OhttpResponseEvents =
            synchronized(lock) { events(translating { Companion.streamFinish(live()) }) }

        override fun close() =
            synchronized(lock) {
                if (handle != 0L) Companion.streamFree(handle)
                handle = 0
            }

        private fun live(): Long = handle.also { check(it != 0L) { "The OHTTP response stream is closed" } }
    }

    private val profile: OhttpProfileInfo by lazy {
        translating { Companion.profileInfo(PROFILE_ANDROID) }.let { native ->
            OhttpProfileInfo(
                postHeaders = OhttpFields.unpack(native.postHeaders),
                keyFetchHeaders = OhttpFields.unpack(native.keyFetchHeaders),
                maxSealedResponseBytes = native.maxSealedResponse,
                maxKeyConfigBytes = native.maxKeyConfig,
                cacheRefreshMarginSecs = native.cacheRefreshMarginSecs,
                dropBeforeRefetch = native.dropBeforeRefetch,
                traceOnKeyFetch = native.traceOnKeyFetch,
                bodyWindow = native.bodyWindow,
            )
        }
    }

    override fun profileInfo(): OhttpProfileInfo = profile

    override fun relayUrlFor(gatewayHost: String): String? = nativeRelayUrlFor(gatewayHost)

    override fun relaysFor(gatewayHost: String): List<String> = nativeRelaysFor(gatewayHost).toList()

    override fun chooseRelayFor(gatewayHost: String): String? = nativeChooseRelayFor(gatewayHost)

    override fun chooseRelayWhere(
        gatewayHost: String,
        ineligible: Set<String>,
    ): OhttpRelayChoice? =
        nativeChooseRelayForWhere(gatewayHost, ineligible.toTypedArray())
            // The same 64 bits, passed back unchanged with the report.
            ?.let { OhttpRelayChoice(it.url, it.probe.toULong()) }

    override fun noteRelayAnswered(
        relayUrl: String,
        probe: ULong,
    ) = nativeRelayNoteAnswered(relayUrl, probe.toLong())

    override fun relayStatusAnswered(status: Int): Boolean = nativeRelayStatusAnswered(status)

    override fun noteRelayFailure(
        relayUrl: String,
        sentNanosAgo: Long,
        probe: ULong,
    ) = nativeRelayNoteFailure(relayUrl, sentNanosAgo, probe.toLong())

    override fun noteRelaySuccess(
        relayUrl: String,
        sentNanosAgo: Long,
        probe: ULong,
    ) = nativeRelayNoteSuccess(relayUrl, sentNanosAgo, probe.toLong())

    override fun relayStatusFailsOver(status: Int): Boolean = nativeRelayStatusFailsOver(status)

    override fun noteRelayBackoff(
        relayUrl: String,
        delayMs: Long,
    ) = nativeRelayBackoffNote(relayUrl, delayMs)

    override fun relayBackoffRemainingMs(relayUrl: String): Long = nativeRelayBackoffRemainingMs(relayUrl)

    override fun thirdPartyCarriedAuthority(
        testnet: Boolean,
        host: String,
    ): String? = nativeThirdPartyCarriedAuthority(testnet, host)

    override fun thirdPartyRefreshBeforeRefusing(testnet: Boolean): Boolean =
        nativeThirdPartyRefreshBeforeRefusing(testnet)

    override fun thirdPartyIsRefreshing(testnet: Boolean): Boolean = nativeThirdPartyIsRefreshing(testnet)

    override fun thirdPartyNoteAnswer(
        testnet: Boolean,
        host: String,
        status: Int,
        body: ByteArray,
    ): Boolean = nativeThirdPartyNoteAnswer(testnet, host, status, body)

    override fun thirdPartyBeginRefresh(testnet: Boolean): OhttpHostListRefresh? {
        val handle = nativeThirdPartyBeginRefresh(testnet)
        if (handle == 0L) return null
        return try {
            HostListRefreshImpl(
                handle = handle,
                authority = checkNotNull(nativeThirdPartyRefreshAuthority(handle)),
                path = checkNotNull(nativeThirdPartyRefreshPath(handle)),
                ifNoneMatch = nativeThirdPartyRefreshIfNoneMatch(handle),
            )
        } catch (
            @Suppress("TooGenericExceptionCaught") e: Throwable
        ) {
            // The handle never reached a caller: free it, which fails its refresh.
            nativeThirdPartyFreeRefresh(handle)
            throw e
        }
    }

    /**
     * Implementation of [OhttpHostListRefresh] wrapping a native handle. The handle is swapped for 0 before
     * it is used, so it is ended or freed exactly once.
     */
    private class HostListRefreshImpl(
        handle: Long,
        override val authority: String,
        override val path: String,
        override val ifNoneMatch: String?,
    ) : OhttpHostListRefresh {
        private val handle = AtomicLong(handle)

        override fun finish(
            status: Int,
            body: ByteArray,
        ): OhttpHostListRefreshOutcome = outcome(nativeThirdPartyFinishRefresh(handle.getAndSet(0), status, body))

        override fun fail(): OhttpHostListRefreshOutcome = outcome(nativeThirdPartyFailRefresh(handle.getAndSet(0)))

        override fun close() = nativeThirdPartyFreeRefresh(handle.getAndSet(0))

        private fun outcome(code: Int): OhttpHostListRefreshOutcome =
            when (code) {
                REFRESH_UPDATED -> OhttpHostListRefreshOutcome.UPDATED
                REFRESH_NOT_MODIFIED -> OhttpHostListRefreshOutcome.NOT_MODIFIED
                REFRESH_KEPT -> OhttpHostListRefreshOutcome.KEPT
                else -> OhttpHostListRefreshOutcome.UNCHANGED
            }
    }

    override fun signedConfigUrl(relayUrl: String): String =
        translating { Companion.signedConfigUrl(PROFILE_ANDROID, relayUrl) }

    override fun verifyKeyConfig(
        gatewayHost: String,
        envelopeJson: ByteArray,
        nowSeconds: Long,
    ): OhttpVerifiedKey =
        translating { Companion.verifyKeyConfig(PROFILE_ANDROID, gatewayHost, envelopeJson, nowSeconds) }
            .let { OhttpVerifiedKey(key = it.key, notAfter = it.notAfter, network = it.network) }

    override fun keyConfigDnsName(gatewayHost: String): String =
        translating { nativeKeyConfigDnsName(gatewayHost) }

    override fun dohQueryUrl(resolver: String, gatewayHost: String): String =
        translating { nativeDohQueryUrl(resolver, gatewayHost) }

    override fun envelopeFromDohJson(dohBody: ByteArray, gatewayHost: String): ByteArray =
        translating { nativeEnvelopeFromDohJson(dohBody, gatewayHost) }

    override fun dohResolvers(): Array<String> =
        nativeDohResolvers()

    override fun encapsulate(
        key: ByteArray,
        request: OhttpCodecRequest,
    ): OhttpSealedRequest =
        translating(sealing = true) {
            Companion.encapsulate(
                PROFILE_ANDROID,
                key,
                request.method.toByteArray(Charsets.US_ASCII),
                request.scheme.toByteArray(Charsets.US_ASCII),
                request.authority.toByteArray(Charsets.US_ASCII),
                request.path.toByteArray(Charsets.US_ASCII),
                OhttpFields.pack(request.headers),
                request.body,
            )
        }.let { OhttpSealedRequest(body = it.body, opener = ResponseOpenerImpl(it.opener)) }

    private fun complete(
        opener: Long,
        outerStatus: Int,
        contentType: String?,
        body: ByteArray,
        attempt: Int,
    ): OhttpCompletion =
        translating { Companion.complete(PROFILE_ANDROID, opener, outerStatus, contentType, body, attempt) }
            .let(::completion)

    /**
     * Not named `openerFree`: the companion's `@JvmStatic external fun openerFree(Long)` already puts a
     * static `openerFree(J)V` on this class, and an instance method with the same JVM signature clashes.
     */
    private fun freeOpener(opener: Long) = Companion.openerFree(opener)

    private inline fun <T> translating(
        sealing: Boolean = false,
        block: () -> T
    ): T =
        try {
            block()
        } catch (e: JniOhttpException) {
            throw Companion.mapFailure(e, sealing)
        }

    private fun completion(outcome: JniOhttpOutcome): OhttpCompletion =
        when (outcome.kind) {
            OUTCOME_RESPONSE -> {
                OhttpCompletion.Response(
                    OhttpCodecResponse(
                        status = outcome.status,
                        headers = unpackResponseFields(outcome.headers),
                        trailers = unpackResponseFields(outcome.trailers),
                        body = outcome.body,
                    ),
                )
            }

            OUTCOME_REFETCH_KEY_CONFIG -> {
                OhttpCompletion.RefetchKeyConfig
            }

            OUTCOME_REFUSED -> {
                OhttpCompletion.Refused(outcome.status, outcome.detail.orEmpty())
            }

            OUTCOME_WRONG_MEDIA_TYPE -> {
                OhttpCompletion.WrongMediaType(outcome.detail.orEmpty())
            }

            else -> {
                throw OhttpException("Unexpected native OHTTP outcome ${outcome.kind}")
            }
        }

    private fun events(native: JniOhttpStreamEvents): OhttpResponseEvents =
        OhttpResponseEvents(
            head = native.headers?.let { OhttpResponseHead(native.status, unpackResponseFields(it)) },
            body = native.body,
            trailers = native.trailers?.let(::unpackResponseFields),
            end = native.end,
        )

    private fun unpackResponseFields(packed: ByteArray): List<Pair<String, String>> =
        try {
            OhttpFields.unpack(packed)
        } catch (e: IllegalArgumentException) {
            throw OhttpException("Malformed native OHTTP header list", cause = e)
        }

    companion object {
        private const val PROFILE_ANDROID = 1

        // Mirrors the codes of `nativeThirdPartyFinishRefresh` in ohttp_hosts.rs; any other is "unchanged".
        private const val REFRESH_UPDATED = 0
        private const val REFRESH_NOT_MODIFIED = 1
        private const val REFRESH_KEPT = 2

        // Mirrors `OUTCOME_*` in ohttp.rs.
        private const val OUTCOME_RESPONSE = 0
        private const val OUTCOME_REFETCH_KEY_CONFIG = 1
        private const val OUTCOME_REFUSED = 2
        private const val OUTCOME_WRONG_MEDIA_TYPE = 3

        // Mirrors `KIND_*` in ohttp.rs.
        internal const val KIND_KEY_CONFIG = 1
        internal const val KIND_OPEN = 3
        internal const val KIND_NOT_A_RESPONSE = 4
        internal const val KIND_BHTTP_FORMAT = 5
        internal const val KIND_TOO_LARGE = 6

        private val instance = RustOhttpTool()

        /** Loads the native library if needed and returns the shared codec (it holds no state). */
        suspend fun new(): OhttpCodec {
            RustBackend.loadLibrary()
            return instance
        }

        /**
         * Checks and installs the OHTTP configuration in the native library, once per process (see
         * `ohttp_config.rs`): every native OHTTP path reads it. The library must be loaded; the app
         * passes its configuration through `cash.z.ecc.android.sdk.Ohttp.configure`. A null gateway host
         * turns OHTTP off for that network. Installing an equal configuration again changes nothing.
         *
         * @throws IllegalArgumentException when a value breaks its rule; the message names the network,
         *   the field and the rule, never the value, and nothing is installed
         * @throws IllegalStateException when a different configuration is already installed
         */
        @Suppress("LongParameterList")
        fun configureNative(
            mainnetGatewayHost: String?,
            mainnetRelayUrl: String?,
            mainnetKeysDnsName: String?,
            mainnetSigningPublicKey: String?,
            testnetGatewayHost: String?,
            testnetRelayUrl: String?,
            testnetKeysDnsName: String?,
            testnetSigningPublicKey: String?,
            mainnetRelayWeightsPublicKey: String? = null,
            testnetRelayWeightsPublicKey: String? = null,
        ) {
            nativeConfigure(
                mainnetGatewayHost,
                mainnetRelayUrl,
                mainnetKeysDnsName,
                mainnetSigningPublicKey,
                mainnetRelayWeightsPublicKey,
                testnetGatewayHost,
                testnetRelayUrl,
                testnetKeysDnsName,
                testnetSigningPublicKey,
                testnetRelayWeightsPublicKey,
            )
        }

        /**
         * The id of the relay weights block in force for testnet ([isTestnet] true) or mainnet, for a
         * diagnostics screen; empty when the relays have the app's own shares (no relay weights key, no
         * valid block held, or OHTTP off for the network). The library must be loaded.
         */
        fun relayWeightsBlockIdNative(isTestnet: Boolean): String = nativeRelayWeightsBlockId(isTestnet)

        /**
         * Maps a failure of the native core to the exceptions of the [OhttpCodec] contract: a rejected
         * key configuration is a [KeyConfigVerificationFailedException], an answer that does not open
         * (AEAD, chunk framing, Binary HTTP) an [OhttpInternalException], a request over the size cap
         * ([sealing]) an [OhttpRequestTooLargeException], an answer over it an [OhttpResponseTooLargeException],
         * anything else an [OhttpException].
         */
        internal fun mapFailure(
            e: JniOhttpException,
            sealing: Boolean = false
        ): OhttpException =
            when {
                e.kind == KIND_KEY_CONFIG -> KeyConfigVerificationFailedException(e.message.orEmpty(), e)
                e.kind in ANSWER_DOES_NOT_OPEN -> OhttpInternalException(e.message.orEmpty(), e)
                sealing && e.kind == KIND_TOO_LARGE -> OhttpRequestTooLargeException(e.message.orEmpty(), e)
                e.kind == KIND_TOO_LARGE -> OhttpResponseTooLargeException(e.message.orEmpty(), e)
                else -> OhttpException(e.message.orEmpty(), cause = e)
            }

        private val ANSWER_DOES_NOT_OPEN = setOf(KIND_OPEN, KIND_NOT_A_RESPONSE, KIND_BHTTP_FORMAT)

        @JvmStatic
        private external fun verifyKeyConfig(
            profile: Int,
            gatewayHost: String,
            json: ByteArray,
            nowSecs: Long,
        ): JniOhttpKey

        @JvmStatic
        @Suppress("LongParameterList")
        private external fun encapsulate(
            profile: Int,
            key: ByteArray,
            method: ByteArray,
            scheme: ByteArray,
            authority: ByteArray,
            path: ByteArray,
            headers: ByteArray,
            body: ByteArray,
        ): JniOhttpSealed

        @JvmStatic
        @Suppress("LongParameterList")
        private external fun complete(
            profile: Int,
            opener: Long,
            outerStatus: Int,
            contentType: String?,
            body: ByteArray,
            attempt: Int,
        ): JniOhttpOutcome

        @JvmStatic
        private external fun openerFree(opener: Long)

        @JvmStatic
        private external fun streamOpen(
            profile: Int,
            opener: Long,
            outerStatus: Int,
            contentType: String?,
            attempt: Int,
        ): Long

        @JvmStatic
        private external fun streamPush(
            stream: Long,
            bytes: ByteArray,
        ): JniOhttpStreamEvents

        @JvmStatic
        private external fun streamFinish(stream: Long): JniOhttpStreamEvents

        @JvmStatic
        private external fun streamFree(stream: Long)

        @JvmStatic
        private external fun signedConfigUrl(
            profile: Int,
            relayUrl: String,
        ): String

        /**
         * Installs the OHTTP configuration in the native library; a null gateway host turns OHTTP off
         * for that network, and a null or empty relay weights key means none. Throws
         * [IllegalArgumentException] or [IllegalStateException], see [configure].
         */
        @JvmStatic
        @Suppress("LongParameterList")
        private external fun nativeConfigure(
            mainnetGatewayHost: String?,
            mainnetRelayUrl: String?,
            mainnetKeysDnsName: String?,
            mainnetSigningPublicKey: String?,
            mainnetRelayWeightsPublicKey: String?,
            testnetGatewayHost: String?,
            testnetRelayUrl: String?,
            testnetKeysDnsName: String?,
            testnetSigningPublicKey: String?,
            testnetRelayWeightsPublicKey: String?,
        )

        /** The relay weights block id of the network, empty for the app's own shares; never null. */
        @JvmStatic
        private external fun nativeRelayWeightsBlockId(isTestnet: Boolean): String

        /**
         * Returns the relay URL for a given gateway host, or null if the host is not the gateway of a
         * network the installed OHTTP configuration turns on (OHTTP unavailable for it). There are no
         * built-in values: the app installs them (`cash.z.ecc.android.sdk.Ohttp.configure`).
         */
        @JvmStatic
        private external fun nativeRelayUrlFor(gatewayHost: String): String?

        /**
         * The relays of the gateway [gatewayHost] in configuration order, the first being [nativeRelayUrlFor];
         * empty when the host is not the gateway of a network the installed configuration turns on.
         */
        @JvmStatic
        private external fun nativeRelaysFor(gatewayHost: String): Array<String>

        /** The relay for one post to [gatewayHost] (a fresh choice per call with a relay list), or null. */
        @JvmStatic
        private external fun nativeChooseRelayFor(gatewayHost: String): String?

        /**
         * The relay for one post to [gatewayHost], passing over the relays of [ineligible], with the raw bits of
         * its probe; null when no eligible relay can take the request now.
         */
        @JvmStatic
        private external fun nativeChooseRelayForWhere(
            gatewayHost: String,
            ineligible: Array<String>,
        ): JniRelayChoice?

        /** Reports an outer status about the request itself for the post with the raw probe bits [probe]. */
        @JvmStatic
        private external fun nativeRelayNoteAnswered(
            relayUrl: String,
            probe: Long,
        )

        /** Whether an outer [status] is a refusal about the request itself (`relay_status_answered`). */
        @JvmStatic
        private external fun nativeRelayStatusAnswered(status: Int): Boolean

        /** Reports a failure at the relay of the post sent [sentNanosAgo] ns ago through [relayUrl], with [probe]. */
        @JvmStatic
        private external fun nativeRelayNoteFailure(
            relayUrl: String,
            sentNanosAgo: Long,
            probe: Long,
        )

        /** Reports that the answer to the post through [relayUrl] (sent [sentNanosAgo] ns ago, [probe]) completed. */
        @JvmStatic
        private external fun nativeRelayNoteSuccess(
            relayUrl: String,
            sentNanosAgo: Long,
            probe: Long,
        )

        /** Whether an outer [status] counts as its relay's failure (`relay_status_fails_over`). */
        @JvmStatic
        private external fun nativeRelayStatusFailsOver(status: Int): Boolean

        @JvmStatic
        private external fun nativeRelayBackoffNote(
            relayUrl: String,
            delayMs: Long,
        )

        @JvmStatic
        private external fun nativeRelayBackoffRemainingMs(relayUrl: String): Long

        /** `:authority` a request for [host] is sent with when the gateway carries it, else null. */
        @JvmStatic
        private external fun nativeThirdPartyCarriedAuthority(
            testnet: Boolean,
            host: String,
        ): String?

        @JvmStatic
        private external fun nativeThirdPartyRefreshBeforeRefusing(testnet: Boolean): Boolean

        @JvmStatic
        private external fun nativeThirdPartyIsRefreshing(testnet: Boolean): Boolean

        @JvmStatic
        private external fun nativeThirdPartyNoteAnswer(
            testnet: Boolean,
            host: String,
            status: Int,
            body: ByteArray,
        ): Boolean

        /** Handle of a refresh that began, or 0 when none is due. Ended by finish or fail, or freed. */
        @JvmStatic
        private external fun nativeThirdPartyBeginRefresh(testnet: Boolean): Long

        @JvmStatic
        private external fun nativeThirdPartyRefreshAuthority(refresh: Long): String?

        @JvmStatic
        private external fun nativeThirdPartyRefreshPath(refresh: Long): String?

        @JvmStatic
        private external fun nativeThirdPartyRefreshIfNoneMatch(refresh: Long): String?

        /** Spends [refresh]: 0 replaced, 1 not modified, 2 kept, 3 unchanged. */
        @JvmStatic
        private external fun nativeThirdPartyFinishRefresh(
            refresh: Long,
            status: Int,
            body: ByteArray,
        ): Int

        /** Spends [refresh] as failed: 2, or 3 when nothing was changed. */
        @JvmStatic
        private external fun nativeThirdPartyFailRefresh(refresh: Long): Int

        /** Frees [refresh]; one that was not ended counts as failed. 0 is a no-op. */
        @JvmStatic
        private external fun nativeThirdPartyFreeRefresh(refresh: Long)

        @JvmStatic
        private external fun profileInfo(profile: Int): JniOhttpProfile

        /**
         * Returns the DNS name of the signed Key Configuration TXT record for [gatewayHost], from the
         * installed OHTTP configuration of its network. Throws a key-configuration [JniOhttpException]
         * when [gatewayHost] is not a configured gateway (OHTTP DNS source unavailable).
         */
        @JvmStatic
        private external fun nativeKeyConfigDnsName(gatewayHost: String): String

        /**
         * Returns the DoH query URL (JSON API) for [resolver] and [gatewayHost]: the URL to GET
         * to fetch the TXT record as JSON. Throws like [nativeKeyConfigDnsName].
         */
        @JvmStatic
        private external fun nativeDohQueryUrl(
            resolver: String,
            gatewayHost: String,
        ): String

        /**
         * Parses a DoH JSON response [dohBody] (the body of `GET nativeDohQueryUrl(...)`) and extracts
         * the signed envelope, which can then be verified with [verifyKeyConfig].
         *
         * @throws OhttpException if the DoH response is malformed or the envelope cannot be parsed
         */
        @JvmStatic
        private external fun nativeEnvelopeFromDohJson(
            dohBody: ByteArray,
            gatewayHost: String,
        ): ByteArray

        /**
         * Returns the DNS-over-HTTPS resolvers tried in order: Cloudflare, then Google.
         */
        @JvmStatic
        private external fun nativeDohResolvers(): Array<String>
    }
}
