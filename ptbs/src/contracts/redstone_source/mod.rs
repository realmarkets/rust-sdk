use alloy_primitives::U256;
use iota_sdk_types::{Argument, Command, Identifier, Input, ObjectId};

use crate::builder::{IntoArgument, TransactionBuilder};

#[cfg(test)]
mod tests;

/// The redstone-src package's price sources: a `source::Source` per RedStone feed and a
/// `cross::CrossSource` per pair of feeds. Each verifies rounds of RedStone Live signed packages on
/// chain against the package's one shared `SignerSet` and mints a `price_feed::Price`.
#[derive(Clone)]
pub struct RedstoneSource {
    /// the redstone-src package `update_price` is called on
    pub package_address: ObjectId,
    pub clock_object_arg: Input,
}

/// One round of a RedStone feed as a source takes it: each value is the integer its signer
/// signed, at 8 decimals, and each signature its 65 `r ‖ s ‖ v` bytes, in the same order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedstoneRound {
    pub timestamp_ms: u64,
    pub values: Vec<U256>,
    pub signatures: Vec<Vec<u8>>,
}

impl RedstoneSource {
    /// `source::update_price`: verify `round` against `signer_set` and store the values' upper
    /// median when the round is newer than the one `source` holds. Returns the `Price` the source
    /// then holds, which a recipe takes as a leaf. A round that is not newer changes nothing and
    /// does not abort.
    ///
    /// The call aborts with `ETimestampInFuture` (5) when the round is further ahead of the clock
    /// than the source allows, newer or not. A newer round aborts with `ELengthMismatch` (0) when
    /// the counts differ, `ENotEnoughSigners` (1) below the set's threshold, `EZeroValue` (2),
    /// `EUnknownSigner` (3) for a signer outside the set and `EDuplicateSigner` (4); and with
    /// `crypto`'s `ETimestampOutOfRange` (1), `EBadSignatureLength` (2), `EBadRecoveryId` (3) or
    /// `EHighS` (4) for a malformed round.
    pub async fn update_price(
        &self,
        builder: &mut TransactionBuilder,
        source: impl IntoArgument,
        signer_set: impl IntoArgument,
        round: RedstoneRound,
    ) -> anyhow::Result<Argument> {
        return self
            .call(builder, "source", source, signer_set, [round])
            .await;
    }

    /// `cross::update_price`: when the older of `numerator` and `denominator` is newer than the
    /// quotient `source` holds, verify each round against `signer_set` and store the quotient of
    /// their upper medians, stamped at the older round. Returns the `Price` the source then holds.
    /// A pair that is not newer changes nothing and does not abort, whatever the clock.
    ///
    /// A newer pair aborts as `update_price` does, from `source` and `crypto`, for either round.
    pub async fn update_price_cross(
        &self,
        builder: &mut TransactionBuilder,
        source: impl IntoArgument,
        signer_set: impl IntoArgument,
        numerator: RedstoneRound,
        denominator: RedstoneRound,
    ) -> anyhow::Result<Argument> {
        return self
            .call(
                builder,
                "cross",
                source,
                signer_set,
                [numerator, denominator],
            )
            .await;
    }

    /// `module::update_price` on `source`, the signer set and the clock, then each round's
    /// timestamp, values and signatures, in the order of `rounds`.
    async fn call(
        &self,
        builder: &mut TransactionBuilder,
        module: &str,
        source: impl IntoArgument,
        signer_set: impl IntoArgument,
        rounds: impl IntoIterator<Item = RedstoneRound>,
    ) -> anyhow::Result<Argument> {
        let mut arguments = vec![
            builder.obj(source, true).await?,
            builder.obj(signer_set, false).await?,
            builder.obj(self.clock_object_arg.clone(), false).await?,
        ];
        for round in rounds {
            arguments.push(builder.pure(round.timestamp_ms)?);
            arguments.push(builder.pure(round.values)?);
            arguments.push(builder.pure(round.signatures)?);
        }

        let price = builder.command(Command::new_move_call(
            self.package_address,
            Identifier::new(module)?,
            Identifier::new("update_price")?,
            vec![],
            arguments,
        ));

        return Ok(price);
    }
}
