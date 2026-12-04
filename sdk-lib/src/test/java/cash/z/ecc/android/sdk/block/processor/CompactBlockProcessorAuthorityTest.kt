package cash.z.ecc.android.sdk.block.processor

import cash.z.ecc.android.sdk.internal.Backend
import cash.z.ecc.android.sdk.internal.SaplingParamFetcher
import cash.z.ecc.android.sdk.internal.TypesafeBackend
import cash.z.ecc.android.sdk.internal.TypesafeBackendImpl
import cash.z.ecc.android.sdk.internal.block.CompactBlockDownloader
import cash.z.ecc.android.sdk.internal.model.JniAccountSpendAuthority
import cash.z.ecc.android.sdk.internal.model.JniWalletSummary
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
import cash.z.ecc.android.sdk.model.SpendAuthorityProvider
import cash.z.ecc.android.sdk.model.TransactionPool
import cash.z.ecc.android.sdk.model.WalletBalance
import cash.z.ecc.android.sdk.model.Zatoshi
import cash.z.ecc.android.sdk.model.ZcashNetwork
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Test
import org.mockito.Mockito.mock
import kotlin.test.assertEquals
import kotlin.test.assertTrue

@OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)
class CompactBlockProcessorAuthorityTest {
    private val account = AccountUuid.new(ByteArray(16) { 1 })
    private val held = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))

    private class CustomProvider : SpendAuthorityProvider {
        private var current = SpendAuthority.NONE
        private val signals = MutableStateFlow(0)
        override val updates = signals.map { Unit }

        override fun snapshot(): SpendAuthority = synchronized(this) { current }

        fun update(authority: SpendAuthority) {
            synchronized(this) {
                current = authority
                signals.value += 1
            }
        }
    }

    @Test
    fun custom_provider_aba_cannot_substitute_query_authority() =
        runTest {
            val provider = CustomProvider()
            var queried: Array<JniAccountSpendAuthority> = emptyArray()
            val raw =
                object : Backend by mock(Backend::class.java) {
                    override suspend fun getWalletSummary(authority: Array<JniAccountSpendAuthority>): JniWalletSummary? {
                        queried = authority
                        return null
                    }
                }
            val typesafe = TypesafeBackendImpl(raw, provider)
            val processor =
                processor(provider) { captured ->
                    // A was captured by the publication gate; B exists only while the backend is called.
                    provider.update(held)
                    typesafe.getWalletSummary(captured)
                    provider.update(SpendAuthority.NONE)
                    summary(if (queried.isEmpty()) SpendAuthority.NONE else held)
                }
            processor.refreshWalletSummary()
            assertTrue(queried.isEmpty(), "the query must use captured A, not intermediate B")
            assertBalance(processor, 0, 100)
        }

    @Test
    fun stopped_wallet_observes_a_custom_providers_notifications() =
        runTest {
            val provider = CustomProvider()
            val processor = processor(provider) { summary(it) }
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
            observer.cancelAndJoin()
        }

    @Test
    fun stopped_wallet_observes_grant_and_revoke_and_stops_observing_on_close() =
        runTest {
            val provider = MutableSpendAuthorityProvider()
            val processor = processor(provider) { summary(it) }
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
                processor(provider) { captured ->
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
            val first = processor(a) { summary(it) }
            val second = processor(b) { summary(it) }
            val observers = listOf(first.observeAuthority(this), second.observeAuthority(this))
            runCurrent()
            a.update(SpendAuthority.NONE)
            runCurrent()
            assertBalance(first, 0, 100)
            assertBalance(second, 100, 0)
            observers.forEach { it.cancelAndJoin() }
        }

    private fun processor(
        provider: SpendAuthorityProvider,
        read: suspend (SpendAuthority) -> WalletSummary
    ): CompactBlockProcessor {
        val backend =
            object : TypesafeBackend by mock(TypesafeBackend::class.java) {
                override val network = ZcashNetwork.Testnet

                override suspend fun getWalletSummary(authority: SpendAuthority): WalletSummary = read(authority)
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
