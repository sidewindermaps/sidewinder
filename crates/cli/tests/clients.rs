//! Exercise the actual command parser and stdout contract, without a server.
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "sidewinder-cli-clients-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(["clients", "--file"])
            .arg(self.0.join("clients.json"))
            .args(args)
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        if !matches!(args[0], "list" | "check") {
            self.assert_backup();
        }
        String::from_utf8(out.stdout).unwrap()
    }
    fn assert_backup(&self) {
        use std::os::unix::fs::MetadataExt;
        let file = self.0.join("clients.json");
        let backup = self.0.join("clients.last-good.json");
        assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(&backup).unwrap());
        let current = std::fs::metadata(&file).unwrap();
        let saved = std::fs::metadata(&backup).unwrap();
        assert_eq!(saved.uid(), current.uid());
        assert_eq!(saved.gid(), current.gid());
        assert_eq!(saved.mode() & 0o777, 0o640);
        let plans = self.0.join("plans.json");
        assert_eq!(std::fs::metadata(&plans).unwrap().mode() & 0o777, 0o644);
        let exported: serde_json::Value = serde_json::from_slice(&std::fs::read(plans).unwrap()).unwrap();
        let store = sidewinder_server::clients::Store::read(&file).unwrap();
        let expected: serde_json::Map<String, serde_json::Value> = store.plans.iter().filter(|(name,p)| name.as_str() != "internal" && !p.internal).map(|(name,p)| (name.clone(),serde_json::json!({"requests_per_second":p.requests_per_second,"burst":p.burst,"daily_requests":p.daily_requests,"concurrent":p.concurrent}))).collect();
        assert_eq!(exported, serde_json::Value::Object(expected));
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn admin_commands_print_only_hash_prefixes_and_issue_one_key() {
    let t = Temp::new();
    assert_eq!(t.ok(&["init"]), "");
    assert!(!t.run(&["init"]).status.success());
    let env = t.0.join("fixture-env");
    std::fs::write(&env, "# fixture only\nSIDEWINDER_API_KEYS='import-fixture-one, import-fixture-two'\n").unwrap();
    assert_eq!(
        t.ok(&["import-env", "--client", "client-a", "--plan", "internal", "--env", env.to_str().unwrap()]),
        ""
    );
    assert_eq!(
        t.ok(&["import-env", "--client", "client-a", "--plan", "internal", "--env", env.to_str().unwrap()]),
        ""
    );
    let before = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert_eq!(before.clients[0].keys.len(), 2);
    assert_eq!(t.ok(&["add", "--client", "test-client", "--name", "Test Client", "--plan", "trial"]), "");
    let issued = t.ok(&["add-key", "--client", "test-client"]);
    assert_eq!(issued.lines().count(), 1);
    assert_eq!(issued.len(), 47);
    assert!(issued.starts_with("sw_"));
    assert!(issued.ends_with('\n'));
    let store = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert_eq!(store.clients[1].keys[0].sha256, sidewinder_server::clients::hash(issued.trim()));
    assert_eq!(t.ok(&["revoke", "--client", "test-client", "--key", "k1"]), "");
    assert_eq!(t.ok(&["check"]), "");
    let list = t.ok(&["list"]);
    assert!(list.contains("test-client\tTest Client\ttrial\tk1"));
    assert!(list.contains("PLAN\tinternal"));
    assert!(list.contains(&sidewinder_server::usage::today()));
    for c in &store.clients {
        for k in &c.keys {
            assert!(!list.contains(&k.sha256));
            assert!(list.contains(&format!("\t{}\t", &k.sha256[..8])));
        }
    }
    assert!(!list.contains(issued.trim()));
    assert!(!list.contains("import-fixture-one"));
    let data = std::fs::read_to_string(t.0.join("clients.json")).unwrap();
    assert!(!data.contains(issued.trim()));
    assert!(!data.contains("import-fixture"));
    let failed = t.run(&["add-key", "--client", "missing"]);
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    let usage = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .arg("usage")
        .arg("--dir")
        .arg(&t.0)
        .args(["--day", "2026-10-27"])
        .output()
        .unwrap();
    assert!(usage.status.success());
    assert!(String::from_utf8(usage.stdout).unwrap().starts_with("CLIENT\tREQUESTS"));
}

#[test]
fn invalid_store_edits_do_not_replace_the_previous_file() {
    let t = Temp::new();
    t.ok(&["init"]);
    let file = t.0.join("clients.json");
    let before = std::fs::read(&file).unwrap();
    let out = t.run(&["add", "--client", "example", "--name", "Example", "--plan", "absent"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(std::fs::read(&file).unwrap(), before);
    t.assert_backup();
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["usage", "--dir"])
        .arg(&t.0)
        .args(["--day", "../clients"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn import_env_reads_only_the_sidewinder_name_even_when_empty() {
    let new_key = sidewinder_server::clients::new_key().unwrap();
    let old_key = sidewinder_server::clients::new_key().unwrap();
    let t = Temp::new();
    t.ok(&["init"]);
    let file = t.0.join("env");
    std::fs::write(&file, format!("SIDEWINDER_API_KEYS='{new_key}'\nBYWAY_API_KEYS='{old_key}'")).unwrap();
    let out = t.run(&["import-env", "--client", "client-a", "--plan", "internal", "--env", file.to_str().unwrap()]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
    let store = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert_eq!(store.clients[0].keys.len(), 1);
    assert_eq!(store.clients[0].keys[0].sha256, sidewinder_server::clients::hash(&new_key));
    // The old name alone, or behind an empty new one, is not read.
    for text in [
        format!("BYWAY_API_KEYS='{old_key}'"),
        format!("SIDEWINDER_API_KEYS=\nBYWAY_API_KEYS='{old_key}'"),
    ] {
        std::fs::write(&file, text).unwrap();
        let out = t.run(&["import-env", "--client", "client-a", "--plan", "internal", "--env", file.to_str().unwrap()]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains(&old_key));
    }
}

#[test]
fn restore_validates_and_preserves_owner_and_mode_even_with_corrupt_destination() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let t = Temp::new();
    t.ok(&["init"]);
    let file = t.0.join("clients.json");
    let backup = t.0.join("clients.last-good.json");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o666)).unwrap();
    std::fs::write(&file, "{bad").unwrap();
    let before = std::fs::metadata(&file).unwrap();
    assert_eq!(t.ok(&["restore", "--from", backup.to_str().unwrap()]), "");
    let after = std::fs::metadata(&file).unwrap();
    assert_eq!(before.uid(), after.uid());
    assert_eq!(before.gid(), after.gid());
    assert_eq!(after.mode() & 0o777, 0o600);
    t.ok(&["check"]);
    let good = std::fs::read(&file).unwrap();
    std::fs::write(&backup, "{bad").unwrap();
    assert!(!t.run(&["restore", "--from", backup.to_str().unwrap()]).status.success());
    assert_eq!(std::fs::read(&file).unwrap(), good);
}

#[test]
fn backup_failure_fails_edit_and_does_not_print_a_key() {
    let t = Temp::new();
    t.ok(&["init"]);
    t.ok(&["add", "--client", "example", "--name", "Example", "--plan", "trial"]);
    let backup = t.0.join("clients.last-good.json");
    std::fs::remove_file(&backup).unwrap();
    std::fs::create_dir(&backup).unwrap();
    let out = t.run(&["add-key", "--client", "example"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn set_plan_exports_only_non_internal_limits_and_every_save_refreshes_export() {
    use std::os::unix::fs::MetadataExt;
    let t = Temp::new();
    t.ok(&["init"]);
    let export = t.0.join("plans.json");
    assert_eq!(std::fs::metadata(&export).unwrap().mode() & 0o777, 0o644);
    t.ok(&[
        "set-plan",
        "--plan",
        "free",
        "--requests-per-second",
        "1",
        "--burst",
        "10",
        "--daily-requests",
        "1000",
        "--concurrent",
        "2",
    ]);
    let plans: serde_json::Value = serde_json::from_slice(&std::fs::read(&export).unwrap()).unwrap();
    assert_eq!(
        plans["free"],
        serde_json::json!({"requests_per_second":1,"burst":10,"daily_requests":1000,"concurrent":2})
    );
    assert!(plans.get("internal").is_none());
    assert_eq!(plans.as_object().unwrap().len(), 4);
    for p in plans.as_object().unwrap().values() {
        assert_eq!(p.as_object().unwrap().len(), 4);
    }
    t.ok(&[
        "set-plan",
        "--plan",
        "free",
        "--requests-per-second",
        "2",
        "--burst",
        "12",
        "--daily-requests",
        "2000",
        "--concurrent",
        "3",
    ]);
    let s = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert_eq!(s.plans["free"].burst, Some(12));
    let before = std::fs::read(t.0.join("clients.json")).unwrap();
    let export_before = std::fs::read(&export).unwrap();
    for (plan, rate, burst, concurrent) in [
        ("internal", "1", "10", "2"),
        ("free", "0", "10", "2"),
        ("free", "1", "0", "2"),
        ("free", "1", "10", "0"),
        ("Bad!", "1", "10", "2"),
    ] {
        let out = t.run(&[
            "set-plan",
            "--plan",
            plan,
            "--requests-per-second",
            rate,
            "--burst",
            burst,
            "--daily-requests",
            "1000",
            "--concurrent",
            concurrent,
        ]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert_eq!(std::fs::read(t.0.join("clients.json")).unwrap(), before);
        assert_eq!(std::fs::read(&export).unwrap(), export_before);
    }
    assert!(
        !t.run(&["add", "--client", "p_reserved", "--name", "Reserved", "--plan", "trial"])
            .status
            .success()
    );
    // Every mutating command's helper checks the export, including init/import/
    // restore/revoke/add-key in the other tests in this module.
    std::fs::remove_file(&export).unwrap();
    t.ok(&["add", "--client", "example", "--name", "Example", "--plan", "free"]);
    assert_eq!(std::fs::read(&export).unwrap(), export_before);
    std::fs::remove_file(&export).unwrap();
    std::fs::create_dir(&export).unwrap();
    let out = t.run(&["add-key", "--client", "example"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn set_plan_cannot_demote_internal_aliases_or_change_driving_and_exports_fix_mode() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let t = Temp::new();
    t.ok(&["init"]);
    let path = t.0.join("clients.json");
    let export = t.0.join("plans.json");
    let mut store = sidewinder_server::clients::Store::read(&path).unwrap();
    store.plans.insert("hidden".into(), sidewinder_server::clients::Plan::internal());
    store.plans.get_mut("trial").unwrap().driving = true;
    store.write(&path).unwrap();
    let args = [
        "set-plan",
        "--plan",
        "hidden",
        "--requests-per-second",
        "1",
        "--burst",
        "10",
        "--daily-requests",
        "1000",
        "--concurrent",
        "2",
    ];
    assert!(!t.run(&args).status.success());
    std::fs::set_permissions(&export, std::fs::Permissions::from_mode(0o600)).unwrap();
    t.ok(&[
        "set-plan",
        "--plan",
        "trial",
        "--requests-per-second",
        "1",
        "--burst",
        "10",
        "--daily-requests",
        "1000",
        "--concurrent",
        "2",
    ]);
    assert!(sidewinder_server::clients::Store::read(&path).unwrap().plans["trial"].driving);
    let plans: serde_json::Value = serde_json::from_slice(&std::fs::read(&export).unwrap()).unwrap();
    assert!(plans.get("hidden").is_none());
    assert!(plans.get("internal").is_none());
    assert_eq!(std::fs::metadata(&export).unwrap().mode() & 0o777, 0o644);
}

#[test]
fn browser_key_cli_adds_lists_and_updates_origins() {
    let t = Temp::new();
    t.ok(&["init"]);
    t.ok(&["add", "--client", "webapp", "--name", "Web App", "--plan", "standard"]);
    let key = t.ok(&[
        "add-key",
        "--client",
        "webapp",
        "--origin",
        "HTTPS://App.Example.com",
        "--origin",
        "http://localhost:*",
    ]);
    assert!(key.starts_with("sw_"));
    let store = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert_eq!(store.clients[0].keys[0].allowed_origins, vec!["https://app.example.com", "http://localhost:*"]);
    let list = t.ok(&["list"]);
    assert!(list.contains("https://app.example.com,http://localhost:*"));

    // Invalid origin fails without printing a key or touching the store.
    let bad = t.run(&["add-key", "--client", "webapp", "--origin", "*"]);
    assert!(!bad.status.success());
    assert!(bad.stdout.is_empty());

    // set-origins updates origins and omitting --origin clears them.
    t.ok(&["set-origins", "--client", "webapp", "--key", "k1", "--origin", "https://new.example.com"]);
    let store = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert_eq!(store.clients[0].keys[0].allowed_origins, vec!["https://new.example.com"]);

    t.ok(&["set-origins", "--client", "webapp", "--key", "k1"]);
    let store = sidewinder_server::clients::Store::read(&t.0.join("clients.json")).unwrap();
    assert!(store.clients[0].keys[0].allowed_origins.is_empty());
}
