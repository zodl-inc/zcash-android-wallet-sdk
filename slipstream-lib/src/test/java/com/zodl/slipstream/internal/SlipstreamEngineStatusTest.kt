package com.zodl.slipstream.internal

import cash.z.ecc.android.sdk.Synchronizer.Status
import cash.z.ecc.android.sdk.internal.Backend
import cash.z.ecc.android.sdk.internal.TypesafeBackendImpl
import cash.z.ecc.android.sdk.internal.model.JniAccountSpendAuthority
import cash.z.ecc.android.sdk.internal.model.JniWalletSummary
import cash.z.ecc.android.sdk.internal.model.ScanProgress
import cash.z.ecc.android.sdk.internal.model.WalletSummary
import cash.z.ecc.android.sdk.model.AccountSpendAuthority
import cash.z.ecc.android.sdk.model.AccountUuid
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.MutableSpendAuthorityProvider
import cash.z.ecc.android.sdk.model.SpendAuthority
import cash.z.ecc.android.sdk.model.SpendAuthorityProvider
import cash.z.ecc.android.sdk.model.TransactionPool
import cash.z.ecc.android.sdk.model.Zatoshi
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import com.zodl.slipstream.model.SlipstreamAccountBalance
import com.zodl.slipstream.model.SlipstreamEvent
import com.zodl.slipstream.model.SlipstreamPoolBalance
import com.zodl.slipstream.model.SlipstreamSnapshot
import com.zodl.slipstream.model.SlipstreamWalletSummary
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Test
import org.mockito.Mockito.mock
import java.util.concurrent.atomic.AtomicInteger
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * [SlipstreamEngine]'s status against a fake [EngineNative], driven by its own poll loop (a short
 * period): what the pure [nextStatus] cannot show - that the host's wish to run is recorded before the
 * native start, so a start that throws is reported, and that the previous tick's snapshot is the one
 * [serverReached] compares with.
 */
class SlipstreamEngineStatusTest {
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
    fun custom_provider_aba_cannot_substitute_preparation_seed_authority() =
        runBlocking {
            val account = AccountUuid.new(ByteArray(16) { 1 })
            val held = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))
            val provider = CustomProvider()
            val h = Harness(provider)
            h.native.fundedAccount = account
            var queried: Array<JniAccountSpendAuthority> = emptyArray()
            val raw =
                object : Backend by mock(Backend::class.java) {
                    override suspend fun getWalletSummary(authority: Array<JniAccountSpendAuthority>): JniWalletSummary? {
                        queried = authority
                        return null
                    }
                }
            val typesafe = TypesafeBackendImpl(raw, provider)
            try {
                h.engine.seedBalances { captured ->
                    provider.update(held)
                    typesafe.getWalletSummary(captured)
                    provider.update(SpendAuthority.NONE)
                    val summary = h.native.walletSummary(HANDLE, 0, 0, true, queried)!!
                    WalletSummary(
                        summary.toAccountBalances(isRecovering = false, tipFresh = true),
                        BlockHeight(100),
                        BlockHeight(100),
                        ScanProgress(1, 1),
                        null,
                        0u,
                        0u,
                        0u
                    )
                }
                assertTrue(queried.isEmpty(), "the seed query must use captured A, not intermediate B")
                assertEquals(
                    Zatoshi(0),
                    h.engine.walletBalances.value!![account]!!
                        .orchard.available
                )
                assertEquals(
                    Zatoshi(100),
                    h.engine.walletBalances.value!![account]!!
                        .orchard.watchOnly
                )
            } finally {
                h.close()
            }
        }

    private class FakeNative : EngineNative {
        @Volatile
        var snapshot: SlipstreamSnapshot = snapshotOf(ENGINE_STATE_IDLE)

        @Volatile
        var startThrows = false

        val starts = AtomicInteger()

        @Volatile
        var lastAuthority: Array<JniAccountSpendAuthority> = emptyArray()
        var fundedAccount: AccountUuid? = null
        val summaryReads = AtomicInteger()

        override suspend fun ensureLoaded() = Unit

        override fun open(
            dbPath: String,
            serverHost: String,
            serverPort: Int,
            useTls: Boolean,
            networkId: Int,
            totalMemoryBytes: Long
        ): Long = HANDLE

        override fun start(
            handle: Long,
            ufvk: String?,
            birthdayHeight: Long,
            torDir: String?
        ): Boolean {
            starts.incrementAndGet()
            check(!startThrows) { "slipstream start failed" }
            return true
        }

        override fun stop(handle: Long): Boolean = true

        override fun stopForWalletChange(handle: Long): Boolean = true

        override fun snapshot(handle: Long): SlipstreamSnapshot = snapshot

        override fun drainEvents(handle: Long): Array<SlipstreamEvent> = emptyArray()

        override fun walletSummary(
            handle: Long,
            trustedConfirmations: Int,
            untrustedConfirmations: Int,
            allowZeroConfShielding: Boolean,
            authority: Array<JniAccountSpendAuthority>
        ): SlipstreamWalletSummary? {
            lastAuthority = authority
            summaryReads.incrementAndGet()
            val account = fundedAccount ?: return null
            val available = if (authority.any { it.accountUuid.contentEquals(account.value) && 3 in it.pools }) 100L else 0L
            val empty = SlipstreamPoolBalance(0, 0, 0, 0)
            return SlipstreamWalletSummary(
                arrayOf(
                    SlipstreamAccountBalance(
                        account.value,
                        empty,
                        empty.copy(spendableValue = available, watchOnlyValue = 100 - available),
                        empty,
                        0
                    )
                ),
                100,
                100,
                null,
                null,
                0,
                0,
                0
            )
        }

        override fun notifyTxChange(handle: Long): Boolean = true

        override fun free(handle: Long) = Unit
    }

    @Test
    fun stopped_wallet_observes_grants_and_revocations_without_polling_or_restart() =
        runBlocking {
            val provider = MutableSpendAuthorityProvider()
            val h = Harness(provider)
            val account = AccountUuid.new(ByteArray(16) { 1 })
            h.native.fundedAccount = account
            h.native.snapshot = snapshotOf(ENGINE_STATE_IDLE).copy(tipFresh = true)
            h.engine.open(0)
            h.engine.start(null, 0)
            h.engine.stop()
            h.engine.stopPolling()
            val observer = h.engine.observeAuthority(this) { h.engine.refreshBalances() }
            try {
                val held = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))
                provider.update(held)
                withTimeout(WAIT_MS) {
                    h.engine.walletBalances.first { it?.get(account)?.orchard?.available == Zatoshi(100) }
                }
                provider.update(SpendAuthority.NONE)
                withTimeout(WAIT_MS) {
                    h.engine.walletBalances.first { it?.get(account)?.orchard?.watchOnly == Zatoshi(100) }
                }
                assertEquals(1, h.native.starts.get())
                observer.cancelAndJoin()
                val reads = h.native.summaryReads.get()
                provider.update(held)
                assertEquals(reads, h.native.summaryReads.get())
            } finally {
                observer.cancelAndJoin()
                h.close()
            }
        }

    @Test
    fun suspended_prepare_seed_cannot_overwrite_new_revoked_native_summary() =
        runBlocking {
            val account = AccountUuid.new(ByteArray(16) { 1 })
            val provider =
                MutableSpendAuthorityProvider(
                    SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))
                )
            val h = Harness(provider)
            h.native.fundedAccount = account
            h.native.snapshot = snapshotOf(ENGINE_STATE_IDLE).copy(tipFresh = true)
            h.engine.open(0)
            val resume = CompletableDeferred<Unit>()
            val authorized = requireNotNull(h.engine.walletBalances.value)
            try {
                val seed =
                    launch(start = CoroutineStart.UNDISPATCHED) {
                        h.engine.seedBalances {
                            resume.await()
                            WalletSummary(authorized, BlockHeight(100), BlockHeight(100), ScanProgress(1, 1), null, 0u, 0u, 0u)
                        }
                    }
                provider.update(SpendAuthority.NONE)
                h.engine.refreshBalances()
                resume.complete(Unit)
                seed.join()
                assertEquals(
                    Zatoshi(0),
                    h.engine.walletBalances.value!![account]!!
                        .orchard.available
                )
                assertEquals(
                    Zatoshi(100),
                    h.engine.walletBalances.value!![account]!!
                        .orchard.watchOnly
                )
            } finally {
                h.close()
            }
        }

    @Test
    fun stopped_wallet_provider_updates_are_isolated() =
        runBlocking {
            val account = AccountUuid.new(ByteArray(16) { 1 })
            val held = SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.ORCHARD))))
            val a = MutableSpendAuthorityProvider(held)
            val b = MutableSpendAuthorityProvider(held)
            val first = Harness(a)
            val second = Harness(b)
            first.native.fundedAccount = account
            second.native.fundedAccount = account
            first.native.snapshot = snapshotOf(ENGINE_STATE_IDLE).copy(tipFresh = true)
            second.native.snapshot = snapshotOf(ENGINE_STATE_IDLE).copy(tipFresh = true)
            first.engine.open(0)
            second.engine.open(0)
            val observer = first.engine.observeAuthority(this) { first.engine.refreshBalances() }
            try {
                a.update(SpendAuthority.NONE)
                withTimeout(WAIT_MS) {
                    first.engine.walletBalances.first { it?.get(account)?.orchard?.watchOnly == Zatoshi(100) }
                }
                second.engine.refreshBalances()
                assertEquals(
                    Zatoshi(100),
                    second.engine.walletBalances.value!![account]!!
                        .orchard.available
                )
            } finally {
                observer.cancelAndJoin()
                first.close()
                second.close()
            }
        }

    private class Harness(
        authorityProvider: SpendAuthorityProvider = SpendAuthorityProvider { SpendAuthority.NONE }
    ) {
        val native = FakeNative()
        private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        val engine =
            SlipstreamEngine(
                dbPath = "wallet.db",
                endpoint = LightWalletEndpoint("relay.test", 443, true),
                networkId = 1,
                torDir = null,
                scope = scope,
                native = native,
                pollIntervalMs = POLL_MS,
                authorityProvider = authorityProvider
            )
        private val ticks = Channel<SlipstreamSnapshot>(Channel.UNLIMITED)

        init {
            engine.onTick = { ticks.send(it) }
        }

        suspend fun awaitStatus(expected: Status) = withTimeout(WAIT_MS) { engine.status.first { it == expected } }

        /** Waits for [count] ticks that start after this call (whatever was already recorded is dropped). */
        suspend fun awaitTicks(count: Int) {
            var drained = ticks.tryReceive()
            while (drained.isSuccess) drained = ticks.tryReceive()
            withTimeout(WAIT_MS) { repeat(count) { ticks.receive() } }
        }

        fun close() = engine.shutdown()
    }

    @Test
    fun poll_summaries_use_updated_authority_without_restarting_the_engine() =
        runBlocking {
            val provider = MutableSpendAuthorityProvider()
            val h = Harness(provider)
            try {
                h.engine.open(totalMemoryBytes = 0)
                h.engine.start(ufvk = null, birthday = 0)
                h.engine.startPolling()
                h.awaitTicks(2)
                assertTrue(h.native.lastAuthority.isEmpty())

                val account = AccountUuid.new(ByteArray(16) { 1 })
                provider.update(
                    SpendAuthority(mapOf(account to AccountSpendAuthority(setOf(TransactionPool.IRONWOOD))))
                )
                h.awaitTicks(2)
                assertContentEquals(
                    account.value,
                    h.native.lastAuthority
                        .single()
                        .accountUuid
                )
                assertContentEquals(
                    intArrayOf(4),
                    h.native.lastAuthority
                        .single()
                        .pools
                )

                provider.update(SpendAuthority.NONE)
                h.awaitTicks(2)
                assertTrue(h.native.lastAuthority.isEmpty())
                assertEquals(1, h.native.starts.get())
            } finally {
                h.close()
            }
        }

    /**
     * Regression (review 2026-10-23, M1): every stop-then-restart site of the synchronizer catches a failed
     * `start` and keeps polling. The idle engine the host wanted running must read DISCONNECTED, not keep
     * SYNCED for as long as the outage lasts; a later start that works recovers within a tick.
     */
    @Test
    fun a_failed_restart_is_disconnected_on_the_next_tick_and_a_later_start_recovers() =
        runBlocking {
            val h = Harness()
            try {
                h.engine.open(totalMemoryBytes = 0)
                assertEquals(Status.INITIALIZING, h.engine.status.value, "opened, not started")

                h.native.snapshot = snapshotOf(ENGINE_STATE_DONE)
                h.engine.start(ufvk = null, birthday = 0)
                h.engine.startPolling()
                h.awaitStatus(Status.SYNCED)

                // The host stops it (background): idle ticks say nothing about the network.
                h.engine.stop()
                h.native.snapshot = snapshotOf(ENGINE_STATE_IDLE)
                h.awaitTicks(3)
                assertEquals(Status.SYNCED, h.engine.status.value, "a host-stopped engine keeps its status")

                // The restart throws: the engine stays idle while the host wants it running.
                h.native.startThrows = true
                assertFailsWith<IllegalStateException> { h.engine.start(ufvk = null, birthday = 0) }
                assertFalse(h.engine.isRunning, "isRunning follows the native start, which failed")
                h.awaitStatus(Status.DISCONNECTED)

                // A start that works: Done on the next snapshot, SYNCED within a tick.
                h.native.startThrows = false
                h.native.snapshot = snapshotOf(ENGINE_STATE_DONE)
                h.engine.start(ufvk = null, birthday = 0)
                assertTrue(h.engine.isRunning)
                h.awaitStatus(Status.SYNCED)
                assertEquals(3, h.native.starts.get())
            } finally {
                h.close()
            }
        }

    /**
     * Review 2026-10-23, M4: a failed initial pass alternates attempts (state 1) and backoff idles under the
     * host's 20 s grace. The status stays DISCONNECTED across the attempts and comes back once a snapshot
     * shows the server answered (here: blocks fetched).
     */
    @Test
    fun a_retried_initial_pass_stays_disconnected_until_a_snapshot_shows_the_server_answered() =
        runBlocking {
            val h = Harness()
            try {
                h.engine.open(totalMemoryBytes = 0)
                h.native.snapshot = snapshotOf(ENGINE_STATE_SYNCING)
                h.engine.start(ufvk = null, birthday = 0)
                h.engine.startPolling()
                h.awaitStatus(Status.SYNCING)

                h.native.snapshot = snapshotOf(ENGINE_STATE_IDLE)
                h.awaitStatus(Status.DISCONNECTED)

                h.native.snapshot = snapshotOf(ENGINE_STATE_SYNCING)
                h.awaitTicks(3)
                assertEquals(Status.DISCONNECTED, h.engine.status.value, "an attempt that got no answer")

                h.native.snapshot = snapshotOf(ENGINE_STATE_SYNCING, fetched = 5)
                h.awaitStatus(Status.SYNCING)

                h.native.snapshot = snapshotOf(ENGINE_STATE_SYNCING, fetched = 5)
                h.awaitTicks(3)
                assertEquals(Status.SYNCING, h.engine.status.value, "a quiet tick of a healthy pass")
            } finally {
                h.close()
            }
        }

    private companion object {
        const val HANDLE = 7L
        const val POLL_MS = 20L
        const val WAIT_MS = 10_000L

        fun snapshotOf(
            state: Int,
            fetched: Long = 0
        ) = SlipstreamSnapshot(
            chainTip = 100,
            fetchedBlocks = fetched,
            scannedBlocks = 0,
            enhancedTxs = 0,
            currentRangeEnd = 0,
            state = state,
            passTotalBlocks = 0,
            spendableHint = false,
            rangesCompleted = 0,
            isRecovering = false,
            progressPermille = 0,
            stalledSeconds = 0,
            tipFresh = false,
            txSetVersion = 0
        )
    }
}
