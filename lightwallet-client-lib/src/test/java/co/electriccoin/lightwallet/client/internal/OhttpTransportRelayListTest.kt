package co.electriccoin.lightwallet.client.internal

import co.electriccoin.lightwallet.client.OhttpCodecRequest
import co.electriccoin.lightwallet.client.OhttpException
import co.electriccoin.lightwallet.client.OhttpInternalException
import co.electriccoin.lightwallet.client.OhttpRelayChoice
import co.electriccoin.lightwallet.client.OhttpRequestTooLargeException
import co.electriccoin.lightwallet.client.OhttpResponseTooLargeException
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.IOException
import java.net.ConnectException
import java.net.SocketException
import java.net.SocketTimeoutException
import kotlin.test.assertFailsWith

/**
 * The transport with a relay list: the relay of every post is the codec's choice, the stable first relay is
 * the key source (then the others), outcomes are reported, and a request moves to another relay only when
 * nothing of it was sent.
 */
class OhttpTransportRelayListTest {
    @get:Rule
    val exampleGateways = ExampleGatewaysRule()

    // Relay names of this test class alone: the relay pauses are process-wide.
    private val relayA = "https://relay-list-a.example/relay"
    private val relayB = "https://relay-list-b.example/relay"
    private val relayC = "https://relay-list-c.example/relay"

    private val sender = RecordingSender()
    private val codec = FakeOhttpCodec().apply { relayList = listOf(relayA, relayB, relayC) }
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
        relayUrl: String = relayA,
        initialKey: ByteArray? = FakeOhttpCodec.KEY,
    ) = OhttpTransport(
        relayUrl = relayUrl,
        gatewayHost = "ohttp-gateway-testnet.example",
        codec = codec,
        sender = sender,
        initialKey = initialKey,
    )

    private fun posted(): List<String> = sender.postCalls.map { it.first }

    /** A refused connection as a sender reports it that knows nothing of the request left the device. */
    private fun notSent() = ConnectException("Connection refused").also(RequestNotSent::mark)

    @Test
    fun `the default table of statuses that fail over is the native core's`() {
        // `relay_status_fails_over` of the native core is authoritative; the interface default mirrors it.
        val default = object : co.electriccoin.lightwallet.client.OhttpCodec by FakeOhttpCodec() {}
        val failingOver = (100..599).filter { default.relayStatusFailsOver(it) }

        assertEquals((300..399) + listOf(401, 403, 404, 405, 407, 421, 429) + (500..599), failingOver)
        listOf(200, 400, 409, 413, 415, 422).forEach { assertTrue("$it", !default.relayStatusFailsOver(it)) }
        // `relay_status_answered` of the native core, likewise mirrored.
        assertEquals(listOf(400, 409, 413, 415, 422, 426), (100..599).filter { default.relayStatusAnswered(it) })
    }

    @Test
    fun `every post goes to the relay the codec chooses for it and its success is reported`() {
        codec.choices += listOf(relayB, relayC)
        repeat(2) { sender.queuePost { "answer".toByteArray() } }
        val transport = transport()

        runBlocking {
            transport.roundTrip(request, 10_000)
            transport.roundTrip(request, 10_000)
        }

        assertEquals(listOf(relayB, relayC), posted())
        assertEquals(2, codec.chooseCalls)
        assertEquals(listOf(relayB, relayC), codec.relaySuccesses.map { it.first })
        assertTrue(codec.relaySuccesses.all { it.second >= 0 })
        assertTrue(codec.relayFailures.isEmpty())
    }

    @Test
    fun `a relay that fails over is reported and the request is not sent again`() {
        codec.choices += relayB
        val unavailable = OhttpException("Relay/gateway returned HTTP 503", 503)
        sender.queuePost { throw unavailable }

        val thrown = assertFailsWith<OhttpException> { runBlocking { transport().roundTrip(request, 10_000) } }

        assertSame(unavailable, thrown)
        assertEquals(listOf(relayB), posted())
        assertEquals(listOf(relayB), codec.relayFailures.map { it.first })
        assertTrue(codec.liveOpeners.isEmpty())
    }

    @Test
    fun `an outer status that is the request's is not the relay's failure`() {
        codec.choices += listOf(relayB, relayB)
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 409", 409) }
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 400", 400) }
        val transport = transport()

        runBlocking {
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
        }

        assertEquals(listOf(relayB, relayB), posted())
        assertTrue(codec.relayFailures.isEmpty())
        // Both are refusals about the request itself: reported as answered, and never sent again.
        assertEquals(listOf(relayB, relayB), codec.relayAnswered)
        assertTrue(codec.relaySuccesses.isEmpty())
    }

    @Test
    fun `every report carries the probe of its request's own choice, unchanged`() {
        // Raw bits with the top bit set, as the native core may hand out: they must come back exactly.
        val probeB = 0xF000_0000_0000_0001uL
        val probeC = 7uL
        codec.probes[relayB] = probeB
        codec.probes[relayC] = probeC
        codec.choices += listOf(relayB, relayC, relayB)
        sender.queuePost { "answer".toByteArray() }
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 503", 503) }
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 409", 409) }
        val transport = transport()

        runBlocking {
            transport.roundTrip(request, 10_000)
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
        }

        assertEquals(listOf(probeB), codec.successProbes)
        assertEquals(listOf(probeC), codec.failureProbes)
        assertEquals(listOf(probeB), codec.answeredProbes)
    }

    @Test
    fun `a choice that is no probe reports none, and a move reports the probe of the move's own choice`() {
        val moveProbe = 42uL
        codec.probes[relayC] = moveProbe
        codec.choices += listOf(relayB, relayC)
        sender.queuePost { throw notSent() }
        sender.queuePost { "answer".toByteArray() }

        runBlocking { transport().roundTrip(request, 10_000) }

        assertEquals(listOf(relayB, relayC), posted())
        assertEquals(listOf(OhttpRelayChoice.NO_PROBE), codec.failureProbes)
        assertEquals(listOf(moveProbe), codec.successProbes)
        // The move is one more choice of the core, with the relay that could not take the post ineligible.
        assertEquals(setOf(relayB), codec.ineligibleSeen.last())
    }

    @Test
    fun `a status that fails over is a failure, not an answered refusal`() {
        codec.choices += listOf(relayB, relayC)
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 502", 502) }
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 404", 404) }
        val transport = transport()

        runBlocking {
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
        }

        assertEquals(listOf(relayB, relayC), posted())
        assertTrue(codec.relayAnswered.isEmpty())
        assertEquals(listOf(relayB, relayC), codec.relayFailures.map { it.first })
    }

    @Test
    fun `a 400 through another relay drops the key and is never sent again`() {
        codec.choices += relayC
        sender.queuePost { throw OhttpException("Relay/gateway returned HTTP 400", 400) }
        sender.queueGet { "envelope".toByteArray() }
        sender.queuePost { "answer".toByteArray() }
        val transport = transport()

        assertFailsWith<OhttpException> { runBlocking { transport.roundTrip(request, 10_000) } }
        assertEquals(listOf(relayC), posted())

        runBlocking { transport.roundTrip(request, 10_000) }

        // The key is fetched afresh through the stable relay.
        assertEquals(listOf("https://relay-list-a.example/ohttp-configs/signed"), sender.getCalls.map { it.first })
    }

    @Test
    fun `a request whose connection failed moves once to another relay, sealed afresh`() {
        codec.choices += listOf(relayB, relayC)
        sender.queuePost { throw notSent() }
        sender.queuePost { "answer".toByteArray() }

        val response = runBlocking { transport().roundTrip(request, 10_000) }

        assertSame(codec.answer, response)
        assertEquals("the core's choice for the move", listOf(relayB, relayC), posted())
        assertEquals(2, codec.sealedBodies.size)
        assertNotEquals(String(codec.sealedBodies[0]), String(codec.sealedBodies[1]))
        assertEquals(listOf(relayB), codec.relayFailures.map { it.first })
        assertEquals(listOf(relayC), codec.relaySuccesses.map { it.first })
        assertTrue(codec.liveOpeners.isEmpty())
    }

    @Test
    fun `a move passes over the paused relays and the one that could not take the post`() {
        val first = "https://relay-list-wrap-1.example/relay"
        val second = "https://relay-list-wrap-2.example/relay"
        val third = "https://relay-list-wrap-3.example/relay"
        codec.relayList = listOf(first, second, third)
        RelayBackoff.note(first, retryAfterSeconds = 30)
        codec.choices += third
        sender.queuePost { throw notSent() }
        sender.queuePost { "answer".toByteArray() }

        runBlocking { transport(relayUrl = first).roundTrip(request, 10_000) }

        // The first is paused and the third could not take it: the second does.
        assertEquals(listOf(third, second), posted())
        assertEquals(setOf(first, third), codec.ineligibleSeen.last())
    }

    @Test
    fun `held B, healthy C - the move goes to C`() {
        codec.held += relayB
        codec.choices += relayA
        sender.queuePost { throw notSent() }
        sender.queuePost { "answer".toByteArray() }

        runBlocking { transport().roundTrip(request, 10_000) }

        // B comes next in list order, but the core holds it out while C is healthy: the move follows the core.
        assertEquals(listOf(relayA, relayC), posted())
    }

    @Test
    fun `a relay outside the list fails closed with nothing sent`() {
        codec.foreignChoice = "https://relay-not-of-the-list.example/relay"

        val thrown = assertFailsWith<OhttpException> { runBlocking { transport().roundTrip(request, 10_000) } }

        assertEquals(null, thrown.httpStatus)
        assertTrue(sender.postCalls.isEmpty())
        assertEquals("the sealing is freed", 1, codec.freed.size)
        assertTrue(codec.liveOpeners.isEmpty())
    }

    @Test
    fun `an unmarked connection failure is not moved and not sent again`() {
        codec.choices += relayB
        // Any sender may throw this class; without the sender's mark it proves nothing about what was sent.
        val unmarked = ConnectException("Connection refused")
        sender.queuePost { throw unmarked }
        sender.queuePost { "must never be posted".toByteArray() }

        val thrown = assertFailsWith<ConnectException> { runBlocking { transport().roundTrip(request, 10_000) } }

        assertSame(unmarked, thrown)
        assertEquals(listOf(relayB), posted())
        assertEquals(1, codec.sealedBodies.size)
        assertEquals(listOf(relayB), codec.relayFailures.map { it.first })
    }

    @Test
    fun `a request moves at most once`() {
        codec.choices += listOf(relayB, relayC)
        sender.queuePost { throw notSent() }
        val second = notSent()
        sender.queuePost { throw second }

        val thrown = assertFailsWith<ConnectException> { runBlocking { transport().roundTrip(request, 10_000) } }

        assertSame(second, thrown)
        assertEquals(listOf(relayB, relayC), posted())
        assertTrue(codec.liveOpeners.isEmpty())
    }

    @Test
    fun `any failure the sender marks as before sending moves the request`() {
        codec.choices += relayC
        sender.queuePost { throw IOException("handshake failed").also(RequestNotSent::mark) }
        sender.queuePost { "answer".toByteArray() }

        runBlocking { transport().roundTrip(request, 10_000) }

        assertEquals(listOf(relayC, relayA), posted())
    }

    @Test
    fun `a failure once the request may have been sent is never sent again`() {
        codec.choices += relayB
        val reset = SocketException("Connection reset")
        sender.queuePost { throw reset }

        val thrown = assertFailsWith<SocketException> { runBlocking { transport().roundTrip(request, 10_000) } }

        assertSame(reset, thrown)
        assertEquals(listOf(relayB), posted())
        assertEquals(listOf(relayB), codec.relayFailures.map { it.first })
    }

    @Test
    fun `a paused relay hands its post to the next one without posting to it`() {
        val paused = "https://relay-list-paused.example/relay"
        val other = "https://relay-list-other.example/relay"
        codec.relayList = listOf(paused, other)
        RelayBackoff.note(paused, retryAfterSeconds = 30)
        codec.choices += paused
        sender.queuePost { "answer".toByteArray() }

        runBlocking { transport(relayUrl = paused).roundTrip(request, 10_000) }

        assertEquals(listOf(other), posted())
        // The relay this transport paused is not eligible: the choice passes over it, so it spends no probe
        // and no sealing is wasted on it.
        assertEquals(listOf(setOf(paused)), codec.ineligibleSeen)
        assertEquals(1, codec.sealedBodies.size)
        assertTrue(codec.freed.isEmpty())
        assertTrue(codec.liveOpeners.isEmpty())
        assertEquals(1, codec.chooseCalls)
    }

    @Test
    fun `a relay paused over Tor only is not eligible for a Tor post`() {
        val torPaused = "https://relay-list-tor-paused.example/relay"
        val other = "https://relay-list-tor-other.example/relay"
        codec.relayList = listOf(torPaused, other)
        // A pause over Tor is kept apart, and the native selector does not see it.
        RelayBackoff.note("tor $torPaused", retryAfterSeconds = 30)
        codec.choices += torPaused
        val tor =
            object : co.electriccoin.lightwallet.client.OhttpSender by sender {
                override val viaTor = true
            }
        sender.queuePost { "answer".toByteArray() }

        runBlocking {
            OhttpTransport(torPaused, "ohttp-gateway-testnet.example", codec, tor, initialKey = FakeOhttpCodec.KEY)
                .roundTrip(request, 10_000)
        }

        assertEquals(listOf(setOf(torPaused)), codec.ineligibleSeen)
        assertEquals(listOf(other), posted())
    }

    @Test
    fun `when no relay can take the request now it fails locally with nothing sent`() {
        codec.noRelayCanTakeIt = true

        val thrown = assertFailsWith<OhttpException> { runBlocking { transport().roundTrip(request, 10_000) } }

        assertEquals(null, thrown.httpStatus)
        assertTrue(sender.postCalls.isEmpty())
        assertEquals("the sealing is freed", 1, codec.freed.size)
        assertTrue(codec.liveOpeners.isEmpty())
        assertTrue(codec.relayFailures.isEmpty())
    }

    @Test
    fun `a call whose time runs out while sealing frees the opener and draws no relay`() {
        val slow =
            object : co.electriccoin.lightwallet.client.OhttpCodec by codec {
                override fun encapsulate(
                    key: ByteArray,
                    request: OhttpCodecRequest,
                ) = codec.encapsulate(key, request).also { Thread.sleep(300) }
            }
        val transport =
            OhttpTransport(relayA, "ohttp-gateway-testnet.example", slow, sender, initialKey = FakeOhttpCodec.KEY)

        assertFailsWith<SocketTimeoutException> { runBlocking { transport.roundTrip(request, 100) } }

        assertEquals(1, codec.sealedBodies.size)
        assertEquals("the sealing is freed", 1, codec.freed.size)
        assertTrue(codec.liveOpeners.isEmpty())
        assertEquals(0, codec.chooseCalls)
        assertTrue(sender.postCalls.isEmpty())
    }

    @Test
    fun `no relay is chosen for a request that cannot be sent`() {
        // A choice may make its request the probe of a relay whose hold ended: only a request that will be
        // posted draws one.
        val tooLarge = OhttpRequestTooLargeException("over the cap")
        val failing =
            object : co.electriccoin.lightwallet.client.OhttpCodec by codec {
                override fun encapsulate(
                    key: ByteArray,
                    request: OhttpCodecRequest,
                ) = throw tooLarge
            }
        val transport =
            OhttpTransport(relayA, "ohttp-gateway-testnet.example", failing, sender, initialKey = FakeOhttpCodec.KEY)

        assertSame(tooLarge, assertFailsWith<Exception> { runBlocking { transport.roundTrip(request, 10_000) } })
        assertFailsWith<SocketTimeoutException> { runBlocking { transport().roundTrip(request, 0) } }

        assertEquals(0, codec.chooseCalls)
        assertTrue(sender.postCalls.isEmpty())
    }

    @Test
    fun `with every relay paused the pause is thrown and nothing is posted`() {
        val first = "https://relay-list-all-paused-1.example/relay"
        val second = "https://relay-list-all-paused-2.example/relay"
        codec.relayList = listOf(first, second)
        RelayBackoff.note(first, retryAfterSeconds = 30)
        RelayBackoff.note(second, retryAfterSeconds = 30)

        val thrown =
            assertFailsWith<OhttpException> {
                runBlocking { transport(relayUrl = first).roundTrip(request, 10_000) }
            }

        assertEquals(429, thrown.httpStatus)
        assertTrue(sender.postCalls.isEmpty())
    }

    @Test
    fun `a 429 pauses the relay that answered it, not the stable one`() {
        val limited = "https://relay-list-429-b.example/relay"
        val stable = "https://relay-list-429-a.example/relay"
        codec.relayList = listOf(stable, limited)
        codec.choices += listOf(limited, limited)
        sender.queuePost { throw OhttpException("rate limited", 429, retryAfterSeconds = 30) }
        sender.queuePost { "answer".toByteArray() }
        val transport = transport(relayUrl = stable)

        runBlocking {
            assertFailsWith<OhttpException> { transport.roundTrip(request, 10_000) }
            // The next post drew the paused relay again: it goes to the stable one.
            transport.roundTrip(request, 10_000)
        }

        assertEquals(listOf(limited, stable), posted())
        assertEquals(listOf(limited), codec.relayFailures.map { it.first })
        RelayBackoff.check(stable)
    }

    @Test
    fun `a timeout under the caller's own short deadline is not the relay's failure`() {
        codec.choices += listOf(relayB, relayB)
        sender.queuePost { throw SocketTimeoutException("timeout") }
        sender.queuePost { throw SocketTimeoutException("timeout") }
        val transport = transport()

        runBlocking {
            assertFailsWith<SocketTimeoutException> { transport.roundTrip(request, 2_000) }
            assertTrue(codec.relayFailures.isEmpty())
            assertFailsWith<SocketTimeoutException> { transport.roundTrip(request, 10_000) }
        }

        assertEquals(listOf(relayB), codec.relayFailures.map { it.first })
    }

    @Test
    fun `an answer over the size cap is not the relay's failure, one that does not open is`() {
        codec.choices += listOf(relayB, relayC)
        sender.queuePost { throw OhttpResponseTooLargeException("Response exceeded the limit") }
        val tampered = OhttpInternalException("chunk does not open")
        sender.queuePostStream { ByteArrayInputStream(FakeOhttpCodec.streamed(FakeOhttpCodec.tamperedRecord())) }
        val transport = transport()

        runBlocking {
            assertFailsWith<OhttpResponseTooLargeException> { transport.roundTrip(request, 10_000) }
            val thrown = assertFailsWith<OhttpInternalException> { transport.stream(request, 10_000, RecordingSink()) }
            assertEquals(tampered.message, thrown.message)
        }

        assertEquals(listOf(relayC), codec.relayFailures.map { it.first })
    }

    @Test
    fun `a sender's size refusal while a streamed answer is read is not the relay's failure`() {
        codec.choices += relayB
        sender.queuePostStream {
            object : java.io.InputStream() {
                override fun read(): Int = throw OhttpResponseTooLargeException("Response exceeded the limit")
            }
        }

        assertFailsWith<OhttpResponseTooLargeException> {
            runBlocking { transport().stream(request, 10_000, RecordingSink()) }
        }

        assertEquals(listOf(relayB), posted())
        assertTrue(codec.relayFailures.isEmpty())
        assertTrue(codec.relaySuccesses.isEmpty())
    }

    @Test
    fun `the caller's deadline while a streamed answer is read is not the relay's failure`() {
        codec.choices += relayB
        sender.queuePostStream {
            object : java.io.InputStream() {
                override fun read(): Int = throw SocketTimeoutException("OHTTP exchange exceeded 90000 ms")
            }
        }

        assertFailsWith<SocketTimeoutException> {
            runBlocking { transport().stream(request, 90_000, RecordingSink()) }
        }

        assertEquals(listOf(relayB), posted())
        assertTrue(codec.relayFailures.isEmpty())
        assertTrue(codec.relaySuccesses.isEmpty())
    }

    @Test
    fun `a streamed answer cut short by the relay is still the relay's failure`() {
        codec.choices += relayB
        sender.queuePostStream {
            object : java.io.InputStream() {
                override fun read(): Int = throw SocketException("Connection reset")
            }
        }

        assertFailsWith<SocketException> {
            runBlocking { transport().stream(request, 90_000, RecordingSink()) }
        }

        assertEquals(listOf(relayB), codec.relayFailures.map { it.first })
    }

    @Test
    fun `a streamed answer is reported once it completed`() {
        codec.choices += relayB
        sender.queuePostStream {
            ByteArrayInputStream(
                FakeOhttpCodec.streamed(
                    FakeOhttpCodec.headRecord(200, emptyList()),
                    FakeOhttpCodec.dataRecord(byteArrayOf(1, 2)),
                    FakeOhttpCodec.finalRecord(),
                ),
            )
        }
        val sink = RecordingSink()

        runBlocking { transport().stream(request, 10_000, sink) }

        assertTrue(sink.ended)
        assertArrayEquals(byteArrayOf(1, 2), sink.data.toByteArray())
        assertEquals(listOf(relayB), posted())
        assertEquals(listOf(relayB), codec.relaySuccesses.map { it.first })
    }

    @Test
    fun `a streamed freshness refusal is a completed answer of its relay, and the retry is chosen afresh`() {
        codec.choices += listOf(relayB, relayC)
        sender.queuePostStream {
            ByteArrayInputStream(
                FakeOhttpCodec.streamed(
                    FakeOhttpCodec.headRecord(400, listOf("ohttp-freshness" to "rejected")),
                    FakeOhttpCodec.finalRecord(),
                ),
            )
        }
        sender.queuePostStream {
            ByteArrayInputStream(
                FakeOhttpCodec.streamed(FakeOhttpCodec.headRecord(200, emptyList()), FakeOhttpCodec.finalRecord()),
            )
        }
        val sink = RecordingSink()

        runBlocking { transport().stream(request, 10_000, sink) }

        assertEquals(200, sink.status)
        assertEquals(listOf(relayB, relayC), posted())
        assertEquals(listOf(relayB, relayC), codec.relaySuccesses.map { it.first })
        assertTrue(codec.relayFailures.isEmpty())
    }

    @Test
    fun `a sink that fails is not the relay's failure`() {
        codec.choices += relayB
        sender.queuePostStream {
            ByteArrayInputStream(
                FakeOhttpCodec.streamed(FakeOhttpCodec.headRecord(200, emptyList()), FakeOhttpCodec.finalRecord()),
            )
        }
        val sinkFailure = IOException("the caller's stream closed")

        val thrown =
            assertFailsWith<IOException> {
                runBlocking { transport().stream(request, 10_000, RecordingSink(failOnHead = sinkFailure)) }
            }

        assertSame(sinkFailure, thrown)
        assertTrue(codec.relayFailures.isEmpty())
        assertTrue(codec.relaySuccesses.isEmpty())
    }

    @Test
    fun `the key configuration comes through the stable relay first, then the others in list order`() {
        sender.queueGet { throw OhttpException("relay down") }
        sender.queueGet { throw OhttpException("Relay/gateway returned HTTP 503", 503) }
        sender.queueGet { "envelope".toByteArray() }

        val key = runBlocking { transport(initialKey = null).keyConfig() }

        assertArrayEquals(FakeOhttpCodec.KEY, key)
        assertEquals(
            listOf(
                "https://relay-list-a.example/ohttp-configs/signed",
                "https://relay-list-b.example/ohttp-configs/signed",
                "https://relay-list-c.example/ohttp-configs/signed",
            ),
            sender.getCalls.map { it.first },
        )
        assertEquals(listOf(relayA, relayB, relayC), codec.signedConfigUrls)
        assertTrue("a failed key fetch holds no relay out", codec.relayFailures.isEmpty())
        assertEquals("nothing is posted for a key fetch", 0, codec.chooseCalls)
    }

    @Test
    fun `the stable relay gets half the key fetch's time and the others share what is left`() {
        repeat(2) { sender.queueGet { throw OhttpException("relay down") } }
        sender.queueGet { "envelope".toByteArray() }

        runBlocking { transport(initialKey = null).keyConfig(timeoutMs = 12_000) }

        val (first, second, third) = sender.getCalls.map { it.third }
        assertTrue("half of 12 s: $first", first in 5_900..6_000)
        assertTrue("half of what is left: $second", second in 5_900..6_000)
        assertTrue("all of what is left: $third", third in 5_900..12_000)
    }

    @Test
    @Suppress("ThrowsCount")
    fun `when every relay fails the key fetch falls back to DNS, and its failure throws the stable relay's error`() {
        val withDns = FakeOhttpCodec(resolvers = arrayOf("https://doh-a.test/dns-query"))
        withDns.relayList = listOf(relayA, relayB)
        val stableDown = OhttpException("relay down")
        sender.queueGet { throw stableDown }
        sender.queueGet { throw OhttpException("other relay down") }
        sender.queueGet { throw OhttpException("resolver down") }
        val transport = OhttpTransport(relayA, "ohttp-gateway-testnet.example", withDns, sender)

        val thrown = assertFailsWith<OhttpException> { runBlocking { transport.keyConfig() } }

        assertSame(stableDown, thrown)
        assertEquals(3, sender.getCalls.size)
        assertEquals("https://doh-a.test/dns-query?name=testnet.ohttp-keys.example&type=TXT", sender.getCalls[2].first)
    }

    @Test
    fun `when every relay refuses the key fetch with a 429 it is thrown without DNS`() {
        val first = "https://relay-list-key-429-a.example/relay"
        val second = "https://relay-list-key-429-b.example/relay"
        val withDns = FakeOhttpCodec(resolvers = arrayOf("https://doh-a.test/dns-query"))
        withDns.relayList = listOf(first, second)
        val limited = OhttpException("rate limited", 429, retryAfterSeconds = 30)
        sender.queueGet { throw limited }
        sender.queueGet { throw OhttpException("rate limited", 429, retryAfterSeconds = 30) }
        val transport = OhttpTransport(first, "ohttp-gateway-testnet.example", withDns, sender)

        val thrown = assertFailsWith<OhttpException> { runBlocking { transport.keyConfig() } }

        assertSame(limited, thrown)
        assertEquals("no DNS query", 2, sender.getCalls.size)
    }

    @Test
    fun `a transport built for another relay than the list's first keeps to that relay`() {
        sender.queuePost { "answer".toByteArray() }

        runBlocking { transport(relayUrl = "https://relay-list-other.example/relay").roundTrip(request, 10_000) }

        assertEquals(listOf("https://relay-list-other.example/relay"), posted())
        assertEquals(0, codec.chooseCalls)
        assertTrue(codec.relaySuccesses.isEmpty())
    }

    @Test
    fun `with one relay nothing is chosen or reported`() {
        val single = FakeOhttpCodec()
        val refused = notSent()
        sender.queuePost { throw refused }
        val transport =
            OhttpTransport(
                checkNotNull(single.relayUrlFor("ohttp-gateway-testnet.example")),
                "ohttp-gateway-testnet.example",
                single,
                sender,
                initialKey = FakeOhttpCodec.KEY,
            )

        val thrown = assertFailsWith<ConnectException> { runBlocking { transport.roundTrip(request, 10_000) } }

        assertSame(refused, thrown)
        assertEquals("not moved: there is no other relay", 1, sender.postCalls.size)
        assertEquals(0, single.chooseCalls)
        assertTrue(single.relayFailures.isEmpty())
    }
}
