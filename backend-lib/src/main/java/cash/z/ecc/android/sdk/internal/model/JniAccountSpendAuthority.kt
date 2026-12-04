package cash.z.ecc.android.sdk.internal.model

import androidx.annotation.Keep

/** Non-secret capability declaration. Rust validates account identifiers and pool codes. */
@Keep
class JniAccountSpendAuthority(
    val accountUuid: ByteArray,
    val pools: IntArray
)
