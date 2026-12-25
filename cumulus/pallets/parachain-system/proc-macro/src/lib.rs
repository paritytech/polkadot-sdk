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

use proc_macro2::Span;
use proc_macro_crate::{crate_name, FoundCrate};
use syn::{
	parse::{Parse, ParseStream},
	spanned::Spanned,
	token, Error, Ident, Path, Type,
};

mod keywords {
	syn::custom_keyword!(Runtime);
	syn::custom_keyword!(BlockExecutor);
	syn::custom_keyword!(CheckInherents);
	syn::custom_keyword!(ConsumptionRecordSource);
}

struct Input<const WITH_SPEC_MSG: bool> {
	runtime: Path,
	block_executor: Path,
	consumption_record_source: Type,
}

impl<const WITH_SPEC_MSG: bool> Parse for Input<WITH_SPEC_MSG> {
	fn parse(input: ParseStream) -> Result<Self, Error> {
		let mut runtime = None;
		let mut block_executor = None;
		let mut consumption_record_source = None;

		fn parse_inner<KW: Parse + Spanned, T: Parse>(
			input: ParseStream,
			result: &mut Option<T>,
		) -> Result<(), Error> {
			let kw = input.parse::<KW>()?;

			if result.is_none() {
				input.parse::<token::Eq>()?;
				*result = Some(input.parse::<T>()?);
				if input.peek(token::Comma) {
					input.parse::<token::Comma>()?;
				}

				Ok(())
			} else {
				Err(Error::new(kw.span(), "Is only allowed to be passed once"))
			}
		}

		while !input.is_empty() || runtime.is_none() || block_executor.is_none() {
			let lookahead = input.lookahead1();

			if lookahead.peek(keywords::Runtime) {
				parse_inner::<keywords::Runtime, _>(input, &mut runtime)?;
			} else if lookahead.peek(keywords::BlockExecutor) {
				parse_inner::<keywords::BlockExecutor, _>(input, &mut block_executor)?;
			} else if WITH_SPEC_MSG && lookahead.peek(keywords::ConsumptionRecordSource) {
				parse_inner::<keywords::ConsumptionRecordSource, _>(
					input,
					&mut consumption_record_source,
				)?;
			} else if input.peek(keywords::ConsumptionRecordSource) {
				return Err(input.error(
					"`ConsumptionRecordSource` requires `register_validate_block_with_spec_msg!` \
					and the `experimental-spec-msg` feature",
				));
			} else if lookahead.peek(keywords::CheckInherents) {
				return Err(Error::new(input.span(), "`CheckInherents` is not supported anymore!"));
			} else {
				return Err(lookahead.error());
			}
		}

		Ok(Self {
			runtime: runtime.expect("Everything is parsed before; qed"),
			block_executor: block_executor.expect("Everything is parsed before; qed"),
			consumption_record_source: if WITH_SPEC_MSG {
				consumption_record_source
					.ok_or_else(|| input.error("expected `ConsumptionRecordSource`"))?
			} else {
				syn::parse_quote!(())
			},
		})
	}
}

fn crate_() -> Result<Ident, Error> {
	match crate_name("cumulus-pallet-parachain-system") {
		Ok(FoundCrate::Itself) => {
			Ok(syn::Ident::new("cumulus_pallet_parachain_system", Span::call_site()))
		},
		Ok(FoundCrate::Name(name)) => Ok(Ident::new(&name, Span::call_site())),
		Err(e) => Err(Error::new(Span::call_site(), e)),
	}
}

#[proc_macro]
pub fn register_validate_block(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
	register::<false>(input)
}

/// Experimental registration with an explicit speculative-messaging consumption source.
#[cfg(feature = "experimental-spec-msg")]
#[proc_macro]
pub fn register_validate_block_with_spec_msg(
	input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
	register::<true>(input)
}

fn register<const WITH_SPEC_MSG: bool>(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
	let Input { runtime, block_executor, consumption_record_source } =
		match syn::parse::<Input<WITH_SPEC_MSG>>(input) {
			Ok(t) => t,
			Err(e) => return e.into_compile_error().into(),
		};

	let crate_ = match crate_() {
		Ok(c) => c,
		Err(e) => return e.into_compile_error().into(),
	};

	// `std` builds need the registration too: pallets require it in their `Config`.
	let (registration, consumption_record_source) = if WITH_SPEC_MSG {
		(
			quote::quote! {
				impl #crate_::RegisteredConsumptionSource for #runtime {
					type Source = #consumption_record_source;
				}
			},
			quote::quote!(<#runtime as #crate_::RegisteredConsumptionSource>::Source),
		)
	} else {
		(quote::quote!(), quote::quote!(#consumption_record_source))
	};

	let validate_block = if cfg!(not(feature = "std")) {
		quote::quote! {
			#[doc(hidden)]
			mod parachain_validate_block {
				use super::*;

				#[no_mangle]
				#[cfg_attr(
					target_arch = "riscv64",
					#crate_::validate_block::sp_api::__private::polkavm_export(abi = #crate_::validate_block::sp_api::__private::polkavm_abi)
				)]
				unsafe fn validate_block(arguments: *mut u8, arguments_len: usize) -> u64 {
					// We convert the `arguments` into a boxed slice and then into `Bytes`.
					let args = #crate_::validate_block::Box::from_raw(
						#crate_::validate_block::slice::from_raw_parts_mut(
							arguments,
							arguments_len,
						)
					);
					let args = #crate_::validate_block::bytes::Bytes::from(args);

					// Then we decode from these bytes the `MemoryOptimizedValidationParams`.
					let params = #crate_::validate_block::decode_from_bytes::<
						#crate_::validate_block::MemoryOptimizedValidationParams
					>(args).expect("Invalid arguments to `validate_block`.");

					let res = #crate_::validate_block::implementation::validate_block::<
						<#runtime as #crate_::validate_block::GetRuntimeBlockType>::RuntimeBlock,
						#block_executor,
						#runtime,
						#consumption_record_source,
					>(params);

					#crate_::validate_block::polkadot_parachain_primitives::write_result(&res)
				}
			}
		}
	} else {
		quote::quote!()
	};

	quote::quote!(#registration #validate_block).into()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_the_experimental_macro_takes_a_consumption_source() {
		let ordinary = "Runtime = Runtime, BlockExecutor = Executive";
		let consuming = format!("{ordinary}, ConsumptionRecordSource = SpecMessaging");
		assert!(syn::parse_str::<Input<false>>(ordinary).is_ok());
		assert!(syn::parse_str::<Input<false>>(&consuming)
			.is_err_and(|e| e.to_string().contains("register_validate_block_with_spec_msg!")));
		assert!(syn::parse_str::<Input<true>>(ordinary).is_err());
		assert!(syn::parse_str::<Input<true>>(&consuming).is_ok());

		// Only the macro that takes the key suggests it for a misspelled one.
		let misspelled = format!("{ordinary}, ConsumptionSource = SpecMessaging");
		assert!(syn::parse_str::<Input<true>>(&misspelled)
			.is_err_and(|e| e.to_string().contains("`ConsumptionRecordSource`")));
		assert!(syn::parse_str::<Input<false>>(&misspelled)
			.is_err_and(|e| !e.to_string().contains("`ConsumptionRecordSource`")));
	}
}
