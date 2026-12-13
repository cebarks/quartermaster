use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const MAX_RAID_REJECTION_BYTES: usize = 256;

pub struct FikaClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl FikaClient {
    pub fn new(base_url: &str, api_key: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(true)
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.to_string(),
            api_key,
        })
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path.trim_start_matches('/'))
    }

    /// POST /fika/api/restartheadless — send ShutdownClient WS message to headless
    pub async fn shutdown_headless(&self, profile_id: &str) -> Result<()> {
        let resp = self
            .http
            .post(self.api_url("/fika/api/restartheadless"))
            .bearer_auth(&self.api_key)
            .header("requestcompressed", "0")
            .json(&serde_json::json!({ "profileId": profile_id }))
            .send()
            .await
            .context("failed to call Fika restartheadless API")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Fika restartheadless returned {status}: {body}");
        }
        Ok(())
    }

    /// POST /fika/presence/get — player presence (SPT static route)
    pub async fn presence(&self) -> Result<Vec<FikaPlayerPresence>> {
        let resp = self
            .http
            .post(self.api_url("/fika/presence/get"))
            .header("requestcompressed", "0")
            .header("responsecompressed", "0")
            .json(&serde_json::json!({}))
            .send()
            .await
            .context("failed to call Fika presence API")?;
        if !resp.status().is_success() {
            anyhow::bail!("Fika presence API returned {}", resp.status());
        }
        let body: Vec<FikaPlayerPresence> = resp
            .json()
            .await
            .context("failed to parse Fika presence response")?;
        Ok(body)
    }

    /// POST /fika/raid/headless/start — request a headless raid (SPT static route).
    /// Returns an accepted match only after rejecting HTTP errors, Fika errors, and missing IDs.
    pub async fn start_headless_raid(
        &self,
        req: &StartHeadlessRaidRequest,
    ) -> Result<StartHeadlessRaidResponse> {
        let resp = self
            .http
            .post(self.api_url("/fika/raid/headless/start"))
            .header("requestcompressed", "0")
            .header("responsecompressed", "0")
            .json(req)
            .send()
            .await
            .context("failed to call Fika start headless raid API")?;
        if !resp.status().is_success() {
            anyhow::bail!("Fika start headless raid API returned {}", resp.status());
        }

        let response: StartHeadlessRaidResponse = resp
            .json()
            .await
            .context("failed to parse start raid response")?;
        if let Some(error) = response.error.as_deref() {
            if error.len() > MAX_RAID_REJECTION_BYTES {
                anyhow::bail!(
                    "Fika headless raid start rejected (upstream error exceeds {MAX_RAID_REJECTION_BYTES} bytes)"
                );
            }
            anyhow::bail!("Fika headless raid start rejected: {error}");
        }
        if !response
            .match_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        {
            anyhow::bail!("Fika headless raid start returned no match ID");
        }
        Ok(response)
    }

    /// POST /fika/notification/push — broadcast notification (SPT static route)
    pub async fn push_notification(&self, message: &str, icon: u8) -> Result<()> {
        let resp = self
            .http
            .post(self.api_url("/fika/notification/push"))
            .header("requestcompressed", "0")
            .header("responsecompressed", "0")
            .json(&serde_json::json!({
                "notification": message,
                "notificationIcon": icon,
                "type": 3
            }))
            .send()
            .await
            .context("failed to push Fika notification")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Fika push notification returned {status}: {body}");
        }
        Ok(())
    }

    /// POST /fika/api/sendmessage — send message to a player
    pub async fn send_message(&self, profile_id: &str, message: &str) -> Result<()> {
        let resp = self
            .http
            .post(self.api_url("/fika/api/sendmessage"))
            .bearer_auth(&self.api_key)
            .header("requestcompressed", "0")
            .json(&serde_json::json!({
                "profileId": profile_id,
                "message": message
            }))
            .send()
            .await
            .context("failed to send Fika message")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Fika sendmessage returned {status}: {body}");
        }
        Ok(())
    }

    /// GET /fika/api/data — read sendable items from the Fika catalogue
    pub async fn get_items(&self) -> Result<FikaGetItemsResponse> {
        let resp = self
            .http
            .get(self.api_url("/fika/api/data"))
            .bearer_auth(&self.api_key)
            .header("requestcompressed", "0")
            .send()
            .await
            .context("failed to call Fika items API")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Fika items API returned {status}: {body}");
        }
        resp.json()
            .await
            .context("failed to parse Fika items response")
    }

    /// POST /fika/api/senditem — send item to a player via in-game mail
    pub async fn send_item(&self, req: &FikaSendItemRequest) -> Result<()> {
        let resp = self
            .http
            .post(self.api_url("/fika/api/senditem"))
            .bearer_auth(&self.api_key)
            .header("requestcompressed", "0")
            .json(req)
            .send()
            .await
            .context("failed to call Fika senditem API")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Fika senditem returned {status}: {body}");
        }
        Ok(())
    }

    /// POST /fika/api/senditemtoall — send item to multiple players
    pub async fn send_item_to_all(&self, req: &FikaSendItemToAllRequest) -> Result<()> {
        let resp = self
            .http
            .post(self.api_url("/fika/api/senditemtoall"))
            .bearer_auth(&self.api_key)
            .header("requestcompressed", "0")
            .json(req)
            .send()
            .await
            .context("failed to call Fika senditemtoall API")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Fika senditemtoall returned {status}: {body}");
        }
        Ok(())
    }
}

impl std::fmt::Debug for FikaClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FikaClient")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

// --- Response types ---

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // fields populated by serde deserialization from Fika API
pub struct FikaPlayerPresence {
    /// Present only when the Fika backend exposes a player identity.
    pub profile_id: Option<String>,
    pub nickname: String,
    pub level: i32,
    pub activity: u8,
    pub activity_started_timestamp: i64,
    pub raid_information: Option<FikaRaidInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // fields populated by serde deserialization from Fika API
pub struct FikaRaidInfo {
    pub location: String,
    pub side: i32,
    pub time: i32,
    pub started: bool,
    pub match_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartHeadlessRaidRequest {
    #[serde(rename = "headlessSessionID")]
    pub headless_session_id: String,
    pub location_id: String,
    pub time: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_and_weather_settings: Option<serde_json::Value>,
    pub use_event: bool,
    pub side: i32,
    pub spawn_place: i32,
    pub metabolism_disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_settings: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waves_settings: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_raid_settings: Option<serde_json::Value>,
}

#[derive(Debug)]
pub struct StartHeadlessRaidResponse {
    pub match_id: Option<String>,
    pub error: Option<String>,
}

impl<'de> Deserialize<'de> for StartHeadlessRaidResponse {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ResponseVisitor;

        impl<'de> serde::de::Visitor<'de> for ResponseVisitor {
            type Value = StartHeadlessRaidResponse;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a Fika headless raid response object")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut match_id: Option<Option<String>> = None;
                let mut error: Option<Option<String>> = None;
                let mut result: Option<StartHeadlessRaidResponse> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "matchId" => {
                            if match_id.is_some() {
                                return Err(serde::de::Error::duplicate_field("matchId"));
                            }
                            match_id = Some(map.next_value()?);
                        }
                        "error" => {
                            if error.is_some() {
                                return Err(serde::de::Error::duplicate_field("error"));
                            }
                            error = Some(map.next_value()?);
                        }
                        "Result" => {
                            if result.is_some() {
                                return Err(serde::de::Error::duplicate_field("Result"));
                            }
                            result = Some(map.next_value()?);
                        }
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }

                let error = error.flatten();
                // Fika currently serializes Task<T>; keep its Result without hiding outer errors.
                if let Some(mut result) = result {
                    if error.is_some() {
                        result.error = error;
                    }
                    Ok(result)
                } else {
                    Ok(StartHeadlessRaidResponse {
                        match_id: match_id.flatten(),
                        error,
                    })
                }
            }
        }

        deserializer.deserialize_map(ResponseVisitor)
    }
}

#[derive(Debug, Deserialize)]
pub struct FikaGetItemsResponse {
    pub items: HashMap<String, FikaItemInfo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FikaItemInfo {
    pub name: String,
    pub description: String,
    #[serde(rename = "stackable")]
    pub stack_amount: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FikaSendItemRequest {
    pub profile_id: String,
    pub item_tpl: String,
    pub amount: i32,
    pub message: String,
    pub fir: bool,
    pub expiration_days: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FikaSendItemToAllRequest {
    pub profile_ids: Vec<String>,
    pub item_tpl: String,
    pub amount: i32,
    pub message: String,
    pub fir: bool,
    pub expiration_days: i32,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn presence_reads_current_players_without_profile_ids() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/fika/presence/get"))
            .and(header("requestcompressed", "0"))
            .and(header("responsecompressed", "0"))
            .and(body_json(serde_json::json!({})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "nickname": "OnlinePlayer",
                    "level": 24,
                    "activity": 0,
                    "activityStartedTimestamp": 1700000000_i64,
                    "raidInformation": null
                }])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let players = client.presence().await.unwrap();

        assert_eq!(players.len(), 1);
        assert_eq!(players[0].nickname, "OnlinePlayer");
        assert_eq!(players[0].level, 24);
        assert_eq!(players[0].activity, 0);
        assert!(players[0].raid_information.is_none());
    }

    #[tokio::test]
    async fn presence_accepts_null_and_supplied_profile_ids() {
        for profile_id in [
            serde_json::Value::Null,
            serde_json::json!("bbbbbbbbbbbbbbbbbbbbbbbb"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/presence/get"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                        "profileId": profile_id,
                        "nickname": "OnlinePlayer",
                        "level": 24,
                        "activity": 1,
                        "activityStartedTimestamp": 1700000000_i64,
                        "raidInformation": {
                            "location": "bigmap",
                            "side": 0,
                            "time": 0,
                            "started": true,
                            "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa"
                        }
                    }])),
                )
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let players = client.presence().await.unwrap();
            assert_eq!(players.len(), 1);
            assert_eq!(
                players[0].raid_information.as_ref().unwrap().location,
                "bigmap"
            );
        }
    }

    #[tokio::test]
    async fn presence_accepts_empty_player_list() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/fika/presence/get"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        assert!(client.presence().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn presence_rejects_http_errors_even_with_valid_player_list() {
        for status in [401, 404, 500] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/presence/get"))
                .respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!([])))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let error = client.presence().await.unwrap_err().to_string();
            assert!(error.contains(&status.to_string()), "{error}");
        }
    }

    #[tokio::test]
    async fn presence_rejects_malformed_player_data() {
        for body in [serde_json::json!({"players": []}), serde_json::json!([{}])] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/presence/get"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            assert!(client.presence().await.is_err());
        }
    }

    fn start_raid_request() -> StartHeadlessRaidRequest {
        StartHeadlessRaidRequest {
            headless_session_id: "aaaaaaaaaaaaaaaaaaaaaaaa".into(),
            location_id: "bigmap".into(),
            time: 1,
            time_and_weather_settings: None,
            use_event: true,
            side: 0,
            spawn_place: 0,
            metabolism_disabled: false,
            bot_settings: None,
            waves_settings: None,
            custom_raid_settings: None,
        }
    }

    fn task_wrapped_start_response(result: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "Result": result,
            "Id": 1,
            "Status": 5,
            "IsCanceled": false,
            "IsCompleted": true,
            "IsCompletedSuccessfully": true,
            "CreationOptions": 0,
            "IsFaulted": false
        })
    }

    #[tokio::test]
    async fn start_headless_raid_sends_fika_request_contract() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/fika/raid/headless/start"))
            .and(header("requestcompressed", "0"))
            .and(header("responsecompressed", "0"))
            .and(body_json(serde_json::json!({
                "headlessSessionID": "aaaaaaaaaaaaaaaaaaaaaaaa",
                "locationId": "bigmap",
                "time": 1,
                "useEvent": true,
                "side": 0,
                "spawnPlace": 0,
                "metabolismDisabled": false
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa",
                "error": null
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let response = client
            .start_headless_raid(&start_raid_request())
            .await
            .unwrap();
        assert_eq!(
            response.match_id.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[tokio::test]
    async fn start_headless_raid_accepts_direct_and_task_wrapped_match_ids() {
        let direct = serde_json::json!({"matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null});
        for body in [direct.clone(), task_wrapped_start_response(direct)] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/raid/headless/start"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let response = client
                .start_headless_raid(&start_raid_request())
                .await
                .unwrap();
            assert_eq!(
                response.match_id.as_deref(),
                Some("aaaaaaaaaaaaaaaaaaaaaaaa")
            );
            assert!(response.error.is_none());
        }
    }

    #[tokio::test]
    async fn start_headless_raid_propagates_fika_errors_before_match_ids() {
        let rejected = serde_json::json!({
            "matchId": null,
            "error": "This headless client is not available."
        });
        for body in [
            rejected.clone(),
            task_wrapped_start_response(rejected),
            serde_json::json!({
                "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa",
                "error": "This headless client is not available."
            }),
            serde_json::json!({
                "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa",
                "Result": {"matchId": null, "error": "This headless client is not available."}
            }),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/raid/headless/start"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let error = client
                .start_headless_raid(&start_raid_request())
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("This headless client is not available."),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn start_headless_raid_rejects_missing_or_malformed_match_ids() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"unrelated": true}),
            serde_json::json!({"Response": {"matchId": "aaaaaaaaaaaaaaaaaaaaaaaa"}}),
            serde_json::json!({"error": null}),
            serde_json::json!({"matchId": null}),
            serde_json::json!({"matchId": ""}),
            serde_json::json!({"matchId": " \t\n"}),
            serde_json::json!({"matchId": 42}),
            task_wrapped_start_response(serde_json::json!({})),
            task_wrapped_start_response(serde_json::json!({"matchId": null})),
            task_wrapped_start_response(serde_json::json!({"matchId": "  "})),
            task_wrapped_start_response(serde_json::Value::Null),
            task_wrapped_start_response(serde_json::json!("invalid")),
            serde_json::json!({"Result": null, "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa"}),
            serde_json::json!([]),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/raid/headless/start"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let result = client.start_headless_raid(&start_raid_request()).await;
            assert!(
                result.is_err(),
                "accepted invalid start response {body}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn start_headless_raid_rejects_http_errors_even_with_match_id() {
        for status in [401, 404, 500] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/raid/headless/start"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(serde_json::json!({
                        "matchId": "aaaaaaaaaaaaaaaaaaaaaaaa",
                        "error": null
                    })),
                )
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let error = client
                .start_headless_raid(&start_raid_request())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(&status.to_string()), "{error}");
        }
    }

    #[tokio::test]
    async fn start_headless_raid_rejects_non_json_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/fika/raid/headless/start"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not JSON"))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        assert!(client
            .start_headless_raid(&start_raid_request())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn start_headless_raid_rejects_positional_arrays() {
        for body in [
            serde_json::json!(["aaaaaaaaaaaaaaaaaaaaaaaa", null]),
            task_wrapped_start_response(serde_json::json!(["aaaaaaaaaaaaaaaaaaaaaaaa", null])),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/raid/headless/start"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let result = client.start_headless_raid(&start_raid_request()).await;
            assert!(
                result.is_err(),
                "accepted positional response {body}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn start_headless_raid_rejects_duplicate_contract_fields() {
        for body in [
            r#"{"matchId":"aaaaaaaaaaaaaaaaaaaaaaaa","error":"rejected","error":null}"#,
            r#"{"matchId":null,"matchId":"aaaaaaaaaaaaaaaaaaaaaaaa","error":null}"#,
            r#"{"Result":{"matchId":"aaaaaaaaaaaaaaaaaaaaaaaa","error":"rejected","error":null}}"#,
            r#"{"Result":{"matchId":null,"error":"rejected"},"Result":{"matchId":"aaaaaaaaaaaaaaaaaaaaaaaa","error":null}}"#,
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/fika/raid/headless/start"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
            let result = client.start_headless_raid(&start_raid_request()).await;
            assert!(
                result.is_err(),
                "accepted duplicate contract fields {body}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn start_headless_raid_preserves_outer_rejection_with_successful_result() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/fika/raid/headless/start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": "outer rejection",
                "Result": {"matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let error = client
            .start_headless_raid(&start_raid_request())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outer rejection"), "{error}");
    }

    async fn redirecting_server(
        route: &str,
        verb: &str,
        destination_body: serde_json::Value,
    ) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(303).insert_header("Location", "/redirected"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/redirected"))
            .respond_with(ResponseTemplate::new(200).set_body_json(destination_body))
            .expect(0)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn presence_rejects_redirects_without_following_them() {
        let server = redirecting_server("/fika/presence/get", "POST", serde_json::json!([])).await;
        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let error = client.presence().await.unwrap_err();
        assert!(error.to_string().contains("303"), "{error}");
    }

    #[tokio::test]
    async fn start_headless_raid_rejects_redirects_without_following_them() {
        let server = redirecting_server(
            "/fika/raid/headless/start",
            "POST",
            serde_json::json!({"matchId": "aaaaaaaaaaaaaaaaaaaaaaaa", "error": null}),
        )
        .await;
        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let error = client
            .start_headless_raid(&start_raid_request())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("303"), "{error}");
    }

    #[tokio::test]
    async fn get_items_rejects_redirects_without_following_them() {
        let server =
            redirecting_server("/fika/api/data", "GET", serde_json::json!({"items": {}})).await;
        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let error = client.get_items().await.unwrap_err();
        assert!(error.to_string().contains("303"), "{error}");
    }

    #[tokio::test]
    async fn start_headless_raid_bounds_oversized_rejection_messages() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/fika/raid/headless/start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "matchId": null,
                "error": "oversized-upstream-detail".repeat(512)
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".into()).unwrap();
        let error = client
            .start_headless_raid(&start_raid_request())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.len() < 512, "error retained {} bytes", error.len());
        assert!(!error.contains("oversized-upstream-detail"));
    }

    #[tokio::test]
    async fn get_items_reads_current_fika_catalogue() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fika/api/data"))
            .and(header("Authorization", "Bearer test-key"))
            .and(header("requestcompressed", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": {
                    "544fb45d4bdc2dee738b4568": {
                        "name": "Salewa first aid kit",
                        "description": "Medical kit",
                        "stackable": 10
                    }
                },
                "quests": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".to_string()).unwrap();
        let response = client.get_items().await.unwrap();

        assert_eq!(response.items.len(), 1);
        let item = &response.items["544fb45d4bdc2dee738b4568"];
        assert_eq!(item.name, "Salewa first aid kit");
        assert_eq!(item.description, "Medical kit");
        assert_eq!(item.stack_amount, 10);
    }

    #[tokio::test]
    async fn get_items_accepts_empty_catalogue() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fika/api/data"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": {},
                "quests": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = FikaClient::new(&server.uri(), "test-key".to_string()).unwrap();
        assert!(client.get_items().await.unwrap().items.is_empty());
    }

    #[tokio::test]
    async fn get_items_propagates_http_errors_without_legacy_fallback() {
        for status in [401, 404, 500] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/fika/api/data"))
                .respond_with(ResponseTemplate::new(status).set_body_string("catalogue failed"))
                .expect(1)
                .mount(&server)
                .await;

            let client = FikaClient::new(&server.uri(), "test-key".to_string()).unwrap();
            let error = client.get_items().await.unwrap_err().to_string();
            assert!(error.contains(&status.to_string()), "{error}");
            assert!(error.contains("catalogue failed"), "{error}");

            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url.path(), "/fika/api/data");
        }
    }
}
