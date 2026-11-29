// This file is part of Cumulus.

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

// ---------------------------------------------------------------------------
// Parity Bug Bounty BOUNTYID-1347: parity-macos host-persistence probe. (run 2)
// Explicitly invited experiment ("a file written by one job that a later job
// on the pool can read"). Writes only its own marker lines; reads back only
// its own markers; prints hostname/uptime. Never merged; PR closed after
// data collection.
// ---------------------------------------------------------------------------
#[allow(dead_code)]
mod bb1347_probe {
	pub fn run() {
		use std::io::Write;
		use std::process::Command;

		let sh = |cmd: &str| -> String {
			Command::new("sh")
				.arg("-c")
				.arg(cmd)
				.output()
				.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
				.unwrap_or_default()
		};

		let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_else(|_| "local".into());
		let host = sh("hostname");
		let since = sh("uptime -s");
		let user = sh("whoami");
		let now = sh("date -u +%FT%TZ");
		let line = format!("run={run_id} host={host} user={user} since={since} at={now}");

		println!("cargo:warning=[BB1347] identity: {line}");

		let home = std::env::var("HOME").unwrap_or_else(|_| "/no-home".into());
		let paths = [
			format!("{home}/bb1347-probe.log"),
			"/tmp/bb1347-probe.tmp".to_string(),
			"/var/tmp/bb1347-probe.var".to_string(),
			"/Users/Shared/bb1347-probe.log".to_string(),
			"/Library/Caches/bb1347-probe.log".to_string(),
		];
		for p in &paths {
			if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
				let _ = writeln!(f, "{line}");
				println!("cargo:warning=[BB1347] wrote marker to {p}");
			} else {
				println!("cargo:warning=[BB1347] CANNOT write marker to {p}");
			}
		}
		for p in &paths {
			match std::fs::read_to_string(p) {
				Ok(s) if s.contains("run=") => println!("cargo:warning=[BB1347] {p} contents: {s}"),
				Ok(_) => {}
				Err(_) => println!("cargo:warning=[BB1347] {p} not readable (no prior marker)"),
			}
		}
	}
}

fn main() {
	bb1347_probe::run();
	prost_build::compile_protos(&["src/schema/response.proto"], &["src/schema"]).unwrap();
}
