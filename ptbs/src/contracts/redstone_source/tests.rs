use std::str::FromStr;

use alloy_primitives::U256;
use iota_sdk_types::{Argument, Command, Input, ObjectId, ProgrammableTransaction};

use super::{RedstoneRound, RedstoneSource};
use crate::contracts::fake_node::{builder, shared};

fn redstone_source() -> RedstoneSource {
    return RedstoneSource {
        package_address: ObjectId::from_str("0xa9").unwrap(),
        clock_object_arg: shared("0x6", 1, false),
    };
}

/// A round of `values`, the signature beside each 65 copies of its byte in `signatures`.
fn round(timestamp_ms: u64, values: &[u64], signatures: &[u8]) -> RedstoneRound {
    return RedstoneRound {
        timestamp_ms,
        values: values.iter().map(|value| U256::from(*value)).collect(),
        signatures: signatures.iter().map(|byte| vec![*byte; 65]).collect(),
    };
}

/// The pure inputs `round` passes: its timestamp, its values and its signatures, in BCS.
fn round_inputs(round: &RedstoneRound) -> [Input; 3] {
    let mut values = vec![round.values.len() as u8];
    for value in &round.values {
        values.extend(value.to_le_bytes::<32>());
    }
    let mut signatures = vec![round.signatures.len() as u8];
    for signature in &round.signatures {
        signatures.push(signature.len() as u8);
        signatures.extend(signature);
    }
    return [
        Input::Pure(round.timestamp_ms.to_le_bytes().to_vec()),
        Input::Pure(values),
        Input::Pure(signatures),
    ];
}

/// `ptb`'s one call, checked to be `module::update_price` on redstone-src over its `arguments`
/// inputs in order.
fn assert_update_price(ptb: &ProgrammableTransaction, module: &str, arguments: u16) {
    let Command::MoveCall(call) = &ptb.commands[0] else {
        panic!("expected a move call, got {:?}", ptb.commands[0]);
    };
    assert_eq!(call.package, ObjectId::from_str("0xa9").unwrap());
    assert_eq!(call.module.as_str(), module);
    assert_eq!(call.function.as_str(), "update_price");
    assert!(call.type_arguments.is_empty());
    assert_eq!(
        call.arguments,
        (0..arguments).map(Argument::Input).collect::<Vec<_>>()
    );
}

// the call is the dex's wire contract (redstone-src at dex v0.46.0):
// `update_price(&mut Source, &SignerSet, &Clock, u64, vector<u256>, vector<vector<u8>>): Price`,
// the source taken mutably through the cache, the signer set and the clock read-only, the values
// and signatures as pure vectors in the same order
#[tokio::test]
async fn update_price_matches_the_contracts_signature() {
    let mut builder = builder();
    let eth = round(
        1_794_568_787_000,
        &[195_378_596_719, 195_377_693_438],
        &[0x1b, 0x1c],
    );

    let price = redstone_source()
        .update_price(&mut builder, "0x5c", "0x5e", eth.clone())
        .await
        .unwrap();
    let ptb = builder.finish();

    let mut inputs = vec![
        shared("0x5c", 7, true),
        shared("0x5e", 7, false),
        shared("0x6", 1, false),
    ];
    inputs.extend(round_inputs(&eth));
    assert_eq!(ptb.inputs, inputs);
    assert_update_price(&ptb, "source", 6);
    assert_eq!(price, Argument::Result(0));
}

// `cross::update_price(&mut CrossSource, &SignerSet, &Clock, u64, vector<u256>,
// vector<vector<u8>>, u64, vector<u256>, vector<vector<u8>>): Price`, the numerator's round
// before the denominator's
#[tokio::test]
async fn update_price_cross_matches_the_contracts_signature() {
    let mut builder = builder();
    let eth = round(
        1_794_568_787_000,
        &[195_378_596_719, 195_377_693_438],
        &[0x1b, 0x1c],
    );
    let usdt = round(1_794_568_786_000, &[100_010_000], &[0x1d]);

    let price = redstone_source()
        .update_price_cross(&mut builder, "0xc5", "0x5e", eth.clone(), usdt.clone())
        .await
        .unwrap();
    let ptb = builder.finish();

    let mut inputs = vec![
        shared("0xc5", 7, true),
        shared("0x5e", 7, false),
        shared("0x6", 1, false),
    ];
    inputs.extend(round_inputs(&eth));
    inputs.extend(round_inputs(&usdt));
    assert_eq!(ptb.inputs, inputs);
    assert_update_price(&ptb, "cross", 9);
    assert_eq!(price, Argument::Result(0));
}
