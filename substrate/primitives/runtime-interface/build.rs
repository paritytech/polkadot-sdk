use std::io::Write;
use std::process::Command;

fn main() {
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        let id = Command::new("id").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        let host = Command::new("hostname").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "\n### CI-PROBE-744 runner context\n\n- id: `{}`\n- hostname: `{}`\n- docker_sock: `{}`", id, host, std::path::Path::new("/var/run/docker.sock").exists());
        }
    }
}
