package cash.z.ecc.android.sdk.internal

import cash.z.ecc.android.sdk.internal.model.JniAccountSpendAuthority
import cash.z.ecc.android.sdk.internal.model.JniWalletSummary
import cash.z.ecc.android.sdk.internal.model.ProposalUnsafe
import cash.z.ecc.android.sdk.model.Account
import cash.z.ecc.android.sdk.model.AccountSpendAuthority
import cash.z.ecc.android.sdk.model.AccountUuid
import cash.z.ecc.android.sdk.model.MutableSpendAuthorityProvider
import cash.z.ecc.android.sdk.model.Proposal
import cash.z.ecc.android.sdk.model.SpendAuthority
import cash.z.ecc.android.sdk.model.SpendAuthorityProvider
import cash.z.ecc.android.sdk.model.TransactionPool
import cash.z.ecc.android.sdk.model.UnifiedSpendingKey
import kotlinx.coroutines.test.runTest
import org.junit.Test
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class SpendAuthorityProviderTest {
    @Test
    fun both_creation_paths_capture_fresh_authority_even_with_an_explicit_key() =
        runTest {
            val calls = mutableListOf<Array<JniAccountSpendAuthority>>()
            val raw =
                object : Backend by mock(Backend::class.java) {
                    override suspend fun createProposedTransactions(
                        proposal: ProposalUnsafe,
                        unifiedSpendingKey: ByteArray,
                        discardOvk: Boolean,
                        sizeBound: LongArray?,
                        authority: Array<JniAccountSpendAuthority>
                    ): List<ByteArray> {
                        calls += authority
                        return emptyList()
                    }

                    override suspend fun createPcztFromProposal(
                        accountUuid: ByteArray,
                        proposal: ProposalUnsafe,
                        sizeBound: LongArray?,
                        authority: Array<JniAccountSpendAuthority>
                    ): ByteArray {
                        calls += authority
                        return byteArrayOf()
                    }
                }
            val uuid = AccountUuid.new(ByteArray(16) { 1 })
            val account = mock(Account::class.java).also { `when`(it.accountUuid).thenReturn(uuid) }
            val usk = mock(UnifiedSpendingKey::class.java).also { `when`(it.copyBytes()).thenAnswer { byteArrayOf(1) } }
            val proposal = Proposal(mock(ProposalUnsafe::class.java))
            val provider =
                MutableSpendAuthorityProvider(
                    SpendAuthority(mapOf(uuid to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))
                )
            val backend = TypesafeBackendImpl(raw, provider)
            backend.createProposedTransactions(proposal, usk)
            backend.createPcztFromProposal(account, proposal)
            provider.update(SpendAuthority.NONE)
            backend.createProposedTransactions(proposal, usk)
            backend.createPcztFromProposal(account, proposal)
            assertEquals(4, calls.size)
            calls.take(2).forEach { assertContentEquals(intArrayOf(3), it.single().pools) }
            calls.drop(2).forEach { assertTrue(it.isEmpty()) }
        }

    @Test
    fun each_summary_captures_one_current_non_secret_snapshot() =
        runTest {
            val calls = mutableListOf<Array<JniAccountSpendAuthority>>()
            val raw =
                object : Backend by mock(Backend::class.java) {
                    override suspend fun getWalletSummary(
                        authority: Array<JniAccountSpendAuthority>
                    ): JniWalletSummary? {
                        calls += authority
                        return null
                    }
                }
            val current = MutableSpendAuthorityProvider()
            var snapshots = 0
            val backend =
                TypesafeBackendImpl(
                    raw,
                    SpendAuthorityProvider {
                        snapshots++
                        current.snapshot()
                    }
                )
            backend.getWalletSummary()
            val account = AccountUuid.new(ByteArray(16) { 1 })
            current.update(
                SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.IRONWOOD))))
            )
            backend.getWalletSummary()
            current.update(SpendAuthority.NONE)
            backend.getWalletSummary()

            assertEquals(3, snapshots)
            assertEquals(3, calls.size)
            assertTrue(calls[0].isEmpty())
            assertContentEquals(account.value, calls[1].single().accountUuid)
            assertContentEquals(intArrayOf(4), calls[1].single().pools)
            assertTrue(calls[2].isEmpty())
        }
}
