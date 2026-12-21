//! App Store Connect REST client (status/queries and TestFlight group changes only).
//!
//! UNVERIFIED AGAINST A REAL ACCOUNT: endpoint paths, filters and attribute
//! names below follow Apple's documented JSON:API shape as recalled while
//! building M2 and are exercised only against the deterministic mock in
//! `tools/fake-asc`.

use crate::jwt::JwtSigner;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_BASE_URL: &str = "https://api.appstoreconnect.apple.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const PAGE_LIMIT: u32 = 200;
/// Refresh the token this long before it expires.
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AscError {
    /// Network failure, timeout, 429 or 5xx: retry later.
    #[error("App Store Connect unavailable: {0}")]
    Unavailable(String),
    /// 401/403: the API key is wrong, revoked or lacks a role.
    #[error("App Store Connect denied access: {0}")]
    Unauthorized(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// Other 4xx.
    #[error("App Store Connect rejected the request: {0}")]
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessingState {
    Processing,
    Failed,
    Invalid,
    Valid,
    Unknown(String),
}

impl ProcessingState {
    fn parse(s: &str) -> Self {
        match s {
            "PROCESSING" => Self::Processing,
            "FAILED" => Self::Failed,
            "INVALID" => Self::Invalid,
            "VALID" => Self::Valid,
            other => Self::Unknown(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AscApp {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AscBuild {
    pub id: String,
    /// `CFBundleVersion` as Apple reports it (the build number).
    pub build_number: String,
    pub processing_state: ProcessingState,
    /// `None` until someone answers the export-compliance question.
    pub uses_non_exempt_encryption: Option<bool>,
    pub expired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BetaGroup {
    pub id: String,
    pub name: String,
    pub is_internal: bool,
    pub has_access_to_all_builds: bool,
}

/// An App Store version (the thing that goes to review), not a TestFlight build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStoreVersion {
    pub id: String,
    pub version_string: String,
    /// `appStoreState`, e.g. `PREPARE_FOR_SUBMISSION`.
    pub state: String,
    /// `MANUAL`, `AFTER_APPROVAL` or `SCHEDULED`.
    pub release_type: Option<String>,
    /// The build currently selected for this version, if any.
    pub build_id: Option<String>,
}

/// A review submission that is not finished yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSubmission {
    pub id: String,
    pub state: String,
}

#[async_trait]
pub trait AscApi: Send + Sync {
    async fn find_app(&self, bundle_id: &str) -> Result<Option<AscApp>, AscError>;
    /// Newest builds first, at most one page (200).
    async fn list_builds(
        &self,
        app_id: &str,
        short_version: Option<&str>,
        build_number: Option<&str>,
    ) -> Result<Vec<AscBuild>, AscError>;
    async fn get_build(&self, build_id: &str) -> Result<AscBuild, AscError>;
    async fn beta_groups(&self, app_id: &str) -> Result<Vec<BetaGroup>, AscError>;
    /// Group ids the build already belongs to.
    async fn build_group_ids(&self, build_id: &str) -> Result<Vec<String>, AscError>;
    async fn add_build_to_group(&self, group_id: &str, build_id: &str) -> Result<(), AscError>;
    /// `internalBuildState` of the build's beta detail (e.g. `READY_FOR_BETA_TESTING`).
    async fn internal_build_state(&self, build_id: &str) -> Result<Option<String>, AscError>;

    // ---- App Store release (submit for review). Never called by the TestFlight flow. ----
    /// iOS App Store versions of the app with this version string.
    async fn app_store_versions(&self, app_id: &str, version: &str) -> Result<Vec<AppStoreVersion>, AscError>;
    /// Review submissions of the app that are still open (not completed/cancelled).
    async fn open_review_submissions(&self, app_id: &str) -> Result<Vec<ReviewSubmission>, AscError>;
    async fn select_build(&self, version_id: &str, build_id: &str) -> Result<(), AscError>;
    async fn set_release_type_manual(&self, version_id: &str) -> Result<(), AscError>;
    /// Sets "What's New" on every localization of the version; returns how many were changed.
    async fn set_whats_new(&self, version_id: &str, text: &str) -> Result<usize, AscError>;
    /// Creates a review submission, adds the version and submits it. Returns the submission id.
    async fn submit_for_review(&self, app_id: &str, version_id: &str) -> Result<String, AscError>;
}

pub struct HttpAsc {
    http: reqwest::Client,
    base: String,
    signer: JwtSigner,
    token: Mutex<Option<(String, u64)>>,
}

impl HttpAsc {
    pub fn new(base_url: &str, signer: JwtSigner) -> Result<Self, AscError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("jbb-agent")
            .build()
            .map_err(|e| AscError::Unavailable(format!("cannot build HTTP client: {e}")))?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_string(),
            signer,
            token: Mutex::new(None),
        })
    }

    fn bearer(&self) -> Result<String, AscError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let mut guard = self
            .token
            .lock()
            .map_err(|_| AscError::Unavailable("token cache poisoned".into()))?;
        if let Some((t, exp)) = guard.as_ref()
            && *exp > now + TOKEN_REFRESH_MARGIN_SECS
        {
            return Ok(t.clone());
        }
        let token = self
            .signer
            .token(now)
            .map_err(|e| AscError::Unauthorized(e.to_string()))?;
        *guard = Some((token.clone(), now + crate::jwt::TOKEN_LIFETIME_SECS));
        Ok(token)
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value, AscError> {
        let mut req = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .bearer_auth(self.bearer()?)
            .query(query);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| {
            // Never include the URL query or headers: only the error class.
            AscError::Unavailable(if e.is_timeout() {
                "request timed out".into()
            } else if e.is_connect() {
                "connection failed".into()
            } else {
                "request failed".into()
            })
        })?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| AscError::Unavailable("could not read response".into()))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(AscError::Unavailable("response too large".into()));
        }
        let value: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        if status.is_success() {
            return Ok(value);
        }
        let detail = value["errors"][0]["detail"]
            .as_str()
            .or_else(|| value["errors"][0]["title"].as_str())
            .unwrap_or("no detail")
            .chars()
            .take(300)
            .collect::<String>();
        let msg = format!("HTTP {}: {detail}", status.as_u16());
        Err(match status.as_u16() {
            401 | 403 => AscError::Unauthorized(msg),
            404 => AscError::NotFound(msg),
            408 | 429 | 500..=599 => AscError::Unavailable(msg),
            _ => AscError::Rejected(msg),
        })
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, AscError> {
        self.call(reqwest::Method::GET, path, query, None).await
    }
}

fn parse_build(v: &Value) -> Option<AscBuild> {
    let a = &v["attributes"];
    Some(AscBuild {
        id: v["id"].as_str()?.to_string(),
        build_number: a["version"].as_str()?.to_string(),
        processing_state: ProcessingState::parse(a["processingState"].as_str().unwrap_or("PROCESSING")),
        uses_non_exempt_encryption: a["usesNonExemptEncryption"].as_bool(),
        expired: a["expired"].as_bool().unwrap_or(false),
    })
}

#[async_trait]
impl AscApi for HttpAsc {
    async fn find_app(&self, bundle_id: &str) -> Result<Option<AscApp>, AscError> {
        let v = self
            .get(
                "/v1/apps",
                &[("filter[bundleId]", bundle_id.to_string()), ("limit", "2".into())],
            )
            .await?;
        Ok(v["data"][0]["id"].as_str().map(|id| AscApp { id: id.to_string() }))
    }

    async fn list_builds(
        &self,
        app_id: &str,
        short_version: Option<&str>,
        build_number: Option<&str>,
    ) -> Result<Vec<AscBuild>, AscError> {
        let mut q = vec![
            ("filter[app]", app_id.to_string()),
            ("sort", "-uploadedDate".to_string()),
            ("limit", PAGE_LIMIT.to_string()),
        ];
        if let Some(v) = short_version {
            q.push(("filter[preReleaseVersion.version]", v.to_string()));
        }
        if let Some(n) = build_number {
            q.push(("filter[version]", n.to_string()));
        }
        let v = self.get("/v1/builds", &q).await?;
        Ok(v["data"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_build).collect())
            .unwrap_or_default())
    }

    async fn get_build(&self, build_id: &str) -> Result<AscBuild, AscError> {
        let v = self.get(&format!("/v1/builds/{build_id}"), &[]).await?;
        parse_build(&v["data"]).ok_or_else(|| AscError::Unavailable("unexpected build response".into()))
    }

    async fn beta_groups(&self, app_id: &str) -> Result<Vec<BetaGroup>, AscError> {
        let v = self
            .get(
                &format!("/v1/apps/{app_id}/betaGroups"),
                &[("limit", PAGE_LIMIT.to_string())],
            )
            .await?;
        Ok(v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|g| {
                        Some(BetaGroup {
                            id: g["id"].as_str()?.to_string(),
                            name: g["attributes"]["name"].as_str()?.to_string(),
                            is_internal: g["attributes"]["isInternalGroup"].as_bool().unwrap_or(false),
                            has_access_to_all_builds: g["attributes"]["hasAccessToAllBuilds"]
                                .as_bool()
                                .unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn build_group_ids(&self, build_id: &str) -> Result<Vec<String>, AscError> {
        let v = self
            .get(
                &format!("/v1/builds/{build_id}/relationships/betaGroups"),
                &[("limit", PAGE_LIMIT.to_string())],
            )
            .await?;
        Ok(v["data"]
            .as_array()
            .map(|a| a.iter().filter_map(|g| g["id"].as_str().map(str::to_string)).collect())
            .unwrap_or_default())
    }

    async fn add_build_to_group(&self, group_id: &str, build_id: &str) -> Result<(), AscError> {
        let body = json!({ "data": [{ "type": "builds", "id": build_id }] });
        self.call(
            reqwest::Method::POST,
            &format!("/v1/betaGroups/{group_id}/relationships/builds"),
            &[],
            Some(body),
        )
        .await
        .map(|_| ())
    }

    async fn internal_build_state(&self, build_id: &str) -> Result<Option<String>, AscError> {
        let v = self
            .get(
                "/v1/buildBetaDetails",
                &[("filter[build]", build_id.to_string()), ("limit", "1".into())],
            )
            .await?;
        Ok(v["data"][0]["attributes"]["internalBuildState"]
            .as_str()
            .map(str::to_string))
    }

    async fn app_store_versions(&self, app_id: &str, version: &str) -> Result<Vec<AppStoreVersion>, AscError> {
        let v = self
            .get(
                &format!("/v1/apps/{app_id}/appStoreVersions"),
                &[
                    ("filter[platform]", "IOS".into()),
                    ("filter[versionString]", version.to_string()),
                    ("include", "build".into()),
                    ("limit", "20".into()),
                ],
            )
            .await?;
        Ok(v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        Some(AppStoreVersion {
                            id: x["id"].as_str()?.to_string(),
                            version_string: x["attributes"]["versionString"].as_str()?.to_string(),
                            state: x["attributes"]["appStoreState"]
                                .as_str()
                                .unwrap_or("UNKNOWN")
                                .to_string(),
                            release_type: x["attributes"]["releaseType"].as_str().map(str::to_string),
                            build_id: x["relationships"]["build"]["data"]["id"].as_str().map(str::to_string),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn open_review_submissions(&self, app_id: &str) -> Result<Vec<ReviewSubmission>, AscError> {
        let v = self
            .get(
                &format!("/v1/apps/{app_id}/reviewSubmissions"),
                &[
                    ("filter[platform]", "IOS".into()),
                    (
                        "filter[state]",
                        "READY_FOR_REVIEW,WAITING_FOR_REVIEW,IN_REVIEW,UNRESOLVED_ISSUES".into(),
                    ),
                    ("limit", "20".into()),
                ],
            )
            .await?;
        Ok(v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        Some(ReviewSubmission {
                            id: x["id"].as_str()?.to_string(),
                            state: x["attributes"]["state"].as_str().unwrap_or("UNKNOWN").to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn select_build(&self, version_id: &str, build_id: &str) -> Result<(), AscError> {
        let body = json!({ "data": { "type": "builds", "id": build_id } });
        self.call(
            reqwest::Method::PATCH,
            &format!("/v1/appStoreVersions/{version_id}/relationships/build"),
            &[],
            Some(body),
        )
        .await
        .map(|_| ())
    }

    async fn set_release_type_manual(&self, version_id: &str) -> Result<(), AscError> {
        let body = json!({ "data": {
            "type": "appStoreVersions", "id": version_id, "attributes": { "releaseType": "MANUAL" } } });
        self.call(
            reqwest::Method::PATCH,
            &format!("/v1/appStoreVersions/{version_id}"),
            &[],
            Some(body),
        )
        .await
        .map(|_| ())
    }

    async fn set_whats_new(&self, version_id: &str, text: &str) -> Result<usize, AscError> {
        let v = self
            .get(
                &format!("/v1/appStoreVersions/{version_id}/appStoreVersionLocalizations"),
                &[("limit", "50".into())],
            )
            .await?;
        let ids: Vec<String> = v["data"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x["id"].as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        for id in &ids {
            let body = json!({ "data": {
                "type": "appStoreVersionLocalizations", "id": id, "attributes": { "whatsNew": text } } });
            self.call(
                reqwest::Method::PATCH,
                &format!("/v1/appStoreVersionLocalizations/{id}"),
                &[],
                Some(body),
            )
            .await?;
        }
        Ok(ids.len())
    }

    async fn submit_for_review(&self, app_id: &str, version_id: &str) -> Result<String, AscError> {
        let created = self
            .call(
                reqwest::Method::POST,
                "/v1/reviewSubmissions",
                &[],
                Some(json!({ "data": {
                    "type": "reviewSubmissions",
                    "attributes": { "platform": "IOS" },
                    "relationships": { "app": { "data": { "type": "apps", "id": app_id } } },
                } })),
            )
            .await?;
        let id = created["data"]["id"]
            .as_str()
            .ok_or_else(|| AscError::Unavailable("unexpected review submission response".into()))?
            .to_string();
        self.call(
            reqwest::Method::POST,
            "/v1/reviewSubmissionItems",
            &[],
            Some(json!({ "data": {
                "type": "reviewSubmissionItems",
                "relationships": {
                    "reviewSubmission": { "data": { "type": "reviewSubmissions", "id": id } },
                    "appStoreVersion": { "data": { "type": "appStoreVersions", "id": version_id } },
                },
            } })),
        )
        .await?;
        self.call(
            reqwest::Method::PATCH,
            &format!("/v1/reviewSubmissions/{id}"),
            &[],
            Some(json!({ "data": {
                "type": "reviewSubmissions", "id": id, "attributes": { "submitted": true } } })),
        )
        .await?;
        Ok(id)
    }
}
