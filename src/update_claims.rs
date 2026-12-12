use aws_sdk_dynamodb::{Client, types::AttributeValue::N};
use chrono::Utc;

pub struct UpdateClaims {
    client: Client,
    table: String,
}

#[derive(Debug, thiserror::Error)]
#[error("could not reserve the Telegram update")]
pub struct ClaimUnavailable;

impl UpdateClaims {
    pub async fn from_env() -> anyhow::Result<Self> {
        let table = std::env::var("TG_UPDATE_TABLE")?;
        anyhow::ensure!(!table.trim().is_empty(), "TG_UPDATE_TABLE is empty");
        let config =
            aws_config::load_defaults(aws_config::BehaviorVersion::latest())
                .await;
        Ok(Self {
            client: Client::new(&config),
            table,
        })
    }

    pub async fn claim(&self, id: i64) -> Result<bool, ClaimUnavailable> {
        let now = Utc::now().timestamp();
        // Expired rows can remain visible until DynamoDB runs TTL cleanup.
        let result = self
            .client
            .put_item()
            .table_name(&self.table)
            .item("update_id", N(id.to_string()))
            .item("expires_at", N((now + 86400).to_string()))
            .condition_expression(
                "attribute_not_exists(update_id) OR expires_at <= :now",
            )
            .expression_attribute_values(":now", N(now.to_string()))
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(err)
                if err.as_service_error().is_some_and(|e| {
                    e.is_conditional_check_failed_exception()
                }) =>
            {
                Ok(false)
            }
            Err(_) => Err(ClaimUnavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::config::{BehaviorVersion, Credentials, Region};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    impl UpdateClaims {
        pub(crate) fn for_test(server: &MockServer) -> Self {
            let config = aws_sdk_dynamodb::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .credentials_provider(Credentials::new(
                    "test", "test", None, None, "test",
                ))
                .region(Region::new("us-east-1"))
                .endpoint_url(server.uri())
                .build();
            Self {
                client: Client::from_conf(config),
                table: "updates".into(),
            }
        }
    }

    async fn attempt(
        status: u16,
        body: &str,
    ) -> Result<bool, ClaimUnavailable> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("content-type", "application/x-amz-json-1.0")
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let claims = UpdateClaims::for_test(&server);
        let result = claims.claim(123).await;
        let requests = server.received_requests().await.unwrap();
        let data = requests[0].body_json::<serde_json::Value>().unwrap();
        assert_eq!(data["Item"]["update_id"]["N"], "123");
        assert!(
            data["ConditionExpression"]
                .as_str()
                .unwrap()
                .contains("attribute_not_exists")
        );
        assert!(data["Item"]["expires_at"]["N"].is_string());
        result
    }

    #[tokio::test]
    async fn reserves_only_new_updates() {
        assert!(attempt(200, "{}").await.unwrap());
        assert!(
            !attempt(400, r#"{"__type":"ConditionalCheckFailedException"}"#)
                .await
                .unwrap()
        );
        assert!(
            attempt(400, r#"{"__type":"AccessDeniedException"}"#)
                .await
                .is_err()
        );
    }
}
