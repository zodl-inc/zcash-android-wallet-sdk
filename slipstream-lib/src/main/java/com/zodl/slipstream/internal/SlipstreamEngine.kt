@file:Suppress("MaxLineLength", "LongParameterList", "TooManyFunctions")

package com.zodl.slipstream.internal

import cash.z.ecc.android.sdk.Synchronizer.Status
import cash.z.ecc.android.sdk.internal.AuthorityBalanceGate
import cash.z.ecc.android.sdk.internal.Twig
import cash.z.ecc.android.sdk.internal.model.ConfirmationsPolicy
import cash.z.ecc.android.sdk.internal.model.WalletSummary
import cash.z.ecc.android.sdk.internal.toBackendEncoding
import cash.z.ecc.android.sdk.model.AccountBalance
import cash.z.ecc.android.sdk.model.AccountUuid
import cash.z.ecc.android.sdk.model.BlockHeight
import cash.z.ecc.android.sdk.model.PercentDecimal
import cash.z.ecc.android.sdk.model.SpendAuthority
import cash.z.ecc.android.sdk.model.SpendAuthorityProvider
import co.electriccoin.lightwallet.client.model.LightWalletEndpoint
import com.zodl.slipstream.SlipstreamSyncException
import com.zodl.slipstream.model.SlipstreamSnapshot
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.time.Duration.Companion.milliseconds

/**
 * The Slipstream handle owner and 2 s poll loop (`KOTLIN_ROSETTA.md` section 2.2). Every native
 * call that takes the handle runs on [SlipstreamDispatchers.SLIPSTREAM_IO]; the tick order is
 * fixed: snapshot -> drainEvents -> stall watchdog -> walletSummary -> scalar flows -> state
 * dispatch -> the section 5.4 tx re-query rule.
 */
internal class SlipstreamEngine(
    private val dbPath: String,
    private val endpoint: LightWalletEndpoint,
    /** 1 = mainnet, 0 = testnet (`FFI_JNI_CONTRACT.md` section 3.2). */
    private val networkId: Int,
    /** Engine-owned Tor state directory - NEVER the SDK's own `TorClient` dir (DECISIONS.md D7). */
    private val torDir: String?,
    /** Engine-owned; cancelled via [shutdown], invoked from the synchronizer's `close()`. */
    private val scope: CoroutineScope,
    /** The native binding; a test supplies a fake (see [EngineNative]). */
    private val native: EngineNative = EngineNative.Jni,
    /** The poll period; `HOSTING.md` section 9's 2 s in production, shorter in tests. */
    private val pollIntervalMs: Long = POLL_INTERVAL_MS,
    private val authorityProvider: SpendAuthorityProvider = SpendAuthorityProvider { SpendAuthority.NONE }
) {
    private var handle: Long = 0L
    private var gate = PollGate.INITIAL
    private var errorGate = ErrorEpisodeGate.INITIAL
    private var pollJob: Job? = null
    private val balanceGate = AuthorityBalanceGate(authorityProvider)

    fun observeAuthority(scope: CoroutineScope, refresh: suspend () -> Unit) = balanceGate.observe(scope, refresh)

    suspend fun seedBalances(readSummary: suspend (SpendAuthority) -> WalletSummary?) {
        val read = balanceGate.capture()
        readSummary(read.authority)?.let { summary ->
            balanceGate.publish(read) { walletBalances.value = summary.accountBalances }
        }
    }

    /** Local balance refresh; does not start scanning, polling, or transaction resubmission. */
    suspend fun refreshBalances(): Boolean =
        withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
            if (handle == 0L) {
                false
            } else {
                refreshBalances(native.snapshot(handle))
                true
            }
        }

    /** Guards [pollJob] across [startPolling]/[stopPolling] (see [stopPolling]); never the engine itself. */
    private val pollLock = Any()
    private var lastStartBirthday: Long = 0L

    /**
     * True from a successful [start] until the next [stop] ([isRunning]). Written on
     * [SlipstreamDispatchers.SLIPSTREAM_IO] by [start]/[stop].
     */
    @Volatile
    private var running = false

    /**
     * True from the host's start request until [stop], whether or not the native start succeeded: what
     * [nextStatus] reads as "the host wants the engine running". Set BEFORE the native start, so a start
     * that throws (every stop-then-restart site in `SlipstreamSynchronizer` catches and logs it, and
     * keeps polling) leaves an idle engine the host wanted running, reported DISCONNECTED on the next
     * tick instead of keeping the last healthy status indefinitely. Written on
     * [SlipstreamDispatchers.SLIPSTREAM_IO] by [start]/[stop], read by [dispatchState] there too.
     */
    @Volatile
    private var hostWantsRunning = false

    /**
     * Consecutive ticks whose snapshot reported a stale tip; feeds [effectiveTipFresh]'s fail-open.
     * Counted in ticks rather than wall-clock time on purpose - it must measure how long the mask
     * has been applied to LIVE observations, and no tick means no observation to mask.
     */
    private var staleTipTicks = 0

    /**
     * Mirrors the iOS twin's `isRunning` member (`SlipstreamSynchronizer.swift`): true from a
     * successful [start] until the next [stop], including the internal retry [dispatchState] issues
     * on error-episode recovery. Lets a caller (`SlipstreamSynchronizer.onForeground`) tell an
     * already-running engine apart from a stopped one - `FFI_JNI_CONTRACT.md` section 3.5's `start`
     * unconditionally aborts any in-flight pass and reruns its bounded quiescence drain, so calling
     * it again on an engine that is already live churns useful work instead of resuming it.
     */
    val isRunning: Boolean
        get() = running

    /** R63: `state == 2` dispatch, once per error episode (`KOTLIN_ROSETTA.md` section 2.3). Wired in Phase 4, T10. */
    var onProcessorErrorHandler: ((Throwable?) -> Boolean)? = null

    /** R64: fires on the first `state ∈ {0, 1, 3}` tick after an error episode. Wired in Phase 4, T10. */
    var onProcessorErrorResolved: (() -> Unit)? = null

    /** R62: adapter-internal crash during [tick] itself - a poll-loop bug, not an engine state. Wired in Phase 4, T10. */
    var onCriticalErrorHandler: ((Throwable?) -> Boolean)? = null

    /**
     * Fires once per tick, after every engine-owned state update - the only per-heartbeat signal
     * available to host logic that needs a cadence rather than a state change (e.g. the T8
     * resubmission tick, which needs "every 150 ticks" and cannot be built on a `StateFlow`, since
     * `StateFlow` suppresses unchanged values). Exceptions are caught by the same try/catch as
     * the rest of [tick] (see [startPolling]).
     */
    var onTick: (suspend (SlipstreamSnapshot) -> Unit)? = null

    val status = MutableStateFlow(Status.INITIALIZING)
    val progress = MutableStateFlow(PercentDecimal.ZERO_PERCENT)
    val areFundsSpendable = MutableStateFlow(false)
    val networkHeight = MutableStateFlow<BlockHeight?>(null)
    val fullyScannedHeight = MutableStateFlow<BlockHeight?>(null)
    val walletBalances = MutableStateFlow<Map<AccountUuid, AccountBalance>?>(null)
    val lastSnapshot = MutableStateFlow<SlipstreamSnapshot?>(null)

    /** Bumped whenever the section 5.4 rule fires; the transaction read path maps it to a re-read. */
    val requeryTicks = MutableSharedFlow<Unit>(replay = 1, onBufferOverflow = BufferOverflow.DROP_OLDEST)

    suspend fun open(totalMemoryBytes: Long) =
        withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
            check(handle == 0L) { "engine already open" }
            native.ensureLoaded()
            handle =
                native.open(
                    dbPath = dbPath,
                    serverHost = endpoint.host,
                    serverPort = endpoint.port,
                    useTls = endpoint.isSecure,
                    networkId = networkId,
                    totalMemoryBytes = totalMemoryBytes
                )
            check(handle != 0L) { "slipstream open() failed" }
            tick()
        }

    suspend fun start(
        ufvk: String?,
        birthday: Long
    ) = withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
        if (handle == 0L) {
            Twig.warn { "Slipstream engine start skipped: handle already freed" }
            return@withContext
        }
        lastStartBirthday = birthday
        hostWantsRunning = true
        native.start(handle, ufvk, birthday, torDir)
        running = true
    }

    /**
     * The plain stop (backgrounding, shutdown, a restart that leaves the wallet alone).
     *
     * @return the engine's quiescence verdict: `true` if every aborted pass on the engine's record
     * finished and its wallet commit drained within their bounded waits, `false` if either ran out
     * - also for a pass an earlier stop or start gave up on. `true` unconditionally when the handle
     * is already closed (`handle == 0L`), since there is nothing left to quiesce.
     */
    suspend fun stop(): Boolean =
        withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
            // Cleared before the native stop leaves the engine idle, so no tick can read that idle as the
            // engine's own (see [nextStatus]).
            hostWantsRunning = false
            running = false
            if (handle != 0L) native.stop(handle) else true
        }

    /**
     * The stop to make right before changing the wallet (an account import or deletion, a rewind):
     * the engine asks the running session to end at its next block, then stops exactly as [stop]
     * does. The caller refuses the change on `false`.
     *
     * @return the same verdict as [stop].
     */
    suspend fun stopForWalletChange(): Boolean =
        withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
            val quiescent = if (handle != 0L) native.stopForWalletChange(handle) else true
            running = false
            quiescent
        }

    suspend fun notifyTxChange() =
        withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
            if (handle != 0L) native.notifyTxChange(handle)
        }

    /**
     * A tick crash never kills the loop; [onCriticalErrorHandler] is offered the exception instead
     * of a silent swallow. Cancellation is never reported as critical - it exits the loop instead,
     * exactly like any other coroutine cancellation.
     */
    @Suppress("TooGenericExceptionCaught")
    fun startPolling() {
        if (handle == 0L) return
        synchronized(pollLock) {
            pollJob?.cancel()
            pollJob =
                scope.launch(SlipstreamDispatchers.SLIPSTREAM_IO) {
                    while (isActive) {
                        try {
                            tick()
                        } catch (e: CancellationException) {
                            throw e
                        } catch (e: Exception) {
                            onCriticalErrorHandler?.invoke(e)
                        }
                        delay(pollIntervalMs.milliseconds)
                    }
                }
        }
    }

    /**
     * [startPolling] and this are serialized on [pollLock]: both are reached from several host
     * coroutines (the preparation tail, `onForeground`, `resume`, a sync burst's restore), and an
     * unsynchronized cancel-then-relaunch could leave a loop running that no later stop reaches. A
     * private lock rather than `@Synchronized`: a synchronized method takes the instance's monitor
     * before anything else runs, which the unit tests' Mockito mocks of this class contend on.
     */
    fun stopPolling() {
        synchronized(pollLock) {
            pollJob?.cancel()
            pollJob = null
        }
    }

    /**
     * Stops the poll loop and cancels [scope] - the engine's own, not the synchronizer's. Called
     * once, from the synchronizer's `close()`.
     */
    fun shutdown() {
        stopPolling()
        scope.cancel()
    }

    /** Runs ON [SlipstreamDispatchers.SLIPSTREAM_IO]. One tick, `KOTLIN_ROSETTA.md` section 2.2 order. */
    private suspend fun tick() {
        if (handle == 0L) return

        val snap = native.snapshot(handle)

        native.drainEvents(handle)

        if (snap.state == 1 && snap.stalledSeconds >= STALL_LOG_SECONDS) {
            android.util.Log.e(
                "slipstream",
                "[slipstream] sync stalled: no counter movement for ${snap.stalledSeconds}s (state=1)"
            )
        }

        refreshBalances(snap)
        staleTipTicks = if (snap.tipFresh) 0 else staleTipTicks + 1

        if (snap.chainTip > 0) networkHeight.value = BlockHeight.new(snap.chainTip)
        progress.value = permilleToPercentDecimal(snap.progressPermille)
        areFundsSpendable.value = snap.spendableHint

        val previous = lastSnapshot.value
        lastSnapshot.value = snap
        dispatchState(snap, previous)

        val decision = gate.reduce(snap)
        gate = decision.next
        if (decision.requeryTransactions) requeryTicks.tryEmit(Unit)

        onTick?.invoke(snap)
    }

    private fun refreshBalances(snap: SlipstreamSnapshot) {
        val read = balanceGate.capture()
        val summary =
            native.walletSummary(
                handle = handle,
                trustedConfirmations = ConfirmationsPolicy.TRUSTED_CONFIRMATIONS,
                untrustedConfirmations = ConfirmationsPolicy.UNTRUSTED_CONFIRMATIONS,
                allowZeroConfShielding = ConfirmationsPolicy.ALLOW_ZERO_CONF_SHIELDING,
                authority = read.authority.toBackendEncoding()
            )
        summary?.let {
            balanceGate.publish(read) {
                walletBalances.value =
                    it.toAccountBalances(
                        isRecovering = snap.isRecovering,
                        tipFresh = effectiveTipFresh(snap.tipFresh, staleTipTicks)
                    )
                fullyScannedHeight.value = it.fullyScannedHeight.takeIf { height -> height > 0 }?.let(BlockHeight::new)
            }
        }
    }

    /**
     * `KOTLIN_ROSETTA.md` section 2.3 verbatim: `state == 2` dispatches [onProcessorErrorHandler]
     * exactly once per episode (a `true` return retries via [start]); the first `state ∈ {0, 1, 3}`
     * tick after an episode dispatches [onProcessorErrorResolved]. [ErrorEpisodeGate] is the pure
     * enter/stay/leave/none decision; this function is only the side-effecting shell around it.
     * The status itself is [nextStatus]: an idle engine the host stopped keeps its last status; an
     * engine retrying a failed pass stays DISCONNECTED until a snapshot shows the server was reached
     * ([serverReached], against the previous tick's snapshot).
     */
    private suspend fun dispatchState(
        snap: SlipstreamSnapshot,
        previous: SlipstreamSnapshot?
    ) {
        status.value =
            nextStatus(
                previous = status.value,
                state = snap.state,
                hostWantsRunning = hostWantsRunning,
                serverReached = serverReached(previous, snap)
            )
        val (transition, next) = errorGate.reduce(snap.state)
        errorGate = next
        when (transition) {
            ErrorEpisodeTransition.ENTER -> {
                val retry = onProcessorErrorHandler?.invoke(SlipstreamSyncException(snap.chainTip)) ?: false
                if (retry) start(ufvk = null, birthday = lastStartBirthday)
            }

            ErrorEpisodeTransition.LEAVE -> {
                onProcessorErrorResolved?.invoke()
            }

            ErrorEpisodeTransition.STAY, ErrorEpisodeTransition.NONE -> {
                Unit
            }
        }
    }

    suspend fun free() =
        withContext(SlipstreamDispatchers.SLIPSTREAM_IO) {
            if (handle != 0L) {
                native.free(handle)
                handle = 0L
            }
        }

    companion object {
        /** `HOSTING.md` section 9: a steady 1-2 s tick. */
        const val POLL_INTERVAL_MS = 2_000L
        const val STALL_LOG_SECONDS = 120L
    }
}
