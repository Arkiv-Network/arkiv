//! The `--chain` value parser producing an [`ArkivChainSpec`].

use crate::ArkivChainSpec;
use reth_cli::chainspec::ChainSpecParser;
use serde::Deserialize;
use std::sync::Arc;

/// `--chain` values an Arkiv node accepts by name. Anything else is read as a
/// genesis file path or inline genesis JSON, as with reth.
///
/// Only `dev` is named: Arkiv's no-EVM executor cannot follow the public
/// Ethereum networks, so offering their names would only produce a node that
/// rejects every block. `dev` is also the default when nothing is given.
pub const SUPPORTED_CHAINS: &[&str] = &["dev"];

/// The `dev` chain: reth's dev chain (chain ID 1337, every fork from block 0,
/// its funded dev accounts) with GolemDB's settings.
const DEV_GENESIS: &str = include_str!("../../../genesis/dev.json");

/// Clap value parser for `--chain`: `dev` from `genesis/dev.json`, anything
/// else through reth's genesis reader, wrapped in [`ArkivChainSpec`] so the
/// minimum-base-fee rule applies to every chain the node can be pointed at.
///
/// Its block 0 is reth's, built from `alloc`. The node reads `--chain` with a
/// parser on top of this one that sets block 0's `stateRoot` to GolemDB's
/// genesis root (`bin/arkiv-reth/src/genesis.rs`), so that one gives the
/// node's genesis hash.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ArkivChainSpecParser;

impl ChainSpecParser for ArkivChainSpecParser {
    type ChainSpec = ArkivChainSpec;

    const SUPPORTED_CHAINS: &'static [&'static str] = SUPPORTED_CHAINS;

    fn parse(s: &str) -> eyre::Result<Arc<ArkivChainSpec>> {
        let raw = if s == "dev" {
            DEV_GENESIS.to_owned()
        } else {
            match std::fs::read_to_string(s) {
                Ok(raw) => raw,
                Err(_) if s.contains('{') => s.to_owned(),
                Err(error) => return Err(error.into()),
            }
        };
        // Alloy's extra_fields would silently collapse duplicate weight names.
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "config")]
            _config: Config,
        }
        #[derive(Deserialize)]
        struct Config {
            #[serde(rename = "arkiv")]
            _arkiv: Option<crate::ArkivConfig>,
        }
        serde_json::from_str::<Envelope>(&raw)?;
        let genesis = serde_json::from_str(&raw)?;
        Ok(Arc::new(ArkivChainSpec::from_genesis(genesis)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip1559::INITIAL_BASE_FEE;
    use reth_ethereum::chainspec::EthChainSpec;

    const GENESIS: &str = r#"{
        "config": {"chainId": 7738577, "londonBlock": 0, "terminalTotalDifficulty": 0,
                   "shanghaiTime": 0, "cancunTime": 0, "pragueTime": 0},
        "gasLimit": "0x3938700", "difficulty": "0x0", "baseFeePerGas": "0xa", "alloc": {}
    }"#;

    #[test]
    fn named_chains_parse() {
        for &chain in SUPPORTED_CHAINS {
            let spec = ArkivChainSpecParser::parse(chain).expect("named chain parses");
            assert_eq!(spec.min_base_fee(), INITIAL_BASE_FEE);
        }
    }

    /// As this parser reads it, `dev` is reth's dev chain, block 0 included,
    /// with GolemDB's settings.
    #[test]
    fn the_dev_chain_is_reths_with_golemdb_settings() {
        use reth_ethereum::chainspec::{DEV, ForkCondition, Hardfork, Hardforks};
        let spec = ArkivChainSpecParser::parse("dev").unwrap();
        assert_eq!(spec.chain(), DEV.chain());
        assert_eq!(spec.genesis_hash(), DEV.genesis_hash());
        assert_eq!(
            spec.final_paris_total_difficulty(),
            DEV.final_paris_total_difficulty()
        );
        // The same forks, each active at genesis or not as on reth's.
        let active = |forks: Vec<(&dyn Hardfork, ForkCondition)>| {
            forks
                .into_iter()
                .map(|(fork, condition)| {
                    (fork.name(), condition.active_at_timestamp_or_number(0, 0))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            active(spec.forks_iter().collect()),
            active(DEV.forks_iter().collect())
        );
        assert!(spec.golemdb().is_some());
    }

    #[test]
    fn genesis_json_parses_with_its_base_fee_as_the_floor() {
        let spec = ArkivChainSpecParser::parse(GENESIS).expect("inline genesis parses");
        assert_eq!(spec.min_base_fee(), 10);
        assert_eq!(spec.chain().id(), 7738577);
    }

    #[test]
    fn a_short_legacy_extra_data_value_keeps_the_ordinary_profile() {
        let mut genesis: serde_json::Value = serde_json::from_str(GENESIS).unwrap();
        genesis["extraData"] = serde_json::json!("0x41455a01");
        let spec = ArkivChainSpecParser::parse(&genesis.to_string()).unwrap();
        assert!(spec.eez().is_none());
    }

    #[test]
    fn eez_activation_is_bound_to_the_genesis_hash() {
        use alloy_primitives::Address;
        use core::num::NonZeroU64;

        let ordinary = ArkivChainSpecParser::parse("dev").unwrap();
        assert!(ordinary.eez().is_none());
        let profile = crate::EezProfile {
            proposer: Address::repeat_byte(0x21),
            source_chain_id: NonZeroU64::new(10200).unwrap(),
        };
        let mut genesis: serde_json::Value = serde_json::from_str(DEV_GENESIS).unwrap();
        genesis["config"]["arkiv"]["eez"] = serde_json::json!({
            "proposer": profile.proposer,
            "sourceChainId": profile.source_chain_id,
        });
        assert!(ArkivChainSpecParser::parse(&genesis.to_string()).is_err());
        genesis["extraData"] = serde_json::json!(profile.genesis_commitment());
        let enabled = ArkivChainSpecParser::parse(&genesis.to_string()).unwrap();
        assert_eq!(enabled.eez().unwrap().proposer, profile.proposer);
        assert_ne!(enabled.genesis_hash(), ordinary.genesis_hash());
        let mut missing_profile = genesis.clone();
        missing_profile["config"]["arkiv"]
            .as_object_mut()
            .unwrap()
            .remove("eez");
        assert!(ArkivChainSpecParser::parse(&missing_profile.to_string()).is_err());
        genesis["config"]["arkiv"]["eez"]["proposer"] =
            serde_json::json!(Address::repeat_byte(0x22));
        assert!(ArkivChainSpecParser::parse(&genesis.to_string()).is_err());
    }

    #[test]
    fn genesis_file_parses_like_inline_json() {
        let path = std::env::temp_dir().join(format!(
            "arkiv-chainspec-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, GENESIS).unwrap();
        let from_file = ArkivChainSpecParser::parse(path.to_str().unwrap()).expect("file parses");
        let _ = std::fs::remove_file(&path);
        let inline = ArkivChainSpecParser::parse(GENESIS).unwrap();
        assert_eq!(from_file.genesis_hash(), inline.genesis_hash());
    }

    #[test]
    fn duplicate_weights_are_rejected_in_files_and_inline_json() {
        let duplicate = DEV_GENESIS.replace(
            "\"host.arkiv.capacity_rate\": 14,",
            "\"host.arkiv.capacity_rate\": 14, \"host.arkiv.capacity_rate\": 99,",
        );
        let path = std::env::temp_dir().join(format!(
            "arkiv-duplicate-weight-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, &duplicate).unwrap();
        for input in [duplicate.as_str(), path.to_str().unwrap()] {
            let error = ArkivChainSpecParser::parse(input).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("duplicate weight host.arkiv.capacity_rate"),
                "{error}"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_bad_section_fails_the_parse() {
        let mut genesis: serde_json::Value = serde_json::from_str(GENESIS).unwrap();
        genesis["config"]["arkiv"] = serde_json::json!({ "golemdb": { "hash_fn": "keccak-256" } });
        let error = ArkivChainSpecParser::parse(&genesis.to_string()).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `hash_fn`"),
            "{error}"
        );
    }
}
