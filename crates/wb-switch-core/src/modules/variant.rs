//! WorkBuddy 国内版与国际版的网络接口。
use crate::modules::config::{
    CHECKIN_API_PREFIX, WORKBUDDY_API_ENDPOINT, WORKBUDDY_API_PREFIX, WORKBUDDY_PLATFORM,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const AI_API_ENDPOINT: &str = "https://www.workbuddy.ai";
/// 国际版 OAuth `platform` 参数。
const AI_OAUTH_PLATFORM: &str = "workbuddy-ai";
/// 账号 / 响应 `domain` 判据：该后缀视为国际版。
const AI_DOMAIN_SUFFIX: &str = ".workbuddy.ai";
/// 国际版 billing 接口前缀（实测形态；国内版为 config 里的 `/v2/billing/meter`）。
const AI_BILLING_PREFIX: &str = "/billing/meter";

fn has_ai_domain_suffix(domain: &str) -> bool {
    domain
        .trim()
        .to_ascii_lowercase()
        .ends_with(AI_DOMAIN_SUFFIX)
}

/// WorkBuddy 档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WbVariant {
    /// 国内版。
    Cn,
    /// 国际版。
    Ai,
}

impl WbVariant {
    /// 档位名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Ai => "ai",
        }
    }

    pub fn from_account(account: &Value) -> Self {
        if account["variant"] == "ai" {
            Self::Ai
        } else {
            Self::Cn
        }
    }

    /// 域名是否与本档位相符。
    ///
    /// 国际版期望 `.workbuddy.ai` 后缀，国内版期望非该后缀；空域名无法判定，
    /// 视为相符（由调用方按各自的兼容策略决定是否放行）。
    pub fn matches_domain(self, domain: &str) -> bool {
        let domain = domain.trim();
        if domain.is_empty() {
            return true;
        }
        match self {
            Self::Ai => has_ai_domain_suffix(domain),
            Self::Cn => !has_ai_domain_suffix(domain),
        }
    }

    // -----------------------------------------------------------------------
    // 网络
    // -----------------------------------------------------------------------

    /// API 基址。
    pub fn api_endpoint(self) -> &'static str {
        match self {
            Self::Cn => WORKBUDDY_API_ENDPOINT,
            Self::Ai => AI_API_ENDPOINT,
        }
    }

    /// 设备码流程接口前缀（两档位相同）。
    pub fn api_prefix(self) -> &'static str {
        WORKBUDDY_API_PREFIX
    }

    /// OAuth `platform` 参数。
    pub fn oauth_platform(self) -> &'static str {
        match self {
            Self::Cn => WORKBUDDY_PLATFORM,
            Self::Ai => AI_OAUTH_PLATFORM,
        }
    }

    /// billing 接口路径候选（顺序即回落顺序）。
    ///
    /// 国内版只返回给定路径本身，与改造前逐字一致；国际版实测走
    /// `/billing/meter/...`，故先试去掉 `/v2` 的形态，再回落 `/v2/...`。
    /// **只有 HTTP 404 才允许换下一个候选**（401/10085/传输错误都不是路径问题）。
    pub fn billing_paths(self, path: &str) -> Vec<String> {
        match self {
            Self::Cn => vec![path.to_string()],
            Self::Ai => {
                let primary = path
                    .strip_prefix(CHECKIN_API_PREFIX)
                    .map(|rest| format!("{AI_BILLING_PREFIX}{rest}"))
                    .unwrap_or_else(|| path.to_string());
                let fallback = format!("/v2{primary}");
                if fallback == primary {
                    vec![primary]
                } else {
                    vec![primary, fallback]
                }
            }
        }
    }

    pub fn supports_checkin(self) -> bool {
        self == Self::Cn
    }
}
