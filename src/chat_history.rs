use std::time::Duration;

use aws_sdk_dynamodb::{
    Client,
    types::AttributeValue::{N, S},
};
use chrono::Utc;
use tokio::sync::OnceCell;

pub struct Store {
    client: Client,
    table: String,
}

pub async fn configured() -> Option<&'static Store> {
    static STORE: OnceCell<Option<Store>> = OnceCell::const_new();
    STORE
        .get_or_init(|| async {
            if cfg!(debug_assertions) {
                return None;
            }
            let table = std::env::var("TG_HISTORY_TABLE").ok()?;
            if table.trim().is_empty() {
                return None;
            }
            let config = aws_config::load_defaults(
                aws_config::BehaviorVersion::latest(),
            )
            .await;
            Some(Store {
                client: Client::new(&config),
                table,
            })
        })
        .await
        .as_ref()
}

impl Store {
    pub async fn append(
        &self,
        chat: i64,
        question: &str,
        answer: &str,
        ttl: Duration,
    ) -> anyhow::Result<()> {
        let now = Utc::now();
        let key = format!(
            "{:020}-{:016x}",
            now.timestamp_micros(),
            rand::random::<u64>()
        );
        self.client
            .put_item()
            .table_name(&self.table)
            .item("chat_id", N(chat.to_string()))
            .item("turn_id", S(key))
            .item("question", S(question.to_owned()))
            .item("answer", S(answer.to_owned()))
            .item(
                "expires_at",
                N((now.timestamp() + ttl.as_secs() as i64).to_string()),
            )
            .send()
            .await?;
        Ok(())
    }

    pub async fn recent(
        &self,
        chat: i64,
        limit: i32,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let response = self
            .client
            .query()
            .table_name(&self.table)
            .consistent_read(true)
            .key_condition_expression("chat_id = :chat")
            .expression_attribute_values(":chat", N(chat.to_string()))
            .scan_index_forward(false)
            .limit(limit)
            .send()
            .await?;
        let now = Utc::now().timestamp();
        let turns = response
            .items
            .unwrap_or_default()
            .into_iter()
            .rev()
            .filter_map(|mut row| {
                let expiry =
                    row.get("expires_at")?.as_n().ok()?.parse::<i64>().ok()?;
                if expiry <= now {
                    return None;
                }
                match (row.remove("question")?, row.remove("answer")?) {
                    (S(question), S(answer)) => Some((question, answer)),
                    _ => None,
                }
            })
            .collect();
        Ok(turns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::config::{BehaviorVersion, Credentials, Region};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn loads_live_turns_in_order() {
        let server = MockServer::start().await;
        let row = |text: &str, expires: &str| {
            serde_json::json!({
                "question":{"S":text},"answer":{"S":"ok"},"expires_at":{"N":expires}
            })
        };
        let body = serde_json::json!({"Items":[row("new","4102444800"),row("old","4102444800"),row("gone","1")]});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(2)
            .mount(&server)
            .await;
        let config = aws_sdk_dynamodb::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .credentials_provider(Credentials::new(
                "test", "test", None, None, "test",
            ))
            .region(Region::new("us-east-1"))
            .endpoint_url(server.uri())
            .build();
        let store = Store {
            client: Client::from_conf(config),
            table: "history".into(),
        };
        store
            .append(123, "new", "ok", Duration::from_secs(3600))
            .await
            .unwrap();
        let turns = store.recent(123, 12).await.unwrap();
        assert_eq!(
            turns,
            vec![("old".into(), "ok".into()), ("new".into(), "ok".into())]
        );
        let requests = server.received_requests().await.unwrap();
        let write = requests[0].body_json::<serde_json::Value>().unwrap();
        assert_eq!(write["Item"]["chat_id"]["N"], "123");
        assert!(write["Item"]["expires_at"]["N"].is_string());
        let query = requests[1].body_json::<serde_json::Value>().unwrap();
        assert_eq!(query["ScanIndexForward"], false);
        assert_eq!(query["Limit"], 12);
    }
}
