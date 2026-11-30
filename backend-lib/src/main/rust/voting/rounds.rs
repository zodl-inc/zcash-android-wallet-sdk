use super::db::*;
use super::helpers::*;
use super::*;

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_getRoundStateNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
    round_id: JString<'local>,
) -> jobject {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let _access_lock = db.access_lock()?;
        let round_id = java_string_to_rust(env, &round_id)?;
        if !db
            .has_round(&round_id)
            .map_err(|e| anyhow!("has_round: {}", e))?
        {
            Ok(JObject::null().into_raw())
        } else {
            let state = db
                .get_round_state(&round_id)
                .map_err(|e| anyhow!("get_round_state: {}", e))?;
            make_jni_round_state(env, state)
        }
    });
    unwrap_exc_or(&mut env, res, JObject::null().into_raw())
}

/// Clears unsigned/unproved delegation setup fields for one round (preserving submitted bundles
/// and bundles with persisted Keystone signatures) so an interrupted or corrupted per-bundle setup
/// can be safely rebuilt from scratch. Wraps `zcash_voting::precompute::reset_voting_session_state`
/// — the crate's sanctioned recovery path (also drops the process-local vote-tree cache for this
/// round). Callers should treat this as the response to a `refusing to overwrite pczt_sighash`
/// (or similar) error from `buildGovernancePcztNative`/`buildGovernancePcztFromSeedNative`, not a
/// routine call.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_resetVotingSessionStateNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
    round_id: JString<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let _access_lock = db.access_lock()?;
        let round_id = java_string_to_rust(env, &round_id)?;
        voting::precompute::reset_voting_session_state(&db, &round_id)
            .map_err(|e| anyhow!("reset_voting_session_state: {}", e))?;
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_listRoundsNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
) -> jobjectArray {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let _access_lock = db.access_lock()?;
        let rounds = db
            .list_rounds()
            .map_err(|e| anyhow!("list_rounds: {}", e))?;
        make_jni_round_summaries(env, rounds)
    });
    unwrap_exc_or(&mut env, res, std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_getBundleCountNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
    round_id: JString<'local>,
) -> jint {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let _access_lock = db.access_lock()?;
        let count = db
            .get_bundle_count(&java_string_to_rust(env, &round_id)?)
            .map_err(|e| anyhow!("get_bundle_count: {}", e))?;
        u32_to_jint(count, "bundle_count")
    });
    unwrap_exc_or(&mut env, res, -1)
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_clearRoundNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
    round_id: JString<'local>,
) {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let _access_lock = db.access_lock()?;
        db.clear_round(&java_string_to_rust(env, &round_id)?)
            .map_err(|e| anyhow!("clear_round: {}", e))?;
        Ok(())
    });
    unwrap_exc_or(&mut env, res, ())
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_deleteSkippedBundlesNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    db_handle: jlong,
    round_id: JString<'local>,
    keep_count: jint,
) -> jlong {
    let res = catch_unwind(&mut env, |env| {
        let db = db_from_handle(db_handle)?;
        let _access_lock = db.access_lock()?;
        let deleted_rows = db
            .delete_skipped_bundles(
                &java_string_to_rust(env, &round_id)?,
                jint_to_u32(keep_count, "keep_count")?,
            )
            .map_err(|e| anyhow!("delete_skipped_bundles: {}", e))?;
        u64_to_jlong(deleted_rows, "deleted_rows")
    });
    unwrap_exc_or(&mut env, res, -1)
}

/// Recomputes a vote round id the way the vote chain derives it: Poseidon
/// (P128Pow5T3, ConstantLength<8>) over `created_at_height`, the snapshot blockhash and the
/// proposals hash (each split into two little-endian 128-bit limbs), `vote_end_time`,
/// `nullifier_imt_root` and `nc_root`.
///
/// Returns the 32-byte canonical field element. Throws a RuntimeException and returns null
/// when `nullifier_imt_root` or `nc_root` is not a canonical Pallas field element, or a
/// length is wrong.
#[unsafe(no_mangle)]
pub extern "C" fn Java_cash_z_ecc_android_sdk_internal_jni_VotingRustBackend_deriveRoundIdNative<
    'local,
>(
    mut env: JNIEnv<'local>,
    _: JClass<'local>,
    created_at_height: jlong,
    snapshot_blockhash: JByteArray<'local>,
    proposals_hash: JByteArray<'local>,
    vote_end_time: jlong,
    nullifier_imt_root: JByteArray<'local>,
    nc_root: JByteArray<'local>,
) -> jbyteArray {
    let res = catch_unwind(&mut env, |env| {
        let round_id = derive_round_id(
            jlong_to_u64(created_at_height, "created_at_height")?,
            java_fixed_bytes::<32>(env, &snapshot_blockhash, "snapshotBlockhash")?,
            java_fixed_bytes::<32>(env, &proposals_hash, "proposalsHash")?,
            jlong_to_u64(vote_end_time, "vote_end_time")?,
            java_fixed_bytes::<32>(env, &nullifier_imt_root, "nullifierImtRoot")?,
            java_fixed_bytes::<32>(env, &nc_root, "ncRoot")?,
        )?;
        Ok(env.byte_array_from_slice(&round_id)?.into_raw())
    });
    unwrap_exc_or(&mut env, res, std::ptr::null_mut())
}

fn derive_round_id(
    created_at_height: u64,
    snapshot_blockhash: [u8; 32],
    proposals_hash: [u8; 32],
    vote_end_time: u64,
    nullifier_imt_root: [u8; 32],
    nc_root: [u8; 32],
) -> anyhow::Result<[u8; 32]> {
    use ff::PrimeField;
    use halo2_poseidon::{ConstantLength, Hash, P128Pow5T3};
    use pasta_curves::pallas::Base;

    let limbs = |bytes: &[u8; 32]| -> (Base, Base) {
        let lo = u128::from_le_bytes(bytes[..16].try_into().expect("16 bytes"));
        let hi = u128::from_le_bytes(bytes[16..].try_into().expect("16 bytes"));
        (Base::from_u128(lo), Base::from_u128(hi))
    };
    let field = |bytes: [u8; 32], name: &str| -> anyhow::Result<Base> {
        Option::from(Base::from_repr(bytes))
            .ok_or_else(|| anyhow!("{name} is not a canonical Pallas field element"))
    };

    let (bh_lo, bh_hi) = limbs(&snapshot_blockhash);
    let (ph_lo, ph_hi) = limbs(&proposals_hash);
    let inputs = [
        Base::from(created_at_height),
        bh_lo,
        bh_hi,
        ph_lo,
        ph_hi,
        Base::from(vote_end_time),
        field(nullifier_imt_root, "nullifier_imt_root")?,
        field(nc_root, "nc_root")?,
    ];

    let hash = Hash::<_, P128Pow5T3, ConstantLength<8>, 3, 2>::init().hash(inputs);
    Ok(hash.to_repr())
}

#[cfg(test)]
mod derive_round_id_tests {
    use super::derive_round_id;

    fn hex32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    // A real round from the prod vote chain ("NU7 Scope"); the expected id is its `vote_round_id`.
    const BLOCKHASH: &str = "000000000079f151b017b515d0084713d19bd596a76ecfd75f82fd32bf43d968";
    const PROPOSALS_HASH: &str = "7699c729a197ead27b327c569a5fa7a4b98132a67081b3cb6b9baea3a5ef2d02";
    const NF_ROOT: &str = "362eaf14c595d4df74932bbcc184b5cd5d1896592668c2dba7dcd7bac685da09";
    const NC_ROOT: &str = "060a13d76e798c460b1a51497e621f61a9e482bae1def3ca06eecb0d85a5d41d";
    const ROUND_ID: &str = "16eef7ebc77e0e04fb1c7329abfcc390f4a0c002964671ebb360914a3e5a3f11";

    fn derive(height: u64, proposals_hash: &str) -> anyhow::Result<[u8; 32]> {
        derive_round_id(
            height,
            hex32(BLOCKHASH),
            hex32(proposals_hash),
            1_789_412_400,
            hex32(NF_ROOT),
            hex32(NC_ROOT),
        )
    }

    #[test]
    fn matches_the_on_chain_round_id() {
        assert_eq!(derive(5_717_157, PROPOSALS_HASH).unwrap(), hex32(ROUND_ID));
    }

    #[test]
    fn changing_any_input_changes_the_id() {
        let other_hash = "7699c729a197ead27b327c569a5fa7a4b98132a67081b3cb6b9baea3a5ef2d03";
        assert_ne!(derive(5_717_157, other_hash).unwrap(), hex32(ROUND_ID));
        assert_ne!(derive(5_717_158, PROPOSALS_HASH).unwrap(), hex32(ROUND_ID));
    }

    #[test]
    fn rejects_a_non_canonical_field_element() {
        let result = derive_round_id(
            5_717_157,
            hex32(BLOCKHASH),
            hex32(PROPOSALS_HASH),
            1_789_412_400,
            [0xff; 32],
            hex32(NC_ROOT),
        );
        assert!(result.is_err());
    }
}
