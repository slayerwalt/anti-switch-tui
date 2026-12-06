//! Read-only quota metadata and an explicitly requested, single model probe.
//! Protocol reference: local Antigravity-Manager v5.0.4 modules/quota.rs.

use std::{
    io::Read,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Map, Value};

use crate::{model::Credential, network::RequestProxy};

const DAILY: &str = "https://daily-cloudcode-pa.googleapis.com";
const SANDBOX: &str = "https://daily-cloudcode-pa.sandbox.googleapis.com";
const PROBE_URL: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent";
// Keep the locally inspected upstream version / CL / platform tuple together.
// This static compatibility baseline performs no remote version discovery.
const UPSTREAM_UA: &str =
    "antigravity/hub/2.33.0 (aidev_client; os_type=windows; arch=amd64; cl=1023160026)";
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_MODEL_ID: usize = 128;
const MAX_MODELS: usize = 512;
const MAX_GROUPS: usize = 64;
const MAX_BUCKETS: usize = 512;
const OPERATIONS: [&str; 3] = [
    "loadCodeAssist",
    "fetchAvailableModels",
    "retrieveUserQuotaSummary",
];
static PROBE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    AuthRequired,
    ValidationRequired,
    Forbidden,
    RateLimited,
    NetworkError,
    ServiceError,
    InvalidResponse,
    #[default]
    Unknown,
}
impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "成功",
            Self::AuthRequired => "需要重新认证",
            Self::ValidationRequired => "需要账号验证",
            Self::Forbidden => "访问被拒绝",
            Self::RateLimited => "请求限流",
            Self::NetworkError => "网络异常",
            Self::ServiceError => "服务异常",
            Self::InvalidResponse => "响应无效",
            Self::Unknown => "状态未知",
        }
    }
}

fn valid_fraction(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}
fn serialize_fraction<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    if value.is_some_and(|fraction| !valid_fraction(fraction)) {
        return Err(serde::ser::Error::custom("额度比例无效"));
    }
    value.serialize(serializer)
}
fn deserialize_fraction<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<f64>, D::Error> {
    let value = Option::<f64>::deserialize(deserializer)?;
    if value.is_some_and(|fraction| !valid_fraction(fraction)) {
        return Err(serde::de::Error::custom("额度比例无效"));
    }
    Ok(value)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelQuota {
    pub id: String,
    pub display_name: String,
    #[serde(
        serialize_with = "serialize_fraction",
        deserialize_with = "deserialize_fraction"
    )]
    pub remaining_fraction: Option<f64>,
    pub reset_time: Option<String>,
    pub disabled: bool,
}

impl ModelQuota {
    pub(crate) fn label(&self) -> String {
        let name = display_text(&self.display_name, 160);
        if name.is_empty() {
            self.display_id()
        } else {
            name
        }
    }

    pub(crate) fn display_id(&self) -> String {
        display_text(&self.id, MAX_MODEL_ID)
    }

    pub(crate) fn display_reset(&self) -> String {
        reset_time(self.reset_time.as_deref())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaBucket {
    pub id: String,
    pub window: String,
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_estimate: Option<crate::weekly::WeeklyEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_pending: Option<crate::weekly::WeeklyPending>,
    #[serde(
        serialize_with = "serialize_fraction",
        deserialize_with = "deserialize_fraction"
    )]
    pub remaining_fraction: Option<f64>,
    pub reset_time: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuotaWindow {
    FiveHours,
    Weekly,
}

impl QuotaWindow {
    pub(crate) fn from_label(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        match name
            .strip_prefix("quota_window_")
            .or_else(|| name.strip_prefix("window_"))
            .unwrap_or(&name)
        {
            "5h" | "5_hour" | "5_hours" | "five_hour" | "five_hours" | "5 hours" => {
                Some(Self::FiveHours)
            }
            "weekly" | "week" | "7d" | "7_days" | "7 days" => Some(Self::Weekly),
            _ => None,
        }
    }
}

impl QuotaBucket {
    pub(crate) fn period(&self) -> Option<QuotaWindow> {
        let declared = QuotaWindow::from_label(&self.window).or_else(|| {
            self.window
                .to_ascii_lowercase()
                .contains("week")
                .then_some(QuotaWindow::Weekly)
        });
        let id = self.id.trim().to_ascii_lowercase();
        let from_id = if id.contains("weekly") {
            Some(QuotaWindow::Weekly)
        } else {
            QuotaWindow::from_label(id.rsplit('-').next().unwrap_or(&id))
        };
        match (declared, from_id) {
            (Some(a), Some(b)) if a != b => None,
            _ => declared.or(from_id),
        }
    }

    pub fn is_weekly(&self) -> bool {
        self.period() == Some(QuotaWindow::Weekly)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaGroup {
    pub name: String,
    pub buckets: Vec<QuotaBucket>,
}

impl QuotaGroup {
    pub(crate) fn weekly_buckets(&self) -> impl Iterator<Item = &QuotaBucket> {
        self.buckets.iter().filter(|b| b.is_weekly() && !b.disabled)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointResult {
    pub operation: String,
    pub status: CheckStatus,
    pub detail: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeResult {
    pub checked_at: i64,
    pub model: String,
    pub status: CheckStatus,
    pub detail: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountCheck {
    pub checked_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<i64>,
    pub tier: Option<String>,
    pub project_id: Option<String>,
    pub models: Vec<ModelQuota>,
    pub groups: Vec<QuotaGroup>,
    pub endpoints: Vec<EndpointResult>,
    pub probe: Option<ProbeResult>,
}

impl AccountCheck {
    pub fn quota_label(&self) -> &'static str {
        let good = self
            .endpoints
            .iter()
            .filter(|item| item.status == CheckStatus::Ok)
            .count();
        if self.endpoints.is_empty() {
            "未查询"
        } else if good == self.endpoints.len() {
            "查询成功"
        } else if good == 0 {
            "查询失败"
        } else {
            "部分失败"
        }
    }
    pub fn has_failures(&self) -> bool {
        self.endpoints
            .iter()
            .any(|item| item.status != CheckStatus::Ok)
            || self
                .probe
                .as_ref()
                .is_some_and(|probe| probe.status != CheckStatus::Ok)
    }
    pub fn summary(&self) -> String {
        format!(
            "额度：{}；上次实测：{}",
            self.quota_label(),
            self.probe
                .as_ref()
                .map(|probe| probe.status.label())
                .unwrap_or("未检测")
        )
    }
    pub(crate) fn weekly_buckets(&self) -> impl Iterator<Item = (&QuotaGroup, &QuotaBucket)> {
        self.groups
            .iter()
            .flat_map(|group| group.weekly_buckets().map(move |bucket| (group, bucket)))
    }

    pub fn weekly_detail(&self) -> String {
        let mut lines = Vec::new();
        for (group, b) in self.weekly_buckets() {
            lines.push(format!(
                "{} [{}]  剩余 {}  重置 {}",
                display_text(&group.name, 160),
                display_text(&b.id, 128),
                percentage(b.remaining_fraction),
                reset_time(b.reset_time.as_deref())
            ));
            match (&b.weekly_estimate, b.weekly_pending) {
                (Some(e), _) => {
                    let (total, left) = match (e.total_usd, e.remaining_usd) {
                        (Some(total), Some(left)) => (usd(total), usd(left)),
                        _ => Default::default(),
                    };
                    lines.push(format!(
                        "  整周 ≈ {total}{} Token",
                        token_amount(e.total_tokens)
                    ));
                    lines.push(format!(
                        "  剩余 ≈ {left}{} Token",
                        token_amount(e.remaining_tokens)
                    ));
                    lines.push(format!(
                        "  依据：{} 次请求，用掉 {:.1}%",
                        e.observed_requests,
                        e.observed_fraction * 100.0
                    ));
                }
                (None, Some(pending)) => lines.push(format!("  {}", pending.label())),
                (None, None) => lines.push("  尚未估算".into()),
            }
        }
        if lines.is_empty() {
            lines.push("暂无周额度数据".into());
        }
        lines.join("\n")
    }
    pub fn detail(&self) -> String {
        let mut lines = vec![
            format!("查询时间：{}", checked_time(self.checked_at)),
            format!("查询状态：{}", self.quota_label()),
            format!(
                "上游订阅档位：{}",
                self.tier
                    .as_deref()
                    .map(|v| display_text(v, 160))
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "未知（上游未披露）".into())
            ),
            format!(
                "项目：{}",
                self.project_id
                    .as_deref()
                    .map(|v| display_text(v, 160))
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "未返回".into())
            ),
            "".into(),
            "查询接口：".into(),
        ];
        if self.endpoints.is_empty() {
            lines.push("  尚未查询。".into());
        }
        for item in &self.endpoints {
            lines.push(format!(
                "  {}：{}；{}",
                display_text(&item.operation, 64),
                item.status.label(),
                display_text(&item.detail, 240)
            ));
        }
        lines.extend(["".into(), "周额度估算".into(), self.weekly_detail()]);
        lines.extend(["".into(), "模型原始额度（目录存在不代表能够推理）：".into()]);
        if self.models.is_empty() {
            lines.push("  未取得模型额度，状态未知。".into());
        }
        for model in &self.models {
            lines.push(format!(
                "  {} [{}]：剩余 {}；重置 {}{}",
                model.label(),
                model.display_id(),
                percentage(model.remaining_fraction),
                model.display_reset(),
                if model.disabled {
                    "；上游标记禁用"
                } else {
                    ""
                }
            ));
        }
        lines.extend(["".into(), "分组原始额度（不推测模型与分组的映射）：".into()]);
        if self.groups.is_empty() {
            lines.push("  未取得分组额度，状态未知。".into());
        }
        for group in &self.groups {
            lines.push(format!(
                "  {}",
                if group.name.is_empty() {
                    "未命名分组".into()
                } else {
                    display_text(&group.name, 160)
                }
            ));
            if group.buckets.is_empty() {
                lines.push("    无额度桶，状态未知。".into());
            }
            for bucket in &group.buckets {
                lines.push(format!(
                    "    {} / {}：剩余 {}；重置 {}",
                    if bucket.id.is_empty() {
                        "未返回桶 ID".into()
                    } else {
                        display_text(&bucket.id, 128)
                    },
                    if bucket.window.is_empty() {
                        "未知窗口".into()
                    } else {
                        display_text(&bucket.window, 96)
                    },
                    percentage(bucket.remaining_fraction),
                    reset_time(bucket.reset_time.as_deref())
                ));
            }
        }
        lines.push(String::new());
        match &self.probe {
            None => lines.push("上次实测：未检测。额度元数据查询成功不代表模型推理成功。".into()),
            Some(probe) => {
                lines.push(format!("上次实测时间：{}", checked_time(probe.checked_at)));
                lines.push(format!(
                    "上次实测模型：{}",
                    display_text(&probe.model, MAX_MODEL_ID)
                ));
                lines.push(format!(
                    "上次实测结果：{}；{}",
                    probe.status.label(),
                    display_text(&probe.detail, 240)
                ));
                lines.push("该结果只对应上述时间与模型，不代表其他模型当前可用。".into());
            }
        }
        lines.join("\n")
    }
}

fn checked_time(value: i64) -> String {
    DateTime::<Utc>::from_timestamp(value, 0)
        .filter(|_| value > 0)
        .map(|date| date.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "未知".into())
}
fn token_amount(tokens: u64) -> String {
    let millions = tokens as f64 / 1_000_000.0;
    match tokens {
        0..10_000_000 => format!("{millions:.2}M"),
        10_000_000..100_000_000 => format!("{millions:.1}M"),
        _ => format!("{millions:.0}M"),
    }
}
/// Reference dollars with a trailing separator, ready to precede tokens.
fn usd(value: f64) -> String {
    if value >= 10.0 {
        format!("${value:.0} / ")
    } else {
        format!("${value:.2} / ")
    }
}
pub(crate) fn reset_time(value: Option<&str>) -> String {
    value
        .filter(|text| !text.trim().is_empty())
        .map(|text| {
            DateTime::parse_from_rfc3339(text)
                .map(|date| {
                    date.with_timezone(&Utc)
                        .format("%Y-%m-%d %H:%M:%S UTC")
                        .to_string()
                })
                .unwrap_or_else(|_| display_text(text, 96))
        })
        .unwrap_or_else(|| "未知".into())
}
pub(crate) fn percentage(value: Option<f64>) -> String {
    match value.filter(|v| valid_fraction(*v)) {
        None => "未知".into(),
        Some(0.0) => "0.0%".into(),
        Some(value) if value < 0.001 => "<0.1%".into(),
        Some(value) => format!("{:.1}%", value * 100.0),
    }
}

fn hide_token_patterns(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::new();
    let mut copied = 0;
    let mut cursor = 0;
    while cursor < bytes.len() {
        let prefix = if bytes[cursor..].starts_with(b"1//") {
            3
        } else if bytes[cursor..].starts_with(b"ya29.") {
            5
        } else {
            0
        };
        if prefix == 0 {
            cursor += 1;
            continue;
        }
        let mut end = cursor + prefix;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        if end == cursor + prefix {
            cursor += prefix;
            continue;
        }
        result.push_str(&text[copied..cursor]);
        result.push_str("[凭据已隐藏]");
        copied = end;
        cursor = end;
    }
    result.push_str(&text[copied..]);
    result
}
fn display_text(text: &str, limit: usize) -> String {
    let redacted = hide_token_patterns(text);
    let cleaned: String = redacted.chars().map(|c| {
        if c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') { ' ' } else { c }
    }).collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_owned();
    }
    let mut bounded: String = trimmed.chars().take(limit.saturating_sub(1)).collect();
    bounded.push('…');
    bounded
}
fn safe_remote(text: &str, credential: &Credential, limit: usize) -> String {
    let mut safe = text.to_owned();
    let mut secrets: Vec<&str> = [
        Some(credential.access_token.as_str()),
        Some(credential.refresh_token.as_str()),
        credential.id_token.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|secret| !secret.is_empty())
    .collect();
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in secrets {
        safe = safe.replace(secret, "[凭据已隐藏]");
    }
    display_text(&safe, limit)
}
fn safe_project(value: Option<&str>, credential: &Credential) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty()
        || raw.len() > 160
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
    {
        return None;
    }
    (safe_remote(raw, credential, 160) == raw).then(|| raw.to_owned())
}

pub fn validate_probe_model(model: &str) -> Result<()> {
    if model.is_empty()
        || model.len() > MAX_MODEL_ID
        || model.trim() != model
        || model.contains("//")
        || model.starts_with("ya29.")
        || !model.as_bytes()[0].is_ascii_alphanumeric()
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
    {
        bail!("模型 ID 无效；请输入不超过 128 字节的明确模型名称，不能包含空白或控制字符。");
    }
    Ok(())
}

struct RawReply {
    status: u16,
    body: Vec<u8>,
}
#[derive(Clone, Copy)]
enum RequestFailure {
    Network,
    Invalid(&'static str),
}
trait Transport {
    fn post(
        &self,
        url: &str,
        access_token: &str,
        body: &Value,
    ) -> std::result::Result<RawReply, RequestFailure>;
}
struct HttpTransport {
    client: Client,
}
impl HttpTransport {
    fn new(proxy: &RequestProxy) -> std::result::Result<Self, RequestFailure> {
        proxy
            .client_builder()
            .map_err(|_| RequestFailure::Network)?
            .retry(reqwest::retry::never())
            .user_agent(UPSTREAM_UA)
            .build()
            .map(|client| Self { client })
            .map_err(|_| RequestFailure::Network)
    }
}
impl Transport for HttpTransport {
    fn post(
        &self,
        url: &str,
        access_token: &str,
        body: &Value,
    ) -> std::result::Result<RawReply, RequestFailure> {
        let response = self
            .client
            .post(url)
            .bearer_auth(access_token)
            .json(body)
            .send()
            .map_err(|_| RequestFailure::Network)?;
        let status = response.status().as_u16();
        if response
            .content_length()
            .is_some_and(|size| size > MAX_RESPONSE)
        {
            return Err(RequestFailure::Invalid("上游响应超过大小限制。"));
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| RequestFailure::Network)?;
        if bytes.len() as u64 > MAX_RESPONSE {
            return Err(RequestFailure::Invalid("上游响应超过大小限制。"));
        }
        Ok(RawReply {
            status,
            body: bytes,
        })
    }
}

fn endpoint(operation: &str, status: CheckStatus, detail: impl Into<String>) -> EndpointResult {
    EndpointResult {
        operation: operation.into(),
        status,
        detail: detail.into(),
    }
}
fn request_error(operation: &str, failure: RequestFailure) -> EndpointResult {
    match failure {
        RequestFailure::Network => endpoint(
            operation,
            CheckStatus::NetworkError,
            "网络连接失败或超时，无法据此判断账号状态。",
        ),
        RequestFailure::Invalid(detail) => {
            endpoint(operation, CheckStatus::InvalidResponse, detail)
        }
    }
}
fn has_reason(value: &Value, reason: &str) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            (matches!(key.as_str(), "reason" | "status" | "code") && value.as_str() == Some(reason))
                || has_reason(value, reason)
        }),
        Value::Array(values) => values.iter().any(|value| has_reason(value, reason)),
        _ => false,
    }
}
fn http_error(operation: &str, reply: &RawReply) -> EndpointResult {
    match reply.status {
        401 => endpoint(
            operation,
            CheckStatus::AuthRequired,
            "上游拒绝当前访问凭据，需要刷新或重新认证。",
        ),
        403 => {
            let body: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
            let error = body.get("error").unwrap_or(&Value::Null);
            if has_reason(error, "VALIDATION_REQUIRED") {
                endpoint(
                    operation,
                    CheckStatus::ValidationRequired,
                    "上游明确要求完成账号验证（VALIDATION_REQUIRED）。",
                )
            } else if has_reason(error, "TOS_VIOLATION") {
                endpoint(
                    operation,
                    CheckStatus::Forbidden,
                    "上游明确返回服务条款限制（TOS_VIOLATION）。",
                )
            } else {
                endpoint(
                    operation,
                    CheckStatus::Forbidden,
                    "上游拒绝访问；未取得足够证据判断账号是否被封禁。",
                )
            }
        }
        429 => endpoint(
            operation,
            CheckStatus::RateLimited,
            "上游限流；这不表示账号授权失效。",
        ),
        500..=599 => endpoint(
            operation,
            CheckStatus::ServiceError,
            format!("上游服务异常（HTTP {}）。", reply.status),
        ),
        300..=399 => endpoint(
            operation,
            CheckStatus::InvalidResponse,
            "上游返回重定向，未跟随重定向发送凭据。",
        ),
        _ => endpoint(
            operation,
            CheckStatus::Unknown,
            format!(
                "上游未接受请求（HTTP {}），无法确定模型或账号状态。",
                reply.status
            ),
        ),
    }
}
fn decode_success(operation: &str, reply: &RawReply) -> std::result::Result<Value, EndpointResult> {
    if reply.body.len() as u64 > MAX_RESPONSE {
        return Err(endpoint(
            operation,
            CheckStatus::InvalidResponse,
            "上游响应超过大小限制。",
        ));
    }
    let value: Value = serde_json::from_slice(&reply.body).map_err(|_| {
        endpoint(
            operation,
            CheckStatus::InvalidResponse,
            "上游返回无效 JSON。",
        )
    })?;
    if !value.is_object() || value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(endpoint(
            operation,
            CheckStatus::InvalidResponse,
            "上游未返回成功数据，HTTP 200 不等于操作成功。",
        ));
    }
    Ok(value)
}
fn fetch(
    transport: &impl Transport,
    credential: &Credential,
    operation: &str,
    body: &Value,
) -> std::result::Result<(Value, bool), EndpointResult> {
    for (index, host) in [DAILY, SANDBOX].iter().enumerate() {
        let url = format!("{host}/v1internal:{operation}");
        match transport.post(&url, &credential.access_token, body) {
            Err(RequestFailure::Network) if index == 0 => continue,
            Err(error) => return Err(request_error(operation, error)),
            Ok(reply) if index == 0 && (500..600).contains(&reply.status) => continue,
            Ok(reply) if !(200..300).contains(&reply.status) => {
                return Err(http_error(operation, &reply))
            }
            Ok(reply) => return decode_success(operation, &reply).map(|value| (value, index > 0)),
        }
    }
    Err(endpoint(operation, CheckStatus::Unknown, "未完成查询。"))
}

type ParseResult<T> = std::result::Result<T, &'static str>;
fn optional_text<'a>(map: &'a Map<String, Value>, field: &str) -> ParseResult<Option<&'a str>> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok((!value.trim().is_empty()).then_some(value.as_str())),
        Some(_) => Err("上游展示字段类型无效。"),
    }
}
fn fraction(map: &Map<String, Value>) -> ParseResult<Option<f64>> {
    let tagged = map.get("remaining").filter(|remaining| {
        remaining.get("case").and_then(Value::as_str) == Some("remainingFraction")
    });
    let value = tagged
        .and_then(|remaining| remaining.get("value"))
        .or_else(|| map.get("remainingFraction"));
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|value| valid_fraction(*value))
            .map(Some)
            .ok_or("上游额度比例无效，未将其作为可用额度。"),
    }
}
fn parse_load(
    value: &Value,
    credential: &Credential,
) -> ParseResult<(Option<String>, Option<String>)> {
    let map = value.as_object().ok_or("账户元数据结构无效。")?;
    if !["paidTier", "currentTier", "cloudaicompanionProject"]
        .iter()
        .any(|key| map.contains_key(*key))
    {
        return Err("上游未返回可识别的账户元数据字段。");
    }
    let mut tier = None;
    for key in ["paidTier", "currentTier"] {
        match map.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Object(item)) => {
                let text = optional_text(item, "id")?.or(optional_text(item, "name")?);
                if tier.is_none() {
                    tier = text
                        .map(|text| safe_remote(text, credential, 160))
                        .filter(|text| !text.is_empty());
                }
            }
            Some(_) => return Err("上游订阅档位字段类型无效。"),
        }
    }
    let raw_project = optional_text(map, "cloudaicompanionProject")?;
    let project = safe_project(raw_project, credential);
    if raw_project.is_some() && project.is_none() {
        return Err("上游项目标识无效，已停止使用该标识。");
    }
    Ok((tier, project))
}
fn parse_models(value: &Value, credential: &Credential) -> ParseResult<Vec<ModelQuota>> {
    let models = value
        .get("models")
        .and_then(Value::as_object)
        .ok_or("上游未返回可识别的模型目录。");
    let models = models?;
    if models.len() > MAX_MODELS {
        return Err("模型目录超过数量限制。");
    }
    let mut result = Vec::with_capacity(models.len());
    for (id, info) in models {
        let info = info.as_object().ok_or("上游模型记录结构无效。")?;
        let id = safe_remote(id, credential, MAX_MODEL_ID);
        if id.is_empty() {
            return Err("上游模型标识为空。");
        }
        let display_name = optional_text(info, "displayName")?
            .map(|name| safe_remote(name, credential, 160))
            .unwrap_or_else(|| id.clone());
        let disabled = match info.get("disabled") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err("模型禁用标记格式无效。"),
        };
        let (remaining_fraction, reset_time) = match info.get("quotaInfo") {
            None | Some(Value::Null) => (None, None),
            Some(Value::Object(quota)) => {
                let reset = optional_text(quota, "resetTime")?
                    .map(|value| safe_remote(value, credential, 96))
                    .filter(|value| !value.is_empty());
                let remaining = fraction(quota)?.or_else(|| reset.as_ref().map(|_| 0.0));
                (remaining, reset)
            }
            Some(_) => return Err("模型额度字段结构无效。"),
        };
        result.push(ModelQuota {
            id,
            display_name,
            remaining_fraction,
            reset_time,
            disabled,
        });
    }
    Ok(result)
}
fn parse_groups(value: &Value, credential: &Credential) -> ParseResult<Vec<QuotaGroup>> {
    let groups = value
        .get("groups")
        .and_then(Value::as_array)
        .ok_or("上游未返回可识别的分组额度。");
    let groups = groups?;
    if groups.len() > MAX_GROUPS {
        return Err("额度分组超过数量限制。");
    }
    let mut result = Vec::with_capacity(groups.len());
    let mut total_buckets = 0;
    for group in groups {
        let group = group.as_object().ok_or("额度分组结构无效。")?;
        let name = optional_text(group, "displayName")?
            .map(|name| safe_remote(name, credential, 160))
            .unwrap_or_default();
        let buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .ok_or("额度桶列表结构无效。")?;
        total_buckets += buckets.len();
        if total_buckets > MAX_BUCKETS {
            return Err("额度桶超过数量限制。");
        }
        let mut parsed = Vec::with_capacity(buckets.len());
        for bucket in buckets {
            let bucket = bucket.as_object().ok_or("额度桶结构无效。")?;
            parsed.push(QuotaBucket {
                disabled: match bucket.get("disabled") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err("额度桶禁用标记格式无效。"),
                },
                weekly_estimate: None,
                weekly_pending: None,
                id: optional_text(bucket, "bucketId")?
                    .map(|id| safe_remote(id, credential, 128))
                    .unwrap_or_default(),
                window: optional_text(bucket, "window")?
                    .map(|window| safe_remote(window, credential, 96))
                    .unwrap_or_default(),
                remaining_fraction: fraction(bucket)?,
                reset_time: optional_text(bucket, "resetTime")?
                    .map(|time| safe_remote(time, credential, 96)),
            });
        }
        result.push(QuotaGroup {
            name,
            buckets: parsed,
        });
    }
    Ok(result)
}
fn access_valid(credential: &Credential) -> bool {
    !credential.access_token.is_empty()
        && credential.access_token.len() <= 1024 * 1024
        && credential.access_token.trim() == credential.access_token
        && !credential.access_token.chars().any(char::is_control)
}
fn failure_snapshot(now: i64, status: CheckStatus, detail: &str) -> AccountCheck {
    AccountCheck {
        checked_at: now,
        endpoints: OPERATIONS
            .iter()
            .map(|operation| endpoint(operation, status, detail))
            .collect(),
        ..AccountCheck::default()
    }
}
fn success_note(fallback: bool, message: &str) -> String {
    format!(
        "{message}{}",
        if fallback {
            "（使用 Sandbox 备用端点）"
        } else {
            ""
        }
    )
}
fn query_with(credential: &Credential, now: i64, transport: &impl Transport) -> AccountCheck {
    if !access_valid(credential) {
        return failure_snapshot(
            now,
            CheckStatus::AuthRequired,
            "缺少有效 access_token，需要刷新或重新认证。",
        );
    }
    let mut check = AccountCheck {
        checked_at: now,
        project_id: safe_project(credential.project_id.as_deref(), credential),
        ..AccountCheck::default()
    };
    match fetch(
        transport,
        credential,
        OPERATIONS[0],
        &json!({"metadata":{"ideType":"ANTIGRAVITY"}}),
    ) {
        Err(result) => check.endpoints.push(result),
        Ok((data, fallback)) => match parse_load(&data, credential) {
            Ok((tier, project)) => {
                check.tier = tier;
                if project.is_some() {
                    check.project_id = project;
                }
                let detail = if check.tier.is_some() {
                    "账户元数据查询成功。"
                } else {
                    "账户元数据查询成功；上游未披露订阅档位。"
                };
                check.endpoints.push(endpoint(
                    OPERATIONS[0],
                    CheckStatus::Ok,
                    success_note(fallback, detail),
                ));
            }
            Err(detail) => check.endpoints.push(endpoint(
                OPERATIONS[0],
                CheckStatus::InvalidResponse,
                detail,
            )),
        },
    }
    let body = check
        .project_id
        .as_deref()
        .map(|project| json!({"project":project}))
        .unwrap_or_else(|| json!({}));
    match fetch(transport, credential, OPERATIONS[1], &body) {
        Err(result) => check.endpoints.push(result),
        Ok((data, fallback)) => match parse_models(&data, credential) {
            Ok(models) => {
                let detail = if models.is_empty() {
                    "查询成功；模型列表为空，额度未知。"
                } else {
                    "模型目录查询成功；目录存在不代表推理可用。"
                };
                check.models = models;
                check.endpoints.push(endpoint(
                    OPERATIONS[1],
                    CheckStatus::Ok,
                    success_note(fallback, detail),
                ));
            }
            Err(detail) => check.endpoints.push(endpoint(
                OPERATIONS[1],
                CheckStatus::InvalidResponse,
                detail,
            )),
        },
    }
    match fetch(transport, credential, OPERATIONS[2], &body) {
        Err(result) => check.endpoints.push(result),
        Ok((data, fallback)) => match parse_groups(&data, credential) {
            Ok(groups) => {
                let detail = if groups.is_empty() {
                    "查询成功；分组列表为空，额度未知。"
                } else {
                    "分组额度查询成功；保留上游原始桶与窗口。"
                };
                check.groups = groups;
                check.endpoints.push(endpoint(
                    OPERATIONS[2],
                    CheckStatus::Ok,
                    success_note(fallback, detail),
                ));
            }
            Err(detail) => check.endpoints.push(endpoint(
                OPERATIONS[2],
                CheckStatus::InvalidResponse,
                detail,
            )),
        },
    }
    check
}

/// Read all three metadata endpoints; never issues a model generation request.
pub fn query(credential: &Credential) -> AccountCheck {
    query_with_proxy(credential, &RequestProxy::default())
}

pub(crate) fn query_with_proxy(credential: &Credential, proxy: &RequestProxy) -> AccountCheck {
    let now = Utc::now().timestamp();
    if !access_valid(credential) {
        return failure_snapshot(
            now,
            CheckStatus::AuthRequired,
            "缺少有效 access_token，需要刷新或重新认证。",
        );
    }
    match HttpTransport::new(proxy) {
        Ok(transport) => {
            let mut reading = query_with(credential, now, &transport);
            let received = Utc::now();
            reading.checked_at = received.timestamp();
            reading.checked_at_ms = Some(received.timestamp_millis());
            reading
        }
        Err(_) => failure_snapshot(
            now,
            CheckStatus::NetworkError,
            "无法初始化额度查询 HTTPS 客户端。",
        ),
    }
}

fn probe_payload(credential: &Credential, model: &str, now: i64) -> Value {
    let sequence = PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let conversation = format!("{:x}{:x}{:x}", std::process::id(), nanos, sequence);
    let request_id = format!(
        "agent/{conversation}/{}/{sequence:x}/1",
        now.saturating_mul(1000)
    );
    // A fresh signed-integer session ID matches the native envelope without
    // hashing account credentials or keeping a persistent conversation cache.
    let session_number =
        ((nanos as u64) ^ ((std::process::id() as u64) << 32) ^ sequence) & (i64::MAX as u64);
    let session_id = format!("-{}", session_number.max(1));
    let mut payload = json!({
        "model": model,
        "requestId": request_id,
        "userAgent": "antigravity",
        "request": {
            "sessionId": session_id,
            "contents":[{"role":"user","parts":[{"text":"Reply OK."}]}],
            "systemInstruction":{"role":"user","parts":[{"text":"You are Antigravity, a helpful assistant."}]},
            "generationConfig":{"maxOutputTokens":8}
        }
    });
    if let Some(project) = safe_project(credential.project_id.as_deref(), credential) {
        payload["project"] = json!(project);
    }
    payload
}
fn generated_content(value: &Value) -> bool {
    let response = value.get("response").unwrap_or(value);
    if !response.is_object() || response.get("error").is_some_and(|error| !error.is_null()) {
        return false;
    }
    response
        .get("candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| {
            candidates.iter().any(|candidate| {
                candidate
                    .get("content")
                    .and_then(|content| content.get("parts"))
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part.get("thought").and_then(Value::as_bool) != Some(true)
                                && part
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|text| !text.trim().is_empty())
                        })
                    })
            })
        })
}
fn probe_with(
    credential: &Credential,
    model: &str,
    now: i64,
    transport: &impl Transport,
) -> ProbeResult {
    let safe_model = safe_remote(model, credential, MAX_MODEL_ID);
    let mut result = ProbeResult {
        checked_at: now,
        model: safe_model.clone(),
        ..ProbeResult::default()
    };
    if validate_probe_model(model).is_err() || safe_model != model {
        result.model = "[无效模型]".into();
        result.status = CheckStatus::InvalidResponse;
        result.detail = "模型 ID 无效，未发送模型请求。".into();
        return result;
    }
    if !access_valid(credential) {
        result.status = CheckStatus::AuthRequired;
        result.detail = "缺少有效 access_token，未发送模型请求。".into();
        return result;
    }
    let request = probe_payload(credential, model, now);
    let outcome = match transport.post(PROBE_URL, &credential.access_token, &request) {
        Err(error) => request_error("generateContent", error),
        Ok(reply) if !(200..300).contains(&reply.status) => http_error("generateContent", &reply),
        Ok(reply) => match decode_success("generateContent", &reply) {
            Err(error) => error,
            Ok(value) if generated_content(&value) => endpoint(
                "generateContent",
                CheckStatus::Ok,
                "单次受限模型请求返回有效文本；仅确认本次所选模型。",
            ),
            Ok(_) => endpoint(
                "generateContent",
                CheckStatus::InvalidResponse,
                "上游未返回有效模型文本；HTTP 200 不等于推理成功。",
            ),
        },
    };
    result.status = outcome.status;
    result.detail = outcome.detail;
    result
}

/// Send exactly one bounded generation request for the explicitly chosen model.
/// No model remapping, retries, endpoint fallback, or automatic token refresh.
pub fn probe(credential: &Credential, model: &str) -> ProbeResult {
    probe_with_proxy(credential, model, &RequestProxy::default())
}

pub(crate) fn probe_with_proxy(
    credential: &Credential,
    model: &str,
    proxy: &RequestProxy,
) -> ProbeResult {
    let now = Utc::now().timestamp();
    if validate_probe_model(model).is_err() || safe_remote(model, credential, MAX_MODEL_ID) != model
    {
        return ProbeResult {
            checked_at: now,
            model: "[无效模型]".into(),
            status: CheckStatus::InvalidResponse,
            detail: "模型 ID 无效，未发送模型请求。".into(),
        };
    }
    if !access_valid(credential) {
        return ProbeResult {
            checked_at: now,
            model: model.into(),
            status: CheckStatus::AuthRequired,
            detail: "缺少有效 access_token，未发送模型请求。".into(),
        };
    }
    match HttpTransport::new(proxy) {
        Ok(transport) => probe_with(credential, model, now, &transport),
        Err(_) => ProbeResult {
            checked_at: now,
            model: model.into(),
            status: CheckStatus::NetworkError,
            detail: "无法初始化模型实测 HTTPS 客户端，未发送请求。".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};

    struct MockTransport {
        replies: RefCell<VecDeque<std::result::Result<RawReply, RequestFailure>>>,
        calls: RefCell<Vec<(String, Value)>>,
    }
    impl MockTransport {
        fn json(values: Vec<(u16, Value)>) -> Self {
            Self {
                replies: RefCell::new(
                    values
                        .into_iter()
                        .map(|(status, value)| {
                            Ok(RawReply {
                                status,
                                body: serde_json::to_vec(&value).unwrap(),
                            })
                        })
                        .collect(),
                ),
                calls: RefCell::new(Vec::new()),
            }
        }
    }
    impl Transport for MockTransport {
        fn post(
            &self,
            url: &str,
            _: &str,
            body: &Value,
        ) -> std::result::Result<RawReply, RequestFailure> {
            self.calls.borrow_mut().push((url.to_owned(), body.clone()));
            self.replies
                .borrow_mut()
                .pop_front()
                .unwrap_or(Err(RequestFailure::Network))
        }
    }
    fn credential() -> Credential {
        Credential {
            access_token: "fixture-access-sensitive".into(),
            refresh_token: "1//fixture_refresh_sensitive".into(),
            expires_at: 4_000_000_000,
            email: "user@example.test".into(),
            id_token: Some("fixture.id.sensitive".into()),
            auth_method: "consumer".into(),
            oauth_client_key: None,
            project_id: Some("cached-project".into()),
            is_gcp_tos: false,
        }
    }
    fn minimal_metadata() -> Vec<(u16, Value)> {
        vec![
            (
                200,
                json!({"currentTier":null,"cloudaicompanionProject":null}),
            ),
            (200, json!({"models":{}})),
            (200, json!({"groups":[]})),
        ]
    }
    fn good_probe() -> Value {
        json!({"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"OK"}]},"finishReason":"STOP"}]}})
    }

    #[test]
    fn query_reads_three_metadata_apis_without_generating_content() {
        let mock = MockTransport::json(vec![
            (
                200,
                json!({"paidTier":{"id":"paid-plan"},"currentTier":{"id":"free-tier"},"cloudaicompanionProject":"fresh-project"}),
            ),
            (
                200,
                json!({"models":{"gemini-flash":{"displayName":"Flash","quotaInfo":{"remainingFraction":0.4,"resetTime":"2026-11-25T08:00:00Z"}},"claude-example":{"disabled":true}}}),
            ),
            (
                200,
                json!({"groups":[{"displayName":"原始分组","buckets":[{"bucketId":"weekly","window":"WEEKLY","remainingFraction":0.75,"resetTime":"2026-11-30T08:00:00Z"}]}]}),
            ),
        ]);
        let check = query_with(&credential(), 1_800_000_000, &mock);
        assert_eq!(check.tier.as_deref(), Some("paid-plan"));
        assert_eq!(check.project_id.as_deref(), Some("fresh-project"));
        assert_eq!(check.endpoints.len(), 3);
        assert!(check
            .endpoints
            .iter()
            .all(|entry| entry.status == CheckStatus::Ok));
        assert_eq!(check.models[0].remaining_fraction, Some(0.4));
        assert!(check.models[1].disabled);
        assert_eq!(check.groups[0].buckets[0].remaining_fraction, Some(0.75));
        assert!(check.probe.is_none());
        assert!(check.summary().contains("上次实测：未检测"));
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].1["metadata"]["ideType"], "ANTIGRAVITY");
        assert_eq!(calls[1].1["project"], "fresh-project");
        assert_eq!(calls[2].1["project"], "fresh-project");
        assert!(calls
            .iter()
            .all(|(url, _)| url.starts_with(DAILY) && !url.contains("generateContent")));
    }

    #[test]
    fn model_proto_zero_and_missing_group_fraction_remain_distinct() {
        let mut replies = minimal_metadata();
        replies[1].1 = json!({"models":{
            "missing":{}, "empty":{"quotaInfo":{}},
            "exhausted":{"quotaInfo":{"resetTime":"2026-11-25T08:00:00Z"}},
            "explicit-zero":{"quotaInfo":{"remainingFraction":0}},
            "full":{"quotaInfo":{"remainingFraction":1}}
        }});
        replies[2].1 = json!({"groups":[{"buckets":[{"bucketId":"unknown","resetTime":"2026-11-25T08:00:00Z"},{"bucketId":"zero","remainingFraction":0}]}]});
        let check = query_with(&credential(), 100, &MockTransport::json(replies));
        let remaining = |id: &str| {
            check
                .models
                .iter()
                .find(|model| model.id == id)
                .unwrap()
                .remaining_fraction
        };
        assert_eq!(remaining("missing"), None);
        assert_eq!(remaining("empty"), None);
        assert_eq!(remaining("exhausted"), Some(0.0));
        assert_eq!(remaining("explicit-zero"), Some(0.0));
        assert_eq!(remaining("full"), Some(1.0));
        assert_eq!(check.groups[0].buckets.len(), 2);
        assert_eq!(check.groups[0].buckets[0].remaining_fraction, None);
        assert_eq!(check.groups[0].buckets[1].remaining_fraction, Some(0.0));
        assert!(check.detail().contains("未知"));
        assert!(check.tier.is_none());
    }

    #[test]
    fn weekly_readings_accept_tagged_fractions_and_ignore_other_oneof_cases() {
        let groups = parse_groups(
            &json!({"groups":[{"buckets":[
                {"bucketId":"gemini-weekly","remaining":{"case":"remainingFraction","value":0.91}},
                {"window":"WEEKLY","remaining":{"case":"remainingAmount","value":10}},
                {"window":"5h","disabled":true,"remainingFraction":1}
            ]}]}),
            &credential(),
        )
        .unwrap();
        let b = &groups[0].buckets;
        assert!(b[0].is_weekly() && b[1].is_weekly());
        assert_eq!(b[0].remaining_fraction, Some(0.91));
        assert_eq!(b[1].remaining_fraction, None);
        assert!(b[2].disabled && !b[2].is_weekly());
    }

    #[test]
    fn malformed_or_out_of_range_fractions_are_rejected() {
        for fraction in [json!(-0.1), json!(1.1), json!("NaN")] {
            let mut replies = minimal_metadata();
            replies[1].1 =
                json!({"models":{"model":{"quotaInfo":{"remainingFraction":fraction.clone()}}}});
            replies[2].1 = json!({"groups":[{"buckets":[{"remainingFraction":fraction}]}]});
            let check = query_with(&credential(), 100, &MockTransport::json(replies));
            assert_eq!(check.endpoints[1].status, CheckStatus::InvalidResponse);
            assert_eq!(check.endpoints[2].status, CheckStatus::InvalidResponse);
            assert!(check.models.is_empty() && check.groups.is_empty());
        }
        let invalid = ModelQuota {
            remaining_fraction: Some(f64::NAN),
            ..ModelQuota::default()
        };
        assert!(serde_json::to_string(&invalid).is_err());
        assert!(serde_json::from_value::<QuotaBucket>(json!({"remaining_fraction":2})).is_err());
    }

    #[test]
    fn empty_objects_fail_but_explicit_empty_collections_are_unknown() {
        let empty = query_with(
            &credential(),
            100,
            &MockTransport::json(vec![(200, json!({})), (200, json!({})), (200, json!({}))]),
        );
        assert_eq!(empty.quota_label(), "查询失败");
        assert_eq!(empty.endpoints.len(), 3);
        assert!(empty
            .endpoints
            .iter()
            .all(|entry| entry.status == CheckStatus::InvalidResponse));
        let valid = query_with(&credential(), 100, &MockTransport::json(minimal_metadata()));
        assert_eq!(valid.quota_label(), "查询成功");
        assert!(valid.models.is_empty() && valid.groups.is_empty() && valid.tier.is_none());
        assert!(valid.detail().contains("未知"));
    }

    #[test]
    fn no_tier_inference_and_blank_project_keeps_reported_tier() {
        let mut replies = minimal_metadata();
        replies[0].1 = json!({"currentTier":{"name":"上游明确档位"},"cloudaicompanionProject":"  ","allowedTiers":[{"id":"free-tier"}]});
        replies[1].1 = json!({"models":{"claude-premium":{"displayName":"Premium Model"}}});
        let check = query_with(&credential(), 100, &MockTransport::json(replies));
        assert_eq!(check.endpoints[0].status, CheckStatus::Ok);
        assert_eq!(check.tier.as_deref(), Some("上游明确档位"));
        assert_eq!(check.project_id.as_deref(), Some("cached-project"));
        let mut unknown = minimal_metadata();
        unknown[0].1 =
            json!({"paidTier":null,"currentTier":null,"allowedTiers":[{"id":"free-tier"}]});
        let check = query_with(&credential(), 100, &MockTransport::json(unknown));
        assert!(check.tier.is_none());
    }

    #[test]
    fn query_fallback_is_bounded_to_daily_and_sandbox() {
        let mock = MockTransport::json(vec![
            (503, json!({})),
            (200, json!({"currentTier":{"id":"tier"}})),
            (200, json!({"models":{}})),
            (200, json!({"groups":[]})),
        ]);
        let check = query_with(&credential(), 100, &mock);
        assert_eq!(check.quota_label(), "查询成功");
        assert!(check.endpoints[0].detail.contains("Sandbox"));
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 4);
        assert!(calls[0].0.starts_with(DAILY));
        assert!(calls[1].0.starts_with(SANDBOX));
        assert!(calls
            .iter()
            .all(|(url, _)| !url.starts_with("https://cloudcode-pa.googleapis.com/")));
        drop(calls);
        let failing = MockTransport {
            replies: RefCell::new(VecDeque::new()),
            calls: RefCell::new(Vec::new()),
        };
        let check = query_with(&credential(), 100, &failing);
        assert_eq!(failing.calls.borrow().len(), 6);
        assert!(check
            .endpoints
            .iter()
            .all(|entry| entry.status == CheckStatus::NetworkError));
    }

    #[test]
    fn authorization_validation_forbidden_and_limits_do_not_trigger_fallback() {
        let cases = [
            (401, json!({}), CheckStatus::AuthRequired),
            (
                403,
                json!({"error":{"details":[{"reason":"VALIDATION_REQUIRED"}]}}),
                CheckStatus::ValidationRequired,
            ),
            (
                403,
                json!({"error":{"details":[{"reason":"TOS_VIOLATION"}]}}),
                CheckStatus::Forbidden,
            ),
            (
                403,
                json!({"error":{"message":"VALIDATION_REQUIRED in unstructured text"}}),
                CheckStatus::Forbidden,
            ),
            (429, json!({}), CheckStatus::RateLimited),
        ];
        for (status, value, expected) in cases {
            let mock = MockTransport::json(vec![
                (status, value.clone()),
                (status, value.clone()),
                (status, value),
            ]);
            let check = query_with(&credential(), 100, &mock);
            assert_eq!(mock.calls.borrow().len(), 3);
            assert!(check.endpoints.iter().all(|entry| entry.status == expected));
            assert!(check.has_failures());
            if expected == CheckStatus::RateLimited {
                assert!(check.detail().contains("不表示账号授权失效"));
            }
        }
    }

    #[test]
    fn malformed_success_and_response_caps_return_safe_snapshots() {
        let mock = MockTransport {
            replies: RefCell::new(VecDeque::from([
                Ok(RawReply {
                    status: 200,
                    body: b"not-json-private-marker".to_vec(),
                }),
                Ok(RawReply {
                    status: 200,
                    body: vec![b'x'; MAX_RESPONSE as usize + 1],
                }),
                Ok(RawReply {
                    status: 200,
                    body: br#"{"error":{"message":"private-error"},"groups":[]}"#.to_vec(),
                }),
            ])),
            calls: RefCell::new(Vec::new()),
        };
        let check = query_with(&credential(), 100, &mock);
        assert!(check
            .endpoints
            .iter()
            .all(|entry| entry.status == CheckStatus::InvalidResponse));
        assert!(!format!("{check:?}").contains("private-marker"));
        assert!(!check.detail().contains("private-error"));
    }

    #[test]
    fn probe_is_one_explicit_wrapped_request_with_small_output_limit() {
        let mock = MockTransport::json(vec![(200, good_probe())]);
        let result = probe_with(&credential(), "gemini-user-chosen", 100, &mock);
        assert_eq!(result.status, CheckStatus::Ok);
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, PROBE_URL);
        let body = &calls[0].1;
        assert_eq!(body["model"], "gemini-user-chosen");
        assert_eq!(body["project"], "cached-project");
        assert_eq!(body["userAgent"], "antigravity");
        assert_eq!(body["request"]["generationConfig"]["maxOutputTokens"], 8);
        assert!(body["request"]["generationConfig"]
            .get("thinkingConfig")
            .is_none());
        assert!(body.get("requestType").is_none());
        assert_eq!(body["request"]["contents"].as_array().unwrap().len(), 1);
        assert_eq!(body["requestId"].as_str().unwrap().split('/').count(), 5);
        assert!(
            body["request"]["sessionId"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap()
                < 0
        );
        assert!(UPSTREAM_UA.starts_with("antigravity/hub/2.33.0"));
    }

    #[test]
    fn probe_never_retries_or_changes_model_after_failure() {
        for status in [401, 403, 429, 503] {
            let mock = MockTransport::json(vec![(status, json!({})), (200, good_probe())]);
            let result = probe_with(&credential(), "explicit-model", 100, &mock);
            assert_ne!(result.status, CheckStatus::Ok);
            assert_eq!(mock.calls.borrow().len(), 1);
            assert_eq!(mock.calls.borrow()[0].1["model"], "explicit-model");
            assert_eq!(mock.replies.borrow().len(), 1);
        }
        let network = MockTransport {
            replies: RefCell::new(VecDeque::new()),
            calls: RefCell::new(Vec::new()),
        };
        assert_eq!(
            probe_with(&credential(), "explicit-model", 100, &network).status,
            CheckStatus::NetworkError
        );
        assert_eq!(network.calls.borrow().len(), 1);
    }

    #[test]
    fn probe_requires_real_response_content_not_merely_http_200() {
        for value in [
            json!({}),
            json!({"error":{"code":403}}),
            json!({"candidates":[]}),
            json!({"response":{"candidates":[{"content":{"parts":[{"text":"thinking only","thought":true}]}}]}}),
            json!({"response":{"error":{"message":"bad"},"candidates":[{"content":{"parts":[{"text":"OK"}]}}]}}),
        ] {
            let mock = MockTransport::json(vec![(200, value)]);
            assert_eq!(
                probe_with(&credential(), "model", 100, &mock).status,
                CheckStatus::InvalidResponse
            );
        }
    }

    #[test]
    fn model_validation_and_missing_auth_do_not_send_requests() {
        let mock = MockTransport::json(Vec::new());
        for model in [
            "",
            "bad model",
            "bad\nmodel",
            "1//pasted_token",
            "ya29.pasted_access",
        ] {
            assert!(validate_probe_model(model).is_err());
            let result = probe_with(&credential(), model, 100, &mock);
            assert_eq!(result.status, CheckStatus::InvalidResponse);
            assert!(!result.detail.contains(model) || model.is_empty());
        }
        assert!(validate_probe_model(&"m".repeat(MAX_MODEL_ID + 1)).is_err());
        let mut missing = credential();
        missing.access_token.clear();
        let query = query_with(&missing, 100, &mock);
        assert_eq!(query.endpoints.len(), 3);
        assert!(query
            .endpoints
            .iter()
            .all(|entry| entry.status == CheckStatus::AuthRequired));
        assert_eq!(
            probe_with(&missing, "model", 100, &mock).status,
            CheckStatus::AuthRequired
        );
        assert!(mock.calls.borrow().is_empty());
    }

    #[test]
    fn remote_display_fields_are_bounded_and_redact_all_credentials() {
        let credential = credential();
        let secret_text = format!(
            "\u{001b}[31m{} {} {}\n{}",
            credential.access_token,
            credential.refresh_token,
            credential.id_token.as_deref().unwrap(),
            "文字".repeat(300)
        );
        let mock = MockTransport::json(vec![
            (200, json!({"paidTier":{"id":secret_text}})),
            (
                200,
                json!({"models":{credential.access_token.clone():{"displayName":secret_text,"quotaInfo":{"resetTime":credential.id_token.clone()}}}}),
            ),
            (
                200,
                json!({"groups":[{"displayName":secret_text,"buckets":[{"bucketId":credential.refresh_token,"window":secret_text,"resetTime":credential.id_token}]}]}),
            ),
        ]);
        let check = query_with(&credential, 100, &mock);
        let serialized = serde_json::to_string(&check).unwrap();
        let debugged = format!("{check:?}");
        let detail = check.detail();
        for secret in [
            credential.access_token.as_str(),
            credential.refresh_token.as_str(),
            credential.id_token.as_deref().unwrap(),
        ] {
            assert!(!serialized.contains(secret));
            assert!(!debugged.contains(secret));
            assert!(!detail.contains(secret));
        }
        assert!(check.models[0].display_name.chars().count() <= 160);
        assert!(!check.models[0].display_name.chars().any(char::is_control));
        let rejected = probe_with(
            &credential,
            &credential.access_token,
            100,
            &MockTransport::json(Vec::new()),
        );
        assert_eq!(rejected.model, "[无效模型]");
    }

    #[test]
    fn summary_keeps_probe_time_separate_from_new_quota_time() {
        let mut check = query_with(
            &credential(),
            1_800_000_000,
            &MockTransport::json(minimal_metadata()),
        );
        check.probe = Some(ProbeResult {
            checked_at: 1_700_000_000,
            model: "old-model".into(),
            status: CheckStatus::Ok,
            detail: "上次请求成功".into(),
        });
        assert!(check.summary().contains("上次实测：成功"));
        let detail = check.detail();
        assert!(detail.contains(&format!("查询时间：{}", checked_time(1_800_000_000))));
        assert!(detail.contains(&format!("上次实测时间：{}", checked_time(1_700_000_000))));
        assert!(!check.has_failures());
        check.probe.as_mut().unwrap().status = CheckStatus::RateLimited;
        assert!(check.has_failures());
        assert_eq!(check.quota_label(), "查询成功");
    }
}
