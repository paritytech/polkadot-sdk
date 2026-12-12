// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Speculative messaging end to end: two penpal chains open a channel and deliver an XCM with no
//! HRMP channel between them.
//!
//! Each chain both sends and receives: the sender reads the receiver's `Ack` register. No node is
//! told any peer: each collator follows the paras its receiver fetches from, finds their nodes on
//! the relay chain DHT (RFC-0008) and joins each para's own DHT as a client. Discovery itself is
//! tested in [`discovery`].
//!
//! The tests are grouped by category: [`delivery`], [`lifecycle`], [`recovery`], [`relay_faults`],
//! [`latency`], [`discovery`] and [`asset_hub`]. They share the network in [`network`], the step
//! driver in [`steps`], and the helpers in [`channels`], [`calls`], [`reads`] and [`checks`].

use crate::utils::initialize_network;
use anyhow::anyhow;
use codec::{Decode, DecodeAll, Encode};
use cumulus_pallet_spec_messaging::{InChannelState, InboundStatus, OutChannelState};
use cumulus_primitives_core::{
	AggregateMessageOrigin, CumulusDigestItem, ParaId, CUMULUS_CONSENSUS_ID,
};
use cumulus_primitives_spec_messaging::{
	streams_root::streams_root, ConsumptionRecord, InboundQueueId, MmrFrontier, StreamId,
	SPMS_ENGINE_ID,
};
use cumulus_primitives_spec_messaging_protocol::{InChannelId, OutChannelId, RegisterStatus};
use cumulus_zombienet_sdk_helpers::{assert_para_throughput, assign_cores, open_hrmp_channel};
use polkadot_primitives::{
	node_features::FeatureIndex, CandidateDescriptorVersion, CandidateHash, CandidateReceiptV2,
	CoreIndex, HeadData,
};
use std::{
	collections::{BTreeMap, BTreeSet},
	future::Future,
	time::Duration,
};
use zombienet_configuration::shared::node::{Buildable, NodeConfigBuilder};
use zombienet_orchestrator::network::node::LogLineCountOptions;
use zombienet_sdk::{
	subxt::{
		self,
		backend::StreamOfResults,
		blocks::Block,
		config::{polkadot::PolkadotExtrinsicParamsBuilder, substrate::DigestItem},
		dynamic::{tx, Value},
		ext::scale_value::{At, Primitive, ValueDef},
		tx::TxStatus,
		utils::H256,
		OnlineClient, PolkadotConfig,
	},
	subxt_signer::sr25519::dev,
	AddCollatorOptions, LocalFileSystem, Network, NetworkConfigBuilder,
};

mod calls;
mod channels;
mod checks;
mod network;
mod reads;
mod steps;

use calls::*;
use channels::*;
use checks::*;
use network::*;
use reads::*;
use steps::*;

mod asset_hub;
mod delivery;
mod discovery;
mod latency;
mod lifecycle;
mod recovery;
mod relay_faults;
