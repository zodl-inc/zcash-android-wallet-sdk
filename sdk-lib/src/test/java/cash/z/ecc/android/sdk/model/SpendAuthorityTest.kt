package cash.z.ecc.android.sdk.model

import org.junit.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertSame
import kotlin.test.assertTrue

class SpendAuthorityTest {
    @Test
    fun missing_accounts_and_pools_grant_nothing() {
        val account = AccountUuid.new(ByteArray(16))
        val authority = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.IRONWOOD))))

        assertEquals(setOf(TransactionPool.IRONWOOD), authority.account(account)?.pools)
        assertNull(authority.account(AccountUuid.new(ByteArray(16) { 1 })))
        assertNull(SpendAuthority.NONE.account(account))
        assertTrue(AccountSpendAuthority(emptySet()).pools.isEmpty())
    }

    @Test
    fun caller_mutations_cannot_change_a_snapshot() {
        val bytes = ByteArray(16)
        val pools = mutableSetOf(TransactionPool.ORCHARD)
        val accounts = mutableMapOf(AccountUuid.new(bytes) to AccountSpendAuthority(pools))
        val authority = SpendAuthority(accounts)
        bytes.fill(1)
        pools.clear()
        accounts.clear()
        authority.accounts.keys
            .single()
            .value
            .fill(2)

        assertEquals(
            setOf(TransactionPool.ORCHARD),
            authority.account(AccountUuid.new(ByteArray(16)))?.pools
        )
    }

    @Test
    fun replacing_the_provider_does_not_change_a_captured_snapshot() {
        val provider = MutableSpendAuthorityProvider()
        val captured = provider.snapshot()
        val replacement =
            SpendAuthority(
                mapOf(AccountUuid.new(ByteArray(16)) to AccountSpendAuthority(setOf(TransactionPool.TRANSPARENT)))
            )
        provider.update(replacement)

        assertSame(SpendAuthority.NONE, captured)
        assertSame(replacement, provider.snapshot())
        assertTrue(captured.accounts.isEmpty())
    }
}
