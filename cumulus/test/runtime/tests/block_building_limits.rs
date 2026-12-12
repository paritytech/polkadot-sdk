// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use codec::Encode;
use cumulus_pallet_parachain_system::block_weight::DynamicMaxBlockWeight;
use cumulus_test_runtime::{
	test_pallet, Runtime, RuntimeApi, RuntimeCall, Signature, SignedPayload, TestPalletCall,
	TxExtension, UncheckedExtrinsic, VERSION, WASM_BINARY,
};
use sp_core::H256;
use sp_keyring::Sr25519Keyring::Alice;
use sp_runtime::{generic::Era, MultiAddress, OpaqueExtrinsic};

/// Signs `call` by Alice with nonce `0`.
fn sign(call: RuntimeCall, genesis_hash: H256) -> OpaqueExtrinsic {
	let tx_ext: TxExtension = DynamicMaxBlockWeight::new(
		(
			frame_system::AuthorizeCall::<Runtime>::new(),
			frame_system::CheckNonZeroSender::<Runtime>::new(),
			frame_system::CheckSpecVersion::<Runtime>::new(),
			frame_system::CheckGenesis::<Runtime>::new(),
			frame_system::CheckEra::<Runtime>::from(Era::Immortal),
			frame_system::CheckNonce::<Runtime>::from(0),
			frame_system::CheckWeight::<Runtime>::new(),
			pallet_transaction_payment::ChargeTransactionPayment::<Runtime>::from(0),
			test_pallet::TestTransactionExtension::<Runtime>::default(),
		)
			.into(),
	);

	let payload = SignedPayload::from_raw(
		call.clone(),
		tx_ext.clone(),
		((), (), VERSION.spec_version, genesis_hash, genesis_hash, (), (), (), ()),
	);
	let signature = payload.using_encoded(|payload| Alice.sign(payload));

	let extrinsic = UncheckedExtrinsic::new_signed(
		call,
		MultiAddress::Id(Alice.public().into()),
		Signature::Sr25519(signature),
		tx_ext,
	);
	OpaqueExtrinsic::try_from_encoded_extrinsic(&extrinsic.encode()).expect("Valid extrinsic")
}

#[test]
fn block_building_limits_leave_enough_stack_for_validate_block() {
	sp_tracing::try_init_simple();

	cumulus_test_block_building_limits::assert_stack_margin::<RuntimeApi>(
		WASM_BINARY.expect("You need to build the WASM binaries to run the tests!"),
		sp_genesis_builder::DEV_RUNTIME_PRESET,
		100,
		|depth, genesis_hash| {
			vec![sign(TestPalletCall::recurse_and_access_storage { depth }.into(), genesis_hash)]
		},
	);
}
