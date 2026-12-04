package cash.z.ecc.android.sdk.model

import cash.z.ecc.android.sdk.internal.model.JniAccountBalance
import cash.z.ecc.android.sdk.internal.model.JniPoolBalance
import cash.z.ecc.android.sdk.internal.model.JniScriptBalance
import org.junit.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotNull

class AuthorityBalanceTest {
    @Test
    fun watch_only_is_in_total_but_not_pending_or_available_and_locked_stays_excluded() {
        val balance = WalletBalance(Zatoshi(1), Zatoshi(2), Zatoshi(3), Zatoshi(4), Zatoshi(5))

        assertEquals(Zatoshi(11), balance.total)
        assertEquals(Zatoshi(5), balance.pending)
        assertEquals(Zatoshi(1), balance.available)
        assertEquals(Zatoshi(4), balance.locked)
    }

    @Test
    fun transparent_aggregate_and_script_breakdown_do_not_double_count() {
        val jni =
            JniAccountBalance(
                accountUuid = ByteArray(16),
                saplingVerifiedBalance = 0,
                saplingChangePending = 0,
                saplingValuePending = 0,
                saplingLockedBalance = 0,
                orchardVerifiedBalance = 0,
                orchardChangePending = 0,
                orchardValuePending = 0,
                orchardLockedBalance = 0,
                ironwoodVerifiedBalance = 0,
                ironwoodChangePending = 0,
                ironwoodValuePending = 0,
                ironwoodLockedBalance = 0,
                unshieldedBalance = 30,
                saplingWatchOnlyBalance = 5,
                unshieldedPoolBalance = JniPoolBalance(2, 0, 0, 1, 7),
                scriptBalances = arrayOf(JniScriptBalance("rust-validated-script", JniPoolBalance(3, 0, 0, 2, 15)))
            )
        val balance = AccountBalance.new(jni)
        val script = balance.scriptBalances.values.single()

        assertEquals(Zatoshi(30), balance.unshielded)
        assertEquals(Zatoshi(9), balance.unshieldedPoolBalance.total)
        assertEquals(Zatoshi(18), script.total)
        assertEquals(
            Zatoshi(30),
            balance.unshieldedPoolBalance.total + balance.unshieldedPoolBalance.locked + script.total + script.locked
        )
        assertEquals(Zatoshi(15), script.watchOnly)
        assertEquals(Zatoshi(5), balance.sapling.watchOnly)
        assertEquals(Zatoshi(0), balance.sapling.available)
    }

    @Test
    fun balance_primary_constructor_arities_match_the_rust_descriptors() {
        val longType = Long::class.javaPrimitiveType!!
        assertNotNull(JniPoolBalance::class.java.getConstructor(*Array(5) { longType }))
        assertNotNull(JniScriptBalance::class.java.getConstructor(String::class.java, JniPoolBalance::class.java))
        assertNotNull(
            JniAccountBalance::class.java.getConstructor(
                ByteArray::class.java,
                *Array(16) { longType },
                JniPoolBalance::class.java,
                Array<JniScriptBalance>::class.java
            )
        )
    }
}
