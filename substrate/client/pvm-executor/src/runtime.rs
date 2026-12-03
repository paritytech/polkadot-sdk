// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! A compiled and linked JAM runtime blob.

use polkavm::{CallError, Caller, Reg};
use sc_executor_common::error::{Error, WasmError};
use sp_jam_runtime_interface::{HostFunction, MAX_ARGS};

/// The input of a call: the user data of an instance, served by `ext_input_read`.
type Input = Vec<u8>;

/// A compiled runtime blob with all its imports resolved.
pub(crate) struct Runtime {
	instance_pre: polkavm::InstancePre<Input, String>,
}

impl Runtime {
	/// Compile `blob` with `engine` and link it against `host_functions`.
	pub(crate) fn new(
		engine: &polkavm::Engine,
		blob: polkavm::ProgramBlob,
		host_functions: Vec<&'static dyn HostFunction>,
	) -> Result<Self, WasmError> {
		let module = polkavm::Module::from_blob(engine, &Default::default(), blob)
			.map_err(|e| WasmError::Other(format!("failed to compile the PolkaVM blob: {e}")))?;

		let mut linker = polkavm::Linker::<Input, String>::new();
		link(&mut linker, host_functions).map_err(|e| WasmError::Instantiation(e.to_string()))?;

		let instance_pre = linker
			.instantiate_pre(&module)
			.map_err(|e| WasmError::Instantiation(e.to_string()))?;

		Ok(Self { instance_pre })
	}

	/// Call the export `method` with `data` as input.
	pub(crate) fn call(&self, method: &str, data: &[u8]) -> Result<Vec<u8>, Error> {
		let failed = |err: &dyn std::fmt::Display| -> Error {
			format!("call into the runtime method '{method}' failed: {err}").into()
		};

		let mut instance = self.instance_pre.instantiate().map_err(|e| failed(&e))?;

		match instance.call_typed(&mut data.to_vec(), method, ()) {
			Ok(()) => {},
			Err(CallError::Trap) => return Err(failed(&"trap")),
			Err(CallError::Error(err)) => return Err(failed(&err)),
			Err(CallError::User(err)) => return Err(failed(&err)),
			Err(CallError::NotEnoughGas) => unreachable!("gas metering is never enabled"),
			Err(CallError::Step) => unreachable!("stepping is never enabled"),
		}

		let result = instance.reg(Reg::A0);
		let (result_ptr, result_len) =
			((result & u64::from(u32::MAX)) as u32, (result >> 32) as u32);
		instance
			.read_memory(result_ptr, result_len)
			.map_err(|e| failed(&format!("failed to read the return payload: {e}")))
	}
}

/// Define `host_functions`, `ext_input_read` and the built-in `grow_heap` import on `linker`.
fn link(
	linker: &mut polkavm::Linker<Input, String>,
	host_functions: Vec<&'static dyn HostFunction>,
) -> Result<(), polkavm::Error> {
	for function in host_functions {
		linker.define_untyped(function.name(), |mut caller: Caller<Input>| {
			call_host_function(&mut caller, function)
		})?;
	}

	// `ext_input_read` (index 340) writes as much of the call's input as fits into the buffer and
	// returns the full length of the input.
	linker.define_untyped("ext_input_read", |caller: Caller<Input>| {
		let buffer = u32::try_from(caller.instance.reg(Reg::A0))
			.map_err(|_| "`ext_input_read`: the buffer is outside the guest memory")?;
		let buffer_len = caller.instance.reg(Reg::A1);
		let input = &caller.user_data[..];
		let input_len = u32::try_from(input.len())
			.map_err(|_| "`ext_input_read`: the input is longer than `u32::MAX` bytes")?;

		let written = input.len().min(usize::try_from(buffer_len).unwrap_or(usize::MAX));
		caller.instance.write_memory(buffer, &input[..written]).map_err(|e| e.to_string())?;
		caller.instance.set_reg(Reg::A0, u64::from(input_len));
		Ok(())
	})?;

	// `grow_heap` is imported directly by `jam-pvm-common`'s picoalloc. It takes the requested
	// absolute heap size in pages and returns the resulting heap size in pages; a result smaller
	// than requested signals failure.
	linker.define_untyped("grow_heap", |caller: Caller<Input>| {
		let requested = caller.instance.reg(Reg::A0);
		let page_size = u64::from(caller.instance.module().memory_map().page_size());
		let top = match caller.instance.sbrk(0) {
			Ok(Some(top)) => u64::from(top),
			Ok(None) => {
				caller.instance.set_reg(Reg::A0, 0);
				return Ok(());
			},
			Err(e) => return Err(e.to_string()),
		};
		let top_pages = top.div_ceil(page_size);

		if requested <= top_pages {
			caller.instance.set_reg(Reg::A0, top_pages);
			return Ok(());
		}

		let delta = (requested - top_pages)
			.checked_mul(page_size)
			.and_then(|delta| u32::try_from(delta).ok());
		let Some(delta) = delta else {
			caller.instance.set_reg(Reg::A0, top_pages);
			return Ok(());
		};

		match caller.instance.sbrk(delta) {
			Ok(Some(_)) => caller.instance.set_reg(Reg::A0, requested),
			Ok(None) => caller.instance.set_reg(Reg::A0, top_pages),
			Err(e) => return Err(e.to_string()),
		}
		Ok(())
	})?;

	Ok(())
}

/// The guest memory as seen by the node side of a host call.
struct Context<'r, 'a>(&'r mut Caller<'a, Input>);

impl sp_jam_runtime_interface::FunctionContext for Context<'_, '_> {
	fn read_memory_into(&mut self, ptr: *const u8, dest: &mut [u8]) -> Result<(), String> {
		self.0
			.instance
			.read_memory_into(ptr as u32, dest)
			.map(|_| ())
			.map_err(|error| error.to_string())
	}

	fn write_memory(&mut self, ptr: *mut u8, data: &[u8]) -> Result<(), String> {
		self.0
			.instance
			.write_memory(ptr as u32, data)
			.map_err(|error| error.to_string())
	}
}

struct Registers([u64; MAX_ARGS]);

impl sp_jam_runtime_interface::Registers for Registers {
	fn arg(&self, index: usize) -> u64 {
		self.0[index]
	}
}

/// Serve one host call: every argument and the return value is one register.
fn call_host_function(caller: &mut Caller<Input>, function: &dyn HostFunction) -> Result<(), String> {
	let mut regs = [0u64; MAX_ARGS];
	for (reg, value) in Reg::ARG_REGS.iter().zip(regs.iter_mut()) {
		*value = caller.instance.reg(*reg);
	}

	log::trace!(target: crate::LOG_TARGET, "Calling host function: '{}', args = {regs:?}", function.name());

	let value = function.execute(&mut Context(caller), &Registers(regs)).map_err(|error| {
		format!("call into the host function '{}' failed: {error}", function.name())
	})?;

	if let Some(value) = value {
		caller.instance.set_reg(Reg::A0, value);
	}

	Ok(())
}
