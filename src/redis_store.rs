//! Upstash Redis (REST) store with the same chainable shape as `worker::kv::KvStore`,
//! so the history / login-guard / session modules use it unchanged.
//!
//! Cloudflare KV hit its account-wide free quota, so mail logs, the login guard
//! and sessions moved to Upstash Redis. Configure with the secrets
//! `UPSTASH_REDIS_REST_URL` and `UPSTASH_REDIS_REST_TOKEN`; when they are absent
//! the store is a safe no-op (reads miss, writes are dropped) so the worker still
//! serves — set the secrets to enable persistence.

use worker::{Env, Fetch, Headers, Method, Request, RequestInit};

use crate::secret_or_var;

#[derive(Debug)]
#[allow(dead_code)] // read via the Debug derive in callers" format!("{e:?}")
pub struct UpstashError(pub String);

#[derive(Clone)]
pub struct UpstashStore {
    url: String,
    token: String,
}

impl UpstashStore {
    pub fn from_env(env: &Env) -> Self {
        Self {
            url: secret_or_var(env, "UPSTASH_REDIS_REST_URL")
                .trim()
                .trim_end_matches('/')
                .to_string(),
            token: secret_or_var(env, "UPSTASH_REDIS_REST_TOKEN").trim().to_string(),
        }
    }

    fn enabled(&self) -> bool {
        !self.url.is_empty() && !self.token.is_empty()
    }

    /// Runs one Redis command via the Upstash REST API, returning the raw `result`
    /// field (Null for a nil reply, and Null when unconfigured).
    async fn command_value(&self, args: &[&str]) -> Result<serde_json::Value, UpstashError> {
        if !self.enabled() {
            return Ok(serde_json::Value::Null);
        }
        let body = serde_json::to_string(args).map_err(|e| UpstashError(format!("{e:?}")))?;
        let headers = Headers::new();
        headers
            .set("Authorization", &format!("Bearer {}", self.token))
            .map_err(|e| UpstashError(format!("{e:?}")))?;
        headers
            .set("Content-Type", "application/json")
            .map_err(|e| UpstashError(format!("{e:?}")))?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(wasm_bindgen::JsValue::from_str(&body)));
        let req =
            Request::new_with_init(&self.url, &init).map_err(|e| UpstashError(format!("{e:?}")))?;
        let mut resp = Fetch::Request(req)
            .send()
            .await
            .map_err(|e| UpstashError(format!("{e:?}")))?;
        let status = resp.status_code();
        let text = resp.text().await.map_err(|e| UpstashError(format!("{e:?}")))?;
        if !(200..300).contains(&status) {
            return Err(UpstashError(format!("upstash status {status}: {text}")));
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| UpstashError(format!("{e:?}")))?;
        Ok(value.get("result").cloned().unwrap_or(serde_json::Value::Null))
    }

    /// Runs one Redis command, returning the `result` as text (None for a nil
    /// reply). A no-op when unconfigured.
    async fn command(&self, args: &[&str]) -> Result<Option<String>, UpstashError> {
        match self.command_value(args).await? {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::String(s) => Ok(Some(s)),
            other => Ok(Some(other.to_string())),
        }
    }

    /// MGET several keys in one round trip — one entry per key, None for a
    /// nil/missing value. Replaces an N+1 loop of GETs with a single command.
    pub async fn mget(&self, keys: &[String]) -> Result<Vec<Option<String>>, UpstashError> {
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let mut args: Vec<&str> = Vec::with_capacity(keys.len() + 1);
        args.push("MGET");
        for key in keys {
            args.push(key.as_str());
        }
        match self.command_value(&args).await? {
            serde_json::Value::Array(items) => Ok(items
                .into_iter()
                .map(|item| match item {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s),
                    other => Some(other.to_string()),
                })
                .collect()),
            _ => Ok(vec![None; keys.len()]),
        }
    }

    pub fn get(&self, key: &str) -> UpstashGet<'_> {
        UpstashGet {
            store: self,
            key: key.to_string(),
        }
    }

    pub fn put(&self, key: &str, value: String) -> Result<UpstashPut<'_>, UpstashError> {
        Ok(UpstashPut {
            store: self,
            key: key.to_string(),
            value,
            ttl: None,
        })
    }

    pub async fn delete(&self, key: &str) -> Result<(), UpstashError> {
        self.command(&["DEL", key]).await.map(|_| ())
    }
}

pub struct UpstashGet<'a> {
    store: &'a UpstashStore,
    key: String,
}

impl UpstashGet<'_> {
    pub async fn text(self) -> Result<Option<String>, UpstashError> {
        self.store.command(&["GET", &self.key]).await
    }
}

pub struct UpstashPut<'a> {
    store: &'a UpstashStore,
    key: String,
    value: String,
    ttl: Option<u64>,
}

impl UpstashPut<'_> {
    pub fn expiration_ttl(mut self, ttl: u64) -> Self {
        self.ttl = Some(ttl);
        self
    }

    pub async fn execute(self) -> Result<(), UpstashError> {
        if let Some(ttl) = self.ttl {
            let ttl_s = ttl.to_string();
            self.store
                .command(&["SET", &self.key, &self.value, "EX", &ttl_s])
                .await?;
        } else {
            self.store.command(&["SET", &self.key, &self.value]).await?;
        }
        Ok(())
    }
}
