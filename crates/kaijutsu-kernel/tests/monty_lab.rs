//! The lab's allocator belongs to a disposable process, never this test runner.
#![cfg(all(feature = "monty-experiment", feature = "test-util"))]

use std::io::{Read, Seek, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use serde_json::{Value, json};

const BOTH: &[&str] = &["--arm", "--grant-shell", "--grant-monty"];

fn lab(flags: &[&str], input: &[Value]) -> Vec<Value> {
    let tmp = tempfile::tempdir().unwrap();
    // Files, not pipes: a full pipe must not prevent the watchdog from reaping the child.
    let mut stdin = tempfile::tempfile_in(tmp.path()).unwrap();
    for request in input { writeln!(stdin, "{request}").unwrap(); }
    stdin.rewind().unwrap();
    let mut stdout = tempfile::tempfile_in(tmp.path()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_monty-lab"))
        .env_clear().env("HOME", tmp.path()).env("TMPDIR", tmp.path()).current_dir(tmp.path())
        .args(flags).stdin(stdin).stdout(stdout.try_clone().unwrap()).stderr(Stdio::inherit())
        .spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("lab timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().unwrap();
    stdout.rewind().unwrap();
    let mut text = String::new();
    stdout.take(256 * 1024).read_to_string(&mut text).unwrap();
    if !flags.contains(&"--arm") {
        assert!(!status.success() && text.is_empty(), "the lab ran without --arm");
        return vec![];
    }
    assert!(status.success(), "{}: {text}", status);
    if flags.contains(&"--schema") { return vec![serde_json::from_str(&text).unwrap()]; }
    let results: Vec<_> = text.lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(results.len(), input.len(), "{text}");
    results
}

#[test]
fn explicit_arm_and_both_grants_are_required() {
    lab(&["--grant-shell", "--grant-monty"], &[json!({"python":"42"})]);
    for flags in [["--arm", "--grant-shell"], ["--arm", "--grant-monty"]] {
        for shell in [false, true] {
            let mut args = flags.to_vec();
            if shell { args.push("--shell"); }
            let out = &lab(&args, &[json!({"python":"42"})])[0];
            assert!(out["data"].is_null(), "{args:?}: {out}");
            if shell && args.contains(&"--grant-shell") {
                assert!(out["stderr"].as_str().unwrap().contains("requires both"), "{out}");
            } else {
                assert!(out["error"].is_string(), "{out}");
            }
        }
    }
    let mut broad = kaijutsu_kernel::mcp::ContextToolBinding::new();
    broad.grant(kaijutsu_kernel::mcp::Capability::AllInstances);
    assert!(!broad.allows_tool(&kaijutsu_kernel::mcp::InstanceId::new("builtin.monty"), "monty"));
}

#[test]
fn schema_and_gate_preserve_literal_source() {
    let schema = &lab(&["--arm", "--schema"], &[])[0];
    assert_eq!(schema["required"], json!(["python"]), "{schema}");
    assert_eq!(schema["properties"]["python"]["type"], "string");
    let source = "x = '$(pwd); $HOME'\nlen(x)\n";
    for shell in [false, true] {
        let mut flags = BOTH.to_vec();
        flags.push("--review");
        if shell { flags.push("--shell"); }
        let review = &lab(&flags, &[json!({"python":source})])[0];
        assert_eq!(review["source"], "monty", "{review}");
        assert_eq!(review["stdin"], source);
        assert!(review["description"].as_str().unwrap().contains(source));
        assert!(review["data"].is_null());
    }
}

#[test]
fn limits_deny_and_the_same_kernel_recovers() {
    let cases = [
        ("while True: pass", "time limit"),
        ("def f():\n    return f()\nf()", "recursion"),
        ("x = 'a' * 12000000\nlen(x)", "memory"),
        ("open('/work/no-file')\n42", "host requests"),
        ("import os\nos.getenv('HOME')\n42", "host requests"),
        ("x = []\nx.append(x)\nx", "bounded json"),
        ("[[[[[[[0]]]]]]]", "depth"),
        ("list(range(129))", "items"),
        ("['x'*3000]*2", "4096"),
    ];
    let mut requests: Vec<_> = cases.iter().map(|(python, _)| json!({"python":python})).collect();
    requests.extend([json!({"python":"#".repeat(4097)}), json!({"python":"1", "extra":0}),
        json!({"python":"print('hidden')\n6*7"})]);
    for shell in [false, true] {
        let mut args = BOTH.to_vec();
        if shell { args.push("--shell"); }
        let out = lab(&args, &requests);
        for ((python, reason), response) in cases.iter().zip(&out) {
            assert!(response["stderr"].as_str().unwrap().to_lowercase().contains(reason), "{python}: {response}");
            assert!(response["data"].is_null());
        }
        assert!(out[cases.len()]["error"].is_string());
        assert!(out[cases.len() + 1]["error"].is_string());
        assert_eq!(out.last().unwrap()["data"], 42);
        assert_eq!(out.last().unwrap()["stdout"], "42");
    }
}

#[tokio::test]
async fn feature_unification_cannot_arm_an_ordinary_test_process() {
    let result = kaijutsu_kernel::Kernel::new_monty_lab(|_, _| panic!("not armed")).await;
    assert!(result.unwrap_err().to_string().contains("not armed"));
}

#[test]
fn cancellation_reaches_both_calls() {
    for shell in [false, true] {
        let mut flags = BOTH.to_vec();
        flags.push("--cancel-first");
        if shell { flags.push("--shell"); }
        let out = lab(&flags, &[json!({"python":"while True: pass"})]);
        assert!(out[0]["error"].as_str().unwrap().to_lowercase().contains("cancel"), "{out:?}");
    }
}

#[test]
fn both_paths_return_the_same_typed_value() {
    let request = json!({"python":"x = [n*n for n in range(4)]\n{'squares':x, 'total':sum(x), 'literal':'$(pwd)'}"});
    for shell in [false, true] {
        let mut flags = BOTH.to_vec();
        if shell { flags.push("--shell"); }
        let got = lab(&flags, std::slice::from_ref(&request));
        assert_eq!(got[0]["data"], json!({"squares":[0,1,4,9],"total":14,"literal":"$(pwd)"}), "{got:?}");
    }
}
