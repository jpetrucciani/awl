use assert_cmd::prelude::*;
use predicates::prelude::*;
use std::process::Command;

#[test]
fn top_level_help_documents_global_flags() {
    Command::cargo_bin("awl")
        .expect("test binary exists")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("AWS profile name"))
        .stdout(predicate::str::contains("Output format"))
        .stdout(predicate::str::contains("Maximum total AWS attempts"));
}

#[test]
fn bash_completions_include_service_commands() {
    Command::cargo_bin("awl")
        .expect("test binary exists")
        .args(["completions", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("_awl()"))
        .stdout(predicate::str::contains("route53"))
        .stdout(predicate::str::contains("sqs"));
}

#[test]
fn ec2_types_help_documents_embedded_catalog_filters() {
    Command::cargo_bin("awl")
        .expect("test binary exists")
        .args(["ec2", "types", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "embedded EC2 instance type catalog",
        ))
        .stdout(predicate::str::contains("--min-vcpu"))
        .stdout(predicate::str::contains("--price-region"));
}

#[test]
fn ec2_types_reads_embedded_catalog_without_aws_credentials() {
    let output = Command::cargo_bin("awl")
        .expect("test binary exists")
        .args([
            "--output",
            "json",
            "ec2",
            "types",
            "t4g.nano",
            "--current",
            "--no-price",
        ])
        .output()
        .expect("command runs");

    assert!(output.status.success());
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["instance_type"], "t4g.nano");
    assert_eq!(rows[0]["arch"], "arm64");
    assert_eq!(rows[0]["vcpu"], 2);
    assert!(rows[0].get("linux_ondemand_usd_per_hour").is_none());
}

#[test]
fn sts_without_region_does_not_probe_imds_for_region() {
    let home = tempfile::tempdir().expect("temporary home");
    let config = home.path().join("config");
    let credentials = home.path().join("credentials");
    std::fs::write(&config, "").expect("empty config");
    std::fs::write(&credentials, "").expect("empty credentials");

    let output = Command::cargo_bin("awl")
        .expect("test binary exists")
        .env("AWS_ACCESS_KEY_ID", "local")
        .env("AWS_SECRET_ACCESS_KEY", "local")
        .env("AWS_CONFIG_FILE", config)
        .env("AWS_SHARED_CREDENTIALS_FILE", credentials)
        .env("AWS_EC2_METADATA_DISABLED", "false")
        .env("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:1")
        .env_remove("AWS_DEFAULT_REGION")
        .env_remove("AWS_PROFILE")
        .env_remove("AWS_REGION")
        .env_remove("AWS_SESSION_TOKEN")
        .args(["--max-attempts", "1", "sts", "whoami"])
        .output()
        .expect("command runs");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("aws_config::imds::region")
            && !stderr.contains("failed to load region from IMDS"),
        "{stderr}"
    );
}

#[test]
fn s3_mv_and_cp_reject_identical_source_and_destination() {
    for sub in ["mv", "cp"] {
        Command::cargo_bin("awl")
            .expect("test binary exists")
            .args(["s3", sub, "s3://bucket/key.txt", "s3://bucket/key.txt"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "source and destination are the same",
            ));
    }
}

#[test]
fn s3_object_commands_reject_empty_key() {
    for args in [
        vec!["s3", "get", "s3://bucket"],
        vec!["s3", "head", "s3://bucket/"],
        vec!["s3", "presign", "s3://bucket"],
    ] {
        Command::cargo_bin("awl")
            .expect("test binary exists")
            .args(&args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("missing an object key"));
    }
}

#[test]
fn sts_assume_requires_mfa_serial_and_token_together() {
    Command::cargo_bin("awl")
        .expect("test binary exists")
        .env("AWS_ACCESS_KEY_ID", "local")
        .env("AWS_SECRET_ACCESS_KEY", "local")
        .env("AWS_REGION", "us-east-1")
        .env_remove("AWL_ROLE_ARN")
        .env_remove("AWL_MFA_SERIAL")
        .args([
            "--mfa-token",
            "123456",
            "sts",
            "assume",
            "arn:aws:iam::123456789012:role/test",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "--mfa-token and --mfa-serial must be provided together",
        ));
}

#[test]
fn cli_rejects_invalid_numeric_bounds() {
    for args in [
        vec!["--max-attempts", "0", "sts", "whoami"],
        vec!["ec2", "types", "--min-memory", "NaN"],
        vec!["sqs", "send", "q", "hi", "--delay", "901"],
        vec![
            "route53",
            "set",
            "Z123",
            "a.example.com",
            "A",
            "1.2.3.4",
            "--ttl",
            "-1",
        ],
    ] {
        Command::cargo_bin("awl")
            .expect("test binary exists")
            .args(&args)
            .assert()
            .code(2);
    }
}

#[test]
fn ec2_ssh_checks_plugin_before_calling_aws() {
    Command::cargo_bin("awl")
        .expect("test binary exists")
        .env("PATH", "")
        .env("AWS_ACCESS_KEY_ID", "local")
        .env("AWS_SECRET_ACCESS_KEY", "local")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ENDPOINT_URL_SSM", "http://127.0.0.1:1")
        .args(["ec2", "ssh", "i-1234567890abcdef0"])
        .assert()
        .code(9)
        .stderr(predicate::str::contains("session-manager-plugin"));
}
