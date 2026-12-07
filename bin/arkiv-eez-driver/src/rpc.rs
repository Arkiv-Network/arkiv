use alloy_rpc_types_engine::{Claims, JwtSecret};
use eyre::{Result, ensure, eyre};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{path::Path, time::Duration};

pub struct Rpc {
    client: reqwest::Client,
    url: reqwest::Url,
    jwt: Option<JwtSecret>,
}

#[derive(Serialize)]
struct Request<'a, Params> {
    jsonrpc: &'static str,
    id: u8,
    method: &'a str,
    params: Params,
}

impl Rpc {
    pub fn new(url: String, jwt_file: Option<&Path>) -> Result<Self> {
        let url = reqwest::Url::parse(&url)?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "unsupported RPC URL scheme"
        );
        ensure!(
            jwt_file.is_none()
                || url.scheme() == "https"
                || matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
            "plain HTTP Engine RPC must use a loopback address"
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            url,
            jwt: jwt_file.map(JwtSecret::from_file).transpose()?,
        })
    }

    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<T> {
        let mut request = self.client.post(self.url.clone()).json(&Request {
            jsonrpc: "2.0",
            id: 1,
            method,
            params,
        });
        if let Some(jwt) = &self.jwt {
            request = request.bearer_auth(jwt.encode(&Claims::with_current_timestamp())?);
        }
        let mut response = request
            .send()
            .await
            .map_err(|error| eyre!("{method}: {}", error.without_url()))?
            .error_for_status()
            .map_err(|error| eyre!("{method}: {}", error.without_url()))?;
        const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
        ensure!(
            response
                .content_length()
                .is_none_or(|len| len <= MAX_RESPONSE_BYTES as u64),
            "{method}: RPC response exceeds the byte limit"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| eyre!("{method}: {}", error.without_url()))?
        {
            ensure!(
                chunk.len() <= MAX_RESPONSE_BYTES - bytes.len(),
                "{method}: RPC response exceeds the byte limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let mut response: serde_json::Map<String, Value> = serde_json::from_slice(&bytes)?;
        ensure!(
            response.get("id").is_some_and(|id| *id == 1)
                && response
                    .get("jsonrpc")
                    .is_some_and(|version| *version == "2.0"),
            "{method}: mismatched JSON-RPC response"
        );
        if let Some(error) = response.get("error") {
            return Err(eyre!("{method}: {error}"));
        }
        let value = response
            .remove("result")
            .ok_or_else(|| eyre!("{method}: missing result"))?;
        serde_json::from_value(value).map_err(|error| eyre!("{method}: {error}"))
    }
}
