#![no_std]
// The classic `events().publish` API is retained intentionally: migrating to the
// `#[contractevent]` macro would change the on-chain event ABI that the WASM scanner
// and frontend depend on. `register_contract` is likewise retained in tests.
#![allow(deprecated)]
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, Bytes, Env, Symbol,
};

/// Stealth Meta-Address Registry — maps Stellar accounts to stealth meta-addresses.
/// Equivalent to ERC-6538. scheme_id 1 = secp256k1 with view tags.
#[contract]
pub struct StealthRegistry;

/// Current event schema version — increment when the event topic/data layout changes.
/// Scanners should reject events with an unrecognised version rather than misparse them.
const EVENT_VERSION: u32 = 1;

/// TTL for persistent storage entries, matching the privacy-pool convention (#734).
/// At 5 s/ledger this equals ~120 days (2 073 600 ledgers).
const PERSISTENT_TTL_LEDGERS: u32 = 2_073_600;

#[contracttype]
#[derive(Clone)]
pub struct RegistryEntry {
    pub registrant: Address,
    pub scheme_id: u64,
    pub stealth_meta_address: Bytes,
    pub nonce: u64,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RegistryError {
    InvalidMetaAddress = 1,
    InvalidPrefix = 2,
    SameKeys = 3,
}

fn registry_key(registrant: &Address, scheme_id: u64) -> (Symbol, Address, u64) {
    (
        Symbol::new(registrant.env(), "latest"),
        registrant.clone(),
        scheme_id,
    )
}

fn history_key(registrant: &Address, scheme_id: u64, nonce: u64) -> (Symbol, Address, u64, u64) {
    (
        Symbol::new(registrant.env(), "hist"),
        registrant.clone(),
        scheme_id,
        nonce,
    )
}

fn nonce_key(registrant: &Address) -> (Symbol, Address) {
    (Symbol::new(registrant.env(), "nonce"), registrant.clone())
}

/// Checks the *encoding* of a compressed secp256k1 public key (length +
/// prefix byte) only. It does NOT check that the 32-byte x-coordinate
/// actually decodes to a point on the curve (issue #736) — that requires
/// either a `no_std`-compatible elliptic-curve library or hand-rolled 256-bit
/// modular arithmetic (a modular square root to test y^2 = x^3 + 7), neither
/// of which is included here.
///
/// Trust boundary (documented per #736's acceptance criteria, since on-chain
/// enforcement was deliberately not added): `register_keys` requires
/// `registrant.require_auth()`, so only the registrant's own signed
/// transaction can register a key for their own address. The blessed clients
/// (frontend `registerStealthKeys` in `frontend/src/lib/contracts.ts` and SDK
/// `StealthRegistry.registerKeys` in `sdk/src/contracts/payments.ts`) both
/// validate the key is a genuine on-curve point via
/// `@noble/curves`'s `ProjectivePoint.fromHex` (which throws on any invalid
/// encoding, including an off-curve x-coordinate) *before* submitting the
/// registration transaction, so a garbage key can't reach this contract
/// through the standard flow. A user who signs a registration transaction
/// built by a modified/malicious client is not protected by this check —
/// that residual risk is accepted rather than closed on-chain here, since a
/// correctness bug in untested hand-rolled on-chain curve arithmetic is a
/// worse outcome than the format-only check this function already provides.
fn is_valid_secp256k1_pubkey(bytes: &Bytes) -> bool {
    if bytes.len() != 33 {
        return false;
    }
    let prefix = bytes.get(0).unwrap_or(0);
    prefix == 0x02 || prefix == 0x03
}

/// Extend the TTL of a persistent storage key to prevent archival (#734).
fn bump_persistent_ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(
    env: &Env,
    key: &K,
) {
    env.storage()
        .persistent()
        .extend_ttl(key, PERSISTENT_TTL_LEDGERS, PERSISTENT_TTL_LEDGERS);
}

#[contractimpl]
impl StealthRegistry {
    pub fn register_keys(
        env: Env,
        registrant: Address,
        scheme_id: u64,
        stealth_meta_address: Bytes,
    ) -> Result<(), RegistryError> {
        registrant.require_auth();
        if stealth_meta_address.len() != 66 {
            return Err(RegistryError::InvalidMetaAddress);
        }

        // Validate prefixes for both keys (DHKP: view and spend keys)
        let view_key = stealth_meta_address.slice(0..33);
        let spend_key = stealth_meta_address.slice(33..66);

        if !is_valid_secp256k1_pubkey(&view_key) || !is_valid_secp256k1_pubkey(&spend_key) {
            return Err(RegistryError::InvalidPrefix);
        }

        if view_key == spend_key {
            return Err(RegistryError::SameKeys);
        }

        // Increment nonce and store
        let n_key = nonce_key(&registrant);
        let nonce: u64 = env.storage().persistent().get(&n_key).unwrap_or(0);
        let new_nonce = nonce.saturating_add(1);
        env.storage().persistent().set(&n_key, &new_nonce);
        bump_persistent_ttl(&env, &n_key);

        let entry = RegistryEntry {
            registrant: registrant.clone(),
            scheme_id,
            stealth_meta_address: stealth_meta_address.clone(),
            nonce: new_nonce,
        };

        // Update latest and historical
        let rk = registry_key(&registrant, scheme_id);
        env.storage()
            .persistent()
            .set(&rk, &entry);
        bump_persistent_ttl(&env, &rk);

        let hk = history_key(&registrant, scheme_id, new_nonce);
        env.storage()
            .persistent()
            .set(&hk, &entry);
        bump_persistent_ttl(&env, &hk);

        env.events().publish(
            (Symbol::new(&env, "StealthMetaAddressSet"), EVENT_VERSION),
            (registrant, scheme_id, stealth_meta_address),
        );
        Ok(())
    }

    pub fn increment_nonce(env: Env, registrant: Address) -> u64 {
        registrant.require_auth();
        let key = nonce_key(&registrant);
        let nonce: u64 = env.storage().persistent().get(&key).unwrap_or(0);
        let new_nonce = nonce.saturating_add(1);
        env.storage().persistent().set(&key, &new_nonce);
        bump_persistent_ttl(&env, &key);
        env.events().publish(
            (Symbol::new(&env, "NonceIncremented"), EVENT_VERSION),
            (registrant.clone(), new_nonce),
        );
        new_nonce
    }

    /// Resolve the latest stealth meta-address. Bumps TTL on read to keep
    /// long-lived entries from expiring (#734).
    pub fn resolve(env: Env, registrant: Address, scheme_id: u64) -> Option<Bytes> {
        let key = registry_key(&registrant, scheme_id);
        let result = env
            .storage()
            .persistent()
            .get::<_, RegistryEntry>(&key)
            .map(|e| e.stealth_meta_address);
        if result.is_some() {
            bump_persistent_ttl(&env, &key);
        }
        result
    }

    pub fn resolve_historical(
        env: Env,
        registrant: Address,
        scheme_id: u64,
        nonce: u64,
    ) -> Option<Bytes> {
        env.storage()
            .persistent()
            .get::<_, RegistryEntry>(&history_key(&registrant, scheme_id, nonce))
            .map(|e| e.stealth_meta_address)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events as _},
        Address, Bytes, Env,
    };

    struct Setup {
        env: Env,
        client: StealthRegistryClient<'static>,
        registrant: Address,
    }

    fn setup() -> Setup {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StealthRegistry);
        let client = StealthRegistryClient::new(&env, &contract_id);
        let registrant = Address::generate(&env);
        Setup {
            env,
            client,
            registrant,
        }
    }

    fn valid_meta_address(env: &Env) -> Bytes {
        let mut bytes = Bytes::new(env);
        // Compressed keys with 0x02 prefix
        bytes.push_back(0x02u8);
        for _ in 0..32 {
            bytes.push_back(0x01u8);
        }
        bytes.push_back(0x02u8);
        for _ in 0..32 {
            bytes.push_back(0x02u8);
        }
        bytes
    }

    #[test]
    fn test_register_keys_success() {
        let Setup {
            env,
            client,
            registrant,
        } = setup();
        let meta = valid_meta_address(&env);
        let scheme_id: u64 = 1;

        client.register_keys(&registrant, &scheme_id, &meta);

        let resolved = client.resolve(&registrant, &scheme_id);
        assert_eq!(resolved, Some(meta));
    }

    #[test]
    fn test_register_keys_invalid_prefix() {
        let Setup {
            env,
            client,
            registrant,
        } = setup();
        let scheme_id: u64 = 1;
        let mut bad_meta = Bytes::new(&env);
        for _ in 0..66 {
            bad_meta.push_back(0x04u8);
        } // 0x04 is invalid for compressed keys

        let result = client.try_register_keys(&registrant, &scheme_id, &bad_meta);
        assert!(result.is_err());
    }

    #[test]
    fn test_register_keys_same_keys_fails() {
        let Setup {
            env,
            client,
            registrant,
        } = setup();
        let scheme_id: u64 = 1;
        let mut same_meta = Bytes::new(&env);
        same_meta.push_back(0x02u8);
        for _ in 0..32 {
            same_meta.push_back(0x01u8);
        }
        same_meta.push_back(0x02u8);
        for _ in 0..32 {
            same_meta.push_back(0x01u8);
        }

        let result = client.try_register_keys(&registrant, &scheme_id, &same_meta);
        assert!(result.is_err());
    }

    #[test]
    fn test_register_keys_history() {
        let Setup {
            env,
            client,
            registrant,
        } = setup();
        let scheme_id: u64 = 1;

        let meta1 = valid_meta_address(&env);
        client.register_keys(&registrant, &scheme_id, &meta1);

        let mut meta2 = Bytes::new(&env);
        meta2.push_back(0x03u8);
        for _ in 0..32 {
            meta2.push_back(0x09u8);
        }
        meta2.push_back(0x03u8);
        for _ in 0..32 {
            meta2.push_back(0x08u8);
        }
        client.register_keys(&registrant, &scheme_id, &meta2);

        // Resolve current
        assert_eq!(client.resolve(&registrant, &scheme_id), Some(meta2.clone()));

        // Resolve historical
        assert_eq!(
            client.resolve_historical(&registrant, &scheme_id, &1),
            Some(meta1)
        );
        assert_eq!(
            client.resolve_historical(&registrant, &scheme_id, &2),
            Some(meta2)
        );
    }

    #[test]
    fn test_increment_nonce_manual() {
        let Setup {
            client, registrant, ..
        } = setup();

        let nonce = client.increment_nonce(&registrant);
        assert_eq!(nonce, 1);
    }

    #[test]
    fn test_resolve_not_found() {
        let Setup { client, .. } = setup();
        let stranger = Address::generate(&client.env);

        let result = client.resolve(&stranger, &1u64);
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_different_scheme_ids() {
        let Setup {
            env,
            client,
            registrant,
        } = setup();
        let meta = valid_meta_address(&env);

        client.register_keys(&registrant, &1u64, &meta);

        let not_found = client.resolve(&registrant, &2u64);
        assert_eq!(not_found, None);

        let found = client.resolve(&registrant, &1u64);
        assert_eq!(found, Some(meta));
    }

    #[test]
    fn test_register_emits_event() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StealthRegistry);
        let client = StealthRegistryClient::new(&env, &contract_id);
        let registrant = Address::generate(&env);
        let meta = valid_meta_address(&env);

        client.register_keys(&registrant, &1u64, &meta);

        let events = env.events().all();
        let found = !events.filter_by_contract(&contract_id).events().is_empty();
        assert!(found);
    }

    #[test]
    fn test_increment_nonce_emits_event() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StealthRegistry);
        let client = StealthRegistryClient::new(&env, &contract_id);
        let registrant = Address::generate(&env);

        client.increment_nonce(&registrant);

        let events = env.events().all();
        let found = !events.filter_by_contract(&contract_id).events().is_empty();
        assert!(found);
    }
}
diff --git a/contracts/attestation-engine-v2/src/lib.rs b/contracts/attestation-engine-v2/src/lib.rs
index 084246c..5a67ffe 100644
--- a/contracts/attestation-engine-v2/src/lib.rs
+++ b/contracts/attestation-engine-v2/src/lib.rs
@@ -364,10 +364,14 @@ impl AttestationEngineV2 {
     }
 
     pub fn get_attestation(env: Env, uid: BytesN<32>) -> Result<Attestation, AttestationError> {
-        env.storage()
+        let key = attestation_key(&uid);
+        let attestation = env
+            .storage()
             .persistent()
-            .get(&attestation_key(&uid))
-            .ok_or(AttestationError::AttestationNotFound)
+            .get(&key)
+            .ok_or(AttestationError::AttestationNotFound)?;
+        bump_persistent_ttl(&env, &key);
+        Ok(attestation)
     }
 
     pub fn revoke_attestation(
@@ -834,6 +838,9 @@ mod property_tests {
     }
 }
 
+#[cfg(test)]
+mod ttl_test;
+
 #[cfg(test)]
 mod test {
     use super::*;
diff --git a/contracts/attestation-engine-v2/src/ttl_test.rs b/contracts/attestation-engine-v2/src/ttl_test.rs
new file mode 100644
index 0000000..2a8ba9e
--- /dev/null
+++ b/contracts/attestation-engine-v2/src/ttl_test.rs
@@ -0,0 +1,79 @@
+//! TTL behaviour (#734). Each test lets part of an entry's lifetime pass, then
+//! checks that the next read or write restores the full TTL.
+use super::*;
+use soroban_sdk::testutils::{storage::Persistent as _, Address as _, Ledger as _};
+use soroban_sdk::{Address, Bytes, BytesN, Env, String};
+
+/// New entries live 1,000,000 ledgers unless extended, which keeps the contract
+/// instance alive while the tests advance the ledger.
+fn ttl_env() -> Env {
+    let env = Env::default();
+    env.mock_all_auths();
+    env.ledger().with_mut(|l| {
+        l.sequence_number = 100;
+        l.min_persistent_entry_ttl = 1_000_000;
+        l.max_entry_ttl = 6_312_000;
+    });
+    env
+}
+
+const ELAPSED: u32 = 500_000;
+
+fn advance(env: &Env) {
+    env.ledger().with_mut(|l| l.sequence_number += ELAPSED);
+}
+
+fn ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(env: &Env, id: &Address, key: &K) -> u32 {
+    env.as_contract(id, || env.storage().persistent().get_ttl(key))
+}
+
+#[test]
+fn get_attestation_extends_ttl() {
+    let env = ttl_env();
+    let schemas_id = env.register(schema_registry::SchemaRegistry, ());
+    let schemas = schema_registry::SchemaRegistryClient::new(&env, &schemas_id);
+    let id = env.register(AttestationEngineV2, ());
+    let client = AttestationEngineV2Client::new(&env, &id);
+    let authority = Address::generate(&env);
+    client.initialize(&authority, &authority, &schemas_id, &1);
+
+    let authority_key = BytesN::from_array(&env, &[0x2au8; 32]);
+    let name = String::from_str(&env, "TtlSchema");
+    let fields = parse_field_definitions("string field1").unwrap();
+    let schema_id = schema_registry::derive_schema_id(
+        &env,
+        &authority_key,
+        &name,
+        1,
+        &opaque_schema_core::encode_canonical_field_defs(&fields),
+    );
+    schemas.register_schema(
+        &authority,
+        &authority_key,
+        &schema_id,
+        &name,
+        &String::from_str(&env, "string field1"),
+        &true,
+        &1,
+        &None,
+        &0,
+    );
+    let data =
+        opaque_schema_core::encode_attestation_data_from_strings(&fields, &[("field1", "value")])
+            .unwrap();
+    let uid = client.attest(
+        &authority,
+        &schema_id,
+        &BytesN::from_array(&env, &[7u8; 32]),
+        &Bytes::from_slice(&env, &data),
+        &0,
+        &BytesN::from_array(&env, &[0u8; 32]),
+    );
+    let key = attestation_key(&uid);
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS);
+
+    advance(&env);
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS - ELAPSED);
+    client.get_attestation(&uid);
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS);
+}
diff --git a/contracts/multisig-admin/src/lib.rs b/contracts/multisig-admin/src/lib.rs
index 89290ea..ce4eb6d 100644
--- a/contracts/multisig-admin/src/lib.rs
+++ b/contracts/multisig-admin/src/lib.rs
@@ -182,11 +182,15 @@ fn next_counter(env: &Env) -> u64 {
     counter
 }
 
+/// Extend a proposal and, for Call proposals, its separately stored arguments,
+/// so the two never expire independently.
 fn bump_proposal_ttl(env: &Env, id: &BytesN<32>) {
-    let key = proposal_key(id);
-    env.storage()
-        .persistent()
-        .extend_ttl(&key, PERSISTENT_TTL_LEDGERS, PERSISTENT_TTL_LEDGERS);
+    let storage = env.storage().persistent();
+    for key in [proposal_key(id), args_key(id)] {
+        if storage.has(&key) {
+            storage.extend_ttl(&key, PERSISTENT_TTL_LEDGERS, PERSISTENT_TTL_LEDGERS);
+        }
+    }
 }
 
 fn execute_proposal(env: &Env, proposal: &Proposal) {
@@ -383,15 +387,19 @@ impl MultisigAdmin {
     }
 
     pub fn get_proposal(env: Env, proposal_id: BytesN<32>) -> Result<Proposal, MultisigError> {
-        env.storage()
+        let proposal = env
+            .storage()
             .persistent()
             .get(&proposal_key(&proposal_id))
-            .ok_or(MultisigError::ProposalNotFound)
+            .ok_or(MultisigError::ProposalNotFound)?;
+        bump_proposal_ttl(&env, &proposal_id);
+        Ok(proposal)
     }
 
     /// The arguments a Call proposal will invoke `fn_name` with. Empty
     /// (and meaningless) for a RotateSigners proposal.
     pub fn get_proposal_args(env: Env, proposal_id: BytesN<32>) -> Vec<Val> {
+        bump_proposal_ttl(&env, &proposal_id);
         env.storage()
             .persistent()
             .get(&args_key(&proposal_id))
@@ -401,3 +409,6 @@ impl MultisigAdmin {
 
 #[cfg(test)]
 mod test;
+
+#[cfg(test)]
+mod ttl_test;
diff --git a/contracts/multisig-admin/src/ttl_test.rs b/contracts/multisig-admin/src/ttl_test.rs
new file mode 100644
index 0000000..940e31e
--- /dev/null
+++ b/contracts/multisig-admin/src/ttl_test.rs
@@ -0,0 +1,67 @@
+//! TTL behaviour (#734). Each test lets part of an entry's lifetime pass, then
+//! checks that the next read or write restores the full TTL.
+use super::*;
+use soroban_sdk::testutils::{storage::Persistent as _, Address as _, Ledger as _};
+use soroban_sdk::{Address, BytesN, Env, IntoVal, Symbol, Val, Vec};
+
+/// New entries live 1,000,000 ledgers unless extended, which keeps the contract
+/// instance alive while the tests advance the ledger.
+fn ttl_env() -> Env {
+    let env = Env::default();
+    env.mock_all_auths();
+    env.ledger().with_mut(|l| {
+        l.sequence_number = 100;
+        l.min_persistent_entry_ttl = 1_000_000;
+        l.max_entry_ttl = 6_312_000;
+    });
+    env
+}
+
+const ELAPSED: u32 = 500_000;
+
+fn advance(env: &Env) {
+    env.ledger().with_mut(|l| l.sequence_number += ELAPSED);
+}
+
+fn ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(env: &Env, id: &Address, key: &K) -> u32 {
+    env.as_contract(id, || env.storage().persistent().get_ttl(key))
+}
+
+#[test]
+fn proposal_and_args_are_extended_on_write_and_read() {
+    let env = ttl_env();
+    let id = env.register(MultisigAdmin, ());
+    let client = MultisigAdminClient::new(&env, &id);
+    let a = Address::generate(&env);
+    let b = Address::generate(&env);
+    let c = Address::generate(&env);
+    client.initialize(&Vec::from_array(&env, [a.clone(), b.clone(), c]), &3);
+
+    let args: Vec<Val> = (1u32,).into_val(&env);
+    let proposal: BytesN<32> = client.propose_call(
+        &a,
+        &Address::generate(&env),
+        &Symbol::new(&env, "noop"),
+        &args,
+    );
+    let check = || {
+        assert_eq!(
+            ttl(&env, &id, &proposal_key(&proposal)),
+            PERSISTENT_TTL_LEDGERS
+        );
+        assert_eq!(ttl(&env, &id, &args_key(&proposal)), PERSISTENT_TTL_LEDGERS);
+    };
+    check();
+
+    advance(&env);
+    client.get_proposal(&proposal);
+    check();
+
+    advance(&env);
+    client.get_proposal_args(&proposal);
+    check();
+
+    advance(&env);
+    client.approve(&b, &proposal);
+    check();
+}
diff --git a/contracts/relayer-registry/src/lib.rs b/contracts/relayer-registry/src/lib.rs
index abb56a5..4c32c41 100644
--- a/contracts/relayer-registry/src/lib.rs
+++ b/contracts/relayer-registry/src/lib.rs
@@ -133,10 +133,14 @@ fn require_admin(env: &Env, admin: &Address) -> Result<RegistryConfig, RegistryE
 }
 
 fn read_relayer(env: &Env, operator: &Address) -> Result<RelayerRecord, RegistryError> {
-    env.storage()
+    let key = relayer_key(env, operator);
+    let record = env
+        .storage()
         .persistent()
-        .get(&relayer_key(env, operator))
-        .ok_or(RegistryError::RelayerMissing)
+        .get(&key)
+        .ok_or(RegistryError::RelayerMissing)?;
+    bump_persistent_ttl(env, &key);
+    Ok(record)
 }
 
 fn write_relayer(env: &Env, record: &RelayerRecord) {
@@ -148,10 +152,14 @@ fn write_relayer(env: &Env, record: &RelayerRecord) {
 }
 
 fn read_job(env: &Env, job_id: &BytesN<32>) -> Result<JobRecord, RegistryError> {
-    env.storage()
+    let key = job_key(env, job_id);
+    let job = env
+        .storage()
         .persistent()
-        .get(&job_key(env, job_id))
-        .ok_or(RegistryError::JobMissing)
+        .get(&key)
+        .ok_or(RegistryError::JobMissing)?;
+    bump_persistent_ttl(env, &key);
+    Ok(job)
 }
 
 fn write_job(env: &Env, job_id: &BytesN<32>, job: &JobRecord) {
@@ -750,3 +758,6 @@ mod slashing;
 
 #[cfg(test)]
 mod test;
+
+#[cfg(test)]
+mod ttl_test;
diff --git a/contracts/relayer-registry/src/slashing.rs b/contracts/relayer-registry/src/slashing.rs
index be8ccaf..2d34bd6 100644
--- a/contracts/relayer-registry/src/slashing.rs
+++ b/contracts/relayer-registry/src/slashing.rs
@@ -11,7 +11,7 @@
 //   - Censorship, DelayedInclusion, Frontrunning.  These are governance-only
 //     offenses handled by multisig vote, not on-chain slashing.
 
-use crate::RegistryError;
+use crate::{bump_persistent_ttl, RegistryError};
 use soroban_sdk::{contractimpl, contracttype, symbol_short, Address, Bytes, Env, Symbol};
 
 #[contracttype]
@@ -47,27 +47,33 @@ pub enum DataKey {
 }
 
 pub fn get_slashing_record(env: &Env, relayer: &Address) -> Option<RelayerSlashRecord> {
-    env.storage()
-        .persistent()
-        .get(&DataKey::SlashRecord(relayer.clone()))
+    let key = DataKey::SlashRecord(relayer.clone());
+    let record = env.storage().persistent().get(&key);
+    if record.is_some() {
+        bump_persistent_ttl(env, &key);
+    }
+    record
 }
 
 pub fn set_slashing_record(env: &Env, relayer: &Address, record: &RelayerSlashRecord) {
-    env.storage()
-        .persistent()
-        .set(&DataKey::SlashRecord(relayer.clone()), record);
+    let key = DataKey::SlashRecord(relayer.clone());
+    env.storage().persistent().set(&key, record);
+    bump_persistent_ttl(env, &key);
 }
 
 pub fn store_original_stake(env: &Env, relayer: &Address, stake: u128) {
-    env.storage()
-        .persistent()
-        .set(&DataKey::OriginalStake(relayer.clone()), &stake);
+    let key = DataKey::OriginalStake(relayer.clone());
+    env.storage().persistent().set(&key, &stake);
+    bump_persistent_ttl(env, &key);
 }
 
 pub fn get_original_stake(env: &Env, relayer: &Address) -> Option<u128> {
-    env.storage()
-        .persistent()
-        .get(&DataKey::OriginalStake(relayer.clone()))
+    let key = DataKey::OriginalStake(relayer.clone());
+    let stake = env.storage().persistent().get(&key);
+    if stake.is_some() {
+        bump_persistent_ttl(env, &key);
+    }
+    stake
 }
 
 /// Verify the slashing proof based on offense type.
diff --git a/contracts/relayer-registry/src/ttl_test.rs b/contracts/relayer-registry/src/ttl_test.rs
new file mode 100644
index 0000000..81487ef
--- /dev/null
+++ b/contracts/relayer-registry/src/ttl_test.rs
@@ -0,0 +1,111 @@
+//! TTL behaviour (#734). Each test lets part of an entry's lifetime pass, then
+//! checks that the next read or write restores the full TTL.
+use super::*;
+use crate::slashing::{self, DataKey, SlashableOffense, SlashingProof};
+use soroban_sdk::testutils::{storage::Persistent as _, Address as _, Ledger as _};
+use soroban_sdk::{token, Address, Bytes, BytesN, Env, String};
+
+/// New entries live 1,000,000 ledgers unless extended, which keeps the contract
+/// instance alive while the tests advance the ledger.
+fn ttl_env() -> Env {
+    let env = Env::default();
+    env.mock_all_auths();
+    env.ledger().with_mut(|l| {
+        l.sequence_number = 100;
+        l.min_persistent_entry_ttl = 1_000_000;
+        l.max_entry_ttl = 6_312_000;
+    });
+    env
+}
+
+const ELAPSED: u32 = 500_000;
+
+fn advance(env: &Env) {
+    env.ledger().with_mut(|l| l.sequence_number += ELAPSED);
+}
+
+fn ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(env: &Env, id: &Address, key: &K) -> u32 {
+    env.as_contract(id, || env.storage().persistent().get_ttl(key))
+}
+
+fn registered(env: &Env) -> (Address, RelayerRegistryClient<'static>, Address) {
+    let admin = Address::generate(env);
+    let sac = env
+        .register_stellar_asset_contract_v2(admin.clone())
+        .address();
+    let id = env.register(RelayerRegistry, ());
+    let client = RelayerRegistryClient::new(env, &id);
+    client.initialize(&admin, &sac, &Address::generate(env), &100, &10, &100);
+
+    let operator = Address::generate(env);
+    token::StellarAssetClient::new(env, &sac).mint(&operator, &1_000);
+    client.register(
+        &operator,
+        &BytesN::from_array(env, &[1u8; 32]),
+        &String::from_str(env, "https://relayer.example"),
+        &500,
+    );
+    (id, client, operator)
+}
+
+#[test]
+fn relayer_and_job_reads_extend_ttl() {
+    let env = ttl_env();
+    let (id, client, operator) = registered(&env);
+    // The operator doubles as job creator because it already holds funds.
+    let job_id = BytesN::from_array(&env, &[9u8; 32]);
+    client.create_job(
+        &operator,
+        &job_id,
+        &BytesN::from_array(&env, &[8u8; 32]),
+        &150,
+        &50,
+    );
+
+    advance(&env);
+    client.get_relayer(&operator);
+    client.get_job(&job_id);
+    assert_eq!(
+        ttl(&env, &id, &relayer_key(&env, &operator)),
+        PERSISTENT_TTL_LEDGERS
+    );
+    assert_eq!(
+        ttl(&env, &id, &job_key(&env, &job_id)),
+        PERSISTENT_TTL_LEDGERS
+    );
+}
+
+#[test]
+fn slashing_record_is_extended_on_write_and_read() {
+    let env = ttl_env();
+    let (id, client, operator) = registered(&env);
+    client.report_slash(
+        &SlashingProof {
+            relayer: operator.clone(),
+            offense: SlashableOffense::InvalidSignature,
+            evidence: Bytes::from_array(&env, &[1u8; 96]),
+            timestamp: 0,
+            reporter: Address::generate(&env),
+        },
+        &10,
+    );
+    let key = DataKey::SlashRecord(operator.clone());
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS);
+
+    advance(&env);
+    client.get_slashing_record(&operator);
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS);
+}
+
+#[test]
+fn original_stake_is_extended_on_write_and_read() {
+    let env = ttl_env();
+    let (id, _client, operator) = registered(&env);
+    let key = DataKey::OriginalStake(operator.clone());
+    env.as_contract(&id, || slashing::store_original_stake(&env, &operator, 500));
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS);
+
+    advance(&env);
+    env.as_contract(&id, || slashing::get_original_stake(&env, &operator));
+    assert_eq!(ttl(&env, &id, &key), PERSISTENT_TTL_LEDGERS);
+}
diff --git a/contracts/schema-registry/src/lib.rs b/contracts/schema-registry/src/lib.rs
index 2e689e7..9fe7899 100644
--- a/contracts/schema-registry/src/lib.rs
+++ b/contracts/schema-registry/src/lib.rs
@@ -143,6 +143,21 @@ fn bump_persistent_ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(
         .extend_ttl(key, PERSISTENT_TTL_LEDGERS, PERSISTENT_TTL_LEDGERS);
 }
 
+/// Load a schema, extending the TTL of the schema and its delegate list so
+/// long-lived entries do not expire between writes (#734).
+fn read_schema(env: &Env, schema_id: &BytesN<32>) -> Option<Schema> {
+    let key = schema_key(schema_id);
+    let schema: Option<Schema> = env.storage().persistent().get(&key);
+    if schema.is_some() {
+        bump_persistent_ttl(env, &key);
+        let dkey = delegate_key(schema_id);
+        if env.storage().persistent().has(&dkey) {
+            bump_persistent_ttl(env, &dkey);
+        }
+    }
+    schema
+}
+
 fn is_schema_active(env: &Env, schema: &Schema) -> bool {
     !schema.deprecated
         && (schema.schema_expiry_ledger == 0
@@ -271,8 +286,7 @@ impl SchemaRegistry {
         delegate: Address,
     ) -> Result<(), SchemaError> {
         authority.require_auth();
-        let skey = schema_key(&schema_id);
-        let schema: Schema = env.storage().persistent().get(&skey).expect("schema");
+        let schema = read_schema(&env, &schema_id).expect("schema");
         if schema.authority != authority {
             return Err(SchemaError::Unauthorized);
         }
@@ -305,8 +319,7 @@ impl SchemaRegistry {
         delegate: Address,
     ) -> Result<(), SchemaError> {
         authority.require_auth();
-        let skey = schema_key(&schema_id);
-        let schema: Schema = env.storage().persistent().get(&skey).expect("schema");
+        let schema = read_schema(&env, &schema_id).expect("schema");
         if schema.authority != authority {
             return Err(SchemaError::Unauthorized);
         }
@@ -340,7 +353,7 @@ impl SchemaRegistry {
     ) -> Result<(), SchemaError> {
         authority.require_auth();
         let key = schema_key(&schema_id);
-        let mut schema: Schema = env.storage().persistent().get(&key).expect("schema");
+        let mut schema = read_schema(&env, &schema_id).expect("schema");
         if schema.authority != authority {
             return Err(SchemaError::Unauthorized);
         }
@@ -351,38 +364,23 @@ impl SchemaRegistry {
     }
 
     pub fn is_authorized_issuer(env: Env, schema_id: BytesN<32>, issuer: Address) -> bool {
-        let schema: Schema = env
-            .storage()
-            .persistent()
-            .get(&schema_key(&schema_id))
-            .expect("schema");
+        let schema = read_schema(&env, &schema_id).expect("schema");
         issuer_in_authorized_set(&env, &schema_id, &schema, &issuer)
     }
 
     pub fn can_issue(env: Env, schema_id: BytesN<32>, issuer: Address) -> bool {
-        let schema: Schema = env
-            .storage()
-            .persistent()
-            .get(&schema_key(&schema_id))
-            .expect("schema");
+        let schema = read_schema(&env, &schema_id).expect("schema");
         is_schema_active(&env, &schema)
             && issuer_in_authorized_set(&env, &schema_id, &schema, &issuer)
     }
 
     pub fn is_revocable(env: Env, schema_id: BytesN<32>) -> bool {
-        let schema: Schema = env
-            .storage()
-            .persistent()
-            .get(&schema_key(&schema_id))
-            .expect("schema");
+        let schema = read_schema(&env, &schema_id).expect("schema");
         schema.revocable
     }
 
     pub fn get_schema(env: Env, schema_id: BytesN<32>) -> Schema {
-        env.storage()
-            .persistent()
-            .get(&schema_key(&schema_id))
-            .expect("schema")
+        read_schema(&env, &schema_id).expect("schema")
     }
 }
 
@@ -758,6 +756,9 @@ mod property_tests {
     }
 }
 
+#[cfg(test)]
+mod ttl_test;
+
 #[cfg(test)]
 mod test {
     use super::*;
diff --git a/contracts/schema-registry/src/ttl_test.rs b/contracts/schema-registry/src/ttl_test.rs
new file mode 100644
index 0000000..ca7d40a
--- /dev/null
+++ b/contracts/schema-registry/src/ttl_test.rs
@@ -0,0 +1,84 @@
+//! TTL behaviour (#734). Each test lets part of an entry's lifetime pass, then
+//! checks that the next read or write restores the full TTL.
+use super::*;
+use soroban_sdk::testutils::{storage::Persistent as _, Address as _, Ledger as _};
+use soroban_sdk::{Address, BytesN, Env, String};
+
+/// New entries live 1,000,000 ledgers unless extended, which keeps the contract
+/// instance alive while the tests advance the ledger.
+fn ttl_env() -> Env {
+    let env = Env::default();
+    env.mock_all_auths();
+    env.ledger().with_mut(|l| {
+        l.sequence_number = 100;
+        l.min_persistent_entry_ttl = 1_000_000;
+        l.max_entry_ttl = 6_312_000;
+    });
+    env
+}
+
+const ELAPSED: u32 = 500_000;
+
+fn advance(env: &Env) {
+    env.ledger().with_mut(|l| l.sequence_number += ELAPSED);
+}
+
+fn ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(env: &Env, id: &Address, key: &K) -> u32 {
+    env.as_contract(id, || env.storage().persistent().get_ttl(key))
+}
+
+fn register(env: &Env, client: &SchemaRegistryClient) -> (Address, BytesN<32>) {
+    let authority = Address::generate(env);
+    let authority_key = BytesN::from_array(env, &[0x2au8; 32]);
+    let name = String::from_str(env, "TtlSchema");
+    let defs = String::from_str(env, "string field1");
+    let fields = parse_field_definitions("string field1").unwrap();
+    let schema_id = derive_schema_id(
+        env,
+        &authority_key,
+        &name,
+        1,
+        &encode_canonical_field_defs(&fields),
+    );
+    client.register_schema(
+        &authority,
+        &authority_key,
+        &schema_id,
+        &name,
+        &defs,
+        &true,
+        &1,
+        &None,
+        &0,
+    );
+    (authority, schema_id)
+}
+
+#[test]
+fn every_getter_extends_schema_and_delegate_ttl() {
+    let env = ttl_env();
+    let id = env.register(SchemaRegistry, ());
+    let client = SchemaRegistryClient::new(&env, &id);
+    let (authority, schema_id) = register(&env, &client);
+    let skey = schema_key(&schema_id);
+    let dkey = delegate_key(&schema_id);
+
+    let check = |read: &dyn Fn()| {
+        advance(&env);
+        read();
+        assert_eq!(ttl(&env, &id, &skey), PERSISTENT_TTL_LEDGERS);
+        assert_eq!(ttl(&env, &id, &dkey), PERSISTENT_TTL_LEDGERS);
+    };
+    check(&|| {
+        client.get_schema(&schema_id);
+    });
+    check(&|| {
+        client.is_revocable(&schema_id);
+    });
+    check(&|| {
+        client.can_issue(&schema_id, &authority);
+    });
+    check(&|| {
+        client.is_authorized_issuer(&schema_id, &authority);
+    });
+}
diff --git a/contracts/stealth-registry/src/lib.rs b/contracts/stealth-registry/src/lib.rs
index 881ff04..3c4f1f4 100644
--- a/contracts/stealth-registry/src/lib.rs
+++ b/contracts/stealth-registry/src/lib.rs
@@ -193,13 +193,22 @@ impl StealthRegistry {
         scheme_id: u64,
         nonce: u64,
     ) -> Option<Bytes> {
-        env.storage()
+        let key = history_key(&registrant, scheme_id, nonce);
+        let result = env
+            .storage()
             .persistent()
-            .get::<_, RegistryEntry>(&history_key(&registrant, scheme_id, nonce))
-            .map(|e| e.stealth_meta_address)
+            .get::<_, RegistryEntry>(&key)
+            .map(|e| e.stealth_meta_address);
+        if result.is_some() {
+            bump_persistent_ttl(&env, &key);
+        }
+        result
     }
 }
 
+#[cfg(test)]
+mod ttl_test;
+
 #[cfg(test)]
 mod test {
     use super::*;
diff --git a/contracts/stealth-registry/src/ttl_test.rs b/contracts/stealth-registry/src/ttl_test.rs
new file mode 100644
index 0000000..10b4b36
--- /dev/null
+++ b/contracts/stealth-registry/src/ttl_test.rs
@@ -0,0 +1,51 @@
+//! TTL behaviour (#734). Each test lets part of an entry's lifetime pass, then
+//! checks that the next read or write restores the full TTL.
+use super::*;
+use soroban_sdk::testutils::{storage::Persistent as _, Address as _, Ledger as _};
+use soroban_sdk::{Address, Bytes, Env};
+
+/// New entries live 1,000,000 ledgers unless extended, which keeps the contract
+/// instance alive while the tests advance the ledger.
+fn ttl_env() -> Env {
+    let env = Env::default();
+    env.mock_all_auths();
+    env.ledger().with_mut(|l| {
+        l.sequence_number = 100;
+        l.min_persistent_entry_ttl = 1_000_000;
+        l.max_entry_ttl = 6_312_000;
+    });
+    env
+}
+
+const ELAPSED: u32 = 500_000;
+
+fn advance(env: &Env) {
+    env.ledger().with_mut(|l| l.sequence_number += ELAPSED);
+}
+
+fn ttl<K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(env: &Env, id: &Address, key: &K) -> u32 {
+    env.as_contract(id, || env.storage().persistent().get_ttl(key))
+}
+
+#[test]
+fn resolve_and_resolve_historical_extend_ttl() {
+    let env = ttl_env();
+    let id = env.register(StealthRegistry, ());
+    let client = StealthRegistryClient::new(&env, &id);
+    let user = Address::generate(&env);
+    let mut raw = [1u8; 66];
+    raw[0] = 2;
+    raw[33] = 3;
+    client.register_keys(&user, &1, &Bytes::from_array(&env, &raw));
+
+    let latest = registry_key(&user, 1);
+    let history = history_key(&user, 1, 1);
+    assert_eq!(ttl(&env, &id, &history), PERSISTENT_TTL_LEDGERS);
+
+    advance(&env);
+    assert_eq!(ttl(&env, &id, &history), PERSISTENT_TTL_LEDGERS - ELAPSED);
+    client.resolve(&user, &1);
+    client.resolve_historical(&user, &1, &1);
+    assert_eq!(ttl(&env, &id, &latest), PERSISTENT_TTL_LEDGERS);
+    assert_eq!(ttl(&env, &id, &history), PERSISTENT_TTL_LEDGERS);
+}
