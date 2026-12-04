package cash.z.ecc.android.sdk.internal

import cash.z.ecc.android.sdk.model.MutableSpendAuthorityProvider
import cash.z.ecc.android.sdk.model.SpendAuthority
import cash.z.ecc.android.sdk.model.SpendAuthorityProvider
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch

/**
 * Wallet-local ordering of authority-sensitive reads and their non-suspending publication.
 * Publication shares the provider's update monitor, not the native database's execution lock.
 */
internal class AuthorityBalanceGate(
    private val provider: SpendAuthorityProvider
) {
    private var nextRead = 0L
    private var published = 0L

    /** The query must use [authority] verbatim, without asking the provider for another snapshot. */
    class Read internal constructor(
        val authority: SpendAuthority,
        internal val revision: Long?,
        internal val sequence: Long
    )

    fun capture(): Read =
        synchronized(provider) {
            Read(provider.snapshot(), (provider as? MutableSpendAuthorityProvider)?.generation, ++nextRead)
        }

    fun publish(read: Read, action: () -> Unit): Boolean =
        synchronized(provider) {
            val current = provider.snapshot()
            val revision = (provider as? MutableSpendAuthorityProvider)?.generation
            val sameAuthority =
                read.authority.accounts.mapValues { it.value.pools } == current.accounts.mapValues { it.value.pools }
            if (read.revision != revision || !sameAuthority || read.sequence < published) {
                false
            } else {
                published = read.sequence
                action()
                true
            }
        }

    fun observe(scope: CoroutineScope, refresh: suspend () -> Unit) =
        scope.launch {
            provider.updates.collectLatest {
                try {
                    refresh()
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    Twig.warn { "Unable to refresh balances after a signing capability update" }
                }
            }
        }
}
