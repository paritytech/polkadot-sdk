// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

use quote::{format_ident, quote};
use syn::{
	bracketed,
	parse::{Parse, ParseStream},
	punctuated::Punctuated,
	Error, Ident, Result, Token, Type, Visibility,
};

mod kw {
	syn::custom_keyword!(skip);
}

/// Input of the weight info provider macros:
/// `pub struct Provider = GeneratedWeights, skip = [method, ...]`, where `skip` is optional.
struct ProviderInput {
	vis: Visibility,
	provider: Ident,
	weights: Type,
	skip: Vec<Ident>,
}

impl Parse for ProviderInput {
	fn parse(input: ParseStream) -> Result<Self> {
		let vis = input.parse()?;
		input.parse::<Token![struct]>()?;
		let provider = input.parse()?;
		input.parse::<Token![=]>()?;
		let weights = input.parse()?;

		let mut skip = Vec::new();
		if !input.is_empty() {
			input.parse::<Token![,]>()?;
		}
		if !input.is_empty() {
			input.parse::<kw::skip>()?;
			input.parse::<Token![=]>()?;
			let content;
			bracketed!(content in input);
			skip = Punctuated::<Ident, Token![,]>::parse_terminated(&content)?
				.into_iter()
				.collect();
			input.parse::<Option<Token![,]>>()?;
		}

		Ok(Self { vis, provider, weights, skip })
	}
}

fn impl_weight_provider(
	input: proc_macro2::TokenStream,
	trait_name: &str,
	methods: &[&str],
) -> Result<proc_macro2::TokenStream> {
	let ProviderInput { vis, provider, weights, skip } = syn::parse2(input)?;

	for method in &skip {
		if !methods.iter().any(|name| method == name) {
			return Err(Error::new(
				method.span(),
				format!("`{method}` is not a method of `{trait_name}`"),
			));
		}
	}

	let trait_ident = format_ident!("{}", trait_name);
	let methods = methods.iter().map(|name| {
		let method = format_ident!("{}", name);
		let weight = if skip.contains(&method) {
			quote!(frame_support::weights::Weight::MAX)
		} else {
			quote!(<#weights>::#method())
		};
		quote! {
			fn #method() -> frame_support::weights::Weight {
				#weight
			}
		}
	});

	// The trait is implemented for a new type and not for `weights` itself. Otherwise a method
	// missing from `weights` would resolve to the trait method being defined, and recurse forever
	// instead of failing to compile.
	Ok(quote! {
		#vis struct #provider;

		impl ::pallet_xcm_benchmarks::xcm_weights::#trait_ident for #provider {
			#(#methods)*
		}
	})
}

pub fn impl_generic_provider(input: proc_macro2::TokenStream) -> Result<proc_macro2::TokenStream> {
	impl_weight_provider(
		input,
		"XcmGenericWeightInfo",
		&[
			"query_response",
			"transact",
			"clear_origin",
			"descend_origin",
			"report_error",
			"report_holding",
			"buy_execution",
			"pay_fees",
			"refund_surplus",
			"set_error_handler",
			"set_appendix",
			"clear_error",
			"asset_claimer",
			"claim_asset",
			"trap",
			"subscribe_version",
			"unsubscribe_version",
			"burn_asset",
			"expect_asset",
			"expect_origin",
			"expect_error",
			"expect_transact_status",
			"query_pallet",
			"expect_pallet",
			"report_transact_status",
			"clear_transact_status",
			"universal_origin",
			"set_fees_mode",
			"set_topic",
			"clear_topic",
			"alias_origin",
			"unpaid_execution",
			"execute_with_origin",
			"exchange_asset",
		],
	)
}

pub fn impl_fungible_provider(input: proc_macro2::TokenStream) -> Result<proc_macro2::TokenStream> {
	impl_weight_provider(
		input,
		"XcmFungibleWeightInfo",
		&[
			"withdraw_asset",
			"reserve_asset_deposited",
			"receive_teleported_asset",
			"transfer_asset",
			"transfer_reserve_asset",
			"deposit_asset",
			"deposit_reserve_asset",
			"initiate_reserve_withdraw",
			"initiate_teleport",
			"initiate_transfer",
		],
	)
}
