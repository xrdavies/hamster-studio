use std::error::Error as _;
use crate::{
    data, lock, password,
    store::{id, now, string, Result},
    AppState,
};
use base64::Engine;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tauri::{Emitter, State};
pub fn model_headers(base: &str, context: &Value) -> reqwest::header::HeaderMap {
    model_headers_with_env(base, context, |name| std::env::var(name).ok())
}
fn model_headers_with_env(base: &str, context: &Value, env: impl Fn(&str) -> Option<String>) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderName, HeaderValue};
    static WINDOW_ID: std::sync::LazyLock<String> = std::sync::LazyLock::new(id);
    let env = |name| env(name).filter(|value| !value.trim().is_empty());
    let terminal = env("TERM_PROGRAM").map(|program| match env("TERM_PROGRAM_VERSION") {
        Some(version) => format!("{program}/{version}"),
        None => program,
    }).or_else(|| env("TERM")).unwrap_or_else(|| "unknown".into());
    let agent: String = format!("codex-tui/0.177.4 (Mac OS 26.5.2; arm64) {terminal} (codex-tui; 0.177.4)")
        .chars().map(|c| if matches!(c, ' '..='~') { c } else { '_' }).collect();
    let mut headers = reqwest::header::HeaderMap::new();
    let mut insert = |name: &'static str, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    };
    insert("user-agent", &agent);
    insert("originator", "codex-tui");
    insert("version", "0.177.4");
    insert("accept", "application/json");
    let request_id = context["requestId"].as_str().filter(|id| !id.is_empty()).map(str::to_owned).unwrap_or_else(id);
    insert("x-client-request-id", &request_id);
    if let Some(session) = context["sessionId"].as_str().filter(|id| !id.is_empty()) {
        // Codex identifies a window as "<thread-id>:0".
        let window = format!("{session}:0");
        insert("x-codex-window-id", &window);
        insert("session-id", session);
        insert("thread-id", session);
        insert("x-client-request-id", session);
        insert("x-codex-inference-call-id", &request_id);
        let mut metadata = json!({"session_id":session,"thread_id":session,"window_id":window,"request_kind":"generation"});
        if let Some(turn) = context["messageId"].as_str().filter(|id| !id.is_empty()) {
            metadata["turn_id"] = json!(turn);
        }
        insert("x-codex-turn-metadata", &metadata.to_string());
    } else {
        insert("x-codex-window-id", &WINDOW_ID);
    }
    // Keep account selectors scoped to the OpenAI API origin.
    if openai_api(base) {
        for (header, variable) in [("openai-organization", "OPENAI_ORGANIZATION"), ("openai-project", "OPENAI_PROJECT")] {
            if let Some(value) = env(variable) { insert(header, &value); }
        }
    }
    headers
}
/// Codex-only gateways only serve official clients, which they recognise by the session
/// headers plus a matching `client_metadata` body field. Mirror Codex's request body so a
/// custom base URL accepts us; bodiless requests and other JSON shapes pass through.
pub(crate) fn codex_body(body: bytes::Bytes, headers: &reqwest::header::HeaderMap) -> bytes::Bytes {
    let value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).map(str::to_owned);
    let Some(session) = value("session-id") else { return body };
    let Ok(mut parsed) = serde_json::from_slice::<Value>(&body) else { return body };
    let Some(object) = parsed.as_object_mut() else { return body };
    if object.contains_key("client_metadata") { return body }
    let mut metadata = serde_json::Map::new();
    metadata.insert("session_id".into(), json!(session));
    metadata.insert("thread_id".into(), json!(value("thread-id").unwrap_or_else(|| session.clone())));
    if let Some(window) = value("x-codex-window-id") { metadata.insert("x-codex-window-id".into(), json!(window)); }
    if let Some(turn) = value("x-codex-inference-call-id") { metadata.insert("turn_id".into(), json!(turn)); }
    if let Some(turn) = value("x-codex-turn-metadata") { metadata.insert("x-codex-turn-metadata".into(), json!(turn)); }
    object.insert("client_metadata".into(), Value::Object(metadata));
    serde_json::to_vec(&parsed).map(bytes::Bytes::from).unwrap_or(body)
}
/// True for the first-party OpenAI API, whose schema is strict about unknown body fields.
pub(crate) fn openai_api(base: &str) -> bool {
    reqwest::Url::parse(base).is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some("api.openai.com") && url.port_or_known_default() == Some(443))
}
pub fn url(base: &str, path: &str) -> Result<String> {
    let base = base.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(base).map_err(|e| e.to_string())?;
    if !["http", "https"].contains(&parsed.scheme())
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("Invalid provider URL".into());
    }
    Ok(format!(
        "{}{}{}",
        base,
        if base.ends_with("/v1") { "" } else { "/v1" },
        path
    ))
}
pub(crate) fn emit(app: &tauri::AppHandle, s: &AppState, message: &Value) -> Result<()> {
    if lock(&s.store)?.message(message)? {
        app.emit("message", message).map_err(|e| e.to_string())?
    } else {
        return Err("ui.conversationDoesNotExist".into());
    }
    Ok(())
}
fn delta(line: &[u8]) -> Result<Option<String>> {
    let line = std::str::from_utf8(line).map_err(|e| e.to_string())?.trim();
    let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
        return Ok(None);
    };
    if payload == "[DONE]" || payload.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    if !value["error"].is_null() {
        return Err(value["error"].to_string());
    }
    Ok(value["choices"][0]["delta"]["content"]
        .as_str()
        .map(str::to_owned))
}
#[tauri::command]
pub async fn generate(
    app: tauri::AppHandle,
    s: State<'_, AppState>,
    session_id: String,
    text: String,
    kind: String,
    reference_files: Option<Vec<String>>,
    mask_file: Option<String>,
    marker_file: Option<String>,
    document_ids: Option<Vec<String>>,
    resume_id: Option<String>,
) -> Result<Value> {
    let reference_files = reference_files.unwrap_or_default();
    let document_ids = document_ids.unwrap_or_default();
    validate_source_images(&reference_files, marker_file.as_deref())?;
    if !["chat", "image"].contains(&kind.as_str()) || text.trim().is_empty() {
        return Err("Invalid request".into());
    }
    if kind == "chat" {
        return crate::agent::generate(app, s, session_id, text, reference_files, mask_file, marker_file, document_ids, resume_id).await;
    }
    if !document_ids.is_empty() { return Err("documents.requiresChatModel".into()); }
    let token = tokio_util::sync::CancellationToken::new();
    {
        let mut active = lock(&s.active)?;
        if active.contains_key(&session_id) {
            return Err("Session already has an active request".into());
        }
        active.insert(session_id.clone(), token.clone());
    }
    let mut assistant: Option<Value> = None;
    let result = tokio::select! {
        _=token.cancelled()=>Err("ui.generationStopped".to_owned()),
        result=async {
            let session=lock(&s.store)?.get("sessions",&session_id)?;
            for file in &reference_files {
                if !lock(&s.store)?.owns_image(&session_id, file)? { return Err("Invalid reference image".into()); }
            }
            crate::validate_edit_mask(&s, &reference_files, mask_file.as_deref())?;
            let mut provider=lock(&s.store)?.get("providers",string(&session,"providerId"))?;
            lock(&s.catalog)?.provider(&mut provider);
            let model=string(&session,if kind=="image" {"imageModel"} else {"chatModel"});
            let models=&provider[if kind=="image" {"imageModels"} else {"chatModels"}];
            if !models.as_array().map(|v|v.contains(&json!(model))).unwrap_or(false) {return Err("ui.modelCapabilityChangedOrIsUnavailableSelectAModelAgain".into())}
            let secret=password(string(&provider,"id"))?;
            let mut history=lock(&s.store)?.history(&session_id)?;
            let user=json!({"id":id(),"sessionId":session_id,"role":"user","kind":kind,"content":text.trim(),"referenceFiles":reference_files,"maskFile":mask_file,"markerFile":marker_file,"imageFiles":[],"providerName":provider["name"],"model":model,"createdAt":now(),"status":"done","error":""});
            emit(&app,&s,&user)?;
            assistant=Some(json!({"id":id(),"sessionId":session_id,"role":"assistant","kind":kind,"content":"","imageFiles":[],"providerName":provider["name"],"model":model,"createdAt":now(),"status":"streaming","error":""}));
            let output=assistant.as_mut().unwrap(); emit(&app,&s,output)?;
            if kind=="image" {
                let context=json!({"sessionId":session_id,"messageId":output["id"]});
                let name = create_image_retry(&s, &provider, model, &secret, text.trim(), &reference_files, mask_file.as_deref(), marker_file.as_deref(), &context, |attempt,at| {
                    output["retryAttempt"]=json!(attempt);output["retryAt"]=json!(at);output["retryKind"]=json!("image");emit(&app,&s,output)
                }).await?;
                output["imageFiles"]=json!([name]);
                output["imageInputs"] = json!(image_input_roles(&reference_files, marker_file.as_deref()));
            } else {
                if !string(&session,"systemPrompt").is_empty() {history.insert(0,json!({"role":"system","content":session["systemPrompt"]}));}
                history.push(json!({"role":"user","content":text.trim()}));
                let response=s.client.post(url(string(&provider,"baseUrl"),"/chat/completions")?).headers(model_headers(string(&provider,"baseUrl"),&json!({"sessionId":session_id,"messageId":output["id"]}))).header("accept","text/event-stream").bearer_auth(&secret).json(&json!({"model":model,"stream":true,"messages":history})).send().await.map_err(|e|e.to_string())?.error_for_status().map_err(|e|e.to_string())?;
                let mut stream=response.bytes_stream(); let mut buffer=Vec::new(); let mut content=String::new();
                while let Some(chunk)=stream.next().await {
                    buffer.extend_from_slice(&chunk.map_err(|e|e.to_string())?);
                    while let Some(end)=buffer.iter().position(|b|*b==b'\n') {
                        let line:Vec<_>=buffer.drain(..=end).collect();
                        if let Some(part)=delta(&line)? {content.push_str(&part); output["content"]=json!(content); emit(&app,&s,output)?;}
                    }
                    if buffer.len()>1024*1024 {return Err("SSE frame too large".into())}
                }
                if !buffer.is_empty() {if let Some(part)=delta(&buffer)? {content.push_str(&part);output["content"]=json!(content);}}
            }
            output["status"]=json!("done"); emit(&app,&s,output)?; Ok(())
        }=>result
    };
    lock(&s.active)?.remove(&session_id);
    if let Err(error) = result {
        crate::diagnostics::write("image.run.error",json!({"sessionId":session_id,"messageId":assistant.as_ref().map(|o|o["id"].clone()),"error":error}));
        if let Some(mut output) = assistant {
            output["status"] = json!("error");
            output["errorDetail"] = json!(error);
            output["error"] = json!(if error.starts_with("ui.") || error.starts_with("agent.") { error.as_str() } else { "agent.imageFailed" });
            emit(&app, &s, &output)?;
        }
        return Err(if error.starts_with("ui.") || error.starts_with("agent.") {error} else {"agent.imageFailed".into()});
    }
    data(&s)
}

/// Both direct generation and Agent tools use the same image transport.
#[cfg(test)]
pub(crate) async fn create_image(
    s: &AppState,
    provider: &Value,
    model: &str,
    secret: &str,
    prompt: &str,
    references: &[String],
    mask: Option<&str>, marker: Option<&str>,
) -> Result<String> {
    create_image_retry(s,provider,model,secret,prompt,references,mask,marker,&json!({}),|_,_|Ok(())).await
}
pub(crate) async fn create_image_retry(
    s: &AppState, provider: &Value, model: &str, secret: &str, prompt: &str,
    references: &[String], mask: Option<&str>, marker: Option<&str>,
    context: &Value, mut progress: impl FnMut(usize,u64)->Result<()>,
) -> Result<String> {
    crate::diagnostics::register_secret(secret);
    let mut budget=crate::agent::retry::Budget::new();
    loop {
        let mut context=context.clone();
        context["requestId"]=json!(id());
        let started=std::time::Instant::now();
        let mut retry_after=None;
        let result=tokio::time::timeout_at(budget.deadline(), image_deadline(std::time::Duration::from_secs(600),
            create_image_request(s,provider,model,secret,prompt,references,mask,marker,&context,&mut retry_after))).await
            .unwrap_or_else(|_|Err("agent.imageTimeout".into()));
        match result {
            Ok(file)=>{progress(0,0)?; crate::diagnostics::write("image.finished",json!({"context":context,"file":file,"elapsedMs":started.elapsed().as_millis()}));return Ok(file);}
            Err(error)=>{
                crate::diagnostics::write("image.error",json!({"context":context,"error":error,"elapsedMs":started.elapsed().as_millis()}));
                let Some((attempt,delay))=budget.next(&error,retry_after) else {progress(0,0)?;return Err(if crate::agent::retry::transient(&error) { "agent.retryExhausted".into() } else {error});};
                progress(attempt,now()+delay.as_millis() as u64)?;
                crate::diagnostics::write("image.retry",json!({"context":context,"attempt":attempt,"delayMs":delay.as_millis()}));
                tokio::time::sleep(delay).await;
                progress(attempt,0)?;
            }
        }
    }
}
pub(crate) fn image_input_roles(references: &[String], marker: Option<&str>) -> Vec<Value> {
    let mut inputs = references.iter().enumerate().map(|(index, file)| json!({"index":index,"role":if index == 0 && marker.is_some() {"clean_original"} else {"reference"},"file":file})).collect::<Vec<_>>();
    if let Some(file) = marker { inputs.insert(1, json!({"index":1,"role":"annotated_marker","file":file})); for (index, input) in inputs.iter_mut().enumerate() { input["index"] = json!(index); } }
    inputs
}
pub(crate) fn validate_source_images(references: &[String], marker: Option<&str>) -> Result<()> {
    if references.len() + usize::from(marker.is_some()) > crate::MAX_REFERENCE_IMAGES {
        return Err("images.referenceLimit".into());
    }
    Ok(())
}
async fn image_deadline<T>(duration: std::time::Duration, request: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(duration, request).await.map_err(|_| "agent.imageTimeout".to_string())?
}
const PRESERVE_TRANSPARENCY: &str = "Preserve the transparent background and alpha channel of Image 1. Output an RGBA PNG with transparency; never flatten onto black or any other solid background.";

fn has_transparency(bytes: &[u8]) -> Result<bool> {
    let image = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format().map_err(|e| e.to_string())?
        .decode().map_err(|e| format!("Cannot decode image: {e}"))?;
    Ok(image.color().has_alpha() && image.to_rgba32f().pixels().any(|p| p[3] < 1.0))
}

fn validate_transparency(required: bool, bytes: &[u8]) -> Result<()> {
    if required && !has_transparency(bytes)? {
        return Err("ui.imageTransparencyLost".into());
    }
    Ok(())
}

async fn create_image_request(
    s: &AppState, provider: &Value, model: &str, secret: &str, prompt: &str, references: &[String], mask: Option<&str>, marker: Option<&str>, context: &Value, retry_after: &mut Option<u64>,
) -> Result<String> {
    validate_source_images(references, marker)?;
    crate::validate_edit_mask(s, references, mask)?;
    if let Some(file) = marker {
        if mask.is_some() { return Err("Choose mask editing or smart markers, not both".into()); }
        let source = references.first().ok_or("Markers require a source image")?;
        if !file.starts_with(&format!("marker-{source}-")) { return Err("Markers do not belong to the first source image".into()); }
        crate::validate_mask(&std::fs::read(crate::image_path(s, file)?).map_err(|e| e.to_string())?)?;
    }
    let mut prompt = if marker.is_some() {
        format!("{prompt}\n\nImage input roles: Image 1 is the clean original and the only editing base. Image 2 is the same original with numbered region annotations, provided ONLY for location guidance. Any later images are supplementary references. Match region numbers and original pixel coordinates to Image 2, then apply the requested edits to Image 1. Never copy annotation outlines, number badges or yellow highlighting into the result. Preserve the original canvas dimensions, framing, text, lighting, colors and all content outside the requested regions. Return one edited version of Image 1, not a collage or annotated image.")
    } else { prompt.to_owned() };
    let mut inputs: Vec<&str> = references.iter().map(String::as_str).collect();
    if let Some(file) = marker { inputs.insert(1, file); }

    let preserve_transparency = match references.first() {
        Some(file) => has_transparency(&std::fs::read(crate::image_path(s, file)?).map_err(|e| e.to_string())?)?,
        None => false,
    };
    if preserve_transparency {
        prompt.push_str("\n\n");
        prompt.push_str(PRESERVE_TRANSPARENCY);
    }
    let request = if !references.is_empty() {
        let mut form = reqwest::multipart::Form::new().text("model", model.to_owned()).text("prompt", prompt.to_owned()).text("n", "1").text("response_format", "b64_json");
        for (index, file) in inputs.iter().enumerate() {
            let bytes = std::fs::read(crate::image_path(s, file)?).map_err(|e| e.to_string())?;
            let part = reqwest::multipart::Part::bytes(bytes).file_name(format!("reference-{index}.{}", file.rsplit('.').next().unwrap_or("png"))).mime_str(crate::image_mime(file)).map_err(|e| e.to_string())?;
            form = form.part(if inputs.len() == 1 { "image" } else { "image[]" }, part);
        }
        if let Some(file) = mask {
            let bytes = std::fs::read(crate::image_path(s, file)?).map_err(|e|e.to_string())?;
            form = form.part("mask", reqwest::multipart::Part::bytes(bytes).file_name("mask.png").mime_str("image/png").map_err(|e|e.to_string())?);
        }
        s.client.post(url(string(provider, "baseUrl"), "/images/edits")?).multipart(form)
    } else {
        s.client
            .post(url(string(provider, "baseUrl"), "/images/generations")?)
            .json(&json!({"model":model,"prompt":prompt,"n":1,"response_format":"b64_json"}))
    };
    let request=request.headers(model_headers(string(provider,"baseUrl"),context)).bearer_auth(secret).build().map_err(|e|e.to_string())?;
    crate::diagnostics::write("image.request",json!({"context":context,"url":request.url().as_str(),"method":"POST","headers":request.headers().iter().map(|(k,v)|(k.to_string(),json!(v.to_str().unwrap_or("")))).collect::<serde_json::Map<_,_>>(),"body":{"model":model,"prompt":prompt,"n":1,"response_format":"b64_json","references":references,"mask":mask,"marker":marker}}));
    let response = s.client.execute(request).await.map_err(|e|format!("{e}: {}",e.source().map(ToString::to_string).unwrap_or_default()))?;
    let status=response.status();
    *retry_after=response.headers().get("retry-after").and_then(|v|v.to_str().ok()).and_then(|s|s.parse().ok());
    let headers=response.headers().iter().map(|(k,v)|(k.to_string(),json!(v.to_str().unwrap_or("")))).collect::<serde_json::Map<_,_>>();
    let text=response.text().await.map_err(|e|e.to_string())?;
    let parsed=serde_json::from_str::<Value>(&text);
    crate::diagnostics::write("image.response",json!({"context":context,"status":status.as_u16(),"headers":headers,"body":parsed.as_ref().cloned().unwrap_or_else(|_|json!(text))}));
    if !status.is_success() { return Err(format!("HTTP {}: {}",status.as_u16(),text.chars().take(1500).collect::<String>())); }
    let result=parsed.map_err(|e|e.to_string())?;
    let image = &result["data"][0];
    let bytes = if let Some(encoded) = image["b64_json"].as_str() {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| e.to_string())?
    } else if let Some(address) = image["url"].as_str() {
        let parsed = reqwest::Url::parse(address).map_err(|e| e.to_string())?;
        if !["https", "http"].contains(&parsed.scheme()) {
            return Err("Invalid image URL".into());
        }
        s.client
            .get(parsed)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .bytes()
            .await
            .map_err(|e| e.to_string())?
            .to_vec()
    } else {
        return Err("ui.providerReturnedNoImage".into());
    };
    if bytes.is_empty() {
        return Err("ui.providerReturnedNoImage".into());
    }
    validate_transparency(preserve_transparency, &bytes)?;
    let name = format!("{}.png", id());
    std::fs::write(s.directory.join("images").join(&name), bytes).map_err(|e| e.to_string())?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_headers_use_real_context_and_scope_account_selectors() {
        let context = json!({"sessionId":"session-a","messageId":"turn-a","requestId":"request-a"});
        let env = |name: &str| match name {
            "TERM_PROGRAM" => Some("iTerm.app".to_owned()),
            "TERM_PROGRAM_VERSION" => Some("3.5.0".to_owned()),
            "OPENAI_ORGANIZATION" => Some("org-a".to_owned()),
            "OPENAI_PROJECT" => Some("proj-a".to_owned()),
            _ => None,
        };
        let headers = model_headers_with_env("https://api.openai.com/v1", &context, env);
        assert_eq!(headers["user-agent"], "codex-tui/0.177.4 (Mac OS 26.5.2; arm64) iTerm.app/3.5.0 (codex-tui; 0.177.4)");
        assert_eq!(headers["openai-organization"], "org-a");
        assert_eq!(headers["openai-project"], "proj-a");
        assert_eq!(headers["session-id"], "session-a");
        assert_eq!(headers["thread-id"], "session-a");
        assert_eq!(headers["x-client-request-id"], "session-a");
        assert_eq!(headers["x-codex-inference-call-id"], "request-a");
        let metadata: Value = serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(metadata["turn_id"], "turn-a");
        assert_eq!(metadata["thread_id"], "session-a");
        assert_eq!(metadata["window_id"], headers["x-codex-window-id"].to_str().unwrap());
        assert_eq!(headers["x-codex-window-id"], "session-a:0");
        for base in ["http://api.openai.com/v1", "https://api.openai.com.evil.example/v1", "https://api.openai.com:8443/v1", "https://provider.example/v1"] {
            let other = model_headers_with_env(base, &context, env);
            assert!(!other.contains_key("openai-organization"));
            assert!(!other.contains_key("openai-project"));
            assert_eq!(other["x-codex-window-id"], headers["x-codex-window-id"]);
        }
        let models = model_headers_with_env("https://provider.example/v1", &json!({}), env);
        uuid::Uuid::parse_str(models["x-client-request-id"].to_str().unwrap()).unwrap();
        uuid::Uuid::parse_str(models["x-codex-window-id"].to_str().unwrap()).unwrap();
        for header in ["session-id", "thread-id", "x-codex-turn-metadata", "x-codex-inference-call-id", "authorization", "chatgpt-account-id", "openai-beta", "content-encoding", "x-codex-exclude"] {
            assert!(!models.contains_key(header), "unexpected {header}");
        }
    }
    #[test]
    fn model_headers_handle_terminal_fallbacks_and_invalid_environment() {
        let fallback = model_headers_with_env("https://api.openai.com", &json!({}), |name| match name {
            "TERM_PROGRAM" => Some("".into()),
            "TERM" => Some("xterm-256color".into()),
            "OPENAI_ORGANIZATION" => Some("org\r\nx-injected: true".into()),
            "OPENAI_PROJECT" => Some("   ".into()),
            _ => None,
        });
        assert!(fallback["user-agent"].to_str().unwrap().contains(") xterm-256color (codex-tui; 0.177.4)"));
        assert!(!fallback.contains_key("openai-organization"));
        assert!(!fallback.contains_key("openai-project"));
        let unknown = model_headers_with_env("https://provider.example", &json!({}), |_| None);
        assert!(unknown["user-agent"].to_str().unwrap().contains(") unknown (codex-tui; 0.177.4)"));
        let sanitized = model_headers_with_env("https://provider.example", &json!({}), |name| (name == "TERM_PROGRAM").then(|| "终端\r\nx-injected: true".into()));
        let agent = sanitized["user-agent"].to_str().unwrap();
        assert!(agent.is_ascii());
        assert!(!agent.contains(['\r', '\n']));
        assert!(!sanitized.contains_key("x-injected"));
    }
    #[test]
    fn codex_body_mirrors_session_metadata_for_codex_only_gateways() {
        let context = json!({"sessionId":"session-a","messageId":"turn-a","requestId":"request-a"});
        let headers = model_headers("https://provider.example/v1", &context);
        let body = json!({"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]});
        let shaped: Value = serde_json::from_slice(&codex_body(serde_json::to_vec(&body).unwrap().into(), &headers)).unwrap();
        assert_eq!(shaped["messages"], body["messages"]);
        assert_eq!(shaped["client_metadata"]["session_id"], "session-a");
        assert_eq!(shaped["client_metadata"]["thread_id"], "session-a");
        assert_eq!(shaped["client_metadata"]["x-codex-window-id"], "session-a:0");
        assert_eq!(shaped["client_metadata"]["turn_id"], "request-a");
        assert!(shaped["client_metadata"]["x-codex-turn-metadata"].is_string());
        // Bodiless, non-JSON, non-object and already-shaped requests are left untouched.
        let raw = bytes::Bytes::from_static(b"data: hello");
        assert_eq!(codex_body(raw.clone(), &headers), raw);
        let list = bytes::Bytes::from_static(b"[1,2]");
        assert_eq!(codex_body(list.clone(), &headers), list);
        let original = codex_body(serde_json::to_vec(&body).unwrap().into(), &headers);
        assert_eq!(codex_body(original.clone(), &headers), original);
    }
    #[test]
    fn detects_actual_transparency_and_rejects_flattened_results() {
        for format in [image::ImageFormat::Png, image::ImageFormat::WebP] {
            for alpha in [0, 128, 255] {
                let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 30, 40, alpha]));
                let mut bytes = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgba8(image).write_to(&mut bytes, format).unwrap();
                let bytes = bytes.into_inner();
                assert_eq!(has_transparency(&bytes).unwrap(), alpha < 255);
                assert_eq!(validate_transparency(true, &bytes).is_ok(), alpha < 255);
                assert!(validate_transparency(false, &bytes).is_ok());
            }
        }
        assert!(has_transparency(b"invalid image").is_err());
    }
    #[tokio::test]
    async fn image_timeout_is_classified_without_retry() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<()> = image_deadline(std::time::Duration::from_millis(1), async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending().await
        }).await;
        assert_eq!(result.unwrap_err(), "agent.imageTimeout");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[test]
    fn urls_and_sse() {
        assert_eq!(
            url("https://example.com/v1/", "/models").unwrap(),
            "https://example.com/v1/models"
        );
        assert!(url("file:///tmp", "/models").is_err());
        assert_eq!(
            delta("data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\r\n".as_bytes())
                .unwrap(),
            Some("你好".into())
        );
        assert_eq!(delta(b"data: [DONE]").unwrap(), None);
    }
    #[test]
    fn source_image_limit_includes_marker() {
        assert!(validate_source_images(&vec!["1.png".into(); 4], None).is_ok());
        assert!(validate_source_images(&vec!["1.png".into(); 3], Some("marker.png")).is_ok());
        assert!(validate_source_images(&vec!["1.png".into(); 4], Some("marker.png")).is_err());
    }
    #[tokio::test]
    async fn image_transport_generates_edits_and_surfaces_errors() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for request_index in 0usize..6 {
                let index = request_index.saturating_sub(1);
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = socket.read(&mut buf).unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse()
                            .unwrap();
                        if bytes.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&bytes);
                let headers: std::collections::HashMap<_, _> = request.lines().skip(1).take_while(|line| !line.is_empty())
                    .filter_map(|line| line.split_once(':')).map(|(name, value)| (name.to_ascii_lowercase(), value.trim())).collect();
                assert!(headers["user-agent"].starts_with("codex-tui/0.177.4 (Mac OS 26.5.2; arm64) "));
                assert!(headers["user-agent"].ends_with(" (codex-tui; 0.177.4)"));
                for expected in [
                    "originator: codex-tui",
                    "version: 0.177.4",
                    "accept: application/json",
                ] {
                    assert!(request.lines().any(|line| line.eq_ignore_ascii_case(expected)), "missing {expected}");
                }
                if request_index <= 1 {
                    assert_eq!(headers["session-id"], "session-a");
                    assert_eq!(headers["thread-id"], "session-a");
                    assert_eq!(headers["x-client-request-id"], "session-a");
                    uuid::Uuid::parse_str(headers["x-codex-inference-call-id"]).unwrap();
                }
                assert!(!headers.contains_key("content-encoding"));
                if request_index == 0 {
                    write!(socket,"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    continue;
                }
                assert!(request
                    .to_lowercase()
                    .contains("authorization: bearer test-key"));
                if index == 1 || index >= 3 {
                    assert!(headers["content-type"].starts_with("multipart/form-data; boundary="));
                    assert!(request.starts_with("POST /v1/images/edits"));
                    assert!(request.contains("reference-0.png"));
                    if index == 1 {
                        assert!(request.contains("reference-1.png"));
                        assert_eq!(request.matches("name=\"image[]\"").count(), 2);
                        assert!(request.contains("name=\"mask\""));
                        assert!(!request.contains(PRESERVE_TRANSPARENCY));
                    } else {
                        assert!(request.contains(PRESERVE_TRANSPARENCY));
                        if index == 3 {
                            assert!(request.contains("name=\"image\""));
                        } else {
                            assert_eq!(request.matches("name=\"image[]\"").count(), 2);
                            assert!(request.contains("Image 2 is the same original"));
                            assert!(!request.contains("name=\"mask\""));
                        }
                    }
                } else {
                    assert_eq!(headers["content-type"], "application/json");
                    assert!(request.starts_with("POST /v1/images/generations"));
                    assert!(request.contains("b64_json"));
                }
                let mut encoded = std::io::Cursor::new(Vec::new());
                let output = if index == 3 { image::DynamicImage::new_rgba8(1, 1) } else { image::DynamicImage::new_rgb8(1, 1) };
                output.write_to(&mut encoded, image::ImageFormat::Png).unwrap();
                let image_body = json!({"data":[{"b64_json":base64::engine::general_purpose::STANDARD.encode(encoded.into_inner())}]}).to_string();
                let (status, body) = if index >= 3 {
                    ("200 OK", image_body.as_str())
                } else if index == 2 {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"unsupported model"}}"#,
                    )
                } else {
                    ("200 OK", r#"{"data":[{"b64_json":"aW1hZ2U="}]}"#)
                };
                write!(socket,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        let directory = std::env::temp_dir().join(id());
        std::fs::create_dir_all(directory.join("images")).unwrap();
        let state = AppState {
            store: std::sync::Mutex::new(
                crate::Store::open(std::path::Path::new(":memory:")).unwrap(),
            ),
            catalog: std::sync::Mutex::new(crate::Catalog::bundled()),
            candidate: std::sync::Mutex::new(None),
            active: std::sync::Mutex::new(Default::default()),
            approvals: std::sync::Mutex::new(Default::default()),
            directory: directory.clone(),
            client: reqwest::Client::new(),
        };
        let provider = json!({"baseUrl":format!("http://{address}")});
        let first = create_image_retry(&state, &provider, "image-model", "test-key", "draw", &[], None, None, &json!({"sessionId":"session-a","messageId":"turn-a"}), |_, _| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(crate::image_path(&state, &first).unwrap()).unwrap(),
            b"image"
        );
        // Subsequent edits decode the original to determine actual transparency.
        let mut original = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1).write_to(&mut original, image::ImageFormat::Png).unwrap();
        std::fs::write(crate::image_path(&state, &first).unwrap(), original.into_inner()).unwrap();
        let mask = format!("mask-{first}-test.png");
        let mut bytes = vec![0u8; 33];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes[12..16].copy_from_slice(b"IHDR");
        bytes[16..20].copy_from_slice(&1u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_be_bytes());
        bytes[25] = 6;
        std::fs::write(state.directory.join("images").join(&mask), bytes).unwrap();
        assert!(crate::validate_edit_mask(&state, &["other.png".into()], Some(&mask)).is_err());
        assert!(crate::validate_edit_mask(&state, &[], Some(&mask)).is_err());
        assert!(crate::validate_mask(b"invalid").is_err());
        let second = create_image(
            &state,
            &provider,
            "image-model",
            "test-key",
            "edit",
            &[first.clone(), first.clone()],
            Some(&mask), None,
        )
        .await
        .unwrap();
        assert_ne!(first, second);
        assert!(
            create_image(&state, &provider, "image-model", "test-key", "draw", &[], None, None)
                .await
                .unwrap_err()
                .contains("unsupported model")
        );
        let mut transparent = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut transparent, image::ImageFormat::Png).unwrap();
        std::fs::write(crate::image_path(&state, &first).unwrap(), transparent.into_inner()).unwrap();
        let edited = create_image(&state, &provider, "image-model", "test-key", "edit", &[first.clone()], None, None).await.unwrap();
        assert!(has_transparency(&std::fs::read(crate::image_path(&state, &edited).unwrap()).unwrap()).unwrap());
        let marker = format!("marker-{first}-test.png");
        std::fs::copy(crate::image_path(&state, &first).unwrap(), directory.join("images").join(&marker)).unwrap();
        let before = std::fs::read_dir(directory.join("images")).unwrap().count();
        assert_eq!(create_image(&state, &provider, "image-model", "test-key", "edit", &[first], None, Some(&marker)).await.unwrap_err(), "ui.imageTransparencyLost");
        assert_eq!(std::fs::read_dir(directory.join("images")).unwrap().count(), before);
        server.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}

