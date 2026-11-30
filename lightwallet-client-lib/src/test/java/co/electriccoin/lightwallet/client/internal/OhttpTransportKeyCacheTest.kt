package co.electriccoin.lightwallet.client.internal

import co.electriccoin.lightwallet.client.OhttpCodecRequest
import co.electriccoin.lightwallet.client.OhttpException
import co.electriccoin.lightwallet.client.OhttpProfileInfo
import co.electriccoin.lightwallet.client.OhttpVerifiedKey
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import kotlin.test.assertFailsWith

/**
 * The key cache of [OhttpTransport] under concurrent fetches: a fetch caches its key only if the cache did
 * not change while it ran (no install, no drop after an outer 400/422).
 */
class OhttpTransportKeyCacheTest {
    @get:Rule
    val exampleGateways = ExampleGatewaysRule()

    private val sender = RecordingSender()
    private val request =
        OhttpCodecRequest(
            method = "GET",
            scheme = "https",
            authority = "example.com",
            path = "/test",
            headers = emptyList(),
            body = ByteArray(0),
        )

    private fun transport(
        codec: FakeOhttpCodec,
        initialKey: ByteArray? = null,
    ) = OhttpTransport(
        relayUrl = "https://relay.test/relay",
        gatewayHost = "ohttp-gateway-testnet.example",
        codec = codec,
        sender = sender,
        initialKey = initialKey,
    )

    private fun keepingProfile() =
        FakeOhttpCodec.PROFILE.let {
            OhttpProfileInfo(
                postHeaders = it.postHeaders,
                keyFetchHeaders = it.keyFetchHeaders,
                maxSealedResponseBytes = it.maxSealedResponseBytes,
                maxKeyConfigBytes = it.maxKeyConfigBytes,
                cacheRefreshMarginSecs = it.cacheRefreshMarginSecs,
                dropBeforeRefetch = false,
                traceOnKeyFetch = it.traceOnKeyFetch,
                bodyWindow = it.bodyWindow,
            )
        }

    @Test
    fun `a fetch that began before a drop does not bring the dropped key back`() {
        // A profile that keeps the cached key while its replacement is fetched, so a fetch can be in flight
        // while a request sealed to that key is refused.
        val keeping = FakeOhttpCodec(profile = keepingProfile())
        val old = ByteArray(33) { 7 }
        val fetching = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        sender.queueGet {
            fetching.countDown()
            release.await(10, java.util.concurrent.TimeUnit.SECONDS)
            "envelope".toByteArray()
        }
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 400", 400) }
        sender.queueGet { "envelope".toByteArray() }
        val transport = transport(keeping, initialKey = old)

        // A slow refresh starts while the old key is cached.
        val slow = java.util.concurrent.CompletableFuture<ByteArray>()
        Thread { slow.complete(runBlocking { transport.keyConfig(forceRefresh = true) }) }.start()
        assertTrue(fetching.await(10, java.util.concurrent.TimeUnit.SECONDS))
        // Meanwhile a request sealed to the old key is refused: the key is dropped (here: refetch due).
        assertFailsWith<OhttpException> { runBlocking { transport.roundTrip(request, timeoutMs = 5_000) } }
        assertArrayEquals(old, keeping.sealedKeys.single())
        // The slow fetch ends after the drop: it is used for its own call but not cached.
        release.countDown()
        assertArrayEquals(FakeOhttpCodec.KEY, slow.get(10, java.util.concurrent.TimeUnit.SECONDS))

        runBlocking { transport.keyConfig() }

        assertEquals("the next call fetched afresh: the slow fetch installed nothing", 2, sender.getCalls.size)
    }

    @Test
    fun `a fetch that ends after another request installed a newer key uses that one`() {
        val newer = ByteArray(33) { 9 }
        val keyed =
            FakeOhttpCodec(verify = { _, json, now ->
                OhttpVerifiedKey(if (String(json) == "newer") newer else FakeOhttpCodec.KEY, now + 3600, "testnet")
            })
        val fetching = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        sender.queueGet {
            fetching.countDown()
            release.await(10, java.util.concurrent.TimeUnit.SECONDS)
            "older".toByteArray()
        }
        sender.queueGet { "newer".toByteArray() }
        val transport = transport(keyed)

        val slow = java.util.concurrent.CompletableFuture<ByteArray>()
        Thread { slow.complete(runBlocking { transport.keyConfig() }) }.start()
        assertTrue(fetching.await(10, java.util.concurrent.TimeUnit.SECONDS))
        // A forced refresh installs a newer key while the first fetch is still running.
        assertArrayEquals(newer, runBlocking { transport.keyConfig(forceRefresh = true) })
        release.countDown()

        val slowKey = slow.get(10, java.util.concurrent.TimeUnit.SECONDS)
        assertArrayEquals("the newer cached key, not the slow fetch's", newer, slowKey)
        assertArrayEquals(newer, runBlocking { transport.keyConfig() })
        assertEquals(2, sender.getCalls.size)
    }

    @Test
    fun `a refusal of the old key while a forced refresh is in flight keeps the refresh from installing`() {
        // dropBeforeRefetch = true: the forced refresh empties the cache before it fetches.
        val codec = FakeOhttpCodec()
        val old = ByteArray(33) { 7 }
        val fetching = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val refreshed = java.util.concurrent.CompletableFuture<ByteArray>()
        val transport = transport(codec, initialKey = old)
        sender.queueGet {
            fetching.countDown()
            release.await(10, java.util.concurrent.TimeUnit.SECONDS)
            "envelope".toByteArray()
        }
        sender.queuePost {
            // While this request (sealed to the old key) is in flight, a forced refresh empties the cache and
            // starts its fetch; then the gateway refuses the old key.
            Thread { refreshed.complete(runBlocking { transport.keyConfig(forceRefresh = true) }) }.start()
            assertTrue(fetching.await(10, java.util.concurrent.TimeUnit.SECONDS))
            throw OhttpException("Relay/gateway returned HTTP 400", 400)
        }
        sender.queueGet { "envelope".toByteArray() }

        assertFailsWith<OhttpException> { runBlocking { transport.roundTrip(request, timeoutMs = 5_000) } }
        assertArrayEquals(old, codec.sealedKeys.single())
        release.countDown()
        refreshed.get(10, java.util.concurrent.TimeUnit.SECONDS)

        runBlocking { transport.keyConfig() }

        assertEquals("the refresh that began before the refusal installed nothing", 2, sender.getCalls.size)
    }
}
