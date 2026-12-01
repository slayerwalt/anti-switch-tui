//! Presentation of cached quota values. No client or network operations live here.
use std::collections::BTreeMap;

use crate::quota::{AccountCheck, CheckStatus, ModelQuota};

pub(super) fn is_gemini4(model: &ModelQuota) -> bool {
    let id = model.id.trim().to_ascii_lowercase();
    let id = id.strip_prefix("models/").unwrap_or(&id);
    if let Some(version) = id.strip_prefix("gemini-") {
        if let Some(matches) = major_four(version, true) {
            // A clear numeric ID wins over a contradictory display name.
            return matches;
        }
    }
    let name = model.display_name.to_lowercase();
    for (position, _) in name.match_indices("gemini") {
        if position > 0
            && name[..position]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        if let Some(matches) = major_four(name[position + 6..].trim_start(), false) {
            return matches;
        }
    }
    false
}

fn major_four(value: &str, id: bool) -> Option<bool> {
    let count = value.bytes().take_while(u8::is_ascii_digit).count();
    if count == 0 {
        return None;
    }
    if &value[..count] != "4" {
        return Some(false);
    }
    let mut tail = &value[count..];
    while let Some(minor) = tail.strip_prefix('.') {
        let digits = minor.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Some(false);
        }
        tail = &minor[digits..];
    }
    Some(
        tail.is_empty()
            || if id {
                tail.starts_with('-')
            } else {
                tail.chars().next().is_some_and(|c| {
                    c.is_whitespace() || matches!(c, '-' | '_' | '(' | '[' | '/' | ':')
                })
            },
    )
}

// Only depth suffixes are interchangeable for this presentation. Routing modes
// such as -thinking/-tiered/@default, version suffixes and namespaces stay intact.
const DEPTH_SUFFIXES: [&str; 5] = ["-extra-low", "-xhigh", "-medium", "-high", "-low"];

fn base_id(id: &str) -> (&str, bool) {
    let id = id.trim();
    let lower = id.to_ascii_lowercase();
    for suffix in DEPTH_SUFFIXES {
        if lower.ends_with(suffix) && id.len() > suffix.len() {
            return (&id[..id.len() - suffix.len()], true);
        }
    }
    (id, false)
}

fn base_name(name: &str) -> String {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    for depth in ["extra-low", "extra low", "xhigh", "medium", "high", "low"] {
        for suffix in [
            format!(" ({depth})"),
            format!(" [{depth}]"),
            format!("-{depth}"),
            format!(" {depth}"),
        ] {
            if lower.ends_with(&suffix) && name.len() > suffix.len() {
                return name[..name.len() - suffix.len()].trim().to_string();
            }
        }
    }
    name.to_string()
}

// Normalizing a depth suffix is for display only. Model requests use the original ID.
fn group_model(base: &str, members: &[&ModelQuota]) -> ModelQuota {
    let representative = members
        .iter()
        .copied()
        .find(|model| model.id.trim().eq_ignore_ascii_case(base))
        .unwrap_or(members[0]);
    let mut model = representative.clone();
    model.id = base.to_owned();
    if members.iter().any(|model| base_id(&model.id).1) {
        model.display_name = base_name(&model.display_name);
    }
    model
}

pub(super) struct DisplayGroup {
    pub short: String,
    pub(super) minimum: Option<f64>,
    maximum: Option<f64>,
    count: usize,
    unknown: usize,
    disabled: usize,
    resets: Vec<String>,
    compact_reset: String,
}

impl DisplayGroup {
    fn new(base: &str, members: &[&ModelQuota]) -> Self {
        let display = group_model(base, members);
        let mut minimum: Option<f64> = None;
        let mut maximum: Option<f64> = None;
        let mut unknown = 0;
        let mut resets = Vec::new();
        for model in members {
            if let Some(value) = valid_fraction(model.remaining_fraction) {
                minimum = Some(minimum.map_or(value, |minimum| minimum.min(value)));
                maximum = Some(maximum.map_or(value, |maximum| maximum.max(value)));
            } else {
                unknown += 1;
            }
            let reset = model.display_reset();
            if !resets.contains(&reset) {
                resets.push(reset);
            }
        }
        let compact_reset = display
            .reset_time
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| {
                value
                    .with_timezone(&chrono::Utc)
                    .format("%m-%d %H:%M UTC")
                    .to_string()
            })
            .unwrap_or_else(|| display.display_reset());
        Self {
            short: short_name(&display.label()),
            minimum,
            maximum,
            count: members.len(),
            unknown,
            disabled: members.iter().filter(|model| model.disabled).count(),
            resets,
            compact_reset,
        }
    }

    fn has_range(&self) -> bool {
        self.minimum != self.maximum
    }

    pub fn has_differences(&self) -> bool {
        self.has_range()
            || (self.unknown > 0 && self.unknown < self.count)
            || (self.disabled > 0 && self.disabled < self.count)
            || self.resets.len() > 1
    }

    pub fn preview_value(&self) -> String {
        let value = if self.has_range() {
            format!("{}–{}", percentage(self.minimum), percentage(self.maximum))
        } else {
            percentage(self.minimum)
        };
        let unknown = if self.unknown > 0 && self.unknown < self.count {
            " ?"
        } else {
            ""
        };
        let disabled = match self.disabled {
            0 => "",
            n if n == self.count => "禁用 ",
            _ => "部禁 ",
        };
        format!("{disabled}{value}{unknown}")
    }

    pub fn reset(&self, compact: bool) -> String {
        if self.resets.len() > 1 {
            "各档不同".into()
        } else if compact {
            self.compact_reset.clone()
        } else {
            self.resets
                .first()
                .cloned()
                .unwrap_or_else(|| "未知".into())
        }
    }
}

fn grouped<'a>(
    models: impl IntoIterator<Item = &'a ModelQuota>,
) -> Vec<(&'a str, Vec<&'a ModelQuota>)> {
    let mut positions: BTreeMap<String, usize> = BTreeMap::new();
    let mut groups: Vec<(&str, Vec<&ModelQuota>)> = Vec::new();
    for model in models {
        let (base, _) = base_id(&model.id);
        // Missing IDs cannot establish model identity; equal names are not keys.
        let existing = (!base.is_empty())
            .then(|| positions.get(&base.to_ascii_lowercase()).copied())
            .flatten();
        if let Some(index) = existing {
            groups[index].1.push(model);
        } else {
            if !base.is_empty() {
                positions.insert(base.to_ascii_lowercase(), groups.len());
            }
            groups.push((base, vec![model]));
        }
    }
    groups
}

pub(super) fn models(check: &AccountCheck) -> impl ExactSizeIterator<Item = DisplayGroup> + '_ {
    grouped(check.models.iter().filter(|model| is_gemini4(model)))
        .into_iter()
        .map(|(base, members)| DisplayGroup::new(base, &members))
}

fn valid_fraction(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
}

pub(super) fn percentage(value: Option<f64>) -> String {
    match valid_fraction(value) {
        None => "未知".into(),
        Some(0.0) => "0.0%".into(),
        Some(value) if value < 0.001 => "<0.1%".into(),
        Some(value) => format!("{:.1}%", value * 100.0),
    }
}

fn short_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    [
        "gemini 4-",
        "gemini-4-",
        "gemini4-",
        "gemini 4 ",
        "gemini4 ",
    ]
    .iter()
    .find_map(|prefix| {
        lower
            .starts_with(prefix)
            .then(|| name[prefix.len()..].trim())
    })
    .or_else(|| lower.starts_with("gemini ").then(|| name[7..].trim()))
    .or_else(|| lower.starts_with("gemini-").then(|| name[7..].trim()))
    .filter(|name| !name.is_empty())
    .unwrap_or(name)
    .to_string()
}

pub(super) fn available_model_list(check: Option<&AccountCheck>) -> String {
    let Some(check) = check else {
        return "尚无模型目录缓存。返回后按 u 刷新。".into();
    };
    if check.models.is_empty()
        && check.endpoints.iter().any(|endpoint| {
            endpoint.operation == "fetchAvailableModels" && endpoint.status != CheckStatus::Ok
        })
    {
        return "上次获取模型目录失败。返回后按 u 重试。".into();
    }

    // Some enabled catalog entries carry no per-model reading. Only an explicit
    // exhaustion or disablement rules out an otherwise valid entry.
    let available = check.models.iter().filter(|model| {
        !model.disabled
            && !model.id.trim().is_empty()
            && model
                .remaining_fraction
                .is_none_or(|value| value > 0.0 && value <= 1.0)
    });
    let entries: Vec<_> = grouped(available)
        .into_iter()
        .map(|(base, members)| {
            let model = group_model(base, &members);
            (model.label(), model.display_id())
        })
        .collect();
    if entries.is_empty() {
        return "缓存中暂无可用模型。返回后按 u 刷新。".into();
    }

    let mut counts = BTreeMap::new();
    for (label, _) in &entries {
        *counts.entry(label.as_str()).or_insert(0) += 1;
    }
    entries
        .iter()
        .map(|(label, id)| {
            if counts[label.as_str()] > 1 && label != id {
                format!("{label} · {id}")
            } else {
                label.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini4_family_matching_is_explicit_and_does_not_mix_generations() {
        for id in [
            "gemini-4",
            "gemini-4-flash",
            "gemini-4.1-pro",
            "models/gemini-4.0-flash",
        ] {
            assert!(
                is_gemini4(&ModelQuota {
                    id: id.into(),
                    ..Default::default()
                }),
                "{id}"
            );
        }
        for name in ["Gemini 4", "Gemini4 Flash", "Google Gemini 4.1 Pro"] {
            assert!(
                is_gemini4(&ModelQuota {
                    id: "opaque-catalog-id".into(),
                    display_name: name.into(),
                    ..Default::default()
                }),
                "{name}"
            );
        }
        for name in [
            "Gemini 3",
            "Gemini 5 Pro",
            "Gemini40 Flash",
            "Gemini 40",
            "NotGemini4",
            "Gemini4x",
        ] {
            assert!(
                !is_gemini4(&ModelQuota {
                    display_name: name.into(),
                    ..Default::default()
                }),
                "{name}"
            );
        }
        for id in ["gemini-3-flash", "gemini-5", "gemini-40-pro", "gemini-4x"] {
            assert!(
                !is_gemini4(&ModelQuota {
                    id: id.into(),
                    display_name: "Gemini 4".into(),
                    ..Default::default()
                }),
                "{id}"
            );
        }
    }

    #[test]
    fn absent_zero_disabled_and_tiny_positive_quota_are_not_conflated() {
        assert_eq!(percentage(None), "未知");
        assert_eq!(percentage(Some(0.0)), "0.0%");
        assert_eq!(percentage(Some(0.000_001)), "<0.1%");
        assert_eq!(percentage(Some(0.42)), "42.0%");
        assert_eq!(percentage(Some(f64::NAN)), "未知");
        assert_eq!(percentage(Some(1.2)), "未知");
        assert_eq!(
            DisplayGroup::new(
                "fixture",
                &[&ModelQuota {
                    disabled: true,
                    remaining_fraction: Some(0.57),
                    ..Default::default()
                }]
            )
            .preview_value(),
            "禁用 57.0%"
        );
    }

    #[test]
    fn model_titles_and_reset_strings_reuse_safe_quota_display() {
        let model = ModelQuota {
            id: "gemini-4-flash".into(),
            display_name: "Gemini 4 1//TITLE_SECRET_CANARY".into(),
            reset_time: Some("ya29.RESET_SECRET_CANARY".into()),
            ..Default::default()
        };
        let view = DisplayGroup::new(&model.id, &[&model]);
        assert!(!view.short.contains("TITLE_SECRET_CANARY"));
        assert!(!view.reset(false).contains("RESET_SECRET_CANARY"));
    }

    #[test]
    fn catalog_lists_enabled_models_without_known_exhaustion_before_merging_depths() {
        let mut disabled = quota("a", "已禁用基准", Some(1.0));
        disabled.disabled = true;
        let mut only_disabled = quota("c-low", "已禁用 (Low)", None);
        only_disabled.disabled = true;
        let check = AccountCheck {
            models: vec![
                disabled,
                quota("a-high", "可用基础模型 (High)", Some(0.000_001)),
                quota("a-low", "已耗尽的档位", Some(0.0)),
                quota("b", "完全耗尽", Some(0.0)),
                only_disabled,
                quota("d", "", None),
                quota("e", "同名", Some(1.0)),
                quota("f", "同名", Some(0.5)),
            ],
            ..Default::default()
        };
        assert_eq!(
            available_model_list(Some(&check)),
            "可用基础模型\nd\n同名 · e\n同名 · f"
        );
    }

    fn quota(id: &str, name: &str, value: Option<f64>) -> ModelQuota {
        ModelQuota {
            id: id.into(),
            display_name: name.into(),
            remaining_fraction: value,
            reset_time: Some("2033-06-01T08:00:00Z".into()),
            ..Default::default()
        }
    }

    #[test]
    fn identical_depth_readings_collapse_without_changing_order_or_source_ids() {
        let check = AccountCheck {
            models: vec![
                quota("gemini-4-carbon-high", "Gemini 4 Carbon (High)", Some(0.42)),
                quota("gemini-4-argon", "Gemini 4 Argon", Some(0.57)),
                quota("gemini-4-carbon-low", "Gemini 4 Carbon (Low)", Some(0.42)),
                quota("gemini-4-carbon", "Gemini 4 Carbon", Some(0.42)),
                quota(
                    "gemini-4-hydrogen-xhigh",
                    "Gemini 4 Hydrogen (XHigh)",
                    Some(0.68),
                ),
            ],
            ..Default::default()
        };
        let original_ids = check
            .models
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>();
        let groups: Vec<_> = models(&check).collect();
        assert_eq!(groups.len(), 3);
        assert_eq!(
            groups.iter().map(|g| g.short.as_str()).collect::<Vec<_>>(),
            ["Carbon", "Argon", "Hydrogen"]
        );
        assert_eq!(groups[0].count, 3);
        assert!(!groups[0].has_differences());
        assert_eq!(groups[0].preview_value(), "42.0%");
        assert_eq!(
            available_model_list(Some(&check)),
            "Gemini 4 Carbon\nGemini 4 Argon\nGemini 4 Hydrogen"
        );
        assert_eq!(
            original_ids,
            check
                .models
                .iter()
                .map(|m| m.id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn depth_key_preserves_versions_modes_and_distinct_ids_with_equal_names() {
        for suffix in ["-extra-low", "-low", "-medium", "-high", "-xhigh"] {
            assert_eq!(
                base_id(&format!("gemini-4-model{suffix}")),
                ("gemini-4-model", true)
            );
        }
        assert_eq!(
            base_id("  GEMINI-4-MODEL-EXTRA-LOW  "),
            ("GEMINI-4-MODEL", true)
        );
        assert_eq!(
            base_id("gemini-4-model-high-low"),
            ("gemini-4-model-high", true)
        );
        for id in [
            "gemini-4-model-thinking",
            "gemini-4-model-tiered",
            "gemini-4-model@default",
            "gemini-4-model-high-preview",
            "gemini-4-model-extra",
            "gemini-4-model-flow",
        ] {
            assert_eq!(base_id(id), (id, false));
        }
        let check = AccountCheck {
            models: [
                "gemini-4-model-high",
                "gemini-4.1-model-high",
                "gemini-5-model-high",
                "gemini-4-model-thinking",
                "opaque-a-high",
                "opaque-b-high",
            ]
            .into_iter()
            .map(|id| quota(id, "Gemini 4 Same name (High)", Some(0.42)))
            .collect(),
            ..Default::default()
        };
        assert_eq!(grouped(check.models.iter()).len(), 6);
        assert_eq!(models(&check).len(), 5); // Numeric Gemini 5 ID wins over the label.
        let nameless = [
            quota("", "Gemini 4 Same", None),
            quota("", "Gemini 4 Same", None),
        ];
        assert_eq!(grouped(nameless.iter()).len(), 2);
    }

    #[test]
    fn differing_depths_preserve_range_unknown_reset_and_disabled_state_in_one_row() {
        let mut high = quota("gemini-4-carbon-high", "Gemini 4 Carbon (High)", Some(0.8));
        high.disabled = true;
        high.reset_time = Some("2033-06-02T08:00:00Z".into());
        let mut unknown = quota("gemini-4-carbon-medium", "Gemini 4 Carbon (Medium)", None);
        unknown.reset_time = None;
        let check = AccountCheck {
            models: vec![
                quota("gemini-4-carbon-low", "Gemini 4 Carbon (Low)", Some(0.2)),
                high,
                unknown,
            ],
            ..Default::default()
        };
        let groups: Vec<_> = models(&check).collect();
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.minimum, Some(0.2));
        assert_eq!(group.maximum, Some(0.8));
        assert_eq!(group.unknown, 1);
        assert!(group.has_differences());
        assert_eq!(group.preview_value(), "部禁 20.0%–80.0% ?");
        assert!(group.reset(true).contains("不同"));
        assert_eq!(available_model_list(Some(&check)), "Gemini 4 Carbon");
    }

    #[test]
    fn empty_catalog_distinguishes_a_missing_snapshot_from_a_failed_catalog_request() {
        let mut check = AccountCheck::default();
        assert!(available_model_list(None).contains("尚无模型目录缓存"));
        assert!(available_model_list(Some(&check)).contains("暂无可用模型"));
        check.endpoints.push(crate::quota::EndpointResult {
            operation: "fetchAvailableModels".into(),
            status: CheckStatus::Forbidden,
            detail: String::new(),
        });
        assert!(available_model_list(Some(&check)).contains("获取模型目录失败"));
        check.endpoints[0].operation = "retrieveUserQuotaSummary".into();
        check.models.push(quota("exhausted", "已耗尽", Some(0.0)));
        assert!(available_model_list(Some(&check)).contains("暂无可用模型"));
    }

    #[test]
    fn grouped_unknown_zero_tiny_and_redacted_values_remain_distinct() {
        let mut check = AccountCheck {
            models: vec![
                quota("gemini-4-carbon-high", "Gemini 4 中文碳模型 (High)", None),
                quota("gemini-4-carbon-low", "Gemini 4 中文碳模型 (Low)", None),
            ],
            ..Default::default()
        };
        assert!(models(&check)
            .next()
            .unwrap()
            .preview_value()
            .contains("未知"));
        check.models[0].remaining_fraction = Some(0.0);
        let mixed = models(&check).next().unwrap().preview_value();
        assert!(mixed.contains("0.0%") && mixed.contains('?'));
        assert!(!mixed.contains("耗尽"));
        check.models[0].remaining_fraction = Some(0.000_001);
        let tiny = models(&check).next().unwrap().preview_value();
        assert!(tiny.contains("<0.1%") && tiny.contains('?') && !tiny.contains("耗尽"));
        for model in &mut check.models {
            model.id = model.id.replace("carbon", "1//ID_GROUP_CANARY");
            model.display_name = "Gemini 4 1//NAME_GROUP_CANARY (High)".into();
            model.reset_time = Some("ya29.RESET_GROUP_CANARY".into());
        }
        let details = available_model_list(Some(&check));
        let preview = models(&check).next().unwrap();
        for canary in ["ID_GROUP_CANARY", "NAME_GROUP_CANARY", "RESET_GROUP_CANARY"] {
            assert!(!details.contains(canary));
            assert!(!preview.short.contains(canary) && !preview.reset(false).contains(canary));
        }
    }
}
