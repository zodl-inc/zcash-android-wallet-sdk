package cash.z.ecc.android.sdk.internal

import cash.z.ecc.android.sdk.model.AccountSpendAuthority
import cash.z.ecc.android.sdk.model.AccountUuid
import cash.z.ecc.android.sdk.model.MutableSpendAuthorityProvider
import cash.z.ecc.android.sdk.model.SpendAuthority
import cash.z.ecc.android.sdk.model.TransactionPool
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class AuthorityBalanceGateTest {
    private val account = AccountUuid.new(ByteArray(16) { 1 })
    private val held = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))

    @Test
    fun suspended_authorized_read_cannot_overwrite_new_revoked_publication() =
        runBlocking {
            val provider = MutableSpendAuthorityProvider(held)
            val gate = AuthorityBalanceGate(provider)
            val resume = CompletableDeferred<Unit>()
            var published = "none"
            val old =
                launch(start = CoroutineStart.UNDISPATCHED) {
                    val read = gate.capture()
                    resume.await()
                    assertFalse(gate.publish(read) { published = "authorized" })
                }
            provider.update(SpendAuthority.NONE)
            assertTrue(gate.publish(gate.capture()) { published = "watch-only" })
            resume.complete(Unit)
            old.join()
            assertEquals("watch-only", published)
        }

    @Test
    fun revoke_then_regrant_does_not_resurrect_an_old_generation() {
        val provider = MutableSpendAuthorityProvider(held)
        val gate = AuthorityBalanceGate(provider)
        val old = gate.capture()
        provider.update(SpendAuthority.NONE)
        provider.update(held)
        assertFalse(gate.publish(old) { error("obsolete generation") })
        assertTrue(gate.publish(gate.capture()) {})
    }

    @Test
    fun same_generation_reads_publish_in_read_order_not_resume_order() {
        val gate = AuthorityBalanceGate(MutableSpendAuthorityProvider(held))
        val old = gate.capture()
        val newer = gate.capture()
        assertTrue(gate.publish(newer) {})
        assertFalse(gate.publish(old) { error("older read") })
    }

    @Test
    fun observation_refreshes_without_a_scan_loop_and_cancels_cleanly() =
        runBlocking {
            val provider = MutableSpendAuthorityProvider()
            val gate = AuthorityBalanceGate(provider)
            val publications = Channel<Boolean>(Channel.UNLIMITED)
            val job =
                gate.observe(this) {
                    val read = gate.capture()
                    gate.publish(read) { publications.trySend(read.authority.account(account) != null) }
                }
            assertFalse(publications.receive())
            provider.update(held)
            assertTrue(publications.receive())
            provider.update(SpendAuthority.NONE)
            assertFalse(publications.receive())
            job.cancelAndJoin()
            provider.update(held)
            assertTrue(publications.tryReceive().isFailure)
        }

    @Test
    fun providers_and_wallet_read_sequences_are_isolated() {
        val first = MutableSpendAuthorityProvider(held)
        val second = MutableSpendAuthorityProvider(held)
        val a = AuthorityBalanceGate(first)
        val b = AuthorityBalanceGate(second)
        val bRead = b.capture()
        first.update(SpendAuthority.NONE)
        repeat(3) { assertTrue(a.publish(a.capture()) {}) }
        assertTrue(b.publish(bRead) {})
        assertEquals(held, second.snapshot())
    }
}
