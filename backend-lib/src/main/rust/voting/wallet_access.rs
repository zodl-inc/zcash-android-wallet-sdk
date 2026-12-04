//! Explicit account authorization for voting wallet reads.

use zcash_client_backend::data_api::spend_authority::SpendAuthority;
use zcash_client_sqlite::AccountUuid;
use zcash_protocol::PoolType;

use super::voting::{SqliteWalletDbOpener, WalletDbOpener, types::VotingError};

pub(super) struct AuthorizedVotingWalletOpener {
    inner: SqliteWalletDbOpener,
    account: AccountUuid,
    authority: SpendAuthority<AccountUuid>,
}

impl AuthorizedVotingWalletOpener {
    pub(super) fn new(
        inner: SqliteWalletDbOpener,
        account: AccountUuid,
        authority: &SpendAuthority<AccountUuid>,
    ) -> Self {
        Self {
            inner,
            account,
            authority: authority.clone(),
        }
    }
}

impl WalletDbOpener for AuthorizedVotingWalletOpener {
    type Conn = <SqliteWalletDbOpener as WalletDbOpener>::Conn;
    type Params = <SqliteWalletDbOpener as WalletDbOpener>::Params;
    type Clock = <SqliteWalletDbOpener as WalletDbOpener>::Clock;
    type Rng = <SqliteWalletDbOpener as WalletDbOpener>::Rng;

    fn open_for_read(
        &self,
    ) -> Result<
        zcash_client_sqlite::WalletDb<Self::Conn, Self::Params, Self::Clock, Self::Rng>,
        VotingError,
    > {
        crate::spend_authority::require_pool(&self.authority, self.account, PoolType::IRONWOOD)
            .map_err(|_| VotingError::InvalidInput {
                message: "Voting requires declared Ironwood signing capability".to_string(),
            })?;
        self.inner.open_for_read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use zcash_client_backend::data_api::spend_authority::AccountSpendAuthority;

    #[test]
    fn viewing_keys_and_other_account_or_pool_declarations_cannot_open_voting_wallets() {
        let account = AccountUuid::from_uuid(uuid::Uuid::from_bytes([1; 16]));
        let other = AccountUuid::from_uuid(uuid::Uuid::from_bytes([2; 16]));
        let only = |account, pool| {
            SpendAuthority::new(HashMap::from([(
                account,
                AccountSpendAuthority::for_pools(BTreeSet::from([pool])),
            )]))
        };
        for authority in [
            SpendAuthority::none(),
            only(account, PoolType::ORCHARD),
            only(other, PoolType::IRONWOOD),
        ] {
            let opener = AuthorizedVotingWalletOpener::new(
                SqliteWalletDbOpener::new("", super::super::voting::types::Network::Regtest),
                account,
                &authority,
            );
            assert!(matches!(
                opener.open_for_read(),
                Err(VotingError::InvalidInput { .. })
            ));
        }
    }
}
