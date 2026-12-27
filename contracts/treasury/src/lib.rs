#![no_std]

use konfirm_common::{require_admin, require_not_paused, CommonError};
use soroban_sdk::{contract, contractclient, contracterror, contractevent, contractimpl, contracttype, token, vec, Address, Env, Vec};

const TTL_THRESHOLD: u32 = 100;
const TTL_EXTEND_TO: u32 = 5_000_000;

/// Maximum lifetime, in SECONDS of ledger time (`env.ledger().timestamp()`),
/// that a settlement may stay `Pending`. From `proposed_at +
/// MAX_PENDING_LIFETIME_SECS` onward the settlement is expired: it can no
/// longer be approved or executed, and anyone may cancel it via
/// `sweep_expired_settlement`. 24 hours: long enough for a same-day 2-of-3
/// review, short enough that a stale proposal cannot be paid out later.
/// Signers who miss the window re-propose.
const MAX_PENDING_LIFETIME_SECS: u64 = 24 * 60 * 60;

// Minimal cross-contract client for the compliance contract's `is_allowed`.
// The compliance contract address is supplied by the admin at
// `set_compliance` time so this contract can consult the blocklist before
// a settlement proposes or pays out to a blocked merchant.
#[contractclient(name = "ComplianceClient")]
pub trait ComplianceInterface {
    fn is_allowed(env: Env, address: Address) -> bool;
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct InitEvent {
    #[topic]
    pub admin: Address,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct ComplianceSetEvent {
    pub compliance: Address,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct SettlementProposedEvent {
    #[topic]
    pub merchant: Address,
    pub settlement_id: u64,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct SettlementApprovedEvent {
    #[topic]
    pub signer: Address,
    pub settlement_id: u64,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct SettlementExecutedEvent {
    #[topic]
    pub merchant: Address,
    pub settlement_id: u64,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct SignersRotatedEvent {
    pub approvals: u32,
    pub threshold: u32,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct SettlementExpiredEvent {
    pub settlement_id: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SettlementStatus {
    Pending,
    Executed,
    Cancelled,
}

#[contracttype]
#[derive(Clone)]
pub struct Settlement {
    pub merchant: Address,
    pub amount: i128,
    pub approvals: Vec<Address>,
    // Parallel to `approvals`: approved_at[i] is the ledger timestamp at which approvals[i] signed.
    pub approved_at: Vec<u64>,
    pub status: SettlementStatus,
    // Ledger timestamp at which the settlement was proposed; used for expiry.
    pub proposed_at: u64,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
    Token,
    Paused,
    Signers,
    Threshold,
    NextId,
    Settlement(u64),
    Compliance,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum TreasuryError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    /// Never returned: admin/signer gates use `require_auth()`, which traps at the host before this can be produced. Code 3 stays reserved for ABI stability.
    Unauthorized = 3,
    Paused = 4,
    NotFound = 5,
    ZeroAmount = 6,
    NotSigner = 7,
    AlreadyApproved = 8,
    ThresholdNotMet = 9,
    NotPending = 10,
    InvalidThreshold = 11,
    DuplicateSigner = 12,
    NotExpired = 13,
    ComplianceBlocked = 14,
    /// The settlement outlived `MAX_PENDING_LIFETIME_SECS`; re-propose it.
    Expired = 15,
}

impl From<CommonError> for TreasuryError {
    fn from(err: CommonError) -> Self {
        match err {
            CommonError::NotInitialized => TreasuryError::NotInitialized,
            CommonError::Paused => TreasuryError::Paused,
        }
    }
}

#[contract]
pub struct TreasuryContract;

#[contractimpl]
impl TreasuryContract {
    /// Constructor: runs exactly once, atomically inside the deploy
    /// transaction (no separate, front-runnable `initialize`). Stores the
    /// admin, the payout token, the signer set and the approval threshold —
    /// the number of distinct signer approvals a settlement needs before it
    /// can execute. Aborts the deploy with `InvalidThreshold` unless `1 <= threshold <= signers.len()`, and
    /// `DuplicateSigner` if an address appears twice in `signers`. The
    /// contract holds no funds until it is funded separately;
    /// `execute_settlement` pays out of its balance.
    pub fn __constructor(
        env: Env,
        admin: Address,
        token: Address,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), TreasuryError> {
        if threshold == 0 || threshold > signers.len() {
            return Err(TreasuryError::InvalidThreshold);
        }
        for (i, signer) in signers.iter().enumerate() {
            if signers.iter().skip(i + 1).any(|other| other == signer) {
                return Err(TreasuryError::DuplicateSigner);
            }
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage().instance().set(&DataKey::Signers, &signers);
        env.storage().instance().set(&DataKey::Threshold, &threshold);
        env.storage().instance().set(&DataKey::NextId, &1u64);
        InitEvent { admin }.publish(&env);
        Ok(())
    }

    /// Admin-only. Sets the compliance contract consulted by
    /// `propose_settlement` and `execute_settlement` to reject blocked
    /// addresses before funds move. Fails with `NotInitialized` if no admin
    /// is stored.
    pub fn set_compliance(env: Env, compliance: Address) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Compliance, &compliance);
        ComplianceSetEvent { compliance }.publish(&env);
        Ok(())
    }

    /// Rotates the signer set and approval threshold. Requires `current_threshold`
    /// distinct addresses from the CURRENT signer set to each authorize this
    /// call — a quorum of the outgoing signers, not a single admin key, the
    /// same "no one key moves this alone" spirit as every other money-moving
    /// action here. Fails with `NotSigner` if any `current_approvals` address
    /// isn't a current signer, `DuplicateSigner` if `current_approvals` or
    /// `new_signers` repeats an address, `ThresholdNotMet` if fewer than the
    /// current threshold of distinct current signers approved, and
    /// `InvalidThreshold` unless `1 <= new_threshold <= new_signers.len()`.
    pub fn rotate_signers(
        env: Env,
        current_approvals: Vec<Address>,
        new_signers: Vec<Address>,
        new_threshold: u32,
    ) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        require_not_paused(&env, &DataKey::Paused)?;

        let current_signers: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::Signers)
            .ok_or(TreasuryError::NotInitialized)?;
        let current_threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .ok_or(TreasuryError::NotInitialized)?;

        for (i, approver) in current_approvals.iter().enumerate() {
            if !current_signers.contains(&approver) {
                return Err(TreasuryError::NotSigner);
            }
            if current_approvals.iter().skip(i + 1).any(|other| other == approver) {
                return Err(TreasuryError::DuplicateSigner);
            }
            approver.require_auth();
        }
        if current_approvals.len() < current_threshold {
            return Err(TreasuryError::ThresholdNotMet);
        }

        if new_threshold == 0 || new_threshold > new_signers.len() {
            return Err(TreasuryError::InvalidThreshold);
        }
        for (i, signer) in new_signers.iter().enumerate() {
            if new_signers.iter().skip(i + 1).any(|other| other == signer) {
                return Err(TreasuryError::DuplicateSigner);
            }
        }

        env.storage().instance().set(&DataKey::Signers, &new_signers);
        env.storage().instance().set(&DataKey::Threshold, &new_threshold);
        SignersRotatedEvent {
            approvals: current_approvals.len(),
            threshold: new_threshold,
        }
        .publish(&env);
        Ok(())
    }

    // Requires `who`'s auth and that `who` is in the signer set (`NotSigner`).
    fn require_signer(env: &Env, who: &Address) -> Result<(), TreasuryError> {
        who.require_auth();
        let signers: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::Signers)
            .ok_or(TreasuryError::NotInitialized)?;
        if !signers.contains(who) {
            return Err(TreasuryError::NotSigner);
        }
        Ok(())
    }

    // Requires the stored admin's auth; `NotInitialized` if no admin is stored.
    // Delegates to the shared `konfirm_common::require_admin` helper.
    fn require_admin(env: &Env) -> Result<(), TreasuryError> {
        require_admin(env, &DataKey::Admin)?;
        Ok(())
    }

    // Rejects `who` if the configured compliance contract reports it blocked.
    // No-op when no compliance contract has been configured.
    fn require_allowed(env: &Env, who: &Address) -> Result<(), TreasuryError> {
        if let Some(compliance) = env.storage().instance().get::<DataKey, Address>(&DataKey::Compliance) {
            let client = ComplianceClient::new(env, &compliance);
            if !client.is_allowed(who) {
                return Err(TreasuryError::ComplianceBlocked);
            }
        }
        Ok(())
    }

    // A Pending settlement is expired from `proposed_at + MAX_PENDING_LIFETIME_SECS`
    // (inclusive) onward. Single source of truth for approve/execute/sweep.
    fn is_expired(env: &Env, settlement: &Settlement) -> bool {
        env.ledger().timestamp() >= settlement.proposed_at.saturating_add(MAX_PENDING_LIFETIME_SECS)
    }

    // Persists a Settlement and bumps its persistent-entry TTL, mirroring
    // `channel::save_channel`. Every Settlement write must go through here so
    // a settlement that sits `Pending` through a slow multisig review is never
    // archived out from under `approve_settlement`/`execute_settlement`.
    //
    // TTL horizon: `TTL_EXTEND_TO` (5_000_000 ledgers) is the same horizon the
    // channel contract uses. At ~5s per ledger that is roughly 9 months, far
    // longer than any realistic approval cycle (days to weeks), so a Pending
    // settlement stays live across the whole review window without an
    // off-chain restore op.
    fn save_settlement(env: &Env, id: u64, settlement: &Settlement) {
        env.storage().persistent().set(&DataKey::Settlement(id), settlement);
        env.storage()
            .persistent()
            .extend_ttl(&DataKey::Settlement(id), TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    // Current token balance held by this contract.
    fn token_balance(env: &Env) -> i128 {
        let token: Address = match env.storage().instance().get(&DataKey::Token) {
            Some(t) => t,
            None => return 0,
        };
        token::Client::new(env, &token).balance(&env.current_contract_address())
    }

    // Sum of `amount` across every still-`Pending`, unexpired settlement
    // (an expired one can no longer execute, so it has no claim). These have
    // first claim on the treasury balance ahead of any newly-approved
    // settlement, so signers should treat this as committed funds.
    fn pending_committed(env: &Env) -> i128 {
        let next_id: u64 = env.storage().instance().get(&DataKey::NextId).unwrap_or(1);
        let mut total: i128 = 0;
        let mut id: u64 = 1;
        while id < next_id {
            if let Some(settlement) = env
                .storage()
                .persistent()
                .get::<DataKey, Settlement>(&DataKey::Settlement(id))
            {
                if settlement.status == SettlementStatus::Pending && !Self::is_expired(env, &settlement) {
                    total += settlement.amount;
                }
            }
            id += 1;
        }
        total
    }

    /// Signer-only, pause-gated. Opens a new `Pending` settlement paying
    /// `amount` to `merchant` and returns its id. The proposer's approval
    /// counts as the first of the `threshold` required. Does not move funds.
    /// Fails with `NotSigner`, `ZeroAmount` if `amount <= 0`, and `Paused`
    /// while paused.
    ///
    /// Deliberate choice: this does NOT reject a proposal that would
    /// over-commit the treasury. Over-commitment is allowed and surfaces at
    /// `execute_settlement` time (which traps rather than falsely succeeding).
    /// Signers should consult `available_balance` / `is_settlement_payable`
    /// before approving to avoid committing to a settlement that cannot be
    /// paid in full.
    pub fn propose_settlement(
        env: Env,
        proposer: Address,
        merchant: Address,
        amount: i128,
    ) -> Result<u64, TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_signer(&env, &proposer)?;
        require_not_paused(&env, &DataKey::Paused)?;
        if amount <= 0 {
            return Err(TreasuryError::ZeroAmount);
        }
        Self::require_allowed(&env, &merchant)?;

        let id: u64 = env.storage().instance().get(&DataKey::NextId).unwrap_or(1);
        env.storage().instance().set(&DataKey::NextId, &(id + 1));

        let settlement = Settlement {
            merchant: merchant.clone(),
            amount,
            approvals: vec![&env, proposer],
            approved_at: vec![&env, env.ledger().timestamp()],
            status: SettlementStatus::Pending,
            proposed_at: env.ledger().timestamp(),
        };
        Self::save_settlement(&env, id, &settlement);
        SettlementProposedEvent { merchant, settlement_id: id, amount }.publish(&env);
        Ok(id)
    }

    /// Signer-only, pause-gated. Adds `signer`'s approval to a `Pending`
    /// settlement. Each signer may approve a given settlement once
    /// (`AlreadyApproved`), so the approval count is the number of distinct
    /// signers. Reaching the threshold does not execute the settlement; that
    /// takes a separate `execute_settlement` call. Fails with `NotSigner`,
    /// `NotFound`, `NotPending`, `Expired` once the settlement has outlived
    /// `MAX_PENDING_LIFETIME_SECS`, and `Paused` while paused.
    pub fn approve_settlement(env: Env, signer: Address, settlement_id: u64) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_signer(&env, &signer)?;
        require_not_paused(&env, &DataKey::Paused)?;

        let mut settlement: Settlement = env
            .storage()
            .persistent()
            .get(&DataKey::Settlement(settlement_id))
            .ok_or(TreasuryError::NotFound)?;
        if settlement.status != SettlementStatus::Pending {
            return Err(TreasuryError::NotPending);
        }
        if Self::is_expired(&env, &settlement) {
            return Err(TreasuryError::Expired);
        }
        if settlement.approvals.contains(&signer) {
            return Err(TreasuryError::AlreadyApproved);
        }
        settlement.approvals.push_back(signer.clone());
        settlement.approved_at.push_back(env.ledger().timestamp());
        env.storage().persistent().set(&DataKey::Settlement(settlement_id), &settlement);
        env.storage().persistent().extend_ttl(&DataKey::Settlement(settlement_id), TTL_THRESHOLD, TTL_EXTEND_TO);
        SettlementApprovedEvent { signer, settlement_id }.publish(&env);
        Ok(())
    }

    /// Permissionless. Read-only view. Returns the treasury's current token
    /// balance minus the sum of `amount` across every still-`Pending`, unexpired settlement. This is the
    /// balance available to a newly-approved settlement after already-pending
    /// settlements' first claim. A negative result means the treasury is
    /// over-committed: some pending settlements cannot be paid in full even
    /// if all of them execute. Signers/tooling should check this before
    /// approving a settlement.
    pub fn available_balance(env: Env) -> i128 {
        Self::token_balance(&env) - Self::pending_committed(&env)
    }

    /// Permissionless. Read-only view. Returns the total amount committed to
    /// still-`Pending`, unexpired settlements (their first claim on the treasury balance).
    pub fn committed_balance(env: Env) -> i128 {
        Self::pending_committed(&env)
    }

    /// Permissionless. Read-only view. Reports whether `settlement_id` is
    /// currently payable in full given the treasury balance and the first
    /// claim of all *other* still-`Pending` settlements. Returns `false` for
    /// a missing, non-`Pending` or expired settlement. This is a proactive signal:
    /// `execute_settlement` traps rather than falsely succeeding when a
    /// settlement is underfunded, so callers should consult this before
    /// relying on a settlement being payable.
    pub fn is_settlement_payable(env: Env, settlement_id: u64) -> bool {
        let settlement: Settlement = match env
            .storage()
            .persistent()
            .get(&DataKey::Settlement(settlement_id))
        {
            Some(s) => s,
            None => return false,
        };
        if settlement.status != SettlementStatus::Pending || Self::is_expired(&env, &settlement) {
            return false;
        }
        let others = Self::pending_committed(&env) - settlement.amount;
        Self::token_balance(&env) - others >= settlement.amount
    }

    /// Signer-only, pause-gated. Any one signer (`caller`) can execute once the
    /// settlement's approval count reaches the threshold; fails with
    /// `ThresholdNotMet` before then; only approvals from current signers count.
    /// Executing does not count as an approval.
    /// Transfers `amount` of the payout token from the treasury to the
    /// merchant, then marks the settlement `Executed`. If the transfer traps,
    /// the whole call reverts and the settlement stays `Pending`. Also fails
    /// with `NotSigner`, `NotFound`, `NotPending`, `Expired` once the
    /// settlement has outlived `MAX_PENDING_LIFETIME_SECS`, `ComplianceBlocked` if the
    /// merchant is blocked by the configured compliance contract, and `Paused`
    /// while paused.
    pub fn execute_settlement(env: Env, caller: Address, settlement_id: u64) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_signer(&env, &caller)?;
        require_not_paused(&env, &DataKey::Paused)?;

        let mut settlement: Settlement = env
            .storage()
            .persistent()
            .get(&DataKey::Settlement(settlement_id))
            .ok_or(TreasuryError::NotFound)?;
        if settlement.status != SettlementStatus::Pending {
            return Err(TreasuryError::NotPending);
        }
        if Self::is_expired(&env, &settlement) {
            return Err(TreasuryError::Expired);
        }
        let threshold: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .ok_or(TreasuryError::NotInitialized)?;
        // Only approvals from CURRENT signers count: after `rotate_signers`
        // removes a key, approvals it gave earlier must not help reach the
        // new threshold.
        let signers: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::Signers)
            .ok_or(TreasuryError::NotInitialized)?;
        let live_approvals = settlement.approvals.iter().filter(|a| signers.contains(a)).count() as u32;
        if live_approvals < threshold {
            return Err(TreasuryError::ThresholdNotMet);
        }
        Self::require_allowed(&env, &settlement.merchant)?;

        // Transfer before marking Executed, same order-of-operations
        // channel::checkpoint already uses — if the transfer traps (e.g.
        // this contract's own balance is somehow short), the whole call
        // reverts and the settlement stays Pending rather than being
        // marked paid out when it wasn't.
        let token_addr: Address = env
            .storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(TreasuryError::NotInitialized)?;
        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &settlement.merchant,
            &settlement.amount,
        );

        settlement.status = SettlementStatus::Executed;
        let merchant = settlement.merchant.clone();
        let amount = settlement.amount;
        Self::save_settlement(&env, settlement_id, &settlement);
        // Carries the merchant and amount, not just the id (issue #76): a
        // listener otherwise has to look the settlement back up to know what
        // was actually paid out.
        SettlementExecutedEvent { merchant, settlement_id, amount }.publish(&env);
        Ok(())
    }

    /// Permissionless. Read-only and not pause-gated. Returns the settlement,
    /// or `NotFound` for an unknown id.
    pub fn get_settlement(env: Env, settlement_id: u64) -> Result<Settlement, TreasuryError> {
        env.storage()
            .persistent()
            .get(&DataKey::Settlement(settlement_id))
            .ok_or(TreasuryError::NotFound)
    }

    /// Permissionless. Transitions a `Pending` settlement that has outlived
    /// `MAX_PENDING_LIFETIME_SECS` to `Cancelled`, mirroring `channel`'s
    /// `finalize_close` cleanup pattern. Anyone may call this; no auth is
    /// required. Fails with `NotFound`, `NotPending` if the settlement is not
    /// `Pending`, and `NotExpired` if it is still within its lifetime.
    pub fn sweep_expired_settlement(env: Env, settlement_id: u64) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);

        let mut settlement: Settlement = env
            .storage()
            .persistent()
            .get(&DataKey::Settlement(settlement_id))
            .ok_or(TreasuryError::NotFound)?;
        if settlement.status != SettlementStatus::Pending {
            return Err(TreasuryError::NotPending);
        }
        if !Self::is_expired(&env, &settlement) {
            return Err(TreasuryError::NotExpired);
        }

        settlement.status = SettlementStatus::Cancelled;
        Self::save_settlement(&env, settlement_id, &settlement);
        SettlementExpiredEvent { settlement_id }.publish(&env);
        Ok(())
    }

    /// Admin-only. Blocks `propose_settlement`, `approve_settlement` and
    /// `execute_settlement` until unpaused. Reads keep working while paused.
    pub fn pause(env: Env) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &true);
        Ok(())
    }

    /// Admin-only. Lifts a pause set by `pause`. Callable while paused.
    pub fn unpause(env: Env) -> Result<(), TreasuryError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &false);
        Ok(())
    }

    /// Permissionless. Read-only. Returns whether the contract is paused.
    pub fn is_paused(env: Env) -> bool {
        env.storage().instance().get(&DataKey::Paused).unwrap_or(false)
    }
}

#[cfg(test)]
// Token amounts are written as <whole units>_<7 stroop digits> (e.g. 1_000_0000 = 1000 units).
#[allow(clippy::inconsistent_digit_grouping)]
mod test {
    use super::*;
    use soroban_sdk::symbol_short;
    use soroban_sdk::testutils::Address as _;

    // Minimal stand-in compliance contract for testing `require_allowed`
    // against a real cross-contract call, without a `konfirm-compliance`
    // dev-dependency. `blocked` is the one address `is_allowed` rejects.
    #[contract]
    struct MockCompliance;

    #[contractimpl]
    impl MockCompliance {
        pub fn init(env: Env, blocked: Address) {
            env.storage().instance().set(&symbol_short!("blocked"), &blocked);
        }
        pub fn is_allowed(env: Env, address: Address) -> bool {
            let blocked: Address = env.storage().instance().get(&symbol_short!("blocked")).unwrap();
            address != blocked
        }
    }

    fn setup(env: &Env) -> (TreasuryContractClient<'_>, Address, Vec<Address>, Address) {
        let admin = Address::generate(env);
        let token_admin = Address::generate(env);
        let sac = env.register_stellar_asset_contract_v2(token_admin);
        let token_id = sac.address();
        let signers = vec![
            env,
            Address::generate(env),
            Address::generate(env),
            Address::generate(env),
        ];
        let contract_id = env.register(TreasuryContract, (admin.clone(), token_id.clone(), signers.clone(), 2u32));
        let client = TreasuryContractClient::new(env, &contract_id);
        // Fund the treasury itself so execute_settlement's real transfer has
        // something to pay out.
        token::StellarAssetClient::new(env, &token_id).mint(&contract_id, &100_000_0000i128);
        (client, admin, signers, token_id)
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #11)")]
    fn zero_threshold_rejected_at_construction() {
        let env = Env::default();
        let admin = Address::generate(&env);
        let token = Address::generate(&env);
        let signers = vec![&env, Address::generate(&env)];
        env.register(TreasuryContract, (admin, token, signers, 0u32));
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #12)")]
    fn duplicate_signer_rejected_at_construction() {
        let env = Env::default();
        let admin = Address::generate(&env);
        let token = Address::generate(&env);
        let s = Address::generate(&env);
        env.register(TreasuryContract, (admin, token, vec![&env, s.clone(), s], 1u32));
    }

    #[test]
    fn constructor_sets_state_and_cannot_be_rerun_or_bypassed() {
        use soroban_sdk::{IntoVal, Symbol, Val};
        let env = Env::default();
        env.mock_all_auths();
        let (client, admin, signers, token_id) = setup(&env);
        env.as_contract(&client.address, || {
            let st = env.storage().instance();
            assert_eq!(st.get::<_, Address>(&DataKey::Admin).unwrap(), admin);
            assert_eq!(st.get::<_, Address>(&DataKey::Token).unwrap(), token_id);
            assert_eq!(st.get::<_, Vec<Address>>(&DataKey::Signers).unwrap(), signers);
            assert_eq!(st.get::<_, u32>(&DataKey::Threshold).unwrap(), 2u32);
            assert_eq!(st.get::<_, u64>(&DataKey::NextId).unwrap(), 1u64);
        });
        // Front-run attempt from CONTRACTS-03: an attacker tries to install
        // itself as admin and 1-of-1 signer. Neither entry point exists.
        let attacker = Address::generate(&env);
        let args: soroban_sdk::Vec<Val> =
            (attacker.clone(), attacker.clone(), vec![&env, attacker.clone()], 1u32).into_val(&env);
        for f in ["__constructor", "initialize"] {
            let res = env.try_invoke_contract::<(), soroban_sdk::Error>(&client.address, &Symbol::new(&env, f), args.clone());
            assert!(res.is_err(), "{f} must not be invocable");
        }
        env.as_contract(&client.address, || {
            assert_eq!(env.storage().instance().get::<_, Address>(&DataKey::Admin).unwrap(), admin);
            assert_eq!(env.storage().instance().get::<_, u32>(&DataKey::Threshold).unwrap(), 2u32);
        });
    }

    #[test]
    fn execute_settlement_actually_transfers_the_real_token_balance() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, token_id) = setup(&env);
        let merchant = Address::generate(&env);
        let token_client = token::TokenClient::new(&env, &token_id);

        let contract_balance_before = token_client.balance(&client.address);
        let merchant_balance_before = token_client.balance(&merchant);
        assert_eq!(merchant_balance_before, 0);

        let id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        client.approve_settlement(&signers.get(1).unwrap(), &id);
        client.execute_settlement(&signers.get(0).unwrap(), &id);

        // The actual gap this whole fix closes: before it, execute_settlement
        // only flipped a status flag and neither balance below would have
        // moved at all.
        assert_eq!(token_client.balance(&merchant), 1_000_0000i128);
        assert_eq!(token_client.balance(&client.address), contract_balance_before - 1_000_0000i128);
    }

    #[test]
    fn execute_settlement_traps_and_settlement_stays_pending_if_treasury_is_short() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let token_admin = Address::generate(&env);
        let sac = env.register_stellar_asset_contract_v2(token_admin);
        let token_id = sac.address();
        let signers = vec![
            &env,
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        ];
        let contract_id = env.register(TreasuryContract, (admin.clone(), token_id.clone(), signers.clone(), 2u32));
        let client = TreasuryContractClient::new(&env, &contract_id);
        // Deliberately NOT funded — this is the one test in this module
        // that doesn't use setup()'s generous mint, specifically to prove
        // an underfunded treasury can't silently mark a settlement
        // Executed without the money actually moving.
        let merchant = Address::generate(&env);

        let id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        client.approve_settlement(&signers.get(1).unwrap(), &id);
        let res = client.try_execute_settlement(&signers.get(0).unwrap(), &id);
        assert!(res.is_err(), "an underfunded transfer should trap, not silently succeed");

        let settlement = client.get_settlement(&id);
        assert_eq!(settlement.status, SettlementStatus::Pending, "a reverted execute must leave the settlement Pending, not Executed");
    }

    #[test]
    fn blocked_merchant_rejected_once_compliance_is_configured() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, _token) = setup(&env);
        let merchant = Address::generate(&env);

        let compliance_id = env.register(MockCompliance, ());
        let compliance_client = MockComplianceClient::new(&env, &compliance_id);
        compliance_client.init(&merchant);
        client.set_compliance(&compliance_id);

        let res = client.try_propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        assert_eq!(res, Err(Ok(TreasuryError::ComplianceBlocked)));
    }

    #[test]
    fn rotate_signers_requires_current_threshold_and_takes_effect() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, _token) = setup(&env);
        let new_signers = vec![&env, Address::generate(&env), Address::generate(&env)];

        // Below the current threshold (2): only one current signer approves.
        let res = client.try_rotate_signers(&vec![&env, signers.get(0).unwrap()], &new_signers, &2u32);
        assert_eq!(res, Err(Ok(TreasuryError::ThresholdNotMet)));

        // Meeting the current threshold rotates the signer set and threshold.
        client.rotate_signers(
            &vec![&env, signers.get(0).unwrap(), signers.get(1).unwrap()],
            &new_signers,
            &2u32,
        );

        // Old signers can no longer act; new signers can, end to end.
        let merchant = Address::generate(&env);
        let res = client.try_propose_settlement(&signers.get(2).unwrap(), &merchant, &1_000_0000i128);
        assert_eq!(res, Err(Ok(TreasuryError::NotSigner)));

        let id = client.propose_settlement(&new_signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        client.approve_settlement(&new_signers.get(1).unwrap(), &id);
        client.execute_settlement(&new_signers.get(0).unwrap(), &id);
        assert_eq!(client.get_settlement(&id).status, SettlementStatus::Executed);
    }

    #[test]
    fn rotate_signers_emits_signers_rotated_event() {
        use soroban_sdk::testutils::Events as _;
        use soroban_sdk::Event as _;
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, _token) = setup(&env);
        let new_signers = vec![&env, Address::generate(&env)];
        client.rotate_signers(
            &vec![&env, signers.get(0).unwrap(), signers.get(1).unwrap()],
            &new_signers,
            &1u32,
        );
        let expected = SignersRotatedEvent { approvals: 2, threshold: 1 };
        assert_eq!(
            env.events().all().filter_by_contract(&client.address),
            [expected.to_xdr(&env, &client.address)]
        );
    }

    #[test]
    fn approve_settlement_event_records_approving_signer() {
        use soroban_sdk::testutils::Events as _;
        use soroban_sdk::Event as _;
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, _token) = setup(&env);
        let merchant = Address::generate(&env);

        let id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        let approver = signers.get(1).unwrap();
        client.approve_settlement(&approver, &id);

        let expected = SettlementApprovedEvent { signer: approver.clone(), settlement_id: id };
        assert_eq!(env.events().all(), [expected.to_xdr(&env, &client.address)]);
    }

    // issue #255: available_balance, committed_balance, is_settlement_payable
    // and sweep_expired_settlement had zero test coverage. This exercises
    // the accounting across propose -> execute, including a second
    // concurrently-pending settlement so "committed" genuinely reflects the
    // sum across settlements rather than just the one under test.
    #[test]
    fn available_and_committed_balance_track_pending_settlements() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, token_id) = setup(&env);
        let merchant_a = Address::generate(&env);
        let merchant_b = Address::generate(&env);
        let token_balance = token::TokenClient::new(&env, &token_id).balance(&client.address);

        // Nothing pending yet: the whole balance is available.
        assert_eq!(client.committed_balance(), 0);
        assert_eq!(client.available_balance(), token_balance);

        let id_a = client.propose_settlement(&signers.get(0).unwrap(), &merchant_a, &1_000_0000i128);
        assert_eq!(client.committed_balance(), 1_000_0000i128);
        assert_eq!(client.available_balance(), token_balance - 1_000_0000i128);

        let id_b = client.propose_settlement(&signers.get(0).unwrap(), &merchant_b, &2_000_0000i128);
        assert_eq!(client.committed_balance(), 3_000_0000i128);
        assert_eq!(client.available_balance(), token_balance - 3_000_0000i128);

        // Executing settlement A moves real funds out (shrinking the actual
        // token balance) and removes A from the pending/committed total —
        // both effects must net out so available_balance tracks the same
        // number either way.
        client.approve_settlement(&signers.get(1).unwrap(), &id_a);
        client.execute_settlement(&signers.get(0).unwrap(), &id_a);
        assert_eq!(client.committed_balance(), 2_000_0000i128);
        let new_token_balance = token::TokenClient::new(&env, &token_id).balance(&client.address);
        assert_eq!(new_token_balance, token_balance - 1_000_0000i128);
        assert_eq!(client.available_balance(), new_token_balance - 2_000_0000i128);

        let _ = id_b; // id_b stays Pending throughout; only its committed total is asserted.
    }

    #[test]
    fn is_settlement_payable_reflects_funding_and_settlement_state() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, _token) = setup(&env);
        let merchant = Address::generate(&env);

        // Unknown id: false, not a trap.
        assert!(!client.is_settlement_payable(&999u64));

        let id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        // The treasury (funded with 100_000_0000 in setup()) can cover this
        // comfortably on its own.
        assert!(client.is_settlement_payable(&id));

        // Once Executed, it is no longer "payable" in this sense — it has
        // already been paid.
        client.approve_settlement(&signers.get(1).unwrap(), &id);
        client.execute_settlement(&signers.get(0).unwrap(), &id);
        assert!(!client.is_settlement_payable(&id));

        // A settlement that over-commits the treasury relative to the other
        // still-Pending settlement's first claim is reported unpayable.
        let big_id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &90_000_0000i128);
        let other_id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &20_000_0000i128);
        assert!(!client.is_settlement_payable(&big_id));
        assert!(!client.is_settlement_payable(&other_id));
    }

    #[test]
    fn sweep_expired_settlement_cancels_only_after_lifetime_elapses_and_frees_committed_balance() {
        use soroban_sdk::testutils::Ledger;
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, token_id) = setup(&env);
        let merchant = Address::generate(&env);
        let token_balance = token::TokenClient::new(&env, &token_id).balance(&client.address);

        let id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);

        // Not expired yet: rejected one unit before the boundary.
        env.ledger().with_mut(|l| l.timestamp += MAX_PENDING_LIFETIME_SECS - 1);
        let res = client.try_sweep_expired_settlement(&id);
        assert_eq!(res, Err(Ok(TreasuryError::NotExpired)));
        assert_eq!(client.get_settlement(&id).status, SettlementStatus::Pending);
        assert_eq!(client.committed_balance(), 1_000_0000i128);

        // Exactly at the boundary, the sweep succeeds.
        env.ledger().with_mut(|l| l.timestamp += 1);
        client.sweep_expired_settlement(&id);
        assert_eq!(client.get_settlement(&id).status, SettlementStatus::Cancelled);

        // Cancelling frees the committed claim: no real funds ever moved
        // (sweep never calls the token contract), so the whole balance is
        // available again.
        assert_eq!(client.committed_balance(), 0);
        assert_eq!(client.available_balance(), token_balance);
        assert_eq!(token::TokenClient::new(&env, &token_id).balance(&client.address), token_balance);
    }

    #[test]
    fn sweep_expired_settlement_rejects_unknown_and_non_pending() {
        use soroban_sdk::testutils::Ledger;
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, signers, _token) = setup(&env);
        let merchant = Address::generate(&env);

        let res = client.try_sweep_expired_settlement(&999u64);
        assert_eq!(res, Err(Ok(TreasuryError::NotFound)));

        let id = client.propose_settlement(&signers.get(0).unwrap(), &merchant, &1_000_0000i128);
        client.approve_settlement(&signers.get(1).unwrap(), &id);
        client.execute_settlement(&signers.get(0).unwrap(), &id);

        env.ledger().with_mut(|l| l.timestamp += MAX_PENDING_LIFETIME_SECS + 1);
        let res = client.try_sweep_expired_settlement(&id);
        assert_eq!(res, Err(Ok(TreasuryError::NotPending)));
        assert_eq!(client.get_settlement(&id).status, SettlementStatus::Executed);
    }
}

#[cfg(test)]
#[allow(clippy::inconsistent_digit_grouping)]
mod expiry_test {
    // Regression tests for settlement expiry (lifetime in seconds; approve and
    // execute reject expired settlements) plus the multisig invariants
    // re-checked during the 2026-12 audit.
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};

    fn setup(env: &Env) -> (TreasuryContractClient<'_>, Vec<Address>, Address) {
        let admin = Address::generate(env);
        let sac = env.register_stellar_asset_contract_v2(Address::generate(env));
        let token_id = sac.address();
        let signers = vec![env, Address::generate(env), Address::generate(env), Address::generate(env)];
        let id = env.register(TreasuryContract, (admin.clone(), token_id.clone(), signers.clone(), 2u32));
        let c = TreasuryContractClient::new(env, &id);
        token::StellarAssetClient::new(env, &token_id).mint(&id, &100_000_0000i128);
        (c, signers, token_id)
    }

    fn advance(env: &Env, secs: u64) {
        env.ledger().with_mut(|l| l.timestamp += secs);
    }

    #[test]
    fn lifetime_is_24_hours_in_seconds() {
        assert_eq!(MAX_PENDING_LIFETIME_SECS, 86_400);
    }

    #[test]
    fn nobody_can_sweep_a_settlement_after_only_4_8_hours() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        advance(&env, 17_280);
        env.set_auths(&[]);
        assert_eq!(c.try_sweep_expired_settlement(&id), Err(Ok(TreasuryError::NotExpired)));
        assert_eq!(c.get_settlement(&id).status, SettlementStatus::Pending);
    }

    #[test]
    fn sweep_is_permissionless_once_the_lifetime_has_elapsed() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        advance(&env, MAX_PENDING_LIFETIME_SECS);
        env.set_auths(&[]);
        c.sweep_expired_settlement(&id);
        assert_eq!(c.get_settlement(&id).status, SettlementStatus::Cancelled);
    }

    #[test]
    fn expired_settlement_cannot_be_approved_or_executed() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        advance(&env, 365 * 86_400);
        assert_eq!(c.try_approve_settlement(&s.get(1).unwrap(), &id), Err(Ok(TreasuryError::Expired)));
        assert_eq!(c.try_execute_settlement(&s.get(2).unwrap(), &id), Err(Ok(TreasuryError::Expired)));
        assert_eq!(c.get_settlement(&id).status, SettlementStatus::Pending);
        assert!(!c.is_settlement_payable(&id));
        assert_eq!(c.committed_balance(), 0);
    }

    #[test]
    fn fully_approved_settlement_cannot_execute_after_expiry() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        c.approve_settlement(&s.get(1).unwrap(), &id);
        advance(&env, MAX_PENDING_LIFETIME_SECS);
        assert_eq!(c.try_execute_settlement(&s.get(2).unwrap(), &id), Err(Ok(TreasuryError::Expired)));
        assert_eq!(token::TokenClient::new(&env, &token).balance(&m), 0);
    }

    #[test]
    fn approve_and_execute_succeed_one_second_before_expiry() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        advance(&env, MAX_PENDING_LIFETIME_SECS - 1);
        c.approve_settlement(&s.get(1).unwrap(), &id);
        c.execute_settlement(&s.get(2).unwrap(), &id);
        assert_eq!(c.get_settlement(&id).status, SettlementStatus::Executed);
    }

    #[test]
    fn approvals_from_rotated_out_signers_do_not_count() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        // Old signers 0 and 1 approve (2-of-3 met), then the set is rotated
        // to fresh keys with the same threshold.
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        c.approve_settlement(&s.get(1).unwrap(), &id);
        let n = vec![&env, Address::generate(&env), Address::generate(&env)];
        c.rotate_signers(&vec![&env, s.get(0).unwrap(), s.get(1).unwrap()], &n, &2u32);
        // One new signer alone must not be able to execute on stale approvals.
        assert_eq!(c.try_execute_settlement(&n.get(0).unwrap(), &id), Err(Ok(TreasuryError::ThresholdNotMet)));
        c.approve_settlement(&n.get(0).unwrap(), &id);
        assert_eq!(c.try_execute_settlement(&n.get(0).unwrap(), &id), Err(Ok(TreasuryError::ThresholdNotMet)));
        c.approve_settlement(&n.get(1).unwrap(), &id);
        c.execute_settlement(&n.get(0).unwrap(), &id);
        assert_eq!(c.get_settlement(&id).status, SettlementStatus::Executed);
    }

    #[test]
    fn multisig_core_invariants_hold() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        assert_eq!(c.try_execute_settlement(&s.get(0).unwrap(), &id), Err(Ok(TreasuryError::ThresholdNotMet)));
        assert_eq!(c.try_approve_settlement(&s.get(0).unwrap(), &id), Err(Ok(TreasuryError::AlreadyApproved)));
        let outsider = Address::generate(&env);
        assert_eq!(c.try_approve_settlement(&outsider, &id), Err(Ok(TreasuryError::NotSigner)));
        assert_eq!(c.try_execute_settlement(&outsider, &id), Err(Ok(TreasuryError::NotSigner)));
        c.approve_settlement(&s.get(1).unwrap(), &id);
        c.execute_settlement(&s.get(2).unwrap(), &id);
        assert_eq!(c.try_execute_settlement(&s.get(2).unwrap(), &id), Err(Ok(TreasuryError::NotPending)));
    }

    #[test]
    fn execute_requires_real_caller_auth() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, s, _token) = setup(&env);
        let m = Address::generate(&env);
        let id = c.propose_settlement(&s.get(0).unwrap(), &m, &1_000i128);
        c.approve_settlement(&s.get(1).unwrap(), &id);
        env.set_auths(&[]);
        assert!(c.try_execute_settlement(&s.get(0).unwrap(), &id).is_err());
        env.mock_all_auths();
        assert_eq!(c.get_settlement(&id).status, SettlementStatus::Pending);
    }
}

#[cfg(test)]
mod executed_event_test;
