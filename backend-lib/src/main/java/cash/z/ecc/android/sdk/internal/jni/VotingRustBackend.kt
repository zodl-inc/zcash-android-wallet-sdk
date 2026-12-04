package cash.z.ecc.android.sdk.internal.jni

import androidx.annotation.Keep
import androidx.annotation.VisibleForTesting
import cash.z.ecc.android.sdk.internal.SdkDispatchers
import cash.z.ecc.android.sdk.internal.model.JniAccountSpendAuthority
import cash.z.ecc.android.sdk.internal.model.voting.JniBundleSetupResult
import cash.z.ecc.android.sdk.internal.model.voting.JniDelegationInputs
import cash.z.ecc.android.sdk.internal.model.voting.JniDelegationPirPrecomputeResult
import cash.z.ecc.android.sdk.internal.model.voting.JniKeystoneSignatureBatchResult
import cash.z.ecc.android.sdk.internal.model.voting.JniKeystoneSignatureInput
import cash.z.ecc.android.sdk.internal.model.voting.JniKeystoneSignatureRecord
import cash.z.ecc.android.sdk.internal.model.voting.JniKeystoneSigningRequest
import cash.z.ecc.android.sdk.internal.model.voting.JniNoteInfo
import cash.z.ecc.android.sdk.internal.model.voting.JniPirPrecomputeResult
import cash.z.ecc.android.sdk.internal.model.voting.JniRoundPlan
import cash.z.ecc.android.sdk.internal.model.voting.JniRoundRunReport
import cash.z.ecc.android.sdk.internal.model.voting.JniRoundState
import cash.z.ecc.android.sdk.internal.model.voting.JniRoundSummary
import cash.z.ecc.android.sdk.internal.model.voting.JniShareTrackingRunReport
import cash.z.ecc.android.sdk.internal.model.voting.JniSnapshotBundlePrecomputeReport
import cash.z.ecc.android.sdk.internal.model.voting.JniVotingHotkey
import cash.z.ecc.android.sdk.internal.model.voting.JniWitnessData
import cash.z.ecc.android.sdk.internal.model.voting.RoundDriveProgressListener
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.security.SecureRandom

/**
 * Minimum entropy, in bytes, [VotingRustBackend.scheduledShareSubmitAt] sources from
 * [SecureRandom] for `scheduledShareSubmitAtNative`'s entropy parameter (which requires at
 * least 8 bytes).
 */
private const val SCHEDULED_SHARE_SUBMIT_AT_ENTROPY_BYTES = 32

/**
 * Raw JNI bindings to the native shielded-voting backend.
 *
 * The only permitted caller is `sdk-lib`'s `TypesafeVotingBackendImpl` — every other consumer,
 * including the app, must go through the public `cash.z.ecc.android.sdk.VotingSdk` API instead.
 * That boundary is enforced two ways: this `@Deprecated(ERROR)` (which forces any legitimate
 * caller to carry an explicit, grep-able `@Suppress("DEPRECATION_ERROR")`), and — once the app
 * finishes migrating off direct `VotingRustBackend` usage — dropping this module's JNI artifact
 * from the app's compile classpath entirely, per the CHP feature-module extraction design
 * (`docs/superpowers/specs/2026-08-10-chp-feature-module-extraction-design.md`).
 *
 * Kotlin `internal` cannot express this restriction on its own: `sdk-lib` is a separate Gradle
 * module from `backend-lib` and would lose access along with every other consumer, which is why
 * this class stays a public class carrying an error-level deprecation instead.
 *
 * Whether the native library actually exports these JNI symbols in a given build depends on
 * `backend-lib/build.gradle.kts`'s `RUSTFLAGS` (the `--cfg zcash_voting` gate) and
 * `backend-lib/Cargo.toml`'s `zcash_voting`/`unstable-voting-circuits` entries — independent of
 * this annotation. If they disagree with a caller's expectation, calls here throw
 * [UnsatisfiedLinkError] rather than failing gracefully; `VotingSdk` callers should use its
 * `isAvailable()` probe rather than assuming this class is safe to call just because the
 * `@Suppress` compiles.
 *
 * This class's `external fun` surface mirrors the round-driver session model the Rust `voting`
 * module (`backend-lib/src/main/rust/voting.rs` and its `voting/` submodules) exports as of
 * the voting-5.0.0 SDK port:
 * a `VotingDb` handle scopes wallet-level state (rounds, bundles, hotkeys, Keystone signatures,
 * vote-tree sync), and a [VotingDb.RoundSession] handle scopes one round's `RoundExecutor`/
 * `RoundDriver` session (plan, ballot intents, drive-to-quiescence, Keystone signing requests).
 * The old per-operation JNI surface (hand-rolled PCZT construction, per-share recovery
 * bookkeeping, ...) is gone — that responsibility now lives inside `zcash_voting` itself,
 * reached only via [VotingDb.RoundSession.runRound].
 */
@Keep
@Suppress("TooManyFunctions", "LongParameterList")
@Deprecated(
    message =
        "Direct access to VotingRustBackend is restricted to sdk-lib's TypesafeVotingBackendImpl " +
            "— use cash.z.ecc.android.sdk.VotingSdk instead. See this class's doc comment.",
    level = DeprecationLevel.ERROR
)
class VotingRustBackend private constructor(
    private val authoritySnapshot: () -> Array<JniAccountSpendAuthority>
) {
    @Throws(RuntimeException::class)
    suspend fun computeShareNullifier(
        voteCommitment: ByteArray,
        shareIndex: Int,
        blind: ByteArray
    ): ByteArray =
        withContext(Dispatchers.IO) {
            computeShareNullifierNative(voteCommitment, shareIndex, blind)
        }

    @Throws(RuntimeException::class)
    suspend fun computeBundleSetup(notes: List<JniNoteInfo>): JniBundleSetupResult =
        withContext(Dispatchers.IO) {
            computeBundleSetupNative(notes.toTypedArray())
                ?: error("computeBundleSetup returned null")
        }

    @Throws(RuntimeException::class)
    suspend fun warmProvingCaches() =
        withContext(Dispatchers.IO) {
            warmProvingCachesNative()
        }

    /**
     * Fixes the process-wide proving-pool policy (`max_active_heavy_jobs: 1`) once at startup,
     * before any voting round work. See `configureVotingNative`'s doc comment in
     * `backend-lib/src/main/rust/voting/util.rs` for why this matters independently of
     * [VotingDb.RoundSession.runRound]'s own per-dispatch `max_proof_concurrency` bound.
     */
    @Throws(RuntimeException::class)
    suspend fun configureVoting() =
        withContext(Dispatchers.IO) {
            configureVotingNative()
        }

    /**
     * Computes when a delegated helper share should submit, honoring the ceremony's
     * last-moment buffer window.
     *
     * Sources its own entropy from [SecureRandom] so callers cannot forget to supply it.
     * Returns unix seconds; `0` means "submit immediately".
     */
    @Throws(RuntimeException::class)
    suspend fun scheduledShareSubmitAt(
        nowSeconds: Long,
        ceremonyStartSeconds: Long,
        voteEndTimeSeconds: Long,
        singleShare: Boolean
    ): Long =
        withContext(Dispatchers.IO) {
            scheduledShareSubmitAtNative(
                nowSeconds,
                ceremonyStartSeconds,
                voteEndTimeSeconds,
                singleShare,
                SecureRandom().generateSeed(SCHEDULED_SHARE_SUBMIT_AT_ENTROPY_BYTES)
            )
        }

    @Throws(RuntimeException::class)
    suspend fun extractOrchardFvkFromUfvk(
        ufvk: String,
        networkId: Int
    ): ByteArray =
        withContext(Dispatchers.IO) {
            extractOrchardFvkFromUfvkNative(ufvk, networkId)
                ?: error("extractOrchardFvkFromUfvk returned null")
        }

    /**
     * Reads [accountUuidBytes]'s voting-eligible note plaintexts from the MAIN wallet database
     * at [walletDbPath], as of the historical [snapshotHeight]. See `getWalletNotesNative`'s
     * doc comment in `backend-lib/src/main/rust/voting/notes.rs` for why this is a narrower
     * re-addition of the pre-4.0 SDK port's deleted `getWalletNotesNative`, scoped to
     * [computeBundleSetup]/[VotingDb.setupBundles]'s bundle-setup-time need only -- this does
     * not touch the voting sidecar database [openVotingDb] opens.
     */
    @Throws(RuntimeException::class)
    suspend fun getWalletNotes(
        walletDbPath: String,
        snapshotHeight: Long,
        networkId: Int,
        accountUuidBytes: ByteArray
    ): Array<JniNoteInfo> =
        withContext(SdkDispatchers.DATABASE_IO) {
            getWalletNotesNative(walletDbPath, snapshotHeight, networkId, accountUuidBytes, authoritySnapshot())
                ?: error("getWalletNotes returned null")
        }

    /**
     * Derives the raw Orchard address for the voting hotkey.
     *
     * The hotkey account index is intentionally fixed by the Rust voting backend to match the
     * vote-signing path. Do not add an `accountIndex` parameter unless that path changes with it.
     */
    @Throws(RuntimeException::class)
    suspend fun deriveHotkeyRawAddress(
        hotkeySeed: ByteArray,
        networkId: Int
    ): ByteArray =
        withContext(Dispatchers.IO) {
            deriveHotkeyRawAddressNative(hotkeySeed, networkId)
                ?: error("deriveHotkeyRawAddress returned null")
        }

    @VisibleForTesting(otherwise = VisibleForTesting.PRIVATE)
    internal suspend fun deriveHotkeyRawAddressForAccountFixture(
        hotkeySeed: ByteArray,
        networkId: Int,
        accountIndex: Int
    ): ByteArray =
        withContext(Dispatchers.IO) {
            deriveHotkeyRawAddressForAccountFixtureNative(hotkeySeed, networkId, accountIndex)
                ?: error("deriveHotkeyRawAddressForAccountFixture returned null")
        }

    @Throws(RuntimeException::class)
    suspend fun extractNcRoot(treeStateBytes: ByteArray): ByteArray =
        withContext(Dispatchers.IO) {
            extractNcRootNative(treeStateBytes)
                ?: error("extractNcRoot returned null")
        }

    /** See `VotingSdk.deriveRoundId`. */
    @Throws(RuntimeException::class)
    suspend fun deriveRoundId(
        createdAtHeight: Long,
        snapshotBlockhash: ByteArray,
        proposalsHash: ByteArray,
        voteEndTime: Long,
        nullifierImtRoot: ByteArray,
        ncRoot: ByteArray
    ): ByteArray =
        withContext(Dispatchers.IO) {
            deriveRoundIdNative(
                createdAtHeight,
                snapshotBlockhash,
                proposalsHash,
                voteEndTime,
                nullifierImtRoot,
                ncRoot
            ) ?: error("deriveRoundId returned null")
        }

    /**
     * Extracts the 32-byte ZIP-244 shielded sighash from finalized PCZT bytes.
     *
     * Stateless: unlike most of this class's surface, this needs neither a [VotingDb] handle nor
     * a [VotingDb.RoundSession] — just PCZT bytes in, sighash out. Used by the Keystone signing
     * flow to recover the sighash the device signed over.
     */
    @Throws(RuntimeException::class)
    suspend fun extractPcztSighash(pcztBytes: ByteArray): ByteArray =
        withContext(Dispatchers.IO) {
            extractPcztSighashNative(pcztBytes)
                ?: error("extractPcztSighash returned null")
        }

    /**
     * Extracts the 64-byte RedPallas spend-authorization signature from a Keystone-signed PCZT.
     *
     * Stateless, like [extractPcztSighash]. [actionIndex] is the caller's expected action; the
     * Rust/crate side tries that index first and otherwise scans every action, which is
     * unambiguous because a governance PCZT has exactly one signable action.
     */
    @Throws(RuntimeException::class)
    suspend fun extractSpendAuthSig(
        signedPcztBytes: ByteArray,
        actionIndex: Int
    ): ByteArray =
        withContext(Dispatchers.IO) {
            extractSpendAuthSigNative(signedPcztBytes, actionIndex)
                ?: error("extractSpendAuthSig returned null")
        }

    @Throws(RuntimeException::class)
    suspend fun verifyWitness(witness: JniWitnessData): Boolean =
        withContext(Dispatchers.IO) {
            verifyWitnessNative(witness)
        }

    @VisibleForTesting(otherwise = VisibleForTesting.PRIVATE)
    internal suspend fun noteInfoArrayFixtureForTesting(): Array<JniNoteInfo> =
        withContext(Dispatchers.IO) {
            noteInfoArrayFixtureNative()
                ?: error("noteInfoArrayFixture returned null")
        }

    @VisibleForTesting(otherwise = VisibleForTesting.PRIVATE)
    internal suspend fun witnessDataArrayFixtureForTesting(): Array<JniWitnessData> =
        withContext(Dispatchers.IO) {
            witnessDataArrayFixtureNative()
                ?: error("witnessDataArrayFixture returned null")
        }

    @VisibleForTesting(otherwise = VisibleForTesting.PRIVATE)
    internal suspend fun treeStateFixtureForTesting(): ByteArray =
        withContext(Dispatchers.IO) {
            treeStateFixtureNative()
                ?: error("treeStateFixture returned null")
        }

    @VisibleForTesting(otherwise = VisibleForTesting.PRIVATE)
    internal suspend fun nonEmptyTreeStateFixtureForTesting(): ByteArray =
        withContext(Dispatchers.IO) {
            nonEmptyTreeStateFixtureNative()
                ?: error("nonEmptyTreeStateFixture returned null")
        }

    suspend fun openVotingDb(dbPath: String, walletId: String, networkId: Int): VotingDb =
        withContext(SdkDispatchers.DATABASE_IO) {
            openVotingDbNative(dbPath, walletId, networkId).let { dbHandle ->
                check(dbHandle != 0L) {
                    "openVotingDb failed for dbPath=$dbPath"
                }
                VotingDb(dbHandle, authoritySnapshot)
            }
        }

    @Suppress("TooManyFunctions", "LongParameterList")
    class VotingDb internal constructor(
        private var dbHandle: Long?,
        private val authoritySnapshot: () -> Array<JniAccountSpendAuthority>
    ) {
        private val accessMutex = Mutex()

        suspend fun close() {
            accessMutex.withLock {
                dbHandle?.let { handle ->
                    withContext(SdkDispatchers.DATABASE_IO) {
                        closeVotingDbNative(handle)
                    }
                    dbHandle = null
                }
            }
        }

        @Throws(RuntimeException::class)
        suspend fun getRoundState(roundId: String): JniRoundState? =
            withHandle { handle -> getRoundStateNative(handle, roundId) }

        /**
         * Clears unsigned/unproved delegation setup fields for one round (preserving submitted
         * bundles and bundles with persisted Keystone signatures) so an interrupted or corrupted
         * per-bundle setup can be safely rebuilt from scratch. See
         * `resetVotingSessionStateNative`'s doc comment in
         * `backend-lib/src/main/rust/voting/rounds.rs`.
         */
        @Throws(RuntimeException::class)
        suspend fun resetVotingSessionState(roundId: String) =
            withHandle { handle -> resetVotingSessionStateNative(handle, roundId) }

        @Throws(RuntimeException::class)
        suspend fun listRounds(): Array<JniRoundSummary> =
            withHandle { handle -> listRoundsNative(handle) }

        @Throws(RuntimeException::class)
        suspend fun getBundleCount(roundId: String): Int =
            withHandle { handle -> getBundleCountNative(handle, roundId) }

        @Throws(RuntimeException::class)
        suspend fun clearRound(roundId: String) =
            withHandle { handle -> clearRoundNative(handle, roundId) }

        @Throws(RuntimeException::class)
        suspend fun deleteSkippedBundles(
            roundId: String,
            keepCount: Int
        ): Long =
            withHandle { handle -> deleteSkippedBundlesNative(handle, roundId, keepCount) }

        /**
         * Bootstraps (or validates) [roundId]'s `rounds` row from caller-supplied round
         * metadata, via `zcash_voting::DelegationPipeline::ensure_round`.
         *
         * Required before [setupBundles] or a delegation-enabled
         * [cash.z.ecc.android.sdk.internal.jni.VotingRustBackend.RoundSession.runRound] call can
         * do anything for a round that has never been through this call before. See
         * `ensure_round_from_jni`'s doc comment in `delegation_driver.rs` for why
         * `RoundDriver::run()` alone cannot reach this bootstrap on its own for a virgin round:
         * it never proposes a `Delegate` step until bundle rows already exist, and bundle rows
         * cannot be created (`setupBundlesNative`'s bundle insert has a foreign key on
         * `rounds`) until the round row itself exists -- a circularity only a standalone call
         * to the crate's `ensure_round` (not part of the object-safe `DelegationDriver` trait
         * `RoundHostContext::delegation` carries) can break.
         *
         * Idempotent and safe to call every time before [setupBundles]/[runRound]: an
         * already-bootstrapped round with matching params is a no-op; one with different
         * params fails loudly, since the stored params bind every bundle/proof already built
         * against them.
         */
        @Throws(RuntimeException::class)
        suspend fun ensureRound(
            roundId: String,
            anchorTreeStateBytes: ByteArray,
            snapshotHeight: Long,
            eaPk: ByteArray,
            ncRoot: ByteArray,
            nullifierImtRoot: ByteArray
        ) = withHandle { handle ->
            ensureRoundNative(handle, roundId, anchorTreeStateBytes, snapshotHeight, eaPk, ncRoot, nullifierImtRoot)
        }

        @Throws(RuntimeException::class)
        suspend fun setupBundles(
            roundId: String,
            notes: List<JniNoteInfo>
        ): JniBundleSetupResult =
            withHandle { handle ->
                setupBundlesNative(handle, roundId, notes.toTypedArray())
                    ?: error("setupBundles returned null for roundId=$roundId")
            }

        /**
         * Mints or reconstructs a voting hotkey.
         *
         * An empty [storedSecret] mints a fresh, app-owned random hotkey; a 64-byte
         * [storedSecret] (previously persisted from a prior call's returned
         * [JniVotingHotkey.storedSecret]) deterministically reconstructs the same hotkey. This
         * call is not scoped to a round.
         */
        @Throws(RuntimeException::class)
        suspend fun generateHotkey(storedSecret: ByteArray): JniVotingHotkey =
            withHandle { handle ->
                generateHotkeyNative(handle, storedSecret)
                    ?: error("generateHotkey returned null")
            }

        @Throws(RuntimeException::class)
        suspend fun precomputeDelegationPir(
            torRuntime: Long,
            isCustomServer: Boolean,
            roundId: String,
            bundleIndex: Int,
            pirServerUrl: String,
            pirDepth: Int,
            pirTier0Layers: Int,
            pirTier1Layers: Int,
            pirPolyLen: Int,
            notes: List<JniNoteInfo>
        ): JniDelegationPirPrecomputeResult =
            withHandle { handle ->
                precomputeDelegationPirNative(
                    handle,
                    torRuntime,
                    isCustomServer,
                    roundId,
                    bundleIndex,
                    pirServerUrl,
                    pirDepth,
                    pirTier0Layers,
                    pirTier1Layers,
                    pirPolyLen,
                    notes.toTypedArray()
                ) ?: error("precomputeDelegationPir returned null")
            }

        /**
         * Warms the bundle- and round-independent PIR proof cache for [notes]' nullifiers, so a
         * later [precomputeDelegationPir] call (or vote construction) finds proofs already
         * cached instead of paying PIR latency synchronously. Unlike [precomputeDelegationPir],
         * this is not scoped to a round or bundle -- see `precomputePirProofsNative`'s doc
         * comment in `backend-lib/src/main/rust/voting/delegation.rs`.
         *
         * [torRuntime] is resolved the same way [openRoundSession]'s own `torRuntime` parameter
         * is: real Tor routing when it points at a live runtime, plain HTTP as the explicit
         * fallback otherwise (`0` when the caller has no live Tor runtime). This call is wired
         * to fire on mere screen entry (not just explicit vote submission), so its PIR network
         * requests must default to Tor when available rather than always going direct.
         *
         * Holds this session's shared native database lock for the full duration of this call,
         * including all PIR network round-trips -- see [VotingDb.withHandle]/[VotingDbHandle]'s
         * `access_lock`. Other operations against the same database (round state reads,
         * [setupBundles], [close], ...) queue behind it for as long as this call is in flight,
         * non-cancellably once started. Callers that trigger this from background/browse-time
         * code should be prepared to cancel or coordinate with it before opening a round session
         * for real submission.
         */
        @Throws(RuntimeException::class)
        suspend fun precomputePirProofs(
            torRuntime: Long,
            isCustomServer: Boolean,
            pirServerUrl: String,
            pirDepth: Int,
            pirTier0Layers: Int,
            pirTier1Layers: Int,
            pirPolyLen: Int,
            notes: List<JniNoteInfo>
        ): JniPirPrecomputeResult =
            withHandle { handle ->
                precomputePirProofsNative(
                    handle,
                    torRuntime,
                    isCustomServer,
                    pirServerUrl,
                    pirDepth,
                    pirTier0Layers,
                    pirTier1Layers,
                    pirPolyLen,
                    notes.toTypedArray()
                ) ?: error("precomputePirProofs returned null")
            }

        /**
         * Persists (or validates) [roundId]'s canonical bundle plan for [notes] and warms PIR
         * for every bundle in that plan -- the whole-round counterpart to [precomputeDelegationPir]
         * above, which only handles one already-persisted bundle at a time. See
         * `precomputeSnapshotBundlesNative`'s doc comment in
         * `backend-lib/src/main/rust/voting/delegation.rs` for exactly what this does and how it
         * relates to [precomputeDelegationPir]/[precomputePirProofs].
         *
         * Preconditions and side effects a caller must know before wiring this in, both traced
         * against the vendored crate source (`precompute_snapshot_bundles_with_report` ->
         * `observe_precompute_snapshot_bundles`):
         * - [roundId]'s round row must already exist (`require_round_network`) -- calling this
         *   before the round has been bootstrapped (see [ensureRound]) throws.
         * - This PERSISTS [notes]' bundle plan as a side effect (`ensure_bundles_with_policy`):
         *   the first call's note set becomes the round's canonical, first-write-wins bundle
         *   layout. A later call for the same [roundId] with a *different* note set (e.g. after
         *   new notes synced in) does not silently update that plan -- it fails hard. This is
         *   not a pure cache-warming call; treat it as committing state.
         *
         * [torRuntime] and the shared-database-lock contract are the same as [precomputePirProofs]
         * above -- see that doc comment.
         */
        @Throws(RuntimeException::class)
        suspend fun precomputeSnapshotBundles(
            torRuntime: Long,
            isCustomServer: Boolean,
            roundId: String,
            pirServerUrl: String,
            pirDepth: Int,
            pirTier0Layers: Int,
            pirTier1Layers: Int,
            pirPolyLen: Int,
            notes: List<JniNoteInfo>
        ): JniSnapshotBundlePrecomputeReport =
            withHandle { handle ->
                precomputeSnapshotBundlesNative(
                    handle,
                    torRuntime,
                    isCustomServer,
                    roundId,
                    pirServerUrl,
                    pirDepth,
                    pirTier0Layers,
                    pirTier1Layers,
                    pirPolyLen,
                    notes.toTypedArray()
                ) ?: error("precomputeSnapshotBundles returned null")
            }

        @Throws(RuntimeException::class)
        suspend fun syncVoteTree(
            torRuntime: Long,
            isCustomServer: Boolean,
            roundId: String,
            nodeUrl: String
        ): Long =
            withHandle { handle ->
                syncVoteTreeNative(handle, torRuntime, isCustomServer, roundId, nodeUrl).also { height ->
                    check(height >= 0) {
                        "syncVoteTree failed for roundId=$roundId"
                    }
                }
            }

        @Throws(RuntimeException::class)
        suspend fun resetTreeClient(roundId: String) =
            withHandle { handle ->
                check(resetTreeClientNative(handle, roundId)) {
                    "resetTreeClient failed for roundId=$roundId"
                }
            }

        /**
         * Atomically stores a batch of Keystone delegation signatures, replacing the old
         * per-bundle store/reconstruct pair. See `storeKeystoneSignaturesNative`'s doc comment
         * in `backend-lib/src/main/rust/voting/delegation.rs` for idempotent-replay and
         * signing-context-conflict semantics.
         */
        @Throws(RuntimeException::class)
        suspend fun storeKeystoneSignatures(
            roundId: String,
            signatures: List<JniKeystoneSignatureInput>
        ): JniKeystoneSignatureBatchResult =
            withHandle { handle ->
                storeKeystoneSignaturesNative(handle, roundId, signatures.toTypedArray())
                    ?: error("storeKeystoneSignatures returned null for roundId=$roundId")
            }

        @Throws(RuntimeException::class)
        suspend fun getKeystoneSignatures(roundId: String): Array<JniKeystoneSignatureRecord> =
            withHandle { handle ->
                getKeystoneSignaturesNative(handle, roundId)
                    ?: error("getKeystoneSignatures returned null for roundId=$roundId")
            }

        /**
         * Opens a cancellable share-tracking session for [roundId]. See
         * [ShareTrackingSession]'s doc comment for the cancel/close contract, and
         * `openShareTrackingSessionNative`'s doc comment in
         * `backend-lib/src/main/rust/voting/share_tracking_driver.rs` for why this
         * replaces the old session-less `trackShares` call.
         */
        @Throws(RuntimeException::class)
        suspend fun openShareTrackingSession(roundId: String): ShareTrackingSession =
            withHandle { handle ->
                openShareTrackingSessionNative(handle, roundId).let { sessionHandle ->
                    check(sessionHandle != 0L) {
                        "openShareTrackingSession failed for roundId=$roundId"
                    }
                    ShareTrackingSession(sessionHandle)
                }
            }

        /**
         * Opens a round session: binds a `RoundExecutor` to [roundId]'s roster and hotkey, wires
         * its chain-submission and helper transports, and registers it.
         * See `openRoundSessionNative`'s doc comment in
         * `backend-lib/src/main/rust/voting/round_session.rs`.
         *
         * [hotkeySecret] may be `null` before a hotkey is bound. [ceremonyStartSeconds]/
         * [voteEndTimeSeconds] `< 0` decode to "not yet known".
         *
         * [isCustomServer]: `true` if the vote servers are from a user-selected custom voting config
         * (pinnedSource field), `false` if they're predefined (bundled static config + ZODL's dynamic
         * config). Determines routing when Tor is OFF: custom servers use direct clearnet routing
         * (user decision), predefined servers use OHTTP gateway routing for privacy.
         */
        @Suppress("LongParameterList")
        @Throws(RuntimeException::class)
        suspend fun openRoundSession(
            torRuntime: Long,
            roundId: String,
            proposalIds: IntArray,
            proposalOptionCounts: IntArray,
            hotkeySecret: ByteArray?,
            chainEndpoints: List<String>,
            operationEpoch: Long,
            configuredHelperUrls: List<String>,
            voteTreeNodeUrls: List<String>,
            ceremonyStartSeconds: Long,
            voteEndTimeSeconds: Long,
            isCustomServer: Boolean
        ): RoundSession =
            withHandle { handle ->
                openRoundSessionNative(
                    handle,
                    torRuntime,
                    roundId,
                    proposalIds,
                    proposalOptionCounts,
                    hotkeySecret,
                    chainEndpoints.toTypedArray(),
                    operationEpoch,
                    configuredHelperUrls.toTypedArray(),
                    voteTreeNodeUrls.toTypedArray(),
                    ceremonyStartSeconds,
                    voteEndTimeSeconds,
                    isCustomServer
                ).let { sessionHandle ->
                    check(sessionHandle != 0L) {
                        "openRoundSession failed for roundId=$roundId"
                    }
                    RoundSession(sessionHandle, dbHandle = handle, authoritySnapshot = authoritySnapshot)
                }
            }

        private suspend fun <T> withHandle(block: (Long) -> T): T =
            accessMutex.withLock {
                val handle =
                    checkNotNull(dbHandle) {
                        "Voting DB handle is closed"
                    }
                withContext(SdkDispatchers.DATABASE_IO) {
                    block(handle)
                }
            }
    }

    /**
     * One open round session: a bound `RoundExecutor` plus the per-round host inputs
     * `runRound` needs to drive the round to quiescence. See [VotingDb.openRoundSession]'s doc
     * comment.
     *
     * [dbHandle] is the raw JNI database handle of the [VotingDb] this session was opened
     * against, retained (Task 10) so a delegation-enabled [runRound] call's caller can fill in
     * [cash.z.ecc.android.sdk.internal.model.voting.JniDelegationInputs.dbHandle] without
     * needing a second, independently-tracked reference to the same database -- see that
     * class's doc comment for why `RoundSessionHandle` on the Rust side does not already carry
     * one itself.
     */
    @Suppress("TooManyFunctions")
    class RoundSession internal constructor(
        private var sessionHandle: Long?,
        val dbHandle: Long,
        private val authoritySnapshot: () -> Array<JniAccountSpendAuthority>
    ) {
        // [cancel] is meant to run concurrently with an in-flight [runRound] (that's the whole
        // point -- see [close]'s doc comment), so unlike [VotingDb]'s accessMutex this can't
        // just wrap the entire withHandle call: that would block cancel() behind runRound's own
        // (potentially minute-plus) native call, defeating cancellation entirely. Instead,
        // accessMutex only guards the sessionHandle field itself (snapshot-and-increment /
        // decrement), and close() waits for inFlight to drain before nulling+freeing the handle,
        // so a native call already holding a snapshotted handle can never run concurrently with
        // closeRoundSessionNative freeing it.
        private val accessMutex = Mutex()
        private var inFlight = 0

        // Signals close()'s wait below rather than having it poll -- runWithHandle's finally
        // completes this the moment inFlight actually reaches zero, so close() suspends for the
        // real remaining duration of a run() that can take 20-30 minutes, instead of spinning a
        // dispatcher thread on yield() the whole time. Only allocated once a close() attempt
        // actually needs to wait; runWithHandle only touches it when non-null.
        private var drainSignal: CompletableDeferred<Unit>? = null

        /**
         * Removes this round session from the registry. No implicit chain cancellation: a
         * caller with a [runRound] call in flight must [cancel] first if it wants that run to
         * stop early.
         */
        suspend fun close() {
            while (true) {
                val (handle, wait) =
                    accessMutex.withLock {
                        when {
                            sessionHandle == null -> {
                                return
                            }

                            inFlight > 0 -> {
                                val signal = drainSignal ?: CompletableDeferred<Unit>().also { drainSignal = it }
                                null to signal
                            }

                            else -> {
                                (sessionHandle.also { sessionHandle = null }) to null
                            }
                        }
                    }
                if (handle != null) {
                    withContext(Dispatchers.IO) {
                        closeRoundSessionNative(handle)
                    }
                    return
                }
                wait?.await()
            }
        }

        /**
         * Cancels an in-flight [runRound]. A safe no-op once [close] has already run — callers
         * (e.g. `WorkManager.onStopped()`, on a different thread with no way to know whether
         * [runRound]/[close] already completed) may call this unconditionally at any time.
         */
        @Throws(RuntimeException::class)
        suspend fun cancel() {
            withHandleIfOpen { handle -> cancelRoundSessionNative(handle) }
        }

        @Throws(RuntimeException::class)
        suspend fun setOperationEpoch(operationEpoch: Long) =
            withHandle { handle -> setOperationEpochNative(handle, operationEpoch) }

        @Throws(RuntimeException::class)
        suspend fun getRoundPlan(): JniRoundPlan? =
            withHandle { handle -> getRoundPlanNative(handle) }

        /**
         * Records ballot decisions and returns the refreshed plan. `choices[i] < 0` decodes to
         * a skipped decision for `proposalIds[i]`.
         */
        @Throws(RuntimeException::class)
        suspend fun setBallotIntents(
            proposalIds: IntArray,
            choices: IntArray
        ): JniRoundPlan? =
            withHandle { handle -> setBallotIntentsNative(handle, proposalIds, choices) }

        /**
         * Drives this session's round to quiescence with a `RoundDriver`.
         *
         * [delegationInputs] must be non-null for a pass that needs to advance delegation
         * signing; every other step tolerates `null`. See [JniDelegationInputs]'s doc comment.
         *
         * [progressListener], if non-null, receives one call per `RoundDriveEvent` the crate's
         * `RoundDriver` emits over the course of this (potentially ~minute-plus) run — see
         * [RoundDriveProgressListener]'s doc comment. `null` is fine; the round still drives to
         * quiescence exactly the same either way.
         *
         * [JniDelegationInputs.softwareSeed] and [JniDelegationInputs.hotkeySecret] are zeroized
         * in `finally` once this call returns (success or failure) -- this is their sole
         * legitimate use on the Kotlin side, so nothing after this point needs them plaintext.
         */
        @Throws(RuntimeException::class)
        suspend fun runRound(
            torRuntime: Long,
            delegationInputs: JniDelegationInputs?,
            progressListener: RoundDriveProgressListener? = null
        ): JniRoundRunReport? =
            try {
                withHandle { handle ->
                    runRoundNative(handle, torRuntime, delegationInputs, progressListener, authoritySnapshot())
                }
            } finally {
                delegationInputs?.softwareSeed?.fill(0)
                delegationInputs?.hotkeySecret?.fill(0)
            }

        /**
         * Loops `DelegationPipeline::keystone_request` over [bundleIndices] against the
         * pipeline a prior delegation-enabled [runRound] call built and cached on this session.
         * Fails if no delegation pipeline is cached yet.
         */
        @Throws(RuntimeException::class)
        suspend fun getKeystoneSigningRequests(bundleIndices: IntArray): Array<JniKeystoneSigningRequest> =
            withHandle { handle ->
                getKeystoneSigningRequestsNative(handle, bundleIndices, authoritySnapshot())
                    ?: error("getKeystoneSigningRequests returned null")
            }

        private suspend fun <T> withHandle(block: (Long) -> T): T {
            val handle =
                accessMutex.withLock {
                    val handle =
                        checkNotNull(sessionHandle) {
                            "Round session handle is closed"
                        }
                    inFlight++
                    handle
                }
            return runWithHandle(handle, block)
        }

        /**
         * Like [withHandle], but returns `null` instead of throwing when the session handle is
         * already closed — see [cancel]'s doc comment for why that asymmetry exists.
         */
        private suspend fun <T> withHandleIfOpen(block: (Long) -> T): T? {
            val handle =
                accessMutex.withLock {
                    val handle = sessionHandle ?: return null
                    inFlight++
                    handle
                }
            return runWithHandle(handle, block)
        }

        private suspend fun <T> runWithHandle(handle: Long, block: (Long) -> T): T {
            try {
                return withContext(Dispatchers.IO) {
                    block(handle)
                }
            } finally {
                // NonCancellable: withLock suspends when contended, and a suspension point in a
                // finally on an already-cancelled coroutine throws CancellationException instead
                // of running its body. Without this, a cancel() racing run()'s own
                // cancellation-driven finally could leak inFlight, and close()'s drain loop would
                // then spin forever.
                withContext(NonCancellable) {
                    accessMutex.withLock {
                        inFlight--
                        if (inFlight == 0) {
                            drainSignal?.complete(Unit)
                            drainSignal = null
                        }
                    }
                }
            }
        }
    }

    /**
     * One open share-tracking session: a round-scoped `ChainSubmissionControl`
     * `cancel()` can target, giving `run()` the same real mid-run cancellability
     * [RoundSession.runRound] already has -- see [VotingDb.openShareTrackingSession]'s
     * doc comment.
     */
    class ShareTrackingSession internal constructor(
        private var sessionHandle: Long?
    ) {
        // Identical concurrency contract to RoundSession -- see that class's
        // accessMutex/inFlight doc comment for why cancel() must not be blocked
        // behind an in-flight run() call.
        private val accessMutex = Mutex()
        private var inFlight = 0

        // See RoundSession.drainSignal's identical comment -- same fix, same reasoning.
        private var drainSignal: CompletableDeferred<Unit>? = null

        suspend fun close() {
            while (true) {
                val (handle, wait) =
                    accessMutex.withLock {
                        when {
                            sessionHandle == null -> {
                                return
                            }

                            inFlight > 0 -> {
                                val signal = drainSignal ?: CompletableDeferred<Unit>().also { drainSignal = it }
                                null to signal
                            }

                            else -> {
                                (sessionHandle.also { sessionHandle = null }) to null
                            }
                        }
                    }
                if (handle != null) {
                    withContext(Dispatchers.IO) {
                        closeShareTrackingSessionNative(handle)
                    }
                    return
                }
                wait?.await()
            }
        }

        /**
         * Cancels an in-flight [run]. A safe no-op once [close] has already run — callers
         * (e.g. `WorkManager.onStopped()`, on a different thread with no way to know whether
         * [run]/[close] already completed) may call this unconditionally at any time.
         */
        @Throws(RuntimeException::class)
        suspend fun cancel() {
            withHandleIfOpen { handle -> cancelShareTrackingSessionNative(handle) }
        }

        @Throws(RuntimeException::class)
        suspend fun run(
            torRuntime: Long,
            isCustomServer: Boolean,
            helperUrls: List<String>,
            voteEndTimeSeconds: Long
        ): JniShareTrackingRunReport? =
            withHandle { handle ->
                runShareTrackingSessionNative(
                    handle,
                    torRuntime,
                    isCustomServer,
                    helperUrls.toTypedArray(),
                    voteEndTimeSeconds
                )
            }

        private suspend fun <T> withHandle(block: (Long) -> T): T {
            val handle =
                accessMutex.withLock {
                    val handle =
                        checkNotNull(sessionHandle) {
                            "Share tracking session handle is closed"
                        }
                    inFlight++
                    handle
                }
            return runWithHandle(handle, block)
        }

        /**
         * Like [withHandle], but returns `null` instead of throwing when the session handle is
         * already closed — see [cancel]'s doc comment for why that asymmetry exists.
         */
        private suspend fun <T> withHandleIfOpen(block: (Long) -> T): T? {
            val handle =
                accessMutex.withLock {
                    val handle = sessionHandle ?: return null
                    inFlight++
                    handle
                }
            return runWithHandle(handle, block)
        }

        private suspend fun <T> runWithHandle(handle: Long, block: (Long) -> T): T {
            try {
                return withContext(Dispatchers.IO) {
                    block(handle)
                }
            } finally {
                // NonCancellable: see RoundSession.runWithHandle's comment -- a suspending
                // withLock in a finally on an already-cancelled coroutine would be skipped,
                // leaking inFlight and hanging close()'s drain loop forever.
                withContext(NonCancellable) {
                    accessMutex.withLock {
                        inFlight--
                        if (inFlight == 0) {
                            drainSignal?.complete(Unit)
                            drainSignal = null
                        }
                    }
                }
            }
        }
    }

    companion object {
        // The factory is part of the deprecated surface; suppressing here only lets the
        // class construct itself, and does not reopen it to callers.
        @Suppress("DEPRECATION_ERROR")
        suspend fun new(
            authoritySnapshot: () -> Array<JniAccountSpendAuthority> = { emptyArray() }
        ): VotingRustBackend {
            RustBackend.loadLibrary()

            return VotingRustBackend(authoritySnapshot)
        }

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun computeShareNullifierNative(
            voteCommitment: ByteArray,
            shareIndex: Int,
            blind: ByteArray
        ): ByteArray

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun warmProvingCachesNative()

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun configureVotingNative()

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun scheduledShareSubmitAtNative(
            nowSeconds: Long,
            ceremonyStartSeconds: Long,
            voteEndTimeSeconds: Long,
            singleShare: Boolean,
            entropy: ByteArray
        ): Long

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun extractOrchardFvkFromUfvkNative(
            ufvk: String,
            networkId: Int
        ): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getWalletNotesNative(
            walletDbPath: String,
            snapshotHeight: Long,
            networkId: Int,
            accountUuidBytes: ByteArray,
            authority: Array<JniAccountSpendAuthority>
        ): Array<JniNoteInfo>?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun deriveHotkeyRawAddressNative(
            hotkeySeed: ByteArray,
            networkId: Int
        ): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun deriveHotkeyRawAddressForAccountFixtureNative(
            hotkeySeed: ByteArray,
            networkId: Int,
            accountIndex: Int
        ): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun extractNcRootNative(treeStateBytes: ByteArray): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun deriveRoundIdNative(
            createdAtHeight: Long,
            snapshotBlockhash: ByteArray,
            proposalsHash: ByteArray,
            voteEndTime: Long,
            nullifierImtRoot: ByteArray,
            ncRoot: ByteArray
        ): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun extractPcztSighashNative(pcztBytes: ByteArray): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun extractSpendAuthSigNative(
            signedPcztBytes: ByteArray,
            actionIndex: Int
        ): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun verifyWitnessNative(witness: JniWitnessData): Boolean

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun openVotingDbNative(dbPath: String, walletId: String, networkId: Int): Long

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun closeVotingDbNative(dbHandle: Long)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getRoundStateNative(dbHandle: Long, roundId: String): JniRoundState?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun resetVotingSessionStateNative(dbHandle: Long, roundId: String)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun listRoundsNative(dbHandle: Long): Array<JniRoundSummary>

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getBundleCountNative(dbHandle: Long, roundId: String): Int

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun clearRoundNative(dbHandle: Long, roundId: String)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun deleteSkippedBundlesNative(
            dbHandle: Long,
            roundId: String,
            keepCount: Int
        ): Long

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun computeBundleSetupNative(notes: Array<JniNoteInfo>): JniBundleSetupResult?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun setupBundlesNative(
            dbHandle: Long,
            roundId: String,
            notes: Array<JniNoteInfo>
        ): JniBundleSetupResult?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun ensureRoundNative(
            dbHandle: Long,
            roundId: String,
            anchorTreeStateBytes: ByteArray,
            snapshotHeight: Long,
            eaPk: ByteArray,
            ncRoot: ByteArray,
            nullifierImtRoot: ByteArray
        )

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun generateHotkeyNative(
            dbHandle: Long,
            storedSecret: ByteArray
        ): JniVotingHotkey?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun noteInfoArrayFixtureNative(): Array<JniNoteInfo>?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun witnessDataArrayFixtureNative(): Array<JniWitnessData>?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun treeStateFixtureNative(): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun nonEmptyTreeStateFixtureNative(): ByteArray?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun precomputeDelegationPirNative(
            dbHandle: Long,
            torRuntime: Long,
            isCustomServer: Boolean,
            roundId: String,
            bundleIndex: Int,
            pirServerUrl: String,
            pirDepth: Int,
            pirTier0Layers: Int,
            pirTier1Layers: Int,
            pirPolyLen: Int,
            notes: Array<JniNoteInfo>
        ): JniDelegationPirPrecomputeResult?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun precomputePirProofsNative(
            dbHandle: Long,
            torRuntime: Long,
            isCustomServer: Boolean,
            pirServerUrl: String,
            pirDepth: Int,
            pirTier0Layers: Int,
            pirTier1Layers: Int,
            pirPolyLen: Int,
            notes: Array<JniNoteInfo>
        ): JniPirPrecomputeResult?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun precomputeSnapshotBundlesNative(
            dbHandle: Long,
            torRuntime: Long,
            isCustomServer: Boolean,
            roundId: String,
            pirServerUrl: String,
            pirDepth: Int,
            pirTier0Layers: Int,
            pirTier1Layers: Int,
            pirPolyLen: Int,
            notes: Array<JniNoteInfo>
        ): JniSnapshotBundlePrecomputeReport?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun syncVoteTreeNative(
            dbHandle: Long,
            torRuntime: Long,
            isCustomServer: Boolean,
            roundId: String,
            nodeUrl: String
        ): Long

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun resetTreeClientNative(
            dbHandle: Long,
            roundId: String
        ): Boolean

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun storeKeystoneSignaturesNative(
            dbHandle: Long,
            roundId: String,
            signatures: Array<JniKeystoneSignatureInput>
        ): JniKeystoneSignatureBatchResult?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getKeystoneSignaturesNative(
            dbHandle: Long,
            roundId: String
        ): Array<JniKeystoneSignatureRecord>?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun openShareTrackingSessionNative(dbHandle: Long, roundId: String): Long

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun runShareTrackingSessionNative(
            sessionHandle: Long,
            torRuntime: Long,
            isCustomServer: Boolean,
            helperUrls: Array<String>,
            voteEndTimeSeconds: Long
        ): JniShareTrackingRunReport?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun cancelShareTrackingSessionNative(sessionHandle: Long)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun closeShareTrackingSessionNative(sessionHandle: Long)

        @JvmStatic
        @Throws(RuntimeException::class)
        @Suppress("LongParameterList")
        private external fun openRoundSessionNative(
            dbHandle: Long,
            torRuntime: Long,
            roundId: String,
            proposalIds: IntArray,
            proposalOptionCounts: IntArray,
            hotkeySecret: ByteArray?,
            chainEndpoints: Array<String>,
            operationEpoch: Long,
            configuredHelperUrls: Array<String>,
            voteTreeNodeUrls: Array<String>,
            ceremonyStartSeconds: Long,
            voteEndTimeSeconds: Long,
            isCustomServer: Boolean
        ): Long

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun closeRoundSessionNative(sessionHandle: Long)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun cancelRoundSessionNative(sessionHandle: Long)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun setOperationEpochNative(sessionHandle: Long, operationEpoch: Long)

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getRoundPlanNative(sessionHandle: Long): JniRoundPlan?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun setBallotIntentsNative(
            sessionHandle: Long,
            proposalIds: IntArray,
            choices: IntArray
        ): JniRoundPlan?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun runRoundNative(
            sessionHandle: Long,
            torRuntime: Long,
            delegationInputs: JniDelegationInputs?,
            progressListener: RoundDriveProgressListener?,
            authority: Array<JniAccountSpendAuthority>
        ): JniRoundRunReport?

        @JvmStatic
        @Throws(RuntimeException::class)
        private external fun getKeystoneSigningRequestsNative(
            sessionHandle: Long,
            bundleIndices: IntArray,
            authority: Array<JniAccountSpendAuthority>
        ): Array<JniKeystoneSigningRequest>?
    }
}
