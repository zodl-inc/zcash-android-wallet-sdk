package cash.z.ecc.android.sdk.block.processor

import cash.z.ecc.android.sdk.internal.SaplingParamFetcher
import cash.z.ecc.android.sdk.internal.TypesafeBackend
import cash.z.ecc.android.sdk.internal.block.CompactBlockDownloader
import cash.z.ecc.android.sdk.internal.model.ScanProgress
import cash.z.ecc.android.sdk.internal.model.WalletSummary
import cash.z.ecc.android.sdk.internal.repository.DerivedDataRepository
import cash.z.ecc.android.sdk.internal.transaction.OutboundTransactionManager
import cash.z.ecc.android.sdk.internal.transaction.PendingSubmitPlanStore
import cash.z.ecc.android.sdk.internal.transaction.SubmitPlanExecutor
import cash.z.ecc.android.sdk.model.AccountBalance
import cash.z.ecc.android.sdk.model.AccountSpendAuthority
import cash.z.ecc.android.sdk.model.AccountUuid
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.MutableSpendAuthorityProvider
import cash.z.ecc.android.sdk.model.SdkFlags
import cash.z.ecc.android.sdk.model.SpendAuthority
import cash.z.ecc.android.sdk.model.TransactionPool
import cash.z.ecc.android.sdk.model.WalletBalance
import cash.z.ecc.android.sdk.model.Zatoshi
import cash.z.ecc.android.sdk.model.ZcashNetwork
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Test
import org.mockito.Mockito.mock
import kotlin.test.assertEquals

@OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)
class CompactBlockProcessorAuthorityTest {
    private val account = AccountUuid.new(ByteArray(16) { 1 })
    private val held = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))

    @Test
    fun stopped_wallet_observes_grant_and_revoke_and_stops_observing_on_close() =
        runTest {
            val provider = MutableSpendAuthorityProvider()
            val processor = processor(provider) { summary(provider.snapshot()) }
            processor.stop()
            val observer = processor.observeAuthority(this)
            runCurrent()
            assertBalance(processor, 0, 100)
            provider.update(held)
            runCurrent()
            assertBalance(processor, 100, 0)
            provider.update(SpendAuthority.NONE)
            runCurrent()
            assertBalance(processor, 0, 100)
            assertEquals(CompactBlockProcessor.State.Stopped, processor.state.value)
            observer.cancelAndJoin()
            provider.update(held)
            runCurrent()
            assertBalance(processor, 0, 100)
        }

    @Test
    fun suspended_old_summary_cannot_overwrite_revoked_balances() =
        runTest {
            val provider = MutableSpendAuthorityProvider(held)
            val resume = CompletableDeferred<Unit>()
            var first = true
            val processor =
                processor(provider) {
                    val captured = provider.snapshot()
                    if (first) {
                        first = false
                        resume.await()
                    }
                    summary(captured)
                }
            val old = launch(start = CoroutineStart.UNDISPATCHED) { processor.refreshWalletSummary() }
            provider.update(SpendAuthority.NONE)
            processor.refreshWalletSummary()
            assertBalance(processor, 0, 100)
            resume.complete(Unit)
            old.join()
            assertBalance(processor, 0, 100)
        }

    @Test
    fun updating_another_wallet_provider_does_not_change_this_wallet() =
        runTest {
            val a = MutableSpendAuthorityProvider(held)
            val b = MutableSpendAuthorityProvider(held)
            val first = processor(a) { summary(a.snapshot()) }
            val second = processor(b) { summary(b.snapshot()) }
            val observers = listOf(first.observeAuthority(this), second.observeAuthority(this))
            runCurrent()
            a.update(SpendAuthority.NONE)
            runCurrent()
            assertBalance(first, 0, 100)
            assertBalance(second, 100, 0)
            observers.forEach { it.cancelAndJoin() }
        }

    private fun processor(
        provider: MutableSpendAuthorityProvider,
        read: suspend () -> WalletSummary
    ): CompactBlockProcessor {
        val backend =
            object : TypesafeBackend by mock(TypesafeBackend::class.java) {
                override val network = ZcashNetwork.Testnet

                override suspend fun getWalletSummary(): WalletSummary = read()
            }
        return CompactBlockProcessor(
            backend = backend,
            downloader = mock(CompactBlockDownloader::class.java),
            minimumHeight = ZcashNetwork.Testnet.saplingActivationHeight,
            repository = mock(DerivedDataRepository::class.java),
            txManager = mock(OutboundTransactionManager::class.java),
            sdkFlags = SdkFlags(isTorEnabled = false, isExchangeRateEnabled = false),
            saplingParamFetcher = mock(SaplingParamFetcher::class.java),
            pendingSubmitPlanStore = PendingSubmitPlanStore(),
            submitPlanExecutor = mock(SubmitPlanExecutor::class.java),
            authorityProvider = provider
        )
    }

    private fun summary(authority: SpendAuthority): WalletSummary {
        val available = if (authority.account(account) != null) 100L else 0L
        val empty = WalletBalance(Zatoshi(0), Zatoshi(0), Zatoshi(0))
        return WalletSummary(
            mapOf(
                account to
                    AccountBalance(
                        empty,
                        empty.copy(available = Zatoshi(available), watchOnly = Zatoshi(100 - available)),
                        empty,
                        Zatoshi(0)
                    )
            ),
            BlockHeight(100),
            BlockHeight(100),
            ScanProgress(1, 1),
            null,
            0u,
            0u,
            0u
        )
    }

    private fun assertBalance(processor: CompactBlockProcessor, available: Long, watchOnly: Long) {
        val balance = requireNotNull(processor.walletBalances.value)[account]!!.orchard
        assertEquals(Zatoshi(available), balance.available)
        assertEquals(Zatoshi(watchOnly), balance.watchOnly)
    }
}
