use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::AiError;
use super::server::loopback_agent;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHAT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_ANSWER_TOKENS: u32 = 4096;
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
const TOO_LARGE: &str = "this is too large for the local AI model";


/// `turns` are questions and answers in turn, ending with the question to answer.
pub(super) fn request_body(system: &str, turns: &[&str], schema_name: &str, schema: Value) -> Value {
    let mut messages = vec![json!({ "role": "system", "content": system })];
    messages.extend(turns.iter().enumerate().map(|(index, turn)| json!({ "role": if index % 2 == 0 { "user" } else { "assistant" }, "content": turn })));
    json!({
        "messages": messages,
        "temperature": 0.0,
        "seed": 42,
        "max_tokens": MAX_ANSWER_TOKENS,
        "stream": true,
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": schema_name,
                "strict": true,
                "schema": schema
            }
        }
    })
}


/// Posts `body` to `url` and returns the text of the answer. The request runs on its own thread, so that `cancel` takes effect at once even while the server is silent.
pub(super) fn ask(url: String, body: Value, cancel: &AtomicBool) -> Result<String, AiError> {
    let abandoned = Arc::new(AtomicBool::new(false));
    let worker_abandoned = abandoned.clone();
    let (done_tx, done_rx) = mpsc::channel();
    thread::Builder::new()
        .name("kdiff4-ai-chat".to_string())
        .spawn(move || {
            let _ = done_tx.send(send_request(&url, &body, &worker_abandoned));
        })
        .map_err(|error| AiError::Unavailable(format!("cannot start the local AI request thread: {error}")))?;
    loop {
        if cancel.load(Ordering::Acquire) {
            abandoned.store(true, Ordering::Release);
            return Err(AiError::Canceled);
        }
        match done_rx.recv_timeout(CANCEL_POLL_INTERVAL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(AiError::Unavailable("the local AI request stopped unexpectedly".to_string())),
        }
    }
}


fn send_request(url: &str, body: &Value, abandoned: &AtomicBool) -> Result<String, AiError> {
    let mut response = loopback_agent(CONNECT_TIMEOUT, CHAT_TIMEOUT)
        .post(url)
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|error| AiError::Unavailable(format!("local AI request failed: {error}")))?;
    let status = response.status();
    let is_stream = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if status.is_success() && is_stream {
        return read_stream(BufReader::new(response.body_mut().as_reader()), abandoned);
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|error| AiError::Unavailable(format!("cannot read the local AI response: {error}")))?;
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    if !status.is_success() {
        return Err(match parsed.as_ref().and_then(|value| value.get("error")) {
            Some(error) => server_error(error),
            None => AiError::Unavailable(format!("the local AI server answered with status {status}")),
        });
    }
    let answer = parsed.ok_or_else(|| AiError::Unavailable("the local AI server sent invalid JSON".to_string()))?;
    check_finish_reason(&answer)?;
    answer
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AiError::Unavailable("the local AI response has no message".to_string()))
}


fn read_stream(reader: impl BufRead, abandoned: &AtomicBool) -> Result<String, AiError> {
    let mut content = String::new();
    let mut finished = false;
    for line in reader.lines() {
        if abandoned.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        let line = line.map_err(|error| AiError::Unavailable(format!("the local AI connection failed: {error}")))?;
        let Some(data) = line.strip_prefix("data:").map(str::trim).filter(|data| !data.is_empty()) else {
            continue;
        };
        if data == "[DONE]" {
            finished = true;
            break;
        }
        let chunk: Value = serde_json::from_str(data).map_err(|error| AiError::Unavailable(format!("the local AI server sent invalid JSON: {error}")))?;
        if let Some(error) = chunk.get("error") {
            return Err(server_error(error));
        }
        if let Some(piece) = chunk.pointer("/choices/0/delta/content").and_then(Value::as_str) {
            content.push_str(piece);
        }
        finished |= check_finish_reason(&chunk)?;
    }
    if finished {
        Ok(content)
    } else {
        Err(AiError::Unavailable("the local AI server stopped before the answer was complete".to_string()))
    }
}


/// Whether `chunk` ends the answer. An answer cut off by a length limit is an error.
fn check_finish_reason(chunk: &Value) -> Result<bool, AiError> {
    match chunk.pointer("/choices/0/finish_reason").and_then(Value::as_str) {
        Some("length") => Err(AiError::BadAnswer(TOO_LARGE.to_string())),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}


fn server_error(error: &Value) -> AiError {
    if error.get("type").and_then(Value::as_str) == Some("exceed_context_size_error") {
        return AiError::BadAnswer(TOO_LARGE.to_string());
    }
    let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
    AiError::Unavailable(format!("the local AI server reported an error: {message}"))
}


#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::time::Instant;

    use super::*;

    fn stream(text: &str) -> Result<String, AiError> {
        read_stream(text.as_bytes(), &AtomicBool::new(false))
    }

    /// Answers one request with `response`, then keeps the connection open for `hold`.
    fn serve(response: String, hold: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = connection.read(&mut buffer);
            let _ = connection.write_all(response.as_bytes());
            thread::sleep(hold);
            let _ = connection.shutdown(Shutdown::Write);
            let _ = connection.set_read_timeout(Some(Duration::from_secs(2)));
            while connection.read(&mut buffer).is_ok_and(|read| read > 0) {}
        });
        url
    }

    #[test]
    fn joins_the_pieces_of_a_stream() {
        let text = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        assert_eq!(stream(text), Ok("ab".to_string()));
    }

    #[test]
    fn a_stream_that_breaks_off_is_an_error() {
        assert!(matches!(stream("data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n"), Err(AiError::Unavailable(_))));
    }

    #[test]
    fn an_answer_cut_off_by_the_length_limit_is_not_used() {
        let text = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
        assert_eq!(stream(text), Err(AiError::BadAnswer(TOO_LARGE.to_string())));
    }

    #[test]
    fn an_error_inside_the_stream_is_reported() {
        let error = stream("data: {\"error\":{\"message\":\"out of memory\",\"type\":\"server_error\"}}\n\n").unwrap_err();
        assert!(error.to_string().contains("out of memory"), "{error}");
    }

    #[test]
    fn a_prompt_over_the_context_size_only_fails_this_request() {
        let body = json!({ "error": { "code": 400, "message": "too long", "type": "exceed_context_size_error" } }).to_string();
        let url = serve(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()), Duration::ZERO);
        assert_eq!(ask(url, json!({}), &AtomicBool::new(false)), Err(AiError::BadAnswer(TOO_LARGE.to_string())));
    }

    #[test]
    fn canceling_does_not_wait_for_a_silent_server() {
        let url = serve("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_string(), Duration::from_secs(5));
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        assert_eq!(ask(url, json!({}), &cancel), Err(AiError::Canceled));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
