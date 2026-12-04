package cash.z.ecc.android.sdk.model

import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.map
import java.util.Collections

/**
 * The derived pools for which the application can sign, locally or through an external signer.
 *
 * This is a declaration of signing capability, not a key. Viewing keys, derivation metadata and
 * an account's recorded purpose do not establish this capability. Standalone transparent keys
 * and scripts are not authorized by a derived-pool declaration.
 */
class AccountSpendAuthority(
    pools: Set<TransactionPool>
) {
    /** The derived pools the application's signer supports for this account. */
    val pools: Set<TransactionPool> = Collections.unmodifiableSet(pools.toSet())
}

/**
 * An immutable snapshot of the application's signing capabilities, keyed by wallet account.
 *
 * An absent account or pool grants no authority. Declare only capabilities the application's
 * software or external signer actually supports. No spending keys or seeds are needed.
 */
class SpendAuthority(
    accounts: Map<AccountUuid, AccountSpendAuthority>
) {
    private val held =
        accounts.entries.associate { (account, authority) ->
            AccountUuid.new(account.value.copyOf()) to authority
        }

    /** A defensive copy of the declared accounts; changing UUID bytes cannot change this snapshot. */
    val accounts: Map<AccountUuid, AccountSpendAuthority>
        get() =
            Collections.unmodifiableMap(
                held.entries.associate { (account, authority) ->
                    AccountUuid.new(account.value.copyOf()) to authority
                }
            )

    /** Returns the declared authority for [account], or `null` when it has none. */
    fun account(account: AccountUuid): AccountSpendAuthority? = held[account]

    companion object {
        /** A snapshot that authorizes nothing; all received value is watch-only. */
        val NONE = SpendAuthority(emptyMap())
    }
}

/**
 * Supplies one immutable signing-capability snapshot per wallet operation.
 *
 * Implementations must be thread-safe and must not prompt for or retrieve secrets. Share the same
 * provider between the synchronizer, coordinator, migration SDK and voting SDK for a wallet.
 * An operation already in flight retains its captured snapshot; an update affects subsequent operations.
 * Creating transactions or an unsigned PCZT from a saved proposal also requires the current declaration
 * for its actual input pools. Supplying a spending key does not override this SDK policy.
 * Balance publications validate the query's captured declaration. Providers with [updates] notifications
 * refresh even stopped wallets; changing a snapshot-only provider does not schedule a refresh.
 */
fun interface SpendAuthorityProvider {
    /** Returns the current declared capabilities without performing I/O or accessing secrets. */
    fun snapshot(): SpendAuthority

    /**
     * Signals declaration changes, independently of scanning. Custom mutable providers must override
     * this with a flow that signals on collection and after updates. Static providers need not override it.
     * Mutable implementations must serialize updates and snapshots on this provider's monitor.
     */
    val updates: Flow<Unit> get() = emptyFlow()
}

/** A thread-safe authority provider that the application updates when its signing capabilities change. */
class MutableSpendAuthorityProvider(
    initial: SpendAuthority = SpendAuthority.NONE
) : SpendAuthorityProvider {
    private var current = initial
    private val revision = MutableStateFlow(0L)
    internal val generation: Long get() = revision.value

    override fun snapshot(): SpendAuthority = synchronized(this) { current }

    override val updates: Flow<Unit> = revision.map { Unit }

    /** Atomically replaces the declaration used by subsequent operations. */
    fun update(authority: SpendAuthority) {
        synchronized(this) {
            current = authority
            revision.value += 1
        }
    }
}
