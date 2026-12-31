# konfirm-contracts

The Soroban smart contracts behind **Konfirm**: Stellar payment links that a merchant can trust. The customer pays from a Stellar wallet straight to the merchant's address, and Konfirm checks the payment on-chain before it says "paid". For freelancers, online sellers and small businesses that want to accept XLM, USDC or EURC without a processor holding their money. **Testnet beta only.**

- **Live app:** https://konfirm-web-beta-production.up.railway.app
- **Live API health:** https://konfirm-api-beta-production.up.railway.app/health
- **Code:** this repo (contracts) · [konfirm-backend](https://github.com/Konfirm-xyz/konfirm-backend) (API and reconciler) · [konfirm-frontend](https://github.com/Konfirm-xyz/konfirm-frontend) (web app). Use each repo's default `launch/*` branch; `main` is older.

## Verify on testnet

| Contract | ID | Deploy transaction (2026-12-29 UTC) | Wasm sha256 (first 16) |
|---|---|---|---|
| compliance | [`CCQ4KURL…SLFP`](https://stellar.expert/explorer/testnet/contract/CCQ4KURLTOKFCM3H4AGN4LGMLJIFZL2I3RDAUGSGSD77PFINK73NSLFP) | [`62c43670…`](https://horizon-testnet.stellar.org/transactions/62c43670bdb9b6d9a11576a5080d1ba0b8f37933ead73e9ab3c0276a23603918) | `b2c31da1c9b76e81` |
| payment | [`CAA7HGJF…5EIC`](https://stellar.expert/explorer/testnet/contract/CAA7HGJFHABOFUT5ECIEFOGCEPVRT4URUZ37EPLUCRGV3V3GIOB35EIC) | [`5f537ef2…`](https://horizon-testnet.stellar.org/transactions/5f537ef25b67c2fb10208e714d4ad6d7c0330ab290c930041a5184ac930aae34) | `f93d7c04372fb09f` |
| treasury | [`CCWZXMQD…W3SJ`](https://stellar.expert/explorer/testnet/contract/CCWZXMQD7VDZGAHMMI2MGH4FK2VT6Q2LKBFYPGPEWNVSIOEEFVJYW3SJ) | [`92e2fb71…`](https://horizon-testnet.stellar.org/transactions/92e2fb71fadf1f08d19b3f42bba2b7bc3d5ff0f28d250081b51a3c5bda55587e) | `7f953ece8701464e` |
| channel | [`CCXCONRN…7PBO`](https://stellar.expert/explorer/testnet/contract/CCXCONRNVOVFBWFK6CVCGWZ2WNRFTUU4EFDET5TOQGHWYLPQZGI57PBO) | [`f302631c…`](https://horizon-testnet.stellar.org/transactions/f302631cac560a881e4262a55cd76e82685cc6936bc8f8e51fccbabbeba7f278) | `64806c31f28e76ca` |

Full IDs are under [Deployed addresses](#deployed-addresses-testnet). To check that the deployed code is this source (with stellar CLI 27.1.0 the four hashes matched on 2026-12-31):

```bash
stellar contract build
shasum -a 256 target/wasm32v1-none/release/konfirm_*.wasm
stellar contract fetch --id <CONTRACT_ID> --network testnet --out-file onchain.wasm
shasum -a 256 onchain.wasm
```

To read a payment attestation that the backend wrote on-chain (read-only, nothing is signed; `--source-account` is any funded testnet public key):

```bash
stellar contract invoke --network testnet --send=no \
  --id CAA7HGJFHABOFUT5ECIEFOGCEPVRT4URUZ37EPLUCRGV3V3GIOB35EIC \
  --source-account GBVCY2O3LIGMHGJKPNDHK7TYD4TOVSLVVVX4BL5RYVSJ5A6KLK25C2EE \
  -- get_payment --payment_id 1
```

`--payment_id 1` returns `tx_hash` [`eb036f89…`](https://horizon-testnet.stellar.org/transactions/eb036f893f10d413b1970570e5dc835a0aa33a587e87f0927cbfef2f0a4d1460): a 1.25 XLM payment made through the live web app on 2026-12-31 (ledger 6544654). The returned `tx_hash` is the classic Stellar payment it attests. `amount` is the backend's USD-converted net value in stroops, not the amount of the asset paid.

## Honest status

- **Testnet only.** Not audited by a third party.
- The hosted backend calls `compliance` (screening) and `payment` (attestation after the payment is confirmed). Payments themselves are classic Stellar payments and do not move through these contracts. `treasury` and `channel` are deployed but not part of checkout.
- `compliance` cannot block a classic Stellar payment, and `channel` does not check it (see [`compliance`](#compliance)).
- **Security notice:** earlier history of this repo contained a malicious VS Code auto-run task, removed from `main` in PR #274. See [advisory GHSA-fw77-9ghv-fmhx](https://github.com/Konfirm-xyz/konfirm-contracts/security/advisories/GHSA-fw77-9ghv-fmhx). The default branch does not contain the files. Do not check out old commits and open them in a VS Code-based editor.

Design notes: [docs/architecture.md](docs/architecture.md). Redeploying: [RUNBOOK.md](RUNBOOK.md).

## Branch protection

`main` is protected in the GitHub settings (checked 2026-12-31). The `launch/*` default branch is not.

## Contracts

| Contract | Purpose |
|---|---|
| `compliance` | Default-allow address screening with an explicit deny/allow list, pausable |
| `payment` | Attestation layer — records that a payment happened and its refund state; not an escrow |
| `treasury` | 2-of-3 multisig settlement: propose → approve → execute |
| `channel` | Escrow-backed payment channels with checkpointing, a configurable challenge period, and unilateral close |

Every contract follows the same shape: a `__constructor` that runs once, atomically, at deploy time and a `pause`/`unpause` pair. Most mutations check the pause flag before touching state, but pause-gating is not uniform — `channel` deliberately exempts its checkpoint, hold/release, and close lifecycle from pause (see the `channel` section below).

### Upgradeability

All four contracts are **immutable by design**: none exposes `update_current_contract_wasm` or any other upgrade mechanism, even though the pinned `soroban-sdk` supports it. This is a deliberate trust-minimization choice — no admin key, multisig, or timelock can swap the code under a deployed instance. The operational consequence is that a bug found after deployment cannot be patched in place; it can only be fixed by shipping a whole new contract instance and migrating every open channel and pending settlement to it. The redeploy and migration mechanics are covered in #57.

### `compliance`

| Function | Signature |
|---|---|
| `__constructor` (deploy-time) | `(admin: Address)` |
| `is_allowed` | `(addr: Address) -> bool` |
| `block_address` / `allow_address` / `clear_address` | `(addr: Address)` |
| `set_admin` | `(current_admin: Address, new_admin: Address)` — both must authorize; not pause-gated |
| `pause` / `unpause` | `()` |

Default-allow: an address is permitted unless explicitly blocked. `clear_address` restores the default rather than leaving an explicit "allowed" entry.

**Where it is enforced.** `payment` (`record_payment`) and `treasury` check `is_allowed` on-chain once an admin has pointed them at this contract with `set_compliance`; without that call they skip the check. Both deployed instances below had `set_compliance` called. `channel` never calls `compliance`. `konfirm-backend` also screens off-chain before attesting. A payment from a customer to a merchant is a classic Stellar transaction, so no contract can block it.

### `payment`

| Function | Signature |
|---|---|
| `__constructor` (deploy-time) | `(admin: Address)` |
| `record_payment` | see `lib.rs` — writes a payment record |
| `void_payment` / `is_voided` | `(payment_id: u64)` — void a record, and check it |
| `mark_refunded` | `(payment_id: u64)` — rejects a second refund on the same ID |
| `get_payment` | `(payment_id: u64) -> PaymentRecord` |
| `set_admin` | `(current_admin: Address, new_admin: Address)` — both must authorize; not pause-gated |
| `pause` / `unpause` | `()` |

### `treasury`

| Function | Signature |
|---|---|
| `__constructor` (deploy-time) | `(admin, token, signers: Vec<Address>, threshold: u32)` |
| `propose_settlement` | creates a pending settlement |
| `approve_settlement` | `(signer: Address, settlement_id: u64)` — rejects non-signers and double-approval |
| `execute_settlement` | `(caller: Address, settlement_id: u64)` — caller must be a signer; only once threshold is met; rejects double-execution |
| `get_settlement` | `(settlement_id: u64) -> Settlement` |
| `pause` / `unpause` | `()` — gated by the signer threshold, not a single admin key |

Deployed with a 2-of-3 threshold (see [Deployed addresses](#deployed-addresses-testnet)).

**Pause is signer-threshold-gated.** Unlike `compliance`, `payment`, and `channel` — whose `pause`/`unpause` are single-admin-key operations — `treasury`'s `pause`/`unpause` require the same signer threshold used for settlements. A single admin key cannot unilaterally freeze the treasury; pausing requires the same N-of-M signer approval as a settlement. This closes the single-key pause-DoS surface on the treasury contract.

### `channel`

| Function | Signature |
|---|---|
| `__constructor` (deploy-time) | `(admin: Address, challenge_period_secs: u64)` — challenge period is a deployment-time parameter, not hardcoded |
| `open_channel` | opens an escrow-backed channel |
| `top_up` | `(payer: Address, channel_id: u64, amount: i128)` |
| `checkpoint` | signed state update; rejects stale nonces |
| `initiate_close` / `finalize_close` | unilateral close, respecting the challenge period; refunds the remainder once it elapses |
| `hold_channel` / `release_hold` | freezes/unfreezes checkpointing without closing |
| `get_channel_info` | `(channel_id: u64) -> Channel` |
| `set_admin` | `(current_admin: Address, new_admin: Address)` — both must authorize; not pause-gated |
| `pause` / `unpause` | `()` |

**Pause scope.** Pause exists to stop new exposure, not to freeze funds someone can already prove is owed to them. Only `open_channel` and `top_up` check the pause flag. `checkpoint`, `hold_channel`, `release_hold`, `initiate_close`, and `finalize_close` are deliberately not pause-gated — pausing must never block a withdrawal or close that a party can already prove is owed. This matches the module doc in `contracts/channel/src/lib.rs`.

Signed checkpoint messages are domain-separated with `DOMAIN_TAG = b"KONFIRM_CHAN_V1"` (15 bytes) prefixed onto the signing payload. The full payload is `DOMAIN_TAG || contract_address (56-byte strkey) || channel_id (u64 BE) || nonce (u64 BE) || cumulative_amount (i128 BE)` (see `claim_payload` in `contracts/channel/src/lib.rs`). Binding `env.current_contract_address()` into the payload means a signature is only ever valid for the exact deployed instance it was signed against — it cannot be replayed against a different deployment of the same contract source.

The deployed instance uses `challenge_period_secs = 86400` (24 hours). Shorter/longer periods for lower/higher-value channels are a deployment decision, not a contract feature. The contract enforces one constraint only: the value must be greater than zero. The constructor rejects `0` with `InvalidChallengePeriod`, aborting the deploy. A zero period would let `finalize_close` succeed in the same ledger as `initiate_close`, which leaves the payee no window to checkpoint a higher claim.

**Intentionally unused by the current pilot:** `top_up`, `hold_channel`, and `release_hold` are not called by `konfirm-backend` or `konfirm-frontend` today — the pilot's happy path only needs `open_channel`/`checkpoint`/`initiate_close`/`finalize_close`/`get_channel_info`. They stay in the deployed contract as the on-chain surface for features that will need them: `top_up` when a channel must accept additional deposit capacity beyond its opening balance, and `hold_channel`/`release_hold` when dispute or hold semantics (freezing checkpointing without closing) land in the backend. Wire them up at that point rather than removing them now.

## Deployed addresses (Testnet)

Deployed 2026-12-29 UTC from commit `d6f32d4`.

| Contract | Address |
|---|---|
| Compliance | `CCQ4KURLTOKFCM3H4AGN4LGMLJIFZL2I3RDAUGSGSD77PFINK73NSLFP` |
| Payment | `CAA7HGJFHABOFUT5ECIEFOGCEPVRT4URUZ37EPLUCRGV3V3GIOB35EIC` |
| Treasury | `CCWZXMQD7VDZGAHMMI2MGH4FK2VT6Q2LKBFYPGPEWNVSIOEEFVJYW3SJ` |
| Channel | `CCXCONRNVOVFBWFK6CVCGWZ2WNRFTUU4EFDET5TOQGHWYLPQZGI57PBO` |

Admin of `compliance`, `treasury` and `channel` (deployer): `GBVCY2O3LIGMHGJKPNDHK7TYD4TOVSLVVVX4BL5RYVSJ5A6KLK25C2EE`. Admin of `payment` (facilitator): `GBJNBTCDBOJZJUG6ZTXKSWBC3ZZOVADDLJ5NLXIYOM4XTBXV2EP6ZI4T`.

Treasury signers (2-of-3 threshold): `GCEQQ45GVJNOSJ6MNKM6Y4FMMFEX4RA7FDOI3J4SYFHSSLWRN7I5SU2E`, `GDSEKZYPGA4PHVMAXEZH2XHFS3TMC6ERI5PX2AQDD2SPDRIEUCAP5NSO`, `GA2CGFDI34ICN7JD2I3CEULX25KAJWI5BVEUEBV5CCLOL4FYV526CMMO`

The treasury was deployed with the testnet USDC SAC (`CBIELTK6YBZJU5UP2WWQEUCYKLPU6AUNZ2BQ4WWFEIE3USCIHMXQDAMA`).

Superseded instances, still on testnet and still the built-in defaults in `konfirm-backend` when no contract IDs are set: compliance `CCDMRUZ2JSP7LKGKE7MGOTLKM26IMX6OYJBD7XQHZPKFZMXKOZ32OZ7A`, payment `CDUDDS5OZKJSB7UO7MYU6MMSUQ4YN5Z3UKFV6GSLDM2HYTMCH7LKRZRH`, treasury `CDPSQANQMGKE4XRVRZHE57HBWKRJ6KKWAUJ6TBVMZYJ47GZTIOO2KLT4`, channel `CCFIIEFAAYNKDABKKI2N5Z7MZDMQY7Q5BD6BMIZDE5SNKW6JCLC63GOC`.

## Tech stack

- Rust, `soroban-sdk 27.0.5`
- `#![no_std]` contracts — no heap allocation, no std library
- 64 unit tests across the four contracts using `soroban-sdk`'s `testutils`

## Prerequisites

- Rust via `rustup`: `rust-toolchain.toml` selects the `stable` channel and installs the `wasm32v1-none` target (**not** `wasm32-unknown-unknown`, which `soroban-sdk 27` rejects on current Rust). If you manage toolchains manually:

  ```bash
  rustup target add wasm32v1-none
  ```
- [Stellar CLI](https://developers.stellar.org/docs/tools/developer-tools/cli/stellar-cli) (`stellar` on `$PATH`) for building and deploying

## Build & test

```bash
cargo test --all --features testutils
```

CI runs the command above (64 tests passed on 2026-12-31).

```bash
stellar contract build
```

Current `stellar-cli` (27.x) bakes in the `wasm32v1-none` target for `contract build` and rejects a `--target` flag, so no target argument is needed.

Deploy and configure in **one transaction**. Each contract sets itself up in a Soroban `__constructor` that the host runs atomically as part of the deploy, so there is no window between deploy and setup in which someone else could configure the instance (there is no `initialize` entry point any more). Constructor arguments go after `--` on `stellar contract deploy`. The `channel` example:

```bash
stellar contract deploy \
  --wasm target/wasm32v1-none/release/konfirm_channel.wasm \
  --source deployer --network testnet \
  -- --admin <admin_address> --challenge_period_secs 86400
# -> prints the contract id, <CONTRACT_ID>
```

Constructor arguments per contract: `compliance` and `payment` take `--admin`; `treasury` takes `--admin --token --signers --threshold`; `channel` takes `--admin --challenge_period_secs`. Invalid arguments (`threshold` of 0 or above the signer count, a duplicate signer, a zero challenge period) abort the deploy, so no misconfigured instance is ever created. The constructor cannot be called again after deploy.

**The admin must sign the deploy.** Each constructor calls `admin.require_auth()`, so a typo'd or unowned admin address makes the deploy fail instead of creating an instance nobody can pause. In practice: deploy with `--source` set to the admin account (`--admin` = the source account's address). A different admin's auth inside the constructor is non-root authorization, which recording-mode simulation rejects (verified in the soroban test host; not tried against RPC). For `compliance`, `payment` and `channel`, hand off to another admin afterwards with `set_admin`; `treasury` has no `set_admin`, so its admin is the deploying account for life.

### `treasury` deploy

`treasury::__constructor(env, admin: Address, token: Address, signers: Vec<Address>, threshold: u32)` takes a `Vec<Address>` for `signers`. The Stellar CLI parses that as a **JSON array of quoted addresses** — a bare space-separated list will not work:

```bash
stellar contract deploy \
  --wasm target/wasm32v1-none/release/konfirm_treasury.wasm \
  --source deployer --network testnet \
  -- \
  --admin <admin_address> \
  --token <token_address> \
  --signers '["G...signer1","G...signer2","G...signer3"]' \
  --threshold 2
# -> prints the contract id, <CONTRACT_ID>
```

Note the single quotes wrapping the JSON array (so the shell passes it through verbatim) and the double quotes around each `G...` address inside it. `--threshold` must be `<=` the number of signers; the deployed instance uses 3 signers with `--threshold 2`. `--token` is the SAC (Stellar Asset Contract) address of the settlement asset (testnet USDC above).

After every deploy, follow [RUNBOOK.md](RUNBOOK.md) §4: read back the stored config and compare it with intent before recording the contract id anywhere.

Settlements expire 24 hours (`MAX_PENDING_LIFETIME_SECS`, ledger time) after they are proposed: an expired settlement can no longer be approved or executed (`Expired`), and anyone may cancel it with `sweep_expired_settlement`. Re-propose instead.

## Repo layout

```
contracts/
  compliance/   allow/deny-list screening
  payment/      payment attestation + refund tracking
  treasury/     multisig settlement
  channel/      escrow-backed payment channels
artifacts/      local deployment output (gitignored — contains only public addresses, kept local to avoid churn on every redeploy).
                NOT authoritative: it is never regenerated automatically and can go stale. The Deployed addresses table above is the source of truth;
                scripts/check_pub_fn_auth.py fails if any tracked file disagrees with it.
scripts/        repo checks (pub fn auth, deployed-address consistency)
```
