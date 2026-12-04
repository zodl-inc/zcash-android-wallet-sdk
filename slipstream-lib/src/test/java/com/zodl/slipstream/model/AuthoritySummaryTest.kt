package com.zodl.slipstream.model

import cash.z.ecc.android.sdk.internal.model.JniPoolBalance
import cash.z.ecc.android.sdk.internal.model.JniScriptBalance
import org.junit.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotNull

class AuthoritySummaryTest {
    @Test
    fun watch_only_is_visible_without_becoming_spendable_or_including_locked_value() {
        val balance = SlipstreamPoolBalance(1, 2, 3, 4, 5)

        assertEquals(11L, balance.total)
        assertEquals(1L, balance.spendableValue)
        assertEquals(4L, balance.lockedValue)
        assertEquals(5L, balance.watchOnlyValue)
    }

    @Test
    fun summary_primary_constructors_match_the_rust_descriptors() {
        val longType = Long::class.javaPrimitiveType!!
        val poolType = SlipstreamPoolBalance::class.java
        assertNotNull(poolType.getConstructor(*Array(5) { longType }))
        assertNotNull(
            SlipstreamAccountBalance::class.java.getConstructor(
                ByteArray::class.java,
                poolType,
                poolType,
                poolType,
                longType,
                JniPoolBalance::class.java,
                Array<JniScriptBalance>::class.java
            )
        )
    }
}
