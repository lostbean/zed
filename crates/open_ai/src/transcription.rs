use http_client::{
    AsyncBody, CustomHeaders, HttpClient, Method, Request as HttpRequest, RequestBuilderExt as _,
};
use serde::Deserialize;

use crate::{RequestError, http_response_error, read_response_body};

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-transcribe";

#[derive(Deserialize)]
struct Transcription {
    text: String,
}

/// Transcribes a WAV recording with an OpenAI-compatible transcription endpoint.
pub async fn transcribe_wav(
    client: &dyn HttpClient,
    provider_name: &str,
    api_url: &str,
    api_key: &str,
    model: &str,
    wav: &[u8],
    extra_headers: &CustomHeaders,
) -> Result<String, RequestError> {
    let boundary = format!("----ZedFormBoundary{:x}", rand::random::<u128>());
    let mut body = Vec::with_capacity(wav.len() + 512);
    for (name, value) in [("model", model), ("response_format", "json")] {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(format!("{api_url}/audio/transcriptions"))
        .header("Authorization", format!("Bearer {}", api_key.trim()))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .extra_headers(extra_headers)
        .body(AsyncBody::from(body))
        .map_err(|error| RequestError::BuildRequestBody {
            provider: provider_name.to_string(),
            error,
        })?;
    let host = request.uri().host().unwrap_or(api_url).to_owned();
    let mut response = client
        .send(request)
        .await
        .map_err(|error| RequestError::HttpSend {
            provider: provider_name.to_string(),
            host,
            error,
        })?;
    if !response.status().is_success() {
        return Err(http_response_error(provider_name, &mut response).await);
    }
    let body =
        read_response_body(&mut response)
            .await
            .map_err(|error| RequestError::ReadResponse {
                provider: provider_name.to_string(),
                error,
            })?;
    let transcription: Transcription =
        serde_json::from_str(&body).map_err(|error| RequestError::DeserializeResponse {
            provider: provider_name.to_string(),
            error,
        })?;
    Ok(transcription.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{AsyncReadExt as _, executor::block_on};
    use http_client::{FakeHttpClient, Response};
    use std::sync::{Arc, Mutex};

    #[test]
    fn sends_the_recording_as_multipart_and_returns_the_text() {
        let captured = Arc::new(Mutex::new(None));
        let client = FakeHttpClient::create({
            let captured = captured.clone();
            move |mut request| {
                let captured = captured.clone();
                async move {
                    let mut body = Vec::new();
                    request.body_mut().read_to_end(&mut body).await?;
                    let content_type = request.headers()["content-type"].to_str()?.to_string();
                    captured.lock().expect("lock").replace((
                        request.uri().to_string(),
                        content_type,
                        body,
                    ));
                    Ok(Response::builder()
                        .status(200)
                        .body(AsyncBody::from(r#"{"text":"hello world"}"#))?)
                }
            }
        });

        let text = block_on(transcribe_wav(
            client.as_ref(),
            "OpenAI",
            "https://example.com/v1",
            "key",
            "gpt-transcribe",
            b"RIFF\xff\x00data",
            &CustomHeaders::default(),
        ))
        .expect("transcription");
        assert_eq!(text, "hello world");

        let (uri, content_type, body) = captured.lock().expect("lock").take().expect("request");
        assert_eq!(uri, "https://example.com/v1/audio/transcriptions");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("boundary");
        let mut expected = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-transcribe\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dictation.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .into_bytes();
        expected.extend_from_slice(b"RIFF\xff\x00data");
        expected.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        assert_eq!(body, expected);
    }

    #[test]
    fn reports_error_responses() {
        let client = FakeHttpClient::create(|_| async move {
            Ok(Response::builder()
                .status(401)
                .body(AsyncBody::from("denied"))?)
        });
        let error = block_on(transcribe_wav(
            client.as_ref(),
            "OpenAI",
            "https://example.com/v1",
            "key",
            "gpt-transcribe",
            b"RIFF",
            &CustomHeaders::default(),
        ))
        .expect_err("the request should fail");
        assert!(matches!(
            error,
            RequestError::HttpResponseError { status_code, .. } if status_code == 401
        ));
    }
}
