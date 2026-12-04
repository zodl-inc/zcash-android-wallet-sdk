# Declaring signing capabilities

A viewing key describes what a wallet can see, not what the application can sign.
Balances, input selection, migration, and voting use the application's explicit,
non-secret capability declaration. An absent account or pool grants nothing.
Account purpose, derivation metadata, and database flags do not grant authority.

Create one provider for a wallet and share it with its synchronizer,
`WalletCoordinator`, `OrchardMigrationSdk`, and `VotingSdk`:

```kotlin
val authority = MutableSpendAuthorityProvider()

// Obtain accountUuid from the account returned by this wallet's account API.
// Declare only pools the selected software or external signer actually supports.
authority.update(
    SpendAuthority(
        mapOf(
            accountUuid to AccountSpendAuthority(
                setOf(TransactionPool.ORCHARD, TransactionPool.IRONWOOD)
            )
        )
    )
)
```

Pass `spendAuthorityProvider = authority` to the relevant factory or coordinator.
Factories default to an empty declaration. Omitting the provider therefore makes
received funds watch-only and prevents new spending proposals.

If account UUIDs are not known yet, start with an empty provider. Open and scan the
wallet, obtain accounts from its account APIs, and then declare the supported pools
for their returned UUIDs. Creating or importing an account does not grant signing
capability. The gift-card redeemer explicitly authorizes its disposable software
account because it owns that card's signing seed.

When an external signer connects, disconnects, or changes supported pools, replace
the declaration with `authority.update(...)`. Use `SpendAuthority.NONE` to revoke
all capabilities. Updating the provider does not retrieve a seed or spending key.
Each operation captures one snapshot; a running operation retains that snapshot,
and subsequent operations see the replacement. Balance refreshes use the current
snapshot. Both synchronizers observe mutable-provider updates and refresh balances
even when scanning and polling are stopped. A result from an obsolete declaration
cannot overwrite a newer balance publication. The summary query uses exactly the
snapshot checked for publication; it does not independently query the provider again.
Closing the synchronizer cancels its observer. Custom mutable providers must implement
`updates`, signaling on collection and after changes, and serialize updates and snapshots
on the provider's monitor. The default empty notification flow is for static providers.
Changing an externally backed snapshot-only provider affects subsequent reads, but
does not automatically refresh a stopped wallet. Rebuild voting delegation
pipelines after a capability change.

## Creating from saved proposals

The SDK applies an additional policy at each new `createProposedTransactions` and
`createPcztFromProposal` call: the current provider must authorize the proposal's
actual input pools for its account. The transaction path identifies that account
from the explicitly supplied spending key; supplying that key does not override
the provider. The PCZT path checks the supplied account without retrieving secrets.
Standalone transparent inputs are not supported by derived-pool authority.

Revoking a required input pool or account therefore prevents creation from a saved
proposal. Revoking an unrelated account or a pool used only for outputs does not.
No proposal revision or persistent invalidation record is involved. This is SDK
policy, not a librustzcash security requirement: librustzcash can execute an old
proposal with actual signing keys and can construct an unsigned PCZT without
spending authority. Already-running creation retains its captured snapshot.

Use wallet account UUIDs, not ZIP 32 account indexes. An external signer can be
declared without passing its secrets or classifying the account as software-owned.
Derived transparent authority does not authorize standalone public keys or scripts.
The SDK does not enable transparent-key import.

## Reading balances

`WalletBalance.available` is authorized and spendable. `watchOnly` is value outside
the declaration, including unconfirmed value. `pending` contains only authorized
value awaiting confirmations or witnesses. `total` includes `watchOnly` and excludes
`locked`; add `locked` explicitly when a display should include reserved inputs.

`AccountBalance.unshielded` remains the inclusive transparent aggregate.
`unshieldedPoolBalance` excludes standalone scripts. `scriptBalances` contains the
disjoint balances for those scripts, keyed by canonical `ScriptAddress` values from
Rust. Do not add the breakdown to `unshielded` again. The transparent aggregate
includes locked value; the structured buckets' `total` follows `WalletBalance` and
does not.

Slipstream's pool-agnostic recovery net is displayed as unclassified watch-only
value until a normal per-pool summary is available. It does not establish spendable
value for any pool.
