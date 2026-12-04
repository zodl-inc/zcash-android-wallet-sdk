package cash.z.ecc.android.sdk.internal.model

import androidx.annotation.Keep

/** Disjoint balance buckets returned by Rust. */
@Keep
class JniPoolBalance(
    val available: Long,
    val changePending: Long,
    val valuePending: Long,
    val locked: Long,
    val watchOnly: Long
)

/** A standalone P2SH address and its disjoint balance, validated and encoded by Rust. */
@Keep
class JniScriptBalance(
    val address: String,
    val balance: JniPoolBalance
)
