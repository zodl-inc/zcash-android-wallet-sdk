package co.electriccoin.lightwallet.client.internal

import co.electriccoin.lightwallet.client.KeyConfigVerificationFailedException
import co.electriccoin.lightwallet.client.OhttpCodec
import co.electriccoin.lightwallet.client.OhttpCodecRequest
import co.electriccoin.lightwallet.client.OhttpCodecResponse
import co.electriccoin.lightwallet.client.OhttpCompletion
import co.electriccoin.lightwallet.client.OhttpException
import co.electriccoin.lightwallet.client.OhttpProfileInfo
import co.electriccoin.lightwallet.client.OhttpRelayChoice
import co.electriccoin.lightwallet.client.OhttpRequestTooLargeException
import co.electriccoin.lightwallet.client.OhttpResponseDecoder
import co.electriccoin.lightwallet.client.OhttpResponseEvents
import co.electriccoin.lightwallet.client.OhttpResponseHead
import co.electriccoin.lightwallet.client.OhttpResponseTooLargeException
import co.electriccoin.lightwallet.client.OhttpSealedRequest
import co.electriccoin.lightwallet.client.OhttpSender
import co.electriccoin.lightwallet.client.OhttpVerifiedKey
import co.electriccoin.lightwallet.client.health.OhttpHealthCenter
import co.electriccoin.lightwallet.client.health.OhttpHealthOutcome
import co.electriccoin.lightwallet.client.health.OhttpHealthRequest
import co.electriccoin.lightwallet.client.health.OhttpHealthRoute
import co.electriccoin.lightwallet.client.health.OhttpHealthStage
import co.electriccoin.lightwallet.client.health.OhttpHealthTraffic
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import java.io.IOException
import java.io.InputStream
import java.net.SocketTimeoutException
import kotlin.coroutines.cancellation.CancellationException

/**
 * OHTTP (RFC 9458) client transport: seals a request to the gateway's key, POSTs it to the relay
 * and opens the gateway's response.
 *
 * The protocol itself (signed key configuration, Binary HTTP, HPKE, outer-status classification,
 * size caps) is done by the shared native core behind [codec]; this class keeps the I/O, the key
 * cache, the relay of every post and the trace id.
 *
 * A network's relay may be a list ([OhttpCodec.relaysFor]): [relayUrl] is its stable first relay (key
 * fetch, pause of the DNS fallback, health identity), and every post goes to the relay the codec chooses
 * for it ([OhttpCodec.chooseRelayFor]), whose outcome is reported back. A request is sent at most once: it
 * may move to another relay only when nothing was sent (its relay paused, or connecting failed), and is
 * never sent again after an outer status or once its body may have left. With one relay, everything goes
 * to [relayUrl], as before relay lists.
 *
 * Pure JVM apart from [codec] (OkHttp through the default [sender]) so that the whole
 * OHTTP path can be exercised from a plain unit test with a fake [codec].
 */
@Suppress("LongParameterList", "TooManyFunctions") // Network config + test/debug overrides
internal class OhttpTransport(
    private val relayUrl: String,
    /** The gateway's host, which the codec maps to a network and so to the signing key it trusts. */
    private val gatewayHost: String,
    private val codec: OhttpCodec,
    private val sender: OhttpSender = DirectOhttpSender(),
    private val logger: (String) -> Unit = {},
    /**
     * Optional client trace ID prefix. When set, every outer OHTTP POST to the relay carries
     * `X-Client-Trace-Id: <prefix>-<sessionUuid>-<seq>` so a tester can tag and follow requests
     * end-to-end in Grafana (relay → gateway → downstream). The prefix is sanitised to
     * `[A-Za-z0-9._:-]` with first char alphanumeric, and truncated so the full header value ≤ 64 chars.
     *
     * **Privacy warning:** a custom trace ID makes that wallet's requests linkable across relay
     * and gateway logs. DEBUG ONLY. Never set in release builds. Off by default.
     */
    ohttpClientTraceIdPrefix: String? = null,
    /**
     * Optional pre-cached gateway key (an [co.electriccoin.lightwallet.client.OhttpVerifiedKey.key])
     * for testing. When set, skips the initial HTTP GET. Production code should leave this null.
     */
    initialKey: ByteArray? = null,
    /**
     * Optional pre-cached key expiry timestamp (seconds). Only used when [initialKey] is set.
     * Production code should leave this null.
     */
    initialExpirySeconds: Long? = null,
    /** Where the outcome of every call is recorded as health evidence (never changes a call's result). */
    private val health: OhttpHealthCenter = OhttpHealthCenter.shared,
) {
    private val lock = Any()
    private val healthRoute = OhttpHealthRoute(gatewayHost.lowercase(), relayUrl, sender.viaTor)
    private var cachedKey: ByteArray? = initialKey
    private var cachedExpiry: Long? = initialExpirySeconds

    /**
     * The gateway could not open a request sealed to the cached key (an outer 400/422) under a profile
     * that keeps the key until its replacement arrives: the next [keyConfig] fetches afresh.
     */
    private var refetchDue = false

    /**
     * Moves on with every change of the cached key (an install or a drop), so that a fetch that began before
     * a change does not undo it: such a fetch installs nothing (see [keyConfig]).
     */
    private var cacheGeneration = 0L
    private val clientTrace: OhttpClientTrace? =
        if (OhttpDebugFlags.allowTracePrefix) {
            ohttpClientTraceIdPrefix?.let { OhttpClientTrace(it) }
        } else {
            null
        }
    private val profile: OhttpProfileInfo by lazy { codec.profileInfo() }

    /**
     * The relays of this transport in configuration order: the codec's list for [gatewayHost] when it has
     * several and its first is [relayUrl] (the stable relay this transport was built for), else [relayUrl]
     * alone. With one relay everything goes to [relayUrl] and no outcome is reported.
     */
    private val relays: List<String> by lazy {
        codec.relaysFor(gatewayHost).takeIf { it.size > 1 && it.first() == relayUrl } ?: listOf(relayUrl)
    }

    private val severalRelays: Boolean get() = relays.size > 1

    /**
     * Where the signed key configuration is fetched, in order, each relay with its envelope URL: through
     * the stable relay first, then through the others. A relay or envelope URL that is not https fails
     * closed here, before any request.
     */
    private val keySources: List<Pair<String, String>> by lazy {
        relays.map { relay ->
            requireHttps(relay)
            relay to codec.signedConfigUrl(relay).also(::requireHttps)
        }
    }

    /**
     * The relay pause of requests over Tor is kept apart from the one outside Tor (ZIP "Retrieval,
     * caching and rotation"), so that neither links the two.
     */
    private fun backoffKeyOf(relay: String): String = if (sender.viaTor) "tor $relay" else relay

    /** The pause of the stable relay, which also holds the DNS fallback. */
    private val backoffKey: String = backoffKeyOf(relayUrl)

    /**
     * Fetches (or returns the cached) gateway key. A key is used until the `not_after` of its signed
     * configuration (less the codec's refresh margin); a forced refresh discards the cached key
     * before the fetch, when the codec's cache rules say so.
     *
     * Non-https URLs fail closed without any request. The envelope is fetched through the stable relay
     * ([relayUrl]); with a relay list, when that fails, through the others in list order, then from
     * DNS-over-HTTPS; when all of that fails, the stable relay's error is thrown. A 429, or a relay's
     * running pause, is the relay's back-off signal, not a relay that could not deliver: such a relay is
     * passed over, and when every relay answered so it is thrown without the DNS fallback. [timeoutMs] (at
     * most [KEY_FETCH_TIMEOUT_MS]) bounds every relay fetch and every DNS attempt together; with a list the
     * stable relay gets half of it (3 s to 10 s), each other relay an equal part of what is left. A failed
     * fetch does not hold a relay out of the choice of posts.
     *
     * A fetched key is cached only if the cache did not change while it was fetched (no install, no drop
     * after an outer 400/422): otherwise a usable key another request installed meanwhile is returned, else
     * the fetched key is used for this call without being cached.
     */
    suspend fun keyConfig(
        forceRefresh: Boolean = false,
        timeoutMs: Int = KEY_FETCH_TIMEOUT_MS,
    ): ByteArray {
        val nowSeconds = System.currentTimeMillis() / MILLIS_PER_SECOND
        val startedAt =
            synchronized(lock) {
                val force = forceRefresh || refetchDue
                if (force && profile.dropBeforeRefetch && cachedKey != null) {
                    cachedKey = null
                    cachedExpiry = null
                    cacheGeneration++
                }
                cachedUsable(nowSeconds)?.takeIf { !force }?.let { return it }
                cacheGeneration
            }

        // Configuration errors fail closed, before any request and without the DNS fallback.
        val sources = keySources
        val deadline = CallDeadline(minOf(timeoutMs, KEY_FETCH_TIMEOUT_MS))
        val verified = fetchThroughRelays(sources, deadline)

        logger("OHTTP signed key config verified: network=${verified.network}, valid_until=${verified.notAfter}")

        return synchronized(lock) {
            if (cacheGeneration != startedAt) {
                // The cache changed while this fetch ran: keep what it holds now.
                cachedUsable(currentSeconds()) ?: verified.key
            } else {
                cachedKey = verified.key
                cachedExpiry = verified.notAfter
                refetchDue = false
                cacheGeneration++
                verified.key
            }
        }
    }

    /** The cached key if it may be used at [nowSeconds] (and no refetch is due), else null. Under [lock]. */
    private fun cachedUsable(nowSeconds: Long): ByteArray? {
        val cached = cachedKey ?: return null
        val expiry = cachedExpiry
        // A pre-seeded key without an expiry (test-only) never expires.
        val fresh = expiry == null || expiry - nowSeconds > profile.cacheRefreshMarginSecs
        return cached.takeIf { fresh && !refetchDue }
    }

    /** [keyConfig]'s fetch: every relay of [sources] (relay, envelope URL) in turn, then DNS. */
    @Suppress("ThrowsCount")
    private suspend fun fetchThroughRelays(
        sources: List<Pair<String, String>>,
        deadline: CallDeadline,
    ): OhttpVerifiedKey {
        var firstError: Throwable? = null
        var onlyBackoff = true
        for ((index, source) in sources.withIndex()) {
            val (relay, url) = source
            val leftMs = deadline.remainingMsOrNull() ?: break
            val relayKey = backoffKeyOf(relay)
            // A running pause fails this source closed before the fetch whose 429 would be noted: a refusal
            // `check` produces is never noted again (that moved the pause end forward by up to a second per
            // attempt).
            val paused = runCatching { RelayBackoff.check(relayKey, codec = codec) }.exceptionOrNull()
            val error =
                paused ?: runCatching { fetchFromRelay(url, keyFetchShareMs(index, sources.size, leftMs)) }.fold(
                    onSuccess = { return it },
                    onFailure = { failure ->
                        if (failure is OhttpException) RelayBackoff.noteIfRateLimited(relayKey, failure, codec)
                        failure
                    },
                )
            if (error is CancellationException) throw error
            if (firstError == null) firstError = error
            if (!error.isRelayRateLimit()) onlyBackoff = false
            logger("OHTTP key config through relay ${index + 1} of ${sources.size} failed: $error")
        }
        // No relay was tried only when the key fetch's time was up before the first.
        val relayError = firstError ?: SocketTimeoutException("OHTTP call deadline exceeded")
        if (firstError != null && onlyBackoff) throw relayError
        logger("OHTTP relay key config failed, trying DNS")
        return tryDnsFallback(deadline) ?: throw relayError
    }

    /**
     * The time of the fetch through the [index]th of [count] relays, out of the [leftMs] the key fetch has
     * left: all of it for a single relay; with a list, half of it (3 s to 10 s) for the stable relay, then
     * an equal part of what is left for each relay still to try.
     */
    private fun keyFetchShareMs(
        index: Int,
        count: Int,
        leftMs: Int,
    ): Int =
        when {
            count == 1 -> leftMs
            index == 0 -> (leftMs / 2).coerceIn(MIN_FIRST_KEY_FETCH_MS, MAX_FIRST_KEY_FETCH_MS).coerceAtMost(leftMs)
            else -> (leftMs / (count - index)).coerceAtLeast(1)
        }

    /** The time an envelope is verified at: when it arrived, not when the fetch began. */
    private fun currentSeconds(): Long = System.currentTimeMillis() / MILLIS_PER_SECOND

    private fun requireHttps(url: String) {
        if (!url.startsWith("https://", ignoreCase = true)) {
            throw OhttpException("OHTTP endpoints must use https: $url")
        }
    }

    private suspend fun fetchFromRelay(
        signedConfigUrl: String,
        timeoutMs: Int,
    ): OhttpVerifiedKey {
        // The preset's list as it is: the same headers every client of the native core sends.
        val headers = profile.keyFetchHeaders + traceHeaders(profile.traceOnKeyFetch)
        val json = sender.get(signedConfigUrl, headers, timeoutMs)
        val verified = codec.verifyKeyConfig(gatewayHost, json, currentSeconds())
        logger("OHTTP key config fetched and verified from relay")
        return verified
    }

    /**
     * Tries DNS-over-HTTPS as a fallback source for the signed key configuration when the relay
     * fetch or verification fails. Queries each resolver in order (Cloudflare, then Google), parses
     * the DoH JSON response to extract the signed envelope, and verifies it. Returns the verified
     * key, or null if all resolvers fail or the key fetch's [deadline] (shared with the relay fetch)
     * is up before a resolver is tried. A pause of the stable relay begun meanwhile (another request's
     * 429) holds the resolvers too.
     */
    private suspend fun tryDnsFallback(deadline: CallDeadline): OhttpVerifiedKey? {
        for (resolver in codec.dohResolvers()) {
            val timeoutMs = deadline.remainingMsOrNull() ?: break
            RelayBackoff.check(backoffKey, codec = codec)
            val result = runCatching { fetchFromDns(resolver, timeoutMs) }
            val error = result.exceptionOrNull()
            if (error is CancellationException) throw error
            if (error == null) {
                logger("OHTTP key config fetched and verified from DNS via $resolver")
                return result.getOrThrow()
            }
            logger("OHTTP DNS resolver $resolver failed: ${error.message}")
        }
        return null
    }

    private suspend fun fetchFromDns(
        resolver: String,
        timeoutMs: Int,
    ): OhttpVerifiedKey {
        val dohUrl = codec.dohQueryUrl(resolver, gatewayHost)
        // The relay fetch's headers, with the DoH `Accept` in place of the relay's.
        val headers =
            profile.keyFetchHeaders.map { (name, value) ->
                if (name.equals("Accept", ignoreCase = true)) name to DOH_MEDIA_TYPE else name to value
            }
        val dohBody = sender.get(dohUrl, headers, timeoutMs)
        val envelope = codec.envelopeFromDohJson(dohBody, gatewayHost)
        return codec.verifyKeyConfig(gatewayHost, envelope, currentSeconds())
    }

    /**
     * Performs one OHTTP call: [roundTripOnce], and once more (sealed afresh) when the gateway
     * refused the request as stale, an inner 400 with `ohttp-freshness: rejected` ("Request
     * freshness" in the ZIP), a sealed answer of the gateway saying that it did not forward the request.
     * That response carried the gateway clock, which the codec has already learned, so the second attempt
     * is stamped right even on a device whose clock is off. Never more than one such retry. Nothing else
     * is sent again once anything was sent: an outer 400/422 drops the cached key for the next call and
     * fails this one. [timeoutMs] bounds the whole call, every post and key fetch getting what is left of
     * it.
     */
    suspend fun roundTrip(
        request: OhttpCodecRequest,
        timeoutMs: Int,
    ): OhttpCodecResponse {
        val ticket = health.beginInContext(healthRoute, OhttpHealthTraffic.scope(request.authority))
        return try {
            val deadline = CallDeadline(timeoutMs)
            val first = roundTripOnce(request, deadline)
            val response =
                if (!first.isFreshnessRefusal()) {
                    first
                } else {
                    logger("OHTTP gateway refused the request as stale; sending it again")
                    roundTripOnce(request, deadline)
                }
            ticket.recordDelivered(response.status, response.field("grpc-status"))
            response
        } catch (
            @Suppress("TooGenericExceptionCaught") e: Throwable
        ) {
            ticket.recordFailure(e, cancelled = !currentCoroutineContext().isActive)
            throw e
        }
    }

    /**
     * Performs one OHTTP call like [roundTrip], but opens the gateway's answer as it is read and hands
     * the inner response to [sink] as it is decoded: the head, then the body bytes of every chunk as
     * soon as that chunk is decrypted, then the trailers and the end. A freshness refusal is not handed
     * to [sink] on the first attempt but sent again, as [roundTrip] does. The sealed bytes read are
     * counted against the profile's cap while reading; a failure (cap, chunk that does not open,
     * truncation, transport) is thrown after whatever [sink] already got.
     */
    suspend fun stream(
        request: OhttpCodecRequest,
        timeoutMs: Int,
        sink: OhttpResponseSink,
    ) {
        val ticket = health.beginInContext(healthRoute, OhttpHealthTraffic.scope(request.authority))
        val observed = HealthObservingSink(sink, ticket)
        try {
            val deadline = CallDeadline(timeoutMs)
            if (!streamOnce(request, deadline, observed, retryStale = true)) {
                logger("OHTTP gateway refused the request as stale; sending it again")
                streamOnce(request, deadline, observed, retryStale = false)
            }
            observed.recordEnd()
        } catch (
            @Suppress("TooGenericExceptionCaught") e: Throwable
        ) {
            ticket.recordFailure(e, observed.headReceived, cancelled = !currentCoroutineContext().isActive)
            throw e
        }
    }

    /** [roundTripOnce] for [stream]: false if the answer was a freshness refusal held back for a retry. */
    private suspend fun streamOnce(
        request: OhttpCodecRequest,
        deadline: CallDeadline,
        sink: OhttpResponseSink,
        retryStale: Boolean,
    ): Boolean {
        val phases = OhttpTiming.phases("stream")
        val key = keyConfig(timeoutMs = deadline.remainingMs())
        phases?.mark("keyConfig")
        return throughRelay(key, request, deadline) { relay, timeoutMs, sealed ->
            exchangeStreaming(key, sealed, relay, timeoutMs, sink, retryStale, phases)
        }
    }

    /**
     * [exchange] for [stream]: whether the answer went to [sink] (false: a freshness refusal held back).
     * The opener and the decoder are spent or freed whichever way this ends.
     */
    @Suppress("LongParameterList", "ThrowsCount")
    private suspend fun exchangeStreaming(
        key: ByteArray,
        sealed: OhttpSealedRequest,
        relay: OhttpRelayChoice,
        timeoutMs: Int,
        sink: OhttpResponseSink,
        retryStale: Boolean,
        phases: OhttpTiming.Phases? = null,
    ): Boolean {
        val trace = traceHeaders(true)
        phases?.mark("encapsulate ${sealed.body.size} bytes${trace.traceSuffix()}")
        return sealed.opener.use { opener ->
            // Set once the sender has handed the body of a 200 over: from then on a failure is the
            // decoder's or the sink's, not the relay's refusal, whatever status it may carry.
            var reading = false
            val guarded = GuardedSink(sink)
            val sentAt = System.nanoTime()
            try {
                val delivered =
                    sender.postStreaming(
                        relay.url,
                        sealed.body,
                        profile.postHeaders + trace,
                        timeoutMs,
                    ) { body ->
                        reading = true
                        phases?.mark("sender handed the body over")
                        opener.openStream(HTTP_OK, null, FIRST_ATTEMPT).use { decoder ->
                            pump(body, decoder, guarded, retryStale)
                        }
                    }
                phases?.mark("body read to its end")
                // A freshness refusal held back (`delivered` false) is a sealed answer that completed, too.
                reportSuccess(relay, sentAt)
                delivered
            } catch (e: OhttpException) {
                if (reading) throw failedRead(relay, sentAt, timeoutMs, e, guarded)
                // Only the sender's refusal of a non-200 carries a status; the opener is unspent then.
                val status = e.httpStatus ?: throw failedPost(relay, sentAt, timeoutMs, e)
                phases?.mark("sender refused HTTP $status")
                refused(relay, sentAt, key, e, opener.open(status, null, ByteArray(0), FIRST_ATTEMPT))
            } catch (e: IOException) {
                if (reading) throw failedRead(relay, sentAt, timeoutMs, e, guarded)
                throw failedPost(relay, sentAt, timeoutMs, e)
            }
        }
    }

    /**
     * The failure [error] while the sealed answer of the post through [relay] was read, reported as the
     * relay's unless the sink ([guarded]) threw it, the caller was cancelled, or it is a timeout: the caller's
     * deadline on the whole body, which the native client does not hold against the relay either.
     */
    private suspend fun failedRead(
        relay: OhttpRelayChoice,
        sentAt: Long,
        timeoutMs: Int,
        error: IOException,
        guarded: GuardedSink,
    ): IOException {
        val callersDeadline = error is SocketTimeoutException
        if (!guarded.failed && !callersDeadline && currentCoroutineContext().isActive) {
            reportFailureOf(relay, sentAt, timeoutMs, error)
        }
        return error
    }

    /**
     * Reads [body] to its end through [decoder], handing [sink] what each read completes. Returns
     * false, without handing it anything, if [retryStale] and the head is a freshness refusal.
     */
    private fun pump(
        body: InputStream,
        decoder: OhttpResponseDecoder,
        sink: OhttpResponseSink,
        retryStale: Boolean,
    ): Boolean {
        val buffer = ByteArray(READ_BUFFER_BYTES)
        val cap = profile.maxSealedResponseBytes
        var read = 0L
        var events: OhttpResponseEvents
        do {
            val n = body.read(buffer)
            events =
                if (n < 0) {
                    decoder.finish()
                } else {
                    read += n
                    if (cap >= 0 && read > cap) {
                        throw OhttpResponseTooLargeException("Response exceeded the $cap byte limit")
                    }
                    decoder.push(buffer.copyOf(n))
                }
            val head = events.head
            if (head != null && retryStale && head.isFreshnessRefusal()) return false
            head?.let { sink.onHead(it.status, it.headers) }
            if (events.body.isNotEmpty()) sink.onData(events.body)
            events.trailers?.let(sink::onTrailers)
        } while (!events.end)
        sink.onEnd()
        return true
    }

    /**
     * Performs one OHTTP round trip: one sealing and one post, through the relay chosen for it
     * ([throughRelay]). An outer 400 or 422 (the gateway could not open the request, a key rotation among
     * others) drops the cached key, so that the next call fetches it afresh, and fails this call with that
     * status: an outer status, which anything between the client and the gateway can write, does not prove
     * that the request did not run, so it is never sent again.
     */
    private suspend fun roundTripOnce(
        request: OhttpCodecRequest,
        deadline: CallDeadline,
    ): OhttpCodecResponse {
        val phases = OhttpTiming.phases("roundTrip")
        val key = keyConfig(timeoutMs = deadline.remainingMs())
        phases?.mark("keyConfig")
        return throughRelay(key, request, deadline) { relay, timeoutMs, sealed ->
            exchange(key, sealed, relay, timeoutMs, phases)
        }
    }

    /**
     * Runs [post] through the relay chosen for it: [relayUrl] with one relay, else the codec's choice for
     * this one post. The post may move to another relay of the list once, and only when nothing was
     * sent: the relay is paused (a `Retry-After`) before posting, or the sender marked the failure as one
     * before the request left ([RequestNotSent]: connecting, the TLS handshake), which [post] reports by
     * throwing [NotSent]. Never after anything was sent, and never on a failure the sender did not mark.
     *
     * The move is one more choice of the core ([moveTarget]), with the relay that could not take the post and
     * the paused ones ineligible, so it follows the selector (a healthy relay before a held one) and carries the
     * [OhttpRelayChoice.probe] of its own choice. Every post carries the probe of its own choice to its report,
     * so that only the report of a relay's current probe ends that probe.
     *
     * Every post gets [request] sealed afresh to [key], and [post] spends or frees that opener. The relay is
     * chosen only once the request can be sent (the call's time is not up, the sealing worked): a choice may
     * make its request the relay's probe after a hold, and a probe that is never sent would keep the other
     * requests off that relay until the probe window passes. The choice passes over the relays this transport
     * has paused ([chooseRelay]); the pause is still checked before the post, for one begun in between.
     */
    @Suppress("ThrowsCount")
    private suspend fun <T> throughRelay(
        key: ByteArray,
        request: OhttpCodecRequest,
        deadline: CallDeadline,
        post: suspend (relay: OhttpRelayChoice, timeoutMs: Int, sealed: OhttpSealedRequest) -> T,
    ): T {
        // Set once the request moves: the relay it could not go through, and why.
        var movedFrom: Pair<String, Throwable>? = null
        while (true) {
            // The call's time is checked before sealing, and the post's own time read after it.
            deadline.remainingMs()
            val sealed = codec.encapsulate(key, request)
            val (timeoutMs, relay) =
                try {
                    deadline.remainingMs() to
                        (movedFrom?.let { (from, failure) -> moveTarget(from) ?: throw failure } ?: chooseRelay())
                } catch (
                    @Suppress("TooGenericExceptionCaught") e: Throwable
                ) {
                    // Not posted: the native opener is freed here, never left behind.
                    sealed.opener.close()
                    throw e
                }
            val failure =
                pauseOf(relay.url)?.also { sealed.opener.close() } ?: try {
                    return post(relay, timeoutMs, sealed)
                } catch (e: NotSent) {
                    e.error
                }
            val canMove =
                movedFrom == null &&
                    currentCoroutineContext().isActive &&
                    deadline.remainingMsOrNull() != null &&
                    relays.any { it != relay.url && !isPaused(it) }
            if (!canMove) throw failure
            logger("OHTTP request not sent through its relay; moving it to another relay of the list")
            movedFrom = relay.url to failure
        }
    }

    /**
     * The relay of one post: [relayUrl] with one relay, else the codec's fresh choice among [relays], passing
     * over those this transport has paused itself ([RelayBackoff]: its Tor pauses, kept apart from the native
     * table, included), so that a choice it cannot use never spends a relay's probe. When no relay of the list
     * can take the request now, the request fails here, nothing sent: with the pause of a relay if one is
     * paused, else as no relay available. A relay outside this transport's list fails closed the same way.
     *
     * A choice may make its request the relay's probe after a hold. A probe can still be abandoned without a
     * report: the request moves off the relay because the relay was found paused just before the post, or the
     * caller is cancelled before the post. The selector then lets the next probe through once its probe window
     * passes; no request is sent twice for it.
     */
    private fun chooseRelay(): OhttpRelayChoice {
        if (!severalRelays) return OhttpRelayChoice(relayUrl, OhttpRelayChoice.NO_PROBE)
        val paused = relays.filter(::isPaused).toSet()
        val chosen = codec.chooseRelayWhere(gatewayHost, paused)
        if (chosen == null) {
            throw relays.firstNotNullOfOrNull(::pauseOf)
                ?: OhttpException("No relay of the list can take the request now; nothing was sent")
        }
        return ofThisList(chosen)
    }

    /**
     * The relay a request that could not go through [failed] moves to: one more choice of the core, with
     * [failed] and the paused relays ineligible, taken as the core returns it with its probe. Null when none can
     * take it now (every eligible one has its probe out).
     */
    private fun moveTarget(failed: String): OhttpRelayChoice? =
        codec.chooseRelayWhere(gatewayHost, relays.filter(::isPaused).toSet() + failed)?.let(::ofThisList)

    /** [choice], refused (nothing sent) when its relay is not one of this transport's list. */
    private fun ofThisList(choice: OhttpRelayChoice): OhttpRelayChoice {
        if (choice.url !in relays) {
            throw OhttpException("The relay chosen is not one of this transport's relays; nothing was sent")
        }
        return choice
    }

    /** The refusal of a post through [relay] while it is paused, or null. */
    private fun pauseOf(relay: String): Throwable? =
        runCatching { RelayBackoff.check(backoffKeyOf(relay), codec = codec) }.exceptionOrNull()

    private fun isPaused(relay: String): Boolean = pauseOf(relay) != null

    /**
     * One post of [sealed] through [relay]. The opener is spent by [OhttpResponseOpener.open] or
     * freed here, whichever way this ends (an exception or a cancelled coroutine included).
     */
    @Suppress("ThrowsCount")
    private suspend fun exchange(
        key: ByteArray,
        sealed: OhttpSealedRequest,
        relay: OhttpRelayChoice,
        timeoutMs: Int,
        phases: OhttpTiming.Phases? = null,
    ): OhttpCodecResponse {
        val trace = traceHeaders(true)
        phases?.mark("encapsulate ${sealed.body.size} bytes${trace.traceSuffix()}")
        return sealed.opener.use { opener ->
            val sentAt = System.nanoTime()
            val answer =
                try {
                    sender.post(
                        relay.url,
                        sealed.body,
                        profile.postHeaders + trace,
                        timeoutMs,
                    )
                } catch (e: OhttpException) {
                    // The senders only return the body of a 200, and throw the relay's other statuses: let
                    // the opener decide whether this one asks for a new key.
                    val status = e.httpStatus ?: throw failedPost(relay, sentAt, timeoutMs, e)
                    phases?.mark("sender refused HTTP $status")
                    refused(relay, sentAt, key, e, opener.open(status, null, ByteArray(0), FIRST_ATTEMPT))
                } catch (e: IOException) {
                    throw failedPost(relay, sentAt, timeoutMs, e)
                }
            phases?.mark("sender returned ${answer.size} bytes")
            val completion =
                try {
                    opener.open(HTTP_OK, null, answer, FIRST_ATTEMPT)
                } catch (e: OhttpException) {
                    reportFailureOf(relay, sentAt, timeoutMs, e)
                    throw e
                }
            interpret(completion, relay, sentAt)
        }
    }

    /**
     * The relay's refusal [refused] of the post through [relay] (sent at [sentAt], sealed to [key]), as
     * the opener classified it ([completion]): noted as the relay's pause or failure where it is one, and
     * thrown. A [OhttpCompletion.RefetchKeyConfig] drops [key] from the cache first (if it is still the
     * cached one), so that the next request fetches the key configuration afresh; this one is not sent
     * again.
     */
    private fun refused(
        relay: OhttpRelayChoice,
        sentAt: Long,
        key: ByteArray,
        refused: OhttpException,
        completion: OhttpCompletion,
    ): Nothing {
        val status = checkNotNull(refused.httpStatus)
        RelayBackoff.noteIfRateLimited(backoffKeyOf(relay.url), refused, codec)
        if (severalRelays && codec.relayStatusFailsOver(status)) reportFailure(relay, sentAt)
        // A refusal about the request itself: the relay answered (its probe ends), and the request is not
        // sent again.
        if (severalRelays && codec.relayStatusAnswered(status)) {
            codec.noteRelayAnswered(relay.url, relay.probe)
        }
        if (completion == OhttpCompletion.RefetchKeyConfig) {
            dropKey(key)
            logger("OHTTP gateway could not open the request (HTTP $status); the next request fetches the key config")
        }
        throw refused
    }

    /**
     * Drops [key] from the cache if it is still the cached one (another request may have fetched a newer one),
     * and moves the cache generation on unless a different key is cached.
     */
    private fun dropKey(key: ByteArray) =
        synchronized(lock) {
            val cached = cachedKey
            // Another request installed a newer key meanwhile: it stays.
            if (cached != null && !cached.contentEquals(key)) return@synchronized
            if (cached != null) {
                if (profile.dropBeforeRefetch) {
                    cachedKey = null
                    cachedExpiry = null
                } else {
                    refetchDue = true
                }
            }
            // A fetch that began before this drop (a refresh that already emptied the cache included) may bring
            // the rejected key back: it installs nothing.
            cacheGeneration++
        }

    @Suppress("ThrowsCount")
    private fun interpret(
        completion: OhttpCompletion,
        relay: OhttpRelayChoice,
        sentAt: Long,
    ): OhttpCodecResponse =
        when (completion) {
            is OhttpCompletion.Response -> {
                reportSuccess(relay, sentAt)
                completion.response
            }

            OhttpCompletion.RefetchKeyConfig -> {
                throw OhttpException("The relay's answer asked for a new key configuration")
            }

            is OhttpCompletion.Refused -> {
                throw OhttpException(
                    "Relay/gateway returned HTTP ${completion.status}: ${completion.detail}",
                    completion.status,
                )
            }

            is OhttpCompletion.WrongMediaType -> {
                reportFailure(relay, sentAt)
                throw OhttpException("Relay answered ${completion.contentType}, not $RESPONSE_MEDIA_TYPE")
            }
        }

    /**
     * The failure [error] of the post through [relay] before any answer, reported as the relay's where it is
     * one, and returned as [throughRelay] takes it: wrapped in [NotSent] when nothing was sent.
     */
    private suspend fun failedPost(
        relay: OhttpRelayChoice,
        sentAt: Long,
        timeoutMs: Int,
        error: IOException,
    ): Throwable {
        // Cancelling the caller closes the exchange, which OkHttp reports as an I/O failure: not the relay's.
        if (!currentCoroutineContext().isActive) return error
        reportFailureOf(relay, sentAt, timeoutMs, error)
        return if (error.wasNotSent()) NotSent(error) else error
    }

    /**
     * Reports [error] of the post through [relay] as the relay's failure, unless it is not the relay's: a size
     * limit of this client, or a timeout of a post that had less than [MIN_TIMEOUT_TO_BLAME_MS] (the caller's
     * own short deadline).
     */
    private fun reportFailureOf(
        relay: OhttpRelayChoice,
        sentAt: Long,
        timeoutMs: Int,
        error: IOException,
    ) {
        val notTheRelays =
            error is OhttpResponseTooLargeException ||
                error is OhttpRequestTooLargeException ||
                (error is SocketTimeoutException && timeoutMs < MIN_TIMEOUT_TO_BLAME_MS)
        if (!notTheRelays) reportFailure(relay, sentAt)
    }

    private fun reportFailure(
        relay: OhttpRelayChoice,
        sentAt: Long,
    ) {
        if (severalRelays) codec.noteRelayFailure(relay.url, System.nanoTime() - sentAt, relay.probe)
    }

    private fun reportSuccess(
        relay: OhttpRelayChoice,
        sentAt: Long,
    ) {
        if (severalRelays) codec.noteRelaySuccess(relay.url, System.nanoTime() - sentAt, relay.probe)
    }

    /** The trace id header, if a trace prefix is set and [wanted]. */
    private fun traceHeaders(wanted: Boolean): List<Pair<String, String>> =
        clientTrace?.takeIf { wanted }?.let { listOf(TRACE_HEADER to it.next()) } ?: emptyList()

    /** ` trace=<id>` for the timing log, so its lines pair with the sender's (`OhttpTiming`); empty without a trace. */
    private fun List<Pair<String, String>>.traceSuffix(): String =
        firstOrNull { it.first == TRACE_HEADER }?.let { " trace=${it.second}" }.orEmpty()

    companion object {
        const val RESPONSE_MEDIA_TYPE = "message/ohttp-chunked-res"
        const val TRACE_HEADER = "X-Client-Trace-Id"
        private const val MILLIS_PER_SECOND = 1000L
        private const val HTTP_OK = 200

        // Every post is the first and only one of its request: none is sent again after an outer status.
        private const val FIRST_ATTEMPT = 0

        private const val KEY_FETCH_TIMEOUT_MS = 15_000

        // With a relay list, the key fetch through the stable relay gets half the key fetch's time, within these.
        private const val MIN_FIRST_KEY_FETCH_MS = 3_000
        private const val MAX_FIRST_KEY_FETCH_MS = 10_000

        // A post that timed out with less time than this ran into the caller's deadline, not the relay's.
        private const val MIN_TIMEOUT_TO_BLAME_MS = 5_000

        // One read of the sealed body; the gateway's chunks are 16 KiB.
        private const val READ_BUFFER_BYTES = 64 * 1024

        /** The `Accept` of a DNS-over-HTTPS query, in place of the relay fetch's. */
        private const val DOH_MEDIA_TYPE = "application/dns-json"
    }
}

/** What is left of one call's time; a call whose time is up fails as timed out. */
private class CallDeadline(
    timeoutMs: Int,
) {
    private val endNanos = System.nanoTime() + timeoutMs * NANOS_PER_MILLI

    fun remainingMs(): Int = remainingMsOrNull() ?: throw SocketTimeoutException("OHTTP call deadline exceeded")

    /**
     * What is left, rounded up to the next millisecond, or null once the time is up. Rounded up so a
     * watchdog armed with it never fires before [endNanos]: the end of this deadline is never earlier
     * than the gRPC call deadline it was derived from (see `OhttpClientCall.exchangeBudget`).
     */
    fun remainingMsOrNull(): Int? {
        val leftNanos = endNanos - System.nanoTime()
        if (leftNanos <= 0) return null
        val left = Math.floorDiv(leftNanos + NANOS_PER_MILLI - 1, NANOS_PER_MILLI)
        return left.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
    }

    private companion object {
        const val NANOS_PER_MILLI = 1_000_000L
    }
}

/**
 * Relays that answered 429: nothing is sent through such a relay until its `Retry-After` delay, capped at
 * [MAX_RETRY_AFTER_SECONDS] (or [DEFAULT_RETRY_AFTER_SECONDS] when the 429 carried none), is over; a
 * call in the meantime fails as the 429 did (UNAVAILABLE). Shared by every transport of the process,
 * since they share the relay's view of this client's address, and mirrored into the codec, whose
 * native table the Slipstream engine's transport uses. The refusal [check] produces is a local one: it
 * is never passed back to [noteIfRateLimited] (the callers check before the request they would note).
 */
internal object RelayBackoff {
    const val MAX_RETRY_AFTER_SECONDS = 120L

    /** The pause a 429 without a `Retry-After` starts (the ZIP's reference default; slipstream and Swift: same). */
    const val DEFAULT_RETRY_AFTER_SECONDS = 30L
    private const val MILLIS_PER_SECOND = 1000L
    private val until = java.util.concurrent.ConcurrentHashMap<String, Long>()

    fun noteIfRateLimited(
        relayUrl: String,
        e: OhttpException,
        codec: OhttpCodec? = null,
    ) {
        if (e.httpStatus != HTTP_TOO_MANY_REQUESTS) return
        val seconds = (e.retryAfterSeconds ?: DEFAULT_RETRY_AFTER_SECONDS).coerceAtMost(MAX_RETRY_AFTER_SECONDS)
        note(relayUrl, seconds)
        codec?.noteRelayBackoff(relayUrl, seconds * MILLIS_PER_SECOND)
    }

    /** A shorter pause never cuts a running one short. */
    fun note(
        relayUrl: String,
        retryAfterSeconds: Long?,
        nowMillis: Long = System.currentTimeMillis(),
    ) {
        val seconds = retryAfterSeconds?.coerceAtMost(MAX_RETRY_AFTER_SECONDS) ?: return
        until.merge(relayUrl, nowMillis + seconds * MILLIS_PER_SECOND, ::maxOf)
    }

    fun check(
        relayUrl: String,
        nowMillis: Long = System.currentTimeMillis(),
        codec: OhttpCodec? = null,
    ) {
        val end = until[relayUrl]
        val ownLeft = end?.let { it - nowMillis } ?: 0
        if (end != null && ownLeft <= 0) until.remove(relayUrl, end)
        val left = maxOf(ownLeft, codec?.relayBackoffRemainingMs(relayUrl) ?: 0)
        if (left <= 0) return
        val seconds = (left + MILLIS_PER_SECOND - 1) / MILLIS_PER_SECOND
        throw OhttpException(
            "The relay asked this client to wait (HTTP 429); $seconds s left",
            HTTP_TOO_MANY_REQUESTS,
            retryAfterSeconds = seconds,
        )
    }
}

/**
 * Whether this inner response is the gateway's freshness refusal: status 400 with
 * `ohttp-freshness: rejected` in the header section.
 */
internal fun OhttpCodecResponse.isFreshnessRefusal(): Boolean = isFreshnessRefusal(status, headers)

internal fun OhttpResponseHead.isFreshnessRefusal(): Boolean = isFreshnessRefusal(status, headers)

private fun isFreshnessRefusal(
    status: Int,
    headers: List<Pair<String, String>>,
): Boolean =
    status == HTTP_BAD_REQUEST &&
        headers.any { (name, value) ->
            name.equals(FRESHNESS_HEADER, ignoreCase = true) &&
                value.trim().equals(FRESHNESS_REJECTED, ignoreCase = true)
        }

/**
 * Receives an inner response as [OhttpTransport.stream] decodes it, in this order: [onHead] once,
 * [onData] any number of times, [onTrailers] at most once, [onEnd] once the response is complete and
 * authenticated. Called on the reading thread; a sink that throws stops the read.
 */
internal interface OhttpResponseSink {
    fun onHead(
        status: Int,
        headers: List<Pair<String, String>>,
    )

    fun onData(bytes: ByteArray)

    fun onTrailers(trailers: List<Pair<String, String>>)

    fun onEnd()
}

/** Records a delivered response: the route answered, and the inner status says how the backend did. */
private fun OhttpHealthRequest.recordDelivered(
    innerStatus: Int,
    grpcStatus: String?,
) {
    recordRouteUsable(OhttpHealthStage.RESPONSE_HEAD)
    var outcome = OhttpHealthTraffic.innerStatusOutcome(innerStatus)
    if (outcome == OhttpHealthOutcome.Usable) {
        grpcStatus
            ?.trim()
            ?.toIntOrNull()
            ?.takeIf { it != 0 }
            ?.let { outcome = OhttpHealthTraffic.grpcOutcome(it) }
    }
    record(outcome, OhttpHealthStage.COMPLETE)
}

/** Records a failed call. [headReceived]: the failure came after the response head, so the route did answer. */
private fun OhttpHealthRequest.recordFailure(
    error: Throwable,
    headReceived: Boolean = false,
    cancelled: Boolean = false,
) {
    val stage =
        when {
            headReceived -> OhttpHealthStage.RESPONSE_BODY
            error is KeyConfigVerificationFailedException -> OhttpHealthStage.KEY_CONFIGURATION
            error is OhttpException && error.httpStatus != null -> OhttpHealthStage.RESPONSE_HEAD
            else -> OhttpHealthStage.CONNECTION
        }
    // Cancelling the caller closes the exchange, which OkHttp reports as an I/O failure: not the route's fault.
    record(if (cancelled) OhttpHealthOutcome.Cancelled else OhttpHealthTraffic.outcome(error), stage)
}

/**
 * Hands every event to [delegate] unchanged and remembers what the health evidence needs: that the
 * head arrived (the route answered) and its status and gRPC status (head or trailers).
 */
private class HealthObservingSink(
    private val delegate: OhttpResponseSink,
    private val ticket: OhttpHealthRequest,
) : OhttpResponseSink {
    @Volatile
    var headReceived = false
        private set
    private var status = 0
    private var grpcStatus: String? = null

    override fun onHead(
        status: Int,
        headers: List<Pair<String, String>>,
    ) {
        headReceived = true
        this.status = status
        grpcStatus = headers.grpcStatus() ?: grpcStatus
        ticket.recordRouteUsable(OhttpHealthStage.RESPONSE_HEAD)
        delegate.onHead(status, headers)
    }

    override fun onData(bytes: ByteArray) = delegate.onData(bytes)

    override fun onTrailers(trailers: List<Pair<String, String>>) {
        grpcStatus = trailers.grpcStatus() ?: grpcStatus
        delegate.onTrailers(trailers)
    }

    override fun onEnd() = delegate.onEnd()

    /** The response completed and authenticated: record what the backend answered. */
    fun recordEnd() = ticket.recordDelivered(status, grpcStatus)

    private fun List<Pair<String, String>>.grpcStatus(): String? =
        firstOrNull { it.first.equals("grpc-status", ignoreCase = true) }?.second
}

/**
 * A post failed before anything of it was sent ([error]): [OhttpTransport] may move the request to another
 * relay. Never leaves the transport.
 */
private class NotSent(
    val error: IOException,
) : Exception(null, null, false, false)

/**
 * Whether this failure of a post came before any byte of the request was sent. Only the sender knows, so
 * only its mark counts ([RequestNotSent]): the class of an exception proves nothing (any sender may throw a
 * `ConnectException` for a failure of its own making), and a failure without the mark is never sent again.
 */
private fun IOException.wasNotSent(): Boolean = RequestNotSent.isMarked(this)

/** Hands every event to [delegate] and remembers whether it threw: such a failure is not the relay's. */
private class GuardedSink(
    private val delegate: OhttpResponseSink,
) : OhttpResponseSink {
    var failed = false
        private set

    private inline fun <T> guard(block: () -> T): T =
        try {
            block()
        } catch (
            @Suppress("TooGenericExceptionCaught") e: Throwable
        ) {
            failed = true
            throw e
        }

    override fun onHead(
        status: Int,
        headers: List<Pair<String, String>>,
    ) = guard { delegate.onHead(status, headers) }

    override fun onData(bytes: ByteArray) = guard { delegate.onData(bytes) }

    override fun onTrailers(trailers: List<Pair<String, String>>) = guard { delegate.onTrailers(trailers) }

    override fun onEnd() = guard { delegate.onEnd() }
}

/**
 * Marks the failures of an exchange that came before any byte of its request was sent (connecting, the TLS
 * handshake), so that the transport may move the request to another relay. A sender adds the mark; the
 * exception's type is unchanged.
 */
internal object RequestNotSent {
    private class Mark : Exception("the request was not sent", null, false, false)

    fun mark(error: Throwable) = error.addSuppressed(Mark())

    fun isMarked(error: Throwable): Boolean = error.suppressedExceptions.any { it is Mark }
}

private const val HTTP_BAD_REQUEST = 400
private const val HTTP_TOO_MANY_REQUESTS = 429
private const val FRESHNESS_HEADER = "ohttp-freshness"
private const val FRESHNESS_REJECTED = "rejected"

/** A relay 429, or the relay's running pause: the relay's back-off signal, not a relay that could not deliver. */
private fun Throwable.isRelayRateLimit(): Boolean = this is OhttpException && httpStatus == HTTP_TOO_MANY_REQUESTS

/**
 * Gateway-mapped hosts where the gateway injects secrets server-side. The app must NOT send
 * secrets (X-CMC_PRO_API_KEY, Authorization) in OHTTP requests to these hosts.
 */
private val SECRET_INJECTING_GATEWAY_HOSTS = setOf("cmc.zodl.com", "near.zodl.com")

/**
 * Headers that must be stripped from OHTTP requests to [SECRET_INJECTING_GATEWAY_HOSTS].
 */
private val SECRET_HEADERS = setOf("X-CMC_PRO_API_KEY", "Authorization")

/**
 * Strips secret-bearing headers from [headers] if [authority] is a gateway-mapped host that
 * injects secrets server-side. Returns the filtered header list and logs a warning if any
 * secret header was present (the app should not send these at all).
 */
internal fun stripSecretsForGateway(
    authority: String,
    headers: List<Pair<String, String>>,
    logger: (String) -> Unit,
): List<Pair<String, String>> {
    if (authority.lowercase() !in SECRET_INJECTING_GATEWAY_HOSTS) return headers
    val isSecretHeader = { key: String -> SECRET_HEADERS.any { it.equals(key, ignoreCase = true) } }
    val stripped = headers.filterNot { (key, _) -> isSecretHeader(key) }
    if (stripped.size < headers.size) {
        val removed = headers.filter { (key, _) -> isSecretHeader(key) }.map { it.first }
        logger(
            "OHTTP: stripped secret headers $removed for gateway-mapped host $authority " +
                "(gateway injects server-side)",
        )
    }
    return stripped
}
