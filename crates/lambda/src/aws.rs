//! Hand-written AWS client: DynamoDB JSON API, IoT Data publish and SSM, signed with SigV4.

use crate::attr::{from_item, to_attr, to_attr_map};
use crate::env::{Aws, Web, WebResponse};
use crate::sigv4::{self, Credentials, Scope};
use crate::{Error, now_ms_system};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub struct AwsClient {
    http: reqwest::Client,
    creds: Credentials,
    region: String,
    table: String,
    iot_endpoint: String,
}

impl AwsClient {
    pub fn from_env(http: reqwest::Client, table: &str, iot_endpoint: &str) -> Result<Self, Error> {
        let var = |k: &str| {
            std::env::var(k).map_err(|_| Error::new(format!("environment variable {k} is not set")))
        };
        Ok(AwsClient {
            http,
            creds: Credentials {
                access_key: var("AWS_ACCESS_KEY_ID")?,
                secret_key: var("AWS_SECRET_ACCESS_KEY")?,
                session_token: std::env::var("AWS_SESSION_TOKEN").ok(),
            },
            region: var("AWS_REGION")?,
            table: table.to_string(),
            iot_endpoint: iot_endpoint.to_string(),
        })
    }

    async fn send(
        &self,
        service: &str,
        host: &str,
        path: &str,
        query: &str,
        extra: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Result<(u16, Vec<u8>), Error> {
        let amz_date = sigv4::amz_date(now_ms_system() / 1000);
        let mut headers = vec![
            ("host".to_string(), host.to_string()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(t) = &self.creds.session_token {
            headers.push(("x-amz-security-token".into(), t.clone()));
        }
        headers.extend(extra);
        let auth = sigv4::authorization(
            &self.creds,
            &Scope {
                region: &self.region,
                service,
            },
            &amz_date,
            "POST",
            path,
            query,
            &headers,
            &body,
        );
        let mut url = format!("https://{host}{path}");
        if !query.is_empty() {
            url.push('?');
            url.push_str(query);
        }
        let mut req = self.http.post(url).header("authorization", auth);
        for (k, v) in headers.iter().filter(|(k, _)| k != "host") {
            req = req.header(k, v);
        }
        let resp =
            req.body(body).send().await.map_err(|e| {
                Error::new(format!("{service} request failed: {}", e.without_url()))
            })?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| Error::new(format!("{service} response failed: {}", e.without_url())))?;
        Ok((status, bytes.to_vec()))
    }

    /// Calls a JSON-1.0/1.1 API (`X-Amz-Target`).
    async fn json_call(
        &self,
        service: &str,
        version: &str,
        target: &str,
        body: &Value,
    ) -> Result<Value, Error> {
        let host = format!("{service}.{}.amazonaws.com", self.region);
        let extra = vec![
            (
                "content-type".to_string(),
                format!("application/x-amz-json-{version}"),
            ),
            ("x-amz-target".to_string(), target.to_string()),
        ];
        let payload = serde_json::to_vec(body).map_err(|e| Error::new(e.to_string()))?;
        let (status, bytes) = self.send(service, &host, "/", "", extra, payload).await?;
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status / 100 != 2 {
            let typ = v["__type"].as_str().unwrap_or("unknown");
            let typ = typ.rsplit('#').next().unwrap_or(typ);
            return Err(Error::new(format!("{target} failed: HTTP {status} {typ}")));
        }
        Ok(v)
    }

    async fn ddb(&self, op: &str, body: Value) -> Result<Value, Error> {
        self.json_call("dynamodb", "1.0", &format!("DynamoDB_20120810.{op}"), &body)
            .await
    }
}

fn key(pk: &str) -> Value {
    json!({"pk": {"S": pk}})
}

impl Aws for AwsClient {
    async fn get_item(&self, pk: &str) -> Result<Option<Value>, Error> {
        let r = self
            .ddb(
                "GetItem",
                json!({"TableName": self.table, "Key": key(pk), "ConsistentRead": false}),
            )
            .await?;
        r.get("Item")
            .and_then(Value::as_object)
            .map(from_item)
            .transpose()
    }

    async fn batch_get(&self, pks: &[String]) -> Result<HashMap<String, Value>, Error> {
        let keys: Vec<Value> = pks.iter().map(|p| key(p)).collect();
        let r = self
            .ddb(
                "BatchGetItem",
                json!({"RequestItems": {self.table.clone(): {"Keys": keys, "ConsistentRead": false}}}),
            )
            .await?;
        let mut out = HashMap::new();
        for item in r["Responses"][&self.table].as_array().into_iter().flatten() {
            if let Some(m) = item.as_object() {
                let v = from_item(m)?;
                if let Some(pk) = v["pk"].as_str() {
                    out.insert(pk.to_string(), v.clone());
                }
            }
        }
        Ok(out)
    }

    async fn put_item(&self, item: &Value) -> Result<Option<Value>, Error> {
        let map = item
            .as_object()
            .ok_or_else(|| Error::new("item is not an object"))?;
        let r = self
            .ddb(
                "PutItem",
                json!({"TableName": self.table, "Item": to_attr_map(map), "ReturnValues": "ALL_OLD"}),
            )
            .await?;
        r.get("Attributes")
            .and_then(Value::as_object)
            .map(from_item)
            .transpose()
    }

    async fn update_item(&self, pk: &str, set: &Map<String, Value>) -> Result<(), Error> {
        let mut names = Map::new();
        let mut values = Map::new();
        let mut parts = Vec::new();
        for (i, (k, v)) in set.iter().enumerate() {
            names.insert(format!("#k{i}"), json!(k));
            values.insert(format!(":v{i}"), to_attr(v));
            parts.push(format!("#k{i} = :v{i}"));
        }
        self.ddb(
            "UpdateItem",
            json!({"TableName": self.table, "Key": key(pk),
                "UpdateExpression": format!("SET {}", parts.join(", ")),
                "ExpressionAttributeNames": names, "ExpressionAttributeValues": values}),
        )
        .await?;
        Ok(())
    }

    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), Error> {
        let path = format!("/topics/{}", sigv4::uri_encode(topic, false));
        let (status, _) = self
            .send(
                "iotdevicegateway",
                &self.iot_endpoint,
                &path,
                "qos=1",
                Vec::new(),
                payload,
            )
            .await?;
        if status / 100 == 2 {
            Ok(())
        } else {
            Err(Error::new(format!("IoT publish failed: HTTP {status}")))
        }
    }

    async fn ssm_get(&self, names: &[String]) -> Result<HashMap<String, String>, Error> {
        let r = self
            .json_call(
                "ssm",
                "1.1",
                "AmazonSSM.GetParameters",
                &json!({"Names": names, "WithDecryption": true}),
            )
            .await?;
        let mut out = HashMap::new();
        for p in r["Parameters"].as_array().into_iter().flatten() {
            if let (Some(n), Some(v)) = (p["Name"].as_str(), p["Value"].as_str()) {
                out.insert(n.to_string(), v.to_string());
            }
        }
        Ok(out)
    }
}

/// Plain HTTPS client for Amazon endpoints (LWA, profile, event gateway).
pub struct WebClient {
    pub http: reqwest::Client,
}

impl WebClient {
    async fn finish(r: reqwest::RequestBuilder) -> Result<WebResponse, Error> {
        let resp = r
            .send()
            .await
            .map_err(|e| Error::new(format!("HTTP request failed: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| Error::new(format!("HTTP response failed: {}", e.without_url())))?;
        Ok(WebResponse {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        })
    }
}

impl Web for WebClient {
    async fn get_bearer(&self, url: &str, token: &str) -> Result<WebResponse, Error> {
        Self::finish(self.http.get(url).bearer_auth(token)).await
    }

    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<WebResponse, Error> {
        Self::finish(self.http.post(url).form(form)).await
    }

    async fn post_json(&self, url: &str, bearer: &str, body: &Value) -> Result<WebResponse, Error> {
        Self::finish(self.http.post(url).bearer_auth(bearer).json(body)).await
    }
}
