pub mod common;

use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};

const MAX_FILE_SIZE: u64 = 50000;
const MODEL_CASES: u32 = 256;
const MAX_MODEL_OPS: usize = 100;
const MAX_MODEL_PAYLOAD: usize = 256;
const MODEL_RNG_SEED: u64 = 0xce17_a120_2609_0201;

#[derive(Clone, Debug)]
enum Op {
    Get { index: u64 },
    Append { data: Vec<u8> },
    Clear {
        len_divisor_for_start: u8,
        len_divisor_for_length: u8,
    },
}

fn index_strategy() -> impl Strategy<Value = u64> {
    0..MAX_FILE_SIZE
}

fn divisor_strategy() -> impl Strategy<Value = u8> {
    1_u8..17_u8
}

fn data_strategy() -> impl Strategy<Value = Vec<u8>> {
    // Payload size is orthogonal to this state-machine model. Keep randomized
    // values small so all 256 transition sequences are a practical test gate;
    // block-size and encryption-padding boundaries have dedicated regressions.
    prop::collection::vec(0x20_u8..0x7f_u8, 0..=MAX_MODEL_PAYLOAD)
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        index_strategy().prop_map(|index| Op::Get { index }),
        data_strategy().prop_map(|data| Op::Append { data }),
        (divisor_strategy(), divisor_strategy()).prop_map(
            |(len_divisor_for_start, len_divisor_for_length)| Op::Clear {
                len_divisor_for_start,
                len_divisor_for_length,
            },
        ),
    ]
}

fn ops_strategy() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op_strategy(), 0..=MAX_MODEL_OPS)
}

proptest! {
  #![proptest_config(ProptestConfig {
    cases: MODEL_CASES,
    failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("regressions"))),
    max_shrink_time: 30_000,
    max_shrink_iters: 2_048,
    rng_seed: RngSeed::Fixed(MODEL_RNG_SEED),
    ..Default::default()
  })]

  #[test]
  #[cfg(feature = "async-std")]
  fn implementation_matches_model(ops in ops_strategy()) {
    assert!(async_std::task::block_on(assert_implementation_matches_model(ops)));
  }

  #[test]
  #[cfg(feature = "tokio")]
  fn implementation_matches_model(ops in ops_strategy()) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    assert!(rt.block_on(async {
      assert_implementation_matches_model(ops).await
    }));
  }
}

async fn assert_implementation_matches_model(ops: Vec<Op>) -> bool {
    use hypercore::{HypercoreBuilder, Storage};

    let storage = Storage::new_memory()
        .await
        .expect("Memory storage creation should be successful");
    let mut hypercore = HypercoreBuilder::new(storage)
        .build()
        .await
        .expect("Hypercore creation should be successful");

    let mut model: Vec<Option<Vec<u8>>> = vec![];

    for op in ops {
        match op {
            Op::Append { data } => {
                hypercore
                    .append(&data)
                    .await
                    .expect("Append should be successful");
                model.push(Some(data));
            }
            Op::Get { index } => {
                let data = hypercore
                    .get(index)
                    .await
                    .expect("Get should be successful");
                if index >= hypercore.info().length {
                    assert_eq!(data, None);
                } else {
                    assert_eq!(data, model[index as usize].clone());
                }
            }
            Op::Clear {
                len_divisor_for_start,
                len_divisor_for_length,
            } => {
                let start = {
                    let result = model.len() as u64 / len_divisor_for_start as u64;
                    if result == model.len() as u64 {
                        if !model.is_empty() { result - 1 } else { 0 }
                    } else {
                        result
                    }
                };
                let length = model.len() as u64 / len_divisor_for_length as u64;
                let end = start + length;
                let model_end = if end < model.len() as u64 {
                    end
                } else {
                    model.len() as u64
                };
                hypercore
                    .clear(start, end)
                    .await
                    .expect("Clear should be successful");
                model[start as usize..model_end as usize].fill(None);
            }
        }
    }
    true
}
