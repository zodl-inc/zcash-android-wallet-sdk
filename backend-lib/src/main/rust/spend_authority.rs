//! Decoding non-secret, caller-declared signing capabilities.

use std::collections::{BTreeSet, HashMap};

use anyhow::{anyhow, ensure};
use jni::{
    JNIEnv,
    objects::{JByteArray, JIntArray, JObjectArray},
};
use zcash_client_backend::data_api::spend_authority::{AccountSpendAuthority, SpendAuthority};
use zcash_client_sqlite::AccountUuid;
use zcash_protocol::PoolType;

/// SDK policy for creating transactions or PCZTs from a previously selected proposal.
/// Only actual input pools require capability; output pools do not.
pub(crate) fn require_proposal<FeeRule, NoteRef, Db>(
    proposal: &zcash_client_backend::proposal::Proposal<FeeRule, NoteRef>,
    account: AccountUuid,
    authority: &SpendAuthority<AccountUuid>,
    db: &Db,
) -> anyhow::Result<()>
where
    Db: zcash_client_backend::data_api::WalletRead<AccountId = AccountUuid>,
    Db::Error: std::fmt::Display,
{
    use zcash_protocol::ShieldedPool;

    for pool in [
        PoolType::Transparent,
        PoolType::Shielded(ShieldedPool::Sapling),
        PoolType::Shielded(ShieldedPool::Orchard),
        PoolType::Shielded(ShieldedPool::Ironwood),
    ] {
        ensure!(
            !proposal.steps().iter().any(|step| step.input_in_pool(pool))
                || authority.authorizes_account_pool(&account, pool),
            "The proposal requires signing authority not declared by the application"
        );
    }
    for step in proposal.steps() {
        for input in step.transparent_inputs() {
            let metadata = db
                .get_transparent_address_metadata(account, input.recipient_address())
                .map_err(|e| anyhow!("Could not read transparent input metadata: {e}"))?;
            ensure!(
                metadata.is_some_and(|m| matches!(
                    m.source(),
                    zcash_client_backend::wallet::TransparentAddressSource::Derived { .. }
                )),
                "Standalone transparent inputs are not authorized by derived-pool authority"
            );
        }
    }
    Ok(())
}

pub(crate) fn require_proposal_for_usk<FeeRule, NoteRef, Db>(
    proposal: &zcash_client_backend::proposal::Proposal<FeeRule, NoteRef>,
    usk: &zcash_keys::keys::UnifiedSpendingKey,
    authority: &SpendAuthority<AccountUuid>,
    db: &Db,
) -> anyhow::Result<()>
where
    Db: zcash_client_backend::data_api::WalletRead<AccountId = AccountUuid>,
    Db::Error: std::fmt::Display + std::error::Error + Send + Sync + 'static,
{
    use zcash_client_backend::data_api::Account;

    let account = db
        .get_account_for_ufvk(&usk.to_unified_full_viewing_key())?
        .ok_or_else(|| anyhow!("The spending key does not identify a wallet account"))?;
    require_proposal(proposal, account.id(), authority, db)
}

/// The transparent pool's code in the Kotlin `ZcashProtocol` JNI representation.
const TRANSPARENT_POOL_CODE: i32 = 0;

pub(crate) fn require_pool(
    authority: &SpendAuthority<AccountUuid>,
    account: AccountUuid,
    pool: PoolType,
) -> anyhow::Result<()> {
    ensure!(
        authority.authorizes_account_pool(&account, pool),
        "The account has no declared signing capability for the required pool"
    );
    Ok(())
}

pub(crate) fn from_jni(
    env: &mut JNIEnv,
    declarations: &JObjectArray,
) -> anyhow::Result<SpendAuthority<AccountUuid>> {
    ensure!(!declarations.is_null(), "Spend authority must not be null");
    let mut entries = Vec::new();
    for index in 0..env.get_array_length(declarations)? {
        entries.push(env.with_local_frame(8, |env| -> anyhow::Result<_> {
            let entry = env.get_object_array_element(declarations, index)?;
            ensure!(!entry.is_null(), "Account authority must not be null");
            let uuid = JByteArray::from(env.get_field(&entry, "accountUuid", "[B")?.l()?);
            let account = crate::account_id_from_jni(env, uuid)?;
            let pools = JIntArray::from(env.get_field(&entry, "pools", "[I")?.l()?);
            let mut codes = vec![0; usize::try_from(env.get_array_length(&pools)?)?];
            env.get_int_array_region(&pools, 0, &mut codes)?;
            Ok((account, codes))
        })?);
    }
    from_entries(entries)
}

fn from_entries(
    entries: Vec<(AccountUuid, Vec<i32>)>,
) -> anyhow::Result<SpendAuthority<AccountUuid>> {
    let mut accounts = HashMap::new();
    for (account, codes) in entries {
        let mut pools = BTreeSet::new();
        for code in codes {
            let pool = match code {
                TRANSPARENT_POOL_CODE => PoolType::Transparent,
                code => PoolType::Shielded(crate::parse_protocol(code)?),
            };
            ensure!(pools.insert(pool), "Duplicate pool in spend authority");
        }
        ensure!(
            accounts
                .insert(account, AccountSpendAuthority::for_pools(pools))
                .is_none(),
            "Duplicate account in spend authority"
        );
    }
    Ok(SpendAuthority::new(accounts))
}

#[cfg(test)]
pub(crate) fn all_derived_pools(account: AccountUuid) -> SpendAuthority<AccountUuid> {
    from_entries(vec![(account, vec![0, 2, 3, 4])]).expect("valid test capability declaration")
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_protocol::ShieldedPool;

    #[test]
    fn saved_pczt_proposal_checks_input_pools_not_output_pools_or_unrelated_accounts() {
        use crate::send_max::tests::{
            NOTE_VALUE, Received, ironwood_active_network, propose_max_to, sapling_recipient,
            wallet_with,
        };
        use zcash_client_backend::{
            data_api::{Account, wallet::create_pczt_from_proposal},
            wallet::OvkPolicy,
        };
        use zcash_primitives::transaction::builder::BundlePadding;

        // Sapling PCZT outputs require ZIP 212 enforcement, beyond Canopy's grace period.
        let network = zcash_protocol::local_consensus::LocalNetwork {
            canopy: Some(zcash_protocol::consensus::BlockHeight::from_u32(1)),
            ..ironwood_active_network()
        };
        let mut wallet = wallet_with(network, &[Received::Orchard(NOTE_VALUE)]);
        let account = wallet.test_account().unwrap().id();
        let unrelated = AccountUuid::from_uuid(uuid::Uuid::from_bytes([42; 16]));
        let recipient = sapling_recipient(&wallet);
        let proposal = propose_max_to(&mut wallet, recipient);
        assert!(
            proposal
                .steps()
                .iter()
                .any(|s| s.input_in_pool(PoolType::ORCHARD))
        );
        assert!(
            proposal
                .steps()
                .iter()
                .all(|s| !s.input_in_pool(PoolType::SAPLING))
        );
        let held = from_entries(vec![(account, vec![3]), (unrelated, vec![0, 2, 3, 4])]).unwrap();
        require_proposal(&proposal, account, &held, wallet.wallet()).unwrap();
        for revoked in [
            SpendAuthority::none(),
            from_entries(vec![(account, vec![2, 4])]).unwrap(),
            all_derived_pools(unrelated),
        ] {
            assert!(require_proposal(&proposal, account, &revoked, wallet.wallet()).is_err());
        }
        let orchard_only = from_entries(vec![(account, vec![3])]).unwrap();
        require_proposal(&proposal, account, &orchard_only, wallet.wallet()).unwrap();
        let network = *wallet.network();
        let clock = wallet.clock().clone();
        create_pczt_from_proposal::<_, _, std::convert::Infallible, _, std::convert::Infallible, _>(
            wallet.wallet_mut(), &network, &clock, &mut crate::system_rng(),
            account, OvkPolicy::Sender, &proposal, None, BundlePadding::DEFAULT,
        ).expect("output-only Sapling and unrelated revocations do not prevent unsigned creation");
    }

    #[test]
    fn explicit_usk_does_not_override_revocation_but_unrelated_changes_allow_creation() {
        use crate::send_max::tests::{Received, external_recipient, funded_wallet, propose_max_to};
        use zcash_client_backend::{
            data_api::{
                Account,
                wallet::{SpendingKeys, create_proposed_transactions},
            },
            wallet::OvkPolicy,
        };

        let mut wallet = funded_wallet(Received::Orchard);
        let account = wallet.test_account().unwrap().id();
        let usk = wallet.test_account().unwrap().usk().clone();
        let recipient = external_recipient(&wallet);
        let proposal = propose_max_to(&mut wallet, recipient);
        require_proposal_for_usk(
            &proposal,
            &usk,
            &all_derived_pools(account),
            wallet.wallet(),
        )
        .unwrap();
        assert!(
            require_proposal_for_usk(&proposal, &usk, &SpendAuthority::none(), wallet.wallet())
                .is_err()
        );
        let another = AccountUuid::from_uuid(uuid::Uuid::from_bytes([42; 16]));
        assert!(
            require_proposal_for_usk(
                &proposal,
                &usk,
                &all_derived_pools(another),
                wallet.wallet()
            )
            .is_err()
        );
        let orchard_only = from_entries(vec![(account, vec![3])]).unwrap();
        require_proposal_for_usk(&proposal, &usk, &orchard_only, wallet.wallet()).unwrap();
        let network = *wallet.network();
        let clock = wallet.clock().clone();
        let txids = create_proposed_transactions::<
            _,
            _,
            std::convert::Infallible,
            _,
            std::convert::Infallible,
            _,
        >(
            wallet.wallet_mut(),
            &network,
            &clock,
            &mut crate::system_rng(),
            &crate::proving::NoSaplingProver,
            &crate::proving::NoSaplingProver,
            &SpendingKeys::from_unified_spending_key(usk),
            OvkPolicy::Sender,
            &proposal,
            None,
        )
        .expect("only the actual Orchard input capability is required");
        assert_eq!(txids.len(), 1);
    }

    #[test]
    fn absent_accounts_and_pools_grant_nothing() {
        let account = AccountUuid::from_uuid(uuid::Uuid::nil());
        let authority = from_entries(vec![(account, vec![4])]).unwrap();
        assert!(
            authority.authorizes_account_pool(&account, PoolType::Shielded(ShieldedPool::Ironwood))
        );
        assert!(
            !authority.authorizes_account_pool(&account, PoolType::Shielded(ShieldedPool::Orchard))
        );
        assert!(!authority.authorizes_account_pool(&account, PoolType::Transparent));
        assert!(
            !from_entries(vec![])
                .unwrap()
                .authorizes_account_pool(&account, PoolType::Transparent)
        );
    }

    #[test]
    fn malformed_declarations_are_rejected() {
        let account = AccountUuid::from_uuid(uuid::Uuid::nil());
        assert!(from_entries(vec![(account, vec![99])]).is_err());
        assert!(from_entries(vec![(account, vec![4, 4])]).is_err());
        assert!(from_entries(vec![(account, vec![]), (account, vec![])]).is_err());
    }
}
