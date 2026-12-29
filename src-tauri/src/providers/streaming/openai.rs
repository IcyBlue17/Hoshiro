//! One manual commit per connection. Only the committed item's final text enters the pipeline.
use super::{pcm_bytes, service_error, SEGMENT_SAMPLES};
use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{sync::mpsc::UnboundedReceiver, time::timeout};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const MODEL: &str = "gpt-live-transcribe";
const URL: &str = "wss://api.openai.com/v1/realtime?intent=transcription";

fn session(languages: &[String]) -> Value {
    let mut hints = Vec::new();
    for locale in languages {
        let code = locale.split('-').next().unwrap_or_default().to_ascii_lowercase();
        if code.len() == 2 && code.bytes().all(|b| b.is_ascii_lowercase()) && !hints.contains(&code) {
            hints.push(code);
        }
    }
    if hints.iter().any(|s| s == "zh") && !hints.iter().any(|s| s == "en") {
        hints.push("en".into());
    }
    let mut transcription = json!({"model":MODEL});
    if !hints.is_empty() {
        transcription["languages"] = json!(hints);
    }
    json!({"type":"session.update","session":{"type":"transcription","audio":{"input":{
        "format":{"type":"audio/pcm","rate":24000},"transcription":transcription,"turn_detection":null
    }}}})
}

// Keep the interpolation phase across arbitrary recorder frame boundaries.
#[derive(Default)]
struct Upsampler {
    previous: Option<i16>,
    phase: i32,
}
impl Upsampler {
    fn push(&mut self, frame: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(frame.len() * 3 / 2 + 1);
        for &sample in frame {
            let a = self.previous.replace(sample).unwrap_or(sample) as i32;
            while self.phase < 3 {
                out.push((a + (sample as i32 - a) * self.phase / 3) as i16);
                self.phase += 2;
            }
            self.phase -= 3;
        }
        out
    }
}

pub(super) async fn run(
    key: &str,
    languages: &[String],
    rx: &mut UnboundedReceiver<Vec<i16>>,
    preview: &(impl Fn(&str) + Sync),
) -> anyhow::Result<(String, bool)> {
    connect(URL, key, languages, rx, preview).await
}

async fn send(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    event: Value,
) -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), ws.send(Message::Text(event.to_string().into())))
        .await
        .context("OpenAI 发送超时")?
        .map_err(|e| service_error("OpenAI", e))
}

async fn connect(
    url: &str,
    key: &str,
    languages: &[String],
    rx: &mut UnboundedReceiver<Vec<i16>>,
    preview: &(impl Fn(&str) + Sync),
) -> anyhow::Result<(String, bool)> {
    if key.trim().is_empty() {
        bail!("请填写 OpenAI 转写 API Key");
    }
    let mut request = url.into_client_request()?;
    let mut auth = format!("Bearer {}", key.trim())
        .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
        .context("OpenAI 转写 API Key 格式不正确")?;
    auth.set_sensitive(true);
    request.headers_mut().insert("Authorization", auth);
    let (mut ws, _) = timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(request))
        .await
        .context("OpenAI 转写连接超时")?
        .map_err(|e| service_error("OpenAI", e))?;
    let mut count = 0;
    let mut converter = Upsampler::default();
    let mut ready = false;
    let mut ended = None;
    let mut committed = None;
    let mut partial = String::new();
    let deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(deadline);
    send(&mut ws, session(languages)).await?;
    loop {
        tokio::select! {
            _ = &mut deadline => bail!("OpenAI 等待转写响应超时"),
            frame = rx.recv(), if ready && ended.is_none() => {
                if let Some(frame) = frame {
                    if frame.is_empty() { continue; }
                    count += frame.len();
                    let bytes = pcm_bytes(&converter.push(&frame));
                    send(&mut ws, json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(bytes)})).await?;
                    if count < SEGMENT_SAMPLES { continue; }
                    ended = Some(false);
                } else {
                    if count == 0 { return Ok((String::new(), true)); }
                    ended = Some(true);
                }
                send(&mut ws, json!({"type":"input_audio_buffer.commit"})).await?;
                deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(30));
            }
            msg = ws.next() => {
                let msg = msg.context("OpenAI 转写连接提前关闭")?.map_err(|e| service_error("OpenAI", e))?;
                if msg.is_close() { bail!("OpenAI 转写连接提前关闭"); }
                let Message::Text(raw) = msg else { continue };
                let event: Value = serde_json::from_str(&raw).context("OpenAI 转写响应格式异常")?;
                let item = event["item_id"].as_str();
                match event["type"].as_str().unwrap_or_default() {
                    "session.updated" if !ready => {
                        ready = true;
                        deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(275));
                    }
                    "conversation.item.input_audio_transcription.delta" => {
                        if let Some(delta) = event["delta"].as_str() {
                            partial.push_str(delta);
                            let start = partial.char_indices().rev().nth(17).map_or(0, |(i, _)| i);
                            partial.drain(..start);
                            preview(&partial);
                        }
                    }
                    "input_audio_buffer.committed" if ended.is_some() => {
                        committed = Some(item.context("OpenAI 未返回转写条目 ID")?.to_owned());
                    }
                    "conversation.item.input_audio_transcription.completed" if committed.is_some() && committed.as_deref() == item => {
                        let text = event["transcript"].as_str().context("OpenAI 未返回最终转写")?.to_owned();
                        crate::usage::record("OpenAI Transcription", MODEL, &event, count as f64 / 16000.0);
                        let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
                        return Ok((text, ended.context("OpenAI 尚未提交音频")?));
                    }
                    "error" | "conversation.item.input_audio_transcription.failed" => {
                        return Err(service_error("OpenAI", &event["error"]));
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{net::TcpListener, sync::mpsc::unbounded_channel};

    #[test]
    fn resampling_preserves_phase() {
        let samples = [i16::MIN, 0, i16::MAX, 25, -1, 32];
        let mut converter = Upsampler::default();
        let split: Vec<_> = samples.chunks(3).flat_map(|f| converter.push(f)).collect();
        assert_eq!(split.len(), 9);
        assert_eq!(split, Upsampler::default().push(&samples));
    }

    #[tokio::test]
    async fn streaming_preview_then_matching_final() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, mut rx) = unbounded_channel();
        tx.send(vec![1; 3200]).unwrap();
        let (heard, mut visible) = unbounded_channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            let config: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(config["type"], "session.update");
            assert_eq!(config["session"]["type"], "transcription");
            let input = &config["session"]["audio"]["input"];
            assert_eq!(input["transcription"]["languages"], json!(["zh", "en"]));
            assert_eq!(input["transcription"]["model"], MODEL);
            assert_eq!(input["format"]["rate"], 24000);
            assert_eq!(input["turn_detection"], Value::Null);
            ws.send(Message::Text(json!({"type":"session.updated"}).to_string().into())).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            let append: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(append["type"], "input_audio_buffer.append");
            assert_eq!(STANDARD.decode(append["audio"].as_str().unwrap()).unwrap().len(), 9600);
            for delta in ["你好", " AI"] {
                ws.send(Message::Text(
                    json!({"type":"conversation.item.input_audio_transcription.delta","item_id":"a","delta":delta})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
            assert_eq!(visible.recv().await.unwrap(), "你好");
            assert_eq!(visible.recv().await.unwrap(), "你好 AI");
            drop(tx);
            let msg = ws.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap()["type"],
                "input_audio_buffer.commit"
            );
            for event in [
                json!({"type":"input_audio_buffer.committed","item_id":"a"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"b","transcript":"wrong"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"a","transcript":"你好，AI！"}),
            ] {
                ws.send(Message::Text(event.to_string().into())).await.unwrap();
            }
            assert!(ws.next().await.unwrap().unwrap().is_close());
        });
        let result = timeout(
            Duration::from_secs(5),
            connect(&url, "fixture", &["zh-CN".into()], &mut rx, &|s| heard.send(s.to_owned()).unwrap()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, ("你好，AI！".into(), true));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn server_errors_are_redacted() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (_tx, mut rx) = unbounded_channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(json!({"type":"error","error":{"message":"401 fixture"}}).to_string().into()))
                .await
                .unwrap();
        });
        let error = connect(&url, "fixture", &[], &mut rx, &|_| {}).await.unwrap_err().to_string();
        assert!(error.contains("鉴权") && !error.contains("fixture"));
        server.await.unwrap();
    }
}
