# Changelog

All notable changes to this library will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this library adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `SpendAuthority`, `AccountSpendAuthority`, `SpendAuthorityProvider`, and
  `MutableSpendAuthorityProvider` declare signing capabilities without passing spending keys.
  Missing accounts and pools grant no authority. Derived-pool declarations do not authorize
  standalone transparent keys or scripts. Custom mutable providers must override
  `SpendAuthorityProvider.updates` to signal on collection and after changes, and serialize
  updates and snapshots on the provider's monitor;
  `MutableSpendAuthorityProvider` handles both. Static providers need no changes.
- `WalletBalance.watchOnly` reports funds outside the declared signing capabilities.
  It is included in `total`, but not in `available` or `pending`; `total` still excludes
  `locked`. `AccountBalance.unshieldedPoolBalance` and `scriptBalances` expose disjoint
  transparent and standalone-script buckets. `unshielded` remains the inclusive aggregate;
  do not add the breakdown to it again.

### Changed
- `Synchronizer.new`/`newBlocking`, `SlipstreamSynchronizer.new`, `WalletCoordinator`,
  `OrchardMigrationSdk.new`, and `VotingSdk.new` accept `spendAuthorityProvider`.
  Share one provider across these APIs for a wallet. The default authorizes nothing:
  existing Kotlin factory call sites still compile, but must declare each account's supported pools to
  obtain spendable balances or create spending proposals. Viewing keys, account purpose,
  and derivation metadata no longer imply spending capability. Update the provider when
  signer availability changes; each operation retains its captured snapshot.
  Both synchronizers refresh published balances after mutable-provider updates even while
  stopped, and discard results captured before a newer authority generation.
  Java factory callers must supply the new provider argument explicitly.
- `Synchronizer.createProposedTransactions` and `createPcztFromProposal` require the
  current provider to authorize the saved proposal's actual input pools for its account.
  Supplying a spending key does not override this SDK policy; an unsigned PCZT is also gated.
  Revoke a required account or input pool to prevent subsequent creation calls. Changes to
  unrelated accounts and output-only pools do not invalidate the proposal.
- Balance constructors append fields with Kotlin defaults: `WalletBalance.watchOnly`,
  `AccountBalance.unshieldedPoolBalance`/`scriptBalances`, `SlipstreamPoolBalance.watchOnlyValue`,
  and `SlipstreamAccountBalance.unshieldedPoolBalance`/`scriptBalances`. Java callers constructing
  these models directly must supply those final arguments; reading existing properties needs no edit.
- `AccountPurpose` is deprecated. `AccountImportSetup.purpose` remains accepted as legacy
  metadata and grants no authority. Declare capabilities through `SpendAuthorityProvider`
  instead; optional seed fingerprint and account index must be supplied together.
- Voting note selection, delegation preparation, and cached signing requests require
  declared Ironwood capability for the selected account. A capability change invalidates
  cached delegation pipelines; drive delegation again before requesting signatures.
- Slipstream's pool-agnostic recovery balance is reported in `orchard.watchOnlyValue`,
  not `orchard.spendableValue`; it does not establish pool-specific spendability.
- `GiftCardRedeemer.Balance.pending` includes shielded value awaiting a balance refresh
  under the card's explicit signing-capability declaration, as well as confirmations and
  witnesses. Such funds are reported as pending, not as an empty or immediately redeemable card.

### Fixed
- Balance queries and publication use the same captured signing-capability declaration,
  including custom providers that change away from and back to that declaration during a read.
  No call-site edits are needed.
- Slipstream balance refreshes cannot recreate an erased wallet after the synchronizer closes.
  No call-site edits are needed.
- `Synchronizer` accepts anchor-recovery scan ranges, allowing usable spending anchors
  to be restored after rewinds, account imports, and chain-tip advances. No call-site edits are needed.

## [8.2.0] - 2026-11-30

### Added
- `VotingSdk.deriveRoundId(createdAtHeight, snapshotBlockhash, proposalsHash, voteEndTime, nullifierImtRoot,
  ncRoot)` recomputes a vote round id the way the vote chain derives it (Poseidon over the round's creation height,
  snapshot blockhash, proposals hash, vote end time and the two tree roots) and returns the 32-byte id. A wallet
  compares it with the round id a vote server reported, so a server cannot show different ballot content under a
  signed round id. Throws when an argument is not 32 bytes, the height or end time is negative, or a root is not a canonical Pallas field element.
  Any custom `VotingSdk` implementation or test fake must now provide this method.
- Several OHTTP relays per network. A network's `relayUrl` in `Ohttp.configure` may list relays separated by
  `,` (each entry after the first starting `https://`, at most 8), for example
  `https://relay-a.example/relay,https://relay-b.example/relay`; any other value is one relay, as before. The
  first relay is the stable one: `OhttpCodec.relayUrlFor` returns it, and it identifies the route for health and
  the relay pause of the DNS fallback. Every request is posted to the relay `zodl-ohttp-client` chooses for it
  (each relay an equal share; a relay that failed lately or is paused by a `Retry-After` is passed over), and its
  outcome is reported back. A streamed answer that runs into the caller's own deadline is not counted against its
  relay. The signed key configuration is fetched through the first relay, then through the
  others in list order, then from DNS. A request moves to another relay once, and only when nothing of it was
  sent: the relay was paused before posting, or the sender marked the failure as one before the request left
  (the direct sender does, for a failure while connecting; a sender that does not mark, the Tor one included,
  never has its request moved). Never after an outer status or once its body may have left. With one relay
  nothing changes.
  After a relay's hold ends, one request at a time probes it (`zodl-ohttp-client` 2.3.0); the transport draws
  a relay only for a request it will send (sealed, within its time) and passes over the relays it has paused
  itself (its Tor pauses included, which the native selector does not see), so a probe is never drawn and then
  dropped. When no relay of the list can take the request now, it fails locally and nothing is sent. An outer
  refusal about the request itself (`400`, `409`, `413`, `415`, `422`, `426`) is reported as answered, which ends
  the relay's probe; the request is still not sent again. Every request carries the probe token of its own choice
  (a move to another relay included) to its report, so that a late report never ends a newer probe.
- `OhttpCodec.relaysFor`, `chooseRelayFor`, `chooseRelayWhere` (with a set of ineligible relays, returning an
  `OhttpRelayChoice` of the relay and its probe token), `noteRelayFailure` and `noteRelaySuccess` (with the probe
  token), `noteRelayAnswered`, `relayStatusFailsOver` and `relayStatusAnswered`,
  with defaults for a single relay, so an implementation of its own still compiles. `RustOhttpTool` implements
  them natively (`nativeRelaysFor`, `nativeChooseRelayFor`, `nativeChooseRelayForWhere`, `nativeRelayNoteFailure`,
  `nativeRelayNoteSuccess`, `nativeRelayNoteAnswered`, `nativeRelayStatusFailsOver`, `nativeRelayStatusAnswered`),
  sharing the relay selector with the Slipstream engine.
- A key configuration fetch that began before the cached key was dropped (after an outer `400`/`422`) or
  replaced no longer brings the dropped key back or replaces the newer one: the transport caches a fetched key
  only if the cache did not change while it was fetched, and otherwise uses the key cached meanwhile (or the
  fetched one for that call alone).
- `OhttpResponseTooLargeException` (`co.electriccoin.lightwallet.client`, an `OhttpException`): a relay answer
  larger than the sealed response cap. A size limit of this client, it does not count against the relay. The Tor
  sender raises it too for a sealed answer past the cap, which it used to cut short (the answer then failed to
  open).

- OHTTP relay weights (`zodl-ohttp-client` 2.5.0 and later). `OhttpNetworkConfiguration` takes an optional
  `relayWeightsPublicKey` (default `""`): the key the gateway's relay weights block, carried in its signed key
  configuration, is signed with (64 hex digits, trimmed and lower-cased like `signingPublicKey`). With a key, a
  valid block sets the shares of the network's relays while it is valid; without one nothing changes.
  `Ohttp.configure` throws `IllegalArgumentException` naming the network and `relay_weights_pubkey` (never the
  value) for a malformed key, the network's own signing key, or a key of the other network (its signing or relay
  weights key). `Ohttp.relayWeightsBlockId(isTestnet)`
  returns the id of the block in force, or `""` for the app's own shares, for a diagnostics screen.
- The gateway's third-party host list. The vote and PIR servers the OHTTP gateway forwards to (reached under
  their own name) are no longer compiled into the SDK twice (Rust and Kotlin): the gateway publishes them
  (`GET /ohttp-gateway/v1/third-party-hosts`, over OHTTP), `zodl-ohttp-client` 2.1.0 holds the list, and the
  SDK starts from one compiled list (`ohttp_hosts.rs`) until the gateway's own was fetched. The list is kept
  in memory per network, and a failed fetch keeps the list held. It is fetched only through OHTTP, on the route of the request that needs it (over Tor when that request
  rides Tor), and never refreshes by itself.
- `OhttpHttpClient.refreshThirdPartyHosts()` runs one refresh of the list when one is due.
- `OhttpCodec` gains the list's calls (`thirdPartyCarriedAuthority`, `thirdPartyRefreshBeforeRefusing`,
  `thirdPartyIsRefreshing`, `thirdPartyNoteAnswer`, `thirdPartyBeginRefresh`), with defaults that carry nothing,
  so an implementation of its own still compiles.

### Changed
- `Synchronizer.progress` on the Slipstream synchronizer now climbs from 0 to 100% during a catch-up of more
  than 100 blocks. Before, it read a constant 100% for the whole catch-up of a wallet that was synced when it was last
  closed. It can still read 100% after the engine opens (a new synchronizer, for example after a restart) until the
  engine's first scheduling round, then drops to a low number, and it can start again from 0 for the next catch-up,
  so a client must not assume the value only rises. A catch-up of 100 blocks or fewer, a restore and an import are
  unchanged. It comes with `zodl-slipstream` 0.7.0.
- A voting session with Tor off and predefined servers leaves out the chain, helper, vote-tree-node and PIR
  servers the gateway's host list does not carry, and the open fails only when a kind is left without any (it
  failed when any server was not carried). Every request of the session is checked against the list again,
  after at most one refresh, and a `403 unknown authority` answer for a listed host asks for a refresh.
  `VotingDbSession.openRoundSession`, `VotingShareTrackingSession.run`, `syncVoteTree`,
  `precomputeDelegationPir`, `precomputePirProofs` and `precomputeSnapshotBundles` refresh the list first when the
  call is on that route. A voting server on a
  port other than 443, or with an `http://` URL, is refused through OHTTP. Tor-on, custom-server and OHTTP-off
  routes are unchanged.
- `OhttpHttpClient.execute` and `executeStreaming` throw `OhttpUnsupportedHostException`
  (`co.electriccoin.lightwallet.client`), before anything is sent, for a host the gateway does not carry (after at
  most one refresh of the list, which a running refresh of another caller can delay by up to 10 s). In 8.1.1 they
  threw `IllegalStateException` ("No OHTTP proxy for: ...") for such a host. The vote and PIR hosts that 8.1.1
  compiled in are now refused unless the gateway lists them. A host that is not carried is never reached directly.
- `OhttpHttpClient.canHandle` asks the gateway's list as it is (a fixed destination, or a carried host on `https`
  and port 443, the only form `execute` admits) and fetches nothing.
- `zodl-ohttp-client` 2.6.0 (its CHANGELOG, sections "2.0.0" to "2.6.0"), and `zodl-slipstream` 0.7.0 (from crates.io) built on it. Every
  Zodl client now sends the OHTTP relay the same headers, so they no longer tell the relay which client sent a request: the encapsulated request carries
  `Content-Type`, `Accept`, `Accept-Encoding: identity`, `Accept-Language: en` and `User-Agent: zodl-ohttp/1`,
  and the key configuration fetch `Accept: application/json`, `Accept-Encoding: identity`, `Accept-Language: en`
  and the same `User-Agent` (the DNS-over-HTTPS lookups the same, with `Accept: application/dns-json`); both
  gain `Accept-Language: en`. The transport sends the native core's header lists (`OhttpProfileInfo`) as they
  are instead of adding headers of its own. A relay weights key of the other network is refused naming
  `relay_weights_pubkey` (see Added).
- `Ohttp.configure` checks relay URLs by `zodl-ohttp-client` 2.0's stricter rules and throws
  `IllegalArgumentException` for a relay on the gateway host, non-ASCII text (write a host in its `xn--` form),
  an encoded `/` or `\` (`%2F`, `%5C`), an empty path segment (`//`) or a `%` not followed by two hex digits;
  two spellings of one relay (`https://h/relay` and `https://h:443/relay/`) for mainnet and testnet are refused
  as shared. A gateway host written as a numeric alias of an IPv4 address, and a relay whose host is an IPv6
  literal embedding the gateway's IPv4 address, are refused too. The relay URL is used in its canonical form, which `OhttpCodec.relayUrlFor` returns: one trailing
  `/` removed, the host in lower case, no `:443`, dot segments resolved.
- `OhttpCompletion.Refused.detail` is the size of the refusal's body, `<N bytes>` (empty for none), never its
  text, and `OhttpCompletion.WrongMediaType.contentType` a fixed media type or `<not a media type>` (both quoted
  the relay's body or header as received).
- The exceptions of `DirectOhttpSender` and of the Tor sender for a relay answer other than 200 give the status
  and the size of the body (`Relay/gateway returned HTTP 503: <N bytes>`), never its text (they quoted up to 200
  characters of it), so their messages can be logged. `OhttpSender.refusalDetail(bytesRead)` renders it.
- An outer `400` or `422` (the gateway could not open the request, e.g. after a key rotation) is no longer
  answered by refetching the key configuration and posting the request again: the cached key is dropped, so
  that the next request fetches it afresh, and the call fails with that status (gRPC `UNAVAILABLE`). An outer
  status, which anything between the client and the gateway can write, does not prove that the request did
  not run, and a `SendTransaction` must not run twice. Requests already sealed to a rotated key may fail
  once. `OhttpCompletion.RefetchKeyConfig` documents the same rule.

### Removed
- `OHTTP_PROXY_ALLOWED_HOSTS` and `isOhttpProxyAllowedHost` (internal): ask the list instead.

### Migration
- Check the relay URLs you pass to `Ohttp.configure` against the `zodl-ohttp-client` 2.0 rules above; one
  that ends in `/relay/` keeps working.
- A caller that relied on the SDK sending a request again after an outer `400`/`422` retries at its own level,
  where it knows whether the request may run twice.
- An app that sends its own requests through `OhttpHttpClient` handles `OhttpUnsupportedHostException`: a host
  the gateway does not carry is refused, never reached another way. For a voting server, try the next one.

### Fixed
- The Slipstream engine's background resubmission no longer resends ZIP 318 migration transactions
  (preparations and transfers). Only the migration broadcaster sends them, over the migration's own
  `NetworkPrivacyOptions.useTor` choice. Before, a migration transaction that stayed unmined could be
  resent over the app-wide Tor setting, so with migration Tor on and app-wide Tor off it went directly to
  the lightwalletd server, which could link the user's IP to that pool crossing. A migration transaction that a
  server accepted and that later drops out of the mempool is therefore not sent again by the engine: it stays
  pending until it expires. Sending it again through the migration broadcaster is planned for a later release.
- `Synchronizer.enhanceTransaction` on the Slipstream engine now decrypts a transaction whose raw bytes the
  wallet already stores (one it created or broadcast) from those bytes, with no `GetTransaction` request.
  Before, the lookup of the exact txid used the app-wide Tor setting, so calling it right after a migration
  transfer sent over Tor revealed the user's IP next to that transfer. No change at call sites.

## [8.1.1] - 2026-11-25

### Fixed
- With Tor off, the app's own requests to six production vote servers (`svote.zcashlabs.com`,
  `207-180-214-226.sslip.io`, `vote.atlasstaking.com`, `zvote.polkachu.com`, `zvote.cros-nest.net`,
  `vote.infra.cypherpunk.com`) were refused by the OHTTP client: 8.1.0 added them to the voting route's host
  list in the Rust backend but not to the Kotlin one. Both lists now carry every vote and PIR host, and a test
  keeps them in step.
- A send no longer fails at once with "database is locked" when the synchronizer commits to the wallet database
  while the transaction is being created. The wallet connection that creates and stores a transaction now starts
  it with the write lock, so its existing 15 s busy timeout applies. Read-only calls such as the wallet summary
  keep their deferred transactions and still run next to a writer (PRO-502).
- With the Slipstream synchronizer, a sent transaction that was mined while the synchronizer was
  stopped no longer shows `TransactionState.Expired` once the chain tip passes its expiry height on
  resume. An unmined transaction now becomes `Expired` only after the wallet has scanned up to its
  expiry height; the `expired_unmined` flag of `v_transactions`, which can read true above an
  unscanned gap, is no longer used for it. The transaction list picks up a mined height recorded
  by the scan without a relaunch. No change is needed at call sites.

## [8.1.0] - 2026-11-16

The OHTTP configuration moves from the SDK build to the app at runtime. This changes the public API and the
published artifacts carry no configuration: the app installs it with `Ohttp.configure` at startup (see Added).

### Added
- `cash.z.ecc.android.sdk.Ohttp.configure(OhttpConfiguration?)`: the app installs the OHTTP configuration of
  mainnet and testnet once at startup, before it creates a `Synchronizer` or uses any other OHTTP API. Each
  network is an `OhttpNetworkConfiguration(gatewayHost, relayUrl, keysDnsName, signingPublicKey)` (package
  `co.electriccoin.lightwallet.client.model`) or null for OHTTP off. The configuration is set once per process
  and the call is thread-safe: the first successful call wins (null too), an equal one later changes nothing,
  a different one throws `IllegalStateException`. Values are trimmed and the host names lower-cased, then checked
  by `zodl-ohttp-client` 1.0; a refused value throws `IllegalArgumentException` naming the network, the field
  and the rule, never the value, and nothing is installed. `toString` of the configuration shows only which
  values are set. `Ohttp.configuration` and `Ohttp.isOn(isTestnet)` read it back.
- `Throwable.proposalTooLargeReason()`, in `cash.z.ecc.android.sdk.exception`, returns the
  `TransactionEncoderException.ProposalTooLargeException` for a failure caused by a transaction
  that would spend too many notes to fit in a block, and `null` for any other failure.
  `Synchronizer.createProposedTransactions` and `Synchronizer.createPcztFromProposal` still fail
  for such a transaction with exactly the exception, message and cause they always have; use this
  to tell the case apart. No existing call site changes.
- `Proposal.totalPaymentAmount()`: the sum of the proposal's payments to recipients, excluding
  fee and change, as a `Zatoshi`. A proposal whose payments would be negative is corrupt and is
  rejected with `IllegalArgumentException` by `Proposal.fromUnsafe` / `Proposal.fromByteArray`;
  the amount is never clamped to zero.
- `Zatoshi.toZecExact(): BigDecimal` (in `cash.z.ecc.android.sdk.ext`), the exact ZEC value of a
  `Zatoshi`: scale 8, no rounding, so `Zatoshi(123_456_789).toZecExact()` is `1.23456789`. Use it
  for arithmetic and comparisons on ZEC amounts. `convertZatoshiToZec` is a display helper that by
  default rounds to 6 fraction digits (`HALF_EVEN`), so it can return more than the zatoshi value
  it came from (`1.23456789` becomes `1.234568`).
- `Zip317.marginalFee()`, a `suspend` function returning the ZIP 317 marginal fee (5,000
  zatoshi) as a `Zatoshi`, read from librustzcash through the Rust backend so that apps do not
  restate it. It is safe to call from any dispatcher, including the main one: the first call
  loads the native library if nothing has yet without blocking the caller, and the value is
  cached for later calls.
- `TransactionSizeBound` (in `cash.z.ecc.android.sdk.model`): limits each transaction of a
  proposal below what consensus allows, by estimated serialized size (`maxBytes`), shielded
  actions after padding (`maxShieldedActions`, the ZIP 218 measure), actions per pool
  (`maxSaplingActions`, `maxOrchardActions`, `maxIronwoodActions`; `0` forbids the pool),
  transparent inputs and outputs, and shielded payment outputs. Every cap is nullable (no cap);
  `TransactionSizeBound.CONSENSUS` caps nothing. `intersect(other)` combines bounds, e.g. a
  relay's, the device's and a signer's. `TransactionSizeBound.forProvingMemory(availableBytes)`
  caps shielded actions so that proving fits in that memory (about 550 MiB plus 20 MiB per
  action, at most 75 and at least `MIN_PROVING_ACTIONS`, 16, actions); which memory figure to pass
  is the app's decision, and an app that needs a lower cap intersects one. The counts are computed
  by the Rust backend and match the transaction that is built; the byte limit holds each
  transaction of a multi-transaction proposal (such as a send to a TEX address) on its own. A
  later release of the backend counts shielded actions conservatively instead (each spend and
  output plus the padding minimum), so the same cap will then admit about two fewer notes per
  pool: treat a cap of N actions as about N − 2 notes.
- `Synchronizer.proposeTransfer`, `proposeSendMax`, `proposeFulfillingPaymentUri`,
  `createProposedTransactions` and `createPcztFromProposal`, and `Broadcaster.createProposedTransactions`,
  take an optional `sizeBound: TransactionSizeBound`, defaulting to `TransactionSizeBound.CONSENSUS`,
  on both the SDK and Slipstream synchronizers. A proposal over the bound fails with
  `TransactionEncoderException.ProposalTooLargeException`; creating transactions or a PCZT from a
  proposal over the bound fails before anything is built, and `proposalTooLargeReason()` returns
  the `ProposalTooLargeException` for it. A Send Max over the bound fails rather than sending
  less. Shielding and the Orchard to Ironwood migration are never bounded. Callers that pass no
  bound are unaffected.
- `TransactionEncoderException.ProposalTooLargeException.violation: SizeBoundViolation?`: the cap
  of the caller's `TransactionSizeBound` the transaction exceeds (`SizeBoundViolation.dimension`,
  the `pool` for a per-pool cap, the transaction's `count` and the `limit`); `null` when it
  exceeds a byte limit, a block's or the bound's `maxBytes`.
- `TransactionSubmitResult.Failure.rejection: SubmitRejection?`: why the server refused the
  transaction for good (`TOO_LARGE`: over the relay's configured mempool maximum, the next
  block's ZIP 218 budget or the maximum transaction size; `EXPIRED`; `INVALID`), or `null` for a
  transient failure. The principle: a refusal counts as final only when it can never become valid,
  that is when its text, with RPC code `-25` or `-26`, is on an explicit allow-list; everything
  else is inconclusive and resubmitted. The lists, matched as case-insensitive substrings and the
  same on every SDK:
  - accepted (the node already holds the transaction; never a refusal, whatever the code):
    `already-in`, `txn-already-known`, `already in block chain`, `already exists in mempool`;
  - inconclusive (checked first): `unknown-anchor`, `duplicate-nullifier`, `inputs-spent`,
    `inputs-missingorspent`, `txn-mempool-conflict`, `missing inputs`, `min relay fee`,
    `too-long-mempool-chain`, `non-final`, `bad-tx-` and `tx-version` (a node lagging behind a
    network upgrade refuses a new version or branch id), and any text on no list;
  - `TOO_LARGE`: `exceeding the configured mempool maximum`, `ZIP 218`, `oversize`;
  - `EXPIRED`: `tx-overwinter-expired`, `tx-expiring-soon`, `expired`, `greater than its expiry`;
  - `INVALID`: zcashd's `bad-txns-invalid-joinsplit-signature`, `bad-txns-joinsplit-`,
    `bad-txns-sapling-bundle-invalid`, `bad-sapling-bundle-authorization`,
    `bad-orchard-bundle-authorization`, `bad-txns-vout-`, `bad-txns-txouttotal-toolarge`,
    `bad-txns-txintotal-toolarge`, `bad-txns-oversize`, `mandatory-script-verify-flag-failed`,
    `bad-txns-no-`, and Zebra's `MUST represent a valid signature`, `proof MUST be valid`,
    `proof is malformed`, `proof or signature verification failed`, `proof verification failed`,
    `proof has a non-canonical size`.

  These lists are grounded in zcashd's (`main.cpp`, `rawtransaction.cpp`) and Zebra's sources,
  and still need confirmation from the node teams. It is the SDK's verdict, not one endpoint's raw answer: a trailing constructor
  parameter with a default of `null`, set by the SDK only when it recorded the transaction as
  rejected over every endpoint (see `rejectedTransactions` below). A transaction another endpoint
  accepted, in the same or an earlier submission, is returned by `Broadcaster.submit` (and the
  `createAndSubmit*` flows) as `Success`; a refusal while another endpoint is pending or
  inconclusive is a `Failure` with no rejection.
- `Synchronizer.rejectedTransactions: Flow<Map<TransactionId, SubmitRejection>>`: the wallet's
  transactions the SDK recorded as rejected, each with the explicit refusal for good it recorded
  (`TOO_LARGE`, `EXPIRED`, `INVALID`); show them as failed, not pending, with that reason.
  `Synchronizer.rejectedTransactionIds: Flow<Set<TransactionId>>` is the same set of ids. This is
  the SDK's verdict over every endpoint a transaction was submitted to: it is rejected only when
  every such endpoint gave an explicit server answer, none accepted it, and every one of them refused it
  explicitly and for good; a transient refusal from any endpoint (such as a full mempool) keeps it pending. A transport
  failure (`TransactionSubmitResult.Failure.grpcError`: the server could not be reached, the call
  timed out or its response was lost) is inconclusive, since the server may have accepted the
  transaction, and so is an endpoint whose submission has not answered (still in flight when an
  app stops waiting for a concurrent `Broadcaster.submit` to several endpoints, or one that threw
  or was cancelled, possibly after its request was sent): the transaction stays pending and is
  resubmitted; when the endpoint answers a resubmission, a late acceptance clears the verdict and
  explicit answers from every endpoint with a refusal for good make it. Acceptances are persisted with the
  endpoint that gave them, so after a restart a transaction any endpoint accepted is never
  rejected, and no verdict is drawn from the partial answers a restart leaves. Any acceptance
  removes the transaction from the set, and an answer that the server already holds the
  transaction (such as `txn-already-known` or `already exists in mempool`) is an acceptance. Slipstream's background resubmission submits to every
  endpoint of a transaction's plan, as the SDK's does, so a transaction submitted to several
  endpoints can still be judged after a restart. Rejected transactions are no
  longer resubmitted; they stay in `allTransactions` as unmined, with their notes unspendable,
  until they expire and become `TransactionState.Expired`, and then leave the set. A transaction
  no server explicitly refused is never in it and is resubmitted as before. Orchard to Ironwood
  migration transactions (from `OrchardMigrationSdk.proposeImmediateMigration` or
  `Synchronizer.proposeOrchardToIronwoodMigration`, including their PCZTs, and the scheduled
  transactions the migration engine broadcasts) are never in it: they are resubmitted until they
  expire, as before. The SDK marks them by transaction id, persisted when the proposal, its PCZT
  (whose id signing and proving do not change) or its transactions are created and when the engine
  broadcasts, so the guarantee holds when the proposal or PCZT is serialized and reparsed, across a
  restart, and on both the SDK and Slipstream synchronizers. A mark that cannot be recorded fails
  the call that records it (`proposeImmediateMigration`, or the engine's broadcast before anything
  is sent), so an unmarked migration transaction is never submitted. A transaction's mark is erased
  with its submit plan; proposal marks and marks of transactions that never got a plan (an
  abandoned PCZT's) are erased with the wallet and once older than 30 days. The interface provides defaults that report no
  rejection, so other implementations keep compiling; the SDK and Slipstream synchronizers report them.
- `ExternalSignerBudgets.qrSigningRoundMaxActions(): Int` (in `cash.z.ecc.android.sdk.model`), a
  `suspend` function returning the most Orchard-family actions one signing round of a QR-code signer
  such as Keystone may carry, across every transaction in the round. Read from librustzcash
  (`zcash_pool_migration`'s `SigningRoundBudget::KEYSTONE`), so apps do not restate it; it needs no
  wallet and no migration, and is cached after the first call.

### Changed
- The Slipstream engine, `zodl-slipstream`, moves from 0.5.0 to 0.6.0, which sends the fixed OHTTP user agent.
- The `User-Agent` sent to the OHTTP relay (the encapsulated request, the key configuration fetch and the
  resolver lookups) and the `user-agent` of the inner (encrypted) gRPC request are both `zodl-ohttp/1`, the same
  value for every Zodl client (they were `ZODL-OHTTP/1.0` and `zodl-ohttp-grpc/1.0`), so neither the relay nor the
  gateway can group users by platform or library version. No other inner header changed.
- `zodl-ohttp-client` 1.0.1 and `zodl-slipstream` 0.6.0, both from crates.io: the configuration is passed in
  at runtime, and
  requests are padded to fixed size buckets. The Slipstream engine takes the same configuration.
- Without a configuration (`Ohttp.configure` never called, or a network passed as null), OHTTP is off for that
  network: `LightWalletClient.ohttpGatewayHost(isTestnet)` returns null, no host is a gateway
  (`LightWalletClient.isOhttpGateway` is false, so an endpoint on the gateway host is a plain lightwalletd
  server), `OhttpHttpClient.isConfigured` is false and its calls fail before anything is sent, and voting
  sessions reach the predefined vote and PIR servers like custom ones (directly with Tor off). With a
  configuration for the wallet's network, voting with Tor off rides the gateway and fails closed, as before.
- `LightWalletClient.ohttpGatewayHost(isTestnet)` and the gateway recognition read the installed
  configuration instead of build values.
- The SDK build no longer reads any `ZODL_OHTTP_*` variable or `ZODL_OHTTP_REQUIRE`, and the CI workflows no
  longer pass them: a build of the SDK, including the published artifacts, carries no OHTTP endpoint or key.
- Implementations of `Synchronizer` (including test fakes) must add the
  `sizeBound: TransactionSizeBound` parameter to their overrides of `proposeTransfer`,
  `proposeSendMax`, `proposeFulfillingPaymentUri`, `createProposedTransactions` and
  `createPcztFromProposal`, and implementations of `Broadcaster` to their override of
  `createProposedTransactions`; an override without it no longer compiles. Kotlin callers are
  unaffected. The break is intentional: `@JvmOverloads` cannot be applied to interface members, so
  Java callers of these interface methods pass the bound explicitly (`TransactionSizeBound.CONSENSUS`
  for the previous behaviour), and code compiled against the previous signatures must be recompiled.
- `TransactionEncoderException` has three new subtypes, `ProposalTooLargeException`,
  `ProposalRecipientCannotReceiveMemoException` and `ProposalUnsupportedRecipientException`, each
  carrying the failure as `rootCause`; their messages are fixed and never contain the recipient
  or the memo. An exhaustive `when` over `TransactionEncoderException` stops compiling until the
  new cases are handled.
- `Synchronizer.proposeSendMax` now throws
  `TransactionEncoderException.ProposalTooLargeException` when the transaction would spend too
  many notes to fit in a block (such a wallet cannot send its maximum in one transaction until
  its notes are consolidated),
  `TransactionEncoderException.ProposalRecipientCannotReceiveMemoException` when a memo is given
  for a transparent or TEX recipient, or a unified address whose only receiver is transparent
  (pass `memo = null` for such a recipient), and
  `TransactionEncoderException.ProposalUnsupportedRecipientException` when the recipient has no
  receiver the wallet can pay, instead of `ProposalFromParametersException`. The backend reports
  each of these cases as a typed error, so none depends on the wording of its message.
- `Synchronizer.proposeTransfer` and `Synchronizer.proposeFulfillingPaymentUri` now throw
  `ProposalTooLargeException` when the transaction would spend too many notes to fit in a
  block, `ProposalRecipientCannotReceiveMemoException` when a memo is given (or requested by the
  URI) for a recipient that cannot receive one, and `ProposalUnsupportedRecipientException` when
  a recipient has no receiver the wallet can pay, instead of `ProposalFromParametersException`
  (`ProposalFromUriException` for the URI). `Synchronizer.proposeShielding` now throws
  `ProposalTooLargeException` instead of `ProposalShieldingException` when the shielding
  transaction would not fit in a block. These are the exceptions `proposeSendMax` throws for the
  same failures, so re-proposing a Send Max payment for review fails the same way. A caller that
  handles only the per-operation wrapper should also handle the new subtypes.
- `TransactionEncoderException` has a new subtype, `ProposalSyncRequiredException(rootCause)`:
  the wallet has not scanned enough of the chain to create a proposal, so sync further and
  propose again. Its message is fixed. `Synchronizer.proposeTransfer`, `proposeSendMax`,
  `proposeFulfillingPaymentUri` and `proposeShielding` now throw it on both the SDK and Slipstream
  synchronizers instead of `ProposalFromParametersException` (`ProposalFromUriException` for the
  URI, `ProposalShieldingException` for shielding). Unlike `IncompleteScanException` it carries no
  scanned height, and unlike `AnchorNotFoundException` (raised when creating transactions from an
  existing proposal) it is raised before any proposal exists. An exhaustive `when` over
  `TransactionEncoderException` stops compiling until the new case is handled; a caller that
  handles only the per-operation wrapper should also handle it.

### Removed
- `OhttpCodec.usesIndependentRelay(gatewayHost)` and the SHA-256 digests of the relay URLs it compared with: the
  app chooses its relay, so whether that relay is independent of the gateway operator is the app's to decide.
- `BuildConfig.OHTTP_GATEWAY_HOST_MAINNET` / `_TESTNET` of the lightwallet-client module.

### Known limitations
- The legs of a multi-transaction proposal that depend on a rejected transaction (the spend after a
  shielding, the second leg of a TEX send) are never submitted and never judged: they stay waiting
  for a submit plan, with the notes they spend locked, until they expire. No API releases them
  earlier.
- The size bound counts, for a later leg of a multi-transaction proposal, one extra shielded action
  per shielded note it spends from an earlier leg, on top of the backend's padded action count for
  its own notes. That can over-count (a false `ProposalTooLargeException`, never a transaction over
  the bound) only when a leg spends a shielded output of an earlier one; the proposals the backend
  makes today (shielding, TEX) carry only transparent outputs between legs, which are counted
  exactly.

### Migration
- Call `Ohttp.configure` once at startup (for example in `Application.onCreate`, before any other SDK call)
  with the values your build has, or with null to leave OHTTP off:
  ```kotlin
  Ohttp.configure(
      OhttpConfiguration(
          mainnet = OhttpNetworkConfiguration(gatewayHost, relayUrl, keysDnsName, signingPublicKey),
          testnet = null, // OHTTP off for testnet
      )
  )
  ```
  A build that skips it has OHTTP off everywhere; nothing fails, but no traffic uses OHTTP.
- Treat `LightWalletClient.ohttpGatewayHost(isTestnet) == null` as "OHTTP off" when you list a private
  connection; do not offer one then.
- Replace `OhttpCodec.usesIndependentRelay` with your own check of the relay you configured.
- Stop passing `ZODL_OHTTP_*` to SDK builds; they have no effect.
- Code that catches `ProposalFromParametersException`, `ProposalFromUriException` or
  `ProposalShieldingException` around `proposeTransfer`, `proposeSendMax`,
  `proposeFulfillingPaymentUri` or `proposeShielding` no longer sees those types for the failures
  above: the SDK now throws `ProposalTooLargeException`,
  `ProposalRecipientCannotReceiveMemoException`, `ProposalUnsupportedRecipientException` or
  `ProposalSyncRequiredException` instead. All four are sibling subtypes of
  `TransactionEncoderException`, not subtypes of the per-operation wrappers, so a `catch` of a
  wrapper alone stops matching them. Add a `catch` (or `when` branch) for each new type, or catch
  `TransactionEncoderException`; an exhaustive `when` over `TransactionEncoderException` must add
  the four cases to compile. A typed rejection now takes precedence over an insufficient-funds
  message found in its cause chain, so `InsufficientFundsException` is raised only when the
  backend did not report one of these typed rejections.

### Fixed
- Debug-level Rust logs of the OHTTP transport (`zodl_slipstream::ohttp`), which name the relay host, are capped at info, so they never reach logcat.
- Tor connections (`TorClient`, and Slipstream sync with Tor enabled) no longer fail while the Tor network's consensus omits its `bandwidth-weights` line, as it has intermittently since 2026-11-15. With Arti 0.43 every guard relay then weighed zero, so no guard was found, no circuit was built, and Tor startup timed out. The Rust core now uses Arti 0.44, which picks guards uniformly at random while the weights are missing, so Tor can be slower than usual until the consensus carries them again. `zcash_client_backend` and `zodl-slipstream` 0.6.0 are temporarily built from patch branches on their release tags through `[patch.crates-io]`, to be removed once releases ship Arti 0.44 or later. No caller changes are required.
- Coinholder voting with Tor off on predefined servers no longer refuses to open a round session whose vote servers include `svote.zcashlabs.com`, `207-180-214-226.sslip.io`, `vote.atlasstaking.com`, `zvote.polkachu.com`, `zvote.cros-nest.net` or `vote.infra.cypherpunk.com`. They were missing from the OHTTP host list, so opening the session failed before anything was sent ("host ... not supported by OHTTP gateway"). They now go through OHTTP like the other predefined servers, and the OHTTP gateway forwards them. No caller changes are required.

## [8.0.0] - 2026-11-07

### Added
- OHTTP request-health evidence (package `co.electriccoin.lightwallet.client.health`, `Synchronizer.observeOhttpHealth`).
  Every OHTTP request of the Kotlin client, and every request of the Slipstream engine, is recorded as a typed
  observation (scope, outcome, stage, purpose, optional user operation): only an unreachable route or an outer
  relay/gateway 5xx is `TransportUnavailable`; rate limits, rejections, configuration errors and backend errors are
  never outage evidence. `Synchronizer.ohttpHealthRoute(gatewayHost, viaTor)` names the route and `Synchronizer.observeOhttpHealth(route)`
  returns its retained evidence as a `Flow` (engine and client sources merged; replayed history is flagged `historical`).
  `withOhttpOperation`, `withOhttpAttempt`, `withOhttpDiagnostic` and `OhttpHealthCenter.complete` attribute
  requests to one explicit user action. Evidence never changes a call's result.
- OHTTP (RFC 9458) transport for lightwalletd and selected external APIs. A `LightWalletEndpoint` whose
  host is one of the OHTTP gateways configured at build time (`ZODL_OHTTP_GATEWAY_HOST_*`) is
  now served through an OHTTP relay instead of a direct gRPC connection; the gateway's HPKE key
  configuration is fetched through the relay and verified against a signed envelope, and verification
  fails closed.
- `LightWalletClient.ohttpGatewayHost(isTestnet)`: the gateway host of that network this build was configured
  with, or null when the build has OHTTP off for it, so apps list the same gateway the SDK routes instead of
  hardcoding one.
- `OhttpHttpClient` (package `co.electriccoin.lightwallet.client`): routes calls to allowlisted external
  APIs (NEAR, CoinMarketCap, voting) through the OHTTP gateway. `OhttpHttpClient.create(sender,
  ohttpClientTraceIdPrefix)` takes ownership of the given sender and disposes it on `dispose()`.
  Failures surface as `OhttpException` (network, HTTP status, decapsulation) or
  `KeyConfigVerificationFailedException` (signed key config rejected), both in `co.electriccoin.lightwallet.client`.
- `OhttpSender` (package `co.electriccoin.lightwallet.client`): transport abstraction for the OHTTP relay leg,
  with a direct implementation and a Tor-backed one.
- OHTTP gRPC answers are opened chunk by chunk as they arrive: a server-streaming call (`GetBlockRange`, the
  mempool and taddress streams) gets each message as soon as it is complete. `OhttpSender.postStreaming`
  hands the body to a reader as it arrives, over Tor too (the default reads it whole with `post`);
  `OhttpResponseOpener.openStream` returns the incremental `OhttpResponseDecoder`.
- `OhttpHttpClient.Response.headers` (the inner response's header fields), a `timeoutMs` on
  `OhttpHttpClient.execute`, and `OhttpHttpClient.executeStreaming`, which hands the inner response to a
  `ResponseListener` chunk by chunk as it arrives (e.g. `text/event-stream`). `api.flexa.co` and
  `flexa.zodl.com` route to the gateway alias `flexa.zodl.com`, with the request's `Authorization` kept.
- `Synchronizer.ohttpSenderOverTor()`: an `OhttpSender` that sends the relay leg over Tor. It defaults to
  throwing `TorUnavailableException`, so existing `Synchronizer` implementers still compile. Each call creates
  a new native Tor client owned by the sender; release it by calling `dispose()` on the sender (or the
  `OhttpHttpClient` wrapping it). The internal `TorClient` type is deliberately not exposed on the public API.
- `ohttpClientTraceIdPrefix: String? = null` parameter on `Synchronizer.new`, `LightWalletClient.new`,
  `OhttpHttpClient.create`, `WalletCoordinator` and the Slipstream synchronizer factory. When set, every
  outer OHTTP POST carries `X-Client-Trace-Id: <prefix>-<uuid>`. Debug only: it makes requests linkable.
- The `timeoutMs` of an OHTTP call over Tor is now honored: it is an overall deadline enforced inside the
  native HTTP-over-Tor call (`TorClient.httpGet`/`httpPost` gained a `timeoutMs` parameter; the default keeps
  the previous no-deadline behavior). Expiry throws `TorHttpTimeoutException`; network/transport failures
  throw `TorHttpTransportException` (both extend `TorHttpException`). Slipstream's Sapling parameter download
  retries `TorHttpTransportException` (at most 2 retries); a timeout is not retried.
  `TorOhttpSender` turns them into a `SocketTimeoutException` and an `OhttpException` on every call (key
  configuration fetch, post, streamed post), so an OHTTP call over Tor that cannot reach the relay fails as
  `UNAVAILABLE`, as over the direct sender, not `INTERNAL`. An exchange whose caller was cancelled throws
  `TorHttpCancelledException` (also a `TorHttpException`, not a `TorHttpTransportException`), which
  `TorOhttpSender` turns into a `CancellationException`, so it is never retried.
- **OHTTP transport for voting round driver.** When Tor is OFF and the round uses
  predefined vote servers (not custom user-added servers), the round driver now
  routes HTTP requests (vote commitments, shares, delegation, tree sync) through
  the OHTTP gateway for privacy (the vote/helper servers see only the gateway's IP,
  not the user's). Custom servers continue to use direct routing by design (user
  decision to use a custom endpoint implies accepting direct routing). This mirrors
  the app's existing OHTTP routing for voting read operations and matches iOS's
  upcoming implementation. PIR delegation endpoints are now also OHTTP-routed with the
  same policy (predefined → OHTTP when Tor OFF, custom → Direct). With `IS_SLIPSTREAM_ENABLED=false`,
  Tor-off voting against predefined servers is unavailable (fails closed).

### Changed
- **OHTTP endpoints are build-time configuration.** `zodl-ohttp-client` now comes from
  `zodl-inc/zodl-ohttp` (the same revision the Slipstream engine pins, so there is one copy of the core)
  and carries no built-in endpoint. The gateway hosts, relay URLs, signing public keys and DNS TXT names of
  the signed key configuration are read from the environment when `backend-lib` is compiled
  (`ZODL_OHTTP_GATEWAY_HOST_*`, `ZODL_OHTTP_RELAY_URL_*`, `ZODL_OHTTP_SIGNING_PUBKEY_*`,
  `ZODL_OHTTP_KEYS_DNS_NAME_*`, each `_MAINNET` / `_TESTNET`). A library built without them has OHTTP off
  for that network: `RustOhttpTool.relayUrlFor` returns null, key configuration verification fails with
  `OhttpException` (key configuration), the DNS source of the key configuration is skipped when no DNS
  name is set, and voting over OHTTP fails closed with "OHTTP unavailable" instead of sending. The Kotlin side
  takes its gateway hosts from the same `ZODL_OHTTP_GATEWAY_HOST_*` when `lightwallet-client` is compiled, so
  `LightWalletClient.isOhttpGateway` recognises exactly the native library's gateways; no endpoint is
  hardcoded in the sources. `OhttpHttpClient.create` no longer throws when its network has no gateway or
  relay: the client is created, the new `OhttpHttpClient.isConfigured` is false, and every call fails with
  an `OhttpException` before anything is sent. CI and the
  release and snapshot workflows pass the repository secrets of the same names (secrets, so the log masks
  them); the release workflow fails when they are missing.
- **OHTTP relay connections (Tor off).** `DirectOhttpSender` reuses relay connections instead of opening one
  `HttpURLConnection` per request with `Connection: close`: one process-wide OkHttp 5.1.0 pool, HTTP/2 when
  the relay negotiates it. Under a link saturated by the sync download, every request used to pay a new
  TCP+TLS handshake. The pool is rotated whole every 10 minutes (slipstream's connection age and the ZIP's
  reference rotation for Tor-off mode). An exchange in flight finishes on the old connection, and idle
  connections are closed at that age by a timer. An exchange whose own deadline is longer than the lifetime
  shares the pool, bounded by its watchdog.
- **One exchange is one request.** The relay leg never retries at the HTTP layer: no automatic re-post on a
  503 with `Retry-After`, a 421 or a redirect, because a resent sealed request is refused by the gateway as a
  replay. The sealed body is one-shot, and an answer with a prior response is not opened. The sender adds
  `Accept-Encoding: identity` and a fixed `User-Agent` when the caller sets none, so OkHttp's transparent gzip
  and its `okhttp/x.y.z` agent never reach the relay.
- **Slipstream engine relay and Tor connections** (slipstream-internal patch in `backend-lib/Cargo.toml`):
  - HTTP/2 keepalive PINGs on pooled relay connections;
  - the shared Tor connection is dropped after any failed tree-state request, so the next request opens a
    fresh one;
  - each fetch worker uses its own Tor circuit;
  - SQLite checkpoint and cache tuning;
  - the engine is pinned to the `main` of slipstream-internal (88505fc7), which also marks the engine's own
    lightwalletd client so a server cannot forge an OHTTP outcome, turns TLS session resumption off on relay
    connections, and races IPv6 and IPv4 when dialing the relay.
- **HTTP/2 PING on OHTTP relay connections (Tor off).** Pooled relay connections send an HTTP/2 PING every
  10 s and close when it is not answered within 10 s, so a dead connection is noticed without waiting for an
  exchange deadline (ZIP #10). Bulk block ranges still share the pool with other calls.
- **Breaking: Request freshness.** Every OHTTP inner request now carries an `ohttp-freshness` header with
  the estimated gateway clock (offset learned from the authenticated `ohttp-server-time` in prior responses).
  Gateways enforce freshness since 2026-10-11, so older builds cannot use OHTTP. A freshness refusal (inner
  400 with `ohttp-freshness: rejected`) is retried once with a fresh encapsulation. Dependency pins: see
  backend-lib/Cargo.toml.
- **Breaking: Chunked OHTTP.** OHTTP transport now uses chunked OHTTP (draft-ietf-ohai-chunked-ohttp-08) instead of
  RFC 9458 single-shot encapsulation. Content types changed from `message/ohttp-req` / `message/ohttp-res`
  to `message/ohttp-chunked-req` / `message/ohttp-chunked-res`. The gateway API is not backward compatible;
  this update is synchronized with the gateway deployment. Dependency pins: see backend-lib/Cargo.toml.
- **Shared OHTTP core.** The protocol half of the OHTTP client (key selection, the signed key
  configuration envelope, Binary HTTP, HPKE, the classification of the relay's answer and the size caps)
  now runs on the Rust library `zodl-ohttp-client` (zodl-inc/zodl-ohttp, `ClientProfile::ANDROID`) that the iOS
  and Slipstream clients share, through the JNI object `RustOhttpTool` in `backend-lib`. The response
  secret stays in native memory (the JVM only holds an opaque handle). The Kotlin HPKE, Binary HTTP, key
  config and envelope code, and the BouncyCastle and `kotlinx-serialization` dependencies of
  `lightwallet-client`, are gone; the transport, the senders, the relay tables and the gRPC channel are
  unchanged. `lightwallet-client` reaches the core through the new `OhttpCodec` interface. **Breaking:**
  `OhttpHttpClient.create` takes an `OhttpCodec` as its first parameter and `LightWalletClient.new` takes an
  optional `ohttpCodec` (required for an OHTTP gateway endpoint); get the native one from
  `cash.z.ecc.android.sdk.util.OhttpCodecFactory.create()`. Behavior that changes with the core, as decided
  for all three wallet clients:
  - a key configuration entry with a KEM other than X25519 is skipped instead of failing the document;
  - every attempt is sealed afresh (the gateway answers a repeated nonce with 409);
  - an outer 400 or 422 refetches the key configuration and retries once, whatever the response body says
    (422 used to need `ohttp-key` or `HPKE` in it), and the cached key is discarded before that refetch;
  - key configuration fetches are capped at 64 KiB (was 64 MiB), sealed responses at 256 MiB plus 64 KiB
    (was 64 MiB) and sealed requests at 10 MiB (was unbounded);
  - error messages of a failed exchange come from the core (for example "the gateway's answer does not
    open"), and an unknown gateway host now fails when its key configuration is first fetched rather than
    when the channel is created.
  The cargo dependency is a private git repository: the CI GitHub App token used by
  `.github/actions/setup` now also covers `zodl-inc/zodl-ohttp`.
- The OHTTP response opener is now an opaque `OhttpResponseOpener` interface (extending `Closeable`)
  instead of a raw `Long` exposed on the public `OhttpSealedRequest.opener`. The opener is single-use:
  `open()` consumes it, `close()` frees it if not consumed, both idempotent and thread-safe. The
  `OhttpCodec` interface no longer exposes `complete(opener: Long, ...)` or `free(opener: Long)` publicly;
  these are now private to the implementation.
- `OhttpSender` and `OhttpHttpClient` extend `Disposable`. Implementers of `OhttpSender` must
  implement `dispose()`; a `TorOhttpSender` releases its isolated `TorClient` there.
- Sapling parameters are downloaded from `https://raw.githubusercontent.com/zodl-inc/zcash-sapling-params/`
  instead of `download.z.cash`, and verified by SHA-256 instead of SHA-1. With Tor enabled, the download
  goes over Tor (sdk-lib and Slipstream).
- **Breaking: `VotingSdk.precomputeDelegationPir`, `VotingSdk.precomputePirProofs`,
  `VotingSdk.precomputeSnapshotBundles`, and `VotingSdk.openRoundSession` gain a required
  `isCustomServer: Boolean` parameter.** Callers must pass `true` for custom voting configs
  (with custom PIR endpoints or chain endpoints from `pinnedSource`) or `false` for predefined
  servers. This routes both PIR delegation traffic and voting driver HTTP traffic the same way:
  Tor OFF + predefined server → OHTTP (the relay sees the client IP but not the request; the
  gateway and backend servers never see the client IP); Tor OFF + custom server → Direct (user
  decision to use custom endpoint implies accepting direct routing). Without this parameter,
  custom configs with endpoints not in the gateway's allowlist would fail closed instead of
  routing Direct.

### Fixed
- The OHTTP voting route parses a vote or PIR server URL with `http::Uri` before its host check and only
  accepts an absolute `https` URL on the default port without userinfo, so
  `https://allowed.example:x@other.example/` no longer passes the check as `allowed.example`.
- A `ServiceMode.UniqueTor` streaming call creates its Tor client when the returned `Flow` is collected
  and always disposes it when that collection ends (completed, failed or cancelled); a `Flow` that is never
  collected no longer leaks a native Tor client.
- `OhttpHttpClient` and the OHTTP gRPC channel log hosts, URLs, methods, statuses and sizes in debug builds
  only; a release SDK no longer writes them to logcat.
- An internal test host is no longer an OHTTP proxy host.
- Coinholder polling no longer fails with "zcash voting only supports Ironwood / NU6.3 shielded voting notes" for
  rounds whose snapshot lies after NU7 activation (testnet block 4,465,026): `zcash_voting` moves from 5.2.0-rc.2 to
  5.3.0. Since 5.2.0 it accepts NU6.3 or later when it selects the notes a vote is built from, and 5.3.0 is the
  current release (it also moves `zakura-wallet-lib` to 0.1.0-rc9.6). A regression test selects a note at an NU7
  snapshot height (MOB-2430).
- An OHTTP call whose deadline passes mid-exchange now ends with `DEADLINE_EXCEEDED`, not `UNAVAILABLE`. The
  exchange budget is rounded up to the next millisecond, so the sender's watchdog can no longer fire just
  before the gRPC deadline.
- A response body that ends after the exchange deadline is reported as the timeout, never as a short or late
  successful response.
- Key Configuration responses over Tor are now bounded to 64 KiB while reading the stream, not
  after the full body has crossed JNI. The native `httpGet`/`httpPost` functions gained a
  `maxResponseBytes` parameter; OHTTP key config fetches use 64 KiB, sealed relay responses use
  256 MiB + 64 KiB, and Sapling params downloads use 256 MiB + 64 KiB. `DirectOhttpSender.readBounded`
  now reads at most `limit + 1` bytes instead of overshooting by up to one buffer (16 KiB).
- Sapling parameter downloads no longer fail with `FileNotFoundException` when the destination
  directory does not exist; the directory is now created (with a clear error if creation fails)
  before the temporary file is opened, on both the Tor and direct download paths.

## [6.0.0] - 2026-10-28

### Added
- `OrchardMigrationSdk.migrationAvailability()` says what a migration may start at the wallet's next height,
  as a `MigrationAvailability`, without a network request: `Available`, `PausedUntilNetworkUpgrade` (the
  scheduled lane waits for NU7, the immediate lane stays open at every height). It throws
  `MigrationWalletTipUnavailableException` while the wallet has no chain tip. A migration transaction is built for the consensus branch of the height it
  was planned at, and no block accepts one built for the branch before NU7 once NU7 is active.
- `MigrationPausedUntilNetworkUpgradeException`, thrown by the scheduled-migration calls (propose, build,
  sign, store and note split) until NU7 activates, judged at the wallet's own chain tip (the end of its scan
  queue, which can be ahead of what it has scanned). `MigrationWalletTipUnavailableException` is thrown instead while
  the wallet has no chain tip yet, so a wallet that has not synced is not told the network upgrade is pending. `MigrationAdvanceStep.PausedForNetworkUpgrade`,
  answered by `nextStep()` in place of a rebuild or re-plan before NU7. There is no cutoff window: valid
  transfers that were signed before the activation keep being proved and broadcast until it.
- `MigrationAdvanceStep.InterruptedByNetworkUpgrade`, answered by `nextStep()` once NU7 is active when the run
  still holds a transaction built for the consensus branch before it, which no block accepts. A transaction
  that may already have been sent makes `nextStep()` answer `Reevaluate` until the wallet has scanned up to
  the activation. `OrchardMigrationSdk.cancelMigrationRun()` ends such a run and releases its note
  reservations, so a new migration can be planned over the full balance.
- `OrchardMigrationSdk.setMigrationNetworkUpgradeGateBypass(enabled)`, for internal testing only: it lifts
  the pause on new scheduled work so a scheduled run can be tried before NU7. Off by default.
- `ConsensusBranchId` now covers NU5, NU6, NU6.1, NU6.2, NU6.3 and NU7, so `fromId`, `fromHex` and `fromName`
  no longer return null for branches after Canopy.
- `BlockSpacing` gives the height-aware target spacing between blocks (150 s before Blossom, 75 s until NU7,
  25 s from NU7, ZIP 208 and ZIP 218): `targetSeconds(network, height)` and
  `targetSecondsBetween(network, from, to)`, mirroring `zcash_protocol`. Use it for any conversion between a block
  count and a duration, because one range can span the NU7 activation height.

### Changed
- `OrchardMigrationSdk.restartCurrentMigrationStep()` returns a `MigrationRestartOutcome` instead of a
  `MigrationSchedule`: `Replanned(schedule)` is what it returned before. While the wallet's next block is before
  the NU7 activation it cancels the run, plans nothing (a scheduled run planned now would be built for the
  branch the upgrade ends) and answers `CancelledUntilNetworkUpgrade(activationHeight)` instead of throwing
  `MigrationPausedUntilNetworkUpgradeException`. It still throws `MigrationWalletTipUnavailableException`
  while the wallet has no chain tip, and then cancels nothing.
- Every transaction submission (a send, `Broadcaster`, a background resubmit, the Slipstream sends and resubmits,
  a scheduled migration transfer) now reads the latest height
  of the server the transaction is about to go to, on the same connection, and does not submit a
  transaction built for another consensus branch than the next block's (local code `-9101`), judged at the
  higher of that server's height and the wallet's own chain tip, or one that
  has expired by then (`-9102`). When the height cannot be read nothing is submitted and the submission
  fails as a network failure. NU7 changes the consensus branch, so a transaction signed just before the
  activation and submitted just after it can no longer be mined. Each submission makes one extra request.
  A transaction that is refused locally but is already in a block of the server's main chain (mined, not
  scanned yet) is reported as `Success`, as before this change. One the server only holds in its mempool or
  in an orphaned block stays a failure.
- `TransactionSubmitResult.Failure` has public `isWrongConsensusBranch` and `isExpired`, and the constants
  `CODE_WRONG_CONSENSUS_BRANCH` (`-9101`) and `CODE_EXPIRED` (`-9102`), so a caller can tell a local refusal
  from a generic send failure.
- `OrchardMigrationSdk.setMigrationNetworkUpgradeGateBypass` is marked `@InternalTestingApi`, an opt-in
  (`@RequiresOptIn`, error level). This is source-breaking for callers of the bypass: they must opt in.
- The Rust backend moves to the NU7 release crates (`zcash_client_backend` 0.25.0, `zcash_client_sqlite` 0.23.0,
  `zcash_protocol` 0.11.0, `zcash_pool_migration` 0.2.0 and the rest of the family) and `zcash_voting` 5.2.0-rc.2.
  Transactions now expire after 120 blocks from NU7, and the ZIP 318 migration schedule is drawn in 75-second
  reference blocks, so it keeps its length in time across NU7.
- The Rust toolchain is 1.99.1 (at least 1.97.0 is required by `zcash_voting`).
- Slipstream's stop-to-start tip freshness window is 1.6 target blocks (120 s before NU7, 40 s from it).
- The `zodl-slipstream` engine is the 0.4.1 release from crates.io (0.4.0 was published with exact `=` dependency pins).
  `halo2_proofs` moves from 0.4.0 to 0.4.1 in the lockfile with it (`cargo update -p halo2_proofs`, as the
  Slipstream maintainers asked when 0.4.1 was published). Nothing else in the lockfile changes.
- The migration block-rate estimate is NU7-aware. `OrchardMigrationSdk.estimatedSecondsPerBlock()` falls back to the
  height-aware target (75 s before NU7, 25 s from NU7), and a measuring window that spans the NU7 activation
  height is not measured, because its average fits neither era. `OrchardMigrationSdk.nu7ActivationHeight` exposes
  the activation height so a height range spanning it can be split by the caller.
- On the Slipstream path, the estimated time of an expired transaction that has no block time uses `BlockSpacing`
  instead of a fixed 75 s per block.
- The migration chain-tip estimate converts elapsed time past the NU7 activation height at 25 s per block, and a
  failed rate read falls back to the target spacing of the last scanned height.
- A server counts as behind when its served tip lags its own estimate by six hours of target time (it was 288
  blocks, which is six hours only before NU7).
- The birthday estimate from a date scales the average checkpoint interval for checkpoints from NU7 on.
- `OrchardMigrationSdk.executeNextPendingTransfer` no longer submits a pre-signed migration transaction whose
  consensus branch ID does not match the next block (NU7 changes it), or one that has expired by then. It is judged
  at the higher of the wallet's own chain tip and the server's latest height, read on the connection the
  transaction would go out on; when that height cannot be read nothing is sent. A refused transfer is not failed:
  the engine is told the height it was refused at, `nextStep()` answers `Reevaluate` until the wallet has scanned
  up to it, and then the run is interrupted or rebuilt as usual.

### Deprecated
- `ZcashSdk.EXPIRY_OFFSET`: the Rust backend chooses the expiry delta from the consensus branch (20, 40 or, from
  NU7, 120 blocks).
- `ZcashSdk.BLOCK_INTERVAL_MILLIS`: it is only right between Blossom and NU7. Use `BlockSpacing`.

## [5.3.0] - 2026-10-23

### Added
- `DerivationTool.describeUnifiedFullViewingKey(ufvk, network)` returns the components of a
  `UnifiedFullViewingKey` as a new `UnifiedFullViewingKeyComponents`, or `null` when the key is not a
  valid UFVK for the network; an invalid key returns `null` rather than throwing.
- `Synchronizer.findAccountSharingKeyComponents(ufvk)` returns the existing account that shares a
  viewing key component with a UFVK as a new `AccountKeyOverlap`, whose `kind` and `importWouldFail`
  tell what `importAccountByUfvk` would do, or `null` when the import would add a new account. It
  throws the new `InitializeException.FindAccountSharingKeyComponentsException` when the key is
  invalid or the lookup fails, and `InitializeException.ImportAccountCollisionException` when the key
  matches more than one account. `AccountKeyOverlap.Kind` may gain values in a later release.
- `InitializeException.ImportAccountCollisionException`, thrown by `importAccountByUfvk` when the key
  collides with existing accounts. Its message is fixed and never contains the key.
- `Synchronizer.renameAccount(accountUuid, name)` stores a new name for an existing account, leaving
  its keys and all other state unchanged; `accountsFlow` re-emits with the new name. It throws the
  new `InitializeException.RenameAccountException` when the name cannot be stored, for example when
  no account with the given UUID exists. Its message is fixed ("Failed to rename account.") and never
  contains the cause's message; the failure is chained as `cause`.

### Changed
- `Synchronizer` declares `findAccountSharingKeyComponents(ufvk)`: any implementer or test fake must
  now provide it.
- `Synchronizer` declares `renameAccount(accountUuid, name)`: any implementer or test fake must now
  provide it.
- `DerivationTool` declares `describeUnifiedFullViewingKey(ufvk, network)`: any implementer or test
  fake must now provide it.
- `importAccountByUfvk` throws `InitializeException.ImportAccountCollisionException` instead of
  `InitializeException.ImportAccountException` when the key collides with existing accounts. Code
  that recognized this case by the text of `ImportAccountException`'s message ("An account
  corresponding to the data provided already exists...") must catch the new type instead; that
  text no longer reaches the message.
- `UnifiedFullViewingKey.toString()` no longer prints the key: it returns
  `UnifiedFullViewingKey(encoding=***)`. Read `encoding` where the key itself is needed. Equality
  and hashing are unchanged.
- The error for a value that does not decode as a UFVK no longer contains the value, so the
  exception messages of the calls that take a UFVK (e.g. `DerivationTool.deriveUnifiedAddress` with a
  viewing key, and account import) no longer carry key material into logs.
- The calls that take a UFVK (account import, looking up the account for a UFVK, and
  `DerivationTool.deriveUnifiedAddress` with a viewing key) now ignore leading and trailing
  whitespace around the encoding, as `DerivationTool.describeUnifiedFullViewingKey` does, instead of
  rejecting it.
- `InitializeException.CreateAccountException` and `InitializeException.ImportAccountException` have
  fixed messages ("Failed to create new account." and "Failed to import new account based on UFVK.")
  instead of appending the cause's message, which could carry key material into error dialogs and
  logs. The failure is still chained as `cause`; read it there where the detail is needed.
- The Rust backend takes the underlying Zcash Rust crates from a git revision of the
  `zcash_client_sqlite` 0.23.0-pre.1 generation that adds `WalletWrite::set_account_name`
  (zcash/librustzcash#3139), and the `zodl-slipstream` 0.4.0-pre.2 engine from a git revision
  built on it. No release carries these yet, so no SDK release can be cut from this state.

### Fixed
- The Slipstream engine's stop no longer reports the wallet quiescent while a sync pass that an
  earlier stop or start gave up waiting for is still running: stopping and starting the engine now
  use the engine's own quiescent stop, which keeps such a pass on record until it has finished.
  Account import and deletion and both rewinds stop the engine for a wallet change, which also
  asks a running scan to end at its next block. When that stop cannot prove the wallet quiescent
  within its budget, the change is refused and nothing is written: `importAccountByUfvk` throws
  `InitializeException.ImportAccountCheckpointsNotReadyException` (retry later), `deleteAccount`
  and `rewindToHeight` throw `IllegalStateException`, and `rewindToNearestHeight` returns `null`.

## [5.2.2] - 2026-10-20

### Security
- Updated the bundled Rust TLS root certificates (`rustls-webpki` 0.103.16, `webpki-roots` 1.0.10), so TLS connections
  made from the Rust layer to lightwalletd servers no longer trust the revoked eMudhra roots.

## [5.2.1] - 2026-10-14

### Changed
- `pasta_curves` is built with its `asm` feature, so field arithmetic on 64-bit devices
  (`arm64-v8a`, `x86_64`) uses the assembly implementation, which carries most of the speedup
  of `pasta_curves` 0.6.1 for proving, syncing and shielded transactions. The 32-bit ABIs
  (`armeabi-v7a`, `x86`) keep the portable arithmetic.

## [5.2.0] - 2026-10-09

### Added
- The `zcash-android-backend` artifact gains `LedgerBackend` and its JNI implementation
  `LedgerRustBackend`, the native boundary to the Ledger hardware-wallet engine (`pczt_ledger`). They
  exist for the SDK's own Ledger support and are not intended to be called directly; no existing call
  site changes.
- Ledger hardware wallets, in the new `cash.z.ecc.android.sdk.ledger` package. `LedgerDevice.new(transport, network)`
  wraps a `LedgerApduTransport` (an app-provided channel to the device) and offers `appVersion()`,
  `deviceIdentity()`, `pairAccount(zip32AccountIndex)` and `displayUnifiedAddress(ufvk,
  zip32AccountIndex, transparentAddressIndex)`. `pairAccount` exports the account's `UnifiedFullViewingKey` (the user
  approves it on the device) and returns it in a `LedgerAccountPairing` with a `LedgerAccountBinding`
  (the device's `LedgerDeviceIdentity` and the ZIP 32 account index) and the device's `LedgerAppVersion`.
  Import the account with `Synchronizer.importAccountByUfvk(pairing.accountImportSetup(name, birthday))`,
  which imports a spending account with no ZIP 32 derivation under the new `Account.LEDGER_KEY_SOURCE`,
  and persist the binding next to the account (`LedgerDeviceIdentity.encoding` and
  `Zip32AccountIndex.index`; restore with `LedgerDeviceIdentity.new`). A `LedgerDevice` call that is
  cancelled once it runs closes the transport and sends nothing more, also between two chunks of the
  export; a call cancelled while it waits for another call on the same device closes nothing. One
  ceremony per transport at a time: every pairing, `LedgerDevice` command, signing ceremony and app
  query or switch holds its transport for all of its commands, so a second `LedgerDevice`, the signer
  or `LedgerZcashApp` over the same transport waits instead of putting a command inside a running
  ceremony; a caller cancelled while it waits for its turn closes nothing, since it never reached the
  device. A pairing or app switch that reconnects partway through holds the replacement transport the
  same way for the rest of the call. `LedgerExchangeNotStartedException`, a `CancellationException`
  a `LedgerApduTransport` throws to report that it refused an exchange before sending anything (a
  caller cancelled while queued behind another exchange on the same transport, as the Bluetooth
  transport does), leaves the transport open: the device never received the command, so the
  connection of whoever is using it is not closed out from under them. A `LedgerDeviceIdentity` can be
  matched to the account's first transparent address once that address has spent on chain: store it as
  you would that address. Its `toString()` does not print it. `proposeTransfer`,
  `proposeFulfillingPaymentUri` and `proposeShielding` build at most one change output for an account
  whose key source is `Account.LEDGER_KEY_SOURCE` (compared case-insensitively), because the Ledger
  Zcash app signs only one; every other account keeps splitting change into notes.
- `LedgerDevice.pairAccount` for ZIP 32 account 0 checks that the exported key belongs to the device
  that answered the identity read: the hash of the key at `m/44'/coin'/0'/0/0`, derived from the
  key's transparent component, has to equal the identity. Otherwise it discards the key and fails with
  `LedgerException.DeviceMismatch`, or with `LedgerException.MalformedReply` for a key without a
  transparent component. No such check is possible for other accounts. The check is against the
  identity reply, which a compromised link can also replace; the user's comparison of the address on
  the device's screen is the protection against that.
- `LedgerDevice.expectedUnifiedAddress(ufvk, network)` derives the unified address the device shows
  for an account: its Orchard receiver at diversifier index 0, alone, encoded as the Zcash app encodes
  it. It is not the account's full unified address. `displayUnifiedAddress` shows that address on the
  device, whatever the transparent address index, and fails with `LedgerException.DeviceMismatch` when
  the device replies with another one. Show the user the derived address to compare with the device's
  screen, not the device's reply, which a compromised link can replace; for accounts other than 0 this
  comparison is the only check that the device holds the paired key.
- `Synchronizer.signPcztWithLedger(pczt, accountUuid, binding, transport, onProgress)` signs the PCZT
  `createPcztFromProposal` returned, over the transport, and returns the PCZT carrying the device's
  signatures, which `createTransactionFromPczt` takes as `pcztWithSignatures` next to the result of
  `addProofsToPczt` on the same PCZT. The device receives the whole transaction - recipients, amounts,
  memos and the randomness of every shielded action - and the user reviews its outputs on the device.
  Nothing is sent to a device whose identity is not the binding's. `onProgress` receives
  `LedgerSigningProgress` values (`IdentifyingDevice`, `Streaming(sent, total)`, `AwaitingReviewOnDevice`,
  `Signing`, `Complete`). A failed exchange or a cancellation closes the transport; a cancellation
  between two exchanges stops the ceremony before the next command, also over an app's own transport
  that does not check cancellation. `Synchronizer` gains
  the member as abstract, so any implementer or test fake must now provide it.
- `signPcztWithLedger` fails with `LedgerException.InvalidInput` before any device I/O for an account
  whose key source is not `Account.LEDGER_KEY_SOURCE` (compared case-insensitively), the same check that
  gives its proposals a single change output.
- `LedgerException`, a sealed `SdkException` every Ledger operation fails with: `UserRejected`,
  `WrongApp`, `AppTooOld`, `DeviceMismatch`, `CapsMismatch`, `DerivationBudgetExhausted`,
  `DeviceRefused` (with `statusWord` and `isTransient`), `TransactionNotSignable`, `MalformedReply`,
  `InvalidInput` and `Internal`, each with `isRestartable` and, where the engine gives one, a loggable
  `reason`. Messages are fixed text and carry no key, address, identity, transaction or signature data.
  The Bluetooth transport adds `BluetoothUnavailable`, `BluetoothUnauthorized` (with
  `missingPermissions`), `BluetoothDisabled`, `DeviceNotFound`, `ConnectionFailed`, `Disconnected`,
  `PairingRefused` and `Timeout`.
- `LedgerBluetoothScanner(context).devices()`, a `Flow` of the `LedgerBluetoothDevice`s (model, name,
  identifier, RSSI) found so far - Nano X, Stax, Flex and Nano Gen5 - and `LedgerBluetoothScanner.connect(device,
  connectTimeout)` / `LedgerBluetoothTransport.connect(context, device, connectTimeout)`, which return a
  `LedgerApduTransport` over Bluetooth LE. The first connection bonds with the device
  through the OS pairing prompt. The SDK's manifest declares no Bluetooth permission: an app that uses
  these must declare and request `BLUETOOTH_SCAN` (with `neverForLocation`) and `BLUETOOTH_CONNECT` on
  API 31 and later, and `BLUETOOTH`, `BLUETOOTH_ADMIN` and `ACCESS_FINE_LOCATION` on API 30 and earlier
  (see `docs/Ledger.md`). An exchange that fails or is cancelled closes the transport.
- `LedgerZcashApp`, which drives the device's dashboard commands. `currentApp(transport)` returns the
  `LedgerRunningApp` (`name`, `version`, `isDashboard`, `isZcash`) the device is running.
  `ensureZcashAppOpen(transport, reconnect)` opens the Zcash app when the device is elsewhere - on its
  dashboard, as it is after a first Bluetooth pairing, or in another app, which it closes first - once
  the user confirms on the device, and returns the transport to keep using: the Bluetooth link may drop
  while the device switches apps, and a dropped link is replaced through `reconnect`. It waits up to
  10 seconds for the Zcash app after the user's confirmation, each poll waiting up to 3 seconds for its
  answer; a poll that loses the link or gets no answer is always followed by a reconnect before those
  10 seconds can end the wait, and the time a reconnect that succeeds takes does not count towards
  them. While it waits, each call to `reconnect`
  has 10 seconds and is cancelled past them, and a reconnect that fails starts the 10 seconds over and
  is tried again after 500 milliseconds, then after twice the previous wait, at most 2 seconds. It keeps
  trying for 10 seconds from the first of the reconnects that failed in a row, and the first one that
  fails once they have passed propagates its failure (`ConnectionFailed` for one that ran out of time);
  a reconnect that succeeds ends the row, so a later failure starts again from 500 milliseconds. A link
  that keeps dropping and coming back no longer keeps it waiting: each wait for the device to switch
  apps ends 60 seconds after it started, with the last reconnect's failure if it failed and with
  `WrongApp` otherwise. The first app query
  waits up to 10 seconds; if it stalls or the link fails, it is asked once more on a fresh connection,
  which `reconnect` has 10 seconds to open, before anything else is sent, and the open command is never
  sent twice.
- `LedgerException.AppNotInstalled`, when the device has no Zcash app to open, and
  `LedgerException.AppOpenRejected` (restartable), when the user declines opening it on the device.
  A device that does not reach the Zcash app in time fails with `WrongApp`.
- `LedgerDevice.pairAccount` takes an optional `readTimeout` for the app version and device identity
  reads before the export, and an optional `reconnect` function. `readTimeout` defaults to the engine's
  normal timeout, as those reads had before; `LedgerDevice.DEFAULT_PAIRING_READ_TIMEOUT` (10 seconds)
  is the value to pass to detect a stalled device early. When one of those reads fails on the
  connection (`Timeout`, `Disconnected`, `ConnectionFailed`, `DeviceNotFound`), the failed transport is
  closed and both reads are asked once more over a transport from `reconnect`; nothing is retried once
  the export command has been sent. The app owns every transport, the reconnected ones included, and
  closes each one it opened; the new `LedgerDevice.transport` is the one the device currently talks over.
- `docs/Ledger.md` gains an error table: for each `LedgerException`, when it happens, whether it is
  restartable and what the app should do, and the failures that are not `LedgerException`s; and an
  "Opening the Zcash app" section: call `LedgerZcashApp.ensureZcashAppOpen` before `LedgerDevice.new`
  and build on the transport it returns.

### Changed
- `AccountPurpose.Spending.seedFingerprint` and `AccountPurpose.Spending.zip32AccountIndex` are now
  nullable and default to `null`, so a spending account whose signer cannot name its seed (a Ledger
  device) can be imported with no ZIP 32 derivation. Pass both or neither; passing exactly one throws
  `IllegalArgumentException`. Existing constructor calls compile and behave as before; code that reads
  either property must now handle `null`.
- A Ledger device on its dashboard (status word `0x6E01`) or running another app (`0x6511`) now fails
  with `LedgerException.WrongApp` instead of a non-restartable `DeviceRefused`.
- `LedgerException.WrongApp` and `LedgerException.DerivationBudgetExhausted` are restartable: once the
  user opens or reopens the Zcash app, starting the operation again can succeed.

### Fixed
- `LedgerBluetoothTransport.connect` no longer lets raw exceptions escape: a GATT write that times out
  on the Ledger MTU handshake is `LedgerException.ConnectionFailed`, a `SecurityException` from the
  Bluetooth stack while connecting is `LedgerException.BluetoothUnauthorized`, and a connect timeout
  that runs out while Android's pairing flow is still in progress is `LedgerException.PairingRefused`
  instead of `ConnectionFailed`. A GATT operation of the setup that runs out of its own timeout
  (service discovery, the subscription) is `ConnectionFailed`, whatever the bond state, and never taken
  for the connect timeout. Cancelling the caller still propagates as a cancellation, also while the ATT
  MTU request is pending, and a `SecurityException` from that request is `BluetoothUnauthorized` too.
- A timeout of the caller's own around a Bluetooth exchange, or around connecting while Android's
  pairing flow runs, propagates as a cancellation instead of becoming `LedgerException.Timeout` or
  `LedgerException.PairingRefused`. Waiting for the bond no longer has a 60-second limit of its own:
  the connect timeout bounds the whole setup, pairing included.
- A link that drops under the Ledger MTU handshake's write while connecting stays
  `LedgerException.Disconnected`; only a write the device refuses for authentication is
  `PairingRefused`.
- A `LedgerException.BluetoothUnauthorized` raised for a `SecurityException` from the Bluetooth stack,
  while scanning or connecting, names the permissions not granted in `missingPermissions`, or every
  required one when all of them read as granted, instead of an empty list the app could not act on.

## [5.1.0] - 2026-10-07

### Added
- `GiftCard`, a gift card read from a gift card link with `GiftCard.parse(link)`: this SDK's
  own links (`https://gift.zodl.com/#v=1&key=...&height=...`) and the legacy JSON payment-link
  encoding at `/payment-links/open#vN=` (`v1=` / `v2=` / `v3=` payloads). Exposes `origin`
  (`GiftCardOrigin`: `Zodl`, or `LegacyV1` / `LegacyV2` / `LegacyV3` for the legacy
  encoding), `network`, `birthdayHeight`, `statedAmount` (informational only), the
  issuer's free-form `description`, and `id`, a stable non-secret identifier of the card. The
  card's key is never exposed and is redacted from `toString()`. A rejected link throws
  `GiftCardException.InvalidLink`, whose `reason` (`GiftCardLinkError`) categorizes the
  failure; neither it nor the message contains any part of the link. The key is read in
  either case. A birthday height below the network's NU5 activation is rejected
  (`GiftCardLinkError.InvalidField`), as cards hold Orchard funds only. `description` is
  sanitized before it is exposed (line breaks become spaces; control characters and invisible
  bidi and format characters are removed) and is at most 512 bytes; a malformed, over-long or
  blank description, or a malformed stated amount, reads as `null` instead of rejecting the
  card. Still display `description` as untrusted text.
- `GiftCardRedeemer`, which redeems a `GiftCard` into the user's wallet through a temporary,
  isolated wallet (its own `Synchronizer` under its own alias, without exchange rates) that
  can run alongside the main wallet. `GiftCardRedeemer.new(context, card, network,
  lightWalletEndpoint, isTorEnabled, alias = GiftCardRedeemer.defaultAlias(card))`, then
  `check()` syncs the card wallet and returns `Status.Ready` / `Status.Pending` /
  `Status.Empty` with the card's balance, `redeem(toAddress, memo)` sweeps the spendable
  balance minus the ZIP 317 fee to `toAddress` and submits it, and `close()` closes and
  deletes the temporary wallet. Pass the main wallet's Tor setting as `isTorEnabled`: the card
  wallet syncs, fetches the card's birthday tree state and submits the claim over Tor when it
  is `true`, and with `false` the server sees the user's IP address together with the card's
  birthday and the claim. Redemption is created with `OvkPolicy.Discard`, so the card's issuer
  (who can rederive the card's key) cannot learn the recipient address. Funds received by the
  card less than 10 blocks ago are reported as pending and are not swept, and a card holding
  no more than the 10,000 zatoshi minimum fee reports `Status.Empty`. `redeem` must follow a
  completed `check()` on the same redeemer. Failures are reported as `GiftCardException`
  subtypes: `NetworkMismatch`, `NothingToRedeem` (nothing spendable above the fee),
  `SyncFailed` (the card wallet could not be created, for example for a birthday no bundled
  checkpoint covers, or did not sync), `NotChecked` (`redeem` before `check`), `InUse`
  (another redeemer in the process is using the same card's wallet; `close()` it first) and
  `Closed`. Each `check()` on a fresh redeemer scans from the card's birthday, which needs
  network access: the card wallet starts exactly at `GiftCard.birthdayHeight`, using the tree
  state it fetches from `lightWalletEndpoint` for that height, so no blocks below the link's
  height are scanned. If the server cannot provide it, the scan starts at the nearest bundled
  checkpoint below the birthday instead and takes correspondingly longer.
- `GiftCardRedeemer.redeem(toAddress, memo, destination)` takes the user's own `Synchronizer`
  as an optional `destination`. After the sweep is submitted, the claim transaction is recorded
  in that wallet as trusted (ZIP 315), so the wallet shows the incoming funds at once instead
  of after its next sync, and can spend them after 3 confirmations instead of the 10 it applies
  to an untrusted external receive. A failure to record never fails the redemption; it is
  reported as `Redemption.recordedInDestination == false`.
- `Synchronizer.recordTrustedTransaction(rawTransaction: RawTransaction, txId: TransactionId)`,
  which stores a transaction that was created on this device by another wallet and marks it as
  trusted (ZIP 315). It writes to the wallet database directly and works while the
  synchronizer is not synced or is stopped. Use it only for a transaction whose inputs no
  untrusted party can still spend, such as the claim of a gift card from a trusted issuer: the
  issuer of a card still holds its key, so a reorg deep enough to drop the claim (the trusted
  count, 3 blocks) would let the issuer get a competing spend mined, and trusting anything else
  lets the wallet spend funds a rollback can take back. The
  default implementation throws `UnsupportedOperationException`; the SDK's default
  synchronizer and the Slipstream synchronizer implement it.
- `Synchronizer.proposeSendMax(account, recipient, memo = null)`, which proposes sending the
  account's entire currently spendable shielded balance (Sapling, Orchard and Ironwood) to one
  recipient, with the ZIP 317 fee computed internally and deducted from it, leaving no change.
  Notes that are not yet spendable are left in the account; transparent funds are not swept.
  Throws `TransactionEncoderException.InsufficientFundsException` when nothing is spendable or
  the spendable balance does not exceed the fee; the backend reports that case as a typed
  error, so it does not depend on the wording of its message. The default implementation throws
  `UnsupportedOperationException`; the SDK's default synchronizer and the Slipstream
  synchronizer implement it.
- `GiftCardRedeemer.Status.Ready` carries `fee`, the ZIP 317 fee a redemption pays for the
  card's actual notes, and `redeemable`, the spendable balance minus that fee. `check()`
  proposes the redemption to find that fee, so a card whose notes need more than the
  10,000 zatoshi minimum fee is reported `Pending` or `Empty` rather than `Ready`, and a
  `Ready` card can always be redeemed. `GiftCardRedeemer.Redemption.amount` is what the
  redemption sent to the recipient, after the fee, as the proposal computed it.
- `GiftCardRedeemer.check(timeout, disconnectedTimeout)`: the check fails with
  `GiftCardException.SyncFailed` once the card wallet has stayed unable to reach the server
  for `disconnectedTimeout` (default `GiftCardRedeemer.DEFAULT_DISCONNECTED_TIMEOUT`, 60
  seconds, or `GiftCardRedeemer.DEFAULT_TOR_DISCONNECTED_TIMEOUT`, 2 minutes, over Tor), and
  as soon as the card wallet reports a critical error, instead of waiting for the whole
  `timeout`. Failing to reach the server while the card wallet starts counts as being
  disconnected, not as a critical error. A card wallet that started exactly at the card's
  birthday and found no transaction at all is scanned once more from the bundled checkpoint
  below the birthday before the card is reported `Empty`. A cancellation from inside the
  check, while its caller is not cancelled, fails it with `GiftCardException.SyncFailed`.
- `GiftCardRedeemer.redeem` reports a submission that throws, including one that times out, as a
  `TransactionSubmitResult.Failure` with `GiftCardRedeemer.SUBMIT_THREW_CODE`, so every
  redemption whose transaction was created returns a `Redemption`; close the redeemer and
  start over with a new one to retry.
- `GiftCardRedeemer.close()` cancels a `check()` in progress (which then fails with
  `GiftCardException.Closed`), so it returns promptly instead of waiting for the sync.
- `GiftCardRedeemer.redeem` can be cancelled until the claim transaction starts being created.
  From then on it creates, submits and records the claim in the `destination` to the end even if
  its caller is cancelled (the caller then gets the `CancellationException`), and `close()` waits
  for it before tearing the card wallet down. Before, a cancellation between creating and
  submitting left a created but unsubmitted claim, and one between submitting and recording left
  the claim untrusted in the destination (10 confirmations instead of 3).
- `GiftCardRedeemer.close()` returns after at most 30 seconds, and at once when its caller is
  cancelled, while the teardown (closing the card wallet, then erasing it) goes on in the
  background; a card wallet whose engine does not stop no longer keeps `close()` waiting forever.
  The card's alias stays held until the card wallet has been erased, so no other redeemer can use
  the card while its files may remain. A failed erase, including one after which the engine
  reports that some of the card wallet's files remain, is retried after 1, 2, 4, 8, 16 and then
  every 30 seconds, without a limit, for as long as the process lives; the alias is released once
  an erase succeeds. Only the `close()` that starts the teardown throws its failures: the card
  wallet's failure to close, once it has been erased, or the first failure to erase it, which may
  be transient while the retries go on; a later or concurrent `close()` waits for the same
  teardown and returns. Before, a failed erase released the alias anyway. Once `close()` has been
  called, `check()` and `redeem()` fail with `GiftCardException.Closed` at once, and a `redeem`
  still preparing when `close()` stops waiting fails with it rather than create its claim. A
  redeemer dropped without `close()` keeps its alias and its card wallet's synchronizer for the
  rest of the process.
- `GiftCardRedeemer.redeem` fails with `GiftCardException.Closed` when the card's key was wiped
  with `GiftCard.wipe()`, instead of an `IllegalStateException`.
- `GiftCardException.RedemptionIncomplete`: `GiftCardRedeemer.redeem` throws it when the proposal
  creates no transaction, instead of returning a `Redemption` with no results (whose
  `isSubmitted` was vacuously `true`). A transaction that was created but not accepted by the
  server is still reported in a `Redemption`, as a failed result.
- `GiftCardRedeemer.redeem` records each transaction the server accepted in the `destination` on
  its own: one that fails to record no longer keeps the others from being recorded, and they are
  recorded also when a later submission is cancelled, before the cancellation is rethrown.
  `Redemption.recordedInDestination` stays `true` only when every accepted transaction was
  recorded, so `false` can now also mean that only some were.
- `GiftCardRedeemer.storedAliases(context, network)`, the aliases of the card wallets whose
  data is stored on the device, to erase with `GiftCardRedeemers.erase` from the SDK incubator,
  which handles the card wallets of either engine, those left behind by a redeemer that was never
  closed (for example when the app was killed).
- `GiftCard.wipe()`, which overwrites the card's key in memory once every redeemer for the card
  has been closed.
- `RecipientAddress`, a unified, Sapling, transparent or TEX address validated for a network
  by the Rust backend (`RecipientAddress.new(encoding, network)`), taken by `proposeSendMax`
  and `GiftCardRedeemer.redeem`.
- `OvkPolicy` (`Sender`, `Discard`), selecting which outgoing viewing key created
  transactions' outputs are encrypted to.
- `Synchronizer.eraseAlias(appContext, network, alias)`, which deletes the local data of the
  wallet under one alias (databases, block cache and its stored submit plans) without clearing
  the preferences shared by every wallet in the process, unlike `Synchronizer.erase`. The
  synchronizer for that alias must be closed first.
- `GiftCardRedeemers` in the incubator: `new(context, card, network, lightWalletEndpoint,
  isTorEnabled, alias = GiftCardRedeemer.defaultAlias(card))` creates a `GiftCardRedeemer`
  whose temporary card wallet runs on the same sync engine as `WalletCoordinator`'s main
  wallet. On the Slipstream engine the card wallet is a second `SlipstreamSynchronizer` under
  the card's alias, beside the main one, with its own database and engine; like the default
  engine's, it starts scanning exactly at the card's birthday, from the tree state fetched over Tor
  when `isTorEnabled`, and at the bundled checkpoint below it only when that fetch fails. `storedAliases`
  lists the card wallets left on the device, and `erase(context, network, alias)` deletes one,
  including any files an earlier engine left under the same alias, without starting a
  synchronizer; it returns `true` when none of the card wallet's data remains, also when there was
  nothing to delete. It refuses, before touching any file, an alias that addresses the main wallet's
  files: the default alias, also with trailing underscores, or the legacy `ZcashSdk`.
- `SlipstreamSynchronizer.eraseAlias(appContext, network, alias)`, which deletes a helper
  wallet's Slipstream database and submit plans together with whatever an `SdkSynchronizer` left
  under the same alias, by deleting files only, while no Slipstream synchronizer can open the
  alias. A shutdown of that wallet still in flight is waited for before the synchronizers' shared
  guard is taken, so a slow helper wallet teardown never keeps the main wallet from opening. The `SdkSynchronizer` leftovers are looked for only when that synchronizer's own files
  (its block cache or pending transactions database) are present, and their deletion is
  best-effort: its failure is logged and never fails the erase. It refuses, before touching any
  file, an alias that addresses the main wallet's files: the default alias, also with trailing
  underscores, or the legacy `ZcashSdk`.
- **Breaking (binary):** `SlipstreamSynchronizer.new` takes a trailing `engineMemoryFraction`
  (default `FULL_ENGINE_MEMORY`); Kotlin call sites compile unchanged, compiled callers must be
  rebuilt. It is the share of the device's memory the engine is told the device has. The engine
  uses that figure for one decision only: below its small-device threshold (3 GiB) it switches
  from its default fetch and split budgets to fixed, smaller ones. A gift card wallet's engine is
  told half, so it takes the smaller budgets on devices below 6 GiB, where the main wallet's
  engine may still take the defaults, and the same default budgets as the main wallet's on larger
  devices; never larger ones. `newBlocking` does not take it.

### Changed
- `GiftCardRedeemer.new` is deprecated: it always runs the card wallet on `SdkSynchronizer`,
  whatever engine the app syncs with. Use `GiftCardRedeemers.new` from the incubator.
- `GiftCardRedeemer.check` fails at once with `GiftCardException.SyncFailed`, carrying the
  failure, when the card wallet latches a setup error (`Synchronizer.setupError`), as the
  Slipstream engine does instead of throwing out of its creation; such a card wallet is closed
  and erased, so the next `check()` starts over with a new one. `check` waits, within its
  `timeout`, for the card wallet's account to be created, which on the Slipstream engine happens
  only after the wallet has resolved where to start scanning. A card wallet on the Slipstream
  engine reports `DISCONNECTED` while idle before its first sync pass, and reports trouble
  reaching the server as being idle or as syncing that does not advance; for such a wallet,
  `disconnectedTimeout` bounds how long it may go without any sync progress before it is synced,
  idle before its first pass included, and the check then fails with `SyncFailed`. A failed sync
  pass the engine reports (an engine error, not a network outage) is retried at most
  `GiftCardRedeemer.MAX_PROCESSOR_ERROR_RETRIES` (2) times per check, after which the check fails
  with it. On the Slipstream engine, `check` counts the card wallet's balance only once the wallet
  has scanned up to the chain tip, and watches a card that still looks empty for 15 more seconds
  (30 over Tor) before it reports `Empty`, so that a freshly funded card is no longer reported
  `Empty` on its first check and `Pending` only on the next. A card that holds nothing and has
  already sent a transaction (one redeemed or spent before) is reported `Empty` at once, without
  that wait. The card wallet resolves where to start scanning while its database is created,
  rather than after it.
- `SlipstreamSynchronizer.new` works on its own copy of the setup's seed, which it overwrites with
  zeros once its deferred preparation has settled, so a caller may wipe its seed as soon as `new`
  returns; before, a caller that did so (as the gift card redeemer does) left the preparation
  creating the account from a zeroed seed. A `new` call cancelled after the instance was built
  closes that instance and waits for its shutdown before rethrowing.
- `SlipstreamSynchronizer.erase` also deletes the wallet's submit-plan preferences, so an erased
  wallet leaves no record of its transactions behind.
- The Slipstream synchronizer downloads the Sapling parameters only for a proposal that spends
  or creates a Sapling note, as the default synchronizer already did; an Orchard-only send, such
  as a gift card redemption, never fetches them.
- **Breaking (binary and for implementers):** `Synchronizer.createProposedTransactions` and
  `Broadcaster.createProposedTransactions` take
  an `ovkPolicy: OvkPolicy = OvkPolicy.Sender` parameter. Existing call sites compile
  unchanged and keep the previous behavior. Any implementer or test fake of `Synchronizer` or
  `Broadcaster` must add the parameter to its override. With `OvkPolicy.Discard`, nobody
  holding the account's keys can recover the recipients, values or memos of the created
  outputs, including the sending wallet itself if its local data is lost.
- Creating transactions from a proposal that neither spends nor creates a Sapling note
  (including change) no longer downloads the Sapling parameters (about 50 MB) first, so such
  sends work on a device that has never fetched them. Proposals that involve Sapling still
  download them as before.
- The Rust backend now builds on the NU7 pre-release generation of the underlying Zcash
  Rust crates and the `zodl-slipstream` 0.4.0-pre.1 engine.
- Every unified address, unified full viewing key and unified incoming viewing key string
  the SDK returns is ZIP 316 revision 0, with every receiver or item it carries, as before
  the crate move. Revision 2 is used only for a value revision 0 cannot represent (one with
  expiry metadata, a P2SH viewing-key item, or only transparent items). Decoding still
  accepts both revisions.
- Coinholder voting is built on `zcash_voting` 5.1.1-rc.3 as it stands at the head of
  valargroup/zcash_voting#373, the pull request that moves its librustzcash backend to
  the NU7 pre-release crates. No release carries that change yet, so the Rust backend
  takes the crate, and the crates under it that the change also needs, from git
  revisions. crates.io already has releases with the same version numbers built on the
  Ironwood generation, so these git revisions are replaced only together, once NU7-based
  releases exist under new version numbers. The voting API is unchanged.

### Fixed
- Two synchronizers running in the same process (different aliases) no longer overwrite each
  other's stored transaction submit plans; previously the later writer could drop a plan the
  other had stored, so a created transaction was not resubmitted to the endpoints it was
  submitted to.
- `Synchronizer.erase` now also deletes a database's SQLite shared-memory (`-shm`) file.
- With the Slipstream synchronizer, a received transaction no longer stays `Pending` after it
  reaches 10 confirmations: `allTransactions` and `getTransactions(accountUuid)` now recompute
  `transactionState` whenever the chain tip moves, not only when the set of transactions
  changes.
- With the Slipstream synchronizer, `TransactionOverview.isTrusted` now reports the wallet's
  stored trust status (for example a gift-card claim recorded as trusted) instead of always
  `false`; `spentNoteCount` and `poolCrossingValue` are now populated as well.
- `TransactionOverview.transactionState` of a received transaction with `isTrusted == true`
  (for example a gift-card claim) is now `Confirmed` at 3 confirmations, the ZIP 315 trusted
  count at which its funds become spendable, instead of 10. Untrusted received transactions and
  sent transactions are still `Confirmed` at 10. This applies to both synchronizers; no call-site
  change is needed.
- `Synchronizer.recordTrustedTransaction` now throws when the transaction does not involve this
  wallet and so was not stored, instead of returning normally with no trust status recorded, and
  `RustBackend.setTransactionTrust` throws for a transaction it does not find among the wallet's
  stored transactions, including a stored one whose raw bytes the wallet does not hold. A gift
  card claim recorded in a wallet it does not pay therefore reports
  `GiftCardRedeemer.Redemption.recordedInDestination` as `false`; the redemption itself is
  unaffected.
- The JNI entry points `branchIdForHeight`, `putUtxo`, and the pool-migration entry points
  `recordTransferResultNative`, `hasOverdueTransfersNative`, `nextDueTransferNative`, and
  `nextStepNative` now reject negative or out-of-range block heights with an exception instead
  of silently wrapping them to a `u32`, which could select an incorrect consensus branch id,
  persist a bogus UTXO height, or misjudge migration transfer timing. The migration commit and
  Keystone QR entry points' plan-handle and fragment-length parameters got the same treatment
  (MOB-1694).

### Security
- Hardened key handling across the JNI boundary: on the Rust side, the metadata-key halves passed
  into `derivePrivateUseMetadataKey` are now held in zeroize-on-drop buffers instead of plain
  vectors; on the Kotlin side, transient copies of key material created while crossing the JNI
  boundary are zeroed as soon as they are no longer needed. Not covered: the derived `zip32` key
  structs on the Rust side are not wiped on drop until a `zip32` release carrying zcash/zip32#34
  is picked up, and `DerivationTool.deriveArbitraryWalletKey` / `DerivationTool.deriveArbitraryAccountKey`
  return the derived key itself as a plain `ByteArray`, so there is no SDK-side copy to wipe - that
  array is caller-owned key material and the caller is responsible for zeroing it once done, as their
  documentation now states. This is defense-in-depth and best-effort only - the JVM may retain
  unreachable copies (GC compaction, JIT) that cannot be cleared from application code - and it makes
  no changes to the public API (MOB-1689).

## [5.0.0] - 2026-09-25

### Added
- `TransactionEncoderException.AnchorNotFoundException`, thrown by
  `Synchronizer.createProposedTransactions` and `Broadcaster.createProposedTransactions`
  when transactions cannot be created from a proposal because no anchor is computable at
  the height the proposal anchors to
  (`zcash_client_backend`'s `ProposalError::AnchorNotFound`). When
  `Synchronizer.createPcztFromProposal` fails for the same reason, the
  `CreatePcztFromProposalException` it throws now carries this exception as its `cause`.
  The failure previously surfaced only as the generic
  `TransactionEncoderException.TransactionNotCreatedException` (or the generic PCZT
  exception), identifiable only by matching the formatted Rust error message. The new
  exception is a sibling of `TransactionNotCreatedException`, not a subtype: code that
  catches `TransactionNotCreatedException` around `createProposedTransactions` and
  needs to handle this case must add a catch for the new exception. Scanning
  creates a checkpoint at every height a proposal can anchor to, so the expected
  recovery is to sync further and then create a new proposal; the failed proposal
  anchors to the same height, so retrying it unchanged is not expected to succeed on
  its own.

### Removed

- `VotingDbSession.hasCompleteWitnesses(roundId, bundleIndex, notes)`, added in 3.3.0 for callers
  that cached witnesses in an earlier precompute pass. The round driver generates witnesses itself
  inside `VotingRoundSession.run`, so there is no caller-side witness cache left to check.

### Changed

- **Breaking: shielded voting's public surface is replaced by a round-driver API.**
  `VotingDbSession`/`VotingSdk` no longer expose the caller-drives-every-step methods a
  round used to be advanced through one at a time -- `buildGovernancePczt*`,
  `buildAndProveDelegation`, `buildVoteCommitment`, `buildSharePayloads`, `initRound`,
  `storeWitnesses`, `recordShareDelegation`, `getDelegationSubmission*`, `getVotes`,
  `markVoteSubmitted`/`markShareConfirmed`, and about twenty more (roughly 30 methods in
  total). In their place, `VotingDbSession.openRoundSession`/`ensureRound` and the new
  `VotingRoundSession`/`VotingShareTrackingSession` interfaces (`run`, `setBallotIntents`,
  `getKeystoneSigningRequests`/`storeKeystoneSignatures`, `cancel`, `plan`) hand the crate's
  own `RoundExecutor`/`RoundDriver` ownership of a round's build/prove/submit sequencing --
  callers drive one round session to completion instead of one JNI call per step.
  `configureVoting()` sets the process-wide proving-pool policy once, replacing per-call
  tuning. `precomputeDelegationPir`/`precomputePirProofs`/`precomputeSnapshotBundles` remain
  (the last two are new) for callers that want to warm PIR ahead of a round starting.
- **Breaking: voting traffic is routed over Tor through a `VotingTorLease`.**
  `Synchronizer.acquireVotingTorLease()` returns a lease on the synchronizer's shared Tor
  runtime; `VotingDbSession.openRoundSession`, `precomputeDelegationPir`,
  `precomputePirProofs`, `precomputeSnapshotBundles` and `VotingShareTrackingSession.run`
  take it as `torLease: VotingTorLease?` (`null` when Tor is disabled, for plain HTTP).
  `precomputeDelegationPir` gained this parameter; it previously always went over plain
  HTTP. The lease keeps the Tor runtime alive across a `Synchronizer` close or rebuild, and
  `VotingTorLease.release()` releases against the Tor client that issued it -- idempotent,
  and safe from a cancelled coroutine. Callers release it after closing every session it was
  passed to.
- Shielded voting's PIR client is no longer cached per open voting DB. `precomputeDelegationPir`
  connects a fresh client outside the voting DB lock on every call, over Tor when a lease is
  given, so each call pays the Tier-0 dataset download again. `precomputePirProofs` and
  `precomputeSnapshotBundles` hold the voting DB lock for their full duration, PIR round-trips
  included.
- Shielded voting now builds against `zcash_voting` 5.1.0 (`voting-circuits` 0.12.x), up from
  4.0.0-rc.2. The crate's default backend is still upstream librustzcash (`lrz`), so the
  native library still links exactly one copy of each Zcash crate.

## [3.3.0] - 2026-09-16

### Added
- `VotingDbSession.hasCompleteWitnesses(roundId, bundleIndex, notes)` reports whether the witnesses
  already cached for a bundle exactly cover its notes. Callers that persisted witnesses in an earlier
  precompute pass can use it to skip regenerating them instead of paying for the work twice.

### Changed
- Shielded voting's delegation and vote proofs no longer hold the voting DB lock, so two bundles of a
  round can prove at once.
- Shielded voting no longer holds the voting DB lock across a PIR handshake, and a panic inside a
  proof or a PIR handshake no longer leaves the voting DB unable to prove for the rest of its life.
- Shielded voting's PIR client is now connected once per open voting DB and reused by delegation
  precompute and proof generation for every bundle of a round, instead of being rebuilt - tokio
  runtime, TLS client, tier parameters and a full Tier-0 dataset download - on each of those calls.
- Shielded voting now builds against `zcash_voting` 4.0.0-rc.2 (`voting-circuits` 0.12.0). The vote
  chain's circuit and verification key change with it: proposal ids may now range from 1 to 50 instead
  of 1 to 15, as required for the 37-question Retroactive Grants round, and a client on the previous
  circuit is rejected with `ConstraintSystemFailure` once the chain upgrades. The Rust API the SDK
  wraps is unchanged; the crate's default backend is upstream librustzcash (`lrz`), so the native
  library still links exactly one copy of each Zcash crate.

## [3.2.1] - 2026-09-15

### Changed

- `Synchronizer.getTorHttpClient` on the Slipstream engine now always provides a Tor client, created lazily on
  first use, even when neither Tor nor exchange rates are enabled. Callers such as the app's currency picker
  no longer fail with `TorUnavailableException` when Tor is off; the legacy engine keeps the old gate.

### Removed

- `Synchronizer.initializationError` and `Synchronizer.InitializationError`. Tor client creation has been lazy
  since it moved off the construction path, so the property was never non-null and nothing consumed it.

## [3.2.0] - 2026-09-08

### Added
- `Synchronizer.evaluateServerSwitch(current, candidates, fetchThreshold, blocksToFetch)` benchmarks the
  current server together with every candidate endpoint (RPC validation, then a timed compact-block stream
  capped at `fetchThreshold`) and applies a hysteresis policy, returning the endpoint to switch to or
  `null` to stay. A switch is only recommended when the best candidate beats the current server by at
  least 200 ms and by at least 25 % of the current score, or when the current server fails benchmarking in
  two consecutive evaluations. Only the former is held off for thirty minutes after the previous switch:
  leaving a server that could not be measured twice in a row is a failover rather than churn, and the two
  consecutive failures are already its gate. The current server is measured whether or not `candidates`
  contains it, so a host dropped from the caller's list keeps its chance to win instead of being abandoned
  unmeasured. The consecutive-failure count belongs to the server it was accrued against, so a current
  endpoint that changes between evaluations - a manual server pick, say - starts it over. Both the count
  and the cooldown live in memory for the lifetime of the process, so they survive the Synchronizer rebuild
  a switch causes, and the cooldown is measured on `SystemClock.elapsedRealtime()` so that it keeps running
  while the device sleeps (MOB-1832).
- `Synchronizer.confirmServerSwitch(endpoint)` tells the SDK that a recommended switch was actually
  applied: it starts the consecutive-failure count over against `endpoint` and starts the switch cooldown.
  `evaluateServerSwitch` itself only counts failures, so a recommendation the caller declines - a
  transaction in flight, a failed write - leaves the wallet able to be offered the same way off a broken
  server on the next evaluation (MOB-1832).
- `Synchronizer` gains both members as abstract, so any implementer or test fake must now provide them
  (MOB-1832).
- `PaymentUriParser`, a Rust-backed API that validates Bitcoin, Ethereum, Litecoin, and Solana
  payment URIs and returns typed payment request models without floating-point amount conversion.

### Changed
- **Breaking: the published artifacts have moved to the Maven group `com.zodl.android`, from
  `cash.z.ecc.android`.** All five publications are affected - `zcash-android-sdk`,
  `zcash-android-backend`, `zcash-android-sdk-incubator`, `lightwallet-client` and
  `zcash-android-sdk-slipstream` - so `cash.z.ecc.android:zcash-android-sdk` becomes
  `com.zodl.android:zcash-android-sdk`, and so on for the rest. Consumers must update their dependency
  coordinates, and any repository content filter naming the old group - an `includeGroup("cash.z.ecc.android")`
  on the snapshot repository, say - must name `com.zodl.android` instead, or resolution fails with an
  unresolved-dependency error and no hint as to why. Java/Kotlin package names are unchanged: only the
  publication coordinates move, so no import or call site needs editing.

### Fixed
- `Synchronizer.getFastestServers` now actually streams the latest blocks in its second validation stage.
  The `getBlockRange` call returned a cold flow that was never collected, so the 60-second fetch check
  measured nothing and every server that passed RPC validation also passed the fetch stage. Servers that
  fail or time out while streaming the latest 100 blocks are now ruled out, and the call can take
  correspondingly longer (MOB-1832).
- The server benchmark scores every candidate on one common block range - the requested number of blocks
  ending at the lowest chain tip any survivor reported - instead of anchoring the range on each server's
  own tip. Servers a block apart used to be timed on different blocks, whose compact sizes differ by
  orders of magnitude, so the scores compared payloads rather than servers (MOB-1832).
- The server benchmark no longer leaks gRPC connections. The client of the candidate being streamed, and
  every client created during RPC validation, are now disposed from a `NonCancellable` `finally`, so a
  cancelled evaluation - which the app triggers on every foreground edge - or a throw mid-validation
  closes the channel instead of abandoning it (MOB-1832).
- The server benchmark's RPC validation stage runs its candidates in parallel again, and caps
  `getLatestBlockHeight` with the same five-second timeout `getServerInfo` already had, so a server that
  accepts a connection and then never answers can no longer stall the whole evaluation (MOB-1832).
- The server benchmark's block-fetch stage honours the Tor flag instead of always opening a direct
  connection, so benchmarking no longer exposes the user's address to every bundled host while Tor is on.
  The stage is shared, so this covers `Synchronizer.getFastestServers` as well as the switch evaluation
  (MOB-1832).
- The benchmark's wallet-client disposal is capped at five seconds. It runs uncancellably, so a gRPC
  shutdown that hangs rather than throws would otherwise be unstoppable and would wedge every later
  evaluation behind it (MOB-1832).
- Sends no longer crash with "database is locked" when they race the synchronizer's own
  block-write bursts on the same wallet database; the connection now waits up to 15s for the
  lock instead of failing instantly (MOB-1743).
- `WalletCoordinator` no longer crashes the app on every launch when the persisted wallet's seed
  does not match the existing wallet database (`InitializeException.SeedNotRelevant`, e.g. a
  long-lived wallet originally created under a different app). The failure is now caught and
  exposed via the new `WalletCoordinator.isSeedMismatch: StateFlow<Boolean>` instead of
  propagating out of `synchronizerOrLockoutId`. This is also caught for the Slipstream engine,
  which defers this failure past `Synchronizer.new()` rather than throwing it synchronously -
  the previous fix attempt only covered the synchronous (default-engine) case, so it was dead
  code on the default Slipstream build. New `Synchronizer.setupError: StateFlow<Throwable?>`
  carries the same latched failure `onSetupErrorHandler` does, so `WalletCoordinator` can detect
  it without taking over that single-slot handler - which a host app assigns its own handler to
  on every synchronizer it receives, and whichever side assigned it last would otherwise silently
  disable the other's setup-error handling (MOB-1397).
- The Sapling proving parameters download (`SaplingParams`, ~50MB spend params) now retries up to
  3 attempts with exponential backoff on `IOException` instead of failing outright on the first
  transient network blip. Previously, a single `SocketTimeoutException` or `UnknownHostException`
  resolving `download.z.cash` mid-download aborted `createProposedTransactions` before the actual
  broadcast was ever attempted, and since nothing was cached on failure, the same full download
  re-ran from scratch on every subsequent send attempt (MOB-1744).

### Removed
- The internal EIP-681 payment-URI types in `zcash-android-backend` - `Eip681`,
  `RustEip681Tool` and `JniEip681TransactionRequest` under `cash.z.ecc.android.sdk.internal`, together
  with their Rust counterpart - in favour of `PaymentUriParser`, which covers Ethereum alongside
  Bitcoin, Litecoin and Solana. They sat under an `internal` package but were Kotlin-`public` on the
  `zcash-android-backend` surface, so a consumer that reached for them directly must move to
  `PaymentUriParser` (#7).

## [3.1.1] - 2026-08-25

### Added
- `TransactionEncoderException.InsufficientFundsException` is thrown - by both the upstream and the
  Slipstream engine - when a proposal cannot be created because the account lacks the spendable funds
  to cover the requested amount together with its fee. It replaces
  `ProposalFromParametersException`/`ProposalFromUriException`/`ProposalShieldingException` for that
  specific failure, so callers no longer have to match on the Rust layer's error message (MOB-1723,
  #680).
- `PcztException.MultiStepProposalUnsupportedException` is thrown by `createPcztFromProposal` when the
  given proposal needs more than one transaction. Only TEX (ZIP-320) payments produce such proposals,
  so this is what a caller sees when it tries to pay a TEX address with an external signer (MOB-1723).

### Changed
- The Slipstream engine's `proposeTransfer`, `proposeFulfillingPaymentUri`, `proposeShielding` and
  `proposeOrchardToIronwoodMigration` now report failures with the same `TransactionEncoderException`
  subtypes the upstream engine uses, instead of letting the raw Rust `RuntimeException` escape
  (MOB-1723).
- The raw `Backend`/`RustBackend` API now validates numeric arguments (block heights must be
  in the unsigned 32-bit range; indices and counts must be nonnegative) and throws
  `IllegalArgumentException` before crossing the JNI boundary (MOB-1765).

### Fixed
- All JNI entry points now convert caller-supplied numeric arguments (network ids, the UTXO
  output index, Tor dormant mode) with checked conversions instead of unchecked casts, so
  out-of-range values fail with an exception instead of silently wrapping (MOB-1764).

## [3.1.0] - 2026-08-20

### Added
- Shielded voting: `voteSubmission(roundId, bundleIndex, proposalId)` returns `JniVoteSubmission`,
  the chain-ready fields needed to resend a cast-vote transaction before it confirms, without the
  helper-share payloads that go stale once the tree position is recorded.
- Shielded voting: `recordVcPosition(roundId, bundleIndex, proposalId, vcTreePosition)` records
  the confirmed position of the vote commitment in the vote commitment tree.
- New artifact `cash.z.ecc.android:zcash-android-sdk-slipstream`. The Slipstream sync engine, which
  used to live inside `zcash-android-sdk` under the `com.zodl.slipstream` package, is now its own
  Gradle module (`:slipstream-lib`) and its own published library. Consumers of
  `zcash-android-sdk-incubator` get it transitively at runtime scope and need no explicit
  dependency; the package names are unchanged, so direct `com.zodl.slipstream` call sites keep
  compiling once the artifact is on the classpath. The engine module compiles against
  `zcash-android-sdk`'s `internal` declarations through a Kotlin friend-module relationship, so the
  two artifacts are version-locked siblings and must always be used at matching versions.
- New Gradle property `IS_SLIPSTREAM_ENABLED` (default `true`) decides at SDK build time whether a
  build carries Slipstream at all. With it set to `false`, `:slipstream-lib` is not configured, the
  `slipstream` Cargo feature is off — so `libzcashwalletsdk.so` carries no
  `Java_com_zodl_slipstream_*` exports — nothing Slipstream is published, and `WalletCoordinator`
  drives the classic `Synchronizer`.

### Changed
- The SDK is now licensed under the GNU Affero General Public License, version 3 only
  (AGPL-3.0-only) instead of the MIT License. An application that incorporates it must make the
  complete corresponding source of that application available under the AGPL to its users,
  including users who interact with it over a network, and no permission is granted to distribute
  such an application through Google Play or any other channel whose terms are incompatible with
  the AGPL. A commercial license is available for applications that cannot meet those conditions;
  see `COMMERCIAL-LICENSE.md`. `LICENSE-EXCEPTIONS.md` covers Google Play distribution, the
  MIT-licensed upstream this work derives from (reproduced in `LICENSE-MIT`), and trademark use.
- Updated the `zcash_voting` dependency to `2.0.0-rc.5` 
- **Shielded voting works again, on a source-incompatible API.** 2.8.0-rc.1 shipped with the
  voting module switched off and `VotingRustBackend` deprecated at `ERROR` level; the module is
  built into the native library again and that deprecation is removed, so `VotingRustBackend` and
  the `sdk-lib` typesafe wrapper around it are usable. The surface is not the one that existed
  before 2.8.0-rc.1, because it is now built on `zcash_voting` 2.0.0-rc.3: the native entry points
  went from 60 to 55, because three were added and eight were removed — seven of them public API,
  the eighth a test fixture — and nine of the survivors changed their parameter lists, one of them
  without changing its signature. A wallet that stayed on a pre-2.8 release to keep voting working
  should expect to revisit every voting call site, and cannot carry a round's existing state across
  the upgrade — in particular, hotkeys created by an earlier SDK version do not carry over,
  because they were derived from the wallet seed and hotkeys no longer are. The entries below
  enumerate the delta.
- **Shielded voting: hotkeys are no longer derived from the wallet seed, and the application must
  persist them.** `VotingRustBackend.VotingDb.generateHotkey` now takes a network id instead of a
  seed and returns `JniVotingHotkey(storedSecret, rawOrchardAddress, addressIndex)`. A voting
  hotkey is app-owned random material generated inside `zcash_voting`, so every call returns a
  different one and **`storedSecret` cannot be recovered or re-derived from anything else** — not
  from the wallet seed phrase, not from the wallet database, not from the chain. Consequences a
  wallet must design around:
  - The application must store `storedSecret` in platform secure storage, keyed by round, before
    the delegation transaction is broadcast, and hand it back to `buildGovernancePczt`,
    `buildGovernancePcztFromSeed`, `buildAndProveDelegation`, `commitVote` and
    `deriveHotkeyRawAddress` for the rest of the round.
  - **Restoring a wallet from its seed phrase does not restore the ability to vote** in a round
    whose hotkey secret was not separately backed up.
  - **Losing `storedSecret` forfeits the voting power already delegated to that hotkey** for the
    round; the delegation cannot be reissued to a new hotkey.
  `JniVotingHotkey.toString()` is redacted so the secret cannot reach a log through string
  interpolation or the generated `data class` rendering. Its constructor and `copy()` are now
  public, where the `HotkeyPublicKey` type it replaces restricted both: the length validation that
  guards hotkey material lives in the `sdk-lib` wrapper around `generateHotkey`, and that wrapper's
  tests are in a different Gradle module, so they cannot fabricate the malformed hotkey the check
  exists to reject unless the constructor is public. Constructing a `JniVotingHotkey` grants no
  capability, because every native entry point takes the raw `storedSecret` bytes rather than this
  carrier.
- Shielded voting: `JniNoteInfo`, `JniSharePayload` and `JniShareDelegationRecord` now redact their
  `toString()`, as `JniVotingHotkey`, `JniVoteCommitResult` and `JniVoteSubmission` already did.
  The generated `data class` rendering would otherwise print note spending randomness and a full
  unified viewing key, a vote commitment's primary blind, and a share nullifier into any log line
  that interpolates one of them.
- Shielded voting: `JniRoundState.hotkeyAddress` and `JniRoundState.delegatedWeight` are now
  always `null`. `zcash_voting` does not populate either field, so a caller that reads the hotkey
  address from the round state reads null regardless of what hotkey generation did. Recover the
  address with `deriveHotkeyRawAddress` from the persisted `storedSecret`, and read the delegated
  weight from the bundle weights `setupBundles` returned.
- Shielded voting: a vote is "submitted" by having a recorded transaction hash rather than by a
  separate flag. `storeVoteTxHash` and `markVoteSubmitted` collapsed into a single
  conflict-checked `markVoteSubmitted(roundId, bundleIndex, proposalId, txHash)`. Recording the
  same hash twice is idempotent; recording a *different* hash for a vote that already has one now
  **fails** instead of silently overwriting, so a wallet keeps polling the transaction it
  originally submitted.
- Shielded voting: `buildVoteCommitment`, `signCastVote` and `buildSharePayloads` collapsed into a
  single `commitVote`, which builds, signs and stores the commitment and returns the helper-share
  payloads on `JniVoteCommitResult.sharePayloads`. `JniVoteCommitmentResult` is renamed to
  `JniVoteCommitResult`; it no longer carries `voteRoundId`, `sharesHash`, `shareBlinds`,
  `shareComms` or `alphaV`, and it gains `voteAuthSig` and `sharePayloads`. Of the five dropped
  fields, `shareBlinds` and `alphaV` stop crossing the JNI boundary altogether — that recovery
  material is owned by `zcash_voting` now. The other three merely moved: `sharesHash` and
  `shareComms` are on `JniSharePayload`, and `voteRoundId` is on `JniVoteSubmission`.
- Shielded voting: `getDelegationSubmission` now takes a caller-supplied `spendAuthSig` (64 bytes)
  over the ZIP-244 `sighash` (32 bytes), and `getDelegationSubmissionWithKeystoneSig` is removed.
  Software and hardware signing have converged: `zcash_voting` no longer derives account keys or
  signs, so every signer hands back a signature.
- Shielded voting: `initRound` takes a `networkId` and binds the round to that network, and a
  round id must be 64 lowercase hex characters encoding a canonical Pallas field element.
  `buildGovernancePczt`, `buildGovernancePcztFromSeed` and `buildAndProveDelegation` take
  `hotkeyStoredSecret` in place of `hotkeyRawAddress` / `hotkeySeed`, and `buildAndProveDelegation`
  additionally takes `fvkBytes`, `seedFingerprint`, `accountIndex` and `roundName`, because the
  only public constructor for the delegation keys requires the whole hotkey.
- **Shielded voting: `deriveHotkeyRawAddress(ByteArray, Int)` kept its signature and changed its
  meaning.** The first parameter was `hotkeySeed`, derived from the wallet seed; it is now
  `hotkeyStoredSecret`, the app-owned random secret `generateHotkey` returns. Because the
  signature is byte-identical, **every existing call site compiles unchanged**, and a compiler
  error will not point at this one. Worse, it does not fail at run time either: a BIP-39 seed is
  64 bytes and the stored secret is required to be 64 bytes, so a wallet that keeps passing its
  wallet seed is accepted without error, silently returns the address of a hotkey nobody
  delegated to, and turns the wallet seed into per-round hotkey material held in whatever storage
  the caller used for a value that was previously derivable. Audit every `deriveHotkeyRawAddress`
  call by hand and pass the persisted `storedSecret`.
- Shielded voting: `recordShareDelegation` no longer takes a `nullifier`; it is derived natively
  from the vote's own recovery state.
- Shielded voting: `setupBundles` rejects an empty note set instead of returning a zero-bundle
  result.
- Shielded voting: `getCommitmentBundle` returns null until the vote is confirmed — its
  transaction hash recorded via `markVoteSubmitted` *and* its vote-commitment tree position
  recorded via the new `recordVcPosition` — and for a vote that was never stored. Use the new
  `voteSubmission` for a pre-confirmation resend, then `recordVcPosition`, then
  `getCommitmentBundle` for fresh helper-share payloads.

### Removed
- Shielded voting: `decomposeWeight`, `buildSharePayloads`, `signCastVote`, `buildVoteCommitment`,
  `storeCommitmentBundle`, `storeVoteTxHash` and `getDelegationSubmissionWithKeystoneSig`, along
  with the `HotkeyPublicKey` type and `JNI_HOTKEY_PUBLIC_KEY_BYTES_SIZE` (replaced by
  `JNI_HOTKEY_STORED_SECRET_BYTES_SIZE` and `JNI_ORCHARD_RAW_ADDRESS_BYTES_SIZE`). The underlying
  `zcash_voting` entry points are either gone or no longer public; the `### Changed` entries above
  say what replaces each one.
- **Breaking for `zcash-android-sdk-incubator` consumers:** `WalletCoordinator`'s
  `isSlipstreamEnabled` constructor parameter is gone. Which sync engine backs the coordinator is
  now decided when the SDK is built, by `IS_SLIPSTREAM_ENABLED`, rather than by the calling
  application at runtime. Applications that passed `isSlipstreamEnabled = true` should drop the
  argument and consume an SDK build that has the flag on (the default); applications that passed
  `false`, or relied on the parameter's `false` default, need an SDK build with the flag off.

### Fixed
- The native library no longer links two copies of the Zcash crate graph (#2056). `zcash_voting`
  moved from its crates.io `=0.11.0` pin to `2.0.0-rc.3`. The old pin
  required the pre-Ironwood librustzcash family, which cargo resolved *alongside* this crate's
  Ironwood family, so every build carried two copies each of `orchard`, `pczt`, `shardtree`,
  `zcash_address`, `zcash_keys`, `zcash_primitives`, `zcash_protocol` and `zcash_transparent`.
  Each of those now resolves exactly once. Duplicated crates are not merely wasted space in the
  shipped `.so`: two copies of a crate are unrelated types to the compiler, so a value that crosses
  between voting and the rest of the wallet as bytes rather than as a Rust type — a note
  commitment, a nullifier — compiles cleanly while feeding one `orchard` generation's output into
  another's circuit. That hazard is why voting was switched off in 2.8.0-rc.1 rather than simply
  rebuilt, and removing it is what allows it back on.
- Resubmission no longer permanently drops a pending submit plan for a wallet-created transaction
  missing from the derived history view: the wallet store is consulted before pruning - the plan
  is kept while the transaction exists and is unexpired (or expiry-disabled), and kept when the
  store read is inconclusive (MOB-1717).
- A transaction whose raw bytes cannot be read during resubmission is skipped and retried next
  sync cycle instead of aborting the sync pass with `TransactionNotFoundException` (MOB-1717).
- Slipstream's post-create transaction readback reads the `transactions` base table instead of
  `v_transactions`, so sending/shielding no longer fails when the history view has not projected
  the newly created transaction (MOB-1717).

## [3.0.2] - 2026-08-13

### Fixed
- A newly created transaction now becomes visible in `Synchronizer.allTransactions` on the next
  engine tick (~2 s) instead of only after its network broadcast round-trip resolves: the
  Slipstream broadcaster pokes the engine's transaction-change signal at store time in both
  `createProposedTransactions` and `createTransactionFromPczt`, in addition to the existing
  submit-time poke. Under a degraded network the submit-time-only poke left a sent transaction
  invisible in the Activity list for the whole multi-endpoint submit window (MOB-1584).
- Migration Keystone batch signing no longer stalls for seconds when building the first note-split
  PCZT of a run: spendable-note selection is now cached for the lifetime of one migration call
  instead of being re-queried from the wallet database on every note the plan spends (MOB-1669).
- Spendable balance no longer stays pinned at zero indefinitely (with a correct total balance and a
  `SYNCED` status) after an Orchard→Ironwood migration (MOB-1667). Three defects chained into that
  state, and all three are fixed:
  - the `readyToBroadcast` leg of the migration sync block had no time bound, unlike the other two
    legs. Its escape - the plan's stale-plan expiry - is evaluated against the scanned tip, which
    only advances while sync runs, so a migration driver that never ran again (a background worker
    killed by an aggressive OEM scheduler) paused sync forever. It is now capped at three privacy
    sync buffers of continuous readiness, re-armed by every live transfer attempt;
  - `Synchronizer.pause()` stopped the engine's poll loop, which performs only local reads and
    never gated the network session it was supposed to decorrelate; the pause therefore froze the
    balances, heights and status the host renders - and forced `status` to `SYNCED` while they were
    frozen. Pausing now suppresses `syncBurst` and transaction resubmission only, keeps polling, and
    reports the engine's real status. `resume()` restarts an engine a preceding `onBackground()`
    stopped instead of polling a dead session;
  - the stale-tip spendable mask now fails open after 15 minutes of consecutive stale ticks. It
    could otherwise never lift, because the engine's `tipFresh` flag latches only when a full
    network prologue completes. Showing spendable against an unverified tip cannot lose funds - a
    spend built on a stale tip fails at propose or broadcast.

## [3.0.1] - 2026-08-08

### Changed
- `OrchardMigrationSdk` external-signing APIs now carry PCZTs as `Pczt` instead of raw
  `ByteArray`, including `KeystoneBatchSignedPczts` and `UnsignedPreparationPczt`; callers must
  wrap signer output in `Pczt` and use `Pczt.toByteArray()` when sending it to external devices.
- `TransferResult.Success.txId` is now `TransactionId` instead of `String`; callers that need the
  display encoding must use `TransactionId.txIdString()`.

### Fixed
- `ImportAccountCheckpointsNotReadyException` and Slipstream account-loading logs no longer expose
  backend exception details that could contain sensitive wallet input.
- Transaction status no longer flickers back to Pending during a synchronizer rebuild (e.g. an
  automatic server switch) - restored the DB-backed chain-height fallback the legacy synchronizer
  had for this gap, which was dropped when this path was ported to the Slipstream engine.
- Expired transactions with no `block_time` (never mined) now get an estimated timestamp from the
  block-height gap to the chain tip, instead of a null timestamp that sorted the transaction as if
  it happened at the end of today regardless of how long ago it actually expired.

## [3.0.0] - 2026-08-08

### Added
- `CompactBlockProcessor.enhanceTransactionDetails` and the per-transaction `enhanceTransaction`
  step now emit structured diagnostic logs at each step of an enhance cycle — cycle start with
  request count, per-request type, fetch response shape (whether a tx was returned, whether it
  has a mined height), the decision taken (`setTransactionStatus` or `decryptAndStoreTransaction`),
  per-request errors with error type, and cycle completion. Logs use opaque per-request
  correlation ids (no transaction ids, addresses, or other PII) so production logs are debuggable
  for future stuck-transaction reports without exposing user-identifying data.
- `TransactionOverview.spentNoteCount`, the number of the account's own notes the
  transaction spent.
- `TransactionOverview.poolCrossingValue`, the value that crossed shielded pools when
  the transaction is a wallet-internal transfer between them, such as an Orchard to
  Ironwood migration, and `null` when it is not one. For such a transaction
  `TransactionOverview.netValue` is only the fee, so this is the amount to present to
  a user rather than the balance delta.
- `TransactionOverview.isTrusted`, whether the transaction's outputs become spendable
  after the trusted confirmation count rather than the untrusted one.
- `TransactionOverview.zip318Kind`, a new `Zip318Kind` reporting how a transaction
  classifies against ZIP 318, the Orchard to Ironwood pool migration.
  `Zip318Kind.NOT_CLASSIFIED` means the wallet has not looked at the transaction,
  not that the transaction is not a migration, and warrants no label in a UI; a
  transaction the wallet has examined and rejected is `NONCONFORMING` instead. Only
  `PREPARATION` and `TRANSFER` are the wallet's own migration. Transactions already
  in the wallet's history are not classified retroactively on upgrade: they read
  `NOT_CLASSIFIED` until rescanned.
- The four properties above are new `TransactionOverview` constructor parameters, so
  positional construction will not compile until all of them are supplied; named
  construction needs no edit.

### Changed
- Updated the librustzcash crates to `zcash_client_backend 0.24.0-rc.7` and
  `zcash_client_sqlite 0.22.0-rc.7`, adopting the revised ZIP 318 migration timing
  (shorter transfer and preparation delays, and an anchor-age cap of 4 bucket
  boundaries rather than 16).
- A canonical ZIP 318 crossing is now funded from the single oldest Orchard note
  that covers the payment and its fee, falling back to ordinary multi-note funding
  when no such note exists. Canonical-denomination payments that previously lost
  the canonical shape to multi-note funding now take it whenever a single covering
  note exists.
- Migration transfer ids are `Long` (the engine's `u32`, widened as this JNI boundary widens every
  unsigned 32-bit value) rather than decimal strings, across `JniTransferProposal`,
  `JniPreparedTransfer`, `JniMigrationTransferState`, `JniUnsignedTransferPczt`,
  `JniAttentionReason.InvalidTransfer`, their `MigrationSdk` counterparts
  (`TransferProposal`, `MigrationTransferState`, `AttentionReason.InvalidTransfer`),
  `recordTransferResult(transferId:)`, and the `ids` array of `storeSignedSchedulePczts`
  (now a `LongArray`). The id identifies the TRANSFER, not one broadcast attempt: a rebuilt
  expired transfer keeps its id while getting a new transaction id, so it stays the key to
  correlate on.
- The native backend no longer runs any DDL or direct DML against wallet-database
  internals: the pre-release schema self-heal shim for
  `orchard_ironwood_migration_transactions` is removed (wallets created against
  pre-release schema shapes must be recreated), and the debug-only
  `OrchardMigrationSdk.clearMigration` now cancels the run through the engine
  store (persisting it as failed, so `getMigrationState` reports
  `RequiresAttention` rather than `NotStarted` until a new run is committed)
  instead of deleting the engine's rows with raw SQL. The Slipstream
  `getTransactionRaw` host read now queries the public `v_transactions` view
  instead of a wallet-internal base table.
- On testnet, pool-migration transfers are now bucketed onto a 12-block anchor
  grid instead of ZIP 318's 144-block one, and the transfer/preparation
  broadcast delays scale down with it, so a migration can be exercised end to
  end in minutes rather than days. Mainnet is unchanged and still uses the ZIP
  318 parameters. A testnet wallet that committed a migration before this change
  has its transfers anchored to the old grid; those runs must be restarted.

### Fixed
- The legacy `Synchronizer.createProposedTransactions` and `Synchronizer.createTransactionFromPczt`
  helpers now register transactions in `PendingSubmitPlanStore`. Before this change the legacy
  paths bypassed the plan store entirely, so a sync-loop `resubmitUnminedTransactions` tick that
  fired during the active `submit()` RPC could race the foreground submit with a second
  `txManager.submit()`. With the plan-store dance, the in-flight window is `AwaitingPlan` and the
  resubmit step skips it. Note that `resubmitUnminedTransactions` is DB-driven (loads
  unmined-and-not-expired txs from the wallet DB) and does not query the mempool, so a tx that
  has been accepted into a server's mempool but not yet mined will still be re-broadcast on the
  next sync tick — that mempool-duplication path is handled by the "verify against the server"
  reclassification (separate `## Fixed` entry below). This entry narrows the *in-flight* race
  window specifically. The public `Broadcaster.submit` and both legacy helpers record their
  endpoint after the submit RPC returns (rather than before), and the write is wrapped in
  `NonCancellable` so a coroutine cancellation mid-submit cannot leave the plan stranded at
  `AwaitingPlan`.
- `Synchronizer.submitTransaction` (and the broadcaster equivalent) now verifies submit failures
  against the server before surfacing them: when the submit RPC returns a non-zero error code
  (and not a gRPC-layer failure), the SDK immediately asks the same lightwalletd whether the tx
  is known via `fetchTransaction`, and reclassifies the result as `TransactionSubmitResult.Success`
  if the server reports the tx is in mempool or chain. This covers the cases that previously
  produced misleading failure UIs — Zebra's `MempoolError::InMempool` / `AlreadyQueued`, zcashd's
  `RPC_VERIFY_ALREADY_IN_CHAIN`, and any future "already known" variant — without depending on
  backend-specific error codes or message text.
- An account created from a checkpoint now receives the Ironwood commitment tree
  state that checkpoint carries. The SDK read only the Sapling and Orchard trees out
  of a checkpoint's tree state and dropped the Ironwood one, so such an account was
  created with no Ironwood tree state at its birthday height. The field is optional
  and no mainnet checkpoint currently ships one, so this reached test networks first.

The remainder were picked up from the librustzcash update:

- `Synchronizer.createTransactionFromPczt` now records the transaction's Ironwood
  outputs. Every Ironwood output was previously dropped when the transaction was
  stored: for a post-NU6.3 PCZT that delivers its payment through the Ironwood pool,
  the external recipient's address and decrypted memo were never persisted and are
  not recoverable afterwards, and the wallet's own Ironwood outputs stayed invisible
  until the transaction was mined and scanned.
- A wallet whose database was upgraded by a build using
  `zcash_client_sqlite 0.22.0-rc.1` (the 2.6.6 internal build) no longer fails
  every scan. Such a wallet's `orchard_ironwood_migrations` table never acquired
  the `anchor_bucket_interval` column, added to the table-creation migration in
  place afterwards, and the column reference then failed on every scan — no block
  could be written and no transaction ever acquired a mined height, whether or not
  a pool migration was in progress. A new database migration adds the missing
  column. The backfilled value is exact on the production network; on a test
  network, a pool migration planned under a custom anchor grid is reported as
  `AnchorIntervalMismatch` and must be re-planned.
- A ZIP 318 crossing anchored to a bucket boundary whose block contains no note
  commitments in any pool no longer fails with `ProposalError::AnchorNotFound`:
  scanning now creates a checkpoint at every anchor-retention grid height, and
  proposal creation additionally falls back to an ordinary crossing when no anchor
  is computable at the boundary rather than proposing a build that would fail.
- Note selection now draws the oldest eligible notes first, in note commitment
  tree (chain) order. Notes were previously drawn in scan-discovery order, which
  for a restored wallet prefers its most recently discovered — typically newest —
  notes.
- A payment to one of the wallet's own transparent addresses is now reported with
  the transparent receiver address itself as the output's recipient, rather than
  the receiving account's unified address; for outputs the wallet created, the
  recipient address recorded at transaction construction time takes precedence
  over the receiving address.

## [2.8.0-rc.3] - 2026-07-29

### Changed
- Migrated to `zcash_client_backend-0.24.0-rc.6`, `zcash_client_sqlite-0.22.0-rc.6`

## [2.8.0-rc.2] - 2026-07-29

### Changed
- Migrated to `zcash_client_backend-0.24.0-rc.5`, `zcash_client_sqlite-0.22.0-rc.5`

## [2.8.0-rc.1] - 2026-07-26

### Added
- `Synchronizer.broadcaster`, a `Broadcaster` that separates transaction creation from
  submission. `createProposedTransactions` and `createTransactionFromPczt` create and store
  transactions locally and return them as `CreatedTransaction`s; `submit(transaction, endpoint)`
  sends one to a caller-chosen lightwalletd endpoint. A transaction created this way is not
  automatically resubmitted until it has been submitted at least once through `submit`, after
  which automatic retry uses the endpoints it was actually submitted to rather than the endpoint
  the synchronizer was built with. The same-named `Synchronizer` methods are unchanged: they
  still create and submit in one step, to the builder-configured endpoint.
- `CreatedTransaction` (`txId`, `raw`, `expiryHeight`), the transaction handle that `Broadcaster`
  returns and accepts.
- `Synchronizer.fullyScannedHeight`, the height up to which the wallet has trial-decrypted every
  block, and `Synchronizer.getTreeState(height)`, which returns the protobuf-encoded note
  commitment tree state at a height so consumers can generate witnesses or verify inclusion
  proofs without using the lightwalletd transport directly. `getTreeState` performs a live server
  request and does not wait for local scan state; callers combining its result with local wallet
  data at the same height should first check that `fullyScannedHeight` has reached `height`.

### Changed
- `Synchronizer` gains three abstract members — `fullyScannedHeight`, `getTreeState` and
  `getWalletDbPathForVoting` — so any implementer or test fake must now provide them.
  `broadcaster` is not abstract: it defaults to an implementation whose every method throws
  `UnsupportedOperationException`.
- New wallets now initialize from a tree state fetched from the server 100 blocks below the chain
  tip instead of from the bundled checkpoint, so a wallet with no transaction history starts near
  the tip and scans far fewer blocks while staying reorg-safe. If that fetch does not complete
  within 5 seconds, initialization falls back to the bundled checkpoint. Wallet restore is
  unaffected.
- `String.fromHex` now throws `IllegalArgumentException` on odd-length or non-hex input instead
  of silently coercing malformed strings.
- `Synchronizer.getAccounts` now rethrows `CancellationException` instead of wrapping it in
  `InitializeException.GetAccountsException`, so cancelling the calling coroutine no longer
  surfaces as an account-loading failure.
- Shielded voting is unavailable in this release, and `VotingRustBackend` — in the
  separately published `zcash-android-backend` artifact — is now deprecated at
  `ERROR` level. Referencing it is a compile error rather than a runtime
  `UnsatisfiedLinkError`, because the native library exports none of the symbols
  its methods bind to. There is no alternative code path: callers must remove
  every use for this release. Consumers who depend only on
  `zcash-android-sdk` are unaffected, as the backend artifact is not on their
  compile classpath. `Synchronizer.getWalletDbPathForVoting` still returns a
  path, but nothing in this release can act on it.
- `FiatCurrencyConversion.fiatCurrency` is now a constructor parameter rather
  than a fixed property, and can be set to a currency other than
  `FiatCurrency.USD`. It previously always held `USD` and took no part in the
  generated `data class` members; it now participates in `equals`, `hashCode`,
  `toString` and `copy`. Code comparing two conversions will now see values that
  differ only in currency as unequal, and code that destructures gains a third
  component. Two-argument construction still compiles unchanged and defaults to
  `USD`.
- Updated checkpoints for testnet.

### Fixed
- `CompactBlockProcessor` no longer crashes with an `IllegalArgumentException` from
  `PercentDecimal` when both the scan and recovery progress ranges are empty (e.g. right after
  importing an account whose birthday is at the chain tip). The combined progress ratio now uses
  the same zero-denominator semantics as the individual ratios: an empty range means 100%.

## [2.7.0-rc.4] - 2026-07-29

### Changed
- Updated the librustzcash crates to `zcash_client_backend 0.24.0-rc.6` and
  `zcash_client_sqlite 0.22.0-rc.6`, adopting the revised ZIP 318 migration timing
  (shorter transfer and preparation delays, and an anchor-age cap of 4 bucket
  boundaries rather than 16).
- A canonical ZIP 318 crossing is now funded from the single oldest Orchard note
  that covers the payment and its fee, falling back to ordinary multi-note funding
  when no such note exists. Canonical-denomination payments that previously lost
  the canonical shape to multi-note funding now take it whenever a single covering
  note exists.

### Fixed
All of the following were picked up from the librustzcash update:

- A wallet whose database was upgraded by a build using
  `zcash_client_sqlite 0.22.0-rc.1` (the 2.6.6 internal build) no longer fails
  every scan. Such a wallet's `orchard_ironwood_migrations` table never acquired
  the `anchor_bucket_interval` column, added to the table-creation migration in
  place afterwards, and the column reference then failed on every scan — no block
  could be written and no transaction ever acquired a mined height, whether or not
  a pool migration was in progress. A new database migration adds the missing
  column. The backfilled value is exact on the production network; on a test
  network, a pool migration planned under a custom anchor grid is reported as
  `AnchorIntervalMismatch` and must be re-planned.
- A ZIP 318 crossing anchored to a bucket boundary whose block contains no note
  commitments in any pool no longer fails with `ProposalError::AnchorNotFound`:
  scanning now creates a checkpoint at every anchor-retention grid height, and
  proposal creation additionally falls back to an ordinary crossing when no anchor
  is computable at the boundary rather than proposing a build that would fail.
- Note selection now draws the oldest eligible notes first, in note commitment
  tree (chain) order. Notes were previously drawn in scan-discovery order, which
  for a restored wallet prefers its most recently discovered — typically newest —
  notes.
- A payment to one of the wallet's own transparent addresses is now reported with
  the transparent receiver address itself as the output's recipient, rather than
  the receiving account's unified address; for outputs the wallet created, the
  recipient address recorded at transaction construction time takes precedence
  over the receiving address.

## [2.7.0-rc.3] - 2026-07-29

### Changed
- Updated the librustzcash crates to `zcash_client_backend 0.24.0-rc.5` and
  `zcash_client_sqlite 0.22.0-rc.5`.
- A payment that crosses the Orchard turnstile in a canonical ZIP 318 denomination (a
  `{1, 2, 5} * 10^k` amount between 0.01 and 10,000 ZEC), and that the wallet can fund
  from a single Orchard note, is now proposed as a canonical crossing: anchored on the
  ZIP 318 bucket grid, given the ZIP 318 rolling expiry height, and built with one
  unpadded Ironwood action instead of two. Such a transaction pays one fewer ZIP 317
  marginal-fee action, but its inputs may require up to two bucket intervals of
  additional confirmations before it can be proposed. When the wallet cannot fund the
  payment that way, an ordinary transaction is proposed as before.

### Fixed
All of the following were picked up from the librustzcash update:

- An Ironwood note received on an account's internal address is now classified as
  change once the wallet learns that the same account funded the transaction, as
  Sapling and Orchard notes already were. An Ironwood change note recorded before its
  transaction's spends could be linked to the wallet previously kept the wrong
  classification permanently: transaction history counted it as a received (and sent)
  note rather than change, presenting the account's own change as a recipient of the
  transaction. Balances were not affected. Notes recorded with the wrong
  classification are repaired by a database migration on upgrade; no rescan is
  required.
- An address that had received only Ironwood notes was treated as never having been
  used: the transparent address gap-limit search could hand the same address out
  again, and the receiving account was not reported as involved in the transaction
  that paid it. Since NU6.3 every payment to an Orchard receiver is delivered in the
  Ironwood bundle, so this affected ordinary received payments. A database migration
  corrects the affected records on upgrade.
- The funding account recorded for a transparent output now takes value spent from
  the Ironwood pool into account. An output whose creating transaction was funded
  entirely from Ironwood was attributed to no account, and one funded from several
  pools could be attributed to an account other than the largest contributor.
  Post-NU6.3 wallets hold their shielded value in Ironwood, so this affected ordinary
  spends.
- Transaction status queries issued during sync are now generated from explicit,
  durable observation intent: a sent transaction is queried by txid when the wallet
  cannot observe one of its shielded spends or outputs — including a transaction
  funded entirely by transparent inputs whose shielded outputs all belong to another
  wallet — and the intent lies dormant while the transaction is mined, becoming
  active again after a chain rewind. Redundant status queries previously synthesized
  for transactions the wallet can observe by scanning are no longer produced.
- Tor network operations — Tor-backed lightwalletd connections and the exchange-rate
  fetch behind `Synchronizer.exchangeRateUsd` — are now bounded in time. A server
  that accepted a connection and then never responded previously left the request
  pending indefinitely, and could thereby stall the exchange-rate fetch, which
  aggregates several exchanges.

## [2.7.0-rc.2] - 2026-07-26

### Changed
- Updated the librustzcash crates to `zcash_client_backend 0.24.0-rc.4` and
  `zcash_client_sqlite 0.22.0-rc.4`.
- `addProofsToPczt` now reuses a cached Orchard proving key (via `zcash_primitives`'
  `cached_orchard_proving_key`) instead of rebuilding it for every proof, so proving a PCZT with
  both Orchard and Ironwood bundles no longer constructs the key twice.

### Fixed
- Hardware-wallet signing of post-NU6.3 (v6) transactions: the wallet-controlled zero-value
  Orchard spends that pad such transactions now carry ZIP 32 derivation metadata (via
  `zcash_client_backend 0.24.0-rc.4`), so signers can identify and sign them. Previously these
  actions were unsignable and v6 sends failed at finalization with
  `Pczt(Extraction(Orchard(Extract(MissingSpendAuthSig))))` even though the device approved the
  transaction.
- `addProofsToPczt` now creates Ironwood proofs. It previously only handled Orchard and Sapling,
  so any PCZT with Ironwood Actions (e.g. a Keystone-signed spend from the Ironwood pool) failed
  at extraction with `Pczt(Extraction(Ironwood(Extract(MissingProof))))`.
- Hardware-wallet (Keystone) PCZT signing now sends the full (non-compacted) signer view in the
  minimal PCZT encoding (v1 for v5 transactions). The compact view/v2-encoding wire contract is
  not supported by deployed firmware's ordinary signing flow, and caused finalization failures
  with `MissingSpendAuthSig`.
- The PCZT signer view now redacts the Ironwood bundle as it already did Orchard and
  Sapling: each action's spend witness and the SDK's internal per-output metadata are
  removed before the PCZT is sent to the external signer. A spend from the Ironwood
  pool previously shipped its Merkle witnesses (which locate the wallet's notes in
  the global commitment tree) and wallet output metadata to the signing device, which
  needs neither.

## [2.7.0-rc.1] - 2026-07-25

### Added
- Ironwood (NU6.3) shielded pool support: the SDK now exposes the Ironwood pool
  (balance, subtree roots, sync) alongside Sapling and Orchard.
- `Synchronizer.proposeOrchardToIronwoodMigration`, which builds a proposal that
  moves the account's entire Orchard balance across the NU6.3 turnstile into the
  Ironwood pool.

  **This migration is not private.** It produces a single transaction whose value
  is the account's entire Orchard balance, so any chain observer can read that
  balance off the chain. The SDK deliberately does not split the crossing into
  less-identifying denominations. Wallets should surface this in the confirmation
  UI rather than presenting the migration as a routine self-send.
- `CompactBlockProcessorException.MismatchedConsensusBranch`, `MismatchedNetwork`
  and `MismatchedSaplingActivationHeight` now expose their constructor arguments
  as public `val`s (`clientBranchId`/`serverBranchId`,
  `clientNetwork`/`serverNetwork`, `clientHeight`/`serverHeight`). Previously the
  mismatched values were reachable only by parsing the exception's `message`, so
  consumers had to either scrape English prose or surface it verbatim. Wallets
  can now render a localized, structured explanation of why a server is
  incompatible. Note that consensus branch IDs are opaque unordered constants:
  neither the SDK nor a consumer can infer from them alone which side is stale.

### Breaking changes

Adding the Ironwood pool changes several public types. Downstream consumers will
need source changes:

- `AccountBalance` gains a required `ironwood: WalletBalance` property, in third
  position, before `unshielded`. Positional construction will not compile.
- `CompactBlockUnsafe` gains a required `ironwoodOutputsCount: UInt` constructor
  parameter, before `compactBlockBytes`.
- `TransactionPool` and `ShieldedProtocolEnum` each gain an `IRONWOOD` case, so
  exhaustive `when` expressions over them stop compiling until the new case is
  handled.
- `Synchronizer` gains an abstract `proposeOrchardToIronwoodMigration`, which any
  implementer or test fake must now provide.

The lightwallet protocol definitions are now vendored from
[zcash/lightwallet-protocol](https://github.com/zcash/lightwallet-protocol) at
v0.5.0 rather than maintained by hand, which changes the generated
`cash.z.wallet.sdk.internal.rpc` types. The SDK itself uses none of the
following, but consumers touching the generated gRPC types directly will:

- `CompactTx.hash` is renamed to `CompactTx.txid`, so `getHash()`/`setHash()`
  become `getTxid()`/`setTxid()`.
- `CompactBlock.protoVersion` is removed; field 1 is now reserved.
- The `Exclude` message is replaced by `GetMempoolTxRequest`, changing the
  `GetMempoolTx` RPC signature.

Additive in the same update: a `PoolType` enum, `BlockRange.poolTypes`, the
`CompactTxIn` and `TxOut` messages with `CompactTx.vin`/`vout`, four new
`LightdInfo` fields, and a `GetTaddressTransactions` RPC. `GetBlockNullifiers`
and `GetBlockRangeNullifiers` are now deprecated upstream in favour of
`GetBlockRange` with `poolTypes`.

### Changed
- Migrated to the `zcash_client_backend 0.24` / `zcash_client_sqlite 0.22` API
  line, adapting the backend to the send-max and builder API changes.
- Updated the librustzcash crates to their published releases,
  `zcash_client_backend 0.24.0-rc.2` and `zcash_client_sqlite 0.22.0-rc.2`.

### Fixed
Both of the following were picked up from the librustzcash update:

- `Synchronizer.deleteAccount` no longer fails when a wallet transaction had sent
  funds to an address belonging to the account being deleted (for example, after an
  internal transfer to one of the account's own addresses).
- Account balances now report value in immature transparent coinbase outputs as
  pending spendability rather than as spendable. Such value was previously counted as
  spendable even though it could not be selected for shielding until the output
  reached coinbase maturity.

## [2.6.6] - 2026-07-25

### Added
- Support for the Ironwood (NU6.3) shielded pool: per-pool balances, output counts and
  subtree roots, and the Ironwood `ShieldedProtocol` variant.

### Changed
- Migrated to `zcash_client_backend 0.24`, `zcash_client_sqlite 0.22`, `zcash_protocol 0.10`,
  `zcash_primitives`/`zcash_proofs 0.29`, `orchard 0.15`, `pczt 0.8`, `zcash_transparent 0.9`.
- Updated checkpoints for mainnet and testnet.

### Internal
- The shielded-voting native surface (`zcash_voting`, the `chp-voting` feature and `mod voting`)
  is commented out, so no `Java_..._VotingRustBackend_*` JNI symbols are emitted.


## [2.6.5] - 2026-06-19

### Fixed
- Fixed `InvalidParameterName` error in `delete_account` for accounts with cross-account transactions ([librustzcash#2426](https://github.com/zcash/librustzcash/pull/2426)).

## [2.6.4] - 2026-06-16

### Fixed
- Fixed ignore of `CancellationException` which is important for coroutines.

### Changed
- Updated checkpoints for mainnet and testnet.

## [2.6.3] - 2026-06-15

### Changed
- Updated checkpoints for mainnet and testnet.

## [2.6.2] - 2026-06-09

### Added
- New wallets now fetch a recent, reorg-safe tree state from the lightwalletd server,
  reducing unnecessary block scanning for wallets with no transaction history.
  Initialization falls back to the bundled checkpoint if the fetch does not complete
  within 5 seconds.
- `FiatCurrencyConversion.fiatCurrency` is now a constructor parameter (defaulting
  to `FiatCurrency.USD`) rather than a fixed USD-only property, so a conversion can
  carry a currency other than USD.

### Internal
- Unpinned `zcash_voting` in `Cargo.toml` in favor of the lockfile.

## [2.6.1] - 2026-06-03

### Changed
- Migrated to NU 6.2, updating the librustzcash crates to `zcash_client_backend 0.23`,
  `zcash_client_sqlite 0.21`, `zcash_keys 0.14`, `zcash_primitives 0.28` and
  `zcash_protocol 0.9`.

### Fixed
- The librustzcash update incorporates the fixes for the Orchard proof soundness
  vulnerability GHSA-ww9q-8r59-xv46 and the Orchard non-canonical proof size issue
  GHSA-2x4w-pxqw-58v9.

## [2.6.0] - 2026-05-26

### Added
- `CompactBlockProcessor.enhanceTransactionDetails` and the per-transaction `enhanceTransaction`
  step now emit structured diagnostic logs at each step of an enhance cycle — cycle start with
  request count, per-request type, fetch response shape (whether a tx was returned, whether it
  has a mined height), the decision taken (`setTransactionStatus` or `decryptAndStoreTransaction`),
  per-request errors with error type, and cycle completion. Logs use opaque per-request
  correlation ids (no transaction ids, addresses, or other PII) so production logs are debuggable
  for future stuck-transaction reports without exposing user-identifying data.
- `Synchronizer.broadcaster` API for creating transactions without immediate
  submission and submitting stored transactions to selected lightwalletd
  endpoints. Automatic retry uses the endpoints submitted through the
  broadcaster.
- `Synchronizer.fullyScannedHeight` and `Synchronizer.getTreeState` accessors
  for snapshot-height consumers.

### Changed
- `String.fromHex` now rejects odd-length and non-hex input instead of silently coercing malformed
  strings.

### Internal
- Added internal `VotingRustBackend` / `TypesafeVotingBackend` plumbing for future shielded voting backend work.
- Added internal shielded voting recovery and share-tracking persistence for replaying,
  retrying, and confirming delegation and vote submission workflows.
- Split the internal governance PCZT API into `buildGovernancePczt` (explicit Orchard
  FVK + raw hotkey address, for hardware wallets such as Keystone) and
  `buildGovernancePcztFromSeed` (UFVK + wallet seed + hotkey seed, preserving the
  UFVK<>walletSeed validation invariant for software wallets). `buildAndProveDelegation`
  now takes the raw hotkey address directly, and a new `deriveHotkeyRawAddress` helper
  exposes raw-address derivation to callers that do not retain the hotkey seed.
- Pinned `orchard` to `=0.13.1` with `unstable-voting-circuits` to match `zcash_voting` / `voting-circuits` requirements.
- Pinned `zcash_voting` to `=0.10.1`.

## [2.5.2] - 2026-06-03

### Changed
- Migrated to NU 6.2

### Fixed
- The librustzcash update incorporates the fixes for the Orchard proof soundness
  vulnerability GHSA-ww9q-8r59-xv46 and the Orchard non-canonical proof size issue
  GHSA-2x4w-pxqw-58v9.

## [2.5.1] - 2026-05-14

### Fixed
- Fixed a bug that could cause transactions shielding more than 150 transparent
  P2PKH inputs to fail due to incorrect fee computation.

## [2.5.0] - 2026-05-01

### Fixed
- Fixed `rewindToHeight` semantics
- Updated `zcash_client_sqlite` to 0.20.2. With this release, account import
  will trigger a re-scan from the birthday of the imported account, allowing
  imported accounts to discover their history and funds, at the cost of other
  accounts being temporarily blocked by a short resync (specifically rescanning
  the incomplete shard at the tip).

## [2.4.8] - 2025-04-02

### Added
- `Synchronizer.deleteAccount` function added to delete an account from the wallet

### Changed
- Updated dependencies
- Checkpoints update

## [2.4.7] - 2025-03-20

### Changed
- Checkpoints update

## [2.4.6] - 2025-03-06

### Fixed
- Checkpoints update
- Migrated to `zcash_client_sqlite 0.19.4`, `shardtree 0.6.2`. This fixes
  an error that could cause note commitment tree corruption (which required
  a rescan to remediate when encountered).

## [2.4.5] - 2025-02-24

### Changed
- Migrated to Rust 1.92.0.

## [2.4.4] - 2025-12-16

### Changed
- [SaplingParamTool.ensureParams] is now called as part of a sync loop

## [2.4.3] - 2025-12-02

### Changed
- Reduced the number of exchanges queried for ZEC/USD back to the number we had
  in 2.3.9 and earlier, to reduce power consumption.

## [2.4.2] - 2025-12-02

### Added
- `WalletCoordinator.resetSynchronizer` function added to kill current synchronizer and recreate a new one
- `Synchronizer.debugQuery` function added to request read-only database queries
- `Synchronizer.enhanceTransaction` function added to request an enhancement of specified transaction
- `TransactionId.new(String)` function added to create a new transaction ID from a string

### Changed
- `ResponseException` is now thrown instead of generic `Throwable` when `Response.Failure` occurs during networking
- `Synchronizer.getTorHttpClient` is now able to return a client if either tor or exchange rate has been enabled

## [2.4.1] - 2025-11-14

### Fixed
- `LightWalletClient.submitTransaction` now correctly handles errors if StatusRuntimeException is thrown

## [2.4.0] - 2025-11-05

### Added
- `Synchronizer.fetchUtxosByAddress` function added to query light wallet server to find any UTXOs associated with
  given transparent address
- `Synchronizer.getSingleUseTransparentAddress` function added that returns an ephemeral transparent address for
  one-time use
- `Synchronizer.checkSingleUseTransparentAddress` function added to check for most overdue ephemeral address within
  24h window to retrieve and store it's UTXOs.

### Changed
- Migrated to Rust 1.90.0.

## [2.3.9] - 2025-10-23

### Changed
- Updated to `zcash_client_sqlite-0.18.9` to fix problems in transparent UTXO
  selection for shielding, including incorrect handling of outputs received at
  ephemeral addresses and selection of dust transparent outputs for shielding.

## [2.3.8] - 2025-10-20

### Fixed
- A state when transaction is not found in mempool or main chain is now correctly handled

### Changed
- Updated to `zcash_client_sqlite-0.18.7` to improve consistency of spentness
  determination, reliability of transaction status request generation,
  and fix removal of already-fulfilled transaction enhancement requests.

## [2.3.7] - 2025-10-09

### Fixed
- Updated to `zcash_client_sqlite-0.18.4` to fix a problem with balance calculation
  related to detection of spends of outputs received by the wallet's ephemeral
  addresses.

## [2.3.6] - 2025-10-02

### Fixed
- Updated librustzcash crates to released version

## [2.3.5] - 2025-10-01

### Fixed
- Fully transparent transactions that are added to the wallet as a consequence of mempool scanning are subsequently
checked to determine when they are mined into a block.

## [2.3.4] - 2025-09-29

### Added
- `RustBackend.decryptAndStoreTransaction` now returns transaction ID
- Mempool is now being observed in order to store the transactions locally

### Fixed
- Filtering transactions by memo now returns more than one item

## [2.3.3] - 2025-09-15

### Fixed
- Transactions received on a transparent address should now appear in history views when they are detected before any
  compact blocks have been scanned.
- Column expired_unmined in v_transactions is now propagated to transaction state as expired if non-null and true

## [2.3.2] - 2025-08-22

### Added
- `Synchronizer.getTorHttpClient` function added which now returns Ktors' `HttpClient` which does http requests over
  Tor Network

## [2.3.1] - 2025-08-05

### Changed
- Exchange rate calculation is now decoupled from Tor flag
- [WalletCoordinator] now takes [isExchangeRateEnabled] as a constructor parameter
  - When set to `true`, exchange rate fetching will be enabled
  - When set to `false` or `null`, exchange rate fetching will be disabled

## [2.3.0] - 2025-07-28

### Added
- [WalletCoordinator] now takes [isTorEnabled] as a constructor parameter.
  - When set to `true`, lightwalletd RPC queries will be made over Tor (where possible and beneficial).
  - When set to `false` or `null`, lightwalletd RPC queries will always be made directly to the server.
- [Synchronizer] now exposes [initializationError] property containing synchronizer errors that happened during
  synchronizer init

### Fixed
- Tor client is now optional in case it's instantiation fails to prevent SDK

## [2.2.15] - 2025-06-26

### Fixed
- Tor client is now optional in case it's instantiation fails to prevent SDK from crashing

## [2.2.14] - 2025-06-16

## Fixed
- FFI 0.17.0 introduces retry logic for Tor, significantly improving the reliability of currency conversion fetches.

### Changed
- Added a `ServiceOption` parameter for functions `WalletClient.getServerInfo`, `WalletClient.getLatestBlockHeight`,
  `WalletClient.fetchTransaction`, `WalletClient.submitTransaction` and `WalletClient.getTreeState` to add the
  option to execute over Tor. Custom lightwalletd servers over VPNs like Tailscape might stop working when using Tor.
- `Synchronizer.getFastestServers` function signature changed and does not require `Context` parameter anymore

## [2.2.13] - 2025-05-16

### Added
- `Synchronizer.getCustomUnifiedAddress` allows the caller to obtain a newly-generated
  unified address with user-specified `UnifiedAddressRequest` of type `P2PKH`, `Sapling` and `Orchard` supporting
  the ability to combine these using an infix `and` function.

## [2.2.12] - 2025-04-28

### Added
- `Synchronizer.areFundsSpendable` that indicates whether are the shielded wallet balances spendable or not during
  the block synchronization process.
- `SdkSynchronizer.estimateBirthdayHeight(date: Date)` has been added to get an estimated height for a given date,
  typically used for estimating birthday.

### Changed
- The base sapling params download URL has been changed to `https://download.z.cash/downloads/`
- Checkpoints update

### Fixed
- As part of the sapling params download URL change, the extra `/` character has been removed from the result path

## [2.2.11] - 2025-04-04

### Fixed
- Database migration bugs in `zcash_client_sqlite 0.16.0` and `0.16.1` have
  been fixed by updating to `zcash_client_sqlite 0.16.2`. These caused a few
  wallets to stop working after the 2.2.9 upgrade due to failed database
  migrations.

## [2.2.9] - 2025-03-25

### Fixed
- The note commitment tree bug has been resolved using a new internal `Backend.fixWitnesses()` API

### Changed
- Dependency update:
  - Gradle 8.13
  - Android Gradle Plugin 8.9.0
  - Kotlin 2.1.10
  - Bip39 1.0.9
  - Other dependencies update
- Migrated to `zcash_client_backend 0.18.0`, `zcash_client_sqlite 0.16.0`
- Added support for gap-limit-based discovery of transparent wallet addresses.
- The internal `fetch-utxos` logic is now triggered only in every `init` and `complete` block sync phases, and it
  fetches UTXOs from height 0 to support the Ledger funds rescue requirement.
- Checkpoints update

## [2.2.8] - 2025-03-03

### Added
- `AccountMetadataKey`
- `DerivationTool.deriveAccountMetadataKey`
- `DerivationTool.derivePrivateUseMetadataKey`
- `Synchronizer.getTransactionsByMemoSubstring()` has been added
- `Synchronizer.redactPcztForSigner`
- `Synchronizer.pcztRequiresSaplingProofs`
- `TransactionId` object has been added and used instead of `FirstClassByteArray` in `TransactionOverview` and
  `PendingTransaction` model classes
- `TransactionOverview.totalSpent` and `TransactionOverview.totalReceived` properties added to provide more
  information about shielding transaction

### Changed
- Migrated to Rust 1.84.1.
- `Synchronizer.getTransactions(accountUuid)` and `Synchronizer.transactions` now internally fill in
  `TransactionOverview.blockTimeEpochSeconds` based on the related block time
- `Synchronizer.transactions` has been renamed to `Synchronizer.allTransactions` to emphasize the fact the API
  returns transactions for all the wallet accounts
- `Synchronizer.getRecipients` now returns both address and an account existing in database

## [2.2.7] - 2024-12-18

### Added
- `Synchronizer.importAccountByUfvk()` has been added
- `Synchronizer.getAccounts()` returning all the created or imported accounts. See the documentation in `Account`.
- `Synchronizer.walletBalances: StateFlow<Map<AccountUuid, AccountBalance>?>` that is replacement for the removed
  `orchardBalances`, `saplingBalances`, and `transparentBalance`
- `getTransactions(accountUuid: AccountUuid)` to get transactions belonging to the given account
- `Synchronizer.createPcztFromProposal`
- `Synchronizer.addProofsToPczt`
- `Synchronizer.createTransactionFromPczt`
- `Zip32AccountIndex`, `AccountUuid`, `AccountUsk`, `AccountPurpose`, `AccountCreateSetup`, `AcountImportSetup`, and
  `Pczt` model classes have been added to support the new or the changed APIs

### Changed
- `Account` data class works with `accountUuid: AccountUuid` instead of the previous ZIP 32 account index
- These functions from `DerivationTool` have been refactored to work with the new `Zip32AccountIndex` instead of the
  `Account` data class: `deriveUnifiedSpendingKey`, `deriveUnifiedAddress`, `deriveArbitraryAccountKey`
- `WalletCoordinator` now provides a way to instantiate `Synchronizer` with the new `accountName` and `keySource`
  parameters
- `UnifiedSpendingKey` does not hold `Account` information anymore, it has been replaced by `AccountUsk` model class
  in a few internal cases
- `Synchronizer.send` extension function receives `Account` on input
- `PendingTransaction` sealed class descendants have been renamed
- `RustLayerException.GetCurrentAddressException` has been renamed to `RustLayerException.GetAddressException`
- Checkpoints update

### Removed
- `Synchronizer.sendToAddress` and `Synchronizer.shieldFunds` have been removed, use
  `Synchronizer.createProposedTransactions` and `Synchronizer.proposeShielding` instead
- `Synchronizer.orchardBalances`, `Synchronizer.saplingBalances`, and `Synchronizer.transparentBalance`
  (use `Synchronizer.walletBalances` instead).

### Fixed
- The `CompactBlockProcessor` now correctly distinguishes between `Response.Failure.Server.Unavailable` and other
  errors in its `refreshUtxos` API. It then sets its state to `State.Disconnected` in such a case.

## [2.2.6] - 2024-11-16

### Added
- `DerivationTool.deriveArbitraryWalletKey`
- `DerivationTool.deriveArbitraryAccountKey`
- `Synchronizer.getTransactionOutputs` API has been added. It enables to fetch all transaction outputs from database.

## [2.2.5] - 2024-10-22

### Added
- The new `Synchronizer.proposeFulfillingPaymentUri` API has been added. It enables constructing Proposal object from
  the given ZIP-321 Uri, and then creating transactions from it.

### Changed
- Migrated to Rust 1.82.0.
- `Synchronizer.rewindToNearestHeight` now returns the block height that was
  actually rewound to, or `null` if no rewind was performed.
- `Synchronizer.proposeTransfer` throws `TransactionEncoderException.ProposalFromParametersException`
- `Synchronizer.proposeShielding` throws `TransactionEncoderException.ProposalShieldingException`
- `Synchronizer.createProposedTransactions` throws `TransactionEncoderException.TransactionNotCreatedException` and `TransactionEncoderException.TransactionNotFoundException`
- `LightWalletClient` now implements `Closeable` and is thus correctly cleaned up in `SdkSynchronizer` and
  `FastestServerFetcher` after it's used
- Checkpoints update

### Fixed
- `FailedSynchronizationException` reported using `Synchronizer.onProcessorErrorHandler` now contains the full
  stacktrace history

### Removed
- `Synchronizer.getNearestRewindHeight` (its function is now handled internally
  by `Synchronizer.rewindToNearestHeight`).
- `Synchronizer.quickRewind` and `CompactBlockProcessor.quickRewind` have been removed as they triggered the block
  rewind action at an invalid height. Use `Synchronizer.rewindToNearestHeight` instead.

## [2.2.4] - 2024-09-16

### Added
- `TransactionOverview.isShielding` has been added to indicate the shielding transaction type

### Changed
- NDK version has been updated to `27.0.12077973`
- Android `compileSdkVersion` and `targetSdkVersion` has been updated to 35
- `CompackBlockProcessor.calculatePollInterval` now uses a randomized poll interval to avoid exposing computation time

### Fixed
- Android 15 (SDK level 35) support added for 16 KB memory page size
- The broken disposing logic `TorClient.freeTorRuntime` for Android SDK API level 27 has been fixed

## [2.2.3] - 2024-09-09

### Changed
- Several functions have been updated to accept `cash.z.ecc.android.sdk.model.Locale` instead of
  `cash.z.ecc.android.sdk.model.MonetarySeparators` as an argument. MonetarySeparators are derived from Locale now.
- `FiatCurrencyConversion.toZatoshi`
- `Zatoshi.toFiatCurrencyState`
- `Zatoshi.toFiatString`
- `BigDecimal.convertFiatDecimalToFiatString`
- `Zatoshi.Companion.fromZecString`

### Added
- `Double?.convertUsdToZec` has been added as we are moving away from `BigDecimal` in favor of primitive types
- `Locale.getDefault()` has been added
- Transaction resubmission feature has been added to the CompactBlockProcessor's regular actions. This new action
  periodically checks unmined sent transactions that are still within their expiry window and resubmits them if
  there are any.

### Fixed
- Fastest Server calculation changed for estimated height

## [2.2.2] - 2024-09-03

### Fixed
- Migrated to `zcash_client_sqlite 0.11.2` to remove use of a database feature
  that prevented use of Zashi on older devices.

### Changed
- Checkpoints update

## [2.2.1] - 2024-08-22

### Fixed
- A database migration misconfiguration that could result in problems with wallet
  initialization was fixed.

## [2.2.0] - 2024-08-22

This release adds several important new features:
- Currency exchange rates (currently just USD/ZEC) are now made available via the SDK.
  The exchange rate computed as the median of values provided by at least three separate
  cryptocurrency exchanges, and is fetched over Tor connections in order to avoid leaking
  the wallet's IP address to the exchanges.
- Sending to ZIP 320 (TEX) addresses is now supported. When sending to a ZIP 320 address,
  the wallet will first automatically de-shield the required funds to a fresh ephemeral
  transparent address, and then will make a second fully-transparent transaction sending
  the funds to the eventual recipient that is not linkable via on-chain information to any
  other transaction in the  user's wallet.
- As part of adding ZIP 320 support, the SDK now also provides full support for recovering
  transparent transaction history. Prior to this release, only transactions belonging to the
  wallet that contained either some shielded component OR a member of the current
  transparent UTXO set were included in transaction history.

### Changed
- Migrated to Rust 1.80.0.
- `Synchronizer.proposeTransfer` now supports TEX addresses (ZIP 320).
- Internal transactions-enhancing logic has changed to support the history of transactions made to TEX addresses

### Added
- `Synchronizer.isValidTexAddr` which checks whether the given address is a valid ZIP 320 TEX address
- `Synchronizer.exchangeRateUsd` is a `StateFlow` containing the latest USD/ZEC
  exchange rate, along with the `Instant` it was fetched. It can be initialized
  and refreshed by calling `Synchronizer.refreshExchangeRateUsd()`.
- `ZatoshiExt.toFiatString` is now a public function
- `Synchronizer.getFastestServers([LightWalletEndpoint])` is a flow that measures connections to given endpoints and
  returns the three fastest ones
- `Synchronizer.getTAddressTransactions` returns all the transactions for a given t-address over the given range

### Changed
- Checkpoints update

## [2.1.3] - 2024-08-08

### Changed
- The fetch UTXOs action is now hooked up at the beginning of every scanning phase of the block synchronization logic
  instead of being called every 1000 blocks together with shielded transactions enhancing. It uses
  `fullyScannedHeight` as its lower bound.
- The fetch UTXOs action reports `FetchUtxosException` to the wrapping `onProcessorErrorHandler` or
  `onCriticalErrorHandler` in case any error occurs
- The internal `CompactBlockProcessor.SYNC_BATCH_SIZE` has changed. Block synchronization logic now works above
  batch of blocks with size 1000 blocks instead of just 100 blocks, except the Zcash sandblasting period in which
  batch size of 100 blocks is still used.
- The internal `FileCompactBlockRepository.BLOCKS_METADATA_BUFFER_SIZE` constant has been raised from 10 to 1000 to
  match the block synchronization batch size.
- The overall speed-up of the entire block synchronization logic, thanks to the both mentioned synchronization
  improvements above is about 50% out of the Zcash sandblasting period. There is still some improvement in the
  sandblasting period.
- Checkpoints update

### Fixed
- `Synchronizer.refreshUtxos(account: Account, since: BlockHeight)` now correctly uses the `since` parameter in the
  underlying logic and fetches UTXOs from that height

## [2.1.2] - 2024-07-16

### Added
- `SdkSynchronizer.closeFlow()` is a Flow-providing version of `Synchronizer.close()`. It safely closes the
  Synchronizer together with the related components.
- `WalletCoordinator.deleteSdkDataFlow` is a Flow-providing function that deletes all the persisted data in the SDK
  (databases associated with the wallet, all compact blocks, and data derived from those blocks) but preserves the
  wallet secrets.

### Changed
- The Android SDK target API level has been updated to version 34
- `ZecString` and `Zatoshi` APIs now handle `MonetarySeparators` with the same grouping and decimal characters
- Checkpoints update

### Fixed
- `MonetarySeparators` API does not signal an unsupported state to clients if used on a device with Locale with the
 same decimal and grouping separators. Instead, it will just omit the grouping separator.

## [2.1.1] - 2024-04-23

### Changed
- The SDK components no longer contain logging statements in the release build
- `safelyConvertToBigDecimal()` API from `CurrencyFormatter.kt` now expects decimal separator Char on input
- Gradle 8.7
- Android Gradle Plugin 8.3.0
- Kotlin 1.9.23
- Other dependencies update
- Checkpoints update

## [2.1.0] - 2024-04-09

### Added
- The Orchard support has been finished, and the SDK now fully supports sending and receiving funds on the Orchard
  addresses

### Fixed
- SDK release 1.11.0-beta01 documented that `Synchronizer.new` would throw an
  exception indicating that an internal migration requires the wallet seed, if
  called with `null`. This has been unintentionally broken the entire time: the
  handling logic for this case was accidentally removed shortly after it was
  added. The SDK now correctly throws `InitializeException.SeedRequired`.

### Changed
- `Synchronizer.refreshAllBalances` now refreshes the Orchard balances as well
- The SDK uses ZIP-317 fee system internally
- `ZcashSdk.MINERS_FEE` has been deprecated, and will be removed in 2.1.x
- `ZecSend` data class now provides `Proposal?` object initiated using `Synchronizer.proposeTransfer`
- Wallet initialization using `Synchronizer.new` now could throw a new `SeedNotRelevant` exception when the provided
  seed is not relevant to any of the derived accounts in the wallet database
- Checkpoints update

## [2.0.7] - 2024-03-08

### Fixed
- `Synchronizer.sendToAddress` and `Synchronizer.shieldFunds` now throw an
  exception if the created transaction successfully reaches `lightwalletd` but
  fails to reach its backing full node's mempool.

### Changed
- `WalletBalance` now contains new fields `changePending` and `valuePending`. Fields `total` and `pending` are
  still provided. See more in the class documentation
  `sdk-lib/src/main/java/cash/z/ecc/android/sdk/model/WalletBalance.kt`
- `Synchronizer.transparentBalances: WalletBalance` to `Synchronizer.transparentBalance: Zatoshi`
- `WalletSnapshot.transparentBalance: WalletBalance` to `WalletSnapshot.transparentBalance: Zatoshi`
- `Memo.MAX_MEMO_LENGTH_BYTES` is now available in public API
- `Synchronizer.sendToAddress` and `Synchronizer.shieldFunds` have been
  deprecated, and will be removed in 2.1.x (which will create multiple
  transactions at once for some recipients).

### Added
- APIs that enable constructing a proposal for transferring or shielding funds,
  and then creating transactions from a proposal. The intermediate proposal can
  be used to determine the required fee, before committing to producing
  transactions.
  - `Synchronizer.proposeTransfer`
  - `Synchronizer.proposeShielding`
  - `Synchronizer.createProposedTransactions`
- `WalletBalanceFixture` class with mock values that are supposed to be used only for testing purposes
- `Memo.countLength(memoString: String)` to count memo length in bytes
- `PersistableWallet.toSafeString` is a safe alternative for the regular [toString] function that prints only
  non-sensitive parts
- `Synchronizer.validateServerEndpoint` this function checks whether the provided server endpoint is valid.
  The validation is based on comparing:
  * network type
  * sapling activation height
  * consensus branch id

## [2.0.6] - 2024-01-30

### Fixed
- In 2.0.5, `Synchronizer.shieldFunds` always returned an error due to a crash
  on the Rust side. This release fixes the underlying bug.

## [2.0.5] - 2024-01-30

### Added
- `cash.z.ecc.android.sdk.model.Proposal` (currently unused in the public API).
- System tracing to `CompactBlockProcessor` and the Rust backend.

### Changed
- Migrated to NDK 26.1.10909125 and Rust 1.75.0.
- The wallet balances are now updated immediately upon synchronizer start.
- Existing wallets will now only fetch the most recent subtree roots, improving
  synchronizer startup times.
- Performance of block scanning and `SdkSynchronizer.refreshAllBalances` has
  been improved.
- `WalletAddressFixture` fixture properties have been updated

### Fixed
- The transparent wallet balance `StateFlow` now shows the total transparent
  balance in the wallet, instead of the balance of the default address. It also
  now treats all zero-conf balance as available.

### Removed
- `SdkSynchronizer.refreshSaplingBalance` and
  `SdkSynchronizer.refreshTransparentBalance`
  (use `SdkSynchronizer.refreshAllBalances` instead).

## [2.0.4] - 2024-01-08

### Added
- `TransactionOverview.txIdString()` to provide a readable transaction ID to SDK-consuming apps
- `MonetarySeparators.current(locale: Locale? = null)` now accepts `Locale` on input to force separators locale. If
  no value is provided, the default one is used.

### Removed
- `LightWalletEndpointExt` and its functions and variables were removed from the SDK's public APIs entirely. It's
  preserved only for testing and wallet Demo app purposes. The calling wallet app should provide its own
  `LightWalletEndpoint` instance within `PersistableWallet` or `SdkSynchronizer` APIs.

### Changed
- Gradle 8.5
- Kotlin 1.9.21
- Other dependency update
- Checkpoints update

### Removed
- Several internally unused exceptions from `Exceptions.kt`

## [2.0.3] - 2023-11-08

### Added
- `Synchronizer.getExistingDataDbFilePath` public API to check and provide file path to the existing data database
  file or throws [InitializeException.MissingDatabaseException] if the database doesn't exist yet. See #1292.

### Changed
- `CompactBlockProcessor` switched internally from balance and progress FFIs to wallet summary FFI APIs. This change
  brings a block synchronization speed up. No action is required on the client side. See #1282.
- Checkpoints update

## [2.0.2] - 2023-10-20

### Fixed
- Incorrect note deduplication in the `v_transactions` database view: This is a fix in the Rust layer. The amount
  sent in the transaction was incorrectly reported even though the actual amount was correctly sent. Now, clients
  should see the amount they expect to see.

### Changed
- Checkpoints update

## [2.0.1] - 2023-10-02

### Changed
- `PersistableWallet` API provides a new `endpoint` parameter of type `LightWalletEndpoint`, which could be used for
  the Lightwalletd server customization. The new parameter is part of PersistableWallet persistence. The SDK handles
  the persistence migration internally.
- The **1_000** Zatoshi fee proposed in ZIP-313 is deprecated now, so the minimum is **10_000** Zatoshi, defined in
  ZIP-317—the `ZcashSdk.MINERS_FEE` now returns the correct value as described above. Note that the actual fee is
  handled in a rust layer.
- Adopted the latest Bip39 library v1.0.6

## [2.0.0] - 2023-09-25

## [2.0.0-rc.4] - 2023-09-22

### Fixed
Transparent balance is now correctly updated after a shielding transaction is
created, instead of only once the transaction is mined.

## [2.0.0-rc.3] - 2023-09-21

### Fixed
The Kotlin layer of the SDK now correctly matches the Rust layer `PrevHashMismatch` exception with `ContinuityError`
and triggers rewind action.

## [2.0.0-rc.2] - 2023-09-20

### Changed
- Some of the `TransactionOverview` class parameters changed:
  - `id` was removed
  - `index` is nullable
  - `feePaid` is nullable
  - `blockTimeEpochSeconds` is nullable

### Removed
- Block heights are absolute, not relative. Thus, these two operations above the `BlockHeight` object were removed:
  - `plus(other: BlockHeight): BlockHeight`
  - `minus(other: BlockHeight): BlockHeight`

## [2.0.0-rc.1] - 2023-09-12

### Notable Changes

- `CompactBlockProcessor` now processes compact blocks from the lightwalletd
  server using the **Spend-before-Sync** algorithm, which allows scanning of
  wallet blocks to be performed in arbitrary order and optimized to make it
  possible to spend received notes without waiting for synchronization to be
  complete. This feature shortens the time until a wallet's spendable balance
  can be used.
- The block synchronization mechanism is additionally about one-third faster
  thanks to an optimized `CompactBlockProcessor.SYNC_BATCH_SIZE` (issue **#1206**).

### Removed
- `CompactBlockProcessor.ProcessorInfo.lastSyncHeight` no longer had a
  well-defined meaning after implementation of the **SpendBeforeSync**
  synchronization algorithm and has been removed.
  `CompactBlockProcessor.ProcessorInfo.overallSyncRange` provides related
  information.
- `CompactBlockProcessor.ProcessorInfo.isSyncing`. Use `Synchronizer.status` instead.
- `CompactBlockProcessor.ProcessorInfo.syncProgress`. Use `Synchronizer.progress` instead.
- `alsoClearBlockCache` parameter from rewind functions of `Synchronizer` and
  `CompactBlockProcessor`, as it has no effect on the current behaviour of
  these functions.
- Internally, we removed access to the shared block table from the Kotlin
  layer, which resulted in eliminating these APIs:
  - `SdkSynchronizer.findBlockHash()`
  - `SdkSynchronizer.findBlockHashAsHex()`

### Changed
- `CompactBlockProcessor.quickRewind()` and `CompactBlockProcessor.rewindToNearestHeight()`
  now might fail due to internal changes in getting scanned height. Thus, these
  functions now return `Boolean` results.
- `Synchronizer.new()` and `PersistableWallet` APIs require a new
  `walletInitMode` parameter of type `WalletInitMode`, which describes wallet
  initialization mode. See related function and sealed class documentation.

### Fixed
- `Synchronizer.getMemos()` now correctly returns a flow of strings for sent
  and received transactions. Issue **#1154**.
- `CompactBlockProcessor` now triggers transaction polling while block
  synchronization is in progress as expected. Clients will be notified shortly
  after every new transaction is discovered via `Synchronizer.transactions`
  API. Issue **#1170**.

## [1.21.0-beta01]

Note: This is the last _1.x_ version release. The upcoming version _2.0_ brings the **Spend-before-Sync** feature,
which speeds up discovering the wallet's spendable balance.

### Changed
- Updated dependencies:
   - Gradle 8.3
   - AGP 8.1.1
   - Kotlin 1.9.10
   - Coroutines 1.7.3
   - Compose
   - AndroidX
   - gRPC/Protobuf
   - etc.
- Checkpoints

## 1.20.0-beta01
- The SDK internally migrated from `BackendExt` rust backend extension functions to more type-safe `TypesafeBackend`.
- `Synchronizer.getMemos()` now internally handles expected `RuntimeException` from the rust layer and transforms it
  in an empty string.

## 1.19.0-beta01
### Changed
- Adopted the latest Bip39 version 1.0.5

### Fixed
- `TransactionOverview` object returned with `SdkSynchronizer.transactions` now contains a correct `TransactionState.
  Pending` in case of the transaction is mined,but not fully confirmed.
- When the SDK internally works with a recently created transaction there was a moment in which could the transaction
  causes the SDK to crash, because of its invalid mined height. Fixed now.

## 1.18.0-beta01
- Synchronizer's functions `getUnifiedAddress`, `getSaplingAddress`, `getTransparentAddress`, and `refreshUtxos` now
  do not provide `Account.DEFAULT` value for the account argument. As accounts are not fully supported by the SDK
  yet, the caller should explicitly set Account.DEFAULT as the account argument to keep the same behavior.
- Gradle 8.1.1
- AGP 8.0.2

## 1.17.0-beta01
- Transparent fund balances are now displayed almost immediately
- Synchronization of shielded balances and transaction history is about 30% faster
- Disk space usage is reduced by about 90%
- `Synchronizer.status` has been simplified by combining `DOWNLOADING`, `VALIDATING`, and `SCANNING` states into a single `SYNCING` state.
- `Synchronizer.progress` now returns `Flow<PercentDecimal>` instead of `Flow<Int>`. PercentDecimal is a type-safe model. Use `PercentDecimal.toPercentage()` to get a number within 0-100% scale.
- `Synchronizer.clearedTransactions` has been renamed to `Synchronizer.transactions` and includes sent, received, and pending transactions.  Synchronizer APIs for listing sent, received, and pending transactions have been removed.  Clients can determine whether a transaction is sent, received, or pending by filtering the `TransactionOverview` objects returned by `Synchronizer.transactions`
- `Synchronizer.send()` and `shieldFunds()` are now `suspend` functions with `Long` return values representing the ID of the newly created transaction.  Errors are reported by thrown exceptions.
 - `DerivationTool` is now an interface, rather than an `object`, which makes it easier to inject alternative implementations into tests.  To adapt to the new API, replace calls to `DerivationTool.methodName()` with `DerivationTool.getInstance().methodName()`.
 - `DerivationTool` methods are no longer suspending, which should make it easier to call them in various situations.  Obtaining a `DerivationTool` instance via `DerivationTool.getInstance()` frontloads the need for a suspending call.
 - `DerivationTool.deriveUnifiedFullViewingKeys()` no longer has a default argument for `numberOfAccounts`.  Clients should now pass `DerivationTool.DEFAULT_NUMBER_OF_ACCOUNTS` as the value. Note that the SDK does not currently have proper support for multiple accounts.
 - The SDK's internals for connecting with librustzcash have been refactored to a separate Gradle module `backend-lib` (and therefore a separate artifact) which is a transitive dependency of the Zcash Android SDK.  SDK consumers that use Gradle dependency locks may notice this difference, but otherwise it should be mostly an invisible change.

## 1.16.0-beta01
(This version was only deployed as a snapshot and not released on Maven Central)
### Changed
 - The minimum supported version of Android is now API level 27.

## 1.15.0-beta01
### Changed
- A new package `sdk-incubator-lib` is now available as a public API.  This package contains experimental APIs that may be promoted to the SDK in the future.  The APIs in this package are not guaranteed to be stable, and may change at any time.
- `Synchronizer.refreshUtxos` now takes `Account` type as first parameter instead of transparent address of type
    `String`, and thus it downloads all UTXOs for the given account addresses. The Account object provides a default `0` index Account with `Account.DEFAULT`.

## 1.14.0-beta01
### Changed
 - The minimum supported version of Android is now API level 24.

## 1.13.0-beta01
### Changed
- The SDK's internal networking has been refactored to a separate Gradle module `lightwallet-client-lib` (and
  therefore a separate artifact) which is a transitive dependency of the Zcash Android SDK.
    - The `z.cash.ecc.android.sdk.model.LightWalletEndpoint` class has been moved to `co.electriccoin.lightwallet.client.model.LightWalletEndpoint`
    - The new networking module now provides a `LightWalletClient` for asynchronous calls.
    - Most unary calls respond with the new `Response` class and its subclasses. Streaming calls will be updated
      with the Response class later.
    - SDK clients should avoid using generated GRPC objects, as these are an internal implementation detail and are in process of being removed from the public API.  Any clients using GRPC objects will find these have been repackaged from `cash.z.wallet.sdk.rpc` to `cash.z.wallet.sdk.internal.rpc` to signal they are not a public API.

## 1.12.0-beta01
### Changed
 - `TransactionOverview`, `Transaction.Sent`, and `Transaction.Received` have `minedHeight` as a nullable field now.  This fixes a potential crash when fetching transactions when a transaction is in the mempool

## 1.11.0-beta01
### Added
- `cash.z.ecc.android.sdk`:
  - `Synchronizer.getUnifiedAddress`
  - `Synchronizer.getSaplingAddress`
  - `Synchronizer.isValidUnifiedAddr`
  - `Synchronizer.getMemos(TransactionOverview)`
  - `Synchronizer.getReceipients(TransactionOverview)`
- `cash.z.ecc.android.sdk.model`:
  - `Account`
  - `FirstClassByteArray`
  - `PendingTransaction`
  - `Transaction`
  - `UnifiedSpendingKey`
- `cash.z.ecc.android.sdk.tool`:
  - `DerivationTool.deriveUnifiedSpendingKey`
  - `DerivationTool.deriveUnifiedFullViewingKey`
  - `DerivationTool.deriveTransparentAccountPrivateKey`
  - `DerivationTool.deriveTransparentAddressFromAccountPrivateKey`
  - `DerivationTool.deriveUnifiedAddress`
  - `DerivationTool.deriveUnifiedFullViewingKeys`
  - `DerivationTool.validateUnifiedFullViewingKey`
    - Still unimplemented.
- `cash.z.ecc.android.sdk.type`:
  - `AddressType.Unified`
  - `UnifiedFullViewingKey`, representing a Unified Full Viewing Key as specified in
    [ZIP 316](https://zips.z.cash/zip-0316#encoding-of-unified-full-incoming-viewing-keys).

### Changed
- The following methods now take or return `UnifiedFullViewingKey` instead of
  `UnifiedViewingKey`:
    - `cash.z.ecc.android.sdk`:
      - `Initializer.Config.addViewingKey`
      - `Initializer.Config.importWallet`
      - `Initializer.Config.newWallet`
      - `Initializer.Config.setViewingKeys`
- `cash.z.ecc.android.sdk`:
  - `Synchronizer.Companion.new` now takes many of the arguments previously passed to `Initializer`. In addition, an optional `seed` argument is required for first-time initialization or if `Synchronizer.new` throws an exception indicating that an internal migration requires the wallet seed.  (This second case will be true the first time existing clients upgrade to this new version of the SDK).
  - `Synchronizer.new()` now returns an instance that implements the `Closeable` interface.  `Synchronizer.stop()` is effectively renamed to `Synchronizer.close()`
  - `Synchronizer` ensures that multiple instances cannot be running concurrently with the same network and alias
  - `Synchronizer.sendToAddress` now takes a `UnifiedSpendingKey` instead of an encoded
    Sapling extended spending key, and the `fromAccountIndex` argument is now implicit in
    the `UnifiedSpendingKey`.
  - `Synchronizer.shieldFunds` now takes a `UnifiedSpendingKey` instead of separately
    encoded Sapling and transparent keys.
  - `Synchronizer` methods that previously took an `Int` for account index now take an `Account` object
  - `Synchronizer.sendToAddress()` and `Synchronizer.shieldFunds()` return flows that can now be collected multiple times.  Prior versions of the SDK had a bug that could submit transactions multiple times if the flow was collected more than once.
- Updated dependencies:
  - Kotlin 1.7.21
  - AndroidX
  - etc.
- Updated checkpoints

### Removed
- `cash.z.ecc.android.sdk`:
  - `Initializer` (use `Synchronizer.new` instead)
  - `Synchronizer.start()` - Synchronizer is now started automatically when constructing a new instance.
  - `Synchronizer.getAddress` (use `Synchronizer.getUnifiedAddress` instead).
  - `Synchronizer.getShieldedAddress` (use `Synchronizer.getSaplingAddress` instead)
  - `Synchronizer.cancel`
  - `Synchronizer.cancelSpend`
- `cash.z.ecc.android.sdk.type.UnifiedViewingKey`
  - This type had a bug where the `extpub` field actually was storing a plain transparent
    public key, and not the extended public key as intended. This made it incompatible
    with ZIP 316.
- `cash.z.ecc.android.sdk.tool`:
  - `DerivationTool.deriveSpendingKeys` (use `DerivationTool.deriveUnifiedSpendingKey` instead)
  - `DerivationTool.deriveViewingKey` (use `DerivationTool.deriveUnifiedFullViewingKey` instead)
  - `DerivationTool.deriveTransparentAddress` (use `Synchronizer.getLegacyTransparentAddress` instead).
  - `DerivationTool.deriveTransparentAddressFromPrivateKey` (use `Synchronizer.getLegacyTransparentAddress` instead).
  - `DerivationTool.deriveTransparentAddressFromPublicKey` (use `Synchronizer.getLegacyTransparentAddress` instead).
  - `DerivationTool.deriveTransparentSecretKey` (use `DerivationTool.deriveUnifiedSpendingKey` instead).
  - `DerivationTool.deriveShieldedAddress`
  - `DerivationTool.deriveUnifiedViewingKeys` (use `DerivationTool.deriveUnifiedFullViewingKey` instead)
  - `DerivationTool.validateUnifiedViewingKey`

## Version 1.9.0-beta05
- The minimum version of Android supported is now API 21
- Fixed R8/ProGuard consumer rule, which eliminates a runtime crash for minified apps

## Version 1.9.0-beta04
- The SDK now stores sapling param files in `no_backup/co.electricoin.zcash` folder instead of the `cache/params`
  folder. Besides that, `SaplingParamTool` also does validation of downloaded sapling param file hash and size.
**No action required from client app**.

## Version 1.9.0-beta03
- No changes; this release is a test of a new deployment process

## Version 1.9.0-beta02
- The SDK now stores database files in `no_backup/co.electricoin.zcash` folder instead of the `database` folder. **No action required from client app**.

## Version 1.9.0-beta01
 - Split `ZcashNetwork` into `ZcashNetwork` and `LightWalletEndpoint` to decouple network and server configuration
 - Gradle 7.5.1
 - Updated checkpoints

## Version 1.8.0-beta01
- Enabled automated unit tests run on the CI server
- Added `BlockHeight` typesafe object to represent block heights
- Significantly reduced memory usage, fixing potential OutOfMemoryError during block download
- Kotlin 1.7.10
- Updated checkpoints

## Version 1.7.0-beta01
- Added `Zatoshi` typesafe object to represent amounts.
- Kotlin 1.7.0

## Version 1.6.0-beta01
- Updated checkpoints for Mainnet and Testnet
- Fix: SDK can now be used on Intel x86_64 emulators
- Prevent R8 warnings for apps consuming the SDK

## Version 1.5.0-beta01
- New: Transactions can be created after NU5 activation.
- New: Support for receiving v5 transactions.
- Known issues: The SDK will not run on Intel 64-bit API 31+ emulators.  Workarounds include: testing on a physical device, using an older 32-bit API version Intel emulator, or using an ARM emulator.

## Version 1.4.0-beta01
- Main entrypoint to the SDK has changed.  See [MIGRATIONS.md](MIGRATIONS.md)
- The minimum version of Android supported is now API 19
- Updated checkpoints for Mainnet and Testnet
- Internal bugfixes around concurrent access to resources, which could cause transient failures and data corruption
- Added ProGuard rules so that SDK clients can use R8 to shrink their apps
- Updated dependencies, including Kotlin 1.6.21, Coroutines 1.6.1, GRPC 1.46.0, Okio 3.1.0, NDK 23
- Known issues: The SDK will not run on Intel 64-bit API 31+ emulators.  Workarounds include: testing on a physical device, using an older 32-bit API version Intel emulator, or using an ARM emulator.

## Version 1.3.0-beta20
- New: Updated checkpoints for Mainnet and Testnet

## Version 1.3.0-beta19
- New: Updated checkpoints for Mainnet and Testnet
- Fix: Repackaged internal classes to a new `internal` package name
- Fix: Testnet checkpoints have been corrected
- Updated dependencies

## Version 1.3.0-beta18
- Fix: Corrected logic when calculating birthdates for wallets with zero received notes.

## Version 1.3.0-beta17
- Fix: Autoshielding confirmation count error so funds are available after 10 confirmations.
- New: Allow developers to enable Rust logs.
- New: Accept GZIP compression from lightwalletd.
- New: Reduce the UTXO retry time.

## Version 1.3.0-beta16
- Fix: Gracefully handle failures while fetching UTXOs.
- New: Expose StateFlows for balances.
- New: Make it easier to subscribe to transactions.
- New: Cleanup default logs.
- New: Convenience functions for WalletBalance objects.

## Version 1.3.0-beta15
- Fix: Increase reconnection attempts on failed app restart.
- New: Updated checkpoints for testnet and mainnet.

## Version 1.3.0-beta14
- New: Add separate flows for sapling, orchard and tranparent balances.
- Fix: Continue troubleshooting and fixing server disconnects.
- Updated dependencies.

## Version 1.3.0-beta12
- New: Expose network height as StateFlow.
- Fix: Reconnect to lightwalletd when a service exception occurs.

## Version 1.3.0-beta11
- Fix: Remove unused flag that was breaking new wallet creation for some wallets.

## Version 1.3.0-beta10
- Fix: Make it safe to call the new prepare function more than once.

## Version 1.3.0-beta09
- New: Add quick rewind feature, which makes it easy to rescan blocks after an upgrade.
- Fix: Repair complex data migration bug that caused crashes on upgrades.

## Version 1.3.0-beta08
- Fix: Disable librustzcash logs by default.

## Version 1.3.0-beta07
- Fix: Address issues with key migration, allowing wallets to reset viewing keys, when needed.

## Version 1.3.0-beta06
- Fix: Repair publishing so that AARs work on Windows machines [issue #222].
- Fix: Incorrect BranchId on 32-bit devics [issue #224].
- Fix: Rescan should not go beyond the wallet checkpoint.
- New: Drop Android Jetifier since it is no longer used.
- Updated checkpoints, improved tests (added Test Suites) and better error messages.

## Version 1.3.0-beta05
- Major: Consolidate product flavors into one library for the SDK instead of two.
- Major: Integrates with latest Librustzcash including full Data Access API support.
- Major: Move off of JCenter and onto Maven Central.
- New: Adds Ktlint [Credit: @nighthawk24]
- Fix: Added SaplingParamTool and ability to clear param files from cache [Credit: @herou]
- New: Added responsible disclosure document for vulnerabilities [Credit: @zebambam]
- New: UnifiedViewingKey concept.
- New: Adds support for autoshielding, including database migrations.
- New: Adds basic support for UTXOs, including refresh during scan.
- New: Support the ability to wipe all sqlite data and rebuild from keys.
- New: Switches to ZOMG lightwalletd instances.
- Fix: Only notify subscribers when a new block is detected.
- New: Add scan metrics and callbacks for apps to measure performance.
- Fix: Improve error handling and surface critical Initialization errors.
- New: Adds cleanup and removal of failed transactions.
- New: Improved logic for determining the wallet birthday.
- New: Add the ability to rewind and rescan blocks.
- New: Better safeguards against testnet v mainnet data contamination.
- New: Improved troubleshooting of ungraceful shutdowns.
- Docs: Update README to draw attention to the demo app.
- New: Expose transaction count.
- New: Derive sapling activation height from the active network.
- New: Latest checkpoints for mainnet and testnet.

## Version 1.2.1-beta04
- New: Updated to latest versions of grpc, grpc-okhttp and protoc
- Fix: Addresses root issue of Android 11 crash on SSL sockets

## Version 1.2.1-beta03
- New: Implements ZIP-313, reducing the default fee from 10,000 to 1,000 zats.
- Fix: 80% reduction in build warnings from 90 -> 18 and improved docs [Credit: @herou].

## Version 1.2.1-beta02
- New: Improve birthday configuration and config functions.
- Fix: Broken layout in demo app transaction list.

## Version 1.2.1-beta01
- New: Added latest checkpoints for testnet and mainnet.
- New: Added display name for Canopy.
- New: Update to the latest lightwalletd service definition.
- Fix: Convert Initializer.Builder to Initializer.Config to simplify the constructors.

## Version 1.2.0-beta01
- New: Added ability to erase initializer data.
- Fix: Updated to latest librustzcash, fixing send functionality on Canopy.

## Version 1.1.0-beta10
- New: Modified visibility on a few things to facilitate partner integrations.

## Version 1.1.0-beta08
- Fix: Publishing has been corrected by jcenter's support team.
- New: Minor improvement to initializer

## Version 1.1.0-beta05
- New: Synchronizer can now be started with just a viewing key.
- New: Initializer improvements.
- New: Added tool for loading checkpoints.
- New: Added tool for deriving keys and addresses, statically.
- New: Updated and revamped the demo apps.
- New: Added a bit more (unofficial) t-addr support.
- Fix: Broken testnet demo app.
- Fix: Publishing configuration.

## Version 1.1.0-beta04
- New: Add support for canopy on testnet.
- New: Change the default lightwalletd server.
- New: Add lightwalletd service for fetching t-addr transactions.
- New: prove the concept of local RPC via protobufs.
- New: Iterate on the demo app.
- New: Added new checkpoints.
- Fix: Minor enhancements.

## Version 1.1.0-beta03
- New: Add robust support for transaction cancellation.
- New: Update to latest version of librustzcash.
- New: Expand test support.
- New: Improve and simplify intialization.
- New: Flag when rust is running in debug mode, causing a 10X slow down.
- New: Contributing guidelines.
- Fix: Minor cleanup and improvements.
