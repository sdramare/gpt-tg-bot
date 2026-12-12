// Constructor derives emit explicit field initializers.
#![allow(clippy::redundant_field_names)]

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::Utc;
use derive_more::Constructor;
use derive_new::new;
use dyn_fmt::AsStrFormatExt;
use lambda_http::{Request, RequestPayloadExt};
use rand::rngs::SmallRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use thiserror::Error;
use tokio::time::{sleep, timeout};
use tracing::{Instrument, error, info, instrument, warn};

use crate::event_handler::EventHandler;
use crate::gpt_client::{CompletionResult, GptInteractor};
use crate::tg_client::{
    Chat, Message, PRIVATE_CHAT, PhotoSize, TelegramInteractor, Update,
};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(100);
const NOTICE_TIMEOUT: Duration = Duration::from_secs(5);

const VOICE_REPLY_THRESHOLD: i32 = 90;

enum Reply<'a> {
    Text { prompt: String, first_name: String },
    Photo { caption: String, photo: PhotoSize },
    Reaction(&'a str),
}

#[derive(new)]
pub struct Config {
    #[new(value = "None")]
    claims: Option<crate::update_claims::UpdateClaims>,
    name_map: HashMap<String, String>,
    preamble: String,
    dummy_answers: Vec<String>,
    tg_bot_allow_chats: Vec<i64>,
    tg_bot_names: Vec<String>,
    #[new(value = "false")]
    pub voice_enabled: bool,
    #[new(value = "false")]
    pub auto_leave_enabled: bool,
    #[new(value = "std::time::Duration::from_secs(20)")]
    pub message_delay: Duration,
    #[new(value = "None")]
    pub bot_id: Option<i64>,
}

#[derive(Constructor)]
pub struct TgBot<
    TgClient: TelegramInteractor,
    GptClient: GptInteractor,
    R: RngExt,
> {
    gpt_client: GptClient,
    private_gpt_client: GptClient,
    tg_client: TgClient,
    config: Config,
    rng: fn() -> R,
}

impl<TgClient: TelegramInteractor, GptClient: GptInteractor, R: RngExt>
    TgBot<TgClient, GptClient, R>
{
    pub fn with_claims(
        mut self,
        claims: crate::update_claims::UpdateClaims,
    ) -> Self {
        self.config.claims = Some(claims);
        self
    }

    pub async fn process_message(
        &self,
        message: Message,
    ) -> anyhow::Result<()> {
        self.process_update(message, None).await
    }

    async fn process_update(
        &self,
        message: Message,
        update_id: Option<i64>,
    ) -> anyhow::Result<()> {
        let Some((chat, reply)) = self.route(message, update_id) else {
            return Ok(());
        };

        // Claim before any side effects, including heartbeats and timeouts.
        if let (Some(id), Some(claims)) = (update_id, &self.config.claims)
            && !claims.claim(id).await?
        {
            return Ok(());
        }

        let chat_id = chat.id;
        let heartbeat =
            chat.is_private() && self.config.message_delay < RESPONSE_TIMEOUT;
        let process = async {
            tokio::select! {
                result = self.send_reply(chat, reply) => result,
                _ = self.heartbeats(chat_id), if heartbeat => unreachable!(),
            }
        };
        self.await_response(chat_id, RESPONSE_TIMEOUT, process)
            .await
    }

    async fn await_response(
        &self,
        chat_id: i64,
        budget: Duration,
        process: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        match timeout(budget, process).await {
            Ok(result) => result,
            Err(_) => {
                let _ = timeout(
                    NOTICE_TIMEOUT,
                    self.tg_client.send_message(
                        chat_id,
                        "Я не знаю что на это ответить",
                        None,
                    ),
                )
                .await;
                bail!("response timeout")
            }
        }
    }

    async fn heartbeats(&self, chat_id: i64) {
        loop {
            sleep(self.config.message_delay).await;
            if self
                .tg_client
                .send_message(chat_id, "Погоди, надо еще подумать", None)
                .await
                .is_err()
            {
                error!("heartbeat delivery failed");
            }
        }
    }

    fn route(
        &self,
        message: Message,
        update_id: Option<i64>,
    ) -> Option<(Chat, Reply<'_>)> {
        let chat = message.chat;
        let reply_to = message.reply_to_message.as_deref();
        let (mut text, photo) = match message.photo {
            Some(photos) => {
                let photo = photos.into_iter().max_by_key(|p| p.file_size)?;
                let caption = message
                    .caption
                    .unwrap_or_else(|| "Что на картинке?".into());
                (caption, Some(photo))
            }
            None => (message.text?, None),
        };

        // A group link reply can trigger a canned reaction without a mention.
        if photo.is_none()
            && !chat.is_private()
            && reply_to.is_some()
            && text.contains("https://")
            && self.config.tg_bot_allow_chats.contains(&chat.id)
        {
            // Keep the 30% decision stable if Telegram redelivers the update.
            let answer = match update_id {
                Some(id) => {
                    self.random_answer(&mut SmallRng::seed_from_u64(id as u64))
                }
                None => self.random_answer(&mut (self.rng)()),
            }?;
            return Some((chat, Reply::Reaction(answer)));
        }

        let used_name = self.find_bot_name(&text);
        if !should_answer(
            reply_to,
            &chat,
            used_name,
            &self.config.tg_bot_allow_chats,
            self.config.bot_id,
        ) {
            return None;
        }

        let reply = if let Some(photo) = photo {
            Reply::Photo {
                caption: text,
                photo,
            }
        } else {
            if let Some(name) = used_name {
                text.drain(..name.len());
            }
            Reply::Text {
                prompt: text,
                first_name: message.from.first_name,
            }
        };
        Some((chat, reply))
    }

    async fn send_reply(
        &self,
        chat: Chat,
        reply: Reply<'_>,
    ) -> anyhow::Result<()> {
        match reply {
            Reply::Text { prompt, first_name } => {
                self.respond(chat, prompt, self.resolve_first_name(first_name))
                    .await
            }
            Reply::Photo { caption, photo } => {
                info!("photo request");
                let photo_url =
                    self.tg_client.get_file_url(&photo.file_id).await?;
                let result = self
                    .get_image_completion_result(&chat, caption, photo_url)
                    .await;
                self.send_image_response(&chat, result).await
            }
            Reply::Reaction(answer) => {
                self.tg_client
                    .send_message(chat.id, answer, Some("MarkdownV2"))
                    .await
            }
        }
    }

    fn find_bot_name<'a>(&'a self, text: &str) -> Option<&'a str> {
        self.config
            .tg_bot_names
            .iter()
            .map(String::as_str)
            .find(|&name| text.starts_with(name))
    }

    fn resolve_first_name(&self, mut first_name: String) -> String {
        for (name, replacement) in &self.config.name_map {
            first_name = first_name.replace(name, replacement);
        }
        first_name
    }

    #[instrument(skip_all, fields(chat_id = %chat.id))]
    async fn respond(
        &self,
        chat: Chat,
        text: String,
        user_name: String,
    ) -> anyhow::Result<()> {
        let result = self
            .process_and_answer(&chat, &text, &user_name)
            .in_current_span()
            .await
            .context("process text message");

        if let Err(error) = result {
            if !chat.is_private() {
                return Err(error);
            }
            let error_message =
                "Sorry, I could not process this message. Please try again.";
            self.tg_client
                .send_message(chat.id, error_message, "MarkdownV2".into())
                .in_current_span()
                .await?;
            return Err(error);
        }

        info!("complete");
        Ok(())
    }

    async fn process_and_answer(
        &self,
        chat: &Chat,
        text: &str,
        first_name: &str,
    ) -> anyhow::Result<()> {
        self.process_text_message(text, first_name, chat)
            .in_current_span()
            .await
    }

    async fn process_text_message(
        &self,
        text: &str,
        first_name: &str,
        chat: &Chat,
    ) -> anyhow::Result<()> {
        let result = self
            .get_gpt_text_completion(text, first_name, chat)
            .in_current_span()
            .await?;

        match result {
            CompletionResult::Text(ref text) => {
                self.send_text_response(chat, text).in_current_span().await
            }
            CompletionResult::Image(bytes) => {
                info!("sending generated image to TG");
                self.tg_client.send_image(chat.id, bytes).await
            }
        }
    }

    async fn get_gpt_text_completion(
        &self,
        text: &str,
        first_name: &str,
        chat: &Chat,
    ) -> anyhow::Result<CompletionResult> {
        let text = if chat.is_private() {
            text.to_owned()
        } else {
            let mut prepend = self.config.preamble.format(&[first_name]);
            prepend.push_str(text);
            prepend
        };

        info!("ask GPT");

        if chat.is_private() && contains_smart_keyword(&text) {
            info!("smart completion");
            self.gpt_client(chat)
                .get_smart_completion(chat.id, text)
                .in_current_span()
                .await
        } else {
            self.gpt_client(chat)
                .get_completion(chat.id, text)
                .in_current_span()
                .await
        }
    }

    async fn send_text_response(
        &self,
        chat: &Chat,
        result: &str,
    ) -> anyhow::Result<()> {
        info!("sending answer to TG");

        if !chat.is_private() {
            if self.config.auto_leave_enabled
                && (result.contains("из чата")
                    || result.contains("уйти")
                    || result.contains("выйти")
                    || result.contains("выйду"))
            {
                let num = self.get_random_number();
                if num < 20 {
                    self.tg_client
                        .leave_chat(chat.id)
                        .in_current_span()
                        .await?;
                    return Ok(());
                }
            }

            let num = self.get_random_number();
            if self.config.voice_enabled && num >= VOICE_REPLY_THRESHOLD {
                let audio = self
                    .gpt_client(chat)
                    .get_audio(result)
                    .in_current_span()
                    .await?;

                let res = self
                    .tg_client
                    .send_voice(chat.id, audio)
                    .in_current_span()
                    .await;

                if res.is_err() {
                    warn!("voice delivery failed");
                } else {
                    return Ok(());
                }
            }
        }

        self.tg_client
            .send_message(chat.id, result, "MarkdownV2".into())
            .in_current_span()
            .await?;

        Ok(())
    }

    fn gpt_client(&self, chat: &Chat) -> &GptClient {
        if chat.is_private() {
            &self.private_gpt_client
        } else {
            &self.gpt_client
        }
    }

    async fn get_image_completion_result(
        &self,
        chat: &Chat,
        text: String,
        photo_url: String,
    ) -> anyhow::Result<CompletionResult> {
        if chat.is_private() && contains_smart_keyword(&text) {
            info!("smart completion");
            self.gpt_client(chat)
                .get_image_smart_completion(chat.id, text, photo_url)
                .await
        } else {
            self.gpt_client(chat)
                .get_image_completion(chat.id, text, photo_url)
                .await
        }
    }

    async fn send_image_response(
        &self,
        chat: &Chat,
        result: Result<CompletionResult, anyhow::Error>,
    ) -> anyhow::Result<()> {
        info!("sending answer to TG");

        match result {
            Ok(CompletionResult::Image(bytes)) => {
                self.tg_client.send_image(chat.id, bytes).await?;
            }
            Ok(CompletionResult::Text(result)) => {
                self.tg_client
                    .send_message(chat.id, &result, "MarkdownV2".into())
                    .await?;
            }
            Err(error) => {
                if chat.is_private() {
                    let error_message = "Sorry, I could not process this photo. Please try again.";
                    self.tg_client
                        .send_message(
                            chat.id,
                            error_message,
                            "MarkdownV2".into(),
                        )
                        .await?;
                } else {
                    self.tg_client
                        .send_message(
                            chat.id,
                            "Прости, я задумался. Можешь повторить?",
                            "MarkdownV2".into(),
                        )
                        .await?;
                }

                bail!(error)
            }
        };

        info!("complete");
        Ok(())
    }

    fn get_random_number(&self) -> i32 {
        let mut rng = (self.rng)();
        rng.random_range(0..100)
    }

    fn random_answer(&self, rng: &mut impl RngExt) -> Option<&str> {
        if rng.random_range(0..100) >= 30 {
            return None;
        }
        self.config.dummy_answers.choose(rng).map(String::as_str)
    }
}

impl<TgClient: TelegramInteractor, GptClient: GptInteractor, R: RngExt>
    EventHandler for TgBot<TgClient, GptClient, R>
{
    async fn process_event(&self, event: &Request) -> anyhow::Result<()> {
        let update: Option<Update> = event.payload()?;

        match update.and_then(|x| x.message.map(|m| (x.update_id, m))) {
            None => bail!(RequestError::new("message field is missing")),
            Some((update_id, message)) => {
                let utc = Utc::now().naive_utc();
                if message.date < (utc - chrono::Duration::minutes(10)) {
                    warn!(date = ?message.date, "too old message");
                    return Ok(());
                }

                self.process_update(message, Some(update_id)).await?;
            }
        };

        Ok(())
    }
}

fn should_answer(
    reply_to_message: Option<&Message>,
    chat: &Chat,
    used_name: Option<&str>,
    tg_bot_allow_chats: &[i64],
    bot_id: Option<i64>,
) -> bool {
    (tg_bot_allow_chats.contains(&chat.id))
        && (chat.chat_type == PRIVATE_CHAT
            || used_name.is_some()
            || reply_to_message.is_some_and(|reply| {
                reply.from.is_bot && Some(reply.from.id) == bot_id
            }))
}

const KEYWORD: [char; 7] = ['п', 'о', 'д', 'у', 'м', 'а', 'й'];
const PREFIX: [usize; KEYWORD.len()] = prefix_table(KEYWORD);

// The keyword is already lowercase. Only the input needs case folding.
const fn prefix_table<const N: usize>(word: [char; N]) -> [usize; N] {
    let mut table = [0; N];
    let mut i = 1;
    let mut matched = 0;
    while i < N {
        while matched > 0 && word[i] != word[matched] {
            matched = table[matched - 1];
        }
        if word[i] == word[matched] {
            matched += 1;
        }
        table[i] = matched;
        i += 1;
    }
    table
}

fn contains_smart_keyword(text: &str) -> bool {
    let mut matched = 0;
    for ch in text.chars() {
        while matched > 0 && !eq_case_insensitive(KEYWORD[matched], ch) {
            matched = PREFIX[matched - 1];
        }
        if eq_case_insensitive(KEYWORD[matched], ch) {
            matched += 1;
            if matched == KEYWORD.len() {
                return true;
            }
        }
    }
    false
}

fn eq_case_insensitive(a: char, b: char) -> bool {
    let mut a_lower = a.to_lowercase();
    let mut b_lower = b.to_lowercase();
    loop {
        match (a_lower.next(), b_lower.next()) {
            (Some(a_c), Some(b_c)) if a_c == b_c => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[derive(Error, Debug, Constructor)]
#[error("{msg:?}")]
pub struct RequestError {
    pub msg: &'static str,
}

//unit tests
#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::convert::Infallible;

    use chrono::Utc;
    use mockall::mock;
    use mockall::predicate::{always, eq};
    use rand::TryRng;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use crate::event_handler::EventHandler;
    use crate::update_claims::{ClaimUnavailable, UpdateClaims};

    use super::{contains_smart_keyword, prefix_table};
    use crate::gpt_client::{CompletionResult, MockGptInteractor};
    use crate::tg_client::{
        Chat, Message, MockTelegramInteractor, PRIVATE_CHAT, PhotoSize, User,
    };

    use super::{Config, TgBot, should_answer};

    mock! {
        FixedRng {}
        impl TryRng for FixedRng {
            type Error = Infallible;

            fn try_next_u32(&mut self) -> Result<u32, Infallible>;
            fn try_next_u64(&mut self) -> Result<u64, Infallible>;
            fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible>;
        }
    }

    #[test]
    fn smart_keyword_search() {
        assert!(contains_smart_keyword("💭 ПоДуМаЙ ещё"));
        assert!(contains_smart_keyword("подуподумай"));
        assert!(!contains_smart_keyword("Придумай"));
        assert!(!contains_smart_keyword("подума"));
        assert!(!contains_smart_keyword(""));
        assert_eq!(prefix_table(['a', 'b', 'a', 'b', 'a']), [0, 0, 1, 2, 3]);
    }

    // test for should_answer function
    #[test]
    fn test_should_answer() {
        let reply_to_message = build_private_message();
        let chat = Chat {
            id: 123,
            first_name: None,
            last_name: None,
            username: None,
            chat_type: "private".to_string(),
        };
        let used_name = Some("Hello");
        let tg_bot_allow_chats = vec![123];
        assert!(should_answer(
            reply_to_message.as_deref(),
            &chat,
            used_name,
            &tg_bot_allow_chats,
            None
        ));
    }

    #[test]
    fn reply_routing_checks_the_bot_id() {
        let mut reply = build_public_message().unwrap();
        let chat = create_public_message(None, None).chat;
        let matches = |reply: &Message, id| {
            should_answer(Some(reply), &chat, None, &[chat.id], id)
        };
        reply.from.id = 42;
        assert!(!matches(&reply, Some(42)));
        reply.from.is_bot = true;
        assert!(!matches(&reply, Some(43)));
        assert!(!matches(&reply, None));
        assert!(matches(&reply, Some(42)));
    }
    // test for should_answer function for negative case
    #[test]
    fn test_should_answer_negative() {
        let reply_to_message = build_private_message();
        let chat = Chat {
            id: 123,
            first_name: None,
            last_name: None,
            username: None,
            chat_type: "private".to_string(),
        };
        let used_name = Some("Hello");
        let tg_bot_allow_chats = vec![124];
        assert!(!should_answer(
            reply_to_message.as_deref(),
            &chat,
            used_name,
            &tg_bot_allow_chats,
            None
        ));
    }

    fn event(id: i64, fields: serde_json::Value) -> lambda_http::Request {
        let mut message = json!({
            "message_id": 1,
            "date": Utc::now().timestamp(),
            "chat": {"id": 123, "type": "group"},
            "from": {"id": 1, "is_bot": false, "first_name": "Bob"}
        });
        message
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        lambda_http::http::Request::builder()
            .header("content-type", "application/json")
            .body(
                json!({"update_id": id, "message": message})
                    .to_string()
                    .into(),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn ignored_webhooks_make_no_dynamodb_requests() {
        let server = MockServer::start().await;
        let bot = create_bot(
            MockTelegramInteractor::new(),
            MockGptInteractor::new(),
            MockGptInteractor::new(),
        )
        .with_claims(UpdateClaims::for_test(&server));
        for fields in [
            json!({"text":"ordinary conversation"}),
            json!({"text":"https://example.com"}),
            json!({"photo":[{"file_id":"id","file_size":42}]}),
            json!({"photo":[], "caption":"bot_name photo"}),
            json!({"sticker":{}}),
            json!({"text":"bot_name hi","date":0}),
            json!({"text":"bot_name hi","chat":{"id":456,"type":"private"}}),
        ] {
            bot.process_event(&event(42, fields)).await.unwrap();
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn redelivery_claims_the_same_id_and_replies_only_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "__type":"ConditionalCheckFailedException"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut public = MockGptInteractor::new();
        public
            .expect_get_completion()
            .once()
            .returning(|_, _| Ok(CompletionResult::Text("ok".into())));
        let mut tg = MockTelegramInteractor::new();
        tg.expect_send_message().once().returning(|_, _, _| Ok(()));
        let bot = create_bot(tg, MockGptInteractor::new(), public)
            .with_claims(UpdateClaims::for_test(&server));
        let request = event(77, json!({"text":"bot_name hello"}));
        bot.process_event(&request).await.unwrap();
        bot.process_event(&request).await.unwrap();
        for req in server.received_requests().await.unwrap() {
            let item = req.body_json::<serde_json::Value>().unwrap();
            assert_eq!(item["Item"]["update_id"]["N"], "77");
        }
    }

    #[tokio::test]
    async fn claim_failure_prevents_photo_download_and_private_completion() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "__type":"AccessDeniedException"
            })))
            .expect(2)
            .mount(&server)
            .await;
        let bot = create_bot(
            MockTelegramInteractor::new(),
            MockGptInteractor::new(),
            MockGptInteractor::new(),
        )
        .with_claims(UpdateClaims::for_test(&server));
        for fields in [
            json!({"caption":"bot_name photo", "photo":[{"file_id":"id","file_size":5}]}),
            json!({"text":"hello","chat":{"id":123,"type":"private"}}),
        ] {
            let err = bot.process_event(&event(42, fields)).await.unwrap_err();
            assert!(err.is::<ClaimUnavailable>());
        }
    }

    #[tokio::test]
    async fn only_selected_link_reactions_are_claimed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "__type":"ConditionalCheckFailedException"
            })))
            .mount(&server)
            .await;
        let bot = create_bot(
            MockTelegramInteractor::new(),
            MockGptInteractor::new(),
            MockGptInteractor::new(),
        )
        .with_claims(UpdateClaims::for_test(&server));
        let link = || {
            let mut msg =
                create_public_message(Some("https://example.com".into()), None);
            msg.reply_to_message = build_public_message();
            msg
        };
        // Exercise both decisions without depending on a specific RNG sequence.
        for selected in [false, true] {
            let id = (1..100)
                .find(|&id| bot.route(link(), Some(id)).is_some() == selected)
                .unwrap();
            for _ in 0..2 {
                bot.process_update(link(), Some(id)).await.unwrap();
            }
            let count = server.received_requests().await.unwrap().len();
            assert_eq!(count, if selected { 2 } else { 0 });
        }
    }

    //test for process_message function
    #[tokio::test]
    async fn test_process_message() {
        let message = build_public_message().unwrap();
        let mut tg_client = MockTelegramInteractor::new();
        let private_gpt_client = MockGptInteractor::new();
        let mut public_gpt_client = MockGptInteractor::new();

        public_gpt_client
            .expect_get_completion()
            .times(1)
            .with(eq(0), eq("Call me Bob.  Hello".to_string()))
            .returning(|_, _| {
                Ok(CompletionResult::Text("How are you?".into()))
            });

        tg_client
            .expect_send_message()
            .times(1)
            .with(eq(0), eq("How are you?"), eq(Some("MarkdownV2")))
            .returning(|_, _, _| Ok(()));

        let bot = TgBot::new(
            public_gpt_client,
            private_gpt_client,
            tg_client,
            build_test_config(),
            || build_rng(50),
        );
        let result = bot.process_message(*message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn stalled_processing_has_a_separate_deadline() {
        let mut tg = MockTelegramInteractor::new();
        tg.expect_send_message()
            .with(eq(123), always(), eq(None))
            .once()
            .returning(|_, _, _| Ok(()));
        let bot =
            create_bot(tg, MockGptInteractor::new(), MockGptInteractor::new());
        let err = bot
            .await_response(
                123,
                std::time::Duration::from_millis(1),
                std::future::pending(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "response timeout");
        assert!(
            super::RESPONSE_TIMEOUT + super::NOTICE_TIMEOUT
                < std::time::Duration::from_secs(120)
        );
    }
    fn build_rng(res: u32) -> MockFixedRng {
        let mut rng = MockFixedRng::new();
        rng.expect_try_next_u32().returning(move || Ok(res));
        rng
    }

    fn build_test_config() -> Config {
        Config::new(
            HashMap::from_iter(vec![("Sam".to_string(), "Bob".to_string())]),
            "Call me {}. ".to_string(),
            vec![
                "Dummy answer".into(),
                "Another dummy answer".into(),
                "Yet another dummy answer".into(),
            ],
            vec![0],
            vec!["simple bot".into()],
        )
    }

    #[tokio::test]
    async fn group_completion_errors_reach_the_caller() {
        let mut public = MockGptInteractor::new();
        public
            .expect_get_completion()
            .once()
            .returning(|_, _| Err(anyhow::anyhow!("upstream failure")));
        let bot = create_bot(
            MockTelegramInteractor::new(),
            MockGptInteractor::new(),
            public,
        );
        let message =
            create_public_message(Some("bot_name Hello".into()), None);
        let err = bot.process_message(message).await.unwrap_err();
        assert_eq!(err.root_cause().to_string(), "upstream failure");
    }
    // Test when the message contains a photo
    #[tokio::test]
    async fn test_process_message_with_photo() {
        let mut tg_client = MockTelegramInteractor::new();
        let mut gpt_client = MockGptInteractor::new();
        let public_gpt_client = MockGptInteractor::new();

        tg_client
            .expect_get_file_url()
            .times(1)
            .with(eq("file_id"))
            .returning(|_| Ok("url".to_string()));

        gpt_client
            .expect_get_image_completion()
            .times(1)
            .with(
                eq(123),
                eq("Что на картинке?".to_string()),
                eq("url".to_string()),
            )
            .returning(|_, _, _| {
                Ok(CompletionResult::Text("Red image".into()))
            });

        tg_client
            .expect_send_message()
            .times(1)
            .with(eq(123), eq("Red image"), eq(Some("MarkdownV2")))
            .returning(|_, _, _| Ok(()));

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message = create_private_message(
            None,
            Some(vec![PhotoSize {
                file_id: "file_id".to_string(),
                file_size: 1,
            }]),
        );
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn photo_prompt_can_return_an_image() {
        let mut tg = MockTelegramInteractor::new();
        tg.expect_get_file_url()
            .once()
            .returning(|_| Ok("url".into()));
        tg.expect_send_image()
            .with(eq(123), eq(vec![7]))
            .once()
            .returning(|_, _| Ok(()));
        let mut private = MockGptInteractor::new();
        private
            .expect_get_image_smart_completion()
            .once()
            .returning(|_, _, _| Ok(CompletionResult::Image(vec![7])));
        let bot = create_bot(tg, private, MockGptInteractor::new());
        let mut message = create_private_message(
            None,
            Some(vec![PhotoSize {
                file_id: "id".into(),
                file_size: 4,
            }]),
        );
        message.caption = Some("подумай".into());
        bot.process_message(message).await.unwrap();
    }
    // Test when the message contains a text with a URL
    #[tokio::test]
    async fn test_process_message_with_url() {
        let tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let public_gpt_client = MockGptInteractor::new();

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message = create_public_message(
            Some("https://example.com".to_string()),
            None,
        );
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_message_with_url_reply_in_allowed_chat() {
        let mut tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let public_gpt_client = MockGptInteractor::new();

        tg_client
            .expect_send_message()
            .with(eq(123), eq("Dummy answer"), eq(Some("MarkdownV2")))
            .times(1)
            .returning(|_, _, _| Ok(()));

        let bot = TgBot::new(
            public_gpt_client,
            gpt_client,
            tg_client,
            Config::new(
                HashMap::default(),
                "preamble".to_string(),
                vec![
                    "Dummy answer".into(),
                    "Another dummy answer".into(),
                    "Yet another dummy answer".into(),
                ],
                vec![123],
                vec!["bot_name".into()],
            ),
            || build_rng(0),
        );

        let mut message = create_public_message(
            Some("https://example.com".to_string()),
            None,
        );
        message.reply_to_message = Some(Box::new(Message {
            message_id: 2,
            from: User {
                id: 2,
                is_bot: false,
                first_name: "Alice".to_string(),
                last_name: None,
                username: None,
                language_code: None,
            },
            chat: Chat {
                id: 123,
                first_name: None,
                last_name: None,
                username: None,
                chat_type: "public".to_string(),
            },
            date: Utc::now().naive_utc(),
            text: Some("reply source".to_string()),
            caption: None,
            photo: None,
            reply_to_message: None,
        }));

        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_message_with_url_in_private_chat_uses_completion() {
        let mut tg_client = MockTelegramInteractor::new();
        let mut gpt_client = MockGptInteractor::new();
        let public_gpt_client = MockGptInteractor::new();

        gpt_client
            .expect_get_completion()
            .with(eq(123), eq("https://example.com".to_string()))
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Text("Hello Sir".into())));

        tg_client
            .expect_send_message()
            .with(eq(123), eq("Hello Sir"), eq(Some("MarkdownV2")))
            .times(1)
            .returning(|_, _, _| Ok(()));

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message = create_private_message(
            Some("https://example.com".to_string()),
            None,
        );
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    // Test when the message contains a text with a bot name
    #[tokio::test]
    async fn test_process_message_with_bot_name() {
        let mut tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let mut public_gpt_client = MockGptInteractor::new();

        public_gpt_client
            .expect_get_completion()
            .with(eq(123), eq("preamble Hello".to_string()))
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Text("Hello Sir".into())));

        tg_client
            .expect_send_message()
            .with(eq(123), eq("Hello Sir"), eq(Some("MarkdownV2")))
            .times(1)
            .returning(|_, _, _| Ok(()));

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message =
            create_public_message(Some("bot_name Hello".to_string()), None);
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_message_strips_only_leading_bot_name() {
        let mut tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let mut public_gpt_client = MockGptInteractor::new();

        public_gpt_client
            .expect_get_completion()
            .with(eq(123), eq("preamble tell bot_name a story".to_string()))
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Text("Hello Sir".into())));

        tg_client
            .expect_send_message()
            .with(eq(123), eq("Hello Sir"), eq(Some("MarkdownV2")))
            .times(1)
            .returning(|_, _, _| Ok(()));

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message = create_public_message(
            Some("bot_name tell bot_name a story".to_string()),
            None,
        );
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn ordinary_reply_cannot_leave_a_group_by_default() {
        let mut tg = MockTelegramInteractor::new();
        tg.expect_send_message().once().returning(|_, _, _| Ok(()));
        let bot = TgBot::new(
            MockGptInteractor::new(),
            MockGptInteractor::new(),
            tg,
            build_test_config(),
            || build_rng(0),
        );
        bot.send_text_response(
            &build_public_message().unwrap().chat,
            "Как выйти из Vim?",
        )
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn test_process_message_sends_voice_when_rng_is_high() {
        let mut tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let mut public_gpt_client = MockGptInteractor::new();

        public_gpt_client
            .expect_get_completion()
            .with(eq(123), eq("preamble Hello".to_string()))
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Text("Hello Sir".into())));

        public_gpt_client
            .expect_get_audio()
            .with(eq("Hello Sir"))
            .times(1)
            .returning(|_| Ok(vec![1, 2, 3]));

        tg_client
            .expect_send_voice()
            .with(eq(123), eq(vec![1, 2, 3]))
            .times(1)
            .returning(|_, _| Ok(()));

        let mut config = Config::new(
            HashMap::default(),
            "preamble".to_string(),
            vec![
                "Dummy answer".into(),
                "Another dummy answer".into(),
                "Yet another dummy answer".into(),
            ],
            vec![123],
            vec!["bot_name".into()],
        );
        config.voice_enabled = true;
        let bot = TgBot::new(
            public_gpt_client,
            gpt_client,
            tg_client,
            config,
            || build_rng(u32::MAX),
        );
        let message =
            create_public_message(Some("bot_name Hello".to_string()), None);
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_message_does_not_send_voice_when_disabled() {
        let mut tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let mut public_gpt_client = MockGptInteractor::new();

        public_gpt_client
            .expect_get_completion()
            .with(eq(123), eq("preamble Hello".to_string()))
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Text("Hello Sir".into())));

        tg_client
            .expect_send_message()
            .with(eq(123), eq("Hello Sir"), eq(Some("MarkdownV2")))
            .times(1)
            .returning(|_, _, _| Ok(()));

        let bot = TgBot::new(
            public_gpt_client,
            gpt_client,
            tg_client,
            Config::new(
                HashMap::default(),
                "preamble".to_string(),
                vec![
                    "Dummy answer".into(),
                    "Another dummy answer".into(),
                    "Yet another dummy answer".into(),
                ],
                vec![123],
                vec!["bot_name".into()],
            ),
            || build_rng(u32::MAX),
        );
        let message =
            create_public_message(Some("bot_name Hello".to_string()), None);
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    // Test when the model decides to generate an image via tool calling
    #[tokio::test]
    async fn test_process_message_with_draw_command() {
        let mut tg_client = MockTelegramInteractor::new();
        let mut gpt_client = MockGptInteractor::new();
        let public_gpt_client = MockGptInteractor::new();

        gpt_client
            .expect_get_completion()
            .with(eq(123), always())
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Image(b"PNG".to_vec())));

        tg_client
            .expect_send_image()
            .with(eq(123), eq(b"PNG".to_vec()))
            .times(1)
            .returning(|_, _| Ok(()));

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message =
            create_private_message(Some("нарисуй кота".to_string()), None);
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    // Test when the message contains a text without a bot name or draw command
    #[tokio::test]
    async fn test_process_message_without_bot_name_or_draw_command() {
        let mut tg_client = MockTelegramInteractor::new();
        let gpt_client = MockGptInteractor::new();
        let mut public_gpt_client = MockGptInteractor::new();

        public_gpt_client
            .expect_get_completion()
            .with(eq(123), eq("preamble Hello".to_string()))
            .times(1)
            .returning(|_, _| Ok(CompletionResult::Text("Hello Sir".into())));

        tg_client
            .expect_send_message()
            .with(eq(123), eq("Hello Sir"), eq(Some("MarkdownV2")))
            .times(1)
            .returning(|_, _, _| Ok(()));

        let bot = create_bot(tg_client, gpt_client, public_gpt_client);
        let message =
            create_public_message(Some("bot_name Hello".to_string()), None);
        let result = bot.process_message(message).await;
        assert!(result.is_ok());
    }

    fn build_private_message() -> Option<Box<Message>> {
        Some(Box::new(Message {
            message_id: 0,
            from: User {
                id: 0,
                is_bot: false,
                first_name: "Sam".to_string(),
                last_name: None,
                username: None,
                language_code: None,
            },
            chat: Chat {
                id: 0,
                first_name: None,
                last_name: None,
                username: None,
                chat_type: PRIVATE_CHAT.to_string(),
            },
            date: Default::default(),
            text: Some("Hello".to_string()),
            caption: None,
            photo: None,
            reply_to_message: None,
        }))
    }

    fn build_public_message() -> Option<Box<Message>> {
        Some(Box::new(Message {
            message_id: 0,
            from: User {
                id: 0,
                is_bot: false,
                first_name: "Sam".to_string(),
                last_name: None,
                username: None,
                language_code: None,
            },
            chat: Chat {
                id: 0,
                first_name: None,
                last_name: None,
                username: None,
                chat_type: "PUBLIC".to_string(),
            },
            date: Default::default(),
            text: Some("simple bot Hello".to_string()),
            caption: None,
            photo: None,
            reply_to_message: None,
        }))
    }

    fn create_bot(
        tg_client: MockTelegramInteractor,
        gpt_client: MockGptInteractor,
        public_gpt_client: MockGptInteractor,
    ) -> TgBot<MockTelegramInteractor, MockGptInteractor, MockFixedRng> {
        TgBot::new(
            public_gpt_client,
            gpt_client,
            tg_client,
            Config::new(
                HashMap::default(),
                "preamble".to_string(),
                vec![
                    "Dummy answer".into(),
                    "Another dummy answer".into(),
                    "Yet another dummy answer".into(),
                ],
                vec![123],
                vec!["bot_name".into()],
            ),
            || build_rng(50),
        )
    }

    // Helper function to create a Message instance
    fn create_public_message(
        text: Option<String>,
        photo: Option<Vec<PhotoSize>>,
    ) -> Message {
        Message {
            message_id: 1,
            from: User {
                id: 1,
                is_bot: false,
                first_name: "Yury".to_string(),
                last_name: None,
                username: None,
                language_code: None,
            },
            chat: Chat {
                id: 123,
                first_name: None,
                last_name: None,
                username: None,
                chat_type: "public".to_string(),
            },
            date: Utc::now().naive_utc(),
            text,
            caption: None,
            photo,
            reply_to_message: None,
        }
    }

    fn create_private_message(
        text: Option<String>,
        photo: Option<Vec<PhotoSize>>,
    ) -> Message {
        Message {
            message_id: 1,
            from: User {
                id: 1,
                is_bot: false,
                first_name: "Yury".to_string(),
                last_name: None,
                username: None,
                language_code: None,
            },
            chat: Chat {
                id: 123,
                first_name: None,
                last_name: None,
                username: None,
                chat_type: PRIVATE_CHAT.to_string(),
            },
            date: Utc::now().naive_utc(),
            text,
            caption: None,
            photo,
            reply_to_message: None,
        }
    }
}
