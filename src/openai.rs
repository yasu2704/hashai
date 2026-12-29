//! The direct API sends only a narrowly scoped request to OpenAI, never through
//! a subprocess, configured base URL, proxy, redirect, or provider fallback.
use std::{
    io::{self, Read},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    HashaiError,
    config::valid_model_id,
    credentials::valid_key,
    runner::{Generation, OUTPUT_SCHEMA, parse_generation},
};

const ORIGIN: &str = "https://api.openai.com";
const MAX_BODY: usize = 1024 * 1024;
const MAX_PAGES: usize = 12;
const MAX_TIMEOUT: Duration = Duration::from_secs(300);

enum Request {
    List { after: Option<String> },
    Generate(Value),
}

impl Request {
    fn url(&self) -> String {
        match self {
            Self::List { after: Some(id) } => format!("{ORIGIN}/v1/models?after={id}"),
            Self::List { after: None } => format!("{ORIGIN}/v1/models"),
            Self::Generate(_) => format!("{ORIGIN}/v1/responses"),
        }
    }
}

struct Response {
    status: u16,
    body: Vec<u8>,
}

trait Transport {
    fn exchange(
        &self,
        request: Request,
        key: &str,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Response, HashaiError>;
}

struct Https;

impl Transport for Https {
    fn exchange(
        &self,
        request: Request,
        key: &str,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Response, HashaiError> {
        check_cancelled(cancelled)?;
        // ureq is blocking. The one-shot CLI can discard an in-flight request
        // immediately (including while DNS is waiting), without claiming
        // cancellation at the server or attempting another request.
        let start = Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let key = key.to_owned();
        let (send, receive) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .spawn(move || {
                if !worker_stop.load(Ordering::SeqCst) {
                    let _ = send.send(https_exchange(request, &key, timeout));
                }
            })
            .map_err(|_| service_error("could not start OpenAI API request"))?;
        let result = loop {
            if let Err(error) = check_cancelled(cancelled) {
                break Err(error);
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break Err(timed_out());
            }
            match receive.recv_timeout(remaining.min(Duration::from_millis(20))) {
                Ok(response) => break response,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(service_error("OpenAI API request ended unexpectedly"));
                }
            }
        };
        stop.store(true, Ordering::SeqCst);
        check_cancelled(cancelled)?;
        result
    }
}

fn https_exchange(request: Request, key: &str, timeout: Duration) -> Result<Response, HashaiError> {
    // A new agent per exchange also rules out retries of stale pooled connections.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into();

    let url = request.url();
    let mut auth = ureq::http::HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| service_error("invalid OpenAI authorization header"))?;
    auth.set_sensitive(true);
    let response = match request {
        Request::List { .. } => agent
            .get(&url)
            .header(ureq::http::header::AUTHORIZATION, auth)
            .call(),
        Request::Generate(json) => agent
            .post(&url)
            .header(ureq::http::header::AUTHORIZATION, auth)
            .header(ureq::http::header::CONTENT_TYPE, "application/json")
            .send(json.to_string().as_bytes()),
    }
    .map_err(|error| {
        if matches!(error, ureq::Error::Timeout(_)) {
            timed_out()
        } else {
            service_error("could not reach OpenAI API over HTTPS")
        }
    })?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    // Error bodies are not shared or needed beyond recognized API codes.
    if status == 200 || status == 400 {
        response
            .into_body()
            .into_reader()
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::TimedOut {
                    timed_out()
                } else {
                    service_error("could not read OpenAI API response")
                }
            })?;
        if body.len() > MAX_BODY {
            return Err(bad_response("OpenAI API response exceeds size limit"));
        }
    }
    Ok(Response { status, body })
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<(), HashaiError> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(HashaiError::Cancelled(
            "OpenAI API request was cancelled".to_owned(),
        ));
    }
    Ok(())
}

fn classify(response: &Response, listing: bool) -> Result<(), HashaiError> {
    match response.status {
        200 => Ok(()),
        401 => Err(HashaiError::Unauthenticated(
            "OpenAI API rejected the key; use `hashai setup` to replace it".to_owned(),
        )),
        403 => Err(service_error(if listing {
            "OpenAI API denied model listing for this key"
        } else {
            "OpenAI API denied generation for this key"
        })),
        404 if !listing => Err(unavailable()),
        400 if !listing
            && serde_json::from_slice::<Value>(&response.body).is_ok_and(|value| {
                matches!(
                    value["error"]["code"].as_str(),
                    Some("model_not_found" | "unsupported_model")
                )
            }) =>
        {
            Err(unavailable())
        }
        408 | 504 => Err(timed_out()),
        429 => Err(service_error(
            "OpenAI API rate or quota limit reached; no retry was attempted",
        )),
        _ => Err(service_error(if listing {
            "OpenAI API model listing failed"
        } else {
            "OpenAI API generation failed"
        })),
    }
}

fn unavailable() -> HashaiError {
    HashaiError::ModelUnavailable(
        "selected OpenAI model is unavailable; run `hashai setup`".to_owned(),
    )
}

fn timed_out() -> HashaiError {
    HashaiError::Timeout("OpenAI API request timed out; no retry was attempted".to_owned())
}

fn service_error(message: &str) -> HashaiError {
    HashaiError::Io(io::Error::other(message))
}

fn bad_response(message: &str) -> HashaiError {
    HashaiError::InvalidOutput(message.to_owned())
}

#[derive(Deserialize)]
struct ModelsPage {
    data: Vec<Model>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Model {
    pub(crate) id: String,
    #[serde(default, deserialize_with = "optional_shutdown_date")]
    pub(crate) shutdown_date: Option<String>,
}

fn optional_shutdown_date<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<String>, D::Error> {
    let value = Value::deserialize(de)?;
    Ok(value
        .as_str()
        .filter(|date| valid_date(date))
        .map(str::to_owned))
}

fn valid_date(date: &str) -> bool {
    let b = date.as_bytes();
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return false;
    }
    let year: u32 = date[..4].parse().unwrap();
    let month: u32 = date[5..7].parse().unwrap();
    let day: u32 = date[8..].parse().unwrap();
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => return false,
    };
    year > 0 && (1..=days).contains(&day)
}

pub(crate) fn list_models(
    key: &str,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<Vec<Model>, HashaiError> {
    list(&Https, key, timeout, cancelled)
}

fn list(
    transport: &impl Transport,
    key: &str,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<Vec<Model>, HashaiError> {
    if !valid_key(key) {
        return Err(HashaiError::ArgumentOrConfig(
            "invalid OpenAI key".to_owned(),
        ));
    }
    let start = Instant::now();
    let mut after = None;
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    let mut model_ids = std::collections::HashSet::new();
    for _ in 0..MAX_PAGES {
        check_cancelled(cancelled)?;
        let remaining = timeout.min(MAX_TIMEOUT).saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(timed_out());
        }
        let response = transport.exchange(
            Request::List {
                after: after.take(),
            },
            key,
            remaining,
            cancelled,
        )?;
        classify(&response, true)?;
        let page: ModelsPage = serde_json::from_slice(&response.body)
            .map_err(|_| bad_response("invalid OpenAI API model list"))?;
        for model in page.data {
            if valid_model_id(&model.id)
                && !model.id.contains(key)
                && model_ids.insert(model.id.clone())
            {
                models.push(model);
            }
        }
        if !page.has_more {
            break;
        }
        // The cursor is sent only as a safe single query value at the fixed origin.
        after = Some(
            page.last_id
                .filter(|id| valid_model_id(id) && !id.contains(key) && seen.insert(id.clone()))
                .ok_or_else(|| bad_response("invalid or repeated OpenAI model list cursor"))?,
        );
    }
    if after.is_some() {
        return Err(bad_response("OpenAI model list exceeded pagination limit"));
    }
    if models.is_empty() {
        return Err(HashaiError::ModelUnavailable(
            "OpenAI API returned no selectable model IDs for this key".to_owned(),
        ));
    }
    Ok(models)
}

pub struct GenerateRequest<'a> {
    pub model: &'a str,
    pub os: &'a str,
    pub shell: &'a str,
    pub request: &'a str,
    pub timeout: Duration,
}

pub fn generate(
    key: &str,
    request: GenerateRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<Generation, HashaiError> {
    generate_with(&Https, key, request, cancelled)
}

fn generate_with(
    transport: &impl Transport,
    key: &str,
    request: GenerateRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<Generation, HashaiError> {
    check_cancelled(cancelled)?;
    if !valid_key(key) {
        return Err(HashaiError::ArgumentOrConfig(
            "invalid stored OpenAI key".to_owned(),
        ));
    }
    if !valid_model_id(request.model) || request.model.contains(key) {
        return Err(unavailable());
    }
    let response = transport.exchange(
        Request::Generate(json!({
            "model": request.model,
            "instructions": "Produce a shell command for the requested OS and shell. Do not execute anything. Avoid sudo unless required and mark destructive or sensitive operations as dangerous.",
            "input": format!("OS family: {}\nShell: {}\nUser request: {}", request.os, request.shell, request.request),
            "tools": [],
            "store": false,
            "max_output_tokens": 2048,
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "shell_command",
                    "strict": true,
                    "schema": serde_json::from_str::<Value>(OUTPUT_SCHEMA).expect("embedded schema is JSON")
                }
            }
        })),
        key,
        request.timeout.min(MAX_TIMEOUT),
        cancelled,
    )?;
    check_cancelled(cancelled)?;
    classify(&response, false)?;
    let data: Value = serde_json::from_slice(&response.body)
        .map_err(|_| bad_response("invalid OpenAI generation response"))?;
    if data["status"] != "completed" || !data["error"].is_null() {
        return Err(bad_response("OpenAI API did not complete generation"));
    }
    let mut text = None;
    for output in data["output"]
        .as_array()
        .ok_or_else(|| bad_response("missing OpenAI output"))?
    {
        match output["type"].as_str() {
            Some("reasoning") => continue,
            Some("message") if output["role"] == "assistant" && output["status"] == "completed" => {
            }
            _ => return Err(bad_response("unexpected OpenAI output type or status")),
        }
        for content in output["content"]
            .as_array()
            .ok_or_else(|| bad_response("missing OpenAI message content"))?
        {
            if content["type"] != "output_text" || text.is_some() {
                return Err(bad_response(
                    "OpenAI returned a refusal or ambiguous output",
                ));
            }
            text = content["text"].as_str();
            if text.is_none() {
                return Err(bad_response("invalid OpenAI text output"));
            }
        }
    }
    let generation =
        parse_generation(text.ok_or_else(|| bad_response("OpenAI returned no command"))?)?;
    if generation.command.contains(key) {
        return Err(bad_response("OpenAI returned an unsafe command"));
    }
    Ok(generation)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    const KEY: &str = "mock-key";
    struct Mock(RefCell<Vec<(u16, Value)>>, RefCell<Vec<Request>>);

    impl Transport for Mock {
        fn exchange(
            &self,
            request: Request,
            key: &str,
            _: Duration,
            _: &AtomicBool,
        ) -> Result<Response, HashaiError> {
            assert_eq!(key, KEY);
            self.1.borrow_mut().push(request);
            let (status, body) = self.0.borrow_mut().remove(0);
            Ok(Response {
                status,
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
    }

    pub(crate) fn mock_setup_catalog(key: &str) -> Result<Vec<Model>, HashaiError> {
        let mock = Mock(
            RefCell::new(vec![(
                200,
                json!({"data": [
                    {"id": "fixture-other-model"},
                    {"id": "fixture-new-model", "shutdown_date": "2028-02-29"}
                ]}),
            )]),
            RefCell::default(),
        );
        list(&mock, key, Duration::from_secs(1), &AtomicBool::new(false))
    }

    #[test]
    fn mock_generation_sends_minimal_context_without_key_and_parses_strict_output() {
        assert_mock_generation(KEY, "fixture-new-model");
    }

    pub(crate) fn assert_mock_generation(key: &str, model: &str) {
        let mock = Mock(
            RefCell::new(vec![(
                200,
                json!({
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text", "text": "{\"command\":\"pwd\",\"risk\":\"safe\"}"}]}]
                }),
            )]),
            RefCell::default(),
        );
        let generation = generate_with(
            &mock,
            key,
            GenerateRequest {
                model,
                os: "linux",
                shell: "bash",
                request: "current directory",
                timeout: Duration::from_secs(1),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(generation.command, "pwd");
        let exchanges = mock.1.borrow();
        let [Request::Generate(payload)] = exchanges.as_slice() else {
            panic!("expected single generation without listing")
        };
        assert_eq!(
            payload["input"],
            "OS family: linux\nShell: bash\nUser request: current directory"
        );
        assert_eq!(payload["model"], "fixture-new-model");
        assert_eq!(payload["store"], false);
        assert_eq!(payload["tools"], json!([]));
        assert_eq!(payload["text"]["format"]["strict"], true);
        assert!(!payload.to_string().contains(KEY));
    }

    #[test]
    fn listing_rejects_pagination_cursor_with_reflected_key_without_sending_it() {
        let mock = Mock(
            RefCell::new(vec![(
                200,
                json!({"data": [{"id": "fixture-new-model"}],
                "has_more": true, "last_id": format!("echo-{KEY}-suffix")}),
            )]),
            RefCell::default(),
        );
        let error = list(&mock, KEY, Duration::from_secs(1), &AtomicBool::new(false)).unwrap_err();
        assert!(!error.to_string().contains(KEY));
        assert_eq!(mock.1.borrow().len(), 1);
    }

    #[test]
    fn mock_listing_keeps_safe_unique_ids_and_sanitizes_errors() {
        let mock = Mock(
            RefCell::new(vec![
                (
                    200,
                    json!({"data": [
                        {"id": "fixture-new-model", "shutdown_date": "2028-02-29"}, {"id": "unverified-model", "shutdown_date": "2027-02-29"}, {"id": "fixture-new-model"}, {"id": KEY}, {"id": format!("echo-{KEY}-suffix")}, {"id": "bad id"}, {"id": "missing-date"}, {"id": "null-date", "shutdown_date": null}, {"id": "numeric-date", "shutdown_date": 42}
                    ]}),
                ),
                (401, json!({"error": KEY})),
            ]),
            RefCell::default(),
        );
        let cancel = AtomicBool::new(false);
        let timeout = Duration::from_secs(1);
        let models = list(&mock, KEY, timeout, &cancel).unwrap();
        assert_eq!(
            models
                .iter()
                .map(|m| (m.id.as_str(), m.shutdown_date.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("fixture-new-model", Some("2028-02-29")),
                ("unverified-model", None),
                ("missing-date", None),
                ("null-date", None),
                ("numeric-date", None)
            ]
        );
        assert!(
            !list(&mock, KEY, timeout, &cancel)
                .unwrap_err()
                .to_string()
                .contains(KEY)
        );
    }
}
