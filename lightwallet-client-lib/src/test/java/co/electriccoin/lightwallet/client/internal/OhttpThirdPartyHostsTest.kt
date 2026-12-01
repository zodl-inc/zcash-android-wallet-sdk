package co.electriccoin.lightwallet.client.internal

import co.electriccoin.lightwallet.client.OhttpCodecRequest
import co.electriccoin.lightwallet.client.OhttpCodecResponse
import co.electriccoin.lightwallet.client.OhttpException
import co.electriccoin.lightwallet.client.OhttpHostListRefreshOutcome
import co.electriccoin.lightwallet.client.OhttpUnsupportedHostException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.yield
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class OhttpThirdPartyHostsTest {
    private val codec = FakeOhttpCodec()

    private val requests = mutableListOf<OhttpCodecRequest>()

    private fun listAnswer(vararg hosts: String) =
        OhttpCodecResponse(200, emptyList(), emptyList(), hosts.joinToString(",").toByteArray())

    /** An exchange that answers every request with [answer], recording it. */
    private fun answering(answer: OhttpCodecResponse) =
        OhttpThirdPartyHosts.Exchange { request ->
            requests += request
            answer
        }

    private suspend fun admit(
        host: String,
        scheme: String? = "https",
        port: Int = -1,
        wait: Long = OhttpThirdPartyHosts.RUNNING_REFRESH_WAIT_MS,
        exchange: OhttpThirdPartyHosts.Exchange,
    ) = OhttpThirdPartyHosts.admit(codec, false, scheme, host, port, wait, exchange)

    @Test
    fun `a fixed destination passes without asking the list or refreshing`() =
        runBlocking {
            codec.refreshDue = true
            for (host in listOf("near.zodl.com", "cmc.zodl.com", "flexa.zodl.com", "raw.githubusercontent.com")) {
                admit(host, exchange = answering(listAnswer()))
            }
            // The aliases the gateway maps are fixed too.
            admit("pro-api.coinmarketcap.com", exchange = answering(listAnswer()))
            assertTrue(requests.isEmpty())
            assertEquals(0, codec.beganRefreshes.get())
        }

    @Test
    fun `a carried host passes and nothing is sent when no refresh is due`() =
        runBlocking {
            admit("zvote.zfnd.org", exchange = answering(listAnswer()))
            assertTrue(requests.isEmpty())
        }

    @Test
    fun `a refresh that is due runs first over the exchange, as a GET to the gateway`() =
        runBlocking {
            codec.refreshDue = true
            admit("zvote.zfnd.org", exchange = answering(listAnswer("zvote.zfnd.org", "new.example.org")))
            val sent = requests.single()
            assertEquals("GET", sent.method)
            assertEquals("https", sent.scheme)
            assertEquals("ohttp-gateway.example", sent.authority)
            assertEquals("/ohttp-gateway/v1/third-party-hosts", sent.path)
            assertTrue(sent.headers.isEmpty())
            assertTrue("new.example.org" in codec.carriedHosts)
        }

    @Test
    fun `a host the refreshed list carries passes`() =
        runBlocking {
            codec.refreshDue = true
            admit("new.example.org", exchange = answering(listAnswer("new.example.org")))
        }

    @Test
    fun `a host that is not carried is refused after one more refresh when the list is worth asking again`() =
        runBlocking {
            codec.refreshDue = true
            codec.refreshWorthwhile = true
            val refused =
                runCatching {
                    admit("unknown.example.org") { request ->
                        requests += request
                        // The list does not change, but another refresh is due once more.
                        codec.refreshDue = true
                        listAnswer("zvote.zfnd.org")
                    }
                }.exceptionOrNull()
            assertTrue(refused is OhttpUnsupportedHostException)
            assertEquals("unknown.example.org", (refused as OhttpUnsupportedHostException).host)
            assertEquals("two refreshes: the due one, and the one before refusing", 2, requests.size)
        }

    @Test
    fun `a host that is not carried is refused without a second refresh when none is worthwhile`() =
        runBlocking {
            codec.refreshDue = true
            val refused =
                runCatching { admit("unknown.example.org", exchange = answering(listAnswer("zvote.zfnd.org"))) }
                    .exceptionOrNull()
            assertTrue(refused is OhttpUnsupportedHostException)
            assertEquals(1, requests.size)
        }

    @Test
    fun `a failed refresh keeps the list held and the carried host still passes`() =
        runBlocking {
            codec.refreshDue = true
            admit("zvote.zfnd.org") { throw OhttpException("relay unreachable") }
            assertEquals(1L, codec.failedRefreshes.get())
            assertTrue("zvote.zfnd.org" in codec.carriedHosts)
            assertFalse("a failed refresh is not running any more", codec.thirdPartyIsRefreshing(false))
        }

    @Test
    fun `only https and port 443 are admitted for a host the list carries`() =
        runBlocking {
            val refusedForms = listOf<Pair<String?, Int>>("http" to -1, null to -1, "https" to 8443, "https" to 80)
            for ((scheme, port) in refusedForms) {
                val refused = runCatching { admit("zvote.zfnd.org", scheme, port, exchange = answering(listAnswer())) }
                assertTrue("$scheme:$port", refused.exceptionOrNull() is OhttpUnsupportedHostException)
            }
            admit("zvote.zfnd.org", "HTTPS", 443, exchange = answering(listAnswer()))
            assertTrue(requests.isEmpty())
        }

    @Test
    fun `a host waits for a refresh another caller runs, and passes when it brings the host`() =
        runBlocking {
            // Another caller's refresh is running.
            codec.refreshDue = true
            val other = checkNotNull(codec.thirdPartyBeginRefresh(false))
            val admitted = async { admit("new.example.org", exchange = answering(listAnswer())) }
            delay(400)
            assertTrue("it is waiting", admitted.isActive)

            other.finish(200, "new.example.org".toByteArray())
            withTimeout(5_000) { admitted.await() }
            assertTrue("it began no refresh of its own", requests.isEmpty())
        }

    @Test
    fun `the wait for a running refresh is bounded`() =
        runBlocking {
            codec.refreshDue = true
            checkNotNull(codec.thirdPartyBeginRefresh(false)) // never ends
            val refused =
                withTimeout(5_000) {
                    runCatching { admit("new.example.org", wait = 400, exchange = answering(listAnswer())) }
                }
            assertTrue(refused.exceptionOrNull() is OhttpUnsupportedHostException)
        }

    @Test
    fun `a cancelled caller stops waiting and starts no refresh`() =
        runBlocking {
            codec.refreshDue = true
            val running = checkNotNull(codec.thirdPartyBeginRefresh(false))
            val job = launch { runCatching { admit("new.example.org", exchange = answering(listAnswer())) } }
            delay(300)
            job.cancelAndJoin()
            assertTrue(job.isCancelled)
            assertEquals("only the other caller's refresh began", 1L, codec.beganRefreshes.get())
            running.close()
        }

    @Test
    fun `a refresh cancelled mid-exchange ends as failed so the next one is not blocked`() =
        runBlocking {
            codec.refreshDue = true
            val gate = CompletableDeferred<Unit>()
            val job =
                launch {
                    OhttpThirdPartyHosts.refresh(codec, false) {
                        gate.await()
                        listAnswer()
                    }
                }
            yield()
            delay(100)
            assertTrue(codec.thirdPartyIsRefreshing(false))
            job.cancelAndJoin()
            assertFalse(codec.thirdPartyIsRefreshing(false))
            assertEquals(1L, codec.failedRefreshes.get())
        }

    @Test
    fun `an already cancelled caller begins no refresh`() =
        runBlocking {
            codec.refreshDue = true
            val job =
                launch(start = kotlinx.coroutines.CoroutineStart.LAZY) {
                    OhttpThirdPartyHosts.refresh(codec, false, answering(listAnswer()))
                }
            job.cancel()
            job.join()
            assertEquals(0L, codec.beganRefreshes.get())
        }

    @Test
    fun `refresh answers null when none is due and the outcome when one ran`() =
        runBlocking {
            assertNull(OhttpThirdPartyHosts.refresh(codec, false, answering(listAnswer())))
            codec.refreshDue = true
            assertEquals(
                OhttpHostListRefreshOutcome.UPDATED,
                OhttpThirdPartyHosts.refresh(codec, false, answering(listAnswer("a.example.org"))),
            )
            codec.refreshDue = true
            assertEquals(
                OhttpHostListRefreshOutcome.KEPT,
                OhttpThirdPartyHosts.refresh(
                    codec,
                    false,
                    answering(OhttpCodecResponse(500, emptyList(), emptyList(), ByteArray(0))),
                ),
            )
        }

    @Test
    fun `only a short 403 body is reported to the list`() {
        val unknown = "unknown authority".toByteArray()
        OhttpThirdPartyHosts.noteAnswer(codec, false, "zvote.zfnd.org", 403, unknown)
        OhttpThirdPartyHosts.noteAnswer(codec, false, "zvote.zfnd.org", 404, unknown)
        OhttpThirdPartyHosts.noteAnswer(
            codec,
            false,
            "zvote.zfnd.org",
            403,
            ByteArray(OhttpThirdPartyHosts.UNKNOWN_AUTHORITY_MAX_BYTES + 1)
        )
        assertEquals(listOf(Triple("zvote.zfnd.org", 403, "unknown authority")), codec.noted)
    }

    @Test
    fun `a streamed 403 is reported when it ends within the limit, and not when it is longer or never ends`() {
        val watch = OhttpThirdPartyHosts.UnknownAuthorityWatch(codec, false, "zvote.zfnd.org")
        watch.onData("unknown ".toByteArray())
        watch.onData("authority".toByteArray())
        watch.onEnd()
        assertEquals(listOf(Triple("zvote.zfnd.org", 403, "unknown authority")), codec.noted)

        val long = OhttpThirdPartyHosts.UnknownAuthorityWatch(codec, false, "zvote.zfnd.org")
        repeat(3) { long.onData(ByteArray(OhttpThirdPartyHosts.UNKNOWN_AUTHORITY_MAX_BYTES / 2 + 1)) }
        long.onEnd()
        val unfinished = OhttpThirdPartyHosts.UnknownAuthorityWatch(codec, false, "zvote.zfnd.org")
        unfinished.onData("unknown authority".toByteArray())
        assertEquals("nothing more was reported", 1, codec.noted.size)
    }
}
