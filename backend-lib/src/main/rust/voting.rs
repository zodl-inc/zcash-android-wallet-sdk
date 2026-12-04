//! JNI bindings for the zcash_voting crate.

use anyhow::anyhow;
use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JIntArray, JObject, JObjectArray, JString, JValue},
    sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jint, jlong, jobject, jobjectArray, jsize},
};
use orchard::keys::Scope;
use secrecy::{ExposeSecret, SecretVec};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicI64, Ordering},
    },
};
use zcash_client_backend::keys::{UnifiedFullViewingKey, UnifiedSpendingKey};
use zcash_protocol::consensus::Network;
use zcash_voting as voting;

use voting::storage::{RoundPhase, RoundState, RoundSummary, VotingDb};
use voting::tree_sync::VoteTreeSync;
use voting::types::{DelegationPirPrecomputeResult, NoteInfo, WitnessData};

use crate::utils::{catch_unwind, exception::unwrap_exc_or, java_string_to_rust, rust_vec_to_java};

mod db;
mod delegation;
mod delegation_driver;
mod helpers;
mod notes;
mod round_session;
mod rounds;
mod route;
mod share_tracking;
mod share_tracking_driver;
mod tree;
mod util;
mod wallet_access;
