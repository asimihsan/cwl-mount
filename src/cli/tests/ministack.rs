//! Command line smoke tests of the built `cwl-mount` binary.
//!
//! `list_log_groups_fails_with_status_1_when_the_endpoint_is_unreachable` runs in a normal `cargo test`: it only
//! ever talks to a closed port on this machine. The other test needs Ministack, a local AWS emulator, and is
//! `#[ignore]`d; run it with `scripts/ministack-test.sh` (or `mise run test-ministack`). See the comment at the
//! top of `cwl-lib/tests/ministack.rs` for the environment it needs. FUSE mounting is not tested here: it needs
//! privileges.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Output};

// Shared with cwl-lib/tests/ministack.rs: the strict endpoint parser and the AWS environment check, with offline
// unit tests (which therefore also run as part of this test binary).
#[path = "../../cwl-lib/tests/common/mod.rs"]
mod common;

/// Run `cwl-mount --region us-east-1 list-log-groups` against `endpoint` with dummy credentials and nothing
/// else from the user's AWS configuration.
fn list_log_groups(endpoint: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cwl-mount"))
        .args(["--region", "us-east-1", "list-log-groups"])
        .env_remove("AWS_PROFILE")
        .env_remove("AWS_SESSION_TOKEN")
        .env_remove("AWS_ENDPOINT_URL_CLOUDWATCH_LOGS")
        .env("AWS_ENDPOINT_URL", endpoint)
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_CONFIG_FILE", "/dev/null")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .output()
        .expect("failed to run cwl-mount")
}

#[test]
fn list_log_groups_fails_with_status_1_when_the_endpoint_is_unreachable() {
    // Port 1 on the loopback interface: nothing listens there, and the dummy credentials are useless anywhere else.
    let output = list_log_groups("http://127.0.0.1:1");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        output.stdout.is_empty(),
        "stdout must stay empty on failure: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Failed to list log groups"), "{stderr}");
}

/// The Ministack endpoint, after checking that nothing here can talk to real AWS. Panics if unsafe.
fn ministack_endpoint() -> String {
    common::checked_endpoint().0
}

/// One CloudWatch Logs JSON request to Ministack, which does not check signatures. Written with std only so that
/// this test does not need the AWS SDK.
fn cwl_request(endpoint: &str, operation: &str, body: &str) -> String {
    let authority = common::parse_loopback_endpoint(endpoint)
        .unwrap_or_else(|e| panic!("{e}"))
        .authority();
    let mut stream = TcpStream::connect(&authority).expect("cannot connect to Ministack");
    write!(
        stream,
        "POST / HTTP/1.1\r\nHost: {authority}\r\nX-Amz-Target: Logs_20140328.{operation}\r\n\
         Content-Type: application/x-amz-json-1.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

/// A log group that is deleted when dropped, also when the test fails.
struct TestGroup {
    endpoint: String,
    name: String,
}

impl TestGroup {
    fn create(endpoint: &str, label: &str) -> Self {
        let name = format!(
            "cwl-mount-cli-it-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            label
        );
        let response = cwl_request(
            endpoint,
            "CreateLogGroup",
            &format!("{{\"logGroupName\":\"{name}\"}}"),
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        TestGroup {
            endpoint: endpoint.to_string(),
            name,
        }
    }
}

impl Drop for TestGroup {
    fn drop(&mut self) {
        let body = format!("{{\"logGroupName\":\"{}\"}}", self.name);
        let endpoint = self.endpoint.clone();
        let _ = std::thread::spawn(move || cwl_request(&endpoint, "DeleteLogGroup", &body)).join();
    }
}

#[test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
fn list_log_groups_prints_the_group_names_on_stdout_only() {
    let endpoint = ministack_endpoint();
    let first = TestGroup::create(&endpoint, "one");
    let second = TestGroup::create(&endpoint, "two");

    let output = list_log_groups(&endpoint);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let names: Vec<&str> = stdout.lines().collect();
    assert!(
        names.contains(&first.name.as_str()),
        "{} missing from {names:?}",
        first.name
    );
    assert!(
        names.contains(&second.name.as_str()),
        "{} missing from {names:?}",
        second.name
    );
    // Only names on stdout: no log lines, no blank entries, no whitespace inside a name.
    assert!(
        names
            .iter()
            .all(|n| !n.is_empty() && !n.contains(char::is_whitespace)),
        "{names:?}"
    );
    // Logs and errors, if any, go to stderr. At the default log level there is nothing to report.
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
