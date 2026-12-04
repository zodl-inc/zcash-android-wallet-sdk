package cash.z.ecc.android.sdk.model

import cash.z.ecc.android.sdk.internal.model.JniAccountBalance

/**
 * Balances of an account under the query's declared signing capabilities.
 *
 * [unshielded] includes every transparent bucket, including [scriptBalances] and locked value.
 * [unshieldedPoolBalance] excludes scripts; each [scriptBalances] entry is disjoint from it.
 * Do not add script totals to [unshielded] again.
 */
data class AccountBalance(
    val sapling: WalletBalance,
    val orchard: WalletBalance,
    val ironwood: WalletBalance,
    val unshielded: Zatoshi,
    val unshieldedPoolBalance: WalletBalance = WalletBalance(Zatoshi(0), Zatoshi(0), Zatoshi(0)),
    val scriptBalances: Map<ScriptAddress, WalletBalance> = emptyMap()
) {
    companion object {
        fun new(jni: JniAccountBalance): AccountBalance =
            AccountBalance(
                sapling =
                    WalletBalance(
                        available = Zatoshi(jni.saplingVerifiedBalance),
                        changePending = Zatoshi(jni.saplingChangePending),
                        valuePending = Zatoshi(jni.saplingValuePending),
                        locked = Zatoshi(jni.saplingLockedBalance),
                        watchOnly = Zatoshi(jni.saplingWatchOnlyBalance)
                    ),
                orchard =
                    WalletBalance(
                        available = Zatoshi(jni.orchardVerifiedBalance),
                        changePending = Zatoshi(jni.orchardChangePending),
                        valuePending = Zatoshi(jni.orchardValuePending),
                        locked = Zatoshi(jni.orchardLockedBalance),
                        watchOnly = Zatoshi(jni.orchardWatchOnlyBalance)
                    ),
                ironwood =
                    WalletBalance(
                        available = Zatoshi(jni.ironwoodVerifiedBalance),
                        changePending = Zatoshi(jni.ironwoodChangePending),
                        valuePending = Zatoshi(jni.ironwoodValuePending),
                        locked = Zatoshi(jni.ironwoodLockedBalance),
                        watchOnly = Zatoshi(jni.ironwoodWatchOnlyBalance)
                    ),
                unshielded = Zatoshi(jni.unshieldedBalance),
                unshieldedPoolBalance = WalletBalance.new(jni.unshieldedPoolBalance),
                scriptBalances =
                    jni.scriptBalances.associate { ScriptAddress(it.address) to WalletBalance.new(it.balance) }
            )
    }
}
