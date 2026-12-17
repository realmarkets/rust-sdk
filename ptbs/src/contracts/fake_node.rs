//! The node the contract tests resolve objects through, so a test reads the inputs a call
//! produces without a fullnode.

use std::{str::FromStr, time::Duration};

use futures_util::future::BoxFuture;
use iota_sdk_types::{Input, ObjectId, SharedObjectReference};

use crate::{
    ObjectArgCache, ObjectArgSource, TransactionBuilder, TransientCache, utils::RetryHook,
};

/// What the node answers for any object: shared since version 7, read-only until a call takes
/// it mutably.
pub(crate) struct SharedSince7;

impl ObjectArgSource for SharedSince7 {
    fn object_arg_within<'a>(
        &'a self,
        object_id: ObjectId,
        _: Duration,
        _: Option<&'a RetryHook>,
    ) -> BoxFuture<'a, anyhow::Result<Input>> {
        return Box::pin(async move {
            return Ok(Input::Shared(SharedObjectReference {
                object_id,
                initial_shared_version: 7.into(),
                mutable: false,
            }));
        });
    }
}

/// A builder resolving objects through `SharedSince7`.
pub(crate) fn builder() -> TransactionBuilder {
    return TransactionBuilder::new(TransientCache::with_cache(ObjectArgCache::new(
        SharedSince7,
    )));
}

/// The shared-object input of `id`.
pub(crate) fn shared(id: &str, initial_shared_version: u64, mutable: bool) -> Input {
    return Input::Shared(SharedObjectReference {
        object_id: ObjectId::from_str(id).unwrap(),
        initial_shared_version: initial_shared_version.into(),
        mutable,
    });
}
