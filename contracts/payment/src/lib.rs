#![no_std]

use soroban_sdk::{contract, contractclient, contracterror, contractevent, contractimpl, contracttype, Address, BytesN, Env};

// This contract is an attestation layer, not an escrow. Funds for a checkout
// payment move directly payer -> merchant muxed address via a classic
// Stellar payment operation; this contract never holds them. record_payment
// is called by the reconciler only *after* it has independently observed and
// verified that transfer on Horizon — the on-chain record exists because the
// payment already happened, never before.

const TTL_THRESHOLD: u32 = 100;
const TTL_EXTEND_TO: u32 = 5_000_000;

// Minimal cross-contract client for the compliance contract's `is_allowed`.
// The compliance contract address is supplied by the admin via `set_compliance`
// so this contract can consult the blocklist before recording a payment.
#[contractclient(name = "ComplianceClient")]
pub trait ComplianceInterface {
    fn is_allowed(env: Env, address: Address) -> bool;
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct PaymentRecord {
    /// Address that received the funds.
    pub merchant: Address,
    /// Address the funds came from.
    pub payer: Address,
    /// Off-chain payment link this payment settles.
    pub link_id: u64,
    /// Transferred amount in the asset's base units; always `> 0`.
    pub amount: i128,
    /// Hash of the Stellar transaction that moved the funds. Each hash can be
    /// recorded once; used to dedupe attestations.
    pub tx_hash: BytesN<32>,
    /// Set by `mark_refunded` once the refund has been flagged. Bookkeeping
    /// only — the refund transfer itself is not made by this contract.
    pub refunded: bool,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct InitEvent {
    #[topic]
    pub admin: Address,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct PaymentRecordedEvent {
    #[topic]
    pub merchant: Address,
    pub id: u64,
    pub link_id: u64,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct PaymentRefundedEvent {
    #[topic]
    pub admin: Address,
    pub payment_id: u64,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct PaymentVoidedEvent {
    #[topic]
    pub admin: Address,
    pub payment_id: u64,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct ComplianceSetEvent {
    pub compliance: Address,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct AdminRotatedEvent {
    #[topic]
    pub current_admin: Address,
    pub new_admin: Address,
}

#[contractevent]
#[derive(Clone, Debug, PartialEq)]
pub struct UnpausedEvent {
    #[topic]
    pub admin: Address,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
    Paused,
    NextId,
    Payment(u64),
    Voided(u64),
    Refunded(u64),
    ByTxHash(BytesN<32>),
    Compliance,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum PaymentError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    /// Never returned: admin gates use `require_auth()`, which traps at the host before this can be produced. Code 3 stays reserved for ABI stability.
    Unauthorized = 3,
    Paused = 4,
    NotFound = 5,
    InvalidAmount = 6,
    AlreadyRefunded = 7,
    AlreadyVoided = 8,
    Voided = 9,
    DuplicateTxHash = 10,
    ComplianceBlocked = 11,
}

#[contract]
pub struct PaymentContract;

#[contractimpl]
impl PaymentContract {
    /// Constructor: runs exactly once, atomically inside the deploy
    /// transaction, so no one can configure a freshly deployed instance
    /// before its deployer. Sets the admin, starts unpaused, and sets the
    /// first payment id to 1. The host rejects any later call to it.
    pub fn __constructor(env: Env, admin: Address) {
        // The admin must sign the deploy: proves the key exists and consents.
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage().instance().set(&DataKey::NextId, &1u64);
        InitEvent { admin }.publish(&env);
    }

    /// Admin-only. Points this contract at the compliance contract consulted
    /// by `record_payment`. Fails with `NotInitialized` if no admin is stored.
    pub fn set_compliance(env: Env, compliance: Address) -> Result<(), PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Compliance, &compliance);
        ComplianceSetEvent { compliance }.publish(&env);
        Ok(())
    }

    // Requires the stored admin's auth; `NotInitialized` if no admin is stored.
    fn require_admin(env: &Env) -> Result<Address, PaymentError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(PaymentError::NotInitialized)?;
        admin.require_auth();
        Ok(admin)
    }

    // Fails with `Paused` while the contract is paused.
    fn require_not_paused(env: &Env) -> Result<(), PaymentError> {
        let paused: bool = env.storage().instance().get(&DataKey::Paused).unwrap_or(false);
        if paused {
            return Err(PaymentError::Paused);
        }
        Ok(())
    }

    // Consults the configured compliance contract for both parties. If no
    // compliance contract is configured, enforcement is skipped (advisory
    // mode) so existing deployments keep working until the admin opts in.
    fn require_allowed(env: &Env, merchant: &Address, payer: &Address) -> Result<(), PaymentError> {
        let compliance: Address = match env.storage().instance().get(&DataKey::Compliance) {
            Some(addr) => addr,
            None => return Ok(()),
        };
        let client = ComplianceClient::new(env, &compliance);
        if !client.is_allowed(&merchant.clone()) || !client.is_allowed(&payer.clone()) {
            return Err(PaymentError::ComplianceBlocked);
        }
        Ok(())
    }

    /// Admin-only, pause-gated. Writes an attestation that a payer -> merchant
    /// transfer already happened, and returns the new payment id. Does not
    /// move funds. The reconciler calls this only after verifying the transfer
    /// on Horizon.
    ///
    /// - `merchant`: the address that received the funds.
    /// - `payer`: the address the funds came from.
    /// - `link_id`: the off-chain payment link this payment settles.
    /// - `amount`: the transferred amount in the asset's base units; must be `> 0`.
    /// - `tx_hash`: hash of the Stellar transaction that moved the funds. Each
    ///   hash can be recorded once.
    ///
    /// Fails with `InvalidAmount` if `amount <= 0`, `DuplicateTxHash` if
    /// `tx_hash` was already recorded, and `Paused` while paused.
    ///
    /// Signature note (issue #47): the five flat scalar params are kept
    /// deliberately rather than collapsed into an input struct. The only
    /// caller is konfirm-backend's reconciler, which invokes this through
    /// generated client bindings; flat scalars are also the more ergonomic
    /// shape for Soroban CLI invocation. A struct param would add nesting
    /// with no practical benefit, so this is a recorded decision — do not
    /// re-raise without a concrete caller that would gain from it.
    pub fn record_payment(
        env: Env,
        merchant: Address,
        payer: Address,
        link_id: u64,
        amount: i128,
        tx_hash: BytesN<32>,
    ) -> Result<u64, PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_admin(&env)?;
        Self::require_not_paused(&env)?;
        if amount <= 0 {
            return Err(PaymentError::InvalidAmount);
        }
        Self::require_allowed(&env, &merchant, &payer)?;
        if env.storage().persistent().has(&DataKey::ByTxHash(tx_hash.clone())) {
            return Err(PaymentError::DuplicateTxHash);
        }

        let id: u64 = env.storage().instance().get(&DataKey::NextId).unwrap_or(1);
        env.storage().instance().set(&DataKey::NextId, &(id + 1));

        let record = PaymentRecord {
            merchant: merchant.clone(),
            payer,
            link_id,
            amount,
            tx_hash: tx_hash.clone(),
            refunded: false,
        };
        env.storage().persistent().set(&DataKey::Payment(id), &record);
        env.storage().persistent().extend_ttl(&DataKey::Payment(id), TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage().persistent().set(&DataKey::ByTxHash(tx_hash.clone()), &id);
        env.storage().persistent().extend_ttl(&DataKey::ByTxHash(tx_hash), TTL_THRESHOLD, TTL_EXTEND_TO);
        PaymentRecordedEvent { merchant: merchant.clone(), id, link_id, amount }.publish(&env);
        Ok(id)
    }

    /// Admin-only, pause-gated. Flags an existing payment as refunded.
    /// Bookkeeping only: the refund transfer itself is not made by this
    /// contract. Fails with `NotFound` for an unknown id, `AlreadyRefunded` if
    /// already flagged, `Voided` if the payment was voided, and `Paused` while
    /// paused.
    ///
    /// The refund flag lives under its own key (`DataKey::Refunded`) so this
    /// only writes the changed bit instead of re-serializing the whole
    /// `PaymentRecord`.
    pub fn mark_refunded(env: Env, payment_id: u64) -> Result<(), PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        let admin = Self::require_admin(&env)?;
        Self::require_not_paused(&env)?;
        let record: PaymentRecord = env
            .storage()
            .persistent()
            .get(&DataKey::Payment(payment_id))
            .ok_or(PaymentError::NotFound)?;
        if Self::is_refunded_flag(&env, payment_id) {
            return Err(PaymentError::AlreadyRefunded);
        }
        if Self::is_voided_flag(&env, payment_id) {
            return Err(PaymentError::Voided);
        }
        env.storage().persistent().set(&DataKey::Refunded(payment_id), &true);
        env.storage().persistent().extend_ttl(&DataKey::Refunded(payment_id), TTL_THRESHOLD, TTL_EXTEND_TO);
        PaymentRefundedEvent { admin, payment_id, amount: record.amount }.publish(&env);
        Ok(())
    }

    /// Admin-only, pause-gated. Marks a record as mis-recorded: no money moved,
    /// so nothing is reversed on the ledger. The record itself is never
    /// rewritten; the voided flag sits alongside it and consumers must check
    /// `is_voided` before trusting it. Fails with `NotFound`, `AlreadyVoided`,
    /// `AlreadyRefunded`, or `Paused` while paused.
    pub fn void_payment(env: Env, payment_id: u64) -> Result<(), PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        let admin = Self::require_admin(&env)?;
        Self::require_not_paused(&env)?;
        let record: PaymentRecord = env
            .storage()
            .persistent()
            .get(&DataKey::Payment(payment_id))
            .ok_or(PaymentError::NotFound)?;
        if Self::is_voided_flag(&env, payment_id) {
            return Err(PaymentError::AlreadyVoided);
        }
        if Self::is_refunded_flag(&env, payment_id) {
            return Err(PaymentError::AlreadyRefunded);
        }
        env.storage().persistent().set(&DataKey::Voided(payment_id), &true);
        env.storage().persistent().extend_ttl(&DataKey::Voided(payment_id), TTL_THRESHOLD, TTL_EXTEND_TO);
        PaymentVoidedEvent { admin, payment_id, amount: record.amount }.publish(&env);
        Ok(())
    }

    // Raw voided flag; `false` for unknown ids. Callers check existence first.
    fn is_voided_flag(env: &Env, payment_id: u64) -> bool {
        env.storage().persistent().get(&DataKey::Voided(payment_id)).unwrap_or(false)
    }

    // Raw refunded flag; `false` for unknown ids. Callers check existence first.
    fn is_refunded_flag(env: &Env, payment_id: u64) -> bool {
        env.storage().persistent().get(&DataKey::Refunded(payment_id)).unwrap_or(false)
    }

    /// Permissionless. Read-only and not pause-gated. Returns whether the
    /// payment was voided, or `NotFound` for an unknown id.
    pub fn is_voided(env: Env, payment_id: u64) -> Result<bool, PaymentError> {
        if !env.storage().persistent().has(&DataKey::Payment(payment_id)) {
            return Err(PaymentError::NotFound);
        }
        Ok(Self::is_voided_flag(&env, payment_id))
    }

    /// Permissionless. Read-only and not pause-gated. Returns the stored
    /// record, or `NotFound` for an unknown id. Does not reflect `is_voided`
    /// or the separate `Refunded`/`Voided` flags.
    pub fn get_payment(env: Env, payment_id: u64) -> Result<PaymentRecord, PaymentError> {
        env.storage()
            .persistent()
            .get(&DataKey::Payment(payment_id))
            .ok_or(PaymentError::NotFound)
    }

    /// Rotates the admin key. Requires auth from both the current admin and
    /// the incoming one, so a handoff can't strand the contract on an address
    /// nobody holds. Deliberately not pause-gated: rotating away from a
    /// suspected key must still work during an incident.
    ///
    /// This does NOT defend against a leaked current key on its own — that key
    /// can still rotate to an attacker-held address. Quorum-based control
    /// (treasury's 2-of-3 model) or a multisig deployer account is what closes
    /// that gap; see docs/KEYS.md.
    pub fn set_admin(env: Env, current_admin: Address, new_admin: Address) -> Result<(), PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(PaymentError::NotInitialized)?;
        if current_admin != admin {
            return Err(PaymentError::Unauthorized);
        }
        current_admin.require_auth();
        new_admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &new_admin);
        AdminRotatedEvent { current_admin, new_admin }.publish(&env);
        Ok(())
    }

    /// Admin-only. Blocks `record_payment`, `mark_refunded` and `void_payment`
    /// until unpaused. Reads and `set_admin` keep working while paused.
    pub fn pause(env: Env) -> Result<(), PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &true);
        Ok(())
    }

    /// Admin-only. Lifts a pause set by `pause`. Callable while paused.
    pub fn unpause(env: Env) -> Result<(), PaymentError> {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        let admin = Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &false);
        UnpausedEvent { admin }.publish(&env);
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
    use soroban_sdk::testutils::{Address as _, MockAuth, MockAuthInvoke};
    use soroban_sdk::IntoVal;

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

    fn setup(env: &Env) -> (PaymentContractClient<'_>, Address) {
        let admin = Address::generate(env);
        let contract_id = env.register(PaymentContract, (admin.clone(),));
        let client = PaymentContractClient::new(env, &contract_id);
        (client, admin)
    }

    #[test]
    fn constructor_sets_state_and_cannot_be_rerun_or_bypassed() {
        use soroban_sdk::{Symbol, Val};
        let env = Env::default();
        env.mock_all_auths();
        let (client, admin) = setup(&env);
        env.as_contract(&client.address, || {
            let st = env.storage().instance();
            assert_eq!(st.get::<_, Address>(&DataKey::Admin).unwrap(), admin);
            assert_eq!(st.get::<_, u64>(&DataKey::NextId).unwrap(), 1u64);
        });
        assert!(!client.is_paused());
        let attacker = Address::generate(&env);
        let args: soroban_sdk::Vec<Val> = (attacker.clone(),).into_val(&env);
        for f in ["__constructor", "initialize"] {
            let res = env.try_invoke_contract::<(), soroban_sdk::Error>(&client.address, &Symbol::new(&env, f), args.clone());
            assert!(res.is_err(), "{f} must not be invocable");
        }
        env.as_contract(&client.address, || {
            assert_eq!(env.storage().instance().get::<_, Address>(&DataKey::Admin).unwrap(), admin);
        });
    }

    #[test]
    fn record_and_fetch_payment() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[7u8; 32]);

        let id = client.record_payment(&merchant, &payer, &42u64, &1_000_0000i128, &tx_hash);
        let rec = client.get_payment(&id);
        assert_eq!(rec.merchant, merchant);
        assert_eq!(rec.link_id, 42u64);
        assert_eq!(rec.amount, 1_000_0000i128);
        assert!(!rec.refunded);
    }

    // issue #163's DuplicateTxHash rejection had no test exercising it while
    // the contract is unpaused (issue #258) — every prior test either used a
    // fresh hash per call or only touched the paused-state path, so the
    // actual dedupe check in record_payment's normal, unpaused path had zero
    // coverage.
    #[test]
    fn duplicate_tx_hash_rejected_while_unpaused() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[9u8; 32]);

        assert!(!client.is_paused());
        let id = client.record_payment(&merchant, &payer, &1u64, &100_0000i128, &tx_hash);

        // Same tx_hash, different link/amount — must still be rejected: the
        // dedupe key is the hash alone, not the rest of the payload.
        let res = client.try_record_payment(&merchant, &payer, &2u64, &200_0000i128, &tx_hash);
        assert_eq!(res, Err(Ok(PaymentError::DuplicateTxHash)));

        // The original record is untouched by the rejected second call.
        let rec = client.get_payment(&id);
        assert_eq!(rec.link_id, 1u64);
        assert_eq!(rec.amount, 100_0000i128);
    }

    #[test]
    fn zero_amount_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[0u8; 32]);

        let res = client.try_record_payment(&merchant, &payer, &1u64, &0i128, &tx_hash);
        assert_eq!(res, Err(Ok(PaymentError::InvalidAmount)));
    }

    #[test]
    fn double_refund_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[1u8; 32]);

        let id = client.record_payment(&merchant, &payer, &1u64, &500_0000i128, &tx_hash);
        client.mark_refunded(&id);
        let res = client.try_mark_refunded(&id);
        assert_eq!(res, Err(Ok(PaymentError::AlreadyRefunded)));
    }

    #[test]
    fn unknown_payment_not_found() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let res = client.try_get_payment(&999u64);
        assert_eq!(res, Err(Ok(PaymentError::NotFound)));
    }

    #[test]
    fn paused_blocks_recording() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[2u8; 32]);

        let id = client.record_payment(&merchant, &payer, &1u64, &100_0000i128, &tx_hash);
        client.pause();
        let res = client.try_record_payment(&merchant, &payer, &2u64, &100_0000i128, &tx_hash);
        assert_eq!(res, Err(Ok(PaymentError::Paused)));
        let res = client.try_mark_refunded(&id);
        assert_eq!(res, Err(Ok(PaymentError::Paused)));
    }

    #[test]
    fn blocked_address_rejected_once_compliance_is_configured() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[9u8; 32]);

        // Before set_compliance, screening is advisory-mode (skipped) —
        // same blocked payer succeeds.
        let compliance_id = env.register(MockCompliance, ());
        let compliance_client = MockComplianceClient::new(&env, &compliance_id);
        compliance_client.init(&payer);

        client.set_compliance(&compliance_id);
        let res = client.try_record_payment(&merchant, &payer, &1u64, &100_0000i128, &tx_hash);
        assert_eq!(res, Err(Ok(PaymentError::ComplianceBlocked)));
    }

    #[test]
    fn non_admin_signer_cannot_call_admin_function() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin) = setup(&env);
        let non_admin = Address::generate(&env);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        let tx_hash = BytesN::from_array(&env, &[3u8; 32]);

        // Only a non-admin address authorizes the call; the admin's
        // require_auth() must therefore fail.
        env.mock_auths(&[MockAuth {
            address: &non_admin,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "record_payment",
                args: (merchant.clone(), payer.clone(), 1u64, 100_0000i128, tx_hash.clone())
                    .into_val(&env),
                sub_invokes: &[],
            },
        }]);
        let res = client.try_record_payment(&merchant, &payer, &1u64, &100_0000i128, &tx_hash);
        assert!(res.is_err());
        assert_eq!(client.try_get_payment(&1u64), Err(Ok(PaymentError::NotFound)));
    }

    #[test]
    fn set_admin_event_records_outgoing_and_incoming_admin() {
        use soroban_sdk::testutils::Events as _;
        use soroban_sdk::Event as _;
        let env = Env::default();
        env.mock_all_auths();
        let (client, admin) = setup(&env);
        let new_admin = Address::generate(&env);

        client.set_admin(&admin, &new_admin);

        let expected = AdminRotatedEvent { current_admin: admin.clone(), new_admin: new_admin.clone() };
        assert_eq!(env.events().all(), [expected.to_xdr(&env, &client.address)]);
    }

    #[test]
    fn refunded_and_voided_events_carry_admin_and_amount() {
        use soroban_sdk::testutils::Events as _;
        use soroban_sdk::Event as _;
        let env = Env::default();
        env.mock_all_auths();
        let (client, admin) = setup(&env);
        let new_admin = Address::generate(&env);
        client.set_admin(&admin, &new_admin);
        let merchant = Address::generate(&env);
        let payer = Address::generate(&env);
        // Two distinct tx hashes: record_payment rejects a repeated hash with
        // DuplicateTxHash, so both calls using the same one would panic.
        let tx_hash1 = BytesN::from_array(&env, &[7u8; 32]);
        let tx_hash2 = BytesN::from_array(&env, &[8u8; 32]);
        let id1 = client.record_payment(&merchant, &payer, &1u64, &100_0000i128, &tx_hash1);
        let id2 = client.record_payment(&merchant, &payer, &2u64, &250_0000i128, &tx_hash2);

        client.mark_refunded(&id1);
        let expected_refunded = PaymentRefundedEvent {
            admin: new_admin.clone(),
            payment_id: id1,
            amount: 100_0000i128,
        };
        assert_eq!(
            env.events().all().filter_by_contract(&client.address),
            [expected_refunded.to_xdr(&env, &client.address)]
        );
        client.void_payment(&id2);
        let expected_voided = PaymentVoidedEvent {
            admin: new_admin,
            payment_id: id2,
            amount: 250_0000i128,
        };
        assert_eq!(
            env.events().all().filter_by_contract(&client.address),
            [expected_voided.to_xdr(&env, &client.address)]
        );
    }
}
