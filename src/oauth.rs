//! Outbound token refresh only. No HTTP listener or account proxy is created.

use std::{env, io::Read};

use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use reqwest::blocking::Client;
use serde_json::Value;

use crate::{
    account::{email_from_id_token, parse_refresh_tokens, validate_credential},
    model::{CheckItem, Credential},
    network::RequestProxy,
};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const MAX_REPLY_BYTES: u64 = 1024 * 1024;
const REFRESH_SKEW: i64 = 300;

struct ClientConfig {
    id: String,
    secret: String,
    key: String,
}

fn env_text(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value.trim().to_owned())),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(_) => bail!("OAuth 配置环境变量编码无效。"),
    }
}

#[derive(Clone, Copy)]
struct ClientProfile {
    key: &'static str,
    id_var: &'static str,
    secret_var: &'static str,
    bundled: Option<(&'static str, &'static str)>,
}

const fn bundled_pair(
    id: Option<&'static str>,
    secret: Option<&'static str>,
) -> Option<(&'static str, &'static str)> {
    let id = match id {
        Some(s) => s.trim_ascii(),
        None => "",
    };
    let secret = match secret {
        Some(s) => s.trim_ascii(),
        None => "",
    };
    match (id.is_empty(), secret.is_empty()) {
        (true, true) => None,
        (false, false) => Some((id, secret)),
        _ => panic!("构建参数不完整，每组预置 OAuth 客户端的 ID 和密钥必须成对提供。"),
    }
}

// The distribution opts in explicitly. Building on a machine with runtime
// overrides must never implicitly publish those overrides in the binary.
const OAUTH_CLIENTS: [ClientProfile; 2] = [
    ClientProfile {
        key: "custom",
        id_var: "ANTI_SWITCH_OAUTH_CLIENT_ID",
        secret_var: "ANTI_SWITCH_OAUTH_CLIENT_SECRET",
        bundled: bundled_pair(
            option_env!("ANTI_SWITCH_BUNDLED_OAUTH_CLIENT_ID"),
            option_env!("ANTI_SWITCH_BUNDLED_OAUTH_CLIENT_SECRET"),
        ),
    },
    ClientProfile {
        key: "antigravity_gcp",
        id_var: "ANTI_SWITCH_OAUTH_GCP_CLIENT_ID",
        secret_var: "ANTI_SWITCH_OAUTH_GCP_CLIENT_SECRET",
        bundled: bundled_pair(
            option_env!("ANTI_SWITCH_BUNDLED_OAUTH_GCP_CLIENT_ID"),
            option_env!("ANTI_SWITCH_BUNDLED_OAUTH_GCP_CLIENT_SECRET"),
        ),
    },
];

fn configured_clients(
    profiles: &[ClientProfile],
    read: impl Fn(&str) -> Result<Option<String>>,
) -> Result<Vec<ClientConfig>> {
    let mut clients = Vec::new();
    for profile in profiles {
        let id = read(profile.id_var)?;
        let secret = read(profile.secret_var)?;
        let pair = match (id.as_deref(), secret.as_deref()) {
            (None, None) => profile.bundled,
            (Some(id), Some(secret)) => Some((id, secret)),
            _ => {
                bail!("请同时设置 {} 和 {}。", profile.id_var, profile.secret_var);
            }
        };
        if let Some((id, secret)) = pair {
            if id.chars().any(char::is_control) || secret.chars().any(char::is_control) {
                bail!("OAuth 客户端配置包含控制字符。");
            }
            clients.push(ClientConfig {
                id: id.into(),
                secret: secret.into(),
                key: profile.key.into(),
            });
        }
    }
    if clients.is_empty() {
        bail!("当前安装缺少 RT 导入与续期所需的 OAuth 客户端配置。请使用发行方为此 RT 的授权来源配置的安装包。");
    }
    Ok(clients)
}

pub(crate) fn client_check() -> CheckItem {
    let (ok, detail) = match configured_clients(&OAUTH_CLIENTS, env_text) {
        Ok(clients) => {
            let names: Vec<_> = clients
                .iter()
                .map(|c| {
                    if c.key == "antigravity_gcp" {
                        "GCP"
                    } else {
                        "通用"
                    }
                })
                .collect();
            (true, format!("已配置{}客户端。", names.join("、")))
        }
        Err(error) => (false, error.to_string()),
    };
    CheckItem {
        name: "RT 导入配置".into(),
        ok,
        detail,
    }
}

fn choose_client<'a>(
    credential: &Credential,
    clients: &'a [ClientConfig],
) -> Result<&'a ClientConfig> {
    if credential.is_gcp_tos || credential.oauth_client_key.as_deref() == Some("antigravity_gcp") {
        if let Some(gcp) = clients
            .iter()
            .find(|client| client.key == "antigravity_gcp")
        {
            return Ok(gcp);
        }
    }
    clients
        .iter()
        .find(|client| client.key == "custom")
        .ok_or_else(|| anyhow!("此账号需要匹配的通用 OAuth 客户端，当前安装仅配置了 GCP 客户端。"))
}

fn needs_refresh_at(credential: &Credential, now: i64) -> bool {
    credential.access_token.is_empty() || credential.expires_at <= now.saturating_add(REFRESH_SKEW)
}

pub fn needs_refresh(credential: &Credential) -> bool {
    needs_refresh_at(credential, Utc::now().timestamp())
}

struct HttpReply {
    status: u16,
    body: Vec<u8>,
}

trait Transport {
    fn refresh(&self, client: &ClientConfig, refresh_token: &str) -> Result<HttpReply>;
    fn userinfo(&self, access_token: &str) -> Result<HttpReply>;
}

struct GoogleTransport {
    client: Client,
}

impl GoogleTransport {
    fn new(proxy: &RequestProxy) -> Result<Self> {
        let client = proxy
            .client_builder()?
            .user_agent(concat!("anti-switch-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| anyhow!("无法初始化 OAuth HTTPS 客户端。"))?;
        Ok(Self { client })
    }

    fn reply(response: reqwest::blocking::Response) -> Result<HttpReply> {
        let status = response.status().as_u16();
        if response
            .content_length()
            .is_some_and(|size| size > MAX_REPLY_BYTES)
        {
            bail!("OAuth 响应超过大小限制。");
        }
        let mut body = Vec::new();
        response
            .take(MAX_REPLY_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|_| anyhow!("读取 OAuth 响应失败。"))?;
        if body.len() as u64 > MAX_REPLY_BYTES {
            bail!("OAuth 响应超过大小限制。");
        }
        Ok(HttpReply { status, body })
    }
}

fn network_error(error: reqwest::Error) -> anyhow::Error {
    // Do not attach reqwest errors as a source: a future request URL could hold
    // sensitive query parameters, and upstream body snippets are never shown.
    if error.is_timeout() {
        anyhow!("OAuth 请求超时，请检查网络连接后重试。")
    } else {
        anyhow!("无法连接 Google OAuth 服务，请检查网络连接和请求代理设置。")
    }
}

impl Transport for GoogleTransport {
    fn refresh(&self, client: &ClientConfig, refresh_token: &str) -> Result<HttpReply> {
        let params = [
            ("client_id", client.id.as_str()),
            ("client_secret", client.secret.as_str()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ];
        Self::reply(
            self.client
                .post(TOKEN_URL)
                .form(&params)
                .send()
                .map_err(network_error)?,
        )
    }

    fn userinfo(&self, access_token: &str) -> Result<HttpReply> {
        Self::reply(
            self.client
                .get(USERINFO_URL)
                .bearer_auth(access_token)
                .send()
                .map_err(network_error)?,
        )
    }
}

fn decode_reply(reply: HttpReply, operation: &str) -> Result<Value> {
    if !(200..300).contains(&reply.status) {
        let body: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        let hint = match body.get("error").and_then(Value::as_str) {
            Some("invalid_grant") => {
                "Google 未接受这枚刷新令牌。请确认 RT 仍有效，且最初授权的客户端与当前配置匹配。"
            }
            Some("invalid_client" | "unauthorized_client") => {
                "OAuth 客户端不匹配，请检查客户端配置。"
            }
            Some("invalid_request") => "OAuth 请求未被接受，请检查导入凭据是否完整。",
            Some("temporarily_unavailable" | "server_error") => {
                "Google 服务暂时不可用，请稍后重试。"
            }
            Some("access_denied") => "该账号的授权被拒绝。",
            _ => "服务未返回可用结果，请稍后重试。",
        };
        bail!("{operation}失败（HTTP {}）：{hint}", reply.status);
    }
    serde_json::from_slice::<Value>(&reply.body)
        .map_err(|_| anyhow!("{operation}返回了无效 JSON。"))
}

fn response_text(value: &Value, key: &str) -> Result<Option<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() && !text.chars().any(char::is_control) => {
            Ok(Some(text.clone()))
        }
        _ => bail!("OAuth 响应中的 {key} 字段无效。"),
    }
}

fn apply_token_reply(
    credential: &Credential,
    now: i64,
    client: &ClientConfig,
    reply: &Value,
) -> Result<Credential> {
    let access = response_text(reply, "access_token")?
        .ok_or_else(|| anyhow!("OAuth 响应缺少 access_token。"))?;
    let seconds = reply
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|seconds| *seconds > 0 && *seconds <= 31_536_000)
        .ok_or_else(|| anyhow!("OAuth 响应中的 expires_in 字段无效。"))?;
    let expiry = now
        .checked_add(seconds)
        .ok_or_else(|| anyhow!("OAuth 过期时间超出范围。"))?;
    let mut next = credential.clone();
    next.access_token = access;
    next.expires_at = expiry;
    next.oauth_client_key = Some(client.key.clone());
    if let Some(refresh_token) = response_text(reply, "refresh_token")? {
        next.refresh_token = refresh_token;
    }
    if let Some(id_token) = response_text(reply, "id_token")? {
        if let Some(email) = email_from_id_token(&id_token) {
            if !next.email.is_empty() && !next.email.eq_ignore_ascii_case(&email) {
                bail!("刷新后的账号身份与已保存账号不一致，已停止切换。");
            }
            next.email = email;
        }
        next.id_token = Some(id_token);
    }
    validate_credential(&next)?;
    Ok(next)
}

fn refresh_at(
    credential: &Credential,
    offline: bool,
    now: i64,
    client: &ClientConfig,
    transport: &impl Transport,
) -> Result<Credential> {
    validate_credential(credential)?;
    if !needs_refresh_at(credential, now) {
        return Ok(credential.clone());
    }
    if offline {
        bail!("账号 Token 已过期或即将过期；离线模式无法刷新，请联网重试。");
    }
    let reply = decode_reply(
        transport.refresh(client, &credential.refresh_token)?,
        "刷新 Token",
    )?;
    let mut next = apply_token_reply(credential, now, client, &reply)?;
    if next.email.is_empty() {
        let user = decode_reply(transport.userinfo(&next.access_token)?, "读取账号身份")?;
        next.email = response_text(&user, "email")?
            .filter(|email| email.len() <= 320)
            .ok_or_else(|| anyhow!("Google 用户信息中缺少有效邮箱。"))?;
    }
    validate_credential(&next)?;
    Ok(next)
}

pub fn refresh_if_needed(credential: &Credential, offline: bool) -> Result<Credential> {
    refresh_if_needed_with_proxy(credential, offline, || Ok(RequestProxy::default()))
}

pub(crate) fn refresh_if_needed_with_proxy(
    credential: &Credential,
    offline: bool,
    proxy: impl FnOnce() -> Result<RequestProxy>,
) -> Result<Credential> {
    validate_credential(credential)?;
    let now = Utc::now().timestamp();
    if !needs_refresh_at(credential, now) {
        return Ok(credential.clone());
    }
    if offline {
        bail!("账号 Token 已过期或即将过期；离线模式无法刷新，请联网重试。");
    }
    let proxy = proxy()?;
    let clients = configured_clients(&OAUTH_CLIENTS, env_text)?;
    let client = choose_client(credential, &clients)?;
    let transport = GoogleTransport::new(&proxy)?;
    refresh_at(credential, offline, now, client, &transport)
}

fn import_seed(refresh_token: String) -> Credential {
    Credential {
        access_token: String::new(),
        refresh_token,
        expires_at: 0,
        email: String::new(),
        id_token: None,
        auth_method: "consumer".into(),
        oauth_client_key: None,
        project_id: None,
        is_gcp_tos: false,
    }
}

fn normalized_refresh_token(input: &str) -> Result<String> {
    let tokens = parse_refresh_tokens(input)?;
    if tokens.len() != 1 || tokens[0] != input.trim() {
        bail!("账号验证需要一个完整的 Refresh Token，不能包含其他文本或多个 RT。");
    }
    tokens
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("没有可验证的 Refresh Token。"))
}

fn can_try_next_import_client(reply: &HttpReply) -> bool {
    if !matches!(reply.status, 400 | 401 | 403) {
        return false;
    }
    let body: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    // Google may report invalid_grant when the token belongs to the other
    // installed-app OAuth client. Retry only another configured client.
    matches!(
        body.get("error").and_then(Value::as_str),
        Some("invalid_client" | "unauthorized_client" | "invalid_grant")
    )
}

fn authoritative_email(user: &Value) -> Result<String> {
    if user.get("error").is_some_and(|value| !value.is_null()) {
        bail!("Google 用户信息返回了错误，已停止导入。");
    }
    let email = response_text(user, "email")?
        .filter(|email| crate::account::is_email(email))
        .ok_or_else(|| anyhow!("Google 用户信息中缺少有效邮箱，已停止导入。"))?;
    match user
        .get("verified_email")
        .or_else(|| user.get("email_verified"))
    {
        None | Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => bail!("Google 未确认该邮箱的归属，已停止导入。"),
        Some(_) => bail!("Google 用户信息中的邮箱验证字段无效。"),
    }
    Ok(email)
}

fn validate_refresh_token_at(
    input: &str,
    now: i64,
    clients: &[ClientConfig],
    transport: &impl Transport,
) -> Result<Credential> {
    let refresh_token = normalized_refresh_token(input)?;
    let seed = import_seed(refresh_token);
    for (index, client) in clients.iter().enumerate() {
        let response = transport.refresh(client, &seed.refresh_token)?;
        if index + 1 < clients.len() && can_try_next_import_client(&response) {
            continue;
        }
        let reply = decode_reply(response, "验证 Refresh Token")?;
        if reply.get("error").is_some_and(|value| !value.is_null()) {
            bail!("Google 返回了错误的 OAuth 响应，已停止导入。");
        }
        if response_text(&reply, "token_type")?
            .is_some_and(|kind| !kind.eq_ignore_ascii_case("Bearer"))
        {
            bail!("Google 返回了不支持的 Token 类型，已停止导入。");
        }
        let mut credential = apply_token_reply(&seed, now, client, &reply)?;
        // A decoded id_token is display metadata, not an authoritative identity
        // lookup. Always fetch userinfo before admitting a pasted RT to storage.
        let user = decode_reply(
            transport.userinfo(&credential.access_token)?,
            "读取账号身份",
        )?;
        let email = authoritative_email(&user)?;
        if !credential.email.is_empty() && !credential.email.eq_ignore_ascii_case(&email) {
            bail!("Google 返回的账号身份不一致，已停止导入。");
        }
        credential.email = email;
        credential.is_gcp_tos = client.key == "antigravity_gcp";
        validate_credential(&credential)?;
        return Ok(credential);
    }
    bail!("没有可用的 OAuth 客户端，无法验证 Refresh Token。")
}

/// Validate a directly pasted RT using Google token exchange and userinfo.
/// This function neither writes the account store nor changes client login state.
pub fn validate_refresh_token(rt: &str) -> Result<Credential> {
    validate_refresh_token_with_proxy(rt, &RequestProxy::default())
}

pub(crate) fn validate_refresh_token_with_proxy(
    rt: &str,
    proxy: &RequestProxy,
) -> Result<Credential> {
    let normalized = normalized_refresh_token(rt)?;
    let clients = configured_clients(&OAUTH_CLIENTS, env_text)?;
    let transport = GoogleTransport::new(proxy)?;
    validate_refresh_token_at(&normalized, Utc::now().timestamp(), &clients, &transport)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::parse_credential;
    use serde_json::json;
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };

    struct FakeTransport {
        status: u16,
        body: Value,
        calls: Cell<u32>,
        fail: bool,
    }
    impl Transport for FakeTransport {
        fn refresh(&self, _: &ClientConfig, _: &str) -> Result<HttpReply> {
            self.calls.set(self.calls.get() + 1);
            if self.fail {
                bail!("模拟传输失败");
            }
            Ok(HttpReply {
                status: self.status,
                body: serde_json::to_vec(&self.body).unwrap(),
            })
        }
        fn userinfo(&self, _: &str) -> Result<HttpReply> {
            self.calls.set(self.calls.get() + 1);
            Ok(HttpReply {
                status: 200,
                body: br#"{"email":"imported@example.test"}"#.to_vec(),
            })
        }
    }

    fn sample(expiry: i64) -> Credential {
        parse_credential(&json!({"access_token":"fixture-old-access", "refresh_token":"fixture-refresh", "expires_at":expiry, "email":"user@example.test"})).unwrap()
    }
    fn transport() -> FakeTransport {
        FakeTransport {
            status: 200,
            body: json!({"access_token":"fixture-new-access","expires_in":3600}),
            calls: Cell::new(0),
            fail: false,
        }
    }
    fn config() -> ClientConfig {
        ClientConfig {
            id: "fixture-id".into(),
            secret: "fixture-client-secret".into(),
            key: "test".into(),
        }
    }

    #[test]
    fn fresh_and_offline_credentials_never_invoke_transport() {
        let fake = transport();
        let credential = sample(10_000);
        let refreshed = refresh_at(&credential, true, 1_000, &config(), &fake).unwrap();
        assert_eq!(refreshed.access_token, "fixture-old-access");
        assert!(refresh_at(&credential, true, 9_800, &config(), &fake).is_err());
        assert_eq!(fake.calls.get(), 0);
    }

    #[test]
    fn refresh_updates_expiry_and_keeps_refresh_when_not_rotated() {
        let fake = transport();
        let credential = sample(900);
        let result = refresh_at(&credential, false, 1_000, &config(), &fake).unwrap();
        assert_eq!(result.expires_at, 4_600);
        assert_eq!(result.access_token, "fixture-new-access");
        assert_eq!(result.refresh_token, credential.refresh_token);
        assert_eq!(credential.access_token, "fixture-old-access");
        assert_eq!(fake.calls.get(), 1);
    }

    #[test]
    fn refresh_token_rotation_is_preserved() {
        let mut fake = transport();
        fake.body["refresh_token"] = json!("fixture-rotated");
        let result = refresh_at(&sample(1), false, 1_000, &config(), &fake).unwrap();
        assert_eq!(result.refresh_token, "fixture-rotated");
    }

    #[test]
    fn http_and_json_errors_never_echo_upstream_secrets() {
        for (status, body) in [
            (
                400,
                json!({"error":"invalid_grant", "error_description":"fixture-private-access"}),
            ),
            (500, json!({"error":"fixture-private-refresh"})),
            (
                200,
                json!({"access_token":"fixture-private-access","expires_in":"fixture-private-refresh"}),
            ),
        ] {
            let fake = FakeTransport {
                status,
                body,
                calls: Cell::new(0),
                fail: false,
            };
            let error = refresh_at(&sample(1), false, 1_000, &config(), &fake)
                .err()
                .unwrap();
            assert!(!format!("{error:#}").contains("fixture-private"));
        }
    }

    #[test]
    fn incomplete_or_empty_success_response_is_rejected() {
        for body in [
            json!({}),
            json!({"access_token":"","expires_in":3600}),
            json!({"access_token":"a","expires_in":0}),
            json!({"access_token":"a","expires_in":3600,"refresh_token":""}),
        ] {
            let fake = FakeTransport {
                status: 200,
                body,
                calls: Cell::new(0),
                fail: false,
            };
            assert!(refresh_at(&sample(1), false, 1_000, &config(), &fake).is_err());
        }
    }

    #[test]
    fn refresh_only_import_looks_up_identity_after_refresh() {
        let fake = transport();
        let credential =
            parse_credential(&json!({"refresh_token":"fixture-import-refresh"})).unwrap();
        let result = refresh_at(&credential, false, 1_000, &config(), &fake).unwrap();
        assert_eq!(result.email, "imported@example.test");
        assert_eq!(fake.calls.get(), 2);
    }

    #[test]
    fn response_with_different_identity_is_rejected() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let mut fake = transport();
        let payload = URL_SAFE_NO_PAD.encode(br#"{"email":"other@example.test"}"#);
        fake.body["id_token"] = json!(format!("header.{payload}.signature"));
        assert!(refresh_at(&sample(1), false, 1_000, &config(), &fake).is_err());
    }

    fn unbundled_profiles() -> [ClientProfile; 2] {
        OAUTH_CLIENTS.map(|profile| ClientProfile {
            bundled: None,
            ..profile
        })
    }

    fn fixture_clients(generic: bool, gcp: bool) -> Vec<ClientConfig> {
        configured_clients(&unbundled_profiles(), |name| {
            let enabled = if name.contains("_GCP_") { gcp } else { generic };
            Ok(enabled.then(|| format!("fixture-{name}")))
        })
        .unwrap()
    }

    #[test]
    fn requires_a_complete_local_pair_without_disclosing_values() {
        let profiles = unbundled_profiles();
        let missing = configured_clients(&profiles, |_| Ok(None))
            .err()
            .unwrap()
            .to_string();
        assert!(missing.contains("当前安装缺少 RT 导入"));
        for profile in profiles {
            for var in [profile.id_var, profile.secret_var] {
                let error = configured_clients(&profiles, |name| {
                    Ok((name == var).then(|| "private-marker".into()))
                })
                .err()
                .unwrap()
                .to_string();
                assert!(error.contains(profile.id_var) && error.contains(profile.secret_var));
                assert!(!error.contains("private-marker"));
            }
        }
        assert!(configured_clients(&profiles, |_| Ok(Some("invalid\rvalue".into()))).is_err());
    }

    #[test]
    fn runtime_overrides_are_complete_and_scoped_to_their_profile() {
        let mut profiles = unbundled_profiles();
        profiles[0].bundled = Some(("fixture-standard", "fixture-standard-secret"));
        profiles[1].bundled = Some(("fixture-gcp", "fixture-gcp-secret"));
        let clients = configured_clients(&profiles, |var| {
            Ok(match var {
                "ANTI_SWITCH_OAUTH_CLIENT_ID" => Some("fixture-override".into()),
                "ANTI_SWITCH_OAUTH_CLIENT_SECRET" => Some("fixture-override-secret".into()),
                _ => None,
            })
        })
        .unwrap();
        assert_eq!(clients[0].id, "fixture-override");
        assert_eq!(clients[0].secret, "fixture-override-secret");
        assert_eq!(clients[1].id, "fixture-gcp");
        assert_eq!(clients[1].secret, "fixture-gcp-secret");
        let partial = configured_clients(&profiles, |var| {
            Ok((var == profiles[0].id_var).then(|| "private-marker".into()))
        });
        let error = partial.err().unwrap().to_string();
        assert!(error.contains("请同时设置") && !error.contains("private-marker"));
    }

    #[test]
    fn selects_locally_configured_clients_for_existing_accounts() {
        let both = fixture_clients(true, true);
        let mut credential = sample(1);
        for key in [
            None,
            Some("antigravity_personal"),
            Some("antigravity_enterprise"),
            Some("custom"),
        ] {
            credential.oauth_client_key = key.map(str::to_owned);
            assert_eq!(choose_client(&credential, &both).unwrap().key, "custom");
            assert!(choose_client(&credential, &fixture_clients(false, true)).is_err());
        }
        credential.oauth_client_key = Some("antigravity_gcp".into());
        assert_eq!(
            choose_client(&credential, &both).unwrap().key,
            "antigravity_gcp"
        );
        assert_eq!(
            choose_client(&credential, &fixture_clients(true, false))
                .unwrap()
                .key,
            "custom"
        );
        credential.oauth_client_key = None;
        credential.is_gcp_tos = true;
        assert_eq!(
            choose_client(&credential, &both).unwrap().key,
            "antigravity_gcp"
        );
    }

    #[test]
    fn failed_request_keeps_input_credentials_unchanged() {
        let mut fake = transport();
        fake.fail = true;
        let original = sample(1);
        assert!(refresh_at(&original, false, 1_000, &config(), &fake).is_err());
        assert_eq!(original.access_token, "fixture-old-access");
        assert_eq!(original.refresh_token, "fixture-refresh");
    }
    struct RtImportTransport {
        responses: RefCell<VecDeque<HttpReply>>,
        user_status: u16,
        user: Value,
        clients: RefCell<Vec<String>>,
        user_access_tokens: RefCell<Vec<String>>,
        fail_refresh: bool,
    }

    impl RtImportTransport {
        fn new(reply: Value, user: Value) -> Self {
            Self {
                responses: RefCell::new(VecDeque::from([HttpReply {
                    status: 200,
                    body: serde_json::to_vec(&reply).unwrap(),
                }])),
                user_status: 200,
                user,
                clients: RefCell::new(Vec::new()),
                user_access_tokens: RefCell::new(Vec::new()),
                fail_refresh: false,
            }
        }
    }

    impl Transport for RtImportTransport {
        fn refresh(&self, client: &ClientConfig, _: &str) -> Result<HttpReply> {
            self.clients.borrow_mut().push(client.key.clone());
            if self.fail_refresh {
                bail!("模拟 OAuth 连接失败。");
            }
            self.responses
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| anyhow!("模拟 OAuth 响应耗尽。"))
        }

        fn userinfo(&self, access_token: &str) -> Result<HttpReply> {
            self.user_access_tokens
                .borrow_mut()
                .push(access_token.to_owned());
            Ok(HttpReply {
                status: self.user_status,
                body: serde_json::to_vec(&self.user).unwrap(),
            })
        }
    }

    fn jwt_for(email: &str) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let payload = URL_SAFE_NO_PAD.encode(json!({"email": email}).to_string());
        format!("header.{payload}.signature")
    }

    #[test]
    fn rt_import_always_fetches_authoritative_userinfo_even_with_jwt_email() {
        let token = jwt_for("User@Example.test");
        let fake = RtImportTransport::new(
            json!({"access_token":"fixture-import-access", "expires_in":3600,"id_token":token}),
            json!({"email":"user@example.test","verified_email":true}),
        );
        let credential =
            validate_refresh_token_at("1//fixture_input", 1_000, &[config()], &fake).unwrap();
        assert_eq!(credential.email, "user@example.test");
        assert_eq!(credential.expires_at, 4_600);
        assert_eq!(credential.refresh_token, "1//fixture_input");
        assert_eq!(credential.oauth_client_key.as_deref(), Some("test"));
        assert_eq!(credential.id_token.as_deref(), Some(token.as_str()));
        assert_eq!(fake.clients.borrow().len(), 1);
        assert_eq!(
            *fake.user_access_tokens.borrow(),
            vec!["fixture-import-access"]
        );
    }

    #[test]
    fn rt_import_preserves_rotation_and_accepts_missing_verification_flag() {
        let fake = RtImportTransport::new(
            json!({"access_token":"fixture-import-access","refresh_token":"1//fixture_rotated","expires_in":3600}),
            json!({"email":"user@example.test"}),
        );
        let credential =
            validate_refresh_token_at("1//fixture_input", 1_000, &[config()], &fake).unwrap();
        assert_eq!(credential.refresh_token, "1//fixture_rotated");
        assert_eq!(credential.email, "user@example.test");
        assert_eq!(fake.user_access_tokens.borrow().len(), 1);
    }

    #[test]
    fn rt_import_rejects_failed_unverified_or_invalid_userinfo_without_leaking() {
        for (status, user) in [
            (401, json!({"error":"import_private_marker"})),
            (200, json!({})),
            (
                200,
                json!({"email":"user@example.test","verified_email":false}),
            ),
            (200, json!({"email":"user@@example.test"})),
            (
                200,
                json!({"email":"user@example.test","error":"import_private_marker"}),
            ),
            (
                200,
                json!({"email":"user@example.test","verified_email":"import_private_marker"}),
            ),
        ] {
            let mut fake = RtImportTransport::new(
                json!({"access_token":"fixture-import-access","expires_in":3600}),
                user,
            );
            fake.user_status = status;
            let error = validate_refresh_token_at("1//fixture_input", 1_000, &[config()], &fake)
                .err()
                .unwrap();
            assert!(!format!("{error:#}").contains("import_private_marker"));
            assert_eq!(fake.user_access_tokens.borrow().len(), 1);
        }
    }

    #[test]
    fn rt_import_rejects_identity_conflict_after_querying_userinfo() {
        let fake = RtImportTransport::new(
            json!({"access_token":"fixture-import-access","expires_in":3600,"id_token":jwt_for("other@example.test")}),
            json!({"email":"user@example.test","verified_email":true}),
        );
        assert!(validate_refresh_token_at("1//fixture_input", 1_000, &[config()], &fake).is_err());
        assert_eq!(fake.user_access_tokens.borrow().len(), 1);
    }

    #[test]
    fn fresh_store_imports_and_saves_an_rt_using_only_a_bundled_client() {
        use crate::{
            model::{AppConfig, DesktopMode, KeyringMode},
            service::Service,
        };

        let temp = crate::test_support::temp_dir();
        let service = Service::new(AppConfig {
            data_dir: temp.path().join("store"),
            gemini_dir: temp.path().join("gemini"),
            config_dir: temp.path().join("config"),
            db_path: None,
            keyring: KeyringMode::Off,
            desktop_mode: DesktopMode::Auto,
        });
        let mut profiles = unbundled_profiles();
        profiles[0].bundled = Some(("fixture-client-id", "fixture-client-secret"));
        let clients = configured_clients(&profiles, |_| Ok(None)).unwrap();
        let transport = RtImportTransport::new(
            json!({"access_token":"fixture-access","expires_in":3600}),
            json!({"email":"rt@example.test","verified_email":true}),
        );
        let report = service
            .import_rt_using("1//fixture-rt", None, false, false, |rt| {
                validate_refresh_token_at(rt, Utc::now().timestamp(), &clients, &transport)
            })
            .unwrap();

        assert_eq!(report.added, ["rt@example.test"]);
        assert_eq!(service.list().unwrap()[0].email, "rt@example.test");
        assert_eq!(transport.clients.into_inner(), ["custom"]);
        assert!(!service.config().gemini_dir.exists());
        assert!(!service.config().config_dir.exists());
    }

    #[test]
    fn rt_import_tries_gcp_only_for_known_client_mismatch() {
        let mut profiles = unbundled_profiles();
        profiles[0].bundled = Some(("fixture-standard", "fixture-standard-secret"));
        profiles[1].bundled = Some(("fixture-gcp", "fixture-gcp-secret"));
        let clients = configured_clients(&profiles, |_| Ok(None)).unwrap();
        let fake = RtImportTransport::new(
            json!({"access_token":"fixture-gcp-access","expires_in":3600}),
            json!({"email":"user@example.test"}),
        );
        fake.responses.borrow_mut().push_front(HttpReply {
            status: 400,
            body: br#"{"error":"invalid_grant","error_description":"private-server-detail"}"#
                .to_vec(),
        });
        let credential =
            validate_refresh_token_at("1//fixture_gcp", 1_000, &clients, &fake).unwrap();
        assert_eq!(*fake.clients.borrow(), vec!["custom", "antigravity_gcp"]);
        assert_eq!(
            credential.oauth_client_key.as_deref(),
            Some("antigravity_gcp")
        );
        assert_eq!(
            choose_client(&credential, &clients).unwrap().id,
            "fixture-gcp"
        );
        assert!(credential.is_gcp_tos);
        assert_eq!(fake.user_access_tokens.borrow().len(), 1);
        let mut unavailable = RtImportTransport::new(json!({"error":"server_error"}), json!({}));
        unavailable.responses.get_mut().front_mut().unwrap().status = 503;
        let error = validate_refresh_token_at("1//fixture_input", 1_000, &clients, &unavailable)
            .err()
            .unwrap();
        assert!(!format!("{error:#}").contains("1//fixture_input"));
        assert_eq!(unavailable.clients.borrow().len(), 1);
        assert!(unavailable.user_access_tokens.borrow().is_empty());
    }

    #[test]
    fn rt_import_override_does_not_fallback_and_bad_input_makes_no_request() {
        let clients = fixture_clients(true, false);
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].key, "custom");
        let mut fake = RtImportTransport::new(json!({"error":"invalid_client"}), json!({}));
        fake.responses.get_mut().front_mut().unwrap().status = 400;
        assert!(
            validate_refresh_token_at("extra 1//fixture_input", 1_000, &clients, &fake).is_err()
        );
        assert!(fake.clients.borrow().is_empty());
        assert!(validate_refresh_token_at("1//fixture_input", 1_000, &clients, &fake).is_err());
        assert_eq!(*fake.clients.borrow(), vec!["custom"]);
        assert!(fake.user_access_tokens.borrow().is_empty());
    }

    #[test]
    fn rt_import_rejects_exchange_failures_before_reading_identity() {
        for reply in [
            json!({}),
            json!({"access_token":"fixture-import-access","expires_in":3600,"error":"private-error"}),
            json!({"access_token":"fixture-import-access","expires_in":0}),
            json!({"access_token":"fixture-import-access","expires_in":3600,"token_type":"Unsupported"}),
        ] {
            let fake = RtImportTransport::new(reply, json!({"email":"user@example.test"}));
            assert!(
                validate_refresh_token_at("1//fixture_input", 1_000, &[config()], &fake).is_err()
            );
            assert!(fake.user_access_tokens.borrow().is_empty());
        }
        let mut fake = RtImportTransport::new(json!({}), json!({}));
        fake.fail_refresh = true;
        assert!(validate_refresh_token_at("1//fixture_input", 1_000, &[config()], &fake).is_err());
        assert!(fake.user_access_tokens.borrow().is_empty());
    }
}
