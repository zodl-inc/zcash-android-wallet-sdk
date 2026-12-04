package cash.z.ecc.android.sdk.model

/** A canonical standalone P2SH address returned by the Rust wallet backend. */
class ScriptAddress internal constructor(
    val encoding: String
) {
    override fun equals(other: Any?): Boolean = other is ScriptAddress && encoding == other.encoding

    override fun hashCode(): Int = encoding.hashCode()

    override fun toString(): String = "ScriptAddress(redacted)"
}
