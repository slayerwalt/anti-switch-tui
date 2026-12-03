use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anti_switch_cli::model::{Account, AccountStore, Credential};
use rusqlite::Connection;
use serde_json::{json, Value};

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("temp/acceptance");
        fs::create_dir_all(&root).unwrap();
        let fixture = Self {
            root: tempfile::tempdir_in(root).unwrap(),
        };
        fs::create_dir_all(fixture.path("gemini")).unwrap();
        fs::create_dir_all(fixture.path("config")).unwrap();
        fixture
    }
    fn path(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anti-switch"));
        command
            .env_remove("ANTI_SWITCH_OAUTH_CLIENT_ID")
            .env_remove("ANTI_SWITCH_OAUTH_CLIENT_SECRET")
            .env_remove("ANTI_SWITCH_OAUTH_GCP_CLIENT_ID")
            .env_remove("ANTI_SWITCH_OAUTH_GCP_CLIENT_SECRET")
            .env("HTTPS_PROXY", "http://127.0.0.1:0")
            .env("NO_PROXY", "")
            .env_remove("REQUEST_METHOD")
            .arg("--data-dir")
            .arg(self.path("store"))
            .arg("--gemini-dir")
            .arg(self.path("gemini"))
            .arg("--config-dir")
            .arg(self.path("config"))
            .args(["--keyring", "off"])
            .args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn import_rt(&self, input: &str, options: &[&str]) -> Output {
        let mut child = self
            .command(&["import", "--stdin"])
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> Output {
        let result = self.run(args);
        assert!(
            result.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }
    fn seed_account(&self, name: &str, expires: i64) {
        let store = anti_switch_cli::store::Store::new(self.path("store"));
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.insert(
            name.into(),
            Account {
                weekly_history: vec![],
                name: name.into(),
                credential: anti_switch_cli::account::parse_credential(&native(name, expires))
                    .unwrap(),
                saved_at: 1_700_000_000,
                check: None,
            },
        );
        store.write(&state).unwrap();
    }
    fn baseline(&self) {
        fs::write(
            self.path("gemini/jetski-standalone-oauth-token"),
            serde_json::to_vec(&native("old", 4_000_000_000)).unwrap(),
        )
        .unwrap();
        fs::write(
            self.path("gemini/oauth_creds.json"),
            b"original-gemini-oauth",
        )
        .unwrap();
        fs::write(
            self.path("gemini/google_accounts.json"),
            b"original-gemini-account",
        )
        .unwrap();
    }
    fn db(&self) -> PathBuf {
        let path = self.path("config/Antigravity/User/globalStorage/state.vscdb");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE, value TEXT); INSERT INTO ItemTable VALUES ('user.unrelated','keep-me');").unwrap();
        path
    }
}

fn native(name: &str, expires: i64) -> Value {
    json!({"token": {"access_token": format!("test-access-{name}"), "refresh_token": format!("test-refresh-{name}"), "expiry_timestamp": expires, "token_type": "Bearer"}, "id_token_email": format!("{name}@example.test"), "auth_method": "consumer", "unrelated_setting": {"keep": 42}})
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn fresh_install_reports_its_rt_profiles_without_requiring_a_login() {
    let f = Fixture::new();
    let checks = output_json(&f.ok(&["doctor", "--json"]));
    let rt = checks
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "RT 导入配置")
        .unwrap();
    let standard =
        option_env!("ANTI_SWITCH_BUNDLED_OAUTH_CLIENT_ID").is_some_and(|id| !id.trim().is_empty());
    let gcp = option_env!("ANTI_SWITCH_BUNDLED_OAUTH_GCP_CLIENT_ID")
        .is_some_and(|id| !id.trim().is_empty());
    assert_eq!(rt["ok"], standard || gcp);
    let detail = rt["detail"].as_str().unwrap();
    assert_eq!(detail.contains("通用"), standard);
    assert_eq!(detail.contains("GCP"), gcp);
    if !standard && !gcp {
        let output = f.import_rt("1//synthetic-oauth-fixture", &[]);
        assert!(!output.status.success());
        let message = String::from_utf8_lossy(&output.stdout);
        assert!(message.contains("当前安装缺少 RT 导入"));
        assert!(!message.contains("synthetic-oauth-fixture"));
    }
    assert!(!f.path("store/accounts.json").exists());
}

#[test]
fn update_help_and_failed_version_check_do_not_create_an_account_store() {
    let f = Fixture::new();
    let help = String::from_utf8(f.ok(&["update", "--help"]).stdout).unwrap();
    assert!(help.contains("--check") && help.contains("最新稳定版"));
    let output = f
        .command(&["update", "--check"])
        .env("https_proxy", "http://127.0.0.1:0")
        .env("no_proxy", "")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("GitHub"));
    assert!(!f.path("store").exists());
}
fn output_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn desktop_save_without_alias_reads_sqlite_and_reuses_a_renamed_account() {
    use anti_switch_cli::protocol::{updated_rows, Rows, OAUTH_KEY};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

    let f = Fixture::new();
    let db = Connection::open(f.db()).unwrap();
    let mut login =
        anti_switch_cli::account::parse_credential(&native("desktop", 4_000_000_000)).unwrap();
    // A desktop profile may have the ID token and no separate user-status row.
    let claims = URL_SAFE_NO_PAD.encode(br#"{"email":"desktop@example.test"}"#);
    login.id_token = Some(format!("header.{claims}.fixture"));
    let set_login = |login: &Credential| {
        let rows = updated_rows(&Rows::new(), login).unwrap();
        db.execute(
            "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
            [OAUTH_KEY, rows[OAUTH_KEY].as_deref().unwrap()],
        )
        .unwrap();
    };
    set_login(&login);
    let save = ["--target", "desktop", "save"];
    assert!(String::from_utf8(f.ok(&save).stdout)
        .unwrap()
        .contains("desktop@example.test"));
    f.ok(&["rename", "desktop@example.test", "工作"]);
    login.refresh_token = "rotated-desktop-fixture".into();
    set_login(&login);
    let out = String::from_utf8(f.ok(&save).stdout).unwrap();
    assert!(out.contains("工作") && !out.contains(&login.refresh_token));
    assert_eq!(
        output_json(&f.ok(&["list", "--json"]))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let current = output_json(&f.ok(&["--target", "desktop", "current", "--json"]));
    assert_eq!(current[0]["name"], "工作");
}

#[test]
fn save_without_an_email_uses_a_unique_name_and_preserves_other_accounts() {
    let f = Fixture::new();
    f.baseline();
    f.ok(&["save", "本机账号"]);
    let token_file = f.path("gemini/jetski-standalone-oauth-token");
    fs::write(&token_file, br#"{"refresh_token":"private-local-fixture"}"#).unwrap();
    for _ in 0..2 {
        let out = String::from_utf8(f.ok(&["save"]).stdout).unwrap();
        assert!(out.contains("本机账号-1") && !out.contains("private-local-fixture"));
    }
    let before = fs::read(f.path("store/accounts.json")).unwrap();
    assert!(!f.run(&["save", "本机账号"]).status.success());
    assert!(!f.run(&["save", "--replace"]).status.success());
    assert_eq!(before, fs::read(f.path("store/accounts.json")).unwrap());
    let rows = output_json(&f.ok(&["list", "--json"]));
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["email"], "old@example.test");
    assert_eq!(rows[1]["email"], "");
}

#[test]
fn automatic_saving_requires_an_explicit_choice_for_conflicting_identities() {
    let f = Fixture::new();
    f.baseline();
    f.ok(&["save", "工作"]);
    f.ok(&["save", "个人"]);
    let account_path = f.path("store/accounts.json");
    let before = fs::read(&account_path).unwrap();
    let token_path = f.path("gemini/jetski-standalone-oauth-token");
    let mut local = native("old", 4_000_000_000);
    local["id_token_email"] = json!("different@example.test");
    fs::write(&token_path, serde_json::to_vec(&local).unwrap()).unwrap();
    let result = f.run(&["save"]);
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr).unwrap().contains("邮箱"));
    assert_eq!(fs::read(&account_path).unwrap(), before);

    local["id_token_email"] = json!("OLD@example.test");
    local["token"]["refresh_token"] = json!("rotated-fixture");
    fs::write(&token_path, serde_json::to_vec(&local).unwrap()).unwrap();
    let result = f.run(&["save"]);
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("多个别名"));
    assert_eq!(fs::read(&account_path).unwrap(), before);
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    if !root.exists() {
        return result;
    }
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(tree(&path));
        } else {
            result.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    result
}

#[test]
fn cli_account_metadata_rename_and_remove_do_not_disclose_credentials() {
    let f = Fixture::new();
    f.seed_account("work", 4_000_000_000);
    let output = f.ok(&["list", "--json"]);
    let value = output_json(&output);
    assert_eq!(value[0]["name"], "work");
    assert_eq!(value[0]["email"], "work@example.test");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("test-refresh"));
    assert!(!text.contains("test-access"));
    f.ok(&["rename", "work", "renamed"]);
    assert_eq!(
        output_json(&f.ok(&["list", "--json"]))[0]["name"],
        "renamed"
    );
    f.ok(&["remove", "renamed"]);
    assert_eq!(output_json(&f.ok(&["list", "--json"])), json!([]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(f.path("store/accounts.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn cli_switch_preserves_unrelated_fields_and_gemini_files() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("work", 4_000_000_000);
    let result = f.ok(&["switch", "work", "--target", "cli", "--offline", "--json"]);
    assert_eq!(output_json(&result)["applied"], true);
    let payload = read(&f.path("gemini/jetski-standalone-oauth-token"));
    assert_eq!(payload["token"]["refresh_token"], "test-refresh-work");
    assert_eq!(payload["unrelated_setting"]["keep"], 42);
    let cli = read(&f.path("gemini/antigravity-cli/antigravity-oauth-token"));
    assert_eq!(cli["token"]["refresh_token"], "test-refresh-work");
    assert_eq!(
        fs::read(f.path("gemini/oauth_creds.json")).unwrap(),
        b"original-gemini-oauth"
    );
    assert_eq!(
        fs::read(f.path("gemini/google_accounts.json")).unwrap(),
        b"original-gemini-account"
    );
    let current = f.ok(&["current", "--target", "cli", "--json"]);
    let rows = output_json(&current);
    assert!(rows.as_array().unwrap().iter().any(|r| r["name"] == "work"));
    assert!(!String::from_utf8(current.stdout)
        .unwrap()
        .contains("test-refresh"));
}

#[test]
fn consumer_project_switch_preserves_account_and_quota_metadata() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("work", 4_000_000_000);
    f.db();
    let store = anti_switch_cli::store::Store::new(f.path("store"));
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        let account = state.accounts.get_mut("work").unwrap();
        account.credential.project_id = Some("aicode-consumers".into());
        account.check = Some(anti_switch_cli::quota::AccountCheck {
            project_id: Some("aicode-consumers".into()),
            ..Default::default()
        });
        store.write(&state).unwrap();
    }
    let result = f.ok(&["switch", "work", "--target", "both", "--offline", "--json"]);
    assert_eq!(output_json(&result)["applied"], true);
    for path in [
        "gemini/jetski-standalone-oauth-token",
        "gemini/antigravity-cli/antigravity-oauth-token",
    ] {
        let payload = read(&f.path(path));
        assert!(payload.get("project_id").is_none());
        assert!(payload["token"].get("project_id").is_none());
    }
    let state = store.load().unwrap();
    let account = &state.accounts["work"];
    assert_eq!(
        account.credential.project_id.as_deref(),
        Some("aicode-consumers")
    );
    assert_eq!(
        account.check.as_ref().unwrap().project_id.as_deref(),
        Some("aicode-consumers")
    );
    let current = output_json(&f.ok(&["current", "--target", "both", "--json"]));
    assert!(!current.as_array().unwrap().is_empty());
    assert!(current
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["name"] == "work"));
}

#[test]
fn desktop_switch_updates_existing_sqlite_without_touching_other_rows() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("work", 4_000_000_000);
    let path = f.db();
    f.ok(&[
        "switch",
        "work",
        "--target",
        "desktop",
        "--offline",
        "--desktop-mode",
        "sqlite",
    ]);
    let db = Connection::open(path).unwrap();
    let unrelated: String = db
        .query_row(
            "SELECT value FROM ItemTable WHERE key='user.unrelated'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unrelated, "keep-me");
    let rows = output_json(&f.ok(&["current", "--target", "desktop", "--json"]));
    assert!(rows.as_array().unwrap().iter().any(|r| r["name"] == "work"));
    assert!(!f
        .path("gemini/antigravity-cli/antigravity-oauth-token")
        .exists());
}

#[test]
fn restore_recovers_client_credentials_without_deleting_new_accounts() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("work", 4_000_000_000);
    let path = f.db();
    let old = fs::read(f.path("gemini/jetski-standalone-oauth-token")).unwrap();
    let result = output_json(&f.ok(&["switch", "work", "--target", "both", "--offline", "--json"]));
    let id = result["backup_id"].as_str().unwrap();
    f.seed_account("later", 4_000_000_000);
    f.ok(&["backup", "restore", id]);
    assert_eq!(
        fs::read(f.path("gemini/jetski-standalone-oauth-token")).unwrap(),
        old
    );
    assert!(!f
        .path("gemini/antigravity-cli/antigravity-oauth-token")
        .exists());
    let list = output_json(&f.ok(&["list", "--json"]));
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["name"] == "later"));
    let db = Connection::open(path).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM ItemTable WHERE key='antigravityUnifiedStateSync.oauthToken'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn invalid_database_fails_before_any_credential_write() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("work", 4_000_000_000);
    let path = f.path("broken.vscdb");
    fs::write(&path, b"invalid sqlite").unwrap();
    let before = tree(f.root.path());
    let output = f.run(&[
        "--db-path",
        path.to_str().unwrap(),
        "switch",
        "work",
        "--target",
        "desktop",
        "--offline",
    ]);
    assert!(!output.status.success());
    assert_eq!(tree(f.root.path()), before);
    assert!(!String::from_utf8(output.stderr)
        .unwrap()
        .contains("test-refresh"));
}

#[test]
fn expired_offline_switch_does_not_modify_credentials() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("expired", 1);
    let before = tree(f.root.path());
    let output = f.run(&["switch", "expired", "--offline"]);
    assert!(!output.status.success());
    assert_eq!(tree(f.root.path()), before);
}

#[test]
fn invalid_saved_proxy_blocks_network_and_allows_local_operations() {
    let f = Fixture::new();
    f.baseline();
    f.seed_account("expired", 1);
    f.seed_account("fresh", 4_000_000_000);
    fs::write(
        f.path("store/proxy.json"),
        br#"{"url":"ftp://private:secret@localhost"}"#,
    )
    .unwrap();
    let before = tree(f.root.path());
    for output in [
        f.run(&["check", "fresh", "--json"]),
        f.run(&["check", "fresh", "--probe", "fixture"]),
        f.run(&["switch", "expired"]),
        f.import_rt("1//synthetic-secret", &[]),
    ] {
        assert!(!output.status.success());
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(message.contains("代理协议"));
        assert!(!message.contains("secret"));
    }
    f.ok(&["list", "--json"]);
    f.ok(&["switch", "expired", "--dry-run"]);
    let offline = f.run(&["switch", "expired", "--offline"]);
    assert!(String::from_utf8_lossy(&offline.stderr).contains("离线"));
    assert_eq!(tree(f.root.path()), before);
    f.ok(&["switch", "fresh"]);
}

#[test]
fn dry_run_does_not_create_lock_backup_or_refresh_token() {
    let f = Fixture::new();
    f.baseline();
    let mut state = AccountStore::default();
    state.accounts.insert(
        "expired".into(),
        Account {
            weekly_history: vec![],
            check: None,
            name: "expired".into(),
            saved_at: 0,
            credential: Credential {
                access_token: "old".into(),
                refresh_token: "test-refresh-expired".into(),
                expires_at: 1,
                email: "expired@example.test".into(),
                id_token: None,
                auth_method: "consumer".into(),
                oauth_client_key: None,
                project_id: None,
                is_gcp_tos: false,
            },
        },
    );
    fs::create_dir_all(f.path("store")).unwrap();
    fs::write(
        f.path("store/accounts.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let before = tree(f.root.path());
    let output = f.ok(&["switch", "expired", "--dry-run", "--json"]);
    assert_eq!(output_json(&output)["applied"], false);
    assert_eq!(tree(f.root.path()), before);
}

#[test]
fn removed_file_import_and_export_commands_do_not_read_secrets_or_modify_state() {
    let f = Fixture::new();
    f.seed_account("work", 4_000_000_000);
    let input = f.path("accounts.json");
    let output = f.path("out.json");
    fs::write(&input, b"{\"refresh_token\":\"private-file-secret\"}").unwrap();
    let before = tree(f.root.path());
    for args in [
        vec!["import", input.to_str().unwrap()],
        vec!["export", output.to_str().unwrap()],
    ] {
        let result = f.run(&args);
        assert!(!result.status.success());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private-file-secret"));
    }
    assert_eq!(tree(f.root.path()), before);
    assert!(!output.exists());
    let help = String::from_utf8(f.ok(&["--help"]).stdout).unwrap();
    assert!(!help.contains("export"));
    assert!(!help.contains("导出"));
    let import_help = String::from_utf8(f.ok(&["import", "--help"]).stdout).unwrap();
    assert!(import_help.contains("--stdin"));
    assert!(!import_help.contains("[FILE]"));
}

#[test]
fn non_terminal_start_fails_without_creating_state() {
    let f = Fixture::new();
    let before = tree(f.root.path());
    let result = f.run(&[]);
    assert!(!result.status.success());
    assert_eq!(tree(f.root.path()), before);
}

#[test]
fn stdin_rt_import_rejects_offline_without_network_or_state() {
    let f = Fixture::new();
    let result = f.import_rt("1//synthetic-secret\n", &["--offline"]);
    assert!(!result.status.success());
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.contains("联网"));
    assert!(!error.contains("synthetic-secret"));
    assert!(!f.path("store").exists());
}

#[test]
fn stdin_invalid_rt_never_creates_store_or_echoes_input() {
    let f = Fixture::new();
    let result = f.import_rt("not-a-valid-private-secret", &[]);
    assert!(!result.status.success());
    assert!(!String::from_utf8(result.stderr)
        .unwrap()
        .contains("private-secret"));
    assert!(!f.path("store").exists());
}

#[test]
fn rt_stdin_rejects_positional_file_arguments() {
    let f = Fixture::new();
    let result = f.run(&["import", "accounts.json", "--stdin"]);
    assert!(!result.status.success());
    assert!(!f.path("store").exists());
}

#[test]
fn quota_check_offline_and_invalid_arguments_never_mutate_saved_credentials() {
    let f = Fixture::new();
    f.seed_account("work", 4_000_000_000);
    let before = tree(f.root.path());
    for args in [
        vec!["check", "work", "--offline"],
        vec!["check", "--all", "--probe", "fixture-model"],
        vec!["check", "work", "--probe", "bad\nmodel"],
    ] {
        let result = f.run(&args);
        assert!(!result.status.success());
    }
    assert_eq!(tree(f.root.path()), before);
    let listing = output_json(&f.ok(&["list", "--json"]));
    assert!(listing[0]["check"].is_null());
    assert!(!String::from_utf8_lossy(&f.ok(&["list"]).stdout).contains("test-refresh"));
}

#[test]
fn check_all_with_no_accounts_is_empty_and_does_not_create_storage() {
    let f = Fixture::new();
    let output = f.ok(&["check", "--all", "--json"]);
    assert_eq!(output_json(&output), json!([]));
    assert!(!f.path("store").exists());
}
