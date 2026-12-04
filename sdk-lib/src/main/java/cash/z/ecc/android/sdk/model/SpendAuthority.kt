package cash.z.ecc.android.sdk.model

import java.util.Collections
import java.util.concurrent.atomic.AtomicReference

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
 * provider between the synchronizer and migration SDK for a wallet. An operation already in flight
 * retains the snapshot it captured; an update affects subsequent operations.
 */
fun interface SpendAuthorityProvider {
    /** Returns the current declared capabilities without performing I/O or accessing secrets. */
    fun snapshot(): SpendAuthority
}

/** A thread-safe authority provider that the application updates when its signing capabilities change. */
class MutableSpendAuthorityProvider(
    initial: SpendAuthority = SpendAuthority.NONE
) : SpendAuthorityProvider {
    private val current = AtomicReference(initial)

    override fun snapshot(): SpendAuthority = current.get()

    /** Atomically replaces the declaration used by subsequent operations. */
    fun update(authority: SpendAuthority) {
        current.set(authority)
    }
}
